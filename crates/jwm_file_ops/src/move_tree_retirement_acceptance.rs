//! Real process exits at directory-source retirement persistence boundaries.
use crate::{
    Destination, EffectState, FileReference, IssuedRequestKey, MutationAdmissionError, OperationId,
    OperationIntent, OperationKind, OperationService, OperationState, RecoveryAction,
    RecoveryApplied, Transition, tests::Fixture,
};
use jwm_file_core::{
    Cancellation, CopyProgress, DirectoryHandle, FileIdentity, FolderMoveSource, MoveCheckpoint,
    move_folder_across_mounts_resumable_with_receipt, plan_tree_copy,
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
const CHILD: &str = "move_tree_retirement_acceptance::retirement_process_child";
const ENV_ROOT: &str = "JWM_TREE_RETIREMENT_PROCESS_ROOT";
const ENV_TARGET: &str = "JWM_TREE_RETIREMENT_PROCESS_TARGET";
const ENV_CUT: &str = "JWM_TREE_RETIREMENT_PROCESS_CUT";

fn identity(path: &Path) -> FileIdentity {
    let metadata = fs::symlink_metadata(path).unwrap();
    FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    }
}
fn raw_name() -> OsString {
    OsString::from_vec(b"d-raw-\x80".to_vec())
}
struct TreeFixture {
    source: Fixture,
    target: Fixture,
}
impl TreeFixture {
    fn new() -> Self {
        let source = Fixture::new();
        let target = Fixture(Path::new("/dev/shm").join(source.0.file_name().unwrap()));
        fs::DirBuilder::new().mode(0o700).create(&target.0).unwrap();
        assert_ne!(identity(&source.0).device, identity(&target.0).device);
        let fixture = Self { source, target };
        for path in [
            fixture.input(),
            fixture.input().join("a-dir"),
            fixture.input().join("empty"),
        ] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        fs::write(
            fixture.input().join("a-dir/leaf"),
            b"remaining nested source bytes",
        )
        .unwrap();
        fs::write(fixture.input().join(raw_name()), b"native source member").unwrap();
        symlink(
            OsString::from_vec(b"a-dir/leaf-\x81".to_vec()),
            fixture.input().join("m-link"),
        )
        .unwrap();
        fs::write(fixture.input().join("z-last"), vec![0x5a; 65537]).unwrap();
        fs::set_permissions(
            fixture.input().join("z-last"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        fs::write(
            fixture.source.0.join("protected"),
            b"source sibling remains",
        )
        .unwrap();
        fs::write(
            fixture.target.0.join("protected"),
            b"target sibling remains",
        )
        .unwrap();
        fixture
    }
    fn input(&self) -> PathBuf {
        self.source.0.join("tree")
    }
    fn output(&self) -> PathBuf {
        self.target.0.join("tree")
    }
    fn child(&self, cut: &str) {
        // Re-exec the running image even if Cargo has since replaced its path.
        let exit = Command::new("/proc/self/exe")
            .args([CHILD, "--exact", "--ignored", "--nocapture"])
            .env(ENV_ROOT, &self.source.0)
            .env(ENV_TARGET, &self.target.0)
            .env(ENV_CUT, cut)
            .status()
            .unwrap();
        assert_eq!(exit.code(), Some(94), "retirement child missed {cut}");
    }
    fn protected(&self) {
        assert_eq!(
            fs::read(self.source.0.join("protected")).unwrap(),
            b"source sibling remains"
        );
        assert_eq!(
            fs::read(self.target.0.join("protected")).unwrap(),
            b"target sibling remains"
        );
    }
}
#[derive(Debug, Eq, PartialEq)]
struct Entry {
    identity: FileIdentity,
    mode: u32,
    bytes: Vec<u8>,
}
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Entry> {
    fn walk(root: &Path, relative: &Path, entries: &mut BTreeMap<PathBuf, Entry>) {
        let path = if relative.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(relative)
        };
        let meta = fs::symlink_metadata(&path).unwrap();
        let bytes = if meta.file_type().is_symlink() {
            fs::read_link(&path)
                .unwrap()
                .as_os_str()
                .as_bytes()
                .to_vec()
        } else if meta.is_file() {
            fs::read(&path).unwrap()
        } else {
            Vec::new()
        };
        entries.insert(
            relative.to_path_buf(),
            Entry {
                identity: identity(&path),
                mode: meta.mode(),
                bytes,
            },
        );
        if meta.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                walk(root, &relative.join(entry.unwrap().file_name()), entries);
            }
        }
    }
    let mut entries = BTreeMap::new();
    walk(root, Path::new(""), &mut entries);
    entries
}
fn assert_output(path: &Path) {
    assert_eq!(fs::read(path.join("z-last")).unwrap(), vec![0x5a; 65537]);
    assert_eq!(
        fs::read(path.join("a-dir/leaf")).unwrap(),
        b"remaining nested source bytes"
    );
    assert_eq!(
        fs::read(path.join(raw_name())).unwrap(),
        b"native source member"
    );
    assert_eq!(
        fs::read_link(path.join("m-link")).unwrap(),
        PathBuf::from(OsString::from_vec(b"a-dir/leaf-\x81".to_vec()))
    );
    assert_eq!(fs::read_dir(path.join("empty")).unwrap().count(), 0);
}

