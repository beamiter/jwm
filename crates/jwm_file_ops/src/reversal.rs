//! Explicit, durable Undo/Redo lineage for verified namespace operations.
use crate::{
    EffectState, Error, MutationAdmissionError, MutationEffect, MutationExecution, NamespaceOutput,
    NamespaceReversalEvidence, OperationId, OperationIntent, OperationKind, OperationRecord,
    OperationService, OperationState, RETAINABLE_TERMINAL, Result, ReversalDirection, ReversalLink,
    decode_identity, decode_observation, encode_observation, read_record,
};
use jwm_file_core::{
    CopyUndoProof, FileIdentity, NamespaceObservation, NamespaceReversalOutcome,
    NamespaceReversalRequest, reverse_copy_namespace_checkpointed, reverse_namespace_checkpointed,
    validate_namespace_reversal,
};
use rusqlite::{Connection, OptionalExtension, params};
use rustix::fs::FileType;
use std::{io, path::Path};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreparedReversal {
    link: ReversalLink,
    root_revision: u32,
    previous_revision: u32,
    root_key: [u8; 16],
    lease_identity: FileIdentity,
    kind: OperationKind,
    request: NamespaceReversalRequest,
    copy: Option<CopyUndoProof>,
    pub(super) recent: Option<crate::recent_reversal::RecentSeal>,
}

impl PreparedReversal {
    pub fn id(&self) -> OperationId {
        self.link.root
    }

    pub fn direction(&self) -> ReversalDirection {
        self.link.direction
    }

    pub fn is_regular_copy(&self) -> bool {
        self.copy.is_some()
    }

    pub fn from(&self) -> &Path {
        &self.request.source
    }

    pub fn to(&self) -> &Path {
        &self.request.destination
    }

    pub(super) fn previous(&self) -> OperationId {
        self.link.previous
    }
    pub(super) fn matches_intent(&self, intent: &OperationIntent, link: ReversalLink) -> bool {
        self.link == link && self.intent() == *intent
    }

    pub(super) fn root_lease(&self) -> ([u8; 16], FileIdentity) {
        (self.root_key, self.lease_identity)
    }

    pub(super) fn publication_output(&self) -> NamespaceOutput {
        NamespaceOutput {
            name: self
                .to()
                .file_name()
                .expect("validated reversal target")
                .into(),
            identity: self.request.expected.metadata.file,
        }
    }

    pub(super) fn matches_synced(&self, proof: NamespaceReversalEvidence) -> bool {
        let mut expected = self.request.expected;
        // A successful rename changes ctime, while the core checks the remaining
        // metadata under the same inode pin through both namespace syncs.
        expected.metadata.ctime_seconds = proof.output.metadata.ctime_seconds;
        expected.metadata.ctime_nanos = proof.output.metadata.ctime_nanos;
        proof.original_parent == self.request.source_parent && expected == proof.output
    }

    fn intent(&self) -> OperationIntent {
        use crate::{Destination, FileReference};
        let target = &self.request.destination;
        OperationIntent {
            kind: self.kind,
            sources: vec![FileReference {
                path: self.request.source.clone(),
                identity: self.request.expected.metadata.file,
            }],
            destination: Some(Destination {
                directory: FileReference {
                    path: target
                        .parent()
                        .expect("validated reversal target")
                        .to_path_buf(),
                    identity: self.request.destination_parent,
                },
                name: target.file_name().map(ToOwned::to_owned),
            }),
        }
    }
}

#[derive(Debug)]
pub enum ReversalApplied {
    Undone,
    Redone,
    NeedsReview(String),
}

