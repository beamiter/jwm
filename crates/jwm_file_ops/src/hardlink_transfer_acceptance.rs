//! Real restart acceptance for tree hardlink groups and partial source retirement.
use crate::{
    Destination, FileReference, MutationCheckpoint, NamespaceOutput, OperationId, OperationIntent,
    OperationKind, OperationService, OperationState, RecoveryApplied, tests::Fixture,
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
const CHILD: &str = "hardlink_transfer_acceptance::hardlink_transfer_process_child";
const ROOT: &str = "JWM_HARDLINK_TRANSFER_ROOT";
const TARGET: &str = "JWM_HARDLINK_TRANSFER_TARGET";
const CUT: &str = "JWM_HARDLINK_TRANSFER_CUT";
fn identity(path: &Path) -> FileIdentity {
    let m = fs::symlink_metadata(path).unwrap();
    FileIdentity {
        device: m.dev(),
        inode: m.ino(),
    }
}
const PAYLOAD: &[u8] = b"one inode shared by the selected tree members";
const ALIASES: [&str; 3] = ["a-file", "b-dir/group-alias", "z-last"];
struct Pair {
    source: Fixture,
    target: Fixture,
}
impl Pair {
    fn new() -> Self {
        Self::with_base(Path::new("/dev/shm"))
    }
    fn with_base(base: &Path) -> Self {
        let source = Fixture::new();
        let target = Fixture(base.join(source.0.file_name().unwrap()));
        fs::DirBuilder::new().mode(0o700).create(&target.0).unwrap();
        assert_ne!(identity(&source.0).device, identity(&target.0).device);
        let pair = Self { source, target };
        for path in [
            pair.input(),
            pair.input().join("b-dir"),
            pair.input().join("empty"),
        ] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        fs::write(pair.input().join(ALIASES[0]), PAYLOAD).unwrap();
        fs::set_permissions(
            pair.input().join(ALIASES[0]),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        for alias in &ALIASES[1..] {
            fs::hard_link(pair.input().join(ALIASES[0]), pair.input().join(alias)).unwrap();
        }
        fs::hard_link(pair.input().join(ALIASES[0]), pair.external()).unwrap();
        fs::write(
            pair.input()
                .join(OsString::from_vec(b"c-raw-\x80".to_vec())),
            b"independent native member",
        )
        .unwrap();
        symlink(
            OsString::from_vec(b"b-dir/group-alias-\xff".to_vec()),
            pair.input().join("m-link"),
        )
        .unwrap();
        fs::write(pair.source.0.join("protected"), b"source sibling").unwrap();
        fs::write(pair.target.0.join("protected"), b"target sibling").unwrap();
        pair
    }
    fn input(&self) -> PathBuf {
        self.source.0.join("tree")
    }
    fn output(&self) -> PathBuf {
        self.target.0.join("tree")
    }
    fn external(&self) -> PathBuf {
        self.source.0.join("external-source-alias")
    }
    fn child(&self, cut: &str) {
        let status = Command::new("/proc/self/exe")
            .args([CHILD, "--exact", "--ignored", "--nocapture"])
            .env(ROOT, &self.source.0)
            .env(TARGET, &self.target.0)
            .env(CUT, cut)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(97), "missed {cut}");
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
}
fn assert_group(root: &Path, links: u64) -> FileIdentity {
    let expected = identity(&root.join(ALIASES[0]));
    for alias in ALIASES {
        let path = root.join(alias);
        assert!(fs::symlink_metadata(&path).unwrap().is_file());
        assert_eq!(identity(&path), expected, "{alias}");
        assert_eq!(fs::metadata(&path).unwrap().nlink(), links, "{alias}");
        assert_eq!(fs::read(path).unwrap(), PAYLOAD);
    }
    expected
}
fn assert_external(pair: &Pair, id: FileIdentity, links: u64) {
    assert_eq!(identity(&pair.external()), id);
    assert_eq!(fs::metadata(pair.external()).unwrap().nlink(), links);
    assert_eq!(fs::read(pair.external()).unwrap(), PAYLOAD);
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
#[ignore = "internal subprocess for hardlink alias publication and source unlink cuts"]
fn hardlink_transfer_process_child() {
    let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
    let target_path = PathBuf::from(std::env::var_os(TARGET).unwrap());
    let cut = std::env::var(CUT).unwrap();
    let parent = DirectoryHandle::open(&root).unwrap();
    let target = DirectoryHandle::open(&target_path).unwrap();
    let source = root.join("tree");
    let selected = identity(&source);
    let plan = plan_tree_copy(&source, selected, &Cancellation::default()).unwrap();
    let service = OperationService::new(crate::OperationStore::open(&parent).unwrap());
    let moving = cut.starts_with("move_");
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
    let result = service.execute_mutation_reversible::<()>(
        service.issue_request_key().unwrap(),
        intent,
        "hardlink transfer real process cut",
        |persist| {
            if moving {
                let checkpoint = |event: MoveCheckpoint| {
                    let stop = match &event {
                        MoveCheckpoint::TreeRetirementGate(gate) => {
                            cut == "move_gate" && gate.ordinal == 0
                        }
                        MoveCheckpoint::TreeRetirementUnlinked(index) => {
                            cut == "move_unlinked" && *index == 0
                        }
                        MoveCheckpoint::TreeRetirementSynced(index) => {
                            cut == "move_synced" && *index == 0
                        }
                        MoveCheckpoint::TreeRetirementAck(receipt) => {
                            cut == "move_ack" && receipt.ordinal == 0
                        }
                        _ => false,
                    };
                    crate::record_move_checkpoint(event, persist, |_| {
                        panic!("cross-device directory cannot reverse")
                    })?;
                    if stop {
                        std::process::exit(97);
                    }
                    Ok(())
                };
                let value = move_folder_across_mounts_resumable_with_receipt(
                    FolderMoveSource {
                        parent: &parent,
                        displayed_parent: &root,
                        name: std::ffi::OsStr::new("tree"),
                        identity: selected,
                    },
                    &target,
                    &target_path,
                    &Cancellation::default(),
                    &|_| {},
                    &checkpoint,
                );
                panic!("move missed {cut}: {value:?}")
            } else {
                let group = plan
                    .entries
                    .iter()
                    .find(|entry| entry.relative == Path::new(ALIASES[0]))
                    .unwrap()
                    .identity;
                let alias = plan
                    .entries
                    .iter()
                    .enumerate()
                    .find(|(index, entry)| *index > 0 && entry.identity == group)
                    .unwrap()
                    .0 as u32;
                let checkpoint = |stage: &jwm_file_core::TreeCopyStageCheckpoint| {
                    persist(MutationCheckpoint::TreeCopyStaging(stage.clone()))?;
                    if (cut == "copy_alias_gate"
                        && stage.completed == alias
                        && stage.candidate.is_some())
                        || (cut == "copy_alias_ack"
                            && stage.completed == alias + 1
                            && stage.candidate.is_none())
                    {
                        std::process::exit(97);
                    }
                    Ok(())
                };
                let before_publish = |id| {
                    persist(MutationCheckpoint::PublicationCandidate(NamespaceOutput {
                        name: "tree".into(),
                        identity: id,
                    }))?;
                    if cut == "copy_root_gate" {
                        std::process::exit(97);
                    }
                    Ok(())
                };
                let after_sync = |id| {
                    if cut == "copy_published" {
                        std::process::exit(97);
                    }
                    persist(MutationCheckpoint::TreeCopySynced(id))
                };
                let value = copy_tree_resumable(
                    &plan,
                    &target,
                    &target_path,
                    std::ffi::OsStr::new("tree"),
                    &Cancellation::default(),
                    TreeCopyCallbacks {
                        progress: &|_| {},
                        checkpoint: &checkpoint,
                        before_publish: &before_publish,
                        after_sync: Some(&after_sync),
                    },
                );
                panic!("copy missed {cut}: {value:?}")
            }
        },
    );
    panic!("hardlink transfer admission failed: {result:?}")
}
#[test]
fn directory_copy_process_cuts_preserve_one_target_inode_for_each_source_group() {
    for cut in [
        "copy_alias_gate",
        "copy_alias_ack",
        "copy_root_gate",
        "copy_published",
    ] {
        let pair = Pair::new();
        let original = assert_group(&pair.input(), 4);
        pair.child(cut);
        let service = OperationService::new(pair.source.open());
        let before = service.list(OperationId(0), 10).unwrap().remove(0);
        let saved = &before.tree_copy.as_ref().unwrap().stage;
        assert!(saved.hard_links);
        let staged = if cut == "copy_published" {
            pair.output()
        } else {
            pair.target.0.join(&saved.wrapper_name).join("tree")
        };
        let representative = identity(&staged.join(ALIASES[0]));
        let root_id = identity(&staged);
        let approval = service.prepare_recovery(before.id).unwrap().unwrap();
        let result = service.apply_recovery(approval.clone());
        assert!(
            matches!(
                result,
                Ok(RecoveryApplied::TreeCopyResumed
                    | RecoveryApplied::TreeCopyPublicationContinued)
            ),
            "{cut}: {result:?}"
        );
        assert!(service.apply_recovery(approval).is_err());
        assert_eq!(identity(&pair.output()), root_id);
        assert_eq!(assert_group(&pair.output(), 3), representative);
        assert_ne!(representative.device, original.device);
        assert_group(&pair.input(), 4);
        assert_external(&pair, original, 4);
        assert_eq!(
            service.get(before.id).unwrap().unwrap().state,
            OperationState::Completed
        );
        assert_eq!(service.list(OperationId(0), 10).unwrap().len(), 1);
        pair.protected();
    }
}
#[test]
fn alias_unlink_process_cuts_preserve_target_groups_and_external_source_alias() {
    for cut in ["move_gate", "move_unlinked", "move_synced", "move_ack"] {
        let pair = Pair::new();
        let original = assert_group(&pair.input(), 4);
        pair.child(cut);
        let service = OperationService::new(pair.source.open());
        let before = service.list(OperationId(0), 10).unwrap().remove(0);
        let hold = &before
            .mutation_progress
            .move_retirement
            .as_ref()
            .unwrap()
            .path;
        assert!(before.tree_copy.as_ref().unwrap().stage.hard_links);
        assert!(before.tree_retirement.as_ref().unwrap().link_count > 0);
        let expected = if cut == "move_gate" { 4 } else { 3 };
        assert_external(&pair, original, expected);
        assert_eq!(
            fs::symlink_metadata(hold.join("z-last")).is_ok(),
            cut == "move_gate"
        );
        let target = snapshot(&pair.output());
        let copied = assert_group(&pair.output(), 3);
        let approval = service
            .prepare_held_move_recovery(before.id)
            .unwrap()
            .unwrap();
        let result = service.apply_recovery(approval.clone());
        assert!(
            matches!(result, Ok(RecoveryApplied::FolderMoveResumed)),
            "{cut}: {result:?}"
        );
        assert!(service.apply_recovery(approval).is_err());
        assert!(!hold.exists() && !pair.input().exists());
        assert_eq!(snapshot(&pair.output()), target);
        assert_eq!(assert_group(&pair.output(), 3), copied);
        assert_external(&pair, original, 1);
        assert_eq!(
            service.get(before.id).unwrap().unwrap().state,
            OperationState::Completed
        );
        assert_eq!(service.list(OperationId(0), 10).unwrap().len(), 1);
        pair.protected();
    }
}
#[test]
fn partial_retirement_refuses_target_partition_changes_and_unexpected_link_deltas() {
    for damage in [
        "target_independent_alias",
        "target_extra_link",
        "source_extra_link",
        "source_external_unlink",
        "source_independent_alias",
        "source_data",
        "target_data",
    ] {
        let pair = Pair::new();
        pair.child("move_ack");
        let service = OperationService::new(pair.source.open());
        let before = service.list(OperationId(0), 10).unwrap().remove(0);
        let held = before
            .mutation_progress
            .move_retirement
            .as_ref()
            .unwrap()
            .path
            .clone();
        let approval = service
            .prepare_held_move_recovery(before.id)
            .unwrap()
            .unwrap();
        let parked = pair.source.0.join("parked");
        let parked_target = pair.target.0.join("parked");
        let mut paths = vec![held.clone(), pair.output(), pair.external()];
        match damage {
            "target_independent_alias" => {
                fs::rename(pair.output().join("z-last"), &parked_target).unwrap();
                fs::write(pair.output().join("z-last"), PAYLOAD).unwrap();
                fs::set_permissions(
                    pair.output().join("z-last"),
                    fs::Permissions::from_mode(0o644),
                )
                .unwrap();
                assert_ne!(
                    identity(&pair.output().join("z-last")),
                    identity(&pair.output().join("a-file"))
                );
                paths.push(parked_target);
            }
            "target_extra_link" => {
                fs::hard_link(pair.output().join("a-file"), &parked_target).unwrap();
                paths.push(parked_target);
            }
            "source_extra_link" => {
                fs::hard_link(pair.external(), &parked).unwrap();
                paths.push(parked);
            }
            "source_external_unlink" => {
                fs::remove_file(pair.external()).unwrap();
                paths.retain(|path| *path != pair.external());
            }
            "source_independent_alias" => {
                fs::rename(held.join("b-dir/group-alias"), &parked).unwrap();
                fs::write(held.join("b-dir/group-alias"), PAYLOAD).unwrap();
                fs::set_permissions(
                    held.join("b-dir/group-alias"),
                    fs::Permissions::from_mode(0o644),
                )
                .unwrap();
                paths.push(parked);
            }
            "source_data" => fs::write(pair.external(), vec![0x52; PAYLOAD.len()]).unwrap(),
            "target_data" => {
                fs::write(pair.output().join("a-file"), vec![0x53; PAYLOAD.len()]).unwrap()
            }
            _ => unreachable!(),
        }
        let expected: Vec<_> = paths
            .iter()
            .map(|path| (path.clone(), snapshot(path)))
            .collect();
        let result = service.apply_recovery(approval);
        assert!(
            !matches!(
                result,
                Ok(RecoveryApplied::FolderMoveResumed | RecoveryApplied::RetiredFolderMoveFinished)
            ),
            "{damage}: {result:?}"
        );
        for (path, state) in expected {
            assert_eq!(snapshot(&path), state, "{damage} at {path:?}");
        }
        assert_ne!(
            service.get(before.id).unwrap().unwrap().state,
            OperationState::Completed
        );
        pair.protected();
    }
}

#[test]
#[ignore = "requires explicit disposable mounted target and offline/online control script"]
fn pending_hardlink_unlink_recovers_after_block_target_reconnect() {
    let base = PathBuf::from(
        std::env::var_os("JWM_FILES_BLOCK_FAULT_MOUNT").expect("provide disposable mount"),
    );
    let control = PathBuf::from(
        std::env::var_os("JWM_FILES_BLOCK_FAULT_CONTROL").expect("provide explicit control script"),
    );
    assert!(base.is_absolute() && control.is_absolute());
    let pair = Pair::with_base(&base);
    let original = assert_group(&pair.input(), 4);
    pair.child("move_unlinked");
    let service = OperationService::new(pair.source.open());
    let before = service.list(OperationId(0), 10).unwrap().remove(0);
    let hold = before
        .mutation_progress
        .move_retirement
        .as_ref()
        .unwrap()
        .path
        .clone();
    let source = snapshot(&hold);
    let target = snapshot(&pair.output());
    let external = snapshot(&pair.external());
    assert_external(&pair, original, 3);
    assert_group(&pair.output(), 3);
    let plan = service
        .prepare_held_move_recovery(before.id)
        .unwrap()
        .unwrap();
    assert!(
        Command::new(&control)
            .arg("offline")
            .env("JWM_FILES_BLOCK_FAULT_FIXTURE_TARGET", &pair.target.0)
            .status()
            .unwrap()
            .success()
    );
    let result = service.apply_recovery(plan.clone());
    assert!(
        !matches!(
            result,
            Ok(RecoveryApplied::FolderMoveResumed | RecoveryApplied::RetiredFolderMoveFinished)
        ),
        "offline target: {result:?}"
    );
    assert_ne!(
        service.get(before.id).unwrap().unwrap().state,
        OperationState::Completed
    );
    assert_eq!(snapshot(&hold), source);
    assert_eq!(snapshot(&pair.external()), external);
    assert_external(&pair, original, 3);
    assert!(
        Command::new(&control)
            .arg("online")
            .env("JWM_FILES_BLOCK_FAULT_FIXTURE_TARGET", &pair.target.0)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(snapshot(&pair.output()), target);
    let fresh = service
        .prepare_held_move_recovery(before.id)
        .unwrap()
        .unwrap();
    assert!(matches!(
        service.apply_recovery(fresh.clone()).unwrap(),
        RecoveryApplied::FolderMoveResumed
    ));
    assert!(service.apply_recovery(fresh).is_err());
    assert!(service.apply_recovery(plan).is_err());
    assert_eq!(snapshot(&pair.output()), target);
    assert_group(&pair.output(), 3);
    assert_external(&pair, original, 1);
    assert!(!pair.input().exists() && !hold.exists());
    pair.protected();
}
