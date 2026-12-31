//! Current-directory changes and the fallback when Linux watch resources run out.
use crate::copy::content_observation;
use crate::{Cancellation, DirectoryChange, DirectoryHandle, DirectoryWatch, ObservedDirectory};
use rustix::{fs::fstat, io::Errno};
use std::{
    io,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Debug, PartialEq, Eq)]
struct Stamp {
    content: [i128; 5],
    mode: u32,
    links: i128,
}

fn stamp(parent: &DirectoryHandle) -> io::Result<Stamp> {
    let s = fstat(parent)?;
    Ok(Stamp {
        content: content_observation(&s),
        mode: s.st_mode,
        links: i128::from(s.st_nlink),
    })
}

/// Worker-owned changes for one displayed directory. Native event delivery
/// covers child content as well. On resource exhaustion, check only the held
/// directory and its route, never walk its children from the idle loop.
#[derive(Debug)]
pub struct ListingWatch(Kind);

#[derive(Debug)]
enum Kind {
    Native(Native),
    Poll {
        parent: Arc<DirectoryHandle>,
        route: ObservedDirectory,
        checked: Instant,
        previous: Stamp,
    },
}

#[derive(Debug)]
struct Native {
    watch: DirectoryWatch,
    writes: Option<Writes>,
}

#[derive(Debug)]
struct Writes {
    first: Instant,
    latest: Instant,
}

impl Native {
    fn read_change(&mut self, now: Instant) -> io::Result<DirectoryChange> {
        // The scan worker polls every 120 ms. Allow one quiet poll for a
        // short burst, but keep an open, continuously written file visible.
        const QUIET: Duration = Duration::from_millis(100);
        const MAX_DELAY: Duration = Duration::from_millis(750);
        let (change, only_modify) = self.watch.read_listing_change()?;
        if only_modify {
            let writes = self.writes.get_or_insert(Writes {
                first: now,
                latest: now,
            });
            writes.latest = now;
        } else if change != DirectoryChange::Unchanged {
            self.writes = None;
            return Ok(change);
        }
        if self.writes.as_ref().is_some_and(|writes| {
            now.duration_since(writes.latest) >= QUIET
                || now.duration_since(writes.first) >= MAX_DELAY
        }) {
            self.writes = None;
            return Ok(DirectoryChange::Dirty);
        }
        Ok(DirectoryChange::Unchanged)
    }
}

impl ListingWatch {
    pub(crate) fn new(parent: &Arc<DirectoryHandle>, path: &Path) -> io::Result<Self> {
        Self::with_native(parent, path, DirectoryWatch::for_listing(parent))
    }

    fn with_native(
        parent: &Arc<DirectoryHandle>,
        path: &Path,
        native: io::Result<DirectoryWatch>,
    ) -> io::Result<Self> {
        match native {
            Ok(watch) => Ok(Self(Kind::Native(Native {
                watch,
                writes: None,
            }))),
            Err(e)
                if matches!(
                    e.raw_os_error().map(Errno::from_raw_os_error),
                    Some(Errno::MFILE | Errno::NFILE | Errno::NOSPC)
                ) =>
            {
                Ok(Self(Kind::Poll {
                    parent: parent.clone(),
                    route: ObservedDirectory::pinned(path.to_owned(), parent),
                    checked: Instant::now(),
                    previous: stamp(parent)?,
                }))
            }
            Err(e) => Err(e),
        }
    }

