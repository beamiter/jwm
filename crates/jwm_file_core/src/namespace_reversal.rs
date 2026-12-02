// Witness-checked, same-device namespace reversal without overwrite or deletion.
mod copy_undo;
use crate::{CopyObservation, DirectoryHandle, FileIdentity};
pub use copy_undo::{COPY_UNDO_VAULT, CopyUndoProof, reverse_copy_namespace_checkpointed};
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags, Stat},
    io::Errno,
};
use std::{
    ffi::{OsStr, OsString},
    io,
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NamespaceObservation {
    pub metadata: CopyObservation,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub links: u64,
}

impl NamespaceObservation {
    pub(crate) fn from_stat(stat: &Stat) -> Option<Self> {
        Some(Self {
            metadata: CopyObservation::from_stat(stat)?,
            mode: stat.st_mode,
            uid: stat.st_uid,
            gid: stat.st_gid,
            links: u64::try_from(i128::from(stat.st_nlink)).ok()?,
        })
    }
}

impl DirectoryHandle {
    /// Read the immediate namespace entry of a held directory, treating only
    /// an absent leaf as vacant and observing symlinks as entries.
    pub fn observe_namespace_child(
        &self,
        name: &OsStr,
    ) -> io::Result<Option<NamespaceObservation>> {
        if !crate::mkdir::single_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a single filename",
            ));
        }
        match fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => NamespaceObservation::from_stat(&stat)
                .map(Some)
                .ok_or_else(|| changed("namespace observation is invalid")),
            Err(Errno::NOENT) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NamespaceReversalRequest {
    pub source: PathBuf,
    pub source_parent: FileIdentity,
    pub destination: PathBuf,
    pub destination_parent: FileIdentity,
    pub expected: NamespaceObservation,
}

#[derive(Debug)]
pub enum NamespaceReversalOutcome {
    /// Rename and directory syncs succeeded, and both current names were
    /// checked against the continuously held inode. Use this refreshed
    /// observation for a separately authorized reverse/redo operation.
    Confirmed(NamespaceObservation),
    /// Rename succeeded; a sync or postcondition could not be confirmed.
    AppliedUnverified(io::Error),
    /// The publication syscall returned an ambiguous error. Do not replay it.
    PublicationUnconfirmed(io::Error),
}

struct Entry {
    parent: DirectoryHandle,
    parent_path: PathBuf,
    name: OsString,
}

