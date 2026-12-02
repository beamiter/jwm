//! Explicit fresh restaging after both registered stage and target are lost.
use crate::{
    Destination, FileReference, MutationCheckpoint, NamespaceOutput, OperationId, OperationIntent,
    OperationKind, OperationService, OperationState, RecoveryApplied, tests::Fixture,
};
use jwm_file_core::{
    Cancellation, CopyDestination, CopySource, DirectoryHandle, FileIdentity, FolderMoveSource,
    MoveCheckpoint, RegularMoveSource, TreeCopyCallbacks, copy_tree_resumable,
    move_folder_across_mounts_resumable_with_receipt,
    move_symlink_across_mounts_resumable_with_receipt, plan_tree_copy,
};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt, symlink},
    },
    path::{Path, PathBuf},
    process::Command,
};
const CHILD: &str = "restaging_acceptance::restaging_process_child";
const ROOT: &str = "JWM_RESTAGING_ROOT";
const TARGET: &str = "JWM_RESTAGING_TARGET";
const KIND: &str = "JWM_RESTAGING_KIND";
fn identity(path: &Path) -> FileIdentity {
    let m = fs::symlink_metadata(path).unwrap();
    FileIdentity {
        device: m.dev(),
        inode: m.ino(),
    }
}
fn present(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => panic!("lstat {path:?}: {error}"),
    }
}
fn raw() -> OsString {
    OsString::from_vec(b"../not-present-\xff/raw".to_vec())
}
struct Pair {
    source: Fixture,
    target: Fixture,
    kind: &'static str,
}
impl Pair {
    fn new(kind: &'static str) -> Self {
        let source = Fixture::new();
        let target = Fixture(Path::new("/dev/shm").join(source.0.file_name().unwrap()));
        fs::DirBuilder::new().mode(0o700).create(&target.0).unwrap();
        assert_ne!(identity(&source.0).device, identity(&target.0).device);
        let pair = Self {
            source,
            target,
            kind,
        };
        if kind == "symlink" {
            symlink(raw(), pair.input()).unwrap();
        } else if kind.starts_with("regular_") {
            fs::write(pair.input(), b"exact published regular bytes").unwrap();
        } else {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(pair.input())
                .unwrap();
            fs::write(pair.input().join("a-file"), b"exact published source bytes").unwrap();
            fs::hard_link(pair.input().join("a-file"), pair.input().join("b-alias")).unwrap();
            fs::create_dir(pair.input().join("empty")).unwrap();
            symlink(raw(), pair.input().join("z-link")).unwrap();
        }
        fs::write(pair.source.0.join("protected"), b"source sibling").unwrap();
        fs::write(pair.target.0.join("protected"), b"target sibling").unwrap();
        pair
    }
    fn input(&self) -> PathBuf {
        self.source.0.join("item")
    }
    fn output(&self) -> PathBuf {
        self.target.0.join("item")
    }
    fn child(&self) {
        self.child_phase("old");
    }
    fn protected(&self) {
        assert_eq!(
            fs::read(self.source.0.join("protected")).unwrap(),
            b"source sibling"
        );
        assert_eq!(
            fs::read(self.target.0.join("protected")).unwrap(),
            b"target sibling"
        );
    }
    fn wrapper(&self, record: &crate::OperationRecord) -> PathBuf {
        self.target.0.join(if self.kind == "symlink" {
            &record.move_symlink.as_ref().unwrap().stage.wrapper_name
        } else if self.kind.starts_with("regular_") {
            &record.copy_staging.as_ref().unwrap().stage.staging_name
        } else {
            &record.tree_copy.as_ref().unwrap().stage.wrapper_name
        })
    }
    fn cleanup_empty_stage(&self, record: &crate::OperationRecord) {
        let wrapper = self.wrapper(record);
        let expected = if self.kind == "symlink" {
            record.move_symlink.as_ref().unwrap().stage.wrapper_identity
        } else if self.kind.starts_with("regular_") {
            record.copy_staging.as_ref().unwrap().stage.staging_identity
        } else {
            record.tree_copy.as_ref().unwrap().stage.wrapper_identity
        };
        assert_eq!(identity(&wrapper), expected);
        if self.kind == "copy" || self.kind == "move" {
            let work = wrapper.join("work");
            assert_eq!(
                identity(&work),
                record.tree_copy.as_ref().unwrap().stage.work_identity
            );
            assert_eq!(fs::read_dir(&work).unwrap().count(), 0);
            fs::remove_dir(work).unwrap();
        }
        assert_eq!(fs::read_dir(&wrapper).unwrap().count(), 0);
        fs::remove_dir(wrapper).unwrap();
    }
    fn child_phase(&self, phase: &str) {
        let status = Command::new("/proc/self/exe")
            .args([CHILD, "--exact", "--ignored", "--nocapture"])
            .env(ROOT, &self.source.0)
            .env(TARGET, &self.target.0)
            .env(KIND, self.kind)
            .env("JWM_RESTAGING_PHASE", phase)
            .status()
            .unwrap();
        assert_eq!(
            status.code(),
            Some(if phase == "old" { 99 } else { 100 }),
            "missed {} {phase}",
            self.kind
        );
    }
}
#[derive(Debug, Eq, PartialEq)]
struct Entry {
    id: FileIdentity,
    mode: u32,
    links: u64,
    bytes: Vec<u8>,
}
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Entry> {
    fn walk(root: &Path, rel: &Path, out: &mut BTreeMap<PathBuf, Entry>) {
        let path = if rel.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        let m = fs::symlink_metadata(&path).unwrap();
        let bytes = if m.file_type().is_symlink() {
            fs::read_link(&path)
                .unwrap()
                .as_os_str()
                .as_bytes()
                .to_vec()
        } else if m.is_file() {
            fs::read(&path).unwrap()
        } else {
            vec![]
        };
        out.insert(
            rel.to_path_buf(),
            Entry {
                id: identity(&path),
                mode: m.mode(),
                links: m.nlink(),
                bytes,
            },
        );
        if m.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                walk(root, &rel.join(entry.unwrap().file_name()), out);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, Path::new(""), &mut out);
    out
}
fn success(result: &crate::Result<RecoveryApplied>) -> bool {
    matches!(
        result,
        Ok(RecoveryApplied::RestagedTransferCompleted
            | RecoveryApplied::CopyResumed
            | RecoveryApplied::TreeCopyResumed
            | RecoveryApplied::TreeCopyPublicationContinued
            | RecoveryApplied::CopyPublicationContinued
            | RecoveryApplied::RegularMoveResumed
            | RecoveryApplied::FolderMoveResumed
            | RecoveryApplied::SymlinkMoveResumed)
    )
}
fn active(record: &crate::OperationRecord) -> (&std::ffi::OsStr, u32) {
    if let Some(stage) = &record.copy_staging {
        (&stage.stage.staging_name, stage.generation)
    } else if let Some(tree) = &record.tree_copy {
        (&tree.stage.wrapper_name, tree.generation)
    } else {
        let link = record.move_symlink.as_ref().unwrap();
        (&link.stage.wrapper_name, link.generation)
    }
}
fn remove_both(pair: &Pair, record: &crate::OperationRecord) {
    if pair.kind == "copy" || pair.kind == "move" {
        fs::remove_dir_all(pair.output()).unwrap();
    } else {
        fs::remove_file(pair.output()).unwrap();
    }
    pair.cleanup_empty_stage(record);
    assert!(!pair.wrapper(record).exists() && !present(&pair.output()));
}
#[test]
#[ignore = "internal subprocess for old publication and first durable fresh-stage swap"]
fn restaging_process_child() {
    if std::env::var("JWM_RESTAGING_PHASE").unwrap() == "old" {
        old_worker();
        return;
    }
    let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
    let store = crate::OperationStore::open(&DirectoryHandle::open(&root).unwrap()).unwrap();
    store
        .connection
        .execute_batch("DROP TRIGGER IF EXISTS stop_stage_loss_copy")
        .unwrap();
    let service = OperationService::new(store);
    let old = service.list(OperationId(0), 10).unwrap().remove(0);
    let old_name = active(&old).0.to_owned();
    let approval = service
        .prepare_missing_transfer_restart(old.id)
        .unwrap()
        .unwrap();
    let result =
        service.apply_recovery_with_progress(approval, &Cancellation::default(), &|event| {
            if event
                == (jwm_file_core::CopyProgress::Staging {
                    completed: 0,
                    total: 0,
                })
            {
                let current = service.get(old.id).unwrap().unwrap();
                if current
                    .restaging
                    .as_ref()
                    .is_some_and(|proof| proof.attempts == 1)
                {
                    assert_ne!(active(&current).0, old_name);
                    std::process::exit(100);
                }
            }
        });
    panic!("fresh worker missed committed new-stage swap: {result:?}")
}
fn old_worker() {
    let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
    let target_path = PathBuf::from(std::env::var_os(TARGET).unwrap());
    let kind = std::env::var(KIND).unwrap();
    let no_gate = false;
    let parent = DirectoryHandle::open(&root).unwrap();
    let target = DirectoryHandle::open(&target_path).unwrap();
    let source = root.join("item");
    let selected = identity(&source);
    let store = crate::OperationStore::open(&parent).unwrap();
    if kind == "regular_copy" && !no_gate {
        store
            .connection
            .create_scalar_function(
                "exit_stage_loss_copy",
                0,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8
                    | rusqlite::functions::FunctionFlags::SQLITE_INNOCUOUS,
                |_| -> rusqlite::Result<i64> { std::process::exit(99) },
            )
            .unwrap();
        store.connection.execute_batch("CREATE TRIGGER stop_stage_loss_copy BEFORE UPDATE OF observation ON copy_sync_receipt WHEN NEW.observation IS NOT NULL BEGIN SELECT exit_stage_loss_copy(); END;").unwrap();
    }
    let service = OperationService::new(store);
    if kind == "regular_copy" {
        let value = service.execute_resumable_local_copy(
            crate::LocalCopyRequest {
                request_key: service.issue_request_key().unwrap(),
                source: CopySource {
                    parent: &parent,
                    displayed_parent: &root,
                    name: std::ffi::OsStr::new("item"),
                    expected_file: selected,
                },
                destination: CopyDestination {
                    displayed_parent: &target_path,
                    name: std::ffi::OsStr::new("item"),
                },
                target: &target,
                journal_paths: None,
                cancellation_origin: crate::CancellationOrigin::User,
            },
            &Cancellation::default(),
            &|event| {
                if no_gate && event == jwm_file_core::CopyProgress::Finalizing {
                    std::process::exit(99);
                }
            },
        );
        panic!("regular copy missed stage-loss cut: {value:?}")
    }
    let intent = OperationIntent {
        kind: if kind == "copy" {
            OperationKind::CopyTree
        } else {
            OperationKind::Move
        },
        sources: vec![FileReference {
            path: source.clone(),
            identity: selected,
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: target_path.clone(),
                identity: target.identity(),
            },
            name: Some("item".into()),
        }),
    };
    let result = service.execute_mutation_reversible::<()>(
        service.issue_request_key().unwrap(),
        intent,
        "real published output before durable receipt",
        |persist| {
            if kind == "copy" {
                let plan = plan_tree_copy(&source, selected, &Cancellation::default()).unwrap();
                let checkpoint = |stage: &jwm_file_core::TreeCopyStageCheckpoint| {
                    persist(MutationCheckpoint::TreeCopyStaging(stage.clone()))
                };
                let before_publish = |id| {
                    if no_gate {
                        std::process::exit(99);
                    }
                    persist(MutationCheckpoint::PublicationCandidate(NamespaceOutput {
                        name: "item".into(),
                        identity: id,
                    }))
                };
                let after_sync = |_| -> std::io::Result<()> { std::process::exit(99) };
                let value = copy_tree_resumable(
                    &plan,
                    &target,
                    &target_path,
                    std::ffi::OsStr::new("item"),
                    &Cancellation::default(),
                    TreeCopyCallbacks {
                        progress: &|_| {},
                        checkpoint: &checkpoint,
                        before_publish: &before_publish,
                        after_sync: Some(&after_sync),
                    },
                );
                panic!("copy missed cut: {value:?}")
            }
            let checkpoint = |event: MoveCheckpoint| {
                if no_gate
                    && ((kind == "symlink" && matches!(&event, MoveCheckpoint::SymlinkStaging(_)))
                        || (kind != "symlink"
                            && matches!(&event, MoveCheckpoint::PublicationCandidate { .. })))
                {
                    if kind == "symlink" {
                        crate::record_move_checkpoint(event, persist, |_| {
                            panic!("unexpected reversal")
                        })?;
                    }
                    std::process::exit(99);
                }
                if !no_gate
                    && ((kind == "move"
                        && matches!(&event, MoveCheckpoint::TreeDestinationSynced { .. }))
                        || (kind == "symlink"
                            && matches!(&event, MoveCheckpoint::SymlinkPublished))
                        || (kind == "regular_move"
                            && matches!(&event, MoveCheckpoint::RegularDestinationSynced { .. })))
                {
                    std::process::exit(99);
                }
                crate::record_move_checkpoint(event, persist, |_| {
                    panic!("cross-device output cannot reverse")
                })
            };
            if kind == "move" {
                let value = move_folder_across_mounts_resumable_with_receipt(
                    FolderMoveSource {
                        parent: &parent,
                        displayed_parent: &root,
                        name: std::ffi::OsStr::new("item"),
                        identity: selected,
                    },
                    &target,
                    &target_path,
                    &Cancellation::default(),
                    &|_| {},
                    &checkpoint,
                );
                panic!("move missed cut: {value:?}")
            } else if kind == "regular_move" {
                let value = jwm_file_core::move_regular_across_mounts_resumable_with_receipt(
                    RegularMoveSource {
                        parent: &parent,
                        displayed_parent: &root,
                        name: std::ffi::OsStr::new("item"),
                        identity: selected,
                    },
                    &target,
                    &target_path,
                    &Cancellation::default(),
                    &|_| {},
                    &checkpoint,
                );
                panic!("regular move missed cut: {value:?}")
            } else {
                let value = move_symlink_across_mounts_resumable_with_receipt(
                    RegularMoveSource {
                        parent: &parent,
                        displayed_parent: &root,
                        name: std::ffi::OsStr::new("item"),
                        identity: selected,
                    },
                    &target,
                    &target_path,
                    &Cancellation::default(),
                    &|_| {},
                    &checkpoint,
                );
                panic!("link missed cut: {value:?}")
            }
        },
    );
    panic!("publication admission failed: {result:?}")
}
fn open_service(pair: &Pair) -> OperationService {
    let store = pair.source.open();
    store
        .connection
        .execute_batch("DROP TRIGGER IF EXISTS stop_stage_loss_copy")
        .unwrap();
    OperationService::new(store)
}

