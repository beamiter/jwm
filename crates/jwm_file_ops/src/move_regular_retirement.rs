//! Immutable evidence admitting exactly one regular source unlink.
use crate::{
    Error, OperationKind, OperationRecord, OperationState, Result, decode_identity,
    encode_identity,
    reversal::{decode_namespace_observation, encode_namespace_observation},
};
use jwm_file_core::RegularRetirementEvidence;
use rusqlite::{Connection, OptionalExtension, params};

fn validate(record: &OperationRecord, evidence: &RegularRetirementEvidence) -> Result<()> {
    evidence.validate()?;
    let [source] = record.intent.sources.as_slice() else {
        return Err(Error::InvalidIntent);
    };
    let target = record
        .intent
        .destination
        .as_ref()
        .ok_or(Error::InvalidIntent)?;
    let staging = record.copy_staging.as_ref().ok_or(Error::InvalidIntent)?;
    let regular = record.move_regular.ok_or(Error::InvalidIntent)?;
    let hold = record
        .mutation_progress
        .move_retirement
        .as_ref()
        .ok_or(Error::InvalidIntent)?;
    let binding = record
        .mutation_progress
        .move_hold_binding
        .ok_or(Error::InvalidIntent)?;
    if record.intent.kind != OperationKind::Move
        || record.tree_copy.is_some()
        || record.move_tree.is_some()
        || record.lease_identity.is_none()
        || record.reversal_link.is_some()
        || !matches!(
            record.state,
            OperationState::Committing | OperationState::NeedsRecovery | OperationState::Completed
        )
        || evidence.source != staging.stage.source
        || evidence.source.metadata.file != source.identity
        || hold.identity != source.identity
        || regular.destination != Some(evidence.output)
        || evidence.original_parent != staging.source_parent
        || binding.original_parent != staging.source_parent
        || evidence.hold_parent != binding.hold_parent
        || evidence.destination_parent != target.directory.identity
        || evidence.output.metadata.file != staging.stage.payload_identity
    {
        return Err(Error::InvalidIntent);
    }
    Ok(())
}
pub(crate) fn save(
    db: &Connection,
    record: &OperationRecord,
    evidence: RegularRetirementEvidence,
    generation: Option<u32>,
) -> Result<()> {
    validate(record, &evidence)?;
    let stage = record.copy_staging.as_ref().ok_or(Error::InvalidIntent)?;
    let regular = record.move_regular.ok_or(Error::InvalidIntent)?;
    if regular.source_retired || stage.generation != generation.unwrap_or(0) {
        return Err(Error::StaleRevision);
    }
    if let Some(previous) = record.regular_retirement {
        return if previous == evidence {
            Ok(())
        } else {
            Err(Error::InvalidTransition)
        };
    }
    db.execute("INSERT INTO move_regular_retirement(operation_id,gate_revision,generation,source,held,output,original_parent,hold_parent,destination_parent,content) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",params![record.id.0,regular.gate_revision,stage.generation,encode_namespace_observation(evidence.source).as_slice(),encode_namespace_observation(evidence.held).as_slice(),encode_namespace_observation(evidence.output).as_slice(),encode_identity(evidence.original_parent).as_slice(),encode_identity(evidence.hold_parent).as_slice(),encode_identity(evidence.destination_parent).as_slice(),evidence.content.as_slice()])?;
    Ok(())
}
pub(crate) fn read(
    db: &Connection,
    record: &OperationRecord,
) -> Result<Option<RegularRetirementEvidence>> {
    let row=db.query_row("SELECT gate_revision,generation,source,held,output,original_parent,hold_parent,destination_parent,content FROM move_regular_retirement WHERE operation_id=?1",[record.id.0],|row|Ok((row.get::<_,u32>(0)?,row.get::<_,u32>(1)?,RegularRetirementEvidence {
        source:decode_namespace_observation(&row.get::<_,Vec<u8>>(2)?)?,held:decode_namespace_observation(&row.get::<_,Vec<u8>>(3)?)?,output:decode_namespace_observation(&row.get::<_,Vec<u8>>(4)?)?,
        original_parent:decode_identity(&row.get::<_,Vec<u8>>(5)?)?,hold_parent:decode_identity(&row.get::<_,Vec<u8>>(6)?)?,destination_parent:decode_identity(&row.get::<_,Vec<u8>>(7)?)?,
        content:row.get::<_,Vec<u8>>(8)?.try_into().map_err(|_|rusqlite::Error::InvalidQuery)?,
    }))).optional()?;
    let Some((gate, generation, evidence)) = row else {
        return Ok(None);
    };
    validate(record, &evidence)?;
    if record
        .move_regular
        .is_none_or(|proof| proof.gate_revision != gate)
        || record
            .copy_staging
            .as_ref()
            .is_none_or(|stage| generation > stage.generation)
    {
        return Err(Error::InvalidIntent);
    }
    Ok(Some(evidence))
}
