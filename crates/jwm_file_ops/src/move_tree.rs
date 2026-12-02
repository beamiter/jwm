//! Source evidence and continuation for verified cross-mount folder moves.
use crate::{
    EffectState, Error, MoveTreeEvidence, NamespaceOutput, OperationKind, OperationRecord,
    OperationService, OperationState, OperationStore, RecoveryApplied, RecoveryResolution, Result,
    Transition,
    local_copy::open_bound_parent,
    mutation::bounded_detail,
    read_record, record_move_checkpoint,
    reversal::{decode_namespace_observation, encode_namespace_observation},
    sync_namespace, tree_copy,
};
use jwm_file_core::{
    Cancellation, CopyProgress, FileIdentity, FolderMoveHold, FolderMoveResume, FolderMoveSource,
    MoveAcrossOutcome, NamespaceObservation, TreeCopyStageCheckpoint,
    resume_cross_mount_folder_move_with_receipt,
};
use rusqlite::{Connection, TransactionBehavior, params};
use rustix::fs::FileType;
use std::{ffi::OsString, io};

fn validate_source(
    record: &OperationRecord,
    stage: &TreeCopyStageCheckpoint,
    source: NamespaceObservation,
) -> Result<()> {
    let [selection] = record.intent.sources.as_slice() else {
        return Err(Error::InvalidIntent);
    };
    let destination = record
        .intent
        .destination
        .as_ref()
        .ok_or(Error::InvalidIntent)?;
    if record.intent.kind != OperationKind::Move
        || record.reversal_link.is_some()
        || record.lease_identity.is_none()
        || record.copy_staging.is_some()
        || record.move_regular.is_some()
        || selection.identity != source.metadata.file
        || stage.source_parent.device != selection.identity.device
        || selection.path.file_name() != destination.name.as_deref()
        || FileType::from_raw_mode(source.mode) != FileType::Directory
        || source.links == 0
        || source.metadata.mtime_nanos >= 1_000_000_000
        || source.metadata.ctime_nanos >= 1_000_000_000
    {
        return Err(Error::InvalidIntent);
    }
    Ok(())
}

pub(super) fn save_stage(
    db: &Connection,
    record: &OperationRecord,
    source: NamespaceObservation,
    stage: &TreeCopyStageCheckpoint,
) -> Result<()> {
    validate_source(record, stage, source)?;
    if record
        .move_tree
        .is_some_and(|previous| previous.source != source || previous.source_retired)
    {
        return Err(Error::InvalidTransition);
    }
    tree_copy::save_stage(db, record, stage)?;
    if record.move_tree.is_none() {
        db.execute(
            "INSERT INTO move_tree_transfer(operation_id,source) VALUES(?1,?2)",
            params![record.id.0, encode_namespace_observation(source).as_slice()],
        )?;
    }
    Ok(())
}

pub(super) fn save_destination(
    db: &Connection,
    record: &OperationRecord,
    name: OsString,
    identity: FileIdentity,
) -> Result<NamespaceOutput> {
    let output = NamespaceOutput { name, identity };
    if record.move_tree.is_none()
        || !tree_copy::confirm_candidate(record, &output)?
        || record.mutation_progress.move_destination_synced.is_some()
        || record.mutation_progress.move_retirement.is_some()
    {
        return Err(Error::InvalidTransition);
    }
    tree_copy::save_synced(db, record, identity)?;
    Ok(output)
}

pub(super) fn save_retired(db: &Connection, record: &OperationRecord) -> Result<()> {
    let progress = &record.mutation_progress;
    if record
        .tree_retirement
        .as_ref()
        .is_none_or(|proof| proof.completed != proof.members + 1 || proof.pending.is_some())
    {
        return Err(Error::InvalidTransition);
    }
    if record.move_tree.is_none() || record.tree_copy.as_ref().is_none_or(|proof| !proof.synced)
        || progress.move_destination_synced.is_none() || progress.move_retirement.is_none()
        || !progress.move_hold_binding.is_some_and(|hold| hold.deletion_started)
        || db.execute(
            "UPDATE move_tree_transfer SET source_retired=1 WHERE operation_id=?1 AND source_retired=0",
            [record.id.0],
        )? != 1
    {
        return Err(Error::InvalidTransition);
    }
    Ok(())
}

