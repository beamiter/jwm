//! Durable evidence before crossing a namespace boundary.
use super::{
    EffectState, Error, FileIdentity, FileReference, MoveHoldBinding, MutationCheckpoint,
    MutationProgress, NamespaceOutput, OperationId, OperationIntent, OperationKind,
    OperationRecord, OperationState, OperationStore, Result, decode_identity, encode_identity,
    read_record, sync_namespace, validate_namespace_output, validate_path,
};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    ffi::OsString,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
};

impl OperationStore {
    pub(crate) fn record_checkpoint(
        &mut self,
        id: OperationId,
        revision: u32,
        checkpoint: MutationCheckpoint,
    ) -> Result<()> {
        self.record_checkpoint_inner(id, revision, None, checkpoint)
    }

    pub(super) fn record_resume_checkpoint(
        &mut self,
        id: OperationId,
        revision: u32,
        generation: u32,
        checkpoint: MutationCheckpoint,
    ) -> Result<()> {
        self.record_checkpoint_inner(id, revision, Some(generation), checkpoint)
    }

    fn record_checkpoint_inner(
        &mut self,
        id: OperationId,
        revision: u32,
        resume_generation: Option<u32>,
        checkpoint: MutationCheckpoint,
    ) -> Result<()> {
        self.writable()?;
        let transaction = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let record = read_record(&transaction, id, self.schema_version)?.ok_or(Error::NotFound)?;
        let gate_revision = record
            .move_regular
            .map(|proof| proof.gate_revision)
            .or_else(|| record.tree_copy.as_ref().map(|proof| proof.gate_revision))
            .or_else(|| {
                record
                    .move_symlink
                    .as_ref()
                    .map(|proof| proof.gate_revision)
            })
            .unwrap_or(revision);
        if record.revision != revision
            || (record.state != OperationState::Committing
                && !(record.state == OperationState::NeedsRecovery
                    && (record.move_regular.is_some()
                        || record.tree_copy.is_some()
                        || record.move_symlink.is_some())))
            || record.effect != EffectState::Uncertain
            || record.intent.kind == OperationKind::Copy
            || record
                .mutation_progress
                .gate_revision
                .is_some_and(|gate| gate != gate_revision)
        {
            return Err(Error::InvalidTransition);
        }
        if let Some(link) = &record.move_symlink
            && link.generation != resume_generation.unwrap_or(0)
        {
            return Err(Error::StaleRevision);
        }
        if let Some(generation) = resume_generation {
            let current = if let Some(link) = &record.move_symlink {
                Some(link.generation)
            } else if record
                .move_regular
                .is_some_and(|proof| !proof.source_retired)
            {
                record.copy_staging.as_ref().map(|stage| stage.generation)
            } else {
                record
                    .tree_copy
                    .as_ref()
                    .filter(|proof| {
                        record
                            .move_tree
                            .map_or(!proof.synced, |moving| !moving.source_retired)
                    })
                    .map(|proof| proof.generation)
            };
            if generation == 0 || current != Some(generation) {
                return Err(Error::StaleRevision);
            }
        }
        let previous = &record.mutation_progress;
        if let Some(context) =
            crate::rename_batch_member::context(&transaction, self.schema_version, &record)?
        {
            match &checkpoint {
                MutationCheckpoint::PublicationCandidate(output)
                    if *output == context.output && *previous == MutationProgress::default() => {}
                MutationCheckpoint::RenameBatchMemberSynced(_) => {}
                _ => return Err(Error::InvalidTransition),
            }
        }
        if record.reversal_checkpoint_required
            && !matches!(
                checkpoint,
                MutationCheckpoint::PublicationCandidate(_)
                    | MutationCheckpoint::ReversalDestinationSynced(_)
            )
        {
            return Err(Error::InvalidTransition);
        }
        if let MutationCheckpoint::RenameBatchMemberSynced(proof) = checkpoint {
            crate::rename_batch_member::record_sync(
                &transaction,
                self.schema_version,
                &record,
                proof,
            )?;
            transaction.commit().map_err(Error::CommitUnverified)?;
            return sync_namespace(&self._directory);
        }
        if let MutationCheckpoint::ReversalDestinationSynced(proof) = checkpoint {
            crate::reversal::record_reversal_sync(
                &transaction,
                self.schema_version,
                &record,
                proof,
            )?;
            transaction.commit().map_err(Error::CommitUnverified)?;
            return sync_namespace(&self._directory);
        }
        let checkpoint = match checkpoint {
            MutationCheckpoint::TreeCopyStaging(stage) => {
                if record.intent.kind != OperationKind::CopyTree {
                    return Err(Error::InvalidTransition);
                }
                crate::tree_copy::save_stage(&transaction, &record, &stage)?;
                transaction.commit().map_err(Error::CommitUnverified)?;
                return sync_namespace(&self._directory);
            }
            MutationCheckpoint::TreeCopySynced(identity) => {
                if record.intent.kind != OperationKind::CopyTree {
                    return Err(Error::InvalidTransition);
                }
                crate::tree_copy::save_synced(&transaction, &record, identity)?;
                transaction.commit().map_err(Error::CommitUnverified)?;
                return sync_namespace(&self._directory);
            }
            MutationCheckpoint::MoveTreeStaging { source, stage } => {
                crate::move_tree::save_stage(&transaction, &record, source, &stage)?;
                transaction.commit().map_err(Error::CommitUnverified)?;
                return sync_namespace(&self._directory);
            }
            MutationCheckpoint::MoveTreeDestinationSynced { name, identity } => {
                let output =
                    crate::move_tree::save_destination(&transaction, &record, name, identity)?;
                MutationCheckpoint::MoveDestinationSynced(output)
            }
            MutationCheckpoint::MoveTreeSourceRetired => {
                crate::move_tree::save_retired(&transaction, &record)?;
                transaction.commit().map_err(Error::CommitUnverified)?;
                return sync_namespace(&self._directory);
            }
            MutationCheckpoint::SymlinkStaging(stage) => {
                crate::move_symlink::save_stage(&transaction, &record, &stage, resume_generation)?;
                transaction.commit().map_err(Error::CommitUnverified)?;
                return sync_namespace(&self._directory);
            }
            MutationCheckpoint::SymlinkDestinationSynced { name, output } => {
                match crate::move_symlink::save_destination(&transaction, &record, name, output)? {
                    Some(output) => MutationCheckpoint::MoveDestinationSynced(output),
                    None => {
                        transaction.commit().map_err(Error::CommitUnverified)?;
                        return sync_namespace(&self._directory);
                    }
                }
            }
            MutationCheckpoint::SymlinkRetirementPrepared(evidence) => {
                crate::move_symlink::save_retirement(&transaction, &record, evidence)?;
                transaction.commit().map_err(Error::CommitUnverified)?;
                return sync_namespace(&self._directory);
            }
            MutationCheckpoint::SymlinkSourceRetired => {
                crate::move_symlink::save_retired(&transaction, &record)?;
                transaction.commit().map_err(Error::CommitUnverified)?;
                return sync_namespace(&self._directory);
            }
            MutationCheckpoint::MoveRegularStaging {
                original_parent,
                stage,
            } => {
                crate::move_regular::save_stage(&transaction, &record, original_parent, &stage)?;
                transaction.commit().map_err(Error::CommitUnverified)?;
                return sync_namespace(&self._directory);
            }
            MutationCheckpoint::MoveRegularDestinationSynced { name, output } => {
                let output =
                    crate::move_regular::save_destination(&transaction, &record, name, output)?;
                MutationCheckpoint::MoveDestinationSynced(output)
            }
            MutationCheckpoint::RegularRetirementPrepared(evidence) => {
                crate::move_regular_retirement::save(
                    &transaction,
                    &record,
                    evidence,
                    resume_generation,
                )?;
                transaction.commit().map_err(Error::CommitUnverified)?;
                return sync_namespace(&self._directory);
            }
            MutationCheckpoint::MoveRegularSourceRetired => {
                crate::move_regular::save_retired(&transaction, &record)?;
                transaction.commit().map_err(Error::CommitUnverified)?;
                return sync_namespace(&self._directory);
            }
            MutationCheckpoint::MoveDestinationSynced(_)
            | MutationCheckpoint::MoveRetirementReady(_)
                if record.move_regular.is_some()
                    || record.move_tree.is_some()
                    || record.move_symlink.is_some() =>
            {
                return Err(Error::InvalidTransition);
            }
            other => other,
        };
        if checkpoint == MutationCheckpoint::MoveSourceDeleteStarted {
            let already_recorded = resume_generation.is_some()
                && previous
                    .move_hold_binding
                    .is_some_and(|hold| hold.deletion_started);
            if previous.move_retirement.is_none()
                || previous.move_destination_synced.is_none()
                || (!already_recorded
                    && transaction.execute(
                        "UPDATE move_hold_binding SET deletion_started=1
                     WHERE operation_id=?1 AND deletion_started=0",
                        [id.0],
                    )? != 1)
            {
                return Err(Error::InvalidTransition);
            }
            transaction.commit().map_err(Error::CommitUnverified)?;
            return sync_namespace(&self._directory);
        }
        let (checkpoint, binding) = match checkpoint {
            MutationCheckpoint::MoveRetirementBound {
                source,
                original_parent,
                hold_parent,
            } => {
                if record.move_regular.is_some()
                    && record
                        .copy_staging
                        .as_ref()
                        .is_none_or(|stage| stage.source_parent != original_parent)
                {
                    return Err(Error::InvalidIntent);
                }
                if record
                    .move_symlink
                    .as_ref()
                    .is_some_and(|link| link.stage.evidence.source_parent != original_parent)
                {
                    return Err(Error::InvalidIntent);
                }
                if record.move_tree.is_some()
                    && record
                        .tree_copy
                        .as_ref()
                        .is_none_or(|tree| tree.stage.source_parent != original_parent)
                {
                    return Err(Error::InvalidIntent);
                }
                let binding = MoveHoldBinding {
                    original_parent,
                    hold_parent,
                    deletion_started: false,
                };
                validate_hold_binding(&source, &binding)?;
                if resume_generation.is_some()
                    && previous.move_retirement.as_ref() == Some(&source)
                    && previous.move_hold_binding == Some(binding)
                {
                    // An empty existing hold can take only its original source.
                    transaction.commit().map_err(Error::CommitUnverified)?;
                    return sync_namespace(&self._directory);
                }
                (
                    MutationCheckpoint::MoveRetirementReady(source),
                    Some(binding),
                )
            }
            other => (other, None),
        };
        let (phase, locator, identity, attempts) = match checkpoint {
            MutationCheckpoint::TreeRetirementPrepared(_)
            | MutationCheckpoint::TreeRetirementGate(_)
            | MutationCheckpoint::TreeRetirementAck(_) => return Err(Error::InvalidTransition),
            MutationCheckpoint::PublicationCandidate(output) => {
                validate_namespace_output(&record.intent, &output)?;
                if record.move_symlink.is_some()
                    && crate::move_symlink::confirm_candidate(&record, &output)?
                {
                    transaction.commit().map_err(Error::CommitUnverified)?;
                    return sync_namespace(&self._directory);
                }
                if record.tree_copy.is_some()
                    && crate::tree_copy::confirm_candidate(&record, &output)?
                {
                    transaction.commit().map_err(Error::CommitUnverified)?;
                    return sync_namespace(&self._directory);
                }
                if record.move_regular.is_some()
                    && crate::move_regular::confirm_candidate(&record, &output)?
                {
                    transaction.commit().map_err(Error::CommitUnverified)?;
                    return sync_namespace(&self._directory);
                }
                if record.reversal_checkpoint_required {
                    let plan = crate::reversal::interrupted_reversal_plan(
                        &transaction,
                        self.schema_version,
                        &record,
                    )?
                    .ok_or(Error::InvalidTransition)?;
                    if previous.publication_candidate.is_some()
                        || output != plan.publication_output()
                    {
                        return Err(Error::InvalidTransition);
                    }
                }
                if previous.move_destination_synced.is_some() || previous.move_retirement.is_some()
                {
                    return Err(Error::InvalidTransition);
                }
                let attempts = previous
                    .publication_attempts
                    .checked_add(1)
                    .ok_or(Error::Capacity)?;
                (0, output.name.into_vec(), output.identity, attempts)
            }
            MutationCheckpoint::MoveDestinationSynced(output) => {
                validate_namespace_output(&record.intent, &output)?;
                if record.intent.kind != OperationKind::Move
                    || previous.move_destination_synced.is_some()
                {
                    return Err(Error::InvalidTransition);
                }
                if previous
                    .publication_candidate
                    .as_ref()
                    .is_some_and(|candidate| candidate != &output)
                {
                    return Err(Error::InvalidIntent);
                }
                (1, output.name.into_vec(), output.identity, 1)
            }
            MutationCheckpoint::MoveRetirementReady(source) => {
                validate_retirement(&record.intent, &source)?;
                if previous.move_destination_synced.is_none() || previous.move_retirement.is_some()
                {
                    return Err(Error::InvalidTransition);
                }
                (
                    2,
                    source.path.into_os_string().into_vec(),
                    source.identity,
                    1,
                )
            }
            MutationCheckpoint::MoveRetirementBound { .. }
            | MutationCheckpoint::ReversalDestinationSynced(_)
            | MutationCheckpoint::RenameBatchMemberSynced(_)
            | MutationCheckpoint::MoveRegularStaging { .. }
            | MutationCheckpoint::MoveRegularDestinationSynced { .. }
            | MutationCheckpoint::SymlinkStaging(_)
            | MutationCheckpoint::SymlinkDestinationSynced { .. }
            | MutationCheckpoint::SymlinkRetirementPrepared(_)
            | MutationCheckpoint::SymlinkSourceRetired
            | MutationCheckpoint::MoveRegularSourceRetired
            | MutationCheckpoint::RegularRetirementPrepared(_)
            | MutationCheckpoint::TreeCopyStaging(_)
            | MutationCheckpoint::TreeCopySynced(_)
            | MutationCheckpoint::MoveTreeStaging { .. }
            | MutationCheckpoint::MoveTreeDestinationSynced { .. }
            | MutationCheckpoint::MoveTreeSourceRetired
            | MutationCheckpoint::MoveSourceDeleteStarted => {
                return Err(Error::InvalidTransition);
            }
        };
        transaction.execute(
            "INSERT INTO namespace_checkpoint(operation_id,phase,gate_revision,attempts,locator,identity)
             VALUES(?1,?2,?3,?4,?5,?6)
             ON CONFLICT(operation_id,phase) DO UPDATE SET gate_revision=excluded.gate_revision,
             attempts=excluded.attempts,locator=excluded.locator,identity=excluded.identity",
            params![id.0, phase, gate_revision, attempts, locator, encode_identity(identity).as_slice()],
        )?;
        if let Some(binding) = binding {
            transaction.execute(
                "INSERT INTO move_hold_binding(operation_id,original_parent,hold_parent)
                 VALUES(?1,?2,?3)",
                params![
                    id.0,
                    encode_identity(binding.original_parent).as_slice(),
                    encode_identity(binding.hold_parent).as_slice(),
                ],
            )?;
        }
        transaction.commit().map_err(Error::CommitUnverified)?;
        sync_namespace(&self._directory)
    }
}

