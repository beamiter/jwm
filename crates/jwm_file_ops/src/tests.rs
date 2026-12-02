// Keep the old fixture's intended schema downgrade literal while removing the
// current global shortcut epoch consistently.
macro_rules! downgrade_sql {
    ($sql:literal) => {
        concat!("DROP TRIGGER guard_rename_batch_leaf_inverse; DROP TRIGGER mark_rename_batch_legacy_inverse; DROP TRIGGER keep_rename_batch_family; DROP TRIGGER rename_batch_inverse_root_immutable; DROP TRIGGER rename_batch_inverse_slot_immutable; DROP TRIGGER rename_batch_inverse_logical_root; DROP VIEW rename_batch_family; DROP TABLE rename_batch_inverse_slots; DROP TABLE rename_batch_inverse_roots; DROP TABLE rename_batch_legacy_inverses; DROP TABLE rename_batch_member_protocol; DROP TRIGGER keep_rename_batch; DROP TRIGGER rename_batch_plan_immutable; DROP TRIGGER rename_batch_root_immutable; DROP TABLE rename_batch_members; DROP TABLE rename_batch_roots; DROP TABLE rename_batch_prune; DROP TRIGGER keep_held_copy_undo; DROP VIEW held_copy_undo; DROP TRIGGER recent_copy_undo_supported; DROP TABLE copy_undo_proof; DROP TRIGGER recent_reversal_completed; DROP TABLE recent_reversal_admission; DROP TABLE recent_reversal_roots; DROP TABLE recent_reversal_control;", $sql)
    };
}
pub(crate) use downgrade_sql;

use super::*;
use jwm_file_core::NamespaceObservation;
use std::{
    fs,
    os::unix::{
        ffi::OsStringExt,
        fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    },
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) struct Fixture(pub(crate) PathBuf);
impl Fixture {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "jwm-ops-{}-{now}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
    pub(crate) fn base(&self) -> DirectoryHandle {
        DirectoryHandle::open(&self.0).unwrap()
    }
    pub(crate) fn open(&self) -> OperationStore {
        OperationStore::open(&self.base()).unwrap()
    }
    pub(crate) fn database(&self) -> PathBuf {
        self.0.join("jwm-files-operations-v1/operations.sqlite3")
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn intent() -> OperationIntent {
    OperationIntent {
        kind: OperationKind::Copy,
        sources: vec![FileReference {
            path: PathBuf::from(OsString::from_vec(b"/source-\xff".to_vec())),
            identity: FileIdentity {
                device: u64::MAX,
                inode: u64::MAX - 1,
            },
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: PathBuf::from("/destination"),
                identity: FileIdentity {
                    device: 7,
                    inode: 9,
                },
            },
            name: Some(OsString::from_vec(b"target-\xfe".to_vec())),
        }),
    }
}
fn created(store: &mut OperationStore, key: u8) -> OperationRecord {
    match store.create([key; 16], intent()).unwrap() {
        CreateResult::Created(record) => record,
        other => panic!("unexpected {other:?}"),
    }
}
fn change(state: OperationState, effect: EffectState) -> Transition {
    Transition {
        state,
        effect,
        cancellation: None,
        detail: String::new(),
    }
}
fn apply(
    store: &mut OperationStore,
    record: &OperationRecord,
    next: Transition,
) -> OperationRecord {
    match store.transition(record.id, record.revision, next).unwrap() {
        TransitionResult::Applied(next) => next,
        other => panic!("unexpected {other:?}"),
    }
}

fn rename_intent() -> OperationIntent {
    OperationIntent {
        kind: OperationKind::Rename,
        ..intent()
    }
}

pub(crate) fn record_reversible_move(
    service: &OperationService,
    original: &Path,
    actual: &Path,
    kind: OperationKind,
) -> OperationId {
    let source_parent = DirectoryHandle::open(original.parent().unwrap()).unwrap();
    let target_parent = DirectoryHandle::open(actual.parent().unwrap()).unwrap();
    let file_identity = |path: &Path| {
        let metadata = fs::symlink_metadata(path).unwrap();
        FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    };
    let intent = OperationIntent {
        kind,
        sources: vec![FileReference {
            path: original.into(),
            identity: file_identity(original),
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: actual.parent().unwrap().into(),
                identity: file_identity(actual.parent().unwrap()),
            },
            name: Some(actual.file_name().unwrap().into()),
        }),
    };
    let operation = service
        .execute_mutation_reversible(
            service.issue_request_key().unwrap(),
            intent,
            "fixture",
            |_| {
                fs::rename(original, actual).unwrap();
                source_parent.sync_entries().unwrap();
                target_parent.sync_entries().unwrap();
                let metadata = fs::symlink_metadata(actual).unwrap();
                let file = file_identity(actual);
                (
                    MutationExecution {
                        value: (),
                        effect: MutationEffect::Completed,
                        detail: String::new(),
                    },
                    Some(NamespaceOutput {
                        name: actual.file_name().unwrap().into(),
                        identity: file,
                    }),
                    Some(NamespaceReversalEvidence {
                        original_parent: file_identity(original.parent().unwrap()),
                        output: NamespaceObservation {
                            metadata: CopyObservation {
                                file,
                                size: metadata.size(),
                                mtime_seconds: metadata.mtime(),
                                mtime_nanos: metadata.mtime_nsec() as u32,
                                ctime_seconds: metadata.ctime(),
                                ctime_nanos: metadata.ctime_nsec() as u32,
                            },
                            mode: metadata.mode(),
                            uid: metadata.uid(),
                            gid: metadata.gid(),
                            links: metadata.nlink(),
                        },
                    }),
                )
            },
        )
        .unwrap();
    assert!(operation.record_error.is_none(), "{operation:?}");
    operation.id
}

#[test]
fn namespace_reversal_survives_reopen_and_refuses_stale_or_occupied_endpoints() {
    let fixture = Fixture::new();
    let destination = fixture.0.join("destination");
    fs::create_dir(&destination).unwrap();
    let original = fixture.0.join("original");
    let published = destination.join(OsString::from_vec(b"chosen-\xff".to_vec()));
    fs::write(&original, b"exact payload").unwrap();
    let inode = fs::metadata(&original).unwrap().ino();
    let service = OperationService::new(fixture.open());
    let root = record_reversible_move(&service, &original, &published, OperationKind::Move);
    drop(service);
    let service = OperationService::new(fixture.open());
    let undo = service.prepare_reversal(root).unwrap().unwrap();
    assert_eq!(undo.direction(), ReversalDirection::Undo);
    assert_eq!(
        (undo.from(), undo.to()),
        (published.as_path(), original.as_path())
    );
    fs::write(&original, b"external occupant").unwrap();
    assert!(service.apply_reversal(undo.clone()).is_err());
    assert_eq!(fs::read(&original).unwrap(), b"external occupant");
    assert_eq!(service.list(root, 10).unwrap().len(), 0);
    fs::remove_file(&original).unwrap();
    assert!(matches!(
        service.apply_reversal(undo.clone()).unwrap(),
        ReversalApplied::Undone
    ));
    assert_eq!(fs::metadata(&original).unwrap().ino(), inode);
    assert!(!published.exists());
    let child = service.list(root, 10).unwrap().remove(0);
    assert_eq!(
        child.reversal_link,
        Some(ReversalLink {
            root,
            previous: root,
            direction: ReversalDirection::Undo
        })
    );
    assert!(service.prepare_reversal(child.id).unwrap().is_none());
    assert!(matches!(
        service.apply_reversal(undo),
        Err(Error::StaleRevision)
    ));
    service
        .retain_terminal(TerminalRetention { keep_recent: 1 })
        .unwrap();
    let redo = service.prepare_reversal(root).unwrap().unwrap();
    assert_eq!(redo.direction(), ReversalDirection::Redo);
    assert!(matches!(
        service.apply_reversal(redo).unwrap(),
        ReversalApplied::Redone
    ));
    assert_eq!(fs::metadata(&published).unwrap().ino(), inode);
    let redo_child = service.list(child.id, 10).unwrap().remove(0);
    assert_eq!(
        redo_child.reversal_link,
        Some(ReversalLink {
            root,
            previous: child.id,
            direction: ReversalDirection::Redo
        })
    );
    fs::write(&published, b"content changed after redo").unwrap();
    let next = service.prepare_reversal(root).unwrap().unwrap();
    assert!(service.apply_reversal(next).is_err());
    assert_eq!(fs::read(&published).unwrap(), b"content changed after redo");
    assert!(!original.exists());
    assert_eq!(service.list(redo_child.id, 10).unwrap().len(), 0);
}

#[test]
fn namespace_reversal_preserves_incomplete_lineage_when_the_final_record_fails() {
    let fixture = Fixture::new();
    let original = fixture.0.join("original");
    let renamed = fixture.0.join("renamed");
    fs::write(&original, b"exact payload").unwrap();
    let service = OperationService::new(fixture.open());
    let root = record_reversible_move(&service, &original, &renamed, OperationKind::Rename);
    let undo = service.prepare_reversal(root).unwrap().unwrap();
    service
        .lock()
        .unwrap()
        .connection
        .execute_batch(
            "CREATE TRIGGER fail_reverse_receipt BEFORE UPDATE ON operations WHEN new.state=4
         BEGIN SELECT RAISE(ABORT,'reversal fixture'); END",
        )
        .unwrap();
    assert!(matches!(
        service.apply_reversal(undo).unwrap(),
        ReversalApplied::NeedsReview(_)
    ));
    assert_eq!(fs::read(&original).unwrap(), b"exact payload");
    assert!(!renamed.exists());
    drop(service);
    let service = OperationService::new(fixture.open());
    assert!(service.prepare_reversal(root).unwrap().is_none());
    let child = service.list(root, 10).unwrap().remove(0);
    assert_eq!(child.state, OperationState::Committing);
    assert_eq!(child.reversal_link.unwrap().previous, root);
    assert_eq!(
        service
            .retain_terminal(TerminalRetention { keep_recent: 0 })
            .unwrap()
            .remaining_records,
        2
    );
}

#[test]
fn v5_migration_keeps_completed_namespace_records_without_granting_reversal() {
    let fixture = Fixture::new();
    let service = OperationService::new(fixture.open());
    let result = service
        .execute_mutation(
            service.issue_request_key().unwrap(),
            rename_intent(),
            || MutationExecution {
                value: (),
                effect: MutationEffect::Completed,
                detail: "existing verified rename".into(),
            },
        )
        .unwrap();
    assert!(result.record_error.is_none());
    let before = service.get(result.id).unwrap().unwrap();
    assert!(before.lease_identity.is_some());
    drop(service);
    Connection::open(fixture.database())
        .unwrap()
        .execute_batch(downgrade_sql!(
            "DROP TABLE superseded_tree_retirement;
             DROP TABLE held_restaging;
             DROP TABLE restaging_attempt;
             DROP TABLE move_tree_retirement_link;
             ALTER TABLE tree_copy_stage DROP COLUMN hard_links;
             ALTER TABLE move_tree_retirement DROP COLUMN link_count;
             DROP TABLE move_symlink_transfer;
             DROP TABLE move_regular_retirement;
             DROP TABLE move_tree_retirement_parent;
             DROP TABLE move_tree_retirement;
             DROP TABLE move_tree_transfer;
             DROP TABLE tree_copy_member_stage;
             DROP TABLE tree_copy_stage;
             DROP TABLE move_regular_transfer;
             DROP TABLE copy_sync_receipt;
             DROP TABLE copy_staging;
             DROP TABLE namespace_reversal_sync;
             DROP TABLE namespace_reversal_link;
             DROP TABLE namespace_reversal_proof;
             PRAGMA user_version=5;"
        ))
        .unwrap();
    let old = OperationStore::open_existing(&fixture.base())
        .unwrap()
        .unwrap();
    assert_eq!(old.get(result.id).unwrap().as_ref(), Some(&before));
    drop(old);
    let migrated = OperationService::new(fixture.open());
    assert_eq!(migrated.get(result.id).unwrap(), Some(before));
    assert!(migrated.prepare_reversal(result.id).unwrap().is_none());
}

#[test]
fn namespace_work_observes_a_durable_gate_and_issued_key_cannot_replay() {
    let fixture = Fixture::new();
    let original = fixture.0.join("original");
    let target = fixture.0.join("target");
    fs::write(&original, b"exact payload").unwrap();
    let service = OperationService::new(fixture.open());
    let key = service.issue_request_key().unwrap();
    let outcome = service
        .execute_mutation(key, rename_intent(), || {
            let records = service.list(OperationId(0), 1).unwrap();
            assert_eq!(records[0].state, OperationState::Committing);
            assert_eq!(
                fixture.open().get(records[0].id).unwrap(),
                Some(records[0].clone())
            );
            fs::rename(&original, &target).unwrap();
            fixture.base().sync_entries().unwrap();
            MutationExecution {
                value: target.clone(),
                effect: MutationEffect::Completed,
                detail: "verified namespace".into(),
            }
        })
        .unwrap();
    assert!(outcome.record_error.is_none());
    assert_eq!(fs::read(outcome.execution.value).unwrap(), b"exact payload");
    assert_eq!(
        service.get(outcome.id).unwrap().unwrap().state,
        OperationState::Completed
    );
    assert!(service.prepare_reversal(outcome.id).unwrap().is_none());
    let replay = service.execute_mutation(key, rename_intent(), || -> MutationExecution<()> {
        panic!("a recorded namespace mutation replayed")
    });
    assert!(matches!(replay, Err(MutationAdmissionError::Known(id)) if id == outcome.id));
}

#[test]
fn pre_gate_persistence_error_refuses_work_and_final_error_keeps_the_receipt() {
    let fixture = Fixture::new();
    let store = fixture.open();
    store
        .connection
        .execute_batch(
            "CREATE TRIGGER fail_gate BEFORE UPDATE ON operations WHEN new.state=3
         BEGIN SELECT RAISE(ABORT,'gate fixture'); END",
        )
        .unwrap();
    let service = OperationService::new(store);
    let pre = service.execute_mutation(
        service.issue_request_key().unwrap(),
        rename_intent(),
        || -> MutationExecution<()> { panic!("unconfirmed gate invoked executor") },
    );
    assert!(matches!(pre, Err(MutationAdmissionError::Store(_))));
    let peer = fixture.open();
    peer.connection
        .execute_batch(
            "DROP TRIGGER fail_gate;
         CREATE TRIGGER fail_completion BEFORE UPDATE ON operations WHEN new.state=4
         BEGIN SELECT RAISE(ABORT,'completion fixture'); END",
        )
        .unwrap();
    let request = rename_intent();
    let destination = request.destination.as_ref().unwrap();
    let output = NamespaceOutput {
        name: destination.name.clone().unwrap(),
        identity: destination.directory.identity,
    };
    let outcome = service
        .execute_mutation_with_output(service.issue_request_key().unwrap(), request, || {
            (
                MutationExecution {
                    value: "confirmed filesystem receipt",
                    effect: MutationEffect::Completed,
                    detail: String::new(),
                },
                Some(output),
            )
        })
        .unwrap();
    assert_eq!(outcome.execution.value, "confirmed filesystem receipt");
    assert!(outcome.record_error.is_some());
    let retained = service.get(outcome.id).unwrap().unwrap();
    assert_eq!(retained.state, OperationState::Committing);
    assert_eq!(retained.effect, EffectState::Uncertain);
    assert!(retained.namespace_output.is_none());
}

#[test]
fn uncertain_namespace_detail_remains_reviewable_and_utf8_bounded() {
    let fixture = Fixture::new();
    let service = OperationService::new(fixture.open());
    let detail = "暂存路径".repeat(MAX_DETAIL_BYTES);
    let outcome = service
        .execute_mutation(
            service.issue_request_key().unwrap(),
            rename_intent(),
            || MutationExecution {
                value: (),
                effect: MutationEffect::NeedsReview,
                detail: detail.clone(),
            },
        )
        .unwrap();
    assert_eq!(outcome.execution.detail, detail);
    assert!(outcome.record_error.is_none());
    let record = service
        .recovery_candidates(OperationId(0), 1)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(record.state, OperationState::NeedsRecovery);
    assert!(record.detail.ends_with("[truncated]"));
    assert!(record.detail.len() <= MAX_DETAIL_BYTES);
}

#[test]
fn namespace_review_distinguishes_exact_current_identity_without_advancing_state() {
    use NamespaceDestinationReview::*;
    let fixture = Fixture::new();
    let parent = fixture.0.join("parent");
    fs::create_dir(&parent).unwrap();
    let source = parent.join("original");
    let target = parent.join("新名字");
    fs::write(&source, b"contents").unwrap();
    let metadata = fs::metadata(&source).unwrap();
    let source_identity = FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    let parent_identity = DirectoryHandle::open(&parent).unwrap().identity();
    let intent = OperationIntent {
        kind: OperationKind::Rename,
        sources: vec![FileReference {
            path: source.clone(),
            identity: source_identity,
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: parent.clone(),
                identity: parent_identity,
            },
            name: Some("新名字".into()),
        }),
    };
    let service = OperationService::new(fixture.open());
    let result = service
        .execute_mutation(service.issue_request_key().unwrap(), intent, || {
            fs::rename(&source, &target).unwrap();
            MutationExecution {
                value: (),
                effect: MutationEffect::NeedsReview,
                detail: "confirmed rename, sync unconfirmed".into(),
            }
        })
        .unwrap();
    assert!(result.record_error.is_none());
    let saved = service.get(result.id).unwrap().unwrap();
    let observe = || {
        service
            .snapshot_namespace_review(result.id)
            .unwrap()
            .inspect()
    };
    assert_eq!(
        observe(),
        DestinationPresent {
            matches_source: Some(true)
        }
    );
    fs::rename(&target, parent.join("hold-original")).unwrap();
    assert_eq!(observe(), DestinationAbsent);
    symlink("hold-original", &target).unwrap();
    assert_eq!(
        observe(),
        DestinationPresent {
            matches_source: Some(false)
        }
    );
    fs::rename(&parent, fixture.0.join("hold-parent")).unwrap();
    fs::create_dir(&parent).unwrap();
    assert_eq!(observe(), ParentChanged);
    assert_eq!(service.get(result.id).unwrap(), Some(saved));
}

#[test]
fn native_intent_persists_and_request_key_retries_are_explicit() {
    let f = Fixture::new();
    let mut store = f.open();
    let original = created(&mut store, 1);
    assert_eq!(original.intent, intent());
    assert_eq!(
        store.create([1; 16], intent()).unwrap(),
        CreateResult::Known(original.clone())
    );
    let mut different = intent();
    different.sources[0].identity.inode = 2;
    assert!(matches!(
        store.create([1; 16], different),
        Err(Error::RequestKeyConflict)
    ));
    drop(store);
    let mut reopened = f.open();
    assert_eq!(reopened.get(original.id).unwrap(), Some(original.clone()));
    assert_eq!(
        reopened.create([1; 16], intent()).unwrap(),
        CreateResult::Known(original)
    );
    assert!(created(&mut reopened, 2).id.0 > 1);
}

#[test]
fn durable_transition_history_rejects_stale_and_terminal_replays() {
    let f = Fixture::new();
    let mut store = f.open();
    let start = created(&mut store, 1);
    let prepared = change(OperationState::Prepared, EffectState::NoChange);
    let record = apply(&mut store, &start, prepared.clone());
    assert_eq!(
        store.transition(start.id, 0, prepared).unwrap(),
        TransitionResult::Known(record.clone())
    );
    assert!(matches!(
        store.transition(
            start.id,
            0,
            change(OperationState::Running, EffectState::NoChange)
        ),
        Err(Error::StaleRevision)
    ));
    let record = apply(
        &mut store,
        &record,
        change(OperationState::Running, EffectState::NoChange),
    );
    let record = apply(
        &mut store,
        &record,
        change(OperationState::Committing, EffectState::Uncertain),
    );
    assert!(matches!(
        store.transition(
            record.id,
            record.revision,
            change(OperationState::Completed, EffectState::Uncertain)
        ),
        Err(Error::InvalidTransition)
    ));
    let done = apply(
        &mut store,
        &record,
        change(OperationState::Completed, EffectState::Confirmed),
    );
    assert!(done.state.is_terminal());
    assert!(matches!(
        store.transition(
            done.id,
            done.revision,
            change(OperationState::Running, EffectState::NoChange)
        ),
        Err(Error::InvalidTransition)
    ));
    drop(store);
    let reopened = f.open();
    assert_eq!(reopened.get(done.id).unwrap(), Some(done));
    let history = reopened.history(start.id).unwrap();
    assert_eq!(history.len(), 5);
    assert_eq!(
        history
            .iter()
            .map(|event| event.revision)
            .collect::<Vec<_>>(),
        vec![0, 1, 2, 3, 4]
    );
    assert!(
        reopened
            .recovery_candidates(OperationId(0), 100)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn committing_reopens_as_uncertain_and_recovery_queries_are_read_only() {
    let f = Fixture::new();
    let mut store = f.open();
    let record = created(&mut store, 1);
    let record = apply(
        &mut store,
        &record,
        change(OperationState::Prepared, EffectState::NoChange),
    );
    let record = apply(
        &mut store,
        &record,
        change(OperationState::Running, EffectState::NoChange),
    );
    let record = apply(
        &mut store,
        &record,
        change(OperationState::Committing, EffectState::Uncertain),
    );
    drop(store);
    let mut reopened = f.open();
    assert_eq!(
        reopened.recovery_candidates(OperationId(0), 1).unwrap(),
        vec![record.clone()]
    );
    assert_eq!(reopened.get(record.id).unwrap(), Some(record.clone()));
    let recovery = apply(
        &mut reopened,
        &record,
        change(OperationState::NeedsRecovery, EffectState::Uncertain),
    );
    assert_eq!(recovery.effect, EffectState::Uncertain);
    let mut cancellation = change(OperationState::Cancelled, EffectState::NoChange);
    cancellation.cancellation = Some(CancellationOrigin::System);
    let resolved = apply(&mut reopened, &recovery, cancellation);
    assert_eq!(resolved.cancellation, Some(CancellationOrigin::System));
}

#[test]
fn prepublication_failures_and_cancellation_require_no_change_claim() {
    for cancelled in [false, true] {
        let f = Fixture::new();
        let mut store = f.open();
        let record = created(&mut store, 1);
        let record = apply(
            &mut store,
            &record,
            change(OperationState::Prepared, EffectState::NoChange),
        );
        let record = apply(
            &mut store,
            &record,
            change(OperationState::Running, EffectState::NoChange),
        );
        let record = apply(
            &mut store,
            &record,
            change(OperationState::Committing, EffectState::Uncertain),
        );
        let mut next = change(
            if cancelled {
                OperationState::Cancelled
            } else {
                OperationState::Failed
            },
            EffectState::Uncertain,
        );
        if cancelled {
            next.cancellation = Some(CancellationOrigin::User);
        }
        assert!(matches!(
            store.transition(record.id, record.revision, next.clone()),
            Err(Error::InvalidTransition)
        ));
        next.effect = EffectState::NoChange;
        let resolved = apply(&mut store, &record, next);
        assert!(resolved.state.is_terminal());
    }
}

#[test]
fn paging_and_history_budgets_preserve_ambiguous_operations() {
    let f = Fixture::new();
    let mut store = f.open();
    let first = created(&mut store, 1);
    let second = created(&mut store, 2);
    assert_eq!(store.list(OperationId(0), 1).unwrap(), vec![first.clone()]);
    assert_eq!(store.list(first.id, 1).unwrap(), vec![second]);
    assert!(matches!(
        store.list(OperationId(0), 101),
        Err(Error::InvalidPage)
    ));
    let mut record = first;
    while record.revision < 63 {
        let state = if record.state == OperationState::NeedsRecovery {
            OperationState::Prepared
        } else {
            OperationState::NeedsRecovery
        };
        record = apply(&mut store, &record, change(state, EffectState::NoChange));
    }
    assert!(matches!(
        store.transition(
            record.id,
            record.revision,
            change(OperationState::Prepared, EffectState::NoChange)
        ),
        Err(Error::HistoryLimit)
    ));
    assert_eq!(store.history(record.id).unwrap().len(), MAX_HISTORY);
    assert_eq!(store.get(record.id).unwrap(), Some(record));
}

#[test]
fn shared_connections_and_private_namespace_reject_unsafe_artifacts() {
    let f = Fixture::new();
    let store = f.open();
    let second = OperationStore::open(&f.base()).unwrap();
    assert!(second.list(OperationId(0), 1).unwrap().is_empty());
    drop(second);
    assert_eq!(
        fs::metadata(f.database()).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(f.database().parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    drop(store);
    let victim = f.0.join("victim");
    fs::write(&victim, b"untouched").unwrap();
    let database = f.database();
    fs::remove_file(&database).unwrap();
    symlink(&victim, &database).unwrap();
    assert!(OperationStore::open(&f.base()).is_err());
    assert_eq!(fs::read(&victim).unwrap(), b"untouched");
    fs::remove_file(&database).unwrap();
    fs::hard_link(&victim, &database).unwrap();
    assert!(OperationStore::open(&f.base()).is_err());
    assert_eq!(fs::read(&victim).unwrap(), b"untouched");
}

#[test]
fn unknown_schema_is_preserved_and_wal_is_enabled() {
    let f = Fixture::new();
    let store = f.open();
    assert_eq!(
        store
            .connection
            .query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "wal"
    );
    assert_eq!(
        store
            .connection
            .query_row("PRAGMA synchronous", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        2
    );
    drop(store);
    let db = Connection::open(f.database()).unwrap();
    db.pragma_update(None, "user_version", 99).unwrap();
    drop(db);
    let before = fs::read(f.database()).unwrap();
    assert!(matches!(
        OperationStore::open(&f.base()),
        Err(Error::UnsupportedSchema)
    ));
    assert_eq!(fs::read(f.database()).unwrap(), before);
}

#[test]
fn invalid_native_paths_and_oversized_details_never_enter_store() {
    let f = Fixture::new();
    let mut store = f.open();
    let mut bad = intent();
    bad.sources[0].path = PathBuf::from("/safe/../other");
    assert!(matches!(
        store.create([1; 16], bad),
        Err(Error::InvalidIntent)
    ));
    let record = created(&mut store, 1);
    let mut next = change(OperationState::Prepared, EffectState::NoChange);
    next.detail = "x".repeat(MAX_DETAIL_BYTES + 1);
    assert!(matches!(
        store.transition(record.id, 0, next),
        Err(Error::InvalidTransition)
    ));
    assert_eq!(store.history(record.id).unwrap().len(), 1);
}

#[test]
fn operation_budget_rejects_new_intents_without_recycling_old_ids() {
    let f = Fixture::new();
    let mut store = f.open();
    let original = created(&mut store, 1);
    let transaction = store.connection.transaction().unwrap();
    for _ in 1..MAX_OPERATIONS {
        transaction.execute(
            "INSERT INTO operations(request_key,kind,state,revision,effect,cancellation,detail,created_at,updated_at)
             VALUES(randomblob(16),2,0,0,0,NULL,'',unixepoch(),unixepoch())", [],
        ).unwrap();
    }
    transaction.commit().unwrap();
    assert!(matches!(
        store.create([2; 16], intent()),
        Err(Error::Capacity)
    ));
    assert_eq!(
        store.create([1; 16], intent()).unwrap(),
        CreateResult::Known(original.clone())
    );
    assert_eq!(store.get(original.id).unwrap(), Some(original));
}

#[test]
fn path_backed_sqlite_rejects_writable_ancestry_and_sidecar_links() {
    let f = Fixture::new();
    let nested = f.0.join("private");
    fs::DirBuilder::new().mode(0o700).create(&nested).unwrap();
    fs::set_permissions(&f.0, fs::Permissions::from_mode(0o777)).unwrap();
    let base = DirectoryHandle::open(&nested).unwrap();
    assert!(matches!(
        OperationStore::open(&base),
        Err(Error::UnsafeStorage)
    ));
    fs::set_permissions(&f.0, fs::Permissions::from_mode(0o700)).unwrap();
    let store = f.open();
    drop(store);
    let victim = f.0.join("victim");
    fs::write(&victim, b"untouched sidecar").unwrap();
    symlink(
        &victim,
        f.database().with_file_name("operations.sqlite3-wal"),
    )
    .unwrap();
    assert!(matches!(
        OperationStore::open(&f.base()),
        Err(Error::UnsafeStorage)
    ));
    assert_eq!(fs::read(victim).unwrap(), b"untouched sidecar");
}

#[test]
#[ignore = "internal subprocess used by crash_reopen_preserves_each_committed_prefix"]
fn abrupt_writer_child() {
    let root = std::env::var_os("JWM_OPS_CRASH_ROOT").unwrap();
    let phase: usize = std::env::var("JWM_OPS_CRASH_PHASE")
        .unwrap()
        .parse()
        .unwrap();
    let base = DirectoryHandle::open(Path::new(&root)).unwrap();
    let mut store = OperationStore::open(&base).unwrap();
    let mut record = created(&mut store, 1);
    let steps = [
        change(OperationState::Prepared, EffectState::NoChange),
        change(OperationState::Running, EffectState::NoChange),
        change(OperationState::Committing, EffectState::Uncertain),
        change(OperationState::Completed, EffectState::Confirmed),
    ];
    for step in steps.into_iter().take(phase) {
        record = apply(&mut store, &record, step);
    }
    // Leave a real SQLite writer transaction unfinished. process::exit skips
    // Rust destructors, including Connection close and transaction rollback.
    store
        .connection
        .execute_batch("BEGIN IMMEDIATE; UPDATE operations SET detail='uncommitted';")
        .unwrap();
    std::process::exit(77);
}

#[test]
fn crash_reopen_preserves_each_committed_prefix() {
    let states = [
        OperationState::Created,
        OperationState::Prepared,
        OperationState::Running,
        OperationState::Committing,
        OperationState::Completed,
    ];
    for (phase, state) in states.into_iter().enumerate() {
        let f = Fixture::new();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "tests::abrupt_writer_child",
                "--exact",
                "--ignored",
                "--test-threads=1",
            ])
            .env("JWM_OPS_CRASH_ROOT", &f.0)
            .env("JWM_OPS_CRASH_PHASE", phase.to_string())
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(77));
        let store = f.open();
        let records = store.list(OperationId(0), 1).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].state, state);
        assert_eq!(records[0].revision, phase as u32);
        assert!(records[0].detail.is_empty());
        assert_eq!(store.history(records[0].id).unwrap().len(), phase + 1);
    }
}

