//! Durable binding between a copied inode and its private Undo location.
use crate::{
    EffectState, Error, OperationKind, OperationRecord, OperationState, OperationStore, Result,
    decode_identity, encode_identity, read_record,
    reversal::{decode_namespace_observation, encode_namespace_observation},
    sync_namespace,
};
use jwm_file_core::{COPY_UNDO_VAULT, CopyUndoProof, FileIdentity};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::{fmt::Write, path::PathBuf};

fn validate(root: &OperationRecord, proof: &CopyUndoProof) -> Result<()> {
    let target = root
        .intent
        .destination
        .as_ref()
        .ok_or(Error::InvalidIntent)?;
    if root.intent.kind != OperationKind::Copy
        || root.intent.sources.len() != 1
        || root.lease_identity.is_none()
        || root.recovery_resolution.is_some()
        || target.name.is_none()
        || root.copy_sync.and_then(|receipt| receipt.observation) != Some(proof.output)
        || proof.output.metadata.file == root.intent.sources[0].identity
        || proof.vault.device != target.directory.identity.device
        || proof.output.metadata.file.device != proof.vault.device
        || proof.vault == target.directory.identity
    {
        return Err(Error::InvalidIntent);
    }
    Ok(())
}

impl OperationStore {
    pub(super) fn record_copy_undo_proof(
        &mut self,
        record: &OperationRecord,
        proof: &CopyUndoProof,
    ) -> Result<()> {
        self.writable()?;
        let db = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = read_record(&db, record.id, self.schema_version)?.ok_or(Error::NotFound)?;
        if current != *record
            || current.state != OperationState::Committing
            || current.effect != EffectState::Uncertain
        {
            return Err(Error::StaleRevision);
        }
        validate(&current, proof)?;
        db.execute(
            "INSERT INTO copy_undo_proof(operation_id,observation,digest,vault_identity)
             VALUES(?1,?2,?3,?4)",
            params![
                current.id.0,
                encode_namespace_observation(proof.output).as_slice(),
                proof.digest.as_slice(),
                encode_identity(proof.vault).as_slice(),
            ],
        )?;
        db.commit().map_err(Error::CommitUnverified)?;
        sync_namespace(&self._directory)?;
        Ok(())
    }
}

pub(super) fn read(
    db: &Connection,
    version: i64,
    root: &OperationRecord,
) -> Result<Option<CopyUndoProof>> {
    if version < 21 || root.intent.kind != OperationKind::Copy {
        return Ok(None);
    }
    let raw = db
        .query_row(
            "SELECT observation,digest,vault_identity FROM copy_undo_proof WHERE operation_id=?1",
            [root.id.0],
            |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((observation, digest, vault)) = raw else {
        return Ok(None);
    };
    let proof = CopyUndoProof {
        output: decode_namespace_observation(&observation).map_err(|_| Error::InvalidIntent)?,
        digest: digest.try_into().map_err(|_| Error::InvalidIntent)?,
        vault: decode_identity(&vault).map_err(|_| Error::InvalidIntent)?,
    };
    validate(root, &proof)?;
    Ok(Some(proof))
}

pub(super) fn endpoint(root: &OperationRecord, proof: &CopyUndoProof) -> (PathBuf, FileIdentity) {
    let target = root
        .intent
        .destination
        .as_ref()
        .expect("checked copy target");
    let mut slot = String::from("copy-");
    for byte in root.request_key {
        write!(slot, "{byte:02x}").expect("formatting into a string");
    }
    (
        target.directory.path.join(COPY_UNDO_VAULT).join(slot),
        proof.vault,
    )
}
