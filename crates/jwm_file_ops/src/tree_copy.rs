//! Bounded directory staging evidence and lease-bound continuation.
use crate::{
    EffectState, Error, NamespaceOutput, OperationKind, OperationRecord, OperationService,
    OperationState, OperationStore, RecoveryApplied, RecoveryResolution, Result, Transition,
    decode_identity, encode_identity, local_copy::open_bound_parent, mutation::bounded_detail,
    read_record, sync_namespace, tree_copy_member, valid_leaf, validate_namespace_output,
};
use jwm_file_core::{
    Cancellation, CopyProgress, FileIdentity, TreeCopyCallbacks, TreeCopyPublication,
    TreeCopyStageCheckpoint, continue_tree_copy_publication, plan_tree_copy, resume_tree_copy,
};
use rusqlite::{Connection, Error as SqlError, OptionalExtension, TransactionBehavior, params};
use std::{
    ffi::OsString,
    io,
    os::unix::ffi::{OsStrExt, OsStringExt},
};

use crate::TreeCopyRecoveryEvidence;

fn validate_stage(record: &OperationRecord, stage: &TreeCopyStageCheckpoint) -> Result<()> {
    let target = record
        .intent
        .destination
        .as_ref()
        .ok_or(Error::InvalidIntent)?;
    let device = target.directory.identity.device;
    let identities = [
        target.directory.identity,
        stage.wrapper_identity,
        stage.tree_identity,
        stage.work_identity,
    ];
    if !matches!(
        record.intent.kind,
        OperationKind::CopyTree | OperationKind::Move
    ) || record.intent.sources.len() != 1
        || record.lease_identity.is_none()
        || target.name.is_none()
        || record.reversal_link.is_some()
        || record.copy_staging.is_some()
        || !valid_leaf(&stage.wrapper_name)
        || !stage
            .wrapper_name
            .as_bytes()
            .starts_with(b".jwm-files-copy-")
        || identities
            .iter()
            .enumerate()
            .any(|(index, id)| id.device != device || identities[..index].contains(id))
        || stage.entries > 160_000
        || stage.completed > stage.entries
        || stage.candidate.is_some_and(|item| {
            stage.completed == stage.entries || item.device != device || identities.contains(&item)
        })
    {
        return Err(Error::InvalidIntent);
    }
    tree_copy_member::validate(stage, record.intent.sources[0].identity)
}

fn read_digest(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<[u8; 32]> {
    row.get::<_, Vec<u8>>(column)?
        .try_into()
        .map_err(|_| SqlError::InvalidQuery)
}

pub(super) fn read(
    db: &Connection,
    record: &OperationRecord,
    version: i64,
) -> Result<Option<TreeCopyRecoveryEvidence>> {
    let mut evidence = db.query_row(
        "SELECT gate_revision,source_parent,wrapper_name,wrapper_identity,tree_identity,work_identity,
                manifest,entries,completed,prefix_digest,candidate,generation,synced
         FROM tree_copy_stage WHERE operation_id=?1", [record.id.0], |row| {
            Ok(TreeCopyRecoveryEvidence {
                gate_revision: row.get(0)?,
                stage: TreeCopyStageCheckpoint {
                    source_parent: decode_identity(&row.get::<_, Vec<u8>>(1)?)?,
                    wrapper_name: OsString::from_vec(row.get(2)?),
                    wrapper_identity: decode_identity(&row.get::<_, Vec<u8>>(3)?)?,
                    tree_identity: decode_identity(&row.get::<_, Vec<u8>>(4)?)?,
                    work_identity: decode_identity(&row.get::<_, Vec<u8>>(5)?)?,
                    manifest: read_digest(row, 6)?,
                    entries: row.get(7)?,
                    completed: row.get(8)?,
                    prefix_digest: read_digest(row, 9)?,
                    candidate: row.get::<_, Option<Vec<u8>>>(10)?.map(|value| decode_identity(&value)).transpose()?,
                    member_regular: None,
                    hard_links: false,
                },
                generation: row.get(11)?,
                synced: row.get(12)?,
            })
        }
    ).optional()?;
    if let Some(proof) = &mut evidence {
        if version >= 17 {
            proof.stage.hard_links = db.query_row(
                "SELECT hard_links FROM tree_copy_stage WHERE operation_id=?1",
                [record.id.0],
                |row| row.get(0),
            )?;
        }
        if version >= 12 {
            proof.stage.member_regular =
                tree_copy_member::read(db, record.id, proof.stage.completed)?.map(Box::new);
        }
        validate_stage(record, &proof.stage)?;
        let progress = &record.mutation_progress;
        if proof.gate_revision > record.revision
            || matches!(
                record.state,
                OperationState::Created | OperationState::Prepared | OperationState::Running
            )
            || (proof.synced
                && !matches!(
                    record.state,
                    OperationState::Committing
                        | OperationState::NeedsRecovery
                        | OperationState::Completed
                ))
            || progress
                .gate_revision
                .is_some_and(|gate| gate != proof.gate_revision)
            || (progress.publication_candidate.is_some() != (progress.publication_attempts == 1))
        {
            return Err(Error::InvalidIntent);
        }
        if let Some(candidate) = &progress.publication_candidate {
            validate_candidate(record, &proof.stage, candidate)?;
        }
        if proof.synced && progress.publication_candidate.is_none() {
            return Err(Error::InvalidIntent);
        }
        if record.intent.kind == OperationKind::Move
            && (proof.synced != progress.move_destination_synced.is_some()
                || (proof.synced
                    && progress.move_destination_synced != progress.publication_candidate))
        {
            return Err(Error::InvalidIntent);
        }
        if record.state == OperationState::Completed
            && (!proof.synced
                || (record.recovery_resolution != Some(RecoveryResolution::SourceRestored)
                    && record.namespace_output != progress.publication_candidate))
        {
            return Err(Error::InvalidIntent);
        }
    }
    Ok(evidence)
}

