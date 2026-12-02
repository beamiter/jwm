//! Durable whole-group reversal of real native Rename dependency chains.
use crate::{
    BatchReversalApplied, Destination, FileReference, MutationEffect, MutationExecution,
    NamespaceOutput, NamespaceReversalEvidence, OperationId, OperationIntent, OperationKind,
    OperationService, ReversalDirection, tests::Fixture,
};
use jwm_file_core::{
    FileIdentity, FileKind, RenameBatchPlan, RenameBatchRule, RenameBatchSource, plan_rename_batch,
};
use std::{
    ffi::OsString,
    fs,
    os::unix::{ffi::OsStringExt, fs::MetadataExt},
    path::Path,
    sync::Arc,
};

fn identity(path: &Path) -> FileIdentity {
    let stat = fs::symlink_metadata(path).unwrap();
    FileIdentity {
        device: stat.dev(),
        inode: stat.ino(),
    }
}

struct Forward {
    fixture: Fixture,
    plan: RenameBatchPlan,
    id: OperationId,
    aliases: bool,
}

impl Forward {
    fn service(&self) -> Arc<OperationService> {
        Arc::new(OperationService::new(self.fixture.open()))
    }

    fn new(aliases: bool) -> Self {
        let fixture = Fixture::new();
        let names = [
            OsString::from_vec(b"x\x80".to_vec()),
            OsString::from_vec(b"ax\x80".to_vec()),
        ];
        fs::write(fixture.0.join(&names[0]), b"first exact native payload").unwrap();
        if aliases {
            fs::hard_link(fixture.0.join(&names[0]), fixture.0.join(&names[1])).unwrap();
        } else {
            fs::write(fixture.0.join(&names[1]), b"second exact native payload").unwrap();
        }
        let sources = names.map(|name| RenameBatchSource {
            identity: identity(&fixture.0.join(&name)),
            name,
            kind: FileKind::Regular,
        });
        let plan = plan_rename_batch(
            &sources,
            &RenameBatchRule {
                prefix: "a".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(plan.execution_order(), [1, 0]);
        let parent = fixture.base();
        let service = Arc::new(OperationService::new(fixture.open()));
        let session = service.begin_rename_batch(&parent, &plan).unwrap();
        let id = session.id();
        for &index in plan.execution_order() {
            let entry = &plan.entries()[index];
            let intent = OperationIntent {
                kind: OperationKind::Rename,
                sources: vec![FileReference {
                    path: fixture.0.join(&entry.source.name),
                    identity: entry.source.identity,
                }],
                destination: Some(Destination {
                    directory: FileReference {
                        path: fixture.0.clone(),
                        identity: parent.identity(),
                    },
                    name: Some(entry.target.clone()),
                }),
            };
            let result = session
                .execute_member(intent, "real forward batch for reversal", |_| {
                    let receipt = parent
                        .rename_child_recorded(
                            &fixture.0,
                            &entry.source.name,
                            entry.source.identity,
                            &entry.target,
                        )
                        .unwrap()
                        .expect("held output");
                    parent.sync_entries().unwrap();
                    let output = receipt.observe_current(&parent).unwrap();
                    (
                        MutationExecution {
                            value: (),
                            effect: MutationEffect::Completed,
                            detail: "confirmed real forward rename".into(),
                        },
                        Some(NamespaceOutput {
                            name: entry.target.clone(),
                            identity: entry.source.identity,
                        }),
                        Some(NamespaceReversalEvidence {
                            original_parent: parent.identity(),
                            output,
                        }),
                    )
                })
                .unwrap();
            assert!(result.record_error.is_none());
        }
        session.finish(None).unwrap();
        drop(service);
        let result = Self {
            fixture,
            plan,
            id,
            aliases,
        };
        result.assert_state(false);
        result
    }

    fn assert_state(&self, undone: bool) {
        for (index, entry) in self.plan.entries().iter().enumerate() {
            let path = self.fixture.0.join(if undone {
                &entry.source.name
            } else {
                &entry.target
            });
            assert_eq!(identity(&path), entry.source.identity);
            let expected = if self.aliases || index == 0 {
                b"first exact native payload".as_slice()
            } else {
                b"second exact native payload".as_slice()
            };
            assert_eq!(fs::read(&path).unwrap(), expected);
            assert_eq!(
                fs::symlink_metadata(path).unwrap().nlink(),
                if self.aliases { 2 } else { 1 }
            );
        }
        let absent = if undone {
            &self.plan.entries()[1].target
        } else {
            &self.plan.entries()[0].source.name
        };
        assert!(!self.fixture.0.join(absent).exists());
    }
}

#[test]
fn native_dependency_group_undo_redo_reopens_with_exact_order_and_inodes() {
    let forward = Forward::new(false);
    let service = forward.service();
    let undo = service
        .prepare_batch_reversal(forward.id)
        .unwrap()
        .expect("whole group Undo");
    assert_eq!(undo.root_id(), forward.id);
    assert_eq!(undo.direction(), ReversalDirection::Undo);
    assert_eq!(undo.steps().len(), 2);
    for (step, index) in undo.steps().iter().zip([0, 1]) {
        assert_eq!(
            step.from,
            forward
                .fixture
                .0
                .join(&forward.plan.entries()[index].target)
        );
        assert_eq!(
            step.to,
            forward
                .fixture
                .0
                .join(&forward.plan.entries()[index].source.name)
        );
    }
    let stale = undo.clone();
    assert!(matches!(
        service.apply_batch_reversal(undo).unwrap(),
        BatchReversalApplied::Undone
    ));
    forward.assert_state(true);
    assert!(service.apply_batch_reversal(stale).is_err());
    drop(service);
    let service = forward.service();
    let redo = service
        .prepare_batch_reversal(forward.id)
        .unwrap()
        .expect("durable whole group Redo");
    assert_eq!(redo.direction(), ReversalDirection::Redo);
    for (step, index) in redo.steps().iter().zip([1, 0]) {
        assert_eq!(
            step.from,
            forward
                .fixture
                .0
                .join(&forward.plan.entries()[index].source.name)
        );
        assert_eq!(
            step.to,
            forward
                .fixture
                .0
                .join(&forward.plan.entries()[index].target)
        );
    }
    assert!(matches!(
        service.apply_batch_reversal(redo).unwrap(),
        BatchReversalApplied::Redone
    ));
    forward.assert_state(false);
    drop(service);
    let service = forward.service();
    assert_eq!(
        service
            .prepare_batch_reversal(forward.id)
            .unwrap()
            .unwrap()
            .direction(),
        ReversalDirection::Undo
    );
}

#[test]
fn late_target_occupation_never_overwrites_or_partially_reverses_group() {
    let forward = Forward::new(false);
    let service = forward.service();
    let approved = service.prepare_batch_reversal(forward.id).unwrap().unwrap();
    let original = forward
        .fixture
        .0
        .join(&forward.plan.entries()[0].source.name);
    fs::write(&original, b"foreign late occupant").unwrap();
    let foreign = identity(&original);
    let result = service.apply_batch_reversal(approved);
    assert!(!matches!(result, Ok(BatchReversalApplied::Undone)));
    assert_eq!(identity(&original), foreign);
    assert_eq!(fs::read(&original).unwrap(), b"foreign late occupant");
    for (index, entry) in forward.plan.entries().iter().enumerate() {
        assert_eq!(
            identity(&forward.fixture.0.join(&entry.target)),
            entry.source.identity
        );
        assert_eq!(
            fs::read(forward.fixture.0.join(&entry.target)).unwrap(),
            if index == 0 {
                b"first exact native payload".as_slice()
            } else {
                b"second exact native payload".as_slice()
            }
        );
    }
}

#[test]
fn same_inode_hardlink_alias_group_reverses_without_losing_links_or_bytes() {
    let forward = Forward::new(true);
    assert_eq!(
        forward.plan.entries()[0].source.identity,
        forward.plan.entries()[1].source.identity
    );
    let service = forward.service();
    let undo = service
        .prepare_batch_reversal(forward.id)
        .unwrap()
        .expect("exact alias group witness");
    assert!(matches!(
        service.apply_batch_reversal(undo).unwrap(),
        BatchReversalApplied::Undone
    ));
    forward.assert_state(true);
    drop(service);
    let service = forward.service();
    let redo = service.prepare_batch_reversal(forward.id).unwrap().unwrap();
    assert!(matches!(
        service.apply_batch_reversal(redo).unwrap(),
        BatchReversalApplied::Redone
    ));
    forward.assert_state(false);
}

#[test]
fn legacy_scoped_undo_claim_invalidates_durable_group_consent_before_mutation() {
    let forward = Forward::new(false);
    let service = forward.service();
    let approved = service.prepare_batch_reversal(forward.id).unwrap().unwrap();
    let legacy = service.claim_batch_legacy_undo(forward.id).unwrap();
    assert!(
        service
            .prepare_batch_reversal(forward.id)
            .unwrap()
            .is_none()
    );
    assert!(service.apply_batch_reversal(approved).is_err());
    forward.assert_state(false);
    drop(legacy);
    drop(service);
    let service = forward.service();
    assert!(
        service
            .prepare_batch_reversal(forward.id)
            .unwrap()
            .is_none()
    );
    forward.assert_state(false);
}

#[test]
fn interrupted_inverse_keeps_confirmed_prefix_and_resumes_remaining_members_once() {
    let forward = Forward::new(false);
    let service = forward.service();
    service
        .lock()
        .unwrap()
        .connection
        .execute_batch(
            "CREATE TRIGGER reject_second_inverse_marker BEFORE INSERT ON namespace_checkpoint
         WHEN NEW.phase=0 AND EXISTS(
           SELECT 1 FROM rename_batch_members member
           JOIN rename_batch_inverse_roots inverse ON inverse.attempt_id=member.root_id
           WHERE member.operation_id=NEW.operation_id AND (
             SELECT count(*) FROM rename_batch_members previous
             JOIN operations done ON done.id=previous.operation_id
             WHERE previous.root_id=member.root_id AND done.state=4 AND done.effect=2
           )>=1)
         BEGIN SELECT RAISE(ABORT, 'stop before second inverse publication'); END;",
        )
        .unwrap();
    let approved = service.prepare_batch_reversal(forward.id).unwrap().unwrap();
    assert!(matches!(
        service.apply_batch_reversal(approved).unwrap(),
        BatchReversalApplied::NeedsReview(_)
    ));
    let attempt = OperationId(service.lock().unwrap().connection.query_row(
        "SELECT attempt_id FROM rename_batch_inverse_roots WHERE original_root=?1 ORDER BY generation DESC,attempt_id DESC LIMIT 1",
        [forward.id.0], |row| row.get(0),
    ).unwrap());
    let review = service.inspect_rename_batch(attempt).unwrap().unwrap();
    assert_eq!(
        review.members[0].operation.as_ref().unwrap().state,
        crate::OperationState::Completed
    );
    let stopped = review.members[1].operation.as_ref().unwrap();
    assert_eq!(stopped.state, crate::OperationState::Committing);
    assert_eq!(stopped.mutation_progress.publication_attempts, 0);
    let stopped_id = stopped.id;
    let first = &forward.plan.entries()[0];
    let second = &forward.plan.entries()[1];
    assert_eq!(
        identity(&forward.fixture.0.join(&first.source.name)),
        first.source.identity
    );
    assert_eq!(
        fs::read(forward.fixture.0.join(&first.source.name)).unwrap(),
        b"first exact native payload"
    );
    assert_eq!(
        identity(&forward.fixture.0.join(&second.target)),
        second.source.identity
    );
    assert_eq!(
        fs::read(forward.fixture.0.join(&second.target)).unwrap(),
        b"second exact native payload"
    );
    assert!(!forward.fixture.0.join(&second.source.name).exists());
    assert!(
        service
            .prepare_batch_reversal(forward.id)
            .unwrap()
            .is_none()
    );
    service
        .lock()
        .unwrap()
        .connection
        .execute_batch("DROP TRIGGER reject_second_inverse_marker;")
        .unwrap();
    drop(service);
    let service = forward.service();
    let recover = service
        .prepare_recovery(stopped_id)
        .unwrap()
        .expect("unpublished inverse child can close once");
    assert!(
        matches!(recover.action(), crate::RecoveryAction::CloseUnpublishedRenameBatchMember { batch, .. } if *batch==attempt)
    );
    assert!(matches!(
        service.apply_recovery(recover.clone()).unwrap(),
        crate::RecoveryApplied::ClosedUnpublished
    ));
    assert!(service.apply_recovery(recover).is_err());
    let finish = service
        .prepare_rename_batch_finish(attempt)
        .unwrap()
        .unwrap();
    service.apply_rename_batch_finish(finish).unwrap();
    service
        .retain_terminal(crate::TerminalRetention { keep_recent: 0 })
        .unwrap();
    assert!(service.get(forward.id).unwrap().is_some());
    assert!(service.get(attempt).unwrap().is_some());
    let retained = service.inspect_rename_batch(attempt).unwrap().unwrap();
    assert_eq!(
        retained.members[0].operation.as_ref().unwrap().state,
        crate::OperationState::Completed
    );
    assert_eq!(
        retained.members[1].operation.as_ref().unwrap().state,
        crate::OperationState::Cancelled
    );
    assert_eq!(
        identity(&forward.fixture.0.join(&first.source.name)),
        first.source.identity
    );
    assert_eq!(
        identity(&forward.fixture.0.join(&second.target)),
        second.source.identity
    );
    drop(service);
    let service = forward.service();
    let remaining = service
        .prepare_batch_reversal(forward.id)
        .unwrap()
        .expect("same logical Undo resumes missing member");
    assert_eq!(remaining.direction(), ReversalDirection::Undo);
    assert_eq!(remaining.steps().len(), 1);
    assert_eq!(
        remaining.steps()[0].from,
        forward.fixture.0.join(&second.target)
    );
    assert_eq!(
        remaining.steps()[0].to,
        forward.fixture.0.join(&second.source.name)
    );
    assert!(matches!(
        service.apply_batch_reversal(remaining).unwrap(),
        BatchReversalApplied::Undone
    ));
    forward.assert_state(true);
    drop(service);
    let service = forward.service();
    let redo = service.prepare_batch_reversal(forward.id).unwrap().unwrap();
    assert_eq!(redo.direction(), ReversalDirection::Redo);
    assert_eq!(redo.steps().len(), 2);
    assert!(matches!(
        service.apply_batch_reversal(redo).unwrap(),
        BatchReversalApplied::Redone
    ));
    forward.assert_state(false);
    let family_records = service.list(OperationId(0), crate::MAX_PAGE).unwrap();
    assert!(!family_records.is_empty());
    service
        .retain_terminal(crate::TerminalRetention { keep_recent: 0 })
        .unwrap();
    for record in family_records {
        assert!(
            service.get(record.id).unwrap().is_none(),
            "settled family record {:?} retained",
            record.id
        );
    }
    let store = service.lock().unwrap();
    for table in [
        "rename_batch_family",
        "rename_batch_inverse_roots",
        "rename_batch_inverse_slots",
    ] {
        let count: i64 = store
            .connection
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0, "settled family left {table} rows");
    }
    forward.assert_state(false);
}
