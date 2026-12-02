//! Literal-link checkpoints. Raw targets never become filesystem routes.
use crate::{
    EffectState, Error, MoveSymlinkEvidence, NamespaceOutput, OperationKind, OperationRecord,
    OperationService, OperationState, OperationStore, RecoveryApplied, RecoveryResolution, Result,
    Transition, decode_identity, encode_identity,
    local_copy::open_bound_parent,
    read_record, record_move_checkpoint,
    reversal::{decode_namespace_observation, encode_namespace_observation},
    sync_namespace,
};
use jwm_file_core::{
    Cancellation, CopyProgress, MoveAcrossOutcome, NamespaceObservation, RegularMoveHold,
    RegularMoveSource, SymlinkMoveEvidence, SymlinkMoveResume, SymlinkMoveStage,
    SymlinkRetirementEvidence, resume_cross_mount_symlink_move_with_receipt,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::{
    ffi::OsString,
    io,
    os::unix::ffi::{OsStrExt, OsStringExt},
};
fn validate(record: &OperationRecord, proof: &MoveSymlinkEvidence) -> Result<()> {
    proof.stage.validate()?;
    let [source] = record.intent.sources.as_slice() else {
        return Err(Error::InvalidIntent);
    };
    let target = record
        .intent
        .destination
        .as_ref()
        .ok_or(Error::InvalidIntent)?;
    let name = target.name.as_ref().ok_or(Error::InvalidIntent)?;
    let e = &proof.stage.evidence;
    let progress = &record.mutation_progress;
    if record.intent.kind != OperationKind::Move
        || record.copy_staging.is_some()
        || record.tree_copy.is_some()
        || record.move_regular.is_some()
        || record.move_tree.is_some()
        || record.lease_identity.is_none()
        || record.reversal_link.is_some()
        || record.reversal_evidence.is_some()
        || record.reversal_synced.is_some()
        || record.reversal_checkpoint_required
        || source.identity != e.source.metadata.file
        || source.path.file_name() != Some(name.as_os_str())
        || e.destination_parent != target.directory.identity
        || proof.gate_revision > record.revision
        || !matches!(
            record.state,
            OperationState::Committing | OperationState::NeedsRecovery | OperationState::Completed
        )
        || progress
            .gate_revision
            .is_some_and(|g| g != proof.gate_revision)
        || progress
            .move_hold_binding
            .is_some_and(|h| h.original_parent != e.source_parent)
    {
        return Err(Error::InvalidIntent);
    }
    if let Some(candidate) = &progress.publication_candidate
        && (candidate.identity != proof.stage.candidate.metadata.file
            || candidate.name != *name
            || progress.publication_attempts != 1)
    {
        return Err(Error::InvalidIntent);
    }
    if let Some(output) = proof.destination {
        validate_output(&proof.stage, output)?;
        if progress.move_destination_synced.as_ref() != progress.publication_candidate.as_ref()
            || progress
                .move_destination_synced
                .as_ref()
                .map(|p| p.identity)
                != Some(output.metadata.file)
        {
            return Err(Error::InvalidIntent);
        }
    } else if progress.move_destination_synced.is_some() || progress.move_retirement.is_some() {
        return Err(Error::InvalidIntent);
    }
    if let Some(retirement) = &proof.retirement {
        retirement.validate()?;
        let hold = progress
            .move_retirement
            .as_ref()
            .ok_or(Error::InvalidIntent)?;
        let binding = progress.move_hold_binding.ok_or(Error::InvalidIntent)?;
        if retirement.transfer != *e
            || Some(retirement.output) != proof.destination
            || retirement.hold_parent != binding.hold_parent
            || hold.identity != source.identity
        {
            return Err(Error::InvalidIntent);
        }
    }
    if proof.source_retired
        && (proof.retirement.is_none()
            || !progress
                .move_hold_binding
                .is_some_and(|h| h.deletion_started))
    {
        return Err(Error::InvalidIntent);
    }
    if record.state == OperationState::Completed
        && record.recovery_resolution != Some(RecoveryResolution::SourceRestored)
        && (!proof.source_retired || record.namespace_output != progress.move_destination_synced)
    {
        return Err(Error::InvalidIntent);
    }
    Ok(())
}
fn validate_output(stage: &SymlinkMoveStage, output: NamespaceObservation) -> Result<()> {
    let mut normalized = output;
    normalized.metadata.ctime_seconds = stage.candidate.metadata.ctime_seconds;
    normalized.metadata.ctime_nanos = stage.candidate.metadata.ctime_nanos;
    if normalized != stage.candidate {
        return Err(Error::InvalidIntent);
    }
    Ok(())
}
pub(crate) fn save_stage(
    db: &Connection,
    record: &OperationRecord,
    stage: &SymlinkMoveStage,
    generation: Option<u32>,
) -> Result<()> {
    if let Some(previous) = &record.move_symlink {
        if previous.stage.as_ref() != stage
            || previous.generation != generation.unwrap_or(0)
            || previous.source_retired
        {
            return Err(Error::StaleRevision);
        }
        return Ok(());
    }
    if generation.is_some()
        || record.mutation_progress.publication_candidate.is_some()
        || record.state != OperationState::Committing
    {
        return Err(Error::InvalidTransition);
    }
    let proof = MoveSymlinkEvidence {
        stage: Box::new(stage.clone()),
        gate_revision: record.revision,
        generation: 0,
        destination: None,
        retirement: None,
        source_retired: false,
    };
    validate(record, &proof)?;
    let e = &stage.evidence;
    db.execute("INSERT INTO move_symlink_transfer(operation_id,gate_revision,source,source_parent,destination_parent,target,wrapper_name,wrapper_identity,candidate) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",params![record.id.0,record.revision,encode_namespace_observation(e.source).as_slice(),encode_identity(e.source_parent).as_slice(),encode_identity(e.destination_parent).as_slice(),e.target.as_bytes(),stage.wrapper_name.as_bytes(),encode_identity(stage.wrapper_identity).as_slice(),encode_namespace_observation(stage.candidate).as_slice()])?;
    Ok(())
}
pub(crate) fn confirm_candidate(
    record: &OperationRecord,
    output: &NamespaceOutput,
) -> Result<bool> {
    let p = record.move_symlink.as_ref().ok_or(Error::InvalidIntent)?;
    crate::validate_namespace_output(&record.intent, output)?;
    if output.identity != p.stage.candidate.metadata.file
        || p.destination.is_some()
        || record.mutation_progress.move_retirement.is_some()
    {
        return Err(Error::InvalidTransition);
    }
    match &record.mutation_progress.publication_candidate {
        Some(old) if old == output && record.mutation_progress.publication_attempts == 1 => {
            Ok(true)
        }
        Some(_) => Err(Error::InvalidTransition),
        None => Ok(false),
    }
}
/// Published-output reconciliation requires the exact already durable native
/// candidate. A saved private stage alone grants no such shortcut.
fn publication_gated(record: &OperationRecord) -> Result<bool> {
    let proof = record.move_symlink.as_ref().ok_or(Error::InvalidIntent)?;
    let Some(candidate) = &record.mutation_progress.publication_candidate else {
        return Ok(false);
    };
    if record.mutation_progress.gate_revision != Some(proof.gate_revision)
        || !confirm_candidate(record, candidate)?
    {
        return Err(Error::InvalidTransition);
    }
    Ok(true)
}

pub(crate) fn save_destination(
    db: &Connection,
    record: &OperationRecord,
    name: OsString,
    output: NamespaceObservation,
) -> Result<Option<NamespaceOutput>> {
    let p = record.move_symlink.as_ref().ok_or(Error::InvalidIntent)?;
    let named = NamespaceOutput {
        name,
        identity: output.metadata.file,
    };
    crate::validate_namespace_output(&record.intent, &named)?;
    validate_output(&p.stage, output)?;
    if let Some(old) = p.destination {
        return if old == output
            && record.mutation_progress.move_destination_synced.as_ref() == Some(&named)
        {
            Ok(None)
        } else {
            Err(Error::InvalidTransition)
        };
    }
    if !confirm_candidate(record, &named)? {
        return Err(Error::InvalidTransition);
    }
    if db.execute("UPDATE move_symlink_transfer SET destination=?2 WHERE operation_id=?1 AND destination IS NULL",params![record.id.0,encode_namespace_observation(output).as_slice()])?!=1{return Err(Error::InvalidTransition)}
    Ok(Some(named))
}
pub(crate) fn save_retirement(
    db: &Connection,
    record: &OperationRecord,
    e: SymlinkRetirementEvidence,
) -> Result<()> {
    e.validate()?;
    let p = record.move_symlink.as_ref().ok_or(Error::InvalidIntent)?;
    let binding = record
        .mutation_progress
        .move_hold_binding
        .ok_or(Error::InvalidIntent)?;
    if e.transfer != p.stage.evidence
        || Some(e.output) != p.destination
        || e.hold_parent != binding.hold_parent
        || p.source_retired
    {
        return Err(Error::InvalidIntent);
    }
    if let Some(old) = &p.retirement {
        return if old == &e {
            Ok(())
        } else {
            Err(Error::InvalidTransition)
        };
    }
    if db.execute("UPDATE move_symlink_transfer SET retirement_held=?2,retirement_parent=?3 WHERE operation_id=?1 AND retirement_held IS NULL",params![record.id.0,encode_namespace_observation(e.held).as_slice(),encode_identity(e.hold_parent).as_slice()])?!=1{return Err(Error::InvalidTransition)}
    Ok(())
}
pub(crate) fn save_retired(db: &Connection, record: &OperationRecord) -> Result<()> {
    if record.move_symlink.as_ref().is_none_or(|p|p.retirement.is_none()||p.source_retired)||!record.mutation_progress.move_hold_binding.is_some_and(|h|h.deletion_started)||db.execute("UPDATE move_symlink_transfer SET source_retired=1 WHERE operation_id=?1 AND source_retired=0",[record.id.0])?!=1{return Err(Error::InvalidTransition)}
    Ok(())
}
pub(crate) fn read(
    db: &Connection,
    record: &OperationRecord,
) -> Result<Option<MoveSymlinkEvidence>> {
    let result=db.query_row("SELECT gate_revision,generation,source,source_parent,destination_parent,target,wrapper_name,wrapper_identity,candidate,destination,retirement_held,retirement_parent,source_retired FROM move_symlink_transfer WHERE operation_id=?1",[record.id.0],|r|{
 let evidence=SymlinkMoveEvidence{source:decode_namespace_observation(&r.get::<_,Vec<u8>>(2)?)?,source_parent:decode_identity(&r.get::<_,Vec<u8>>(3)?)?,destination_parent:decode_identity(&r.get::<_,Vec<u8>>(4)?)?,target:OsString::from_vec(r.get(5)?)};
 let destination=r.get::<_,Option<Vec<u8>>>(9)?.map(|b|decode_namespace_observation(&b)).transpose()?;
 let held=r.get::<_,Option<Vec<u8>>>(10)?.map(|b|decode_namespace_observation(&b)).transpose()?;
 let parent=r.get::<_,Option<Vec<u8>>>(11)?.map(|b|decode_identity(&b)).transpose()?;
 let retirement=match (held,parent,destination){(Some(held),Some(hold_parent),Some(output))=>Some(SymlinkRetirementEvidence{transfer:evidence.clone(),held,output,hold_parent}),(None,None,_)=>None,_=>return Err(rusqlite::Error::InvalidQuery)};
 Ok(MoveSymlinkEvidence{gate_revision:r.get(0)?,generation:r.get(1)?,stage:Box::new(SymlinkMoveStage{evidence,wrapper_name:OsString::from_vec(r.get(6)?),wrapper_identity:decode_identity(&r.get::<_,Vec<u8>>(7)?)?,candidate:decode_namespace_observation(&r.get::<_,Vec<u8>>(8)?)?}),destination,retirement,source_retired:r.get(12)?})}).optional()?;
    if let Some(proof) = &result {
        validate(record, proof)?;
    }
    Ok(result)
}
impl OperationStore {
    fn claim_symlink_move(&mut self, approved: &OperationRecord) -> Result<OperationRecord> {
        self.writable()?;
        let version = self.schema_version;
        let db = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = read_record(&db, approved.id, version)?.ok_or(Error::NotFound)?;
        let p = current.move_symlink.as_ref().ok_or(Error::InvalidIntent)?;
        if &current != approved
            || p.source_retired
            || p.generation == u32::MAX
            || current.effect != EffectState::Uncertain
            || !matches!(
                current.state,
                OperationState::Committing | OperationState::NeedsRecovery
            )
            || current.recovery_resolution.is_some()
        {
            return Err(Error::StaleRevision);
        }
        if p.destination.is_none() {
            publication_gated(&current)?;
        }
        if db.execute("UPDATE move_symlink_transfer SET generation=generation+1 WHERE operation_id=?1 AND generation=?2",params![current.id.0,p.generation])?!=1{return Err(Error::StaleRevision)}
        let next = read_record(&db, current.id, version)?.ok_or(Error::NotFound)?;
        db.commit().map_err(Error::CommitUnverified)?;
        sync_namespace(&self._directory)?;
        Ok(next)
    }
}
impl OperationService {
    pub(crate) fn resume_symlink_move(
        &self,
        approved: &OperationRecord,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<RecoveryApplied> {
        let claimed = self.lock()?.claim_symlink_move(approved)?;
        let p = claimed.move_symlink.as_ref().ok_or(Error::InvalidIntent)?;
        let [source] = claimed.intent.sources.as_slice() else {
            return Err(Error::InvalidIntent);
        };
        let destination = &claimed
            .intent
            .destination
            .as_ref()
            .ok_or(Error::InvalidIntent)?
            .directory;
        let source_path = source.path.parent().ok_or(Error::InvalidIntent)?;
        let name = source.path.file_name().ok_or(Error::InvalidIntent)?;
        let (parent, target) = match open_bound_parent(source_path, p.stage.evidence.source_parent)
            .and_then(|parent| {
                open_bound_parent(&destination.path, destination.identity)
                    .map(|target| (parent, target))
            }) {
            Ok(handles) => handles,
            Err(e) => return Ok(RecoveryApplied::SymlinkMoveStopped(e.to_string())),
        };
        let phase = if let Some(hold) = &claimed.mutation_progress.move_retirement {
            let b = claimed
                .mutation_progress
                .move_hold_binding
                .ok_or(Error::InvalidIntent)?;
            let hold = RegularMoveHold {
                path: &hold.path,
                original_parent: b.original_parent,
                hold_parent: b.hold_parent,
                deletion_started: b.deletion_started,
            };
            if let Some(evidence) = &p.retirement {
                SymlinkMoveResume::Retiring { evidence, hold }
            } else {
                SymlinkMoveResume::Held {
                    evidence: &p.stage.evidence,
                    output: p.destination.ok_or(Error::InvalidIntent)?,
                    hold,
                }
            }
        } else if let Some(output) = p.destination {
            SymlinkMoveResume::DestinationSynced {
                evidence: &p.stage.evidence,
                output,
            }
        } else if publication_gated(&claimed)? {
            SymlinkMoveResume::PublishingGated(&p.stage)
        } else {
            SymlinkMoveResume::Publishing(&p.stage)
        };
        let checkpoint = |phase| {
            record_move_checkpoint(
                phase,
                &|checkpoint| {
                    self.lock()
                        .and_then(|mut store| {
                            store.record_resume_checkpoint(
                                claimed.id,
                                claimed.revision,
                                p.generation,
                                checkpoint,
                            )
                        })
                        .map_err(io::Error::other)
                },
                |_| Err(io::Error::other("unexpected same-mount symlink receipt")),
            )
        };
        let result = resume_cross_mount_symlink_move_with_receipt(
            RegularMoveSource {
                parent: &parent,
                displayed_parent: source_path,
                name,
                identity: source.identity,
            },
            &target,
            &destination.path,
            phase,
            cancel,
            progress,
            &checkpoint,
        );
        let receipt = match result {
            Ok(receipt) => receipt,
            Err(error) => return Ok(RecoveryApplied::SymlinkMoveStopped(format!("{error:?}"))),
        };
        if let Some(identity) = receipt.identity
            && matches!(
                receipt.outcome,
                MoveAcrossOutcome::Moved | MoveAcrossOutcome::MovedWithStaging { .. }
            )
        {
            let output = NamespaceOutput {
                name: name.to_owned(),
                identity,
            };
            let mut change = completed("链接目标和源移除均已验证并同步。");
            if let MoveAcrossOutcome::MovedWithStaging { staging_remains } = &receipt.outcome {
                change.detail = crate::mutation::bounded_detail(&format!(
                    "{} 保留暂存目录 {}。",
                    change.detail,
                    staging_remains.display()
                ));
            }
            let result = self.lock().and_then(|mut store| {
                store.record_namespace_outcome(
                    claimed.id,
                    claimed.revision,
                    change,
                    Some(&output),
                    None,
                )
            });
            return Ok(match result {
                Ok(_) => RecoveryApplied::SymlinkMoveResumed,
                Err(e) => RecoveryApplied::SymlinkMoveNeedsReview(format!(
                    "移动已同步，最终记录待核对。{e}"
                )),
            });
        }
        let detail = format!("{:?}", receipt.outcome);
        if claimed.state == OperationState::Committing {
            let saved = self.lock().and_then(|mut store| {
                store.record_namespace_outcome(
                    claimed.id,
                    claimed.revision,
                    Transition {
                        state: OperationState::NeedsRecovery,
                        effect: EffectState::Uncertain,
                        cancellation: None,
                        detail: crate::mutation::bounded_detail(&detail),
                    },
                    None,
                    None,
                )
            });
            if let Err(e) = saved {
                return Ok(RecoveryApplied::SymlinkMoveNeedsReview(format!(
                    "{detail} {e}"
                )));
            }
        }
        Ok(RecoveryApplied::SymlinkMoveNeedsReview(detail))
    }
    pub(crate) fn finish_retired_symlink_move(&self, record: &OperationRecord) -> Result<()> {
        let mut store = self.lock()?;
        if store.get(record.id)?.as_ref() != Some(record)
            || record
                .move_symlink
                .as_ref()
                .is_none_or(|p| !p.source_retired)
        {
            return Err(Error::StaleRevision);
        }
        let output = record
            .mutation_progress
            .move_destination_synced
            .as_ref()
            .ok_or(Error::InvalidIntent)?;
        store.record_namespace_outcome(
            record.id,
            record.revision,
            completed("用户确认补记已同步的跨挂载链接移动。"),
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
        detail: detail.into(),
    }
}