pub(super) fn validate_proof(
    operation: &OperationRecord,
    proof: &NamespaceReversalEvidence,
    output: Option<&NamespaceOutput>,
) -> Result<()> {
    let [source] = operation.intent.sources.as_slice() else {
        return Err(Error::InvalidIntent);
    };
    let output = output.ok_or(Error::InvalidIntent)?;
    let target = operation
        .intent
        .destination
        .as_ref()
        .ok_or(Error::InvalidIntent)?;
    let name = target.name.as_ref().ok_or(Error::InvalidIntent)?;
    let witness = proof.output;
    if !matches!(
        operation.intent.kind,
        OperationKind::Rename | OperationKind::Move
    ) || operation.lease_identity.is_none()
        || operation.recovery_resolution.is_some()
        || operation
            .mutation_progress
            .move_destination_synced
            .is_some()
        || witness.metadata.file != source.identity
        || proof.original_parent.device != source.identity.device
        || target.directory.identity.device != source.identity.device
        || source.path.parent().is_none()
        || source.path == target.directory.path.join(name)
        || witness.metadata.mtime_nanos >= 1_000_000_000
        || witness.metadata.ctime_nanos >= 1_000_000_000
        || witness.links == 0
        || !matches!(
            FileType::from_raw_mode(witness.mode),
            FileType::RegularFile | FileType::Directory | FileType::Symlink
        )
        || output.name != *name
        || output.identity != witness.metadata.file
        || (operation.intent.kind == OperationKind::Rename
            && (source.path.parent() != Some(target.directory.path.as_path())
                || proof.original_parent != target.directory.identity))
    {
        return Err(Error::InvalidIntent);
    }
    Ok(())
}

pub(super) fn encode_namespace_observation(observation: NamespaceObservation) -> [u8; 76] {
    let mut bytes = [0; 76];
    bytes[..56].copy_from_slice(&encode_observation(observation.metadata));
    bytes[56..60].copy_from_slice(&observation.mode.to_le_bytes());
    bytes[60..64].copy_from_slice(&observation.uid.to_le_bytes());
    bytes[64..68].copy_from_slice(&observation.gid.to_le_bytes());
    bytes[68..].copy_from_slice(&observation.links.to_le_bytes());
    bytes
}

pub(super) fn decode_namespace_observation(bytes: &[u8]) -> rusqlite::Result<NamespaceObservation> {
    let bytes: &[u8; 76] = bytes
        .try_into()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(NamespaceObservation {
        metadata: decode_observation(&bytes[..56])?,
        mode: u32::from_le_bytes(bytes[56..60].try_into().unwrap()),
        uid: u32::from_le_bytes(bytes[60..64].try_into().unwrap()),
        gid: u32::from_le_bytes(bytes[64..68].try_into().unwrap()),
        links: u64::from_le_bytes(bytes[68..].try_into().unwrap()),
    })
}

pub(super) fn read_reversal(
    db: &Connection,
    operation: &mut OperationRecord,
    version: i64,
) -> Result<()> {
    let mut evidence = db.query_row(
        "SELECT original_parent,observation FROM namespace_reversal_proof WHERE operation_id=?1",
        [operation.id.0],
        |row| Ok(NamespaceReversalEvidence {
            original_parent: decode_identity(&row.get::<_,Vec<u8>>(0)?)?,
            output: decode_namespace_observation(&row.get::<_,Vec<u8>>(1)?)?,
        }),
    ).optional()?;
    let sql = if version >= 7 {
        "SELECT root_id,previous_id,direction,publication_required,original_parent,observation
         FROM namespace_reversal_link LEFT JOIN namespace_reversal_sync USING(operation_id)
         WHERE namespace_reversal_link.operation_id=?1"
    } else {
        "SELECT root_id,previous_id,direction,0,NULL,NULL
         FROM namespace_reversal_link WHERE operation_id=?1"
    };
    if let Some((link, required, synced)) = db
        .query_row(sql, [operation.id.0], |row| {
            let synced = match (
                row.get::<_, Option<Vec<u8>>>(4)?,
                row.get::<_, Option<Vec<u8>>>(5)?,
            ) {
                (Some(parent), Some(observation)) => Some(NamespaceReversalEvidence {
                    original_parent: decode_identity(&parent)?,
                    output: decode_namespace_observation(&observation)?,
                }),
                (None, None) => None,
                _ => return Err(rusqlite::Error::InvalidQuery),
            };
            Ok((
                ReversalLink {
                    root: OperationId(row.get(0)?),
                    previous: OperationId(row.get(1)?),
                    direction: crate::value(
                        row.get(2)?,
                        &[ReversalDirection::Undo, ReversalDirection::Redo],
                    )?,
                },
                row.get::<_, bool>(3)?,
                synced,
            ))
        })
        .optional()?
    {
        if required {
            if evidence.is_some() {
                return Err(Error::InvalidIntent);
            }
            if operation.state == OperationState::Completed {
                // A completed child advances its lineage using the already
                // durable synced witness.
                evidence = synced;
            }
        }
        if !matches!(
            operation.intent.kind,
            OperationKind::Rename | OperationKind::Move
        ) || (operation.state == OperationState::Completed && evidence.is_none())
        {
            return Err(Error::InvalidIntent);
        }
        if let Some(proof) = &synced {
            if !required
                || !matches!(
                    operation.state,
                    OperationState::Committing
                        | OperationState::NeedsRecovery
                        | OperationState::Completed
                )
                || operation.mutation_progress.publication_attempts != 1
            {
                return Err(Error::InvalidIntent);
            }
            validate_proof(
                operation,
                proof,
                operation.mutation_progress.publication_candidate.as_ref(),
            )?;
        }
        operation.reversal_link = Some(link);
        operation.reversal_checkpoint_required = required;
        operation.reversal_synced = synced;
    }
    if let Some(proof) = &evidence {
        if operation.state != OperationState::Completed
            || operation.effect != EffectState::Confirmed
        {
            return Err(Error::InvalidIntent);
        }
        validate_proof(operation, proof, operation.namespace_output.as_ref())?;
    }
    operation.reversal_evidence = evidence;
    Ok(())
}

