//! Current-directory namespace fallback when Linux watch resources run out.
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
    Native(DirectoryWatch),
    Poll {
        parent: Arc<DirectoryHandle>,
        route: ObservedDirectory,
        checked: Instant,
        previous: Stamp,
    },
}

impl ListingWatch {
    pub(crate) fn new(parent: &Arc<DirectoryHandle>, path: &Path) -> io::Result<Self> {
        Self::with_native(parent, path, DirectoryWatch::new(parent))
    }

    fn with_native(
        parent: &Arc<DirectoryHandle>,
        path: &Path,
        native: io::Result<DirectoryWatch>,
    ) -> io::Result<Self> {
        match native {
            Ok(watch) => Ok(Self(Kind::Native(watch))),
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
            Kind::Native(watch) => watch.read_change(),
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
