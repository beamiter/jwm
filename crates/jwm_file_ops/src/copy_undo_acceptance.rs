//! Persistent Copy reversal integration, including retained payload and terminal-write repair.
use crate::*;
use jwm_file_core::{Cancellation, CopyDestination, CopySource, DirectoryHandle, FileIdentity};
use std::{
    ffi::OsStr,
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const PAYLOAD: &[u8] = b"copy reversal owns the published bytes independently of its source";
struct Fixture {
    root: PathBuf,
    source: PathBuf,
    target: PathBuf,
    state: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "jwm-copy-undo-acceptance-{}-{stamp}",
            std::process::id()
        ));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let source = root.join("source");
        let target = root.join("target");
        let state = root.join("state");
        for path in [&source, &target, &state] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        fs::write(source.join("input"), PAYLOAD).unwrap();
        Self {
            root,
            source,
            target,
            state,
        }
    }
    fn service(&self) -> OperationService {
        OperationService::new(
            OperationStore::open(&DirectoryHandle::open(&self.state).unwrap()).unwrap(),
        )
    }
    fn copy(&self, service: &OperationService) -> OperationRecord {
        self.copy_as(service, "output", true)
    }
    fn copy_as(&self, service: &OperationService, name: &str, reversible: bool) -> OperationRecord {
        let source = DirectoryHandle::open(&self.source).unwrap();
        let target = DirectoryHandle::open(&self.target).unwrap();
        let execute = if reversible {
            OperationService::execute_resumable_local_copy_reversible_with_origin
        } else {
            OperationService::execute_resumable_local_copy_with_origin
        };
        let outcome = execute(
            service,
            LocalCopyRequest {
                request_key: service.issue_request_key().unwrap(),
                source: CopySource {
                    parent: &source,
                    displayed_parent: &self.source,
                    name: OsStr::new("input"),
                    expected_file: identity(&self.source.join("input")),
                },
                destination: CopyDestination {
                    displayed_parent: &self.target,
                    name: OsStr::new(name),
                },
                target: &target,
                journal_paths: None,
                cancellation_origin: CancellationOrigin::User,
            },
            &Cancellation::default(),
            &|_| {},
            &|| CancellationOrigin::User,
        )
        .unwrap();
        let LocalCopyOutcome::Completed { record, .. } = outcome else {
            panic!("copy did not complete: {outcome:?}");
        };
        assert_eq!(record.intent.kind, OperationKind::Copy);
        assert_eq!(fs::read(self.target.join(name)).unwrap(), PAYLOAD);
        record
    }
    fn remove_source(&self) {
        fs::write(self.source.join("input"), b"edited original").unwrap();
        fs::remove_file(self.source.join("input")).unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn identity(path: &Path) -> FileIdentity {
    let m = fs::symlink_metadata(path).unwrap();
    FileIdentity {
        device: m.dev(),
        inode: m.ino(),
    }
}
fn recent(service: &OperationService, direction: ReversalDirection) -> PreparedReversal {
    let RecentReversal::Available(plan) = service.prepare_recent_reversal(direction).unwrap()
    else {
        panic!("no recent {direction:?} plan");
    };
    assert_eq!(plan.direction(), direction);
    plan
}
fn child(service: &OperationService, root: OperationId) -> OperationRecord {
    service
        .list(OperationId(0), 100)
        .unwrap()
        .into_iter()
        .filter(|record| {
            record
                .reversal_link
                .as_ref()
                .is_some_and(|link| link.root == root)
        })
        .max_by_key(|record| record.id.0)
        .unwrap()
}
fn assert_payload(path: &Path, expected: FileIdentity) {
    assert_eq!(identity(path), expected);
    assert_eq!(fs::read(path).unwrap(), PAYLOAD);
}

#[test]
fn copy_undo_migration_preserves_v20_receipts_without_inventing_old_proof() {
    let f = Fixture::new();
    let service = f.service();
    let old = f.copy_as(&service, "legacy", false);
    service
        .lock()
        .unwrap()
        .connection
        .execute_batch(
            "DROP TRIGGER guard_rename_batch_leaf_inverse; DROP TRIGGER mark_rename_batch_legacy_inverse; DROP TRIGGER keep_rename_batch_family; DROP TRIGGER rename_batch_inverse_root_immutable; DROP TRIGGER rename_batch_inverse_slot_immutable; DROP TRIGGER rename_batch_inverse_logical_root; DROP VIEW rename_batch_family; DROP TABLE rename_batch_inverse_slots; DROP TABLE rename_batch_inverse_roots; DROP TABLE rename_batch_legacy_inverses; DROP TABLE rename_batch_member_protocol; DROP TRIGGER keep_rename_batch; DROP TRIGGER rename_batch_plan_immutable; DROP TRIGGER rename_batch_root_immutable; DROP TABLE rename_batch_members; DROP TABLE rename_batch_roots; DROP TABLE rename_batch_prune;
         DROP TRIGGER keep_held_copy_undo;
         DROP VIEW held_copy_undo;
         DROP TRIGGER recent_copy_undo_supported;
         DROP TABLE copy_undo_proof;
         PRAGMA user_version=20;",
        )
        .unwrap();
    drop(service);

    let directory = DirectoryHandle::open(&f.state).unwrap();
    let reader = OperationStore::open_existing(&directory).unwrap().unwrap();
    assert_eq!(reader.schema_version, 20);
    assert_eq!(reader.get(old.id).unwrap().unwrap(), old);
    drop(reader);
    let migrated = f.service();
    assert_eq!(migrated.get(old.id).unwrap().unwrap(), old);
    assert!(migrated.prepare_reversal(old.id).unwrap().is_none());
    assert!(matches!(
        migrated
            .prepare_recent_reversal(ReversalDirection::Undo)
            .unwrap(),
        RecentReversal::Unavailable
    ));
    let copied = f.copy(&migrated);
    assert_eq!(recent(&migrated, ReversalDirection::Undo).id(), copied.id);
    assert_eq!(fs::read(f.target.join("legacy")).unwrap(), PAYLOAD);
}

#[test]
fn copied_payload_survives_zero_retention_and_manual_redo_after_reopen() {
    let f = Fixture::new();
    let service = f.service();
    let root = f.copy(&service);
    let published = f.target.join("output");
    let copied = identity(&published);
    f.remove_source();
    let undo = recent(&service, ReversalDirection::Undo);
    assert_eq!(undo.id(), root.id);
    let held = undo.to().to_path_buf();
    assert_eq!(
        held.parent().unwrap(),
        f.target.join(".jwm-files-copy-undo-v1")
    );
    assert!(matches!(
        service.apply_reversal(undo).unwrap(),
        ReversalApplied::Undone
    ));
    assert!(!published.exists());
    assert_payload(&held, copied);
    let undone = child(&service, root.id);
    assert_eq!(undone.intent.kind, OperationKind::Move);
    assert_eq!(undone.reversal_link.as_ref().unwrap().previous, root.id);
    // Simulate a writer that opened before schema v21 and cached the older
    // retention query: database guards must still protect the held chain.
    let mut cached_v20 = OperationStore::open(&DirectoryHandle::open(&f.state).unwrap()).unwrap();
    cached_v20.schema_version = 20;
    assert!(
        cached_v20
            .retain_terminal(TerminalRetention { keep_recent: 0 })
            .is_err()
    );
    assert!(cached_v20.get(root.id).unwrap().is_some());
    assert!(cached_v20.get(undone.id).unwrap().is_some());
    assert_payload(&held, copied);
    drop(cached_v20);
    service
        .retain_terminal(TerminalRetention { keep_recent: 0 })
        .unwrap();
    assert!(
        service.get(root.id).unwrap().is_some(),
        "held payload keeps its Copy root"
    );
    assert!(
        service.get(undone.id).unwrap().is_some(),
        "held payload keeps its latest inverse receipt"
    );
    drop(service);
    let reopened = f.service();
    let redo = reopened
        .prepare_reversal(root.id)
        .unwrap()
        .expect("retained root permits explicit History Redo");
    assert_eq!(redo.direction(), ReversalDirection::Redo);
    assert_eq!(redo.from(), held);
    assert_eq!(redo.to(), published);
    assert!(matches!(
        reopened.apply_reversal(redo).unwrap(),
        ReversalApplied::Redone
    ));
    assert_payload(&published, copied);
    assert!(!held.exists());
    assert!(!f.source.join("input").exists());
    let redone = child(&reopened, root.id);
    assert_eq!(redone.intent.kind, OperationKind::Move);
    assert_eq!(redone.reversal_link.as_ref().unwrap().previous, undone.id);
}

#[test]
fn synced_copy_undo_terminal_failure_repairs_once_then_redoes_exact_payload() {
    let f = Fixture::new();
    let service = f.service();
    let root = f.copy(&service);
    let published = f.target.join("output");
    let copied = identity(&published);
    f.remove_source();
    service.lock().unwrap().connection.execute_batch("CREATE TRIGGER stop_copy_reversal_receipt BEFORE UPDATE OF state ON operations WHEN new.state=4 AND new.id IN (SELECT operation_id FROM namespace_reversal_link) BEGIN SELECT RAISE(ABORT,'copy inverse terminal receipt fixture'); END;").unwrap();
    let undo = recent(&service, ReversalDirection::Undo);
    let held = undo.to().to_path_buf();
    assert!(matches!(
        service.apply_reversal(undo).unwrap(),
        ReversalApplied::NeedsReview(_)
    ));
    assert_payload(&held, copied);
    assert!(!published.exists());
    let pending = child(&service, root.id);
    assert_eq!(pending.state, OperationState::Committing);
    assert_eq!(pending.intent.kind, OperationKind::Move);
    assert!(pending.reversal_synced.is_some());
    assert!(pending.reversal_evidence.is_none());
    assert!(service.prepare_reversal(root.id).unwrap().is_none());
    service
        .lock()
        .unwrap()
        .connection
        .execute_batch("DROP TRIGGER stop_copy_reversal_receipt")
        .unwrap();
    drop(service);
    let reopened = f.service();
    let recovery = reopened
        .prepare_recovery(pending.id)
        .unwrap()
        .expect("durable synced inverse permits journal-only finish");
    assert!(matches!(
        recovery.action(),
        RecoveryAction::FinishSyncedReversal { .. }
    ));
    assert!(matches!(
        reopened.apply_recovery(recovery.clone()).unwrap(),
        RecoveryApplied::FinishedSyncedReversal
    ));
    assert!(reopened.apply_recovery(recovery).is_err());
    assert!(reopened.prepare_recovery(pending.id).unwrap().is_none());
    let finished = reopened.get(pending.id).unwrap().unwrap();
    assert_eq!(finished.state, OperationState::Completed);
    assert_eq!(finished.reversal_evidence, pending.reversal_synced);
    assert_payload(&held, copied);
    assert!(!published.exists());
    let redo = reopened
        .prepare_reversal(root.id)
        .unwrap()
        .expect("finished inverse enables Redo");
    assert_eq!(redo.direction(), ReversalDirection::Redo);
    assert!(matches!(
        reopened.apply_reversal(redo).unwrap(),
        ReversalApplied::Redone
    ));
    assert_payload(&published, copied);
    assert!(!held.exists());
    assert!(!f.source.join("input").exists());
    assert_eq!(
        child(&reopened, root.id)
            .reversal_link
            .as_ref()
            .unwrap()
            .previous,
        pending.id
    );
}
