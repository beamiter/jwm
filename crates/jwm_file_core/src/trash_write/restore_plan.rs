//! Prepare and restore one observed payload from a resolved Trash scope.
//! Preparing the plan only opens and reads descriptors.
use super::{
    SidecarReservation, TrashWriteRoots, identity, mount_id, require_same_mount,
    require_user_controlled, trash_file_type,
};
use crate::{
    Cancellation, DirectoryHandle, FileIdentity, FileKind, HomeTrashEntry, HomeTrashInfo,
    ObservedDirectory, RegularMoveSource, TrashLocation, copy::content_observation,
    parse_trash_info,
};
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, OFlags, RenameFlags, StatxFlags},
    io::Errno,
};
use std::{
    ffi::{OsStr, OsString},
    io,
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
};
mod sidecar_witness;
use sidecar_witness::{SidecarObservation, SidecarWitness};

#[derive(Eq, PartialEq)]
struct DirectoryObservation {
    identity: FileIdentity,
    mount: u64,
}

impl DirectoryObservation {
    fn capture(directory: &DirectoryHandle) -> io::Result<Self> {
        Ok(Self {
            identity: directory.identity(),
            mount: mount_id(directory)?,
        })
    }
}

fn observe_roots(roots: &TrashWriteRoots) -> io::Result<[DirectoryObservation; 4]> {
    Ok([
        DirectoryObservation::capture(&roots.data_home)?,
        DirectoryObservation::capture(&roots.trash)?,
        DirectoryObservation::capture(&roots.files)?,
        DirectoryObservation::capture(&roots.info)?,
    ])
}

#[derive(Eq, PartialEq)]
struct HardLinkObservation {
    birth_seconds: i64,
    birth_nanoseconds: u32,
    links: u64,
    mode: u32,
    uid: u32,
    gid: u32,
}

impl HardLinkObservation {
    fn capture(source: &OwnedFd, stat: &fs::Stat) -> Option<Self> {
        if stat.st_nlink <= 1
            || !matches!(
                FileType::from_raw_mode(stat.st_mode),
                FileType::RegularFile | FileType::Symlink
            )
        {
            return None;
        }
        let birth = fs::statx(source, "", AtFlags::EMPTY_PATH, StatxFlags::BTIME).ok()?;
        if birth.stx_mask & StatxFlags::BTIME.bits() == 0 {
            return None;
        }
        Some(Self {
            birth_seconds: birth.stx_btime.tv_sec,
            birth_nanoseconds: birth.stx_btime.tv_nsec,
            links: stat.st_nlink,
            mode: stat.st_mode,
            uid: stat.st_uid,
            gid: stat.st_gid,
        })
    }
}

/// Exact, process-local evidence of one verified move into Trash. Holds no
/// descriptors while idle. Reopening an undo validates the mount, parent,
/// payload identity/version and original metadata before a no-replace rename.
/// Callers retire a receipt after every successful restore outcome, including
/// ambiguous outcomes; an explicit refusal can be reviewed before retrying.
pub struct TrashUndoReceipt {
    location: TrashLocation,
    roots: [DirectoryObservation; 4],
    parent: DirectoryObservation,
    path: PathBuf,
    storage_key: OsString,
    source_identity: FileIdentity,
    source_type: FileType,
    source_version: [i128; 5],
    hard_link: Option<HardLinkObservation>,
    sidecar: SidecarObservation,
}

/// Descriptor-free location evidence for an exactly verified restored item.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrashRestoredItem {
    pub directory: ObservedDirectory,
    pub name: OsString,
    pub identity: FileIdentity,
    pub kind: FileKind,
}

impl TrashUndoReceipt {
    pub(super) fn capture(
        roots: &TrashWriteRoots,
        source_pin: &OwnedFd,
        source: &RegularMoveSource<'_>,
        source_type: FileType,
        storage_key: &OsStr,
        reservation: &SidecarReservation,
    ) -> io::Result<Self> {
        let cancel = Cancellation::default();
        roots.revalidate(&cancel)?;
        reservation.verify(roots)?;
        let observed_roots = observe_roots(roots)?;
        let parent = DirectoryObservation::capture(source.parent)?;
        let pinned = fs::fstat(source_pin)?;
        let source_version = content_observation(&pinned);
        let hard_link = HardLinkObservation::capture(source_pin, &pinned);
        let named = fs::statat(&roots.files.fd, storage_key, AtFlags::SYMLINK_NOFOLLOW)?;
        for stat in [&pinned, &named] {
            if identity(stat) != source.identity
                || FileType::from_raw_mode(stat.st_mode) != source_type
                || content_observation(stat) != source_version
            {
                return Err(changed());
            }
        }
        let sidecar =
            SidecarObservation::from_reserved(&fs::fstat(&reservation.fd)?, &reservation.expected)?;
        let witness = SidecarWitness::capture(&roots.info.fd, storage_key)?;
        let path = source.displayed_parent.join(source.name);
        if !witness.matches(&sidecar)
            || unambiguous_original_at(witness.bytes(), &roots.location)
                .is_none_or(|info| info.original != path)
        {
            return Err(changed());
        }
        roots.revalidate(&cancel)?;
        Ok(Self {
            location: roots.location.clone(),
            roots: observed_roots,
            parent,
            path,
            storage_key: storage_key.to_owned(),
            source_identity: source.identity,
            source_type,
            source_version,
            hard_link,
            sidecar,
        })
    }

