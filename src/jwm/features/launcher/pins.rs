//! Preferences are independent of launch frequency. Store only identifiers,
//! never a translated label, command argument or executable path.
use super::{MAX_TRACKED, MAX_USAGE_ID_BYTES, atomic_write_usage, read_usage, usage_path};
use std::collections::BTreeMap;
use std::io;
use std::path::Path;

const FILE: &str = "launcher-pins";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AppPins {
    desktop: BTreeMap<String, usize>,
    program: BTreeMap<String, usize>,
}

fn valid(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_USAGE_ID_BYTES
        && !id.contains('/')
        && !id.chars().any(char::is_control)
}

impl AppPins {
    fn len(&self) -> usize {
        self.desktop.len() + self.program.len()
    }

    pub(crate) fn contains(&self, desktop_id: Option<&str>, name: &str) -> bool {
        self.position(desktop_id, name).is_some()
    }

    pub(crate) fn position(&self, desktop_id: Option<&str>, name: &str) -> Option<usize> {
        match desktop_id {
            Some(id) => self.desktop.get(id),
            None => self.program.get(name),
        }
        .copied()
    }

    fn parse(text: &str) -> Self {
        let mut pins = Self::default();
        for line in text.lines() {
            if pins.len() >= MAX_TRACKED {
                break;
            }
            let Some((kind, id)) = line.split_once(' ') else {
                continue;
            };
            if !valid(id) {
                continue;
            }
            let position = pins.len();
            match kind {
                "desktop" => &mut pins.desktop,
                "program" => &mut pins.program,
                _ => continue,
            }
            .entry(id.to_owned())
            .or_insert(position);
        }
        pins
    }

    pub(super) fn load(history_path: &Path) -> Self {
        read_usage(&history_path.with_file_name(FILE))
            .map(|text| Self::parse(&text))
            .unwrap_or_default()
    }

    fn serialize(&self) -> String {
        use std::fmt::Write;
        let mut ordered = vec![("", ""); self.len()];
        for (kind, entries) in [("desktop", &self.desktop), ("program", &self.program)] {
            for (id, &index) in entries {
                ordered[index] = (kind, id.as_str());
            }
        }
        let mut text = String::new();
        for (kind, id) in ordered {
            let _ = writeln!(text, "{kind} {id}");
        }
        text
    }

    pub(crate) fn save(&self) -> io::Result<()> {
        let path = usage_path().ok_or_else(|| io::Error::other("No user data directory"))?;
        atomic_write_usage(&path.with_file_name(FILE), self.serialize().as_bytes())
    }

    fn positions(&mut self) -> impl Iterator<Item = &mut usize> {
        self.desktop.values_mut().chain(self.program.values_mut())
    }

