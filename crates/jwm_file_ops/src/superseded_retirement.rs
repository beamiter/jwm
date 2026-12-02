//! Crash-safe cleanup receipts for private retirement metadata, never user data.
use crate::{
    Error, OperationId, OperationService, Result, TreeRetirementEvidence, decode_identity,
    encode_identity,
    move_tree_retirement::{RetirementSeal, cleanup_manifest},
    sync_namespace,
};
use rusqlite::{Connection, params};
use rustix::fd::OwnedFd;
use std::{
    ffi::OsString,
    os::unix::ffi::{OsStrExt, OsStringExt},
};

// A global maintenance pass is bounded by the existing sidecar namespace count.
// Per-operation passes contain at most 64 superseded attempts.
const BATCH: usize = crate::MAX_OPERATIONS;
struct Pending {
    id: OperationId,
    ordinal: u32,
    proof: RetirementSeal,
}

pub(crate) fn enqueue(
    db: &Connection,
    id: OperationId,
    ordinal: u32,
    proof: &TreeRetirementEvidence,
) -> Result<()> {
    db.execute(
        "INSERT INTO superseded_tree_retirement(
            operation_id,ordinal,name,identity,digest,bytes,members
         ) VALUES(?1,?2,?3,?4,?5,?6,?7)",
        params![
            id.0,
            ordinal,
            proof.name.as_bytes(),
            encode_identity(proof.identity).as_slice(),
            proof.digest.as_slice(),
            i64::try_from(proof.bytes).map_err(|_| Error::InvalidIntent)?,
            proof.members,
        ],
    )?;
    Ok(())
}

fn pending(db: &Connection, id: Option<OperationId>) -> Result<Vec<Pending>> {
    let mut query = db.prepare(
        "SELECT operation_id,ordinal,name,identity,digest,bytes,members
         FROM superseded_tree_retirement WHERE (?1 IS NULL OR operation_id=?1)
         ORDER BY operation_id,ordinal LIMIT ?2",
    )?;
    let rows = query
        .query_map(params![id.map(|id| id.0), BATCH as i64], |row| {
            let bytes = row.get::<_, i64>(5)?;
            let digest: [u8; 32] = row
                .get::<_, Vec<u8>>(4)?
                .try_into()
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            Ok(Pending {
                id: OperationId(row.get(0)?),
                ordinal: row.get(1)?,
                proof: RetirementSeal {
                    name: OsString::from_vec(row.get(2)?),
                    identity: decode_identity(&row.get::<_, Vec<u8>>(3)?)?,
                    digest,
                    bytes: u64::try_from(bytes).map_err(|_| rusqlite::Error::InvalidQuery)?,
                    members: row.get(6)?,
                },
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for row in &rows {
        row.proof.validate_for(row.id)?;
    }
    Ok(rows)
}

fn acknowledge(db: &mut Connection, row: &Pending) -> Result<()> {
    let transaction = db.transaction()?;
    transaction.execute(
        "DELETE FROM superseded_tree_retirement
         WHERE operation_id=?1 AND ordinal=?2 AND name=?3 AND identity=?4
         AND digest=?5 AND bytes=?6 AND members=?7",
        params![
            row.id.0,
            row.ordinal,
            row.proof.name.as_bytes(),
            encode_identity(row.proof.identity).as_slice(),
            row.proof.digest.as_slice(),
            row.proof.bytes as i64,
            row.proof.members
        ],
    )?;
    transaction.commit().map_err(Error::CommitUnverified)?;
    Ok(())
}

pub(crate) fn drain(base: &OwnedFd, db: &mut Connection) -> Result<()> {
    for row in pending(db, None)? {
        if cleanup_manifest(base, &row.proof).is_ok() {
            acknowledge(db, &row)?;
            sync_namespace(base)?;
        }
    }
    Ok(())
}

impl OperationService {
    /// Read small receipts under the mutex, hash/remove the exact sealed file
    /// outside it, then durably acknowledge. Failed cleanup remains retryable.
    pub(crate) fn cleanup_superseded_retirements(&self, id: Option<OperationId>) -> Result<()> {
        let (base, rows) = {
            let store = self.lock()?;
            if store.schema_version < 19 {
                return Ok(());
            }
            (
                rustix::io::dup(&store._directory)?,
                pending(&store.connection, id)?,
            )
        };
        for row in rows {
            if cleanup_manifest(&base, &row.proof).is_ok() {
                let mut store = self.lock()?;
                acknowledge(&mut store.connection, &row)?;
                sync_namespace(&store._directory)?;
            }
        }
        Ok(())
    }
}
