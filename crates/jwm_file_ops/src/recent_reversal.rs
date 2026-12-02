//! Bounded durable shortcut policy; filesystem authority remains in reversal.
use crate::{
    Error, OperationId, OperationIntent, OperationService, PreparedReversal, RETAINABLE_TERMINAL,
    Result, ReversalDirection, ReversalLink,
};
use rusqlite::{Connection, OptionalExtension};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct RecentSeal {
    pub(super) sequence: i64,
    direction: ReversalDirection,
}

// Keep the sealed plan directly usable by callers; this is one shortcut
// result, never a per-row or per-entry allocation.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum RecentReversal {
    Available(PreparedReversal),
    Empty,
    /// The top action is busy, uncertain, unsupported, expired or unverifiable.
    Unavailable,
}

pub(super) fn select(
    db: &Connection,
    version: i64,
    direction: ReversalDirection,
) -> Result<RecentReversal> {
    if version < 20 {
        return Ok(RecentReversal::Unavailable);
    }
    let pending: bool = db.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM operations WHERE NOT {RETAINABLE_TERMINAL})"),
        [],
        |row| row.get(0),
    )?;
    if pending {
        return Ok(RecentReversal::Unavailable);
    }
    let (sequence, opaque, legacy): (i64,i64,bool) = db.query_row("SELECT sequence,opaque_sequence,legacy_boundary FROM recent_reversal_control WHERE singleton=1", [], |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    let mut chosen = None;
    if direction == ReversalDirection::Undo {
        let mut query=db.prepare("SELECT root_id,head_id,forward_sequence,supported,undone FROM recent_reversal_roots ORDER BY forward_sequence DESC LIMIT 64")?;
        let rows = query.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, bool>(3)?,
                r.get::<_, bool>(4)?,
            ))
        })?;
        for row in rows {
            let (root, head, position, supported, undone) = row?;
            if undone {
                let actual = candidate(db, version, OperationId(root))?;
                if !actual.is_some_and(|plan| {
                    plan.direction() == ReversalDirection::Redo
                        && plan.previous() == OperationId(head)
                }) {
                    return Ok(RecentReversal::Unavailable);
                }
                continue;
            }
            chosen = Some((root, head, position, supported));
            break;
        }
    } else {
        chosen=db.query_row("SELECT root_id,head_id,head_sequence,supported FROM recent_reversal_roots WHERE undone=1 AND redo_eligible=1 ORDER BY head_sequence DESC LIMIT 1",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
    }
    let Some((root, head, position, supported)) = chosen else {
        return Ok(
            if direction == ReversalDirection::Undo && (legacy || opaque > 0) {
                RecentReversal::Unavailable
            } else {
                RecentReversal::Empty
            },
        );
    };
    if !supported || position <= opaque {
        return Ok(RecentReversal::Unavailable);
    }
    let Some(mut plan) = candidate(db, version, OperationId(root))? else {
        return Ok(RecentReversal::Unavailable);
    };
    if plan.direction() != direction || plan.previous() != OperationId(head) {
        return Ok(RecentReversal::Unavailable);
    }
    plan.recent = Some(RecentSeal {
        sequence,
        direction,
    });
    Ok(RecentReversal::Available(plan))
}

// A retained malformed proof is an unavailable shortcut, while genuine storage
// failures remain visible to the caller.
fn candidate(db: &Connection, version: i64, root: OperationId) -> Result<Option<PreparedReversal>> {
    match crate::reversal::candidate(db, version, root, None) {
        Err(Error::InvalidIntent) => Ok(None),
        result => result,
    }
}

pub(super) fn matches_plan(
    db: &Connection,
    version: i64,
    approved: &PreparedReversal,
) -> Result<bool> {
    if let Some(seal) = &approved.recent {
        Ok(
            matches!(select(db,version,seal.direction)?,RecentReversal::Available(plan)if plan==*approved),
        )
    } else {
        Ok(
            crate::reversal::candidate(db, version, approved.id(), None)?.as_ref()
                == Some(approved),
        )
    }
}

pub(super) fn validate_admission(
    db: &Connection,
    version: i64,
    intent: &OperationIntent,
    link: Option<ReversalLink>,
    seal: &RecentSeal,
) -> Result<()> {
    let Some(link) = link else {
        return Err(Error::InvalidIntent);
    };
    match select(db, version, seal.direction)? {
        RecentReversal::Available(plan)
            if plan.recent.as_ref() == Some(seal) && plan.matches_intent(intent, link) =>
        {
            Ok(())
        }
        _ => Err(Error::StaleRevision),
    }
}

