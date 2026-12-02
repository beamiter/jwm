//! Restart with an exact published output after verified staging cleanup.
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
        fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink},
    },
    path::{Path, PathBuf},
    process::Command,
};
const CHILD: &str = "published_stage_loss_acceptance::published_stage_loss_process_child";
const ROOT: &str = "JWM_PUBLISHED_STAGE_LOSS_ROOT";
const TARGET: &str = "JWM_PUBLISHED_STAGE_LOSS_TARGET";
const KIND: &str = "JWM_PUBLISHED_STAGE_LOSS_KIND";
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
        self.child_cut("published");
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
    fn child_cut(&self, cut: &str) {
        let status = Command::new("/proc/self/exe")
            .args([CHILD, "--exact", "--ignored", "--nocapture"])
            .env(ROOT, &self.source.0)
            .env(TARGET, &self.target.0)
            .env(KIND, self.kind)
            .env("JWM_STAGE_LOSS_CUT", cut)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(99), "missed {} {cut}", self.kind);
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
        Ok(RecoveryApplied::TreeCopyPublicationContinued
            | RecoveryApplied::FolderMoveResumed
            | RecoveryApplied::SymlinkMoveResumed
            | RecoveryApplied::CopyPublicationContinued
            | RecoveryApplied::RegularMoveResumed)
    )
}
#[test]
#[ignore = "internal subprocess after actual directory/link publication before its receipt"]
fn published_stage_loss_process_child() {
    let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
    let target_path = PathBuf::from(std::env::var_os(TARGET).unwrap());
    let kind = std::env::var(KIND).unwrap();
    let no_gate = std::env::var("JWM_STAGE_LOSS_CUT").unwrap() == "no_gate";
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
fn service(pair: &Pair) -> OperationService {
    let store = pair.source.open();
    store
        .connection
        .execute_batch("DROP TRIGGER IF EXISTS stop_stage_loss_copy")
        .unwrap();
    OperationService::new(store)
}

#[test]
fn missing_bound_wrapper_revalidates_exact_published_tree_or_link_before_completion() {
    for kind in ["copy", "move", "symlink", "regular_copy", "regular_move"] {
        let pair = Pair::new(kind);
        let source = snapshot(&pair.input());
        pair.child();
        let service = service(&pair);
        let before = service.list(OperationId(0), 10).unwrap().remove(0);
        assert_eq!(before.state, OperationState::Committing);
        let target = snapshot(&pair.output());
        pair.cleanup_empty_stage(&before);
        assert!(!pair.wrapper(&before).exists());
        let approval = service.prepare_recovery(before.id).unwrap().unwrap();
        let result = service.apply_recovery(approval.clone());
        assert!(success(&result), "{kind}: {result:?}");
        assert!(service.apply_recovery(approval).is_err());
        assert_eq!(snapshot(&pair.output()), target);
        assert!(!pair.wrapper(&before).exists());
        if kind == "copy" || kind == "regular_copy" {
            assert_eq!(snapshot(&pair.input()), source);
        } else {
            assert!(!present(&pair.input()));
        }
        assert_eq!(
            service.get(before.id).unwrap().unwrap().state,
            OperationState::Completed
        );
        assert_eq!(service.list(OperationId(0), 10).unwrap().len(), 1);
        pair.protected();
    }
}
#[test]
fn published_wrapper_loss_never_accepts_wrong_target_source_or_protection() {
    for kind in ["copy", "move", "symlink", "regular_move"] {
        for damage in [
            "target_missing",
            "target_rebound",
            "target_content",
            "target_mode",
            "source_rebound",
            "source_content",
            "wrapper_rebound",
            "wrapper_nonempty",
            "wrapper_mode",
            "parent_nonsticky",
        ] {
            let pair = Pair::new(kind);
            pair.child();
            let service = service(&pair);
            let before = service.list(OperationId(0), 10).unwrap().remove(0);
            let wrapper = pair.wrapper(&before);
            let approval = service.prepare_recovery(before.id).unwrap().unwrap();
            if !matches!(damage, "wrapper_nonempty" | "wrapper_mode") {
                pair.cleanup_empty_stage(&before);
            }
            let parked_source = pair.source.0.join("parked-source");
            let parked_target = pair.target.0.join("parked-target");
            let mut paths = vec![pair.input(), pair.output()];
            let mut absent = vec![];
            match damage {
                "target_missing" => {
                    fs::rename(pair.output(), &parked_target).unwrap();
                    paths.retain(|path| *path != pair.output());
                    paths.push(parked_target.clone());
                    absent.push(pair.output());
                }
                "target_rebound" => {
                    fs::rename(pair.output(), &parked_target).unwrap();
                    if kind == "symlink" {
                        symlink(raw(), pair.output()).unwrap();
                    } else {
                        fs::create_dir(pair.output()).unwrap();
                        fs::write(pair.output().join("foreign"), b"foreign output").unwrap();
                    }
                    paths.push(parked_target.clone());
                }
                "target_content" => {
                    if kind == "symlink" {
                        fs::rename(pair.output(), &parked_target).unwrap();
                        symlink("changed-link-target", pair.output()).unwrap();
                        paths.push(parked_target.clone());
                    } else {
                        let path = if kind == "regular_move" {
                            pair.output()
                        } else {
                            pair.output().join("a-file")
                        };
                        let modified = fs::metadata(&path).unwrap().modified().unwrap();
                        fs::write(
                            &path,
                            vec![0x52; fs::metadata(&path).unwrap().len() as usize],
                        )
                        .unwrap();
                        fs::File::options()
                            .write(true)
                            .open(path)
                            .unwrap()
                            .set_times(fs::FileTimes::new().set_modified(modified))
                            .unwrap();
                    }
                }
                "target_mode" => {
                    if kind == "symlink" {
                        fs::rename(pair.output(), &parked_target).unwrap();
                        fs::write(pair.output(), raw().as_bytes()).unwrap();
                        paths.push(parked_target.clone());
                    } else {
                        fs::set_permissions(
                            pair.output(),
                            fs::Permissions::from_mode(if kind == "regular_move" {
                                0o666
                            } else {
                                0o777
                            }),
                        )
                        .unwrap();
                    }
                }
                "source_rebound" => {
                    fs::rename(pair.input(), &parked_source).unwrap();
                    if kind == "symlink" {
                        symlink(raw(), pair.input()).unwrap();
                    } else {
                        fs::create_dir(pair.input()).unwrap();
                        fs::write(pair.input().join("foreign"), b"foreign source").unwrap();
                    }
                    paths.push(parked_source.clone());
                }
                "source_content" => {
                    if kind == "symlink" {
                        fs::rename(pair.input(), &parked_source).unwrap();
                        symlink("changed-source-link", pair.input()).unwrap();
                        paths.push(parked_source.clone());
                    } else {
                        let path = if kind == "regular_move" {
                            pair.input()
                        } else {
                            pair.input().join("a-file")
                        };
                        fs::write(
                            &path,
                            vec![0x53; fs::metadata(&path).unwrap().len() as usize],
                        )
                        .unwrap();
                    }
                }
                "wrapper_rebound" => {
                    fs::DirBuilder::new().mode(0o700).create(&wrapper).unwrap();
                    fs::write(wrapper.join("foreign"), b"foreign replacement wrapper").unwrap();
                    paths.push(wrapper.clone());
                }
                "wrapper_nonempty" => {
                    fs::write(wrapper.join("foreign"), b"foreign same wrapper entry").unwrap();
                    paths.push(wrapper.clone());
                }
                "wrapper_mode" => {
                    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
                    paths.push(wrapper.clone());
                }
                "parent_nonsticky" => {
                    fs::set_permissions(&pair.target.0, fs::Permissions::from_mode(0o777)).unwrap()
                }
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
            for path in absent {
                assert!(!present(&path));
            }
            assert_ne!(
                service.get(before.id).unwrap().unwrap().state,
                OperationState::Completed
            );
            pair.protected();
        }
    }
}

#[test]
fn exact_manually_promoted_stage_without_publication_gate_never_completes() {
    for kind in ["copy", "move", "symlink", "regular_copy", "regular_move"] {
        let pair = Pair::new(kind);
        let source = snapshot(&pair.input());
        pair.child_cut("no_gate");
        let service = service(&pair);
        let before = service.list(OperationId(0), 10).unwrap().remove(0);
        assert!(before.mutation_progress.publication_candidate.is_none());
        let wrapper = pair.wrapper(&before);
        let payload = wrapper.join(if kind == "copy" || kind == "move" {
            "tree"
        } else {
            "payload"
        });
        if kind.starts_with("regular_") {
            let metadata = fs::metadata(pair.input()).unwrap();
            fs::set_permissions(
                &payload,
                fs::Permissions::from_mode(metadata.mode() & 0o777),
            )
            .unwrap();
            fs::File::options()
                .write(true)
                .open(&payload)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(metadata.modified().unwrap()))
                .unwrap();
        }
        fs::rename(payload, pair.output()).unwrap();
        pair.cleanup_empty_stage(&before);
        let target = snapshot(&pair.output());
        if let Some(plan) = service.prepare_recovery(before.id).unwrap() {
            let result = service.apply_recovery(plan);
            assert!(
                !success(&result),
                "{kind} accepted unadmitted publication: {result:?}"
            );
        }
        let stopped = service.get(before.id).unwrap().unwrap();
        assert_ne!(stopped.state, OperationState::Completed);
        assert!(stopped.namespace_output.is_none());
        assert_eq!(snapshot(&pair.input()), source);
        assert_eq!(snapshot(&pair.output()), target);
        assert!(!pair.wrapper(&before).exists());
        if let Some(proof) = stopped.move_symlink {
            assert!(proof.destination.is_none() && !proof.source_retired);
        }
        if let Some(proof) = stopped.move_tree {
            assert!(!proof.source_retired);
        }
        if let Some(proof) = stopped.move_regular {
            assert!(proof.destination.is_none() && !proof.source_retired);
        }
        pair.protected();
    }
}

#[test]
fn missing_wrapper_regular_move_keeps_source_when_exact_output_becomes_exposed() {
    let pair = Pair::new("regular_move");
    fs::set_permissions(pair.input(), fs::Permissions::from_mode(0o666)).unwrap();
    let source = snapshot(&pair.input());
    pair.child();
    let service = service(&pair);
    let before = service.list(OperationId(0), 10).unwrap().remove(0);
    pair.cleanup_empty_stage(&before);
    fs::set_permissions(&pair.target.0, fs::Permissions::from_mode(0o1777)).unwrap();
    let output = snapshot(&pair.output());
    assert_eq!(fs::metadata(pair.output()).unwrap().mode() & 0o777, 0o666);
    let approval = service.prepare_recovery(before.id).unwrap().unwrap();
    let result = service.apply_recovery(approval);
    assert!(
        !success(&result),
        "exposed output cannot authorize source retirement: {result:?}"
    );
    let stopped = service.get(before.id).unwrap().unwrap();
    let retained = if present(&pair.input()) {
        pair.input()
    } else {
        stopped
            .mutation_progress
            .move_retirement
            .as_ref()
            .unwrap()
            .path
            .clone()
    };
    assert_eq!(snapshot(&retained), source);
    assert_eq!(snapshot(&pair.output()), output);
    assert_ne!(stopped.state, OperationState::Completed);
    assert!(!stopped.move_regular.unwrap().source_retired);
    assert!(
        stopped
            .mutation_progress
            .move_hold_binding
            .is_none_or(|binding| !binding.deletion_started)
    );
    pair.protected();
}