#[test]
#[ignore = "internal subprocess for real retirement unlink/fsync/journal boundaries"]
fn retirement_process_child() {
    let root = PathBuf::from(std::env::var_os(ENV_ROOT).unwrap());
    let target_path = PathBuf::from(std::env::var_os(ENV_TARGET).unwrap());
    let cut = std::env::var(ENV_CUT).unwrap();
    let parent = DirectoryHandle::open(&root).unwrap();
    let target = DirectoryHandle::open(&target_path).unwrap();
    let source = root.join("tree");
    let selected = identity(&source);
    let plan = plan_tree_copy(&source, selected, &Cancellation::default()).unwrap();
    if let Some(last) = plan.entries.last() {
        assert_eq!(last.relative, Path::new("z-last"));
    }
    let ordinal = if cut.starts_with("root_") {
        u32::try_from(plan.entries.len()).unwrap()
    } else {
        0
    };
    let service = OperationService::new(crate::OperationStore::open(&parent).unwrap());
    let intent = OperationIntent {
        kind: OperationKind::Move,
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
        "real directory source retirement cut",
        |persist| {
            let checkpoint = |event: MoveCheckpoint| {
                let stop = match &event {
                    MoveCheckpoint::TreeRetirementGate(gate) => {
                        cut.ends_with("gate") && gate.ordinal == ordinal
                    }
                    MoveCheckpoint::TreeRetirementUnlinked(index) => {
                        cut.ends_with("unlinked") && *index == ordinal
                    }
                    MoveCheckpoint::TreeRetirementSynced(index) => {
                        cut.ends_with("synced") && *index == ordinal
                    }
                    MoveCheckpoint::TreeRetirementAck(receipt) => {
                        cut.ends_with("ack") && receipt.ordinal == ordinal
                    }
                    _ => false,
                };
                crate::record_move_checkpoint(event, persist, |_| {
                    panic!("cross-volume move cannot grant reversal")
                })?;
                if stop {
                    std::process::exit(94);
                }
                Ok(())
            };
            let result = move_folder_across_mounts_resumable_with_receipt(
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
            panic!("retirement worker missed {cut}: {result:?}")
        },
    );
    panic!("retirement admission failed: {result:?}")
}

#[test]
fn real_tree_retirement_process_cuts_resume_the_same_operation_and_target() {
    for cut in [
        "member_gate",
        "member_unlinked",
        "member_synced",
        "member_ack",
        "root_gate",
        "root_unlinked",
        "root_synced",
        "root_ack",
    ] {
        let fixture = TreeFixture::new();
        fixture.child(cut);
        let service = OperationService::new(fixture.source.open());
        let record = service.list(OperationId(0), 10).unwrap().remove(0);
        assert_eq!(record.state, OperationState::Committing, "{cut}");
        assert!(
            record
                .mutation_progress
                .move_hold_binding
                .unwrap()
                .deletion_started
        );
        let ledger = record.tree_retirement.as_ref().unwrap();
        assert!(ledger.members > 0);
        let root_cut = cut.starts_with("root_");
        let ordinal = if root_cut { ledger.members } else { 0 };
        let acknowledged = cut.ends_with("ack");
        assert_eq!(ledger.completed, ordinal + u32::from(acknowledged), "{cut}");
        assert_eq!(
            ledger.pending.map(|gate| gate.ordinal),
            (!acknowledged).then_some(ordinal),
            "{cut}"
        );
        assert_eq!(
            ledger.cursor_revision,
            ordinal * 2 + if acknowledged { 2 } else { 1 },
            "{cut}"
        );
        let held = record
            .mutation_progress
            .move_retirement
            .as_ref()
            .unwrap()
            .path
            .clone();
        let output = snapshot(&fixture.output());
        assert_output(&fixture.output());
        if cut == "member_gate" {
            assert!(held.join("z-last").exists());
        }
        if matches!(cut, "member_unlinked" | "member_synced" | "member_ack") {
            assert!(!held.join("z-last").exists());
            assert!(held.join("a-dir/leaf").exists());
        }
        if cut == "root_gate" {
            assert_eq!(fs::read_dir(&held).unwrap().count(), 0);
        }
        if matches!(cut, "root_unlinked" | "root_synced" | "root_ack") {
            assert!(!held.exists());
        }
        let approved = service
            .prepare_held_move_recovery(record.id)
            .unwrap()
            .unwrap();
        assert!(
            matches!(approved.action(),RecoveryAction::ResumeHeldFolderMove {hold,..} if hold==&held)
        );
        let blocker = service
            .lock()
            .unwrap()
            .acquire_mutation_lease(record.request_key, false)
            .unwrap();
        assert!(
            service
                .prepare_held_move_recovery(record.id)
                .unwrap()
                .is_none()
        );
        assert!(service.apply_recovery(approved.clone()).is_err());
        drop(blocker);
        let approved = if cut == "member_ack" {
            service
                .lock()
                .unwrap()
                .transition(
                    record.id,
                    record.revision,
                    Transition {
                        state: OperationState::NeedsRecovery,
                        effect: EffectState::Uncertain,
                        cancellation: None,
                        detail: "explicit review after process cut".into(),
                    },
                )
                .unwrap();
            assert!(service.apply_recovery(approved).is_err());
            service
                .prepare_held_move_recovery(record.id)
                .unwrap()
                .unwrap()
        } else {
            approved
        };
        assert!(
            matches!(
                service
                    .apply_recovery_with_progress(
                        approved.clone(),
                        &Cancellation::default(),
                        &|event| {
                            assert!(
                                !matches!(event, CopyProgress::Staging { .. }),
                                "retirement must not restart copying"
                            );
                        }
                    )
                    .unwrap(),
                RecoveryApplied::FolderMoveResumed
            ),
            "{cut}"
        );
        assert!(service.apply_recovery(approved).is_err());
        assert!(!fixture.input().exists() && !held.exists());
        assert_eq!(snapshot(&fixture.output()), output, "{cut}");
        fixture.protected();
        let complete = service.get(record.id).unwrap().unwrap();
        assert_eq!(complete.state, OperationState::Completed);
        assert!(complete.move_tree.unwrap().source_retired);
        assert_eq!(service.list(OperationId(0), 10).unwrap().len(), 1);
        let key = IssuedRequestKey::from_bytes(record.request_key).unwrap();
        assert!(
            matches!(service.execute_mutation_checkpointed::<()>(key,record.intent.clone(),"known must not run",|_|panic!("known request replayed")),Err(MutationAdmissionError::Known(id)) if id==record.id)
        );
        drop(service);
        assert_eq!(
            fixture.source.open().get(record.id).unwrap(),
            Some(complete)
        );
    }
}

#[test]
fn tree_retirement_preserves_foreign_objects_and_rejects_changed_witnesses() {
    for damage in [
        "retired_data",
        "retired_mode",
        "remaining_target",
        "remaining_source",
        "missing_unpending",
        "extra_source",
        "wrapper",
        "target_root",
        "source_root",
        "original_occupied",
        "original_regular",
        "original_dangling",
        "same_source_original",
        "ledger_content",
        "ledger_lost",
        "ledger_rebound",
        "ledger_symlink",
    ] {
        let fixture = TreeFixture::new();
        fixture.child("member_ack");
        let service = OperationService::new(fixture.source.open());
        let record = service.list(OperationId(0), 10).unwrap().remove(0);
        let held = record
            .mutation_progress
            .move_retirement
            .as_ref()
            .unwrap()
            .path
            .clone();
        let approved = service
            .prepare_held_move_recovery(record.id)
            .unwrap()
            .unwrap();
        let parked = fixture.source.0.join("parked");
        let parked_target = fixture.target.0.join("parked");
        let mut paths = vec![held.clone(), fixture.output()];
        match damage {
            "retired_data" => {
                let path = fixture.output().join("z-last");
                let modified = fs::metadata(&path).unwrap().modified().unwrap();
                fs::write(&path, vec![0x52; 65537]).unwrap();
                fs::File::options()
                    .write(true)
                    .open(path)
                    .unwrap()
                    .set_times(fs::FileTimes::new().set_modified(modified))
                    .unwrap();
            }
            "retired_mode" => fs::set_permissions(
                fixture.output().join("z-last"),
                fs::Permissions::from_mode(0o600),
            )
            .unwrap(),
            "remaining_target" => {
                fs::write(fixture.output().join("a-dir/leaf"), b"foreign target bytes").unwrap()
            }
            "remaining_source" => {
                fs::write(held.join("a-dir/leaf"), b"changed source bytes").unwrap()
            }
            "missing_unpending" => fs::remove_file(held.join(raw_name())).unwrap(),
            "extra_source" => fs::write(held.join("foreign"), b"foreign source entry").unwrap(),
            "wrapper" => {
                let wrapper = held.parent().unwrap();
                fs::rename(wrapper, &parked).unwrap();
                fs::DirBuilder::new().mode(0o700).create(wrapper).unwrap();
                fs::write(wrapper.join("foreign"), b"foreign wrapper").unwrap();
                paths = vec![parked.clone(), wrapper.to_path_buf(), fixture.output()];
            }
            "target_root" => {
                fs::rename(fixture.output(), &parked_target).unwrap();
                fs::create_dir(fixture.output()).unwrap();
                fs::write(fixture.output().join("foreign"), b"foreign target").unwrap();
                paths.push(parked_target.clone());
            }
            "source_root" => {
                fs::rename(&held, &parked).unwrap();
                fs::create_dir(&held).unwrap();
                fs::write(held.join("foreign"), b"foreign held tree").unwrap();
                paths.push(parked.clone());
            }
            "original_occupied" => {
                fs::create_dir(fixture.input()).unwrap();
                fs::write(fixture.input().join("foreign"), b"foreign original slot").unwrap();
                paths.push(fixture.input());
            }
            "original_regular" => {
                fs::write(fixture.input(), b"foreign regular original slot").unwrap();
                paths.push(fixture.input());
            }
            "original_dangling" => {
                symlink("unrelated-dangling-original", fixture.input()).unwrap();
                paths.push(fixture.input());
            }
            "same_source_original" => {
                fs::rename(&held, fixture.input()).unwrap();
                paths = vec![fixture.input(), fixture.output()];
            }
            "ledger_content" | "ledger_lost" | "ledger_rebound" | "ledger_symlink" => {
                let proof = record.tree_retirement.as_ref().unwrap();
                let path = fixture
                    .source
                    .database()
                    .parent()
                    .unwrap()
                    .join("tree-retirement")
                    .join(&proof.name);
                if damage == "ledger_content" {
                    let mut bytes = fs::read(&path).unwrap();
                    bytes[0] ^= 1;
                    fs::write(&path, bytes).unwrap();
                } else {
                    fs::rename(&path, &parked).unwrap();
                    if damage == "ledger_lost" {
                        // Keep the removed original file as a protected fixture.
                    } else if damage == "ledger_symlink" {
                        symlink(fixture.source.0.join("protected"), &path).unwrap();
                    } else {
                        fs::write(&path, b"foreign retirement manifest").unwrap();
                        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
                    }
                    paths.push(parked.clone());
                }
                if damage != "ledger_lost" {
                    paths.push(path);
                }
                // Listing an action reads only journal metadata and its lease.
                assert_eq!(
                    service.prepare_held_move_recovery(record.id).unwrap(),
                    Some(approved.clone())
                );
            }
            _ => unreachable!(),
        }
        let before: Vec<_> = paths
            .iter()
            .map(|path| (path.clone(), snapshot(path)))
            .collect();
        let result = service.apply_recovery(approved);
        let original_reused = matches!(
            damage,
            "original_occupied" | "original_regular" | "original_dangling"
        );
        if original_reused {
            assert!(
                matches!(result, Ok(RecoveryApplied::FolderMoveResumed)),
                "{damage}: {result:?}"
            );
            assert!(!held.exists());
        } else {
            assert!(
                !matches!(
                    result,
                    Ok(RecoveryApplied::FolderMoveResumed
                        | RecoveryApplied::RetiredFolderMoveFinished)
                ),
                "{damage}: {result:?}"
            );
        }
        for (path, expected) in before {
            if original_reused && path == held {
                continue;
            }
            assert_eq!(snapshot(&path), expected, "{damage} at {path:?}");
        }
        assert_eq!(
            service.get(record.id).unwrap().unwrap().state == OperationState::Completed,
            original_reused,
            "{damage}"
        );
        fixture.protected();
    }
}

#[test]
fn empty_tree_retirement_root_process_cuts_resume_once() {
    for cut in ["root_gate", "root_unlinked", "root_synced", "root_ack"] {
        let fixture = TreeFixture::new();
        fs::remove_dir_all(fixture.input()).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(fixture.input())
            .unwrap();
        fixture.child(cut);
        let service = OperationService::new(fixture.source.open());
        let record = service.list(OperationId(0), 10).unwrap().remove(0);
        let ledger = record.tree_retirement.as_ref().unwrap();
        assert_eq!(ledger.members, 0);
        assert_eq!(ledger.completed, u32::from(cut == "root_ack"));
        assert_eq!(
            ledger.pending.map(|gate| gate.ordinal),
            if cut == "root_ack" { None } else { Some(0) }
        );
        let output = snapshot(&fixture.output());
        assert_eq!(fs::read_dir(fixture.output()).unwrap().count(), 0);
        let plan = service
            .prepare_held_move_recovery(record.id)
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                service.apply_recovery(plan.clone()).unwrap(),
                RecoveryApplied::FolderMoveResumed
            ),
            "{cut}"
        );
        assert!(service.apply_recovery(plan).is_err());
        assert_eq!(snapshot(&fixture.output()), output);
        assert!(!fixture.input().exists());
        let completed = service.get(record.id).unwrap().unwrap();
        assert_eq!(completed.state, OperationState::Completed);
        assert!(completed.move_tree.unwrap().source_retired);
        assert_eq!(completed.tree_retirement.unwrap().completed, 1);
        fixture.protected();
    }
}