pub(super) fn candidate(
    db: &Connection,
    version: i64,
    id: OperationId,
    recovering: Option<OperationId>,
) -> Result<Option<PreparedReversal>> {
    let Some(root) = read_record(db, id, version)? else {
        return Ok(None);
    };
    if version >= 22 {
        let attached: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM rename_batch_members WHERE operation_id=?1)",
            [id.0],
            |r| r.get(0),
        )?;
        let prior_lineage: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM namespace_reversal_link WHERE root_id=?1)",
            [id.0],
            |r| r.get(0),
        )?;
        if attached && !prior_lineage {
            return Ok(None);
        }
    }
    let Some(lease_identity) = root.lease_identity else {
        return Ok(None);
    };
    if root.reversal_link.is_some()
        || root.state != OperationState::Completed
        || root.effect != EffectState::Confirmed
    {
        return Ok(None);
    }
    let copy = crate::copy_undo::read(db, version, &root)?;
    let (original, original_parent, first_output, kind) = if let Some(proof) = &copy {
        let (slot, vault) = crate::copy_undo::endpoint(&root, proof);
        // A copy's reversal moves only its published output. Its input may be
        // on another device or may no longer exist.
        (slot, vault, proof.output, OperationKind::Move)
    } else if let Some(proof) = root.reversal_evidence {
        (
            root.intent.sources[0].path.clone(),
            proof.original_parent,
            proof.output,
            root.intent.kind,
        )
    } else {
        return Ok(None);
    };
    let pending: bool = db.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM operations JOIN namespace_reversal_link
             ON operations.id=namespace_reversal_link.operation_id
             WHERE root_id=?1 AND operations.id!=?2 AND NOT {RETAINABLE_TERMINAL})"
        ),
        [id.0, recovering.map_or(0, |child| child.0)],
        |row| row.get(0),
    )?;
    if pending {
        return Ok(None);
    }
    let last_id = db
        .query_row(
            "SELECT operations.id FROM operations JOIN namespace_reversal_link
         ON operations.id=namespace_reversal_link.operation_id
         WHERE root_id=?1 AND state=4 AND effect=2
         ORDER BY operations.id DESC LIMIT 1",
            [id.0],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    let latest = last_id
        .map(|value| read_record(db, OperationId(value), version))
        .transpose()?
        .flatten();
    let (previous, previous_revision, direction, expected) = if let Some(latest) = latest {
        let latest_link = latest.reversal_link.ok_or(Error::InvalidIntent)?;
        let latest_proof = latest.reversal_evidence.ok_or(Error::InvalidIntent)?;
        if latest.intent.kind != kind
            || latest_proof.output.metadata.file != first_output.metadata.file
        {
            return Err(Error::InvalidIntent);
        }
        let direction = match latest_link.direction {
            ReversalDirection::Undo => ReversalDirection::Redo,
            ReversalDirection::Redo => ReversalDirection::Undo,
        };
        (latest.id, latest.revision, direction, latest_proof.output)
    } else {
        (id, root.revision, ReversalDirection::Undo, first_output)
    };
    let target = root
        .intent
        .destination
        .as_ref()
        .ok_or(Error::InvalidIntent)?;
    let name = target.name.as_ref().ok_or(Error::InvalidIntent)?;
    let published = target.directory.path.join(name);
    let (source, source_parent, destination, destination_parent) = match direction {
        ReversalDirection::Undo => (
            published,
            target.directory.identity,
            original,
            original_parent,
        ),
        ReversalDirection::Redo => (
            original,
            original_parent,
            published,
            target.directory.identity,
        ),
    };
    Ok(Some(PreparedReversal {
        link: ReversalLink {
            root: id,
            previous,
            direction,
        },
        root_revision: root.revision,
        previous_revision,
        root_key: root.request_key,
        lease_identity,
        kind,
        copy,
        recent: None,
        request: NamespaceReversalRequest {
            source,
            source_parent,
            destination,
            destination_parent,
            expected,
        },
    }))
}

