//! Cross-volume folder movement with resumable copy and a separate retirement gate.
use super::tree_retirement::{TreeRetirementContext, capture, execute_retirement};
use super::*;
use crate::tree_copy_stage::{
    DestinationProtection, check_destination_protection, confined_output,
};
use crate::{
    TreeCopyCallbacks, TreeCopyPublication, TreeCopyStageCheckpoint,
    continue_tree_copy_publication, copy_tree_resumable, resume_tree_copy,
    tree_copy_resume_manifest::{
        observe_member, relocated_source_manifest, source_manifest, staged_prefix,
    },
};

pub type FolderMoveHold<'a> = RegularMoveHold<'a>;

#[derive(Clone, Copy, Debug)]
pub enum FolderMoveResume<'a> {
    Retiring {
        stage: &'a TreeCopyStageCheckpoint,
        source: NamespaceObservation,
        hold: FolderMoveHold<'a>,
        retirement: &'a TreeRetirementJournal,
    },
    Held {
        stage: &'a TreeCopyStageCheckpoint,
        source: NamespaceObservation,
        hold: FolderMoveHold<'a>,
    },
    Staging {
        stage: &'a TreeCopyStageCheckpoint,
        source: NamespaceObservation,
    },
    Publishing {
        stage: &'a TreeCopyStageCheckpoint,
        source: NamespaceObservation,
    },
    DestinationSynced {
        stage: &'a TreeCopyStageCheckpoint,
        source: NamespaceObservation,
    },
}
impl FolderMoveResume<'_> {
    fn evidence(&self) -> (&TreeCopyStageCheckpoint, NamespaceObservation) {
        match self {
            Self::Staging { stage, source }
            | Self::Publishing { stage, source }
            | Self::DestinationSynced { stage, source }
            | Self::Retiring { stage, source, .. }
            | Self::Held { stage, source, .. } => (*stage, *source),
        }
    }
}
pub fn move_folder_across_mounts_resumable_with_receipt(
    source: FolderMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
    checkpoint: &dyn Fn(MoveCheckpoint) -> io::Result<()>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    if source.identity.device != source.parent.identity().device
        || !regular_resumable::distinct_mounts(source.parent, destination)
    {
        return move_folder_across_mounts_no_replace_checkpointed_with_receipt(
            source,
            destination,
            displayed_destination,
            cancel,
            progress,
            checkpoint,
        );
    }
    execute(
        source,
        destination,
        displayed_destination,
        None,
        &MoveHooks {
            cancel,
            progress,
            checkpoint,
        },
    )
}
pub fn resume_cross_mount_folder_move_with_receipt(
    source: FolderMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    phase: FolderMoveResume<'_>,
    cancel: &Cancellation,
    progress: &dyn Fn(CopyProgress),
    checkpoint: &dyn Fn(MoveCheckpoint) -> io::Result<()>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    execute(
        source,
        destination,
        displayed_destination,
        Some(phase),
        &MoveHooks {
            cancel,
            progress,
            checkpoint,
        },
    )
}
struct Transfer<'a> {
    source: FolderMoveSource<'a>,
    destination: &'a DirectoryHandle,
    displayed_destination: &'a Path,
    strict: bool,
}
impl Transfer<'_> {
    fn routes(&self) -> io::Result<()> {
        regular_resumable::verify_route(
            self.source.parent,
            self.source.displayed_parent,
            self.strict,
        )?;
        // Destination entry protection is checked by staging and retirement.
        // The source keeps the ordinary move guard; here the destination must
        // remain the exact opened route, including on a trusted sticky parent.
        regular_resumable::verify_route(self.destination, self.displayed_destination, true)
    }
    fn retirement_routes(&self) -> io::Result<DestinationProtection> {
        self.routes()?;
        check_destination_protection(self.destination)
    }
    fn source(&self) -> io::Result<NamespaceObservation> {
        self.routes()?;
        let observed =
            NamespaceObservation::from_stat(&stat(self.source.parent, self.source.name)?)
                .ok_or_else(|| io::Error::other("folder source unavailable"))?;
        if observed.metadata.file != self.source.identity
            || FileType::from_raw_mode(observed.mode) != FileType::Directory
        {
            return Err(io::Error::other("folder source changed"));
        }
        Ok(observed)
    }
    fn retained(&self, reason: io::Error) -> MoveAcrossReceipt {
        MoveAcrossReceipt {
            identity: None,
            outcome: MoveAcrossOutcome::CopiedSourceRetained {
                source: MoveSourceLocation::Original(
                    self.source.displayed_parent.join(self.source.name),
                ),
                reason,
                destination_staging_remains: None,
            },
        }
    }
}
fn execute(
    source: FolderMoveSource<'_>,
    destination: &DirectoryHandle,
    displayed_destination: &Path,
    phase: Option<FolderMoveResume<'_>>,
    hooks: &MoveHooks<'_>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    if !crate::mkdir::single_name(source.name) {
        return Err(MoveAcrossError::TreeCopy(TreeCopyError::InvalidName));
    }
    let transfer = Transfer {
        source,
        destination,
        displayed_destination,
        strict: phase.is_some(),
    };
    cancelled(hooks.cancel).map_err(MoveAcrossError::Checkpoint)?;
    match phase {
        Some(FolderMoveResume::Held {
            stage,
            source,
            hold,
        }) => {
            return continue_held(transfer, source, stage, hold, hooks);
        }
        Some(FolderMoveResume::Retiring {
            stage,
            source,
            hold,
            retirement,
        }) => {
            return continue_partial_retirement(transfer, source, stage, hold, retirement, hooks);
        }
        _ => {}
    }
    let witness = transfer.source().map_err(MoveAcrossError::Checkpoint)?;
    if phase.is_some_and(|phase| phase.evidence().1 != witness) {
        return Err(MoveAcrossError::TreeCopy(TreeCopyError::SourceChanged));
    }
    let root = transfer.source.displayed_parent.join(transfer.source.name);
    let plan = plan_tree_copy(&root, witness.metadata.file, hooks.cancel)
        .map_err(MoveAcrossError::Plan)?;
    let stage = RefCell::new(phase.map(|phase| phase.evidence().0.clone()));
    let acknowledged = Cell::new(false);
    if !matches!(phase, Some(FolderMoveResume::DestinationSynced { .. })) {
        let callbacks = TreeCopyCallbacks {
            progress: hooks.progress,
            checkpoint: &|next| {
                transfer.routes()?;
                if transfer.source()? != witness {
                    return Err(io::Error::other("folder source changed during staging"));
                }
                (hooks.checkpoint)(MoveCheckpoint::TreeStaging {
                    source: witness,
                    stage: Box::new(next.clone()),
                })?;
                *stage.borrow_mut() = Some(next.clone());
                Ok(())
            },
            before_publish: &|identity| {
                transfer.routes()?;
                if transfer.source()? != witness {
                    return Err(io::Error::other("folder source changed before publication"));
                }
                (hooks.checkpoint)(MoveCheckpoint::PublicationCandidate {
                    name: transfer.source.name.to_owned(),
                    identity,
                })
            },
            after_sync: Some(&|identity| {
                transfer.routes()?;
                (hooks.checkpoint)(MoveCheckpoint::TreeDestinationSynced {
                    name: transfer.source.name.to_owned(),
                    identity,
                })?;
                acknowledged.set(true);
                Ok(())
            }),
        };
        let copied = match phase {
            None => copy_tree_resumable(
                &plan,
                destination,
                displayed_destination,
                transfer.source.name,
                hooks.cancel,
                callbacks,
            ),
            Some(FolderMoveResume::Staging { stage, .. }) => resume_tree_copy(
                &plan,
                destination,
                displayed_destination,
                transfer.source.name,
                stage,
                hooks.cancel,
                callbacks,
            ),
            Some(FolderMoveResume::Publishing { stage, .. }) => continue_tree_copy_publication(
                &plan,
                destination,
                displayed_destination,
                transfer.source.name,
                stage,
                hooks.cancel,
                callbacks,
            ),
            Some(
                FolderMoveResume::DestinationSynced { .. }
                | FolderMoveResume::Held { .. }
                | FolderMoveResume::Retiring { .. },
            ) => {
                unreachable!()
            }
        };
        let copied = copied.map_err(MoveAcrossError::TreeCopy)?;
        match copied.publication {
            TreeCopyPublication::Synced if acknowledged.get() => {}
            TreeCopyPublication::Synced => {
                return Ok(transfer.retained(io::Error::other(
                    "folder destination receipt was not acknowledged",
                )));
            }
            TreeCopyPublication::PublishedUnconfirmed(error)
            | TreeCopyPublication::PublicationUnconfirmed(error) => {
                return Ok(transfer.retained(error));
            }
        }
    }
    let stage = stage.into_inner().ok_or_else(|| {
        MoveAcrossError::Checkpoint(io::Error::other("folder staging evidence missing"))
    })?;
    if stage.completed != stage.entries
        || stage.candidate.is_some()
        || stage.member_regular.is_some()
        || stage.source_parent != transfer.source.parent.identity()
    {
        return Err(MoveAcrossError::Checkpoint(io::Error::other(
            "folder copy is not complete",
        )));
    }
    retire(transfer, &plan, witness, &stage, hooks)
}
struct DestinationProof {
    root: NamespaceObservation,
    plan: TreeCopyPlan,
    members: Vec<NamespaceObservation>,
    confined: bool,
}
fn observe_target(
    transfer: &Transfer<'_>,
    source: &TreeCopyPlan,
    stage: &TreeCopyStageCheckpoint,
    cancel: &Cancellation,
) -> io::Result<DestinationProof> {
    transfer.retirement_routes()?;
    let path = transfer.displayed_destination.join(transfer.source.name);
    let target = DirectoryHandle::open_without_symlinks(&path)?;
    if target.identity() != stage.tree_identity {
        return Err(io::Error::other("copied folder root changed"));
    }
    if staged_prefix(
        source,
        &target,
        stage.completed as usize,
        stage.hard_links,
        cancel,
    )? != stage.prefix_digest
    {
        return Err(io::Error::other("copied folder prefix changed"));
    }
    let plan = plan_tree_copy(&path, target.identity(), cancel)
        .map_err(|error| io::Error::other(format!("{error:?}")))?;
    let origin = DirectoryHandle::open_without_symlinks(&source.root)?;
    let mut members = Vec::with_capacity(plan.entries.len());
    for entry in &plan.entries {
        let observed = observe_member(&target, &entry.relative)?;
        if entry.kind == FileKind::Directory {
            let original = observe_member(&origin, &entry.relative)?;
            if observed.mode & 0o7777 != original.mode & 0o777
                || observed.metadata.mtime_seconds != original.metadata.mtime_seconds
                || observed.metadata.mtime_nanos != original.metadata.mtime_nanos
            {
                return Err(io::Error::other("copied folder directory metadata changed"));
            }
        }
        members.push(observed);
    }
    let root = NamespaceObservation::from_stat(&fs::fstat(&target.fd)?)
        .ok_or_else(|| io::Error::other("copied folder root unavailable"))?;
    let original = NamespaceObservation::from_stat(&fs::fstat(&origin.fd)?)
        .ok_or_else(|| io::Error::other("source root unavailable"))?;
    if root.mode & 0o7777 != original.mode & 0o777
        || root.metadata.mtime_seconds != original.metadata.mtime_seconds
        || root.metadata.mtime_nanos != original.metadata.mtime_nanos
    {
        return Err(io::Error::other("copied folder root metadata changed"));
    }
    let confined = confined_output(root, members.iter().copied());
    transfer
        .retirement_routes()?
        .require_confined_tree(confined)?;
    Ok(DestinationProof {
        root,
        plan,
        members,
        confined,
    })
}
fn target_current(
    transfer: &Transfer<'_>,
    proof: &DestinationProof,
    cancel: &Cancellation,
) -> io::Result<()> {
    transfer
        .retirement_routes()?
        .require_confined_tree(proof.confined)?;
    let path = transfer.displayed_destination.join(transfer.source.name);
    let root = DirectoryHandle::open_without_symlinks(&path)?;
    if NamespaceObservation::from_stat(&fs::fstat(&root.fd)?) != Some(proof.root) {
        return Err(io::Error::other(
            "destination root changed during retirement",
        ));
    }
    let plan = plan_tree_copy(&path, root.identity(), cancel)
        .map_err(|error| io::Error::other(format!("{error:?}")))?;
    if plan.entries != proof.plan.entries {
        return Err(io::Error::other(
            "destination membership changed during retirement",
        ));
    }
    for (entry, expected) in plan.entries.iter().zip(&proof.members) {
        if observe_member(&root, &entry.relative)? != *expected {
            return Err(io::Error::other(
                "destination member changed during retirement",
            ));
        }
    }
    transfer
        .retirement_routes()?
        .require_confined_tree(proof.confined)
}
fn original_detached(transfer: &Transfer<'_>) -> io::Result<()> {
    match fs::statat(
        &transfer.source.parent.fd,
        transfer.source.name,
        AtFlags::SYMLINK_NOFOLLOW,
    ) {
        Err(rustix::io::Errno::NOENT) => Ok(()),
        Ok(metadata) if identity(&metadata) == transfer.source.identity => {
            Err(io::Error::other("original still names the held source"))
        }
        Ok(_) => Ok(()),
        Err(error) => Err(error.into()),
    }
}
fn pin_folder(
    parent: &DirectoryHandle,
    name: &OsStr,
    expected: FileIdentity,
) -> io::Result<rustix::fd::OwnedFd> {
    let pin = fs::openat2(
        &parent.fd,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
    )?;
    if identity(&fs::fstat(&pin)?) != expected {
        return Err(io::Error::other("folder identity changed"));
    }
    Ok(pin)
}

