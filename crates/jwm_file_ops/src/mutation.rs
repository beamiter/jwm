//! Durable admission for identity-guarded namespace operations.
use crate::{
    CancellationOrigin, CreateResult, EffectState, Error, IssuedRequestKey, MAX_DETAIL_BYTES,
    MutationCheckpoint, NamespaceOutput, NamespaceReversalEvidence, OperationId, OperationIntent,
    OperationKind, OperationRecord, OperationService, OperationState, ReversalLink, Transition,
    TransitionResult,
};
use std::io;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MutationEffect {
    /// The executor verified its result and confirmed the required syncs.
    Completed,
    /// The executor has positive evidence that the attempted mutation made no change.
    Unchanged,
    Cancelled(CancellationOrigin),
    NeedsReview,
}

#[derive(Debug)]
pub struct MutationExecution<T> {
    pub value: T,
    pub effect: MutationEffect,
    pub detail: String,
}

pub type ReversibleMutationResult<T> = (
    MutationExecution<T>,
    Option<NamespaceOutput>,
    Option<NamespaceReversalEvidence>,
);

#[derive(Debug)]
pub struct JournaledMutation<T> {
    pub id: OperationId,
    pub execution: MutationExecution<T>,
    /// The operation may already have modified the filesystem. Keep its receipt
    /// and require review if saving the final state could not be confirmed.
    pub record_error: Option<Error>,
}

#[derive(Debug)]
pub enum MutationAdmissionError {
    Store(Error),
    Known(OperationId),
    Archived(OperationId),
}

impl From<Error> for MutationAdmissionError {
    fn from(error: Error) -> Self {
        Self::Store(error)
    }
}

impl OperationService {
    /// Advance a new intent durably before invoking its executor. The caller
    /// supplies held filesystem identities and certifies the effect. Recovery
    /// must treat Committing as ambiguous, even if the callback never ran.
    pub fn execute_mutation<T>(
        &self,
        key: IssuedRequestKey,
        intent: OperationIntent,
        execute: impl FnOnce() -> MutationExecution<T>,
    ) -> Result<JournaledMutation<T>, MutationAdmissionError> {
        self.execute_mutation_with_output(key, intent, || (execute(), None))
    }

    /// Atomically record the executor's verified native output with its final
    /// transition. This includes actual names selected by keep-both operations.
    pub fn execute_mutation_with_output<T>(
        &self,
        key: IssuedRequestKey,
        intent: OperationIntent,
        execute: impl FnOnce() -> (MutationExecution<T>, Option<NamespaceOutput>),
    ) -> Result<JournaledMutation<T>, MutationAdmissionError> {
        self.execute_mutation_recording(key, intent, "", execute)
    }

    /// Save user-requested parameters in the durable gate before the filesystem
    /// callback is allowed to run.
    pub fn execute_mutation_recording<T>(
        &self,
        key: IssuedRequestKey,
        intent: OperationIntent,
        gate_detail: &str,
        execute: impl FnOnce() -> (MutationExecution<T>, Option<NamespaceOutput>),
    ) -> Result<JournaledMutation<T>, MutationAdmissionError> {
        self.execute_mutation_checkpointed(key, intent, gate_detail, |_| execute())
    }

    /// A worker must obtain a successful checkpoint before it performs the
    /// corresponding mutation. Only a confirmed no-effect collision permits
    /// replacing a publication candidate with the next name.
    pub fn execute_mutation_checkpointed<T>(
        &self,
        key: IssuedRequestKey,
        intent: OperationIntent,
        gate_detail: &str,
        execute: impl FnOnce(
            &dyn Fn(MutationCheckpoint) -> io::Result<()>,
        ) -> (MutationExecution<T>, Option<NamespaceOutput>),
    ) -> Result<JournaledMutation<T>, MutationAdmissionError> {
        self.execute_mutation_reversible(key, intent, gate_detail, |checkpoint| {
            let (execution, output) = execute(checkpoint);
            (execution, output, None)
        })
    }

