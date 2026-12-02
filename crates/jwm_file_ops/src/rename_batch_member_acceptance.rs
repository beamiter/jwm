//! Subprocess boundaries for attached forward Rename members. No replay occurs.
use crate::{
    Destination, FileReference, MutationEffect, MutationExecution, NamespaceOutput,
    NamespaceReversalEvidence, OperationId, OperationIntent, OperationKind, OperationService,
    OperationState, RecoveryAction, RecoveryApplied, tests::Fixture,
};
use jwm_file_core::{
    DirectoryHandle, FileIdentity, FileKind, RenameBatchPlan, RenameBatchRule, RenameBatchSource,
    plan_rename_batch,
};
use std::{
    ffi::OsString,
    fs,
    os::unix::{ffi::OsStringExt, fs::MetadataExt},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

fn identity(path: &Path) -> FileIdentity {
    let stat = fs::symlink_metadata(path).unwrap();
    FileIdentity {
        device: stat.dev(),
        inode: stat.ino(),
    }
}

fn plan(root: &Path) -> RenameBatchPlan {
    let sources = [b"first\x80".to_vec(), b"second\x81".to_vec()].map(|raw| {
        let name = OsString::from_vec(raw);
        RenameBatchSource {
            identity: identity(&root.join(&name)),
            name,
            kind: FileKind::Regular,
        }
    });
    let result = plan_rename_batch(
        &sources,
        &RenameBatchRule {
            prefix: "renamed-".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(result.execution_order(), [0, 1]);
    result
}

fn intent(root: &Path, parent: &DirectoryHandle, plan: &RenameBatchPlan) -> OperationIntent {
    let first = &plan.entries()[0];
    OperationIntent {
        kind: OperationKind::Rename,
        sources: vec![FileReference {
            path: root.join(&first.source.name),
            identity: first.source.identity,
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: root.to_owned(),
                identity: parent.identity(),
            },
            name: Some(first.target.clone()),
        }),
    }
}

fn actual_rename(
    root: &Path,
    parent: &DirectoryHandle,
    plan: &RenameBatchPlan,
) -> crate::ReversibleMutationResult<()> {
    let first = &plan.entries()[0];
    let receipt = parent
        .rename_child_recorded(
            root,
            &first.source.name,
            first.source.identity,
            &first.target,
        )
        .unwrap()
        .expect("held exact output");
    parent.sync_entries().unwrap();
    let output = receipt.observe_current(parent).unwrap();
    (
        MutationExecution {
            value: (),
            effect: MutationEffect::Completed,
            detail: "real child rename and directory sync".into(),
        },
        Some(NamespaceOutput {
            name: first.target.clone(),
            identity: first.source.identity,
        }),
        Some(NamespaceReversalEvidence {
            original_parent: parent.identity(),
            output,
        }),
    )
}

#[test]
fn rename_batch_member_process_child() {
    let Some(root) = std::env::var_os("JWM_RENAME_MEMBER_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let cut = std::env::var("JWM_RENAME_MEMBER_CUT").unwrap();
    let parent = DirectoryHandle::open(&root).unwrap();
    let service = Arc::new(OperationService::new(
        crate::OperationStore::open(&parent).unwrap(),
    ));
    let plan = plan(&root);
    let session = service.begin_rename_batch(&parent, &plan).unwrap();
    fs::write(root.join("group-id"), session.id().0.to_string()).unwrap();
    fs::File::open(root.join("group-id"))
        .unwrap()
        .sync_all()
        .unwrap();
    if cut == "before-marker" {
        service.lock().unwrap().connection.execute_batch(
            "CREATE TRIGGER reject_member_marker BEFORE INSERT ON namespace_checkpoint
             WHEN NEW.phase=0 AND EXISTS(SELECT 1 FROM rename_batch_members WHERE operation_id=NEW.operation_id)
             BEGIN SELECT RAISE(ABORT, 'injected member marker refusal'); END;"
        ).unwrap();
    }
    if cut == "synced" {
        service.lock().unwrap().connection.execute_batch(
            "CREATE TRIGGER reject_member_completion BEFORE UPDATE OF state ON operations
             WHEN NEW.state=4 AND EXISTS(SELECT 1 FROM rename_batch_members WHERE operation_id=NEW.id)
             BEGIN SELECT RAISE(ABORT, 'injected child completion refusal'); END;"
        ).unwrap();
    }
    let result = session.execute_member(intent(&root, &parent, &plan), "real process cut", |_| {
        fs::write(root.join("executor-entered"), b"entered").unwrap();
        if cut == "marker-before-write" {
            std::process::exit(86);
        }
        let receipt = actual_rename(&root, &parent, &plan);
        if cut == "marker-after-write" {
            std::process::exit(86);
        }
        receipt
    });
    if cut == "before-marker" {
        assert!(result.is_err());
        assert!(!root.join("executor-entered").exists());
    } else {
        assert_eq!(cut, "synced");
        assert!(result.unwrap().record_error.is_some());
    }
    std::process::exit(86);
}

fn seed(cut: &str) -> (Fixture, RenameBatchPlan, OperationId, OperationId) {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join(OsString::from_vec(b"first\x80".to_vec())),
        b"selected first payload",
    )
    .unwrap();
    fs::write(
        fixture.0.join(OsString::from_vec(b"second\x81".to_vec())),
        b"untouched second payload",
    )
    .unwrap();
    let plan = plan(&fixture.0);
    let status = Command::new("/proc/self/exe")
        .args([
            "--exact",
            "rename_batch_member_acceptance::rename_batch_member_process_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("JWM_RENAME_MEMBER_ROOT", &fixture.0)
        .env("JWM_RENAME_MEMBER_CUT", cut)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(86));
    let id = OperationId(
        fs::read_to_string(fixture.0.join("group-id"))
            .unwrap()
            .parse()
            .unwrap(),
    );
    let service = OperationService::new(fixture.open());
    service.lock().unwrap().connection.execute_batch(
        "DROP TRIGGER IF EXISTS reject_member_marker; DROP TRIGGER IF EXISTS reject_member_completion;"
    ).unwrap();
    let review = service.inspect_rename_batch(id).unwrap().unwrap();
    let child = review.members[0].operation.as_ref().unwrap().id;
    assert_eq!(
        review.members[0].operation.as_ref().unwrap().state,
        OperationState::Committing
    );
    assert!(review.members[1].operation.is_none());
    drop(service);
    (fixture, plan, id, child)
}

fn assert_data(fixture: &Fixture, plan: &RenameBatchPlan, published: bool) {
    let first = &plan.entries()[0];
    let current = fixture.0.join(if published {
        &first.target
    } else {
        &first.source.name
    });
    assert_eq!(identity(&current), first.source.identity);
    assert_eq!(fs::read(current).unwrap(), b"selected first payload");
    assert!(
        !fixture
            .0
            .join(if published {
                &first.source.name
            } else {
                &first.target
            })
            .exists()
    );
    let second = &plan.entries()[1];
    assert_eq!(
        identity(&fixture.0.join(&second.source.name)),
        second.source.identity
    );
    assert_eq!(
        fs::read(fixture.0.join(&second.source.name)).unwrap(),
        b"untouched second payload"
    );
    assert!(!fixture.0.join(&second.target).exists());
}

#[test]
fn unpublished_and_synced_members_recover_once_then_group_closes_without_replay() {
    for cut in ["before-marker", "synced"] {
        let (fixture, plan, batch, child) = seed(cut);
        let service = OperationService::new(fixture.open());
        let prepared = service
            .prepare_recovery(child)
            .unwrap()
            .expect("typed child recovery");
        match prepared.action() {
            RecoveryAction::CloseUnpublishedRenameBatchMember {
                batch: actual,
                from,
                to,
            } => {
                assert_eq!(cut, "before-marker");
                assert_eq!(*actual, batch);
                assert_eq!(from, &fixture.0.join(&plan.entries()[0].source.name));
                assert_eq!(to, &fixture.0.join(&plan.entries()[0].target));
            }
            RecoveryAction::FinishSyncedRenameBatchMember {
                batch: actual,
                from,
                to,
            } => {
                assert_eq!(cut, "synced");
                assert_eq!(*actual, batch);
                assert_eq!(from, &fixture.0.join(&plan.entries()[0].source.name));
                assert_eq!(to, &fixture.0.join(&plan.entries()[0].target));
            }
            action => panic!("unexpected child recovery: {action:?}"),
        }
        // The exact root lease remains the authority across service instances.
        let root = service.get(batch).unwrap().unwrap();
        let lease = service
            .lock()
            .unwrap()
            .acquire_mutation_lease(root.request_key, false)
            .unwrap();
        assert!(service.apply_recovery(prepared.clone()).is_err());
        assert_data(&fixture, &plan, cut == "synced");
        drop(lease);
        let prepared = service.prepare_recovery(child).unwrap().unwrap();
        let result = service.apply_recovery(prepared.clone()).unwrap();
        if cut == "before-marker" {
            assert!(matches!(result, RecoveryApplied::ClosedUnpublished));
        } else {
            assert!(matches!(
                result,
                RecoveryApplied::FinishedSyncedRenameBatchMember
            ));
        }
        assert!(service.apply_recovery(prepared).is_err());
        assert_data(&fixture, &plan, cut == "synced");
        let close = service
            .prepare_rename_batch_finish(batch)
            .unwrap()
            .expect("resolved child allows explicit group closure");
        let closed = service.apply_rename_batch_finish(close).unwrap();
        assert!(closed.members[1].operation.is_none());
        if cut == "synced" {
            assert_eq!(closed.root.state, OperationState::Completed);
        } else {
            assert_eq!(closed.root.state, OperationState::Cancelled);
        }
        assert_data(&fixture, &plan, cut == "synced");
    }
}

#[test]
fn marker_only_before_or_after_namespace_write_never_gets_recovery_authority() {
    for cut in ["marker-before-write", "marker-after-write"] {
        let (fixture, plan, batch, child) = seed(cut);
        let service = OperationService::new(fixture.open());
        for _ in 0..2 {
            assert!(service.prepare_recovery(child).unwrap().is_none());
            assert!(
                service
                    .prepare_rename_batch_finish(batch)
                    .unwrap()
                    .is_none()
            );
            assert_data(&fixture, &plan, cut == "marker-after-write");
        }
    }
}

#[test]
fn migrated_v22_unmarked_attached_member_stays_ambiguous() {
    let (fixture, plan, batch, child) = seed("before-marker");
    let store = fixture.open();
    store.connection.execute_batch(
        "DROP TRIGGER IF EXISTS reject_member_marker; DROP TRIGGER guard_rename_batch_leaf_inverse; DROP TRIGGER mark_rename_batch_legacy_inverse; DROP TRIGGER keep_rename_batch_family; DROP TRIGGER rename_batch_inverse_root_immutable; DROP TRIGGER rename_batch_inverse_slot_immutable; DROP TRIGGER rename_batch_inverse_logical_root; DROP VIEW rename_batch_family; DROP TABLE rename_batch_inverse_slots; DROP TABLE rename_batch_inverse_roots; DROP TABLE rename_batch_legacy_inverses; DROP TABLE rename_batch_member_protocol; PRAGMA user_version=22;"
    ).unwrap();
    drop(store);
    let service = OperationService::new(fixture.open());
    assert!(service.prepare_recovery(child).unwrap().is_none());
    assert!(
        service
            .prepare_rename_batch_finish(batch)
            .unwrap()
            .is_none()
    );
    assert_data(&fixture, &plan, false);
}