fn open_bound_hold<'a>(
    transfer: &Transfer<'a>,
    witness: NamespaceObservation,
    stage: &TreeCopyStageCheckpoint,
    hold: FolderMoveHold<'_>,
) -> io::Result<Retirement<'a>> {
    use std::os::unix::ffi::OsStrExt;
    transfer.routes()?;
    if stage.completed != stage.entries
        || stage.candidate.is_some()
        || stage.member_regular.is_some()
        || stage.source_parent != hold.original_parent
        || hold.original_parent != transfer.source.parent.identity()
        || witness.metadata.file != transfer.source.identity
        || FileType::from_raw_mode(witness.mode) != FileType::Directory
        || !hold.path.is_absolute()
        || hold
            .path
            .components()
            .any(|part| part == std::path::Component::ParentDir)
        || hold.path.file_name() != Some(OsStr::new("item"))
    {
        return Err(io::Error::other("held folder evidence changed"));
    }
    let wrapper_path = hold.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    if wrapper_path.parent() != Some(transfer.source.displayed_parent) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let name = wrapper_path
        .file_name()
        .filter(|name| {
            crate::mkdir::single_name(name)
                && name.as_bytes().starts_with(b".jwm-files-move-")
                && name.as_bytes().len() > b".jwm-files-move-".len()
        })
        .ok_or(io::ErrorKind::InvalidInput)?;
    let wrapper = DirectoryHandle::from_directory_fd(fs::openat2(
        &transfer.source.parent.fd,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
    )?)?;
    if wrapper.identity() != hold.hold_parent
        || !regular_resumable::private_hold(&fs::fstat(&wrapper.fd)?)
    {
        return Err(io::Error::other("bound folder wrapper changed"));
    }
    Ok(Retirement {
        parent: transfer.source.parent,
        wrapper,
        name: name.to_owned(),
        original: transfer.source.name,
        expected: witness.metadata.file,
        taken: None,
        contains_item: false,
        preserve_adopted: true,
        _adopted_pin: None,
        modified: false,
        path: hold.path.to_owned(),
    })
}
fn continue_held(
    transfer: Transfer<'_>,
    witness: NamespaceObservation,
    stage: &TreeCopyStageCheckpoint,
    hold: FolderMoveHold<'_>,
    hooks: &MoveHooks<'_>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    let work = || -> io::Result<(Retirement<'_>, TreeCopyPlan, DestinationProof)> {
        let mut retired = open_bound_hold(&transfer, witness, stage, hold)?;
        let entries = regular_resumable::hold_entries(&retired.wrapper)?;
        let original_root = transfer.source.displayed_parent.join(transfer.source.name);
        if entries.is_empty() {
            if hold.deletion_started || transfer.source()? != witness {
                return Err(io::Error::other(
                    "empty wrapper is not an untaken original source",
                ));
            }
            let original_pin = pin_folder(
                transfer.source.parent,
                transfer.source.name,
                witness.metadata.file,
            )?;
            if NamespaceObservation::from_stat(&fs::fstat(&original_pin)?) != Some(witness) {
                return Err(io::Error::other("untaken original pin changed"));
            }
            let original = plan_tree_copy(&original_root, witness.metadata.file, hooks.cancel)
                .map_err(|error| io::Error::other(format!("{error:?}")))?;
            if source_manifest(&original, hooks.cancel)? != stage.manifest {
                return Err(io::Error::other("untaken original manifest changed"));
            }
            let target = observe_target(&transfer, &original, stage, hooks.cancel)?;
            retired.sync_namespace(SourceSyncPhase::Held)?;
            (hooks.checkpoint)(MoveCheckpoint::RetirementBound {
                path: hold.path.to_owned(),
                identity: witness.metadata.file,
                original_parent: hold.original_parent,
                hold_parent: hold.hold_parent,
            })?;
            transfer.routes()?;
            if transfer.source()? != witness
                || source_manifest(&original, hooks.cancel)? != stage.manifest
                || !regular_resumable::hold_entries(&retired.wrapper)?.is_empty()
                || identity(&stat(transfer.source.parent, &retired.name)?) != hold.hold_parent
                || !regular_resumable::private_hold(&fs::fstat(&retired.wrapper.fd)?)
            {
                return Err(io::Error::other("bound folder take endpoints changed"));
            }
            target_current(&transfer, &target, hooks.cancel)?;
            cancelled(hooks.cancel)?;
            transfer.routes()?;
            if transfer.source()? != witness
                || NamespaceObservation::from_stat(&fs::fstat(&original_pin)?) != Some(witness)
                || identity(&stat(transfer.source.parent, &retired.name)?) != hold.hold_parent
                || !regular_resumable::private_hold(&fs::fstat(&retired.wrapper.fd)?)
                || !regular_resumable::hold_entries(&retired.wrapper)?.is_empty()
            {
                return Err(io::Error::other(
                    "bound take changed after target verification",
                ));
            }
            fs::renameat_with(
                &transfer.source.parent.fd,
                transfer.source.name,
                &retired.wrapper.fd,
                "item",
                RenameFlags::NOREPLACE,
            )?;
            retired._adopted_pin = Some(original_pin);
        } else if entries != [OsString::from("item")] {
            return Err(io::Error::other("unexpected held wrapper contents"));
        }
        retired.contains_item = true;
        let pin = pin_folder(&retired.wrapper, OsStr::new("item"), witness.metadata.file)?;
        retired._adopted_pin = Some(pin);
        retired.taken = Some(witness.metadata.file);
        original_detached(&transfer)?;
        let held = plan_tree_copy(hold.path, witness.metadata.file, hooks.cancel)
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
        if relocated_source_manifest(
            &held,
            &original_root,
            hold.original_parent,
            witness,
            hooks.cancel,
        )? != stage.manifest
        {
            return Err(io::Error::other("held tree is incomplete or changed"));
        }
        let target = observe_target(&transfer, &held, stage, hooks.cancel)?;
        let original = TreeCopyPlan {
            root: original_root,
            identity: witness.metadata.file,
            entries: held.entries,
        };
        Ok((retired, original, target))
    };
    let (mut retired, plan, proof) = work().map_err(MoveAcrossError::Checkpoint)?;
    finish_retirement(
        &transfer,
        &plan,
        witness,
        stage,
        &proof,
        &mut retired,
        hooks,
    )
}