#[test]
#[ignore = "internal subprocess for namespace crash acceptance"]
fn crash_after_namespace_rename_child() {
    let root = PathBuf::from(std::env::var_os("JWM_OPS_NAMESPACE_FIXTURE").unwrap());
    let original = root.join("original");
    let target = root.join("target");
    let parent = DirectoryHandle::open(&root).unwrap();
    let file = fs::symlink_metadata(&original).unwrap();
    let service = OperationService::new(OperationStore::open(&parent).unwrap());
    let intent = OperationIntent {
        kind: OperationKind::Rename,
        sources: vec![FileReference {
            path: original.clone(),
            identity: FileIdentity {
                device: file.dev(),
                inode: file.ino(),
            },
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: root,
                identity: parent.identity(),
            },
            name: Some("target".into()),
        }),
    };
    let key = service.issue_request_key().unwrap();
    let _ = service.execute_mutation(key, intent, || -> MutationExecution<()> {
        fs::rename(&original, &target).unwrap();
        parent.sync_entries().unwrap();
        std::process::exit(77);
    });
    panic!("failed to reach the namespace mutation");
}

#[test]
fn real_namespace_change_survives_restart_as_uncertain_without_replay() {
    let f = Fixture::new();
    fs::write(f.0.join("original"), b"crash fixture").unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "tests::crash_after_namespace_rename_child",
            "--exact",
            "--ignored",
        ])
        .env("JWM_OPS_NAMESPACE_FIXTURE", &f.0)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(77));
    let service = OperationService::new(f.open());
    let record = service
        .recovery_candidates(OperationId(0), 1)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(record.state, OperationState::Committing);
    let key = IssuedRequestKey::from_bytes(record.request_key).unwrap();
    let reviewed = service
        .snapshot_namespace_review(record.id)
        .unwrap()
        .inspect();
    assert_eq!(
        reviewed,
        NamespaceDestinationReview::DestinationPresent {
            matches_source: Some(true)
        }
    );
    assert!(matches!(
        service.execute_mutation(key, record.intent.clone(), || -> MutationExecution<()> {
            panic!("recovery must not replay a committing rename")
        }),
        Err(MutationAdmissionError::Known(id)) if id == record.id
    ));
    assert_eq!(fs::read(f.0.join("target")).unwrap(), b"crash fixture");
    assert!(!f.0.join("original").exists());
    assert_eq!(service.get(record.id).unwrap(), Some(record));
}

fn file_identity(path: &Path) -> FileIdentity {
    let metadata = fs::symlink_metadata(path).unwrap();
    FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    }
}

#[test]
#[ignore = "internal subprocess for leased unpublished recovery acceptance"]
fn leased_unpublished_copy_child() {
    use crate::LocalCopyRequest;
    use jwm_file_core::{Cancellation, CopyDestination, CopyProgress, CopySource};
    use std::io::Read;
    let fixture = PathBuf::from(std::env::var_os("JWM_OPS_LEASED_RECOVERY_FIXTURE").unwrap());
    let parent = DirectoryHandle::open(&fixture).unwrap();
    let service = OperationService::new(OperationStore::open(&parent).unwrap());
    let request = LocalCopyRequest {
        request_key: service.issue_request_key().unwrap(),
        source: CopySource {
            parent: &parent,
            displayed_parent: &fixture,
            name: "original".as_ref(),
            expected_file: file_identity(&fixture.join("original")),
        },
        destination: CopyDestination {
            displayed_parent: &fixture,
            name: "copied".as_ref(),
        },
        target: &parent,
        journal_paths: None,
        cancellation_origin: CancellationOrigin::System,
    };
    let result = service.execute_local_copy(request, &Cancellation::default(), &|progress| {
        if matches!(progress, CopyProgress::Staging { .. }) {
            fs::write(fixture.join("ready"), b"lease held").unwrap();
            io::stdin().read_exact(&mut [0]).unwrap();
            std::process::exit(77);
        }
    });
    panic!("failed to reach copy staging: {result:?}");
}

#[test]
fn recovery_never_offers_live_work_and_closes_an_interrupted_unpublished_copy_once() {
    use std::{
        io::Write,
        os::unix::fs::OpenOptionsExt,
        process::{Child, Command, Stdio},
        time::{Duration, Instant},
    };
    struct RunningChild(Child);
    impl Drop for RunningChild {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }
    let f = Fixture::new();
    fs::write(f.0.join("original"), b"preserve original").unwrap();
    let mut child = RunningChild(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "tests::leased_unpublished_copy_child",
                "--exact",
                "--ignored",
            ])
            .env("JWM_OPS_LEASED_RECOVERY_FIXTURE", &f.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !f.0.join("ready").exists() {
        assert!(Instant::now() < deadline);
        assert!(child.0.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(10));
    }
    let readonly =
        OperationService::new(OperationStore::open_existing(&f.base()).unwrap().unwrap());
    let running = readonly
        .recovery_candidates(OperationId(0), 1)
        .unwrap()
        .pop()
        .unwrap();
    assert!(running.lease_identity.is_some());
    assert_eq!(running.state, OperationState::Running);
    assert!(readonly.prepare_recovery(running.id).unwrap().is_none());

    // Replacing the pathname with an unlocked inode must not prove that the
    // worker holding the real lease has stopped.
    let lease_dir = f.database().parent().unwrap().join(crate::lease::DIRECTORY);
    let stripe = fs::read_dir(lease_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let parked = f.0.join("parked-lease");
    fs::rename(&stripe, &parked).unwrap();
    fs::File::options()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&stripe)
        .unwrap();
    assert_ne!(Some(file_identity(&stripe)), running.lease_identity);
    assert!(readonly.prepare_recovery(running.id).unwrap().is_none());
    fs::remove_file(&stripe).unwrap();
    fs::rename(parked, stripe).unwrap();
    child.0.stdin.take().unwrap().write_all(&[1]).unwrap();
    assert_eq!(child.0.wait().unwrap().code(), Some(77));
    let approved = readonly.prepare_recovery(running.id).unwrap().unwrap();
    assert_eq!(approved.action(), &RecoveryAction::CloseUnpublished);
    let service = OperationService::new(f.open());
    assert!(matches!(
        service.apply_recovery(approved.clone()).unwrap(),
        RecoveryApplied::ClosedUnpublished
    ));
    assert!(matches!(
        service.apply_recovery(approved),
        Err(Error::StaleRevision)
    ));
    let closed = service.get(running.id).unwrap().unwrap();
    assert_eq!(closed.state, OperationState::Cancelled);
    assert_eq!(
        closed.recovery_resolution,
        Some(RecoveryResolution::ClosedUnpublished)
    );
    assert!(!f.0.join("copied").exists());
    assert_eq!(
        fs::read(f.0.join("original")).unwrap(),
        b"preserve original"
    );
}

#[test]
fn an_untracked_legacy_record_cannot_be_offered_for_recovery() {
    let f = Fixture::new();
    let mut store = f.open();
    let (key, record) = issued(&mut store);
    let _lease = store.acquire_mutation_lease(key.to_bytes(), true).unwrap();
    assert!(record.lease_identity.is_none());
    drop(_lease);
    let service = OperationService::new(store);
    assert!(service.prepare_recovery(record.id).unwrap().is_none());
}

#[test]
fn recovery_requires_a_bound_undeleted_hold_and_keeps_the_synced_copy() {
    for deletion_started in [false, true] {
        let f = Fixture::new();
        let parent = f.base();
        let original = f.0.join("original");
        let copy = f.0.join("target");
        fs::write(&original, b"source data").unwrap();
        let identity = file_identity(&original);
        fs::copy(&original, &copy).unwrap();
        let output = NamespaceOutput {
            name: "target".into(),
            identity: file_identity(&copy),
        };
        let hold_parent_path = f.0.join(".jwm-files-move-restore-fixture");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&hold_parent_path)
            .unwrap();
        let hold_parent = DirectoryHandle::open(&hold_parent_path).unwrap();
        let hold = hold_parent_path.join("item");
        let request = OperationIntent {
            kind: OperationKind::Move,
            sources: vec![FileReference {
                path: original.clone(),
                identity,
            }],
            destination: Some(Destination {
                directory: FileReference {
                    path: f.0.clone(),
                    identity: parent.identity(),
                },
                name: Some("target".into()),
            }),
        };
        let service = OperationService::new(f.open());
        let key = service.issue_request_key().unwrap();
        let result = service
            .execute_mutation_checkpointed(key, request, "", |checkpoint| {
                std::fs::File::open(&copy).unwrap().sync_all().unwrap();
                parent.sync_entries().unwrap();
                checkpoint(MutationCheckpoint::MoveDestinationSynced(output.clone())).unwrap();
                checkpoint(MutationCheckpoint::MoveRetirementBound {
                    source: FileReference {
                        path: hold.clone(),
                        identity,
                    },
                    original_parent: parent.identity(),
                    hold_parent: hold_parent.identity(),
                })
                .unwrap();
                fs::rename(&original, &hold).unwrap();
                if deletion_started {
                    checkpoint(MutationCheckpoint::MoveSourceDeleteStarted).unwrap();
                }
                (
                    MutationExecution {
                        value: (),
                        effect: MutationEffect::NeedsReview,
                        detail: "fixture interruption".into(),
                    },
                    None,
                )
            })
            .unwrap();
        assert!(result.record_error.is_none());
        let approval = service.prepare_recovery(result.id).unwrap();
        if deletion_started {
            assert!(approval.is_none());
            assert_eq!(fs::read(&hold).unwrap(), b"source data");
            assert!(!original.exists());
        } else {
            let approval = approval.unwrap();
            // A new occupant between preview and consent must be preserved.
            fs::write(&original, b"unrelated occupant").unwrap();
            assert!(service.apply_recovery(approval).is_err());
            assert_eq!(fs::read(&original).unwrap(), b"unrelated occupant");
            fs::remove_file(&original).unwrap();
            let approval = service.prepare_recovery(result.id).unwrap().unwrap();
            assert_eq!(
                approval.action(),
                &RecoveryAction::RestoreMoveSource {
                    hold: hold.clone(),
                    original: original.clone(),
                }
            );
            assert!(matches!(
                service.apply_recovery(approval).unwrap(),
                RecoveryApplied::SourceRestored
            ));
            let record = service.get(result.id).unwrap().unwrap();
            assert_eq!(
                record.recovery_resolution,
                Some(RecoveryResolution::SourceRestored)
            );
            assert_eq!(file_identity(&original), identity);
            assert!(!hold.exists());
            assert!(hold_parent_path.is_dir());
            assert!(service.prepare_recovery(result.id).unwrap().is_none());
        }
        assert_eq!(fs::read(copy).unwrap(), b"source data");
    }
}

#[test]
#[ignore = "internal subprocess for dynamic publication crash acceptance"]
fn crash_at_dynamic_publication_child() {
    let root = PathBuf::from(std::env::var_os("JWM_OPS_OUTPUT_FIXTURE").unwrap());
    let parent = DirectoryHandle::open(&root).unwrap();
    let service = OperationService::new(OperationStore::open(&parent).unwrap());
    let source = root.join("source");
    let stage = root.join("stage");
    let requested = OperationIntent {
        kind: OperationKind::CompressArchive,
        sources: vec![FileReference {
            identity: file_identity(&source),
            path: source,
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: root.clone(),
                identity: parent.identity(),
            },
            name: None,
        }),
    };
    let result = service.execute_mutation_checkpointed(
        service.issue_request_key().unwrap(),
        requested,
        "",
        |checkpoint| -> (MutationExecution<()>, Option<NamespaceOutput>) {
            let id = file_identity(&stage);
            checkpoint(MutationCheckpoint::PublicationCandidate(NamespaceOutput {
                name: "occupied.zip".into(),
                identity: id,
            }))
            .unwrap();
            assert_eq!(
                fs::hard_link(&stage, root.join("occupied.zip"))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::AlreadyExists
            );
            let name = OsString::from_vec(b"output-\xff.zip".to_vec());
            checkpoint(MutationCheckpoint::PublicationCandidate(NamespaceOutput {
                name: name.clone(),
                identity: id,
            }))
            .unwrap();
            if std::env::var_os("JWM_OPS_OUTPUT_PUBLISHED").unwrap() == "1" {
                fs::hard_link(&stage, root.join(name)).unwrap();
                parent.sync_entries().unwrap();
            }
            std::process::exit(77);
        },
    );
    panic!("failed to reach checkpoint: {result:?}");
}

#[test]
fn restart_reviews_the_last_native_candidate_before_or_after_publication() {
    use NamespaceDestinationReview::*;
    for published in [false, true] {
        let f = Fixture::new();
        fs::write(f.0.join("source"), b"preserve source").unwrap();
        fs::write(f.0.join("occupied.zip"), b"preserve existing").unwrap();
        fs::write(f.0.join("stage"), b"staged payload").unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "tests::crash_at_dynamic_publication_child",
                "--exact",
                "--ignored",
            ])
            .env("JWM_OPS_OUTPUT_FIXTURE", &f.0)
            .env(
                "JWM_OPS_OUTPUT_PUBLISHED",
                if published { "1" } else { "0" },
            )
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(77));
        let service = OperationService::new(f.open());
        let record = service
            .recovery_candidates(OperationId(0), 1)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(record.state, OperationState::Committing);
        assert!(record.namespace_output.is_none());
        let progress = &record.mutation_progress;
        assert_eq!(progress.publication_attempts, 2);
        let candidate = progress.publication_candidate.as_ref().unwrap();
        assert_eq!(candidate.name.as_bytes(), b"output-\xff.zip");
        assert_eq!(candidate.identity, file_identity(&f.0.join("stage")));
        assert_eq!(
            service
                .snapshot_namespace_review(record.id)
                .unwrap()
                .inspect(),
            if published {
                PublicationCandidateIdentity { matches: true }
            } else {
                DestinationAbsent
            }
        );
        assert_eq!(fs::read(f.0.join("source")).unwrap(), b"preserve source");
        assert_eq!(
            fs::read(f.0.join("occupied.zip")).unwrap(),
            b"preserve existing"
        );
        assert_eq!(service.get(record.id).unwrap(), Some(record));
    }
}

#[test]
fn move_checkpoint_requires_a_synced_destination_and_reviews_the_reserved_source_hold() {
    let f = Fixture::new();
    let parent = f.base();
    let original = f.0.join("original");
    let target = f.0.join("target");
    fs::write(&original, b"payload").unwrap();
    let original_id = file_identity(&original);
    fs::copy(&original, &target).unwrap();
    let output = NamespaceOutput {
        name: "target".into(),
        identity: file_identity(&target),
    };
    let request = OperationIntent {
        kind: OperationKind::Move,
        sources: vec![FileReference {
            path: original.clone(),
            identity: original_id,
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: f.0.clone(),
                identity: parent.identity(),
            },
            name: Some("target".into()),
        }),
    };
    let service = OperationService::new(f.open());
    let wrapper = f.0.join(".jwm-files-move-fixture");
    fs::create_dir(&wrapper).unwrap();
    let hold = wrapper.join("item");
    let result = service
        .execute_mutation_checkpointed(
            service.issue_request_key().unwrap(),
            request,
            "",
            |checkpoint| {
                let retirement = MutationCheckpoint::MoveRetirementReady(FileReference {
                    path: hold.clone(),
                    identity: original_id,
                });
                assert!(
                    checkpoint(retirement.clone()).is_err(),
                    "retirement cannot precede destination sync"
                );
                std::fs::File::open(&target).unwrap().sync_all().unwrap();
                parent.sync_entries().unwrap();
                checkpoint(MutationCheckpoint::MoveDestinationSynced(output.clone())).unwrap();
                checkpoint(retirement).unwrap();
                let record = service
                    .recovery_candidates(OperationId(0), 1)
                    .unwrap()
                    .pop()
                    .unwrap();
                assert_eq!(
                    service
                        .snapshot_namespace_review(record.id)
                        .unwrap()
                        .inspect_with_source_hold()
                        .source_hold,
                    Some(SourceHoldReview::Absent)
                );
                fs::rename(&original, &hold).unwrap();
                (
                    MutationExecution {
                        value: (),
                        effect: MutationEffect::NeedsReview,
                        detail: "fixture".into(),
                    },
                    None,
                )
            },
        )
        .unwrap();
    assert!(result.record_error.is_none());
    let record = service.get(result.id).unwrap().unwrap();
    assert_eq!(
        record.mutation_progress.move_destination_synced,
        Some(output)
    );
    let review = service
        .snapshot_namespace_review(result.id)
        .unwrap()
        .inspect_with_source_hold();
    assert_eq!(
        review.source_hold,
        Some(SourceHoldReview::CurrentIdentity { matches: true })
    );
    assert_eq!(
        review.destination,
        NamespaceDestinationReview::RecordedOutputIdentity { matches: true }
    );
    assert_eq!(fs::read(hold).unwrap(), b"payload");
    assert_eq!(fs::read(target).unwrap(), b"payload");
    assert_eq!(service.get(result.id).unwrap(), Some(record));
}

fn issued(store: &mut OperationStore) -> (IssuedRequestKey, OperationRecord) {
    let key = store.issue_request_key().unwrap();
    let CreateResult::Created(record) = store.create_issued(key, intent()).unwrap() else {
        panic!("new issued request was not created")
    };
    (key, record)
}

#[test]
fn issued_keys_cannot_enter_through_legacy_creation_before_or_after_retention() {
    let f = Fixture::new();
    let mut store = f.open();
    let key = store.issue_request_key().unwrap();
    assert!(matches!(
        store.create(key.to_bytes(), intent()),
        Err(Error::RequestKeyConflict)
    ));
    let CreateResult::Created(mut row) = store.create_issued(key, intent()).unwrap() else {
        panic!("issued key could not create its original record");
    };
    row = apply(
        &mut store,
        &row,
        change(OperationState::Failed, EffectState::NoChange),
    );
    store
        .retain_terminal(TerminalRetention { keep_recent: 0 })
        .unwrap();
    assert!(store.get(row.id).unwrap().is_none());
    drop(store);
    let mut reopened = f.open();
    assert!(matches!(
        reopened.create(key.to_bytes(), intent()),
        Err(Error::ExpiredRequest)
    ));
    assert!(matches!(
        reopened.create_issued(key, intent()),
        Err(Error::ExpiredRequest)
    ));
    assert!(reopened.list(OperationId(0), 2).unwrap().is_empty());
}

#[test]
#[ignore = "opt-in durable retention stress crossing the 4096-operation lifetime boundary"]
fn explicit_retention_bounds_long_running_issued_work_and_preserves_active_rows() {
    let f = Fixture::new();
    let mut store = f.open();
    let (active_key, active) = issued(&mut store);
    let (ambiguous_key, mut ambiguous) = issued(&mut store);
    ambiguous = apply(
        &mut store,
        &ambiguous,
        change(OperationState::Prepared, EffectState::NoChange),
    );
    ambiguous = apply(
        &mut store,
        &ambiguous,
        change(OperationState::Running, EffectState::NoChange),
    );
    ambiguous = apply(
        &mut store,
        &ambiguous,
        change(OperationState::Committing, EffectState::Uncertain),
    );
    let unused = store.issue_request_key().unwrap();
    let mut old_terminal = None;
    let mut last_id = ambiguous.id.0;
    for index in 0..MAX_OPERATIONS + 8 {
        let (key, record) = issued(&mut store);
        assert!(record.id.0 > last_id);
        last_id = record.id.0;
        let record = apply(
            &mut store,
            &record,
            change(OperationState::Failed, EffectState::NoChange),
        );
        old_terminal.get_or_insert((key, record.id));
        if index % 16 == 0 {
            store
                .retain_terminal(TerminalRetention { keep_recent: 3 })
                .unwrap();
        }
    }
    let report = store
        .retain_terminal(TerminalRetention { keep_recent: 3 })
        .unwrap();
    assert_eq!(report.remaining_records, 5);
    assert_eq!(store.history(ambiguous.id).unwrap().len(), 4);
    assert_eq!(store.get(active.id).unwrap(), Some(active.clone()));
    assert_eq!(store.get(ambiguous.id).unwrap(), Some(ambiguous.clone()));
    assert_eq!(
        store.create_issued(active_key, intent()).unwrap(),
        CreateResult::Known(active)
    );
    assert_eq!(
        store.create_issued(ambiguous_key, intent()).unwrap(),
        CreateResult::Known(ambiguous)
    );
    let (old_key, old_id) = old_terminal.unwrap();
    assert!(store.get(old_id).unwrap().is_none());
    assert!(matches!(
        store.create_issued(old_key, intent()),
        Err(Error::ExpiredRequest)
    ));
    assert!(matches!(
        store.create_issued(unused, intent()),
        Err(Error::ExpiredRequest)
    ));
    drop(store);
    let mut reopened = f.open();
    assert!(matches!(
        reopened.create_issued(old_key, intent()),
        Err(Error::ExpiredRequest)
    ));
    let (key, next) = issued(&mut reopened);
    assert!(next.id.0 > last_id);
    assert_eq!(IssuedRequestKey::from_bytes(key.to_bytes()), Some(key));
    assert_eq!(IssuedRequestKey::from_bytes([0; 16]), None);
}

#[test]
fn archived_legacy_keys_block_every_replay_without_blocking_issued_work() {
    let f = Fixture::new();
    let mut store = f.open();
    let record = created(&mut store, 1);
    let done = apply(
        &mut store,
        &record,
        change(OperationState::Failed, EffectState::NoChange),
    );
    let report = store
        .retain_terminal(TerminalRetention { keep_recent: 0 })
        .unwrap();
    assert_eq!(report.archived_legacy, 1);
    assert_eq!(report.remaining_records, 0);
    let CreateResult::Archived(archived) = store.create([1; 16], intent()).unwrap() else {
        panic!("archived key was reused")
    };
    assert_eq!(archived.id, done.id);
    let mut different = intent();
    different.sources[0].path = PathBuf::from("/different");
    assert_eq!(
        store.create([1; 16], different).unwrap(),
        CreateResult::Archived(archived.clone())
    );
    drop(store);
    let mut store = f.open();
    assert_eq!(
        store.create([1; 16], intent()).unwrap(),
        CreateResult::Archived(archived)
    );
    let (_, next) = issued(&mut store);
    assert!(next.id.0 > done.id.0);
}

fn legacy_database(f: &Fixture) {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(f.database().parent().unwrap())
        .unwrap();
    let connection = Connection::open(f.database()).unwrap();
    fs::set_permissions(f.database(), fs::Permissions::from_mode(0o600)).unwrap();
    connection
        .execute_batch(include_str!("schema_v1.sql"))
        .unwrap();
    connection
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")
        .unwrap();
    let original = intent();
    let destination = original.destination.unwrap();
    connection
        .execute(
            "INSERT INTO operations VALUES(41,?1,0,0,0,0,NULL,'',?2,?3,?4,1,1)",
            params![
                [9u8; 16].as_slice(),
                destination.directory.path.as_os_str().as_bytes(),
                encode_identity(destination.directory.identity).as_slice(),
                destination.name.unwrap().as_bytes()
            ],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO sources VALUES(41,0,?1,?2)",
            params![
                original.sources[0].path.as_os_str().as_bytes(),
                encode_identity(original.sources[0].identity).as_slice()
            ],
        )
        .unwrap();
    connection
        .execute("INSERT INTO events VALUES(41,0,0,0,NULL,'',1)", [])
        .unwrap();
}

#[test]
fn v1_read_only_history_and_transactional_migration_preserve_identity_and_ids() {
    let f = Fixture::new();
    assert!(OperationStore::open_existing(&f.base()).unwrap().is_none());
    assert!(!f.database().parent().unwrap().exists());
    legacy_database(&f);
    let mut observer = OperationStore::open_existing(&f.base()).unwrap().unwrap();
    let before = observer.get(OperationId(41)).unwrap().unwrap();
    assert_eq!(before.intent, intent());
    assert!(observer.read_copy_evidence(before.id).unwrap().is_none());
    assert!(matches!(
        observer.create([1; 16], intent()),
        Err(Error::ReadOnly)
    ));
    assert!(matches!(observer.issue_request_key(), Err(Error::ReadOnly)));
    drop(observer);
    let mut store = f.open();
    assert_eq!(store.get(before.id).unwrap(), Some(before));
    assert_eq!(
        store
            .connection
            .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        SCHEMA_VERSION
    );
    let (_, next) = issued(&mut store);
    assert_eq!(next.id, OperationId(42));
    let observer = OperationStore::open_existing(&f.base()).unwrap().unwrap();
    assert_eq!(observer.get(next.id).unwrap(), Some(next));
}

#[test]
fn v2_migration_preserves_old_records_and_new_actual_output_is_atomic() {
    let fixture = Fixture::new();
    legacy_database(&fixture);
    let legacy = Connection::open(fixture.database()).unwrap();
    legacy.execute_batch(MIGRATION_V2).unwrap();
    drop(legacy);
    let old = OperationStore::open_existing(&fixture.base())
        .unwrap()
        .unwrap();
    let original = old.get(OperationId(41)).unwrap().unwrap();
    assert!(original.namespace_output.is_none());
    drop(old);

    let parent = fixture.base();
    let destination = Destination {
        directory: FileReference {
            path: fixture.0.clone(),
            identity: parent.identity(),
        },
        name: None,
    };
    let archive = OperationIntent {
        kind: OperationKind::CompressArchive,
        sources: intent().sources,
        destination: Some(destination),
    };
    let service = OperationService::new(fixture.open());
    assert_eq!(service.get(original.id).unwrap(), Some(original));
    let actual = OsString::from_vec(b"actual-\xff.zip".to_vec());
    let key = service.issue_request_key().unwrap();
    let result = service
        .execute_mutation_recording(key, archive, "requested ZIP", || {
            let committing = service.get(OperationId(42)).unwrap().unwrap();
            assert_eq!(committing.detail, "requested ZIP");
            assert!(committing.namespace_output.is_none());
            let path = fixture.0.join(&actual);
            fs::write(&path, b"output fixture").unwrap();
            parent.sync_entries().unwrap();
            let metadata = fs::metadata(path).unwrap();
            (
                MutationExecution {
                    value: (),
                    effect: MutationEffect::Completed,
                    detail: "verified".into(),
                },
                Some(NamespaceOutput {
                    name: actual.clone(),
                    identity: FileIdentity {
                        device: metadata.dev(),
                        inode: metadata.ino(),
                    },
                }),
            )
        })
        .unwrap();
    assert!(result.record_error.is_none());
    let persisted = service.get(result.id).unwrap().unwrap();
    assert_eq!(persisted.intent.kind, OperationKind::CompressArchive);
    assert_eq!(persisted.namespace_output.unwrap().name, actual);
    assert_eq!(
        service
            .snapshot_namespace_review(result.id)
            .unwrap()
            .inspect(),
        NamespaceDestinationReview::RecordedOutputIdentity { matches: true },
    );
    fs::rename(fixture.0.join(&actual), fixture.0.join("first")).unwrap();
    fs::write(fixture.0.join(&actual), b"replacement").unwrap();
    assert_eq!(
        service
            .snapshot_namespace_review(result.id)
            .unwrap()
            .inspect(),
        NamespaceDestinationReview::RecordedOutputIdentity { matches: false },
    );
    service
        .retain_terminal(TerminalRetention { keep_recent: 0 })
        .unwrap();
    assert!(service.get(result.id).unwrap().is_none());
}