    /// The scan worker checks its mailbox more often than this fallback needs.
    pub fn read_change(&mut self) -> io::Result<DirectoryChange> {
        match &mut self.0 {
            Kind::Native(watch) => watch.read_change(Instant::now()),
            Kind::Poll {
                parent,
                route,
                checked,
                previous,
            } => {
                if checked.elapsed() < Duration::from_millis(300) {
                    return Ok(DirectoryChange::Unchanged);
                }
                if route.open(&Cancellation::default()).is_err() {
                    return Ok(DirectoryChange::Invalidated);
                }
                let next = stamp(parent)?;
                let changed = *previous != next;
                *checked = Instant::now();
                *previous = next;
                Ok(if changed {
                    DirectoryChange::Dirty
                } else {
                    DirectoryChange::Unchanged
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn native_listing_observes_mtime_and_bounds_open_writes_without_delaying_close() {
        use std::{io::Write, os::unix::fs::PermissionsExt};

        let root = std::env::temp_dir().join(format!(
            "jwm-listing-modify-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let path = root.join("open");
        fs::write(&path, b"").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
        let parent = Arc::new(DirectoryHandle::open(&root).unwrap());
        let mut listing = ListingWatch::new(&parent, &root).unwrap();
        let Kind::Native(watch) = &mut listing.0 else {
            panic!("test requires a native Linux directory watch");
        };
        let start = Instant::now();
        let mut at = |ms| {
            watch
                .read_change(start + Duration::from_millis(ms))
                .unwrap()
        };
        let timestamp = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        fs::File::open(&path)
            .unwrap()
            .set_modified(timestamp)
            .unwrap();
        assert_eq!(at(0), DirectoryChange::Unchanged);
        assert_eq!(at(120), DirectoryChange::Dirty);
        assert_eq!(at(240), DirectoryChange::Unchanged);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), timestamp);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(at(300), DirectoryChange::Dirty);

        // Bookmark and Trash watches retain their close-only write policy.
        let regular = DirectoryWatch::new(&parent).unwrap();
        let mut writer = fs::OpenOptions::new().append(true).open(&path).unwrap();
        for ms in (400..=1100).step_by(100) {
            writer.write_all(b"a").unwrap();
            assert_eq!(at(ms), DirectoryChange::Unchanged);
        }
        writer.write_all(b"b").unwrap();
        assert_eq!(at(1150), DirectoryChange::Dirty);
        writer.write_all(b"c").unwrap();
        assert_eq!(at(1200), DirectoryChange::Unchanged);
        assert_eq!(regular.read_change().unwrap(), DirectoryChange::Unchanged);
        drop(writer);
        assert_eq!(at(1201), DirectoryChange::Dirty);
        assert_eq!(regular.read_change().unwrap(), DirectoryChange::Dirty);
        assert_eq!(at(2200), DirectoryChange::Unchanged);
        assert_eq!(fs::read(&path).unwrap(), b"aaaaaaaabc");

        let mut writer = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writer.write_all(b"d").unwrap();
        fs::rename(&path, root.join("renamed")).unwrap();
        assert_eq!(at(2300), DirectoryChange::Dirty);
        assert_eq!(at(2500), DirectoryChange::Unchanged);
        writer.write_all(b"e").unwrap();
        assert_eq!(at(2600), DirectoryChange::Unchanged);
        let moved = root.with_extension("moved");
        fs::rename(&root, &moved).unwrap();
        assert_eq!(at(2601), DirectoryChange::Invalidated);
        fs::remove_dir_all(moved).unwrap();
    }

    fn poll(watch: &mut ListingWatch) -> DirectoryChange {
        if let Kind::Poll { checked, .. } = &mut watch.0 {
            *checked = Instant::now() - Duration::from_secs(1);
        }
        watch.read_change().unwrap()
    }

    #[test]
    fn fallback_observes_namespace_and_rejects_rebound_route_without_leaking_handles() {
        let root = std::env::temp_dir().join(format!(
            "jwm-listing-poll-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let path = root.join("shown");
        fs::create_dir(&path).unwrap();
        let parent = Arc::new(DirectoryHandle::open(&path).unwrap());
        assert!(ListingWatch::with_native(&parent, &path, Err(Errno::ACCESS.into())).is_err());
        for error in [Errno::NFILE, Errno::MFILE, Errno::NOSPC] {
            let mut watch = ListingWatch::with_native(&parent, &path, Err(error.into())).unwrap();
            assert_eq!(Arc::strong_count(&parent), 2);
            assert_eq!(poll(&mut watch), DirectoryChange::Unchanged);
            std::thread::sleep(Duration::from_millis(10));
            fs::write(path.join("new"), b"data").unwrap();
            assert_eq!(watch.read_change().unwrap(), DirectoryChange::Unchanged);
            assert_eq!(poll(&mut watch), DirectoryChange::Dirty);
            assert_eq!(poll(&mut watch), DirectoryChange::Unchanged);
            std::thread::sleep(Duration::from_millis(10));
            fs::rename(path.join("new"), path.join("renamed")).unwrap();
            assert_eq!(poll(&mut watch), DirectoryChange::Dirty);
            std::thread::sleep(Duration::from_millis(10));
            fs::remove_file(path.join("renamed")).unwrap();
            assert_eq!(poll(&mut watch), DirectoryChange::Dirty);
            drop(watch);
            assert_eq!(Arc::strong_count(&parent), 1);
        }
        let mut watch =
            ListingWatch::with_native(&parent, &path, Err(Errno::MFILE.into())).unwrap();
        fs::rename(&path, root.join("held")).unwrap();
        fs::create_dir(&path).unwrap();
        assert_eq!(poll(&mut watch), DirectoryChange::Invalidated);
        drop(watch);
        drop(parent);
        fs::remove_dir_all(root).unwrap();
    }
}
