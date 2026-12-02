//! Scoped Trash inspection and recovering a copy without modifying Trash.
use crate::copy::content_observation;
use crate::{
    Cancellation, CopyDestination, CopyError, CopyReceipt, CopySource, DirectoryChange,
    DirectoryHandle, DirectoryWatch, DurableCopyReceipt, FileIdentity, FileKind, HomeTrashInfo,
    TRASH_INFO_LIMIT, TrashLocation, parse_trash_info,
};
use rustix::{
    fd::{AsRawFd, OwnedFd},
    fs::{self, AtFlags, Dir, DirEntry, FileType, Mode, OFlags, StatxFlags},
    io::Errno,
};
use std::{
    ffi::{OsStr, OsString},
    fmt,
    fs::File,
    io::{self, Read},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

pub const HOME_TRASH_INSPECT_LIMIT: usize = 4096;

#[derive(Debug, Eq, PartialEq)]
pub struct HomeTrashEntry {
    /// Exact storage basename. Never derive this from the original path.
    pub name: OsString,
    pub file: FileIdentity,
    pub kind: FileKind,
    /// Missing or invalid metadata is shown, never guessed from the basename.
    pub info: Option<HomeTrashInfo>,
    // An inode by itself can be recycled between the listing and the action.
    version: [i128; 5],
    scope: TrashScope,
}

impl HomeTrashEntry {
    pub(crate) fn matches_payload(&self, stat: &fs::Stat) -> bool {
        stat.st_dev == self.file.device
            && stat.st_ino == self.file.inode
            && content_observation(stat) == self.version
    }

    pub(crate) fn matches_location(
        &self,
        location: &TrashLocation,
        root: &DirectoryHandle,
    ) -> io::Result<bool> {
        Ok(self.scope == TrashScope::capture(location.root(), &root.fd)?)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct TrashScope {
    path: PathBuf,
    root: FileIdentity,
    mount: u64,
}

impl TrashScope {
    fn capture(path: &Path, root: &OwnedFd) -> io::Result<Self> {
        let stat = fs::fstat(root)?;
        Ok(Self {
            path: path.to_path_buf(),
            root: FileIdentity {
                device: stat.st_dev,
                inode: stat.st_ino,
            },
            mount: mount_id(root)?,
        })
    }
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct HomeTrashSnapshot {
    pub entries: Vec<HomeTrashEntry>,
    pub unreadable_entries: usize,
    /// The scan deliberately did not inspect the remaining directory entries.
    pub incomplete: bool,
}

fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC
}

fn private_child(parent: &OwnedFd, name: &str) -> io::Result<OwnedFd> {
    let fd = fs::openat(
        parent,
        name,
        directory_flags() | OFlags::NOFOLLOW,
        Mode::empty(),
    )?;
    let stat = fs::fstat(&fd)?;
    if stat.st_uid != rustix::process::geteuid().as_raw()
        || Mode::from_raw_mode(stat.st_mode).intersects(Mode::WGRP | Mode::WOTH)
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Trash subdirectory is not user-controlled",
        ));
    }
    Ok(fd)
}

