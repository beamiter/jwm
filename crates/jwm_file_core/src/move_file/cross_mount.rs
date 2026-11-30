//! Verified copy followed by source retirement for a cross-volume move.
use super::{
    FolderMoveError, FolderMoveOutcome, FolderMoveSource, RegularMoveError, RegularMoveOutcome,
    RegularMoveSource, identity, move_folder_no_replace, move_regular_no_replace,
    move_symlink_no_replace, verify_parent,
};
use crate::{
    Cancellation, ContentMatch, ContentSelection, CopyDestination, CopyError, CopySource,
    DirectoryHandle, FileIdentity, FileKind, TreeCopyError, TreeCopyPlan, TreeCopyPlanError,
    compare_regular_content, copy_tree_no_replace, plan_tree_copy,
    tree_copy_payload::{self, pinned_child_dir},
};
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags, Stat};
use std::{
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
};

#[derive(Debug)]
pub enum MoveAcrossError {
    Regular(RegularMoveError),
    Folder(FolderMoveError),
    Copy(CopyError),
    TreeCopy(TreeCopyError),
    Plan(TreeCopyPlanError),
}

#[derive(Debug)]
pub enum MoveAcrossOutcome {
    Moved,
    MovedUnverified,
    /// A complete destination was published. Review the source at this path.
    /// The operation must not be replayed as a failed copy.
    CopiedSourceRetained(String),
}

fn regular_outcome(result: RegularMoveOutcome) -> MoveAcrossOutcome {
    match result {
        RegularMoveOutcome::Moved => MoveAcrossOutcome::Moved,
        RegularMoveOutcome::MovedUnverified => MoveAcrossOutcome::MovedUnverified,
    }
}

fn stat(parent: &DirectoryHandle, name: &OsStr) -> io::Result<Stat> {
    fs::statat(&parent.fd, name, AtFlags::SYMLINK_NOFOLLOW).map_err(Into::into)
}

fn same(parent: &DirectoryHandle, name: &OsStr, saved: &Stat) -> io::Result<()> {
    let current = stat(parent, name)?;
    if identity(&current) != identity(saved)
        || crate::copy::content_observation(&current) != crate::copy::content_observation(saved)
        || FileType::from_raw_mode(current.st_mode) != FileType::from_raw_mode(saved.st_mode)
    {
        return Err(io::Error::other(
            "source or destination changed during move",
        ));
    }
    Ok(())
}

fn cancelled(cancel: &Cancellation) -> io::Result<()> {
    cancel
        .check()
        .map_err(|_| io::Error::new(io::ErrorKind::Interrupted, "move cancelled"))
}

fn compare_leaf(
    left: &DirectoryHandle,
    left_path: &Path,
    right: &DirectoryHandle,
    right_path: &Path,
    name: &OsStr,
    kind: FileKind,
    cancel: &Cancellation,
) -> io::Result<()> {
    cancelled(cancel)?;
    let a = stat(left, name)?;
    let b = stat(right, name)?;
    match kind {
        FileKind::Regular => {
            let result = compare_regular_content(
                ContentSelection {
                    parent: left,
                    displayed_parent: left_path,
                    name,
                    identity: identity(&a),
                },
                ContentSelection {
                    parent: right,
                    displayed_parent: right_path,
                    name,
                    identity: identity(&b),
                },
                cancel,
            )
            .map_err(io::Error::other)?;
            if result != ContentMatch::Equal {
                return Err(io::Error::other("copied contents do not match source"));
            }
        }
        FileKind::Symlink => {
            if FileType::from_raw_mode(a.st_mode) != FileType::Symlink
                || FileType::from_raw_mode(b.st_mode) != FileType::Symlink
                || fs::readlinkat(&left.fd, name, Vec::new())?
                    != fs::readlinkat(&right.fd, name, Vec::new())?
            {
                return Err(io::Error::other(
                    "copied symbolic link does not match source",
                ));
            }
        }
        _ => return Err(io::Error::other("unsupported move item")),
    }
    same(left, name, &a)?;
    same(right, name, &b)?;
    cancelled(cancel)
}