#[test]
fn migrating_v3_retains_typed_outputs_and_the_next_operation_id() {
    let fixture = Fixture::new();
    legacy_database(&fixture);
    let legacy = Connection::open(fixture.database()).unwrap();
    legacy.execute_batch(MIGRATION_V2).unwrap();
    legacy.execute_batch(MIGRATION_V3).unwrap();
    legacy
        .execute("UPDATE operations SET kind_variant=12 WHERE id=41", [])
        .unwrap();
    let target = intent().destination.unwrap();
    legacy
        .execute(
            "INSERT INTO namespace_output(operation_id,name,identity) VALUES(41,?1,?2)",
            params![
                target.name.as_ref().unwrap().as_bytes(),
                encode_identity(target.directory.identity).as_slice()
            ],
        )
        .unwrap();
    drop(legacy);
    let old_store = OperationStore::open_existing(&fixture.base())
        .unwrap()
        .unwrap();
    let saved = old_store.get(OperationId(41)).unwrap().unwrap();
    assert_eq!(saved.intent.kind, OperationKind::CopyTree);
    assert_eq!(
        saved.namespace_output.as_ref().map(|out| &out.name),
        target.name.as_ref()
    );
    assert_eq!(saved.mutation_progress, MutationProgress::default());
    drop(old_store);
    let mut migrated = fixture.open();
    assert_eq!(migrated.get(saved.id).unwrap(), Some(saved));
    let (_, next) = issued(&mut migrated);
    assert_eq!(next.id, OperationId(42));
}

#[test]
fn v4_migration_preserves_checkpoints_without_inventing_lease_provenance() {
    let f = Fixture::new();
    legacy_database(&f);
    let db = Connection::open(f.database()).unwrap();
    for migration in [MIGRATION_V2, MIGRATION_V3, MIGRATION_V4] {
        db.execute_batch(migration).unwrap();
    }
    db.execute(
        "UPDATE operations SET kind_variant=12,state=3,revision=1,effect=1 WHERE id=41",
        [],
    )
    .unwrap();
    db.execute("INSERT INTO events VALUES(41,1,3,1,NULL,'',1)", [])
        .unwrap();
    let destination = intent().destination.unwrap();
    db.execute(
        "INSERT INTO namespace_checkpoint VALUES(41,0,1,1,?1,?2)",
        params![
            destination.name.as_ref().unwrap().as_bytes(),
            encode_identity(destination.directory.identity).as_slice(),
        ],
    )
    .unwrap();
    drop(db);
    let old = OperationStore::open_existing(&f.base()).unwrap().unwrap();
    let before = old.get(OperationId(41)).unwrap().unwrap();
    assert_eq!(before.mutation_progress.publication_attempts, 1);
    assert!(before.lease_identity.is_none());
    drop(old);
    let upgraded = OperationService::new(f.open());
    assert_eq!(upgraded.get(before.id).unwrap(), Some(before));
    assert!(
        upgraded
            .prepare_recovery(OperationId(41))
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_final_output_that_disagrees_with_the_checkpoint_stays_unconfirmed() {
    let f = Fixture::new();
    let service = OperationService::new(f.open());
    let request = rename_intent();
    let target = request.destination.as_ref().unwrap();
    let candidate = NamespaceOutput {
        name: target.name.clone().unwrap(),
        identity: target.directory.identity,
    };
    let result = service
        .execute_mutation_checkpointed(
            service.issue_request_key().unwrap(),
            request,
            "",
            |checkpoint| {
                checkpoint(MutationCheckpoint::PublicationCandidate(candidate.clone())).unwrap();
                let mut inconsistent = candidate.clone();
                inconsistent.identity.inode ^= 1;
                (
                    MutationExecution {
                        value: (),
                        effect: MutationEffect::Completed,
                        detail: "fixture".into(),
                    },
                    Some(inconsistent),
                )
            },
        )
        .unwrap();
    assert!(matches!(
        result.record_error,
        Some(Error::InvalidTransition)
    ));
    let record = service.get(result.id).unwrap().unwrap();
    assert_eq!(record.state, OperationState::Committing);
    assert_eq!(
        record.mutation_progress.publication_candidate,
        Some(candidate)
    );
    assert!(record.namespace_output.is_none());
}

#[test]
fn conflicting_v1_schema_migration_rolls_back_without_discarding_history() {
    let f = Fixture::new();
    legacy_database(&f);
    let connection = Connection::open(f.database()).unwrap();
    connection
        .execute_batch("ALTER TABLE operations ADD COLUMN issued_sequence INTEGER;")
        .unwrap();
    drop(connection);
    assert!(OperationStore::open(&f.base()).is_err());
    let connection = Connection::open(f.database()).unwrap();
    assert_eq!(
        connection
            .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        connection
            .query_row("SELECT count(*) FROM operations WHERE id=41", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name='request_epoch'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
        0
    );
}

#[test]
fn independent_connections_serialize_duplicate_creation_and_revision_changes() {
    let f = Fixture::new();
    let mut first = f.open();
    let mut second = f.open();
    let key = first.issue_request_key().unwrap();
    let CreateResult::Created(record) = first.create_issued(key, intent()).unwrap() else {
        panic!()
    };
    assert_eq!(
        second.create_issued(key, intent()).unwrap(),
        CreateResult::Known(record.clone())
    );
    let next = apply(
        &mut first,
        &record,
        change(OperationState::Prepared, EffectState::NoChange),
    );
    assert_eq!(
        second
            .transition(
                record.id,
                0,
                change(OperationState::Prepared, EffectState::NoChange)
            )
            .unwrap(),
        TransitionResult::Known(next.clone())
    );
    assert!(matches!(
        second.transition(
            record.id,
            0,
            change(OperationState::Failed, EffectState::NoChange)
        ),
        Err(Error::StaleRevision)
    ));
    assert_eq!(second.copy_review_state(record.id).unwrap().0, next);
}

#[test]
fn typed_publication_evidence_commits_atomically_and_matches_exact_output() {
    let f = Fixture::new();
    let mut store = f.open();
    let record = created(&mut store, 1);
    let record = apply(
        &mut store,
        &record,
        change(OperationState::Prepared, EffectState::NoChange),
    );
    let record = apply(
        &mut store,
        &record,
        change(OperationState::Running, EffectState::NoChange),
    );
    let staged = FileIdentity {
        device: u64::MAX,
        inode: 9,
    };
    let TransitionResult::Applied(record) = store
        .enter_copy_publication(record.id, record.revision, staged)
        .unwrap()
    else {
        panic!()
    };
    let evidence = store.read_copy_evidence(record.id).unwrap().unwrap();
    assert_eq!(evidence.gate_revision, record.revision);
    assert_eq!(evidence.staged_identity, staged);
    assert!(evidence.observation.is_none());
    let mut observation = CopyObservation {
        file: staged,
        size: u64::MAX,
        mtime_seconds: i64::MIN,
        mtime_nanos: 999_999_999,
        ctime_seconds: i64::MAX,
        ctime_nanos: 1,
    };
    observation.file.inode = 10;
    assert!(matches!(
        store.record_copy_outcome(
            record.id,
            record.revision,
            change(OperationState::Completed, EffectState::Confirmed),
            Some(observation)
        ),
        Err(Error::InvalidTransition)
    ));
    observation.file = staged;
    let TransitionResult::Applied(done) = store
        .record_copy_outcome(
            record.id,
            record.revision,
            change(OperationState::Completed, EffectState::Confirmed),
            Some(observation),
        )
        .unwrap()
    else {
        panic!()
    };
    drop(store);
    let store = f.open();
    assert_eq!(
        store
            .read_copy_evidence(done.id)
            .unwrap()
            .unwrap()
            .observation,
        Some(observation)
    );
    let (_, history, evidence) = store.copy_review_state(done.id).unwrap();
    assert_eq!(
        history[evidence.unwrap().gate_revision as usize].state,
        OperationState::Committing
    );
}

#[test]
fn concurrent_first_open_initializes_once_and_issues_distinct_keys() {
    let f = Fixture::new();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
    let workers = (0..4)
        .map(|_| {
            let path = f.0.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let base = DirectoryHandle::open(&path).unwrap();
                barrier.wait();
                let mut store = OperationStore::open(&base).unwrap();
                store.issue_request_key().unwrap().to_bytes()
            })
        })
        .collect::<Vec<_>>();
    let mut keys = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect::<Vec<_>>();
    keys.sort_unstable();
    keys.dedup();
    assert_eq!(keys.len(), 4);
}

#[test]
fn publication_evidence_and_retention_roll_back_with_rejected_state_updates() {
    let f = Fixture::new();
    let mut store = f.open();
    let record = created(&mut store, 1);
    let record = apply(
        &mut store,
        &record,
        change(OperationState::Prepared, EffectState::NoChange),
    );
    let record = apply(
        &mut store,
        &record,
        change(OperationState::Running, EffectState::NoChange),
    );
    store.connection.execute_batch("CREATE TRIGGER reject_gate BEFORE UPDATE ON operations WHEN NEW.state=3 BEGIN SELECT RAISE(ABORT,'gate rejected'); END;").unwrap();
    let staged = FileIdentity {
        device: 1,
        inode: 2,
    };
    assert!(
        store
            .enter_copy_publication(record.id, record.revision, staged)
            .is_err()
    );
    assert!(store.read_copy_evidence(record.id).unwrap().is_none());
    assert_eq!(store.get(record.id).unwrap(), Some(record.clone()));
    store
        .connection
        .execute_batch("DROP TRIGGER reject_gate;")
        .unwrap();
    let TransitionResult::Applied(record) = store
        .enter_copy_publication(record.id, record.revision, staged)
        .unwrap()
    else {
        panic!()
    };
    let observation = CopyObservation {
        file: staged,
        size: 1,
        mtime_seconds: 1,
        mtime_nanos: 2,
        ctime_seconds: 3,
        ctime_nanos: 4,
    };
    store.connection.execute_batch("CREATE TRIGGER reject_completed BEFORE UPDATE ON operations WHEN NEW.state=4 BEGIN SELECT RAISE(ABORT,'completion rejected'); END;").unwrap();
    assert!(
        store
            .record_copy_outcome(
                record.id,
                record.revision,
                change(OperationState::Completed, EffectState::Confirmed),
                Some(observation)
            )
            .is_err()
    );
    assert_eq!(
        store
            .read_copy_evidence(record.id)
            .unwrap()
            .unwrap()
            .observation,
        None
    );
    assert_eq!(store.get(record.id).unwrap(), Some(record.clone()));
    store
        .connection
        .execute_batch("DROP TRIGGER reject_completed;")
        .unwrap();
    let TransitionResult::Applied(done) = store
        .record_copy_outcome(
            record.id,
            record.revision,
            change(OperationState::Completed, EffectState::Confirmed),
            Some(observation),
        )
        .unwrap()
    else {
        panic!()
    };
    store.connection.execute_batch("CREATE TRIGGER reject_retention BEFORE DELETE ON operations BEGIN SELECT RAISE(ABORT,'retention rejected'); END;").unwrap();
    assert!(
        store
            .retain_terminal(TerminalRetention { keep_recent: 0 })
            .is_err()
    );
    assert_eq!(store.get(done.id).unwrap(), Some(done.clone()));
    assert_eq!(
        store
            .read_copy_evidence(done.id)
            .unwrap()
            .unwrap()
            .observation,
        Some(observation)
    );
    assert_eq!(
        store.create([1; 16], intent()).unwrap(),
        CreateResult::Known(done)
    );
    assert_eq!(
        store
            .connection
            .query_row("SELECT count(*) FROM archived_legacy", [], |row| row
                .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn issued_retention_keeps_active_rows_and_rejects_expired_unused_tokens() {
    let f = Fixture::new();
    let mut store = f.open();
    let (active_key, active) = issued(&mut store);
    let unused = store.issue_request_key().unwrap();
    let mut oldest = None;
    for _ in 0..12 {
        let (key, record) = issued(&mut store);
        oldest.get_or_insert((key, record.id));
        apply(
            &mut store,
            &record,
            change(OperationState::Failed, EffectState::NoChange),
        );
    }
    let report = store
        .retain_terminal(TerminalRetention { keep_recent: 2 })
        .unwrap();
    assert_eq!(report.expired_issued, 10);
    assert_eq!(report.remaining_records, 3);
    assert_eq!(
        store.create_issued(active_key, intent()).unwrap(),
        CreateResult::Known(active)
    );
    assert!(matches!(
        store.create_issued(unused, intent()),
        Err(Error::ExpiredRequest)
    ));
    let (old, id) = oldest.unwrap();
    assert!(store.get(id).unwrap().is_none());
    assert!(matches!(
        store.create_issued(old, intent()),
        Err(Error::ExpiredRequest)
    ));
}

#[test]
fn retention_preserves_uncertain_or_inconsistent_legacy_terminal_states() {
    let f = Fixture::new();
    let mut store = f.open();
    let first = created(&mut store, 1);
    let second = created(&mut store, 2);
    // v1 schema permits these numeric combinations even though supported
    // transition APIs reject them. Preserve them for conservative review.
    store
        .connection
        .execute(
            "UPDATE operations SET state=4,effect=1 WHERE id=?1",
            [first.id.0],
        )
        .unwrap();
    store
        .connection
        .execute(
            "UPDATE operations SET state=5,effect=2 WHERE id=?1",
            [second.id.0],
        )
        .unwrap();
    let report = store
        .retain_terminal(TerminalRetention { keep_recent: 0 })
        .unwrap();
    assert_eq!(report.remaining_records, 2);
    assert_eq!(report.archived_legacy, 0);
    assert_eq!(
        store
            .recovery_candidates(OperationId(0), 100)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn full_legacy_tombstone_budget_does_not_exhaust_issued_key_clients() {
    let f = Fixture::new();
    let mut store = f.open();
    let record = created(&mut store, 1);
    apply(
        &mut store,
        &record,
        change(OperationState::Failed, EffectState::NoChange),
    );
    store
        .retain_terminal(TerminalRetention { keep_recent: 0 })
        .unwrap();
    let transaction = store.connection.transaction().unwrap();
    for id in 2..=MAX_OPERATIONS {
        transaction
            .execute(
                "INSERT INTO archived_legacy(operation_id,request_key,kind,state,finished_at)
                 VALUES(?1,randomblob(16),2,5,1)",
                [id as i64],
            )
            .unwrap();
    }
    // These tombstones model previously allocated IDs. Preserve the same
    // AUTOINCREMENT high-water mark that real retirement leaves in place.
    transaction
        .execute(
            "UPDATE sqlite_sequence SET seq=?1 WHERE name='operations'",
            [MAX_OPERATIONS as i64],
        )
        .unwrap();
    transaction.commit().unwrap();
    assert!(matches!(
        store.create([2; 16], intent()),
        Err(Error::Capacity)
    ));
    let (key, record) = issued(&mut store);
    assert_eq!(record.id.0, MAX_OPERATIONS as i64 + 1);
    drop(store);
    let mut reopened = f.open();
    assert_eq!(
        reopened.create_issued(key, intent()).unwrap(),
        CreateResult::Known(record)
    );
}

const REVERSAL_CRASH_PAYLOAD: &[u8] = b"linked reversal crash payload";

fn reversal_crash_paths(fixture: &Fixture) -> (PathBuf, PathBuf) {
    (
        fixture.0.join("original"),
        fixture
            .0
            .join(OsString::from_vec(b"published-\xff".to_vec())),
    )
}

fn reversal_crash_setup() -> (Fixture, OperationId, FileIdentity) {
    let fixture = Fixture::new();
    let (original, published) = reversal_crash_paths(&fixture);
    fs::write(&original, REVERSAL_CRASH_PAYLOAD).unwrap();
    fs::write(fixture.0.join("protected"), b"unrelated object must stay").unwrap();
    symlink("protected", fixture.0.join("protected-link")).unwrap();
    let identity = file_identity(&original);
    let service = OperationService::new(fixture.open());
    let root = record_reversible_move(&service, &original, &published, OperationKind::Rename);
    drop(service);
    (fixture, root, identity)
}

fn run_reversal_cutpoint(fixture: &Fixture, root: OperationId, cutpoint: &str) {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "tests::linked_reversal_cutpoint_child",
            "--exact",
            "--ignored",
            "--test-threads=1",
        ])
        .env("JWM_OPS_REVERSAL_FIXTURE", &fixture.0)
        .env("JWM_OPS_REVERSAL_ROOT", root.0.to_string())
        .env("JWM_OPS_REVERSAL_CUTPOINT", cutpoint)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(87), "child did not reach {cutpoint}");
}

fn assert_reversal_protected_objects(fixture: &Fixture) {
    assert_eq!(
        fs::read(fixture.0.join("protected")).unwrap(),
        b"unrelated object must stay"
    );
    assert_eq!(
        fs::read_link(fixture.0.join("protected-link")).unwrap(),
        PathBuf::from("protected")
    );
}

#[test]
#[ignore = "internal subprocess for linked reversal publication-boundary crash checks"]
fn linked_reversal_cutpoint_child() {
    use jwm_file_core::{NamespaceReversalOutcome, reverse_namespace_checkpointed};
    let path = PathBuf::from(std::env::var_os("JWM_OPS_REVERSAL_FIXTURE").unwrap());
    let root = OperationId(
        std::env::var("JWM_OPS_REVERSAL_ROOT")
            .unwrap()
            .parse()
            .unwrap(),
    );
    let cutpoint = std::env::var("JWM_OPS_REVERSAL_CUTPOINT").unwrap();
    let parent = DirectoryHandle::open(&path).unwrap();
    let service = OperationService::new(OperationStore::open(&parent).unwrap());
    let approved = service.prepare_reversal(root).unwrap().unwrap();
    if cutpoint == "synced" {
        service.lock().unwrap().connection.execute_batch(
            "CREATE TRIGGER stop_final_reversal BEFORE UPDATE ON operations
             WHEN NEW.state=4 AND EXISTS(SELECT 1 FROM namespace_reversal_link WHERE operation_id=OLD.id)
             BEGIN SELECT RAISE(ABORT,'injected final reversal receipt failure'); END;"
        ).unwrap();
    }
    let result = service
        .apply_reversal_with(approved, |request, checkpoint| match cutpoint.as_str() {
            "before" => std::process::exit(87),
            "marked" => {
                checkpoint().unwrap();
                std::process::exit(87);
            }
            "published" => {
                let outcome = reverse_namespace_checkpointed(request, checkpoint).unwrap();
                assert!(matches!(outcome, NamespaceReversalOutcome::Confirmed(_)));
                std::process::exit(87);
            }
            "synced" => reverse_namespace_checkpointed(request, checkpoint),
            other => panic!("unknown reversal cutpoint {other}"),
        })
        .unwrap();
    assert_eq!(cutpoint, "synced");
    assert!(matches!(result, ReversalApplied::NeedsReview(_)));
    let children = service.list(root, 10).unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].state, OperationState::Committing);
    assert!(children[0].reversal_checkpoint_required);
    assert!(children[0].reversal_synced.is_some());
    assert!(children[0].reversal_evidence.is_none());
    // Skip Connection/lease/Rust teardown after the real durable synced witness.
    std::process::exit(87);
}

#[test]
fn v7_reversal_before_checkpoint_closes_once_and_resumes_root_lineage_without_filesystem_work() {
    let (fixture, root, identity) = reversal_crash_setup();
    let (original, published) = reversal_crash_paths(&fixture);
    run_reversal_cutpoint(&fixture, root, "before");
    let service = OperationService::new(fixture.open());
    let child = service.list(root, 10).unwrap().remove(0);
    assert_eq!(child.state, OperationState::Committing);
    assert!(child.reversal_checkpoint_required);
    assert!(child.reversal_synced.is_none());
    assert_eq!(child.reversal_link.unwrap().previous, root);
    assert_eq!(child.mutation_progress.publication_attempts, 0);
    assert!(child.mutation_progress.publication_candidate.is_none());
    assert_eq!(file_identity(&published), identity);
    assert_eq!(fs::read(&published).unwrap(), REVERSAL_CRASH_PAYLOAD);
    assert!(!original.exists());
    assert!(service.prepare_reversal(root).unwrap().is_none());
    // A later occupant is unrelated to this pre-publication attempt. Closing
    // the journal must not touch either it or the original published inode.
    fs::write(&original, b"new protected occupant").unwrap();
    let foreign = file_identity(&original);
    let approved = service.prepare_recovery(child.id).unwrap().unwrap();
    assert_eq!(approved.action(), &RecoveryAction::CloseUnpublished);
    assert!(matches!(
        service.apply_recovery(approved.clone()).unwrap(),
        RecoveryApplied::ClosedUnpublished
    ));
    assert!(service.apply_recovery(approved).is_err());
    assert!(service.prepare_recovery(child.id).unwrap().is_none());
    assert_eq!(file_identity(&published), identity);
    assert_eq!(file_identity(&original), foreign);
    assert_eq!(fs::read(&original).unwrap(), b"new protected occupant");
    assert_eq!(fs::read(&published).unwrap(), REVERSAL_CRASH_PAYLOAD);
    assert_reversal_protected_objects(&fixture);
    let closed = service.get(child.id).unwrap().unwrap();
    assert_eq!(closed.state, OperationState::Cancelled);
    assert_eq!(closed.effect, EffectState::NoChange);
    assert!(closed.recovery_resolution.is_some());
    drop(service);
    let service = OperationService::new(fixture.open());
    assert_eq!(service.get(child.id).unwrap(), Some(closed));
    let next = service
        .prepare_reversal(root)
        .unwrap()
        .expect("closed unpublished child must not block a fresh authorized Undo");
    assert!(
        service.apply_reversal(next).is_err(),
        "the new occupant remains a no-replace conflict"
    );
    assert_eq!(service.list(root, 10).unwrap().len(), 1);
    fs::rename(&original, fixture.0.join("preserved-occupant")).unwrap();
    assert!(matches!(
        service
            .apply_reversal(service.prepare_reversal(root).unwrap().unwrap())
            .unwrap(),
        ReversalApplied::Undone
    ));
    assert_eq!(file_identity(&original), identity);
    assert_eq!(fs::read(&original).unwrap(), REVERSAL_CRASH_PAYLOAD);
    assert_eq!(
        fs::read(fixture.0.join("preserved-occupant")).unwrap(),
        b"new protected occupant"
    );
    assert_reversal_protected_objects(&fixture);
}

#[test]
fn v7_reversal_marked_states_without_synced_witness_remain_blocked_before_and_after_real_rename() {
    for cutpoint in ["marked", "published"] {
        let (fixture, root, identity) = reversal_crash_setup();
        let (original, published) = reversal_crash_paths(&fixture);
        run_reversal_cutpoint(&fixture, root, cutpoint);
        let service = OperationService::new(fixture.open());
        let child = service.list(root, 10).unwrap().remove(0);
        assert_eq!(child.state, OperationState::Committing);
        assert_eq!(child.effect, EffectState::Uncertain);
        assert!(child.reversal_checkpoint_required);
        assert!(child.reversal_synced.is_none());
        assert!(child.reversal_evidence.is_none());
        assert_eq!(child.mutation_progress.publication_attempts, 1);
        assert!(child.mutation_progress.publication_candidate.is_some());
        assert!(
            service.prepare_recovery(child.id).unwrap().is_none(),
            "a publication marker cannot prove no effect at {cutpoint}"
        );
        assert!(service.prepare_reversal(root).unwrap().is_none());
        assert_eq!(service.get(child.id).unwrap(), Some(child.clone()));
        let (present, absent) = if cutpoint == "marked" {
            (&published, &original)
        } else {
            (&original, &published)
        };
        assert_eq!(file_identity(present), identity);
        assert_eq!(fs::read(present).unwrap(), REVERSAL_CRASH_PAYLOAD);
        assert!(!absent.exists());
        assert_reversal_protected_objects(&fixture);
        service
            .retain_terminal(TerminalRetention { keep_recent: 0 })
            .unwrap();
        assert_eq!(service.get(child.id).unwrap(), Some(child.clone()));
        assert!(service.get(root).unwrap().is_some());
        drop(service);
        let reopened = OperationService::new(fixture.open());
        assert!(reopened.prepare_recovery(child.id).unwrap().is_none());
        assert!(reopened.prepare_reversal(root).unwrap().is_none());
        assert_eq!(file_identity(present), identity);
        assert_reversal_protected_objects(&fixture);
    }
}

#[test]
fn v7_synced_reversal_finishes_journal_only_once_and_enables_redo_without_replaying_rename() {
    let (fixture, root, identity) = reversal_crash_setup();
    let (original, published) = reversal_crash_paths(&fixture);
    run_reversal_cutpoint(&fixture, root, "synced");
    let service = OperationService::new(fixture.open());
    // Remove the deliberate finalization fault before the authorized repair.
    service
        .lock()
        .unwrap()
        .connection
        .execute_batch("DROP TRIGGER stop_final_reversal;")
        .unwrap();
    let child = service.list(root, 10).unwrap().remove(0);
    assert!(child.reversal_checkpoint_required);
    assert_eq!(child.state, OperationState::Committing);
    assert!(matches!(
        service.lock().unwrap().transition(
            child.id,
            child.revision,
            change(OperationState::Failed, EffectState::NoChange)
        ),
        Err(Error::InvalidTransition)
    ));
    assert_eq!(service.get(child.id).unwrap(), Some(child.clone()));
    let synced = child.reversal_synced.unwrap();
    assert!(child.reversal_evidence.is_none());
    assert_eq!(synced.output.metadata.file, identity);
    assert_eq!(file_identity(&original), identity);
    assert_eq!(fs::read(&original).unwrap(), REVERSAL_CRASH_PAYLOAD);
    assert!(!published.exists());
    assert!(service.prepare_reversal(root).unwrap().is_none());
    // Finishing this historical result must not re-run NOREPLACE or touch a
    // fresh object now occupying the old published pathname.
    fs::write(&published, b"foreign published-name occupant").unwrap();
    let foreign = file_identity(&published);
    let approved = service.prepare_recovery(child.id).unwrap().unwrap();
    assert!(matches!(
        approved.action(),
        RecoveryAction::FinishSyncedReversal { .. }
    ));
    assert!(matches!(
        service.apply_recovery(approved.clone()).unwrap(),
        RecoveryApplied::FinishedSyncedReversal
    ));
    assert!(service.apply_recovery(approved).is_err());
    assert!(service.prepare_recovery(child.id).unwrap().is_none());
    let completed = service.get(child.id).unwrap().unwrap();
    assert_eq!(completed.state, OperationState::Completed);
    assert_eq!(completed.effect, EffectState::Confirmed);
    assert_eq!(completed.reversal_evidence, Some(synced));
    assert_eq!(completed.reversal_synced, Some(synced));
    assert_eq!(file_identity(&original), identity);
    assert_eq!(file_identity(&published), foreign);
    assert_eq!(fs::read(&original).unwrap(), REVERSAL_CRASH_PAYLOAD);
    assert_eq!(
        fs::read(&published).unwrap(),
        b"foreign published-name occupant"
    );
    assert_reversal_protected_objects(&fixture);
    drop(service);
    let service = OperationService::new(fixture.open());
    assert_eq!(service.get(child.id).unwrap(), Some(completed));
    let redo = service.prepare_reversal(root).unwrap().unwrap();
    assert_eq!(redo.direction(), ReversalDirection::Redo);
    assert!(service.apply_reversal(redo).is_err());
    assert_eq!(service.list(root, 10).unwrap().len(), 1);
    fs::rename(&published, fixture.0.join("preserved-published-occupant")).unwrap();
    assert!(matches!(
        service
            .apply_reversal(service.prepare_reversal(root).unwrap().unwrap())
            .unwrap(),
        ReversalApplied::Redone
    ));
    assert_eq!(file_identity(&published), identity);
    assert_eq!(fs::read(&published).unwrap(), REVERSAL_CRASH_PAYLOAD);
    assert_eq!(
        fs::read(fixture.0.join("preserved-published-occupant")).unwrap(),
        b"foreign published-name occupant"
    );
    assert_reversal_protected_objects(&fixture);
    let preserved = fixture.0.join("preserved-published-occupant");
    let protected_identity = file_identity(&fixture.0.join("protected"));
    let protected_link_identity = file_identity(&fixture.0.join("protected-link"));
    let preserved_identity = file_identity(&preserved);
    assert_eq!(
        service
            .lock()
            .unwrap()
            .connection
            .query_row("SELECT count(*) FROM namespace_reversal_sync", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
        2
    );
    // The first pass retires the root/old child. A second pass can then retire
    // the latest child whose root no longer needs a protected lineage head.
    for _ in 0..2 {
        service
            .retain_terminal(TerminalRetention { keep_recent: 0 })
            .unwrap();
    }
    assert!(service.list(OperationId(0), 100).unwrap().is_empty());
    assert_eq!(
        service
            .lock()
            .unwrap()
            .connection
            .query_row("SELECT count(*) FROM namespace_reversal_sync", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
        0
    );
    assert_eq!(file_identity(&published), identity);
    assert_eq!(fs::read(&published).unwrap(), REVERSAL_CRASH_PAYLOAD);
    assert!(!original.exists());
    assert_eq!(file_identity(&preserved), preserved_identity);
    assert_eq!(
        fs::read(&preserved).unwrap(),
        b"foreign published-name occupant"
    );
    assert_eq!(
        file_identity(&fixture.0.join("protected")),
        protected_identity
    );
    assert_eq!(
        file_identity(&fixture.0.join("protected-link")),
        protected_link_identity
    );
    assert_reversal_protected_objects(&fixture);
}

#[test]
fn v6_interrupted_reversal_migration_does_not_infer_a_v7_publication_contract() {
    for cutpoint in ["before", "published"] {
        let (fixture, root, identity) = reversal_crash_setup();
        let (original, published) = reversal_crash_paths(&fixture);
        run_reversal_cutpoint(&fixture, root, cutpoint);
        let connection = Connection::open(fixture.database()).unwrap();
        // v6 has neither the opt-in publication contract nor synced result
        // table. Its uncheckpointed reverse could already have changed names.
        connection.execute("DELETE FROM namespace_checkpoint WHERE operation_id IN (SELECT operation_id FROM namespace_reversal_link WHERE root_id=?1)",[root.0]).unwrap();
        connection
            .execute_batch(downgrade_sql!(
                "DROP TABLE superseded_tree_retirement;
             DROP TABLE held_restaging;
             DROP TABLE restaging_attempt;
             DROP TABLE move_tree_retirement_link;
             ALTER TABLE tree_copy_stage DROP COLUMN hard_links;
             ALTER TABLE move_tree_retirement DROP COLUMN link_count;
             DROP TABLE move_symlink_transfer;
             DROP TABLE move_regular_retirement;
             DROP TABLE move_tree_retirement_parent;
             DROP TABLE move_tree_retirement;
             DROP TABLE move_tree_transfer;
             DROP TABLE tree_copy_member_stage;
             DROP TABLE tree_copy_stage;
             DROP TABLE move_regular_transfer;
             DROP TABLE copy_sync_receipt;
             DROP TABLE copy_staging;
             DROP TABLE namespace_reversal_sync;
            ALTER TABLE namespace_reversal_link DROP COLUMN publication_required;
            PRAGMA user_version=6;"
            ))
            .unwrap();
        drop(connection);
        let old = OperationStore::open_existing(&fixture.base())
            .unwrap()
            .unwrap();
        let before = old.list(root, 10).unwrap().remove(0);
        assert_eq!(before.state, OperationState::Committing);
        assert!(!before.reversal_checkpoint_required);
        assert!(before.reversal_synced.is_none());
        assert!(before.mutation_progress.publication_candidate.is_none());
        drop(old);
        let migrated = OperationService::new(fixture.open());
        assert_eq!(migrated.get(before.id).unwrap(), Some(before.clone()));
        assert!(
            !migrated
                .get(before.id)
                .unwrap()
                .unwrap()
                .reversal_checkpoint_required
        );
        assert!(
            migrated.prepare_recovery(before.id).unwrap().is_none(),
            "v6 marker absence is never a no-effect proof"
        );
        assert!(migrated.prepare_reversal(root).unwrap().is_none());
        let (present, absent) = if cutpoint == "before" {
            (&published, &original)
        } else {
            (&original, &published)
        };
        assert_eq!(file_identity(present), identity);
        assert_eq!(fs::read(present).unwrap(), REVERSAL_CRASH_PAYLOAD);
        assert!(!absent.exists());
        assert_reversal_protected_objects(&fixture);
        drop(migrated);
        let reopened = OperationService::new(fixture.open());
        assert_eq!(reopened.get(before.id).unwrap(), Some(before));
        assert!(reopened.prepare_reversal(root).unwrap().is_none());
        assert_reversal_protected_objects(&fixture);
    }
}

const PARTIAL_COPY_QUANTUM: u64 = 16 * 1024 * 1024;
const PARTIAL_COPY_SIZE: u64 = 3 * PARTIAL_COPY_QUANTUM + 257;

fn partial_copy_paths(fixture: &Fixture) -> (PathBuf, PathBuf) {
    (
        fixture
            .0
            .join(OsString::from_vec(b"resume-source-\xff.bin".to_vec())),
        fixture
            .0
            .join(OsString::from_vec(b"resume-target-\xfe.bin".to_vec())),
    )
}

fn partial_pattern_byte(offset: u64) -> u8 {
    ((offset.wrapping_mul(131) ^ (offset >> 8) ^ (offset >> 16) ^ (offset >> 24)) & 255) as u8
}

fn write_partial_pattern(path: &Path) {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    let mut buffer = vec![0; 128 * 1024];
    let mut offset = 0;
    while offset < PARTIAL_COPY_SIZE {
        let count = (PARTIAL_COPY_SIZE - offset).min(buffer.len() as u64) as usize;
        for (index, byte) in buffer[..count].iter_mut().enumerate() {
            *byte = partial_pattern_byte(offset + index as u64);
        }
        file.write_all(&buffer[..count]).unwrap();
        offset += count as u64;
    }
    file.sync_all().unwrap();
}

fn assert_partial_pattern(path: &Path, length: u64, exact: bool) {
    use std::io::Read;
    let mut file = fs::File::open(path).unwrap();
    let mut buffer = vec![0; 128 * 1024];
    let mut offset = 0;
    while offset < length {
        let count = (length - offset).min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..count]).unwrap();
        for (index, actual) in buffer[..count].iter().enumerate() {
            let position = offset + index as u64;
            assert_eq!(
                *actual,
                partial_pattern_byte(position),
                "copy byte mismatch at absolute offset {position}"
            );
        }
        offset += count as u64;
    }
    if exact {
        assert_eq!(
            file.read(&mut [0]).unwrap(),
            0,
            "copy contains bytes beyond its source size"
        );
    }
}

fn damage_unsynced_partial_tail(path: &Path, synced: u64) {
    use std::os::unix::fs::FileExt;
    assert!(fs::symlink_metadata(path).unwrap().len() > synced);
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    let wrong = partial_pattern_byte(synced) ^ 0xff;
    file.write_all_at(&[wrong], synced).unwrap();
    file.sync_all().unwrap();
}

fn partial_copy_fixture() -> Fixture {
    let fixture = Fixture::new();
    let (source, _) = partial_copy_paths(&fixture);
    write_partial_pattern(&source);
    fs::write(
        fixture.0.join("protected"),
        b"unrelated partial-copy object",
    )
    .unwrap();
    fixture.base().sync_entries().unwrap();
    fixture
}

fn partial_payload(fixture: &Fixture, evidence: &CopyStagingEvidence) -> PathBuf {
    let directory = fixture.0.join(&evidence.stage.staging_name);
    assert_eq!(file_identity(&directory), evidence.stage.staging_identity);
    let candidates = fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| file_identity(path) == evidence.stage.payload_identity)
        .collect::<Vec<_>>();
    assert_eq!(
        candidates.len(),
        1,
        "one exact payload inode must be retained in its named wrapper"
    );
    let payload = candidates.into_iter().next().unwrap();
    assert!(fs::symlink_metadata(&payload).unwrap().is_file());
    assert!(fs::symlink_metadata(&payload).unwrap().len() >= evidence.stage.synced_bytes);
    payload
}

