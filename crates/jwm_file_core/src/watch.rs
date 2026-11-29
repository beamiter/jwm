use crate::DirectoryHandle;
use rustix::event::{PollFd, PollFlags, poll};
use rustix::fd::{AsFd, AsRawFd, OwnedFd};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, Reader, WatchFlags};
use std::{ffi::OsStr, io, mem::MaybeUninit, os::unix::ffi::OsStrExt};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirectoryChange {
    Unchanged,
    /// At least one change occurred, or the queue overflowed. Re-scan.
    Dirty,
    /// The watched directory moved, was deleted, or became unavailable.
    Invalidated,
}

/// One non-recursive Linux watch anchored to an already-selected directory.
/// Both setup and pumping belong on a worker, not on the GTK thread.
#[derive(Debug)]
pub struct DirectoryWatch(OwnedFd);

impl DirectoryWatch {
    pub fn new(parent: &DirectoryHandle) -> io::Result<Self> {
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
        // The procfs descriptor points to the pinned object even if someone
        // replaces the displayed path before the watch is installed.
        let pinned = format!("/proc/self/fd/{}", parent.fd.as_raw_fd());
        inotify::add_watch(
            &fd,
            pinned.as_str(),
            WatchFlags::ATTRIB
                | WatchFlags::CLOSE_WRITE
                | WatchFlags::CREATE
                | WatchFlags::DELETE
                | WatchFlags::DELETE_SELF
                | WatchFlags::MOVE_SELF
                | WatchFlags::MOVED_FROM
                | WatchFlags::MOVED_TO
                | WatchFlags::ONLYDIR,
        )?;
        Ok(Self(fd))
    }