    pub fn original_path(&self) -> &Path {
        &self.path
    }

    /// Restore only this witnessed payload to its witnessed original parent.
    /// An error means no payload was renamed by this call. Every Ok outcome
    /// means rename happened, so callers must retire the receipt without replay.
    pub fn restore(&self, cancel: &Cancellation) -> io::Result<HomeTrashRestoreOutcome> {
        self.prepare(cancel)?.restore(cancel)
    }

    /// Return location evidence only for a fully verified restore. Neither an
    /// uncertain output nor a metadata remnant grants this receipt's location.
    pub fn restore_with_receipt(
        &self,
        cancel: &Cancellation,
    ) -> io::Result<(HomeTrashRestoreOutcome, Option<TrashRestoredItem>)> {
        self.prepare(cancel)?
            .restore_with_receipt(cancel, || {}, || {})
    }

    /// Descriptor-free historical endpoints for an explicit journaled undo.
    pub fn storage_path(&self) -> PathBuf {
        self.location.root().join("files").join(&self.storage_key)
    }

    pub fn source_identity(&self) -> FileIdentity {
        self.source_identity
    }

    pub fn original_parent_identity(&self) -> FileIdentity {
        self.parent.identity
    }

    fn prepare(&self, cancel: &Cancellation) -> io::Result<HomeTrashRestorePlan> {
        check(cancel)?;
        let roots = TrashWriteRoots::open_at(&self.location, cancel)?;
        if observe_roots(&roots)? != self.roots {
            return Err(changed());
        }
        let source = fs::openat(
            &roots.files.fd,
            &self.storage_key,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            fs::Mode::empty(),
        )?;
        let stat = fs::fstat(&source)?;
        let source_version = content_observation(&stat);
        // Renaming another name of the same multiply-linked inode changes
        // ctime too. Birth time plus unchanged policy, size and mtime retain
        // the witness across that operation without accepting a reused inode.
        let same_hard_link = self.hard_link.as_ref().is_some_and(|expected| {
            HardLinkObservation::capture(&source, &stat).as_ref() == Some(expected)
                && source_version[0] == self.source_version[0]
                && source_version[3..] == self.source_version[3..]
        });
        if identity(&stat) != self.source_identity
            || FileType::from_raw_mode(stat.st_mode) != self.source_type
            || (source_version != self.source_version && !same_hard_link)
        {
            return Err(changed());
        }
        let sidecar = SidecarWitness::capture(&roots.info.fd, &self.storage_key)?;
        if !sidecar.matches(&self.sidecar)
            || unambiguous_original_at(sidecar.bytes(), &self.location)
                .is_none_or(|info| info.original != self.path)
        {
            return Err(changed());
        }
        let parent = DirectoryHandle::open_without_symlinks(
            self.path.parent().ok_or(io::ErrorKind::InvalidInput)?,
        )?;
        if DirectoryObservation::capture(&parent)? != self.parent {
            return Err(changed());
        }
        let plan = HomeTrashRestorePlan {
            roots,
            source,
            storage_key: self.storage_key.clone(),
            source_identity: self.source_identity,
            source_type: self.source_type,
            source_version,
            sidecar,
            path: self.path.clone(),
            parent,
        };
        plan.verify_before_publish(cancel)?;
        Ok(plan)
    }
}

/// Exact user-visible proposal. Holds the observed descriptors until explicit
/// confirmation or drop; callers cannot change its destination.
pub struct HomeTrashRestorePlan {
    roots: TrashWriteRoots,
    source: OwnedFd,
    storage_key: OsString,
    source_identity: FileIdentity,
    source_type: FileType,
    source_version: [i128; 5],
    sidecar: SidecarWitness,
    path: PathBuf,
    parent: DirectoryHandle,
}

/// Outcomes after the file's rename succeeded. A refusal is returned only
/// when this call did not rename any payload.
#[derive(Debug, Eq, PartialEq)]
pub enum HomeTrashRestoreOutcome {
    Restored,
    /// The original payload was verified, but metadata cleanup or namespace
    /// sync could not be confirmed. Leave any remainder and do not replay.
    RestoredWithMetadataRemnant,
    /// Rename succeeded, but the observed file could not be verified in
    /// the original directory. Retain metadata and do not undo or replay.
    RenamedUnverified,
}

fn check(cancel: &Cancellation) -> io::Result<()> {
    cancel
        .check()
        .map_err(|_| io::ErrorKind::Interrupted.into())
}

fn changed() -> io::Error {
    io::Error::other("the selected Trash entry or original directory changed")
}

