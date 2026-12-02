//! Recovery evidence for the regular cross-mount move protocol.
use crate::{
    EffectState, Error, FileReference, MoveRegularEvidence, MutationCheckpoint, NamespaceOutput,
    NamespaceReversalEvidence, OperationKind, OperationRecord, OperationService, OperationState,
    OperationStore, RecoveryApplied, RecoveryResolution, Result, Transition, copy_staging,
    copy_sync,
    local_copy::open_bound_parent,
    mutation::bounded_detail,
    read_record,
    reversal::{decode_namespace_observation, encode_namespace_observation},
    sync_namespace,
};
use jwm_file_core::{
    Cancellation, CopyProgress, FileIdentity, MoveAcrossOutcome, MoveCheckpoint,
    NamespaceObservation, RegularCopyCheckpoint, RegularMoveHold, RegularMoveResume,
    RegularMoveSource, resume_cross_mount_regular_move_with_receipt,
};
use rusqlite::{Connection, TransactionBehavior, params};
use std::{ffi::OsString, io};

/// Route core move checkpoints through the journal. A same-mount receipt is
/// consumed separately when its successful final transition is recorded.
pub fn record_move_checkpoint(
    phase: MoveCheckpoint,
    persist: &dyn Fn(MutationCheckpoint) -> io::Result<()>,
    same_mount: impl FnOnce(NamespaceReversalEvidence) -> io::Result<()>,
) -> io::Result<()> {
    let checkpoint = match phase {
        MoveCheckpoint::PublicationCandidate { name, identity } => {
            MutationCheckpoint::PublicationCandidate(NamespaceOutput { name, identity })
        }
        MoveCheckpoint::DestinationSynced { name, identity } => {
            MutationCheckpoint::MoveDestinationSynced(NamespaceOutput { name, identity })
        }
        MoveCheckpoint::RetirementReady { path, identity } => {
            MutationCheckpoint::MoveRetirementReady(FileReference { path, identity })
        }
        MoveCheckpoint::RetirementBound {
            path,
            identity,
            original_parent,
            hold_parent,
        } => MutationCheckpoint::MoveRetirementBound {
            source: FileReference { path, identity },
            original_parent,
            hold_parent,
        },
        MoveCheckpoint::SourceDeleteStarted => MutationCheckpoint::MoveSourceDeleteStarted,
        MoveCheckpoint::TreeRetirementPrepared(manifest) => {
            MutationCheckpoint::TreeRetirementPrepared(manifest)
        }
        MoveCheckpoint::TreeRetirementGate(gate) => MutationCheckpoint::TreeRetirementGate(gate),
        MoveCheckpoint::TreeRetirementAck(receipt) => {
            MutationCheckpoint::TreeRetirementAck(receipt)
        }
        MoveCheckpoint::TreeRetirementUnlinked(_) | MoveCheckpoint::TreeRetirementSynced(_) => {
            return Ok(());
        }
        MoveCheckpoint::RegularStaging {
            original_parent,
            stage,
        } => MutationCheckpoint::MoveRegularStaging {
            original_parent,
            stage,
        },
        MoveCheckpoint::RegularDestinationSynced { name, output } => {
            MutationCheckpoint::MoveRegularDestinationSynced { name, output }
        }
        MoveCheckpoint::RegularSourceRetired => MutationCheckpoint::MoveRegularSourceRetired,
        MoveCheckpoint::SymlinkStaging(stage) => MutationCheckpoint::SymlinkStaging(stage),
        MoveCheckpoint::SymlinkDestinationSynced { name, output } => {
            MutationCheckpoint::SymlinkDestinationSynced { name, output }
        }
        MoveCheckpoint::SymlinkRetirementPrepared(evidence) => {
            MutationCheckpoint::SymlinkRetirementPrepared(evidence)
        }
        MoveCheckpoint::SymlinkPublished
        | MoveCheckpoint::SymlinkRetirementUnlinked
        | MoveCheckpoint::SymlinkRetirementSynced => {
            return Ok(());
        }
        MoveCheckpoint::SymlinkSourceRetired => MutationCheckpoint::SymlinkSourceRetired,
        MoveCheckpoint::RegularRetirementPrepared(evidence) => {
            MutationCheckpoint::RegularRetirementPrepared(evidence)
        }
        MoveCheckpoint::RegularRetirementUnlinked | MoveCheckpoint::RegularRetirementSynced => {
            return Ok(());
        }
        MoveCheckpoint::TreeStaging { source, stage } => {
            MutationCheckpoint::MoveTreeStaging { source, stage }
        }
        MoveCheckpoint::TreeDestinationSynced { name, identity } => {
            MutationCheckpoint::MoveTreeDestinationSynced { name, identity }
        }
        MoveCheckpoint::TreeSourceRetired => MutationCheckpoint::MoveTreeSourceRetired,
        MoveCheckpoint::SameMountSynced {
            original_parent,
            output,
        } => {
            return same_mount(NamespaceReversalEvidence {
                original_parent,
                output,
            });
        }
    };
    persist(checkpoint)
}