fn run_partial_copy_child(fixture: &Fixture, mode: &str, threshold: u64) {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "tests::partial_copy_synced_exit_child",
            "--exact",
            "--ignored",
            "--test-threads=1",
        ])
        .env("JWM_OPS_PARTIAL_FIXTURE", &fixture.0)
        .env("JWM_OPS_PARTIAL_MODE", mode)
        .env("JWM_OPS_PARTIAL_THRESHOLD", threshold.to_string())
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(
        status.code(),
        Some(88),
        "copy child did not reach a positive durable prefix in {mode}"
    );
}

#[test]
#[ignore = "internal subprocess for positively synced partial-copy interruption checks"]
fn partial_copy_synced_exit_child() {
    use jwm_file_core::{Cancellation, CopyDestination, CopyProgress, CopySource};
    let root = PathBuf::from(std::env::var_os("JWM_OPS_PARTIAL_FIXTURE").unwrap());
    let mode = std::env::var("JWM_OPS_PARTIAL_MODE").unwrap();
    let threshold: u64 = std::env::var("JWM_OPS_PARTIAL_THRESHOLD")
        .unwrap()
        .parse()
        .unwrap();
    let parent = DirectoryHandle::open(&root).unwrap();
    let service = OperationService::new(OperationStore::open(&parent).unwrap());
    let source = root.join(OsString::from_vec(b"resume-source-\xff.bin".to_vec()));
    let target = root.join(OsString::from_vec(b"resume-target-\xfe.bin".to_vec()));
    let progress = |event| {
        let CopyProgress::Staging { completed, .. } = event else {
            return;
        };
        let records = service.list(OperationId(0), 10).unwrap();
        assert_eq!(records.len(), 1);
        if let Some(saved) = records[0].copy_staging.as_ref()
            && saved.stage.synced_bytes > threshold
            && saved.stage.synced_bytes < PARTIAL_COPY_SIZE
            && completed > saved.stage.synced_bytes
        {
            assert_eq!(records[0].state, OperationState::Running);
            assert_eq!(records[0].effect, EffectState::NoChange);
            assert!(!target.exists());
            assert_eq!(saved.stage.synced_bytes, threshold + PARTIAL_COPY_QUANTUM);
            // This is a journal read after the checkpoint callback committed,
            // not an assumption that unsynced CopyProgress bytes are durable.
            std::process::exit(88);
        }
    };
    if mode == "start" {
        let result = service.execute_resumable_local_copy(
            LocalCopyRequest {
                request_key: service.issue_request_key().unwrap(),
                source: CopySource {
                    parent: &parent,
                    displayed_parent: &root,
                    name: source.file_name().unwrap(),
                    expected_file: file_identity(&source),
                },
                destination: CopyDestination {
                    displayed_parent: &root,
                    name: target.file_name().unwrap(),
                },
                target: &parent,
                journal_paths: None,
                cancellation_origin: CancellationOrigin::System,
            },
            &Cancellation::default(),
            &progress,
        );
        panic!("copy ended before interruption: {result:?}");
    }
    assert_eq!(mode, "resume");
    let record = service.list(OperationId(0), 10).unwrap().remove(0);
    let approved = service.prepare_recovery(record.id).unwrap().unwrap();
    let result =
        service.apply_recovery_with_progress(approved, &Cancellation::default(), &progress);
    panic!("resume ended before second interruption: {result:?}");
}

#[test]
fn real_partial_copy_resumes_twice_from_synced_offsets_to_the_same_exact_inode() {
    use jwm_file_core::Cancellation;
    let fixture = partial_copy_fixture();
    let (source, target) = partial_copy_paths(&fixture);
    let source_identity = file_identity(&source);
    run_partial_copy_child(&fixture, "start", 0);
    let service = OperationService::new(fixture.open());
    let first = service.list(OperationId(0), 10).unwrap().remove(0);
    let first_stage = first.copy_staging.clone().unwrap();
    assert_eq!(first_stage.stage.synced_bytes, PARTIAL_COPY_QUANTUM);
    assert_eq!(first_stage.stage.source.metadata.file, source_identity);
    assert_eq!(first_stage.stage.source.metadata.size, PARTIAL_COPY_SIZE);
    let payload = partial_payload(&fixture, &first_stage);
    assert_partial_pattern(&payload, PARTIAL_COPY_QUANTUM, false);
    damage_unsynced_partial_tail(&payload, PARTIAL_COPY_QUANTUM);
    assert!(!target.exists());
    let stale = service.prepare_recovery(first.id).unwrap().unwrap();
    assert!(
        matches!(stale.action(),RecoveryAction::ResumeCopy {from,to,synced_bytes,total_bytes}
        if from==&source && to==&target && *synced_bytes==PARTIAL_COPY_QUANTUM && *total_bytes==PARTIAL_COPY_SIZE)
    );
    drop(service);
    run_partial_copy_child(&fixture, "resume", PARTIAL_COPY_QUANTUM);
    let service = OperationService::new(fixture.open());
    let second = service.get(first.id).unwrap().unwrap();
    assert_eq!(
        service.list(OperationId(0), 10).unwrap().len(),
        1,
        "resume continues the admitted operation instead of duplicating it"
    );
    let second_stage = second.copy_staging.clone().unwrap();
    assert_eq!(second_stage.generation, first_stage.generation + 1);
    assert_eq!(second_stage.stage.synced_bytes, 2 * PARTIAL_COPY_QUANTUM);
    assert_eq!(
        second_stage.stage.staging_identity,
        first_stage.stage.staging_identity
    );
    assert_eq!(
        second_stage.stage.payload_identity,
        first_stage.stage.payload_identity
    );
    assert_eq!(second_stage.stage.source, first_stage.stage.source);
    assert_eq!(partial_payload(&fixture, &second_stage), payload);
    assert_partial_pattern(&payload, 2 * PARTIAL_COPY_QUANTUM, false);
    damage_unsynced_partial_tail(&payload, 2 * PARTIAL_COPY_QUANTUM);
    assert!(
        service
            .apply_recovery_with_progress(stale, &Cancellation::default(), &|_| {})
            .is_err(),
        "first generation approval must not replay a later prefix"
    );
    let approved = service.prepare_recovery(first.id).unwrap().unwrap();
    assert!(
        matches!(approved.action(),RecoveryAction::ResumeCopy {synced_bytes,..} if *synced_bytes==2*PARTIAL_COPY_QUANTUM)
    );
    assert!(matches!(
        service
            .apply_recovery_with_progress(approved, &Cancellation::default(), &|_| {})
            .unwrap(),
        RecoveryApplied::CopyResumed
    ));
    let completed = service.get(first.id).unwrap().unwrap();
    assert_eq!(completed.state, OperationState::Completed);
    assert_eq!(completed.effect, EffectState::Confirmed);
    assert_eq!(file_identity(&target), first_stage.stage.payload_identity);
    assert_partial_pattern(&target, PARTIAL_COPY_SIZE, true);
    assert_eq!(file_identity(&source), source_identity);
    assert_partial_pattern(&source, PARTIAL_COPY_SIZE, true);
    assert_eq!(
        fs::read(fixture.0.join("protected")).unwrap(),
        b"unrelated partial-copy object"
    );
    assert!(service.prepare_recovery(first.id).unwrap().is_none());
    drop(service);
    let reopened = OperationService::new(fixture.open());
    assert_eq!(reopened.get(first.id).unwrap(), Some(completed));
    assert!(reopened.prepare_recovery(first.id).unwrap().is_none());
}

#[test]
fn partial_copy_checkpoint_type_and_byte_bounds_are_independent_and_target_is_not_overwritten() {
    use jwm_file_core::Cancellation;
    let fixture = partial_copy_fixture();
    let (source, target) = partial_copy_paths(&fixture);
    run_partial_copy_child(&fixture, "start", 0);
    let service = OperationService::new(fixture.open());
    let record = service.list(OperationId(0), 10).unwrap().remove(0);
    let saved = record.copy_staging.as_ref().unwrap();
    let payload = partial_payload(&fixture, saved);
    let mut invalid_type = saved.stage.clone();
    invalid_type.source.mode =
        (invalid_type.source.mode & 0o7777) | rustix::fs::FileType::Fifo.as_raw_mode();
    assert!(matches!(
        service
            .lock()
            .unwrap()
            .record_copy_staging(&record, saved.source_parent, &invalid_type),
        Err(Error::InvalidIntent)
    ));
    let mut invalid_span = saved.stage.clone();
    invalid_span.synced_bytes = PARTIAL_COPY_SIZE + 1;
    assert!(matches!(
        service
            .lock()
            .unwrap()
            .record_copy_staging(&record, saved.source_parent, &invalid_span),
        Err(Error::InvalidIntent)
    ));
    let mut invalid_budget = saved.stage.clone();
    invalid_budget.source.metadata.size = u64::MAX;
    assert!(matches!(
        service
            .lock()
            .unwrap()
            .record_copy_staging(&record, saved.source_parent, &invalid_budget),
        Err(Error::InvalidIntent)
    ));
    assert_eq!(service.get(record.id).unwrap(), Some(record.clone()));
    assert_eq!(file_identity(&payload), saved.stage.payload_identity);
    assert_partial_pattern(&payload, saved.stage.synced_bytes, false);
    let approved = service.prepare_recovery(record.id).unwrap().unwrap();
    // Occupy the final name after the user approved the exact resume plan.
    // Execution must enforce no-replace independently of the preview.
    fs::write(&target, b"protected preexisting target").unwrap();
    let target_identity = file_identity(&target);
    let result = service.apply_recovery_with_progress(approved, &Cancellation::default(), &|_| {});
    assert!(!matches!(result, Ok(RecoveryApplied::CopyResumed)));
    assert_eq!(file_identity(&target), target_identity);
    assert_eq!(fs::read(&target).unwrap(), b"protected preexisting target");
    assert_eq!(file_identity(&source), record.intent.sources[0].identity);
    assert_partial_pattern(&source, PARTIAL_COPY_SIZE, true);
    assert_eq!(
        fs::read(fixture.0.join("protected")).unwrap(),
        b"unrelated partial-copy object"
    );
}

#[test]
fn v7_copy_migration_preserves_interruption_without_inventing_a_resumable_stage() {
    let fixture = Fixture::new();
    let source = fixture.0.join("legacy-source");
    let target = fixture.0.join("legacy-target");
    fs::write(&source, b"legacy source remains").unwrap();
    let mut store = fixture.open();
    let request = OperationIntent {
        kind: OperationKind::Copy,
        sources: vec![FileReference {
            path: source.clone(),
            identity: file_identity(&source),
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: fixture.0.clone(),
                identity: fixture.base().identity(),
            },
            name: Some("legacy-target".into()),
        }),
    };
    let key = store.issue_request_key().unwrap();
    let (admitted, lease) = store.begin_issued_operation(key, request).unwrap();
    let CreateResult::Created(record) = admitted else {
        panic!("new legacy fixture intent was not admitted")
    };
    let record = apply(
        &mut store,
        &record,
        change(OperationState::Prepared, EffectState::NoChange),
    );
    let before = apply(
        &mut store,
        &record,
        change(OperationState::Running, EffectState::NoChange),
    );
    assert!(before.copy_staging.is_none());
    assert!(before.lease_identity.is_some());
    drop(lease);
    drop(store);
    Connection::open(fixture.database())
        .unwrap()
        .execute_batch(downgrade_sql!(
            "DROP TABLE superseded_tree_retirement;
             DROP TABLE held_restaging;
             DROP TABLE restaging_attempt;
             DROP TABLE move_tree_retirement_link;
             ALTER TABLE tree_copy_stage DROP COLUMN hard_links;
             ALTER TABLE move_tree_retirement DROP COLUMN link_count;
             DROP TABLE move_symlink_transfer;
             DROP TABLE move_regular_retirement;
             DROP TABLE move_tree_retirement_parent;
             DROP TABLE move_tree_retirement;
             DROP TABLE move_tree_transfer;
             DROP TABLE tree_copy_member_stage;
             DROP TABLE tree_copy_stage;
             DROP TABLE move_regular_transfer;
             DROP TABLE copy_sync_receipt;
             DROP TABLE copy_staging; PRAGMA user_version=7;"
        ))
        .unwrap();
    let old = OperationStore::open_existing(&fixture.base())
        .unwrap()
        .unwrap();
    assert_eq!(old.get(before.id).unwrap(), Some(before.clone()));
    drop(old);
    let migrated = OperationService::new(fixture.open());
    assert_eq!(migrated.get(before.id).unwrap(), Some(before.clone()));
    assert_eq!(
        migrated
            .prepare_recovery(before.id)
            .unwrap()
            .unwrap()
            .action(),
        &RecoveryAction::CloseUnpublished
    );
    assert_eq!(fs::read(&source).unwrap(), b"legacy source remains");
    assert!(!target.exists());
}

const COPY_PUBLICATION_SIZE: u64 = 1024 * 1024 + 103;

fn copy_publication_paths(fixture: &Fixture) -> (PathBuf, PathBuf) {
    (
        fixture
            .0
            .join(OsString::from_vec(b"publication-source-\xff".to_vec())),
        fixture
            .0
            .join(OsString::from_vec(b"publication-target-\xfe".to_vec())),
    )
}

fn copy_publication_fixture() -> Fixture {
    use std::io::Write;
    let fixture = Fixture::new();
    let (source, _) = copy_publication_paths(&fixture);
    let mut file = fs::File::create(&source).unwrap();
    let bytes = (0..COPY_PUBLICATION_SIZE)
        .map(partial_pattern_byte)
        .collect::<Vec<_>>();
    file.write_all(&bytes).unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o444)).unwrap();
    file.sync_all().unwrap();
    fs::write(
        fixture.0.join("protected"),
        b"copy publication protected object",
    )
    .unwrap();
    fixture.base().sync_entries().unwrap();
    fixture
}

fn run_copy_publication_child(fixture: &Fixture, cutpoint: &str) {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "tests::copy_publication_cutpoint_child",
            "--exact",
            "--ignored",
            "--test-threads=1",
        ])
        .env("JWM_OPS_COPY_PUBLICATION_FIXTURE", &fixture.0)
        .env("JWM_OPS_COPY_PUBLICATION_CUTPOINT", cutpoint)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(
        status.code(),
        Some(89),
        "copy child failed to reach {cutpoint}"
    );
}

#[test]
#[ignore = "internal subprocess for v9 regular-copy publication cutpoints"]
fn copy_publication_cutpoint_child() {
    use jwm_file_core::{Cancellation, CopyDestination, CopySource, RegularCopyCallbacks};
    use std::cell::RefCell;
    let root = PathBuf::from(std::env::var_os("JWM_OPS_COPY_PUBLICATION_FIXTURE").unwrap());
    let cutpoint = std::env::var("JWM_OPS_COPY_PUBLICATION_CUTPOINT").unwrap();
    let parent = DirectoryHandle::open(&root).unwrap();
    let source = root.join(OsString::from_vec(b"publication-source-\xff".to_vec()));
    let target = root.join(OsString::from_vec(b"publication-target-\xfe".to_vec()));
    if cutpoint == "synced" || cutpoint == "completed" {
        let service = OperationService::new(OperationStore::open(&parent).unwrap());
        if cutpoint == "synced" {
            let store = service.lock().unwrap();
            store
                .connection
                .create_scalar_function(
                    "exit_copy_final_receipt",
                    0,
                    rusqlite::functions::FunctionFlags::SQLITE_UTF8
                        | rusqlite::functions::FunctionFlags::SQLITE_INNOCUOUS,
                    |_| -> rusqlite::Result<i64> { std::process::exit(89) },
                )
                .unwrap();
            store
                .connection
                .execute_batch(
                    "CREATE TRIGGER stop_copy_final_receipt BEFORE UPDATE ON operations
                WHEN NEW.state=4 AND OLD.kind=0 BEGIN SELECT exit_copy_final_receipt(); END;",
                )
                .unwrap();
        }
        let result = service
            .execute_resumable_local_copy(
                LocalCopyRequest {
                    request_key: service.issue_request_key().unwrap(),
                    source: CopySource {
                        parent: &parent,
                        displayed_parent: &root,
                        name: source.file_name().unwrap(),
                        expected_file: file_identity(&source),
                    },
                    destination: CopyDestination {
                        displayed_parent: &root,
                        name: target.file_name().unwrap(),
                    },
                    target: &parent,
                    journal_paths: None,
                    cancellation_origin: CancellationOrigin::System,
                },
                &Cancellation::default(),
                &|_| {},
            )
            .unwrap();
        assert_eq!(cutpoint, "completed");
        assert!(matches!(result, LocalCopyOutcome::Completed { .. }));
        std::process::exit(89);
    }
    // Drive the same legal journal transactions and core callbacks as the
    // service. Exiting after enter_copy_publication returns is after commit and
    // namespace sync, unlike an exit inside an uncommitted INSERT trigger.
    let mut store = OperationStore::open(&parent).unwrap();
    let key = store.issue_request_key().unwrap();
    let intent = OperationIntent {
        kind: OperationKind::Copy,
        sources: vec![FileReference {
            path: source.clone(),
            identity: file_identity(&source),
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: root.clone(),
                identity: parent.identity(),
            },
            name: target.file_name().map(ToOwned::to_owned),
        }),
    };
    let (admitted, _lease) = store.begin_issued_operation(key, intent).unwrap();
    let CreateResult::Created(record) = admitted else {
        panic!("fresh publication fixture was not admitted")
    };
    let record = apply(
        &mut store,
        &record,
        change(OperationState::Prepared, EffectState::NoChange),
    );
    let record = apply(
        &mut store,
        &record,
        change(OperationState::Running, EffectState::NoChange),
    );
    let store = RefCell::new(store);
    let record = RefCell::new(record);
    let checkpoint = |stage: &jwm_file_core::RegularCopyCheckpoint| {
        let next = store
            .borrow_mut()
            .record_copy_staging(&record.borrow(), parent.identity(), stage)
            .unwrap();
        record.replace(next);
        Ok(())
    };
    let before_publish = |identity| {
        let current = record.borrow();
        let next = store
            .borrow_mut()
            .enter_copy_publication(current.id, current.revision, identity)
            .unwrap();
        drop(current);
        let next = match next {
            TransitionResult::Applied(record) | TransitionResult::Known(record) => record,
        };
        record.replace(next);
        assert_eq!(record.borrow().state, OperationState::Committing);
        assert!(
            record
                .borrow()
                .copy_sync
                .as_ref()
                .unwrap()
                .observation
                .is_none()
        );
        if matches!(cutpoint.as_str(), "before" | "live") {
            let saved = record.borrow().copy_staging.as_ref().unwrap().clone();
            assert_eq!(saved.stage.synced_bytes, COPY_PUBLICATION_SIZE);
            let payload = root.join(&saved.stage.staging_name).join("payload");
            assert_eq!(file_identity(&payload), saved.stage.payload_identity);
            // Simulate the complete payload's final read-only source mode
            // before the first syscall. No ordinary O_RDWR reopen is available.
            fs::set_permissions(&payload, fs::Permissions::from_mode(0o444)).unwrap();
            fs::File::open(&payload).unwrap().sync_all().unwrap();
            assert!(!target.exists());
            if cutpoint == "live" {
                fs::write(root.join("publication-ready"), b"ready").unwrap();
                std::io::Read::read_exact(&mut std::io::stdin(), &mut [0]).unwrap();
            }
            std::process::exit(89);
        }
        assert_eq!(cutpoint, "published");
        Ok(())
    };
    let after_sync = |observation: jwm_file_core::NamespaceObservation| {
        assert_eq!(cutpoint, "published");
        assert_eq!(observation.metadata.file, file_identity(&target));
        assert_eq!(observation.metadata.size, COPY_PUBLICATION_SIZE);
        assert!(
            record
                .borrow()
                .copy_sync
                .as_ref()
                .unwrap()
                .observation
                .is_none()
        );
        // The real held target and both directory syncs succeeded, but that
        // proof has not been handed back to the journal's receipt writer.
        std::process::exit(89);
    };
    let result = parent.copy_regular_resumable(
        CopySource {
            parent: &parent,
            displayed_parent: &root,
            name: source.file_name().unwrap(),
            expected_file: file_identity(&source),
        },
        CopyDestination {
            displayed_parent: &root,
            name: target.file_name().unwrap(),
        },
        &Cancellation::default(),
        RegularCopyCallbacks {
            progress: &|_| {},
            checkpoint: &checkpoint,
            before_publish: &before_publish,
            after_sync: Some(&after_sync),
        },
    );
    panic!("copy failed to reach exact publication cutpoint: {result:?}");
}

