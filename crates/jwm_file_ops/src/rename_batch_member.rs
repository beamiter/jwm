//! Publication protocol for a newly admitted member of a durable rename batch.
use crate::{
    EffectState, Error, NamespaceOutput, NamespaceReversalEvidence, OperationId, OperationKind,
    OperationRecord, OperationState, Result, Transition, decode_identity, encode_identity,
    read_record,
    reversal::{decode_namespace_observation, encode_namespace_observation, validate_proof},
};
use rusqlite::{Connection, OptionalExtension, params};
use std::{ffi::OsString, os::unix::ffi::OsStringExt};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Context {
    pub(super) root: OperationRecord,
    pub(super) record: OperationRecord,
    pub(super) ordinal: usize,
    pub(super) output: NamespaceOutput,
    pub(super) synced: Option<NamespaceReversalEvidence>,
}

pub(super) fn context(
    db: &Connection,
    version: i64,
    record: &OperationRecord,
) -> Result<Option<Context>> {
    if version < 23 || record.intent.kind != OperationKind::Rename {
        return Ok(None);
    }
    let Some((root, ordinal, requested, parent, observation)) = db
        .query_row(
            "SELECT m.root_id,m.ordinal,m.target,p.synced_parent,p.synced_observation
             FROM rename_batch_member_protocol p LEFT JOIN rename_batch_members m
             USING (operation_id) WHERE p.operation_id=?1",
            [record.id.0],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, Option<Vec<u8>>>(3)?,
                    row.get::<_, Option<Vec<u8>>>(4)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let root = read_record(db, OperationId(root), version)?.ok_or(Error::InvalidIntent)?;
    let ordinal = usize::try_from(ordinal).map_err(|_| Error::InvalidIntent)?;
    let output = planned_output(record)?;
    let destination = record
        .intent
        .destination
        .as_ref()
        .ok_or(Error::InvalidIntent)?;
    let root_destination = root
        .intent
        .destination
        .as_ref()
        .ok_or(Error::InvalidIntent)?;
    let root_lease = root.lease_identity.ok_or(Error::InvalidIntent)?;
    let member_lease = record.lease_identity.ok_or(Error::InvalidIntent)?;
    if root.intent.kind != OperationKind::BatchRename
        || !matches!(
            root.state,
            OperationState::Committing | OperationState::NeedsRecovery
        )
        || root.effect != EffectState::Uncertain
        || record.reversal_link.is_some()
        || root_lease == member_lease
        || crate::lease::same_stripe(root.request_key, record.request_key)
        || root.intent.sources.get(ordinal) != record.intent.sources.first()
        || root_destination.directory != destination.directory
        || root_destination.name.is_some()
        || OsString::from_vec(requested) != output.name
    {
        return Err(Error::InvalidIntent);
    }
    let synced = match (parent, observation) {
        (None, None) => None,
        (Some(parent), Some(observation)) => {
            if !has_exact_candidate(record, &output) {
                return Err(Error::InvalidIntent);
            }
            let proof = NamespaceReversalEvidence {
                original_parent: decode_identity(&parent)?,
                output: decode_namespace_observation(&observation)?,
            };
            validate_proof(record, &proof, Some(&output))?;
            Some(proof)
        }
        _ => return Err(Error::InvalidIntent),
    };
    Ok(Some(Context {
        root,
        record: record.clone(),
        ordinal,
        output,
        synced,
    }))
}

pub(super) fn planned_output(record: &OperationRecord) -> Result<NamespaceOutput> {
    let [source] = record.intent.sources.as_slice() else {
        return Err(Error::InvalidIntent);
    };
    let name = record
        .intent
        .destination
        .as_ref()
        .and_then(|destination| destination.name.clone())
        .ok_or(Error::InvalidIntent)?;
    Ok(NamespaceOutput {
        name,
        identity: source.identity,
    })
}

fn has_exact_candidate(record: &OperationRecord, output: &NamespaceOutput) -> bool {
    let progress = &record.mutation_progress;
    progress.publication_attempts == 1
        && progress.publication_candidate.as_ref() == Some(output)
        && progress
            .gate_revision
            .is_some_and(|revision| revision <= record.revision)
}

pub(super) fn record_sync(
    db: &Connection,
    version: i64,
    record: &OperationRecord,
    proof: NamespaceReversalEvidence,
) -> Result<()> {
    let context = context(db, version, record)?.ok_or(Error::InvalidTransition)?;
    if context.synced.is_some()
        || record.state != OperationState::Committing
        || record.effect != EffectState::Uncertain
        || !has_exact_candidate(record, &context.output)
        || record.mutation_progress.gate_revision != Some(record.revision)
        || record.namespace_output.is_some()
        || record.reversal_evidence.is_some()
    {
        return Err(Error::InvalidTransition);
    }
    validate_proof(record, &proof, Some(&context.output))?;
    match db.execute(
        "UPDATE rename_batch_member_protocol SET synced_parent=?2,synced_observation=?3
         WHERE operation_id=?1 AND synced_parent IS NULL AND synced_observation IS NULL",
        params![
            record.id.0,
            encode_identity(proof.original_parent).as_slice(),
            encode_namespace_observation(proof.output).as_slice()
        ],
    )? {
        1 => Ok(()),
        _ => Err(Error::StaleRevision),
    }
}

pub(super) fn validate_terminal(
    db: &Connection,
    version: i64,
    current: &OperationRecord,
    change: &Transition,
    output: Option<&NamespaceOutput>,
    witness: Option<NamespaceReversalEvidence>,
) -> Result<()> {
    if !change.state.is_terminal() {
        return Ok(());
    }
    let Some(context) = context(db, version, current)? else {
        return Ok(());
    };
    if change.state == OperationState::Completed {
        if context.synced.is_none() || context.synced != witness || output != Some(&context.output)
        {
            return Err(Error::InvalidTransition);
        }
    } else if context.synced.is_some() {
        return Err(Error::InvalidTransition);
    }
    Ok(())
}
