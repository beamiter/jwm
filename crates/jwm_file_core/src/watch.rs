use crate::{DirectoryHandle, IndexChildKey, index_walk::is_index_basename};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fd::{AsFd, AsRawFd, OwnedFd};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, Reader, WatchFlags};
use std::{
    collections::BTreeSet,
    ffi::{CString, OsStr},
    io,
    mem::MaybeUninit,
    os::unix::ffi::OsStrExt,
    time::Instant,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirectoryChange {
    Unchanged,
    /// At least one change occurred, or the queue overflowed. Re-scan.
    Dirty,
    /// The watched directory moved, was deleted, or became unavailable.
    Invalidated,
}

impl DirectoryChange {
    fn observe(&mut self, flags: ReadFlags, event_name: Option<&OsStr>, target: Option<&OsStr>) {
        if flags.intersects(
            ReadFlags::DELETE_SELF | ReadFlags::MOVE_SELF | ReadFlags::UNMOUNT | ReadFlags::IGNORED,
        ) {
            *self = Self::Invalidated;
        } else if *self == Self::Unchanged
            && (flags.contains(ReadFlags::QUEUE_OVERFLOW)
                // Directory permissions can change access to the selected
                // child without changing either inode or naming the child.
                || (event_name.is_none() && flags.contains(ReadFlags::ATTRIB))
                || target.is_none_or(|target| event_name == Some(target)))
        {
            *self = Self::Dirty;
        }
    }
}

/// One non-recursive Linux watch anchored to an already-selected directory.
/// Both setup and pumping belong on a worker, not on the GTK thread.
#[derive(Debug)]
pub struct DirectoryWatch(OwnedFd);

impl DirectoryWatch {
    pub fn new(parent: &DirectoryHandle) -> io::Result<Self> {
        Self::from_fd(&parent.fd)
    }

    /// Listings also need changes to open files. A Linux mtime-only
    /// update on a read-only descriptor can deliver just IN_MODIFY.
    pub(crate) fn for_listing(parent: &DirectoryHandle) -> io::Result<Self> {
        Self::with_events(&parent.fd, WatchFlags::MODIFY)
    }

    /// Also accepts the read-only directory descriptors held by Trash cursors.
    pub(crate) fn from_fd(parent: &impl AsFd) -> io::Result<Self> {
        Self::with_events(parent, WatchFlags::empty())
    }

    fn with_events(parent: &impl AsFd, extra: WatchFlags) -> io::Result<Self> {
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
        // The procfs descriptor points to the pinned object even if someone
        // replaces the displayed path before the watch is installed.
        let pinned = format!("/proc/self/fd/{}", parent.as_fd().as_raw_fd());
        inotify::add_watch(
            &fd,
            pinned.as_str(),
            extra
                | WatchFlags::ATTRIB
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
        self.wait_for_child_change_until(stop, name, None)
    }

    /// As above, but return `Some(Unchanged)` at the deadline so callers can
    /// revalidate ancestors that a watch on a single inode cannot observe.
    pub fn wait_for_child_change_until(
        &self,
        stop: &impl AsFd,
        name: &OsStr,
        deadline: Option<Instant>,
    ) -> io::Result<Option<DirectoryChange>> {
        let mut fds = [
            PollFd::new(stop, PollFlags::IN),
            PollFd::new(&self.0, PollFlags::IN),
        ];
        loop {
            let timeout = deadline
                .map(|end| Timespec::try_from(end.saturating_duration_since(Instant::now())))
                .transpose()
                .map_err(io::Error::other)?;
            match poll(&mut fds, timeout.as_ref()) {
                Ok(0) => return Ok(Some(DirectoryChange::Unchanged)),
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
                if changed != DirectoryChange::Unchanged
                    || deadline.is_some_and(|end| Instant::now() >= end)
                {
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
        self.read_batch(name).map(|(change, _)| change)
    }

    /// Only batches made entirely of IN_MODIFY can be delayed. A close,
    /// namespace change, overflow or invalidation must reach the consumer.
    pub(crate) fn read_listing_change(&self) -> io::Result<(DirectoryChange, bool)> {
        self.read_batch(None)
    }

    fn read_batch(&self, name: Option<&OsStr>) -> io::Result<(DirectoryChange, bool)> {
        let mut buf = [MaybeUninit::uninit(); 4096];
        let mut reader = Reader::new(&self.0, &mut buf);
        let mut change = DirectoryChange::Unchanged;
        let mut only_modify = true;
        let mut seen = 0usize;
        while seen < 256 || !reader.is_buffer_empty() {
            match reader.next() {
                Ok(event) => {
                    seen += 1;
                    only_modify &= event.events() == ReadFlags::MODIFY;
                    change.observe(
                        event.events(),
                        event
                            .file_name()
                            .map(|name| OsStr::from_bytes(name.to_bytes())),
                        name,
                    );
                }
                Err(rustix::io::Errno::INTR) => continue,
                Err(rustix::io::Errno::WOULDBLOCK) => break,
                Err(error) => return Err(error.into()),
            }
        }
        Ok((change, seen != 0 && only_modify))
    }
}

/// The directory itself was identified by a constrained walk. Only the
/// metadata watcher uses event basenames, and always reopens them under the
/// same witnessed directory before updating the index.
#[derive(Clone, Debug)]
pub struct WatchedDirectory {
    pub descriptor: i32,
    pub relative: std::path::PathBuf,
    pub identity: crate::FileIdentity,
    pub observed_names: usize,
    pub excluded_mounts: usize,
    pub namespace_changed: bool,
    pub(crate) metadata_names: Option<BTreeSet<CString>>,
}

impl WatchedDirectory {
    /// A subset of existing rows, not a replacement for the child inventory.
    pub fn metadata_only(&self) -> bool {
        self.metadata_names.is_some()
    }
}

pub enum IndexChanges {
    Directories(Vec<WatchedDirectory>),
    Full,
}

#[derive(Debug, Eq, PartialEq)]
pub enum IndexContentChanges {
    /// File basenames to observe again under the witnessed directory.
    Files(Vec<IndexChildKey>),
    /// The watch set must be replaced by a complete reconciled walk.
    Full,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IndexWatchMode {
    Names,
    Metadata,
    Content,
    Invalidated,
}

const CONTENT_CHILD_EVENTS: ReadFlags = ReadFlags::MODIFY
    .union(ReadFlags::CLOSE_WRITE)
    .union(ReadFlags::ATTRIB)
    .union(ReadFlags::CREATE)
    .union(ReadFlags::DELETE)
    .union(ReadFlags::MOVED_FROM)
    .union(ReadFlags::MOVED_TO);
const CONTENT_INVALIDATION: ReadFlags = ReadFlags::ISDIR
    .union(ReadFlags::QUEUE_OVERFLOW)
    .union(ReadFlags::DELETE_SELF)
    .union(ReadFlags::MOVE_SELF)
    .union(ReadFlags::UNMOUNT)
    .union(ReadFlags::IGNORED);
const MAX_DIRTY_DIRECTORIES: usize = 128;
const MAX_INDEX_EVENTS: usize = 4096;
const CONTENT_MAX_FILES: usize = 128;

pub struct IndexWatchSet {
    fd: OwnedFd,
    directories: std::collections::HashMap<i32, WatchedDirectory>,
    unavailable: bool,
    mode: IndexWatchMode,
    pending_timestamps: Vec<i32>,
}

impl IndexWatchSet {
    pub fn new() -> io::Result<Self> {
        Self::with_mode(IndexWatchMode::Names)
    }

    /// Track filename, size and timestamp changes. Pure writes are coalesced
    /// into per-directory hints and do not require a complete directory read.
    pub fn new_metadata() -> io::Result<Self> {
        Self::with_mode(IndexWatchMode::Metadata)
    }

    /// Opt in to per-file dirty hints, including in-place writes. Arm during
    /// `visit_watched_local_index` and reconcile with `content_changes`.
    pub fn new_content() -> io::Result<Self> {
        Self::with_mode(IndexWatchMode::Content)
    }

    fn with_mode(mode: IndexWatchMode) -> io::Result<Self> {
        Ok(Self {
            fd: inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?,
            directories: Default::default(),
            unavailable: false,
            mode,
            pending_timestamps: Vec::new(),
        })
    }

    /// An OS watch installation failed, independent from the directory read.
    pub fn unavailable(&self) -> bool {
        self.unavailable
    }

    pub(crate) fn begin_index_walk(&mut self) -> bool {
        if self.mode == IndexWatchMode::Names
            || (matches!(
                self.mode,
                IndexWatchMode::Content | IndexWatchMode::Metadata
            ) && self.directories.is_empty())
        {
            return true;
        }
        self.invalidate_hints();
        false
    }

    pub(crate) fn invalidate_hints(&mut self) {
        if self.mode != IndexWatchMode::Names {
            self.mode = IndexWatchMode::Invalidated;
        }
    }

    pub(crate) fn arm(
        &mut self,
        directory: rustix::fd::BorrowedFd<'_>,
        relative: &std::path::Path,
        identity: crate::FileIdentity,
    ) -> io::Result<i32> {
        let pinned = format!("/proc/self/fd/{}", directory.as_raw_fd());
        let content = match self.mode {
            IndexWatchMode::Names => WatchFlags::empty(),
            _ => WatchFlags::MODIFY | WatchFlags::CLOSE_WRITE,
        };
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
                | WatchFlags::ONLYDIR
                | content,
        )
        .inspect_err(|_| self.unavailable = true)?;
        let entry = WatchedDirectory {
            descriptor: wd,
            relative: relative.to_owned(),
            identity,
            observed_names: 0,
            excluded_mounts: 0,
            namespace_changed: false,
            metadata_names: (self.mode == IndexWatchMode::Metadata).then(BTreeSet::new),
        };
        if self.directories.insert(wd, entry).is_some() {
            self.invalidate_hints();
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

    pub(crate) fn refresh_timestamp(&mut self, wd: i32) {
        if self.mode == IndexWatchMode::Metadata {
            if self.pending_timestamps.len() < MAX_DIRTY_DIRECTORIES {
                self.pending_timestamps.push(wd);
            } else {
                self.invalidate_hints();
            }
        }
    }

    pub fn changes(&mut self) -> io::Result<IndexChanges> {
        if !matches!(self.mode, IndexWatchMode::Names | IndexWatchMode::Metadata) {
            self.mode = IndexWatchMode::Invalidated;
            return Ok(IndexChanges::Full);
        }
        let mut buf = [MaybeUninit::uninit(); 8192];
        let mut reader = Reader::new(&self.fd, &mut buf);
        let mut seen = std::collections::BTreeMap::new();
        for wd in self.pending_timestamps.drain(..) {
            seen.insert(wd, self.directories[&wd].clone());
        }
        // An event storm must yield to the caller; it may discard this watch
        // set and install a new complete one rather than trust a partial drain.
        for _ in 0..MAX_INDEX_EVENTS {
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
                    let dir = seen
                        .entry(event.wd())
                        .or_insert_with(|| self.directories[&event.wd()].clone());
                    dir.namespace_changed |= namespace;
                    if let Some(names) = &mut dir.metadata_names {
                        // A namespace change, a directory permission change or
                        // too many hints requires the existing whole-parent delta.
                        if !namespace
                            && let Some(name) = event.file_name()
                            && is_index_basename(name.to_bytes())
                        {
                            names.insert(name.to_owned());
                            if names.len() > CONTENT_MAX_FILES {
                                dir.metadata_names = None;
                            }
                        } else {
                            dir.metadata_names = None;
                        }
                    }
                    if seen.len() > MAX_DIRTY_DIRECTORIES {
                        return Ok(IndexChanges::Full);
                    }
                }
                Err(rustix::io::Errno::WOULDBLOCK) => {
                    return Ok(IndexChanges::Directories(seen.into_values().collect()));
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(IndexChanges::Full)
    }

    /// Drain a bounded set of content changes. A full reconciliation stays
    /// required even if later calls find no events. Name-only watches require
    /// full content reconciliation.
    pub fn content_changes(&mut self) -> io::Result<IndexContentChanges> {
        if self.mode != IndexWatchMode::Content {
            return Ok(IndexContentChanges::Full);
        }
        let changes = if self.unavailable || self.directories.is_empty() {
            IndexContentChanges::Full
        } else {
            self.read_content_changes()
        };
        if matches!(changes, IndexContentChanges::Full) {
            self.invalidate_hints();
        }
        Ok(changes)
    }

    fn read_content_changes(&self) -> IndexContentChanges {
        let mut buf = [MaybeUninit::uninit(); 8192];
        let mut reader = Reader::new(&self.fd, &mut buf);
        let mut seen = BTreeSet::new();
        for _ in 0..MAX_INDEX_EVENTS {
            match reader.next() {
                Ok(event) => {
                    let flags = event.events();
                    let name = event.file_name().map(|name| name.to_bytes());
                    let Some(name) = name.filter(|name| is_index_basename(name)) else {
                        return IndexContentChanges::Full;
                    };
                    if flags.intersects(CONTENT_INVALIDATION)
                        || !flags.intersects(CONTENT_CHILD_EVENTS)
                        || !self.directories.contains_key(&event.wd())
                    {
                        return IndexContentChanges::Full;
                    }
                    seen.insert((event.wd(), OsStr::from_bytes(name).to_owned()));
                    if seen.len() > CONTENT_MAX_FILES {
                        return IndexContentChanges::Full;
                    }
                }
                Err(rustix::io::Errno::INTR) => continue,
                Err(rustix::io::Errno::WOULDBLOCK) => {
                    return IndexContentChanges::Files(
                        seen.into_iter()
                            .map(|(wd, name)| {
                                let dir = &self.directories[&wd];
                                IndexChildKey {
                                    directory: dir.relative.clone(),
                                    directory_identity: dir.identity,
                                    name,
                                }
                            })
                            .collect(),
                    );
                }
                Err(_) => return IndexContentChanges::Full,
            }
        }
        IndexContentChanges::Full
    }
}

#[cfg(test)]
mod child_watch_tests {
    use super::*;
    use std::{fs, os::unix::net::UnixStream};

    #[test]
    fn directory_permission_changes_refresh_the_selected_child() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("jwm-watch-chmod-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let name = OsStr::new("bookmarks");
        fs::write(dir.join(name), b"file:///folder").unwrap();
        let watch = DirectoryWatch::new(&DirectoryHandle::open(&dir).unwrap()).unwrap();
        // Lose and regain search permission without moving the directory or
        // writing the file. Both events have the directory's wd and no name.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o600)).unwrap();
        let denied = watch.read_change_matching(Some(name)).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let restored = watch.read_change_matching(Some(name)).unwrap();
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(denied, DirectoryChange::Dirty);
        assert_eq!(restored, DirectoryChange::Dirty);
    }

    #[test]
    fn overflow_without_a_name_rescans_and_never_masks_invalidation() {
        let target = Some(OsStr::new("bookmarks"));
        let mut change = DirectoryChange::Unchanged;
        change.observe(ReadFlags::CLOSE_WRITE, Some(OsStr::new("other")), target);
        assert_eq!(change, DirectoryChange::Unchanged);
        change.observe(ReadFlags::QUEUE_OVERFLOW, None, target);
        assert_eq!(change, DirectoryChange::Dirty);
        for flags in [
            ReadFlags::MOVE_SELF,
            ReadFlags::DELETE_SELF,
            ReadFlags::UNMOUNT,
            ReadFlags::IGNORED,
        ] {
            let mut batch = change;
            batch.observe(flags, None, target);
            batch.observe(ReadFlags::QUEUE_OVERFLOW, None, target);
            batch.observe(ReadFlags::CREATE, target, target);
            assert_eq!(batch, DirectoryChange::Invalidated);
        }
    }

    #[test]
    fn unrelated_child_respects_deadline_and_stop_wins_over_queued_change() {
        let root = std::env::temp_dir().join(format!("jwm-child-watch-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let watch = DirectoryWatch::new(&DirectoryHandle::open(&root).unwrap()).unwrap();
        let target = OsStr::new("bookmarks");
        let (stop, peer) = UnixStream::pair().unwrap();
        fs::write(root.join("other"), b"unrelated").unwrap();
        assert_eq!(
            watch
                .wait_for_child_change_until(&stop, target, Some(Instant::now()))
                .unwrap(),
            Some(DirectoryChange::Unchanged)
        );
        fs::write(root.join(target), b"new").unwrap();
        drop(peer);
        assert_eq!(watch.wait_for_child_change(&stop, target).unwrap(), None);
        assert_eq!(
            watch.read_change_matching(Some(target)).unwrap(),
            DirectoryChange::Dirty
        );
        fs::remove_dir_all(root).unwrap();
    }
}