#[test]
fn v9_copy_continues_the_exact_finalized_stage_without_overwriting_a_later_occupant() {
    use jwm_file_core::Cancellation;
    let fixture = copy_publication_fixture();
    let (source, target) = copy_publication_paths(&fixture);
    let source_id = file_identity(&source);
    run_copy_publication_child(&fixture, "before");
    let service = OperationService::new(fixture.open());
    let record = service.list(OperationId(0), 10).unwrap().remove(0);
    assert_eq!(record.state, OperationState::Committing);
    let staging = record.copy_staging.clone().unwrap();
    let marker = record.copy_sync.unwrap();
    assert_eq!(marker.gate_revision, record.revision);
    assert_eq!(marker.generation, staging.generation);
    assert!(marker.observation.is_none());
    let payload = partial_payload(&fixture, &staging);
    assert_eq!(
        fs::symlink_metadata(&payload).unwrap().mode() & 0o7777,
        0o444
    );
    assert_partial_pattern(&payload, COPY_PUBLICATION_SIZE, true);
    assert!(!target.exists());
    let approved = service.prepare_recovery(record.id).unwrap().unwrap();
    assert!(
        matches!(approved.action(),RecoveryAction::ContinueCopyPublication {from,to} if from==&source && to==&target)
    );
    fs::write(&target, b"new protected publication occupant").unwrap();
    let foreign = file_identity(&target);
    let result = service.apply_recovery_with_progress(approved, &Cancellation::default(), &|_| {});
    assert!(!matches!(
        result,
        Ok(RecoveryApplied::CopyPublicationContinued)
            | Ok(RecoveryApplied::CopyPublicationFinished)
    ));
    assert_eq!(file_identity(&target), foreign);
    assert_eq!(
        fs::read(&target).unwrap(),
        b"new protected publication occupant"
    );
    assert_eq!(file_identity(&payload), staging.stage.payload_identity);
    assert_partial_pattern(&payload, COPY_PUBLICATION_SIZE, true);
    fs::rename(&target, fixture.0.join("preserved-publication-occupant")).unwrap();
    let approved = service.prepare_recovery(record.id).unwrap().unwrap();
    assert!(matches!(
        service
            .apply_recovery_with_progress(approved.clone(), &Cancellation::default(), &|_| {})
            .unwrap(),
        RecoveryApplied::CopyPublicationContinued
    ));
    assert!(service.apply_recovery(approved).is_err());
    let completed = service.get(record.id).unwrap().unwrap();
    assert_eq!(completed.state, OperationState::Completed);
    assert_eq!(completed.effect, EffectState::Confirmed);
    assert_eq!(file_identity(&target), staging.stage.payload_identity);
    assert_partial_pattern(&target, COPY_PUBLICATION_SIZE, true);
    assert_eq!(file_identity(&source), source_id);
    assert_partial_pattern(&source, COPY_PUBLICATION_SIZE, true);
    assert_eq!(
        fs::read(fixture.0.join("preserved-publication-occupant")).unwrap(),
        b"new protected publication occupant"
    );
    assert_eq!(
        fs::read(fixture.0.join("protected")).unwrap(),
        b"copy publication protected object"
    );
    assert!(service.prepare_recovery(record.id).unwrap().is_none());
}

#[test]
fn v9_gated_published_copy_is_freshly_revalidated_once_without_republishing() {
    use jwm_file_core::Cancellation;
    let fixture = copy_publication_fixture();
    let (source, target) = copy_publication_paths(&fixture);
    let source_id = file_identity(&source);
    run_copy_publication_child(&fixture, "published");
    let service = OperationService::new(fixture.open());
    let record = service.list(OperationId(0), 10).unwrap().remove(0);
    assert_eq!(record.state, OperationState::Committing);
    let staging = record.copy_staging.as_ref().unwrap();
    assert!(record.copy_sync.unwrap().observation.is_none());
    assert_eq!(file_identity(&target), staging.stage.payload_identity);
    assert_partial_pattern(&target, COPY_PUBLICATION_SIZE, true);
    let target_id = file_identity(&target);
    let approved = service.prepare_recovery(record.id).unwrap().unwrap();
    assert!(matches!(
        approved.action(),
        RecoveryAction::ContinueCopyPublication { .. }
    ));
    assert!(matches!(
        service
            .apply_recovery_with_progress(approved.clone(), &Cancellation::default(), &|_| {})
            .unwrap(),
        RecoveryApplied::CopyPublicationContinued
    ));
    assert!(service.apply_recovery(approved).is_err());
    let completed = service.get(record.id).unwrap().unwrap();
    assert_eq!(completed.state, OperationState::Completed);
    assert_eq!(
        completed
            .copy_sync
            .unwrap()
            .observation
            .unwrap()
            .metadata
            .file,
        target_id
    );
    assert_eq!(file_identity(&target), target_id);
    assert_partial_pattern(&target, COPY_PUBLICATION_SIZE, true);
    assert_eq!(file_identity(&source), source_id);
    assert_partial_pattern(&source, COPY_PUBLICATION_SIZE, true);
    assert_eq!(
        fs::read(fixture.0.join("protected")).unwrap(),
        b"copy publication protected object"
    );
}

#[test]
fn v9_synced_copy_finalization_is_journal_only_once_and_preserves_later_names() {
    let fixture = copy_publication_fixture();
    let (source, target) = copy_publication_paths(&fixture);
    let source_id = file_identity(&source);
    run_copy_publication_child(&fixture, "synced");
    let service = OperationService::new(fixture.open());
    let record = service.list(OperationId(0), 10).unwrap().remove(0);
    assert_eq!(record.state, OperationState::Committing);
    let staging = record.copy_staging.as_ref().unwrap();
    let synced = record.copy_sync.unwrap().observation.unwrap();
    assert_eq!(synced.metadata.file, staging.stage.payload_identity);
    assert_eq!(file_identity(&target), synced.metadata.file);
    assert_partial_pattern(&target, COPY_PUBLICATION_SIZE, true);
    service
        .lock()
        .unwrap()
        .connection
        .execute_batch("DROP TRIGGER stop_copy_final_receipt;")
        .unwrap();
    let current = fixture.0.join("later-published-copy");
    fs::rename(&target, &current).unwrap();
    fs::write(&target, b"unrelated later target occupant").unwrap();
    let foreign = file_identity(&target);
    let approved = service.prepare_recovery(record.id).unwrap().unwrap();
    assert!(
        matches!(approved.action(),RecoveryAction::FinishSyncedCopy {from,to} if from==&source && to==&target)
    );
    assert!(matches!(
        service.apply_recovery(approved.clone()).unwrap(),
        RecoveryApplied::CopyPublicationFinished
    ));
    assert!(service.apply_recovery(approved).is_err());
    let finished = service.get(record.id).unwrap().unwrap();
    assert_eq!(finished.state, OperationState::Completed);
    assert_eq!(finished.effect, EffectState::Confirmed);
    assert_eq!(file_identity(&current), synced.metadata.file);
    assert_partial_pattern(&current, COPY_PUBLICATION_SIZE, true);
    assert_eq!(file_identity(&target), foreign);
    assert_eq!(
        fs::read(&target).unwrap(),
        b"unrelated later target occupant"
    );
    assert_eq!(file_identity(&source), source_id);
    assert_partial_pattern(&source, COPY_PUBLICATION_SIZE, true);
    assert_eq!(
        fs::read(fixture.0.join("protected")).unwrap(),
        b"copy publication protected object"
    );
    drop(service);
    let reopened = OperationService::new(fixture.open());
    assert_eq!(reopened.get(record.id).unwrap(), Some(finished));
    assert!(reopened.prepare_recovery(record.id).unwrap().is_none());
}

#[test]
fn v8_copy_publication_migration_never_invents_v9_synced_witnesses() {
    for cutpoint in ["before", "published", "completed"] {
        let fixture = copy_publication_fixture();
        let (source, target) = copy_publication_paths(&fixture);
        let source_id = file_identity(&source);
        run_copy_publication_child(&fixture, cutpoint);
        Connection::open(fixture.database())
            .unwrap()
            .execute_batch(downgrade_sql!(
                "DROP TABLE superseded_tree_retirement;
             DROP TABLE held_restaging;
             DROP TABLE restaging_attempt;
             DROP TABLE move_tree_retirement_link;
             ALTER TABLE tree_copy_stage DROP COLUMN hard_links;
             ALTER TABLE move_tree_retirement DROP COLUMN link_count;
             DROP TABLE move_symlink_transfer;
             DROP TABLE move_regular_retirement;
             DROP TABLE move_tree_retirement_parent;
             DROP TABLE move_tree_retirement;
             DROP TABLE move_tree_transfer;
             DROP TABLE tree_copy_member_stage;
             DROP TABLE tree_copy_stage;
             DROP TABLE move_regular_transfer;
             DROP TABLE copy_sync_receipt; PRAGMA user_version=8;"
            ))
            .unwrap();
        let old = OperationStore::open_existing(&fixture.base())
            .unwrap()
            .unwrap();
        let before = old.list(OperationId(0), 10).unwrap().remove(0);
        assert!(before.copy_sync.is_none());
        let expected_state = if cutpoint == "completed" {
            OperationState::Completed
        } else {
            OperationState::Committing
        };
        assert_eq!(before.state, expected_state);
        drop(old);
        let migrated = OperationService::new(fixture.open());
        assert_eq!(migrated.get(before.id).unwrap(), Some(before.clone()));
        assert!(
            migrated
                .get(before.id)
                .unwrap()
                .unwrap()
                .copy_sync
                .is_none()
        );
        if cutpoint == "completed" {
            assert!(migrated.prepare_recovery(before.id).unwrap().is_none());
        } else if let Some(approved) = migrated.prepare_recovery(before.id).unwrap() {
            assert!(
                matches!(
                    approved.action(),
                    RecoveryAction::ContinueCopyPublication { .. }
                ),
                "old metadata never grants journal-only FinishSyncedCopy"
            );
        }
        assert_eq!(file_identity(&source), source_id);
        assert_partial_pattern(&source, COPY_PUBLICATION_SIZE, true);
        if cutpoint != "before" {
            assert_partial_pattern(&target, COPY_PUBLICATION_SIZE, true);
        } else {
            assert!(!target.exists());
        }
        assert_eq!(
            fs::read(fixture.0.join("protected")).unwrap(),
            b"copy publication protected object"
        );
    }
}

#[test]
fn v9_copy_publication_recovery_requires_the_original_stopped_lease() {
    use std::{
        io::Write,
        os::unix::fs::OpenOptionsExt,
        process::{Child, Command, Stdio},
        time::{Duration, Instant},
    };
    struct RunningChild(Child);
    impl Drop for RunningChild {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }
    let f = copy_publication_fixture();
    let (source, target) = copy_publication_paths(&f);
    let mut child = RunningChild(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "tests::copy_publication_cutpoint_child",
                "--exact",
                "--ignored",
                "--test-threads=1",
            ])
            .env("JWM_OPS_COPY_PUBLICATION_FIXTURE", &f.0)
            .env("JWM_OPS_COPY_PUBLICATION_CUTPOINT", "live")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !f.0.join("publication-ready").exists() {
        assert!(Instant::now() < deadline);
        assert!(child.0.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(10));
    }
    let readonly =
        OperationService::new(OperationStore::open_existing(&f.base()).unwrap().unwrap());
    let record = readonly
        .recovery_candidates(OperationId(0), 1)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(record.state, OperationState::Committing);
    let payload_identity = record.copy_staging.as_ref().unwrap().stage.payload_identity;
    assert!(record.copy_sync.as_ref().unwrap().observation.is_none());
    assert!(!target.exists());
    assert!(readonly.prepare_recovery(record.id).unwrap().is_none());
    let lease_dir = f.database().parent().unwrap().join(crate::lease::DIRECTORY);
    let stripe = fs::read_dir(lease_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let parked = f.0.join("parked-publication-lease");
    fs::rename(&stripe, &parked).unwrap();
    fs::File::options()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&stripe)
        .unwrap();
    assert_ne!(Some(file_identity(&stripe)), record.lease_identity);
    assert!(readonly.prepare_recovery(record.id).unwrap().is_none());
    fs::remove_file(&stripe).unwrap();
    fs::rename(parked, stripe).unwrap();
    child.0.stdin.take().unwrap().write_all(&[1]).unwrap();
    assert_eq!(child.0.wait().unwrap().code(), Some(89));
    let service = OperationService::new(f.open());
    let approved = service.prepare_recovery(record.id).unwrap().unwrap();
    assert!(matches!(
        approved.action(),
        RecoveryAction::ContinueCopyPublication { .. }
    ));
    assert!(matches!(
        service.apply_recovery(approved).unwrap(),
        RecoveryApplied::CopyPublicationContinued
    ));
    assert_eq!(file_identity(&target), payload_identity);
    service
        .lock()
        .unwrap()
        .retain_terminal(TerminalRetention { keep_recent: 0 })
        .unwrap();
    for table in ["copy_sync_receipt", "copy_staging"] {
        let count: i64 = service
            .lock()
            .unwrap()
            .connection
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0, "retention left {table}");
    }
    assert_partial_pattern(&source, COPY_PUBLICATION_SIZE, true);
    assert_partial_pattern(&target, COPY_PUBLICATION_SIZE, true);
    assert_eq!(
        fs::read(f.0.join("protected")).unwrap(),
        b"copy publication protected object"
    );
}

/// Separate owned roots keep the database/source on ext4 and payload on tmpfs.
/// Both are removed even when an assertion interrupts a subprocess scenario.
struct CrossMountMoveFixture {
    state: Fixture,
    target: Fixture,
}
impl CrossMountMoveFixture {
    fn new() -> Self {
        let state = Fixture::new();
        let target = Fixture(Path::new("/dev/shm").join(state.0.file_name().unwrap()));
        fs::DirBuilder::new().mode(0o700).create(&target.0).unwrap();
        assert_ne!(
            file_identity(&state.0).device,
            file_identity(&target.0).device
        );
        let fixture = Self { state, target };
        write_partial_pattern(&fixture.source());
        fs::write(
            fixture.state.0.join("protected"),
            b"protected source-side move object",
        )
        .unwrap();
        fs::write(
            fixture.target.0.join("protected"),
            b"protected target-side move object",
        )
        .unwrap();
        fixture.state.base().sync_entries().unwrap();
        fixture.target.base().sync_entries().unwrap();
        fixture
    }
    fn source(&self) -> PathBuf {
        self.state
            .0
            .join(OsString::from_vec(b"move-source-\xff.bin".to_vec()))
    }
    fn destination(&self) -> PathBuf {
        self.target
            .0
            .join(OsString::from_vec(b"move-source-\xff.bin".to_vec()))
    }
    fn assert_protected(&self) {
        assert_eq!(
            fs::read(self.state.0.join("protected")).unwrap(),
            b"protected source-side move object"
        );
        assert_eq!(
            fs::read(self.target.0.join("protected")).unwrap(),
            b"protected target-side move object"
        );
    }
}

fn run_cross_mount_move_child(fixture: &CrossMountMoveFixture, cutpoint: &str) {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "tests::cross_mount_regular_move_cutpoint_child",
            "--exact",
            "--ignored",
            "--test-threads=1",
        ])
        .env("JWM_OPS_MOVE_STATE", &fixture.state.0)
        .env("JWM_OPS_MOVE_TARGET", &fixture.target.0)
        .env("JWM_OPS_MOVE_CUTPOINT", cutpoint)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(90), "move did not reach {cutpoint}");
}

#[test]
#[ignore = "internal subprocess for cross-mount regular Move durable phase cutpoints"]
fn cross_mount_regular_move_cutpoint_child() {
    use jwm_file_core::{
        Cancellation, MoveCheckpoint, RegularMoveSource,
        move_regular_across_mounts_resumable_with_receipt,
    };
    let root = PathBuf::from(std::env::var_os("JWM_OPS_MOVE_STATE").unwrap());
    let target_root = PathBuf::from(std::env::var_os("JWM_OPS_MOVE_TARGET").unwrap());
    let cutpoint = std::env::var("JWM_OPS_MOVE_CUTPOINT").unwrap();
    let parent = DirectoryHandle::open(&root).unwrap();
    let target_parent = DirectoryHandle::open(&target_root).unwrap();
    let source = root.join(OsString::from_vec(b"move-source-\xff.bin".to_vec()));
    let target = target_root.join(OsString::from_vec(b"move-source-\xff.bin".to_vec()));
    let source_identity = file_identity(&source);
    let service = OperationService::new(OperationStore::open(&parent).unwrap());
    let intent = OperationIntent {
        kind: OperationKind::Move,
        sources: vec![FileReference {
            path: source.clone(),
            identity: source_identity,
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: target_root.clone(),
                identity: target_parent.identity(),
            },
            name: Some(target.file_name().unwrap().into()),
        }),
    };
    let result = service.execute_mutation_reversible::<()>(
        service.issue_request_key().unwrap(),
        intent,
        "cross-mount process fixture",
        |journal| {
            let checkpoint = |event: MoveCheckpoint| {
                let stop = match &event {
                    MoveCheckpoint::RegularStaging { stage, .. } => {
                        cutpoint == "partial" && stage.synced_bytes == PARTIAL_COPY_QUANTUM
                    }
                    MoveCheckpoint::PublicationCandidate { .. } => cutpoint == "candidate",
                    MoveCheckpoint::RegularDestinationSynced { .. } => cutpoint == "destination",
                    MoveCheckpoint::RegularSourceRetired => cutpoint == "retired",
                    MoveCheckpoint::RetirementBound { .. } => cutpoint == "bound",
                    MoveCheckpoint::RegularRetirementPrepared(_)
                        if cutpoint == "legacy_delete_started" =>
                    {
                        return Ok(());
                    }
                    MoveCheckpoint::SourceDeleteStarted => {
                        matches!(
                            cutpoint.as_str(),
                            "delete_started" | "legacy_delete_started"
                        )
                    }
                    _ => false,
                };
                record_move_checkpoint(event, journal, |_| panic!("cross-device witness"))?;
                if stop {
                    std::process::exit(90);
                }
                Ok(())
            };
            let result = move_regular_across_mounts_resumable_with_receipt(
                RegularMoveSource {
                    parent: &parent,
                    displayed_parent: &root,
                    name: source.file_name().unwrap(),
                    identity: source_identity,
                },
                &target_parent,
                &target_root,
                &Cancellation::default(),
                &|progress| {
                    if cutpoint == "held"
                        && matches!(progress, jwm_file_core::CopyProgress::Retiring)
                    {
                        std::process::exit(90);
                    }
                },
                &checkpoint,
            );
            panic!("Move ended before {cutpoint}: {result:?}")
        },
    );
    panic!("Move admission failed: {result:?}");
}

#[test]
fn v10_cross_mount_regular_move_resumes_durable_phases_without_recopy_or_overwrite() {
    for cutpoint in ["partial", "candidate", "destination", "retired"] {
        let fixture = CrossMountMoveFixture::new();
        let source = fixture.source();
        let target = fixture.destination();
        let original = file_identity(&source);
        run_cross_mount_move_child(&fixture, cutpoint);
        let service = OperationService::new(fixture.state.open());
        let record = service.list(OperationId(0), 10).unwrap().remove(0);
        assert_eq!(record.intent.kind, OperationKind::Move);
        assert_eq!(record.state, OperationState::Committing);
        let saved = record.copy_staging.as_ref().unwrap();
        let output_identity = saved.stage.payload_identity;
        assert_ne!(output_identity.device, original.device);
        if cutpoint == "partial" {
            assert_eq!(saved.stage.synced_bytes, PARTIAL_COPY_QUANTUM);
            let payload = partial_payload(&fixture.target, saved);
            assert_partial_pattern(&payload, PARTIAL_COPY_QUANTUM, false);
        }
        if matches!(cutpoint, "destination" | "retired") {
            assert_eq!(file_identity(&target), output_identity);
            assert_partial_pattern(&target, PARTIAL_COPY_SIZE, true);
            assert!(record.move_regular.as_ref().unwrap().destination.is_some());
        } else {
            assert!(!target.exists());
        }
        if cutpoint == "retired" {
            assert!(!source.exists());
            assert!(record.move_regular.as_ref().unwrap().source_retired);
        } else {
            assert_eq!(file_identity(&source), original);
            assert_partial_pattern(&source, PARTIAL_COPY_SIZE, true);
        }
        let approved = service.prepare_recovery(record.id).unwrap().unwrap();
        if cutpoint == "retired" {
            assert!(
                matches!(approved.action(), RecoveryAction::FinishRetiredMove { from, to } if from == &source && to == &target)
            );
        } else {
            assert!(
                matches!(approved.action(), RecoveryAction::ResumeRegularMove { from, to, .. } if from == &source && to == &target)
            );
        }
        let result = service.apply_recovery(approved.clone()).unwrap();
        assert!(
            matches!(
                result,
                RecoveryApplied::RegularMoveResumed | RecoveryApplied::RetiredMoveFinished
            ),
            "{cutpoint}: {result:?}"
        );
        assert!(service.apply_recovery(approved).is_err());
        assert!(!source.exists());
        assert_eq!(file_identity(&target), output_identity);
        assert_partial_pattern(&target, PARTIAL_COPY_SIZE, true);
        fixture.assert_protected();
        let completed = service.get(record.id).unwrap().unwrap();
        assert_eq!(completed.state, OperationState::Completed);
        assert_eq!(completed.effect, EffectState::Confirmed);
        assert_eq!(service.list(OperationId(0), 10).unwrap().len(), 1);
        drop(service);
        assert_eq!(
            fixture.state.open().get(record.id).unwrap(),
            Some(completed)
        );
    }
}

#[test]
fn v10_cross_mount_move_preserves_source_and_foreign_destination_on_stale_approval() {
    for cutpoint in ["candidate", "destination"] {
        let fixture = CrossMountMoveFixture::new();
        let source = fixture.source();
        let target = fixture.destination();
        let original = file_identity(&source);
        run_cross_mount_move_child(&fixture, cutpoint);
        let service = OperationService::new(fixture.state.open());
        let record = service.list(OperationId(0), 10).unwrap().remove(0);
        let approved = service.prepare_recovery(record.id).unwrap().unwrap();
        let parked = fixture.target.0.join("preserved-published-output");
        let published = target.exists().then(|| file_identity(&target));
        if published.is_some() {
            fs::rename(&target, &parked).unwrap();
        }
        fs::write(&target, b"foreign cross-mount occupant").unwrap();
        let foreign = file_identity(&target);
        let result = service.apply_recovery(approved);
        assert!(!matches!(
            result,
            Ok(RecoveryApplied::RegularMoveResumed | RecoveryApplied::RetiredMoveFinished)
        ));
        assert_eq!(file_identity(&source), original);
        assert_partial_pattern(&source, PARTIAL_COPY_SIZE, true);
        assert_eq!(file_identity(&target), foreign);
        assert_eq!(fs::read(&target).unwrap(), b"foreign cross-mount occupant");
        if let Some(identity) = published {
            assert_eq!(file_identity(&parked), identity);
            assert_partial_pattern(&parked, PARTIAL_COPY_SIZE, true);
        }
        fixture.assert_protected();
        assert_ne!(
            service.get(record.id).unwrap().unwrap().state,
            OperationState::Completed
        );
    }
}

#[test]
fn v9_move_migration_preserves_legacy_interruption_without_inventing_resumability() {
    let fixture = CrossMountMoveFixture::new();
    let source = fixture.source();
    let target = fixture.destination();
    let original = file_identity(&source);
    let mut store = fixture.state.open();
    let key = store.issue_request_key().unwrap();
    let (created, lease) = store
        .begin_issued_operation(
            key,
            OperationIntent {
                kind: OperationKind::Move,
                sources: vec![FileReference {
                    path: source.clone(),
                    identity: original,
                }],
                destination: Some(Destination {
                    directory: FileReference {
                        path: fixture.target.0.clone(),
                        identity: file_identity(&fixture.target.0),
                    },
                    name: Some(target.file_name().unwrap().into()),
                }),
            },
        )
        .unwrap();
    let CreateResult::Created(mut record) = created else {
        panic!("fresh key");
    };
    for (state, effect) in [
        (OperationState::Prepared, EffectState::NoChange),
        (OperationState::Running, EffectState::NoChange),
        (OperationState::Committing, EffectState::Uncertain),
    ] {
        record = apply(&mut store, &record, change(state, effect));
    }
    drop(lease);
    drop(store);
    let database = Connection::open(fixture.state.database()).unwrap();
    database
        .execute_batch(downgrade_sql!(
            "DROP TABLE superseded_tree_retirement;
             DROP TABLE held_restaging;
             DROP TABLE restaging_attempt;
             DROP TABLE move_tree_retirement_link;
             ALTER TABLE tree_copy_stage DROP COLUMN hard_links;
             ALTER TABLE move_tree_retirement DROP COLUMN link_count;
             DROP TABLE move_symlink_transfer;
             DROP TABLE move_regular_retirement;
             DROP TABLE move_tree_retirement_parent;
             DROP TABLE move_tree_retirement;
             DROP TABLE move_tree_transfer;
             DROP TABLE tree_copy_member_stage;
             DROP TABLE tree_copy_stage;
             DROP TABLE move_regular_transfer; PRAGMA user_version=9;"
        ))
        .unwrap();
    drop(database);
    let old = OperationStore::open_existing(&fixture.state.base())
        .unwrap()
        .unwrap();
    assert_eq!(old.get(record.id).unwrap(), Some(record.clone()));
    drop(old);
    let migrated = OperationService::new(fixture.state.open());
    assert_eq!(migrated.get(record.id).unwrap(), Some(record.clone()));
    assert!(record.copy_staging.is_none());
    assert!(record.move_regular.is_none());
    assert!(migrated.prepare_recovery(record.id).unwrap().is_none());
    assert_eq!(file_identity(&source), original);
    assert_partial_pattern(&source, PARTIAL_COPY_SIZE, true);
    assert!(!target.exists());
    fixture.assert_protected();
}