pub(super) fn validate_new_link(
    db: &Connection,
    version: i64,
    intent: &OperationIntent,
    link: ReversalLink,
) -> Result<()> {
    let plan = candidate(db, version, link.root, None)?.ok_or(Error::StaleRevision)?;
    if plan.link != link || &plan.intent() != intent {
        return Err(Error::StaleRevision);
    }
    Ok(())
}

pub(super) fn interrupted_reversal_plan(
    db: &Connection,
    version: i64,
    child: &OperationRecord,
) -> Result<Option<PreparedReversal>> {
    let Some(link) = child
        .reversal_link
        .filter(|_| child.reversal_checkpoint_required)
    else {
        return Ok(None);
    };
    let pending = match child.state {
        OperationState::Created | OperationState::Prepared | OperationState::Running => {
            child.effect == EffectState::NoChange
        }
        OperationState::Committing | OperationState::NeedsRecovery => {
            child.effect == EffectState::Uncertain
        }
        _ => false,
    };
    if child.lease_identity.is_none() || !pending {
        return Ok(None);
    }
    let Some(plan) = candidate(db, version, link.root, Some(child.id))? else {
        return Ok(None);
    };
    if link != plan.link
        || child.intent != plan.intent()
        || crate::lease::same_stripe(plan.root_key, child.request_key)
    {
        return Ok(None);
    }
    Ok(Some(plan))
}

pub(super) fn record_reversal_sync(
    db: &Connection,
    version: i64,
    child: &OperationRecord,
    proof: NamespaceReversalEvidence,
) -> Result<()> {
    let plan = interrupted_reversal_plan(db, version, child)?.ok_or(Error::InvalidTransition)?;
    let output = plan.publication_output();
    let progress = &child.mutation_progress;
    if child.reversal_synced.is_some()
        || progress.publication_attempts != 1
        || progress.publication_candidate.as_ref() != Some(&output)
    {
        return Err(Error::InvalidTransition);
    }
    if !plan.matches_synced(proof) {
        return Err(Error::InvalidIntent);
    }
    validate_proof(child, &proof, Some(&output))?;
    db.execute(
        "INSERT INTO namespace_reversal_sync(operation_id,original_parent,observation)
         VALUES(?1,?2,?3)",
        params![
            child.id.0,
            crate::encode_identity(proof.original_parent).as_slice(),
            encode_namespace_observation(proof.output).as_slice()
        ],
    )?;
    Ok(())
}