/// A private source-side namespace holds the exact item during retirement.
/// Failed verification restores its original name without replacing anything.
struct Retirement<'a> {
    parent: &'a DirectoryHandle,
    wrapper: DirectoryHandle,
    name: OsString,
    original: &'a OsStr,
    expected: FileIdentity,
    taken: Option<FileIdentity>,
    contains_item: bool,
    modified: bool,
    path: PathBuf,
}

impl<'a> Retirement<'a> {
    fn take(source: &'a RegularMoveSource<'_>, cancel: &Cancellation) -> io::Result<Self> {
        cancelled(cancel)?;
        verify_parent(source.parent, source.displayed_parent)
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
        let name = OsString::from(format!(
            ".jwm-files-move-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::mkdirat(&source.parent.fd, &name, Mode::RWXU)?;
        let fd = fs::openat(
            &source.parent.fd,
            &name,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let wrapper = DirectoryHandle::from_directory_fd(fd)?;
        let current = fs::fstat(&wrapper.fd)?;
        if current.st_uid != rustix::process::geteuid().as_raw() || current.st_mode & 0o022 != 0 {
            return Err(io::Error::other("source retirement folder is unavailable"));
        }
        let mut retirement = Self {
            parent: source.parent,
            wrapper,
            path: source.displayed_parent.join(&name).join("item"),
            name,
            original: source.name,
            expected: source.identity,
            taken: None,
            contains_item: false,
            modified: false,
        };
        let current = stat(source.parent, source.name)?;
        if identity(&current) != source.identity {
            return Err(io::Error::other("source changed before retirement"));
        }
        cancelled(cancel)?;
        fs::renameat_with(
            &source.parent.fd,
            source.name,
            &retirement.wrapper.fd,
            "item",
            RenameFlags::NOREPLACE,
        )?;
        retirement.contains_item = true;
        retirement.taken = stat(&retirement.wrapper, OsStr::new("item"))
            .ok()
            .map(|meta| identity(&meta));
        Ok(retirement)
    }

    fn restore(&mut self) -> io::Result<()> {
        if self.contains_item && !self.modified {
            let current = stat(&self.wrapper, OsStr::new("item"))?;
            if Some(identity(&current)) != self.taken {
                return Err(io::Error::other("retired source changed"));
            }
            fs::renameat_with(
                &self.wrapper.fd,
                "item",
                &self.parent.fd,
                self.original,
                RenameFlags::NOREPLACE,
            )?;
            self.contains_item = false;
        }
        Ok(())
    }

    fn retained(&mut self, error: io::Error) -> MoveAcrossOutcome {
        let restored = self.restore().is_ok() && !self.modified;
        if !restored {
            self.modified = true;
        }
        let path = if restored {
            self.path
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join(self.original)
        } else {
            self.path.clone()
        };
        MoveAcrossOutcome::CopiedSourceRetained(format!("{}: {error}", path.display()))
    }

    fn remove_leaf(&mut self, saved: &Stat) -> io::Result<()> {
        same(&self.wrapper, OsStr::new("item"), saved)?;
        fs::unlinkat(&self.wrapper.fd, "item", AtFlags::empty())?;
        self.contains_item = false;
        Ok(())
    }
}

impl Drop for Retirement<'_> {
    fn drop(&mut self) {
        let _ = self.restore();
        if !self.contains_item
            && stat(self.parent, &self.name)
                .is_ok_and(|meta| identity(&meta) == self.wrapper.identity())
        {
            let _ = fs::unlinkat(&self.parent.fd, &self.name, AtFlags::REMOVEDIR);
        }
    }
}

/// Move one selected ordinary file, verifying a cross-volume copy before
/// retiring the exact source. A published copy with retained source is explicit.
pub fn move_regular_across_mounts_no_replace(
    source: RegularMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    cancel: &Cancellation,
) -> Result<MoveAcrossOutcome, MoveAcrossError> {
    move_leaf(
        source,
        destination,
        displayed_destination,
        cancel,
        FileKind::Regular,
    )
}

/// Move a symbolic link itself, preserving its target bytes across volumes.
pub fn move_symlink_across_mounts_no_replace(
    source: RegularMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    cancel: &Cancellation,
) -> Result<MoveAcrossOutcome, MoveAcrossError> {
    move_leaf(
        source,
        destination,
        displayed_destination,
        cancel,
        FileKind::Symlink,
    )
}

fn move_leaf(
    source: RegularMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    cancel: &Cancellation,
    kind: FileKind,
) -> Result<MoveAcrossOutcome, MoveAcrossError> {
    let rename = match kind {
        FileKind::Symlink => move_symlink_no_replace,
        _ => move_regular_no_replace,
    };
    let attempt = rename(
        RegularMoveSource {
            parent: source.parent,
            displayed_parent: source.displayed_parent,
            name: source.name,
            identity: source.identity,
        },
        destination,
        displayed_destination,
        cancel,
    );
    match attempt {
        Ok(outcome) => return Ok(regular_outcome(outcome)),
        Err(RegularMoveError::CrossMount) => {}
        Err(error) => return Err(MoveAcrossError::Regular(error)),
    }
    verify_parent(source.parent, source.displayed_parent).map_err(MoveAcrossError::Regular)?;
    verify_parent(destination, displayed_destination).map_err(MoveAcrossError::Regular)?;
    let before = stat(source.parent, source.name)
        .map_err(|error| MoveAcrossError::Regular(RegularMoveError::Io(error)))?;
    let selection = CopySource {
        parent: source.parent,
        displayed_parent: source.displayed_parent,
        name: source.name,
        expected_file: source.identity,
    };
    let output = CopyDestination {
        displayed_parent: displayed_destination,
        name: source.name,
    };
    match kind {
        FileKind::Symlink => destination.copy_symlink_no_replace(selection, output, cancel),
        _ => destination.copy_regular_no_replace(selection, output, cancel),
    }
    .map_err(MoveAcrossError::Copy)?;
    let retained = |error: io::Error| {
        MoveAcrossOutcome::CopiedSourceRetained(format!(
            "{}: {error}",
            source.displayed_parent.join(source.name).display()
        ))
    };
    if let Err(error) = crate::copy::sync_destination_directory(destination)
        .and_then(|_| same(source.parent, source.name, &before))
        .and_then(|_| cancelled(cancel))
    {
        return Ok(retained(error));
    }
    let mut retired = match Retirement::take(&source, cancel) {
        Ok(retired) => retired,
        Err(error) => return Ok(retained(error)),
    };
    let retired_stat = match stat(&retired.wrapper, OsStr::new("item")) {
        Ok(meta) => meta,
        Err(error) => return Ok(retired.retained(error)),
    };
    if identity(&retired_stat) != source.identity
        || retired_stat.st_size != before.st_size
        || retired_stat.st_mtime != before.st_mtime
        || retired_stat.st_mtime_nsec != before.st_mtime_nsec
    {
        return Ok(retired.retained(io::Error::other("source changed before retirement")));
    }
    let verification = (|| {
        let (source_at_comparison, destination_at_comparison) = compare_retired_leaf(
            &retired,
            destination,
            displayed_destination,
            source.name,
            kind,
            cancel,
        )?;
        #[cfg(test)]
        tests::after_comparison();
        cancelled(cancel)?;
        verify_parent(destination, displayed_destination)
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
        same(destination, source.name, &destination_at_comparison)?;
        retired.remove_leaf(&source_at_comparison)
    })();
    if let Err(error) = verification {
        return Ok(retired.retained(error));
    }
    Ok(MoveAcrossOutcome::Moved)
}

fn compare_retired_leaf(
    retired: &Retirement<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    name: &OsStr,
    kind: FileKind,
    cancel: &Cancellation,
) -> io::Result<(Stat, Stat)> {
    verify_parent(destination, displayed_destination)
        .map_err(|error| io::Error::other(format!("{error:?}")))?;
    let a = stat(&retired.wrapper, OsStr::new("item"))?;
    let b = stat(destination, name)?;
    if kind == FileKind::Symlink {
        if FileType::from_raw_mode(a.st_mode) != FileType::Symlink
            || FileType::from_raw_mode(b.st_mode) != FileType::Symlink
            || fs::readlinkat(&retired.wrapper.fd, "item", Vec::new())?
                != fs::readlinkat(&destination.fd, name, Vec::new())?
        {
            return Err(io::Error::other("copied link differs from source"));
        }
    } else if compare_regular_content(
        ContentSelection {
            parent: &retired.wrapper,
            displayed_parent: retired.path.parent().unwrap(),
            name: OsStr::new("item"),
            identity: identity(&a),
        },
        ContentSelection {
            parent: destination,
            displayed_parent: displayed_destination,
            name,
            identity: identity(&b),
        },
        cancel,
    )
    .map_err(io::Error::other)?
        != ContentMatch::Equal
    {
        return Err(io::Error::other("copied contents differ from source"));
    }
    same(&retired.wrapper, OsStr::new("item"), &a)?;
    same(destination, name, &b)?;
    verify_parent(destination, displayed_destination)
        .map_err(|error| io::Error::other(format!("{error:?}")))?;
    cancelled(cancel)?;
    Ok((a, b))
}

pub fn move_folder_across_mounts_no_replace(
    source: FolderMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    cancel: &Cancellation,
) -> Result<MoveAcrossOutcome, MoveAcrossError> {
    let attempt = move_folder_no_replace(
        FolderMoveSource {
            parent: source.parent,
            displayed_parent: source.displayed_parent,
            name: source.name,
            identity: source.identity,
        },
        destination,
        displayed_destination,
        cancel,
    );
    match attempt {
        Ok(FolderMoveOutcome::Moved) => return Ok(MoveAcrossOutcome::Moved),
        Ok(FolderMoveOutcome::MovedUnverified) => return Ok(MoveAcrossOutcome::MovedUnverified),
        Err(FolderMoveError::Guard(RegularMoveError::CrossMount)) => {}
        Err(error) => return Err(MoveAcrossError::Folder(error)),
    }
    verify_parent(source.parent, source.displayed_parent).map_err(MoveAcrossError::Regular)?;
    verify_parent(destination, displayed_destination).map_err(MoveAcrossError::Regular)?;
    let root = source.displayed_parent.join(source.name);
    let plan = plan_tree_copy(&root, source.identity, cancel).map_err(MoveAcrossError::Plan)?;
    let payload = tree_copy_payload::measure(&plan, cancel).map_err(|error| {
        MoveAcrossError::Regular(RegularMoveError::Io(io::Error::other(format!("{error:?}"))))
    })?;
    copy_tree_no_replace(
        &plan,
        destination,
        displayed_destination,
        source.name,
        cancel,
    )
    .map_err(MoveAcrossError::TreeCopy)?;
    if let Err(error) = crate::copy::sync_destination_directory(destination) {
        return Ok(MoveAcrossOutcome::CopiedSourceRetained(format!(
            "{}: {error}",
            root.display()
        )));
    }
    if let Err(error) = payload.validate_current(&plan, cancel) {
        return Ok(MoveAcrossOutcome::CopiedSourceRetained(format!(
            "{}: {error:?}",
            root.display()
        )));
    }
    let leaf = RegularMoveSource {
        parent: source.parent,
        displayed_parent: source.displayed_parent,
        name: source.name,
        identity: source.identity,
    };
    let mut retired = match Retirement::take(&leaf, cancel) {
        Ok(retired) => retired,
        Err(error) => {
            return Ok(MoveAcrossOutcome::CopiedSourceRetained(format!(
                "{}: {error}",
                root.display()
            )));
        }
    };
    match retire_tree(
        &mut retired,
        &plan,
        destination,
        displayed_destination,
        source.name,
        cancel,
    ) {
        Ok(()) => Ok(MoveAcrossOutcome::Moved),
        Err(error) => Ok(retired.retained(error)),
    }
}

fn retire_tree(
    retired: &mut Retirement<'_>,
    original: &TreeCopyPlan,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    name: &OsStr,
    cancel: &Cancellation,
) -> io::Result<()> {
    let source = DirectoryHandle::open_without_symlinks(&retired.path)?;
    if source.identity() != retired.expected {
        return Err(io::Error::other("retired source directory changed"));
    }
    let published_path = displayed_destination.join(name);
    let target = DirectoryHandle::open_without_symlinks(&published_path)?;
    let source_plan = plan_tree_copy(&retired.path, source.identity(), cancel)
        .map_err(|error| io::Error::other(format!("{error:?}")))?;
    let target_plan = plan_tree_copy(&published_path, target.identity(), cancel)
        .map_err(|error| io::Error::other(format!("{error:?}")))?;
    if source_plan.entries != original.entries
        || source_plan.entries.len() != target_plan.entries.len()
    {
        return Err(io::Error::other("move tree changed after copy"));
    }
    let mut observations = Vec::with_capacity(source_plan.entries.len());
    for (a, b) in source_plan.entries.iter().zip(&target_plan.entries) {
        cancelled(cancel)?;
        if a.relative != b.relative || a.kind != b.kind {
            return Err(io::Error::other("copied tree differs from source"));
        }
        let parent = a
            .relative
            .parent()
            .ok_or_else(|| io::Error::other("invalid relative path"))?;
        let leaf = a
            .relative
            .file_name()
            .ok_or_else(|| io::Error::other("invalid relative path"))?;
        let from = pinned_child_dir(&source, parent)
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
        let to = pinned_child_dir(&target, parent)
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
        // Keep the observations taken before the byte comparison. A later
        // mutation must invalidate this comparison, never become its witness.
        let source_observation = stat(&from, leaf)?;
        let target_observation = stat(&to, leaf)?;
        if identity(&source_observation) != a.identity
            || identity(&target_observation) != b.identity
        {
            return Err(io::Error::other(
                "move tree member changed before comparison",
            ));
        }
        if a.kind != FileKind::Directory {
            compare_leaf(
                &from,
                &retired.path.join(parent),
                &to,
                &published_path.join(parent),
                leaf,
                a.kind,
                cancel,
            )?;
        }
        #[cfg(test)]
        tests::after_comparison();
        same(&from, leaf, &source_observation)?;
        same(&to, leaf, &target_observation)?;
        observations.push((source_observation, target_observation));
    }
    let payload = tree_copy_payload::measure(&source_plan, cancel)
        .map_err(|error| io::Error::other(format!("{error:?}")))?;
    payload
        .validate_current(&source_plan, cancel)
        .map_err(|error| io::Error::other(format!("{error:?}")))?;
    verify_parent(destination, displayed_destination)
        .map_err(|error| io::Error::other(format!("{error:?}")))?;
    if identity(&stat(destination, name)?) != target.identity() {
        return Err(io::Error::other("copied destination changed"));
    }
    for (entry, (observed, copied)) in source_plan.entries.iter().zip(&observations).rev() {
        cancelled(cancel)?;
        let relative_parent = entry.relative.parent().unwrap();
        let parent = pinned_child_dir(&source, relative_parent)
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
        let leaf = entry.relative.file_name().unwrap();
        if identity(&stat(destination, name)?) != target.identity() {
            return Err(io::Error::other(
                "copied destination changed during retirement",
            ));
        }
        let output_parent = pinned_child_dir(&target, relative_parent)
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
        same(&output_parent, leaf, copied)?;
        if entry.kind == FileKind::Directory {
            if identity(&stat(&parent, leaf)?) != entry.identity {
                return Err(io::Error::other(
                    "source directory changed during retirement",
                ));
            }
        } else {
            same(&parent, leaf, observed)?;
        }
        let flags = if entry.kind == FileKind::Directory {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        fs::unlinkat(&parent.fd, leaf, flags)?;
        retired.modified = true;
    }
    if identity(&stat(&retired.wrapper, OsStr::new("item"))?) != retired.expected {
        return Err(io::Error::other("source tree changed during retirement"));
    }
    fs::unlinkat(&retired.wrapper.fd, "item", AtFlags::REMOVEDIR)?;
    retired.contains_item = false;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::copy::publication_probe::{Point, with_probe};
    use std::os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    };

    thread_local! {
        static COMPARISON_PROBE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn after_comparison() {
        if let Some(probe) = COMPARISON_PROBE.with(|slot| slot.borrow_mut().take()) {
            probe();
        }
    }

    struct Fixture {
        from: PathBuf,
        to: PathBuf,
        source: DirectoryHandle,
        target: DirectoryHandle,
    }

    impl Fixture {
        fn new() -> Option<Self> {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let name = format!("jwm-cross-move-{}-{stamp}", std::process::id());
            let from = std::env::temp_dir().join(&name);
            let to = Path::new("/dev/shm").join(&name);
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&from)
                .unwrap();
            if std::fs::DirBuilder::new().mode(0o700).create(&to).is_err() {
                std::fs::remove_dir_all(&from).unwrap();
                return None;
            }
            let source = DirectoryHandle::open_without_symlinks(&from).unwrap();
            let target = DirectoryHandle::open_without_symlinks(&to).unwrap();
            if source.identity().device == target.identity().device {
                std::fs::remove_dir_all(&from).unwrap();
                std::fs::remove_dir_all(&to).unwrap();
                return None;
            }
            Some(Self {
                from,
                to,
                source,
                target,
            })
        }

        fn leaf<'a>(&'a self, name: &'a OsStr) -> RegularMoveSource<'a> {
            RegularMoveSource {
                parent: &self.source,
                displayed_parent: &self.from,
                name,
                identity: identity(&stat(&self.source, name).unwrap()),
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.from);
            let _ = std::fs::remove_dir_all(&self.to);
        }
    }

    #[test]
    fn cross_volume_file_move_verifies_bytes_and_preserves_executable_mode() {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        let name = OsStr::from_bytes(b"script-\x80.sh");
        std::fs::write(fixture.from.join(name), b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(
            fixture.from.join(name),
            std::fs::Permissions::from_mode(0o751),
        )
        .unwrap();
        let receipt = move_regular_across_mounts_no_replace(
            fixture.leaf(name),
            &fixture.target,
            &fixture.to,
            &Cancellation::default(),
        )
        .unwrap();
        assert!(matches!(receipt, MoveAcrossOutcome::Moved));
        assert!(!fixture.from.join(name).exists());
        assert_eq!(
            std::fs::read(fixture.to.join(name)).unwrap(),
            b"#!/bin/sh\nexit 0\n"
        );
        assert_eq!(
            std::fs::metadata(fixture.to.join(name)).unwrap().mode() & 0o777,
            0o751
        );
        assert_eq!(std::fs::read_dir(&fixture.from).unwrap().count(), 0);
    }

    #[test]
    fn cross_volume_conflict_and_late_cancel_keep_both_sources() {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        let name = OsStr::new("file");
        std::fs::write(fixture.from.join(name), b"original").unwrap();
        std::fs::write(fixture.to.join(name), b"conflict").unwrap();
        assert!(matches!(
            move_regular_across_mounts_no_replace(
                fixture.leaf(name),
                &fixture.target,
                &fixture.to,
                &Cancellation::default()
            ),
            Err(MoveAcrossError::Copy(CopyError::DestinationExists))
        ));
        assert_eq!(std::fs::read(fixture.from.join(name)).unwrap(), b"original");
        assert_eq!(std::fs::read(fixture.to.join(name)).unwrap(), b"conflict");
        std::fs::remove_file(fixture.to.join(name)).unwrap();
        let cancel = Cancellation::default();
        let stop = cancel.clone();
        let outcome = with_probe(
            move |point, _| {
                if point == Point::After {
                    stop.cancel();
                }
            },
            || {
                move_regular_across_mounts_no_replace(
                    fixture.leaf(name),
                    &fixture.target,
                    &fixture.to,
                    &cancel,
                )
            },
        )
        .unwrap();
        assert!(matches!(
            outcome,
            MoveAcrossOutcome::CopiedSourceRetained(_)
        ));
        for parent in [&fixture.from, &fixture.to] {
            assert_eq!(std::fs::read(parent.join(name)).unwrap(), b"original");
            assert_eq!(std::fs::read_dir(parent).unwrap().count(), 1);
        }
    }

    #[test]
    fn cross_volume_destination_edit_never_retires_source() {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        let name = OsStr::new("file");
        std::fs::write(fixture.from.join(name), b"original").unwrap();
        let output = fixture.to.join(name);
        let outcome = with_probe(
            move |point, _| {
                if point == Point::After {
                    std::fs::write(&output, b"changed").unwrap();
                }
            },
            || {
                move_regular_across_mounts_no_replace(
                    fixture.leaf(name),
                    &fixture.target,
                    &fixture.to,
                    &Cancellation::default(),
                )
            },
        )
        .unwrap();
        assert!(matches!(
            outcome,
            MoveAcrossOutcome::CopiedSourceRetained(_)
        ));
        assert_eq!(std::fs::read(fixture.from.join(name)).unwrap(), b"original");
        assert_eq!(std::fs::read(fixture.to.join(name)).unwrap(), b"changed");
        assert_eq!(std::fs::read_dir(&fixture.from).unwrap().count(), 1);
    }

    #[test]
    fn cross_volume_folder_move_keeps_links_and_retires_only_verified_members() {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        let name = OsStr::new("folder");
        let root = fixture.from.join(name);
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(root.join("empty")).unwrap();
        std::fs::write(root.join("script"), b"program").unwrap();
        std::fs::set_permissions(root.join("script"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        symlink("../outside-missing", root.join("link")).unwrap();
        let outcome = move_folder_across_mounts_no_replace(
            FolderMoveSource {
                parent: &fixture.source,
                displayed_parent: &fixture.from,
                name,
                identity: identity(&stat(&fixture.source, name).unwrap()),
            },
            &fixture.target,
            &fixture.to,
            &Cancellation::default(),
        )
        .unwrap();
        assert!(matches!(outcome, MoveAcrossOutcome::Moved), "{outcome:?}");
        assert!(!root.exists());
        assert!(fixture.to.join("folder/empty").is_dir());
        assert_eq!(
            std::fs::read(fixture.to.join("folder/script")).unwrap(),
            b"program"
        );
        assert_eq!(
            std::fs::read_link(fixture.to.join("folder/link")).unwrap(),
            Path::new("../outside-missing")
        );
        assert_eq!(
            std::fs::metadata(fixture.to.join("folder/script"))
                .unwrap()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(std::fs::read_dir(&fixture.from).unwrap().count(), 0);
    }

    #[test]
    fn cross_volume_symlink_move_retains_raw_target_without_following() {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        let name = OsStr::new("link");
        let target = Path::new(OsStr::from_bytes(b"../missing-\x80"));
        symlink(target, fixture.from.join(name)).unwrap();
        let outcome = move_symlink_across_mounts_no_replace(
            fixture.leaf(name),
            &fixture.target,
            &fixture.to,
            &Cancellation::default(),
        )
        .unwrap();
        assert!(matches!(outcome, MoveAcrossOutcome::Moved));
        assert!(std::fs::symlink_metadata(fixture.from.join(name)).is_err());
        assert_eq!(std::fs::read_link(fixture.to.join(name)).unwrap(), target);
    }

    #[test]
    fn changed_tree_before_retirement_restores_source_without_deleting_members() {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        let name = OsStr::new("folder");
        let root = fixture.from.join(name);
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), b"original").unwrap();
        let original = plan_tree_copy(
            &root,
            identity(&stat(&fixture.source, name).unwrap()),
            &Cancellation::default(),
        )
        .unwrap();
        copy_tree_no_replace(
            &original,
            &fixture.target,
            &fixture.to,
            name,
            &Cancellation::default(),
        )
        .unwrap();
        let leaf = fixture.leaf(name);
        let mut retired = Retirement::take(&leaf, &Cancellation::default()).unwrap();
        std::fs::write(retired.path.join("late"), b"new").unwrap();
        let error = retire_tree(
            &mut retired,
            &original,
            &fixture.target,
            &fixture.to,
            name,
            &Cancellation::default(),
        )
        .unwrap_err();
        assert!(matches!(
            retired.retained(error),
            MoveAcrossOutcome::CopiedSourceRetained(_)
        ));
        drop(retired);
        assert_eq!(std::fs::read(root.join("file")).unwrap(), b"original");
        assert_eq!(std::fs::read(root.join("late")).unwrap(), b"new");
        assert_eq!(
            std::fs::read(fixture.to.join("folder/file")).unwrap(),
            b"original"
        );
    }
    #[test]
    fn post_comparison_tree_edits_never_become_retirement_witnesses() {
        for edit_source in [true, false] {
            let Some(fixture) = Fixture::new() else {
                return;
            };
            let name = OsStr::new("folder");
            let root = fixture.from.join(name);
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("file"), b"original").unwrap();
            let original = plan_tree_copy(
                &root,
                identity(&stat(&fixture.source, name).unwrap()),
                &Cancellation::default(),
            )
            .unwrap();
            copy_tree_no_replace(
                &original,
                &fixture.target,
                &fixture.to,
                name,
                &Cancellation::default(),
            )
            .unwrap();
            let leaf = fixture.leaf(name);
            let mut retired = Retirement::take(&leaf, &Cancellation::default()).unwrap();
            let changed = if edit_source {
                retired.path.join("file")
            } else {
                fixture.to.join("folder/file")
            };
            COMPARISON_PROBE.with(|slot| {
                slot.replace(Some(Box::new(move || {
                    std::fs::write(&changed, b"edited after verified comparison").unwrap();
                })))
            });
            let error = retire_tree(
                &mut retired,
                &original,
                &fixture.target,
                &fixture.to,
                name,
                &Cancellation::default(),
            )
            .unwrap_err();
            assert!(matches!(
                retired.retained(error),
                MoveAcrossOutcome::CopiedSourceRetained(_)
            ));
            drop(retired);
            assert_eq!(
                std::fs::read(root.join("file")).unwrap(),
                if edit_source {
                    b"edited after verified comparison".as_slice()
                } else {
                    b"original".as_slice()
                }
            );
            assert_eq!(
                std::fs::read(fixture.to.join("folder/file")).unwrap(),
                if edit_source {
                    b"original".as_slice()
                } else {
                    b"edited after verified comparison".as_slice()
                }
            );
        }
    }

    #[test]
    fn symlink_move_rechecks_displayed_destination_before_removing_source() {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        let name = OsStr::new("link");
        symlink("missing", fixture.from.join(name)).unwrap();
        let target = fixture.to.clone();
        let renamed = fixture.to.with_extension("held");
        let moved = renamed.clone();
        COMPARISON_PROBE.with(|slot| {
            slot.replace(Some(Box::new(move || {
                std::fs::rename(&target, &moved).unwrap();
                std::fs::create_dir(&target).unwrap();
                std::fs::write(target.join("sentinel"), b"new destination").unwrap();
            })))
        });
        let outcome = move_symlink_across_mounts_no_replace(
            fixture.leaf(name),
            &fixture.target,
            &fixture.to,
            &Cancellation::default(),
        )
        .unwrap();
        assert!(
            matches!(outcome, MoveAcrossOutcome::CopiedSourceRetained(_)),
            "{outcome:?}"
        );
        assert_eq!(
            std::fs::read_link(fixture.from.join(name)).unwrap(),
            Path::new("missing")
        );
        assert_eq!(
            std::fs::read_link(renamed.join(name)).unwrap(),
            Path::new("missing")
        );
        assert_eq!(
            std::fs::read(fixture.to.join("sentinel")).unwrap(),
            b"new destination"
        );
        std::fs::remove_dir_all(renamed).unwrap();
    }
}
