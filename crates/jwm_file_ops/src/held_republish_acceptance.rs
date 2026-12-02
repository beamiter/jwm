//! Direct republish from an intact held source, never through its old name.
use crate::{
    Destination, FileReference, OperationId, OperationIntent, OperationKind, OperationService,
    OperationState, RecoveryAction, RecoveryApplied, tests::Fixture,
};
use jwm_file_core::{
    Cancellation, DirectoryHandle, FileIdentity, FolderMoveSource, MoveCheckpoint,
    RegularMoveSource, move_folder_across_mounts_resumable_with_receipt,
    move_regular_across_mounts_resumable_with_receipt,
    move_symlink_across_mounts_resumable_with_receipt,
};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    },
    path::{Path, PathBuf},
    process::Command,
};
const CHILD: &str = "held_republish_acceptance::held_republish_process_child";
const ROOT: &str = "JWM_HELD_REPUBLISH_ROOT";
const TARGET: &str = "JWM_HELD_REPUBLISH_TARGET";
const KIND: &str = "JWM_HELD_REPUBLISH_KIND";
const PHASE: &str = "JWM_HELD_REPUBLISH_PHASE";
fn name() -> OsString {
    OsString::from_vec(b"held-source-\x80".to_vec())
}
fn raw() -> OsString {
    OsString::from_vec(b"../absent-\xff/raw".to_vec())
}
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
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => panic!("lstat {path:?}: {e}"),
    }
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
        if kind == "tree" {
            fs::create_dir(pair.input()).unwrap();
            fs::write(pair.input().join("a-file"), b"exact held tree payload").unwrap();
            fs::hard_link(pair.input().join("a-file"), pair.input().join("b-alias")).unwrap();
            fs::create_dir(pair.input().join("empty")).unwrap();
            symlink(raw(), pair.input().join("z-link")).unwrap();
        } else if kind == "symlink" {
            symlink(raw(), pair.input()).unwrap();
        } else {
            fs::write(pair.input(), b"exact held regular payload").unwrap();
        }
        fs::write(pair.source.0.join("protected"), b"protected source sibling").unwrap();
        fs::write(pair.target.0.join("protected"), b"protected target sibling").unwrap();
        fs::write(
            pair.source.0.join("foreign-regular"),
            b"unrelated original file",
        )
        .unwrap();
        fs::create_dir(pair.source.0.join("foreign-directory")).unwrap();
        fs::write(
            pair.source.0.join("foreign-directory/data"),
            b"unrelated original directory",
        )
        .unwrap();
        symlink("foreign-dangling", pair.source.0.join("foreign-link")).unwrap();
        pair
    }
    fn input(&self) -> PathBuf {
        self.source.0.join(name())
    }
    fn output(&self) -> PathBuf {
        self.target.0.join(name())
    }
    fn child(&self, phase: &str) {
        let exit = Command::new("/proc/self/exe")
            .args([CHILD, "--exact", "--ignored", "--nocapture"])
            .env(ROOT, &self.source.0)
            .env(TARGET, &self.target.0)
            .env(KIND, self.kind)
            .env(PHASE, phase)
            .status()
            .unwrap();
        assert_eq!(
            exit.code(),
            Some(if phase.starts_with("old") { 102 } else { 103 }),
            "{} {phase}",
            self.kind
        );
    }
    fn protected(&self) {
        assert_eq!(
            fs::read(self.source.0.join("protected")).unwrap(),
            b"protected source sibling"
        );
        assert_eq!(
            fs::read(self.target.0.join("protected")).unwrap(),
            b"protected target sibling"
        );
    }
    fn wrapper(&self, record: &crate::OperationRecord) -> PathBuf {
        self.target.0.join(if self.kind == "tree" {
            &record.tree_copy.as_ref().unwrap().stage.wrapper_name
        } else if self.kind == "symlink" {
            &record.move_symlink.as_ref().unwrap().stage.wrapper_name
        } else {
            &record.copy_staging.as_ref().unwrap().stage.staging_name
        })
    }
    fn lose_destination(&self, record: &crate::OperationRecord) {
        if self.kind == "tree" {
            fs::remove_dir_all(self.output()).unwrap();
        } else {
            fs::remove_file(self.output()).unwrap();
        }
        let wrapper = self.wrapper(record);
        if wrapper.exists() {
            if self.kind == "tree" {
                let work = wrapper.join("work");
                assert_eq!(fs::read_dir(&work).unwrap().count(), 0);
                fs::remove_dir(work).unwrap();
            }
            assert_eq!(fs::read_dir(&wrapper).unwrap().count(), 0);
            fs::remove_dir(wrapper).unwrap();
        }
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
        let p = if rel.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        let m = fs::symlink_metadata(&p).unwrap();
        let bytes = if m.file_type().is_symlink() {
            fs::read_link(&p).unwrap().as_os_str().as_bytes().to_vec()
        } else if m.is_file() {
            fs::read(&p).unwrap()
        } else {
            vec![]
        };
        out.insert(
            rel.to_path_buf(),
            Entry {
                id: identity(&p),
                mode: m.mode(),
                links: m.nlink(),
                bytes,
            },
        );
        if m.is_dir() {
            for e in fs::read_dir(p).unwrap() {
                walk(root, &rel.join(e.unwrap().file_name()), out);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, Path::new(""), &mut out);
    out
}
fn superseded_seal_count(service: &OperationService, id: OperationId) -> i64 {
    service
        .lock()
        .unwrap()
        .connection
        .query_row(
            "SELECT count(*) FROM superseded_tree_retirement WHERE operation_id=?1 AND ordinal=1",
            [id.0],
            |row| row.get(0),
        )
        .unwrap()
}
fn tree_seal(pair: &Pair, record: &crate::OperationRecord) -> Option<PathBuf> {
    record.tree_retirement.as_ref().map(|proof| {
        pair.source
            .database()
            .parent()
            .unwrap()
            .join("tree-retirement")
            .join(&proof.name)
    })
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
fn synced(record: &crate::OperationRecord) -> bool {
    if let Some(tree) = &record.tree_copy {
        tree.synced
    } else if let Some(link) = &record.move_symlink {
        link.destination.is_some()
    } else {
        record
            .move_regular
            .is_some_and(|regular| regular.destination.is_some())
    }
}
fn success(result: &crate::Result<RecoveryApplied>) -> bool {
    matches!(
        result,
        Ok(RecoveryApplied::RestagedTransferCompleted
            | RecoveryApplied::RegularMoveResumed
            | RecoveryApplied::FolderMoveResumed
            | RecoveryApplied::SymlinkMoveResumed)
    )
}
#[test]
#[ignore = "internal process for predelete held source and fresh held-stage commit/sync cuts"]
fn held_republish_process_child() {
    let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
    let target_path = PathBuf::from(std::env::var_os(TARGET).unwrap());
    let kind = std::env::var(KIND).unwrap();
    let phase = std::env::var(PHASE).unwrap();
    let parent = DirectoryHandle::open(&root).unwrap();
    let target = DirectoryHandle::open(&target_path).unwrap();
    let service = OperationService::new(crate::OperationStore::open(&parent).unwrap());
    if !phase.starts_with("old") {
        let before = service.list(OperationId(0), 10).unwrap().remove(0);
        let hold = before
            .mutation_progress
            .move_retirement
            .as_ref()
            .unwrap()
            .clone();
        let source = snapshot(&hold.path);
        let original = present(&root.join(name())).then(|| snapshot(&root.join(name())));
        let approval = service
            .prepare_missing_held_transfer_restart(before.id)
            .unwrap()
            .unwrap();
        let result =
            service.apply_recovery_with_progress(approval, &Cancellation::default(), &|event| {
                let marker = event
                    == (jwm_file_core::CopyProgress::Staging {
                        completed: 0,
                        total: 0,
                    })
                    || event == jwm_file_core::CopyProgress::Finalizing;
                if marker {
                    let current = service.get(before.id).unwrap().unwrap();
                    if let Some(binding) = &current.held_restaging {
                        let stop = if phase == "new_stage" {
                            event
                                == (jwm_file_core::CopyProgress::Staging {
                                    completed: 0,
                                    total: 0,
                                })
                        } else {
                            synced(&current) && !binding.bound && present(&target_path.join(name()))
                        };
                        if stop {
                            assert!(!binding.bound);
                            assert_eq!(snapshot(&hold.path), source);
                            if let Some(original) = &original {
                                assert_eq!(snapshot(&root.join(name())), *original);
                            } else {
                                assert!(!present(&root.join(name())));
                            }
                            std::process::exit(103);
                        }
                    }
                }
            });
        panic!("held restage missed {phase}: {result:?}");
    }
    let selected = identity(&root.join(name()));
    let intent = OperationIntent {
        kind: OperationKind::Move,
        sources: vec![FileReference {
            path: root.join(name()),
            identity: selected,
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: target_path.clone(),
                identity: target.identity(),
            },
            name: Some(name()),
        }),
    };
    let source_name = name();
    let result = service.execute_mutation_reversible::<()>(
        service.issue_request_key().unwrap(),
        intent,
        "old intact source hold",
        |persist| {
            let checkpoint = |event: MoveCheckpoint| {
                let stop = match &event {
                    MoveCheckpoint::RegularRetirementPrepared(_)
                    | MoveCheckpoint::TreeRetirementPrepared(_)
                    | MoveCheckpoint::SymlinkRetirementPrepared(_) => phase == "old_prepared",
                    MoveCheckpoint::SourceDeleteStarted => phase == "old_delete_started",
                    MoveCheckpoint::RegularRetirementUnlinked
                    | MoveCheckpoint::SymlinkRetirementUnlinked => phase == "old_partial",
                    MoveCheckpoint::TreeRetirementAck(receipt) => {
                        phase == "old_partial" && receipt.ordinal == 0
                    }
                    _ => false,
                };
                crate::record_move_checkpoint(event, persist, |_| {
                    panic!("cross-device hold cannot reverse")
                })?;
                if stop {
                    std::process::exit(102);
                }
                Ok(())
            };
            let source = RegularMoveSource {
                parent: &parent,
                displayed_parent: &root,
                name: &source_name,
                identity: selected,
            };
            let result = if kind == "tree" {
                move_folder_across_mounts_resumable_with_receipt(
                    FolderMoveSource {
                        parent: &parent,
                        displayed_parent: &root,
                        name: &source_name,
                        identity: selected,
                    },
                    &target,
                    &target_path,
                    &Cancellation::default(),
                    &|_| {},
                    &checkpoint,
                )
            } else if kind == "symlink" {
                move_symlink_across_mounts_resumable_with_receipt(
                    source,
                    &target,
                    &target_path,
                    &Cancellation::default(),
                    &|_| {},
                    &checkpoint,
                )
            } else {
                move_regular_across_mounts_resumable_with_receipt(
                    source,
                    &target,
                    &target_path,
                    &Cancellation::default(),
                    &|_| {},
                    &checkpoint,
                )
            };
            panic!("old hold missed {phase}: {result:?}")
        },
    );
    panic!("old admission: {result:?}")
}
#[test]
fn held_republish_process_restarts_use_only_existing_hold_and_keep_original_occupants() {
    for kind in ["regular", "tree", "symlink"] {
        for phase in ["new_stage", "new_synced"] {
            let pair = Pair::new(kind);
            pair.child("old_prepared");
            let service = OperationService::new(pair.source.open());
            let old = service.list(OperationId(0), 10).unwrap().remove(0);
            let old_name = active(&old).0.to_owned();
            let old_generation = active(&old).1;
            let old_seal = tree_seal(&pair, &old).map(|path| {
                assert_eq!(
                    identity(&path),
                    old.tree_retirement.as_ref().unwrap().identity
                );
                let saved = snapshot(&path);
                (path, saved)
            });
            let hold = old
                .mutation_progress
                .move_retirement
                .as_ref()
                .unwrap()
                .clone();
            let source = snapshot(&hold.path);
            let hold_parent = identity(hold.path.parent().unwrap());
            assert!(!present(&pair.input()));
            assert!(
                !old.mutation_progress
                    .move_hold_binding
                    .unwrap()
                    .deletion_started
            );
            pair.lose_destination(&old);
            let foreign = match (kind, phase) {
                ("regular", "new_stage") | ("tree", "new_synced") => "foreign-regular",
                ("tree", "new_stage") | ("symlink", "new_synced") => "foreign-directory",
                _ => "foreign-link",
            };
            fs::rename(pair.source.0.join(foreign), pair.input()).unwrap();
            assert_ne!(identity(&pair.input()), hold.identity);
            let original = snapshot(&pair.input());
            let approval = service
                .prepare_missing_held_transfer_restart(old.id)
                .unwrap()
                .unwrap();
            assert!(
                matches!(approval.action(),RecoveryAction::RestageHeldTransfer{from,to,hold:source}if from==&pair.input()&&to==&pair.output()&&source==&hold.path)
            );
            assert_eq!(service.get(old.id).unwrap(), Some(old.clone()));
            let blocker = service
                .lock()
                .unwrap()
                .acquire_mutation_lease(old.request_key, false)
                .unwrap();
            assert!(
                service
                    .prepare_missing_held_transfer_restart(old.id)
                    .unwrap()
                    .is_none()
            );
            assert!(service.apply_recovery(approval.clone()).is_err());
            if let Some((path, saved)) = &old_seal {
                assert_eq!(snapshot(path), *saved);
            }
            drop(blocker);
            drop(service);
            pair.child(phase);
            let service = OperationService::new(pair.source.open());
            let current = service.get(old.id).unwrap().unwrap();
            assert_eq!(current.id, old.id);
            assert_eq!(current.intent, old.intent);
            assert_eq!(current.request_key, old.request_key);
            assert_eq!(current.revision, old.revision);
            assert_eq!(current.restaging.as_ref().unwrap().attempts, 1);
            if let Some((path, _)) = &old_seal {
                assert!(
                    !present(path),
                    "the exact old seal must be reclaimed after the committed stage swap"
                );
                assert_eq!(superseded_seal_count(&service, old.id), 0);
            }
            assert_eq!(active(&current).1, old_generation + 1);
            assert_ne!(active(&current).0, old_name);
            let marker = current.held_restaging.as_ref().unwrap();
            assert!(!marker.bound);
            assert_eq!(marker.hold, hold);
            assert_eq!(marker.original_parent, identity(&pair.source.0));
            assert_eq!(marker.hold_parent, hold_parent);
            assert_eq!(marker.held.metadata.file, hold.identity);
            assert_eq!(marker.tree_manifest.is_some(), kind == "tree");
            assert_eq!(marker.content_sha256.is_some(), kind == "regular");
            assert_eq!(snapshot(&hold.path), source);
            assert_eq!(snapshot(&pair.input()), original);
            assert_eq!(synced(&current), phase == "new_synced");
            if phase == "new_stage" {
                assert!(!present(&pair.output()));
            } else {
                assert!(present(&pair.output()));
            }
            let history = service.lock().unwrap().restaging_history(old.id).unwrap();
            assert_eq!(history.len(), 1);
            assert_eq!(history[0].previous_wrapper, old_name);
            assert!(service.apply_recovery(approval).is_err());
            let resume = service.prepare_recovery(old.id).unwrap().unwrap();
            assert!(matches!(
                resume.action(),
                RecoveryAction::ResumeHeldRestaging { .. }
            ));
            let result = service.apply_recovery(resume.clone());
            assert!(success(&result), "{kind} {phase}: {result:?}");
            assert!(service.apply_recovery(resume).is_err());
            assert!(!present(&hold.path));
            assert_eq!(snapshot(&pair.input()), original);
            assert_eq!(service.list(OperationId(0), 10).unwrap().len(), 1);
            let done = service.get(old.id).unwrap().unwrap();
            assert_eq!(done.state, OperationState::Completed);
            assert!(done.held_restaging.as_ref().unwrap().bound);
            assert_eq!(
                service.lock().unwrap().restaging_history(old.id).unwrap(),
                history
            );
            assert_eq!(
                service
                    .history(old.id)
                    .unwrap()
                    .iter()
                    .filter(|entry| entry.state == OperationState::Committing)
                    .count(),
                1
            );
            if kind == "tree" {
                assert_eq!(
                    fs::read(pair.output().join("a-file")).unwrap(),
                    b"exact held tree payload"
                );
                assert_eq!(
                    identity(&pair.output().join("a-file")),
                    identity(&pair.output().join("b-alias"))
                );
                assert_eq!(
                    fs::read_link(pair.output().join("z-link"))
                        .unwrap()
                        .into_os_string(),
                    raw()
                );
            } else if kind == "symlink" {
                assert_eq!(
                    fs::read_link(pair.output()).unwrap().into_os_string(),
                    raw()
                );
            } else {
                assert_eq!(
                    fs::read(pair.output()).unwrap(),
                    b"exact held regular payload"
                );
            }
            pair.protected();
        }
    }
}
#[test]
fn held_republish_refuses_changed_sources_names_and_any_started_deletion() {
    for kind in ["regular", "tree", "symlink"] {
        for damage in [
            "original_same_inode",
            "holder_missing",
            "holder_rebound",
            "holder_mode",
            "item_rebound",
            "item_content",
            "holder_extra",
            "target_file",
            "target_directory",
            "oldstage_rebound",
            "oldstage_symlink",
            "delete_started",
            "partial_source",
        ] {
            let pair = Pair::new(kind);
            pair.child(if damage == "delete_started" {
                "old_delete_started"
            } else if damage == "partial_source" {
                "old_partial"
            } else {
                "old_prepared"
            });
            let service = OperationService::new(pair.source.open());
            let before = service.list(OperationId(0), 10).unwrap().remove(0);
            let hold = before
                .mutation_progress
                .move_retirement
                .as_ref()
                .unwrap()
                .clone();
            pair.lose_destination(&before);
            let old_seal = tree_seal(&pair, &before).map(|path| {
                let saved = snapshot(&path);
                (path, saved)
            });
            let approval = service
                .prepare_missing_held_transfer_restart(before.id)
                .unwrap();
            let parked = Fixture(pair.source.0.join("parked"));
            let wrapper = hold.path.parent().unwrap();
            let mut paths = vec![pair.target.0.clone(), wrapper.to_path_buf()];
            if !matches!(damage, "delete_started" | "partial_source") {
                assert!(approval.is_some(), "{kind}");
            }
            match damage {
                "original_same_inode" => {
                    fs::rename(&hold.path, pair.input()).unwrap();
                    paths.push(pair.input());
                }
                "holder_missing" | "holder_rebound" => {
                    fs::rename(wrapper, &parked.0).unwrap();
                    paths.retain(|path| path != wrapper);
                    paths.push(parked.0.clone());
                    if damage == "holder_rebound" {
                        fs::DirBuilder::new().mode(0o700).create(wrapper).unwrap();
                        fs::write(wrapper.join("foreign"), b"foreign hold wrapper").unwrap();
                        paths.push(wrapper.to_path_buf());
                    }
                }
                "holder_mode" => {
                    fs::set_permissions(wrapper, fs::Permissions::from_mode(0o755)).unwrap()
                }
                "item_rebound" => {
                    fs::rename(&hold.path, &parked.0).unwrap();
                    if kind == "symlink" {
                        symlink(raw(), &hold.path).unwrap();
                    } else {
                        fs::write(&hold.path, b"foreign item").unwrap();
                    }
                    paths.push(parked.0.clone());
                }
                "item_content" => {
                    if kind == "symlink" {
                        fs::rename(&hold.path, &parked.0).unwrap();
                        symlink("changed-held-target", &hold.path).unwrap();
                        paths.push(parked.0.clone());
                    } else {
                        let path = if kind == "tree" {
                            hold.path.join("a-file")
                        } else {
                            hold.path.clone()
                        };
                        let metadata = fs::metadata(&path).unwrap();
                        fs::write(&path, vec![0x52; metadata.len() as usize]).unwrap();
                        fs::File::options()
                            .write(true)
                            .open(path)
                            .unwrap()
                            .set_times(
                                fs::FileTimes::new().set_modified(metadata.modified().unwrap()),
                            )
                            .unwrap();
                    }
                }
                "holder_extra" => {
                    fs::write(wrapper.join("foreign"), b"unrecognized hold entry").unwrap()
                }
                "target_file" => fs::write(pair.output(), b"foreign target").unwrap(),
                "target_directory" => {
                    fs::create_dir(pair.output()).unwrap();
                    fs::write(pair.output().join("foreign"), b"foreign directory").unwrap();
                }
                "oldstage_rebound" => {
                    let path = pair.wrapper(&before);
                    fs::create_dir(&path).unwrap();
                    fs::write(path.join("foreign"), b"foreign old stage").unwrap();
                }
                "oldstage_symlink" => symlink("protected", pair.wrapper(&before)).unwrap(),
                "delete_started" | "partial_source" => {}
                _ => unreachable!(),
            }
            let expected: Vec<_> = paths
                .iter()
                .map(|path| (path.clone(), snapshot(path)))
                .collect();
            if let Some(approval) = approval {
                let result = service.apply_recovery(approval);
                assert!(!success(&result), "{kind} {damage}: {result:?}");
            }
            for (path, state) in expected {
                assert_eq!(snapshot(&path), state, "{kind} {damage} at {path:?}");
            }
            let after = service.get(before.id).unwrap().unwrap();
            assert_ne!(after.state, OperationState::Completed);
            assert!(after.held_restaging.is_none() && after.restaging.is_none());
            if let Some((path, saved)) = &old_seal {
                assert_eq!(snapshot(path), *saved);
            }
            assert!(
                service
                    .lock()
                    .unwrap()
                    .restaging_history(before.id)
                    .unwrap()
                    .is_empty()
            );
            pair.protected();
        }
    }
}

#[test]
fn unbound_held_republish_can_replace_a_second_lost_synced_destination() {
    for kind in ["regular", "tree", "symlink"] {
        let pair = Pair::new(kind);
        pair.child("old_prepared");
        let service = OperationService::new(pair.source.open());
        let old = service.list(OperationId(0), 10).unwrap().remove(0);
        let hold = old
            .mutation_progress
            .move_retirement
            .as_ref()
            .unwrap()
            .clone();
        let source = snapshot(&hold.path);
        let old_name = active(&old).0.to_owned();
        pair.lose_destination(&old);
        fs::rename(pair.source.0.join("foreign-regular"), pair.input()).unwrap();
        let original = snapshot(&pair.input());
        drop(service);
        pair.child("new_synced");
        let service = OperationService::new(pair.source.open());
        let first = service.get(old.id).unwrap().unwrap();
        let first_name = active(&first).0.to_owned();
        assert!(synced(&first));
        assert!(!first.held_restaging.as_ref().unwrap().bound);
        assert_eq!(first.restaging.as_ref().unwrap().attempts, 1);
        assert_eq!(snapshot(&hold.path), source);
        assert_eq!(snapshot(&pair.input()), original);
        let archive = service.lock().unwrap().restaging_history(old.id).unwrap();
        assert_eq!(archive.len(), 1);
        assert_eq!(archive[0].previous_wrapper, old_name);
        pair.lose_destination(&first);
        let approval = service
            .prepare_missing_held_transfer_restart(old.id)
            .unwrap()
            .unwrap();
        assert!(
            matches!(approval.action(),RecoveryAction::RestageHeldTransfer{hold:actual,..}if actual==&hold.path)
        );
        let result = service.apply_recovery(approval.clone());
        assert!(
            success(&result),
            "second held replacement {kind}: {result:?}"
        );
        assert!(service.apply_recovery(approval).is_err());
        let done = service.get(old.id).unwrap().unwrap();
        assert_eq!(done.state, OperationState::Completed);
        assert_eq!(done.id, old.id);
        assert_eq!(done.request_key, old.request_key);
        assert_eq!(done.restaging.as_ref().unwrap().attempts, 2);
        assert!(done.held_restaging.as_ref().unwrap().bound);
        assert_eq!(done.held_restaging.as_ref().unwrap().hold, hold);
        assert_eq!(snapshot(&pair.input()), original);
        assert!(!present(&hold.path));
        let history = service.lock().unwrap().restaging_history(old.id).unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0], archive[0]);
        assert_eq!(history[1].previous_wrapper, first_name);
        assert_eq!(history[1].old_generation, active(&first).1);
        assert_eq!(history[1].new_generation, active(&first).1 + 1);
        assert_ne!(active(&done).0, first_name);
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
        if kind == "tree" {
            assert_eq!(
                fs::read(pair.output().join("a-file")).unwrap(),
                b"exact held tree payload"
            );
            assert_eq!(
                identity(&pair.output().join("a-file")),
                identity(&pair.output().join("b-alias"))
            );
        } else if kind == "symlink" {
            assert_eq!(
                fs::read_link(pair.output()).unwrap().into_os_string(),
                raw()
            );
        } else {
            assert_eq!(
                fs::read(pair.output()).unwrap(),
                b"exact held regular payload"
            );
        }
        pair.protected();
    }
}

