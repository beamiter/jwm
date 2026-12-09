//! Read-only admission checks for an explicitly authorized replacement attempt.
//! These observations are not authorization: the caller must fence the original
//! worker and atomically replace journal provenance at the first fresh callback.
use crate::{
    Cancellation, CopySource, DirectoryHandle, FileIdentity, NamespaceObservation,
    RegularCopyCheckpoint, SymlinkMoveStage, TreeCopyPlan, TreeCopyStageCheckpoint,
};
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, Mode, OFlags, ResolveFlags, StatxFlags},
    io::Errno,
};
use std::{
    ffi::OsStr,
    io,
    os::unix::ffi::OsStrExt,
    path::{Component, Path},
};

pub struct MissingStageRoutes<'a> {
    pub source_parent: &'a DirectoryHandle,
    pub source_parent_path: &'a Path,
    pub expected_source_parent: FileIdentity,
    pub destination_parent: &'a DirectoryHandle,
    pub destination_parent_path: &'a Path,
    pub expected_destination_parent: FileIdentity,
    pub wrapper_name: &'a OsStr,
    pub wrapper_identity: FileIdentity,
    pub final_name: &'a OsStr,
}
fn changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "lost transfer provenance changed",
    )
}
fn check(cancel: &Cancellation) -> io::Result<()> {
    cancel
        .check()
        .map_err(|_| io::Error::new(io::ErrorKind::Interrupted, "restaging preflight cancelled"))
}
fn mount(fd: &impl rustix::fd::AsFd) -> io::Result<u64> {
    let info = fs::statx(fd, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)?;
    if info.stx_mask & StatxFlags::MNT_ID.bits() == 0 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(info.stx_mnt_id)
}
fn route(path: &Path, held: &DirectoryHandle, expected: FileIdentity) -> io::Result<()> {
    if !path.is_absolute()
        || path.components().any(|part| part == Component::ParentDir)
        || held.identity() != expected
    {
        return Err(changed());
    }
    let current = DirectoryHandle::open_without_symlinks(path)?;
    if current.identity() != expected || mount(&current.fd)? != mount(&held.fd)? {
        return Err(changed());
    }
    if std::fs::read_link(crate::copy::fd_path(&current.fd))?.as_os_str() != path.as_os_str() {
        return Err(changed());
    }
    Ok(())
}
fn absent(parent: &DirectoryHandle, name: &OsStr) -> io::Result<()> {
    match fs::statat(&parent.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Ok(()),
        Ok(_) => Err(changed()),
        Err(error) => Err(error.into()),
    }
}
/// Check exact canonical parent handles and absence of the old wrapper and final
/// basename. Dangling links and other occupants are never treated as absence.
pub fn check_missing_stage_routes(routes: &MissingStageRoutes<'_>) -> io::Result<()> {
    if !crate::mkdir::single_name(routes.wrapper_name)
        || routes.wrapper_name.len() > 255
        || !crate::mkdir::single_name(routes.final_name)
        || routes.final_name.len() > 255
        || routes.wrapper_name == routes.final_name
        || routes.wrapper_identity.device != routes.expected_destination_parent.device
    {
        return Err(changed());
    }
    route(
        routes.source_parent_path,
        routes.source_parent,
        routes.expected_source_parent,
    )?;
    route(
        routes.destination_parent_path,
        routes.destination_parent,
        routes.expected_destination_parent,
    )?;
    absent(routes.destination_parent, routes.wrapper_name)?;
    absent(routes.destination_parent, routes.final_name)?;
    route(
        routes.destination_parent_path,
        routes.destination_parent,
        routes.expected_destination_parent,
    )
}
/// Recheck the old absence proof while pinning the actual new private namespace.
/// A new name is mandatory; its inode may legitimately reuse the old inode.
pub fn check_fresh_stage_route(
    routes: &MissingStageRoutes<'_>,
    new_name: &OsStr,
    new_identity: FileIdentity,
) -> io::Result<()> {
    check_missing_stage_routes(routes)?;
    if !crate::mkdir::single_name(new_name)
        || new_name.len() > 255
        || new_name == routes.wrapper_name
        || new_name == routes.final_name
        || new_identity.device != routes.expected_destination_parent.device
    {
        return Err(changed());
    }
    let pin = fs::openat2(
        &routes.destination_parent.fd,
        new_name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?;
    let verify = || -> io::Result<()> {
        let held = fs::fstat(&pin)?;
        let named = fs::statat(
            &routes.destination_parent.fd,
            new_name,
            AtFlags::SYMLINK_NOFOLLOW,
        )?;
        if (FileIdentity {
            device: held.st_dev,
            inode: held.st_ino,
        }) != new_identity
            || held.st_dev != named.st_dev
            || held.st_ino != named.st_ino
            || FileType::from_raw_mode(named.st_mode) != FileType::Directory
            || held.st_uid != rustix::process::geteuid().as_raw()
            || !matches!(held.st_mode & 0o7777, 0o700 | 0o2700)
            || mount(&pin)? != mount(&routes.destination_parent.fd)?
        {
            return Err(changed());
        }
        Ok(())
    };
    verify()?;
    check_missing_stage_routes(routes)?;
    verify()
}
fn source_pin(
    routes: &MissingStageRoutes<'_>,
    name: &OsStr,
    expected: NamespaceObservation,
    kind: FileType,
) -> io::Result<OwnedFd> {
    if !crate::mkdir::single_name(name) || name.len() > 255 {
        return Err(changed());
    }
    let pin = fs::openat2(
        &routes.source_parent.fd,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?;
    verify_source_pin(routes, name, &pin, expected, kind)?;
    Ok(pin)
}
fn verify_source_pin(
    routes: &MissingStageRoutes<'_>,
    name: &OsStr,
    pin: &OwnedFd,
    expected: NamespaceObservation,
    kind: FileType,
) -> io::Result<()> {
    if FileType::from_raw_mode(expected.mode) != kind
        || NamespaceObservation::from_stat(&fs::fstat(pin)?) != Some(expected)
        || NamespaceObservation::from_stat(&fs::statat(
            &routes.source_parent.fd,
            name,
            AtFlags::SYMLINK_NOFOLLOW,
        )?) != Some(expected)
        || mount(pin)? != mount(&routes.source_parent.fd)?
    {
        return Err(changed());
    }
    Ok(())
}
/// Validate the original regular version without reading or recreating any stage.
pub fn preflight_regular_restaging(
    routes: &MissingStageRoutes<'_>,
    source: CopySource<'_>,
    saved: &RegularCopyCheckpoint,
    cancel: &Cancellation,
) -> io::Result<()> {
    check(cancel)?;
    check_missing_stage_routes(routes)?;
    if source.parent.identity() != routes.expected_source_parent
        || source.displayed_parent != routes.source_parent_path
        || mount(&source.parent.fd)? != mount(&routes.source_parent.fd)?
        || source.expected_file != saved.source.metadata.file
        || routes.wrapper_name != saved.staging_name
        || routes.wrapper_identity != saved.staging_identity
        || !routes
            .wrapper_name
            .as_bytes()
            .starts_with(b".jwm-files-part-")
        || saved.payload_identity.device != routes.expected_destination_parent.device
        || saved.payload_identity == saved.source.metadata.file
        || saved.synced_bytes > saved.source.metadata.size
    {
        return Err(changed());
    }
    let pin = source_pin(routes, source.name, saved.source, FileType::RegularFile)?;
    check_missing_stage_routes(routes)?;
    check(cancel)?;
    verify_source_pin(
        routes,
        source.name,
        &pin,
        saved.source,
        FileType::RegularFile,
    )
}
/// Rebuild only an exact original source manifest. A new generation may upgrade
/// old independent output aliases to current hard-link-preserving staging.
pub fn preflight_tree_restaging(
    routes: &MissingStageRoutes<'_>,
    source_name: &OsStr,
    saved: &TreeCopyStageCheckpoint,
    cancel: &Cancellation,
) -> io::Result<TreeCopyPlan> {
    check(cancel)?;
    check_missing_stage_routes(routes)?;
    if !crate::mkdir::single_name(source_name)
        || source_name.len() > 255
        || routes.wrapper_name != saved.wrapper_name
        || routes.wrapper_identity != saved.wrapper_identity
        || saved.source_parent != routes.expected_source_parent
        || !routes
            .wrapper_name
            .as_bytes()
            .starts_with(b".jwm-files-copy-")
        || saved.tree_identity.device != routes.expected_destination_parent.device
        || saved.work_identity.device != routes.expected_destination_parent.device
        || saved.completed > saved.entries
    {
        return Err(changed());
    }
    let path = routes.source_parent_path.join(source_name);
    let pin = fs::openat2(
        &routes.source_parent.fd,
        source_name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?;
    let observed = NamespaceObservation::from_stat(&fs::fstat(&pin)?).ok_or_else(changed)?;
    let plan = crate::plan_tree_copy(&path, observed.metadata.file, cancel)
        .map_err(|error| io::Error::other(format!("{error:?}")))?;
    if plan.entries.len() != saved.entries as usize
        || crate::tree_copy_resume_manifest::source_manifest(&plan, cancel)? != saved.manifest
    {
        return Err(changed());
    }
    crate::check_tree_copy_target(
        &plan,
        routes.destination_parent,
        routes.destination_parent_path,
        cancel,
    )
    .map_err(|error| io::Error::other(format!("{error:?}")))?;
    check_missing_stage_routes(routes)?;
    check(cancel)?;
    verify_source_pin(routes, source_name, &pin, observed, FileType::Directory)?;
    Ok(plan)
}
/// Validate the selected symbolic-link inode and its exact raw target bytes.
/// Absolute and dangling targets remain data; they are never resolved.
pub fn preflight_symlink_restaging(
    routes: &MissingStageRoutes<'_>,
    source_name: &OsStr,
    saved: &SymlinkMoveStage,
    cancel: &Cancellation,
) -> io::Result<()> {
    check(cancel)?;
    check_missing_stage_routes(routes)?;
    saved.validate()?;
    if routes.wrapper_name != saved.wrapper_name
        || routes.wrapper_identity != saved.wrapper_identity
        || saved.evidence.source_parent != routes.expected_source_parent
        || saved.evidence.destination_parent != routes.expected_destination_parent
    {
        return Err(changed());
    }
    let pin = source_pin(
        routes,
        source_name,
        saved.evidence.source,
        FileType::Symlink,
    )?;
    if fs::readlinkat(&pin, "", Vec::new())?.to_bytes() != saved.evidence.target.as_bytes() {
        return Err(changed());
    }
    check_missing_stage_routes(routes)?;
    check(cancel)?;
    verify_source_pin(
        routes,
        source_name,
        &pin,
        saved.evidence.source,
        FileType::Symlink,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        ffi::OsString,
        fs as files,
        os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };
    struct Fixture {
        root: PathBuf,
        source_path: PathBuf,
        destination_path: PathBuf,
        source: DirectoryHandle,
        destination: DirectoryHandle,
    }
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "jwm-restage-core-{}-{stamp}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            files::DirBuilder::new().mode(0o700).create(&root).unwrap();
            let source_path = root.join("source");
            let destination_path = root.join("destination");
            for path in [&source_path, &destination_path] {
                files::DirBuilder::new().mode(0o700).create(path).unwrap();
            }
            let source = DirectoryHandle::open_without_symlinks(&source_path).unwrap();
            let destination = DirectoryHandle::open_without_symlinks(&destination_path).unwrap();
            Self {
                root,
                source_path,
                destination_path,
                source,
                destination,
            }
        }
        fn routes<'a>(&'a self, name: &'a OsStr, identity: FileIdentity) -> MissingStageRoutes<'a> {
            MissingStageRoutes {
                source_parent: &self.source,
                source_parent_path: &self.source_path,
                expected_source_parent: self.source.identity(),
                destination_parent: &self.destination,
                destination_parent_path: &self.destination_path,
                expected_destination_parent: self.destination.identity(),
                wrapper_name: name,
                wrapper_identity: identity,
                final_name: OsStr::new("output"),
            }
        }
        fn ns(&self, name: &str) -> NamespaceObservation {
            NamespaceObservation::from_stat(
                &fs::statat(&self.source.fd, name, AtFlags::SYMLINK_NOFOLLOW).unwrap(),
            )
            .unwrap()
        }
        fn missing(&self) -> FileIdentity {
            FileIdentity {
                device: self.destination.identity().device,
                inode: u64::MAX - 7,
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = files::remove_dir_all(&self.root);
        }
    }
    #[test]
    fn regular_preflight_is_read_only_and_reappearing_names_or_source_mode_refuse() {
        let f = Fixture::new();
        files::write(f.source_path.join("input"), b"original bytes").unwrap();
        let source = f.ns("input");
        let saved = RegularCopyCheckpoint {
            staging_name: OsString::from(".jwm-files-part-lost"),
            staging_identity: f.missing(),
            payload_identity: FileIdentity {
                device: f.destination.identity().device,
                inode: u64::MAX - 8,
            },
            source,
            synced_bytes: 5,
        };
        let routes = f.routes(&saved.staging_name, saved.staging_identity);
        let selection = || CopySource {
            parent: &f.source,
            displayed_parent: &f.source_path,
            name: OsStr::new("input"),
            expected_file: source.metadata.file,
        };
        preflight_regular_restaging(&routes, selection(), &saved, &Cancellation::default())
            .unwrap();
        assert_eq!(files::read_dir(&f.destination_path).unwrap().count(), 0);
        symlink("missing", f.destination_path.join(&saved.staging_name)).unwrap();
        assert!(check_missing_stage_routes(&routes).is_err());
        files::remove_file(f.destination_path.join(&saved.staging_name)).unwrap();
        files::write(f.destination_path.join("output"), b"foreign final").unwrap();
        assert!(check_missing_stage_routes(&routes).is_err());
        assert_eq!(
            files::read(f.destination_path.join("output")).unwrap(),
            b"foreign final"
        );
        files::remove_file(f.destination_path.join("output")).unwrap();
        let mode = fs::statat(&f.source.fd, "input", AtFlags::SYMLINK_NOFOLLOW)
            .unwrap()
            .st_mode
            & 0o777;
        files::set_permissions(
            f.source_path.join("input"),
            files::Permissions::from_mode(mode ^ 0o100),
        )
        .unwrap();
        assert!(
            preflight_regular_restaging(&routes, selection(), &saved, &Cancellation::default())
                .is_err()
        );
        assert_eq!(
            files::read(f.source_path.join("input")).unwrap(),
            b"original bytes"
        );
    }
    #[test]
    fn tree_manifest_binds_raw_links_and_allows_new_hardlink_preservation_generation() {
        let f = Fixture::new();
        let root = f.source_path.join("tree");
        files::create_dir(&root).unwrap();
        files::write(root.join("file"), b"group bytes").unwrap();
        files::hard_link(root.join("file"), root.join("alias")).unwrap();
        symlink(OsStr::from_bytes(b"../missing-\x80"), root.join("link")).unwrap();
        let handle = DirectoryHandle::open_without_symlinks(&root).unwrap();
        let cancel = Cancellation::default();
        let plan = crate::plan_tree_copy(&root, handle.identity(), &cancel).unwrap();
        let saved = TreeCopyStageCheckpoint {
            source_parent: f.source.identity(),
            wrapper_name: OsString::from(".jwm-files-copy-lost"),
            wrapper_identity: f.missing(),
            tree_identity: f.missing(),
            work_identity: f.missing(),
            manifest: crate::tree_copy_resume_manifest::source_manifest(&plan, &cancel).unwrap(),
            entries: plan.entries.len() as u32,
            completed: 0,
            prefix_digest: [0; 32],
            candidate: None,
            member_regular: None,
            hard_links: false,
        };
        let routes = f.routes(&saved.wrapper_name, saved.wrapper_identity);
        let current =
            preflight_tree_restaging(&routes, OsStr::new("tree"), &saved, &cancel).unwrap();
        assert_eq!(current.entries, plan.entries);
        assert_eq!(files::read_dir(&f.destination_path).unwrap().count(), 0);
        files::remove_file(root.join("link")).unwrap();
        symlink("changed", root.join("link")).unwrap();
        assert!(preflight_tree_restaging(&routes, OsStr::new("tree"), &saved, &cancel).is_err());
    }
    #[test]
    fn fresh_stage_rechecks_canonical_routes_and_allows_reused_inode_at_new_name() {
        let f = Fixture::new();
        let name = OsStr::new(".jwm-files-part-new");
        let path = f.destination_path.join(name);
        files::DirBuilder::new().mode(0o2700).create(&path).unwrap();
        files::set_permissions(&path, files::Permissions::from_mode(0o2700)).unwrap();
        let new = DirectoryHandle::open_without_symlinks(&path).unwrap();
        let old = f.routes(OsStr::new(".jwm-files-part-old"), new.identity());
        check_fresh_stage_route(&old, name, new.identity()).unwrap();
        files::set_permissions(&path, files::Permissions::from_mode(0o777)).unwrap();
        assert!(check_fresh_stage_route(&old, name, new.identity()).is_err());
        files::set_permissions(&path, files::Permissions::from_mode(0o700)).unwrap();
        let moved = f.root.join("held-source");
        files::rename(&f.source_path, &moved).unwrap();
        symlink(&moved, &f.source_path).unwrap();
        assert!(check_missing_stage_routes(&old).is_err());
        assert!(path.is_dir());
    }
    #[test]
    fn symlink_preflight_keeps_absolute_and_non_utf8_targets_as_data() {
        let f = Fixture::new();
        let raw = OsStr::from_bytes(b"/missing/absolute-\x80");
        symlink(raw, f.source_path.join("link")).unwrap();
        let source = f.ns("link");
        let saved = SymlinkMoveStage {
            evidence: crate::SymlinkMoveEvidence {
                source,
                source_parent: f.source.identity(),
                destination_parent: f.destination.identity(),
                target: raw.to_owned(),
            },
            wrapper_name: OsString::from(".jwm-files-part-link"),
            wrapper_identity: f.missing(),
            candidate: NamespaceObservation {
                metadata: crate::CopyObservation {
                    file: FileIdentity {
                        device: f.destination.identity().device,
                        inode: u64::MAX - 9,
                    },
                    ..source.metadata
                },
                uid: rustix::process::geteuid().as_raw(),
                ..source
            },
        };
        let routes = f.routes(&saved.wrapper_name, saved.wrapper_identity);
        preflight_symlink_restaging(
            &routes,
            OsStr::new("link"),
            &saved,
            &Cancellation::default(),
        )
        .unwrap();
        assert_eq!(files::read_dir(&f.destination_path).unwrap().count(), 0);
        files::remove_file(f.source_path.join("link")).unwrap();
        symlink("changed", f.source_path.join("link")).unwrap();
        assert!(
            preflight_symlink_restaging(
                &routes,
                OsStr::new("link"),
                &saved,
                &Cancellation::default()
            )
            .is_err()
        );
    }
}
