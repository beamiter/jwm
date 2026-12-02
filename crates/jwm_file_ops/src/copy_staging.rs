//! Durable progress and claim fencing for a private regular-file stage.
use crate::{
    CopyStagingEvidence, EffectState, Error, OperationKind, OperationRecord, OperationState,
    OperationStore, Result, decode_identity, encode_identity, read_copy_evidence, read_record,
    reversal::{decode_namespace_observation, encode_namespace_observation},
    sync_namespace, valid_leaf,
};
use jwm_file_core::{FileIdentity, RegularCopyCheckpoint};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use rustix::fs::FileType;
use std::{
    ffi::OsString,
    os::unix::ffi::{OsStrExt, OsStringExt},
};

fn validate(record: &OperationRecord, stage: &RegularCopyCheckpoint) -> Result<()> {
    let [source] = record.intent.sources.as_slice() else {
        return Err(Error::InvalidIntent);
    };
    let destination = record
        .intent
        .destination
        .as_ref()
        .ok_or(Error::InvalidIntent)?;
    if !matches!(
        record.intent.kind,
        OperationKind::Copy | OperationKind::Move
    ) || record.lease_identity.is_none()
        || stage.source.metadata.file != source.identity
        || stage.source.links == 0
        || !valid_leaf(&stage.staging_name)
        || !stage
            .staging_name
            .as_bytes()
            .starts_with(b".jwm-files-part-")
        || stage.staging_identity.device != destination.directory.identity.device
        || stage.payload_identity.device != stage.staging_identity.device
        || stage.staging_identity == destination.directory.identity
        || stage.payload_identity == stage.staging_identity
        || stage.payload_identity == source.identity
        || stage.source.metadata.mtime_nanos >= 1_000_000_000
        || stage.source.metadata.ctime_nanos >= 1_000_000_000
        || FileType::from_raw_mode(stage.source.mode) != FileType::RegularFile
        || stage.synced_bytes > stage.source.metadata.size
        || i64::try_from(stage.source.metadata.size).is_err()
    {
        return Err(Error::InvalidIntent);
    }
    Ok(())
}

pub(super) fn read(
    db: &Connection,
    record: &OperationRecord,
) -> Result<Option<CopyStagingEvidence>> {
    let staging = db.query_row(
        "SELECT source_parent,directory_name,directory_identity,payload_identity,source_observation,synced_bytes,generation
         FROM copy_staging WHERE operation_id=?1", [record.id.0], |row| {
            Ok(CopyStagingEvidence {
                source_parent: decode_identity(&row.get::<_,Vec<u8>>(0)?)?,
                stage: RegularCopyCheckpoint {
                    staging_name: OsString::from_vec(row.get(1)?),
                    staging_identity: decode_identity(&row.get::<_,Vec<u8>>(2)?)?,
                    payload_identity: decode_identity(&row.get::<_,Vec<u8>>(3)?)?,
                    source: decode_namespace_observation(&row.get::<_,Vec<u8>>(4)?)?,
                    synced_bytes: u64::try_from(row.get::<_, i64>(5)?)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?,
                },
                generation: row.get(6)?,
            })
        },
    ).optional()?;
    if let Some(evidence) = &staging {
        validate(record, &evidence.stage)?;
    }
    Ok(staging)
}

fn current_for_checkpoint(
    db: &Connection,
    version: i64,
    approved: &OperationRecord,
) -> Result<OperationRecord> {
    let current = read_record(db, approved.id, version)?.ok_or(Error::NotFound)?;
    if &current != approved
        || current.intent.kind != OperationKind::Copy
        || !((current.state == OperationState::Running && current.effect == EffectState::NoChange)
            || (current.restaging.is_some()
                && matches!(
                    current.state,
                    OperationState::Committing | OperationState::NeedsRecovery
                )
                && current.effect == EffectState::Uncertain))
        || current.recovery_resolution.is_some()
        || read_copy_evidence(db, current.id)?.is_some()
    {
        return Err(Error::StaleRevision);
    }
    Ok(current)
}