#[test]
fn v10_typed_retained_move_source_uses_legacy_restore_before_deletion() {
    let fixture = CrossMountMoveFixture::new();
    let source = fixture.source();
    let target = fixture.destination();
    let original = file_identity(&source);
    run_cross_mount_move_child(&fixture, "held");
    let service = OperationService::new(fixture.state.open());
    let record = service.list(OperationId(0), 10).unwrap().remove(0);
    assert_eq!(record.state, OperationState::Committing);
    assert!(record.copy_staging.is_some());
    let regular = record.move_regular.as_ref().unwrap();
    assert!(!regular.source_retired);
    let output = regular.destination.unwrap();
    assert_eq!(file_identity(&target), output.metadata.file);
    assert_partial_pattern(&target, PARTIAL_COPY_SIZE, true);
    assert!(!source.exists());
    let hold = record.mutation_progress.move_retirement.as_ref().unwrap();
    assert_eq!(file_identity(&hold.path), original);
    assert!(
        !record
            .mutation_progress
            .move_hold_binding
            .unwrap()
            .deletion_started
    );
    let approved = service.prepare_recovery(record.id).unwrap().unwrap();
    assert!(matches!(
        approved.action(),
        RecoveryAction::RestoreMoveSource { .. }
    ));
    assert!(matches!(
        service.apply_recovery(approved).unwrap(),
        RecoveryApplied::SourceRestored
    ));
    let completed = service.get(record.id).unwrap().unwrap();
    assert_eq!(completed.state, OperationState::Completed);
    assert_eq!(
        completed.recovery_resolution,
        Some(RecoveryResolution::SourceRestored)
    );
    assert!(!completed.move_regular.as_ref().unwrap().source_retired);
    assert_eq!(file_identity(&source), original);
    assert_partial_pattern(&source, PARTIAL_COPY_SIZE, true);
    assert_eq!(file_identity(&target), output.metadata.file);
    assert_partial_pattern(&target, PARTIAL_COPY_SIZE, true);
    fixture.assert_protected();
}

#[test]
fn held_regular_move_process_boundaries_continue_the_exact_reserved_hold_once() {
    for cutpoint in ["bound", "held", "delete_started"] {
        let fixture = CrossMountMoveFixture::new();
        let source = fixture.source();
        let target = fixture.destination();
        let original = file_identity(&source);
        run_cross_mount_move_child(&fixture, cutpoint);
        let service = OperationService::new(fixture.state.open());
        let record = service.list(OperationId(0), 10).unwrap().remove(0);
        let hold = record.mutation_progress.move_retirement.as_ref().unwrap();
        let wrapper = hold.path.parent().unwrap();
        let wrapper_identity = file_identity(wrapper);
        assert_eq!(
            wrapper_identity,
            record
                .mutation_progress
                .move_hold_binding
                .unwrap()
                .hold_parent
        );
        assert_eq!(
            record
                .mutation_progress
                .move_hold_binding
                .unwrap()
                .deletion_started,
            cutpoint == "delete_started"
        );
        let output = record.move_regular.as_ref().unwrap().destination.unwrap();
        assert_eq!(file_identity(&target), output.metadata.file);
        assert_partial_pattern(&target, PARTIAL_COPY_SIZE, true);
        if cutpoint == "bound" {
            assert_eq!(file_identity(&source), original);
            assert!(!hold.path.exists());
            assert_eq!(fs::read_dir(wrapper).unwrap().count(), 0);
        } else {
            assert!(!source.exists());
            assert_eq!(file_identity(&hold.path), original);
            assert_partial_pattern(&hold.path, PARTIAL_COPY_SIZE, true);
        }
        let restore = if cutpoint == "held" {
            let plan = service.prepare_recovery(record.id).unwrap().unwrap();
            assert!(matches!(
                plan.action(),
                RecoveryAction::RestoreMoveSource { .. }
            ));
            Some(plan)
        } else {
            None
        };
        let approved = service
            .prepare_held_move_recovery(record.id)
            .unwrap()
            .unwrap();
        assert!(
            matches!(approved.action(), RecoveryAction::ResumeHeldRegularMove { from, to, hold: saved } if from == &source && to == &target && saved == &hold.path)
        );
        if cutpoint == "delete_started" {
            assert_eq!(
                service.prepare_recovery(record.id).unwrap().unwrap(),
                approved
            );
        }
        let observed_hold = std::cell::Cell::new(false);
        let progress = |event| {
            if matches!(event, jwm_file_core::CopyProgress::Retiring) {
                assert_eq!(file_identity(wrapper), wrapper_identity);
                assert_eq!(file_identity(&hold.path), original);
                observed_hold.set(true);
            }
        };
        assert!(matches!(
            service
                .apply_recovery_with_progress(
                    approved.clone(),
                    &jwm_file_core::Cancellation::default(),
                    &progress
                )
                .unwrap_or_else(|error| panic!("{cutpoint}: {error:?}")),
            RecoveryApplied::RegularMoveResumed
        ));
        assert!(service.apply_recovery(approved).is_err());
        if let Some(restore) = restore {
            assert!(service.apply_recovery(restore).is_err());
        }
        assert!(!source.exists());
        assert!(!hold.path.exists());
        assert!(observed_hold.get());
        if wrapper.exists() {
            assert_eq!(file_identity(wrapper), wrapper_identity);
        }
        assert_eq!(file_identity(&target), output.metadata.file);
        assert_partial_pattern(&target, PARTIAL_COPY_SIZE, true);
        fixture.assert_protected();
        let completed = service.get(record.id).unwrap().unwrap();
        assert_eq!(completed.state, OperationState::Completed);
        assert!(completed.move_regular.as_ref().unwrap().source_retired);
        assert_eq!(service.list(OperationId(0), 10).unwrap().len(), 1);
        drop(service);
        assert_eq!(
            fixture.state.open().get(record.id).unwrap(),
            Some(completed)
        );
    }
}

#[test]
fn held_regular_move_stale_routes_preserve_foreign_and_parked_objects() {
    for damage in ["target", "wrapper", "absent"] {
        let fixture = CrossMountMoveFixture::new();
        let source = fixture.source();
        let target = fixture.destination();
        let original = file_identity(&source);
        run_cross_mount_move_child(
            &fixture,
            if damage == "absent" {
                "legacy_delete_started"
            } else {
                "delete_started"
            },
        );
        let service = OperationService::new(fixture.state.open());
        let record = service.list(OperationId(0), 10).unwrap().remove(0);
        assert_eq!(record.regular_retirement.is_none(), damage == "absent");
        let hold = record.mutation_progress.move_retirement.as_ref().unwrap();
        let wrapper = hold.path.parent().unwrap();
        let approved = service
            .prepare_held_move_recovery(record.id)
            .unwrap()
            .unwrap();
        let parked = if damage == "target" {
            fixture.target.0.join("parked-target")
        } else {
            fixture.state.0.join("parked-held")
        };
        match damage {
            "target" => {
                fs::rename(&target, &parked).unwrap();
                fs::write(&target, b"foreign target").unwrap();
            }
            "wrapper" => {
                fs::rename(wrapper, &parked).unwrap();
                fs::DirBuilder::new().mode(0o700).create(wrapper).unwrap();
                fs::write(&hold.path, b"foreign hold").unwrap();
            }
            "absent" => fs::rename(&hold.path, &parked).unwrap(),
            _ => unreachable!(),
        }
        let foreign = match damage {
            "target" => Some((
                target.clone(),
                file_identity(&target),
                b"foreign target".as_slice(),
            )),
            "wrapper" => Some((
                hold.path.clone(),
                file_identity(&hold.path),
                b"foreign hold".as_slice(),
            )),
            _ => None,
        };
        let result = service.apply_recovery(approved);
        assert!(!matches!(
            result,
            Ok(RecoveryApplied::RegularMoveResumed | RecoveryApplied::RetiredMoveFinished)
        ));
        assert!(!source.exists());
        let saved_source = match damage {
            "target" => hold.path.clone(),
            "wrapper" => parked.join("item"),
            _ => parked.clone(),
        };
        assert_eq!(file_identity(&saved_source), original);
        assert_partial_pattern(&saved_source, PARTIAL_COPY_SIZE, true);
        if let Some((path, identity, bytes)) = foreign {
            assert_eq!(file_identity(&path), identity);
            assert_eq!(fs::read(path).unwrap(), bytes);
        }
        let saved_target = if damage == "target" { &parked } else { &target };
        assert_eq!(
            file_identity(saved_target),
            record
                .move_regular
                .as_ref()
                .unwrap()
                .destination
                .unwrap()
                .metadata
                .file
        );
        assert_partial_pattern(saved_target, PARTIAL_COPY_SIZE, true);
        assert_ne!(
            service.get(record.id).unwrap().unwrap().state,
            OperationState::Completed
        );
        fixture.assert_protected();
    }
}

fn tree_resume_fixture() -> Fixture {
    let f = Fixture::new();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(f.0.join("tree-source"))
        .unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(f.0.join("tree-source/a-dir"))
        .unwrap();
    fs::write(
        f.0.join("tree-source/a-dir/payload"),
        b"nested exact tree bytes",
    )
    .unwrap();
    fs::write(
        f.0.join("tree-source")
            .join(OsString::from_vec(b"b-raw-\xff".to_vec())),
        b"raw exact tree bytes",
    )
    .unwrap();
    symlink("a-dir/payload", f.0.join("tree-source/z-link")).unwrap();
    fs::write(f.0.join("protected"), b"tree protected object").unwrap();
    f.base().sync_entries().unwrap();
    f
}
fn run_tree_resume_child(f: &Fixture, cutpoint: &str) {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "tests::tree_copy_resume_cutpoint_child",
            "--exact",
            "--ignored",
            "--test-threads=1",
        ])
        .env("JWM_OPS_TREE_FIXTURE", &f.0)
        .env("JWM_OPS_TREE_CUTPOINT", cutpoint)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(91), "tree child missed {cutpoint}");
}
#[test]
#[ignore = "internal subprocess for durable tree member publication cutpoints"]
fn tree_copy_resume_cutpoint_child() {
    use jwm_file_core::{Cancellation, TreeCopyCallbacks, copy_tree_resumable, plan_tree_copy};
    let root = PathBuf::from(std::env::var_os("JWM_OPS_TREE_FIXTURE").unwrap());
    let cutpoint = std::env::var("JWM_OPS_TREE_CUTPOINT").unwrap();
    let parent = DirectoryHandle::open(&root).unwrap();
    let source = root.join("tree-source");
    let plan = plan_tree_copy(&source, file_identity(&source), &Cancellation::default()).unwrap();
    let store = OperationStore::open(&parent).unwrap();
    if matches!(cutpoint.as_str(), "gap" | "synced" | "member-published") {
        store
            .connection
            .create_scalar_function(
                "exit_tree_cutpoint",
                0,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8
                    | rusqlite::functions::FunctionFlags::SQLITE_INNOCUOUS,
                |_| -> rusqlite::Result<i64> { std::process::exit(91) },
            )
            .unwrap();
        let trigger = if cutpoint == "gap" {
            "CREATE TRIGGER stop_tree_cutpoint BEFORE UPDATE ON tree_copy_stage WHEN NEW.completed=2 AND OLD.completed=1 BEGIN SELECT exit_tree_cutpoint(); END;"
        } else if cutpoint == "synced" {
            "CREATE TRIGGER stop_tree_cutpoint BEFORE UPDATE ON operations WHEN NEW.state=4 BEGIN SELECT exit_tree_cutpoint(); END;"
        } else {
            "CREATE TRIGGER stop_tree_cutpoint BEFORE UPDATE OF synced ON tree_copy_member_stage WHEN NEW.synced IS NOT NULL AND OLD.synced IS NULL BEGIN SELECT exit_tree_cutpoint(); END;"
        };
        store.connection.execute_batch(trigger).unwrap();
    }
    let service = OperationService::new(store);
    let progress = |event| {
        if !matches!(cutpoint.as_str(), "bytes-start" | "bytes-resume") {
            return;
        }
        let jwm_file_core::CopyProgress::Staging { completed, .. } = event else {
            return;
        };
        let threshold: u64 = std::env::var("JWM_OPS_TREE_THRESHOLD")
            .unwrap()
            .parse()
            .unwrap();
        let record = service.list(OperationId(0), 1).unwrap().remove(0);
        if let Some(member) = record
            .tree_copy
            .as_ref()
            .and_then(|tree| tree.stage.member_regular.as_ref())
            && member.stage.synced_bytes > threshold
            && member.stage.synced_bytes < PARTIAL_COPY_SIZE
            && completed > member.stage.synced_bytes
        {
            assert_eq!(member.stage.synced_bytes, threshold + PARTIAL_COPY_QUANTUM);
            std::process::exit(91);
        }
    };
    if cutpoint == "bytes-resume" {
        let record = service.list(OperationId(0), 1).unwrap().remove(0);
        let approved = service.prepare_recovery(record.id).unwrap().unwrap();
        let result =
            service.apply_recovery_with_progress(approved, &Cancellation::default(), &progress);
        panic!("tree resume missed byte cut: {result:?}");
    }
    let intent = OperationIntent {
        kind: OperationKind::CopyTree,
        sources: vec![FileReference {
            path: source,
            identity: plan.identity,
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: root.clone(),
                identity: parent.identity(),
            },
            name: Some("tree-target".into()),
        }),
    };
    let result = service.execute_mutation_reversible(
        service.issue_request_key().unwrap(),
        intent,
        "tree process fixture",
        |persist| {
            let checkpoint = |stage: &jwm_file_core::TreeCopyStageCheckpoint| {
                persist(MutationCheckpoint::TreeCopyStaging(stage.clone()))?;
                if let Some(member) = stage.member_regular.as_ref()
                    && ((cutpoint == "member-gate" && member.gate && member.synced.is_none())
                        || (cutpoint == "member-synced" && member.synced.is_some()))
                {
                    std::process::exit(91);
                }
                if cutpoint == "live" && stage.completed == 2 && stage.candidate.is_none() {
                    fs::write(root.join("tree-ready"), b"ready").unwrap();
                    std::io::Read::read_exact(&mut std::io::stdin(), &mut [0]).unwrap();
                    std::process::exit(91);
                }
                if (cutpoint == "member" && stage.completed == 2 && stage.candidate.is_none())
                    || (cutpoint == "candidate"
                        && stage.completed == 0
                        && stage.candidate.is_some())
                {
                    std::process::exit(91);
                }
                Ok(())
            };
            let before_publish = |identity| {
                persist(MutationCheckpoint::PublicationCandidate(NamespaceOutput {
                    name: "tree-target".into(),
                    identity,
                }))?;
                if matches!(cutpoint.as_str(), "root" | "root-mode") {
                    if cutpoint == "root-mode" {
                        let record = service.list(OperationId(0), 1).unwrap().remove(0);
                        let stage = &record.tree_copy.as_ref().unwrap().stage;
                        let directory = root.join(&stage.wrapper_name).join("tree/a-dir");
                        fs::set_permissions(&directory, fs::Permissions::from_mode(0o500)).unwrap();
                        fs::File::open(directory).unwrap().sync_all().unwrap();
                    }
                    std::process::exit(91);
                }
                Ok(())
            };
            let after_sync = |identity| {
                if cutpoint == "root-visible" {
                    std::process::exit(91);
                }
                persist(MutationCheckpoint::TreeCopySynced(identity))
            };
            let value = copy_tree_resumable(
                &plan,
                &parent,
                &root,
                std::ffi::OsStr::new("tree-target"),
                &Cancellation::default(),
                TreeCopyCallbacks {
                    progress: &progress,
                    checkpoint: &checkpoint,
                    before_publish: &before_publish,
                    after_sync: Some(&after_sync),
                },
            )
            .unwrap();
            let identity = value.receipt.identity;
            (
                MutationExecution {
                    value,
                    effect: MutationEffect::Completed,
                    detail: "tree synced".into(),
                },
                Some(NamespaceOutput {
                    name: "tree-target".into(),
                    identity,
                }),
                None,
            )
        },
    );
    panic!("tree missed cutpoint: {result:?}");
}
fn assert_tree_payload(path: &Path) {
    assert_eq!(
        fs::read(path.join("a-dir/payload")).unwrap(),
        b"nested exact tree bytes"
    );
    assert_eq!(
        fs::read(path.join(OsString::from_vec(b"b-raw-\xff".to_vec()))).unwrap(),
        b"raw exact tree bytes"
    );
    assert_eq!(
        fs::read_link(path.join("z-link")).unwrap(),
        Path::new("a-dir/payload")
    );
}
#[test]
fn v11_tree_copy_real_member_receipt_and_publication_gaps_resume_same_tree_once() {
    for cutpoint in ["member", "candidate", "gap"] {
        let f = tree_resume_fixture();
        run_tree_resume_child(&f, cutpoint);
        let service = OperationService::new(f.open());
        if cutpoint == "gap" {
            service
                .lock()
                .unwrap()
                .connection
                .execute_batch("DROP TRIGGER stop_tree_cutpoint;")
                .unwrap();
        }
        let record = service.list(OperationId(0), 10).unwrap().remove(0);
        assert_eq!(record.state, OperationState::Committing);
        let saved = record.tree_copy.as_ref().unwrap();
        let tree = f.0.join(&saved.stage.wrapper_name).join("tree");
        assert_eq!(file_identity(&tree), saved.stage.tree_identity);
        assert!(!f.0.join("tree-target").exists());
        assert_eq!(
            saved.stage.completed,
            match cutpoint {
                "member" => 2,
                "gap" => 1,
                _ => 0,
            }
        );
        if cutpoint == "candidate" {
            assert_eq!(
                file_identity(&f.0.join(&saved.stage.wrapper_name).join("work/item")),
                saved.stage.candidate.unwrap()
            );
        }
        if cutpoint == "gap" {
            assert_eq!(
                file_identity(&tree.join("a-dir/payload")),
                saved.stage.candidate.unwrap()
            );
        }
        let copied_member = tree
            .join("a-dir/payload")
            .exists()
            .then(|| file_identity(&tree.join("a-dir/payload")));
        let approved = service.prepare_recovery(record.id).unwrap().unwrap();
        assert!(
            matches!(approved.action(), RecoveryAction::ResumeTreeCopy { completed, entries, .. } if *completed == saved.stage.completed && *entries == saved.stage.entries)
        );
        assert!(matches!(
            service.apply_recovery(approved.clone()).unwrap(),
            RecoveryApplied::TreeCopyResumed
        ));
        assert!(service.apply_recovery(approved).is_err());
        let target = f.0.join("tree-target");
        assert_eq!(file_identity(&target), saved.stage.tree_identity);
        if let Some(identity) = copied_member {
            assert_eq!(file_identity(&target.join("a-dir/payload")), identity);
        }
        assert_tree_payload(&target);
        assert_tree_payload(&f.0.join("tree-source"));
        assert_eq!(
            fs::read(f.0.join("protected")).unwrap(),
            b"tree protected object"
        );
        let completed = service.get(record.id).unwrap().unwrap();
        assert_eq!(completed.state, OperationState::Completed);
        assert_eq!(service.list(OperationId(0), 10).unwrap().len(), 1);
        drop(service);
        assert_eq!(f.open().get(record.id).unwrap(), Some(completed));
    }
}
#[test]
fn v11_synced_tree_copy_finishes_journal_only_with_offline_routes_and_later_occupant() {
    let f = tree_resume_fixture();
    run_tree_resume_child(&f, "synced");
    let service = OperationService::new(f.open());
    service
        .lock()
        .unwrap()
        .connection
        .execute_batch("DROP TRIGGER stop_tree_cutpoint;")
        .unwrap();
    let record = service.list(OperationId(0), 10).unwrap().remove(0);
    let saved = record.tree_copy.as_ref().unwrap();
    assert!(saved.synced);
    let target = f.0.join("tree-target");
    let parked = f.0.join("parked-tree");
    fs::rename(&target, &parked).unwrap();
    fs::write(&target, b"foreign later target").unwrap();
    let foreign = file_identity(&target);
    fs::rename(f.0.join("tree-source"), f.0.join("offline-source")).unwrap();
    let approved = service.prepare_recovery(record.id).unwrap().unwrap();
    assert!(matches!(
        approved.action(),
        RecoveryAction::FinishSyncedTreeCopy { .. }
    ));
    assert!(matches!(
        service.apply_recovery(approved.clone()).unwrap(),
        RecoveryApplied::TreeCopyPublicationFinished
    ));
    assert!(service.apply_recovery(approved).is_err());
    assert_eq!(file_identity(&parked), saved.stage.tree_identity);
    assert_tree_payload(&parked);
    assert_tree_payload(&f.0.join("offline-source"));
    assert_eq!(file_identity(&target), foreign);
    assert_eq!(fs::read(target).unwrap(), b"foreign later target");
    assert_eq!(
        service.get(record.id).unwrap().unwrap().state,
        OperationState::Completed
    );
}

#[test]
fn v11_tree_copy_approval_refuses_changed_source_stage_and_destination() {
    for damage in ["source", "stage", "target"] {
        let f = tree_resume_fixture();
        run_tree_resume_child(&f, "member");
        let service = OperationService::new(f.open());
        let record = service.list(OperationId(0), 10).unwrap().remove(0);
        let stage = &record.tree_copy.as_ref().unwrap().stage;
        let tree = f.0.join(&stage.wrapper_name).join("tree");
        let copied = file_identity(&tree.join("a-dir/payload"));
        let approved = service.prepare_recovery(record.id).unwrap().unwrap();
        let foreign = match damage {
            "source" => {
                fs::write(f.0.join("tree-source/a-dir/payload"), b"changed source").unwrap();
                None
            }
            "stage" => {
                let path = tree.join("unknown");
                fs::write(&path, b"unknown staged object").unwrap();
                Some((path, b"unknown staged object".as_slice()))
            }
            _ => {
                let path = f.0.join("tree-target");
                fs::write(&path, b"foreign destination").unwrap();
                Some((path, b"foreign destination".as_slice()))
            }
        };
        let identity = foreign.as_ref().map(|(path, _)| file_identity(path));
        let outcome = service.apply_recovery(approved);
        assert!(!matches!(
            outcome,
            Ok(RecoveryApplied::TreeCopyResumed | RecoveryApplied::TreeCopyPublicationFinished)
        ));
        assert_eq!(file_identity(&tree), stage.tree_identity);
        assert_eq!(file_identity(&tree.join("a-dir/payload")), copied);
        assert_eq!(
            fs::read(tree.join("a-dir/payload")).unwrap(),
            b"nested exact tree bytes"
        );
        if let Some((path, bytes)) = foreign {
            assert_eq!(Some(file_identity(&path)), identity);
            assert_eq!(fs::read(path).unwrap(), bytes);
        }
        assert_ne!(
            service.get(record.id).unwrap().unwrap().state,
            OperationState::Completed
        );
        assert_eq!(
            fs::read(f.0.join("protected")).unwrap(),
            b"tree protected object"
        );
    }
}

#[test]
fn v11_tree_copy_resume_requires_the_original_worker_lease_to_stop() {
    use std::{
        io::Write,
        process::{Child, Command, Stdio},
        time::{Duration, Instant},
    };
    struct RunningChild(Child);
    impl Drop for RunningChild {
        fn drop(&mut self) {
            if self.0.try_wait().ok().flatten().is_none() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }
    let f = tree_resume_fixture();
    let mut child = RunningChild(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "tests::tree_copy_resume_cutpoint_child",
                "--exact",
                "--ignored",
                "--test-threads=1",
            ])
            .env("JWM_OPS_TREE_FIXTURE", &f.0)
            .env("JWM_OPS_TREE_CUTPOINT", "live")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !f.0.join("tree-ready").exists() {
        assert!(Instant::now() < deadline);
        assert!(child.0.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(10));
    }
    let service = OperationService::new(OperationStore::open_existing(&f.base()).unwrap().unwrap());
    let record = service.list(OperationId(0), 10).unwrap().remove(0);
    assert_eq!(record.tree_copy.as_ref().unwrap().stage.completed, 2);
    assert!(service.prepare_recovery(record.id).unwrap().is_none());
    child.0.stdin.take().unwrap().write_all(&[1]).unwrap();
    assert_eq!(child.0.wait().unwrap().code(), Some(91));
    let approved = service.prepare_recovery(record.id).unwrap().unwrap();
    assert!(matches!(
        approved.action(),
        RecoveryAction::ResumeTreeCopy { .. }
    ));
    let writer = OperationService::new(f.open());
    assert!(matches!(
        writer.apply_recovery(approved).unwrap(),
        RecoveryApplied::TreeCopyResumed
    ));
    assert_tree_payload(&f.0.join("tree-target"));
}

#[test]
fn v10_tree_copy_migration_preserves_legacy_gate_without_inventing_stage() {
    let f = tree_resume_fixture();
    let source = f.0.join("tree-source");
    let mut store = f.open();
    let key = store.issue_request_key().unwrap();
    let (created, lease) = store
        .begin_issued_operation(
            key,
            OperationIntent {
                kind: OperationKind::CopyTree,
                sources: vec![FileReference {
                    path: source.clone(),
                    identity: file_identity(&source),
                }],
                destination: Some(Destination {
                    directory: FileReference {
                        path: f.0.clone(),
                        identity: f.base().identity(),
                    },
                    name: Some("tree-target".into()),
                }),
            },
        )
        .unwrap();
    let CreateResult::Created(mut record) = created else {
        panic!("fresh tree key");
    };
    for (state, effect) in [
        (OperationState::Prepared, EffectState::NoChange),
        (OperationState::Running, EffectState::NoChange),
        (OperationState::Committing, EffectState::Uncertain),
    ] {
        record = apply(&mut store, &record, change(state, effect));
    }
    drop(lease);
    drop(store);
    let db = Connection::open(f.database()).unwrap();
    db.execute_batch(downgrade_sql!(
        "DROP TABLE superseded_tree_retirement;
             DROP TABLE held_restaging;
             DROP TABLE restaging_attempt;
             DROP TABLE move_tree_retirement_link;
             ALTER TABLE tree_copy_stage DROP COLUMN hard_links;
             ALTER TABLE move_tree_retirement DROP COLUMN link_count;
             DROP TABLE move_symlink_transfer;
             DROP TABLE move_regular_retirement;
             DROP TABLE move_tree_retirement_parent;
             DROP TABLE move_tree_retirement;
             DROP TABLE move_tree_transfer;
             DROP TABLE tree_copy_member_stage;
             DROP TABLE tree_copy_stage; PRAGMA user_version=10;"
    ))
    .unwrap();
    drop(db);
    let observer = OperationStore::open_existing(&f.base()).unwrap().unwrap();
    assert_eq!(observer.get(record.id).unwrap(), Some(record.clone()));
    drop(observer);
    let service = OperationService::new(f.open());
    assert_eq!(service.get(record.id).unwrap(), Some(record.clone()));
    assert!(service.prepare_recovery(record.id).unwrap().is_none());
    assert!(!f.0.join("tree-target").exists());
    assert_tree_payload(&source);
}