pub(super) fn read(db: &Connection, record: &OperationRecord) -> Result<MoveTreeEvidence> {
    let proof = db.query_row(
        "SELECT source,source_retired FROM move_tree_transfer WHERE operation_id=?1",
        [record.id.0],
        |row| {
            Ok(MoveTreeEvidence {
                source: decode_namespace_observation(&row.get::<_, Vec<u8>>(0)?)?,
                source_retired: row.get(1)?,
            })
        },
    )?;
    let tree = record.tree_copy.as_ref().ok_or(Error::InvalidIntent)?;
    validate_source(record, &tree.stage, proof.source)?;
    let progress = &record.mutation_progress;
    if progress
        .move_hold_binding
        .is_some_and(|hold| hold.original_parent != tree.stage.source_parent)
        || (proof.source_retired
            && (!tree.synced
                || progress.move_retirement.is_none()
                || !progress
                    .move_hold_binding
                    .is_some_and(|hold| hold.deletion_started)))
        || (record.state == OperationState::Completed
            && record.recovery_resolution != Some(RecoveryResolution::SourceRestored)
            && (!proof.source_retired
                || record.namespace_output != progress.move_destination_synced))
    {
        return Err(Error::InvalidIntent);
    }
    Ok(proof)
}

impl OperationStore {
    fn claim_folder_move(&mut self, approved: &OperationRecord) -> Result<OperationRecord> {
        self.writable()?;
        let db = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = read_record(&db, approved.id, self.schema_version)?.ok_or(Error::NotFound)?;
        if &current != approved
            || current.move_tree.is_none_or(|proof| proof.source_retired)
            || current.effect != EffectState::Uncertain
            || !matches!(
                current.state,
                OperationState::Committing | OperationState::NeedsRecovery
            )
            || current.recovery_resolution.is_some()
            || (current.mutation_progress.move_retirement.is_some()
                && (current.mutation_progress.move_hold_binding.is_none()
                    || current.tree_copy.as_ref().is_none_or(|proof| !proof.synced)))
        {
            return Err(Error::StaleRevision);
        }
        tree_copy::advance_generation(&db, &current)?;
        let next = read_record(&db, current.id, self.schema_version)?.ok_or(Error::NotFound)?;
        db.commit().map_err(Error::CommitUnverified)?;
        sync_namespace(&self._directory)?;
        Ok(next)
    }
}

