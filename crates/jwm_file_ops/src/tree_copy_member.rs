//! The one active regular member of a resumable directory copy.
use crate::{
    Error, OperationId, Result,
    copy_sync::validate_regular_output,
    decode_identity, encode_identity,
    reversal::{decode_namespace_observation, encode_namespace_observation},
    valid_leaf,
};
use jwm_file_core::{
    FileIdentity, RegularCopyCheckpoint, TreeCopyRegularStage, TreeCopyStageCheckpoint,
};
use rusqlite::{Connection, Error as SqlError, OptionalExtension, params};
use rustix::fs::FileType;
use std::{
    ffi::OsString,
    os::unix::ffi::{OsStrExt, OsStringExt},
};

pub(super) fn validate(tree: &TreeCopyStageCheckpoint, source_root: FileIdentity) -> Result<()> {
    let Some(member) = &tree.member_regular else {
        return Ok(());
    };
    let stage = &member.stage;
    let reserved = [
        tree.wrapper_identity,
        tree.tree_identity,
        tree.work_identity,
    ];
    if tree.candidate.is_some()
        || tree.completed >= tree.entries
        || !valid_leaf(&stage.staging_name)
        || !stage
            .staging_name
            .as_bytes()
            .starts_with(b".jwm-files-part-")
        || member.source_parent.device != source_root.device
        || stage.source.metadata.file.device != source_root.device
        || stage.source.metadata.file == source_root
        || stage.source.metadata.file == member.source_parent
        || FileType::from_raw_mode(stage.source.mode) != FileType::RegularFile
        || stage.source.links == 0
        || stage.source.metadata.mtime_nanos >= 1_000_000_000
        || stage.source.metadata.ctime_nanos >= 1_000_000_000
        || stage.staging_identity.device != tree.work_identity.device
        || stage.payload_identity.device != tree.work_identity.device
        || stage.staging_identity == stage.payload_identity
        || stage.payload_identity == stage.source.metadata.file
        || reserved.contains(&stage.staging_identity)
        || reserved.contains(&stage.payload_identity)
        || stage.synced_bytes > stage.source.metadata.size
        || i64::try_from(stage.source.metadata.size).is_err()
        || (member.gate && stage.synced_bytes != stage.source.metadata.size)
    {
        return Err(Error::InvalidIntent);
    }
    if let Some(witness) = member.synced {
        if !member.gate {
            return Err(Error::InvalidIntent);
        }
        validate_regular_output(stage, witness)?;
    }
    Ok(())
}

pub(super) fn read(
    db: &Connection,
    id: OperationId,
    completed: u32,
) -> Result<Option<TreeCopyRegularStage>> {
    Ok(db.query_row(
        "SELECT member_index,source_parent,staging_name,staging_identity,payload_identity,source_observation,
                synced_bytes,gate,synced FROM tree_copy_member_stage WHERE operation_id=?1",
        [id.0], |row| {
            if row.get::<_,u32>(0)? != completed { return Err(SqlError::InvalidQuery); }
            Ok(TreeCopyRegularStage {
                source_parent: decode_identity(&row.get::<_,Vec<u8>>(1)?)?,
                stage: RegularCopyCheckpoint {
                    staging_name: OsString::from_vec(row.get(2)?),
                    staging_identity: decode_identity(&row.get::<_,Vec<u8>>(3)?)?,
                    payload_identity: decode_identity(&row.get::<_,Vec<u8>>(4)?)?,
                    source: decode_namespace_observation(&row.get::<_,Vec<u8>>(5)?)?,
                    synced_bytes: u64::try_from(row.get::<_,i64>(6)?).map_err(|_| SqlError::InvalidQuery)?,
                },
                gate: row.get(7)?,
                synced: row.get::<_,Option<Vec<u8>>>(8)?
                    .map(|bytes| decode_namespace_observation(&bytes)).transpose()?,
            })
        },
    ).optional()?)
}

pub(super) fn validate_update(
    previous: &TreeCopyStageCheckpoint,
    next: &TreeCopyStageCheckpoint,
) -> Result<()> {
    if previous.member_regular.is_none() && next.member_regular.is_none() {
        return Ok(());
    }
    if previous.completed != next.completed
        || previous.prefix_digest != next.prefix_digest
        || previous.candidate.is_some()
    {
        return Err(Error::InvalidTransition);
    }
    let legal = match (&previous.member_regular, &next.member_regular) {
        (None, Some(member)) => {
            member.stage.synced_bytes == 0 && !member.gate && member.synced.is_none()
        }
        (Some(before), Some(after)) => {
            let mut expected = before.stage.clone();
            expected.synced_bytes = after.stage.synced_bytes;
            before.source_parent == after.source_parent
                && expected == after.stage
                && if before.gate {
                    after.gate
                        && before.stage.synced_bytes == after.stage.synced_bytes
                        && before
                            .synced
                            .is_none_or(|witness| after.synced == Some(witness))
                } else if after.gate {
                    before.stage.synced_bytes == before.stage.source.metadata.size
                        && before.stage.synced_bytes == after.stage.synced_bytes
                        && after.synced.is_none()
                } else {
                    after.stage.synced_bytes >= before.stage.synced_bytes && after.synced.is_none()
                }
        }
        (Some(member), None) => {
            member.synced.is_some() && next.candidate == Some(member.stage.payload_identity)
        }
        (None, None) => true,
    };
    if !legal {
        return Err(Error::InvalidTransition);
    }
    Ok(())
}

pub(super) fn save(db: &Connection, id: OperationId, next: &TreeCopyStageCheckpoint) -> Result<()> {
    let Some(member) = &next.member_regular else {
        db.execute(
            "DELETE FROM tree_copy_member_stage WHERE operation_id=?1",
            [id.0],
        )?;
        return Ok(());
    };
    let stage = &member.stage;
    let synced_bytes = i64::try_from(stage.synced_bytes).map_err(|_| Error::InvalidIntent)?;
    if member
        .synced
        .is_some_and(|output| output.uid != rustix::process::geteuid().as_raw())
    {
        return Err(Error::InvalidIntent);
    }
    let synced = member.synced.map(encode_namespace_observation);
    db.execute(
        "INSERT INTO tree_copy_member_stage(operation_id,member_index,source_parent,staging_name,staging_identity,
         payload_identity,source_observation,synced_bytes,gate,synced) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
         ON CONFLICT(operation_id) DO UPDATE SET synced_bytes=excluded.synced_bytes,gate=excluded.gate,synced=excluded.synced",
        params![id.0, next.completed, encode_identity(member.source_parent).as_slice(), stage.staging_name.as_bytes(),
            encode_identity(stage.staging_identity).as_slice(), encode_identity(stage.payload_identity).as_slice(),
            encode_namespace_observation(stage.source).as_slice(), synced_bytes, member.gate,
            synced.as_ref().map(|bytes| bytes.as_slice())],
    )?;
    Ok(())
}