fn read_info(info_dir: &OwnedFd, name: &OsStr, location: &TrashLocation) -> Option<HomeTrashInfo> {
    let mut basename = name.to_owned();
    basename.push(".trashinfo");
    let pin = fs::openat(
        info_dir,
        &basename,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let before = fs::fstat(&pin).ok()?;
    if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile
        || before.st_uid != rustix::process::geteuid().as_raw()
        || Mode::from_raw_mode(before.st_mode).intersects(Mode::WGRP | Mode::WOTH)
        || u64::try_from(before.st_size).ok()? > TRASH_INFO_LIMIT as u64
    {
        return None;
    }
    let file = fs::open(
        format!("/proc/self/fd/{}", pin.as_raw_fd()),
        OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let mut bytes = Vec::new();
    File::from(file)
        .take(TRASH_INFO_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    let after = fs::fstat(&pin).ok()?;
    if (
        before.st_size,
        before.st_ctime,
        before.st_ctime_nsec,
        before.st_mtime,
        before.st_mtime_nsec,
    ) != (
        after.st_size,
        after.st_ctime,
        after.st_ctime_nsec,
        after.st_mtime,
        after.st_mtime_nsec,
    ) {
        return None;
    }
    parse_trash_info(&bytes, location)
}

fn check(cancel: &Cancellation) -> io::Result<()> {
    cancel
        .check()
        .map_err(|error| io::Error::new(io::ErrorKind::Interrupted, error))
}

fn open_home_trash(data_home: &Path) -> io::Result<Option<(OwnedFd, OwnedFd, OwnedFd)>> {
    if !data_home.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected absolute XDG data path",
        ));
    }
    let data_dir = match fs::open(data_home, directory_flags(), Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let trash = match private_child(&data_dir, "Trash") {
        Ok(fd) => fd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    let files = private_child(&trash, "files")?;
    let info_dir = private_child(&trash, "info")?;
    Ok(Some((trash, files, info_dir)))
}

fn mount_id(directory: &OwnedFd) -> io::Result<u64> {
    let info = fs::statx(directory, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)?;
    if info.stx_mask & StatxFlags::MNT_ID.bits() == 0 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(info.stx_mnt_id)
}

fn open_trash_at(
    location: &TrashLocation,
    cancel: &Cancellation,
) -> io::Result<Option<(OwnedFd, OwnedFd, OwnedFd)>> {
    location.revalidate(cancel)?;
    if location.is_home() {
        return open_home_trash(location.path_base());
    }
    let root = match location.open_existing_root(cancel) {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let files = private_child(&root.fd, "files")?;
    let info = private_child(&root.fd, "info")?;
    let mount = mount_id(&root.fd)?;
    if mount_id(&files)? != mount || mount_id(&info)? != mount {
        return Err(io::ErrorKind::CrossesDevices.into());
    }
    location.revalidate(cancel)?;
    Ok(Some((root.fd, files, info)))
}

struct TrashDirectories {
    scope: TrashScope,
    files: OwnedFd,
    info: OwnedFd,
}

fn directory_observation(directory: &OwnedFd) -> io::Result<(FileIdentity, [i128; 5])> {
    let st = fs::fstat(directory)?;
    Ok((
        FileIdentity {
            device: st.st_dev,
            inode: st.st_ino,
        },
        content_observation(&st),
    ))
}

/// An unfinished scan. Pages are bounded and are sorted only within their
/// batch. Keep this object between worker requests; do not resume by skipping
/// directory offsets in a new iterator.
pub struct HomeTrashCursor {
    location: TrashLocation,
    directories: TrashDirectories,
    files_watch: DirectoryWatch,
    info_watch: DirectoryWatch,
    files_at_start: (FileIdentity, [i128; 5]),
    info_at_start: (FileIdentity, [i128; 5]),
    iterate: Dir,
    lookahead: Option<DirEntry>,
    valid: bool,
}

impl HomeTrashCursor {
    pub fn open(data_home: &Path, cancel: &Cancellation) -> io::Result<Option<Self>> {
        Self::open_at(&TrashLocation::home(data_home)?, cancel)
    }

    /// Open one previously resolved home or volume Trash without creating it.
    /// The location is retained so continuation revalidates the original mount.
    pub fn open_at(location: &TrashLocation, cancel: &Cancellation) -> io::Result<Option<Self>> {
        check(cancel)?;
        let Some((trash, files, info)) = open_trash_at(location, cancel)? else {
            return Ok(None);
        };
        // Several namespace changes can share one filesystem timestamp. Arm
        // before observing either directory so queued events also expire pages.
        let files_watch = DirectoryWatch::from_fd(&files)?;
        let info_watch = DirectoryWatch::from_fd(&info)?;
        let files_at_start = directory_observation(&files)?;
        let info_at_start = directory_observation(&info)?;
        let iterate = Dir::read_from(&files)?;
        Ok(Some(Self {
            location: location.clone(),
            directories: TrashDirectories {
                scope: TrashScope::capture(location.root(), &trash)?,
                files,
                info,
            },
            files_watch,
            info_watch,
            files_at_start,
            info_at_start,
            iterate,
            lookahead: None,
            valid: true,
        }))
    }

    fn check_dirs(&self) -> io::Result<()> {
        let Some((trash, files, info)) = open_trash_at(&self.location, &Cancellation::default())?
        else {
            return Err(io::Error::other("Trash changed; refresh to continue"));
        };
        if TrashScope::capture(self.location.root(), &trash)? != self.directories.scope
            || directory_observation(&files)? != self.files_at_start
            || directory_observation(&info)? != self.info_at_start
            || directory_observation(&self.directories.files)? != self.files_at_start
            || directory_observation(&self.directories.info)? != self.info_at_start
            || self.files_watch.read_change()? != DirectoryChange::Unchanged
            || self.info_watch.read_change()? != DirectoryChange::Unchanged
        {
            return Err(io::Error::other("Trash changed; refresh to continue"));
        }
        Ok(())
    }

    fn next_item(&mut self, cancel: &Cancellation) -> io::Result<Option<DirEntry>> {
        if let Some(item) = self.lookahead.take() {
            return Ok(Some(item));
        }
        loop {
            check(cancel)?;
            let Some(item) = self.iterate.next().transpose()? else {
                return Ok(None);
            };
            if !matches!(item.file_name().to_bytes(), b"." | b"..") {
                return Ok(Some(item));
            }
        }
    }

    /// Once invalid or cancelled, discard the session and refresh instead
    /// of presenting unverified continuation results to the user.
    pub fn next_page(&mut self, cancel: &Cancellation) -> io::Result<HomeTrashSnapshot> {
        if !self.valid {
            return Err(io::Error::other("Trash scan expired; refresh to continue"));
        }
        let result = self.page(cancel);
        if result.is_err() {
            self.valid = false;
        }
        result
    }

    fn page(&mut self, cancel: &Cancellation) -> io::Result<HomeTrashSnapshot> {
        check(cancel)?;
        self.check_dirs()?;
        let mut snapshot = HomeTrashSnapshot::default();
        let mut inspected = 0;
        while let Some(item) = self.next_item(cancel)? {
            if inspected == HOME_TRASH_INSPECT_LIMIT {
                self.lookahead = Some(item);
                snapshot.incomplete = true;
                break;
            }
            inspected += 1;
            let name = OsStr::from_bytes(item.file_name().to_bytes());
            let observed =
                match fs::statat(&self.directories.files, name, AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(observed) => observed,
                    Err(_) => {
                        snapshot.unreadable_entries += 1;
                        continue;
                    }
                };
            let kind = match FileType::from_raw_mode(observed.st_mode) {
                FileType::Directory => FileKind::Directory,
                FileType::RegularFile => FileKind::Regular,
                FileType::Symlink => FileKind::Symlink,
                _ => FileKind::Other,
            };
            let info = read_info(&self.directories.info, name, &self.location);
            snapshot.entries.push(HomeTrashEntry {
                name: name.to_owned(),
                file: FileIdentity {
                    device: observed.st_dev,
                    inode: observed.st_ino,
                },
                kind,
                info,
                version: content_observation(&observed),
                scope: self.directories.scope.clone(),
            });
        }
        let date = |row: &HomeTrashEntry| {
            row.info
                .as_ref()
                .map_or("", |info| info.deletion_date.as_str())
                .to_owned()
        };
        snapshot
            .entries
            .sort_by_cached_key(|row| (std::cmp::Reverse(date(row)), row.name.clone()));
        check(cancel)?;
        self.check_dirs()?;
        Ok(snapshot)
    }
}

pub fn list_home_trash(data_home: &Path, cancel: &Cancellation) -> io::Result<HomeTrashSnapshot> {
    let Some(mut cursor) = HomeTrashCursor::open(data_home, cancel)? else {
        return Ok(HomeTrashSnapshot::default());
    };
    cursor.next_page(cancel)
}

pub fn list_trash_at(
    location: &TrashLocation,
    cancel: &Cancellation,
) -> io::Result<HomeTrashSnapshot> {
    let Some(mut cursor) = HomeTrashCursor::open_at(location, cancel)? else {
        return Ok(HomeTrashSnapshot::default());
    };
    cursor.next_page(cancel)
}

#[derive(Debug)]
pub enum RecoverCopyError {
    NotRegular,
    NoOriginal,
    EntryChanged,
    InvalidTarget,
    Io(io::Error),
    Copy(CopyError),
}

impl fmt::Display for RecoverCopyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRegular => f.write_str("only a regular Trash file can be recovered as a copy"),
            Self::NoOriginal => f.write_str("the original path is not known"),
            Self::EntryChanged => {
                f.write_str("the selected Trash entry changed; refresh and select it again")
            }
            Self::InvalidTarget => f.write_str("cannot recover a copy inside the Trash directory"),
            Self::Io(err) => err.fmt(f),
            Self::Copy(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for RecoverCopyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Copy(err) => Some(err),
            _ => None,
        }
    }
}

/// Recover a specific listed home-Trash entry by creating a new file at the
/// recorded original path. The Trash bytes and metadata are untouched. Do not
/// infer the source from its timestamp, follow destination symlinks, create
/// missing directories, or replace an existing file.
pub fn recover_home_trash_copy(
    data_home: &Path,
    entry: &HomeTrashEntry,
    cancel: &Cancellation,
) -> Result<CopyReceipt, RecoverCopyError> {
    let location = TrashLocation::home(data_home).map_err(RecoverCopyError::Io)?;
    recover_trash_copy_at(&location, entry, cancel)
}

/// Recover a listed entry in one resolved home or volume Trash as a copy.
pub fn recover_trash_copy_at(
    location: &TrashLocation,
    entry: &HomeTrashEntry,
    cancel: &Cancellation,
) -> Result<CopyReceipt, RecoverCopyError> {
    recover_copy_using(
        location,
        entry,
        cancel,
        None,
        |parent, source, destination, version| {
            parent.copy_with_observation(source, destination, cancel, Some(version))
        },
    )
}

/// Recover a listed regular payload with exact parent bindings and a durable
/// destination receipt. The caller must admit the Restore intent before calling.
/// Unconfirmed publication is returned as evidence and never a retryable error.
pub fn recover_trash_copy_durable_at(
    location: &TrashLocation,
    entry: &HomeTrashEntry,
    cancel: &Cancellation,
    expected_source_parent: FileIdentity,
    expected_target_parent: FileIdentity,
) -> Result<DurableCopyReceipt, RecoverCopyError> {
    recover_copy_using(
        location,
        entry,
        cancel,
        Some((expected_source_parent, expected_target_parent)),
        |parent, source, destination, version| {
            parent.copy_regular_durable_with_observation(source, destination, cancel, version)
        },
    )
}

fn recover_copy_using<T>(
    location: &TrashLocation,
    entry: &HomeTrashEntry,
    cancel: &Cancellation,
    expected_parents: Option<(FileIdentity, FileIdentity)>,
    copy: impl FnOnce(
        &DirectoryHandle,
        CopySource<'_>,
        CopyDestination<'_>,
        [i128; 5],
    ) -> Result<T, CopyError>,
) -> Result<T, RecoverCopyError> {
    check(cancel).map_err(RecoverCopyError::Io)?;
    if entry.kind != FileKind::Regular {
        return Err(RecoverCopyError::NotRegular);
    }
    if !crate::mkdir::single_name(&entry.name) {
        return Err(RecoverCopyError::EntryChanged);
    }
    let expected = entry.info.as_ref().ok_or(RecoverCopyError::NoOriginal)?;
    let Some((trash, files, info_dir)) =
        open_trash_at(location, cancel).map_err(RecoverCopyError::Io)?
    else {
        return Err(RecoverCopyError::EntryChanged);
    };
    if TrashScope::capture(location.root(), &trash).map_err(RecoverCopyError::Io)? != entry.scope {
        return Err(RecoverCopyError::EntryChanged);
    }
    let pin = fs::openat(
        &files,
        &entry.name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| match error {
        Errno::NOENT => RecoverCopyError::EntryChanged,
        other => RecoverCopyError::Io(other.into()),
    })?;
    let observed = fs::fstat(&pin).map_err(|e| RecoverCopyError::Io(e.into()))?;
    if FileType::from_raw_mode(observed.st_mode) != FileType::RegularFile
        || observed.st_dev != entry.file.device
        || observed.st_ino != entry.file.inode
        || content_observation(&observed) != entry.version
        || read_info(&info_dir, &entry.name, location).as_ref() != Some(expected)
    {
        return Err(RecoverCopyError::EntryChanged);
    }
    let trash = location.root();
    if location.is_trash_path(&expected.original) {
        return Err(RecoverCopyError::InvalidTarget);
    }
    let (Some(parent_path), Some(name)) =
        (expected.original.parent(), expected.original.file_name())
    else {
        return Err(RecoverCopyError::NoOriginal);
    };
    let parent =
        DirectoryHandle::open_without_symlinks(parent_path).map_err(RecoverCopyError::Io)?;
    let from = DirectoryHandle::from_directory_fd(files).map_err(RecoverCopyError::Io)?;
    if parent.identity() == from.identity() {
        return Err(RecoverCopyError::InvalidTarget);
    }
    if expected_parents
        .is_some_and(|(source, target)| source != from.identity() || target != parent.identity())
    {
        return Err(RecoverCopyError::EntryChanged);
    }
    location.revalidate(cancel).map_err(RecoverCopyError::Io)?;
    let result = copy(
        &parent,
        CopySource {
            parent: &from,
            displayed_parent: &trash.join("files"),
            name: &entry.name,
            expected_file: entry.file,
        },
        CopyDestination {
            displayed_parent: parent_path,
            name,
        },
        entry.version,
    );
    drop(pin); // Keep the observed inode alive until the copy finishes.
    result.map_err(RecoverCopyError::Copy)
}

#[cfg(test)]
mod durable_recovery_tests {
    use super::*;
    use std::{
        fs as disk,
        os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
        time::{SystemTime, UNIX_EPOCH},
    };

    struct Fixture {
        root: PathBuf,
        location: TrashLocation,
        target: PathBuf,
        entry: HomeTrashEntry,
        metadata: Vec<u8>,
    }
    impl Fixture {
        fn new() -> Self {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "jwm-durable-recover-{}-{stamp}",
                std::process::id()
            ));
            disk::DirBuilder::new().mode(0o700).create(&root).unwrap();
            let target = root.join("original");
            for path in [
                root.join("data"),
                target.clone(),
                root.join("data/Trash"),
                root.join("data/Trash/files"),
                root.join("data/Trash/info"),
            ] {
                disk::DirBuilder::new().mode(0o700).create(path).unwrap();
            }
            let metadata = crate::trash_info::encode_home_trash_info(
                &target.join(OsStr::from_bytes(b"recover-%\x80")),
                "2026-12-01T12:00:00",
            )
            .unwrap();
            disk::write(
                root.join("data/Trash/files/slot"),
                b"exact observed Trash bytes",
            )
            .unwrap();
            disk::write(root.join("data/Trash/info/slot.trashinfo"), &metadata).unwrap();
            let location = TrashLocation::home(&root.join("data")).unwrap();
            let entry = list_trash_at(&location, &Cancellation::default())
                .unwrap()
                .entries
                .remove(0);
            Self {
                root,
                location,
                target,
                entry,
                metadata,
            }
        }
        fn parents(&self) -> (DirectoryHandle, DirectoryHandle) {
            (
                DirectoryHandle::open(&self.location.root().join("files")).unwrap(),
                DirectoryHandle::open(&self.target).unwrap(),
            )
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = disk::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn durable_recovery_syncs_exact_output_and_preserves_trash_metadata() {
        let fixture = Fixture::new();
        let (source, target) = fixture.parents();
        let receipt = recover_trash_copy_durable_at(
            &fixture.location,
            &fixture.entry,
            &Cancellation::default(),
            source.identity(),
            target.identity(),
        )
        .unwrap();
        let crate::DurableCopyEvidence::Synced(observation) = receipt.evidence else {
            panic!("successful recovery needs exact output and directory sync evidence");
        };
        assert_eq!(observation.file, receipt.identity);
        let path = &fixture.entry.info.as_ref().unwrap().original;
        assert_eq!(disk::read(path).unwrap(), b"exact observed Trash bytes");
        assert_eq!(
            disk::read(fixture.location.root().join("files/slot")).unwrap(),
            b"exact observed Trash bytes"
        );
        assert_eq!(
            disk::read(fixture.location.root().join("info/slot.trashinfo")).unwrap(),
            fixture.metadata
        );
        assert!(matches!(
            recover_trash_copy_durable_at(
                &fixture.location,
                &fixture.entry,
                &Cancellation::default(),
                source.identity(),
                target.identity()
            ),
            Err(RecoverCopyError::Copy(CopyError::DestinationExists))
        ));
    }

    #[test]
    fn durable_recovery_refuses_rebound_target_and_unbound_source_before_staging() {
        let fixture = Fixture::new();
        let (source, target) = fixture.parents();
        disk::rename(&fixture.target, fixture.root.join("held-original")).unwrap();
        disk::DirBuilder::new()
            .mode(0o700)
            .create(&fixture.target)
            .unwrap();
        let result = recover_trash_copy_durable_at(
            &fixture.location,
            &fixture.entry,
            &Cancellation::default(),
            source.identity(),
            target.identity(),
        );
        assert!(matches!(result, Err(RecoverCopyError::EntryChanged)));
        assert_eq!(disk::read_dir(&fixture.target).unwrap().count(), 0);
        assert_eq!(
            disk::read_dir(fixture.root.join("held-original"))
                .unwrap()
                .count(),
            0
        );
        let replacement = DirectoryHandle::open(&fixture.target).unwrap();
        let result = recover_trash_copy_durable_at(
            &fixture.location,
            &fixture.entry,
            &Cancellation::default(),
            target.identity(),
            replacement.identity(),
        );
        assert!(matches!(result, Err(RecoverCopyError::EntryChanged)));
        assert_eq!(disk::read_dir(&fixture.target).unwrap().count(), 0);
        assert_eq!(
            disk::read(fixture.location.root().join("files/slot")).unwrap(),
            b"exact observed Trash bytes"
        );
    }
}
