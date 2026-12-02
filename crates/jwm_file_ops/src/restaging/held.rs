//! Publish from an intact source hold, then rebind it for ordinary retirement.
use super::{RestagingPaths, RestagingWorker};
use crate::{
    EffectState, Error, HeldRestagingEvidence, MutationCheckpoint, NamespaceOutput, OperationKind,
    OperationRecord, OperationService, OperationState, RecoveryApplied, Result,
    record_move_checkpoint, stage_replace::RestagingStage,
};
use jwm_file_core::{
    Cancellation, CopyProgress, CopySource, DurableCopyEvidence, FileIdentity, IntactMoveHold,
    InterruptedMoveSource, MoveCheckpoint, SymlinkCopyOutcome, SymlinkCopyPhase, TreeCopyCallbacks,
    TreeCopyPublication, check_missing_stage_routes, continue_tree_copy_publication,
    copy_symlink_resumable_with_receipt, copy_tree_resumable, open_intact_regular_move_hold,
    open_intact_symlink_move_hold, open_intact_tree_move_hold, resume_tree_copy,
};
use rustix::fs::{self, AtFlags};
use std::{cell::RefCell, io};

pub(crate) fn held_restage_request(record: &OperationRecord) -> Option<InterruptedMoveSource> {
    if record.intent.kind != OperationKind::Move
        || record.effect != EffectState::Uncertain
        || !matches!(
            record.state,
            OperationState::Committing | OperationState::NeedsRecovery
        )
        || record.namespace_output.is_some()
        || record.recovery_resolution.is_some()
        || record.reversal_link.is_some()
        || record.reversal_evidence.is_some()
        || record.reversal_checkpoint_required
        || record
            .move_regular
            .is_some_and(|proof| proof.source_retired)
        || record.move_tree.is_some_and(|proof| proof.source_retired)
        || record
            .move_symlink
            .as_ref()
            .is_some_and(|proof| proof.source_retired)
        || record
            .mutation_progress
            .move_hold_binding
            .is_some_and(|binding| binding.deletion_started)
        || record
            .tree_retirement
            .as_ref()
            .is_some_and(|proof| proof.completed != 0 || proof.pending.is_some())
    {
        return None;
    }
    let [source] = record.intent.sources.as_slice() else {
        return None;
    };
    let (held, original_parent, hold_parent) = if let Some(saved) = &record.held_restaging {
        (&saved.hold, saved.original_parent, saved.hold_parent)
    } else {
        let progress = &record.mutation_progress;
        if progress.move_destination_synced.is_none()
            || (record.move_regular.is_some() && record.regular_retirement.is_none())
        {
            return None;
        }
        let binding = progress.move_hold_binding?;
        (
            progress.move_retirement.as_ref()?,
            binding.original_parent,
            binding.hold_parent,
        )
    };
    if held.identity != source.identity
        || !(record.move_regular.is_some()
            || record.move_tree.is_some()
            || record.move_symlink.is_some())
    {
        return None;
    }
    Some(InterruptedMoveSource {
        original: source.path.clone(),
        original_parent,
        hold: held.path.clone(),
        hold_parent,
        identity: source.identity,
    })
}