fn changed(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn identity(stat: &Stat) -> FileIdentity {
    FileIdentity {
        device: stat.st_dev,
        inode: stat.st_ino,
    }
}

fn same_preserved_metadata(left: &Stat, right: &Stat) -> bool {
    identity(left) == identity(right)
        && left.st_mode == right.st_mode
        && left.st_uid == right.st_uid
        && left.st_gid == right.st_gid
        && left.st_nlink == right.st_nlink
        && left.st_size == right.st_size
        && left.st_mtime == right.st_mtime
        && left.st_mtime_nsec == right.st_mtime_nsec
}

/// Observe a current name only when it agrees with its still-held inode.
/// This observes metadata and never opens the entry's payload or a link target.
pub(crate) fn observe_named_pin(
    parent: &DirectoryHandle,
    name: &OsStr,
    pin: &OwnedFd,
) -> io::Result<NamespaceObservation> {
    let held = fs::fstat(pin)?;
    let named = fs::statat(&parent.fd, name, AtFlags::SYMLINK_NOFOLLOW)?;
    let held_observation = NamespaceObservation::from_stat(&held)
        .ok_or_else(|| changed("held namespace observation is invalid"))?;
    if !same_preserved_metadata(&held, &named)
        || NamespaceObservation::from_stat(&named) != Some(held_observation)
    {
        return Err(changed("namespace entry differs from the held inode"));
    }
    Ok(held_observation)
}

impl Entry {
    fn open(path: &Path, expected: FileIdentity) -> io::Result<Self> {
        let raw = path.as_os_str().as_bytes();
        if !path.is_absolute()
            || raw.len() > 4096
            || raw.contains(&0)
            || raw.ends_with(b"/")
            || raw.ends_with(b"/.")
            || path.components().any(|part| part == Component::ParentDir)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let parent_path = path.parent().ok_or(io::ErrorKind::InvalidInput)?.to_owned();
        let name = path
            .file_name()
            .ok_or(io::ErrorKind::InvalidInput)?
            .to_owned();
        if !crate::mkdir::single_name(&name) || name.len() > 255 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let parent = DirectoryHandle::open_without_symlinks(&parent_path)?;
        if parent.identity() != expected {
            return Err(changed("namespace reversal parent changed"));
        }
        Ok(Self {
            parent,
            parent_path,
            name,
        })
    }

    fn verify_parent(&self) -> io::Result<()> {
        let current = DirectoryHandle::open_without_symlinks(&self.parent_path)?;
        if current.identity() != self.parent.identity() {
            return Err(changed("namespace reversal parent changed"));
        }
        Ok(())
    }

    fn require_vacant(&self) -> io::Result<()> {
        match fs::statat(&self.parent.fd, &self.name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => Ok(()),
            Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
            Err(error) => Err(error.into()),
        }
    }
}

struct Prepared {
    source: Entry,
    destination: Entry,
    pin: OwnedFd,
    before: Stat,
}

impl Prepared {
    fn open(request: &NamespaceReversalRequest) -> io::Result<Self> {
        if request.expected.metadata.mtime_nanos >= 1_000_000_000
            || request.expected.metadata.ctime_nanos >= 1_000_000_000
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let source = Entry::open(&request.source, request.source_parent)?;
        let destination = Entry::open(&request.destination, request.destination_parent)?;
        if source.parent.identity().device != destination.parent.identity().device
            || request.expected.metadata.file.device != source.parent.identity().device
        {
            return Err(Errno::XDEV.into());
        }
        let pin = fs::openat(
            &source.parent.fd,
            &source.name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let before = fs::fstat(&pin)?;
        if !matches!(
            FileType::from_raw_mode(before.st_mode),
            FileType::RegularFile | FileType::Directory | FileType::Symlink
        ) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        if NamespaceObservation::from_stat(&before) != Some(request.expected) {
            return Err(changed("namespace reversal source observation changed"));
        }
        let prepared = Self {
            source,
            destination,
            pin,
            before,
        };
        prepared.verify_before_publish(request.expected)?;
        Ok(prepared)
    }

    fn verify_before_publish(&self, expected: NamespaceObservation) -> io::Result<()> {
        self.source.verify_parent()?;
        self.destination.verify_parent()?;
        self.destination.require_vacant()?;
        let observed = observe_named_pin(&self.source.parent, &self.source.name, &self.pin)?;
        let live = fs::fstat(&self.pin)?;
        if observed != expected
            || NamespaceObservation::from_stat(&live) != Some(expected)
            || !same_preserved_metadata(&self.before, &live)
        {
            return Err(changed("namespace reversal source changed before rename"));
        }
        Ok(())
    }

    fn confirm(
        &self,
        sync: &dyn Fn(&DirectoryHandle) -> io::Result<()>,
    ) -> io::Result<NamespaceObservation> {
        sync(&self.destination.parent)?;
        if self.source.parent.identity() != self.destination.parent.identity() {
            sync(&self.source.parent)?;
        }
        self.source.verify_parent()?;
        self.destination.verify_parent()?;
        self.source.require_vacant()?;
        let observed =
            observe_named_pin(&self.destination.parent, &self.destination.name, &self.pin)?;
        let live = fs::fstat(&self.pin)?;
        if !same_preserved_metadata(&self.before, &live)
            || NamespaceObservation::from_stat(&live) != Some(observed)
        {
            return Err(changed("namespace reversal item changed during rename"));
        }
        Ok(observed)
    }

    fn unchanged_after_rejection(&self, expected: NamespaceObservation) -> io::Result<()> {
        self.source.verify_parent()?;
        self.destination.verify_parent()?;
        if observe_named_pin(&self.source.parent, &self.source.name, &self.pin)? != expected {
            return Err(changed("source state is unclear after rename rejection"));
        }
        match fs::statat(
            &self.destination.parent.fd,
            &self.destination.name,
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(stat) if identity(&stat) == expected.metadata.file => {
                Err(changed("destination may contain the reversed item"))
            }
            Ok(_) => Ok(()),
            Err(Errno::NOENT) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

/// Read-only preflight for the selected entry and vacant destination name.
/// reverse_namespace repeats validation with newly held handles before acting.
pub fn validate_namespace_reversal(request: &NamespaceReversalRequest) -> io::Result<()> {
    Prepared::open(request).map(|_| ())
}

fn rename(source: &Entry, destination: &Entry) -> Result<(), Errno> {
    fs::renameat_with(
        &source.parent.fd,
        &source.name,
        &destination.parent.fd,
        &destination.name,
        RenameFlags::NOREPLACE,
    )
}

fn definitive_rejection(error: Errno) -> bool {
    matches!(
        error,
        Errno::EXIST
            | Errno::NOTEMPTY
            | Errno::XDEV
            | Errno::NOENT
            | Errno::NOTDIR
            | Errno::ISDIR
            | Errno::INVAL
            | Errno::ACCESS
            | Errno::PERM
            | Errno::ROFS
            | Errno::BUSY
            | Errno::NOSYS
            | Errno::OPNOTSUPP
    )
}

fn reverse_with(
    request: &NamespaceReversalRequest,
    publish: impl FnOnce(&Entry, &Entry) -> Result<(), Errno>,
    sync: &dyn Fn(&DirectoryHandle) -> io::Result<()>,
) -> io::Result<NamespaceReversalOutcome> {
    reverse_with_checkpoint(request, None, publish, sync)
}

fn reverse_with_checkpoint(
    request: &NamespaceReversalRequest,
    before_publish: Option<&dyn Fn() -> io::Result<()>>,
    publish: impl FnOnce(&Entry, &Entry) -> Result<(), Errno>,
    sync: &dyn Fn(&DirectoryHandle) -> io::Result<()>,
) -> io::Result<NamespaceReversalOutcome> {
    let prepared = Prepared::open(request)?;
    if let Some(before_publish) = before_publish {
        before_publish()?;
        prepared.verify_before_publish(request.expected)?;
    }
    match publish(&prepared.source, &prepared.destination) {
        Ok(()) => Ok(match prepared.confirm(sync) {
            Ok(observed) => NamespaceReversalOutcome::Confirmed(observed),
            Err(error) => NamespaceReversalOutcome::AppliedUnverified(error),
        }),
        Err(error)
            if definitive_rejection(error)
                && prepared.unchanged_after_rejection(request.expected).is_ok() =>
        {
            Err(error.into())
        }
        Err(error) => Ok(NamespaceReversalOutcome::PublicationUnconfirmed(
            error.into(),
        )),
    }
}

/// Move one exact observed entry to a vacant name on the same device.
/// Parent paths never traverse symlinks and the final symlink itself is moved.
/// This is an atomic no-replace rename, followed by namespace sync/verification.
/// Concurrent namespace writers can race the final source check; uncertain
/// outcomes grant no permission to retry or roll back. Payloads are not hashed.
pub fn reverse_namespace(
    request: &NamespaceReversalRequest,
) -> io::Result<NamespaceReversalOutcome> {
    reverse_with(request, rename, &DirectoryHandle::sync_entries)
}

/// Run a fallible durable checkpoint after initial validation, then revalidate
/// the original source and both parent routes using the held handles before
/// the no-replace syscall. Checkpoint/recheck errors mean no rename was tried.
pub fn reverse_namespace_checkpointed(
    request: &NamespaceReversalRequest,
    before_publish: &dyn Fn() -> io::Result<()>,
) -> io::Result<NamespaceReversalOutcome> {
    reverse_with_checkpoint(
        request,
        Some(before_publish),
        rename,
        &DirectoryHandle::sync_entries,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        fs as files,
        os::unix::{
            ffi::OsStringExt,
            fs::{DirBuilderExt, PermissionsExt, symlink},
        },
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    #[derive(Clone, Copy)]
    enum Kind {
        File,
        Directory,
        Link,
    }
    struct Fixture {
        root: PathBuf,
        request: NamespaceReversalRequest,
    }
    impl Fixture {
        fn new(kind: Kind) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "jwm-namespace-reversal-{}-{stamp}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            files::DirBuilder::new().mode(0o700).create(&root).unwrap();
            for name in ["from", "to"] {
                files::DirBuilder::new()
                    .mode(0o700)
                    .create(root.join(name))
                    .unwrap();
            }
            let source = root
                .join("from")
                .join(OsString::from_vec(b"source-%\x80\n".to_vec()));
            match kind {
                Kind::File => {
                    files::write(&source, b"source payload").unwrap();
                    files::set_permissions(&source, files::Permissions::from_mode(0o640)).unwrap();
                }
                Kind::Directory => {
                    files::DirBuilder::new()
                        .mode(0o750)
                        .create(&source)
                        .unwrap();
                    files::write(source.join("child"), b"child payload").unwrap();
                }
                Kind::Link => {
                    symlink(OsStr::from_bytes(b"../sentinel-\x82\n"), &source).unwrap();
                }
            }
            files::write(
                root.join(OsString::from_vec(b"sentinel-\x82\n".to_vec())),
                b"sentinel payload",
            )
            .unwrap();
            let from = DirectoryHandle::open_without_symlinks(&root.join("from")).unwrap();
            let to = DirectoryHandle::open_without_symlinks(&root.join("to")).unwrap();
            let expected = NamespaceObservation::from_stat(
                &fs::statat(
                    &from.fd,
                    source.file_name().unwrap(),
                    AtFlags::SYMLINK_NOFOLLOW,
                )
                .unwrap(),
            )
            .unwrap();
            Self {
                request: NamespaceReversalRequest {
                    source,
                    source_parent: from.identity(),
                    destination: root
                        .join("to")
                        .join(OsString::from_vec(b"restored-%\x81".to_vec())),
                    destination_parent: to.identity(),
                    expected,
                },
                root,
            }
        }
        fn observe(&self, path: &Path) -> NamespaceObservation {
            let parent = DirectoryHandle::open_without_symlinks(path.parent().unwrap()).unwrap();
            NamespaceObservation::from_stat(
                &fs::statat(
                    &parent.fd,
                    path.file_name().unwrap(),
                    AtFlags::SYMLINK_NOFOLLOW,
                )
                .unwrap(),
            )
            .unwrap()
        }
        fn assert_payload(&self, path: &Path, kind: Kind) {
            match kind {
                Kind::File => assert_eq!(files::read(path).unwrap(), b"source payload"),
                Kind::Directory => {
                    assert_eq!(files::read(path.join("child")).unwrap(), b"child payload")
                }
                Kind::Link => assert_eq!(
                    files::read_link(path).unwrap(),
                    Path::new(OsStr::from_bytes(b"../sentinel-\x82\n"))
                ),
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = files::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn exact_file_directory_and_link_reversal_produces_fresh_redo_witnesses() {
        for kind in [Kind::File, Kind::Directory, Kind::Link] {
            let fixture = Fixture::new(kind);
            let request = &fixture.request;
            validate_namespace_reversal(request).unwrap();
            fixture.assert_payload(&request.source, kind);
            assert!(files::symlink_metadata(&request.destination).is_err());
            let NamespaceReversalOutcome::Confirmed(output) = reverse_namespace(request).unwrap()
            else {
                panic!("reversal must be confirmed")
            };
            assert_eq!(output.metadata.file, request.expected.metadata.file);
            assert_eq!(output, fixture.observe(&request.destination));
            assert!(files::symlink_metadata(&request.source).is_err());
            fixture.assert_payload(&request.destination, kind);
            let redo = NamespaceReversalRequest {
                source: request.destination.clone(),
                source_parent: request.destination_parent,
                destination: request.source.clone(),
                destination_parent: request.source_parent,
                expected: output,
            };
            validate_namespace_reversal(&redo).unwrap();
            let NamespaceReversalOutcome::Confirmed(restored) = reverse_namespace(&redo).unwrap()
            else {
                panic!("redo must be confirmed")
            };
            assert_eq!(restored, fixture.observe(&request.source));
            assert_eq!(restored.metadata.file, request.expected.metadata.file);
            fixture.assert_payload(&request.source, kind);
            assert!(files::symlink_metadata(&request.destination).is_err());
            assert_eq!(
                files::read(
                    fixture
                        .root
                        .join(OsString::from_vec(b"sentinel-\x82\n".to_vec()))
                )
                .unwrap(),
                b"sentinel payload"
            );
        }
    }

    #[test]
    fn rejected_checkpoint_never_calls_the_publisher_or_namespace_sync() {
        let fixture = Fixture::new(Kind::File);
        let publishes = Cell::new(0);
        let syncs = Cell::new(0);
        let checkpoints = Cell::new(0);
        let checkpoint = || {
            checkpoints.set(checkpoints.get() + 1);
            Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "checkpoint refused",
            ))
        };
        let error = reverse_with_checkpoint(
            &fixture.request,
            Some(&checkpoint),
            |source, destination| {
                publishes.set(publishes.get() + 1);
                rename(source, destination)
            },
            &|parent| {
                syncs.set(syncs.get() + 1);
                parent.sync_entries()
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(checkpoints.get(), 1);
        assert_eq!(publishes.get(), 0);
        assert_eq!(syncs.get(), 0);
        assert_eq!(
            fixture.observe(&fixture.request.source),
            fixture.request.expected
        );
        assert!(!fixture.request.destination.exists());
        assert_eq!(
            reverse_namespace_checkpointed(&fixture.request, &checkpoint)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(checkpoints.get(), 2);
        fixture.assert_payload(&fixture.request.source, Kind::File);
        assert!(!fixture.request.destination.exists());
    }

    #[test]
    fn valid_checkpoint_runs_once_and_keeps_the_refreshed_redo_witness() {
        let fixture = Fixture::new(Kind::Link);
        let checkpoints = Cell::new(0);
        let result = reverse_namespace_checkpointed(&fixture.request, &|| {
            checkpoints.set(checkpoints.get() + 1);
            assert_eq!(
                fixture.observe(&fixture.request.source),
                fixture.request.expected
            );
            assert!(!fixture.request.destination.exists());
            Ok(())
        })
        .unwrap();
        assert_eq!(checkpoints.get(), 1);
        let NamespaceReversalOutcome::Confirmed(output) = result else {
            panic!("checkpointed reversal must be confirmed")
        };
        assert_eq!(fixture.observe(&fixture.request.destination), output);
        fixture.assert_payload(&fixture.request.destination, Kind::Link);
        let redo = NamespaceReversalRequest {
            source: fixture.request.destination.clone(),
            source_parent: fixture.request.destination_parent,
            destination: fixture.request.source.clone(),
            destination_parent: fixture.request.source_parent,
            expected: output,
        };
        assert!(matches!(
            reverse_namespace(&redo).unwrap(),
            NamespaceReversalOutcome::Confirmed(_)
        ));
        fixture.assert_payload(&fixture.request.source, Kind::Link);
    }

    #[test]
    fn source_changes_during_checkpoint_refuse_before_the_publisher() {
        for variant in 0..4 {
            let fixture = Fixture::new(Kind::File);
            let publishes = Cell::new(0);
            let result = reverse_with_checkpoint(
                &fixture.request,
                Some(&|| {
                    match variant {
                        0 => {
                            files::rename(
                                &fixture.request.source,
                                fixture.root.join("held-original"),
                            )
                            .unwrap();
                            files::write(&fixture.request.source, b"new occupant").unwrap();
                        }
                        1 => files::write(&fixture.request.source, b"edited and longer payload")
                            .unwrap(),
                        2 => files::set_permissions(
                            &fixture.request.source,
                            files::Permissions::from_mode(0o700),
                        )
                        .unwrap(),
                        _ => files::hard_link(
                            &fixture.request.source,
                            fixture.root.join("additional-link"),
                        )
                        .unwrap(),
                    }
                    Ok(())
                }),
                |source, destination| {
                    publishes.set(publishes.get() + 1);
                    rename(source, destination)
                },
                &DirectoryHandle::sync_entries,
            );
            assert!(result.is_err());
            assert_eq!(publishes.get(), 0);
            assert!(!fixture.request.destination.exists());
            match variant {
                0 => {
                    assert_eq!(
                        files::read(&fixture.request.source).unwrap(),
                        b"new occupant"
                    );
                    assert_eq!(
                        files::read(fixture.root.join("held-original")).unwrap(),
                        b"source payload"
                    );
                }
                1 => assert_eq!(
                    files::read(&fixture.request.source).unwrap(),
                    b"edited and longer payload"
                ),
                _ => fixture.assert_payload(&fixture.request.source, Kind::File),
            }
        }
    }

    #[test]
    fn destination_created_during_checkpoint_refuses_before_the_publisher() {
        for variant in 0..3 {
            let fixture = Fixture::new(Kind::File);
            let publishes = Cell::new(0);
            let result = reverse_with_checkpoint(
                &fixture.request,
                Some(&|| {
                    match variant {
                        0 => files::write(&fixture.request.destination, b"destination sentinel")
                            .unwrap(),
                        1 => files::DirBuilder::new()
                            .mode(0o700)
                            .create(&fixture.request.destination)
                            .unwrap(),
                        _ => symlink("missing-target", &fixture.request.destination).unwrap(),
                    }
                    Ok(())
                }),
                |source, destination| {
                    publishes.set(publishes.get() + 1);
                    rename(source, destination)
                },
                &DirectoryHandle::sync_entries,
            );
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(publishes.get(), 0);
            fixture.assert_payload(&fixture.request.source, Kind::File);
        }
        let fixture = Fixture::new(Kind::File);
        files::write(&fixture.request.destination, b"initial conflict").unwrap();
        let checkpoints = Cell::new(0);
        assert_eq!(
            reverse_namespace_checkpointed(&fixture.request, &|| {
                checkpoints.set(checkpoints.get() + 1);
                Ok(())
            })
            .unwrap_err()
            .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(checkpoints.get(), 0);
    }

    #[test]
    fn parent_rebinding_during_checkpoint_refuses_before_the_publisher() {
        for source_parent in [true, false] {
            for alias in [true, false] {
                let fixture = Fixture::new(Kind::File);
                let publishes = Cell::new(0);
                let path = if source_parent {
                    fixture.root.join("from")
                } else {
                    fixture.root.join("to")
                };
                let held = fixture.root.join("held-parent");
                let result = reverse_with_checkpoint(
                    &fixture.request,
                    Some(&|| {
                        files::rename(&path, &held).unwrap();
                        if alias {
                            symlink(&held, &path).unwrap();
                        } else {
                            files::DirBuilder::new().mode(0o700).create(&path).unwrap();
                        }
                        Ok(())
                    }),
                    |source, destination| {
                        publishes.set(publishes.get() + 1);
                        rename(source, destination)
                    },
                    &DirectoryHandle::sync_entries,
                );
                assert!(result.is_err());
                assert_eq!(publishes.get(), 0);
                let source = if source_parent {
                    held.join(fixture.request.source.file_name().unwrap())
                } else {
                    fixture.request.source.clone()
                };
                assert_eq!(files::read(source).unwrap(), b"source payload");
                assert!(!fixture.request.destination.exists());
            }
        }
    }

    #[test]
    fn source_replacement_edits_and_permission_changes_refuse_before_rename() {
        for variant in 0..3 {
            let fixture = Fixture::new(Kind::File);
            let source = &fixture.request.source;
            match variant {
                0 => {
                    files::rename(source, fixture.root.join("held-original")).unwrap();
                    files::write(source, b"source payload").unwrap();
                }
                1 => files::write(source, b"edited and longer payload").unwrap(),
                _ => files::set_permissions(source, files::Permissions::from_mode(0o700)).unwrap(),
            }
            let current = fixture.observe(source);
            if variant == 2 {
                // Model coalesced timestamps explicitly. A recorded mode must
                // still reject the edit when every CopyObservation field agrees.
                let mut same_tick = fixture.request.clone();
                same_tick.expected.metadata = current.metadata;
                assert_ne!(same_tick.expected.mode, current.mode);
                assert!(validate_namespace_reversal(&same_tick).is_err());
                assert!(reverse_namespace(&same_tick).is_err());
            }
            assert_ne!(
                current, fixture.request.expected,
                "the fixture must expose the changed source metadata"
            );
            assert!(validate_namespace_reversal(&fixture.request).is_err());
            assert!(reverse_namespace(&fixture.request).is_err());
            assert_eq!(fixture.observe(source), current);
            assert!(!fixture.request.destination.exists());
            if variant == 0 {
                assert_eq!(
                    files::read(fixture.root.join("held-original")).unwrap(),
                    b"source payload"
                );
            }
        }
    }

    #[test]
    fn every_existing_destination_kind_is_preserved_without_overwrite() {
        for variant in 0..3 {
            let fixture = Fixture::new(Kind::File);
            let target = &fixture.request.destination;
            match variant {
                0 => files::write(target, b"destination sentinel").unwrap(),
                1 => files::DirBuilder::new().mode(0o700).create(target).unwrap(),
                _ => symlink("missing-target", target).unwrap(),
            }
            let occupant = fixture.observe(target);
            assert_eq!(
                validate_namespace_reversal(&fixture.request)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::AlreadyExists
            );
            assert_eq!(
                reverse_namespace(&fixture.request).unwrap_err().kind(),
                io::ErrorKind::AlreadyExists
            );
            assert_eq!(fixture.observe(target), occupant);
            fixture.assert_payload(&fixture.request.source, Kind::File);
        }
    }

    #[test]
    fn replaced_parents_and_parent_symlinks_refuse_without_touching_either_tree() {
        for source_parent in [true, false] {
            for alias in [true, false] {
                let fixture = Fixture::new(Kind::File);
                let path = if source_parent {
                    fixture.root.join("from")
                } else {
                    fixture.root.join("to")
                };
                let held = fixture.root.join("held-parent");
                files::rename(&path, &held).unwrap();
                if alias {
                    symlink(&held, &path).unwrap();
                } else {
                    files::DirBuilder::new().mode(0o700).create(&path).unwrap();
                }
                assert!(validate_namespace_reversal(&fixture.request).is_err());
                assert!(reverse_namespace(&fixture.request).is_err());
                let source = if source_parent {
                    held.join(fixture.request.source.file_name().unwrap())
                } else {
                    fixture.request.source.clone()
                };
                assert_eq!(files::read(source).unwrap(), b"source payload");
                assert!(!fixture.request.destination.exists());
            }
        }
        let mut fixture = Fixture::new(Kind::File);
        symlink(&fixture.root, fixture.root.join("alias")).unwrap();
        fixture.request.source = fixture
            .root
            .join("alias/from")
            .join(fixture.request.source.file_name().unwrap());
        assert!(reverse_namespace(&fixture.request).is_err());
        assert!(!fixture.request.destination.exists());
    }

    #[test]
    fn cross_device_reversal_refuses_before_any_namespace_change() {
        let mut fixture = Fixture::new(Kind::File);
        let target = Path::new("/dev/shm").join(fixture.root.file_name().unwrap());
        files::DirBuilder::new()
            .mode(0o700)
            .create(&target)
            .unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = files::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(target.clone());
        let parent = DirectoryHandle::open_without_symlinks(&target).unwrap();
        assert_ne!(
            parent.identity().device,
            fixture.request.source_parent.device
        );
        fixture.request.destination = target.join("output");
        fixture.request.destination_parent = parent.identity();
        assert_eq!(
            reverse_namespace(&fixture.request)
                .unwrap_err()
                .raw_os_error(),
            Some(Errno::XDEV.raw_os_error())
        );
        fixture.assert_payload(&fixture.request.source, Kind::File);
        assert_eq!(files::read_dir(target).unwrap().count(), 0);
    }

    #[test]
    fn namespace_sync_failure_after_rename_is_an_applied_unverified_outcome() {
        for failure in [1, 2] {
            let fixture = Fixture::new(Kind::File);
            let calls = Cell::new(0);
            let result = reverse_with(&fixture.request, rename, &|parent| {
                calls.set(calls.get() + 1);
                if calls.get() == failure {
                    Err(io::Error::other("injected namespace sync failure"))
                } else {
                    parent.sync_entries()
                }
            })
            .unwrap();
            assert!(matches!(
                result,
                NamespaceReversalOutcome::AppliedUnverified(_)
            ));
            assert_eq!(calls.get(), failure);
            assert!(!fixture.request.source.exists());
            fixture.assert_payload(&fixture.request.destination, Kind::File);
        }
        let mut fixture = Fixture::new(Kind::File);
        fixture.request.destination = fixture.root.join("from/same-parent-output");
        fixture.request.destination_parent = fixture.request.source_parent;
        let calls = Cell::new(0);
        assert!(matches!(
            reverse_with(&fixture.request, rename, &|parent| {
                calls.set(calls.get() + 1);
                parent.sync_entries()
            })
            .unwrap(),
            NamespaceReversalOutcome::Confirmed(_)
        ));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn ambiguous_syscall_errors_remain_typed_even_if_the_rename_happened() {
        for applied in [false, true] {
            let fixture = Fixture::new(Kind::File);
            let result = reverse_with(
                &fixture.request,
                |source, destination| {
                    if applied {
                        rename(source, destination)?;
                    }
                    Err(Errno::IO)
                },
                &DirectoryHandle::sync_entries,
            )
            .unwrap();
            assert!(matches!(
                result,
                NamespaceReversalOutcome::PublicationUnconfirmed(_)
            ));
            let path = if applied {
                &fixture.request.destination
            } else {
                &fixture.request.source
            };
            fixture.assert_payload(path, Kind::File);
        }
    }

    #[test]
    fn late_destination_conflict_is_definitive_but_late_rebinding_is_unverified() {
        let fixture = Fixture::new(Kind::File);
        let error = reverse_with(
            &fixture.request,
            |source, destination| {
                files::write(&fixture.request.destination, b"late destination sentinel").unwrap();
                rename(source, destination)
            },
            &DirectoryHandle::sync_entries,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        fixture.assert_payload(&fixture.request.source, Kind::File);
        assert_eq!(
            files::read(&fixture.request.destination).unwrap(),
            b"late destination sentinel"
        );

        for replace_destination in [false, true] {
            let fixture = Fixture::new(Kind::File);
            let result = reverse_with(
                &fixture.request,
                |source, destination| {
                    rename(source, destination)?;
                    if replace_destination {
                        files::rename(
                            &fixture.request.destination,
                            fixture.root.join("held-output"),
                        )
                        .unwrap();
                        files::write(&fixture.request.destination, b"new occupant").unwrap();
                    } else {
                        files::write(&fixture.request.source, b"new occupant").unwrap();
                    }
                    Ok(())
                },
                &DirectoryHandle::sync_entries,
            )
            .unwrap();
            assert!(matches!(
                result,
                NamespaceReversalOutcome::AppliedUnverified(_)
            ));
            if replace_destination {
                assert_eq!(
                    files::read(fixture.root.join("held-output")).unwrap(),
                    b"source payload"
                );
                assert_eq!(
                    files::read(&fixture.request.destination).unwrap(),
                    b"new occupant"
                );
            } else {
                fixture.assert_payload(&fixture.request.destination, Kind::File);
                assert_eq!(
                    files::read(&fixture.request.source).unwrap(),
                    b"new occupant"
                );
            }
        }
    }

    #[test]
    fn malformed_paths_and_witnesses_refuse_without_mutation() {
        let fixture = Fixture::new(Kind::File);
        for variant in 0..5 {
            let mut request = fixture.request.clone();
            match variant {
                0 => request.source = PathBuf::from("relative/source"),
                1 => {
                    request.source = fixture
                        .root
                        .join("from/../from")
                        .join(request.source.file_name().unwrap())
                }
                2 => request.destination = fixture.root.join("to/"),
                3 => request.expected.metadata.ctime_nanos = 1_000_000_000,
                _ => {
                    request.destination_parent.inode =
                        request.destination_parent.inode.wrapping_add(1)
                }
            }
            assert!(reverse_namespace(&request).is_err());
        }
        fixture.assert_payload(&fixture.request.source, Kind::File);
        assert_eq!(files::read_dir(fixture.root.join("to")).unwrap().count(), 0);
    }
}
