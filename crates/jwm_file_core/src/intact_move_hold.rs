//! Read-only, continuously pinned access to an intact move source hold.
use crate::{
    Cancellation, DirectoryHandle, InterruptedMoveSource, NamespaceObservation, TreeCopyPlan,
};
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, Mode, OFlags, ResolveFlags, StatxFlags},
    io::Errno,
};
use std::{
    ffi::{OsStr, OsString},
    io,
    os::unix::ffi::OsStrExt,
    path::{Component, Path},
};

pub struct IntactMoveHold {
    request: InterruptedMoveSource,
    original_parent: DirectoryHandle,
    holder: DirectoryHandle,
    holder_name: OsString,
    pin: OwnedFd,
    held: NamespaceObservation,
    raw: Option<OsString>,
    plan: Option<TreeCopyPlan>,
    physical: Option<[u8; 32]>,
    content: Option<[u8; 32]>,
}
fn changed() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "intact source hold changed")
}
fn observation(fd: &impl rustix::fd::AsFd) -> io::Result<NamespaceObservation> {
    NamespaceObservation::from_stat(&fs::fstat(fd)?).ok_or_else(changed)
}
fn check(cancel: &Cancellation) -> io::Result<()> {
    cancel
        .check()
        .map_err(|_| io::Error::new(io::ErrorKind::Interrupted, "hold preflight cancelled"))
}
fn mount(fd: &impl rustix::fd::AsFd) -> io::Result<u64> {
    let value = fs::statx(fd, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)?;
    if value.stx_mask & StatxFlags::MNT_ID.bits() == 0 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(value.stx_mnt_id)
}
fn children(directory: &DirectoryHandle) -> io::Result<Vec<OsString>> {
    let fd = fs::openat(
        &directory.fd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mut result = Vec::new();
    for entry in fs::Dir::read_from(&fd)? {
        let entry = entry?;
        if !matches!(entry.file_name().to_bytes(), b"." | b"..") {
            result.push(OsStr::from_bytes(entry.file_name().to_bytes()).to_owned());
        }
    }
    Ok(result)
}
impl IntactMoveHold {
    pub fn parent(&self) -> &DirectoryHandle {
        &self.holder
    }
    pub fn parent_path(&self) -> &Path {
        self.request.hold.parent().expect("validated hold parent")
    }
    pub fn name(&self) -> &OsStr {
        OsStr::new("item")
    }
    pub fn observation(&self) -> NamespaceObservation {
        self.held
    }
    pub fn tree_plan(&self) -> Option<&TreeCopyPlan> {
        self.plan.as_ref()
    }
    pub fn physical_manifest(&self) -> Option<[u8; 32]> {
        self.physical
    }
    /// Cheap checks suitable for each durable checkpoint. No tree scan.
    pub fn check_binding(&self) -> io::Result<()> {
        let original_path = self.request.original.parent().ok_or_else(changed)?;
        let current = DirectoryHandle::open_without_symlinks(original_path)?;
        if current.identity() != self.request.original_parent
            || mount(&current.fd)? != mount(&self.original_parent.fd)?
        {
            return Err(changed());
        }
        let route = fs::openat2(
            &self.original_parent.fd,
            &self.holder_name,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )?;
        let holder = observation(&route)?;
        if holder.metadata.file != self.request.hold_parent
            || self.holder.identity() != self.request.hold_parent
            || holder.uid != rustix::process::geteuid().as_raw()
            || !matches!(holder.mode & 0o7777, 0o700 | 0o2700)
            || children(&self.holder)? != [OsString::from("item")]
        {
            return Err(changed());
        }
        match fs::statat(
            &self.original_parent.fd,
            self.request.original.file_name().ok_or_else(changed)?,
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Err(Errno::NOENT) => {}
            Ok(stat)
                if (crate::FileIdentity {
                    device: stat.st_dev,
                    inode: stat.st_ino,
                }) != self.request.identity => {}
            _ => return Err(changed()),
        }
        let named_pin = fs::openat2(
            &self.holder.fd,
            "item",
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )?;
        if observation(&named_pin)? != self.held || mount(&named_pin)? != mount(&self.holder.fd)? {
            return Err(changed());
        }
        if observation(&self.pin)? != self.held
            || NamespaceObservation::from_stat(&fs::statat(
                &self.holder.fd,
                "item",
                AtFlags::SYMLINK_NOFOLLOW,
            )?) != Some(self.held)
            || mount(&self.pin)? != mount(&self.holder.fd)?
        {
            return Err(changed());
        }
        if let Some(raw) = &self.raw
            && fs::readlinkat(&self.pin, "", Vec::new())?.to_bytes() != raw.as_bytes()
        {
            return Err(changed());
        }
        Ok(())
    }
    /// Full validation is reserved for admission or publication boundaries.
    pub fn revalidate(&self, cancel: &Cancellation) -> io::Result<()> {
        check(cancel)?;
        self.check_binding()?;
        if let Some(expected) = self.content {
            use std::io::Read;
            let mut file = std::fs::File::from(fs::open(
                crate::copy::fd_path(&self.pin),
                OFlags::RDONLY | OFlags::CLOEXEC,
                Mode::empty(),
            )?);
            if observation(&file)? != self.held {
                return Err(changed());
            }
            let mut hash = crate::checksum::Sha256::new();
            let mut bytes = [0; 128 * 1024];
            loop {
                check(cancel)?;
                let count = file.read(&mut bytes)?;
                if count == 0 {
                    break;
                }
                hash.update(&bytes[..count]);
            }
            if hash.finalize() != expected || observation(&file)? != self.held {
                return Err(changed());
            }
        }
        if let (Some(plan), Some(expected)) = (&self.plan, self.physical)
            && crate::tree_copy_resume_manifest::source_manifest(plan, cancel)? != expected
        {
            return Err(changed());
        }
        check(cancel)?;
        self.check_binding()
    }
}
fn open(
    request: &InterruptedMoveSource,
    original: NamespaceObservation,
    kind: FileType,
    raw: Option<&OsStr>,
) -> io::Result<IntactMoveHold> {
    if !request.original.is_absolute()
        || !request.hold.is_absolute()
        || request
            .original
            .components()
            .chain(request.hold.components())
            .any(|part| part == Component::ParentDir)
        || request.identity != original.metadata.file
        || FileType::from_raw_mode(original.mode) != kind
        || request.hold.file_name() != Some(OsStr::new("item"))
    {
        return Err(changed());
    }
    let source_parent = request.original.parent().ok_or_else(changed)?;
    let holder_path = request.hold.parent().ok_or_else(changed)?;
    if holder_path.parent() != Some(source_parent)
        || !request
            .original
            .file_name()
            .is_some_and(crate::mkdir::single_name)
    {
        return Err(changed());
    }
    let name = holder_path
        .file_name()
        .filter(|name| {
            crate::mkdir::single_name(name)
                && name.as_bytes().starts_with(b".jwm-files-move-")
                && name.len() > b".jwm-files-move-".len()
        })
        .ok_or_else(changed)?;
    let original_parent = DirectoryHandle::open_without_symlinks(source_parent)?;
    if original_parent.identity() != request.original_parent {
        return Err(changed());
    }
    let holder = DirectoryHandle::from_directory_fd(fs::openat2(
        &original_parent.fd,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?)?;
    if holder.identity() != request.hold_parent {
        return Err(changed());
    }
    let pin = fs::openat2(
        &holder.fd,
        "item",
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?;
    let held = observation(&pin)?;
    let mut adjusted = held;
    adjusted.metadata.ctime_seconds = original.metadata.ctime_seconds;
    adjusted.metadata.ctime_nanos = original.metadata.ctime_nanos;
    if adjusted != original {
        return Err(changed());
    }
    let value = IntactMoveHold {
        request: request.clone(),
        original_parent,
        holder,
        holder_name: name.to_owned(),
        pin,
        held,
        raw: raw.map(OsStr::to_owned),
        plan: None,
        physical: None,
        content: None,
    };
    value.check_binding()?;
    Ok(value)
}
pub fn open_intact_regular_move_hold(
    request: &InterruptedMoveSource,
    original: NamespaceObservation,
    verified_held: NamespaceObservation,
    content_sha256: [u8; 32],
    cancel: &Cancellation,
) -> io::Result<IntactMoveHold> {
    check(cancel)?;
    let mut value = open(request, original, FileType::RegularFile, None)?;
    if value.held != verified_held {
        return Err(changed());
    }
    value.content = Some(content_sha256);
    value.revalidate(cancel)?;
    Ok(value)
}
pub fn open_intact_symlink_move_hold(
    request: &InterruptedMoveSource,
    original: NamespaceObservation,
    raw: &OsStr,
) -> io::Result<IntactMoveHold> {
    if raw.is_empty() || raw.len() > 4095 || raw.as_bytes().contains(&0) {
        return Err(changed());
    }
    open(request, original, FileType::Symlink, Some(raw))
}
pub fn open_intact_tree_move_hold(
    request: &InterruptedMoveSource,
    original: NamespaceObservation,
    original_manifest: [u8; 32],
    cancel: &Cancellation,
) -> io::Result<IntactMoveHold> {
    check(cancel)?;
    let mut value = open(request, original, FileType::Directory, None)?;
    let plan = crate::plan_tree_copy(&request.hold, request.identity, cancel)
        .map_err(|error| io::Error::other(format!("{error:?}")))?;
    if crate::tree_copy_resume_manifest::relocated_source_manifest(
        &plan,
        &request.original,
        request.original_parent,
        original,
        cancel,
    )? != original_manifest
    {
        return Err(changed());
    }
    let physical = crate::tree_copy_resume_manifest::source_manifest(&plan, cancel)?;
    value.plan = Some(plan);
    value.physical = Some(physical);
    value.revalidate(cancel)?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CopyDestination, CopySource, FileIdentity, MoveCheckpoint, SymlinkCopyOutcome,
        SymlinkCopyPhase,
    };
    use std::{
        fs as files,
        os::unix::fs::{DirBuilderExt, symlink},
        sync::atomic::{AtomicU64, Ordering},
    };
    struct Fixture {
        root: std::path::PathBuf,
        source: DirectoryHandle,
        destination: DirectoryHandle,
        request: InterruptedMoveSource,
    }
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "jwm-intact-hold-{}-{stamp}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            files::DirBuilder::new().mode(0o700).create(&root).unwrap();
            let source = DirectoryHandle::open_without_symlinks(&root).unwrap();
            let target = root.join("destination");
            files::DirBuilder::new()
                .mode(0o700)
                .create(&target)
                .unwrap();
            let destination = DirectoryHandle::open_without_symlinks(&target).unwrap();
            let holder = root.join(".jwm-files-move-fixture");
            files::DirBuilder::new()
                .mode(0o700)
                .create(&holder)
                .unwrap();
            let parent = DirectoryHandle::open_without_symlinks(&holder)
                .unwrap()
                .identity();
            Self {
                request: InterruptedMoveSource {
                    original: root.join("original"),
                    original_parent: source.identity(),
                    hold: holder.join("item"),
                    hold_parent: parent,
                    identity: FileIdentity {
                        device: 0,
                        inode: 0,
                    },
                },
                root,
                source,
                destination,
            }
        }
        fn take(&mut self) -> NamespaceObservation {
            let ns = NamespaceObservation::from_stat(
                &fs::statat(&self.source.fd, "original", AtFlags::SYMLINK_NOFOLLOW).unwrap(),
            )
            .unwrap();
            self.request.identity = ns.metadata.file;
            files::rename(&self.request.original, &self.request.hold).unwrap();
            ns
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = files::remove_dir_all(&self.root);
        }
    }
    #[test]
    fn regular_hold_needs_exact_prepared_snapshot_and_hash_not_ctime_normalization_alone() {
        let mut f = Fixture::new();
        files::write(&f.request.original, b"verified held bytes").unwrap();
        let original = f.take();
        let held = NamespaceObservation::from_stat(
            &fs::statat(
                &DirectoryHandle::open_without_symlinks(f.request.hold.parent().unwrap())
                    .unwrap()
                    .fd,
                "item",
                AtFlags::SYMLINK_NOFOLLOW,
            )
            .unwrap(),
        )
        .unwrap();
        let mut hash = crate::checksum::Sha256::new();
        hash.update(b"verified held bytes");
        let hash = hash.finalize();
        let value = open_intact_regular_move_hold(
            &f.request,
            original,
            held,
            hash,
            &Cancellation::default(),
        )
        .unwrap();
        value.check_binding().unwrap();
        value.revalidate(&Cancellation::default()).unwrap();
        assert!(
            open_intact_regular_move_hold(
                &f.request,
                original,
                held,
                [0; 32],
                &Cancellation::default()
            )
            .is_err()
        );
        files::write(&f.request.hold, b"modified held bytes").unwrap();
        assert!(value.revalidate(&Cancellation::default()).is_err());
        assert_eq!(
            files::read(&f.request.hold).unwrap(),
            b"modified held bytes"
        );
    }
    #[test]
    fn complete_tree_hold_exposes_physical_manifest_and_refuses_partial_or_extra_holder_entries() {
        let mut f = Fixture::new();
        files::create_dir(&f.request.original).unwrap();
        files::write(f.request.original.join("file"), b"tree bytes").unwrap();
        symlink(
            OsStr::from_bytes(b"../missing-\x80"),
            f.request.original.join("link"),
        )
        .unwrap();
        let root = DirectoryHandle::open_without_symlinks(&f.request.original).unwrap();
        let plan = crate::plan_tree_copy(
            &f.request.original,
            root.identity(),
            &Cancellation::default(),
        )
        .unwrap();
        let digest =
            crate::tree_copy_resume_manifest::source_manifest(&plan, &Cancellation::default())
                .unwrap();
        let original = f.take();
        let held =
            open_intact_tree_move_hold(&f.request, original, digest, &Cancellation::default())
                .unwrap();
        assert!(held.tree_plan().is_some());
        assert!(held.physical_manifest().is_some());
        held.check_binding().unwrap();
        files::write(f.request.hold.parent().unwrap().join("unrelated"), b"keep").unwrap();
        assert!(held.check_binding().is_err());
        files::remove_file(f.request.hold.parent().unwrap().join("unrelated")).unwrap();
        files::remove_file(f.request.hold.join("file")).unwrap();
        assert!(held.revalidate(&Cancellation::default()).is_err());
        assert!(f.request.hold.join("link").symlink_metadata().is_ok());
    }
    #[test]
    fn symlink_copy_from_held_item_uses_original_basename_without_retiring_source() {
        let mut f = Fixture::new();
        let raw = OsStr::from_bytes(b"/missing/absolute-\x80");
        symlink(raw, &f.request.original).unwrap();
        let original = f.take();
        files::write(&f.request.original, b"foreign original slot").unwrap();
        let held = open_intact_symlink_move_hold(&f.request, original, raw).unwrap();
        let path = f.root.join("destination");
        let outcome = crate::copy_symlink_resumable_with_receipt(
            CopySource {
                parent: held.parent(),
                displayed_parent: held.parent_path(),
                name: held.name(),
                expected_file: original.metadata.file,
            },
            &f.destination,
            CopyDestination {
                displayed_parent: &path,
                name: OsStr::new("final-name"),
            },
            SymlinkCopyPhase {
                saved: None,
                publication_gated: false,
            },
            &Cancellation::default(),
            &|_| {},
            &|event| {
                held.check_binding()?;
                match event {
                    MoveCheckpoint::SymlinkStaging(_) | MoveCheckpoint::SymlinkPublished => {}
                    MoveCheckpoint::PublicationCandidate { name, .. }
                    | MoveCheckpoint::SymlinkDestinationSynced { name, .. } => {
                        assert_eq!(name, OsStr::new("final-name"))
                    }
                    _ => panic!("copy-only path must not retire or move a source"),
                };
                Ok(())
            },
        )
        .unwrap();
        assert!(matches!(outcome, SymlinkCopyOutcome::Synced { .. }));
        held.revalidate(&Cancellation::default()).unwrap();
        assert_eq!(
            files::read_link(path.join("final-name"))
                .unwrap()
                .as_os_str(),
            raw
        );
        assert!(f.request.hold.symlink_metadata().is_ok());
        assert_eq!(
            files::read(&f.request.original).unwrap(),
            b"foreign original slot"
        );
        files::remove_file(&f.request.original).unwrap();
        files::hard_link(&f.request.hold, &f.request.original).unwrap();
        assert!(held.check_binding().is_err());
    }
}