fn open_hold(
    record: &OperationRecord,
    cancel: &Cancellation,
) -> Result<(IntactMoveHold, HeldRestagingEvidence)> {
    let request = held_restage_request(record).ok_or(Error::InvalidTransition)?;
    let stored = record.held_restaging.as_ref();
    let (held, content_sha256) = if let Some(regular) = &record.copy_staging {
        let (witness, digest) = if let Some(proof) = stored {
            (
                proof.held,
                proof.content_sha256.ok_or(Error::InvalidIntent)?,
            )
        } else {
            let proof = record
                .regular_retirement
                .as_ref()
                .ok_or(Error::InvalidIntent)?;
            (proof.held, proof.content)
        };
        (
            open_intact_regular_move_hold(&request, regular.stage.source, witness, digest, cancel)?,
            Some(digest),
        )
    } else if let (Some(tree), Some(moving)) = (&record.tree_copy, record.move_tree) {
        (
            open_intact_tree_move_hold(&request, moving.source, tree.stage.manifest, cancel)?,
            None,
        )
    } else if let Some(link) = &record.move_symlink {
        let original = &link.stage.evidence;
        (
            open_intact_symlink_move_hold(&request, original.source, &original.target)?,
            None,
        )
    } else {
        return Err(Error::InvalidIntent);
    };
    let evidence = HeldRestagingEvidence {
        hold: crate::FileReference {
            path: request.hold,
            identity: request.identity,
        },
        original_parent: request.original_parent,
        hold_parent: request.hold_parent,
        held: held.observation(),
        tree_manifest: held.physical_manifest(),
        content_sha256,
        bound: false,
    };
    if let Some(stored) = stored {
        let mut expected = stored.clone();
        expected.bound = false;
        if expected != evidence {
            return Err(Error::InvalidTransition);
        }
    }
    Ok((held, evidence))
}

struct HeldWorker<'a> {
    journal: RestagingWorker<'a>,
    held: &'a IntactMoveHold,
    evidence: HeldRestagingEvidence,
}

impl HeldWorker<'_> {
    fn stage(&self, stage: RestagingStage) -> io::Result<()> {
        self.held.check_binding()?;
        if self.journal.active.borrow().is_none() {
            return self
                .journal
                .install_replacement(stage, Some(self.evidence.clone()));
        }
        self.journal.checkpoint(match stage {
            RestagingStage::Regular {
                source_parent,
                stage,
            } => MutationCheckpoint::MoveRegularStaging {
                original_parent: source_parent,
                stage,
            },
            RestagingStage::Tree {
                source: Some(source),
                stage,
            } => MutationCheckpoint::MoveTreeStaging {
                source,
                stage: Box::new(stage),
            },
            RestagingStage::Symlink(stage) => MutationCheckpoint::SymlinkStaging(Box::new(stage)),
            RestagingStage::Tree { source: None, .. } => {
                return Err(io::Error::other(
                    "held folder stage is missing its source witness",
                ));
            }
        })
    }

    fn checkpoint(&self, event: MutationCheckpoint) -> io::Result<()> {
        self.held.check_binding()?;
        self.journal.checkpoint(event)
    }

    fn before_publish(&self, identity: FileIdentity) -> io::Result<()> {
        self.checkpoint(MutationCheckpoint::PublicationCandidate(NamespaceOutput {
            name: self.journal.paths.target_name.to_owned(),
            identity,
        }))
    }

    fn source(&self) -> CopySource<'_> {
        CopySource {
            parent: self.held.parent(),
            displayed_parent: self.held.parent_path(),
            name: self.held.name(),
            expected_file: self.evidence.held.metadata.file,
        }
    }
}

