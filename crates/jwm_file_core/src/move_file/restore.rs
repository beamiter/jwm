//! Explicit restoration of one identity-bound, unmodified move source hold.
//! The caller must require durable bound-retirement evidence and absence of a
//! source-deletion-started marker. Filesystem checks alone cannot prove that a
//! directory still contains every member of its original tree.
use crate::{DirectoryHandle, FileIdentity};
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags, ResolveFlags},
    io::Errno,
    process::geteuid,
};
use std::{
    ffi::OsStr,
    io,
    os::unix::ffi::OsStrExt,
    path::{Component, PathBuf},
};

/// Construct only from an explicitly authorized, bound retirement snapshot
/// whose source-deletion marker is absent. These are historical observations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InterruptedMoveSource {
    pub original: PathBuf,
    pub original_parent: FileIdentity,
    pub hold: PathBuf,
    pub hold_parent: FileIdentity,
    pub identity: FileIdentity,
}

#[derive(Debug)]
pub enum MoveSourceRestoreOutcome {
    Restored,
    /// Rename succeeded, but namespace sync or a post-condition was uncertain.
    RestoredUnverified(io::Error),
    /// A syscall error does not establish whether a rename occurred.
    RenameUnconfirmed(io::Error),
}

struct Selection<'a> {
    original_parent: DirectoryHandle,
    hold_parent: DirectoryHandle,
    pin: OwnedFd,
    original_name: &'a OsStr,
    hold_name: &'a OsStr,
}

fn changed(message: &'static str) -> io::Error {
    io::Error::other(message)
}

fn identity(stat: &fs::Stat) -> FileIdentity {
    FileIdentity {
        device: stat.st_dev,
        inode: stat.st_ino,
    }
}

fn directory(fd: &DirectoryHandle, expected: FileIdentity, private: bool) -> io::Result<()> {
    let stat = fs::fstat(&fd.fd)?;
    if identity(&stat) != expected {
        return Err(changed("interrupted move directory identity changed"));
    }
    if stat.st_uid != geteuid().as_raw()
        || stat.st_mode & 0o022 != 0
        || (private && stat.st_mode & 0o777 != 0o700)
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "interrupted move directory is not private and owned",
        ));
    }
    Ok(())
}

fn ordinary(stat: &fs::Stat, expected: FileIdentity) -> io::Result<()> {
    if identity(stat) != expected {
        return Err(changed("interrupted move source identity changed"));
    }
    if !matches!(
        FileType::from_raw_mode(stat.st_mode),
        FileType::RegularFile | FileType::Directory | FileType::Symlink
    ) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "interrupted move source type is unsupported",
        ));
    }
    Ok(())
}

fn original_free(parent: &DirectoryHandle, name: &OsStr) -> io::Result<()> {
    match fs::statat(&parent.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Ok(()),
        Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        Err(error) => Err(error.into()),
    }
}

