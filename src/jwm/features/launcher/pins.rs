//! Preferences are independent of launch frequency. Store only identifiers,
//! never a translated label, command argument or executable path.
use super::{MAX_TRACKED, MAX_USAGE_ID_BYTES, atomic_write_usage, read_usage, usage_path};
use std::collections::BTreeSet;
use std::io;
use std::path::Path;

const FILE: &str = "launcher-pins";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AppPins {
    desktop: BTreeSet<String>,
    program: BTreeSet<String>,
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
        match desktop_id {
            Some(id) => self.desktop.contains(id),
            None => self.program.contains(name),
        }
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
            match kind {
                "desktop" => &mut pins.desktop,
                "program" => &mut pins.program,
                _ => continue,
            }
            .insert(id.to_owned());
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
        let mut text = String::new();
        for (kind, entries) in [("desktop", &self.desktop), ("program", &self.program)] {
            for id in entries {
                let _ = writeln!(text, "{kind} {id}");
            }
        }
        text
    }

    pub(crate) fn save(&self) -> io::Result<()> {
        let path = usage_path().ok_or_else(|| io::Error::other("No user data directory"))?;
        atomic_write_usage(&path.with_file_name(FILE), self.serialize().as_bytes())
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
        let entries = if desktop_id.is_some() {
            &mut next.desktop
        } else {
            &mut next.program
        };
        if !entries.remove(id) {
            if self.len() >= MAX_TRACKED {
                return Err("Unpin an application first");
            }
            entries.insert(id.to_owned());
        }
        save(&next).map_err(|_| "Could not save pinned applications")?;
        *self = next;
        Ok(())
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
