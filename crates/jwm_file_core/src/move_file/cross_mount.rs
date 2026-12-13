//! Verified copy followed by source retirement for a cross-volume move.
mod regular_resumable;
mod symlink_resumable;
pub use symlink_resumable::{
    SymlinkCopyOutcome, SymlinkCopyPhase, SymlinkMoveEvidence, SymlinkMoveResume, SymlinkMoveStage,
    SymlinkRetirementEvidence, copy_symlink_resumable_with_receipt,
    move_symlink_across_mounts_resumable_with_receipt,
    resume_cross_mount_symlink_move_with_receipt,
};
mod tree_resumable;
mod tree_retirement;
use super::{
    FolderMoveError, FolderMoveOutcome, FolderMoveSource, RegularMoveError, RegularMoveOutcome,
    RegularMoveSource, identity, verify_parent, verify_rename_destination,
};
use crate::{
    Cancellation, ContentMatch, ContentSelection, CopyDestination, CopyError, CopySource,
    DirectoryHandle, FileIdentity, FileKind, NamespaceObservation, TreeCopyError, TreeCopyPlan,
    TreeCopyPlanError, compare_regular_content, plan_tree_copy,
    tree_copy_payload::{self, pinned_child_dir},
};
use crate::{
    copy::CopyProgress,
    tree_copy::{TreeCopyOptions, copy_tree_with_naming},
};
pub use regular_resumable::{
    RegularMoveHold, RegularMoveResume, RegularRetirementEvidence,
    move_regular_across_mounts_resumable_with_receipt,
    resume_cross_mount_regular_move_with_receipt,
};
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags, Stat};
use std::{
    cell::{Cell, RefCell},
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
};
pub use tree_resumable::{
    FolderMoveHold, FolderMoveResume, move_folder_across_mounts_resumable_with_receipt,
    resume_cross_mount_folder_move_with_receipt,
};
pub use tree_retirement::{
    TreeRetirementCursor, TreeRetirementGate, TreeRetirementJournal, TreeRetirementLinkState,
    TreeRetirementManifest, TreeRetirementMember, TreeRetirementParent, TreeRetirementReceipt,
};

#[derive(Debug)]
pub enum MoveAcrossError {
    /// Admission failed before this move's destination publication syscall.
    Checkpoint(io::Error),
    Regular(RegularMoveError),
    Folder(FolderMoveError),
    Copy(CopyError),
    TreeCopy(TreeCopyError),
    Plan(TreeCopyPlanError),
}

#[derive(Debug)]
pub enum MoveAcrossOutcome {
    Moved,
    /// The source was retired after a verified copy. Review this remaining
    /// destination-side staging route independently of the completed move.
    MovedWithStaging {
        staging_remains: PathBuf,
    },
    MovedUnverified,
    /// The destination was verified and the source was removed, but source
    /// namespace persistence could not be confirmed. Do not replay the move.
    SourceSyncUnconfirmed {
        reason: io::Error,
        destination_staging_remains: Option<PathBuf>,
    },
    /// A complete destination was published. Review the source using the
    /// native route below, which may have changed since this observation.
    /// The operation must not be replayed as a failed copy.
    CopiedSourceRetained {
        source: MoveSourceLocation,
        reason: io::Error,
        destination_staging_remains: Option<PathBuf>,
    },
}

/// A destination identity is present only after a confirmed complete move.
#[derive(Debug)]
pub struct MoveAcrossReceipt {
    pub outcome: MoveAcrossOutcome,
    pub identity: Option<FileIdentity>,
}

/// A native route to inspect after a published cross-volume copy. A route is
/// a review hint and carries no authority to mutate the item found there.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MoveSourceLocation {
    Original(PathBuf),
    Retirement(PathBuf),
}

/// Durable phase observations. A ready retirement route is emitted before the
/// original source is renamed into that private hold.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MoveCheckpoint {
    SymlinkStaging(Box<SymlinkMoveStage>),
    SymlinkPublished,
    SymlinkDestinationSynced {
        name: OsString,
        output: NamespaceObservation,
    },
    SymlinkRetirementPrepared(SymlinkRetirementEvidence),
    SymlinkRetirementUnlinked,
    SymlinkRetirementSynced,
    SymlinkSourceRetired,
    RegularRetirementPrepared(RegularRetirementEvidence),
    RegularRetirementUnlinked,
    RegularRetirementSynced,
    TreeStaging {
        source: NamespaceObservation,
        stage: Box<crate::TreeCopyStageCheckpoint>,
    },
    TreeDestinationSynced {
        name: OsString,
        identity: FileIdentity,
    },
    TreeRetirementPrepared(Box<TreeRetirementManifest>),
    TreeRetirementGate(TreeRetirementGate),
    /// A transient notification. The affected parent might not be synchronized yet.
    TreeRetirementUnlinked(u32),
    /// A transient notification. The durable ledger still has the pending gate.
    TreeRetirementSynced(u32),
    TreeRetirementAck(TreeRetirementReceipt),
    TreeSourceRetired,
    RegularStaging {
        original_parent: FileIdentity,
        stage: crate::RegularCopyCheckpoint,
    },
    RegularDestinationSynced {
        name: OsString,
        output: NamespaceObservation,
    },
    RegularSourceRetired,

    PublicationCandidate {
        name: OsString,
        identity: FileIdentity,
    },
    DestinationSynced {
        name: OsString,
        identity: FileIdentity,
    },
    /// Legacy path-only observation. New workers emit RetirementBound.
    RetirementReady {
        path: PathBuf,
        identity: FileIdentity,
    },
    RetirementBound {
        path: PathBuf,
        identity: FileIdentity,
        original_parent: FileIdentity,
        hold_parent: FileIdentity,
    },
    /// Persist before the first source unlink, including an empty tree root.
    SourceDeleteStarted,
    /// Snapshot after both namespaces sync, while the pre-rename pin is held.
    SameMountSynced {
        original_parent: FileIdentity,
        output: NamespaceObservation,
    },
}

struct MoveHooks<'a> {
    cancel: &'a Cancellation,
    progress: &'a dyn Fn(CopyProgress),
    checkpoint: &'a dyn Fn(MoveCheckpoint) -> io::Result<()>,
}

impl MoveHooks<'_> {
    fn same_mount_synced(
        &self,
        source: &RegularMoveSource<'_>,
        destination: &DirectoryHandle,
        displayed_destination: &Path,
        pin: &rustix::fd::OwnedFd,
    ) -> io::Result<()> {
        (self.progress)(CopyProgress::Finalizing);
        sync_same_mount_move(
            RegularMoveSource {
                parent: source.parent,
                displayed_parent: source.displayed_parent,
                name: source.name,
                identity: source.identity,
            },
            destination,
            displayed_destination,
        )?;
        // Reversal would treat the new parent as a source, so it needs the
        // private-parent guard as well as a complete observation.
        if verify_parent(destination, displayed_destination).is_ok()
            && let Ok(output) =
                crate::namespace_reversal::observe_named_pin(destination, source.name, pin)
        {
            (self.checkpoint)(MoveCheckpoint::SameMountSynced {
                original_parent: source.parent.identity(),
                output,
            })?;
        }
        Ok(())
    }

    fn rename(
        &self,
        source: &RegularMoveSource<'_>,
        destination: &DirectoryHandle,
        displayed_destination: &Path,
    ) -> Result<(), MoveAcrossError> {
        (self.checkpoint)(MoveCheckpoint::PublicationCandidate {
            name: source.name.to_os_string(),
            identity: source.identity,
        })
        .map_err(MoveAcrossError::Checkpoint)?;
        super::check(self.cancel).map_err(MoveAcrossError::Regular)?;
        verify_parent(source.parent, source.displayed_parent).map_err(MoveAcrossError::Regular)?;
        verify_rename_destination(destination, displayed_destination)
            .map_err(MoveAcrossError::Regular)?;
        let latest = fs::statat(&source.parent.fd, source.name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|error| MoveAcrossError::Regular(super::source_error(error)))?;
        if identity(&latest) != source.identity {
            return Err(MoveAcrossError::Regular(RegularMoveError::SourceChanged));
        }
        super::rename_regular(source.parent, source.name, destination).map_err(|error| {
            MoveAcrossError::Regular(match error {
                rustix::io::Errno::EXIST => RegularMoveError::DestinationExists,
                rustix::io::Errno::XDEV => RegularMoveError::CrossMount,
                other => super::source_error(other),
            })
        })
    }
}

fn sync_same_mount_move(
    source: RegularMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
) -> io::Result<()> {
    #[cfg(test)]
    tests::before_same_mount_sync()?;
    crate::copy::sync_destination_directory(destination)?;
    crate::copy::sync_destination_directory(source.parent)?;
    verify_parent(source.parent, source.displayed_parent)
        .and_then(|_| verify_rename_destination(destination, displayed_destination))
        .map_err(|error| io::Error::other(format!("{error:?}")))?;
    verify_published_identity(destination, source.name, source.identity)
}

fn stat(parent: &DirectoryHandle, name: &OsStr) -> io::Result<Stat> {
    fs::statat(&parent.fd, name, AtFlags::SYMLINK_NOFOLLOW).map_err(Into::into)
}

