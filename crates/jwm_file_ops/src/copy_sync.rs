//! Sync receipts and new claims for an already-gated regular-file copy.
use crate::{
    CopyPublicationEvidence, CopyStagingEvidence, CopySyncReceipt, EffectState, Error, OperationId,
    OperationKind, OperationRecord, OperationState, OperationStore, Result, read_copy_evidence,
    read_record,
    reversal::{decode_namespace_observation, encode_namespace_observation},
    sync_namespace,
};
use jwm_file_core::{FileIdentity, NamespaceObservation};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use rustix::fs::FileType;

pub(super) fn arm(
    db: &Connection,
    id: OperationId,
    gate_revision: u32,
    generation: u32,
) -> Result<()> {
    db.execute(
        "INSERT INTO copy_sync_receipt(operation_id,gate_revision,generation)
         VALUES(?1,?2,?3)",
        params![id.0, gate_revision, generation],
    )?;
    Ok(())
}

fn bound_stage(
    record: &OperationRecord,
    publication: CopyPublicationEvidence,
) -> Result<&CopyStagingEvidence> {
    let staging = record.copy_staging.as_ref().ok_or(Error::InvalidIntent)?;
    if record.intent.kind != OperationKind::Copy
        || record.lease_identity.is_none()
        || publication.gate_revision > record.revision
        || publication.staged_identity != staging.stage.payload_identity
        || staging.stage.synced_bytes != staging.stage.source.metadata.size
    {
        return Err(Error::InvalidIntent);
    }
    Ok(staging)
}

pub(super) fn validate_output(
    staging: &CopyStagingEvidence,
    output: NamespaceObservation,
) -> Result<()> {
    validate_regular_output(&staging.stage, output)
}

pub(super) fn validate_regular_output(
    stage: &jwm_file_core::RegularCopyCheckpoint,
    output: NamespaceObservation,
) -> Result<()> {
    if output.metadata.file != stage.payload_identity
        || output.metadata.size != stage.synced_bytes
        || output.links != 1
        || FileType::from_raw_mode(output.mode) != FileType::RegularFile
        || (output.mode & 0o7777) != (stage.source.mode & 0o777)
        || output.metadata.mtime_nanos >= 1_000_000_000
        || output.metadata.ctime_nanos >= 1_000_000_000
    {
        return Err(Error::InvalidIntent);
    }
    Ok(())
}

pub(super) fn read(db: &Connection, record: &OperationRecord) -> Result<Option<CopySyncReceipt>> {
    let receipt = db.query_row(
        "SELECT gate_revision,generation,observation FROM copy_sync_receipt WHERE operation_id=?1",
        [record.id.0], |row| {
            let observation = row.get::<_, Option<Vec<u8>>>(2)?
                .map(|bytes| decode_namespace_observation(&bytes)).transpose()?;
            Ok(CopySyncReceipt { gate_revision: row.get(0)?, generation: row.get(1)?, observation })
        },
    ).optional()?;
    let Some(receipt) = receipt else {
        return Ok(None);
    };
    let publication = read_copy_evidence(db, record.id)?.ok_or(Error::InvalidIntent)?;
    let staging = bound_stage(record, publication)?;
    if receipt.gate_revision != publication.gate_revision
        || receipt.generation != staging.generation
        || matches!(
            record.state,
            OperationState::Created | OperationState::Prepared | OperationState::Running
        )
    {
        return Err(Error::InvalidIntent);
    }
    if let Some(witness) = receipt.observation {
        validate_output(staging, witness)?;
        if !matches!(
            record.state,
            OperationState::Committing | OperationState::NeedsRecovery | OperationState::Completed
        ) {
            return Err(Error::InvalidIntent);
        }
    }
    if record.state == OperationState::Completed {
        let witness = receipt.observation.ok_or(Error::InvalidIntent)?;
        if record.effect != EffectState::Confirmed
            || publication.observation != Some(witness.metadata)
        {
            return Err(Error::InvalidIntent);
        }
    } else if publication.observation.is_some() {
        return Err(Error::InvalidIntent);
    }
    Ok(Some(receipt))
}