    pub(crate) fn exchange(
        &mut self,
        from: usize,
        to: usize,
        save: impl FnOnce(&Self) -> io::Result<()>,
    ) -> Result<bool, &'static str> {
        if from == to || from.max(to) >= self.len() {
            return Ok(false);
        }
        let mut next = self.clone();
        for rank in next.positions() {
            if *rank == from {
                *rank = to;
            } else if *rank == to {
                *rank = from;
            }
        }
        self.commit(next, save)?;
        Ok(true)
    }

    fn commit(
        &mut self,
        next: Self,
        save: impl FnOnce(&Self) -> io::Result<()>,
    ) -> Result<(), &'static str> {
        save(&next).map_err(|_| "Could not save pinned applications")?;
        *self = next;
        Ok(())
    }

    /// A failed save leaves the list, selection and pin badge untouched.
    pub(crate) fn toggle(
        &mut self,
        desktop_id: Option<&str>,
        name: &str,
        save: impl FnOnce(&Self) -> io::Result<()>,
    ) -> Result<(), &'static str> {
        let id = desktop_id.unwrap_or(name);
        if !valid(id) {
            return Err("Application cannot be pinned");
        }
        let mut next = self.clone();
        let removed = if desktop_id.is_some() {
            next.desktop.remove(id)
        } else {
            next.program.remove(id)
        };
        if let Some(old) = removed {
            for rank in next.positions().filter(|rank| **rank > old) {
                *rank -= 1;
            }
        } else {
            if self.len() >= MAX_TRACKED {
                return Err("Unpin an application first");
            }
            for rank in next.positions() {
                *rank += 1;
            }
            let entries = if desktop_id.is_some() {
                &mut next.desktop
            } else {
                &mut next.program
            };
            entries.insert(id.to_owned(), 0);
        }
        self.commit(next, save)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwm::features::launcher::{USAGE_FILE, USAGE_WRITE_COUNTER, UsageStore};
    use std::{fs, os::unix::fs::PermissionsExt, sync::atomic::Ordering};

    #[test]
    fn launcher_pins_round_trip_independently_of_history_and_translation() {
        let seq = USAGE_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("jwm-pins-{}-{seq}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let history = root.join(USAGE_FILE);
        let path = root.join(FILE);
        let mut pins = AppPins::default();
        let save = |value: &AppPins| atomic_write_usage(&path, value.serialize().as_bytes());
        pins.toggle(Some("org.jwm.编辑.desktop"), "Editor", save)
            .unwrap();
        pins.toggle(None, "same name", save).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!history.exists());
        let store = UsageStore::load_from_path(&history);
        assert_eq!(store.pins, pins);
        assert!(store.pins.contains(Some("org.jwm.编辑.desktop"), "编辑器"));
        assert!(!store.pins.contains(Some("other.desktop"), "Editor"));
        assert!(!store.pins.contains(None, "org.jwm.编辑.desktop"));
        assert!(!store.pins.contains(Some("same name"), "ignored"));
        assert!(store.pins.contains(None, "same name"));
        fs::write(&history, "3 1 Editor\n").unwrap();
        pins.toggle(None, "same name", save).unwrap();
        assert_eq!(fs::read_to_string(&history).unwrap(), "3 1 Editor\n");
        assert_eq!(UsageStore::load_from_path(&history).pins, pins);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn launcher_pin_order_survives_duplicate_ids_gaps_and_a_failed_write() {
        let source = "program calc\ndesktop calc\nprogram paint\ndesktop calc\n";
        let mut pins = AppPins::parse(source);
        assert_eq!(pins.position(Some("calc"), ""), Some(1));
        assert_eq!(pins.position(None, "calc"), Some(0));
        let initial = pins.clone();
        assert!(
            pins.exchange(0, 2, |_| Err(io::Error::other("read only")))
                .is_err()
        );
        assert_eq!(pins, initial);
        assert!(!pins.exchange(0, 3, |_| unreachable!()).unwrap());
        assert!(pins.exchange(0, 2, |_| Ok(())).unwrap());
        assert_eq!(
            pins.serialize(),
            "program paint\ndesktop calc\nprogram calc\n"
        );
        pins.toggle(Some("calc"), "", |_| Ok(())).unwrap();
        pins.toggle(Some("notes.desktop"), "", |_| Ok(())).unwrap();
        assert_eq!(
            pins.serialize(),
            "desktop notes.desktop\nprogram paint\nprogram calc\n"
        );
        assert_eq!(AppPins::parse(&pins.serialize()), pins);
    }

    #[test]
    fn launcher_pins_reject_unsafe_and_excess_ids_and_roll_back_failed_saves() {
        let mut pins =
            AppPins::parse("desktop \nwrong id\nprogram /bin/id\nprogram ok\nprogram ok\n");
        assert_eq!(pins.len(), 1);
        for id in [
            "",
            "abc\nprogram id",
            "bad\tname",
            "/bin/id",
            &"x".repeat(MAX_USAGE_ID_BYTES + 1),
        ] {
            assert!(pins.toggle(None, id, |_| unreachable!()).is_err());
        }
        assert!(
            pins.toggle(None, "ok", |_| Err(io::Error::other("read-only")))
                .is_err()
        );
        assert!(pins.contains(None, "ok"));
        let many: String = (0..=MAX_TRACKED)
            .map(|i| format!("program app{i}\n"))
            .collect();
        let mut full = AppPins::parse(&many);
        assert_eq!(full.len(), MAX_TRACKED);
        assert!(full.toggle(None, "extra", |_| unreachable!()).is_err());
        full.toggle(None, "app0", |_| Ok(())).unwrap();
        full.toggle(None, "extra", |_| Ok(())).unwrap();
        assert_eq!(full.len(), MAX_TRACKED);
    }
}