    /// Record the post-sync witness with the successful namespace transition.
    pub fn execute_mutation_reversible<T>(
        &self,
        key: IssuedRequestKey,
        intent: OperationIntent,
        gate_detail: &str,
        execute: impl FnOnce(
            &dyn Fn(MutationCheckpoint) -> io::Result<()>,
        ) -> ReversibleMutationResult<T>,
    ) -> Result<JournaledMutation<T>, MutationAdmissionError> {
        self.execute_mutation_linked(key, intent, gate_detail, None, execute)
    }

    pub(crate) fn execute_mutation_linked<T>(
        &self,
        key: IssuedRequestKey,
        intent: OperationIntent,
        gate_detail: &str,
        link: Option<ReversalLink>,
        execute: impl FnOnce(
            &dyn Fn(MutationCheckpoint) -> io::Result<()>,
        ) -> ReversibleMutationResult<T>,
    ) -> Result<JournaledMutation<T>, MutationAdmissionError> {
        self.execute_mutation_scoped(key, intent, gate_detail, link, true, None, execute)
    }

    /// A member of one user batch remains available in explicit History, but
    /// cannot masquerade as an independently undoable shortcut action.
    pub fn execute_mutation_reversible_group_member<T>(
        &self,
        key: IssuedRequestKey,
        intent: OperationIntent,
        gate_detail: &str,
        execute: impl FnOnce(
            &dyn Fn(MutationCheckpoint) -> io::Result<()>,
        ) -> ReversibleMutationResult<T>,
    ) -> Result<JournaledMutation<T>, MutationAdmissionError> {
        self.execute_mutation_scoped(key, intent, gate_detail, None, false, None, execute)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn execute_mutation_scoped<T>(
        &self,
        key: IssuedRequestKey,
        intent: OperationIntent,
        gate_detail: &str,
        link: Option<ReversalLink>,
        single_root: bool,
        recent: Option<crate::recent_reversal::RecentSeal>,
        execute: impl FnOnce(
            &dyn Fn(MutationCheckpoint) -> io::Result<()>,
        ) -> ReversibleMutationResult<T>,
    ) -> Result<JournaledMutation<T>, MutationAdmissionError> {
        self.execute_mutation_batch_scoped(
            key,
            intent,
            gate_detail,
            link,
            single_root,
            recent,
            None,
            execute,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn execute_rename_batch_member<T>(
        &self,
        key: IssuedRequestKey,
        intent: OperationIntent,
        root: crate::OperationId,
        ordinal: usize,
        gate_detail: &str,
        execute: impl FnOnce(
            &dyn Fn(MutationCheckpoint) -> io::Result<()>,
        ) -> ReversibleMutationResult<T>,
    ) -> Result<JournaledMutation<T>, MutationAdmissionError> {
        self.execute_mutation_batch_scoped(
            key,
            intent,
            gate_detail,
            None,
            false,
            None,
            Some(crate::rename_batch_group::Admission::Member { root, ordinal }),
            execute,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_mutation_batch_scoped<T>(
        &self,
        key: IssuedRequestKey,
        intent: OperationIntent,
        gate_detail: &str,
        link: Option<ReversalLink>,
        single_root: bool,
        recent: Option<crate::recent_reversal::RecentSeal>,
        batch: Option<crate::rename_batch_group::Admission<'_>>,
        execute: impl FnOnce(
            &dyn Fn(MutationCheckpoint) -> io::Result<()>,
        ) -> ReversibleMutationResult<T>,
    ) -> Result<JournaledMutation<T>, MutationAdmissionError> {
        if matches!(
            intent.kind,
            OperationKind::Copy | OperationKind::BatchRename
        ) {
            // Copies require their typed staged-output gate.
            return Err(Error::InvalidIntent.into());
        }
        let batch_member = matches!(
            batch,
            Some(crate::rename_batch_group::Admission::Member { .. })
        );
        let (record, _lease, member_protocol) = {
            let mut store = self.lock()?;
            let member_protocol = store.schema_version >= 23 && batch_member;
            let (admitted, lease) = store.begin_issued_with_batch_scope(
                key,
                intent,
                link,
                single_root,
                recent,
                batch,
            )?;
            let mut record = match admitted {
                CreateResult::Created(record) => record,
                CreateResult::Known(record) => {
                    return Err(MutationAdmissionError::Known(record.id));
                }
                CreateResult::Archived(record) => {
                    return Err(MutationAdmissionError::Archived(record.id));
                }
            };
            for (state, effect) in [
                (OperationState::Prepared, EffectState::NoChange),
                (OperationState::Running, EffectState::NoChange),
                (OperationState::Committing, EffectState::Uncertain),
            ] {
                let change = Transition {
                    state,
                    effect,
                    cancellation: None,
                    detail: if state == OperationState::Committing {
                        bounded_detail(gate_detail)
                    } else {
                        String::new()
                    },
                };
                record = new_record(store.transition(record.id, record.revision, change)?);
            }
            (record, lease, member_protocol)
        };
        let retirement = std::cell::RefCell::new(crate::move_tree_retirement::Session::default());
        let checkpoint = |evidence| {
            retirement
                .borrow_mut()
                .persist(self, record.id, record.revision, None, evidence)
                .map_err(|error| io::Error::other(error.to_string()))
        };
        if batch_member {
            let output = crate::rename_batch_member::planned_output(&record)?;
            checkpoint(MutationCheckpoint::PublicationCandidate(output)).map_err(Error::Io)?;
        }
        let (execution, output, proof) = execute(&checkpoint);
        if member_protocol
            && execution.effect == MutationEffect::Completed
            && let Some(proof) = proof
            && let Err(error) = checkpoint(MutationCheckpoint::RenameBatchMemberSynced(proof))
        {
            return Ok(JournaledMutation {
                id: record.id,
                execution,
                record_error: Some(Error::Io(error)),
            });
        }
        let change = outcome_transition(execution.effect, &execution.detail);
        let record_error = self
            .lock()
            .and_then(|mut store| {
                store.record_namespace_outcome(
                    record.id,
                    record.revision,
                    change,
                    output.as_ref(),
                    proof,
                )
            })
            .err();
        if record_error.is_none() {
            let _ = self.cleanup_tree_retirement(record.id);
        }
        Ok(JournaledMutation {
            id: record.id,
            execution,
            record_error,
        })
    }
}

fn new_record(result: TransitionResult) -> OperationRecord {
    match result {
        TransitionResult::Applied(record) | TransitionResult::Known(record) => record,
    }
}

fn outcome_transition(effect: MutationEffect, detail: &str) -> Transition {
    let (state, effect, cancellation) = match effect {
        MutationEffect::Completed => (OperationState::Completed, EffectState::Confirmed, None),
        MutationEffect::Unchanged => (OperationState::Failed, EffectState::NoChange, None),
        MutationEffect::Cancelled(origin) => (
            OperationState::Cancelled,
            EffectState::NoChange,
            Some(origin),
        ),
        MutationEffect::NeedsReview => {
            (OperationState::NeedsRecovery, EffectState::Uncertain, None)
        }
    };
    Transition {
        state,
        effect,
        cancellation,
        detail: bounded_detail(detail),
    }
}

pub(super) fn bounded_detail(detail: &str) -> String {
    let mut detail_end = detail.len().min(MAX_DETAIL_BYTES);
    if detail_end < detail.len() {
        const SUFFIX: &str = " … [truncated]";
        detail_end -= SUFFIX.len();
        while !detail.is_char_boundary(detail_end) {
            detail_end -= 1;
        }
        return format!("{}{SUFFIX}", &detail[..detail_end]);
    }
    detail.to_owned()
}