fn pending(
    db: &Connection,
    version: i64,
    approved: &OperationRecord,
) -> Result<(OperationRecord, CopyPublicationEvidence)> {
    let current = read_record(db, approved.id, version)?.ok_or(Error::NotFound)?;
    if &current != approved
        || current.effect != EffectState::Uncertain
        || !matches!(
            current.state,
            OperationState::Committing | OperationState::NeedsRecovery
        )
        || current.recovery_resolution.is_some()
    {
        return Err(Error::StaleRevision);
    }
    let publication = read_copy_evidence(db, current.id)?.ok_or(Error::InvalidTransition)?;
    bound_stage(&current, publication)?;
    if publication.observation.is_some() {
        return Err(Error::InvalidTransition);
    }
    Ok((current, publication))
}

impl OperationStore {
    pub(crate) fn claim_copy_publication(
        &mut self,
        approved: &OperationRecord,
    ) -> Result<OperationRecord> {
        self.writable()?;
        let db = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (current, publication) = pending(&db, self.schema_version, approved)?;
        if current
            .copy_sync
            .is_some_and(|receipt| receipt.observation.is_some())
        {
            return Err(Error::StaleRevision);
        }
        let staging = bound_stage(&current, publication)?;
        let generation = staging.generation.checked_add(1).ok_or(Error::Capacity)?;
        if db.execute(
            "UPDATE copy_staging SET generation=?2 WHERE operation_id=?1 AND generation=?3",
            params![current.id.0, generation, staging.generation],
        )? != 1
        {
            return Err(Error::StaleRevision);
        }
        if current.copy_sync.is_some() {
            if db.execute(
                "UPDATE copy_sync_receipt SET generation=?2 WHERE operation_id=?1
                 AND observation IS NULL AND generation=?3",
                params![current.id.0, generation, staging.generation],
            )? != 1
            {
                return Err(Error::StaleRevision);
            }
        } else {
            arm(&db, current.id, publication.gate_revision, generation)?;
        }
        let next = read_record(&db, current.id, self.schema_version)?.ok_or(Error::NotFound)?;
        db.commit().map_err(Error::CommitUnverified)?;
        sync_namespace(&self._directory)?;
        Ok(next)
    }

    pub(crate) fn confirm_copy_publication(
        &self,
        approved: &OperationRecord,
        identity: FileIdentity,
    ) -> Result<()> {
        let db = self.connection.unchecked_transaction()?;
        let (current, publication) = pending(&db, self.schema_version, approved)?;
        if publication.staged_identity != identity
            || current
                .copy_sync
                .is_none_or(|receipt| receipt.observation.is_some())
        {
            return Err(Error::InvalidTransition);
        }
        db.commit()?;
        Ok(())
    }

    pub(crate) fn record_copy_synced(
        &mut self,
        approved: &OperationRecord,
        output: NamespaceObservation,
    ) -> Result<OperationRecord> {
        self.writable()?;
        let db = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (current, publication) = pending(&db, self.schema_version, approved)?;
        let staging = bound_stage(&current, publication)?;
        validate_output(staging, output)?;
        if output.uid != rustix::process::geteuid().as_raw()
            || db.execute(
                "UPDATE copy_sync_receipt SET observation=?4 WHERE operation_id=?1
             AND gate_revision=?2 AND generation=?3 AND observation IS NULL",
                params![
                    current.id.0,
                    publication.gate_revision,
                    staging.generation,
                    encode_namespace_observation(output).as_slice()
                ],
            )? != 1
        {
            return Err(Error::InvalidTransition);
        }
        let next = read_record(&db, current.id, self.schema_version)?.ok_or(Error::NotFound)?;
        db.commit().map_err(Error::CommitUnverified)?;
        sync_namespace(&self._directory)?;
        Ok(next)
    }
}