pub(crate) fn validate_hold_binding(
    source: &FileReference,
    binding: &MoveHoldBinding,
) -> Result<()> {
    if binding.original_parent.device != source.identity.device
        || binding.hold_parent.device != source.identity.device
        || binding.original_parent == binding.hold_parent
    {
        return Err(Error::InvalidIntent);
    }
    Ok(())
}

pub(crate) fn validate_retirement(intent: &OperationIntent, source: &FileReference) -> Result<()> {
    let [original] = intent.sources.as_slice() else {
        return Err(Error::InvalidIntent);
    };
    let wrapper = source.path.parent().ok_or(Error::InvalidIntent)?;
    if intent.kind != OperationKind::Move
        || original.identity != source.identity
        || !validate_path(&source.path)
        || wrapper.parent() != original.path.parent()
        || source.path.file_name().is_none_or(|name| name != "item")
        || wrapper
            .file_name()
            .is_none_or(|name| !name.as_bytes().starts_with(b".jwm-files-move-"))
    {
        return Err(Error::InvalidIntent);
    }
    Ok(())
}

type StoredCheckpoint = (i64, u32, u32, Vec<u8>, FileIdentity);

pub(super) fn read_progress(
    connection: &Connection,
    record: &OperationRecord,
    version: i64,
) -> Result<MutationProgress> {
    let mut statement = connection.prepare(
        "SELECT phase,gate_revision,attempts,locator,identity FROM namespace_checkpoint
         WHERE operation_id=?1 ORDER BY phase",
    )?;
    let rows = statement.query_map([record.id.0], |row| -> rusqlite::Result<StoredCheckpoint> {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            decode_identity(&row.get::<_, Vec<u8>>(4)?)?,
        ))
    })?;
    let mut progress = MutationProgress::default();
    for row in rows {
        let (phase, gate, attempts, locator, identity) = row?;
        if gate > record.revision
            || record.intent.kind == OperationKind::Copy
            || progress
                .gate_revision
                .is_some_and(|previous| previous != gate)
            || (phase != 0 && attempts != 1)
        {
            return Err(Error::InvalidIntent);
        }
        progress.gate_revision = Some(gate);
        if phase == 2 {
            let source = FileReference {
                path: PathBuf::from(OsString::from_vec(locator)),
                identity,
            };
            validate_retirement(&record.intent, &source)?;
            if progress.move_destination_synced.is_none() {
                return Err(Error::InvalidIntent);
            }
            progress.move_retirement = Some(source);
        } else {
            let output = NamespaceOutput {
                name: OsString::from_vec(locator),
                identity,
            };
            validate_namespace_output(&record.intent, &output)?;
            match phase {
                0 => {
                    progress.publication_candidate = Some(output);
                    progress.publication_attempts = attempts;
                }
                1 if record.intent.kind == OperationKind::Move => {
                    if progress
                        .publication_candidate
                        .as_ref()
                        .is_some_and(|candidate| *candidate != output)
                    {
                        return Err(Error::InvalidIntent);
                    }
                    progress.move_destination_synced = Some(output);
                }
                _ => return Err(Error::InvalidIntent),
            }
        }
    }
    if version >= 5 && record.intent.kind == OperationKind::Move {
        let binding = connection
            .query_row(
                "SELECT original_parent,hold_parent,deletion_started
             FROM move_hold_binding WHERE operation_id=?1",
                [record.id.0],
                |row| {
                    Ok(MoveHoldBinding {
                        original_parent: decode_identity(&row.get::<_, Vec<u8>>(0)?)?,
                        hold_parent: decode_identity(&row.get::<_, Vec<u8>>(1)?)?,
                        deletion_started: row.get(2)?,
                    })
                },
            )
            .optional()?;
        if let Some(binding) = &binding {
            validate_hold_binding(
                progress
                    .move_retirement
                    .as_ref()
                    .ok_or(Error::InvalidIntent)?,
                binding,
            )?;
        }
        progress.move_hold_binding = binding;
    }
    Ok(progress)
}