#[test]
fn confirmed_restaging_installs_one_new_epoch_then_real_restart_uses_it() {
    for kind in ["copy", "move", "symlink", "regular_copy", "regular_move"] {
        let pair = Pair::new(kind);
        let source = snapshot(&pair.input());
        pair.child();
        let service = open_service(&pair);
        let old = service.list(OperationId(0), 10).unwrap().remove(0);
        let old_name = active(&old).0.to_owned();
        let old_generation = active(&old).1;
        remove_both(&pair, &old);
        let target_before = snapshot(&pair.target.0);
        let approval = service
            .prepare_missing_transfer_restart(old.id)
            .unwrap()
            .unwrap();
        assert!(
            matches!(approval.action(),crate::RecoveryAction::RestageMissingTransfer{from,to} if from==&pair.input()&&to==&pair.output())
        );
        assert_eq!(service.get(old.id).unwrap(), Some(old.clone()));
        assert_eq!(snapshot(&pair.target.0), target_before);
        assert!(
            service
                .lock()
                .unwrap()
                .restaging_history(old.id)
                .unwrap()
                .is_empty()
        );
        let blocker = service
            .lock()
            .unwrap()
            .acquire_mutation_lease(old.request_key, false)
            .unwrap();
        assert!(
            service
                .prepare_missing_transfer_restart(old.id)
                .unwrap()
                .is_none()
        );
        assert!(service.apply_recovery(approval.clone()).is_err());
        drop(blocker);
        drop(service);
        pair.child_phase("new");
        let service = open_service(&pair);
        let current = service.get(old.id).unwrap().unwrap();
        let summary = current.restaging.as_ref().unwrap();
        assert_eq!(summary.attempts, 1);
        assert_eq!(summary.last_generation, old_generation + 1);
        assert_eq!(active(&current).1, old_generation + 1);
        assert_ne!(active(&current).0, old_name);
        assert_eq!(current.id, old.id);
        assert_eq!(current.request_key, old.request_key);
        assert_eq!(current.intent, old.intent);
        assert_eq!(current.revision, old.revision);
        assert!(current.mutation_progress.publication_candidate.is_none());
        assert!(!present(&pair.output()));
        assert!(pair.target.0.join(active(&current).0).exists());
        assert_eq!(snapshot(&pair.input()), source);
        if let (Some(before), Some(after)) = (&old.copy_staging, &current.copy_staging) {
            assert_eq!(after.stage.synced_bytes, 0);
            assert_eq!(after.stage.source, before.stage.source);
            assert_eq!(after.source_parent, before.source_parent);
        }
        if let (Some(before), Some(after)) = (&old.tree_copy, &current.tree_copy) {
            assert_eq!(after.stage.completed, 0);
            assert!(
                after.stage.candidate.is_none()
                    && after.stage.member_regular.is_none()
                    && !after.synced
            );
            assert_eq!(after.stage.manifest, before.stage.manifest);
            assert_eq!(after.stage.source_parent, before.stage.source_parent);
            assert_eq!(after.stage.hard_links, before.stage.hard_links);
        }
        if let (Some(before), Some(after)) = (&old.move_symlink, &current.move_symlink) {
            assert_eq!(after.stage.evidence, before.stage.evidence);
            assert!(
                after.destination.is_none() && after.retirement.is_none() && !after.source_retired
            );
        }
        let history = service.lock().unwrap().restaging_history(old.id).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].previous_wrapper, old_name);
        assert_eq!(history[0].old_generation, old_generation);
        assert_eq!(history[0].new_generation, old_generation + 1);
        assert_eq!(history[0].previous_state, old.state);
        assert!(history[0].evidence.starts_with(b"JWMSTG01"));
        assert!(
            history[0]
                .evidence
                .windows(old_name.as_bytes().len())
                .any(|bytes| bytes == old_name.as_bytes())
        );
        let before_stale = snapshot(&pair.target.0);
        assert!(service.apply_recovery(approval).is_err());
        assert_eq!(snapshot(&pair.target.0), before_stale);
        let resume = service.prepare_recovery(old.id).unwrap().unwrap();
        let result = service.apply_recovery(resume.clone());
        assert!(success(&result), "{kind}: {result:?}");
        assert!(service.apply_recovery(resume).is_err());
        let done = service.get(old.id).unwrap().unwrap();
        assert_eq!(done.state, OperationState::Completed);
        assert_eq!(done.restaging.unwrap().attempts, 1);
        assert_eq!(
            service.lock().unwrap().restaging_history(old.id).unwrap(),
            history
        );
        assert_eq!(service.list(OperationId(0), 10).unwrap().len(), 1);
        assert_eq!(
            service
                .history(old.id)
                .unwrap()
                .iter()
                .filter(|entry| entry.state == OperationState::Committing)
                .count(),
            1
        );
        if kind == "copy" || kind == "regular_copy" {
            assert_eq!(snapshot(&pair.input()), source);
        } else {
            assert!(!present(&pair.input()));
        }
        if kind == "symlink" {
            assert_eq!(
                fs::read_link(pair.output()).unwrap().into_os_string(),
                raw()
            );
        } else if kind.starts_with("regular_") {
            assert_eq!(
                fs::read(pair.output()).unwrap(),
                b"exact published regular bytes"
            );
        } else {
            assert_eq!(
                fs::read(pair.output().join("a-file")).unwrap(),
                b"exact published source bytes"
            );
            assert_eq!(
                identity(&pair.output().join("a-file")),
                identity(&pair.output().join("b-alias"))
            );
        }
        assert!(!pair.target.0.join(&old_name).exists());
        pair.protected();
    }
}
#[test]
fn restaging_refuses_changed_source_and_reappeared_old_names_without_installing() {
    for kind in ["copy", "move", "symlink", "regular_copy", "regular_move"] {
        for damage in [
            "source_content",
            "source_missing",
            "source_rebound",
            "target_reappeared",
            "target_directory",
            "wrapper_reappeared",
            "wrapper_symlink",
        ] {
            let pair = Pair::new(kind);
            pair.child();
            let service = open_service(&pair);
            let before = service.list(OperationId(0), 10).unwrap().remove(0);
            remove_both(&pair, &before);
            let approval = service
                .prepare_missing_transfer_restart(before.id)
                .unwrap()
                .unwrap();
            let old_name = active(&before).0.to_owned();
            let parked = pair.source.0.join("parked");
            let mut paths = vec![pair.target.0.clone(), pair.input()];
            match damage {
                "source_content" => {
                    if kind == "symlink" {
                        fs::rename(pair.input(), &parked).unwrap();
                        symlink("changed-link-target", pair.input()).unwrap();
                        paths.push(parked.clone());
                    } else {
                        let path = if kind.starts_with("regular_") {
                            pair.input()
                        } else {
                            pair.input().join("a-file")
                        };
                        let size = fs::metadata(&path).unwrap().len() as usize;
                        fs::write(path, vec![0x52; size]).unwrap();
                    }
                }
                "source_missing" => {
                    fs::rename(pair.input(), &parked).unwrap();
                    paths.retain(|path| *path != pair.input());
                    paths.push(parked.clone());
                }
                "source_rebound" => {
                    fs::rename(pair.input(), &parked).unwrap();
                    if kind == "symlink" {
                        symlink(raw(), pair.input()).unwrap();
                    } else {
                        fs::write(pair.input(), b"foreign source object").unwrap();
                    }
                    paths.push(parked.clone());
                }
                "target_reappeared" => fs::write(pair.output(), b"foreign target object").unwrap(),
                "target_directory" => {
                    fs::create_dir(pair.output()).unwrap();
                    fs::write(pair.output().join("foreign"), b"foreign target directory").unwrap();
                }
                "wrapper_reappeared" => {
                    fs::create_dir(pair.target.0.join(&old_name)).unwrap();
                    fs::write(
                        pair.target.0.join(&old_name).join("foreign"),
                        b"foreign old wrapper",
                    )
                    .unwrap();
                }
                "wrapper_symlink" => symlink("protected", pair.target.0.join(&old_name)).unwrap(),
                _ => unreachable!(),
            }
            let expected: Vec<_> = paths
                .iter()
                .map(|path| (path.clone(), snapshot(path)))
                .collect();
            let result = service.apply_recovery(approval);
            assert!(!success(&result), "{kind} {damage}: {result:?}");
            for (path, state) in expected {
                assert_eq!(snapshot(&path), state, "{kind} {damage} at {path:?}");
            }
            let stopped = service.get(before.id).unwrap().unwrap();
            assert_eq!(active(&stopped), active(&before));
            assert!(stopped.restaging.is_none());
            assert!(
                service
                    .lock()
                    .unwrap()
                    .restaging_history(before.id)
                    .unwrap()
                    .is_empty()
            );
            assert_ne!(stopped.state, OperationState::Completed);
            pair.protected();
        }
    }
}