#[test]
fn held_tree_sidecar_cleanup_never_precedes_a_committed_new_stage() {
    let pair = Pair::new("tree");
    pair.child("old_prepared");
    let service = OperationService::new(pair.source.open());
    let old = service.list(OperationId(0), 10).unwrap().remove(0);
    let seal = tree_seal(&pair, &old).unwrap();
    let bytes = snapshot(&seal);
    let source = snapshot(&old.mutation_progress.move_retirement.as_ref().unwrap().path);
    pair.lose_destination(&old);
    service.lock().unwrap().connection.execute_batch("CREATE TRIGGER reject_held_stage_archive BEFORE INSERT ON restaging_attempt BEGIN SELECT RAISE(ABORT,'test rejects first fresh-stage transaction'); END;").unwrap();
    let approval = service
        .prepare_missing_held_transfer_restart(old.id)
        .unwrap()
        .unwrap();
    let result = service.apply_recovery(approval);
    assert!(!success(&result), "{result:?}");
    assert_eq!(snapshot(&seal), bytes);
    let unchanged = service.get(old.id).unwrap().unwrap();
    assert!(unchanged.restaging.is_none());
    assert_eq!(unchanged.tree_retirement, old.tree_retirement);
    assert_eq!(superseded_seal_count(&service, old.id), 0);
    assert!(
        service
            .lock()
            .unwrap()
            .restaging_history(old.id)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        snapshot(&old.mutation_progress.move_retirement.as_ref().unwrap().path),
        source
    );
    pair.protected();
}
#[test]
fn committed_held_tree_replacement_preserves_changed_or_foreign_sidecar_names() {
    for damage in ["changed", "foreign"] {
        let pair = Pair::new("tree");
        pair.child("old_prepared");
        let service = OperationService::new(pair.source.open());
        let old = service.list(OperationId(0), 10).unwrap().remove(0);
        let seal = tree_seal(&pair, &old).unwrap();
        let saved = fs::read(&seal).unwrap();
        let saved_id = identity(&seal);
        let parked = pair.source.0.join("parked-original-seal");
        pair.lose_destination(&old);
        let approval = service
            .prepare_missing_held_transfer_restart(old.id)
            .unwrap()
            .unwrap();
        let injected = std::cell::Cell::new(false);
        let committed = std::cell::Cell::new(false);
        let result =
            service.apply_recovery_with_progress(approval, &Cancellation::default(), &|event| {
                if event == jwm_file_core::CopyProgress::Preparing && !injected.get() {
                    if damage == "changed" {
                        let mut changed = saved.clone();
                        let index = changed.len() / 2;
                        changed[index] ^= 1;
                        fs::write(&seal, changed).unwrap();
                        assert_eq!(identity(&seal), saved_id);
                    } else {
                        fs::rename(&seal, &parked).unwrap();
                        fs::write(&seal, b"foreign file under an archived eligible name").unwrap();
                        fs::set_permissions(&seal, fs::Permissions::from_mode(0o600)).unwrap();
                        assert_ne!(identity(&seal), saved_id);
                    }
                    injected.set(true);
                }
                if event
                    == (jwm_file_core::CopyProgress::Staging {
                        completed: 0,
                        total: 0,
                    })
                    && service.get(old.id).unwrap().unwrap().restaging.is_some()
                {
                    committed.set(true);
                    assert!(present(&seal));
                }
            });
        assert!(injected.get());
        assert!(
            success(&result),
            "changed cleanup proof must not block republish: {result:?}"
        );
        assert_eq!(
            service.get(old.id).unwrap().unwrap().state,
            OperationState::Completed
        );
        assert_eq!(
            fs::read(pair.output().join("a-file")).unwrap(),
            b"exact held tree payload"
        );
        assert_eq!(
            identity(&pair.output().join("a-file")),
            identity(&pair.output().join("b-alias"))
        );
        assert!(!present(
            &old.mutation_progress.move_retirement.as_ref().unwrap().path
        ));
        assert!(
            committed.get(),
            "fresh-stage swap must commit before cleanup: {result:?}"
        );
        assert_eq!(
            service
                .lock()
                .unwrap()
                .restaging_history(old.id)
                .unwrap()
                .len(),
            1
        );
        if damage == "changed" {
            let mut changed = saved.clone();
            let index = changed.len() / 2;
            changed[index] ^= 1;
            assert_eq!(identity(&seal), saved_id);
            assert_eq!(fs::read(&seal).unwrap(), changed);
        } else {
            assert_eq!(
                fs::read(&seal).unwrap(),
                b"foreign file under an archived eligible name"
            );
            assert_eq!(identity(&parked), saved_id);
            assert_eq!(fs::read(&parked).unwrap(), saved);
        }
        assert_eq!(superseded_seal_count(&service, old.id), 1);
        let retained = snapshot(&seal);
        service
            .retain_terminal(crate::TerminalRetention { keep_recent: 0 })
            .unwrap();
        assert!(service.get(old.id).unwrap().is_none());
        assert_eq!(
            superseded_seal_count(&service, old.id),
            1,
            "changed cleanup proof must survive removal of the terminal operation"
        );
        assert_eq!(snapshot(&seal), retained);
        let parked_foreign = pair.source.0.join("parked-foreign-seal");
        let foreign_snapshot = if damage == "foreign" {
            fs::rename(&seal, &parked_foreign).unwrap();
            let snapshot = snapshot(&parked_foreign);
            fs::rename(&parked, &seal).unwrap();
            Some(snapshot)
        } else {
            fs::write(&seal, &saved).unwrap();
            None
        };
        assert_eq!(identity(&seal), saved_id);
        assert_eq!(fs::read(&seal).unwrap(), saved);
        service
            .retain_terminal(crate::TerminalRetention { keep_recent: 0 })
            .unwrap();
        assert_eq!(
            superseded_seal_count(&service, old.id),
            0,
            "an exact restored old seal must be drained even after its operation was pruned"
        );
        assert!(!present(&seal));
        if let Some(foreign) = foreign_snapshot {
            assert_eq!(snapshot(&parked_foreign), foreign);
        }
        pair.protected();
    }
}