/// The in-place destructive action accepts a deliberately stricter subset
/// than the freedesktop listing: other file managers do not agree on repeated
/// keys or groups. Require a single URI-escaped Path and date.
fn unambiguous_original_at(bytes: &[u8], location: &TrashLocation) -> Option<HomeTrashInfo> {
    if bytes.contains(&0) || std::str::from_utf8(bytes).is_err() {
        return None;
    }
    let mut lines = bytes
        .split(|byte| *byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line));
    if lines.next()? != b"[Trash Info]" {
        return None;
    }
    let (mut path, mut date) = (false, false);
    for line in lines {
        if line.is_empty() || line.starts_with(b"#") {
            continue;
        }
        if let Some(value) = line.strip_prefix(b"Path=") {
            if path
                || (location.is_home() && !value.starts_with(b"/"))
                || value
                    .iter()
                    .any(|byte| !matches!(*byte, b'!'..=b'~') || *byte == b'\\')
            {
                return None;
            }
            path = true;
        } else if line.starts_with(b"DeletionDate=") && !date {
            date = true;
        } else {
            // Includes repeated groups, duplicate aliases with spaces, and
            // noncanonical key syntax. Do not interpret those as a destination.
            return None;
        }
    }
    if !path || !date {
        return None;
    }
    parse_trash_info(bytes, location)
}

#[cfg(test)]
fn unambiguous_original(bytes: &[u8], data_home: &Path) -> Option<HomeTrashInfo> {
    unambiguous_original_at(bytes, &TrashLocation::home(data_home).ok()?)
}

impl HomeTrashRestorePlan {
    pub fn prepare(
        data_home: &Path,
        entry: &HomeTrashEntry,
        cancel: &Cancellation,
    ) -> io::Result<Self> {
        Self::prepare_at(&TrashLocation::home(data_home)?, entry, cancel)
    }

