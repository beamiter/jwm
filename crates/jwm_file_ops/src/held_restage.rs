//! Persistent physical source fence while a new logical Move stage is copied.
use crate::{
    Error, FileReference, HeldRestagingEvidence, MoveHoldBinding, OperationKind, OperationRecord,
    OperationState, OperationStore, Result, decode_identity, encode_identity, read_record,
    reversal::{decode_namespace_observation, encode_namespace_observation},
    sync_namespace,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::{
    ffi::OsString,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
};
fn logical(
    record: &OperationRecord,
) -> Result<(
    jwm_file_core::NamespaceObservation,
    jwm_file_core::FileIdentity,
)> {
    if let Some(proof) = &record.copy_staging {
        return Ok((proof.stage.source, proof.source_parent));
    }
    if let Some(proof) = record.move_tree {
        return Ok((
            proof.source,
            record
                .tree_copy
                .as_ref()
                .ok_or(Error::InvalidIntent)?
                .stage
                .source_parent,
        ));
    }
    if let Some(proof) = &record.move_symlink {
        return Ok((
            proof.stage.evidence.source,
            proof.stage.evidence.source_parent,
        ));
    }
    Err(Error::InvalidIntent)
}
fn validate(record: &OperationRecord, m: &HeldRestagingEvidence) -> Result<()> {
    let [source] = record.intent.sources.as_slice() else {
        return Err(Error::InvalidIntent);
    };
    let (original, parent) = logical(record)?;
    crate::checkpoint::validate_retirement(&record.intent, &m.hold)?;
    crate::checkpoint::validate_hold_binding(
        &m.hold,
        &MoveHoldBinding {
            original_parent: m.original_parent,
            hold_parent: m.hold_parent,
            deletion_started: false,
        },
    )?;
    let mut normalized = m.held;
    normalized.metadata.ctime_seconds = original.metadata.ctime_seconds;
    normalized.metadata.ctime_nanos = original.metadata.ctime_nanos;
    if record.intent.kind != OperationKind::Move
        || record.lease_identity.is_none()
        || record.reversal_link.is_some()
        || m.hold.identity != source.identity
        || m.held.metadata.file != source.identity
        || m.original_parent != parent
        || normalized != original
        || m.held.metadata.mtime_nanos >= 1_000_000_000
        || m.held.metadata.ctime_nanos >= 1_000_000_000
        || (record.move_tree.is_some() != (m.tree_manifest.is_some()))
        || (record.move_regular.is_some() != (m.content_sha256.is_some()))
    {
        return Err(Error::InvalidIntent);
    }
    Ok(())
}
pub(crate) fn validate_install(record: &OperationRecord, m: &HeldRestagingEvidence) -> Result<()> {
    validate(record, m)?;
    if m.bound
        || record.namespace_output.is_some()
        || record.recovery_resolution.is_some()
        || !matches!(
            record.state,
            OperationState::Committing | OperationState::NeedsRecovery
        )
        || record
            .mutation_progress
            .move_hold_binding
            .is_some_and(|b| b.deletion_started)
        || record.move_regular.is_some_and(|p| p.source_retired)
        || record.move_tree.is_some_and(|p| p.source_retired)
        || record
            .move_symlink
            .as_ref()
            .is_some_and(|p| p.source_retired)
    {
        return Err(Error::InvalidTransition);
    }
    if let Some(existing) = &record.held_restaging {
        let mut prior = existing.clone();
        prior.bound = false;
        if prior != *m {
            return Err(Error::InvalidIntent);
        }
    } else {
        if record.mutation_progress.move_retirement.as_ref() != Some(&m.hold)
            || record.mutation_progress.move_hold_binding.is_none_or(|b| {
                b.original_parent != m.original_parent || b.hold_parent != m.hold_parent
            })
        {
            return Err(Error::InvalidIntent);
        }
        if record.move_regular.is_some()
            && record
                .regular_retirement
                .is_none_or(|proof| proof.held != m.held || Some(proof.content) != m.content_sha256)
        {
            return Err(Error::InvalidIntent);
        }
    }
    if record
        .tree_retirement
        .as_ref()
        .is_some_and(|p| p.completed != 0 || p.pending.is_some())
    {
        return Err(Error::InvalidTransition);
    }
    Ok(())
}
pub(crate) fn write(
    db: &Connection,
    id: crate::OperationId,
    generation: u32,
    m: &HeldRestagingEvidence,
) -> Result<()> {
    db.execute(
        "INSERT INTO held_restaging(
            operation_id,generation,hold_path,identity,original_parent,
            hold_parent,held,tree_manifest,content_sha256,bound
         ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,0)
         ON CONFLICT(operation_id) DO UPDATE SET generation=excluded.generation,bound=0",
        params![
            id.0,
            generation,
            m.hold.path.as_os_str().as_bytes(),
            encode_identity(m.hold.identity).as_slice(),
            encode_identity(m.original_parent).as_slice(),
            encode_identity(m.hold_parent).as_slice(),
            encode_namespace_observation(m.held).as_slice(),
            m.tree_manifest.as_ref().map(|hash| hash.as_slice()),
            m.content_sha256.as_ref().map(|hash| hash.as_slice()),
        ],
    )?;
    Ok(())
}
pub(crate) fn read(
    db: &Connection,
    record: &OperationRecord,
) -> Result<Option<HeldRestagingEvidence>> {
    let row = db
        .query_row(
            "SELECT generation,hold_path,identity,original_parent,hold_parent,held,
                tree_manifest,content_sha256,bound
         FROM held_restaging WHERE operation_id=?1",
            [record.id.0],
            |row| {
                let digest = |column| -> rusqlite::Result<Option<[u8; 32]>> {
                    row.get::<_, Option<Vec<u8>>>(column)?
                        .map(|bytes| bytes.try_into().map_err(|_| rusqlite::Error::InvalidQuery))
                        .transpose()
                };
                Ok((
                    row.get::<_, u32>(0)?,
                    HeldRestagingEvidence {
                        hold: FileReference {
                            path: PathBuf::from(OsString::from_vec(row.get(1)?)),
                            identity: decode_identity(&row.get::<_, Vec<u8>>(2)?)?,
                        },
                        original_parent: decode_identity(&row.get::<_, Vec<u8>>(3)?)?,
                        hold_parent: decode_identity(&row.get::<_, Vec<u8>>(4)?)?,
                        held: decode_namespace_observation(&row.get::<_, Vec<u8>>(5)?)?,
                        tree_manifest: digest(6)?,
                        content_sha256: digest(7)?,
                        bound: row.get(8)?,
                    },
                ))
            },
        )
        .optional()?;
    let Some((generation, m)) = row else {
        return Ok(None);
    };
    validate(record, &m)?;
    if record
        .restaging
        .is_none_or(|p| p.last_generation != generation)
        || crate::stage_replace::generation(record)? < generation
    {
        return Err(Error::InvalidIntent);
    }
    let progress = &record.mutation_progress;
    if m.bound {
        if progress.move_retirement.as_ref() != Some(&m.hold)
            || progress.move_hold_binding.is_none_or(|b| {
                b.original_parent != m.original_parent || b.hold_parent != m.hold_parent
            })
        {
            return Err(Error::InvalidIntent);
        }
    } else if progress.move_retirement.is_some()
        || progress.move_hold_binding.is_some()
        || record.regular_retirement.is_some()
        || record.tree_retirement.is_some()
        || record
            .move_symlink
            .as_ref()
            .is_some_and(|p| p.retirement.is_some() || p.source_retired)
    {
        return Err(Error::InvalidIntent);
    }
    Ok(Some(m))
}
impl OperationStore {
    pub(crate) fn claim_held_restaging(
        &mut self,
        approved: &OperationRecord,
    ) -> Result<OperationRecord> {
        self.writable()?;
        let version = self.schema_version;
        let db = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = read_record(&db, approved.id, version)?.ok_or(Error::NotFound)?;
        if &current != approved
            || current.held_restaging.as_ref().is_none_or(|m| m.bound)
            || current.recovery_resolution.is_some()
            || !matches!(
                current.state,
                OperationState::Committing | OperationState::NeedsRecovery
            )
        {
            return Err(Error::StaleRevision);
        }
        if current.copy_staging.is_some() {
            crate::copy_staging::advance_generation(&db, &current)?;
        } else if current.tree_copy.is_some() {
            crate::tree_copy::advance_generation(&db, &current)?;
        } else {
            let generation = crate::stage_replace::generation(&current)?;
            let next = generation.checked_add(1).ok_or(Error::Capacity)?;
            let updated = db.execute(
                "UPDATE move_symlink_transfer SET generation=?2
                 WHERE operation_id=?1 AND generation=?3",
                params![current.id.0, next, generation],
            )?;
            if updated != 1 {
                return Err(Error::StaleRevision);
            }
        }
        let next = read_record(&db, current.id, version)?.ok_or(Error::NotFound)?;
        db.commit().map_err(Error::CommitUnverified)?;
        sync_namespace(&self._directory)?;
        Ok(next)
    }
    pub(crate) fn restore_held_restage_binding(
        &mut self,
        approved: &OperationRecord,
    ) -> Result<OperationRecord> {
        self.writable()?;
        let version = self.schema_version;
        let db = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = read_record(&db, approved.id, version)?.ok_or(Error::NotFound)?;
        if &current != approved {
            return Err(Error::StaleRevision);
        }
        let m = current
            .held_restaging
            .as_ref()
            .ok_or(Error::InvalidIntent)?;
        if current.recovery_resolution.is_some()
            || !matches!(
                current.state,
                OperationState::Committing | OperationState::NeedsRecovery
            )
        {
            return Err(Error::InvalidTransition);
        }
        if m.bound {
            return Ok(current);
        }
        let synced = current
            .move_regular
            .is_some_and(|p| p.destination.is_some() && !p.source_retired)
            || current.move_tree.is_some_and(|p| !p.source_retired)
                && current.tree_copy.as_ref().is_some_and(|p| p.synced)
            || current
                .move_symlink
                .as_ref()
                .is_some_and(|p| p.destination.is_some() && !p.source_retired);
        let output = current
            .mutation_progress
            .move_destination_synced
            .as_ref()
            .ok_or(Error::InvalidTransition)?;
        if !synced || current.mutation_progress.publication_candidate.as_ref() != Some(output) {
            return Err(Error::InvalidTransition);
        }
        let gate = current
            .mutation_progress
            .gate_revision
            .ok_or(Error::InvalidIntent)?;
        db.execute(
            "INSERT INTO namespace_checkpoint(
                operation_id,phase,gate_revision,attempts,locator,identity
             ) VALUES(?1,2,?2,1,?3,?4)",
            params![
                current.id.0,
                gate,
                m.hold.path.as_os_str().as_bytes(),
                encode_identity(m.hold.identity).as_slice(),
            ],
        )?;
        db.execute(
            "INSERT INTO move_hold_binding(
                operation_id,original_parent,hold_parent,deletion_started
             ) VALUES(?1,?2,?3,0)",
            params![
                current.id.0,
                encode_identity(m.original_parent).as_slice(),
                encode_identity(m.hold_parent).as_slice(),
            ],
        )?;
        if db.execute(
            "UPDATE held_restaging SET bound=1 WHERE operation_id=?1 AND bound=0",
            [current.id.0],
        )? != 1
        {
            return Err(Error::StaleRevision);
        }
        let next = read_record(&db, current.id, version)?.ok_or(Error::NotFound)?;
        db.commit().map_err(Error::CommitUnverified)?;
        sync_namespace(&self._directory)?;
        Ok(next)
    }
}
