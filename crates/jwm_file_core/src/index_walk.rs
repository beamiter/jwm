//! Read-only, locally scoped directory walk for an explicitly selected index root.
use crate::{Cancellation, DirectoryHandle, FileIdentity, FileKind, ListError};
use rustix::fd::{BorrowedFd, OwnedFd};
use rustix::fs::{self, Dir, FileType, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;
use std::{
    collections::{BTreeSet, VecDeque},
    ffi::{CString, OsStr},
    io,
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
    time::SystemTime,
};

mod child;
pub(crate) use child::is_index_basename;
pub use child::{IndexChildKey, IndexChildState, observe_index_child};

const MAX_ENTRIES: usize = 160_000;
const MAX_DIRS: usize = 16_384;
const MAX_DEPTH: usize = 48;
const MAX_PATH: usize = 4_096;
const WITHIN_ROOT: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_XDEV);

#[derive(Clone, Copy, Debug)]
pub struct WalkOptions {
    pub entries: usize,
    pub directories: usize,
    pub depth: usize,
    pub show_hidden: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WalkSummary {
    /// The pinned directory's own timestamp for non-recursive refreshes.
    pub directory_modified: Option<SystemTime>,
    pub observed_names: usize,
    pub read_directories: usize,
    pub skipped: usize,
    /// Mount boundaries intentionally outside the selected root's search scope.
    pub excluded_mounts: usize,
    pub incomplete: bool,
    /// An entry, directory or depth cap prevented a complete walk.
    pub limit_reached: bool,
    /// A failure or work limit prevented a complete traversal inside the chosen depth.
    pub incomplete_within_depth: bool,
}

impl WalkSummary {
    fn note_incomplete(&mut self) {
        self.incomplete = true;
        self.incomplete_within_depth = true;
    }
}

#[derive(Clone, Copy, Debug)]
pub struct IndexEntry<'a> {
    pub relative: &'a Path,
    pub kind: FileKind,
    pub identity: FileIdentity,
    pub parent_identity: FileIdentity,
    pub bytes: Option<u64>,
    pub modified: Option<SystemTime>,
}

fn identity(stat: &fs::Stat) -> FileIdentity {
    FileIdentity {
        device: stat.st_dev,
        inode: stat.st_ino,
    }
}

fn kind(stat: &fs::Stat) -> FileKind {
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => FileKind::Directory,
        FileType::RegularFile => FileKind::Regular,
        FileType::Symlink => FileKind::Symlink,
        _ => FileKind::Other,
    }
}

fn invalid(root: &Path, details: &str) -> ListError {
    ListError::ReadDirectory {
        path: root.to_path_buf(),
        source: io::Error::new(io::ErrorKind::InvalidInput, details),
    }
}