#[test]
fn tree_root_publication_process_cuts_continue_exact_inodes_once_including_partial_modes() {
    for cutpoint in ["root", "root-mode", "root-visible"] {
        let f = tree_resume_fixture();
        if cutpoint == "root-mode" {
            fs::set_permissions(
                f.0.join("tree-source/a-dir"),
                fs::Permissions::from_mode(0o500),
            )
            .unwrap();
        }
        run_tree_resume_child(&f, cutpoint);
        let service = OperationService::new(f.open());
        let record = service.list(OperationId(0), 1).unwrap().remove(0);
        let saved = record.tree_copy.as_ref().unwrap();
        assert!(!saved.synced);
        assert_eq!(saved.stage.completed, saved.stage.entries);
        assert!(saved.stage.candidate.is_none());
        let target = f.0.join("tree-target");
        let before = if cutpoint == "root-visible" {
            target.clone()
        } else {
            f.0.join(&saved.stage.wrapper_name).join("tree")
        };
        assert_eq!(file_identity(&before), saved.stage.tree_identity);
        assert_tree_payload(&before);
        let identities = ["a-dir", "a-dir/payload", "z-link"]
            .map(|name| (name, file_identity(&before.join(name))));
        let approved = service.prepare_recovery(record.id).unwrap().unwrap();
        assert!(
            matches!(approved.action(), RecoveryAction::ContinueTreeCopyPublication { from, to } if from == &f.0.join("tree-source") && to == &target)
        );
        assert!(matches!(
            service.apply_recovery(approved.clone()).unwrap(),
            RecoveryApplied::TreeCopyPublicationContinued
        ));
        assert!(service.apply_recovery(approved).is_err());
        assert_eq!(file_identity(&target), saved.stage.tree_identity);
        for (name, identity) in identities {
            assert_eq!(file_identity(&target.join(name)), identity);
        }
        assert_tree_payload(&target);
        assert_tree_payload(&f.0.join("tree-source"));
        let completed = service.get(record.id).unwrap().unwrap();
        assert_eq!(completed.state, OperationState::Completed);
        assert!(completed.tree_copy.as_ref().unwrap().synced);
        assert_eq!(service.list(OperationId(0), 10).unwrap().len(), 1);
        if cutpoint == "root-mode" {
            assert_eq!(
                fs::metadata(target.join("a-dir")).unwrap().mode() & 0o7777,
                0o500
            );
            fs::set_permissions(target.join("a-dir"), fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(
                f.0.join("tree-source/a-dir"),
                fs::Permissions::from_mode(0o700),
            )
            .unwrap();
        }
        assert_eq!(
            fs::read(f.0.join("protected")).unwrap(),
            b"tree protected object"
        );
        drop(service);
        assert_eq!(f.open().get(record.id).unwrap(), Some(completed));
    }
}

#[test]
fn tree_root_publication_stale_routes_never_adopt_foreign_or_modified_objects() {
    for (cutpoint, damage) in [
        ("root", "target"),
        ("root-visible", "bytes"),
        ("root-visible", "visible-target"),
        ("root-visible", "mode"),
        ("root", "missing-stage"),
        ("root", "foreign-stage"),
        ("root", "source"),
    ] {
        let f = tree_resume_fixture();
        run_tree_resume_child(&f, cutpoint);
        let service = OperationService::new(f.open());
        let record = service.list(OperationId(0), 1).unwrap().remove(0);
        let stage = &record.tree_copy.as_ref().unwrap().stage;
        let wrapper = f.0.join(&stage.wrapper_name);
        let parked = f.0.join("parked-publication-stage");
        let target = f.0.join("tree-target");
        let tree = if cutpoint == "root-visible" {
            target.clone()
        } else {
            wrapper.join("tree")
        };
        let payload_identity = file_identity(&tree.join("a-dir/payload"));
        let approved = service.prepare_recovery(record.id).unwrap().unwrap();
        match damage {
            "target" => fs::write(&target, b"foreign tree target").unwrap(),
            "visible-target" => {
                fs::rename(&target, &parked).unwrap();
                fs::write(&target, b"foreign tree target").unwrap();
            }
            "bytes" => fs::write(tree.join("a-dir/payload"), b"modified same inode").unwrap(),
            "mode" => fs::set_permissions(
                tree.join("a-dir/payload"),
                fs::Permissions::from_mode(0o777),
            )
            .unwrap(),
            "missing-stage" | "foreign-stage" => {
                fs::rename(&wrapper, &parked).unwrap();
                if damage == "foreign-stage" {
                    fs::DirBuilder::new().mode(0o700).create(&wrapper).unwrap();
                    fs::write(wrapper.join("foreign"), b"foreign wrapper").unwrap();
                }
            }
            "source" => {
                fs::write(f.0.join("tree-source/a-dir/payload"), b"changed source").unwrap()
            }
            _ => unreachable!(),
        }
        let outcome = service.apply_recovery(approved);
        assert!(!matches!(
            outcome,
            Ok(RecoveryApplied::TreeCopyPublicationContinued
                | RecoveryApplied::TreeCopyPublicationFinished
                | RecoveryApplied::TreeCopyResumed)
        ));
        let actual = if damage == "visible-target" {
            parked.clone()
        } else if matches!(damage, "missing-stage" | "foreign-stage") {
            parked.join("tree")
        } else {
            tree
        };
        assert_eq!(file_identity(&actual), stage.tree_identity);
        assert_eq!(
            file_identity(&actual.join("a-dir/payload")),
            payload_identity
        );
        if damage == "bytes" {
            assert_eq!(
                fs::read(actual.join("a-dir/payload")).unwrap(),
                b"modified same inode"
            );
        } else {
            assert_tree_payload(&actual);
        }
        if damage == "mode" {
            assert_eq!(
                fs::metadata(actual.join("a-dir/payload")).unwrap().mode() & 0o7777,
                0o777
            );
        }
        if matches!(damage, "target" | "visible-target") {
            assert_eq!(fs::read(&target).unwrap(), b"foreign tree target");
        }
        if damage == "foreign-stage" {
            assert_eq!(
                fs::read(wrapper.join("foreign")).unwrap(),
                b"foreign wrapper"
            );
        }
        if damage == "source" {
            assert_eq!(
                fs::read(f.0.join("tree-source/a-dir/payload")).unwrap(),
                b"changed source"
            );
        }
        assert_ne!(
            service.get(record.id).unwrap().unwrap().state,
            OperationState::Completed
        );
        assert_eq!(
            fs::read(f.0.join("protected")).unwrap(),
            b"tree protected object"
        );
    }
}

fn tree_member_bytes_fixture() -> Fixture {
    let f = tree_resume_fixture();
    fs::remove_file(f.0.join("tree-source/a-dir/payload")).unwrap();
    write_partial_pattern(&f.0.join("tree-source/a-dir/payload"));
    f
}
fn run_tree_member_bytes_child(f: &Fixture, mode: &str, threshold: u64) {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "tests::tree_copy_resume_cutpoint_child",
            "--exact",
            "--ignored",
            "--test-threads=1",
        ])
        .env("JWM_OPS_TREE_FIXTURE", &f.0)
        .env("JWM_OPS_TREE_CUTPOINT", mode)
        .env("JWM_OPS_TREE_THRESHOLD", threshold.to_string())
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(91), "tree byte child missed {mode}");
}
fn tree_member_payload(f: &Fixture, stage: &jwm_file_core::TreeCopyStageCheckpoint) -> PathBuf {
    let member = stage.member_regular.as_ref().unwrap();
    let work = f.0.join(&stage.wrapper_name).join("work");
    assert_eq!(file_identity(&work), stage.work_identity);
    let inner = work.join(&member.stage.staging_name);
    assert_eq!(file_identity(&inner), member.stage.staging_identity);
    let payload = inner.join("payload");
    assert_eq!(file_identity(&payload), member.stage.payload_identity);
    payload
}
#[test]
fn v12_tree_regular_member_resumes_two_synced_byte_prefixes_in_the_same_nested_stage() {
    let f = tree_member_bytes_fixture();
    let source = f.0.join("tree-source/a-dir/payload");
    let original = file_identity(&source);
    run_tree_member_bytes_child(&f, "bytes-start", 0);
    let service = OperationService::new(f.open());
    let first = service.list(OperationId(0), 1).unwrap().remove(0);
    let saved = &first.tree_copy.as_ref().unwrap().stage;
    assert_eq!(saved.completed, 1);
    assert!(saved.candidate.is_none());
    assert!(first.mutation_progress.publication_candidate.is_none());
    let member = saved.member_regular.as_ref().unwrap();
    assert_eq!(member.stage.synced_bytes, PARTIAL_COPY_QUANTUM);
    assert_eq!(
        member.source_parent,
        file_identity(source.parent().unwrap())
    );
    assert_eq!(member.stage.source.metadata.file, original);
    assert!(!member.gate);
    assert!(member.synced.is_none());
    let payload = tree_member_payload(&f, saved);
    assert_partial_pattern(&payload, PARTIAL_COPY_QUANTUM, false);
    damage_unsynced_partial_tail(&payload, PARTIAL_COPY_QUANTUM);
    let stale = service.prepare_recovery(first.id).unwrap().unwrap();
    drop(service);
    run_tree_member_bytes_child(&f, "bytes-resume", PARTIAL_COPY_QUANTUM);
    let service = OperationService::new(f.open());
    let second = service.get(first.id).unwrap().unwrap();
    let next = &second.tree_copy.as_ref().unwrap().stage;
    let next_member = next.member_regular.as_ref().unwrap();
    assert_eq!(next.completed, saved.completed);
    assert_eq!(next.wrapper_name, saved.wrapper_name);
    assert_eq!(next_member.source_parent, member.source_parent);
    assert!(!next_member.gate);
    assert!(next_member.synced.is_none());
    assert!(
        second.tree_copy.as_ref().unwrap().generation
            > first.tree_copy.as_ref().unwrap().generation
    );
    assert_eq!(next.prefix_digest, saved.prefix_digest);
    assert_eq!(next.tree_identity, saved.tree_identity);
    assert_eq!(next.work_identity, saved.work_identity);
    assert_eq!(next.wrapper_identity, saved.wrapper_identity);
    assert_eq!(
        next_member.stage.staging_identity,
        member.stage.staging_identity
    );
    assert_eq!(
        next_member.stage.payload_identity,
        member.stage.payload_identity
    );
    assert_eq!(next_member.stage.synced_bytes, 2 * PARTIAL_COPY_QUANTUM);
    assert!(second.mutation_progress.publication_candidate.is_none());
    assert_partial_pattern(&payload, 2 * PARTIAL_COPY_QUANTUM, false);
    damage_unsynced_partial_tail(&payload, 2 * PARTIAL_COPY_QUANTUM);
    assert!(service.apply_recovery(stale).is_err());
    let approved = service.prepare_recovery(first.id).unwrap().unwrap();
    assert!(matches!(
        service.apply_recovery(approved.clone()).unwrap(),
        RecoveryApplied::TreeCopyResumed
    ));
    assert!(service.apply_recovery(approved).is_err());
    let target = f.0.join("tree-target");
    assert_eq!(file_identity(&target), saved.tree_identity);
    assert_eq!(
        file_identity(&target.join("a-dir/payload")),
        member.stage.payload_identity
    );
    assert_partial_pattern(&target.join("a-dir/payload"), PARTIAL_COPY_SIZE, true);
    assert_partial_pattern(&source, PARTIAL_COPY_SIZE, true);
    assert_eq!(file_identity(&source), original);
    assert_eq!(
        fs::read(f.0.join("protected")).unwrap(),
        b"tree protected object"
    );
    let completed = service.get(first.id).unwrap().unwrap();
    assert_eq!(completed.state, OperationState::Completed);
    assert_eq!(service.list(OperationId(0), 10).unwrap().len(), 1);
    drop(service);
    assert_eq!(f.open().get(first.id).unwrap(), Some(completed));
}

#[test]
fn v12_nested_tree_regular_publication_cuts_retain_exact_member_and_continue() {
    for cutpoint in ["member-gate", "member-published", "member-synced"] {
        let f = tree_resume_fixture();
        run_tree_resume_child(&f, cutpoint);
        let service = OperationService::new(f.open());
        if cutpoint == "member-published" {
            service
                .lock()
                .unwrap()
                .connection
                .execute_batch("DROP TRIGGER stop_tree_cutpoint;")
                .unwrap();
        }
        let record = service.list(OperationId(0), 1).unwrap().remove(0);
        let stage = &record.tree_copy.as_ref().unwrap().stage;
        let member = stage.member_regular.as_ref().unwrap();
        assert_eq!(stage.completed, 1);
        assert!(stage.candidate.is_none());
        assert!(record.mutation_progress.publication_candidate.is_none());
        assert!(member.gate);
        assert_eq!(member.synced.is_some(), cutpoint == "member-synced");
        assert_eq!(member.stage.synced_bytes, member.stage.source.metadata.size);
        let work = f.0.join(&stage.wrapper_name).join("work");
        assert_eq!(file_identity(&work), stage.work_identity);
        let retained = if cutpoint == "member-gate" {
            assert!(!work.join("item").exists());
            tree_member_payload(&f, stage)
        } else {
            work.join("item")
        };
        assert_eq!(file_identity(&retained), member.stage.payload_identity);
        assert_eq!(fs::read(&retained).unwrap(), b"nested exact tree bytes");
        let approved = service.prepare_recovery(record.id).unwrap().unwrap();
        assert!(matches!(
            service.apply_recovery(approved.clone()).unwrap(),
            RecoveryApplied::TreeCopyResumed
        ));
        assert!(service.apply_recovery(approved).is_err());
        let target = f.0.join("tree-target");
        assert_eq!(file_identity(&target), stage.tree_identity);
        assert_eq!(
            file_identity(&target.join("a-dir/payload")),
            member.stage.payload_identity
        );
        assert_tree_payload(&target);
        assert_tree_payload(&f.0.join("tree-source"));
        assert_eq!(
            fs::read(f.0.join("protected")).unwrap(),
            b"tree protected object"
        );
        assert_eq!(
            service.get(record.id).unwrap().unwrap().state,
            OperationState::Completed
        );
    }
}

#[test]
fn v12_tree_regular_byte_resume_refuses_tampered_prefix_or_foreign_inner_stage() {
    use std::os::unix::fs::FileExt;
    for damage in ["prefix", "inner"] {
        let f = tree_member_bytes_fixture();
        run_tree_member_bytes_child(&f, "bytes-start", 0);
        let service = OperationService::new(f.open());
        let record = service.list(OperationId(0), 1).unwrap().remove(0);
        let stage = &record.tree_copy.as_ref().unwrap().stage;
        let member = stage.member_regular.as_ref().unwrap();
        let payload = tree_member_payload(&f, stage);
        let inner = payload.parent().unwrap();
        let parked = f.0.join("parked-inner-stage");
        let approved = service.prepare_recovery(record.id).unwrap().unwrap();
        if damage == "prefix" {
            let file = fs::File::options().write(true).open(&payload).unwrap();
            file.write_all_at(&[partial_pattern_byte(0) ^ 0xff], 0)
                .unwrap();
            file.sync_all().unwrap();
        } else {
            fs::rename(inner, &parked).unwrap();
            fs::DirBuilder::new().mode(0o700).create(inner).unwrap();
            fs::write(&payload, b"foreign inner payload").unwrap();
        }
        let foreign = file_identity(&payload);
        let outcome = service.apply_recovery(approved);
        assert!(!matches!(
            outcome,
            Ok(RecoveryApplied::TreeCopyResumed
                | RecoveryApplied::TreeCopyPublicationContinued
                | RecoveryApplied::TreeCopyPublicationFinished)
        ));
        assert!(!f.0.join("tree-target").exists());
        assert_eq!(file_identity(&payload), foreign);
        if damage == "prefix" {
            let mut first = [0];
            fs::File::open(&payload)
                .unwrap()
                .read_exact_at(&mut first, 0)
                .unwrap();
            assert_eq!(first[0], partial_pattern_byte(0) ^ 0xff);
        } else {
            assert_eq!(fs::read(&payload).unwrap(), b"foreign inner payload");
            assert_eq!(
                file_identity(&parked.join("payload")),
                member.stage.payload_identity
            );
            assert_partial_pattern(&parked.join("payload"), PARTIAL_COPY_QUANTUM, false);
        }
        assert_partial_pattern(
            &f.0.join("tree-source/a-dir/payload"),
            PARTIAL_COPY_SIZE,
            true,
        );
        assert_eq!(
            fs::read(f.0.join("protected")).unwrap(),
            b"tree protected object"
        );
        assert_ne!(
            service.get(record.id).unwrap().unwrap().state,
            OperationState::Completed
        );
    }
}

#[test]
fn v11_tree_copy_migration_preserves_completed_members_without_inventing_inner_stage() {
    let f = tree_resume_fixture();
    run_tree_resume_child(&f, "member");
    let before = f.open().list(OperationId(0), 1).unwrap().remove(0);
    assert!(
        before
            .tree_copy
            .as_ref()
            .unwrap()
            .stage
            .member_regular
            .is_none()
    );
    let db = Connection::open(f.database()).unwrap();
    db.execute_batch(downgrade_sql!(
        "DROP TABLE superseded_tree_retirement;
             DROP TABLE held_restaging;
             DROP TABLE restaging_attempt;
             DROP TABLE move_tree_retirement_link;
             ALTER TABLE tree_copy_stage DROP COLUMN hard_links;
             ALTER TABLE move_tree_retirement DROP COLUMN link_count;
             DROP TABLE move_symlink_transfer;
             DROP TABLE move_regular_retirement;
             DROP TABLE move_tree_retirement_parent;
             DROP TABLE move_tree_retirement;
             DROP TABLE move_tree_transfer;
             DROP TABLE tree_copy_member_stage; PRAGMA user_version=11;"
    ))
    .unwrap();
    drop(db);
    let observer = OperationStore::open_existing(&f.base()).unwrap().unwrap();
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    drop(observer);
    let service = OperationService::new(f.open());
    assert_eq!(service.get(before.id).unwrap(), Some(before.clone()));
    let approved = service.prepare_recovery(before.id).unwrap().unwrap();
    assert!(matches!(
        service.apply_recovery(approved).unwrap(),
        RecoveryApplied::TreeCopyResumed
    ));
    assert_eq!(
        file_identity(&f.0.join("tree-target")),
        before.tree_copy.as_ref().unwrap().stage.tree_identity
    );
    assert_tree_payload(&f.0.join("tree-target"));
    assert_tree_payload(&f.0.join("tree-source"));
}

fn cross_mount_folder_move_fixture() -> CrossMountMoveFixture {
    let f = CrossMountMoveFixture::new();
    fs::remove_file(f.source()).unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(f.source())
        .unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(f.source().join("a-dir"))
        .unwrap();
    write_partial_pattern(&f.source().join("a-dir/payload"));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(f.source().join("empty"))
        .unwrap();
    fs::write(
        f.source().join(OsString::from_vec(b"b-raw-\xff".to_vec())),
        b"folder raw bytes",
    )
    .unwrap();
    symlink("a-dir/payload", f.source().join("z-link")).unwrap();
    f.state.base().sync_entries().unwrap();
    f
}
fn assert_cross_mount_folder_payload(path: &Path) {
    assert_partial_pattern(&path.join("a-dir/payload"), PARTIAL_COPY_SIZE, true);
    assert_eq!(
        fs::read(path.join(OsString::from_vec(b"b-raw-\xff".to_vec()))).unwrap(),
        b"folder raw bytes"
    );
    assert!(path.join("empty").is_dir());
    assert_eq!(
        fs::read_link(path.join("z-link")).unwrap(),
        Path::new("a-dir/payload")
    );
}
fn run_cross_mount_folder_child(f: &CrossMountMoveFixture, cutpoint: &str) {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "tests::cross_mount_folder_move_cutpoint_child",
            "--exact",
            "--ignored",
            "--test-threads=1",
        ])
        .env("JWM_OPS_FOLDER_MOVE_STATE", &f.state.0)
        .env("JWM_OPS_FOLDER_MOVE_TARGET", &f.target.0)
        .env("JWM_OPS_FOLDER_MOVE_CUTPOINT", cutpoint)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(92), "folder Move missed {cutpoint}");
}
#[test]
#[ignore = "internal subprocess for cross-mount directory Move durable phases"]
fn cross_mount_folder_move_cutpoint_child() {
    use jwm_file_core::{
        Cancellation, FolderMoveSource, MoveCheckpoint,
        move_folder_across_mounts_resumable_with_receipt,
    };
    let root = PathBuf::from(std::env::var_os("JWM_OPS_FOLDER_MOVE_STATE").unwrap());
    let target_root = PathBuf::from(std::env::var_os("JWM_OPS_FOLDER_MOVE_TARGET").unwrap());
    let cutpoint = std::env::var("JWM_OPS_FOLDER_MOVE_CUTPOINT").unwrap();
    let parent = DirectoryHandle::open(&root).unwrap();
    let target_parent = DirectoryHandle::open(&target_root).unwrap();
    let source = root.join(OsString::from_vec(b"move-source-\xff.bin".to_vec()));
    let store = OperationStore::open(&parent).unwrap();
    if cutpoint == "published" {
        store
            .connection
            .create_scalar_function(
                "exit_folder_destination",
                0,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8
                    | rusqlite::functions::FunctionFlags::SQLITE_INNOCUOUS,
                |_| -> rusqlite::Result<i64> { std::process::exit(92) },
            )
            .unwrap();
        store.connection.execute_batch("CREATE TRIGGER stop_folder_destination BEFORE UPDATE OF synced ON tree_copy_stage WHEN NEW.synced=1 AND OLD.synced=0 BEGIN SELECT exit_folder_destination(); END;").unwrap();
    }
    let service = OperationService::new(store);
    let identity = file_identity(&source);
    let intent = OperationIntent {
        kind: OperationKind::Move,
        sources: vec![FileReference {
            path: source.clone(),
            identity,
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: target_root.clone(),
                identity: target_parent.identity(),
            },
            name: source.file_name().map(ToOwned::to_owned),
        }),
    };
    let result = service.execute_mutation_reversible::<()>(
        service.issue_request_key().unwrap(),
        intent,
        "folder Move process fixture",
        |persist| {
            let checkpoint = |event: MoveCheckpoint| {
                let stop = match &event {
                    MoveCheckpoint::TreeStaging { stage, .. } => {
                        cutpoint == "partial"
                            && stage.member_regular.as_ref().is_some_and(|member| {
                                member.stage.synced_bytes == PARTIAL_COPY_QUANTUM
                            })
                    }
                    MoveCheckpoint::PublicationCandidate { .. } => cutpoint == "candidate",
                    MoveCheckpoint::TreeDestinationSynced { .. } => cutpoint == "destination",
                    MoveCheckpoint::TreeSourceRetired => cutpoint == "retired",
                    MoveCheckpoint::RetirementBound { .. } => cutpoint == "bound",
                    MoveCheckpoint::SourceDeleteStarted => cutpoint == "delete_started",
                    _ => false,
                };
                record_move_checkpoint(event, persist, |_| {
                    panic!("cross-mount folder cannot grant same-mount reversal")
                })?;
                if stop {
                    std::process::exit(92);
                }
                Ok(())
            };
            let result = move_folder_across_mounts_resumable_with_receipt(
                FolderMoveSource {
                    parent: &parent,
                    displayed_parent: &root,
                    name: source.file_name().unwrap(),
                    identity,
                },
                &target_parent,
                &target_root,
                &Cancellation::default(),
                &|event| {
                    if cutpoint == "held" && matches!(event, jwm_file_core::CopyProgress::Retiring)
                    {
                        std::process::exit(92);
                    }
                },
                &checkpoint,
            );
            panic!("folder Move missed phase: {result:?}");
        },
    );
    panic!("folder Move admission failed: {result:?}");
}

#[test]
fn cross_mount_folder_move_process_phases_resume_one_exact_tree_and_operation() {
    for cutpoint in [
        "partial",
        "candidate",
        "published",
        "destination",
        "retired",
    ] {
        let f = cross_mount_folder_move_fixture();
        let source = f.source();
        let target = f.destination();
        let original = file_identity(&source);
        run_cross_mount_folder_child(&f, cutpoint);
        let service = OperationService::new(f.state.open());
        if cutpoint == "published" {
            service
                .lock()
                .unwrap()
                .connection
                .execute_batch("DROP TRIGGER stop_folder_destination;")
                .unwrap();
        }
        let record = service.list(OperationId(0), 1).unwrap().remove(0);
        assert_eq!(record.state, OperationState::Committing);
        assert_eq!(record.intent.kind, OperationKind::Move);
        let tree = record.tree_copy.as_ref().unwrap();
        let move_tree = record.move_tree.as_ref().unwrap();
        assert_eq!(move_tree.source.metadata.file, original);
        assert_eq!(move_tree.source_retired, cutpoint == "retired");
        let root_id = tree.stage.tree_identity;
        assert_ne!(root_id.device, original.device);
        let member_id = if cutpoint == "partial" {
            let member = tree.stage.member_regular.as_ref().unwrap();
            assert_eq!(member.stage.synced_bytes, PARTIAL_COPY_QUANTUM);
            let path = f
                .target
                .0
                .join(&tree.stage.wrapper_name)
                .join("work")
                .join(&member.stage.staging_name)
                .join("payload");
            assert_eq!(file_identity(&path), member.stage.payload_identity);
            assert_partial_pattern(&path, PARTIAL_COPY_QUANTUM, false);
            member.stage.payload_identity
        } else {
            let visible = if matches!(cutpoint, "published" | "destination" | "retired") {
                target.clone()
            } else {
                f.target.0.join(&tree.stage.wrapper_name).join("tree")
            };
            assert_eq!(file_identity(&visible), root_id);
            assert_cross_mount_folder_payload(&visible);
            file_identity(&visible.join("a-dir/payload"))
        };
        if cutpoint == "retired" {
            assert!(!source.exists());
        } else {
            assert_eq!(file_identity(&source), original);
            assert_cross_mount_folder_payload(&source);
        }
        if matches!(cutpoint, "partial" | "candidate") {
            assert!(!target.exists());
            assert!(!tree.synced);
        } else {
            assert_eq!(tree.synced, cutpoint != "published");
        }
        if cutpoint != "retired" {
            assert!(record.mutation_progress.move_retirement.is_none());
        }
        let approved = service.prepare_recovery(record.id).unwrap().unwrap();
        if cutpoint == "retired" {
            assert!(
                matches!(approved.action(), RecoveryAction::FinishRetiredFolderMove { from, to } if from == &source && to == &target)
            );
        } else {
            assert!(
                matches!(approved.action(), RecoveryAction::ResumeFolderMove { from, to, .. } if from == &source && to == &target)
            );
        }
        if cutpoint == "partial" {
            assert!(
                matches!(approved.action(), RecoveryAction::ResumeFolderMove { member_progress: Some((completed,total)), .. } if *completed == PARTIAL_COPY_QUANTUM && *total == PARTIAL_COPY_SIZE)
            );
        }
        let outcome = service.apply_recovery(approved.clone()).unwrap();
        assert!(
            matches!(
                outcome,
                RecoveryApplied::FolderMoveResumed | RecoveryApplied::RetiredFolderMoveFinished
            ),
            "{cutpoint}: {outcome:?}"
        );
        assert!(service.apply_recovery(approved).is_err());
        assert!(!source.exists());
        assert_eq!(file_identity(&target), root_id);
        assert_eq!(file_identity(&target.join("a-dir/payload")), member_id);
        assert_cross_mount_folder_payload(&target);
        f.assert_protected();
        let completed = service.get(record.id).unwrap().unwrap();
        assert_eq!(completed.state, OperationState::Completed);
        assert!(completed.move_tree.as_ref().unwrap().source_retired);
        assert_eq!(service.list(OperationId(0), 10).unwrap().len(), 1);
        drop(service);
        assert_eq!(f.state.open().get(record.id).unwrap(), Some(completed));
    }
}

#[test]
fn cross_mount_folder_move_replaced_destination_preserves_original_and_copied_tree() {
    for cutpoint in ["candidate", "published", "destination"] {
        let f = cross_mount_folder_move_fixture();
        let source = f.source();
        let target = f.destination();
        let original = file_identity(&source);
        run_cross_mount_folder_child(&f, cutpoint);
        let service = OperationService::new(f.state.open());
        if cutpoint == "published" {
            service
                .lock()
                .unwrap()
                .connection
                .execute_batch("DROP TRIGGER stop_folder_destination;")
                .unwrap();
        }
        let record = service.list(OperationId(0), 1).unwrap().remove(0);
        let stage = &record.tree_copy.as_ref().unwrap().stage;
        let approved = service.prepare_recovery(record.id).unwrap().unwrap();
        let parked = f.target.0.join("parked-copied-folder");
        if target.exists() {
            fs::rename(&target, &parked).unwrap();
        }
        fs::write(&target, b"foreign folder destination").unwrap();
        let foreign = file_identity(&target);
        let outcome = service.apply_recovery(approved);
        assert!(!matches!(
            outcome,
            Ok(RecoveryApplied::FolderMoveResumed | RecoveryApplied::RetiredFolderMoveFinished)
        ));
        assert_eq!(file_identity(&source), original);
        assert_cross_mount_folder_payload(&source);
        assert_eq!(file_identity(&target), foreign);
        assert_eq!(fs::read(&target).unwrap(), b"foreign folder destination");
        let copy = if matches!(cutpoint, "published" | "destination") {
            parked
        } else {
            f.target.0.join(&stage.wrapper_name).join("tree")
        };
        assert_eq!(file_identity(&copy), stage.tree_identity);
        assert_cross_mount_folder_payload(&copy);
        f.assert_protected();
        assert_ne!(
            service.get(record.id).unwrap().unwrap().state,
            OperationState::Completed
        );
    }
}