    /// Wait for changes to one child, or invalidation of the directory itself.
    /// A readable or closed stop stream wins even if inotify was also ready.
    pub fn wait_for_child_change(
        &self,
        stop: &impl AsFd,
        name: &OsStr,
    ) -> io::Result<Option<DirectoryChange>> {
        let mut fds = [
            PollFd::new(stop, PollFlags::IN),
            PollFd::new(&self.0, PollFlags::IN),
        ];
        loop {
            match poll(&mut fds, None) {
                Ok(_) => {}
                Err(rustix::io::Errno::INTR) => continue,
                Err(error) => return Err(error.into()),
            }
            if !fds[0].revents().is_empty() {
                return Ok(None);
            }
            let ready = fds[1].revents();
            if ready.intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL) {
                return Ok(Some(DirectoryChange::Invalidated));
            }
            if ready.contains(PollFlags::IN) {
                let changed = self.read_change_matching(Some(name))?;
                if changed != DirectoryChange::Unchanged {
                    return Ok(Some(changed));
                }
            }
        }
    }

    /// Drain complete read batches and summarize changes, without maintaining
    /// a path delta from untrusted event names. The bound applies between
    /// kernel reads; any unread kernel events remain for the next call.
    pub fn read_change(&self) -> io::Result<DirectoryChange> {
        self.read_change_matching(None)
    }

    fn read_change_matching(&self, name: Option<&OsStr>) -> io::Result<DirectoryChange> {
        let mut buf = [MaybeUninit::uninit(); 4096];
        let mut reader = Reader::new(&self.0, &mut buf);
        let mut change = DirectoryChange::Unchanged;
        let mut seen = 0usize;
        while seen < 256 || !reader.is_buffer_empty() {
            match reader.next() {
                Ok(event) => {
                    seen += 1;
                    let flags = event.events();
                    if flags.intersects(
                        ReadFlags::DELETE_SELF
                            | ReadFlags::MOVE_SELF
                            | ReadFlags::UNMOUNT
                            | ReadFlags::IGNORED,
                    ) {
                        change = DirectoryChange::Invalidated;
                    } else if change == DirectoryChange::Unchanged
                        && (flags.contains(ReadFlags::QUEUE_OVERFLOW)
                            || name.is_none_or(|name| {
                                event.file_name().is_some_and(|event_name| {
                                    event_name.to_bytes() == name.as_bytes()
                                })
                            }))
                    {
                        change = DirectoryChange::Dirty;
                    }
                }
                Err(rustix::io::Errno::WOULDBLOCK) => return Ok(change),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(change)
    }
}

/// Directory-level reconciliation ignores event pathnames. These keys were
/// produced by a completed fd-constrained walk before any events were read.
#[derive(Clone, Debug)]
pub struct WatchedDirectory {
    pub descriptor: i32,
    pub relative: std::path::PathBuf,
    pub identity: crate::FileIdentity,
    pub observed_names: usize,
    pub excluded_mounts: usize,
    pub namespace_changed: bool,
}

pub enum IndexChanges {
    Directories(Vec<WatchedDirectory>),
    Full,
}

pub struct IndexWatchSet {
    fd: OwnedFd,
    directories: std::collections::HashMap<i32, WatchedDirectory>,
    unavailable: bool,
}

impl IndexWatchSet {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            fd: inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?,
            directories: Default::default(),
            unavailable: false,
        })
    }

    /// An OS watch installation failed, independent from the directory read.
    pub fn unavailable(&self) -> bool {
        self.unavailable
    }

    pub(crate) fn arm(
        &mut self,
        directory: rustix::fd::BorrowedFd<'_>,
        relative: &std::path::Path,
        identity: crate::FileIdentity,
    ) -> io::Result<i32> {
        let pinned = format!("/proc/self/fd/{}", directory.as_raw_fd());
        let wd = inotify::add_watch(
            &self.fd,
            pinned.as_str(),
            WatchFlags::CREATE
                | WatchFlags::DELETE
                | WatchFlags::MOVED_FROM
                | WatchFlags::MOVED_TO
                | WatchFlags::ATTRIB
                | WatchFlags::DELETE_SELF
                | WatchFlags::MOVE_SELF
                | WatchFlags::ONLYDIR,
        )
        .inspect_err(|_| self.unavailable = true)?;
        let entry = WatchedDirectory {
            descriptor: wd,
            relative: relative.to_owned(),
            identity,
            observed_names: 0,
            excluded_mounts: 0,
            namespace_changed: false,
        };
        if self.directories.insert(wd, entry).is_some() {
            return Err(io::Error::other(
                "index directory changed while installing watches",
            ));
        }
        Ok(wd)
    }

    pub fn record_counts(&mut self, wd: i32, names: usize, mounts: usize) {
        if let Some(dir) = self.directories.get_mut(&wd) {
            dir.observed_names = names;
            dir.excluded_mounts = mounts;
        }
    }

    pub fn changes(&mut self) -> io::Result<IndexChanges> {
        let mut buf = [MaybeUninit::uninit(); 8192];
        let mut reader = Reader::new(&self.fd, &mut buf);
        let mut seen = std::collections::BTreeMap::new();
        // An event storm must yield to the caller; it may discard this watch
        // set and install a new complete one rather than trust a partial drain.
        for _ in 0..4096 {
            match reader.next() {
                Ok(event) => {
                    if !self.directories.contains_key(&event.wd())
                        || event.events().intersects(
                            ReadFlags::DELETE_SELF
                                | ReadFlags::MOVE_SELF
                                | ReadFlags::UNMOUNT
                                | ReadFlags::IGNORED,
                        )
                    {
                        return Ok(IndexChanges::Full);
                    }
                    let namespace = event.events().intersects(
                        ReadFlags::CREATE
                            | ReadFlags::DELETE
                            | ReadFlags::MOVED_FROM
                            | ReadFlags::MOVED_TO,
                    );
                    *seen.entry(event.wd()).or_insert(false) |= namespace;
                    if seen.len() > 128 {
                        return Ok(IndexChanges::Full);
                    }
                }
                Err(rustix::io::Errno::WOULDBLOCK) => {
                    return Ok(IndexChanges::Directories(
                        seen.iter()
                            .map(|(wd, changed)| {
                                let mut dir = self.directories[wd].clone();
                                dir.namespace_changed = *changed;
                                dir
                            })
                            .collect(),
                    ));
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(IndexChanges::Full)
    }
}