pub(super) fn save(
    db: &Connection,
    current: &OperationRecord,
    source_parent: FileIdentity,
    stage: &RegularCopyCheckpoint,
) -> Result<()> {
    validate(current, stage)?;
    let synced_bytes = i64::try_from(stage.synced_bytes).map_err(|_| Error::InvalidIntent)?;
    if let Some(previous) = &current.copy_staging {
        let previous_stage = &previous.stage;
        if source_parent != previous.source_parent
            || stage.staging_name != previous_stage.staging_name
            || stage.staging_identity != previous_stage.staging_identity
            || stage.payload_identity != previous_stage.payload_identity
            || stage.source != previous_stage.source
            || stage.synced_bytes < previous_stage.synced_bytes
        {
            return Err(Error::InvalidTransition);
        }
    } else if stage.synced_bytes != 0 {
        return Err(Error::InvalidTransition);
    }
    db.execute(
        "INSERT INTO copy_staging(operation_id,source_parent,directory_name,directory_identity,payload_identity,source_observation,synced_bytes)
         VALUES(?1,?2,?3,?4,?5,?6,?7)
         ON CONFLICT(operation_id) DO UPDATE SET synced_bytes=excluded.synced_bytes",
        params![current.id.0, encode_identity(source_parent).as_slice(), stage.staging_name.as_bytes(),
            encode_identity(stage.staging_identity).as_slice(), encode_identity(stage.payload_identity).as_slice(),
            encode_namespace_observation(stage.source).as_slice(), synced_bytes],
    )?;
    Ok(())
}

pub(super) fn advance_generation(db: &Connection, current: &OperationRecord) -> Result<u32> {
    let staging = current
        .copy_staging
        .as_ref()
        .ok_or(Error::InvalidTransition)?;
    let generation = staging.generation.checked_add(1).ok_or(Error::Capacity)?;
    if db.execute(
        "UPDATE copy_staging SET generation=?2 WHERE operation_id=?1 AND generation=?3",
        params![current.id.0, generation, staging.generation],
    )? != 1
    {
        return Err(Error::StaleRevision);
    }
    Ok(generation)
}

impl OperationStore {
    pub(crate) fn record_copy_staging(
        &mut self,
        approved: &OperationRecord,
        source_parent: FileIdentity,
        stage: &RegularCopyCheckpoint,
    ) -> Result<OperationRecord> {
        self.writable()?;
        let db = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = current_for_checkpoint(&db, self.schema_version, approved)?;
        save(&db, &current, source_parent, stage)?;
        let record = read_record(&db, current.id, self.schema_version)?.ok_or(Error::NotFound)?;
        db.commit().map_err(Error::CommitUnverified)?;
        sync_namespace(&self._directory)?;
        Ok(record)
    }

    pub(crate) fn claim_copy_resume(
        &mut self,
        approved: &OperationRecord,
    ) -> Result<OperationRecord> {
        self.writable()?;
        let db = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = current_for_checkpoint(&db, self.schema_version, approved)?;
        advance_generation(&db, &current)?;
        let record = read_record(&db, current.id, self.schema_version)?.ok_or(Error::NotFound)?;
        db.commit().map_err(Error::CommitUnverified)?;
        sync_namespace(&self._directory)?;
        Ok(record)
    }
}

impl OperationStore {
    pub(crate) fn enter_restaged_copy_publication(
        &mut self,
        approved: &OperationRecord,
        staged: FileIdentity,
    ) -> Result<Option<crate::TransitionResult>> {
        if self.schema_version < 18 {
            return Ok(None);
        }
        self.writable()?;
        let version = self.schema_version;
        let db = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = approved.id;
        let current = read_record(&db, id, version)?.ok_or(Error::NotFound)?;
        if &current != approved {
            return Err(Error::StaleRevision);
        }
        if current.intent.kind != OperationKind::Copy
            || current.restaging.is_none()
            || !matches!(
                current.state,
                OperationState::Committing | OperationState::NeedsRecovery
            )
            || read_copy_evidence(&db, id)?.is_some()
        {
            return Ok(None);
        }
        if current.effect != EffectState::Uncertain || current.recovery_resolution.is_some() {
            return Err(Error::StaleRevision);
        }
        let stage = current.copy_staging.as_ref().ok_or(Error::InvalidIntent)?;
        if stage.stage.payload_identity != staged
            || stage.stage.synced_bytes != stage.stage.source.metadata.size
        {
            return Err(Error::InvalidTransition);
        }
        let gates: Vec<_> = crate::read_history(&db, id)?
            .into_iter()
            .filter(|e| e.state == OperationState::Committing)
            .collect();
        if gates.len() != 1 {
            return Err(Error::InvalidTransition);
        }
        let gate = gates[0].revision;
        db.execute(
            "INSERT INTO copy_publication VALUES(?1,?2,?3,NULL)",
            params![id.0, gate, encode_identity(staged).as_slice()],
        )?;
        crate::copy_sync::arm(&db, id, gate, stage.generation)?;
        let next = read_record(&db, id, version)?.ok_or(Error::NotFound)?;
        db.commit().map_err(Error::CommitUnverified)?;
        sync_namespace(&self._directory)?;
        Ok(Some(crate::TransitionResult::Applied(next)))
    }
}
