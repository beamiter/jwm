//! Real forward rename witnesses and restart boundaries for durable batch roots.
use crate::{
    Destination, FileReference, MutationEffect, MutationExecution, NamespaceOutput,
    NamespaceReversalEvidence, OperationId, OperationIntent, OperationKind, OperationService,
    OperationState, TerminalRetention, tests::Fixture,
};
use jwm_file_core::{
    DirectoryHandle, FileIdentity, FileKind, RenameBatchPlan, RenameBatchRule, RenameBatchSource,
    plan_rename_batch,
};
use std::{
    cell::Cell,
    ffi::OsString,
    fs,
    os::unix::{ffi::OsStringExt, fs::MetadataExt},
    path::Path,
    process::Command,
    sync::Arc,
};

fn selected(path: &Path) -> FileIdentity {
    let metadata = fs::symlink_metadata(path).unwrap();
    FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    }
}

fn plan(root: &Path) -> RenameBatchPlan {
    let sources = [b"x\x80".to_vec(), b"ax\x80".to_vec()].map(|bytes| {
        let name = OsString::from_vec(bytes);
        RenameBatchSource {
            identity: selected(&root.join(&name)),
            name,
            kind: FileKind::Regular,
        }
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
    assert_eq!(plan.dependency_for(0), Some(1));
    plan
}

fn prepare(fixture: &Fixture) -> (Arc<OperationService>, DirectoryHandle, RenameBatchPlan) {
    fs::write(
        fixture.0.join(OsString::from_vec(b"x\x80".to_vec())),
        b"first raw source",
    )
    .unwrap();
    fs::write(
        fixture.0.join(OsString::from_vec(b"ax\x80".to_vec())),
        b"second raw source",
    )
    .unwrap();
    (
        Arc::new(OperationService::new(fixture.open())),
        fixture.base(),
        plan(&fixture.0),
    )
}

fn intent(
    root: &Path,
    parent: &DirectoryHandle,
    plan: &RenameBatchPlan,
    index: usize,
) -> OperationIntent {
    let entry = &plan.entries()[index];
    OperationIntent {
        kind: OperationKind::Rename,
        sources: vec![FileReference {
            path: root.join(&entry.source.name),
            identity: entry.source.identity,
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: root.to_owned(),
                identity: parent.identity(),
            },
            name: Some(entry.target.clone()),
        }),
    }
}

fn rename(
    root: &Path,
    parent: &DirectoryHandle,
    plan: &RenameBatchPlan,
    index: usize,
) -> crate::ReversibleMutationResult<()> {
    let entry = &plan.entries()[index];
    let receipt = parent
        .rename_child_recorded(
            root,
            &entry.source.name,
            entry.source.identity,
            &entry.target,
        )
        .unwrap()
        .expect("continuously held output receipt");
    parent.sync_entries().unwrap();
    let output = receipt.observe_current(parent).unwrap();
    (
        MutationExecution {
            value: (),
            effect: MutationEffect::Completed,
            detail: "real synced native rename".into(),
        },
        Some(NamespaceOutput {
            name: entry.target.clone(),
            identity: receipt.item_identity(),
        }),
        Some(NamespaceReversalEvidence {
            original_parent: parent.identity(),
            output,
        }),
    )
}

#[test]
fn native_dependency_membership_reopens_and_active_retention_keeps_completed_child() {
    let fixture = Fixture::new();
    let (service, parent, plan) = prepare(&fixture);
    let session = service.begin_rename_batch(&parent, &plan).unwrap();
    let id = session.id();
    let admitted = service.inspect_rename_batch(id).unwrap().unwrap();
    assert_eq!(admitted.members.len(), 2);
    for (ordinal, member) in admitted.members.iter().enumerate() {
        let index = plan.execution_order()[ordinal];
        assert_eq!(
            member.member.source,
            intent(&fixture.0, &parent, &plan, index).sources[0]
        );
        assert_eq!(member.member.target, plan.entries()[index].target);
        let dependency = plan.dependency_for(index).map(|dependency| {
            plan.execution_order()
                .iter()
                .position(|&entry| entry == dependency)
                .unwrap()
        });
        assert_eq!(member.member.dependency, dependency);
        assert!(member.operation.is_none());
    }
    session
        .execute_member(
            intent(&fixture.0, &parent, &plan, 1),
            "second vacates first target",
            |_| rename(&fixture.0, &parent, &plan, 1),
        )
        .unwrap();
    service
        .retain_terminal(TerminalRetention { keep_recent: 0 })
        .unwrap();
    let partial = service.inspect_rename_batch(id).unwrap().unwrap();
    assert_ne!(partial.root.state, OperationState::Completed);
    assert!(partial.members[1].operation.is_none());
    assert_eq!(
        partial.members[0].operation.as_ref().unwrap().state,
        OperationState::Completed
    );
    session
        .execute_member(
            intent(&fixture.0, &parent, &plan, 0),
            "first enters vacated exact name",
            |_| rename(&fixture.0, &parent, &plan, 0),
        )
        .unwrap();
    let finished = session.finish(None).unwrap();
    assert_eq!(finished.root.state, OperationState::Completed);
    drop(service);
    let service = OperationService::new(fixture.open());
    let reopened = service.inspect_rename_batch(id).unwrap().unwrap();
    assert_eq!(reopened.root, finished.root);
    for member in &reopened.members {
        let operation = member.operation.as_ref().unwrap();
        assert_eq!(operation.intent.sources, vec![member.member.source.clone()]);
        assert_eq!(
            operation.intent.destination.as_ref().unwrap().name.as_ref(),
            Some(&member.member.target)
        );
        assert!(operation.reversal_evidence.is_some());
    }
    assert_eq!(
        fs::read(fixture.0.join(&plan.entries()[0].target)).unwrap(),
        b"first raw source"
    );
    assert_eq!(
        fs::read(fixture.0.join(&plan.entries()[1].target)).unwrap(),
        b"second raw source"
    );
}

#[test]
fn wrong_order_or_intent_never_invokes_namespace_executor() {
    for bad_case in 0..3 {
        let fixture = Fixture::new();
        let (service, parent, plan) = prepare(&fixture);
        let session = service.begin_rename_batch(&parent, &plan).unwrap();
        let mut request = intent(
            &fixture.0,
            &parent,
            &plan,
            if bad_case == 0 { 0 } else { 1 },
        );
        if bad_case == 1 {
            request.destination.as_mut().unwrap().name = Some("unapproved".into());
        }
        if bad_case == 2 {
            request.sources[0].identity.inode += 1;
        }
        let invoked = Cell::new(false);
        let result = session.execute_member(request, "rejected admission", |_| {
            invoked.set(true);
            rename(&fixture.0, &parent, &plan, 1)
        });
        assert!(result.is_err());
        assert!(!invoked.get());
        let review = service.inspect_rename_batch(session.id()).unwrap().unwrap();
        assert!(review.members.iter().all(|m| m.operation.is_none()));
        assert_eq!(
            selected(&fixture.0.join(&plan.entries()[1].source.name)),
            plan.entries()[1].source.identity
        );
        assert!(!fixture.0.join(&plan.entries()[1].target).exists());
    }
}

#[test]
fn mismatched_post_sync_witness_never_confirms_child_or_group() {
    let fixture = Fixture::new();
    let (service, parent, plan) = prepare(&fixture);
    let session = service.begin_rename_batch(&parent, &plan).unwrap();
    let id = session.id();
    let _ = session.execute_member(
        intent(&fixture.0, &parent, &plan, 1),
        "wrong proof after real rename",
        |_| {
            let (execution, output, mut proof) = rename(&fixture.0, &parent, &plan, 1);
            proof.as_mut().unwrap().original_parent.inode += 1;
            (execution, output, proof)
        },
    );
    drop(session);
    drop(service);
    let service = OperationService::new(fixture.open());
    let review = service.inspect_rename_batch(id).unwrap().unwrap();
    assert_ne!(review.root.state, OperationState::Completed);
    assert_ne!(
        review.members[0].operation.as_ref().unwrap().state,
        OperationState::Completed
    );
    assert!(review.members[1].operation.is_none());
    assert!(service.prepare_rename_batch_finish(id).unwrap().is_none());
    assert_eq!(
        selected(&fixture.0.join(&plan.entries()[1].target)),
        plan.entries()[1].source.identity
    );
}

#[test]
fn dropping_session_after_completed_child_preserves_unattempted_member() {
    let fixture = Fixture::new();
    let (service, parent, plan) = prepare(&fixture);
    let session = service.begin_rename_batch(&parent, &plan).unwrap();
    let id = session.id();
    session
        .execute_member(
            intent(&fixture.0, &parent, &plan, 1),
            "one completed child",
            |_| rename(&fixture.0, &parent, &plan, 1),
        )
        .unwrap();
    drop(session);
    drop(service);
    let service = OperationService::new(fixture.open());
    let review = service.inspect_rename_batch(id).unwrap().unwrap();
    assert_ne!(review.root.state, OperationState::Completed);
    assert!(review.members[1].operation.is_none());
    assert_eq!(
        review.members[0].operation.as_ref().unwrap().state,
        OperationState::Completed
    );
    assert_eq!(
        selected(&fixture.0.join(&plan.entries()[0].source.name)),
        plan.entries()[0].source.identity
    );
    assert_eq!(
        selected(&fixture.0.join(&plan.entries()[1].target)),
        plan.entries()[1].source.identity
    );
}

#[test]
fn rename_batch_process_child() {
    let Some(root) = std::env::var_os("JWM_RENAME_GROUP_CHILD_ROOT") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    let parent = DirectoryHandle::open(&root).unwrap();
    let service = Arc::new(OperationService::new(
        crate::OperationStore::open(&parent).unwrap(),
    ));
    let plan = plan(&root);
    let session = service.begin_rename_batch(&parent, &plan).unwrap();
    session
        .execute_member(
            intent(&root, &parent, &plan, 1),
            "child durable boundary",
            |_| rename(&root, &parent, &plan, 1),
        )
        .unwrap();
    fs::write(root.join("child-group-id"), session.id().0.to_string()).unwrap();
    fs::File::open(root.join("child-group-id"))
        .unwrap()
        .sync_all()
        .unwrap();
    std::process::exit(87);
}

#[test]
fn abrupt_process_exit_reopens_exact_child_without_replaying_remaining_rename() {
    let fixture = Fixture::new();
    let (service, parent, plan) = prepare(&fixture);
    drop(service);
    let status = Command::new("/proc/self/exe")
        .args([
            "--exact",
            "rename_batch_group_acceptance::rename_batch_process_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("JWM_RENAME_GROUP_CHILD_ROOT", &fixture.0)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(87));
    let id = OperationId(
        fs::read_to_string(fixture.0.join("child-group-id"))
            .unwrap()
            .parse()
            .unwrap(),
    );
    let service = OperationService::new(fixture.open());
    for _ in 0..2 {
        let review = service.inspect_rename_batch(id).unwrap().unwrap();
        assert_ne!(review.root.state, OperationState::Completed);
        assert!(review.members[1].operation.is_none());
        let child = review.members[0].operation.as_ref().unwrap();
        assert_eq!(child.state, OperationState::Completed);
        assert!(child.reversal_evidence.is_some());
        assert_eq!(
            selected(&fixture.0.join(&plan.entries()[0].source.name)),
            plan.entries()[0].source.identity
        );
        assert_eq!(
            selected(&fixture.0.join(&plan.entries()[1].target)),
            plan.entries()[1].source.identity
        );
    }
    let approved = service
        .prepare_rename_batch_finish(id)
        .unwrap()
        .expect("clean interrupted prefix can be explicitly closed");
    assert_eq!(approved.review().root.id, id);
    let closed = service.apply_rename_batch_finish(approved.clone()).unwrap();
    assert_eq!(closed.root.state, OperationState::Completed);
    assert_eq!(closed.root.effect, crate::EffectState::Confirmed);
    assert!(closed.members[1].operation.is_none());
    assert!(service.apply_rename_batch_finish(approved).is_err());
    assert_eq!(
        selected(&fixture.0.join(&plan.entries()[0].source.name)),
        plan.entries()[0].source.identity
    );
    assert_eq!(
        selected(&fixture.0.join(&plan.entries()[1].target)),
        plan.entries()[1].source.identity
    );
    drop(parent);
}