fn verify_published_identity(
    parent: &DirectoryHandle,
    name: &OsStr,
    expected: FileIdentity,
) -> io::Result<()> {
    if identity(&stat(parent, name)?) != expected {
        return Err(io::Error::other("published destination was replaced"));
    }
    Ok(())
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
    preserve_adopted: bool,
    _adopted_pin: Option<rustix::fd::OwnedFd>,
    modified: bool,
    path: PathBuf,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SourceSyncPhase {
    Held,
    Restored,
    Retired,
}

impl<'a> Retirement<'a> {
    #[cfg(test)]
    fn take(source: &'a RegularMoveSource<'_>, cancel: &Cancellation) -> io::Result<Self> {
        Self::take_checkpointed(source, cancel, &|_| Ok(()))
    }

    fn take_checkpointed(
        source: &'a RegularMoveSource<'_>,
        cancel: &Cancellation,
        checkpoint: &dyn Fn(MoveCheckpoint) -> io::Result<()>,
    ) -> io::Result<Self> {
        Self::take_with_route_policy(source, cancel, checkpoint, false)
    }

    fn take_with_route_policy(
        source: &'a RegularMoveSource<'_>,
        cancel: &Cancellation,
        checkpoint: &dyn Fn(MoveCheckpoint) -> io::Result<()>,
        strict: bool,
    ) -> io::Result<Self> {
        cancelled(cancel)?;
        regular_resumable::verify_route(source.parent, source.displayed_parent, strict)?;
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
        let path = std::fs::read_link(crate::copy::fd_path(&wrapper.fd))?.join("item");
        let mut retirement = Self {
            parent: source.parent,
            wrapper,
            path,
            name,
            original: source.name,
            expected: source.identity,
            taken: None,
            contains_item: false,
            preserve_adopted: false,
            _adopted_pin: None,
            modified: false,
        };
        let current = stat(source.parent, source.name)?;
        if identity(&current) != source.identity {
            return Err(io::Error::other("source changed before retirement"));
        }
        crate::copy::sync_destination_directory(&retirement.wrapper)?;
        crate::copy::sync_destination_directory(source.parent)?;
        checkpoint(MoveCheckpoint::RetirementBound {
            path: retirement.path.clone(),
            identity: source.identity,
            original_parent: source.parent.identity(),
            hold_parent: retirement.wrapper.identity(),
        })?;
        cancelled(cancel)?;
        regular_resumable::verify_route(source.parent, source.displayed_parent, strict)?;
        verify_parent(source.parent, source.displayed_parent)
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
        if identity(&stat(source.parent, &retirement.name)?) != retirement.wrapper.identity()
            || identity(&stat(source.parent, source.name)?) != source.identity
        {
            return Err(io::Error::other(
                "source retirement route changed before take",
            ));
        }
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
            self.sync_namespace(SourceSyncPhase::Restored)?;
        }
        Ok(())
    }

    fn sync_namespace(&self, phase: SourceSyncPhase) -> io::Result<()> {
        #[cfg(test)]
        tests::before_source_sync(phase)?;
        #[cfg(not(test))]
        let _ = phase;
        crate::copy::sync_destination_directory(&self.wrapper)?;
        crate::copy::sync_destination_directory(self.parent)
    }

    fn retained(
        &mut self,
        error: io::Error,
        destination_staging_remains: Option<PathBuf>,
    ) -> MoveAcrossOutcome {
        if self.preserve_adopted {
            return MoveAcrossOutcome::CopiedSourceRetained {
                source: if self.contains_item {
                    MoveSourceLocation::Retirement(self.path.clone())
                } else {
                    MoveSourceLocation::Original(
                        self.path
                            .parent()
                            .unwrap()
                            .parent()
                            .unwrap()
                            .join(self.original),
                    )
                },
                reason: error,
                destination_staging_remains,
            };
        }
        let restoration = self.restore();
        // A failed sync after rename still leaves the original route present.
        // The recovery hint must describe that route, even though persistence
        // remains uncertain. Do not retry the namespace mutation in Drop.
        let restored = !self.contains_item && !self.modified;
        let restoration_failed = restoration.is_err();
        let error = match restoration {
            Ok(()) => error,
            Err(restore_error) => io::Error::new(
                error.kind(),
                format!("{error}; source restoration was not confirmed: {restore_error}"),
            ),
        };
        if !restored || restoration_failed {
            self.modified = true;
        }
        let source = if restored {
            MoveSourceLocation::Original(
                self.path
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .join(self.original),
            )
        } else {
            MoveSourceLocation::Retirement(self.path.clone())
        };
        MoveAcrossOutcome::CopiedSourceRetained {
            source,
            reason: error,
            destination_staging_remains,
        }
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
        if self.preserve_adopted {
            return;
        }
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
    move_regular_across_mounts_no_replace_with_progress(
        source,
        destination,
        displayed_destination,
        cancel,
        &|_| {},
    )
}

/// Report staging, verification and retirement without treating staged bytes
/// as a successful move. The caller must inspect the returned outcome.
pub fn move_regular_across_mounts_no_replace_with_progress(
    source: RegularMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
) -> Result<MoveAcrossOutcome, MoveAcrossError> {
    move_regular_across_mounts_no_replace_with_receipt(
        source,
        destination,
        displayed_destination,
        cancel,
        progress,
    )
    .map(|receipt| receipt.outcome)
}

/// Preserve the exact publication identity only for a verified complete move.
pub fn move_regular_across_mounts_no_replace_with_receipt(
    source: RegularMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    move_regular_across_mounts_no_replace_checkpointed_with_receipt(
        source,
        destination,
        displayed_destination,
        cancel,
        progress,
        &|_| Ok(()),
    )
}

/// Report prepublication and source-retirement phases before their syscalls.
pub fn move_regular_across_mounts_no_replace_checkpointed_with_receipt(
    source: RegularMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
    checkpoint: &dyn Fn(MoveCheckpoint) -> io::Result<()>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    let mut identity = None;
    let outcome = move_leaf(
        source,
        destination,
        displayed_destination,
        cancel,
        FileKind::Regular,
        &MoveHooks {
            cancel,
            progress,
            checkpoint,
        },
        &mut identity,
    )?;
    Ok(MoveAcrossReceipt { outcome, identity })
}

/// Move a symbolic link itself, preserving its target bytes across volumes.
pub fn move_symlink_across_mounts_no_replace(
    source: RegularMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    cancel: &Cancellation,
) -> Result<MoveAcrossOutcome, MoveAcrossError> {
    move_symlink_across_mounts_no_replace_with_progress(
        source,
        destination,
        displayed_destination,
        cancel,
        &|_| {},
    )
}

/// Report staging, verification and retirement without treating staged bytes
/// as a successful move. The caller must inspect the returned outcome.
pub fn move_symlink_across_mounts_no_replace_with_progress(
    source: RegularMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
) -> Result<MoveAcrossOutcome, MoveAcrossError> {
    move_symlink_across_mounts_no_replace_with_receipt(
        source,
        destination,
        displayed_destination,
        cancel,
        progress,
    )
    .map(|receipt| receipt.outcome)
}

/// Preserve the exact publication identity only for a verified complete move.
pub fn move_symlink_across_mounts_no_replace_with_receipt(
    source: RegularMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    move_symlink_across_mounts_no_replace_checkpointed_with_receipt(
        source,
        destination,
        displayed_destination,
        cancel,
        progress,
        &|_| Ok(()),
    )
}

/// Report prepublication and source-retirement phases before their syscalls.
pub fn move_symlink_across_mounts_no_replace_checkpointed_with_receipt(
    source: RegularMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
    checkpoint: &dyn Fn(MoveCheckpoint) -> io::Result<()>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    let mut identity = None;
    let outcome = move_leaf(
        source,
        destination,
        displayed_destination,
        cancel,
        FileKind::Symlink,
        &MoveHooks {
            cancel,
            progress,
            checkpoint,
        },
        &mut identity,
    )?;
    Ok(MoveAcrossReceipt { outcome, identity })
}

fn move_leaf(
    source: RegularMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    cancel: &Cancellation,
    kind: FileKind,
    hooks: &MoveHooks<'_>,
    published_identity: &mut Option<FileIdentity>,
) -> Result<MoveAcrossOutcome, MoveAcrossError> {
    let progress = hooks.progress;
    progress(CopyProgress::Preparing);
    let witness = RegularMoveSource {
        parent: source.parent,
        displayed_parent: source.displayed_parent,
        name: source.name,
        identity: source.identity,
    };
    let failure = RefCell::new(None);
    let rename = |_: &DirectoryHandle, _: &OsStr, target: &DirectoryHandle| match hooks.rename(
        &witness,
        target,
        displayed_destination,
    ) {
        Ok(()) => Ok(()),
        Err(error) => {
            failure.replace(Some(error));
            Err(rustix::io::Errno::CANCELED)
        }
    };
    let file_type = if kind == FileKind::Symlink {
        FileType::Symlink
    } else {
        FileType::RegularFile
    };
    let finalizing = Cell::new(false);
    let observe = |pin: &rustix::fd::OwnedFd| {
        finalizing.set(true);
        hooks.same_mount_synced(&witness, destination, displayed_destination, pin)
    };
    let attempt = super::move_leaf_observed(
        RegularMoveSource {
            parent: source.parent,
            displayed_parent: source.displayed_parent,
            name: source.name,
            identity: source.identity,
        },
        destination,
        displayed_destination,
        cancel,
        file_type,
        rename,
        Some(&observe),
    );
    let attempt = match failure.into_inner() {
        Some(MoveAcrossError::Regular(error)) => Err(error),
        Some(error) => return Err(error),
        None => attempt,
    };
    match attempt {
        Ok(outcome) => {
            if !finalizing.get() {
                progress(CopyProgress::Finalizing);
            }
            let identity = source.identity;
            if outcome == RegularMoveOutcome::Moved {
                *published_identity = Some(identity);
                return Ok(MoveAcrossOutcome::Moved);
            }
            return Ok(MoveAcrossOutcome::MovedUnverified);
        }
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
    let copy = match kind {
        FileKind::Symlink => destination.copy_symlink_no_replace_checkpointed_with_progress(
            selection,
            output,
            cancel,
            progress,
            &|name, identity| {
                (hooks.checkpoint)(MoveCheckpoint::PublicationCandidate {
                    name: name.to_os_string(),
                    identity,
                })
            },
        ),
        _ => destination.copy_regular_no_replace_checkpointed_with_progress(
            selection,
            output,
            cancel,
            progress,
            &|name, identity| {
                (hooks.checkpoint)(MoveCheckpoint::PublicationCandidate {
                    name: name.to_os_string(),
                    identity,
                })
            },
        ),
    }
    .map_err(MoveAcrossError::Copy)?;
    let retained = |error: io::Error| MoveAcrossOutcome::CopiedSourceRetained {
        source: MoveSourceLocation::Original(source.displayed_parent.join(source.name)),
        reason: error,
        destination_staging_remains: None,
    };
    if let Err(error) = crate::copy::sync_destination_directory(destination)
        .and_then(|_| same(source.parent, source.name, &before))
        .and_then(|_| cancelled(cancel))
    {
        return Ok(retained(error));
    }
    progress(CopyProgress::Verifying);
    if let Err(error) = verify_published_identity(destination, source.name, copy.identity) {
        return Ok(retained(error));
    }
    if let Err(error) = (hooks.checkpoint)(MoveCheckpoint::DestinationSynced {
        name: source.name.to_os_string(),
        identity: copy.identity,
    }) {
        return Ok(retained(error));
    }
    let mut retired = match Retirement::take_checkpointed(&source, cancel, hooks.checkpoint) {
        Ok(retired) => retired,
        Err(error) => return Ok(retained(error)),
    };
    if let Err(error) = retired.sync_namespace(SourceSyncPhase::Held) {
        return Ok(retired.retained(error, None));
    }
    let retired_stat = match stat(&retired.wrapper, OsStr::new("item")) {
        Ok(meta) => meta,
        Err(error) => return Ok(retired.retained(error, None)),
    };
    if identity(&retired_stat) != source.identity
        || retired_stat.st_size != before.st_size
        || retired_stat.st_mtime != before.st_mtime
        || retired_stat.st_mtime_nsec != before.st_mtime_nsec
    {
        return Ok(retired.retained(io::Error::other("source changed before retirement"), None));
    }
    let verification = (|| {
        let (source_at_comparison, destination_at_comparison) = compare_retired_leaf(
            &retired,
            destination,
            displayed_destination,
            source.name,
            kind,
            cancel,
            copy.identity,
        )?;
        #[cfg(test)]
        tests::after_comparison();
        progress(CopyProgress::Retiring);
        cancelled(cancel)?;
        verify_parent(destination, displayed_destination)
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
        same(destination, source.name, &destination_at_comparison)?;
        (hooks.checkpoint)(MoveCheckpoint::SourceDeleteStarted)?;
        cancelled(cancel)?;
        verify_parent(destination, displayed_destination)
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
        same(destination, source.name, &destination_at_comparison)?;
        retired.remove_leaf(&source_at_comparison)
    })();
    if let Err(error) = verification {
        return Ok(retired.retained(error, None));
    }
    if let Err(reason) = retired.sync_namespace(SourceSyncPhase::Retired) {
        return Ok(MoveAcrossOutcome::SourceSyncUnconfirmed {
            reason,
            destination_staging_remains: None,
        });
    }
    *published_identity = Some(copy.identity);
    Ok(MoveAcrossOutcome::Moved)
}

fn compare_retired_leaf(
    retired: &Retirement<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    name: &OsStr,
    kind: FileKind,
    cancel: &Cancellation,
    expected_destination: FileIdentity,
) -> io::Result<(Stat, Stat)> {
    verify_parent(destination, displayed_destination)
        .map_err(|error| io::Error::other(format!("{error:?}")))?;
    let a = stat(&retired.wrapper, OsStr::new("item"))?;
    let b = stat(destination, name)?;
    if identity(&b) != expected_destination {
        return Err(io::Error::other("published destination was replaced"));
    }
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
    move_folder_across_mounts_no_replace_with_progress(
        source,
        destination,
        displayed_destination,
        cancel,
        &|_| {},
    )
}

/// Report staging, verification and retirement without treating staged bytes
/// as a successful move. The caller must inspect the returned outcome.
pub fn move_folder_across_mounts_no_replace_with_progress(
    source: FolderMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
) -> Result<MoveAcrossOutcome, MoveAcrossError> {
    move_folder_across_mounts_no_replace_with_receipt(
        source,
        destination,
        displayed_destination,
        cancel,
        progress,
    )
    .map(|receipt| receipt.outcome)
}

/// Preserve the staged root identity only after verified source retirement.
pub fn move_folder_across_mounts_no_replace_with_receipt(
    source: FolderMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    move_folder_across_mounts_no_replace_checkpointed_with_receipt(
        source,
        destination,
        displayed_destination,
        cancel,
        progress,
        &|_| Ok(()),
    )
}

/// Keep source retirement behind durable destination and native hold records.
pub fn move_folder_across_mounts_no_replace_checkpointed_with_receipt(
    source: FolderMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
    checkpoint: &dyn Fn(MoveCheckpoint) -> io::Result<()>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    let mut identity = None;
    let outcome = move_folder_with_identity(
        source,
        destination,
        displayed_destination,
        cancel,
        &MoveHooks {
            cancel,
            progress,
            checkpoint,
        },
        &mut identity,
    )?;
    Ok(MoveAcrossReceipt { outcome, identity })
}

fn move_folder_with_identity(
    source: FolderMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    cancel: &Cancellation,
    hooks: &MoveHooks<'_>,
    published_identity: &mut Option<FileIdentity>,
) -> Result<MoveAcrossOutcome, MoveAcrossError> {
    let progress = hooks.progress;
    progress(CopyProgress::Preparing);
    let witness = RegularMoveSource {
        parent: source.parent,
        displayed_parent: source.displayed_parent,
        name: source.name,
        identity: source.identity,
    };
    let failure = RefCell::new(None);
    let finalizing = Cell::new(false);
    let observe = |pin: &rustix::fd::OwnedFd| {
        finalizing.set(true);
        hooks.same_mount_synced(&witness, destination, displayed_destination, pin)
    };
    let sticky_cross = regular_resumable::distinct_mounts(source.parent, destination)
        && matches!(
            crate::tree_copy_stage::check_destination_protection(destination),
            Ok(crate::tree_copy_stage::DestinationProtection::Sticky)
        );
    let attempt = if sticky_cross {
        if !crate::mkdir::single_name(source.name) || source.name.len() > 255 {
            return Err(MoveAcrossError::Folder(
                RegularMoveError::InvalidName.into(),
            ));
        }
        super::check(cancel).map_err(|error| MoveAcrossError::Folder(error.into()))?;
        verify_parent(source.parent, source.displayed_parent).map_err(MoveAcrossError::Regular)?;
        regular_resumable::verify_route(destination, displayed_destination, true)
            .map_err(|error| MoveAcrossError::Regular(RegularMoveError::Io(error)))?;
        Err(FolderMoveError::Guard(RegularMoveError::CrossMount))
    } else {
        super::folder::move_folder_observed(
            FolderMoveSource {
                parent: source.parent,
                displayed_parent: source.displayed_parent,
                name: source.name,
                identity: source.identity,
            },
            destination,
            displayed_destination,
            cancel,
            |_, _, target| match hooks.rename(&witness, target, displayed_destination) {
                Ok(()) => Ok(()),
                Err(error) => {
                    failure.replace(Some(error));
                    Err(rustix::io::Errno::CANCELED)
                }
            },
            Some(&observe),
        )
    };
    let attempt = match failure.into_inner() {
        Some(MoveAcrossError::Regular(error)) => Err(FolderMoveError::Guard(error)),
        Some(error) => return Err(error),
        None => attempt,
    };
    match attempt {
        Ok(outcome) => {
            if !finalizing.get() {
                progress(CopyProgress::Finalizing);
            }
            return Ok(match outcome {
                FolderMoveOutcome::Moved => {
                    *published_identity = Some(source.identity);
                    MoveAcrossOutcome::Moved
                }
                FolderMoveOutcome::MovedUnverified => MoveAcrossOutcome::MovedUnverified,
            });
        }
        Err(FolderMoveError::Guard(RegularMoveError::CrossMount)) => {}
        Err(error) => return Err(MoveAcrossError::Folder(error)),
    }
    verify_parent(source.parent, source.displayed_parent).map_err(MoveAcrossError::Regular)?;
    regular_resumable::verify_route(destination, displayed_destination, true)
        .map_err(|error| MoveAcrossError::Regular(RegularMoveError::Io(error)))?;
    let root = source.displayed_parent.join(source.name);
    let plan = plan_tree_copy(&root, source.identity, cancel).map_err(MoveAcrossError::Plan)?;
    let payload = tree_copy_payload::measure(&plan, cancel).map_err(|error| {
        MoveAcrossError::Regular(RegularMoveError::Io(io::Error::other(format!("{error:?}"))))
    })?;
    let (_, copy) = copy_tree_with_naming(
        &plan,
        destination,
        displayed_destination,
        source.name,
        cancel,
        TreeCopyOptions {
            keep_both: false,
            allow_group_writable_target: false,
            progress,
            before_publish: Some(&|name, identity| {
                (hooks.checkpoint)(MoveCheckpoint::PublicationCandidate {
                    name: name.to_os_string(),
                    identity,
                })
            }),
        },
    )
    .map_err(MoveAcrossError::TreeCopy)?;
    let destination_staging_remains = copy
        .staging_remains
        .map(|name| displayed_destination.join(name));
    if let Err(error) = crate::tree_copy_stage::check_destination_protection(destination)
        .and_then(|_| crate::copy::sync_destination_directory(destination))
    {
        return Ok(MoveAcrossOutcome::CopiedSourceRetained {
            source: MoveSourceLocation::Original(root),
            reason: error,
            destination_staging_remains,
        });
    }
    progress(CopyProgress::Verifying);
    if let Err(error) = verify_published_identity(destination, source.name, copy.identity) {
        return Ok(MoveAcrossOutcome::CopiedSourceRetained {
            source: MoveSourceLocation::Original(root),
            reason: error,
            destination_staging_remains,
        });
    }
    if let Err(error) = payload.validate_current(&plan, cancel) {
        return Ok(MoveAcrossOutcome::CopiedSourceRetained {
            source: MoveSourceLocation::Original(root),
            reason: io::Error::other(format!("{error:?}")),
            destination_staging_remains,
        });
    }
    if let Err(error) = (hooks.checkpoint)(MoveCheckpoint::DestinationSynced {
        name: source.name.to_os_string(),
        identity: copy.identity,
    }) {
        return Ok(MoveAcrossOutcome::CopiedSourceRetained {
            source: MoveSourceLocation::Original(root),
            reason: error,
            destination_staging_remains,
        });
    }
    let leaf = RegularMoveSource {
        parent: source.parent,
        displayed_parent: source.displayed_parent,
        name: source.name,
        identity: source.identity,
    };
    let bind = |checkpoint| {
        crate::tree_copy_stage::check_destination_protection(destination)?;
        (hooks.checkpoint)(checkpoint)?;
        crate::tree_copy_stage::check_destination_protection(destination).map(|_| ())
    };
    let mut retired = match Retirement::take_checkpointed(&leaf, cancel, &bind) {
        Ok(retired) => retired,
        Err(error) => {
            return Ok(MoveAcrossOutcome::CopiedSourceRetained {
                source: MoveSourceLocation::Original(root),
                reason: error,
                destination_staging_remains,
            });
        }
    };
    if let Err(error) = retired.sync_namespace(SourceSyncPhase::Held) {
        return Ok(retired.retained(error, destination_staging_remains));
    }
    match retire_tree(
        &mut retired,
        (&plan, copy.identity),
        destination,
        displayed_destination,
        source.name,
        hooks,
    ) {
        Ok(output) => {
            if let Err(reason) = retired
                .sync_namespace(SourceSyncPhase::Retired)
                .and_then(|_| output.check(destination, displayed_destination, source.name))
            {
                return Ok(MoveAcrossOutcome::SourceSyncUnconfirmed {
                    reason,
                    destination_staging_remains,
                });
            }
            *published_identity = Some(copy.identity);
            Ok(match destination_staging_remains {
                Some(staging_remains) => MoveAcrossOutcome::MovedWithStaging { staging_remains },
                None => MoveAcrossOutcome::Moved,
            })
        }
        Err(error) if !retired.contains_item => {
            let reason = match retired.sync_namespace(SourceSyncPhase::Retired) {
                Ok(()) => error,
                Err(sync) => io::Error::other(format!("{error}; source sync unconfirmed: {sync}")),
            };
            Ok(MoveAcrossOutcome::SourceSyncUnconfirmed {
                reason,
                destination_staging_remains,
            })
        }
        Err(error) => Ok(retired.retained(error, destination_staging_remains)),
    }
}

#[derive(Debug)]
struct LegacyTreeOutput {
    root: DirectoryHandle,
    observed: NamespaceObservation,
    members: Vec<(PathBuf, NamespaceObservation)>,
    confined: bool,
}
impl LegacyTreeOutput {
    fn check(&self, destination: &DirectoryHandle, path: &Path, name: &OsStr) -> io::Result<()> {
        regular_resumable::verify_route(destination, path, true)?;
        crate::tree_copy_stage::check_destination_protection(destination)?
            .require_confined_tree(self.confined)?;
        if NamespaceObservation::from_stat(&stat(destination, name)?) != Some(self.observed)
            || NamespaceObservation::from_stat(&fs::fstat(&self.root.fd)?) != Some(self.observed)
        {
            return Err(io::Error::other("copied root changed after source sync"));
        }
        for (relative, expected) in &self.members {
            let parent = pinned_child_dir(
                &self.root,
                relative
                    .parent()
                    .ok_or_else(|| io::Error::other("invalid copied parent"))?,
            )
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
            if NamespaceObservation::from_stat(&stat(
                &parent,
                relative
                    .file_name()
                    .ok_or_else(|| io::Error::other("invalid copied name"))?,
            )?) != Some(*expected)
            {
                return Err(io::Error::other("copied member changed after source sync"));
            }
        }
        crate::tree_copy_stage::check_destination_protection(destination)?
            .require_confined_tree(self.confined)
    }
}

fn retire_tree(
    retired: &mut Retirement<'_>,
    original: (&TreeCopyPlan, FileIdentity),
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    name: &OsStr,
    hooks: &MoveHooks<'_>,
) -> io::Result<LegacyTreeOutput> {
    let cancel = hooks.cancel;
    let progress = hooks.progress;
    let (original, published_identity) = original;
    let destination_route = || -> io::Result<()> {
        regular_resumable::verify_route(destination, displayed_destination, true)?;
        crate::tree_copy_stage::check_destination_protection(destination).map(|_| ())
    };
    destination_route()?;
    let source = DirectoryHandle::open_without_symlinks(&retired.path)?;
    if source.identity() != retired.expected {
        return Err(io::Error::other("retired source directory changed"));
    }
    let published_path = displayed_destination.join(name);
    let target = DirectoryHandle::open_without_symlinks(&published_path)?;
    if target.identity() != published_identity {
        return Err(io::Error::other(
            "published destination folder was replaced",
        ));
    }

    let output_root = NamespaceObservation::from_stat(&fs::fstat(&target.fd)?)
        .ok_or_else(|| io::Error::other("copied root observation unavailable"))?;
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
    let output_members: Vec<_> = observations
        .iter()
        .map(|(_, copied)| {
            NamespaceObservation::from_stat(copied)
                .ok_or_else(|| io::Error::other("copied member observation unavailable"))
        })
        .collect::<io::Result<_>>()?;
    let confined =
        crate::tree_copy_stage::confined_output(output_root, output_members.iter().copied());
    let destination_scope = || -> io::Result<()> {
        destination_route()?;
        crate::tree_copy_stage::check_destination_protection(destination)?
            .require_confined_tree(confined)?;
        if NamespaceObservation::from_stat(&stat(destination, name)?) != Some(output_root)
            || NamespaceObservation::from_stat(&fs::fstat(&target.fd)?) != Some(output_root)
        {
            return Err(io::Error::other("copied root scope changed"));
        }
        Ok(())
    };
    let full_output_scope = || -> io::Result<()> {
        destination_scope()?;
        for (entry, expected) in target_plan.entries.iter().zip(&output_members) {
            let parent = pinned_child_dir(
                &target,
                entry
                    .relative
                    .parent()
                    .ok_or_else(|| io::Error::other("invalid output parent"))?,
            )
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
            if NamespaceObservation::from_stat(&stat(
                &parent,
                entry
                    .relative
                    .file_name()
                    .ok_or_else(|| io::Error::other("invalid output name"))?,
            )?) != Some(*expected)
            {
                return Err(io::Error::other("copied member scope changed"));
            }
        }
        destination_scope()
    };
    full_output_scope()?;
    let payload = tree_copy_payload::measure(&source_plan, cancel)
        .map_err(|error| io::Error::other(format!("{error:?}")))?;
    payload
        .validate_current(&source_plan, cancel)
        .map_err(|error| io::Error::other(format!("{error:?}")))?;
    destination_route()?;
    if identity(&stat(destination, name)?) != target.identity() {
        return Err(io::Error::other("copied destination changed"));
    }
    progress(CopyProgress::Retiring);
    cancelled(cancel)?;
    let groups = crate::tree_copy_links::TreeLinkGroups::new(&source_plan.entries);
    for (index, entry) in target_plan.entries.iter().enumerate() {
        if let Some(group) = groups.get(index)
            && target_plan.entries[group.first].identity != entry.identity
        {
            return Err(io::Error::other("copied hard-link group changed"));
        }
    }
    full_output_scope()?;
    (hooks.checkpoint)(MoveCheckpoint::SourceDeleteStarted)?;
    full_output_scope()?;
    let mut last_unlink = std::collections::HashMap::new();
    for (index, (entry, (observed, copied))) in source_plan
        .entries
        .iter()
        .zip(&observations)
        .enumerate()
        .rev()
    {
        cancelled(cancel)?;
        destination_scope()?;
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
        if NamespaceObservation::from_stat(&stat(&output_parent, leaf)?)
            != Some(output_members[index])
        {
            return Err(io::Error::other(
                "copied member permissions changed during retirement",
            ));
        }
        let pin = if let Some(group) = groups.get(index) {
            let expected = last_unlink
                .get(&group.first)
                .copied()
                .or_else(|| NamespaceObservation::from_stat(observed))
                .ok_or_else(|| io::Error::other("source hard-link observation unavailable"))?;
            let pin = fs::openat2(
                &parent.fd,
                leaf,
                OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
                fs::ResolveFlags::BENEATH
                    | fs::ResolveFlags::NO_SYMLINKS
                    | fs::ResolveFlags::NO_XDEV,
            )?;
            if NamespaceObservation::from_stat(&fs::fstat(&pin)?) != Some(expected)
                || NamespaceObservation::from_stat(&stat(&parent, leaf)?) != Some(expected)
            {
                return Err(io::Error::other("source hard-link group changed"));
            }
            Some((group.first, expected, pin))
        } else if entry.kind == FileKind::Directory {
            if identity(&stat(&parent, leaf)?) != entry.identity {
                return Err(io::Error::other(
                    "source directory changed during retirement",
                ));
            }
            None
        } else {
            same(&parent, leaf, observed)?;
            None
        };
        let flags = if entry.kind == FileKind::Directory {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        destination_scope()?;
        fs::unlinkat(&parent.fd, leaf, flags)?;
        retired.modified = true;
        if let Some((group, before, pin)) = pin {
            let after = NamespaceObservation::from_stat(&fs::fstat(&pin)?)
                .ok_or_else(|| io::Error::other("source hard-link observation unavailable"))?;
            if !crate::tree_copy_links::follows_link_removal(before, after) {
                return Err(io::Error::other(
                    "source hard-link count changed during unlink",
                ));
            }
            last_unlink.insert(group, after);
        }
    }
    if identity(&stat(&retired.wrapper, OsStr::new("item"))?) != retired.expected {
        return Err(io::Error::other("source tree changed during retirement"));
    }
    cancelled(cancel)?;
    destination_route()?;
    if identity(&stat(destination, name)?) != target.identity() {
        return Err(io::Error::other(
            "copied destination changed during retirement",
        ));
    }
    full_output_scope()?;
    fs::unlinkat(&retired.wrapper.fd, "item", AtFlags::REMOVEDIR)?;
    retired.contains_item = false;
    full_output_scope()?;
    Ok(LegacyTreeOutput {
        root: target,
        observed: output_root,
        members: target_plan
            .entries
            .into_iter()
            .zip(output_members)
            .map(|(entry, witness)| (entry.relative, witness))
            .collect(),
        confined,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::copy::publication_probe::{Point, with_probe};
    use crate::copy_tree_no_replace;
    use std::os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    };

    thread_local! {
        static COMPARISON_PROBE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
        static SOURCE_SYNC_FAILURE: std::cell::Cell<Option<SourceSyncPhase>> = const { std::cell::Cell::new(None) };
        static SAME_MOUNT_SYNC_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    pub(super) fn before_source_sync(phase: SourceSyncPhase) -> io::Result<()> {
        if SOURCE_SYNC_FAILURE.with(|slot| slot.get() == Some(phase)) {
            return Err(io::Error::other("injected source namespace sync failure"));
        }
        Ok(())
    }

    pub(super) fn before_same_mount_sync() -> io::Result<()> {
        if SAME_MOUNT_SYNC_FAILURE.with(|slot| slot.replace(false)) {
            return Err(io::Error::other(
                "injected same-mount directory sync failure",
            ));
        }
        Ok(())
    }

    fn with_source_sync_failure<T>(phase: SourceSyncPhase, run: impl FnOnce() -> T) -> T {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                SOURCE_SYNC_FAILURE.with(|slot| slot.set(None));
            }
        }
        SOURCE_SYNC_FAILURE.with(|slot| {
            assert!(slot.replace(Some(phase)).is_none());
        });
        let _reset = Reset;
        run()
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

        fn raw_parent(mut self) -> Self {
            let mut name = self.from.file_name().unwrap().as_bytes().to_vec();
            name.extend_from_slice(b"-\x80\n");
            let renamed = self.from.with_file_name(OsString::from_vec(name));
            std::fs::rename(&self.from, &renamed).unwrap();
            self.from = renamed;
            self
        }

        fn raw_target(mut self) -> Self {
            let mut name = self.to.file_name().unwrap().as_bytes().to_vec();
            name.extend_from_slice(b"-\x81\n");
            let renamed = self.to.with_file_name(OsString::from_vec(name));
            std::fs::rename(&self.to, &renamed).unwrap();
            self.to = renamed;
            self
        }

        fn leaf<'a>(&'a self, name: &'a OsStr) -> RegularMoveSource<'a> {
            RegularMoveSource {
                parent: &self.source,
                displayed_parent: &self.from,
                name,
                identity: identity(&stat(&self.source, name).unwrap()),
            }
        }

        fn receipt(
            &self,
            kind: FileKind,
            same_mount: bool,
            progress: &dyn Fn(CopyProgress),
        ) -> Result<MoveAcrossReceipt, MoveAcrossError> {
            let local = self.from.join("same-target");
            let local_handle;
            let (target, path) = if same_mount {
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&local)
                    .unwrap();
                local_handle = DirectoryHandle::open_without_symlinks(&local).unwrap();
                (&local_handle, local.as_path())
            } else {
                (&self.target, self.to.as_path())
            };
            let source = self.leaf(OsStr::new("item"));
            let cancel = Cancellation::default();
            match kind {
                FileKind::Regular => move_regular_across_mounts_no_replace_with_receipt(
                    source, target, path, &cancel, progress,
                ),
                FileKind::Symlink => move_symlink_across_mounts_no_replace_with_receipt(
                    source, target, path, &cancel, progress,
                ),
                FileKind::Directory => move_folder_across_mounts_no_replace_with_receipt(
                    FolderMoveSource {
                        parent: source.parent,
                        displayed_parent: source.displayed_parent,
                        name: source.name,
                        identity: source.identity,
                    },
                    target,
                    path,
                    &cancel,
                    progress,
                ),
                FileKind::Other => unreachable!(),
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.from);
            let _ = std::fs::remove_dir_all(&self.to);
        }
    }

    fn make_receipt_source(fixture: &Fixture, kind: FileKind) {
        let path = fixture.from.join("item");
        match kind {
            FileKind::Regular => std::fs::write(path, b"payload").unwrap(),
            FileKind::Symlink => symlink("missing", path).unwrap(),
            FileKind::Directory => {
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&path)
                    .unwrap();
                std::fs::write(path.join("leaf"), b"payload").unwrap();
            }
            FileKind::Other => unreachable!(),
        }
    }

    #[test]
    fn source_hold_sync_failure_restores_all_kinds_before_retirement() {
        for kind in [FileKind::Regular, FileKind::Symlink, FileKind::Directory] {
            let Some(fixture) = Fixture::new() else {
                println!("cross-volume source-sync fixture unavailable");
                return;
            };
            make_receipt_source(&fixture, kind);
            let source_identity = fixture.leaf(OsStr::new("item")).identity;
            let retiring = std::cell::Cell::new(false);
            let receipt = with_source_sync_failure(SourceSyncPhase::Held, || {
                fixture.receipt(kind, false, &|phase| {
                    if phase == CopyProgress::Retiring {
                        retiring.set(true);
                    }
                })
            })
            .unwrap();
            let MoveAcrossOutcome::CopiedSourceRetained { source, reason, .. } = receipt.outcome
            else {
                panic!("unconfirmed source hold must preserve the source");
            };
            assert_eq!(
                source,
                MoveSourceLocation::Original(fixture.from.join("item"))
            );
            assert!(
                reason
                    .to_string()
                    .contains("injected source namespace sync failure")
            );
            assert!(!retiring.get());
            assert_eq!(receipt.identity, None);
            assert_eq!(fixture.leaf(OsStr::new("item")).identity, source_identity);
            assert!(std::fs::symlink_metadata(fixture.to.join("item")).is_ok());
            assert_eq!(std::fs::read_dir(&fixture.from).unwrap().count(), 1);
        }
    }

    #[test]
    fn source_retirement_sync_failure_never_reports_a_complete_move() {
        for kind in [FileKind::Regular, FileKind::Symlink, FileKind::Directory] {
            let Some(fixture) = Fixture::new() else {
                println!("cross-volume source-sync fixture unavailable");
                return;
            };
            make_receipt_source(&fixture, kind);
            let receipt = with_source_sync_failure(SourceSyncPhase::Retired, || {
                fixture.receipt(kind, false, &|_| {})
            })
            .unwrap();
            let MoveAcrossOutcome::SourceSyncUnconfirmed {
                reason,
                destination_staging_remains,
            } = receipt.outcome
            else {
                panic!("unconfirmed retirement must remain uncertain");
            };
            assert!(
                reason
                    .to_string()
                    .contains("injected source namespace sync failure")
            );
            assert!(destination_staging_remains.is_none());
            assert_eq!(receipt.identity, None);
            assert!(std::fs::symlink_metadata(fixture.from.join("item")).is_err());
            match kind {
                FileKind::Regular => {
                    assert_eq!(std::fs::read(fixture.to.join("item")).unwrap(), b"payload")
                }
                FileKind::Symlink => assert_eq!(
                    std::fs::read_link(fixture.to.join("item")).unwrap(),
                    Path::new("missing")
                ),
                FileKind::Directory => assert_eq!(
                    std::fs::read(fixture.to.join("item/leaf")).unwrap(),
                    b"payload"
                ),
                FileKind::Other => unreachable!(),
            }
        }
    }

    #[test]
    fn restoration_sync_failure_keeps_the_actual_original_route() {
        let Some(fixture) = Fixture::new() else {
            println!("cross-volume source-sync fixture unavailable");
            return;
        };
        make_receipt_source(&fixture, FileKind::Regular);
        let source = fixture.leaf(OsStr::new("item"));
        let mut retired = Retirement::take(&source, &Cancellation::default()).unwrap();
        let outcome = with_source_sync_failure(SourceSyncPhase::Restored, || {
            retired.retained(io::Error::other("verification interrupted"), None)
        });
        let MoveAcrossOutcome::CopiedSourceRetained { source, reason, .. } = outcome else {
            panic!("restoration uncertainty must retain a review route");
        };
        assert_eq!(
            source,
            MoveSourceLocation::Original(fixture.from.join("item"))
        );
        assert!(
            reason
                .to_string()
                .contains("source restoration was not confirmed")
        );
        assert_eq!(
            std::fs::read(fixture.from.join("item")).unwrap(),
            b"payload"
        );
        drop(retired);
        assert_eq!(std::fs::read_dir(&fixture.from).unwrap().count(), 1);
    }

    #[test]
    fn verified_move_receipts_hold_exact_identity_for_all_kinds_and_devices() {
        for same_mount in [true, false] {
            for kind in [FileKind::Regular, FileKind::Symlink, FileKind::Directory] {
                let Some(fixture) = Fixture::new() else {
                    return;
                };
                make_receipt_source(&fixture, kind);
                let before = fixture.leaf(OsStr::new("item")).identity;
                let receipt = fixture.receipt(kind, same_mount, &|_| {}).unwrap();
                assert!(matches!(receipt.outcome, MoveAcrossOutcome::Moved));
                let output = if same_mount {
                    fixture.from.join("same-target/item")
                } else {
                    fixture.to.join("item")
                };
                let metadata = std::fs::symlink_metadata(output).unwrap();
                let expected = FileIdentity {
                    device: metadata.dev(),
                    inode: metadata.ino(),
                };
                assert_eq!(receipt.identity, Some(expected));
                assert_eq!(expected == before, same_mount);
                assert!(std::fs::symlink_metadata(fixture.from.join("item")).is_err());
            }
        }
    }

    #[test]
    fn group_writable_destination_allows_same_mount_rename_only() {
        for kind in [FileKind::Regular, FileKind::Symlink, FileKind::Directory] {
            let Some(fixture) = Fixture::new() else {
                return;
            };
            make_receipt_source(&fixture, kind);
            let name = OsStr::new("item");
            let expected = fixture.leaf(name).identity;
            let original = fixture.from.join(name);

            std::fs::set_permissions(&fixture.to, std::fs::Permissions::from_mode(0o775)).unwrap();
            assert!(fixture.receipt(kind, false, &|_| {}).is_err());
            assert_eq!(fixture.leaf(name).identity, expected);
            assert!(std::fs::read_dir(&fixture.to).unwrap().next().is_none());

            let local = fixture.from.join("same-target");
            std::fs::create_dir(&local).unwrap();
            std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o775)).unwrap();
            let destination = DirectoryHandle::open_without_symlinks(&local).unwrap();
            let receipt = checkpointed_receipt(
                &fixture,
                kind,
                name,
                &destination,
                &local,
                &Cancellation::default(),
                &|phase| {
                    assert!(matches!(phase, MoveCheckpoint::PublicationCandidate { .. }));
                    Ok(())
                },
            )
            .unwrap();
            assert!(matches!(receipt.outcome, MoveAcrossOutcome::Moved));
            assert_eq!(receipt.identity, Some(expected));
            assert_eq!(identity(&stat(&destination, name).unwrap()), expected);
            assert!(std::fs::symlink_metadata(original).is_err());
        }
    }

    #[test]
    fn same_mount_sync_failure_is_uncertain_after_exact_move_for_all_kinds() {
        for kind in [FileKind::Regular, FileKind::Symlink, FileKind::Directory] {
            let Some(fixture) = Fixture::new() else {
                println!("move fixture unavailable");
                return;
            };
            make_receipt_source(&fixture, kind);
            SAME_MOUNT_SYNC_FAILURE.with(|slot| slot.set(true));
            let receipt = fixture.receipt(kind, true, &|_| {}).unwrap();
            assert!(matches!(
                receipt.outcome,
                MoveAcrossOutcome::MovedUnverified
            ));
            assert_eq!(receipt.identity, None);
            assert!(std::fs::symlink_metadata(fixture.from.join("item")).is_err());
            assert!(std::fs::symlink_metadata(fixture.from.join("same-target/item")).is_ok());
            SAME_MOUNT_SYNC_FAILURE.with(|slot| assert!(!slot.get()));
        }
    }

    #[test]
    fn cross_volume_same_content_replacement_retains_source_without_locate_authority() {
        for kind in [FileKind::Regular, FileKind::Symlink, FileKind::Directory] {
            let Some(fixture) = Fixture::new() else {
                return;
            };
            make_receipt_source(&fixture, kind);
            let before = fixture.leaf(OsStr::new("item")).identity;
            let replaced = std::cell::Cell::new(false);
            let receipt = fixture
                .receipt(kind, false, &|phase| {
                    if phase == CopyProgress::Verifying && !replaced.replace(true) {
                        let path = fixture.to.join("item");
                        std::fs::rename(&path, fixture.to.join("held-output")).unwrap();
                        match kind {
                            FileKind::Regular => std::fs::write(path, b"payload").unwrap(),
                            FileKind::Symlink => symlink("missing", path).unwrap(),
                            FileKind::Directory => {
                                std::fs::create_dir(&path).unwrap();
                                std::fs::write(path.join("leaf"), b"payload").unwrap();
                            }
                            FileKind::Other => unreachable!(),
                        }
                    }
                })
                .unwrap();
            assert!(replaced.get());
            assert!(matches!(
                receipt.outcome,
                MoveAcrossOutcome::CopiedSourceRetained { .. }
            ));
            assert_eq!(receipt.identity, None);
            assert_eq!(fixture.leaf(OsStr::new("item")).identity, before);
            assert!(std::fs::symlink_metadata(fixture.to.join("held-output")).is_ok());
            assert!(std::fs::symlink_metadata(fixture.to.join("item")).is_ok());
        }
    }

    #[test]
    fn true_cross_volume_cancelled_retirement_returns_exact_original_routes_for_each_kind() {
        for kind in [FileKind::Regular, FileKind::Symlink, FileKind::Directory] {
            let Some(fixture) = Fixture::new().map(Fixture::raw_parent) else {
                println!("cross-volume original-route test unavailable on this filesystem setup");
                return;
            };
            assert_ne!(
                fixture.source.identity().device,
                fixture.target.identity().device
            );
            let name = OsStr::from_bytes(b"native-%\x81");
            let original = fixture.from.join(name);
            let link_target = Path::new(OsStr::from_bytes(b"missing-\x82"));
            match kind {
                FileKind::Regular => std::fs::write(&original, b"original exact bytes").unwrap(),
                FileKind::Symlink => symlink(link_target, &original).unwrap(),
                FileKind::Directory => {
                    std::fs::create_dir(&original).unwrap();
                    std::fs::write(original.join("inner"), b"original exact bytes").unwrap();
                }
                FileKind::Other => unreachable!(),
            }
            let cancel = Cancellation::default();
            let reached_retirement = std::cell::Cell::new(false);
            let progress = |event| {
                if event == CopyProgress::Retiring {
                    assert!(std::fs::symlink_metadata(&original).is_err());
                    reached_retirement.set(true);
                    cancel.cancel();
                }
            };
            let source = fixture.leaf(name);
            let result = match kind {
                FileKind::Regular => move_regular_across_mounts_no_replace_with_progress(
                    source,
                    &fixture.target,
                    &fixture.to,
                    &cancel,
                    &progress,
                ),
                FileKind::Symlink => move_symlink_across_mounts_no_replace_with_progress(
                    source,
                    &fixture.target,
                    &fixture.to,
                    &cancel,
                    &progress,
                ),
                FileKind::Directory => move_folder_across_mounts_no_replace_with_progress(
                    FolderMoveSource {
                        parent: source.parent,
                        displayed_parent: source.displayed_parent,
                        name,
                        identity: source.identity,
                    },
                    &fixture.target,
                    &fixture.to,
                    &cancel,
                    &progress,
                ),
                FileKind::Other => unreachable!(),
            }
            .unwrap();
            let MoveAcrossOutcome::CopiedSourceRetained {
                source,
                reason,
                destination_staging_remains,
            } = result
            else {
                panic!("a cancelled retirement must preserve the published-copy outcome");
            };
            assert!(reached_retirement.get());
            assert_eq!(source, MoveSourceLocation::Original(original.clone()));
            assert_eq!(reason.kind(), io::ErrorKind::Interrupted);
            assert!(destination_staging_remains.is_none());
            for path in [&original, &fixture.to.join(name)] {
                match kind {
                    FileKind::Regular => {
                        assert_eq!(std::fs::read(path).unwrap(), b"original exact bytes")
                    }
                    FileKind::Symlink => assert_eq!(std::fs::read_link(path).unwrap(), link_target),
                    FileKind::Directory => assert_eq!(
                        std::fs::read(path.join("inner")).unwrap(),
                        b"original exact bytes"
                    ),
                    FileKind::Other => unreachable!(),
                }
            }
            assert_eq!(std::fs::read_dir(&fixture.from).unwrap().count(), 1);
        }
        println!(
            "true cross-volume retained routes preserved native bytes for regular, symlink and directory sources"
        );
    }

    #[test]
    fn conflicting_restore_returns_exact_private_retirement_route_without_overwriting_original_name()
     {
        let Some(fixture) = Fixture::new().map(Fixture::raw_parent) else {
            println!("cross-volume retirement-route test unavailable on this filesystem setup");
            return;
        };
        let name = OsStr::from_bytes(b"source-\x81");
        let original = fixture.from.join(name);
        std::fs::write(&original, b"retained original").unwrap();
        let source = fixture.leaf(name);
        fixture
            .target
            .copy_regular_no_replace(
                CopySource {
                    parent: source.parent,
                    displayed_parent: source.displayed_parent,
                    name,
                    expected_file: source.identity,
                },
                CopyDestination {
                    displayed_parent: &fixture.to,
                    name,
                },
                &Cancellation::default(),
            )
            .unwrap();
        let mut retired = Retirement::take(&source, &Cancellation::default()).unwrap();
        let retained_path = retired.path.clone();
        std::fs::write(&original, b"new occupant").unwrap();
        let outcome = retired.retained(
            io::Error::new(io::ErrorKind::Interrupted, "cancelled after publication"),
            None,
        );
        let MoveAcrossOutcome::CopiedSourceRetained {
            source,
            reason,
            destination_staging_remains,
        } = outcome
        else {
            panic!("failed restore must expose its review route");
        };
        assert_eq!(
            source,
            MoveSourceLocation::Retirement(retained_path.clone())
        );
        assert_eq!(reason.kind(), io::ErrorKind::Interrupted);
        assert!(destination_staging_remains.is_none());
        assert!(retained_path.starts_with(&fixture.from));
        assert!(
            retained_path
                .as_os_str()
                .as_bytes()
                .windows(2)
                .any(|part| part == b"\x80\n")
        );
        drop(retired);
        assert_eq!(std::fs::read(&retained_path).unwrap(), b"retained original");
        assert_eq!(std::fs::read(&original).unwrap(), b"new occupant");
        assert_eq!(
            std::fs::read(fixture.to.join(name)).unwrap(),
            b"retained original"
        );
        println!("true cross-volume review route kept the exact native private retirement payload");
    }

    #[test]
    fn folder_move_keeps_native_destination_staging_routes_after_success_or_late_cancellation() {
        for late_cancel in [false, true] {
            let Some(fixture) = Fixture::new().map(|fixture| fixture.raw_parent().raw_target())
            else {
                println!(
                    "cross-volume destination staging test unavailable on this filesystem setup"
                );
                return;
            };
            assert_ne!(
                fixture.source.identity().device,
                fixture.target.identity().device
            );
            let name = OsStr::from_bytes(b"folder-%\x82");
            let original = fixture.from.join(name);
            std::fs::create_dir(&original).unwrap();
            std::fs::write(original.join("inner"), b"complete copied payload").unwrap();
            let cancel = Cancellation::default();
            let staged = std::cell::RefCell::new(None::<PathBuf>);
            let source = fixture.leaf(name);
            let result = move_folder_across_mounts_no_replace_with_progress(
                FolderMoveSource {
                    parent: source.parent,
                    displayed_parent: source.displayed_parent,
                    name,
                    identity: source.identity,
                },
                &fixture.target,
                &fixture.to,
                &cancel,
                &|phase| {
                    if phase == CopyProgress::Finalizing && staged.borrow().is_none() {
                        let wrappers = std::fs::read_dir(&fixture.to)
                            .unwrap()
                            .map(|entry| entry.unwrap().path())
                            .filter(|path| {
                                path.file_name()
                                    .unwrap()
                                    .as_bytes()
                                    .starts_with(b".jwm-files-copy-")
                            })
                            .collect::<Vec<_>>();
                        assert_eq!(wrappers.len(), 1);
                        // This sibling is outside the staged tree. Publishing
                        // the exact tree succeeds while wrapper cleanup leaves
                        // the independently created marker untouched.
                        let wrapper = wrappers.into_iter().next().unwrap();
                        std::fs::write(
                            wrapper.join("preserved-marker"),
                            b"retained staging marker",
                        )
                        .unwrap();
                        staged.replace(Some(wrapper));
                    }
                    if late_cancel && phase == CopyProgress::Retiring {
                        cancel.cancel();
                    }
                },
            )
            .unwrap();
            let expected = staged
                .into_inner()
                .expect("the real staging wrapper was observed");
            let retained = if late_cancel {
                let MoveAcrossOutcome::CopiedSourceRetained {
                    source,
                    reason,
                    destination_staging_remains,
                } = result
                else {
                    panic!("late cancellation must retain the complete destination observation");
                };
                assert_eq!(source, MoveSourceLocation::Original(original.clone()));
                assert_eq!(reason.kind(), io::ErrorKind::Interrupted);
                assert_eq!(
                    std::fs::read(original.join("inner")).unwrap(),
                    b"complete copied payload"
                );
                destination_staging_remains
                    .expect("source interruption preserves destination residue")
            } else {
                let MoveAcrossOutcome::MovedWithStaging { staging_remains } = result else {
                    panic!("a completed move reports staging cleanup separately");
                };
                assert!(std::fs::symlink_metadata(&original).is_err());
                staging_remains
            };
            assert_eq!(retained, expected);
            assert!(retained.starts_with(&fixture.to));
            assert!(
                retained
                    .as_os_str()
                    .as_bytes()
                    .windows(2)
                    .any(|part| part == b"\x81\n")
            );
            assert_eq!(
                std::fs::read(retained.join("preserved-marker")).unwrap(),
                b"retained staging marker"
            );
            assert_eq!(
                std::fs::read(fixture.to.join(name).join("inner")).unwrap(),
                b"complete copied payload"
            );
            assert_eq!(std::fs::read_dir(&fixture.to).unwrap().count(), 2);
        }
        println!(
            "true cross-volume folder move preserved native destination staging routes on success and interruption"
        );
    }

    #[test]
    fn cross_volume_progress_reaches_verification_before_retirement_and_keeps_cancelled_source() {
        use std::cell::RefCell;
        let Some(fixture) = Fixture::new() else {
            return;
        };
        let name = OsStr::new("progress-file");
        let data = vec![b'p'; 256 * 1024];
        std::fs::write(fixture.from.join(name), &data).unwrap();
        let events = RefCell::new(Vec::new());
        let cancel = Cancellation::default();
        let result = move_regular_across_mounts_no_replace_with_progress(
            fixture.leaf(name),
            &fixture.target,
            &fixture.to,
            &cancel,
            &|event| {
                events.borrow_mut().push(event);
                if event == CopyProgress::Retiring {
                    cancel.cancel();
                }
            },
        )
        .unwrap();
        assert!(matches!(
            result,
            MoveAcrossOutcome::CopiedSourceRetained { .. }
        ));
        assert_eq!(std::fs::read(fixture.from.join(name)).unwrap(), data);
        assert_eq!(std::fs::read(fixture.to.join(name)).unwrap(), data);
        let events = events.into_inner();
        let staged = events
            .iter()
            .position(|event| {
                matches!(
                    event, CopyProgress::Staging { completed, total } if completed == total
                )
            })
            .unwrap();
        let verified = events
            .iter()
            .position(|event| *event == CopyProgress::Verifying)
            .unwrap();
        let retired = events
            .iter()
            .position(|event| *event == CopyProgress::Retiring)
            .unwrap();
        assert!(staged < verified && verified < retired);
    }

    #[test]
    fn cross_volume_folder_progress_reports_aggregate_bytes_and_retirement() {
        use std::cell::RefCell;
        let Some(fixture) = Fixture::new() else {
            return;
        };
        let name = OsStr::new("progress-folder");
        let root = fixture.from.join(name);
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("one"), b"first").unwrap();
        std::fs::write(root.join("two"), b"second").unwrap();
        let events = RefCell::new(Vec::new());
        let leaf = fixture.leaf(name);
        let outcome = move_folder_across_mounts_no_replace_with_progress(
            FolderMoveSource {
                parent: leaf.parent,
                displayed_parent: leaf.displayed_parent,
                name,
                identity: leaf.identity,
            },
            &fixture.target,
            &fixture.to,
            &Cancellation::default(),
            &|event| events.borrow_mut().push(event),
        )
        .unwrap();
        assert!(matches!(outcome, MoveAcrossOutcome::Moved));
        assert!(!root.exists());
        assert_eq!(
            std::fs::read(fixture.to.join(name).join("two")).unwrap(),
            b"second"
        );
        let events = events.into_inner();
        assert!(events.contains(&CopyProgress::Staging {
            completed: 11,
            total: 11
        }));
        assert_eq!(events.last(), Some(&CopyProgress::Retiring));
    }

    #[test]
    fn cancelling_empty_folder_retirement_keeps_the_original_directory() {
        let Some(fixture) = Fixture::new() else {
            return;
        };
        let name = OsStr::new("empty-progress-folder");
        let root = fixture.from.join(name);
        std::fs::create_dir(&root).unwrap();
        let leaf = fixture.leaf(name);
        let cancel = Cancellation::default();
        let outcome = move_folder_across_mounts_no_replace_with_progress(
            FolderMoveSource {
                parent: leaf.parent,
                displayed_parent: leaf.displayed_parent,
                name,
                identity: leaf.identity,
            },
            &fixture.target,
            &fixture.to,
            &cancel,
            &|event| {
                if event == CopyProgress::Retiring {
                    cancel.cancel();
                }
            },
        )
        .unwrap();
        assert!(matches!(
            outcome,
            MoveAcrossOutcome::CopiedSourceRetained { .. }
        ));
        assert!(root.is_dir());
        assert!(fixture.to.join(name).is_dir());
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
            MoveAcrossOutcome::CopiedSourceRetained { .. }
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
            MoveAcrossOutcome::CopiedSourceRetained { .. }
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
        let copy = copy_tree_no_replace(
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
            (&original, copy.identity),
            &fixture.target,
            &fixture.to,
            name,
            &MoveHooks {
                cancel: &Cancellation::default(),
                progress: &|_| {},
                checkpoint: &|_| Ok(()),
            },
        )
        .unwrap_err();
        assert!(matches!(
            retired.retained(error, None),
            MoveAcrossOutcome::CopiedSourceRetained { .. }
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
            let copy = copy_tree_no_replace(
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
                (&original, copy.identity),
                &fixture.target,
                &fixture.to,
                name,
                &MoveHooks {
                    cancel: &Cancellation::default(),
                    progress: &|_| {},
                    checkpoint: &|_| Ok(()),
                },
            )
            .unwrap_err();
            assert!(matches!(
                retired.retained(error, None),
                MoveAcrossOutcome::CopiedSourceRetained { .. }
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
            matches!(outcome, MoveAcrossOutcome::CopiedSourceRetained { .. }),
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

    fn checkpointed_receipt(
        fixture: &Fixture,
        kind: FileKind,
        name: &OsStr,
        destination: &DirectoryHandle,
        displayed_destination: &Path,
        cancel: &Cancellation,
        checkpoint: &dyn Fn(MoveCheckpoint) -> io::Result<()>,
    ) -> Result<MoveAcrossReceipt, MoveAcrossError> {
        checkpointed_receipt_observed(
            fixture,
            kind,
            name,
            destination,
            displayed_destination,
            &MoveHooks {
                cancel,
                progress: &|_| {},
                checkpoint,
            },
        )
    }

    fn checkpointed_receipt_observed(
        fixture: &Fixture,
        kind: FileKind,
        name: &OsStr,
        destination: &DirectoryHandle,
        displayed_destination: &Path,
        hooks: &MoveHooks<'_>,
    ) -> Result<MoveAcrossReceipt, MoveAcrossError> {
        let source = fixture.leaf(name);
        match kind {
            FileKind::Regular => move_regular_across_mounts_no_replace_checkpointed_with_receipt(
                source,
                destination,
                displayed_destination,
                hooks.cancel,
                hooks.progress,
                hooks.checkpoint,
            ),
            FileKind::Symlink => move_symlink_across_mounts_no_replace_checkpointed_with_receipt(
                source,
                destination,
                displayed_destination,
                hooks.cancel,
                hooks.progress,
                hooks.checkpoint,
            ),
            FileKind::Directory => move_folder_across_mounts_no_replace_checkpointed_with_receipt(
                FolderMoveSource {
                    parent: source.parent,
                    displayed_parent: source.displayed_parent,
                    name: source.name,
                    identity: source.identity,
                },
                destination,
                displayed_destination,
                hooks.cancel,
                hooks.progress,
                hooks.checkpoint,
            ),
            FileKind::Other => unreachable!(),
        }
    }

    fn checkpoint_item(fixture: &Fixture, kind: FileKind, name: &OsStr) {
        let path = fixture.from.join(name);
        match kind {
            FileKind::Regular => std::fs::write(path, b"checkpoint verified bytes").unwrap(),
            FileKind::Symlink => symlink(OsStr::from_bytes(b"missing-\x81"), path).unwrap(),
            FileKind::Directory => {
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&path)
                    .unwrap();
                std::fs::write(path.join("inner"), b"checkpoint verified bytes").unwrap();
            }
            FileKind::Other => unreachable!(),
        }
    }

    fn check_checkpoint_item(path: &Path, kind: FileKind) {
        match kind {
            FileKind::Regular => {
                assert_eq!(std::fs::read(path).unwrap(), b"checkpoint verified bytes")
            }
            FileKind::Symlink => assert_eq!(
                std::fs::read_link(path).unwrap().as_os_str(),
                OsStr::from_bytes(b"missing-\x81")
            ),
            FileKind::Directory => assert_eq!(
                std::fs::read(path.join("inner")).unwrap(),
                b"checkpoint verified bytes"
            ),
            FileKind::Other => unreachable!(),
        }
    }

    #[test]
    fn cross_volume_checkpoints_precede_source_take_and_refusal_retains_each_kind() {
        for kind in [FileKind::Regular, FileKind::Symlink, FileKind::Directory] {
            // Refuse each destructive boundary independently after a synced
            // destination, including before the first source deletion.
            for refuse in 0..=3 {
                let Some(fixture) = Fixture::new().map(Fixture::raw_parent) else {
                    println!("cross-volume checkpoint test unavailable on this filesystem setup");
                    return;
                };
                println!(
                    "checkpoint actual source_device={} destination_device={} kind={kind:?} refusal={refuse}",
                    fixture.source.identity().device,
                    fixture.target.identity().device
                );
                assert_ne!(
                    fixture.source.identity().device,
                    fixture.target.identity().device
                );
                let name = OsStr::from_bytes(b"checkpoint-\x80");
                checkpoint_item(&fixture, kind, name);
                let original = fixture.from.join(name);
                let expected = fixture.leaf(name).identity;
                let phases = RefCell::new(Vec::new());
                let candidate = std::cell::Cell::new(None);
                let recorded_hold = RefCell::new(None);
                let hook = |phase| {
                    match &phase {
                        MoveCheckpoint::PublicationCandidate {
                            name: actual,
                            identity,
                        } => {
                            assert_eq!(actual, name);
                            assert!(std::fs::symlink_metadata(fixture.to.join(name)).is_err());
                            assert_eq!(identity.device, fixture.target.identity().device);
                            candidate.set(Some(*identity));
                            assert_eq!(phases.borrow().len(), 0);
                        }
                        MoveCheckpoint::DestinationSynced {
                            name: actual,
                            identity,
                        } => {
                            assert_eq!(actual, name);
                            assert_eq!(Some(*identity), candidate.get());
                            assert_eq!(
                                super::identity(&stat(&fixture.target, name).unwrap()),
                                *identity
                            );
                            check_checkpoint_item(&fixture.to.join(name), kind);
                            assert_eq!(std::fs::read_dir(&fixture.from).unwrap().count(), 1);
                            assert_eq!(phases.borrow().len(), 1);
                        }
                        MoveCheckpoint::RetirementBound {
                            path,
                            identity,
                            original_parent,
                            hold_parent,
                        } => {
                            assert_eq!(*original_parent, fixture.source.identity());
                            let wrapper =
                                std::fs::symlink_metadata(path.parent().unwrap()).unwrap();
                            assert_eq!(
                                *hold_parent,
                                FileIdentity {
                                    device: wrapper.dev(),
                                    inode: wrapper.ino()
                                }
                            );
                            assert_eq!(*identity, expected);
                            assert_eq!(path.parent().unwrap().parent().unwrap(), fixture.from);
                            assert_eq!(path.file_name(), Some(OsStr::new("item")));
                            assert!(
                                std::fs::symlink_metadata(path).is_err(),
                                "source must not enter its hold before the route is recorded"
                            );
                            assert_eq!(
                                std::fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
                                0o700
                            );
                            recorded_hold.replace(Some(path.clone()));
                            assert_eq!(phases.borrow().len(), 2);
                        }
                        MoveCheckpoint::SourceDeleteStarted => {
                            assert_eq!(phases.borrow().len(), 3);
                            assert!(std::fs::symlink_metadata(&original).is_err());
                            let hold = recorded_hold.borrow();
                            let hold = hold.as_ref().unwrap();
                            let item = std::fs::symlink_metadata(hold).unwrap();
                            assert_eq!(
                                FileIdentity {
                                    device: item.dev(),
                                    inode: item.ino()
                                },
                                expected
                            );
                            check_checkpoint_item(hold, kind);
                            check_checkpoint_item(&fixture.to.join(name), kind);
                        }
                        MoveCheckpoint::TreeStaging { .. }
                        | MoveCheckpoint::TreeDestinationSynced { .. }
                        | MoveCheckpoint::TreeRetirementPrepared(_)
                        | MoveCheckpoint::TreeRetirementGate(_)
                        | MoveCheckpoint::TreeRetirementUnlinked(_)
                        | MoveCheckpoint::TreeRetirementSynced(_)
                        | MoveCheckpoint::TreeRetirementAck(_)
                        | MoveCheckpoint::TreeSourceRetired
                        | MoveCheckpoint::SymlinkPublished
                        | MoveCheckpoint::SymlinkStaging(_)
                        | MoveCheckpoint::SymlinkDestinationSynced { .. }
                        | MoveCheckpoint::SymlinkRetirementPrepared(_)
                        | MoveCheckpoint::SymlinkRetirementUnlinked
                        | MoveCheckpoint::SymlinkRetirementSynced
                        | MoveCheckpoint::SymlinkSourceRetired
                        | MoveCheckpoint::RegularRetirementPrepared(_)
                        | MoveCheckpoint::RegularRetirementUnlinked
                        | MoveCheckpoint::RegularRetirementSynced
                        | MoveCheckpoint::RegularStaging { .. }
                        | MoveCheckpoint::RegularDestinationSynced { .. }
                        | MoveCheckpoint::RegularSourceRetired => {
                            panic!("legacy worker must not emit resumable checkpoints")
                        }
                        MoveCheckpoint::SameMountSynced { .. } => {
                            panic!("cross-volume copy must not get a same-mount reversal witness")
                        }
                        MoveCheckpoint::RetirementReady { .. } => {
                            panic!("new moves must bind the original and hold parent identities")
                        }
                    }
                    if !matches!(phase, MoveCheckpoint::SourceDeleteStarted) {
                        assert_eq!(identity(&stat(&fixture.source, name).unwrap()), expected);
                        check_checkpoint_item(&original, kind);
                    }
                    let reject = matches!(phase, MoveCheckpoint::DestinationSynced { .. })
                        && refuse == 1
                        || matches!(phase, MoveCheckpoint::RetirementBound { .. }) && refuse == 2
                        || matches!(phase, MoveCheckpoint::SourceDeleteStarted) && refuse == 3;
                    phases.borrow_mut().push(phase);
                    if reject {
                        Err(io::Error::other("injected durable move checkpoint refusal"))
                    } else {
                        Ok(())
                    }
                };
                let result = checkpointed_receipt(
                    &fixture,
                    kind,
                    name,
                    &fixture.target,
                    &fixture.to,
                    &Cancellation::default(),
                    &hook,
                )
                .unwrap();
                if refuse == 0 {
                    assert!(matches!(result.outcome, MoveAcrossOutcome::Moved));
                    assert_eq!(result.identity, candidate.get());
                    assert!(std::fs::symlink_metadata(&original).is_err());
                    assert_eq!(phases.borrow().len(), 4);
                } else {
                    let MoveAcrossOutcome::CopiedSourceRetained { source, .. } = result.outcome
                    else {
                        panic!("refused source retirement must retain published-copy status")
                    };
                    assert_eq!(source, MoveSourceLocation::Original(original.clone()));
                    assert!(result.identity.is_none());
                    assert_eq!(identity(&stat(&fixture.source, name).unwrap()), expected);
                    check_checkpoint_item(&original, kind);
                }
                check_checkpoint_item(&fixture.to.join(name), kind);
                if let Some(path) = recorded_hold.borrow().as_ref() {
                    assert!(std::fs::symlink_metadata(path.parent().unwrap()).is_err());
                }
            }
        }
    }

    #[test]
    fn same_mount_candidate_gate_revalidates_source_and_cancel_for_all_kinds() {
        for kind in [FileKind::Regular, FileKind::Symlink, FileKind::Directory] {
            for refusal in 0..=3 {
                let Some(fixture) = Fixture::new() else {
                    return;
                };
                let name = OsStr::from_bytes(b"same-candidate-\x80");
                checkpoint_item(&fixture, kind, name);
                let path = fixture.from.join("same-target");
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&path)
                    .unwrap();
                let target = DirectoryHandle::open_without_symlinks(&path).unwrap();
                let expected = fixture.leaf(name).identity;
                let cancel = Cancellation::default();
                let phases = std::cell::Cell::new(0);
                let original = fixture.from.join(name);
                let held = fixture.from.join("held-original");
                let hook = |phase| {
                    let (actual, observed) = match phase {
                        MoveCheckpoint::SameMountSynced {
                            original_parent,
                            output,
                        } => {
                            assert_eq!(refusal, 0);
                            assert_eq!(original_parent, fixture.source.identity());
                            assert_eq!(output.metadata.file, expected);
                            let named = stat(&target, name).unwrap();
                            assert_eq!(
                                output,
                                crate::NamespaceObservation {
                                    metadata: crate::CopyObservation::from_stat(&named).unwrap(),
                                    mode: named.st_mode,
                                    uid: named.st_uid,
                                    gid: named.st_gid,
                                    links: named.st_nlink,
                                }
                            );
                            assert_eq!(phases.get(), 1);
                            phases.set(2);
                            return Ok(());
                        }
                        MoveCheckpoint::PublicationCandidate { name, identity } => (name, identity),
                        _ => {
                            panic!("same-mount atomic rename has no cross-volume retirement phase")
                        }
                    };
                    assert_eq!(actual, name);
                    assert_eq!(observed, expected);
                    assert_eq!(identity(&stat(&fixture.source, name).unwrap()), expected);
                    assert!(std::fs::symlink_metadata(path.join(name)).is_err());
                    phases.set(phases.get() + 1);
                    match refusal {
                        1 => return Err(io::Error::other("candidate was not durably recorded")),
                        2 => cancel.cancel(),
                        3 => {
                            std::fs::rename(&original, &held).unwrap();
                            std::fs::write(&original, b"foreign replacement stays").unwrap();
                        }
                        _ => {}
                    }
                    Ok(())
                };
                let result =
                    checkpointed_receipt(&fixture, kind, name, &target, &path, &cancel, &hook);
                assert_eq!(phases.get(), if refusal == 0 { 2 } else { 1 });
                match refusal {
                    0 => {
                        let receipt = result.unwrap();
                        assert!(matches!(receipt.outcome, MoveAcrossOutcome::Moved));
                        assert_eq!(receipt.identity, Some(expected));
                        check_checkpoint_item(&path.join(name), kind);
                    }
                    1 => {
                        assert!(matches!(result, Err(MoveAcrossError::Checkpoint(_))));
                        check_checkpoint_item(&original, kind);
                    }
                    2 => {
                        assert!(matches!(
                            result,
                            Err(MoveAcrossError::Regular(RegularMoveError::Cancelled))
                                | Err(MoveAcrossError::Folder(FolderMoveError::Guard(
                                    RegularMoveError::Cancelled
                                )))
                        ));
                        check_checkpoint_item(&original, kind);
                    }
                    3 => {
                        assert!(matches!(
                            result,
                            Err(MoveAcrossError::Regular(RegularMoveError::SourceChanged))
                                | Err(MoveAcrossError::Folder(FolderMoveError::Guard(
                                    RegularMoveError::SourceChanged
                                )))
                        ));
                        assert_eq!(
                            std::fs::read(&original).unwrap(),
                            b"foreign replacement stays"
                        );
                        check_checkpoint_item(&held, kind);
                    }
                    _ => unreachable!(),
                }
                if refusal != 0 {
                    assert!(std::fs::symlink_metadata(path.join(name)).is_err());
                }
            }
        }
    }

    #[test]
    fn actual_cross_volume_retained_hold_restores_exact_source_and_keeps_copy_for_all_kinds() {
        use crate::{
            InterruptedMoveSource, MoveSourceRestoreOutcome, restore_interrupted_move_source,
            validate_interrupted_move_source,
        };
        for kind in [FileKind::Regular, FileKind::Symlink, FileKind::Directory] {
            let Some(fixture) = Fixture::new().map(Fixture::raw_parent) else {
                println!("actual cross-volume source restore unavailable on this filesystem setup");
                return;
            };
            assert_ne!(
                fixture.source.identity().device,
                fixture.target.identity().device
            );
            let name = OsStr::from_bytes(b"restore-%\x80");
            checkpoint_item(&fixture, kind, name);
            let original = fixture.from.join(name);
            let expected = fixture.leaf(name).identity;
            let cancel = Cancellation::default();
            let binding = RefCell::new(None);
            let delete_started = std::cell::Cell::new(false);
            let checkpoint = |phase| {
                match phase {
                    MoveCheckpoint::RetirementBound {
                        path,
                        identity,
                        original_parent,
                        hold_parent,
                    } => {
                        assert_eq!(identity, expected);
                        binding.replace(Some(InterruptedMoveSource {
                            original: original.clone(),
                            original_parent,
                            hold: path,
                            hold_parent,
                            identity,
                        }));
                    }
                    MoveCheckpoint::SourceDeleteStarted => delete_started.set(true),
                    _ => {}
                }
                Ok(())
            };
            let interrupted = std::cell::Cell::new(false);
            let progress = |phase| {
                if phase == CopyProgress::Retiring && !interrupted.replace(true) {
                    assert!(std::fs::symlink_metadata(&original).is_err());
                    std::fs::write(&original, b"protected original-name occupant").unwrap();
                    cancel.cancel();
                }
            };
            let receipt = checkpointed_receipt_observed(
                &fixture,
                kind,
                name,
                &fixture.target,
                &fixture.to,
                &MoveHooks {
                    cancel: &cancel,
                    progress: &progress,
                    checkpoint: &checkpoint,
                },
            )
            .unwrap();
            assert!(interrupted.get());
            assert!(
                !delete_started.get(),
                "cancelled source retirement must remain before the deletion marker"
            );
            let plan = binding.into_inner().unwrap();
            assert!(
                matches!(receipt.outcome,MoveAcrossOutcome::CopiedSourceRetained {source:MoveSourceLocation::Retirement(ref path),..} if path==&plan.hold)
            );
            check_checkpoint_item(&plan.hold, kind);
            check_checkpoint_item(&fixture.to.join(name), kind);
            let copied = identity(&stat(&fixture.target, name).unwrap());
            assert_eq!(
                validate_interrupted_move_source(&plan).unwrap_err().kind(),
                io::ErrorKind::AlreadyExists
            );
            assert_eq!(
                std::fs::read(&original).unwrap(),
                b"protected original-name occupant"
            );
            std::fs::rename(&original, fixture.from.join("preserved-occupant")).unwrap();
            validate_interrupted_move_source(&plan).unwrap();
            assert!(matches!(
                restore_interrupted_move_source(&plan).unwrap(),
                MoveSourceRestoreOutcome::Restored
            ));
            check_checkpoint_item(&original, kind);
            check_checkpoint_item(&fixture.to.join(name), kind);
            assert_eq!(identity(&stat(&fixture.target, name).unwrap()), copied);
            assert_eq!(
                std::fs::read(fixture.from.join("preserved-occupant")).unwrap(),
                b"protected original-name occupant"
            );
            let wrapper = std::fs::symlink_metadata(plan.hold.parent().unwrap()).unwrap();
            assert_eq!(
                FileIdentity {
                    device: wrapper.dev(),
                    inode: wrapper.ino()
                },
                plan.hold_parent
            );
            assert!(std::fs::symlink_metadata(&plan.hold).is_err());
            println!(
                "actual retained source restore kind={kind:?} source_device={} copy_device={} target copy unchanged",
                fixture.source.identity().device,
                fixture.target.identity().device
            );
        }
    }
    #[test]
    fn legacy_sticky_move_requires_a_confined_output_tree_and_live_parent_policy() {
        for variant in 0..4 {
            let Some(fixture) = Fixture::new() else {
                return;
            };
            std::fs::set_permissions(&fixture.to, std::fs::Permissions::from_mode(0o1777)).unwrap();
            let root = fixture.from.join("folder");
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("file"), b"preserved source bytes").unwrap();
            std::fs::set_permissions(
                &root,
                std::fs::Permissions::from_mode(if variant == 1 { 0o777 } else { 0o755 }),
            )
            .unwrap();
            std::fs::set_permissions(
                root.join("file"),
                std::fs::Permissions::from_mode(if variant == 0 { 0o666 } else { 0o644 }),
            )
            .unwrap();
            symlink(OsStr::from_bytes(b"../missing-\x80"), root.join("link")).unwrap();
            let source = FolderMoveSource {
                parent: &fixture.source,
                displayed_parent: &fixture.from,
                name: OsStr::new("folder"),
                identity: DirectoryHandle::open_without_symlinks(&root)
                    .unwrap()
                    .identity(),
            };
            let deleting = std::cell::Cell::new(false);
            let receipt = move_folder_across_mounts_no_replace_checkpointed_with_receipt(
                source,
                &fixture.target,
                &fixture.to,
                &Cancellation::default(),
                &|_| {},
                &|event| {
                    if matches!(event, MoveCheckpoint::SourceDeleteStarted) {
                        deleting.set(true);
                        if variant == 2 {
                            std::fs::set_permissions(
                                &fixture.to,
                                std::fs::Permissions::from_mode(0o777),
                            )
                            .unwrap();
                        }
                    }
                    Ok(())
                },
            )
            .unwrap();
            if variant < 3 {
                assert!(matches!(
                    receipt.outcome,
                    MoveAcrossOutcome::CopiedSourceRetained { .. }
                ));
                assert_eq!(receipt.identity, None);
                assert_eq!(
                    std::fs::read(root.join("file")).unwrap(),
                    b"preserved source bytes"
                );
                assert_eq!(deleting.get(), variant == 2);
            } else {
                assert!(matches!(
                    receipt.outcome,
                    MoveAcrossOutcome::Moved | MoveAcrossOutcome::MovedWithStaging { .. }
                ));
                assert!(!root.exists());
            }
            assert_eq!(
                std::fs::read(fixture.to.join("folder/file")).unwrap(),
                b"preserved source bytes"
            );
            assert_eq!(
                std::fs::read_link(fixture.to.join("folder/link"))
                    .unwrap()
                    .as_os_str(),
                OsStr::from_bytes(b"../missing-\x80")
            );
        }
    }
}