fn hold_directory(parent: &DirectoryHandle, name: &OsStr) -> io::Result<DirectoryHandle> {
    DirectoryHandle::from_directory_fd(fs::openat2(
        &parent.fd,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?)
}

impl<'a> Selection<'a> {
    fn open(plan: &'a InterruptedMoveSource) -> io::Result<Self> {
        if !plan.original.is_absolute()
            || !plan.hold.is_absolute()
            || plan
                .original
                .components()
                .chain(plan.hold.components())
                .any(|part| part == Component::ParentDir)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let parent_path = plan.original.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let original_name = plan
            .original
            .file_name()
            .filter(|name| crate::mkdir::single_name(name))
            .ok_or(io::ErrorKind::InvalidInput)?;
        let hold_path = plan.hold.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let hold_name = hold_path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        if hold_path.parent() != Some(parent_path)
            || plan.hold.file_name() != Some(OsStr::new("item"))
            || !hold_name.as_bytes().starts_with(b".jwm-files-move-")
            || hold_name.as_bytes().len() <= b".jwm-files-move-".len()
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let original_parent = DirectoryHandle::open_without_symlinks(parent_path)?;
        directory(&original_parent, plan.original_parent, false)?;
        let hold_parent = hold_directory(&original_parent, hold_name)?;
        directory(&hold_parent, plan.hold_parent, true)?;
        let pin = fs::openat2(
            &hold_parent.fd,
            "item",
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )?;
        ordinary(&fs::fstat(&pin)?, plan.identity)?;
        original_free(&original_parent, original_name)?;
        let selected = Self {
            original_parent,
            hold_parent,
            pin,
            original_name,
            hold_name,
        };
        selected.revalidate(plan)?;
        Ok(selected)
    }

    fn parents(&self, plan: &InterruptedMoveSource) -> io::Result<()> {
        let original = DirectoryHandle::open_without_symlinks(plan.original.parent().unwrap())?;
        directory(&original, plan.original_parent, false)?;
        let hold = hold_directory(&self.original_parent, self.hold_name)?;
        directory(&hold, plan.hold_parent, true)?;
        directory(&self.original_parent, plan.original_parent, false)?;
        directory(&self.hold_parent, plan.hold_parent, true)
    }

    fn revalidate(&self, plan: &InterruptedMoveSource) -> io::Result<()> {
        self.parents(plan)?;
        ordinary(&fs::fstat(&self.pin)?, plan.identity)?;
        ordinary(
            &fs::statat(&self.hold_parent.fd, "item", AtFlags::SYMLINK_NOFOLLOW)?,
            plan.identity,
        )?;
        original_free(&self.original_parent, self.original_name)
    }

    fn after_restore(&self, plan: &InterruptedMoveSource) -> io::Result<()> {
        self.parents(plan)?;
        ordinary(&fs::fstat(&self.pin)?, plan.identity)?;
        ordinary(
            &fs::statat(
                &self.original_parent.fd,
                self.original_name,
                AtFlags::SYMLINK_NOFOLLOW,
            )?,
            plan.identity,
        )?;
        match fs::statat(&self.hold_parent.fd, "item", AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => Ok(()),
            Ok(_) => Err(changed("interrupted move hold changed after restore")),
            Err(error) => Err(error.into()),
        }
    }
}

/// A read-only, noncreating snapshot. Authorization also requires the caller's
/// durable provenance and source-deletion marker check. Restore checks again.
pub fn validate_interrupted_move_source(plan: &InterruptedMoveSource) -> io::Result<()> {
    Selection::open(plan).map(|_| ())
}

/// Move exactly the retained source back to its original free name. The private
/// wrapper remains, including unrelated entries. No destination copy is accessed.
/// Err means validation or a positively rejected rename. Uncertain rename/sync
/// boundaries are explicit outcomes and never authorize replay or deletion.
pub fn restore_interrupted_move_source(
    plan: &InterruptedMoveSource,
) -> io::Result<MoveSourceRestoreOutcome> {
    restore_with(
        plan,
        |selected| {
            fs::renameat_with(
                &selected.hold_parent.fd,
                "item",
                &selected.original_parent.fd,
                selected.original_name,
                RenameFlags::NOREPLACE,
            )
        },
        DirectoryHandle::sync_entries,
    )
}

fn restore_with(
    plan: &InterruptedMoveSource,
    rename: impl FnOnce(&Selection<'_>) -> Result<(), Errno>,
    sync: impl Fn(&DirectoryHandle) -> io::Result<()>,
) -> io::Result<MoveSourceRestoreOutcome> {
    let selected = Selection::open(plan)?;
    selected.revalidate(plan)?;
    if let Err(error) = rename(&selected) {
        if matches!(
            error,
            Errno::EXIST
                | Errno::ACCESS
                | Errno::PERM
                | Errno::ROFS
                | Errno::INVAL
                | Errno::NOENT
                | Errno::NOTDIR
                | Errno::ISDIR
                | Errno::NOTEMPTY
                | Errno::XDEV
                | Errno::BUSY
                | Errno::NOSYS
                | Errno::OPNOTSUPP
        ) {
            return Err(error.into());
        }
        let _ = sync(&selected.original_parent);
        let _ = sync(&selected.hold_parent);
        return Ok(MoveSourceRestoreOutcome::RenameUnconfirmed(error.into()));
    }
    // Attempt both syncs even when the first fails. The rename already happened.
    let original_sync = sync(&selected.original_parent);
    let hold_sync = sync(&selected.hold_parent);
    let verified = selected.after_restore(plan);
    match original_sync.and(hold_sync).and(verified) {
        Ok(()) => Ok(MoveSourceRestoreOutcome::Restored),
        Err(error) => Ok(MoveSourceRestoreOutcome::RestoredUnverified(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::RefCell,
        fs as files,
        os::unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
        },
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    struct Fixture {
        root: PathBuf,
        plan: InterruptedMoveSource,
        kind: FileType,
    }
    impl Fixture {
        fn new(kind: FileType) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "jwm-source-restore-{}-{nonce}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            files::DirBuilder::new().mode(0o700).create(&root).unwrap();
            let wrapper = root.join(".jwm-files-move-fixture");
            files::DirBuilder::new()
                .mode(0o700)
                .create(&wrapper)
                .unwrap();
            let hold = wrapper.join("item");
            match kind {
                FileType::RegularFile => files::write(&hold, b"retained original bytes").unwrap(),
                FileType::Directory => {
                    files::DirBuilder::new().mode(0o700).create(&hold).unwrap();
                    files::write(hold.join("inner"), b"retained original bytes").unwrap();
                }
                FileType::Symlink => symlink(OsStr::from_bytes(b"../missing-\x81"), &hold).unwrap(),
                _ => unreachable!(),
            }
            files::write(root.join("target-copy"), b"destination copy must stay").unwrap();
            let plan = InterruptedMoveSource {
                original: root.join(OsStr::from_bytes(b"source-%\x80")),
                original_parent: fid(&root),
                hold_parent: fid(&wrapper),
                identity: fid(&hold),
                hold,
            };
            Self { root, plan, kind }
        }
        fn payload(&self, path: &std::path::Path) {
            assert_eq!(fid(path), self.plan.identity);
            match self.kind {
                FileType::RegularFile => {
                    assert_eq!(files::read(path).unwrap(), b"retained original bytes")
                }
                FileType::Directory => assert_eq!(
                    files::read(path.join("inner")).unwrap(),
                    b"retained original bytes"
                ),
                FileType::Symlink => assert_eq!(
                    files::read_link(path).unwrap().as_os_str(),
                    OsStr::from_bytes(b"../missing-\x81")
                ),
                _ => unreachable!(),
            }
            assert_eq!(
                files::read(self.root.join("target-copy")).unwrap(),
                b"destination copy must stay"
            );
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = files::remove_dir_all(&self.root);
        }
    }
    fn fid(path: &std::path::Path) -> FileIdentity {
        let stat = files::symlink_metadata(path).unwrap();
        FileIdentity {
            device: stat.dev(),
            inode: stat.ino(),
        }
    }

    #[test]
    fn exact_restore_preserves_wrapper_and_other_entries_for_regular_directory_and_link() {
        for kind in [
            FileType::RegularFile,
            FileType::Directory,
            FileType::Symlink,
        ] {
            let fixture = Fixture::new(kind);
            let wrapper = fixture.plan.hold.parent().unwrap();
            files::write(wrapper.join("unrelated"), b"unrelated wrapper entry").unwrap();
            validate_interrupted_move_source(&fixture.plan).unwrap();
            fixture.payload(&fixture.plan.hold);
            assert!(files::symlink_metadata(&fixture.plan.original).is_err());
            assert!(matches!(
                restore_interrupted_move_source(&fixture.plan).unwrap(),
                MoveSourceRestoreOutcome::Restored
            ));
            fixture.payload(&fixture.plan.original);
            assert!(files::symlink_metadata(&fixture.plan.hold).is_err());
            assert_eq!(fid(wrapper), fixture.plan.hold_parent);
            assert_eq!(
                files::read(wrapper.join("unrelated")).unwrap(),
                b"unrelated wrapper entry"
            );
            assert!(restore_interrupted_move_source(&fixture.plan).is_err());
            fixture.payload(&fixture.plan.original);
        }
    }

    #[test]
    fn restore_requires_no_destination_copy() {
        let fixture = Fixture::new(FileType::RegularFile);
        files::remove_file(fixture.root.join("target-copy")).unwrap();
        validate_interrupted_move_source(&fixture.plan).unwrap();
        assert!(matches!(
            restore_interrupted_move_source(&fixture.plan).unwrap(),
            MoveSourceRestoreOutcome::Restored
        ));
        assert_eq!(fid(&fixture.plan.original), fixture.plan.identity);
        assert!(!fixture.root.join("target-copy").exists());
        assert!(fixture.plan.hold.parent().unwrap().is_dir());
    }

    #[test]
    fn original_occupants_and_dangling_links_are_never_overwritten() {
        for kind in [
            FileType::RegularFile,
            FileType::Directory,
            FileType::Symlink,
        ] {
            let fixture = Fixture::new(FileType::RegularFile);
            match kind {
                FileType::RegularFile => {
                    files::write(&fixture.plan.original, b"foreign occupant").unwrap()
                }
                FileType::Directory => files::create_dir(&fixture.plan.original).unwrap(),
                FileType::Symlink => symlink("missing-foreign", &fixture.plan.original).unwrap(),
                _ => unreachable!(),
            }
            let foreign = fid(&fixture.plan.original);
            assert_eq!(
                validate_interrupted_move_source(&fixture.plan)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::AlreadyExists
            );
            assert_eq!(
                restore_interrupted_move_source(&fixture.plan)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::AlreadyExists
            );
            assert_eq!(fid(&fixture.plan.original), foreign);
            fixture.payload(&fixture.plan.hold);
        }
    }

    #[test]
    fn stale_parent_wrapper_and_source_identities_block_restore() {
        for changed in 0..3 {
            let fixture = Fixture::new(FileType::RegularFile);
            let mut plan = fixture.plan.clone();
            match changed {
                0 => plan.original_parent.inode = plan.original_parent.inode.wrapping_add(1),
                1 => plan.hold_parent.inode = plan.hold_parent.inode.wrapping_add(1),
                _ => plan.identity.inode = plan.identity.inode.wrapping_add(1),
            }
            assert!(validate_interrupted_move_source(&plan).is_err());
            assert!(restore_interrupted_move_source(&plan).is_err());
            fixture.payload(&fixture.plan.hold);
            assert!(!fixture.plan.original.exists());
        }
    }

    #[test]
    fn snapshot_is_rechecked_after_original_or_hold_replacement() {
        let fixture = Fixture::new(FileType::RegularFile);
        validate_interrupted_move_source(&fixture.plan).unwrap();
        files::write(&fixture.plan.original, b"new occupant after approval").unwrap();
        assert_eq!(
            restore_interrupted_move_source(&fixture.plan)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        fixture.payload(&fixture.plan.hold);
        let fixture = Fixture::new(FileType::RegularFile);
        validate_interrupted_move_source(&fixture.plan).unwrap();
        let saved = fixture.root.join("pinned-source-remains");
        files::rename(&fixture.plan.hold, &saved).unwrap();
        files::write(&fixture.plan.hold, b"foreign replacement").unwrap();
        assert!(restore_interrupted_move_source(&fixture.plan).is_err());
        assert_eq!(
            files::read(&fixture.plan.hold).unwrap(),
            b"foreign replacement"
        );
        fixture.payload(&saved);
    }

    #[test]
    fn symlink_ancestors_wrapper_links_and_unprotected_wrapper_modes_are_rejected() {
        let fixture = Fixture::new(FileType::RegularFile);
        let alias = fixture.root.with_extension("alias");
        symlink(&fixture.root, &alias).unwrap();
        let plan = InterruptedMoveSource {
            original: alias.join(fixture.plan.original.file_name().unwrap()),
            hold: alias.join(".jwm-files-move-fixture/item"),
            ..fixture.plan.clone()
        };
        assert!(restore_interrupted_move_source(&plan).is_err());
        files::remove_file(alias).unwrap();
        let wrapper = fixture.plan.hold.parent().unwrap();
        let held = fixture.root.join("held-wrapper");
        files::rename(wrapper, &held).unwrap();
        symlink(&held, wrapper).unwrap();
        assert!(restore_interrupted_move_source(&fixture.plan).is_err());
        files::remove_file(wrapper).unwrap();
        files::rename(&held, wrapper).unwrap();
        files::set_permissions(wrapper, files::Permissions::from_mode(0o777)).unwrap();
        assert!(restore_interrupted_move_source(&fixture.plan).is_err());
        files::set_permissions(wrapper, files::Permissions::from_mode(0o700)).unwrap();
        fixture.payload(&fixture.plan.hold);
    }

    #[test]
    fn hold_must_be_the_bound_immediate_private_item_and_paths_must_not_traverse() {
        let fixture = Fixture::new(FileType::RegularFile);
        for (original, hold) in [
            (fixture.root.join("../escape"), fixture.plan.hold.clone()),
            (
                fixture.plan.original.clone(),
                fixture.root.join("other/item"),
            ),
            (
                fixture.plan.original.clone(),
                fixture.root.join(".jwm-files-move-fixture/other"),
            ),
            (PathBuf::from("relative"), fixture.plan.hold.clone()),
        ] {
            let plan = InterruptedMoveSource {
                original,
                hold,
                ..fixture.plan.clone()
            };
            assert_eq!(
                restore_interrupted_move_source(&plan).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        fixture.payload(&fixture.plan.hold);
    }

    #[test]
    fn post_rename_sync_failure_preserves_data_and_attempts_both_namespaces() {
        let fixture = Fixture::new(FileType::RegularFile);
        let synced = RefCell::new(Vec::new());
        let result = restore_with(
            &fixture.plan,
            |selected| {
                fs::renameat_with(
                    &selected.hold_parent.fd,
                    "item",
                    &selected.original_parent.fd,
                    selected.original_name,
                    RenameFlags::NOREPLACE,
                )
            },
            |directory| {
                synced.borrow_mut().push(directory.identity());
                if directory.identity() == fixture.plan.original_parent {
                    Err(io::Error::other("injected original namespace sync failure"))
                } else {
                    directory.sync_entries()
                }
            },
        )
        .unwrap();
        assert!(matches!(
            result,
            MoveSourceRestoreOutcome::RestoredUnverified(_)
        ));
        assert_eq!(
            *synced.borrow(),
            [fixture.plan.original_parent, fixture.plan.hold_parent]
        );
        fixture.payload(&fixture.plan.original);
        assert_eq!(
            fid(fixture.plan.hold.parent().unwrap()),
            fixture.plan.hold_parent
        );
    }

    #[test]
    fn ambiguous_rename_error_is_not_a_no_change_claim() {
        let fixture = Fixture::new(FileType::RegularFile);
        let result = restore_with(
            &fixture.plan,
            |selected| {
                fs::renameat_with(
                    &selected.hold_parent.fd,
                    "item",
                    &selected.original_parent.fd,
                    selected.original_name,
                    RenameFlags::NOREPLACE,
                )?;
                Err(Errno::IO)
            },
            DirectoryHandle::sync_entries,
        )
        .unwrap();
        assert!(matches!(
            result,
            MoveSourceRestoreOutcome::RenameUnconfirmed(_)
        ));
        fixture.payload(&fixture.plan.original);
        assert!(fixture.plan.hold.parent().unwrap().is_dir());
    }
}