fn retire(
    transfer: Transfer<'_>,
    plan: &TreeCopyPlan,
    witness: NamespaceObservation,
    stage: &TreeCopyStageCheckpoint,
    hooks: &MoveHooks<'_>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    let preflight = (|| -> io::Result<_> {
        let pin = pin_folder(
            transfer.source.parent,
            transfer.source.name,
            witness.metadata.file,
        )?;
        if transfer.source()? != witness || source_manifest(plan, hooks.cancel)? != stage.manifest {
            return Err(io::Error::other("original tree manifest changed"));
        }
        let proof = observe_target(&transfer, plan, stage, hooks.cancel)?;
        if NamespaceObservation::from_stat(&fs::fstat(&pin)?) != Some(witness) {
            return Err(io::Error::other("original folder pin changed"));
        }
        Ok((proof, pin))
    })();
    let (proof, pin) = match preflight {
        Ok(proof) => proof,
        Err(error) => return Ok(transfer.retained(error)),
    };
    let leaf = RegularMoveSource {
        parent: transfer.source.parent,
        displayed_parent: transfer.source.displayed_parent,
        name: transfer.source.name,
        identity: transfer.source.identity,
    };
    let bind = |event| {
        transfer
            .retirement_routes()?
            .require_confined_tree(proof.confined)?;
        (hooks.checkpoint)(event)?;
        transfer
            .retirement_routes()?
            .require_confined_tree(proof.confined)
    };
    let mut retired =
        match Retirement::take_with_route_policy(&leaf, hooks.cancel, &bind, transfer.strict) {
            Ok(retired) => retired,
            Err(error) => return Ok(transfer.retained(error)),
        };
    retired._adopted_pin = Some(pin);
    finish_retirement(&transfer, plan, witness, stage, &proof, &mut retired, hooks)
}
fn continue_partial_retirement(
    transfer: Transfer<'_>,
    witness: NamespaceObservation,
    stage: &TreeCopyStageCheckpoint,
    hold: FolderMoveHold<'_>,
    retirement: &TreeRetirementJournal,
    hooks: &MoveHooks<'_>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    let manifest = &retirement.manifest;
    let mut observed_root = manifest.source_root;
    // Taking the held root changes ctime even when all of its original children match.
    observed_root.metadata.ctime_seconds = witness.metadata.ctime_seconds;
    observed_root.metadata.ctime_nanos = witness.metadata.ctime_nanos;
    if manifest.original != transfer.source.displayed_parent.join(transfer.source.name)
        || manifest.original_parent != transfer.source.parent.identity()
        || manifest.hold != hold.path
        || manifest.hold_parent != hold.hold_parent
        || manifest.destination != transfer.displayed_destination.join(transfer.source.name)
        || manifest.destination_parent != transfer.destination.identity()
        || observed_root != witness
        || manifest.target_root.metadata.file != stage.tree_identity
        || manifest.source_manifest != stage.manifest
        || manifest.target_prefix != stage.prefix_digest
        || manifest.hard_links != stage.hard_links
        || manifest.members.len() != stage.entries as usize
        || (!hold.deletion_started
            && (retirement.cursor.completed != 0 || retirement.cursor.pending.is_some()))
    {
        return Err(MoveAcrossError::Checkpoint(io::Error::other(
            "folder retirement evidence belongs to a different transfer",
        )));
    }
    let mut retired =
        open_bound_hold(&transfer, witness, stage, hold).map_err(MoveAcrossError::Checkpoint)?;
    match pin_folder(&retired.wrapper, OsStr::new("item"), witness.metadata.file) {
        Ok(pin) => {
            retired._adopted_pin = Some(pin);
            retired.contains_item = true;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(MoveAcrossError::Checkpoint(error)),
    }
    retired.taken = Some(witness.metadata.file);
    retire_bound(
        &transfer,
        stage,
        &mut retired,
        RetirementProof::Existing(retirement),
        hooks,
    )
}

fn finish_retirement(
    transfer: &Transfer<'_>,
    plan: &TreeCopyPlan,
    witness: NamespaceObservation,
    stage: &TreeCopyStageCheckpoint,
    proof: &DestinationProof,
    retired: &mut Retirement<'_>,
    hooks: &MoveHooks<'_>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    retire_bound(
        transfer,
        stage,
        retired,
        RetirementProof::Fresh {
            original: plan,
            witness,
            target: proof,
        },
        hooks,
    )
}