/// Scan only beneath an explicit, absolute, non-symlink directory matching
/// the caller's observation. Visit own-mount names; never enter another mount
/// or a symlink, never open regular file contents, and never write anything.
/// An excluded nested mount is not an incomplete read of eligible names.
/// Call on a worker. Visitors see a provisional prefix: an incomplete result
/// or error must not be treated as a complete durable index.
pub fn visit_local_index(
    displayed_root: &Path,
    expected_root: FileIdentity,
    options: WalkOptions,
    cancel: &Cancellation,
    visit: impl FnMut(IndexEntry<'_>),
) -> Result<WalkSummary, ListError> {
    visit_local_index_with_open(
        displayed_root,
        expected_root,
        options,
        cancel,
        open_entry,
        visit,
    )
}

/// Browse shallow folders first so one deep subtree cannot crowd out
/// sibling projects. Observe creation times from the pinned regular files
/// without opening their contents. As with `visit_local_index`, observations
/// are provisional and must be revalidated before opening a file.
pub fn visit_local_index_for_browse(
    root: &Path,
    identity: FileIdentity,
    options: WalkOptions,
    cancel: &Cancellation,
    visit: impl FnMut(IndexEntry<'_>, Option<SystemTime>),
) -> Result<WalkSummary, ListError> {
    walk_from(
        (root, identity),
        options,
        cancel,
        Start::Browse,
        open_entry,
        visit,
    )
}

fn birth_time(fd: BorrowedFd<'_>) -> Option<SystemTime> {
    let stat = fs::statx(fd, "", fs::AtFlags::EMPTY_PATH, fs::StatxFlags::BTIME).ok()?;
    if stat.stx_mask & fs::StatxFlags::BTIME.bits() == 0 {
        return None;
    }
    crate::local::timestamp(stat.stx_btime.tv_sec, stat.stx_btime.tv_nsec)
}

fn open_entry(parent: BorrowedFd<'_>, name: &std::ffi::CStr) -> Result<OwnedFd, Errno> {
    // PATH obtains metadata without opening contents; NOFOLLOW describes a
    // trailing symlink itself. NO_XDEV also catches same-device bind mounts.
    fs::openat2(
        parent,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        WITHIN_ROOT,
    )
}

/// Recheck a search observation without opening file contents. Run on a worker.
/// This is a point-in-time check, not permission to open the path later.
pub fn validate_indexed_regular(
    displayed_root: &Path,
    expected_root: FileIdentity,
    relative: &Path,
    expected_parent: FileIdentity,
    expected_item: FileIdentity,
    cancel: &Cancellation,
) -> Result<(), ListError> {
    validate_indexed_entry(
        displayed_root,
        expected_root,
        relative,
        expected_parent,
        expected_item,
        FileKind::Regular,
        cancel,
    )
}

/// Recheck an ordinary file or directory against its indexed identity and kind.
/// Every component stays within the selected root and its mount. Invoke on a
/// worker. The observation is revalidated before a later reveal as well.
pub fn validate_indexed_entry(
    displayed_root: &Path,
    expected_root: FileIdentity,
    relative: &Path,
    expected_parent: FileIdentity,
    expected_item: FileIdentity,
    expected_kind: FileKind,
    cancel: &Cancellation,
) -> Result<(), ListError> {
    let open = || {
        open_indexed_parent(
            displayed_root,
            expected_root,
            relative,
            expected_parent,
            expected_item,
            expected_kind,
            cancel,
        )
    };
    open()?;
    open()?;
    cancel.check()
}

/// Return the same constrained parent handle used to verify the leaf.
pub(crate) fn open_indexed_parent(
    displayed_root: &Path,
    expected_root: FileIdentity,
    relative: &Path,
    expected_parent: FileIdentity,
    expected_item: FileIdentity,
    expected_kind: FileKind,
    cancel: &Cancellation,
) -> Result<DirectoryHandle, ListError> {
    open_indexed_pair(
        displayed_root,
        expected_root,
        relative,
        expected_parent,
        expected_item,
        expected_kind,
        cancel,
    )
    .map(|(parent, _)| parent)
}

/// Keep the exact metadata-only leaf FD across a subsequent content read.
pub(crate) fn open_indexed_pair(
    displayed_root: &Path,
    expected_root: FileIdentity,
    relative: &Path,
    expected_parent: FileIdentity,
    expected_item: FileIdentity,
    expected_kind: FileKind,
    cancel: &Cancellation,
) -> Result<(DirectoryHandle, OwnedFd), ListError> {
    if !matches!(expected_kind, FileKind::Regular | FileKind::Directory)
        || !displayed_root.is_absolute()
        || relative.as_os_str().is_empty()
        || relative.as_os_str().len() > MAX_PATH
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(invalid(displayed_root, "invalid indexed relative path"));
    }
    let failure = |source| ListError::ReadDirectory {
        path: displayed_root.to_path_buf(),
        source,
    };
    let stale = || failure(Errno::STALE.into());
    let verify_root = || {
        let root = DirectoryHandle::open_without_symlinks(displayed_root).map_err(failure)?;
        if root.identity() != expected_root {
            return Err(stale());
        }
        Ok(root)
    };
    cancel.check()?;
    let root = verify_root()?;
    let parent_path = relative.parent().unwrap_or(Path::new(""));
    let parent_token = if parent_path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent_path
    };
    let parent_flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let open_parent = |root: &DirectoryHandle| {
        let fd = fs::openat2(
            &root.fd,
            parent_token,
            parent_flags,
            Mode::empty(),
            WITHIN_ROOT,
        )
        .map_err(|err| failure(err.into()))?;
        let info = fs::fstat(&fd).map_err(|err| failure(err.into()))?;
        if identity(&info) != expected_parent {
            return Err(stale());
        }
        Ok(fd)
    };
    let verify_leaf = |parent: &OwnedFd| {
        let name = relative.file_name().ok_or_else(stale)?;
        let fd = fs::openat2(
            parent,
            name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
            WITHIN_ROOT,
        )
        .map_err(|err| failure(err.into()))?;
        let info = fs::fstat(&fd).map_err(|err| failure(err.into()))?;
        if identity(&info) != expected_item || kind(&info) != expected_kind {
            return Err(stale());
        }
        Ok(fd)
    };
    let fd = open_parent(&root)?;
    let leaf = verify_leaf(&fd)?;
    cancel.check()?;
    Ok((
        DirectoryHandle::from_directory_fd(fd).map_err(failure)?,
        leaf,
    ))
}