pub(super) fn save_stage(
    db: &Connection,
    record: &OperationRecord,
    original_parent: FileIdentity,
    stage: &RegularCopyCheckpoint,
) -> Result<()> {
    let [source] = record.intent.sources.as_slice() else {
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
        || original_parent.device != source.identity.device
        || source.path.file_name() != destination.name.as_deref()
        || record.mutation_progress.publication_candidate.is_some()
        || (record.move_regular.is_none() && record.state != OperationState::Committing)
    {
        return Err(Error::InvalidTransition);
    }
    copy_staging::save(db, record, original_parent, stage)?;
    if record.move_regular.is_none() {
        db.execute(
            "INSERT INTO move_regular_transfer(operation_id,gate_revision) VALUES(?1,?2)",
            params![record.id.0, record.revision],
        )?;
    }
    Ok(())
}

fn verify_candidate(record: &OperationRecord, candidate: &NamespaceOutput) -> Result<()> {
    let stage = &record
        .copy_staging
        .as_ref()
        .ok_or(Error::InvalidIntent)?
        .stage;
    if stage.synced_bytes != stage.source.metadata.size
        || candidate.identity != stage.payload_identity
    {
        return Err(Error::InvalidIntent);
    }
    crate::validate_namespace_output(&record.intent, candidate)
}

/// A continuation reconfirms the same durable publication candidate.
pub(super) fn confirm_candidate(
    record: &OperationRecord,
    candidate: &NamespaceOutput,
) -> Result<bool> {
    verify_candidate(record, candidate)?;
    let progress = &record.mutation_progress;
    if progress.move_destination_synced.is_some() || progress.move_retirement.is_some() {
        return Err(Error::InvalidTransition);
    }
    match &progress.publication_candidate {
        Some(previous) if previous == candidate && progress.publication_attempts == 1 => Ok(true),
        Some(_) => Err(Error::InvalidTransition),
        None => Ok(false),
    }
}

pub(super) fn save_destination(
    db: &Connection,
    record: &OperationRecord,
    name: OsString,
    witness: NamespaceObservation,
) -> Result<NamespaceOutput> {
    let staging = record.copy_staging.as_ref().ok_or(Error::InvalidIntent)?;
    let output = NamespaceOutput {
        name,
        identity: witness.metadata.file,
    };
    if record.move_regular.is_none()
        || !confirm_candidate(record, &output)?
        || witness.uid != rustix::process::geteuid().as_raw()
    {
        return Err(Error::InvalidTransition);
    }
    copy_sync::validate_output(staging, witness)?;
    if db.execute(
        "UPDATE move_regular_transfer SET destination=?2 WHERE operation_id=?1 AND destination IS NULL",
        params![record.id.0, encode_namespace_observation(witness).as_slice()],
    )? != 1 {
        return Err(Error::InvalidTransition);
    }
    Ok(output)
}

pub(super) fn save_retired(db: &Connection, record: &OperationRecord) -> Result<()> {
    let progress = &record.mutation_progress;
    if record.regular_retirement.is_none()
        || record.move_regular.is_none_or(|proof| proof.destination.is_none())
        || progress.move_retirement.is_none()
        || !progress.move_hold_binding.is_some_and(|hold| hold.deletion_started)
        || db.execute(
            "UPDATE move_regular_transfer SET source_retired=1 WHERE operation_id=?1 AND source_retired=0",
            [record.id.0],
        )? != 1
    {
        return Err(Error::InvalidTransition);
    }
    Ok(())
}

pub(super) fn read(db: &Connection, record: &OperationRecord) -> Result<MoveRegularEvidence> {
    let proof = db.query_row(
        "SELECT gate_revision,destination,source_retired FROM move_regular_transfer WHERE operation_id=?1",
        [record.id.0], |row| {
            Ok(MoveRegularEvidence {
                gate_revision: row.get(0)?,
                destination: row.get::<_,Option<Vec<u8>>>(1)?
                    .map(|bytes| decode_namespace_observation(&bytes)).transpose()?,
                source_retired: row.get(2)?,
            })
        },
    )?;
    let staging = record.copy_staging.as_ref().ok_or(Error::InvalidIntent)?;
    let progress = &record.mutation_progress;
    if record.lease_identity.is_none()
        || record.reversal_link.is_some()
        || matches!(
            record.state,
            OperationState::Created | OperationState::Prepared | OperationState::Running
        )
        || proof.gate_revision > record.revision
        || progress
            .gate_revision
            .is_some_and(|gate| gate != proof.gate_revision)
        || (proof.destination.is_some() != progress.move_destination_synced.is_some())
        || progress
            .move_hold_binding
            .is_some_and(|hold| hold.original_parent != staging.source_parent)
    {
        return Err(Error::InvalidIntent);
    }
    if let Some(candidate) = &progress.publication_candidate {
        verify_candidate(record, candidate)?;
        if progress.publication_attempts != 1 {
            return Err(Error::InvalidIntent);
        }
    }
    if let Some(witness) = proof.destination {
        copy_sync::validate_output(staging, witness)?;
        if !matches!(
            record.state,
            OperationState::Committing | OperationState::NeedsRecovery | OperationState::Completed
        ) || progress.move_destination_synced.as_ref() != progress.publication_candidate.as_ref()
            || progress
                .move_destination_synced
                .as_ref()
                .map(|output| output.identity)
                != Some(witness.metadata.file)
        {
            return Err(Error::InvalidIntent);
        }
    }
    if proof.source_retired
        && (proof.destination.is_none()
            || progress.move_retirement.is_none()
            || !progress
                .move_hold_binding
                .is_some_and(|hold| hold.deletion_started))
    {
        return Err(Error::InvalidIntent);
    }
    if record.state == OperationState::Completed
        && record.recovery_resolution != Some(RecoveryResolution::SourceRestored)
        && (!proof.source_retired || record.namespace_output != progress.move_destination_synced)
    {
        return Err(Error::InvalidIntent);
    }
    Ok(proof)
}

impl OperationStore {
    fn claim_regular_move(&mut self, approved: &OperationRecord) -> Result<OperationRecord> {
        self.writable()?;
        let db = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = read_record(&db, approved.id, self.schema_version)?.ok_or(Error::NotFound)?;
        if &current != approved
            || approved
                .move_regular
                .is_none_or(|proof| proof.source_retired)
            || current.effect != EffectState::Uncertain
            || !matches!(
                current.state,
                OperationState::Committing | OperationState::NeedsRecovery
            )
            || current.recovery_resolution.is_some()
            || (current.mutation_progress.move_retirement.is_some()
                && (current.mutation_progress.move_hold_binding.is_none()
                    || current
                        .move_regular
                        .is_none_or(|proof| proof.destination.is_none())))
        {
            return Err(Error::StaleRevision);
        }
        copy_staging::advance_generation(&db, &current)?;
        let next = read_record(&db, current.id, self.schema_version)?.ok_or(Error::NotFound)?;
        db.commit().map_err(Error::CommitUnverified)?;
        sync_namespace(&self._directory)?;
        Ok(next)
    }
}

impl OperationService {
    /// The recovery action holds the operation's original lease throughout.
    pub(crate) fn resume_regular_move(
        &self,
        approved: &OperationRecord,
        cancel: &Cancellation,
        progress: &dyn Fn(CopyProgress),
    ) -> Result<RecoveryApplied> {
        let claimed = self.lock()?.claim_regular_move(approved)?;
        let staging = claimed.copy_staging.as_ref().ok_or(Error::InvalidIntent)?;
        let proof = claimed.move_regular.ok_or(Error::InvalidIntent)?;
        let [source] = claimed.intent.sources.as_slice() else {
            return Err(Error::InvalidIntent);
        };
        let source_path = source.path.parent().ok_or(Error::InvalidIntent)?;
        let name = source.path.file_name().ok_or(Error::InvalidIntent)?;
        let destination = &claimed
            .intent
            .destination
            .as_ref()
            .ok_or(Error::InvalidIntent)?
            .directory;
        let (source_parent, target_parent) =
            match open_bound_parent(source_path, staging.source_parent).and_then(|source| {
                open_bound_parent(&destination.path, destination.identity)
                    .map(|target| (source, target))
            }) {
                Ok(parents) => parents,
                Err(error) => return Ok(RecoveryApplied::RegularMoveStopped(error.to_string())),
            };
        let phase = if let Some(output) = proof.destination {
            if let Some(hold) = &claimed.mutation_progress.move_retirement {
                let binding = claimed
                    .mutation_progress
                    .move_hold_binding
                    .ok_or(Error::InvalidIntent)?;
                let held = RegularMoveHold {
                    path: &hold.path,
                    original_parent: binding.original_parent,
                    hold_parent: binding.hold_parent,
                    deletion_started: binding.deletion_started,
                };
                if let Some(evidence) = &claimed.regular_retirement {
                    RegularMoveResume::Retiring {
                        hold: held,
                        evidence,
                    }
                } else {
                    RegularMoveResume::Held {
                        source: staging.stage.source,
                        output,
                        hold: held,
                    }
                }
            } else {
                RegularMoveResume::DestinationSynced {
                    source: staging.stage.source,
                    output,
                }
            }
        } else if claimed.mutation_progress.publication_candidate.is_some() {
            RegularMoveResume::Publishing(&staging.stage)
        } else if claimed.restaging.is_some() {
            RegularMoveResume::CopyingRestaged(&staging.stage)
        } else {
            RegularMoveResume::Copying(&staging.stage)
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
                                staging.generation,
                                checkpoint,
                            )
                        })
                        .map_err(io::Error::other)
                },
                |_| Err(io::Error::other("unexpected same-mount move receipt")),
            )
        };
        let outcome = resume_cross_mount_regular_move_with_receipt(
            RegularMoveSource {
                parent: &source_parent,
                displayed_parent: source_path,
                name,
                identity: source.identity,
            },
            &target_parent,
            &destination.path,
            phase,
            cancel,
            progress,
            &checkpoint,
        );
        let receipt = match outcome {
            Ok(receipt) => receipt,
            Err(error) => return Ok(RecoveryApplied::RegularMoveStopped(format!("{error:?}"))),
        };
        if let (MoveAcrossOutcome::Moved, Some(identity)) = (&receipt.outcome, receipt.identity) {
            let output = NamespaceOutput {
                name: name.to_owned(),
                identity,
            };
            let result = self.lock().and_then(|mut store| {
                store.record_namespace_outcome(
                    claimed.id,
                    claimed.revision,
                    Transition {
                        state: OperationState::Completed,
                        effect: EffectState::Confirmed,
                        cancellation: None,
                        detail: "目标和源退役均已验证并同步。".into(),
                    },
                    Some(&output),
                    None,
                )
            });
            return Ok(match result {
                Ok(_) => RecoveryApplied::RegularMoveResumed,
                Err(error) => RecoveryApplied::RegularMoveNeedsReview(format!(
                    "移动已同步，最终记录待核对。{error}"
                )),
            });
        }
        let text = format!("{:?}", receipt.outcome);
        if claimed.state == OperationState::Committing {
            let result = self.lock().and_then(|mut store| {
                store.record_namespace_outcome(
                    claimed.id,
                    claimed.revision,
                    Transition {
                        state: OperationState::NeedsRecovery,
                        effect: EffectState::Uncertain,
                        cancellation: None,
                        detail: bounded_detail(&text),
                    },
                    None,
                    None,
                )
            });
            if let Err(error) = result {
                return Ok(RecoveryApplied::RegularMoveNeedsReview(format!(
                    "{text} 最终记录待核对。{error}"
                )));
            }
        }
        Ok(RecoveryApplied::RegularMoveNeedsReview(text))
    }

    pub(crate) fn finish_retired_move(&self, approved: &OperationRecord) -> Result<()> {
        let mut store = self.lock()?;
        if store.get(approved.id)?.as_ref() != Some(approved)
            || approved
                .move_regular
                .is_none_or(|proof| !proof.source_retired)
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
            Transition {
                state: OperationState::Completed,
                effect: EffectState::Confirmed,
                cancellation: None,
                detail: "用户确认补记已同步的跨挂载移动。".into(),
            },
            Some(output),
            None,
        )?;
        Ok(())
    }
}