impl OperationService {
    pub fn prepare_reversal(&self, id: OperationId) -> Result<Option<PreparedReversal>> {
        let store = self.lock()?;
        let snapshot = store.connection.unchecked_transaction()?;
        let Some(plan) = candidate(&snapshot, store.schema_version, id, None)? else {
            return Ok(None);
        };
        match store.acquire_mutation_lease(plan.root_key, false) {
            Ok(lease) if lease.identity() == plan.lease_identity => {}
            Ok(_) => return Ok(None),
            Err(Error::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::NotFound
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        }
        // This is metadata-only; an unavailable volume must not delay a history page.
        Ok(Some(plan))
    }

    pub fn apply_reversal(&self, approved: PreparedReversal) -> Result<ReversalApplied> {
        let copy = approved.copy;
        self.apply_reversal_with(approved, |request, checkpoint| match &copy {
            Some(proof) => reverse_copy_namespace_checkpointed(request, proof, checkpoint),
            None => reverse_namespace_checkpointed(request, checkpoint),
        })
    }

    pub(super) fn apply_reversal_with(
        &self,
        approved: PreparedReversal,
        reverse: impl FnOnce(
            &NamespaceReversalRequest,
            &dyn Fn() -> io::Result<()>,
        ) -> io::Result<NamespaceReversalOutcome>,
    ) -> Result<ReversalApplied> {
        let _root_lease = {
            let store = self.lock()?;
            store.writable()?;
            let lease = store.acquire_mutation_lease(approved.root_key, false)?;
            let snapshot = store.connection.unchecked_transaction()?;
            if lease.identity() != approved.lease_identity
                || !crate::recent_reversal::matches_plan(
                    &snapshot,
                    store.schema_version,
                    &approved,
                )?
            {
                return Err(Error::StaleRevision);
            }
            lease
        };
        validate_namespace_reversal(&approved.request)?;
        let intent = approved.intent();
        let output = approved.publication_output();
        let mut key = self.issue_request_key()?;
        while crate::lease::same_stripe(approved.root_key, key.to_bytes()) {
            key = self.issue_request_key()?;
        }
        let journaled = self
            .execute_mutation_scoped(
                key,
                intent,
                "用户确认了历史记录中的反向操作。",
                Some(approved.link),
                true,
                approved.recent.clone(),
                |checkpoint| {
                    use crate::MutationCheckpoint;
                    let value = reverse(&approved.request, &|| {
                        checkpoint(MutationCheckpoint::PublicationCandidate(output.clone()))
                    });
                    let (effect, detail, output, proof) = match &value {
                        Ok(NamespaceReversalOutcome::Confirmed(observation)) => {
                            let proof = NamespaceReversalEvidence {
                                original_parent: approved.request.source_parent,
                                output: *observation,
                            };
                            match checkpoint(MutationCheckpoint::ReversalDestinationSynced(proof)) {
                                Ok(()) => (
                                    MutationEffect::Completed,
                                    "反向操作已验证并同步。".to_owned(),
                                    Some(output),
                                    Some(proof),
                                ),
                                Err(error) => (
                                    MutationEffect::NeedsReview,
                                    format!("反向操作已同步，日志检查点未确认：{error}"),
                                    None,
                                    None,
                                ),
                            }
                        }
                        Ok(
                            NamespaceReversalOutcome::AppliedUnverified(error)
                            | NamespaceReversalOutcome::PublicationUnconfirmed(error),
                        ) => (
                            MutationEffect::NeedsReview,
                            format!("反向操作结果需要核对：{error}"),
                            None,
                            None,
                        ),
                        Err(error) => (MutationEffect::Unchanged, error.to_string(), None, None),
                    };
                    (
                        MutationExecution {
                            value,
                            effect,
                            detail,
                        },
                        output,
                        proof,
                    )
                },
            )
            .map_err(|error| match error {
                MutationAdmissionError::Store(error) => error,
                MutationAdmissionError::Known(_) | MutationAdmissionError::Archived(_) => {
                    Error::RequestKeyConflict
                }
            })?;
        if let Some(error) = journaled.record_error {
            return Ok(ReversalApplied::NeedsReview(format!(
                "反向操作的最终记录未确认：{error}"
            )));
        }
        journaled.execution.value?;
        if journaled.execution.effect == MutationEffect::NeedsReview {
            return Ok(ReversalApplied::NeedsReview(journaled.execution.detail));
        }
        Ok(match approved.direction() {
            ReversalDirection::Undo => ReversalApplied::Undone,
            ReversalDirection::Redo => ReversalApplied::Redone,
        })
    }
}
