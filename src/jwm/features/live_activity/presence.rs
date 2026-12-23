//! Anonymous local desktop-sharing counts. No peer metadata crosses this file.
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PREFIX: &str = "sharing-";
const TTL: u64 = 4;
static TRACKER: OnceLock<Option<Arc<Tracker>>> = OnceLock::new();

fn trusted(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| {
        m.is_dir()
            && !m.file_type().is_symlink()
            && m.uid() == unsafe { libc::geteuid() }
            && m.mode() & 0o077 == 0
    })
}
fn directory(create: bool) -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    if !path.is_absolute() || !trusted(&path) {
        return None;
    }
    // Reuse the session's JWM runtime subtree. Only this private activity
    // directory is enumerated, never the surrounding runtime socket catalog.
    let mut path = path;
    for component in ["jwm", "activities"] {
        path.push(component);
        if create {
            let _ = DirBuilder::new().mode(0o700).create(&path);
        }
        if !trusted(&path) {
            return None;
        }
    }
    Some(path)
}
fn now() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|t| t.as_secs())
}

struct Tracker {
    active: Mutex<u32>,
    wake: Condvar,
    path: PathBuf,
}
impl Tracker {
    fn publish(&self, count: u32) {
        if count == 0 {
            let _ = fs::remove_file(&self.path);
            return;
        }
        let Some(time) = now() else { return };
        let pending = self.path.with_extension("pending");
        if let Ok(mut file) = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&pending)
        {
            if file.metadata().is_ok_and(|m| {
                m.is_file() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o077 == 0
            }) && write!(file, "{time} {count}").is_ok()
            {
                let _ = fs::rename(pending, &self.path);
            }
        }
    }
    fn run(&self) {
        let Ok(mut active) = self.active.lock() else {
            return;
        };
        loop {
            self.publish(*active);
            // Holding the mutex during publication orders disconnect, enter
            // and heartbeat. No stale positive publication can follow zero.
            let result = if *active == 0 {
                self.wake.wait(active).ok()
            } else {
                self.wake
                    .wait_timeout(active, Duration::from_millis(500))
                    .ok()
                    .map(|r| r.0)
            };
            let Some(next) = result else { return };
            active = next;
        }
    }
}

/// A successful streaming scope owns one count, independent of its metadata.
pub(crate) struct Connected(Option<Arc<Tracker>>);
impl Connected {
    pub(crate) fn enter() -> Self {
        let tracker = TRACKER
            .get_or_init(|| {
                let tracker = Arc::new(Tracker {
                    active: Mutex::new(0),
                    wake: Condvar::new(),
                    path: directory(true)?.join(format!("{PREFIX}{}", std::process::id())),
                });
                let worker = Arc::clone(&tracker);
                std::thread::Builder::new()
                    .name("sharing-status".into())
                    .spawn(move || worker.run())
                    .ok()?;
                Some(tracker)
            })
            .clone();
        Self::from_tracker(tracker)
    }
    fn from_tracker(tracker: Option<Arc<Tracker>>) -> Self {
        if let Some(t) = &tracker
            && let Ok(mut count) = t.active.lock()
        {
            *count = count.saturating_add(1);
            t.wake.notify_one();
        }
        Self(tracker)
    }
}
impl Drop for Connected {
    fn drop(&mut self) {
        if let Some(t) = &self.0
            && let Ok(mut count) = t.active.lock()
        {
            *count = count.saturating_sub(1);
            t.wake.notify_one();
        }
    }
}

fn decode(text: &str, time: u64) -> u32 {
    let mut words = text.split_whitespace();
    let Some(written) = words.next().and_then(|s| s.parse::<u64>().ok()) else {
        return 0;
    };
    let Some(count) = words.next().and_then(|s| s.parse::<u32>().ok()) else {
        return 0;
    };
    if words.next().is_some() || written > time || time - written > TTL {
        return 0;
    }
    count.min(64)
}

/// The response is a bounded count. Never return paths or process IDs.
pub(crate) fn count() -> u32 {
    let (Some(directory), Some(time)) = (directory(false), now()) else {
        return 0;
    };
    let Ok(entries) = fs::read_dir(directory) else {
        return 0;
    };
    entries
        .take(256)
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.file_name().to_str().is_some_and(|s| {
                s.strip_prefix(PREFIX)
                    .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
            })
        })
        .take(64)
        .map(|entry| {
            let Ok(file) = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(entry.path())
            else {
                return 0;
            };
            if !file.metadata().is_ok_and(|m| {
                m.is_file()
                    && m.uid() == unsafe { libc::geteuid() }
                    && m.mode() & 0o077 == 0
                    && m.len() <= 64
            }) {
                return 0;
            }
            let mut text = String::new();
            if Read::take(file, 65).read_to_string(&mut text).is_err() {
                return 0;
            }
            decode(&text, time)
        })
        .sum::<u32>()
        .min(64)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn two_streaming_scopes_publish_two_then_one_then_clear() {
        let directory = std::env::temp_dir().join(format!(
            "jwm-sharing-test-{}-{}",
            std::process::id(),
            now().unwrap()
        ));
        DirBuilder::new().mode(0o700).create(&directory).unwrap();
        let path = directory.join("sharing-test");
        let tracker = Arc::new(Tracker {
            active: Mutex::new(0),
            wake: Condvar::new(),
            path: path.clone(),
        });
        let first = Connected::from_tracker(Some(Arc::clone(&tracker)));
        let second = Connected::from_tracker(Some(Arc::clone(&tracker)));
        let publish = || {
            let count = *tracker.active.lock().unwrap();
            tracker.publish(count);
            count
        };
        assert_eq!(publish(), 2);
        assert_eq!(
            decode(&fs::read_to_string(&path).unwrap(), now().unwrap()),
            2
        );
        drop(first);
        assert_eq!(publish(), 1);
        assert_eq!(
            decode(&fs::read_to_string(&path).unwrap(), now().unwrap()),
            1
        );
        drop(second);
        assert_eq!(publish(), 0);
        assert!(!path.exists());
        fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn stale_partial_and_future_heartbeats_are_inactive() {
        assert_eq!(decode("100 2", 101), 2);
        assert_eq!(decode("100 0", 101), 0);
        assert_eq!(decode("100 2", 105), 0);
        assert_eq!(decode("102 2", 101), 0);
        assert_eq!(decode("100", 101), 0);
        assert_eq!(decode("100 2 secret", 101), 0);
        assert_eq!(decode("100 999", 101), 64);
    }
}
