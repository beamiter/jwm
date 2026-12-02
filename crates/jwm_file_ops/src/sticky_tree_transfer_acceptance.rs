//! Actual resumable tree transfers into stable authoritative sticky directories.
use crate::{
    Destination, FileReference, MutationCheckpoint, MutationEffect, MutationExecution,
    NamespaceOutput, OperationId, OperationIntent, OperationKind, OperationService, OperationState,
    RecoveryApplied, tests::Fixture,
};
use jwm_file_core::{
    Cancellation, DirectoryHandle, FileIdentity, FolderMoveSource, MoveCheckpoint,
    TreeCopyCallbacks, copy_tree_resumable, move_folder_across_mounts_resumable_with_receipt,
    plan_tree_copy,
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
const CHILD: &str = "sticky_tree_transfer_acceptance::sticky_tree_transfer_process_child";
const ROOT: &str = "JWM_STICKY_TREE_ROOT";
const TARGET: &str = "JWM_STICKY_TREE_TARGET";
const CUT: &str = "JWM_STICKY_TREE_CUT";
fn identity(path: &Path) -> FileIdentity {
    let m = fs::symlink_metadata(path).unwrap();
    FileIdentity {
        device: m.dev(),
        inode: m.ino(),
    }
}
struct Pair {
    source: Fixture,
    target: Fixture,
}
impl Pair {
    fn new(mode: u32) -> Self {
        let source = Fixture::new();
        let target = Fixture(Path::new("/dev/shm").join(source.0.file_name().unwrap()));
        fs::DirBuilder::new().mode(0o700).create(&target.0).unwrap();
        let pair = Self { source, target };
        fs::create_dir(pair.shared()).unwrap();
        fs::set_permissions(pair.shared(), fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(fs::metadata(pair.shared()).unwrap().mode() & 0o7777, mode);
        assert_ne!(
            identity(&pair.source.0).device,
            identity(&pair.shared()).device
        );
        fs::DirBuilder::new()
            .mode(0o700)
            .create(pair.input())
            .unwrap();
        fs::write(
            pair.input().join("a-file"),
            b"sticky target grouped payload",
        )
        .unwrap();
        fs::hard_link(pair.input().join("a-file"), pair.input().join("b-alias")).unwrap();
        fs::hard_link(pair.input().join("a-file"), pair.external()).unwrap();
        fs::create_dir(pair.input().join("empty")).unwrap();
        symlink(
            OsString::from_vec(b"absent-\xff".to_vec()),
            pair.input().join("z-link"),
        )
        .unwrap();
        fs::write(pair.source.0.join("protected"), b"source sibling").unwrap();
        fs::write(pair.shared().join("protected"), b"sticky target sibling").unwrap();
        pair
    }
    fn writable_source(&self, directory: bool) {
        fs::set_permissions(self.input(), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(
            if directory {
                self.input().join("empty")
            } else {
                self.input().join("a-file")
            },
            fs::Permissions::from_mode(if directory { 0o777 } else { 0o666 }),
        )
        .unwrap();
    }
    fn input(&self) -> PathBuf {
        self.source.0.join("tree")
    }
    fn shared(&self) -> PathBuf {
        self.target.0.join("shared")
    }
    fn output(&self) -> PathBuf {
        self.shared().join("tree")
    }
    fn external(&self) -> PathBuf {
        self.source.0.join("external-source-alias")
    }
    fn child(&self, cut: &str) {
        self.child_to(cut, &self.shared());
    }
    fn child_to(&self, cut: &str, target: &Path) {
        let status = Command::new("/proc/self/exe")
            .args([CHILD, "--exact", "--ignored", "--nocapture"])
            .env(ROOT, &self.source.0)
            .env(TARGET, target)
            .env(CUT, cut)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(98), "missed {cut}");
    }
    fn protected(&self) {
        assert_eq!(
            fs::read(self.source.0.join("protected")).unwrap(),
            b"source sibling"
        );
        assert_eq!(
            fs::read(self.shared().join("protected")).unwrap(),
            b"sticky target sibling"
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
    fn walk(root: &Path, relative: &Path, out: &mut BTreeMap<PathBuf, Entry>) {
        let path = if relative.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(relative)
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
            relative.to_path_buf(),
            Entry {
                id: identity(&path),
                mode: m.mode(),
                links: m.nlink(),
                bytes,
            },
        );
        if m.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                walk(root, &relative.join(entry.unwrap().file_name()), out);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, Path::new(""), &mut out);
    out
}
#[test]
#[ignore = "internal subprocess for stable sticky destination transfer checkpoints"]
fn sticky_tree_transfer_process_child() {
    let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
    let target_path = PathBuf::from(std::env::var_os(TARGET).unwrap());
    let cut = std::env::var(CUT).unwrap();
    let parent = DirectoryHandle::open(&root).unwrap();
    let target = DirectoryHandle::open(&target_path).unwrap();
    let source = root.join("tree");
    let selected = identity(&source);
    let moving = cut.starts_with("move_");
    let plan = plan_tree_copy(&source, selected, &Cancellation::default()).unwrap();
    let service = OperationService::new(crate::OperationStore::open(&parent).unwrap());
    let intent = OperationIntent {
        kind: if moving {
            OperationKind::Move
        } else {
            OperationKind::CopyTree
        },
        sources: vec![FileReference {
            path: source,
            identity: selected,
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: target_path.clone(),
                identity: target.identity(),
            },
            name: Some("tree".into()),
        }),
    };
    let result=service.execute_mutation_reversible::<()>(service.issue_request_key().unwrap(),intent,"sticky directory transfer real process cut",|persist|{
        if moving {
            let checkpoint=|event:MoveCheckpoint| {
                let flipping=cut=="move_flip_gate"&&matches!(&event,MoveCheckpoint::TreeRetirementGate(gate)if gate.ordinal==0);
                let stop=match &event {
                    MoveCheckpoint::TreeStaging{stage,..}=>cut=="move_member"&&stage.completed==1&&stage.candidate.is_none(),
                    MoveCheckpoint::TreeDestinationSynced{..}=>cut=="move_destination",
                    MoveCheckpoint::TreeRetirementAck(receipt)=>cut=="move_retirement"&&receipt.ordinal==0,
                    _=>false,
                };
                crate::record_move_checkpoint(event,persist,|_|panic!("cross-device transfer cannot reverse"))?;
                if flipping {fs::set_permissions(&target_path,fs::Permissions::from_mode(0o777))?;}
                if stop {std::process::exit(98);}Ok(())
            };
            let value=move_folder_across_mounts_resumable_with_receipt(FolderMoveSource{parent:&parent,displayed_parent:&root,name:std::ffi::OsStr::new("tree"),identity:selected},&target,&target_path,&Cancellation::default(),&|_|{},&checkpoint);
            if cut.starts_with("move_unsafe")||cut=="move_flip_gate" {
                let receipt=value.unwrap();assert!(receipt.identity.is_none(),"unsafe destination retired source: {receipt:?}");
                return (MutationExecution{value:(),effect:MutationEffect::NeedsReview,detail:format!("{receipt:?}")},None,None);
            }
            panic!("move missed {cut}: {value:?}")
        } else {
            let checkpoint=|stage:&jwm_file_core::TreeCopyStageCheckpoint|{persist(MutationCheckpoint::TreeCopyStaging(stage.clone()))?;if cut=="copy_member"&&stage.completed==1&&stage.candidate.is_none(){std::process::exit(98);}Ok(())};
            let before_publish=|identity|{persist(MutationCheckpoint::PublicationCandidate(NamespaceOutput{name:"tree".into(),identity}))?;if cut=="copy_flip_publish"{fs::set_permissions(&target_path,fs::Permissions::from_mode(0o777))?;}Ok(())};
            let after_sync=|identity|persist(MutationCheckpoint::TreeCopySynced(identity));
            let value=copy_tree_resumable(&plan,&target,&target_path,std::ffi::OsStr::new("tree"),&Cancellation::default(),TreeCopyCallbacks{progress:&|_|{},checkpoint:&checkpoint,before_publish:&before_publish,after_sync:Some(&after_sync)});
            if cut.starts_with("copy_unsafe") {
                let receipt=value.unwrap();assert!(matches!(receipt.publication,jwm_file_core::TreeCopyPublication::Synced));
                return (MutationExecution{value:(),effect:MutationEffect::Completed,detail:"writable source tree copied to sticky target".into()},Some(NamespaceOutput{name:"tree".into(),identity:receipt.receipt.identity}),None);
            }
            if cut=="copy_flip_publish" {assert!(value.is_err());assert!(!target_path.join("tree").exists());return (MutationExecution{value:(),effect:MutationEffect::NeedsReview,detail:"publication policy changed at gate".into()},None,None);}
            panic!("copy missed cut: {value:?}")
        }
    });
    if cut.contains("unsafe") || cut.contains("flip") {
        assert!(result.unwrap().record_error.is_none());
        std::process::exit(98);
    }
    panic!("sticky admission failed: {result:?}")
}

fn success(result: &crate::Result<RecoveryApplied>) -> bool {
    matches!(
        result,
        Ok(RecoveryApplied::TreeCopyResumed | RecoveryApplied::FolderMoveResumed)
    )
}
#[test]
fn sticky_shared_destinations_resume_copies_and_moves_on_the_same_bound_route() {
    for mode in [0o1777, 0o3770] {
        for cut in ["copy_member", "move_member", "move_retirement"] {
            let pair = Pair::new(mode);
            let source_id = identity(&pair.external());
            let source = snapshot(&pair.input());
            let shared_id = identity(&pair.shared());
            pair.child(cut);
            let service = OperationService::new(pair.source.open());
            let before = service.list(OperationId(0), 10).unwrap().remove(0);
            let stage = &before.tree_copy.as_ref().unwrap().stage;
            let wrapper = pair.shared().join(&stage.wrapper_name);
            if wrapper.exists() {
                assert_eq!(identity(&wrapper), stage.wrapper_identity);
                let mode = fs::metadata(&wrapper).unwrap().mode() & 0o7777;
                assert!(matches!(mode, 0o700 | 0o2700));
            }
            let staged = if cut == "move_retirement" {
                pair.output()
            } else {
                wrapper.join("tree")
            };
            let root_id = identity(&staged);
            let member_id = identity(&staged.join("a-file"));
            let plan = if before.mutation_progress.move_retirement.is_some() {
                service
                    .prepare_held_move_recovery(before.id)
                    .unwrap()
                    .unwrap()
            } else {
                service.prepare_recovery(before.id).unwrap().unwrap()
            };
            let result = service.apply_recovery(plan.clone());
            assert!(success(&result), "{mode:o} {cut}: {result:?}");
            assert!(service.apply_recovery(plan).is_err());
            assert_eq!(identity(&pair.shared()), shared_id);
            assert_eq!(fs::metadata(pair.shared()).unwrap().mode() & 0o7777, mode);
            assert_eq!(identity(&pair.output()), root_id);
            assert_eq!(identity(&pair.output().join("a-file")), member_id);
            assert_eq!(identity(&pair.output().join("b-alias")), member_id);
            assert_eq!(
                fs::metadata(pair.output().join("a-file")).unwrap().nlink(),
                2
            );
            assert_eq!(
                fs::read(pair.output().join("a-file")).unwrap(),
                b"sticky target grouped payload"
            );
            assert_eq!(
                fs::read_link(pair.output().join("z-link")).unwrap(),
                PathBuf::from(OsString::from_vec(b"absent-\xff".to_vec()))
            );
            assert_eq!(
                fs::read_dir(pair.output().join("empty")).unwrap().count(),
                0
            );
            assert_eq!(identity(&pair.external()), source_id);
            assert_eq!(
                fs::read(pair.external()).unwrap(),
                b"sticky target grouped payload"
            );
            if cut.starts_with("copy_") {
                assert_eq!(snapshot(&pair.input()), source);
                assert_eq!(fs::metadata(pair.external()).unwrap().nlink(), 3);
            } else {
                assert!(!pair.input().exists());
                assert_eq!(fs::metadata(pair.external()).unwrap().nlink(), 1);
            }
            assert_eq!(
                service.get(before.id).unwrap().unwrap().state,
                OperationState::Completed
            );
            assert_eq!(service.list(OperationId(0), 10).unwrap().len(), 1);
            pair.protected();
        }
    }
}
#[test]
fn sticky_stage_recovery_refuses_unsafe_parent_drift_and_preserves_foreign_entries() {
    for cut in ["copy_member", "move_member"] {
        for damage in [
            "nonsticky",
            "parent_rebound",
            "target_conflict",
            "wrapper_rebound",
            "wrapper_foreign",
        ] {
            let pair = Pair::new(0o1777);
            pair.child(cut);
            let service = OperationService::new(pair.source.open());
            let before = service.list(OperationId(0), 10).unwrap().remove(0);
            let plan = service.prepare_recovery(before.id).unwrap().unwrap();
            let wrapper = pair
                .shared()
                .join(&before.tree_copy.as_ref().unwrap().stage.wrapper_name);
            let parked = Fixture(pair.target.0.join("parked"));
            let mut paths = vec![pair.shared(), pair.input(), pair.external()];
            match damage {
                "nonsticky" => {
                    fs::set_permissions(pair.shared(), fs::Permissions::from_mode(0o777)).unwrap()
                }
                "parent_rebound" => {
                    fs::rename(pair.shared(), &parked.0).unwrap();
                    fs::create_dir(pair.shared()).unwrap();
                    fs::set_permissions(pair.shared(), fs::Permissions::from_mode(0o1777)).unwrap();
                    fs::write(pair.shared().join("protected"), b"sticky target sibling").unwrap();
                    fs::write(pair.shared().join("foreign"), b"foreign shared directory").unwrap();
                    paths.push(parked.0.clone());
                }
                "target_conflict" => {
                    fs::create_dir(pair.output()).unwrap();
                    fs::write(
                        pair.output().join("foreign"),
                        b"foreign literal destination",
                    )
                    .unwrap();
                }
                "wrapper_rebound" => {
                    fs::rename(&wrapper, &parked.0).unwrap();
                    fs::DirBuilder::new().mode(0o700).create(&wrapper).unwrap();
                    fs::write(wrapper.join("foreign"), b"foreign wrapper").unwrap();
                    paths.push(parked.0.clone());
                }
                "wrapper_foreign" => {
                    fs::write(wrapper.join("foreign"), b"foreign stage member").unwrap()
                }
                _ => unreachable!(),
            }
            let expected: Vec<_> = paths
                .iter()
                .map(|path| (path.clone(), snapshot(path)))
                .collect();
            let result = service.apply_recovery(plan);
            assert!(!success(&result), "{cut} {damage}: {result:?}");
            for (path, state) in expected {
                assert_eq!(snapshot(&path), state, "{cut} {damage} at {path:?}");
            }
            assert_ne!(
                service.get(before.id).unwrap().unwrap().state,
                OperationState::Completed
            );
            pair.protected();
        }
    }
}

fn retained_source(pair: &Pair, record: &crate::OperationRecord) -> PathBuf {
    if pair.input().exists() {
        pair.input()
    } else {
        record
            .mutation_progress
            .move_retirement
            .as_ref()
            .unwrap()
            .path
            .clone()
    }
}
#[test]
fn sticky_policy_is_rechecked_for_synced_destinations_and_retirement() {
    for cut in ["move_destination", "move_retirement"] {
        for rebound in [false, true] {
            let pair = Pair::new(0o1777);
            pair.child(cut);
            let service = OperationService::new(pair.source.open());
            let before = service.list(OperationId(0), 10).unwrap().remove(0);
            let source = retained_source(&pair, &before);
            let approval = if before.mutation_progress.move_retirement.is_some() {
                service
                    .prepare_held_move_recovery(before.id)
                    .unwrap()
                    .unwrap()
            } else {
                service.prepare_recovery(before.id).unwrap().unwrap()
            };
            let parked = Fixture(pair.target.0.join("parked-late-target"));
            if rebound {
                fs::rename(pair.shared(), &parked.0).unwrap();
                fs::create_dir(pair.shared()).unwrap();
                fs::set_permissions(pair.shared(), fs::Permissions::from_mode(0o1777)).unwrap();
                fs::write(pair.shared().join("foreign"), b"foreign late target").unwrap();
            } else {
                fs::set_permissions(pair.shared(), fs::Permissions::from_mode(0o777)).unwrap();
            }
            let source_before = snapshot(&source);
            let external = snapshot(&pair.external());
            let observed_target = if rebound {
                parked.0.clone()
            } else {
                pair.shared()
            };
            let target = snapshot(&observed_target);
            assert!(
                !success(&service.apply_recovery(approval)),
                "{cut} rebound={rebound}"
            );
            assert_eq!(snapshot(&source), source_before);
            assert_eq!(snapshot(&pair.external()), external);
            assert_eq!(snapshot(&observed_target), target);
            assert_ne!(
                service.get(before.id).unwrap().unwrap().state,
                OperationState::Completed
            );
            if !rebound {
                fs::set_permissions(pair.shared(), fs::Permissions::from_mode(0o1777)).unwrap();
                let current = service.get(before.id).unwrap().unwrap();
                let fresh = if current.mutation_progress.move_retirement.is_some() {
                    service
                        .prepare_held_move_recovery(before.id)
                        .unwrap()
                        .unwrap()
                } else {
                    service.prepare_recovery(before.id).unwrap().unwrap()
                };
                assert!(success(&service.apply_recovery(fresh)));
            }
        }
    }
}
#[test]
fn late_callback_policy_downgrade_never_publishes_or_unlinks() {
    for cut in ["copy_flip_publish", "move_flip_gate"] {
        let pair = Pair::new(0o1777);
        let original = snapshot(&pair.input());
        pair.child(cut);
        let service = OperationService::new(pair.source.open());
        let record = service.list(OperationId(0), 10).unwrap().remove(0);
        assert_eq!(snapshot(&retained_source(&pair, &record)), original);
        assert_ne!(record.state, OperationState::Completed);
        if cut == "copy_flip_publish" {
            assert!(!pair.output().exists());
        } else {
            assert!(fs::symlink_metadata(retained_source(&pair, &record).join("z-link")).is_ok());
        }
        fs::set_permissions(pair.shared(), fs::Permissions::from_mode(0o1777)).unwrap();
        pair.protected();
    }
}
#[test]
fn sticky_copy_preserves_writable_members_while_move_keeps_its_source() {
    for directory in [false, true] {
        for moving in [false, true] {
            let pair = Pair::new(0o1777);
            pair.writable_source(directory);
            let original = snapshot(&pair.input());
            let cut = match (moving, directory) {
                (false, false) => "copy_unsafe_file",
                (false, true) => "copy_unsafe_dir",
                (true, false) => "move_unsafe_file",
                (true, true) => "move_unsafe_dir",
            };
            pair.child(cut);
            let service = OperationService::new(pair.source.open());
            let record = service.list(OperationId(0), 10).unwrap().remove(0);
            assert_eq!(snapshot(&retained_source(&pair, &record)), original);
            if moving {
                assert_ne!(record.state, OperationState::Completed);
                assert!(!record.move_tree.unwrap().source_retired);
                assert!(
                    record
                        .mutation_progress
                        .move_hold_binding
                        .is_none_or(|hold| !hold.deletion_started)
                );
            } else {
                assert_eq!(record.state, OperationState::Completed);
            }
            assert_eq!(
                fs::metadata(if directory {
                    pair.output().join("empty")
                } else {
                    pair.output().join("a-file")
                })
                .unwrap()
                .mode()
                    & 0o777,
                if directory { 0o777 } else { 0o666 }
            );
            pair.protected();
        }
        let pair = Pair::new(0o700);
        pair.writable_source(directory);
        let original = snapshot(&pair.input());
        pair.child("move_destination");
        let service = OperationService::new(pair.source.open());
        let record = service.list(OperationId(0), 10).unwrap().remove(0);
        fs::set_permissions(pair.shared(), fs::Permissions::from_mode(0o1777)).unwrap();
        let target = snapshot(&pair.output());
        let approval = service.prepare_recovery(record.id).unwrap().unwrap();
        assert!(!success(&service.apply_recovery(approval)));
        let stopped = service.get(record.id).unwrap().unwrap();
        assert_eq!(snapshot(&retained_source(&pair, &stopped)), original);
        assert!(
            stopped
                .mutation_progress
                .move_hold_binding
                .is_none_or(|hold| !hold.deletion_started)
        );
        assert_ne!(stopped.state, OperationState::Completed);
        assert_eq!(snapshot(&pair.output()), target);
        pair.protected();
    }
}

#[test]
#[ignore = "requires an explicit disposable root-owned sticky fixture and ordinary worker UID"]
fn root_owned_sticky_copy_resumes_with_an_ordinary_worker() {
    let destination = PathBuf::from(
        std::env::var_os("JWM_FILES_STICKY_FIXTURE")
            .expect("provide a disposable root-owned sticky directory"),
    );
    assert!(destination.is_absolute());
    let metadata = fs::symlink_metadata(&destination).unwrap();
    assert!(metadata.is_dir());
    assert_eq!(metadata.uid(), 0);
    assert_eq!(metadata.mode() & 0o7777, 0o1777);
    assert_eq!(
        fs::read_dir(&destination).unwrap().count(),
        0,
        "use an empty disposable fixture"
    );
    let pair = Pair::new(0o1777);
    assert_ne!(
        fs::metadata(&pair.source.0).unwrap().uid(),
        0,
        "run this test as an ordinary worker UID"
    );
    let original = snapshot(&pair.input());
    pair.child_to("copy_member", &destination);
    let service = OperationService::new(pair.source.open());
    let before = service.list(OperationId(0), 10).unwrap().remove(0);
    let stage = &before.tree_copy.as_ref().unwrap().stage;
    let wrapper = destination.join(&stage.wrapper_name);
    assert_eq!(identity(&wrapper), stage.wrapper_identity);
    assert_eq!(
        fs::metadata(&wrapper).unwrap().uid(),
        fs::metadata(&pair.source.0).unwrap().uid()
    );
    assert_eq!(fs::metadata(&wrapper).unwrap().mode() & 0o777, 0o700);
    let plan = service.prepare_recovery(before.id).unwrap().unwrap();
    assert!(success(&service.apply_recovery(plan.clone())));
    assert!(service.apply_recovery(plan).is_err());
    let output = destination.join("tree");
    assert_eq!(identity(&output), stage.tree_identity);
    assert_eq!(
        identity(&output.join("a-file")),
        identity(&output.join("b-alias"))
    );
    assert_eq!(fs::metadata(output.join("a-file")).unwrap().nlink(), 2);
    assert_eq!(
        fs::read(output.join("a-file")).unwrap(),
        b"sticky target grouped payload"
    );
    assert_eq!(snapshot(&pair.input()), original);
    assert_eq!(fs::metadata(&destination).unwrap().uid(), 0);
    assert_eq!(fs::metadata(&destination).unwrap().mode() & 0o7777, 0o1777);
    fs::remove_dir_all(&output).unwrap();
    if wrapper.exists() {
        assert_eq!(identity(&wrapper), stage.wrapper_identity);
        fs::remove_dir(&wrapper).unwrap();
    }
}