impl OperationService {
    /// Select only the exact durable top action. Never skip an unavailable top.
    pub fn prepare_recent_reversal(&self, direction: ReversalDirection) -> Result<RecentReversal> {
        let store = self.lock()?;
        let snapshot = store.connection.unchecked_transaction()?;
        let selected = select(&snapshot, store.schema_version, direction)?;
        if let RecentReversal::Available(plan) = &selected {
            let (key, identity) = plan.root_lease();
            match store.acquire_mutation_lease(key, false) {
                Ok(lease) if lease.identity() == identity => {}
                Ok(_) => return Ok(RecentReversal::Unavailable),
                Err(Error::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::NotFound
                    ) =>
                {
                    return Ok(RecentReversal::Unavailable);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(selected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Destination, EffectState, FileReference, MutationEffect, MutationExecution,
        NamespaceOutput, NamespaceReversalEvidence, OperationKind, OperationState,
        TerminalRetention, Transition, tests::Fixture,
    };
    use jwm_file_core::{CopyObservation, DirectoryHandle, FileIdentity, NamespaceObservation};
    use std::{
        fs,
        os::unix::fs::MetadataExt,
        panic::{AssertUnwindSafe, catch_unwind},
    };
    fn key(service: &OperationService) -> crate::IssuedRequestKey {
        let keys = service
            .list(OperationId(0), 64)
            .unwrap()
            .into_iter()
            .map(|r| r.request_key)
            .collect::<Vec<_>>();
        loop {
            let key = service.issue_request_key().unwrap();
            if keys
                .iter()
                .all(|old| !crate::lease::same_stripe(*old, key.to_bytes()))
            {
                return key;
            }
        }
    }
    fn forward(
        service: &OperationService,
        f: &Fixture,
        name: &str,
        group: bool,
        before: impl FnOnce(),
    ) -> OperationId {
        let original = f.0.join(name);
        let output = f.0.join(format!("{name}-new"));
        fs::write(&original, name.as_bytes()).unwrap();
        let parent = DirectoryHandle::open(&f.0).unwrap();
        let m = fs::metadata(&original).unwrap();
        let id = FileIdentity {
            device: m.dev(),
            inode: m.ino(),
        };
        let intent = crate::OperationIntent {
            kind: OperationKind::Rename,
            sources: vec![FileReference {
                path: original.clone(),
                identity: id,
            }],
            destination: Some(Destination {
                directory: FileReference {
                    path: f.0.clone(),
                    identity: parent.identity(),
                },
                name: Some(output.file_name().unwrap().into()),
            }),
        };
        let run = |_: &dyn Fn(crate::MutationCheckpoint) -> std::io::Result<()>| {
            before();
            fs::rename(&original, &output).unwrap();
            parent.sync_entries().unwrap();
            let m = fs::metadata(&output).unwrap();
            (
                MutationExecution {
                    value: (),
                    effect: MutationEffect::Completed,
                    detail: "verified forward fixture".into(),
                },
                Some(NamespaceOutput {
                    name: output.file_name().unwrap().into(),
                    identity: id,
                }),
                Some(NamespaceReversalEvidence {
                    original_parent: parent.identity(),
                    output: NamespaceObservation {
                        metadata: CopyObservation {
                            file: id,
                            size: m.size(),
                            mtime_seconds: m.mtime(),
                            mtime_nanos: m.mtime_nsec() as u32,
                            ctime_seconds: m.ctime(),
                            ctime_nanos: m.ctime_nsec() as u32,
                        },
                        mode: m.mode(),
                        uid: m.uid(),
                        gid: m.gid(),
                        links: m.nlink(),
                    },
                }),
            )
        };
        let key = key(service);
        let journaled = if group {
            service.execute_mutation_reversible_group_member(key, intent, "batch member", run)
        } else {
            service.execute_mutation_reversible(key, intent, "single action", run)
        }
        .unwrap();
        assert!(journaled.record_error.is_none(), "{journaled:?}");
        journaled.id
    }
    fn ready(
        service: &OperationService,
        direction: ReversalDirection,
        id: OperationId,
    ) -> PreparedReversal {
        let RecentReversal::Available(plan) = service.prepare_recent_reversal(direction).unwrap()
        else {
            panic!("missing {direction:?} for {id:?}")
        };
        assert_eq!(plan.id(), id);
        assert_eq!(plan.direction(), direction);
        plan
    }
    fn apply(service: &OperationService, d: ReversalDirection, id: OperationId) {
        let plan = ready(service, d, id);
        assert!(matches!(
            service.apply_reversal(plan.clone()).unwrap(),
            crate::ReversalApplied::Undone | crate::ReversalApplied::Redone
        ));
        assert!(service.apply_reversal(plan).is_err());
    }
    #[test]
    fn admission_transaction_rejects_a_plan_superseded_after_preview() {
        let f = Fixture::new();
        let service = OperationService::new(f.open());
        let a = forward(&service, &f, "a", false, || {});
        let plan = ready(&service, ReversalDirection::Undo, a);
        let intent = OperationIntent {
            kind: OperationKind::Rename,
            sources: vec![FileReference {
                path: plan.from().into(),
                identity: plan.publication_output().identity,
            }],
            destination: Some(Destination {
                directory: FileReference {
                    path: plan.to().parent().unwrap().into(),
                    identity: DirectoryHandle::open(plan.to().parent().unwrap())
                        .unwrap()
                        .identity(),
                },
                name: Some(plan.to().file_name().unwrap().into()),
            }),
        };
        let link = ReversalLink {
            root: a,
            previous: a,
            direction: ReversalDirection::Undo,
        };
        {
            let store = service.lock().unwrap();
            validate_admission(
                &store.connection,
                store.schema_version,
                &intent,
                Some(link),
                plan.recent.as_ref().unwrap(),
            )
            .unwrap();
        }
        let b = forward(&service, &f, "b", false, || {});
        let key = key(&service);
        let count = service.list(OperationId(0), 64).unwrap().len();
        let result = service.lock().unwrap().begin_issued_with_scope(
            key,
            intent,
            Some(link),
            true,
            plan.recent.clone(),
        );
        assert!(matches!(result, Err(Error::StaleRevision)));
        assert_eq!(service.list(OperationId(0), 64).unwrap().len(), count);
        assert!(plan.from().exists());
        assert!(!plan.to().exists());
        ready(&service, ReversalDirection::Undo, b);
    }

    #[test]
    fn recent_lifo_survives_restart_and_new_forward_clears_redo() {
        let f = Fixture::new();
        let service = OperationService::new(f.open());
        assert!(matches!(
            service
                .prepare_recent_reversal(ReversalDirection::Undo)
                .unwrap(),
            RecentReversal::Empty
        ));
        let a = forward(&service, &f, "a", false, || {});
        let b = forward(&service, &f, "b", false, || {});
        apply(&service, ReversalDirection::Undo, b);
        apply(&service, ReversalDirection::Undo, a);
        assert!(matches!(
            service
                .prepare_recent_reversal(ReversalDirection::Undo)
                .unwrap(),
            RecentReversal::Empty
        ));
        drop(service);
        let service = OperationService::new(f.open());
        apply(&service, ReversalDirection::Redo, a);
        apply(&service, ReversalDirection::Redo, b);
        apply(&service, ReversalDirection::Undo, b);
        let stale = ready(&service, ReversalDirection::Redo, b);
        let c = forward(&service, &f, "c", false, || {});
        assert!(service.apply_reversal(stale).is_err());
        assert!(matches!(
            service
                .prepare_recent_reversal(ReversalDirection::Redo)
                .unwrap(),
            RecentReversal::Empty
        ));
        ready(&service, ReversalDirection::Undo, c);
    }
    #[test]
    fn completion_order_not_admission_and_manual_history_polarity() {
        let f = Fixture::new();
        let service = OperationService::new(f.open());
        let b = std::cell::Cell::new(OperationId(0));
        let a = forward(&service, &f, "a", false, || {
            b.set(forward(&service, &f, "b", false, || {}))
        });
        assert!(a.0 < b.get().0);
        ready(&service, ReversalDirection::Undo, a);
        let manual = service.prepare_reversal(b.get()).unwrap().unwrap();
        service.apply_reversal(manual).unwrap();
        ready(&service, ReversalDirection::Undo, a);
        ready(&service, ReversalDirection::Redo, b.get());
        apply(&service, ReversalDirection::Undo, a);
        ready(&service, ReversalDirection::Redo, a);
    }
    #[test]
    fn unsupported_group_and_expired_top_do_not_fall_through() {
        let f = Fixture::new();
        let service = OperationService::new(f.open());
        let a = forward(&service, &f, "a", false, || {});
        let grouped = forward(&service, &f, "batch", true, || {});
        assert!(matches!(
            service
                .prepare_recent_reversal(ReversalDirection::Undo)
                .unwrap(),
            RecentReversal::Unavailable
        ));
        assert!(service.prepare_reversal(grouped).unwrap().is_some());
        service
            .apply_reversal(service.prepare_reversal(grouped).unwrap().unwrap())
            .unwrap();
        ready(&service, ReversalDirection::Undo, a);
        service
            .retain_terminal(TerminalRetention { keep_recent: 0 })
            .unwrap();
        assert!(matches!(
            service
                .prepare_recent_reversal(ReversalDirection::Undo)
                .unwrap(),
            RecentReversal::Unavailable
        ));
    }
    #[test]
    fn busy_uncertain_and_occupied_namespace_never_select_an_older_root() {
        let f = Fixture::new();
        let service = OperationService::new(f.open());
        forward(&service, &f, "a", false, || {});
        let b = forward(&service, &f, "b", false, || {});
        let plan = ready(&service, ReversalDirection::Undo, b);
        let root = service.get(b).unwrap().unwrap();
        let lease = service
            .lock()
            .unwrap()
            .acquire_mutation_lease(root.request_key, false)
            .unwrap();
        assert!(matches!(
            service
                .prepare_recent_reversal(ReversalDirection::Undo)
                .unwrap(),
            RecentReversal::Unavailable
        ));
        drop(lease);
        fs::write(f.0.join("b"), b"foreign namespace").unwrap();
        assert!(service.apply_reversal(plan).is_err());
        assert_eq!(fs::read(f.0.join("b")).unwrap(), b"foreign namespace");
        ready(&service, ReversalDirection::Undo, b);
        fs::remove_file(f.0.join("b")).unwrap();
        let failed = catch_unwind(AssertUnwindSafe(|| {
            forward(&service, &f, "pending", false, || {
                panic!("crash before write")
            });
        }));
        assert!(failed.is_err());
        assert!(matches!(
            service
                .prepare_recent_reversal(ReversalDirection::Undo)
                .unwrap(),
            RecentReversal::Unavailable
        ));
        assert!(service.prepare_reversal(b).unwrap().is_some());
    }
    #[test]
    fn forward_completed_during_undo_cannot_resurrect_cleared_redo() {
        let f = Fixture::new();
        let service = OperationService::new(f.open());
        let a = forward(&service, &f, "a", false, || {});
        let plan = ready(&service, ReversalDirection::Undo, a);
        service
            .apply_reversal_with(plan, |request, checkpoint| {
                forward(&service, &f, "new", false, || {});
                jwm_file_core::reverse_namespace_checkpointed(request, checkpoint)
            })
            .unwrap();
        assert!(matches!(
            service
                .prepare_recent_reversal(ReversalDirection::Redo)
                .unwrap(),
            RecentReversal::Empty
        ));
        let latest = service
            .list(OperationId(0), 64)
            .unwrap()
            .into_iter()
            .find(|r| {
                r.intent
                    .sources
                    .first()
                    .is_some_and(|s| s.path == f.0.join("new"))
            })
            .unwrap();
        ready(&service, ReversalDirection::Undo, latest.id);
    }
    fn remove_v20(db: &Connection) {
        db.execute_batch(crate::tests::downgrade_sql!("PRAGMA user_version=19;"))
            .unwrap();
    }
    #[test]
    fn migration_preserves_manual_history_and_old_writer_completion_is_barrier() {
        let f = Fixture::new();
        let old = OperationService::new(f.open());
        let legacy = forward(&old, &f, "legacy", false, || {});
        {
            let mut store = old.lock().unwrap();
            remove_v20(&store.connection);
            store.schema_version = 19;
        }
        let service = OperationService::new(f.open());
        assert!(matches!(
            service
                .prepare_recent_reversal(ReversalDirection::Undo)
                .unwrap(),
            RecentReversal::Unavailable
        ));
        assert!(service.prepare_reversal(legacy).unwrap().is_some());
        let a = forward(&service, &f, "new", false, || {});
        ready(&service, ReversalDirection::Undo, a);
        forward(&old, &f, "old-writer", false, || {});
        assert!(matches!(
            service
                .prepare_recent_reversal(ReversalDirection::Undo)
                .unwrap(),
            RecentReversal::Unavailable
        ));
    }
    #[test]
    fn migration_with_only_proven_no_effect_rows_has_empty_boundary() {
        let f = Fixture::new();
        let mut store = f.open();
        let created = store
            .create(
                [23; 16],
                crate::OperationIntent {
                    kind: OperationKind::SetPermissions,
                    sources: vec![FileReference {
                        path: f.0.clone(),
                        identity: f.base().identity(),
                    }],
                    destination: None,
                },
            )
            .unwrap();
        let id = match created {
            crate::CreateResult::Created(r) => r.id,
            _ => unreachable!(),
        };
        store
            .transition(
                id,
                0,
                Transition {
                    state: OperationState::Cancelled,
                    effect: EffectState::NoChange,
                    cancellation: Some(crate::CancellationOrigin::User),
                    detail: "no effect".into(),
                },
            )
            .unwrap();
        remove_v20(&store.connection);
        drop(store);
        assert!(matches!(
            OperationService::new(f.open())
                .prepare_recent_reversal(ReversalDirection::Undo)
                .unwrap(),
            RecentReversal::Empty
        ));
    }
}