fn copy_from_hold(
    worker: &HeldWorker<'_>,
    replacement: bool,
    cancel: &Cancellation,
) -> std::result::Result<(), RecoveryApplied> {
    let paths = worker.journal.paths;
    let record = worker.journal.approved;
    let source = worker.source();
    let destination = paths.destination();
    let progress = worker.journal.progress;
    let gated = record.mutation_progress.publication_candidate.is_some();
    if let Some(regular) = &record.copy_staging {
        let mut physical = regular.stage.clone();
        physical.source = worker.evidence.held;
        let callbacks = jwm_file_core::RegularCopyCallbacks {
            progress,
            checkpoint: &|stage| {
                if stage.source != worker.evidence.held {
                    return Err(io::Error::other("held file observation changed"));
                }
                let mut logical = stage.clone();
                logical.source = regular.stage.source;
                worker.stage(RestagingStage::Regular {
                    source_parent: regular.source_parent,
                    stage: logical,
                })
            },
            before_publish: &|identity| worker.before_publish(identity),
            after_sync: Some(&|output| {
                worker.checkpoint(MutationCheckpoint::MoveRegularDestinationSynced {
                    name: paths.target_name.to_owned(),
                    output,
                })
            }),
        };
        let result = if replacement {
            paths
                .target
                .restage_regular_copy(source, destination, cancel, callbacks)
        } else if gated {
            paths.target.continue_regular_copy_publication(
                source,
                destination,
                &physical,
                cancel,
                callbacks,
            )
        } else {
            paths.target.resume_restaged_regular_copy(
                source,
                destination,
                &physical,
                cancel,
                callbacks,
            )
        };
        return match result {
            Ok(receipt) if matches!(receipt.evidence, DurableCopyEvidence::Synced(_)) => Ok(()),
            Ok(receipt) => Err(RecoveryApplied::RestagingNeedsReview(format!(
                "{:?}",
                receipt.evidence
            ))),
            Err(error) => Err(RecoveryApplied::RestagingStopped(format!("{error:?}"))),
        };
    }
    if let (Some(tree), Some(moving)) = (&record.tree_copy, record.move_tree) {
        let plan = worker
            .held
            .tree_plan()
            .ok_or_else(|| RecoveryApplied::RestagingStopped("保留目录清单不可用。".into()))?;
        let manifest = worker
            .evidence
            .tree_manifest
            .ok_or_else(|| RecoveryApplied::RestagingStopped("保留目录清单不可用。".into()))?;
        let mut physical = tree.stage.clone();
        physical.source_parent = worker.evidence.hold_parent;
        physical.manifest = manifest;
        let callbacks = TreeCopyCallbacks {
            progress,
            checkpoint: &|stage| {
                if stage.source_parent != worker.evidence.hold_parent || stage.manifest != manifest
                {
                    return Err(io::Error::other("held tree observation changed"));
                }
                let mut logical = stage.clone();
                logical.source_parent = tree.stage.source_parent;
                logical.manifest = tree.stage.manifest;
                worker.stage(RestagingStage::Tree {
                    source: Some(moving.source),
                    stage: logical,
                })
            },
            before_publish: &|identity| worker.before_publish(identity),
            after_sync: Some(&|identity| {
                worker.checkpoint(MutationCheckpoint::MoveTreeDestinationSynced {
                    name: paths.target_name.to_owned(),
                    identity,
                })
            }),
        };
        let result = if replacement {
            copy_tree_resumable(
                plan,
                &paths.target,
                paths.target_path,
                paths.target_name,
                cancel,
                callbacks,
            )
        } else {
            let continue_copy = if gated {
                continue_tree_copy_publication
            } else {
                resume_tree_copy
            };
            continue_copy(
                plan,
                &paths.target,
                paths.target_path,
                paths.target_name,
                &physical,
                cancel,
                callbacks,
            )
        };
        return match result {
            Ok(receipt) if matches!(receipt.publication, TreeCopyPublication::Synced) => Ok(()),
            Ok(receipt) => Err(RecoveryApplied::RestagingNeedsReview(format!(
                "{:?}",
                receipt.publication
            ))),
            Err(error) => Err(RecoveryApplied::RestagingStopped(format!("{error:?}"))),
        };
    }
    let link = record
        .move_symlink
        .as_ref()
        .ok_or_else(|| RecoveryApplied::RestagingStopped("保留链接见证不可用。".into()))?;
    let mut physical = (*link.stage).clone();
    physical.evidence.source = worker.evidence.held;
    physical.evidence.source_parent = worker.evidence.hold_parent;
    let result = copy_symlink_resumable_with_receipt(
        source,
        &paths.target,
        destination,
        SymlinkCopyPhase {
            saved: (!replacement).then_some(&physical),
            publication_gated: !replacement && gated,
        },
        cancel,
        progress,
        &|event| {
            if let MoveCheckpoint::SymlinkStaging(mut stage) = event {
                if stage.evidence != physical.evidence {
                    return Err(io::Error::other("held link observation changed"));
                }
                stage.evidence = link.stage.evidence.clone();
                worker.stage(RestagingStage::Symlink(*stage))
            } else {
                record_move_checkpoint(event, &|checkpoint| worker.checkpoint(checkpoint), |_| {
                    Err(io::Error::other("unexpected rename in held link copy"))
                })
            }
        },
    );
    match result {
        Ok(SymlinkCopyOutcome::Synced { .. }) => Ok(()),
        Ok(SymlinkCopyOutcome::PublicationUnconfirmed { reason, .. }) => {
            Err(RecoveryApplied::RestagingNeedsReview(reason.to_string()))
        }
        Err(error) => Err(RecoveryApplied::RestagingStopped(format!("{error:?}"))),
    }
}