pub(super) fn save_stage(
    db: &Connection,
    record: &OperationRecord,
    stage: &TreeCopyStageCheckpoint,
) -> Result<()> {
    validate_stage(record, stage)?;
    if record.mutation_progress.publication_candidate.is_some() {
        return Err(Error::InvalidTransition);
    }
    if let Some(previous) = &record.tree_copy {
        let mut expected = previous.stage.clone();
        expected.completed = stage.completed;
        expected.prefix_digest = stage.prefix_digest;
        expected.candidate = stage.candidate;
        expected.member_regular = stage.member_regular.clone();
        let same_count = stage.completed == previous.stage.completed
            && stage.prefix_digest == previous.stage.prefix_digest
            && (previous.stage.candidate.is_none() || stage.candidate == previous.stage.candidate);
        let advanced = stage.completed == previous.stage.completed + 1
            && stage.prefix_digest != previous.stage.prefix_digest
            && previous.stage.candidate.is_some()
            && stage.candidate.is_none();
        if expected != *stage || (!same_count && !advanced) {
            return Err(Error::InvalidTransition);
        }
        tree_copy_member::validate_update(&previous.stage, stage)?;
    } else if record.state != OperationState::Committing
        || stage.completed != 0
        || stage.candidate.is_some()
        || stage.member_regular.is_some()
    {
        return Err(Error::InvalidTransition);
    }
    let candidate = stage.candidate.map(encode_identity);
    db.execute(
        "INSERT INTO tree_copy_stage(operation_id,gate_revision,source_parent,wrapper_name,wrapper_identity,
         tree_identity,work_identity,manifest,entries,completed,prefix_digest,candidate,hard_links)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)
         ON CONFLICT(operation_id) DO UPDATE SET completed=excluded.completed,prefix_digest=excluded.prefix_digest,candidate=excluded.candidate",
        params![record.id.0, record.revision, encode_identity(stage.source_parent).as_slice(),
            stage.wrapper_name.as_bytes(), encode_identity(stage.wrapper_identity).as_slice(),
            encode_identity(stage.tree_identity).as_slice(), encode_identity(stage.work_identity).as_slice(),
            stage.manifest.as_slice(), stage.entries, stage.completed, stage.prefix_digest.as_slice(),
            candidate.as_ref().map(|value| value.as_slice()),stage.hard_links],
    )?;
    if stage.member_regular.is_some()
        || record
            .tree_copy
            .as_ref()
            .is_some_and(|before| before.stage.member_regular.is_some())
    {
        tree_copy_member::save(db, record.id, stage)?;
    }
    Ok(())
}