impl OperationService {
    /// Recovery retains the original operation lease across this worker.
    pub(crate) fn resume_folder_move(
        &self,
        approved: &OperationRecord,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<RecoveryApplied> {
        let claimed = self.lock()?.claim_folder_move(approved)?;
        let context = claimed.tree_copy.as_ref().ok_or(Error::InvalidIntent)?;
        let original = claimed.move_tree.ok_or(Error::InvalidIntent)?.source;
        let [source] = claimed.intent.sources.as_slice() else {
            return Err(Error::InvalidIntent);
        };
        let source_path = source.path.parent().ok_or(Error::InvalidIntent)?;
        let name = source.path.file_name().ok_or(Error::InvalidIntent)?;
        let target = &claimed
            .intent
            .destination
            .as_ref()
            .ok_or(Error::InvalidIntent)?
            .directory;
        let (source_parent, target_parent) =
            match open_bound_parent(source_path, context.stage.source_parent).and_then(|from| {
                open_bound_parent(&target.path, target.identity).map(|to| (from, to))
            }) {
                Ok(parents) => parents,
                Err(error) => return Ok(RecoveryApplied::FolderMoveStopped(error.to_string())),
            };
        let retirement_journal = if claimed.tree_retirement.is_some() {
            Some(self.load_tree_retirement_journal(&claimed)?)
        } else {
            None
        };
        let phase = if let Some((retirement, _)) = &retirement_journal {
            let hold = claimed
                .mutation_progress
                .move_retirement
                .as_ref()
                .ok_or(Error::InvalidIntent)?;
            let binding = claimed
                .mutation_progress
                .move_hold_binding
                .ok_or(Error::InvalidIntent)?;
            FolderMoveResume::Retiring {
                stage: &context.stage,
                source: original,
                hold: FolderMoveHold {
                    path: &hold.path,
                    original_parent: binding.original_parent,
                    hold_parent: binding.hold_parent,
                    deletion_started: binding.deletion_started,
                },
                retirement,
            }
        } else if context.synced {
            if let Some(hold) = &claimed.mutation_progress.move_retirement {
                let binding = claimed
                    .mutation_progress
                    .move_hold_binding
                    .ok_or(Error::InvalidIntent)?;
                FolderMoveResume::Held {
                    stage: &context.stage,
                    source: original,
                    hold: FolderMoveHold {
                        path: &hold.path,
                        original_parent: binding.original_parent,
                        hold_parent: binding.hold_parent,
                        deletion_started: binding.deletion_started,
                    },
                }
            } else {
                FolderMoveResume::DestinationSynced {
                    stage: &context.stage,
                    source: original,
                }
            }
        } else if claimed.mutation_progress.publication_candidate.is_some() {
            FolderMoveResume::Publishing {
                stage: &context.stage,
                source: original,
            }
        } else {
            FolderMoveResume::Staging {
                stage: &context.stage,
                source: original,
            }
        };
        let retirement_session = std::cell::RefCell::new(match &retirement_journal {
            Some((journal, guard)) => crate::move_tree_retirement::Session::resumed(
                &claimed,
                journal.clone(),
                guard.duplicate()?,
            ),
            None => crate::move_tree_retirement::Session::default(),
        });
        let checkpoint = |phase| {
            record_move_checkpoint(
                phase,
                &|checkpoint| {
                    retirement_session
                        .borrow_mut()
                        .persist(
                            self,
                            claimed.id,
                            claimed.revision,
                            Some(context.generation),
                            checkpoint,
                        )
                        .map_err(io::Error::other)
                },
                |_| Err(io::Error::other("unexpected same-mount move receipt")),
            )
        };
        let result = resume_cross_mount_folder_move_with_receipt(
            FolderMoveSource {
                parent: &source_parent,
                displayed_parent: source_path,
                name,
                identity: source.identity,
            },
            &target_parent,
            &target.path,
            phase,
            cancel,
            progress,
            &checkpoint,
        );
        let receipt = match result {
            Ok(receipt) => receipt,
            Err(error) => return Ok(RecoveryApplied::FolderMoveStopped(format!("{error:?}"))),
        };
        if let Some(identity) = receipt.identity
            && matches!(
                &receipt.outcome,
                MoveAcrossOutcome::Moved | MoveAcrossOutcome::MovedWithStaging { .. }
            )
        {
            let output = NamespaceOutput {
                name: name.to_owned(),
                identity,
            };
            let mut transition = completed("文件夹目标及源移除均已验证并同步。");
            if let MoveAcrossOutcome::MovedWithStaging { staging_remains } = &receipt.outcome {
                transition.detail = bounded_detail(&format!(
                    "{} 保留的暂存目录 {}。",
                    transition.detail,
                    staging_remains.display()
                ));
            }
            let result = self.lock().and_then(|mut store| {
                store.record_namespace_outcome(
                    claimed.id,
                    claimed.revision,
                    transition,
                    Some(&output),
                    None,
                )
            });
            return Ok(match result {
                Ok(_) => {
                    let _ = self.cleanup_tree_retirement(claimed.id);
                    RecoveryApplied::FolderMoveResumed
                }
                Err(error) => RecoveryApplied::FolderMoveNeedsReview(format!(
                    "移动已同步，最终记录待核对。{error}"
                )),
            });
        }
        let detail = format!("{:?}", receipt.outcome);
        if claimed.state == OperationState::Committing {
            let result = self.lock().and_then(|mut store| {
                store.record_namespace_outcome(
                    claimed.id,
                    claimed.revision,
                    Transition {
                        state: OperationState::NeedsRecovery,
                        effect: EffectState::Uncertain,
                        cancellation: None,
                        detail: bounded_detail(&detail),
                    },
                    None,
                    None,
                )
            });
            if let Err(error) = result {
                return Ok(RecoveryApplied::FolderMoveNeedsReview(format!(
                    "{detail} 最终记录待核对。{error}"
                )));
            }
        }
        Ok(RecoveryApplied::FolderMoveNeedsReview(detail))
    }

    pub(crate) fn finish_retired_folder_move(&self, approved: &OperationRecord) -> Result<()> {
        let mut store = self.lock()?;
        if store.get(approved.id)?.as_ref() != Some(approved)
            || approved.move_tree.is_none_or(|proof| !proof.source_retired)
        {
            return Err(Error::StaleRevision);
        }
        let output = approved
            .mutation_progress
            .move_destination_synced
            .as_ref()
            .ok_or(Error::InvalidIntent)?;
        store.record_namespace_outcome(
            approved.id,
            approved.revision,
            completed("用户确认补记已同步的跨挂载文件夹移动。"),
            Some(output),
            None,
        )?;
        drop(store);
        let _ = self.cleanup_tree_retirement(approved.id);
        Ok(())
    }
}

fn completed(detail: &str) -> Transition {
    Transition {
        state: OperationState::Completed,
        effect: EffectState::Confirmed,
        cancellation: None,
        detail: detail.to_owned(),
    }
}