fn visit_local_index_with_open(
    displayed_root: &Path,
    expected_root: FileIdentity,
    options: WalkOptions,
    cancel: &Cancellation,
    open: impl FnMut(BorrowedFd<'_>, &std::ffi::CStr) -> Result<OwnedFd, Errno>,
    mut visit: impl FnMut(IndexEntry<'_>),
) -> Result<WalkSummary, ListError> {
    walk_from(
        (displayed_root, expected_root),
        options,
        cancel,
        Start::Root(None),
        open,
        |entry, _| visit(entry),
    )
}

enum Start<'a> {
    Browse,
    Root(Option<&'a mut crate::IndexWatchSet>),
    Children(&'a Path, FileIdentity, Option<&'a BTreeSet<CString>>),
}

/// Install a single inotify instance's directory watches before reading the
/// corresponding directories. Callers drain changes before serving the index.
pub fn visit_watched_local_index(
    root: &Path,
    identity: FileIdentity,
    options: WalkOptions,
    cancel: &Cancellation,
    watch: &mut crate::IndexWatchSet,
    mut visit: impl FnMut(IndexEntry<'_>),
) -> Result<WalkSummary, ListError> {
    if !watch.begin_index_walk() {
        return Err(invalid(root, "expected a fresh index watch set"));
    }
    let result = walk_from(
        (root, identity),
        options,
        cancel,
        Start::Root(Some(&mut *watch)),
        open_entry,
        |entry, _| visit(entry),
    );
    if !result.as_ref().is_ok_and(|summary| !summary.incomplete) {
        watch.invalidate_hints();
    }
    result
}

/// Enumerate only a dirty directory's immediate children, retaining the full
/// walk's raw-key, root, mount, and ancestry constraints and counting rules.
pub fn visit_index_children(
    root: &Path,
    identity: FileIdentity,
    directory: (&Path, FileIdentity),
    options: WalkOptions,
    cancel: &Cancellation,
    mut visit: impl FnMut(IndexEntry<'_>),
) -> Result<WalkSummary, ListError> {
    walk_from(
        (root, identity),
        options,
        cancel,
        Start::Children(directory.0, directory.1, None),
        open_entry,
        |entry, _| visit(entry),
    )
}

impl crate::WatchedDirectory {
    /// On metadata-only notifications, recheck just the named children using
    /// the same pinned ancestry and leaf lookup as a directory rescan.
    pub fn visit_changes(
        &self,
        root: &Path,
        identity: FileIdentity,
        options: WalkOptions,
        cancel: &Cancellation,
        mut visit: impl FnMut(IndexEntry<'_>),
    ) -> Result<WalkSummary, ListError> {
        walk_from(
            (root, identity),
            options,
            cancel,
            Start::Children(&self.relative, self.identity, self.metadata_names.as_ref()),
            open_entry,
            |entry, _| visit(entry),
        )
    }
}

/// Check that an idle cached index still belongs to the displayed root.
pub fn check_index_root(root: &Path, identity: FileIdentity) -> Result<(), ListError> {
    if !root.is_absolute()
        || DirectoryHandle::open_without_symlinks(root)
            .map_err(|source| ListError::ReadDirectory {
                path: root.to_owned(),
                source,
            })?
            .identity()
            != identity
    {
        return Err(invalid(root, "local index root changed"));
    }
    Ok(())
}

fn walk_from(
    (displayed_root, expected_root): (&Path, FileIdentity),
    options: WalkOptions,
    cancel: &Cancellation,
    mut start: Start<'_>,
    mut open: impl FnMut(BorrowedFd<'_>, &std::ffi::CStr) -> Result<OwnedFd, Errno>,
    mut visit: impl FnMut(IndexEntry<'_>, Option<SystemTime>),
) -> Result<WalkSummary, ListError> {
    use rustix::fd::AsFd;
    if !displayed_root.is_absolute()
        || !(1..=MAX_ENTRIES).contains(&options.entries)
        || !(1..=MAX_DIRS).contains(&options.directories)
        || options.depth > MAX_DEPTH
    {
        return Err(invalid(
            displayed_root,
            "invalid local index root or budget",
        ));
    }
    let root_error = |source| ListError::ReadDirectory {
        path: displayed_root.to_path_buf(),
        source,
    };
    cancel.check()?;
    let root = DirectoryHandle::open_without_symlinks(displayed_root).map_err(root_error)?;
    if root.identity() != expected_root {
        return Err(invalid(displayed_root, "local index root changed"));
    }
    let mut summary = WalkSummary::default();
    let browse = matches!(start, Start::Browse);
    let recursive = matches!(start, Start::Root(_) | Start::Browse);
    let initial = match &start {
        Start::Root(_) | Start::Browse => (PathBuf::new(), expected_root, 0usize, None),
        Start::Children(path, id, _) => {
            if path
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
            {
                return Err(invalid(displayed_root, "invalid dirty index directory"));
            }
            (path.to_path_buf(), *id, 0usize, None)
        }
    };
    let mut pending = VecDeque::from([initial]);
    'walk: while let Some((relative, expected_dir, depth, expected_modified)) = pending.pop_front()
    {
        cancel.check()?;
        let token = if relative.as_os_str().is_empty() {
            OsStr::new(".")
        } else {
            relative.as_os_str()
        };
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let dir = (|| {
            let fd = fs::openat2(&root.fd, token, flags, Mode::empty(), WITHIN_ROOT)?;
            if identity(&fs::fstat(&fd)?) != expected_dir {
                return Err(rustix::io::Errno::STALE);
            }
            let reader = Dir::read_from(&fd)?;
            Ok::<_, rustix::io::Errno>((fd, reader))
        })();
        let (fd, mut directory) = match dir {
            Ok(dir) => dir,
            Err(error) if depth == 0 => return Err(root_error(error.into())),
            Err(_) => {
                summary.note_incomplete();
                summary.skipped += 1;
                continue;
            }
        };
        let before = summary;
        let wd = match &mut start {
            Start::Root(Some(watch)) => Some(
                watch
                    .arm(fd.as_fd(), &relative, expected_dir)
                    .map_err(root_error)?,
            ),
            _ => None,
        };
        summary.read_directories += 1;
        let mut hints = match &start {
            Start::Children(_, _, Some(names)) => Some(names.iter()),
            _ => None,
        };
        loop {
            cancel.check()?;
            let listed;
            let name = if let Some(names) = &mut hints {
                let Some(name) = names.next() else { break };
                name.as_c_str()
            } else {
                listed = match directory.next() {
                    Some(Ok(entry)) => entry,
                    None => break,
                    Some(Err(_)) => {
                        summary.note_incomplete();
                        summary.skipped += 1;
                        break; // bounded even if an underlying readdir repeats an error
                    }
                };
                listed.file_name()
            };
            let raw = name.to_bytes();
            if raw == b"." || raw == b".." {
                continue;
            }
            if summary.observed_names >= options.entries {
                summary.limit_reached = true;
                summary.note_incomplete();
                break 'walk;
            }
            summary.observed_names += 1;
            if !options.show_hidden && raw.starts_with(b".") {
                continue;
            }
            let path = relative.join(OsStr::from_bytes(raw));
            if path.as_os_str().len() > MAX_PATH {
                summary.note_incomplete();
                summary.skipped += 1;
                continue;
            }
            let candidate = match open(fd.as_fd(), name) {
                Ok(candidate) => candidate,
                // This lookup is a single basename from readdir or inotify,
                // excluding dot and dot-dot. EXDEV here is a mount boundary,
                // never a reason to ignore failures reopening queued branches.
                Err(Errno::XDEV) => {
                    summary.excluded_mounts += 1;
                    continue;
                }
                Err(_) => {
                    summary.note_incomplete();
                    summary.skipped += 1;
                    continue;
                }
            };
            let Ok(stat) = fs::fstat(&candidate) else {
                summary.note_incomplete();
                summary.skipped += 1;
                continue;
            };
            let id = identity(&stat);
            if id.device != expected_root.device {
                summary.note_incomplete();
                summary.skipped += 1;
                continue;
            }
            let file_kind = kind(&stat);
            let modified = crate::local::timestamp(stat.st_mtime, stat.st_mtime_nsec);
            let created = if browse && file_kind == FileKind::Regular {
                if fs::accessat(
                    &fd,
                    name,
                    fs::Access::READ_OK,
                    fs::AtFlags::EACCESS | fs::AtFlags::SYMLINK_NOFOLLOW,
                )
                .is_err()
                {
                    summary.note_incomplete();
                    summary.skipped += 1;
                    continue;
                }
                birth_time(candidate.as_fd())
            } else {
                None
            };
            visit(
                IndexEntry {
                    relative: &path,
                    kind: file_kind,
                    identity: id,
                    parent_identity: expected_dir,
                    bytes: if file_kind == FileKind::Regular {
                        u64::try_from(stat.st_size).ok()
                    } else {
                        None
                    },
                    modified,
                },
                created,
            );
            if recursive && file_kind == FileKind::Directory {
                if depth >= options.depth {
                    summary.limit_reached = true;
                    summary.incomplete = true;
                    summary.skipped += 1;
                } else if summary.read_directories + pending.len() >= options.directories {
                    summary.limit_reached = true;
                    summary.note_incomplete();
                    summary.skipped += 1;
                } else {
                    let child = (path, id, depth + 1, modified);
                    if browse {
                        pending.push_back(child);
                    } else {
                        pending.push_front(child);
                    }
                }
            }
        }
        if let (Some(wd), Start::Root(Some(watch))) = (wd, &mut start) {
            watch.record_counts(
                wd,
                summary.observed_names - before.observed_names,
                summary.excluded_mounts - before.excluded_mounts,
            );
        }
        let still_here = fs::openat2(
            &root.fd,
            token,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            WITHIN_ROOT,
        )
        .and_then(|fd| fs::fstat(&fd))
        .is_ok_and(|stat| {
            let modified = crate::local::timestamp(stat.st_mtime, stat.st_mtime_nsec);
            if !recursive {
                summary.directory_modified = modified;
            } else if depth > 0
                && modified != expected_modified
                && let (Some(wd), Start::Root(Some(watch))) = (wd, &mut start)
            {
                // A child could have been created between the observation in
                // its parent and installing this directory's own watch.
                watch.refresh_timestamp(wd);
            }
            identity(&stat) == expected_dir
        });
        if !still_here {
            summary.note_incomplete();
            summary.skipped += 1;
        }
    }
    cancel.check()?;
    if DirectoryHandle::open_without_symlinks(displayed_root)
        .map_err(root_error)?
        .identity()
        != expected_root
    {
        return Err(invalid(
            displayed_root,
            "local index root changed during scan",
        ));
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IndexChanges, IndexContentChanges, IndexWatchSet};
    use std::{io::Write, os::unix::fs::symlink};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let n = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let directory =
                std::env::temp_dir().join(format!("jwm-index-walk-{}-{n}", std::process::id()));
            std::fs::create_dir(&directory).unwrap();
            Self(directory)
        }

        fn id(&self) -> FileIdentity {
            DirectoryHandle::open_without_symlinks(&self.0)
                .unwrap()
                .identity()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn options() -> WalkOptions {
        WalkOptions {
            entries: 50,
            directories: 10,
            depth: 4,
            show_hidden: false,
        }
    }

    fn armed(root: &Fixture, mut watch: IndexWatchSet) -> IndexWatchSet {
        let summary = visit_watched_local_index(
            &root.0,
            root.id(),
            options(),
            &Cancellation::default(),
            &mut watch,
            |_| {},
        )
        .unwrap();
        assert!(!summary.incomplete);
        watch
    }

    fn child_key(root: &Fixture, directory: &str, name: &OsStr) -> IndexChildKey {
        IndexChildKey {
            directory: PathBuf::from(directory),
            directory_identity: DirectoryHandle::open(&root.0.join(directory))
                .unwrap()
                .identity(),
            name: name.to_owned(),
        }
    }

    #[test]
    fn initial_walk_catches_directory_time_changes_before_child_watch_installation() {
        let root = Fixture::new();
        let sub = root.0.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::File::open(&sub)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        let mut watch = IndexWatchSet::new_metadata().unwrap();
        let cancel = Cancellation::default();
        let summary = visit_watched_local_index(
            &root.0,
            root.id(),
            options(),
            &cancel,
            &mut watch,
            |entry| {
                if entry.relative == Path::new("sub") {
                    std::fs::write(sub.join("created"), b"new").unwrap();
                }
            },
        )
        .unwrap();
        assert!(!summary.incomplete);
        assert_eq!(summary.observed_names, 2);
        let IndexChanges::Directories(dirs) = watch.changes().unwrap() else {
            panic!("a timestamp change alone should not rebuild the tree");
        };
        let dir = dirs
            .iter()
            .find(|dir| dir.relative == Path::new("sub"))
            .unwrap();
        assert!(dir.metadata_only());
        let delta = dir
            .visit_changes(&root.0, root.id(), options(), &cancel, |_| {
                panic!("unexpected child re-read")
            })
            .unwrap();
        assert_eq!(
            delta.directory_modified,
            std::fs::metadata(sub).unwrap().modified().ok()
        );
        assert!(
            matches!(watch.changes().unwrap(), IndexChanges::Directories(dirs) if dirs.is_empty())
        );
    }

    #[test]
    fn content_index_watch_reconciles_exact_raw_names_and_in_place_writes() {
        use std::os::unix::fs::PermissionsExt;

        let root = Fixture::new();
        std::fs::create_dir(root.0.join("old")).unwrap();
        std::fs::create_dir(root.0.join("new")).unwrap();
        let name = OsStr::from_bytes(b"edited-%20-\x80.md");
        let new_name = OsStr::from_bytes(b"edited-%20-\x81.md");
        let before = child_key(&root, "old", name);
        let after = child_key(&root, "new", new_name);
        let from = root.0.join(&before.directory).join(name);
        let to = root.0.join(&after.directory).join(new_name);
        std::fs::write(&from, "original").unwrap();
        let mut content = armed(&root, IndexWatchSet::new_content().unwrap());
        let mut ordinary = armed(&root, IndexWatchSet::new().unwrap());
        let mut metadata = armed(&root, IndexWatchSet::new_metadata().unwrap());
        let cancel = Cancellation::default();
        let observe =
            |key: &IndexChildKey| observe_index_child(&root.0, root.id(), key, &cancel).unwrap();
        let first = observe(&before);
        assert!(matches!(
            first,
            IndexChildState::Present {
                kind: FileKind::Regular,
                ..
            }
        ));
        assert_eq!(
            content.content_changes().unwrap(),
            IndexContentChanges::Files(vec![])
        );

        let mut writer = std::fs::OpenOptions::new()
            .append(true)
            .open(&from)
            .unwrap();
        writer.write_all(b" modified").unwrap();
        // The first event arrives before close. A later write and close are
        // coalesced by raw key, without permanently suppressing that key.
        assert_eq!(
            content.content_changes().unwrap(),
            IndexContentChanges::Files(vec![before.clone()])
        );
        writer.write_all(b" again").unwrap();
        drop(writer);
        assert_eq!(
            content.content_changes().unwrap(),
            IndexContentChanges::Files(vec![before.clone()])
        );
        assert!(matches!(
            ordinary.changes().unwrap(),
            IndexChanges::Directories(dirs) if dirs.is_empty()
        ));
        let IndexChanges::Directories(dirs) = metadata.changes().unwrap() else {
            panic!("an in-place write should only refresh its basename");
        };
        assert_eq!(dirs.len(), 1);
        assert!(dirs[0].metadata_only());
        let actual = std::fs::metadata(&from).unwrap();
        let stats = dirs[0]
            .visit_changes(&root.0, root.id(), options(), &cancel, |entry| {
                assert_eq!(entry.relative, before.directory.join(name));
                assert_eq!(entry.bytes, Some(actual.len()));
                assert_eq!(entry.modified, actual.modified().ok());
            })
            .unwrap();
        assert!(!stats.incomplete);
        assert_eq!(stats.observed_names, 1);
        assert_eq!(observe(&before), first);

        std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(
            content.content_changes().unwrap(),
            IndexContentChanges::Files(vec![before.clone()])
        );
        std::fs::rename(&from, &to).unwrap();
        let IndexContentChanges::Files(renamed) = content.content_changes().unwrap() else {
            panic!("renaming a file should reconcile its old and new names");
        };
        assert_eq!(renamed.len(), 2);
        assert!(renamed.contains(&before) && renamed.contains(&after));
        assert_eq!(observe(&before), IndexChildState::Missing);
        assert_eq!(observe(&after), first);
        std::fs::remove_file(to).unwrap();
        assert_eq!(
            content.content_changes().unwrap(),
            IndexContentChanges::Files(vec![after.clone()])
        );
        assert_eq!(observe(&after), IndexChildState::Missing);
        assert_eq!(
            content.content_changes().unwrap(),
            IndexContentChanges::Files(vec![])
        );
    }

    #[test]
    fn content_index_watch_requires_full_reconciliation_for_uncertain_or_unbounded_events() {
        use std::os::unix::fs::PermissionsExt;

        let root = Fixture::new();
        let mut topology = armed(&root, IndexWatchSet::new_content().unwrap());
        std::fs::create_dir(root.0.join("new-directory")).unwrap();
        assert_eq!(
            topology.content_changes().unwrap(),
            IndexContentChanges::Full
        );
        assert_eq!(
            topology.content_changes().unwrap(),
            IndexContentChanges::Full
        );

        let mut nameless = armed(&root, IndexWatchSet::new_content().unwrap());
        std::fs::set_permissions(&root.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            nameless.content_changes().unwrap(),
            IndexContentChanges::Full
        );

        let mut bounded = armed(&root, IndexWatchSet::new_content().unwrap());
        for i in 0..256 {
            std::fs::write(root.0.join(format!("file-{i}")), "").unwrap();
        }
        assert_eq!(
            bounded.content_changes().unwrap(),
            IndexContentChanges::Full
        );
        assert_eq!(
            bounded.content_changes().unwrap(),
            IndexContentChanges::Full
        );

        let mut incomplete = IndexWatchSet::new_content().unwrap();
        assert!(
            visit_watched_local_index(
                &root.0,
                root.id(),
                options(),
                &Cancellation::default(),
                &mut incomplete,
                |_| {},
            )
            .unwrap()
            .incomplete
        );
        assert_eq!(
            incomplete.content_changes().unwrap(),
            IndexContentChanges::Full
        );
        assert_eq!(
            IndexWatchSet::new().unwrap().content_changes().unwrap(),
            IndexContentChanges::Full
        );
    }

    #[test]
    fn exact_index_child_observation_refuses_replaced_routes_and_invalid_raw_components() {
        let root = Fixture::new();
        let outside = Fixture::new();
        std::fs::create_dir(root.0.join("nested")).unwrap();
        let key = child_key(&root, "nested", OsStr::from_bytes(b"raw-\x80.txt"));
        let path = root.0.join("nested").join(&key.name);
        let root_identity = root.id();
        let cancel = Cancellation::default();
        let observe =
            |key: &IndexChildKey| observe_index_child(&root.0, root_identity, key, &cancel);
        assert_eq!(observe(&key).unwrap(), IndexChildState::Missing);
        assert!(
            child::observe(&root.0, root_identity, &key, &cancel, || {
                std::fs::write(&path, "created during observation").unwrap();
            })
            .is_err()
        );
        let present = observe(&key).unwrap();
        assert!(matches!(
            present,
            IndexChildState::Present {
                kind: FileKind::Regular,
                ..
            }
        ));
        assert!(
            child::observe(&root.0, root_identity, &key, &cancel, || {
                std::fs::remove_file(&path).unwrap();
                symlink(outside.0.join("missing-target"), &path).unwrap();
            })
            .is_err()
        );
        assert!(matches!(
            observe(&key).unwrap(),
            IndexChildState::Present {
                kind: FileKind::Symlink,
                ..
            }
        ));
        for bad in ["", ".", "..", "two/parts", "/absolute", "nul\0name"] {
            let bad_key = IndexChildKey {
                name: bad.into(),
                ..key.clone()
            };
            assert!(observe(&bad_key).is_err());
        }
        for bad in [
            "/nested",
            "nested/",
            "nested//sub",
            "../nested",
            "nested/.",
            "nested/../nested",
        ] {
            let bad_key = IndexChildKey {
                directory: bad.into(),
                ..key.clone()
            };
            assert!(observe(&bad_key).is_err());
        }
        assert!(
            child::observe(&root.0, root_identity, &key, &cancel, || {
                std::fs::rename(root.0.join("nested"), outside.0.join("moved")).unwrap();
                symlink(outside.0.join("moved"), root.0.join("nested")).unwrap();
            })
            .is_err()
        );
        assert!(observe(&key).is_err());

        let root_child = child_key(&root, "", OsStr::new("root-child"));
        assert!(
            child::observe(&root.0, root_identity, &root_child, &cancel, || {
                std::fs::rename(&root.0, outside.0.join("moved-root")).unwrap();
                std::fs::create_dir(&root.0).unwrap();
            })
            .is_err()
        );
        let new_identity = root.id();
        let cancelled = Cancellation::default();
        let key = child_key(&root, "", OsStr::new("missing"));
        assert!(matches!(
            child::observe(&root.0, new_identity, &key, &cancelled, || cancelled
                .cancel()),
            Err(ListError::Cancelled)
        ));
    }

    #[test]
    fn exact_index_child_observation_never_crosses_a_nested_mount() {
        use rustix::fs::{AtFlags, StatxFlags};

        let system = Path::new("/");
        let root = DirectoryHandle::open_without_symlinks(system).unwrap();
        let Ok(proc) = DirectoryHandle::open_without_symlinks(Path::new("/proc")) else {
            return;
        };
        let mounted = |directory: &DirectoryHandle| {
            fs::statx(&directory.fd, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)
                .ok()
                .filter(|stat| stat.stx_mask & StatxFlags::MNT_ID.bits() != 0)
                .map(|stat| stat.stx_mnt_id)
        };
        if !matches!((mounted(&root), mounted(&proc)), (Some(a), Some(b)) if a != b) {
            return;
        }
        for key in [
            IndexChildKey {
                directory: PathBuf::new(),
                directory_identity: root.identity(),
                name: "proc".into(),
            },
            IndexChildKey {
                directory: "proc".into(),
                directory_identity: proc.identity(),
                name: "meminfo".into(),
            },
        ] {
            assert!(matches!(
                observe_index_child(system, root.identity(), &key, &Cancellation::default()),
                Err(ListError::ReadDirectory { source, .. })
                    if source.raw_os_error() == Some(Errno::XDEV.raw_os_error())
            ));
        }
    }

    #[test]
    fn bounded_index_walk_preserves_raw_keys_and_never_follows_links() {
        let root = Fixture::new();
        let outside = Fixture::new();
        std::fs::write(outside.0.join("not-in-index"), b"x").unwrap();
        std::fs::create_dir(root.0.join("branch")).unwrap();
        std::fs::create_dir(root.0.join(".hidden")).unwrap();
        symlink(&outside.0, root.0.join("outside-link")).unwrap();
        let raw = Path::new(OsStr::from_bytes(b"branch/name-%20-\x80"));
        let raw_peer = Path::new(OsStr::from_bytes(b"branch/name-%20-\x81"));
        std::fs::write(root.0.join(raw), b"x").unwrap();
        std::fs::write(root.0.join(raw_peer), b"y").unwrap();
        let mut found = Vec::new();
        let summary = visit_local_index(
            &root.0,
            root.id(),
            options(),
            &Cancellation::default(),
            |row| found.push((row.relative.to_path_buf(), row.kind)),
        )
        .unwrap();
        assert!(!summary.incomplete);
        assert_eq!(summary.read_directories, 2);
        assert!(found.contains(&(raw.to_path_buf(), FileKind::Regular)));
        assert_eq!(raw.to_string_lossy(), raw_peer.to_string_lossy());
        assert!(found.contains(&(raw_peer.to_path_buf(), FileKind::Regular)));
        assert!(found.contains(&(PathBuf::from("outside-link"), FileKind::Symlink)));
        assert_eq!(found.len(), 4);
    }

    #[test]
    fn indexed_regular_is_checked_against_current_parent_and_item() {
        let root = Fixture::new();
        let outside = Fixture::new();
        std::fs::create_dir(root.0.join("branch")).unwrap();
        let raw = Path::new(OsStr::from_bytes(b"branch/note-\x80.txt"));
        std::fs::write(root.0.join(raw), b"original").unwrap();
        let observe = || {
            let mut result = None;
            let summary = visit_local_index(
                &root.0,
                root.id(),
                options(),
                &Cancellation::default(),
                |row| {
                    if row.relative == raw {
                        result = Some((row.parent_identity, row.identity));
                    }
                },
            )
            .unwrap();
            assert!(!summary.incomplete);
            result.unwrap()
        };
        let check = |relative, observation: (FileIdentity, FileIdentity)| {
            validate_indexed_regular(
                &root.0,
                root.id(),
                relative,
                observation.0,
                observation.1,
                &Cancellation::default(),
            )
        };
        let preview = |observation: (FileIdentity, FileIdentity), cancel: &Cancellation| {
            crate::open_indexed_preview(
                &root.0,
                root.id(),
                raw,
                observation.0,
                observation.1,
                cancel,
            )
            .and_then(|descriptor| descriptor.read_text(cancel))
        };
        let cancel = Cancellation::default();
        let first = observe();
        assert!(check(raw, first).is_ok());
        assert_eq!(preview(first, &cancel).unwrap().text, "original");
        assert!(check(Path::new("../outside"), first).is_err());
        let outside_file = outside.0.join("old");
        std::fs::rename(root.0.join(raw), &outside_file).unwrap();
        symlink(&outside_file, root.0.join(raw)).unwrap();
        assert!(preview(first, &cancel).is_err());
        std::fs::remove_file(root.0.join(raw)).unwrap();
        std::fs::write(root.0.join(raw), b"replacement").unwrap();
        assert!(check(raw, first).is_err());
        assert!(preview(first, &cancel).is_err());
        let latest = observe();
        assert_ne!(latest.1, first.1);
        assert_eq!(latest.0, first.0);
        assert!(check(raw, latest).is_ok());
        assert_eq!(preview(latest, &cancel).unwrap().text, "replacement");
        let cancelled = Cancellation::default();
        cancelled.cancel();
        assert!(matches!(
            preview(latest, &cancelled),
            Err(crate::PreviewError::Cancelled)
        ));
        std::fs::rename(root.0.join("branch"), outside.0.join("branch")).unwrap();
        symlink(outside.0.join("branch"), root.0.join("branch")).unwrap();
        assert!(check(raw, latest).is_err());
        assert!(preview(latest, &cancel).is_err());
    }

    #[test]
    fn indexed_directory_requires_exact_kind_and_refuses_leaf_or_parent_links() {
        let root = Fixture::new();
        let outside = Fixture::new();
        std::fs::create_dir(root.0.join("branch")).unwrap();
        let relative = Path::new(OsStr::from_bytes(b"branch/directory-\x80"));
        std::fs::create_dir(root.0.join(relative)).unwrap();
        std::fs::write(root.0.join(relative).join("inner"), b"directory contents").unwrap();
        let parent = DirectoryHandle::open(&root.0.join("branch"))
            .unwrap()
            .identity();
        let item = DirectoryHandle::open(&root.0.join(relative))
            .unwrap()
            .identity();
        let verify = |expected_item, expected_kind| {
            validate_indexed_entry(
                &root.0,
                root.id(),
                relative,
                parent,
                expected_item,
                expected_kind,
                &Cancellation::default(),
            )
        };
        assert!(verify(item, FileKind::Directory).is_ok());
        assert!(verify(item, FileKind::Regular).is_err());
        assert!(verify(item, FileKind::Symlink).is_err());
        assert!(verify(item, FileKind::Other).is_err());
        assert!(
            validate_indexed_regular(
                &root.0,
                root.id(),
                relative,
                parent,
                item,
                &Cancellation::default()
            )
            .is_err()
        );
        let cancel = Cancellation::default();
        cancel.cancel();
        assert!(matches!(
            validate_indexed_entry(
                &root.0,
                root.id(),
                relative,
                parent,
                item,
                FileKind::Directory,
                &cancel
            ),
            Err(ListError::Cancelled)
        ));

        let retained = outside.0.join("retained-directory");
        std::fs::rename(root.0.join(relative), &retained).unwrap();
        symlink(&retained, root.0.join(relative)).unwrap();
        assert!(verify(item, FileKind::Directory).is_err());
        assert_eq!(
            std::fs::read(retained.join("inner")).unwrap(),
            b"directory contents"
        );
        std::fs::remove_file(root.0.join(relative)).unwrap();
        std::fs::create_dir(root.0.join(relative)).unwrap();
        assert!(verify(item, FileKind::Directory).is_err());
        let latest = DirectoryHandle::open(&root.0.join(relative))
            .unwrap()
            .identity();
        assert!(verify(latest, FileKind::Directory).is_ok());
        std::fs::rename(root.0.join("branch"), outside.0.join("retained-parent")).unwrap();
        symlink(outside.0.join("retained-parent"), root.0.join("branch")).unwrap();
        assert!(verify(latest, FileKind::Directory).is_err());
    }

    #[test]
    fn capped_or_moved_directory_is_never_a_complete_index() {
        let root = Fixture::new();
        let outside = Fixture::new();
        std::fs::create_dir(root.0.join("branch")).unwrap();
        std::fs::write(root.0.join("branch/touch"), b"x").unwrap();
        let halted = visit_local_index(
            &root.0,
            root.id(),
            WalkOptions {
                directories: 1,
                ..options()
            },
            &Cancellation::default(),
            |_| {},
        )
        .unwrap();
        assert!(halted.incomplete);
        assert_eq!(halted.read_directories, 1);

        let summary = visit_local_index(
            &root.0,
            root.id(),
            options(),
            &Cancellation::default(),
            |row| {
                if row.relative == Path::new("branch/touch") {
                    std::fs::rename(root.0.join("branch"), outside.0.join("branch")).unwrap();
                }
            },
        )
        .unwrap();
        assert!(summary.incomplete);
        assert!(outside.0.join("branch/touch").is_file());
    }

    #[test]
    fn browse_gives_each_project_a_turn_before_deep_files_consume_the_budget() {
        let root = Fixture::new();
        for project in ["alpha", "beta"] {
            let path = root.0.join(project);
            std::fs::create_dir_all(path.join("data")).unwrap();
            std::fs::write(path.join("report.md"), b"hello").unwrap();
            std::fs::write(path.join("data/deep.md"), b"deep").unwrap();
        }
        let mut reports = Vec::new();
        let summary = visit_local_index_for_browse(
            &root.0,
            root.id(),
            WalkOptions {
                entries: 6,
                ..options()
            },
            &Cancellation::default(),
            |entry, created| {
                if entry.kind == FileKind::Regular {
                    let metadata = root.0.join(entry.relative).metadata().unwrap();
                    assert_eq!(entry.bytes, Some(5));
                    assert_eq!(entry.modified, metadata.modified().ok());
                    assert_eq!(created, metadata.created().ok());
                    reports.push(entry.relative.to_path_buf());
                }
            },
        )
        .unwrap();
        reports.sort();
        assert_eq!(
            reports,
            [Path::new("alpha/report.md"), Path::new("beta/report.md")]
        );
        assert!(summary.limit_reached && summary.incomplete);
        assert_eq!(summary.observed_names, 6);
    }

    #[test]
    fn hidden_names_use_the_budget_without_becoming_results() {
        let root = Fixture::new();
        for name in [".one", ".two", ".three"] {
            std::fs::write(root.0.join(name), b"x").unwrap();
        }
        let summary = visit_local_index(
            &root.0,
            root.id(),
            WalkOptions {
                entries: 2,
                ..options()
            },
            &Cancellation::default(),
            |_| panic!("hidden entry must not be published"),
        )
        .unwrap();
        assert_eq!(summary.observed_names, 2);
        assert!(summary.incomplete);
        let exact = visit_local_index(
            &root.0,
            root.id(),
            WalkOptions {
                entries: 3,
                ..options()
            },
            &Cancellation::default(),
            |_| panic!("hidden entry must not be published"),
        )
        .unwrap();
        assert_eq!(exact.observed_names, 3);
        assert!(!exact.incomplete);
        assert!(!exact.limit_reached);
    }

    #[test]
    fn wrong_root_identity_and_cancelled_scan_emit_no_rows() {
        let root = Fixture::new();
        let other = Fixture::new();
        let cancel = Cancellation::default();
        assert!(visit_local_index(&root.0, other.id(), options(), &cancel, |_| panic!()).is_err());
        cancel.cancel();
        assert!(matches!(
            visit_local_index(&root.0, root.id(), options(), &cancel, |_| panic!()),
            Err(ListError::Cancelled)
        ));
    }

    #[test]
    fn replacing_the_displayed_root_discards_the_walk() {
        let root = Fixture::new();
        let outside = Fixture::new();
        std::fs::write(root.0.join("original"), b"data").unwrap();
        let original = root.id();
        let moved = outside.0.join("moved");
        let mut visited = false;
        let result = visit_local_index(
            &root.0,
            original,
            options(),
            &Cancellation::default(),
            |row| {
                assert_eq!(row.relative, Path::new("original"));
                assert!(!visited);
                visited = true;
                std::fs::rename(&root.0, &moved).unwrap();
                std::fs::create_dir(&root.0).unwrap();
                std::fs::write(root.0.join("replacement"), b"new").unwrap();
            },
        );
        assert!(visited);
        assert!(matches!(result, Err(ListError::ReadDirectory { .. })));
        assert!(moved.join("original").is_file());
    }

    #[test]
    fn omitted_mount_is_complete_but_a_discovery_error_is_not() {
        let root = Fixture::new();
        std::fs::write(root.0.join("local"), b"data").unwrap();
        std::fs::create_dir(root.0.join("nested")).unwrap();
        std::fs::write(root.0.join("nested/not-eligible"), b"data").unwrap();
        for (failure, incomplete) in [(Errno::XDEV, false), (Errno::IO, true)] {
            let mut seen = Vec::new();
            let result = visit_local_index_with_open(
                &root.0,
                root.id(),
                options(),
                &Cancellation::default(),
                |parent, name| {
                    if name.to_bytes() == b"nested" {
                        Err(failure)
                    } else {
                        open_entry(parent, name)
                    }
                },
                |row| seen.push(row.relative.to_path_buf()),
            )
            .unwrap();
            assert_eq!(seen, [PathBuf::from("local")]);
            assert_eq!(result.observed_names, 2);
            assert_eq!(result.read_directories, 1);
            assert_eq!(result.excluded_mounts, if incomplete { 0 } else { 1 });
            assert_eq!(result.skipped, if incomplete { 1 } else { 0 });
            assert_eq!(result.incomplete, incomplete);
        }
    }

    #[test]
    fn refuses_a_symlink_as_an_explicit_root() {
        let root = Fixture::new();
        let outside = Fixture::new();
        std::fs::write(root.0.join("original"), b"data").unwrap();
        let alias = outside.0.join("alias");
        symlink(&root.0, &alias).unwrap();
        assert!(
            visit_local_index(
                &alias,
                root.id(),
                options(),
                &Cancellation::default(),
                |_| panic!("explicit root alias must never yield rows"),
            )
            .is_err()
        );
    }
}