#[test]
fn cross_mount_folder_move_hold_restores_before_delete_but_partial_retirement_never_resumes() {
    for cutpoint in ["held", "delete_started"] {
        let f = cross_mount_folder_move_fixture();
        let source = f.source();
        let target = f.destination();
        let original = file_identity(&source);
        run_cross_mount_folder_child(&f, cutpoint);
        let service = OperationService::new(f.state.open());
        let record = service.list(OperationId(0), 1).unwrap().remove(0);
        let hold = &record
            .mutation_progress
            .move_retirement
            .as_ref()
            .unwrap()
            .path;
        assert!(!source.exists());
        assert_eq!(file_identity(hold), original);
        assert_cross_mount_folder_payload(hold);
        let target_id = file_identity(&target);
        assert_eq!(
            target_id,
            record.tree_copy.as_ref().unwrap().stage.tree_identity
        );
        if cutpoint == "held" {
            assert!(
                !record
                    .mutation_progress
                    .move_hold_binding
                    .unwrap()
                    .deletion_started
            );
            let approved = service.prepare_recovery(record.id).unwrap().unwrap();
            assert!(matches!(
                approved.action(),
                RecoveryAction::RestoreMoveSource { .. }
            ));
            assert!(matches!(
                service.apply_recovery(approved.clone()).unwrap(),
                RecoveryApplied::SourceRestored
            ));
            assert!(service.apply_recovery(approved).is_err());
            assert_eq!(file_identity(&source), original);
            assert_cross_mount_folder_payload(&source);
            let completed = service.get(record.id).unwrap().unwrap();
            assert_eq!(
                completed.recovery_resolution,
                Some(RecoveryResolution::SourceRestored)
            );
            assert!(!completed.move_tree.as_ref().unwrap().source_retired);
        } else {
            assert!(
                record
                    .mutation_progress
                    .move_hold_binding
                    .unwrap()
                    .deletion_started
            );
            // A real partial unlink is deliberately not evidence for finishing
            // source retirement or restoring a now-incomplete source tree.
            fs::remove_file(hold.join(OsString::from_vec(b"b-raw-\xff".to_vec()))).unwrap();
            let remaining = ["a-dir", "a-dir/payload", "empty", "z-link"]
                .map(|name| (name, file_identity(&hold.join(name))));
            let approved = service.prepare_recovery(record.id).unwrap().unwrap();
            assert!(matches!(
                approved.action(),
                RecoveryAction::ResumeHeldFolderMove { .. }
            ));
            let outcome = service.apply_recovery(approved);
            assert!(!matches!(
                outcome,
                Ok(RecoveryApplied::FolderMoveResumed | RecoveryApplied::RetiredFolderMoveFinished)
            ));
            assert_ne!(
                service.get(record.id).unwrap().unwrap().state,
                OperationState::Completed
            );
            assert_eq!(file_identity(hold), original);
            for (name, identity) in remaining {
                assert_eq!(file_identity(&hold.join(name)), identity);
            }
            assert_partial_pattern(&hold.join("a-dir/payload"), PARTIAL_COPY_SIZE, true);
            assert_eq!(
                fs::read_link(hold.join("z-link")).unwrap(),
                Path::new("a-dir/payload")
            );
            assert!(
                !hold
                    .join(OsString::from_vec(b"b-raw-\xff".to_vec()))
                    .exists()
            );
            assert!(!source.exists());
        }
        assert_eq!(file_identity(&target), target_id);
        assert_cross_mount_folder_payload(&target);
        f.assert_protected();
    }
}

#[test]
fn v12_legacy_directory_move_migration_never_invents_tree_retirement_evidence() {
    let f = Fixture::new();
    let source = f.0.join("legacy-folder");
    fs::DirBuilder::new().mode(0o700).create(&source).unwrap();
    fs::write(source.join("protected"), b"legacy directory bytes").unwrap();
    let mut store = f.open();
    let key = store.issue_request_key().unwrap();
    let (created, lease) = store
        .begin_issued_operation(
            key,
            OperationIntent {
                kind: OperationKind::Move,
                sources: vec![FileReference {
                    path: source.clone(),
                    identity: file_identity(&source),
                }],
                destination: Some(Destination {
                    directory: FileReference {
                        path: f.0.clone(),
                        identity: f.base().identity(),
                    },
                    name: Some("legacy-target".into()),
                }),
            },
        )
        .unwrap();
    let CreateResult::Created(mut record) = created else {
        panic!("fresh legacy Move key");
    };
    for (state, effect) in [
        (OperationState::Prepared, EffectState::NoChange),
        (OperationState::Running, EffectState::NoChange),
        (OperationState::Committing, EffectState::Uncertain),
    ] {
        record = apply(&mut store, &record, change(state, effect));
    }
    drop(lease);
    drop(store);
    let db = Connection::open(f.database()).unwrap();
    db.execute_batch(downgrade_sql!(
        "DROP TABLE superseded_tree_retirement;
             DROP TABLE held_restaging;
             DROP TABLE restaging_attempt;
             DROP TABLE move_tree_retirement_link;
             ALTER TABLE tree_copy_stage DROP COLUMN hard_links;
             ALTER TABLE move_tree_retirement DROP COLUMN link_count;
             DROP TABLE move_symlink_transfer;
             DROP TABLE move_regular_retirement;
             DROP TABLE move_tree_retirement_parent;
             DROP TABLE move_tree_retirement;
             DROP TABLE move_tree_transfer; PRAGMA user_version=12;"
    ))
    .unwrap();
    drop(db);
    let observer = OperationStore::open_existing(&f.base()).unwrap().unwrap();
    assert_eq!(observer.get(record.id).unwrap(), Some(record.clone()));
    drop(observer);
    let service = OperationService::new(f.open());
    assert_eq!(service.get(record.id).unwrap(), Some(record.clone()));
    assert!(record.move_tree.is_none());
    assert!(record.tree_copy.is_none());
    assert!(service.prepare_recovery(record.id).unwrap().is_none());
    assert_eq!(
        fs::read(source.join("protected")).unwrap(),
        b"legacy directory bytes"
    );
    assert!(!f.0.join("legacy-target").exists());
}

#[test]
fn held_folder_move_real_boundaries_continue_the_exact_original_wrapper_once() {
    for cutpoint in ["bound", "held", "delete_started"] {
        let f = cross_mount_folder_move_fixture();
        let source = f.source();
        let target = f.destination();
        let original = file_identity(&source);
        run_cross_mount_folder_child(&f, cutpoint);
        let service = OperationService::new(f.state.open());
        let record = service.list(OperationId(0), 1).unwrap().remove(0);
        let hold = &record
            .mutation_progress
            .move_retirement
            .as_ref()
            .unwrap()
            .path;
        let wrapper = hold.parent().unwrap();
        let wrapper_id = file_identity(wrapper);
        assert_eq!(
            wrapper_id,
            record
                .mutation_progress
                .move_hold_binding
                .unwrap()
                .hold_parent
        );
        let target_id = file_identity(&target);
        let member_id = file_identity(&target.join("a-dir/payload"));
        assert_eq!(
            target_id,
            record.tree_copy.as_ref().unwrap().stage.tree_identity
        );
        assert_eq!(
            record
                .mutation_progress
                .move_hold_binding
                .unwrap()
                .deletion_started,
            cutpoint == "delete_started"
        );
        if cutpoint == "bound" {
            assert_eq!(file_identity(&source), original);
            assert!(!hold.exists());
            assert_eq!(fs::read_dir(wrapper).unwrap().count(), 0);
        } else {
            assert!(!source.exists());
            assert_eq!(file_identity(hold), original);
            assert_cross_mount_folder_payload(hold);
        }
        let restore = if cutpoint == "held" {
            let plan = service.prepare_recovery(record.id).unwrap().unwrap();
            assert!(matches!(
                plan.action(),
                RecoveryAction::RestoreMoveSource { .. }
            ));
            Some(plan)
        } else {
            None
        };
        let approved = service
            .prepare_held_move_recovery(record.id)
            .unwrap()
            .unwrap();
        assert!(
            matches!(approved.action(), RecoveryAction::ResumeHeldFolderMove { from, to, hold: saved } if from == &source && to == &target && saved == hold)
        );
        if cutpoint == "delete_started" {
            assert_eq!(
                service.prepare_recovery(record.id).unwrap().unwrap(),
                approved
            );
        }
        let observed = std::cell::Cell::new(false);
        let progress = |event| {
            if matches!(event, jwm_file_core::CopyProgress::Retiring) {
                assert_eq!(file_identity(wrapper), wrapper_id);
                assert_eq!(file_identity(hold), original);
                observed.set(true);
            }
        };
        let outcome = service
            .apply_recovery_with_progress(
                approved.clone(),
                &jwm_file_core::Cancellation::default(),
                &progress,
            )
            .unwrap();
        assert!(
            matches!(outcome, RecoveryApplied::FolderMoveResumed),
            "{cutpoint}: {outcome:?}"
        );
        assert!(observed.get());
        assert!(service.apply_recovery(approved).is_err());
        if let Some(restore) = restore {
            assert!(service.apply_recovery(restore).is_err());
        }
        assert!(!source.exists());
        assert!(!hold.exists());
        if wrapper.exists() {
            assert_eq!(file_identity(wrapper), wrapper_id);
        }
        assert_eq!(file_identity(&target), target_id);
        assert_eq!(file_identity(&target.join("a-dir/payload")), member_id);
        assert_cross_mount_folder_payload(&target);
        f.assert_protected();
        let completed = service.get(record.id).unwrap().unwrap();
        assert_eq!(completed.state, OperationState::Completed);
        assert!(completed.move_tree.as_ref().unwrap().source_retired);
        assert_eq!(service.list(OperationId(0), 10).unwrap().len(), 1);
        drop(service);
        assert_eq!(f.state.open().get(record.id).unwrap(), Some(completed));
    }
}

#[test]
fn held_folder_move_wrong_target_or_hold_preserves_every_parked_object() {
    for damage in ["target", "hold"] {
        let f = cross_mount_folder_move_fixture();
        let source = f.source();
        let target = f.destination();
        let original = file_identity(&source);
        run_cross_mount_folder_child(&f, "held");
        let service = OperationService::new(f.state.open());
        let record = service.list(OperationId(0), 1).unwrap().remove(0);
        let hold = &record
            .mutation_progress
            .move_retirement
            .as_ref()
            .unwrap()
            .path;
        let wrapper = hold.parent().unwrap();
        let target_id = file_identity(&target);
        let target_member = file_identity(&target.join("a-dir/payload"));
        let approved = service
            .prepare_held_move_recovery(record.id)
            .unwrap()
            .unwrap();
        let parked = if damage == "target" {
            f.target.0.join("parked-held-folder-target")
        } else {
            f.state.0.join("parked-held-folder-wrapper")
        };
        let (foreign_path, foreign_bytes) = if damage == "target" {
            fs::rename(&target, &parked).unwrap();
            fs::write(&target, b"foreign held folder target").unwrap();
            (target.clone(), b"foreign held folder target".as_slice())
        } else {
            fs::rename(wrapper, &parked).unwrap();
            fs::DirBuilder::new().mode(0o700).create(wrapper).unwrap();
            fs::DirBuilder::new().mode(0o700).create(hold).unwrap();
            let foreign = hold.join("foreign");
            fs::write(&foreign, b"foreign source hold").unwrap();
            (foreign, b"foreign source hold".as_slice())
        };
        let foreign_id = file_identity(&foreign_path);
        let wrapper_id = file_identity(wrapper);
        let outcome = service.apply_recovery(approved);
        assert!(!matches!(
            outcome,
            Ok(RecoveryApplied::FolderMoveResumed | RecoveryApplied::RetiredFolderMoveFinished)
        ));
        assert!(!source.exists());
        assert_eq!(file_identity(&foreign_path), foreign_id);
        assert_eq!(fs::read(&foreign_path).unwrap(), foreign_bytes);
        assert_eq!(file_identity(wrapper), wrapper_id);
        let saved_source = if damage == "hold" {
            parked.join("item")
        } else {
            hold.clone()
        };
        assert_eq!(file_identity(&saved_source), original);
        assert_cross_mount_folder_payload(&saved_source);
        let saved_target = if damage == "target" { parked } else { target };
        assert_eq!(file_identity(&saved_target), target_id);
        assert_eq!(
            file_identity(&saved_target.join("a-dir/payload")),
            target_member
        );
        assert_cross_mount_folder_payload(&saved_target);
        f.assert_protected();
        assert_ne!(
            service.get(record.id).unwrap().unwrap().state,
            OperationState::Completed
        );
    }
}

#[test]
fn v14_retired_regular_move_migration_keeps_old_receipt_without_inventing_pending_unlink() {
    let f = CrossMountMoveFixture::new();
    run_cross_mount_move_child(&f, "retired");
    let mut old = f.state.open().list(OperationId(0), 1).unwrap().remove(0);
    assert!(old.regular_retirement.is_some());
    assert!(old.move_regular.unwrap().source_retired);
    old.regular_retirement = None;
    let db = Connection::open(f.state.database()).unwrap();
    db.execute_batch(downgrade_sql!(
        "DROP TABLE superseded_tree_retirement;
             DROP TABLE held_restaging;
             DROP TABLE restaging_attempt;
             DROP TABLE move_tree_retirement_link;
             ALTER TABLE tree_copy_stage DROP COLUMN hard_links;
             ALTER TABLE move_tree_retirement DROP COLUMN link_count;
             DROP TABLE move_symlink_transfer;
             DROP TABLE move_regular_retirement; PRAGMA user_version=14;"
    ))
    .unwrap();
    drop(db);
    let observer = OperationStore::open_existing(&f.state.base())
        .unwrap()
        .unwrap();
    assert_eq!(observer.get(old.id).unwrap(), Some(old.clone()));
    drop(observer);
    let service = OperationService::new(f.state.open());
    assert_eq!(service.get(old.id).unwrap(), Some(old.clone()));
    let approved = service.prepare_recovery(old.id).unwrap().unwrap();
    assert!(matches!(
        approved.action(),
        RecoveryAction::FinishRetiredMove { .. }
    ));
    assert!(matches!(
        service.apply_recovery(approved).unwrap(),
        RecoveryApplied::RetiredMoveFinished
    ));
    assert!(!f.source().exists());
    assert_eq!(
        file_identity(&f.destination()),
        old.copy_staging.as_ref().unwrap().stage.payload_identity
    );
    assert_partial_pattern(&f.destination(), PARTIAL_COPY_SIZE, true);
    assert!(
        service
            .get(old.id)
            .unwrap()
            .unwrap()
            .regular_retirement
            .is_none()
    );
    f.assert_protected();
}

#[test]
fn v15_generic_symlink_move_migration_preserves_review_without_inventing_stage() {
    let f = Fixture::new();
    let source = f.0.join("old-link");
    symlink("missing-target", &source).unwrap();
    let original = file_identity(&source);
    let mut store = f.open();
    let key = store.issue_request_key().unwrap();
    let (created, lease) = store
        .begin_issued_operation(
            key,
            OperationIntent {
                kind: OperationKind::Move,
                sources: vec![FileReference {
                    path: source.clone(),
                    identity: original,
                }],
                destination: Some(Destination {
                    directory: FileReference {
                        path: f.0.clone(),
                        identity: f.base().identity(),
                    },
                    name: Some("old-target".into()),
                }),
            },
        )
        .unwrap();
    let CreateResult::Created(mut record) = created else {
        panic!("new legacy link key")
    };
    for (state, effect) in [
        (OperationState::Prepared, EffectState::NoChange),
        (OperationState::Running, EffectState::NoChange),
        (OperationState::Committing, EffectState::Uncertain),
    ] {
        record = apply(&mut store, &record, change(state, effect));
    }
    drop(lease);
    drop(store);
    let db = Connection::open(f.database()).unwrap();
    db.execute_batch(downgrade_sql!(
        "DROP TABLE superseded_tree_retirement;
             DROP TABLE held_restaging;
             DROP TABLE restaging_attempt;
             DROP TABLE move_tree_retirement_link;
             ALTER TABLE tree_copy_stage DROP COLUMN hard_links;
             ALTER TABLE move_tree_retirement DROP COLUMN link_count;
             DROP TABLE move_symlink_transfer; PRAGMA user_version=15;"
    ))
    .unwrap();
    drop(db);
    let observer = OperationStore::open_existing(&f.base()).unwrap().unwrap();
    assert_eq!(observer.get(record.id).unwrap(), Some(record.clone()));
    drop(observer);
    let service = OperationService::new(f.open());
    assert_eq!(service.get(record.id).unwrap(), Some(record.clone()));
    assert!(record.move_symlink.is_none());
    assert!(service.prepare_recovery(record.id).unwrap().is_none());
    assert_eq!(file_identity(&source), original);
    assert_eq!(fs::read_link(&source).unwrap(), Path::new("missing-target"));
    assert!(fs::symlink_metadata(f.0.join("old-target")).is_err());
}

#[test]
fn v16_single_link_retirement_migration_preserves_legacy_seal_and_cursor() {
    let f = cross_mount_folder_move_fixture();
    run_cross_mount_folder_child(&f, "delete_started");
    let before = f.state.open().list(OperationId(0), 1).unwrap().remove(0);
    assert!(!before.tree_copy.as_ref().unwrap().stage.hard_links);
    let proof = before.tree_retirement.as_ref().unwrap();
    assert_eq!(proof.link_count, 0);
    let seal = f
        .state
        .database()
        .parent()
        .unwrap()
        .join(crate::move_tree_retirement::DIRECTORY)
        .join(&proof.name);
    let bytes = fs::read(&seal).unwrap();
    assert!(bytes.starts_with(b"JWMTRET1"));
    let db = Connection::open(f.state.database()).unwrap();
    db.execute_batch(downgrade_sql!("DROP TABLE superseded_tree_retirement;
             DROP TABLE held_restaging;
             DROP TABLE restaging_attempt;
             DROP TABLE move_tree_retirement_link; ALTER TABLE tree_copy_stage DROP COLUMN hard_links; ALTER TABLE move_tree_retirement DROP COLUMN link_count; PRAGMA user_version=16;")).unwrap();
    drop(db);
    let observer = OperationStore::open_existing(&f.state.base())
        .unwrap()
        .unwrap();
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    drop(observer);
    assert_eq!(fs::read(&seal).unwrap(), bytes);
    let service = OperationService::new(f.state.open());
    assert_eq!(service.get(before.id).unwrap(), Some(before.clone()));
    let approved = service
        .prepare_held_move_recovery(before.id)
        .unwrap()
        .unwrap();
    assert!(matches!(
        service.apply_recovery(approved).unwrap(),
        RecoveryApplied::FolderMoveResumed
    ));
    assert!(!f.source().exists());
    assert_eq!(
        file_identity(&f.destination()),
        before.tree_copy.as_ref().unwrap().stage.tree_identity
    );
    assert_cross_mount_folder_payload(&f.destination());
    f.assert_protected();
}

#[test]
fn v17_live_regular_stage_migration_preserves_progress_without_restaging_history() {
    let f = partial_copy_fixture();
    run_partial_copy_child(&f, "start", 0);
    let before = f.open().list(OperationId(0), 1).unwrap().remove(0);
    assert!(before.restaging.is_none());
    let db = Connection::open(f.database()).unwrap();
    db.execute_batch(downgrade_sql!(
        "DROP TABLE superseded_tree_retirement;
             DROP TABLE held_restaging;
             DROP TABLE restaging_attempt; PRAGMA user_version=17;"
    ))
    .unwrap();
    drop(db);
    let observer = OperationStore::open_existing(&f.base()).unwrap().unwrap();
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    drop(observer);
    let service = OperationService::new(f.open());
    assert_eq!(service.get(before.id).unwrap(), Some(before.clone()));
    assert!(service.restaging_history(before.id).unwrap().is_empty());
    let approved = service.prepare_recovery(before.id).unwrap().unwrap();
    assert!(matches!(
        service.apply_recovery(approved).unwrap(),
        RecoveryApplied::CopyResumed
    ));
    let (source, target) = partial_copy_paths(&f);
    assert_eq!(
        file_identity(&target),
        before.copy_staging.as_ref().unwrap().stage.payload_identity
    );
    assert_partial_pattern(&source, PARTIAL_COPY_SIZE, true);
    assert_partial_pattern(&target, PARTIAL_COPY_SIZE, true);
}

#[test]
fn v18_live_stage_migration_keeps_legacy_progress_without_held_authority() {
    let f = partial_copy_fixture();
    run_partial_copy_child(&f, "start", 0);
    let before = f.open().list(OperationId(0), 1).unwrap().remove(0);
    assert!(before.held_restaging.is_none());
    let db = Connection::open(f.database()).unwrap();
    db.execute_batch(downgrade_sql!(
        "DROP TABLE superseded_tree_retirement;
             DROP TABLE held_restaging; PRAGMA user_version=18;"
    ))
    .unwrap();
    drop(db);
    let observer = OperationStore::open_existing(&f.base()).unwrap().unwrap();
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    drop(observer);
    let service = OperationService::new(f.open());
    assert_eq!(service.get(before.id).unwrap(), Some(before.clone()));
    let approved = service.prepare_recovery(before.id).unwrap().unwrap();
    assert!(matches!(
        service.apply_recovery(approved).unwrap(),
        RecoveryApplied::CopyResumed
    ));
    let (source, target) = partial_copy_paths(&f);
    assert_eq!(
        file_identity(&target),
        before.copy_staging.as_ref().unwrap().stage.payload_identity
    );
    assert_partial_pattern(&source, PARTIAL_COPY_SIZE, true);
    assert_partial_pattern(&target, PARTIAL_COPY_SIZE, true);
    assert!(
        service
            .get(before.id)
            .unwrap()
            .unwrap()
            .held_restaging
            .is_none()
    );
}

#[test]
fn v22_batch_retention_is_whole_transaction_and_old_writer_cannot_split_it() {
    use jwm_file_core::{FileKind, RenameBatchRule, RenameBatchSource, plan_rename_batch};
    let f = Fixture::new();
    std::fs::write(f.0.join("batch-source"), b"preserved").unwrap();
    let metadata = std::fs::metadata(f.0.join("batch-source")).unwrap();
    let plan = plan_rename_batch(
        &[RenameBatchSource {
            name: "batch-source".into(),
            identity: FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
            kind: FileKind::Regular,
        }],
        &RenameBatchRule {
            prefix: "new-".into(),
            ..Default::default()
        },
    )
    .unwrap();
    let service = std::sync::Arc::new(OperationService::new(f.open()));
    let session = service.begin_rename_batch(&f.base(), &plan).unwrap();
    let root = session.id();
    let review = service.inspect_rename_batch(root).unwrap().unwrap();
    let member = &review.members[0].member;
    let result = session
        .execute_member(
            OperationIntent {
                kind: OperationKind::Rename,
                sources: vec![member.source.clone()],
                destination: Some(Destination {
                    directory: review
                        .root
                        .intent
                        .destination
                        .as_ref()
                        .unwrap()
                        .directory
                        .clone(),
                    name: Some(member.target.clone()),
                }),
            },
            "fixture no-effect",
            |_| {
                (
                    MutationExecution {
                        value: (),
                        effect: MutationEffect::Unchanged,
                        detail: "no namespace action".into(),
                    },
                    None,
                    None,
                )
            },
        )
        .unwrap();
    service
        .retain_terminal(TerminalRetention { keep_recent: 0 })
        .unwrap();
    assert!(service.get(result.id).unwrap().is_some());
    let mut cached = f.open();
    cached.schema_version = 21;
    assert!(
        cached
            .retain_terminal(TerminalRetention { keep_recent: 0 })
            .is_err()
    );
    assert!(service.get(result.id).unwrap().is_some());
    let finished = session.finish(None).unwrap();
    assert_eq!(finished.root.state, OperationState::Failed);
    service.lock().unwrap().connection.execute_batch("CREATE TRIGGER fail_batch_prune BEFORE DELETE ON operations BEGIN SELECT RAISE(ABORT,'fixture rollback'); END;").unwrap();
    assert!(
        service
            .retain_terminal(TerminalRetention { keep_recent: 0 })
            .is_err()
    );
    assert_eq!(
        service.inspect_rename_batch(root).unwrap().unwrap(),
        finished
    );
    service
        .lock()
        .unwrap()
        .connection
        .execute_batch("DROP TRIGGER fail_batch_prune;")
        .unwrap();
    let pruned = service
        .retain_terminal(TerminalRetention { keep_recent: 0 })
        .unwrap();
    assert_eq!(pruned.expired_issued, 2);
    assert!(service.get(root).unwrap().is_none());
    assert!(service.get(result.id).unwrap().is_none());
    assert_eq!(
        std::fs::read(f.0.join("batch-source")).unwrap(),
        b"preserved"
    );
}

#[test]
fn v22_batch_admission_known_scope_and_declared_capacity_are_exact() {
    let f = Fixture::new();
    let mut store = f.open();
    let parent = FileReference {
        path: f.0.clone(),
        identity: f.base().identity(),
    };
    let members = (0..64)
        .map(|i| RenameBatchMember {
            source: FileReference {
                path: f.0.join(format!("source-{i}")),
                identity: FileIdentity {
                    device: parent.identity.device,
                    inode: 100 + i,
                },
            },
            target: format!("target-{i}").into(),
            dependency: None,
        })
        .collect::<Vec<_>>();
    let intent = OperationIntent {
        kind: OperationKind::BatchRename,
        sources: members.iter().map(|m| m.source.clone()).collect(),
        destination: Some(Destination {
            directory: parent.clone(),
            name: None,
        }),
    };
    let key = store.issue_request_key().unwrap();
    let (CreateResult::Created(mut root), lease) = store
        .begin_rename_batch_operation(key, intent.clone(), &members)
        .unwrap()
    else {
        panic!("new group")
    };
    drop(lease);
    assert!(matches!(
        store
            .begin_rename_batch_operation(key, intent.clone(), &members)
            .unwrap()
            .0,
        CreateResult::Known(_)
    ));
    let mut changed = members.clone();
    changed[0].target = "different".into();
    assert!(matches!(
        store.begin_rename_batch_operation(key, intent.clone(), &changed),
        Err(Error::RequestKeyConflict)
    ));
    assert!(matches!(
        store.create_issued(key, intent.clone()),
        Err(Error::RequestKeyConflict)
    ));
    for _ in 1..63 {
        let key = store.issue_request_key().unwrap();
        drop(
            store
                .begin_rename_batch_operation(key, intent.clone(), &members)
                .unwrap(),
        );
    }
    let key = store.issue_request_key().unwrap();
    assert!(matches!(
        store.begin_rename_batch_operation(key, intent.clone(), &members),
        Err(Error::Capacity)
    ));
    let ordinary = OperationIntent {
        kind: OperationKind::Rename,
        sources: vec![members[0].source.clone()],
        destination: Some(Destination {
            directory: parent.clone(),
            name: Some("ordinary".into()),
        }),
    };
    let key = store.issue_request_key().unwrap();
    assert!(matches!(
        store.create_issued(key, ordinary.clone()).unwrap(),
        CreateResult::Created(_)
    ));
    let key = store.issue_request_key().unwrap();
    assert!(matches!(
        store.create_issued(key, ordinary),
        Err(Error::Capacity)
    ));
    for state in [
        OperationState::Prepared,
        OperationState::Running,
        OperationState::Committing,
    ] {
        root = match store
            .transition(
                root.id,
                root.revision,
                Transition {
                    state,
                    effect: if state == OperationState::Committing {
                        EffectState::Uncertain
                    } else {
                        EffectState::NoChange
                    },
                    cancellation: None,
                    detail: String::new(),
                },
            )
            .unwrap()
        {
            TransitionResult::Applied(r) | TransitionResult::Known(r) => r,
        };
    }
    let child = OperationIntent {
        kind: OperationKind::Rename,
        sources: vec![members[0].source.clone()],
        destination: Some(Destination {
            directory: parent,
            name: Some(members[0].target.clone()),
        }),
    };
    let key = store.issue_request_key().unwrap();
    let (created, lease) = store
        .begin_issued_with_batch_scope(
            key,
            child.clone(),
            None,
            false,
            None,
            Some(rename_batch_group::Admission::Member {
                root: root.id,
                ordinal: 0,
            }),
        )
        .unwrap();
    drop(lease);
    assert!(matches!(created, CreateResult::Created(_)));
    assert!(matches!(
        store.begin_issued_with_batch_scope(
            key,
            child.clone(),
            None,
            false,
            None,
            Some(rename_batch_group::Admission::Member {
                root: root.id,
                ordinal: 1
            })
        ),
        Err(Error::RequestKeyConflict)
    ));
    assert!(matches!(
        store.begin_issued_operation(key, child),
        Err(Error::RequestKeyConflict)
    ));
}