#[test]
fn restaged_copy_late_target_conflict_keeps_new_epoch_resumable() {
    for kind in ["regular_copy", "regular_move"] {
        let pair = Pair::new(kind);
        let original = snapshot(&pair.input());
        pair.child();
        let service = open_service(&pair);
        let old = service.list(OperationId(0), 10).unwrap().remove(0);
        remove_both(&pair, &old);
        let approval = service
            .prepare_missing_transfer_restart(old.id)
            .unwrap()
            .unwrap();
        let occupied = std::cell::Cell::new(false);
        let result =
            service.apply_recovery_with_progress(approval, &Cancellation::default(), &|event| {
                if event
                    == (jwm_file_core::CopyProgress::Staging {
                        completed: 0,
                        total: 0,
                    })
                    && !occupied.get()
                {
                    let current = service.get(old.id).unwrap().unwrap();
                    if current
                        .restaging
                        .as_ref()
                        .is_some_and(|attempt| attempt.attempts == 1)
                    {
                        let mut file = fs::OpenOptions::new()
                            .create_new(true)
                            .write(true)
                            .open(pair.output())
                            .unwrap();
                        std::io::Write::write_all(
                            &mut file,
                            b"foreign destination after durable stage installation",
                        )
                        .unwrap();
                        occupied.set(true);
                    }
                }
            });
        assert!(occupied.get());
        assert!(!success(&result), "late conflict: {result:?}");
        let stopped = service.get(old.id).unwrap().unwrap();
        assert!(
            !stopped.state.is_terminal(),
            "the active fresh stage must remain reviewable/resumable"
        );
        assert_eq!(stopped.restaging.as_ref().unwrap().attempts, 1);
        assert_eq!(snapshot(&pair.input()), original);
        assert_eq!(
            fs::read(pair.output()).unwrap(),
            b"foreign destination after durable stage installation"
        );
        let archive = service.lock().unwrap().restaging_history(old.id).unwrap();
        assert_eq!(archive.len(), 1);
        let stage_id = stopped
            .copy_staging
            .as_ref()
            .unwrap()
            .stage
            .payload_identity;
        fs::remove_file(pair.output()).unwrap();
        let fresh = service.prepare_recovery(old.id).unwrap().unwrap();
        let result = service.apply_recovery(fresh.clone());
        assert!(success(&result), "retry of active new stage: {result:?}");
        assert!(service.apply_recovery(fresh).is_err());
        assert_eq!(identity(&pair.output()), stage_id);
        assert_eq!(
            fs::read(pair.output()).unwrap(),
            b"exact published regular bytes"
        );
        if kind == "regular_copy" {
            assert_eq!(snapshot(&pair.input()), original);
        } else {
            assert!(!present(&pair.input()));
        }
        assert_eq!(
            service.lock().unwrap().restaging_history(old.id).unwrap(),
            archive
        );
        assert_eq!(service.list(OperationId(0), 10).unwrap().len(), 1);
        pair.protected();
    }
}