fn validate_candidate(
    record: &OperationRecord,
    stage: &TreeCopyStageCheckpoint,
    candidate: &NamespaceOutput,
) -> Result<()> {
    if stage.completed != stage.entries
        || stage.candidate.is_some()
        || stage.member_regular.is_some()
        || candidate.identity != stage.tree_identity
    {
        return Err(Error::InvalidIntent);
    }
    validate_namespace_output(&record.intent, candidate)
}

pub(super) fn confirm_candidate(
    record: &OperationRecord,
    candidate: &NamespaceOutput,
) -> Result<bool> {
    let proof = record.tree_copy.as_ref().ok_or(Error::InvalidIntent)?;
    validate_candidate(record, &proof.stage, candidate)?;
    match &record.mutation_progress.publication_candidate {
        Some(previous) if previous == candidate && !proof.synced => Ok(true),
        Some(_) => Err(Error::InvalidTransition),
        None => Ok(false),
    }
}

pub(super) fn save_synced(
    db: &Connection,
    record: &OperationRecord,
    identity: FileIdentity,
) -> Result<()> {
    let candidate = record
        .mutation_progress
        .publication_candidate
        .as_ref()
        .ok_or(Error::InvalidTransition)?;
    if candidate.identity != identity
        || !confirm_candidate(record, candidate)?
        || db.execute(
            "UPDATE tree_copy_stage SET synced=1 WHERE operation_id=?1 AND synced=0",
            [record.id.0],
        )? != 1
    {
        return Err(Error::InvalidTransition);
    }
    Ok(())
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum RecoveryPhase {
    Members,
    Publication,
}

pub(super) fn advance_generation(db: &Connection, current: &OperationRecord) -> Result<()> {
    let proof = current.tree_copy.as_ref().ok_or(Error::InvalidIntent)?;
    let generation = proof.generation.checked_add(1).ok_or(Error::Capacity)?;
    if db.execute(
        "UPDATE tree_copy_stage SET generation=?2 WHERE operation_id=?1 AND generation=?3",
        params![current.id.0, generation, proof.generation],
    )? != 1
    {
        return Err(Error::StaleRevision);
    }
    Ok(())
}

impl OperationStore {
    fn claim_tree_copy(
        &mut self,
        approved: &OperationRecord,
        phase: RecoveryPhase,
    ) -> Result<OperationRecord> {
        self.writable()?;
        let db = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = read_record(&db, approved.id, self.schema_version)?.ok_or(Error::NotFound)?;
        let proof = current.tree_copy.as_ref().ok_or(Error::InvalidIntent)?;
        if &current != approved
            || current.intent.kind != OperationKind::CopyTree
            || current.effect != EffectState::Uncertain
            || !matches!(
                current.state,
                OperationState::Committing | OperationState::NeedsRecovery
            )
            || current.recovery_resolution.is_some()
            || proof.synced
            || current.mutation_progress.publication_candidate.is_some()
                != (phase == RecoveryPhase::Publication)
        {
            return Err(Error::StaleRevision);
        }
        if let Some(candidate) = &current.mutation_progress.publication_candidate
            && !confirm_candidate(&current, candidate)?
        {
            return Err(Error::InvalidTransition);
        }
        advance_generation(&db, &current)?;
        let next = read_record(&db, current.id, self.schema_version)?.ok_or(Error::NotFound)?;
        db.commit().map_err(Error::CommitUnverified)?;
        sync_namespace(&self._directory)?;
        Ok(next)
    }
}

impl OperationService {
    pub(crate) fn resume_tree_copy(
        &self,
        approved: &OperationRecord,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<RecoveryApplied> {
        self.recover_tree_copy(approved, RecoveryPhase::Members, cancel, progress)
    }

    pub(crate) fn continue_tree_copy_publication(
        &self,
        approved: &OperationRecord,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<RecoveryApplied> {
        self.recover_tree_copy(approved, RecoveryPhase::Publication, cancel, progress)
    }

    fn recover_tree_copy(
        &self,
        approved: &OperationRecord,
        phase: RecoveryPhase,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<RecoveryApplied> {
        let claimed = self.lock()?.claim_tree_copy(approved, phase)?;
        let context = claimed.tree_copy.as_ref().ok_or(Error::InvalidIntent)?;
        let [source] = claimed.intent.sources.as_slice() else {
            return Err(Error::InvalidIntent);
        };
        let parent = source.path.parent().ok_or(Error::InvalidIntent)?;
        let destination = claimed
            .intent
            .destination
            .as_ref()
            .ok_or(Error::InvalidIntent)?;
        let name = destination.name.as_deref().ok_or(Error::InvalidIntent)?;
        progress(CopyProgress::Preparing);
        if let Err(error) = open_bound_parent(parent, context.stage.source_parent) {
            return Ok(RecoveryApplied::TreeCopyResumeStopped(error.to_string()));
        }
        let target =
            match open_bound_parent(&destination.directory.path, destination.directory.identity) {
                Ok(target) => target,
                Err(error) => return Ok(RecoveryApplied::TreeCopyResumeStopped(error.to_string())),
            };
        let plan = match plan_tree_copy(&source.path, source.identity, cancel) {
            Ok(plan) => plan,
            Err(error) => return Ok(RecoveryApplied::TreeCopyResumeStopped(format!("{error:?}"))),
        };
        let record = |checkpoint| {
            self.lock()
                .and_then(|mut store| {
                    store.record_resume_checkpoint(
                        claimed.id,
                        claimed.revision,
                        context.generation,
                        checkpoint,
                    )
                })
                .map_err(io::Error::other)
        };
        let execute = match phase {
            RecoveryPhase::Members => resume_tree_copy,
            RecoveryPhase::Publication => continue_tree_copy_publication,
        };
        let receipt = match execute(
            &plan,
            &target,
            &destination.directory.path,
            name,
            &context.stage,
            cancel,
            TreeCopyCallbacks {
                progress,
                checkpoint: &|stage| {
                    record(crate::MutationCheckpoint::TreeCopyStaging(stage.clone()))
                },
                before_publish: &|identity| {
                    record(crate::MutationCheckpoint::PublicationCandidate(
                        NamespaceOutput {
                            name: name.to_owned(),
                            identity,
                        },
                    ))
                },
                after_sync: Some(&|identity| {
                    record(crate::MutationCheckpoint::TreeCopySynced(identity))
                }),
            },
        ) {
            Ok(receipt) => receipt,
            Err(error) => return Ok(RecoveryApplied::TreeCopyResumeStopped(format!("{error:?}"))),
        };
        if matches!(receipt.publication, TreeCopyPublication::Synced) {
            let output = NamespaceOutput {
                name: name.to_owned(),
                identity: receipt.receipt.identity,
            };
            let result = self.lock().and_then(|mut store| {
                store.record_namespace_outcome(
                    claimed.id,
                    claimed.revision,
                    completed(if phase == RecoveryPhase::Publication {
                        "文件夹发布经确认再次核验并同步。"
                    } else {
                        "文件夹复制已验证并同步。"
                    }),
                    Some(&output),
                    None,
                )
            });
            return Ok(match result {
                Ok(_) if phase == RecoveryPhase::Publication => {
                    RecoveryApplied::TreeCopyPublicationContinued
                }
                Ok(_) => RecoveryApplied::TreeCopyResumed,
                Err(error) => RecoveryApplied::TreeCopyResumeNeedsReview(format!(
                    "目标已同步，最终记录待核对。{error}"
                )),
            });
        }
        let detail = format!("{:?}", receipt.publication);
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
                return Ok(RecoveryApplied::TreeCopyResumeNeedsReview(format!(
                    "{detail} 最终记录待核对。{error}"
                )));
            }
        }
        Ok(RecoveryApplied::TreeCopyResumeNeedsReview(detail))
    }

    pub(crate) fn finish_synced_tree_copy(&self, approved: &OperationRecord) -> Result<()> {
        let mut store = self.lock()?;
        if store.get(approved.id)?.as_ref() != Some(approved)
            || approved.intent.kind != OperationKind::CopyTree
            || approved
                .tree_copy
                .as_ref()
                .is_none_or(|proof| !proof.synced)
        {
            return Err(Error::StaleRevision);
        }
        let output = approved
            .mutation_progress
            .publication_candidate
            .as_ref()
            .ok_or(Error::InvalidIntent)?;
        store.record_namespace_outcome(
            approved.id,
            approved.revision,
            completed("用户确认补记已同步的文件夹复制。"),
            Some(output),
            None,
        )?;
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
