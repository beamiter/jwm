//! Explicit batch reversal using only the confirmed members of a durable batch.
use crate::{
    EffectState, Error, FileReference, MutationEffect, MutationExecution, NamespaceOutput,
    NamespaceReversalEvidence, OperationId, OperationIntent, OperationKind, OperationRecord,
    OperationService, OperationState, Result, ReversalDirection,
    lease::MutationLease,
    rename_batch_group::{RenameBatchMember, read_review},
};
use jwm_file_core::{
    NamespaceObservation, NamespaceReversalOutcome, NamespaceReversalRequest, reverse_namespace,
};
use rusqlite::{Connection, TransactionBehavior};
use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchReversalStep {
    pub from: PathBuf,
    pub to: PathBuf,
    ordinal: usize,
    expected: NamespaceObservation,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreparedBatchReversal {
    root: OperationRecord,
    parent: FileReference,
    last_attempt: Option<OperationId>,
    generation: u32,
    direction: ReversalDirection,
    live: Vec<(PathBuf, NamespaceObservation)>,
    steps: Vec<BatchReversalStep>,
}

impl PreparedBatchReversal {
    pub fn root_id(&self) -> OperationId {
        self.root.id
    }
    pub fn generation(&self) -> u32 {
        self.generation
    }
    pub fn direction(&self) -> ReversalDirection {
        self.direction
    }
    pub fn steps(&self) -> &[BatchReversalStep] {
        &self.steps
    }
    pub(super) fn root_key(&self) -> [u8; 16] {
        self.root.request_key
    }
}

#[derive(Debug)]
pub enum BatchReversalApplied {
    Undone,
    Redone,
    NeedsReview(String),
}

pub struct LegacyBatchUndoLease {
    _lease: MutationLease,
}

struct Member {
    ordinal: usize,
    original: PathBuf,
    published: PathBuf,
    inode: (u64, u64),
    at_original: bool,
}

impl Member {
    fn live_name(&self) -> &Path {
        if self.at_original {
            &self.original
        } else {
            &self.published
        }
    }
}

type Observations = HashMap<(u64, u64), NamespaceObservation>;

fn inode(observation: NamespaceObservation) -> (u64, u64) {
    (
        observation.metadata.file.device,
        observation.metadata.file.inode,
    )
}

fn remember(observations: &mut Observations, witness: NamespaceObservation) -> Result<()> {
    let key = inode(witness);
    if let Some(mut prior) = observations.get(&key).copied() {
        // A confirmed sibling rename can change the shared inode's ctime.
        prior.metadata.ctime_seconds = witness.metadata.ctime_seconds;
        prior.metadata.ctime_nanos = witness.metadata.ctime_nanos;
        if prior != witness {
            return Err(Error::InvalidIntent);
        }
    }
    observations.insert(key, witness);
    Ok(())
}

fn steps_for(
    members: &[Member],
    observations: &Observations,
    direction: ReversalDirection,
) -> Vec<BatchReversalStep> {
    let undo = direction == ReversalDirection::Undo;
    let mut result: Vec<_> = members
        .iter()
        .filter(|member| member.at_original != undo)
        .map(|member| {
            let to = if undo {
                &member.original
            } else {
                &member.published
            };
            BatchReversalStep {
                ordinal: member.ordinal,
                from: member.live_name().to_path_buf(),
                to: to.clone(),
                expected: observations[&member.inode],
            }
        })
        .collect();
    if undo {
        result.reverse();
    }
    result
}

fn manifest(steps: &[BatchReversalStep]) -> Vec<RenameBatchMember> {
    steps
        .iter()
        .enumerate()
        .map(|(position, step)| RenameBatchMember {
            source: FileReference {
                path: step.from.clone(),
                identity: step.expected.metadata.file,
            },
            target: step
                .to
                .file_name()
                .expect("admitted batch member name")
                .to_os_string(),
            dependency: steps[..position]
                .iter()
                .position(|earlier| earlier.from == step.to),
        })
        .collect()
}

fn candidate(
    db: &Connection,
    version: i64,
    id: OperationId,
) -> Result<Option<PreparedBatchReversal>> {
    if version < 24 {
        return Ok(None);
    }
    let excluded: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM rename_batch_legacy_inverses WHERE root_id=?1
         UNION ALL SELECT 1 FROM rename_batch_inverse_roots WHERE attempt_id=?1)",
        [id.0],
        |row| row.get(0),
    )?;
    if excluded {
        return Ok(None);
    }
    let Some(original) = read_review(db, version, id)? else {
        return Ok(None);
    };
    let root = original.root;
    if root.state != OperationState::Completed
        || root.effect != EffectState::Confirmed
        || root.lease_identity.is_none()
    {
        return Ok(None);
    }
    let parent = root
        .intent
        .destination
        .as_ref()
        .ok_or(Error::InvalidIntent)?
        .directory
        .clone();
    let mut observations = Observations::new();
    let mut members = Vec::new();
    for (ordinal, member) in original.members.iter().enumerate() {
        let Some(record) = &member.operation else {
            continue;
        };
        if member.is_confirmed() {
            let witness = record.reversal_evidence.ok_or(Error::InvalidIntent)?.output;
            remember(&mut observations, witness)?;
            members.push(Member {
                ordinal,
                original: member.member.source.path.clone(),
                published: parent.path.join(&member.member.target),
                inode: inode(witness),
                at_original: false,
            });
        } else if !record.state.is_terminal() || record.effect != EffectState::NoChange {
            return Ok(None);
        }
    }
    if members.is_empty() {
        return Ok(None);
    }

    let mut history = db.prepare("SELECT attempt_id,generation,direction FROM rename_batch_inverse_roots WHERE original_root=?1 ORDER BY attempt_id")?;
    let attempts = history.query_map([id.0], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, u32>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    let mut generation = 1u32;
    let mut direction = ReversalDirection::Undo;
    let mut last_attempt = None;
    for attempt in attempts {
        let (attempt, saved_generation, saved_direction) = attempt?;
        let attempt = OperationId(attempt);
        if saved_generation != generation || saved_direction != direction as i64 {
            return Err(Error::InvalidIntent);
        }
        let review = read_review(db, version, attempt)?.ok_or(Error::InvalidIntent)?;
        if !review.root.state.is_terminal() {
            return Ok(None);
        }
        if review
            .root
            .intent
            .destination
            .as_ref()
            .map(|dest| &dest.directory)
            != Some(&parent)
        {
            return Err(Error::InvalidIntent);
        }
        let steps = steps_for(&members, &observations, direction);
        let planned = manifest(&steps);
        let mut mapping = db.prepare("SELECT ordinal,original_ordinal FROM rename_batch_inverse_slots WHERE attempt_id=?1 ORDER BY ordinal")?;
        let saved = mapping
            .query_map([attempt.0], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if steps.len() != review.members.len() || saved.len() != steps.len() {
            return Err(Error::InvalidIntent);
        }
        let mut stopped = false;
        let mut confirmed = 0;
        for (position, step) in steps.iter().enumerate() {
            let actual = &review.members[position];
            if saved[position] != (position as i64, step.ordinal as i64)
                || actual.member != planned[position]
            {
                return Err(Error::InvalidIntent);
            }
            if actual.is_confirmed() {
                if stopped {
                    return Err(Error::InvalidIntent);
                }
                let output = actual
                    .operation
                    .as_ref()
                    .and_then(|record| record.reversal_evidence)
                    .ok_or(Error::InvalidIntent)?
                    .output;
                let member = members
                    .iter_mut()
                    .find(|member| member.ordinal == step.ordinal)
                    .ok_or(Error::InvalidIntent)?;
                if inode(output) != member.inode {
                    return Err(Error::InvalidIntent);
                }
                remember(&mut observations, output)?;
                member.at_original = direction == ReversalDirection::Undo;
                confirmed += 1;
            } else {
                if actual.operation.as_ref().is_some_and(|record| {
                    !record.state.is_terminal() || record.effect != EffectState::NoChange
                }) {
                    return Ok(None);
                }
                stopped = true;
            }
        }
        if (review.root.state == OperationState::Completed) != (confirmed != 0) {
            return Err(Error::InvalidIntent);
        }
        if confirmed == steps.len() {
            generation = generation.checked_add(1).ok_or(Error::Capacity)?;
            direction = match direction {
                ReversalDirection::Undo => ReversalDirection::Redo,
                ReversalDirection::Redo => ReversalDirection::Undo,
            };
        }
        last_attempt = Some(attempt);
    }
    let steps = steps_for(&members, &observations, direction);
    let live = members
        .iter()
        .map(|m| (m.live_name().to_path_buf(), observations[&m.inode]))
        .collect();
    Ok(Some(PreparedBatchReversal {
        root,
        parent,
        last_attempt,
        generation,
        direction,
        live,
        steps,
    }))
}

pub(super) fn validate_admission(
    db: &Connection,
    version: i64,
    intent: &OperationIntent,
    members: &[RenameBatchMember],
    origins: &[usize],
    plan: &PreparedBatchReversal,
) -> Result<()> {
    if candidate(db, version, plan.root.id)?.as_ref() != Some(plan)
        || members != manifest(&plan.steps)
        || !origins
            .iter()
            .copied()
            .eq(plan.steps.iter().map(|step| step.ordinal))
        || intent
            .destination
            .as_ref()
            .map(|destination| &destination.directory)
            != Some(&plan.parent)
    {
        return Err(Error::StaleRevision);
    }
    Ok(())
}

fn preflight(plan: &PreparedBatchReversal) -> Result<()> {
    let parent = crate::local_copy::open_bound_parent(&plan.parent.path, plan.parent.identity)?;
    let mut live = HashSet::new();
    for (path, expected) in &plan.live {
        let leaf = path.file_name().ok_or(Error::InvalidIntent)?;
        if path.parent() != Some(plan.parent.path.as_path())
            || !live.insert(leaf)
            || parent.observe_namespace_child(leaf)? != Some(*expected)
        {
            return Err(Error::StaleRevision);
        }
    }
    let initial = live.clone();
    for step in &plan.steps {
        let from = step.from.file_name().ok_or(Error::InvalidIntent)?;
        let to = step.to.file_name().ok_or(Error::InvalidIntent)?;
        if !live.remove(from) {
            return Err(Error::InvalidIntent);
        }
        if live.contains(to)
            || (!initial.contains(to) && parent.observe_namespace_child(to)?.is_some())
        {
            return Err(Error::Io(io::ErrorKind::AlreadyExists.into()));
        }
        live.insert(to);
    }
    Ok(())
}

impl OperationService {
    pub fn prepare_batch_reversal(&self, id: OperationId) -> Result<Option<PreparedBatchReversal>> {
        let store = self.lock()?;
        let snapshot = store.connection.unchecked_transaction()?;
        let plan = candidate(&snapshot, store.schema_version, id)?;
        snapshot.commit()?;
        let Some(plan) = plan else {
            return Ok(None);
        };
        match store.acquire_mutation_lease(plan.root.request_key, false) {
            Ok(lease) if Some(lease.identity()) == plan.root.lease_identity => Ok(Some(plan)),
            Ok(_) => Ok(None),
            Err(Error::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::NotFound
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub fn claim_batch_legacy_undo(&self, root: OperationId) -> Result<LegacyBatchUndoLease> {
        let mut store = self.lock()?;
        store.writable()?;
        if store.schema_version < 24 {
            return Err(Error::UnsupportedSchema);
        }
        let record = store.get(root)?.ok_or(Error::NotFound)?;
        if record.intent.kind != OperationKind::BatchRename {
            return Err(Error::InvalidIntent);
        }
        let lease = store.acquire_mutation_lease(record.request_key, false)?;
        if Some(lease.identity()) != record.lease_identity {
            return Err(Error::StaleRevision);
        }
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let attempted:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM rename_batch_inverse_roots WHERE original_root=?1 OR attempt_id=?1)",[root.0],|row|row.get(0))?;
        if attempted {
            return Err(Error::StaleRevision);
        }
        tx.execute(
            "INSERT OR IGNORE INTO rename_batch_legacy_inverses(root_id) VALUES(?1)",
            [root.0],
        )?;
        tx.commit().map_err(Error::CommitUnverified)?;
        crate::sync_namespace(&store._directory)?;
        Ok(LegacyBatchUndoLease { _lease: lease })
    }

    pub fn apply_batch_reversal(
        self: &Arc<Self>,
        plan: PreparedBatchReversal,
    ) -> Result<BatchReversalApplied> {
        let _original_lease = {
            let store = self.lock()?;
            store.writable()?;
            let lease = store.acquire_mutation_lease(plan.root.request_key, false)?;
            let tx = store.connection.unchecked_transaction()?;
            if Some(lease.identity()) != plan.root.lease_identity
                || candidate(&tx, store.schema_version, plan.root.id)?.as_ref() != Some(&plan)
            {
                return Err(Error::StaleRevision);
            }
            lease
        };
        preflight(&plan)?;
        let members = manifest(&plan.steps);
        let origins: Vec<_> = plan.steps.iter().map(|step| step.ordinal).collect();
        let session =
            self.begin_batch_inverse(plan.parent.clone(), members.clone(), &plan, &origins)?;
        let mut observations: Observations = plan
            .live
            .iter()
            .map(|(_, observation)| (inode(*observation), *observation))
            .collect();
        let mut error = None;
        for (slot, step) in members.into_iter().zip(&plan.steps) {
            let request = NamespaceReversalRequest {
                source: step.from.clone(),
                source_parent: plan.parent.identity,
                destination: step.to.clone(),
                destination_parent: plan.parent.identity,
                expected: observations[&inode(step.expected)],
            };
            let intent = OperationIntent {
                kind: OperationKind::Rename,
                sources: vec![slot.source],
                destination: Some(crate::Destination {
                    directory: plan.parent.clone(),
                    name: Some(slot.target.clone()),
                }),
            };
            let result =
                session.execute_member(intent, "用户已确认此批次反向改名。", |_| {
                    match reverse_namespace(&request) {
                        Ok(NamespaceReversalOutcome::Confirmed(observation)) => (
                            MutationExecution {
                                value: Some(observation),
                                effect: MutationEffect::Completed,
                                detail: "已核实并同步改名结果。".into(),
                            },
                            Some(NamespaceOutput {
                                name: slot.target,
                                identity: observation.metadata.file,
                            }),
                            Some(NamespaceReversalEvidence {
                                original_parent: request.source_parent,
                                output: observation,
                            }),
                        ),
                        Ok(
                            NamespaceReversalOutcome::AppliedUnverified(reason)
                            | NamespaceReversalOutcome::PublicationUnconfirmed(reason),
                        ) => (
                            MutationExecution {
                                value: None,
                                effect: MutationEffect::NeedsReview,
                                detail: reason.to_string(),
                            },
                            None,
                            None,
                        ),
                        Err(reason) => (
                            MutationExecution {
                                value: None,
                                effect: MutationEffect::Unchanged,
                                detail: reason.to_string(),
                            },
                            None,
                            None,
                        ),
                    }
                });
            match result {
                Ok(crate::JournaledMutation {
                    execution:
                        MutationExecution {
                            value: Some(witness),
                            ..
                        },
                    record_error: None,
                    ..
                }) => {
                    if let Err(reason) = remember(&mut observations, witness) {
                        error = Some(reason.to_string());
                        break;
                    }
                }
                Ok(record) => {
                    error = Some(
                        record
                            .record_error
                            .map_or(record.execution.detail, |error| error.to_string()),
                    );
                    break;
                }
                Err(reason) => {
                    error = Some(format!("{reason:?}"));
                    break;
                }
            }
        }
        if let Err(reason) = session.finish(None) {
            return Ok(BatchReversalApplied::NeedsReview(format!(
                "批次记录待核查。{reason}"
            )));
        }
        if let Some(error) = error {
            return Ok(BatchReversalApplied::NeedsReview(error));
        }
        let finalized = (|| {
            let store = self.lock()?;
            let snapshot = store.connection.unchecked_transaction()?;
            let next = candidate(&snapshot, store.schema_version, plan.root.id)?;
            snapshot.commit()?;
            Ok::<_, Error>(next.is_some_and(|next| {
                Some(next.generation) == plan.generation.checked_add(1)
                    && next.direction != plan.direction
            }))
        })();
        if !matches!(finalized, Ok(true)) {
            return Ok(BatchReversalApplied::NeedsReview(
                "请核对批量操作记录的最终状态。".into(),
            ));
        }
        Ok(match plan.direction {
            ReversalDirection::Undo => BatchReversalApplied::Undone,
            ReversalDirection::Redo => BatchReversalApplied::Redone,
        })
    }
}
