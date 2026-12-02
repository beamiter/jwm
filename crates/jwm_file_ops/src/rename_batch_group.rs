//! Durable admission and review of a dependency-ordered forward rename batch.
use crate::{
    CancellationOrigin, CreateResult, Destination, EffectState, Error, FileReference,
    JournaledMutation, MutationAdmissionError, MutationCheckpoint, OperationId, OperationIntent,
    OperationKind, OperationRecord, OperationService, OperationState, OperationStore, Result,
    ReversibleMutationResult, Transition, TransitionResult, canonical_journal_parent,
    lease::MutationLease, read_record,
};
use jwm_file_core::{DirectoryHandle, RenameBatchPlan};
use rusqlite::{Connection, OptionalExtension};
use std::{ffi::OsString, io, os::unix::ffi::OsStringExt, sync::Arc};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RenameBatchMember {
    pub source: FileReference,
    pub target: OsString,
    /// An earlier slot whose source must vacate this target first.
    pub dependency: Option<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RenameBatchMemberReview {
    pub member: RenameBatchMember,
    pub operation: Option<OperationRecord>,
}

impl RenameBatchMemberReview {
    pub fn is_confirmed(&self) -> bool {
        self.operation.as_ref().is_some_and(confirmed)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RenameBatchReview {
    pub root: OperationRecord,
    pub members: Vec<RenameBatchMemberReview>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreparedRenameBatchFinish {
    review: RenameBatchReview,
}

impl PreparedRenameBatchFinish {
    pub fn review(&self) -> &RenameBatchReview {
        &self.review
    }
}

#[derive(Clone, Copy)]
pub(super) enum Admission<'a> {
    Root(&'a [RenameBatchMember]),
    InverseRoot {
        members: &'a [RenameBatchMember],
        plan: &'a crate::batch_reversal::PreparedBatchReversal,
        origins: &'a [usize],
    },
    Member {
        root: OperationId,
        ordinal: usize,
    },
}

pub struct RenameBatchSession {
    service: Arc<OperationService>,
    root: OperationRecord,
    members: Vec<RenameBatchMember>,
    original_key: Option<[u8; 16]>,
    _lease: MutationLease,
}

impl RenameBatchSession {
    pub fn id(&self) -> OperationId {
        self.root.id
    }

    pub fn directory(&self) -> &FileReference {
        &self
            .root
            .intent
            .destination
            .as_ref()
            .expect("admitted batch directory")
            .directory
    }

    pub fn execute_member<T>(
        &self,
        intent: OperationIntent,
        gate_detail: &str,
        execute: impl FnOnce(
            &dyn Fn(MutationCheckpoint) -> io::Result<()>,
        ) -> ReversibleMutationResult<T>,
    ) -> std::result::Result<JournaledMutation<T>, MutationAdmissionError> {
        let [source] = intent.sources.as_slice() else {
            return Err(Error::InvalidIntent.into());
        };
        let ordinal = self
            .members
            .iter()
            .position(|member| &member.source == source)
            .ok_or(Error::InvalidIntent)?;
        let mut key = self.service.issue_request_key()?;
        while crate::lease::same_stripe(self.root.request_key, key.to_bytes())
            || self
                .original_key
                .is_some_and(|parent| crate::lease::same_stripe(parent, key.to_bytes()))
        {
            key = self.service.issue_request_key()?;
        }
        self.service.execute_rename_batch_member(
            key,
            intent,
            self.root.id,
            ordinal,
            gate_detail,
            execute,
        )
    }

    pub fn finish(self, cancellation: Option<CancellationOrigin>) -> Result<RenameBatchReview> {
        let mut store = self.service.lock()?;
        let review = inspect(&store, self.root.id)?.ok_or(Error::NotFound)?;
        if review.root != self.root {
            return Err(Error::StaleRevision);
        }
        finish(&mut store, review, cancellation)
    }
}

pub(super) fn read_review(
    db: &Connection,
    version: i64,
    id: OperationId,
) -> Result<Option<RenameBatchReview>> {
    if version < 22 {
        return Ok(None);
    }
    let Some(size) = db
        .query_row(
            "SELECT members FROM rename_batch_roots WHERE root_id=?1",
            [id.0],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let size = usize::try_from(size).map_err(|_| Error::InvalidIntent)?;
    let root = read_record(db, id, version)?.ok_or(Error::InvalidIntent)?;
    let destination = root
        .intent
        .destination
        .as_ref()
        .ok_or(Error::InvalidIntent)?;
    if root.intent.kind != OperationKind::BatchRename
        || root.intent.sources.len() != size
        || !(1..=crate::MAX_SOURCES).contains(&size)
        || destination.name.is_some()
    {
        return Err(Error::InvalidIntent);
    }
    let mut statement = db.prepare(
        "SELECT ordinal,target,dependency,operation_id FROM rename_batch_members
         WHERE root_id=?1 ORDER BY ordinal",
    )?;
    let rows = statement.query_map([id.0], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Vec<u8>>(1)?,
            row.get::<_, Option<i64>>(2)?,
            row.get::<_, Option<i64>>(3)?,
        ))
    })?;
    let mut members = Vec::with_capacity(size);
    for row in rows {
        let (ordinal, target, dependency, operation) = row?;
        let ordinal = usize::try_from(ordinal).map_err(|_| Error::InvalidIntent)?;
        let dependency = dependency
            .map(usize::try_from)
            .transpose()
            .map_err(|_| Error::InvalidIntent)?;
        let source = root
            .intent
            .sources
            .get(ordinal)
            .ok_or(Error::InvalidIntent)?;
        let target = OsString::from_vec(target);
        if ordinal != members.len()
            || !crate::valid_leaf(&target)
            || source.path.parent() != Some(destination.directory.path.as_path())
            || source.path.file_name() == Some(target.as_os_str())
            || dependency.is_some_and(|earlier| earlier >= ordinal)
        {
            return Err(Error::InvalidIntent);
        }
        let operation = operation
            .map(|id| read_record(db, OperationId(id), version)?.ok_or(Error::InvalidIntent))
            .transpose()?;
        if let Some(operation) = &operation
            && (operation.intent.kind != OperationKind::Rename
                || operation.intent.sources.as_slice() != std::slice::from_ref(source)
                || operation.intent.destination.as_ref()
                    != Some(&Destination {
                        directory: destination.directory.clone(),
                        name: Some(target.clone()),
                    })
                || operation.reversal_link.is_some()
                || operation.lease_identity.is_none())
        {
            return Err(Error::InvalidIntent);
        }
        members.push(RenameBatchMemberReview {
            member: RenameBatchMember {
                source: source.clone(),
                target,
                dependency,
            },
            operation,
        });
    }
    if members.len() != size {
        return Err(Error::InvalidIntent);
    }
    Ok(Some(RenameBatchReview { root, members }))
}

fn inspect(store: &OperationStore, id: OperationId) -> Result<Option<RenameBatchReview>> {
    let snapshot = store.connection.unchecked_transaction()?;
    let review = read_review(&snapshot, store.schema_version, id)?;
    snapshot.commit()?;
    Ok(review)
}

fn confirmed(member: &OperationRecord) -> bool {
    member.state == OperationState::Completed
        && member.effect == EffectState::Confirmed
        && member.reversal_evidence.is_some()
}

fn certain(member: &OperationRecord) -> bool {
    confirmed(member)
        || (matches!(
            member.state,
            OperationState::Failed | OperationState::Cancelled
        ) && member.effect == EffectState::NoChange)
}

fn resumable_summary(review: &RenameBatchReview) -> bool {
    !review.root.state.is_terminal()
        && review.root.lease_identity.is_some()
        && review
            .members
            .iter()
            .filter_map(|member| member.operation.as_ref())
            .all(certain)
}

fn finish(
    store: &mut OperationStore,
    mut review: RenameBatchReview,
    cancellation: Option<CancellationOrigin>,
) -> Result<RenameBatchReview> {
    let interruption = match cancellation {
        Some(CancellationOrigin::User) => " 用户已取消后续项目。",
        Some(CancellationOrigin::System) => " 系统停止了后续项目。",
        None => "",
    };
    let mut completed = 0;
    let mut stopped = 0;
    let mut uncertain = 0;
    let mut unattempted = 0;
    for member in &review.members {
        match member.operation.as_ref() {
            Some(operation) if confirmed(operation) => completed += 1,
            Some(operation) if certain(operation) => stopped += 1,
            Some(_) => uncertain += 1,
            None => unattempted += 1,
        }
    }
    let (state, effect, cancellation) = if uncertain != 0 {
        (OperationState::NeedsRecovery, EffectState::Uncertain, None)
    } else if completed != 0 {
        (OperationState::Completed, EffectState::Confirmed, None)
    } else if let Some(origin) = cancellation {
        (
            OperationState::Cancelled,
            EffectState::NoChange,
            Some(origin),
        )
    } else {
        (OperationState::Failed, EffectState::NoChange, None)
    };
    let detail = format!(
        "已核实 {completed} 项，未改动 {stopped} 项，未开始 {unattempted} 项，待核查 {uncertain} 项。{interruption}"
    );
    review.root = match store.transition(
        review.root.id,
        review.root.revision,
        Transition {
            state,
            effect,
            cancellation,
            detail,
        },
    )? {
        TransitionResult::Applied(root) | TransitionResult::Known(root) => root,
    };
    Ok(review)
}

impl OperationService {
    /// Persist the approved native paths and dependency order before any member
    /// can enter a worker. The session holds the whole batch's lease.
    pub fn begin_rename_batch(
        self: &Arc<Self>,
        directory: &DirectoryHandle,
        plan: &RenameBatchPlan,
    ) -> Result<RenameBatchSession> {
        if !plan.can_execute() || plan.execution_order().len() > crate::MAX_SOURCES {
            return Err(Error::InvalidIntent);
        }
        let parent = canonical_journal_parent(directory)?;
        let order = plan.execution_order();
        let mut members = Vec::with_capacity(order.len());
        for &index in order {
            let entry = plan.entries().get(index).ok_or(Error::InvalidIntent)?;
            let dependency = plan
                .dependency_for(index)
                .map(|dependency| {
                    order[..members.len()]
                        .iter()
                        .position(|&earlier| earlier == dependency)
                        .ok_or(Error::InvalidIntent)
                })
                .transpose()?;
            members.push(RenameBatchMember {
                source: FileReference {
                    path: parent.join(&entry.source.name),
                    identity: entry.source.identity,
                },
                target: entry.target.clone(),
                dependency,
            });
        }
        self.begin_batch_session(
            FileReference {
                path: parent,
                identity: directory.identity(),
            },
            members,
            None,
        )
    }

    pub(super) fn begin_batch_inverse(
        self: &Arc<Self>,
        directory: FileReference,
        members: Vec<RenameBatchMember>,
        plan: &crate::batch_reversal::PreparedBatchReversal,
        origins: &[usize],
    ) -> Result<RenameBatchSession> {
        self.begin_batch_session(directory, members, Some((plan, origins)))
    }

    fn begin_batch_session(
        self: &Arc<Self>,
        directory: FileReference,
        members: Vec<RenameBatchMember>,
        inverse: Option<(&crate::batch_reversal::PreparedBatchReversal, &[usize])>,
    ) -> Result<RenameBatchSession> {
        let intent = OperationIntent {
            kind: OperationKind::BatchRename,
            sources: members.iter().map(|entry| entry.source.clone()).collect(),
            destination: Some(Destination {
                directory,
                name: None,
            }),
        };
        let original_key = inverse.map(|(plan, _)| plan.root_key());
        let mut key = self.issue_request_key()?;
        while original_key.is_some_and(|parent| crate::lease::same_stripe(parent, key.to_bytes())) {
            key = self.issue_request_key()?;
        }
        let mut store = self.lock()?;
        let (admission, lease) = if let Some((plan, origins)) = inverse {
            store.begin_rename_batch_inverse_operation(key, intent, &members, plan, origins)?
        } else {
            store.begin_rename_batch_operation(key, intent, &members)?
        };
        let (CreateResult::Created(mut root), Some(lease)) = (admission, lease) else {
            return Err(Error::RequestKeyConflict);
        };
        for (state, effect) in [
            (OperationState::Prepared, EffectState::NoChange),
            (OperationState::Running, EffectState::NoChange),
            (OperationState::Committing, EffectState::Uncertain),
        ] {
            root = match store.transition(
                root.id,
                root.revision,
                Transition {
                    state,
                    effect,
                    cancellation: None,
                    detail: String::new(),
                },
            )? {
                TransitionResult::Applied(root) | TransitionResult::Known(root) => root,
            };
        }
        Ok(RenameBatchSession {
            service: self.clone(),
            root,
            members,
            original_key,
            _lease: lease,
        })
    }

    pub fn inspect_rename_batch(&self, id: OperationId) -> Result<Option<RenameBatchReview>> {
        let store = self.lock()?;
        inspect(&store, id)
    }

    /// Prepare a journal-only close once every attached member is settled.
    pub fn prepare_rename_batch_finish(
        &self,
        id: OperationId,
    ) -> Result<Option<PreparedRenameBatchFinish>> {
        let store = self.lock()?;
        let Some(review) = inspect(&store, id)?.filter(resumable_summary) else {
            return Ok(None);
        };
        match store.acquire_mutation_lease(review.root.request_key, false) {
            Ok(lease) if Some(lease.identity()) == review.root.lease_identity => {
                Ok(Some(PreparedRenameBatchFinish { review }))
            }
            Ok(_) => Ok(None),
            Err(Error::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::WouldBlock
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Confirm the exact already-journaled prefix. This never executes a rename.
    pub fn apply_rename_batch_finish(
        &self,
        approved: PreparedRenameBatchFinish,
    ) -> Result<RenameBatchReview> {
        let mut store = self.lock()?;
        store.writable()?;
        let _lease = store.acquire_mutation_lease(approved.review.root.request_key, false)?;
        if Some(_lease.identity()) != approved.review.root.lease_identity {
            return Err(Error::StaleRevision);
        }
        let review = inspect(&store, approved.review.root.id)?.ok_or(Error::StaleRevision)?;
        if review != approved.review || !resumable_summary(&review) {
            return Err(Error::StaleRevision);
        }
        finish(&mut store, review, Some(CancellationOrigin::System))
    }
}