enum RetirementProof<'a> {
    Fresh {
        original: &'a TreeCopyPlan,
        witness: NamespaceObservation,
        target: &'a DestinationProof,
    },
    Existing(&'a TreeRetirementJournal),
}

fn retire_bound(
    transfer: &Transfer<'_>,
    stage: &TreeCopyStageCheckpoint,
    retired: &mut Retirement<'_>,
    proof: RetirementProof<'_>,
    hooks: &MoveHooks<'_>,
) -> Result<MoveAcrossReceipt, MoveAcrossError> {
    let confined = match &proof {
        RetirementProof::Fresh { target, .. } => target.confined,
        RetirementProof::Existing(journal) => confined_output(
            journal.manifest.target_root,
            journal.manifest.members.iter().map(|member| member.target),
        ),
    };
    let hold_name = retired.name.clone();
    let hold_identity = retired.wrapper.identity();
    let wrapper =
        DirectoryHandle::open_without_symlinks(retired.path.parent().ok_or_else(|| {
            MoveAcrossError::Checkpoint(io::Error::other("hold wrapper unavailable"))
        })?)
        .map_err(MoveAcrossError::Checkpoint)?;
    let verify_routes = || -> io::Result<()> {
        transfer
            .retirement_routes()?
            .require_confined_tree(confined)?;
        original_detached(transfer)?;
        if wrapper.identity() != hold_identity
            || identity(&stat(transfer.source.parent, &hold_name)?) != hold_identity
            || !regular_resumable::private_hold(&fs::fstat(&wrapper.fd)?)
        {
            return Err(io::Error::other("bound folder hold route changed"));
        }
        Ok(())
    };

    let result = (|| -> io::Result<()> {
        let mut context = TreeRetirementContext {
            retired,
            destination: transfer.destination,
            displayed_destination: transfer.displayed_destination,
            name: transfer.source.name,
            cancel: hooks.cancel,
            verify_routes: &verify_routes,
            checkpoint: hooks.checkpoint,
        };
        let new_journal;
        let journal = match proof {
            RetirementProof::Existing(journal) => journal,
            RetirementProof::Fresh {
                original,
                witness,
                target,
            } => {
                context.retired.sync_namespace(SourceSyncPhase::Held)?;
                target_current(transfer, target, hooks.cancel)?;
                let manifest = capture(&context, original, witness, stage)?;
                if manifest.target_root != target.root {
                    return Err(io::Error::other("destination changed before retirement"));
                }
                let cursor = TreeRetirementCursor::initial(&manifest)?;
                // Publication may succeed even if the journal callback reports an error.
                // Preserve the bound wrapper through the final receipt.
                context.retired.preserve_adopted = true;
                (hooks.checkpoint)(MoveCheckpoint::TreeRetirementPrepared(Box::new(
                    manifest.clone(),
                )))?;
                new_journal = TreeRetirementJournal { manifest, cursor };
                &new_journal
            }
        };
        (hooks.progress)(CopyProgress::Retiring);
        cancelled(hooks.cancel)?;
        verify_routes()?;
        (hooks.checkpoint)(MoveCheckpoint::SourceDeleteStarted)?;
        execute_retirement(&mut context, journal)?;
        verify_routes()?;
        (hooks.checkpoint)(MoveCheckpoint::TreeSourceRetired)
    })();
    let residue = stat(transfer.destination, &stage.wrapper_name)
        .ok()
        .filter(|observed| {
            identity(observed) == stage.wrapper_identity
                && FileType::from_raw_mode(observed.st_mode) == FileType::Directory
        })
        .map(|_| transfer.displayed_destination.join(&stage.wrapper_name));
    if let Err(reason) = result {
        let outcome = if !retired.contains_item && retired.preserve_adopted {
            MoveAcrossOutcome::SourceSyncUnconfirmed {
                reason,
                destination_staging_remains: residue,
            }
        } else {
            retired.retained(reason, residue)
        };
        return Ok(MoveAcrossReceipt {
            identity: None,
            outcome,
        });
    }
    retired.preserve_adopted = false;
    Ok(MoveAcrossReceipt {
        identity: Some(stage.tree_identity),
        outcome: residue.map_or(MoveAcrossOutcome::Moved, |staging_remains| {
            MoveAcrossOutcome::MovedWithStaging { staging_remains }
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs as files,
        os::unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, symlink},
        },
        sync::atomic::{AtomicU64, Ordering},
    };
    struct Fixture {
        source_parent: PathBuf,
        target_path: PathBuf,
        source: DirectoryHandle,
        target: DirectoryHandle,
        identity: FileIdentity,
    }
    impl Fixture {
        fn new() -> Option<Self> {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let name = format!(
                "jwm-tree-move-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let source_parent = std::env::temp_dir().join(&name);
            let target_path = Path::new("/dev/shm").join(&name);
            files::DirBuilder::new()
                .mode(0o700)
                .create(&source_parent)
                .unwrap();
            if files::DirBuilder::new()
                .mode(0o700)
                .create(&target_path)
                .is_err()
            {
                files::remove_dir_all(source_parent).unwrap();
                return None;
            }
            let source = DirectoryHandle::open_without_symlinks(&source_parent).unwrap();
            let target = DirectoryHandle::open_without_symlinks(&target_path).unwrap();
            if !regular_resumable::distinct_mounts(&source, &target) {
                let _ = files::remove_dir_all(&source_parent);
                let _ = files::remove_dir_all(&target_path);
                return None;
            }
            let root = source_parent.join("folder");
            files::create_dir(&root).unwrap();
            files::create_dir(root.join("a-dir")).unwrap();
            files::write(root.join("a-dir/file"), b"verified folder move bytes").unwrap();
            files::create_dir(root.join("b-empty")).unwrap();
            symlink(OsStr::from_bytes(b"../missing-\x80"), root.join("c-link")).unwrap();
            let identity = DirectoryHandle::open_without_symlinks(&root)
                .unwrap()
                .identity();
            Some(Self {
                source_parent,
                target_path,
                source,
                target,
                identity,
            })
        }
        fn selection(&self) -> FolderMoveSource<'_> {
            FolderMoveSource {
                parent: &self.source,
                displayed_parent: &self.source_parent,
                name: OsStr::new("folder"),
                identity: self.identity,
            }
        }
        fn payload(&self) {
            assert_eq!(
                files::read(self.target_path.join("folder/a-dir/file")).unwrap(),
                b"verified folder move bytes"
            );
            assert!(self.target_path.join("folder/b-empty").is_dir());
            assert_eq!(
                files::read_link(self.target_path.join("folder/c-link"))
                    .unwrap()
                    .as_os_str(),
                OsStr::from_bytes(b"../missing-\x80")
            );
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = files::remove_dir_all(&self.source_parent);
            let _ = files::remove_dir_all(&self.target_path);
        }
    }
    #[test]
    fn true_cross_mount_tree_move_resumes_staging_publication_and_destination_receipt_before_retirement()
     {
        for cut in 0..3 {
            let Some(fixture) = Fixture::new() else {
                eprintln!("distinct mount fixture unavailable");
                return;
            };
            let saved = RefCell::new(None);
            let source = Cell::new(None);
            let stopped = Cell::new(false);
            let first = move_folder_across_mounts_resumable_with_receipt(
                fixture.selection(),
                &fixture.target,
                &fixture.target_path,
                &Cancellation::default(),
                &|_| {},
                &|event| {
                    match event {
                        MoveCheckpoint::TreeStaging {
                            source: witness,
                            stage,
                        } => {
                            source.set(Some(witness));
                            *saved.borrow_mut() = Some(*stage.clone());
                            if cut == 0 && stage.completed == 1 {
                                stopped.set(true);
                                return Err(io::Error::other("data checkpoint interruption"));
                            }
                        }
                        MoveCheckpoint::PublicationCandidate { .. } if cut == 1 => {
                            stopped.set(true);
                            return Err(io::Error::other("publication gate interruption"));
                        }
                        MoveCheckpoint::TreeDestinationSynced { .. } if cut == 2 => {
                            stopped.set(true);
                            return Err(io::Error::other("destination proof interruption"));
                        }
                        MoveCheckpoint::RetirementBound { .. } => {
                            panic!("interruption before source take")
                        }
                        _ => {}
                    }
                    Ok(())
                },
            );
            assert!(stopped.get());
            assert!(
                first.is_err()
                    || matches!(
                        first.unwrap().outcome,
                        MoveAcrossOutcome::CopiedSourceRetained { .. }
                    )
            );
            assert!(fixture.source_parent.join("folder/a-dir/file").exists());
            let saved = saved.into_inner().unwrap();
            let source = source.get().unwrap();
            let phase = match cut {
                0 => FolderMoveResume::Staging {
                    stage: &saved,
                    source,
                },
                1 => FolderMoveResume::Publishing {
                    stage: &saved,
                    source,
                },
                _ => FolderMoveResume::DestinationSynced {
                    stage: &saved,
                    source,
                },
            };
            let gate = Cell::new(false);
            let retired = Cell::new(false);
            let receipt = resume_cross_mount_folder_move_with_receipt(
                fixture.selection(),
                &fixture.target,
                &fixture.target_path,
                phase,
                &Cancellation::default(),
                &|_| {},
                &|event| {
                    match event {
                        MoveCheckpoint::SourceDeleteStarted => {
                            gate.set(true);
                            fixture.payload();
                        }
                        MoveCheckpoint::TreeSourceRetired => {
                            assert!(gate.get());
                            assert!(!fixture.source_parent.join("folder").exists());
                            retired.set(true);
                        }
                        _ => {}
                    }
                    Ok(())
                },
            )
            .unwrap();
            assert!(retired.get());
            assert!(matches!(
                receipt.outcome,
                MoveAcrossOutcome::Moved | MoveAcrossOutcome::MovedWithStaging { .. }
            ));
            assert_eq!(receipt.identity, Some(saved.tree_identity));
            fixture.payload();
        }
    }
    #[test]
    fn source_metadata_edit_at_delete_gate_never_authorizes_retirement() {
        use std::os::unix::fs::PermissionsExt;
        let Some(fixture) = Fixture::new() else {
            eprintln!("distinct mount fixture unavailable");
            return;
        };
        let hold = RefCell::new(None);
        let edited = Cell::new(false);
        let receipt = move_folder_across_mounts_resumable_with_receipt(
            fixture.selection(),
            &fixture.target,
            &fixture.target_path,
            &Cancellation::default(),
            &|_| {},
            &|event| {
                match event {
                    MoveCheckpoint::RetirementBound { path, .. } => {
                        *hold.borrow_mut() = Some(path);
                    }
                    MoveCheckpoint::SourceDeleteStarted => {
                        let path = hold.borrow().clone().unwrap().join("a-dir/file");
                        files::set_permissions(path, files::Permissions::from_mode(0o400)).unwrap();
                        edited.set(true);
                    }
                    MoveCheckpoint::TreeSourceRetired => {
                        panic!("changed held source must not be retired")
                    }
                    _ => {}
                }
                Ok(())
            },
        )
        .unwrap();
        assert!(edited.get());
        let hold = hold.into_inner().unwrap();
        assert!(matches!(receipt.outcome,
            MoveAcrossOutcome::CopiedSourceRetained {
                source: MoveSourceLocation::Retirement(ref path), ..
            } if path == &hold));
        assert_eq!(receipt.identity, None);
        assert_eq!(
            files::read(hold.join("a-dir/file")).unwrap(),
            b"verified folder move bytes"
        );
        fixture.payload();
    }

    #[test]
    fn member_delete_gate_rechecks_cancellation_source_leaf_and_live_target_root() {
        for change in 0..3 {
            let Some(fixture) = Fixture::new() else {
                eprintln!("distinct mount fixture unavailable");
                return;
            };
            let cancel = Cancellation::default();
            let held = RefCell::new(None::<PathBuf>);
            let gate = Cell::new(false);
            let receipt = move_folder_across_mounts_resumable_with_receipt(
                fixture.selection(),
                &fixture.target,
                &fixture.target_path,
                &cancel,
                &|_| {},
                &|event| {
                    match event {
                        MoveCheckpoint::RetirementBound { path, .. } => {
                            held.replace(Some(path));
                        }
                        MoveCheckpoint::TreeRetirementGate(pending) => {
                            assert_eq!(pending.ordinal, 0);
                            assert!(!gate.replace(true));
                            match change {
                                0 => cancel.cancel(),
                                1 => {
                                    let held = held.borrow();
                                    let path = held.as_ref().unwrap();
                                    files::rename(path.join("c-link"), path.join("outside-gate"))?;
                                    files::write(path.join("c-link"), b"unrelated replacement")?;
                                }
                                _ => {
                                    let target = fixture.target_path.join("folder");
                                    files::rename(&target, fixture.target_path.join("parked"))?;
                                    files::create_dir(&target)?;
                                    files::write(target.join("foreign"), b"unrelated folder")?;
                                }
                            }
                        }
                        MoveCheckpoint::TreeRetirementUnlinked(_)
                        | MoveCheckpoint::TreeRetirementAck(_)
                        | MoveCheckpoint::TreeSourceRetired => {
                            panic!("no source member may be removed through the changed gate");
                        }
                        _ => {}
                    }
                    Ok(())
                },
            )
            .unwrap();
            assert!(gate.get());
            let held = held.into_inner().unwrap();
            assert!(matches!(receipt.outcome,
                MoveAcrossOutcome::CopiedSourceRetained {
                    source: MoveSourceLocation::Retirement(ref path), ..
                } if path == &held));
            if change == 1 {
                assert_eq!(
                    files::read(held.join("c-link")).unwrap(),
                    b"unrelated replacement"
                );
                assert_eq!(
                    files::read_link(held.join("outside-gate"))
                        .unwrap()
                        .as_os_str(),
                    OsStr::from_bytes(b"../missing-\x80")
                );
            } else {
                assert_eq!(
                    files::read_link(held.join("c-link")).unwrap().as_os_str(),
                    OsStr::from_bytes(b"../missing-\x80")
                );
            }
            assert!(held.join("a-dir/file").is_file());
            if change == 2 {
                assert_eq!(
                    files::read(fixture.target_path.join("folder/foreign")).unwrap(),
                    b"unrelated folder"
                );
                assert_eq!(
                    files::read(fixture.target_path.join("parked/a-dir/file")).unwrap(),
                    b"verified folder move bytes"
                );
            } else {
                fixture.payload();
            }
        }
    }

    #[test]
    fn moving_internal_hard_links_preserves_the_external_source_inode() {
        use std::os::unix::fs::MetadataExt;

        for journaled in [true, false] {
            let Some(fixture) = Fixture::new() else {
                eprintln!("distinct mount fixture unavailable");
                return;
            };
            let original = fixture.source_parent.join("folder");
            let file = original.join("a-dir/file");
            let alias = original.join("z-alias");
            let outside = fixture.source_parent.join("external-link");
            files::hard_link(&file, &alias).unwrap();
            files::hard_link(&file, &outside).unwrap();
            let original_inode = files::metadata(&file).unwrap().ino();

            let receipt = if journaled {
                move_folder_across_mounts_resumable_with_receipt(
                    fixture.selection(),
                    &fixture.target,
                    &fixture.target_path,
                    &Cancellation::default(),
                    &|_| {},
                    &|_| Ok(()),
                )
            } else {
                move_folder_across_mounts_no_replace_with_receipt(
                    fixture.selection(),
                    &fixture.target,
                    &fixture.target_path,
                    &Cancellation::default(),
                    &|_| {},
                )
            }
            .unwrap();
            assert!(
                matches!(
                    receipt.outcome,
                    MoveAcrossOutcome::Moved | MoveAcrossOutcome::MovedWithStaging { .. }
                ),
                "{:?}",
                receipt.outcome
            );
            assert!(!original.exists());
            let source_alias = files::metadata(outside).unwrap();
            assert_eq!(
                (source_alias.ino(), source_alias.nlink()),
                (original_inode, 1)
            );
            let out = fixture.target_path.join("folder");
            let first = files::metadata(out.join("a-dir/file")).unwrap();
            let second = files::metadata(out.join("z-alias")).unwrap();
            assert_eq!((first.ino(), first.nlink()), (second.ino(), 2));
            fixture.payload();
        }
    }

    fn held_fixture(
        fixture: &Fixture,
        empty: bool,
    ) -> (
        TreeCopyStageCheckpoint,
        NamespaceObservation,
        PathBuf,
        FileIdentity,
    ) {
        let saved = RefCell::new(None);
        let source = Cell::new(None);
        let receipt = move_folder_across_mounts_resumable_with_receipt(
            fixture.selection(),
            &fixture.target,
            &fixture.target_path,
            &Cancellation::default(),
            &|_| {},
            &|event| {
                match event {
                    MoveCheckpoint::TreeStaging {
                        source: witness,
                        stage,
                    } => {
                        source.set(Some(witness));
                        *saved.borrow_mut() = Some(*stage);
                    }
                    MoveCheckpoint::TreeDestinationSynced { .. } => {
                        return Err(io::Error::other("stop before source take"));
                    }
                    MoveCheckpoint::RetirementBound { .. } => {
                        panic!("no take before acknowledged destination proof")
                    }
                    _ => {}
                }
                Ok(())
            },
        )
        .unwrap();
        assert!(matches!(
            receipt.outcome,
            MoveAcrossOutcome::CopiedSourceRetained { .. }
        ));
        let wrapper = fixture.source_parent.join(".jwm-files-move-adopted-tree");
        files::DirBuilder::new()
            .mode(0o700)
            .create(&wrapper)
            .unwrap();
        let identity = DirectoryHandle::open_without_symlinks(&wrapper)
            .unwrap()
            .identity();
        let path = wrapper.join("item");
        if !empty {
            files::rename(fixture.source_parent.join("folder"), &path).unwrap();
        }
        (
            saved.into_inner().unwrap(),
            source.get().unwrap(),
            path,
            identity,
        )
    }

    #[test]
    fn complete_held_folder_before_or_after_delete_gate_and_empty_bound_take_continue() {
        for variant in 0..4 {
            let Some(fixture) = Fixture::new() else {
                eprintln!("distinct mount fixture unavailable");
                return;
            };
            let (stage, source, path, hold_parent) = held_fixture(&fixture, variant == 0);
            let foreign = fixture.source_parent.join("folder");
            if variant == 2 {
                files::write(&foreign, b"foreign occupant remains").unwrap();
            }
            if variant == 3 {
                symlink("missing-foreign-target", &foreign).unwrap();
            }
            let receipt = resume_cross_mount_folder_move_with_receipt(
                fixture.selection(),
                &fixture.target,
                &fixture.target_path,
                FolderMoveResume::Held {
                    stage: &stage,
                    source,
                    hold: FolderMoveHold {
                        path: &path,
                        original_parent: fixture.source.identity(),
                        hold_parent,
                        deletion_started: variant >= 2,
                    },
                },
                &Cancellation::default(),
                &|_| {},
                &|_| Ok(()),
            )
            .unwrap();
            assert!(matches!(
                receipt.outcome,
                MoveAcrossOutcome::Moved | MoveAcrossOutcome::MovedWithStaging { .. }
            ));
            assert!(!path.exists());
            assert!(!path.parent().unwrap().exists());
            fixture.payload();
            if variant == 2 {
                assert_eq!(files::read(&foreign).unwrap(), b"foreign occupant remains");
            } else if variant == 3 {
                assert_eq!(
                    files::read_link(&foreign).unwrap(),
                    PathBuf::from("missing-foreign-target")
                );
            } else {
                assert!(!foreign.exists());
            }
        }
    }

    #[test]
    fn adopted_partial_hold_and_refused_delete_gate_never_remove_or_restore_more_source() {
        for variant in 0..3 {
            let Some(fixture) = Fixture::new() else {
                eprintln!("distinct mount fixture unavailable");
                return;
            };
            let (stage, source, path, hold_parent) = held_fixture(&fixture, variant == 2);
            if variant == 0 {
                files::remove_file(path.join("a-dir/file")).unwrap();
            }
            let checkpointed = Cell::new(false);
            let result = resume_cross_mount_folder_move_with_receipt(
                fixture.selection(),
                &fixture.target,
                &fixture.target_path,
                FolderMoveResume::Held {
                    stage: &stage,
                    source,
                    hold: FolderMoveHold {
                        path: &path,
                        original_parent: fixture.source.identity(),
                        hold_parent,
                        deletion_started: true,
                    },
                },
                &Cancellation::default(),
                &|_| {},
                &|event| {
                    if matches!(event, MoveCheckpoint::TreeRetirementPrepared(_)) {
                        assert_eq!(variant, 1);
                        return Ok(());
                    }
                    assert!(variant == 1 && matches!(event, MoveCheckpoint::SourceDeleteStarted));
                    checkpointed.set(true);
                    Err(io::Error::other("refused exact prior deletion gate"))
                },
            );
            if variant == 1 {
                assert!(
                    matches!(result.unwrap().outcome,MoveAcrossOutcome::CopiedSourceRetained {source:MoveSourceLocation::Retirement(ref held),..} if held==&path)
                );
                assert!(checkpointed.get());
                assert!(path.join("a-dir/file").exists());
            } else {
                assert!(result.is_err());
                assert!(!checkpointed.get());
            }
            assert!(path.parent().unwrap().is_dir());
            if variant == 0 {
                assert!(path.join("a-dir").is_dir());
                assert!(!path.join("a-dir/file").exists());
                assert!(!fixture.source_parent.join("folder").exists());
            }
            if variant == 2 {
                assert!(fixture.source_parent.join("folder/a-dir/file").exists());
                assert!(!path.exists());
            }
            fixture.payload();
        }
    }
}