    /// Prepare a home or volume entry without creating directories or moving it.
    pub fn prepare_at(
        location: &TrashLocation,
        entry: &HomeTrashEntry,
        cancel: &Cancellation,
    ) -> io::Result<Self> {
        check(cancel)?;
        let source_type = trash_file_type(entry.kind)?;
        if !crate::mkdir::single_name(&entry.name) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let expected_info = entry.info.as_ref().ok_or(io::ErrorKind::InvalidData)?;
        let roots = TrashWriteRoots::open_at(location, cancel)?;
        if !entry.matches_location(location, &roots.trash)? {
            return Err(changed());
        }
        let source = fs::openat(
            &roots.files.fd,
            &entry.name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            fs::Mode::empty(),
        )?;
        let before = fs::fstat(&source)?;
        let source_version = content_observation(&before);
        if FileType::from_raw_mode(before.st_mode) != source_type || !entry.matches_payload(&before)
        {
            return Err(changed());
        }
        let sidecar = SidecarWitness::capture(&roots.info.fd, &entry.name)?;
        let info = unambiguous_original_at(sidecar.bytes(), location).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Trash metadata does not identify an unambiguous original path in this scope",
            )
        })?;
        if &info != expected_info {
            return Err(changed());
        }
        let path = info.original;
        let raw = path.as_os_str().as_bytes();
        if !path.is_absolute()
            || raw.contains(&0)
            || raw.ends_with(b"/")
            || raw.split(|byte| *byte == b'/').any(|part| part == b".")
            || path.components().any(|part| part == Component::ParentDir)
            || location.is_trash_path(&path)
            || path.file_name().is_none_or(|name| name.len() > 255)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let parent = DirectoryHandle::open_without_symlinks(
            path.parent().ok_or(io::ErrorKind::InvalidInput)?,
        )?;
        let plan = Self {
            roots,
            source,
            storage_key: entry.name.clone(),
            source_identity: entry.file,
            source_type,
            source_version,
            sidecar,
            path,
            parent,
        };
        plan.verify_before_publish(cancel)?;
        Ok(plan)
    }

    pub fn original_path(&self) -> &Path {
        &self.path
    }

    pub fn storage_key(&self) -> &OsStr {
        &self.storage_key
    }

    /// Held source and destination observations for immutable operation history.
    pub fn source_parent(&self) -> &DirectoryHandle {
        &self.roots.files
    }

    pub fn destination_parent(&self) -> &DirectoryHandle {
        &self.parent
    }

    pub fn source_identity(&self) -> FileIdentity {
        self.source_identity
    }

    /// Consume the confirmed plan and preserve exact verified output evidence.
    pub fn restore_observed(
        self,
        cancel: &Cancellation,
    ) -> io::Result<(HomeTrashRestoreOutcome, Option<TrashRestoredItem>)> {
        self.restore_with_receipt(cancel, || {}, || {})
    }

    /// Consume the exact confirmed plan. No overwrite, new directory,
    /// permanent payload unlink, cross-mount fallback, or automatic replay.
    pub fn restore(self, cancel: &Cancellation) -> io::Result<HomeTrashRestoreOutcome> {
        self.restore_with(cancel, || {}, || {})
    }

    fn restore_with_receipt(
        self,
        cancel: &Cancellation,
        before_publish: impl FnOnce(),
        after_publish: impl FnOnce(),
    ) -> io::Result<(HomeTrashRestoreOutcome, Option<TrashRestoredItem>)> {
        let path = self.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let name = self
            .path
            .file_name()
            .ok_or(io::ErrorKind::InvalidInput)?
            .to_owned();
        let item = TrashRestoredItem {
            directory: ObservedDirectory::capture(path.to_owned(), &self.parent),
            name,
            identity: self.source_identity,
            kind: match self.source_type {
                FileType::RegularFile => FileKind::Regular,
                FileType::Directory => FileKind::Directory,
                FileType::Symlink => FileKind::Symlink,
                _ => FileKind::Other,
            },
        };
        let outcome = self.restore_with(cancel, before_publish, after_publish)?;
        let restored = (outcome == HomeTrashRestoreOutcome::Restored).then_some(item);
        Ok((outcome, restored))
    }

    fn restore_with(
        self,
        cancel: &Cancellation,
        before_publish: impl FnOnce(),
        after_publish: impl FnOnce(),
    ) -> io::Result<HomeTrashRestoreOutcome> {
        let name = self.path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        before_publish();
        self.verify_before_publish(cancel)?;
        fs::renameat_with(
            &self.roots.files.fd,
            &self.storage_key,
            &self.parent.fd,
            name,
            RenameFlags::NOREPLACE,
        )?;
        after_publish();

        // Cancellation is no longer interpreted as a refusal. Rename can
        // change ctime, so check the still-held payload identity instead.
        let published = self.verify_parent().is_ok()
            && fs::statat(&self.parent.fd, name, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|stat| {
                FileType::from_raw_mode(stat.st_mode) == self.source_type
                    && identity(&stat) == self.source_identity
            });
        if !published {
            return Ok(HomeTrashRestoreOutcome::RenamedUnverified);
        }

        // This is not a namespace lock. Recheck exactly the metadata
        // observed before confirmation; do not touch the payload again.
        let removed = self.roots.revalidate(&Cancellation::default()).is_ok()
            && matches!(
                fs::statat(
                    &self.roots.files.fd,
                    &self.storage_key,
                    AtFlags::SYMLINK_NOFOLLOW,
                ),
                Err(Errno::NOENT)
            )
            && self.sidecar.verify(&self.roots.info.fd).is_ok()
            && fs::unlinkat(&self.roots.info.fd, self.sidecar.name(), AtFlags::empty()).is_ok();
        let synced = removed
            && (|| -> io::Result<()> {
                for directory in [
                    &self.parent,
                    &self.roots.files,
                    &self.roots.info,
                    &self.roots.trash,
                    &self.roots.data_home,
                ] {
                    super::sync_namespace(directory)?;
                }
                self.verify_parent()?;
                self.roots.revalidate(&Cancellation::default())?;
                let stat = fs::statat(&self.parent.fd, name, AtFlags::SYMLINK_NOFOLLOW)?;
                if identity(&stat) != self.source_identity
                    || FileType::from_raw_mode(stat.st_mode) != self.source_type
                {
                    return Err(changed());
                }
                Ok(())
            })()
            .is_ok();
        Ok(if synced {
            HomeTrashRestoreOutcome::Restored
        } else {
            HomeTrashRestoreOutcome::RestoredWithMetadataRemnant
        })
    }

    fn verify_before_publish(&self, cancel: &Cancellation) -> io::Result<()> {
        self.roots.revalidate(cancel)?;
        self.verify_parent()?;
        self.sidecar.verify(&self.roots.info.fd)?;
        let pinned = fs::fstat(&self.source)?;
        let named = fs::statat(
            &self.roots.files.fd,
            &self.storage_key,
            AtFlags::SYMLINK_NOFOLLOW,
        )?;
        for stat in [&pinned, &named] {
            if FileType::from_raw_mode(stat.st_mode) != self.source_type
                || identity(stat) != self.source_identity
                || content_observation(stat) != self.source_version
            {
                return Err(changed());
            }
        }
        match fs::statat(
            &self.parent.fd,
            self.path.file_name().ok_or(io::ErrorKind::InvalidInput)?,
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
            Err(Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
        check(cancel)
    }

    fn verify_parent(&self) -> io::Result<()> {
        let displayed = self.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let reopened = DirectoryHandle::open_without_symlinks(displayed)?;
        if reopened.identity() != self.parent.identity()
            || self.parent.identity() == self.roots.files.identity()
            || self.parent.identity() == self.roots.info.identity()
            || self.parent.identity() == self.roots.trash.identity()
        {
            return Err(changed());
        }
        require_user_controlled(&self.parent)?;
        require_user_controlled(&reopened)?;
        require_same_mount(&reopened, &self.parent)?;
        require_same_mount(&self.parent, &self.roots.files)
    }
}

#[cfg(test)]
mod undo_tests {
    use super::*;
    use crate::{FileKind, HomeTrashWriteOutcome, trash_item_at_with_undo};
    use std::{
        fs as disk,
        os::unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, symlink},
        },
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn restore_namespace_sync_failure_keeps_restored_bytes_without_completion_claim() {
        let fixture = Fixture::new();
        let name = OsStr::new("sync-fault");
        disk::write(fixture.original.join(name), b"restored payload").unwrap();
        let (receipt, _, _) = fixture.trash(name, FileKind::Regular);
        let (outcome, observed) = crate::trash_write::namespace_sync_probe::with_failure(|| {
            receipt.restore_with_receipt(&Cancellation::default())
        })
        .unwrap();
        assert_eq!(
            outcome,
            HomeTrashRestoreOutcome::RestoredWithMetadataRemnant
        );
        assert!(observed.is_none());
        assert_eq!(
            disk::read(fixture.original.join(name)).unwrap(),
            b"restored payload"
        );
        assert!(receipt.restore(&Cancellation::default()).is_err());
        assert_eq!(
            disk::read(fixture.original.join(name)).unwrap(),
            b"restored payload"
        );
    }

    #[test]
    fn restored_receipt_uses_exact_prepared_parent_and_native_item_metadata() {
        for kind in [FileKind::Regular, FileKind::Directory, FileKind::Symlink] {
            let fixture = Fixture::new();
            let name = OsStr::from_bytes(b"restored-\x80\n");
            let original = fixture.original.join(name);
            match kind {
                FileKind::Regular => disk::write(&original, b"payload").unwrap(),
                FileKind::Directory => disk::create_dir(&original).unwrap(),
                FileKind::Symlink => symlink("missing", &original).unwrap(),
                FileKind::Other => unreachable!(),
            }
            let before = disk::symlink_metadata(&original).unwrap();
            let expected = FileIdentity {
                device: before.dev(),
                inode: before.ino(),
            };
            let parent = DirectoryHandle::open_without_symlinks(&fixture.original)
                .unwrap()
                .identity();
            let (receipt, _, _) = fixture.trash(name, kind);
            let (outcome, item) = receipt
                .restore_with_receipt(&Cancellation::default())
                .unwrap();
            assert_eq!(outcome, HomeTrashRestoreOutcome::Restored);
            let item = item.expect("fully verified restore has a location receipt");
            assert_eq!(item.name, name);
            assert_eq!(item.identity, expected);
            assert_eq!(item.kind, kind);
            assert_eq!(item.directory.path, fixture.original);
            assert_eq!(item.directory.identity, parent);
        }
    }

    struct Fixture {
        root: PathBuf,
        original: PathBuf,
        data: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root =
                std::env::temp_dir().join(format!("jwm-trash-undo-{}-{nonce}", std::process::id()));
            for directory in [&root, &root.join("original"), &root.join("data")] {
                disk::DirBuilder::new()
                    .mode(0o700)
                    .create(directory)
                    .unwrap();
            }
            Self {
                original: root.join("original"),
                data: root.join("data"),
                root,
            }
        }

        fn trash(&self, name: &OsStr, kind: FileKind) -> (TrashUndoReceipt, PathBuf, PathBuf) {
            let parent = DirectoryHandle::open_without_symlinks(&self.original).unwrap();
            let metadata = disk::symlink_metadata(self.original.join(name)).unwrap();
            let source = RegularMoveSource {
                parent: &parent,
                displayed_parent: &self.original,
                name,
                identity: FileIdentity {
                    device: metadata.dev(),
                    inode: metadata.ino(),
                },
            };
            let before = open_fixture_descriptors(&self.root);
            let (outcome, receipt) = trash_item_at_with_undo(
                &TrashLocation::home(&self.data).unwrap(),
                source,
                kind,
                "2026-11-30T17:20:00",
                &Cancellation::default(),
            )
            .unwrap();
            let HomeTrashWriteOutcome::Moved { storage_key } = outcome else {
                panic!("the fixture move must be verified");
            };
            let receipt = receipt.expect("verified private fixture has undo evidence");
            assert_eq!(
                open_fixture_descriptors(&self.root),
                before,
                "idle receipts retain no fixture descriptors"
            );
            let payload = self.data.join("Trash/files").join(&storage_key);
            let mut sidecar_name = storage_key;
            sidecar_name.push(".trashinfo");
            (
                receipt,
                payload,
                self.data.join("Trash/info").join(sidecar_name),
            )
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = disk::remove_dir_all(&self.root);
        }
    }

    fn open_fixture_descriptors(root: &Path) -> usize {
        disk::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|entry| disk::read_link(entry.path()).ok())
            .filter(|target| target.starts_with(root))
            .count()
    }

    #[test]
    fn undo_receipt_refuses_conflict_then_explicitly_restores_the_exact_native_item() {
        let fixture = Fixture::new();
        let name = OsStr::from_bytes(b"raw %\x80.txt");
        let original = fixture.original.join(name);
        disk::write(&original, b"original data").unwrap();
        let inode = disk::metadata(&original).unwrap().ino();
        let (receipt, payload, sidecar) = fixture.trash(name, FileKind::Regular);
        assert_eq!(receipt.original_path(), original);
        disk::write(&original, b"conflicting new file").unwrap();
        assert_eq!(
            receipt
                .restore(&Cancellation::default())
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(disk::read(&original).unwrap(), b"conflicting new file");
        assert_eq!(disk::read(&payload).unwrap(), b"original data");
        disk::remove_file(&original).unwrap();
        let cancel = Cancellation::default();
        cancel.cancel();
        assert_eq!(
            receipt.restore(&cancel).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(
            receipt.restore(&Cancellation::default()).unwrap(),
            HomeTrashRestoreOutcome::Restored
        );
        assert_eq!(disk::metadata(&original).unwrap().ino(), inode);
        assert_eq!(disk::read(&original).unwrap(), b"original data");
        assert!(!payload.exists() && !sidecar.exists());
        assert!(receipt.restore(&Cancellation::default()).is_err());
    }

    #[test]
    fn undo_receipt_refuses_replaced_metadata_payload_and_original_parent() {
        for changed_part in ["sidecar", "payload", "parent", "files-root"] {
            let fixture = Fixture::new();
            let name = OsStr::new("selected");
            disk::write(fixture.original.join(name), b"retained exact data").unwrap();
            let (receipt, payload, sidecar) = fixture.trash(name, FileKind::Regular);
            match changed_part {
                "sidecar" => {
                    let bytes = disk::read(&sidecar).unwrap();
                    disk::rename(&sidecar, sidecar.with_extension("retained")).unwrap();
                    disk::write(&sidecar, bytes).unwrap();
                }
                "payload" => {
                    disk::rename(&payload, payload.with_extension("retained")).unwrap();
                    disk::write(&payload, b"retained exact data").unwrap();
                }
                "parent" => {
                    disk::rename(&fixture.original, fixture.root.join("old-parent")).unwrap();
                    disk::DirBuilder::new()
                        .mode(0o700)
                        .create(&fixture.original)
                        .unwrap();
                }
                "files-root" => {
                    let files = fixture.data.join("Trash/files");
                    disk::rename(&files, fixture.data.join("Trash/old-files")).unwrap();
                    disk::DirBuilder::new().mode(0o700).create(&files).unwrap();
                    disk::hard_link(
                        fixture
                            .data
                            .join("Trash/old-files")
                            .join(payload.file_name().unwrap()),
                        &payload,
                    )
                    .unwrap();
                }
                _ => unreachable!(),
            }
            assert!(
                receipt.restore(&Cancellation::default()).is_err(),
                "{changed_part}"
            );
            assert!(!fixture.original.join(name).exists());
            assert_eq!(disk::read(&payload).unwrap(), b"retained exact data");
            assert!(sidecar.exists());
        }
    }

    #[test]
    fn undo_receipts_preserve_directories_and_symbolic_links() {
        let fixture = Fixture::new();
        let name = OsStr::new("folder");
        disk::create_dir(fixture.original.join(name)).unwrap();
        disk::write(fixture.original.join(name).join("inner"), b"contents").unwrap();
        let (directory, _, _) = fixture.trash(name, FileKind::Directory);
        let outside = fixture.root.join("outside");
        disk::write(&outside, b"outside unchanged").unwrap();
        symlink(&outside, fixture.original.join("link")).unwrap();
        let (link, _, _) = fixture.trash(OsStr::new("link"), FileKind::Symlink);
        assert_eq!(
            directory.restore(&Cancellation::default()).unwrap(),
            HomeTrashRestoreOutcome::Restored
        );
        assert_eq!(
            link.restore(&Cancellation::default()).unwrap(),
            HomeTrashRestoreOutcome::Restored
        );
        assert_eq!(
            disk::read(fixture.original.join("folder/inner")).unwrap(),
            b"contents"
        );
        assert_eq!(
            disk::read_link(fixture.original.join("link")).unwrap(),
            outside
        );
        assert_eq!(disk::read(&outside).unwrap(), b"outside unchanged");
    }

    #[test]
    fn undo_receipts_restore_two_names_of_one_hard_linked_inode() {
        let fixture = Fixture::new();
        let first_path = fixture.original.join("first");
        let second_path = fixture.original.join("second");
        disk::write(&first_path, b"shared inode").unwrap();
        disk::hard_link(&first_path, &second_path).unwrap();
        let original_inode = disk::metadata(&first_path).unwrap().ino();
        let (first, first_payload, _) = fixture.trash(OsStr::new("first"), FileKind::Regular);
        let (second, _, _) = fixture.trash(OsStr::new("second"), FileKind::Regular);
        if first.hard_link.is_none() || second.hard_link.is_none() {
            // An unsupported birth-time witness keeps the strict version
            // policy. Observe a ctime change explicitly for that fallback.
            let changed =
                fs::fstat(fs::open(&first_payload, OFlags::PATH, fs::Mode::empty()).unwrap())
                    .unwrap();
            if content_observation(&changed) != first.source_version {
                assert!(first.restore(&Cancellation::default()).is_err());
            }
            return;
        }
        assert_eq!(
            first.restore(&Cancellation::default()).unwrap(),
            HomeTrashRestoreOutcome::Restored
        );
        assert_eq!(
            second.restore(&Cancellation::default()).unwrap(),
            HomeTrashRestoreOutcome::Restored
        );
        for path in [&first_path, &second_path] {
            let metadata = disk::metadata(path).unwrap();
            assert_eq!(metadata.ino(), original_inode);
            assert_eq!(metadata.nlink(), 2);
            assert_eq!(disk::read(path).unwrap(), b"shared inode");
        }
    }

    #[test]
    fn undo_hard_link_witness_refuses_modified_payload_and_without_birth_time_is_strict() {
        let fixture = Fixture::new();
        disk::write(fixture.original.join("first"), b"original").unwrap();
        disk::hard_link(
            fixture.original.join("first"),
            fixture.original.join("second"),
        )
        .unwrap();
        let (mut first, first_payload, _) = fixture.trash(OsStr::new("first"), FileKind::Regular);
        let (second, _, _) = fixture.trash(OsStr::new("second"), FileKind::Regular);
        let had_birth = first.hard_link.take();
        let current =
            fs::fstat(fs::open(&first_payload, OFlags::PATH, fs::Mode::empty()).unwrap()).unwrap();
        if content_observation(&current) != first.source_version {
            assert!(first.restore(&Cancellation::default()).is_err());
        }
        first.hard_link = had_birth;
        disk::write(&first_payload, b"edited payload with different length").unwrap();
        assert!(first.restore(&Cancellation::default()).is_err());
        assert!(second.restore(&Cancellation::default()).is_err());
        assert!(!fixture.original.join("first").exists());
        assert!(!fixture.original.join("second").exists());
        assert_eq!(
            disk::read(first_payload).unwrap(),
            b"edited payload with different length"
        );
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::*;
    use crate::parse_home_trash_info;

    #[test]
    fn restore_metadata_refuses_duplicate_path_even_if_stable() {
        let root = Path::new("/data");
        let base = b"[Trash Info]\nPath=/disposable/a/report\nDeletionDate=2026-11-27T16:26:36\n";
        for suffix in [
            b"Path=/disposable/b/report\n".as_slice(),
            b"Path = /disposable/b/report\n".as_slice(),
            b"[Trash Info]\nPath=/disposable/b/report\n".as_slice(),
        ] {
            let mut ambiguous = base.to_vec();
            ambiguous.extend_from_slice(suffix);
            let listing = parse_home_trash_info(&ambiguous, root).unwrap();
            assert_eq!(listing.original, Path::new("/disposable/a/report"));
            assert!(unambiguous_original(&ambiguous, root).is_none());
        }
    }

    #[test]
    fn restore_metadata_accepts_exact_percent_escaped_native_bytes() {
        let bytes = b"[Trash Info]\r\nPath=/data/dir/report%25-%80-%0A\r\nDeletionDate=2026-11-27T16:26:36\r\n";
        let info = unambiguous_original(bytes, Path::new("/data")).unwrap();
        assert_eq!(
            info.original.as_os_str().as_bytes(),
            b"/data/dir/report%-\x80-\n"
        );
    }
}

#[cfg(test)]
mod mutation_tests {
    use super::*;
    use std::{
        fs as disk,
        os::unix::fs::{DirBuilderExt, MetadataExt, symlink},
        time::{SystemTime, UNIX_EPOCH},
    };

    struct Fixture {
        root: PathBuf,
        data: PathBuf,
        original: PathBuf,
        payload: PathBuf,
        sidecar: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "jwm-restore-original-{}-{nonce}",
                std::process::id()
            ));
            disk::DirBuilder::new().mode(0o700).create(&root).unwrap();
            let data = root.join("data");
            let original = root
                .join("original")
                .join(OsStr::from_bytes(b"raw%-\x80-\n"));
            disk::create_dir(original.parent().unwrap()).unwrap();
            disk::create_dir_all(data.join("Trash/files")).unwrap();
            disk::create_dir(data.join("Trash/info")).unwrap();
            let payload = data.join("Trash/files/key-2");
            let sidecar = data.join("Trash/info/key-2.trashinfo");
            disk::write(&payload, b"retained exact bytes").unwrap();
            let info = crate::trash_info::encode_home_trash_info(&original, "2026-11-27T16:26:36")
                .unwrap();
            disk::write(&sidecar, info).unwrap();
            Self {
                root,
                data,
                original,
                payload,
                sidecar,
            }
        }

        fn row(&self) -> HomeTrashEntry {
            crate::list_home_trash(&self.data, &Cancellation::default())
                .unwrap()
                .entries
                .pop()
                .unwrap()
        }

        fn prepare(&self) -> HomeTrashRestorePlan {
            HomeTrashRestorePlan::prepare(&self.data, &self.row(), &Cancellation::default())
                .unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = disk::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn restore_original_preserves_inode_and_unrelated_entries() {
        let f = Fixture::new();
        let neighbor = f.payload.with_file_name("keep");
        let neighbor_sidecar = f.sidecar.with_file_name("keep.trashinfo");
        disk::write(&neighbor, b"other revision").unwrap();
        let neighbor_info = disk::read(&f.sidecar).unwrap();
        disk::write(&neighbor_sidecar, &neighbor_info).unwrap();
        let row = crate::list_home_trash(&f.data, &Cancellation::default())
            .unwrap()
            .entries
            .into_iter()
            .find(|row| row.name == "key-2")
            .unwrap();
        let cancel = Cancellation::default();
        let plan = HomeTrashRestorePlan::prepare(&f.data, &row, &cancel).unwrap();
        let inode = disk::metadata(&f.payload).unwrap().ino();
        assert_eq!(plan.original_path(), f.original.as_path());
        assert_eq!(plan.storage_key(), OsStr::new("key-2"));
        assert!(!f.original.exists());
        assert_eq!(
            plan.restore_with(&cancel, || {}, || cancel.cancel())
                .unwrap(),
            HomeTrashRestoreOutcome::Restored
        );
        assert_eq!(disk::metadata(&f.original).unwrap().ino(), inode);
        assert_eq!(disk::read(&f.original).unwrap(), b"retained exact bytes");
        assert!(!f.payload.exists() && !f.sidecar.exists());
        assert_eq!(disk::read(neighbor).unwrap(), b"other revision");
        assert_eq!(disk::read(neighbor_sidecar).unwrap(), neighbor_info);
    }

    #[test]
    fn restore_original_late_conflict_cancel_and_metadata_change_are_non_destructive() {
        let f = Fixture::new();
        let no_cancel = Cancellation::default();
        let sidecar = disk::read(&f.sidecar).unwrap();
        let collision = f.root.join("collision");
        disk::write(&collision, b"untouched").unwrap();
        assert_eq!(
            f.prepare()
                .restore_with(
                    &no_cancel,
                    || symlink(&collision, &f.original).unwrap(),
                    || {},
                )
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(disk::read_link(&f.original).unwrap(), collision);
        assert_eq!(disk::read(&collision).unwrap(), b"untouched");
        disk::remove_file(&f.original).unwrap();
        let cancel = Cancellation::default();
        assert_eq!(
            f.prepare()
                .restore_with(&cancel, || cancel.cancel(), || {})
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(disk::read(&f.sidecar).unwrap(), sidecar);
        let replaced = f.sidecar.with_extension("held");
        assert!(
            f.prepare()
                .restore_with(
                    &no_cancel,
                    || {
                        disk::rename(&f.sidecar, &replaced).unwrap();
                        disk::write(&f.sidecar, &sidecar).unwrap();
                    },
                    || {},
                )
                .is_err()
        );
        assert_eq!(disk::read(&f.sidecar).unwrap(), sidecar);
        assert_eq!(disk::read(&replaced).unwrap(), sidecar);
        assert_eq!(disk::read(&f.payload).unwrap(), b"retained exact bytes");
        assert!(!f.original.exists());
    }

    #[test]
    fn restore_original_ambiguous_record_refuses_mutation_but_can_recover_copy() {
        let f = Fixture::new();
        let other = f.root.join("alternate");
        disk::create_dir(&other).unwrap();
        let target_two = other.join("second");
        let mut ambiguous = disk::read(&f.sidecar).unwrap();
        ambiguous.extend_from_slice(b"Path = ");
        ambiguous.extend_from_slice(target_two.as_os_str().as_bytes());
        ambiguous.push(b'\n');
        disk::write(&f.sidecar, &ambiguous).unwrap();
        let row = f.row();
        let cancel = Cancellation::default();
        assert!(HomeTrashRestorePlan::prepare(&f.data, &row, &cancel).is_err());
        assert!(!f.original.exists() && !target_two.exists());
        assert_eq!(disk::read(&f.sidecar).unwrap(), ambiguous);
        assert_eq!(disk::read(&f.payload).unwrap(), b"retained exact bytes");
        crate::recover_home_trash_copy(&f.data, &row, &cancel).unwrap();
        assert_eq!(disk::read(&f.original).unwrap(), b"retained exact bytes");
        assert_eq!(disk::read(&f.sidecar).unwrap(), ambiguous);
        assert_eq!(disk::read(&f.payload).unwrap(), b"retained exact bytes");
        assert!(!target_two.exists());
    }

    #[test]
    fn restore_original_missing_parent_refuses_without_creation() {
        let f = Fixture::new();
        let parent = f.original.parent().unwrap();
        disk::remove_dir(parent).unwrap();
        let cancel = Cancellation::default();
        let sidecar_bytes = disk::read(&f.sidecar).unwrap();
        let error = HomeTrashRestorePlan::prepare(&f.data, &f.row(), &cancel)
            .err()
            .expect("restore must not create a missing parent");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!parent.exists());
        assert_eq!(disk::read(&f.sidecar).unwrap(), sidecar_bytes);
        assert_eq!(disk::read(&f.payload).unwrap(), b"retained exact bytes");
    }

    #[test]
    fn restore_original_verified_payload_retains_reclaimed_trash_record() {
        let f = Fixture::new();
        let cancel = Cancellation::default();
        let sidecar = disk::read(&f.sidecar).unwrap();
        let result = f
            .prepare()
            .restore_with_receipt(
                &cancel,
                || {},
                || disk::write(&f.payload, b"external new payload").unwrap(),
            )
            .unwrap();
        assert_eq!(
            result,
            (HomeTrashRestoreOutcome::RestoredWithMetadataRemnant, None)
        );
        assert_eq!(disk::read(&f.original).unwrap(), b"retained exact bytes");
        assert_eq!(disk::read(&f.payload).unwrap(), b"external new payload");
        assert_eq!(disk::read(&f.sidecar).unwrap(), sidecar);
    }

    #[test]
    fn restore_original_unverified_destination_preserves_metadata_without_rollback() {
        let f = Fixture::new();
        let elsewhere = f.root.join("another-existing-directory");
        disk::create_dir(&elsewhere).unwrap();
        let moved = elsewhere.join("retained");
        let cancel = Cancellation::default();
        let sidecar = disk::read(&f.sidecar).unwrap();
        let result = f
            .prepare()
            .restore_with_receipt(
                &cancel,
                || {},
                || disk::rename(&f.original, &moved).unwrap(),
            )
            .unwrap();
        assert_eq!(result, (HomeTrashRestoreOutcome::RenamedUnverified, None));
        assert!(!f.original.exists() && !f.payload.exists());
        assert_eq!(disk::read(&moved).unwrap(), b"retained exact bytes");
        assert_eq!(disk::read(&f.sidecar).unwrap(), sidecar);
    }
}