impl OperationService {
    pub(crate) fn republish_held_transfer(
        &self,
        approved: &OperationRecord,
        replacement: bool,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<RecoveryApplied> {
        let paths = match RestagingPaths::open(approved) {
            Ok(paths) => paths,
            Err(Error::Io(error)) => {
                return Ok(RecoveryApplied::RestagingStopped(error.to_string()));
            }
            Err(error) => return Err(error),
        };
        if replacement && let Err(error) = check_missing_stage_routes(&paths.routes()) {
            return Ok(RecoveryApplied::RestagingStopped(error.to_string()));
        }
        let (held, evidence) = match open_hold(approved, cancel) {
            Ok(proof) => proof,
            Err(Error::Io(error)) => {
                return Ok(RecoveryApplied::RestagingStopped(error.to_string()));
            }
            Err(error) => return Err(error),
        };
        if approved.held_restaging.is_some() && approved.move_tree.is_some() {
            let _ = self.cleanup_superseded_retirements(Some(approved.id));
        }
        if replacement || approved.mutation_progress.move_destination_synced.is_none() {
            let active = if replacement {
                None
            } else {
                Some(self.lock()?.claim_held_restaging(approved)?)
            };
            let worker = HeldWorker {
                journal: RestagingWorker {
                    service: self,
                    approved,
                    paths: &paths,
                    active: RefCell::new(active),
                    retirement: Default::default(),
                    progress,
                },
                held: &held,
                evidence,
            };
            if let Err(outcome) = copy_from_hold(&worker, replacement, cancel) {
                return Ok(outcome);
            }
        }
        if let Err(error) = held.revalidate(cancel) {
            return Ok(RecoveryApplied::RestagingStopped(error.to_string()));
        }
        let latest = self.get(approved.id)?.ok_or(Error::NotFound)?;
        let output = latest
            .mutation_progress
            .move_destination_synced
            .as_ref()
            .ok_or(Error::InvalidTransition)?;
        progress(CopyProgress::Finalizing);
        if cancel.check().is_err() {
            return Ok(RecoveryApplied::RestagingStopped("已取消。".into()));
        }
        if let Err(error) = held.check_binding() {
            return Ok(RecoveryApplied::RestagingStopped(error.to_string()));
        }
        if !fs::statat(&paths.target, &output.name, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|stat| {
            stat.st_dev == output.identity.device && stat.st_ino == output.identity.inode
        }) {
            return Ok(RecoveryApplied::RestagingStopped(
                "重新发布的目标已变化。".into(),
            ));
        }
        let rebound = self.lock()?.restore_held_restage_binding(&latest)?;
        let result = if rebound.move_regular.is_some() {
            self.resume_regular_move(&rebound, cancel, progress)?
        } else if rebound.move_tree.is_some() {
            self.resume_folder_move(&rebound, cancel, progress)?
        } else {
            self.resume_symlink_move(&rebound, cancel, progress)?
        };
        Ok(match result {
            RecoveryApplied::RegularMoveResumed
            | RecoveryApplied::FolderMoveResumed
            | RecoveryApplied::SymlinkMoveResumed => RecoveryApplied::RestagedTransferCompleted,
            other => other,
        })
    }
}
