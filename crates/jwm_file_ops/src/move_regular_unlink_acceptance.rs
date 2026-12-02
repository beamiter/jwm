//! Real exits around a regular source unlink and its durable retirement receipt.
use crate::{
    Destination, EffectState, FileReference, IssuedRequestKey, MutationAdmissionError, OperationId,
    OperationIntent, OperationKind, OperationService, OperationState, RecoveryAction,
    RecoveryApplied, Transition, tests::Fixture,
};
use jwm_file_core::{
    Cancellation, CopyProgress, DirectoryHandle, FileIdentity, MoveCheckpoint, RegularMoveSource,
    move_regular_across_mounts_resumable_with_receipt,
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
const CHILD: &str = "move_regular_unlink_acceptance::regular_unlink_process_child";
const ROOT: &str = "JWM_REGULAR_UNLINK_PROCESS_ROOT";
const TARGET: &str = "JWM_REGULAR_UNLINK_PROCESS_TARGET";
const CUT: &str = "JWM_REGULAR_UNLINK_PROCESS_CUT";
fn name() -> OsString {
    OsString::from_vec(b"regular-\x80".to_vec())
}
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
    fn new() -> Self {
        Self::with_target_base(Path::new("/dev/shm"))
    }
    fn with_target_base(target_base: &Path) -> Self {
        let source = Fixture::new();
        let target = Fixture(target_base.join(source.0.file_name().unwrap()));
        fs::DirBuilder::new().mode(0o700).create(&target.0).unwrap();
        assert_ne!(identity(&source.0).device, identity(&target.0).device);
        let pair = Self { source, target };
        fs::write(pair.input(), vec![0x51; 65537]).unwrap();
        fs::set_permissions(pair.input(), fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(pair.source.0.join("protected"), b"protected source sibling").unwrap();
        // Allocate foreign original-slot occupants while the selected source is
        // still live, avoiding deliberate ambiguity from immediate inode reuse.
        fs::write(
            pair.source.0.join("foreign-regular"),
            b"unrelated original slot",
        )
        .unwrap();
        fs::create_dir(pair.source.0.join("foreign-directory")).unwrap();
        fs::write(
            pair.source.0.join("foreign-directory/foreign"),
            b"original directory content",
        )
        .unwrap();
        symlink(
            "unrelated-original-link",
            pair.source.0.join("foreign-link"),
        )
        .unwrap();
        fs::write(pair.target.0.join("protected"), b"protected target sibling").unwrap();
        pair
    }
    fn input(&self) -> PathBuf {
        self.source.0.join(name())
    }
    fn output(&self) -> PathBuf {
        self.target.0.join(name())
    }
    fn child(&self, cut: &str) {
        // The proc executable link pins this running image across cargo relinks,
        // without a writable copied ELF racing another test's process spawn.
        let status = Command::new("/proc/self/exe")
            .args([CHILD, "--exact", "--ignored", "--nocapture"])
            .env(ROOT, &self.source.0)
            .env(TARGET, &self.target.0)
            .env(CUT, cut)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(95), "child missed {cut}");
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
}
#[derive(Debug, Eq, PartialEq)]
struct Entry {
    id: FileIdentity,
    mode: u32,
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
                bytes,
            },
        );
        if m.is_dir() {
            for item in fs::read_dir(path).unwrap() {
                walk(root, &rel.join(item.unwrap().file_name()), out);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, Path::new(""), &mut out);
    out
}
#[test]
#[ignore = "internal subprocess for real regular-source unlink persistence cuts"]
fn regular_unlink_process_child() {
    let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
    let target_path = PathBuf::from(std::env::var_os(TARGET).unwrap());
    let cut = std::env::var(CUT).unwrap();
    let parent = DirectoryHandle::open(&root).unwrap();
    let target = DirectoryHandle::open(&target_path).unwrap();
    let name = name();
    let selected = identity(&root.join(&name));
    let service = OperationService::new(crate::OperationStore::open(&parent).unwrap());
    let intent = OperationIntent {
        kind: OperationKind::Move,
        sources: vec![FileReference {
            path: root.join(&name),
            identity: selected,
        }],
        destination: Some(Destination {
            directory: FileReference {
                path: target_path.clone(),
                identity: target.identity(),
            },
            name: Some(name.clone()),
        }),
    };
    let result = service.execute_mutation_reversible::<()>(
        service.issue_request_key().unwrap(),
        intent,
        "real regular unlink cut",
        |persist| {
            let checkpoint = |event: MoveCheckpoint| {
                let stop = match &event {
                    MoveCheckpoint::RegularRetirementPrepared(_) => cut == "prepared",
                    MoveCheckpoint::SourceDeleteStarted => cut == "delete_started",
                    MoveCheckpoint::RegularRetirementUnlinked => {
                        matches!(cut.as_str(), "unlinked" | "old_marker")
                    }
                    MoveCheckpoint::RegularRetirementSynced => cut == "synced",
                    MoveCheckpoint::RegularSourceRetired => cut == "retired",
                    _ => false,
                };
                // An old writer admitted only DeleteStarted and has no new unlink proof.
                if !(cut == "old_marker"
                    && matches!(&event, MoveCheckpoint::RegularRetirementPrepared(_)))
                {
                    crate::record_move_checkpoint(event, persist, |_| {
                        panic!("cross-device move cannot grant reversal")
                    })?;
                }
                if stop {
                    std::process::exit(95);
                }
                Ok(())
            };
            let result = move_regular_across_mounts_resumable_with_receipt(
                RegularMoveSource {
                    parent: &parent,
                    displayed_parent: &root,
                    name: &name,
                    identity: selected,
                },
                &target,
                &target_path,
                &Cancellation::default(),
                &|_| {},
                &checkpoint,
            );
            panic!("worker missed {cut}: {result:?}")
        },
    );
    panic!("admission failed: {result:?}")
}
#[test]
fn regular_unlink_real_process_cuts_reconcile_only_the_same_target_and_request() {
    for cut in [
        "prepared",
        "delete_started",
        "unlinked",
        "synced",
        "retired",
    ] {
        let pair = Pair::new();
        let original = identity(&pair.input());
        pair.child(cut);
        let service = OperationService::new(pair.source.open());
        let record = service.list(OperationId(0), 10).unwrap().remove(0);
        let evidence = record.regular_retirement.as_ref().unwrap();
        assert_eq!(evidence.source.metadata.file, original);
        let hold = record
            .mutation_progress
            .move_retirement
            .as_ref()
            .unwrap()
            .path
            .clone();
        let wrapper = hold.parent().unwrap();
        assert_eq!(identity(wrapper), evidence.hold_parent);
        let target = snapshot(&pair.output());
        assert_eq!(fs::read(pair.output()).unwrap(), vec![0x51; 65537]);
        assert_eq!(hold.exists(), matches!(cut, "prepared" | "delete_started"));
        assert_eq!(
            record.move_regular.unwrap().source_retired,
            cut == "retired"
        );
        let approved = if cut == "retired" {
            service.prepare_recovery(record.id).unwrap().unwrap()
        } else {
            service
                .prepare_held_move_recovery(record.id)
                .unwrap()
                .unwrap()
        };
        assert!(matches!(
            approved.action(),
            RecoveryAction::ResumeHeldRegularMove { .. } | RecoveryAction::FinishRetiredMove { .. }
        ));
        let blocker = service
            .lock()
            .unwrap()
            .acquire_mutation_lease(record.request_key, false)
            .unwrap();
        assert!(service.prepare_recovery(record.id).unwrap().is_none());
        assert!(service.apply_recovery(approved.clone()).is_err());
        drop(blocker);
        let approved = if cut == "synced" {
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
                        detail: "review after pending source unlink".into(),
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
                        &|event| assert!(
                            !matches!(event, CopyProgress::Staging { .. }),
                            "unlink recovery must not copy again"
                        )
                    )
                    .unwrap(),
                RecoveryApplied::RegularMoveResumed | RecoveryApplied::RetiredMoveFinished
            ),
            "{cut}"
        );
        assert!(service.apply_recovery(approved).is_err());
        assert!(!pair.input().exists() && !hold.exists());
        assert_eq!(snapshot(&pair.output()), target);
        pair.protected();
        let completed = service.get(record.id).unwrap().unwrap();
        assert_eq!(completed.state, OperationState::Completed);
        assert!(completed.move_regular.unwrap().source_retired);
        assert_eq!(completed.regular_retirement, record.regular_retirement);
        assert_eq!(service.list(OperationId(0), 10).unwrap().len(), 1);
        assert!(
            matches!(service.execute_mutation_checkpointed::<()>(IssuedRequestKey::from_bytes(record.request_key).unwrap(),record.intent.clone(),"known request",|_|panic!("known move replayed")),Err(MutationAdmissionError::Known(id))if id==record.id)
        );
        drop(service);
        assert_eq!(pair.source.open().get(record.id).unwrap(), Some(completed));
    }
}
#[test]
fn pending_regular_unlink_preserves_foreign_objects_and_refuses_changed_proof() {
    for damage in [
        "target_data",
        "target_mode",
        "target_rebound",
        "target_missing",
        "hold_missing",
        "hold_rebound",
        "hold_mode",
        "hold_foreign",
        "hold_item",
        "original_regular",
        "original_directory",
        "original_dangling",
    ] {
        let pair = Pair::new();
        pair.child("unlinked");
        let service = OperationService::new(pair.source.open());
        let record = service.list(OperationId(0), 10).unwrap().remove(0);
        let held = record
            .mutation_progress
            .move_retirement
            .as_ref()
            .unwrap()
            .path
            .clone();
        let wrapper = held.parent().unwrap();
        let approved = service
            .prepare_held_move_recovery(record.id)
            .unwrap()
            .unwrap();
        let parked = pair.source.0.join("parked");
        let parked_target = pair.target.0.join("parked");
        let mut paths = vec![wrapper.to_path_buf(), pair.output()];
        match damage {
            "target_data" => {
                let p = pair.output();
                let modified = fs::metadata(&p).unwrap().modified().unwrap();
                fs::write(&p, vec![0x52; 65537]).unwrap();
                fs::File::options()
                    .write(true)
                    .open(p)
                    .unwrap()
                    .set_times(fs::FileTimes::new().set_modified(modified))
                    .unwrap();
            }
            "target_mode" => {
                fs::set_permissions(pair.output(), fs::Permissions::from_mode(0o600)).unwrap()
            }
            "target_rebound" => {
                fs::rename(pair.output(), &parked_target).unwrap();
                fs::write(pair.output(), b"foreign target").unwrap();
                paths.push(parked_target.clone());
            }
            "target_missing" => {
                fs::rename(pair.output(), &parked_target).unwrap();
                paths.retain(|path| *path != pair.output());
                paths.push(parked_target.clone());
            }
            "hold_missing" => {
                fs::rename(wrapper, &parked).unwrap();
                paths.retain(|path| path != wrapper);
                paths.push(parked.clone());
            }
            "hold_rebound" => {
                fs::rename(wrapper, &parked).unwrap();
                fs::DirBuilder::new().mode(0o700).create(wrapper).unwrap();
                paths.push(parked.clone());
            }
            "hold_mode" => fs::set_permissions(wrapper, fs::Permissions::from_mode(0o755)).unwrap(),
            "hold_foreign" => fs::write(wrapper.join("foreign"), b"foreign hold member").unwrap(),
            "hold_item" => fs::write(&held, b"foreign replacement item").unwrap(),
            "original_regular" | "original_directory" | "original_dangling" => {
                let prepared = match damage {
                    "original_regular" => "foreign-regular",
                    "original_directory" => "foreign-directory",
                    _ => "foreign-link",
                };
                fs::rename(pair.source.0.join(prepared), pair.input()).unwrap();
                assert_ne!(identity(&pair.input()), record.intent.sources[0].identity);
                paths.push(pair.input());
            }
            _ => unreachable!(),
        }
        let before: Vec<_> = paths
            .iter()
            .map(|path| (path.clone(), snapshot(path)))
            .collect();
        let result = service.apply_recovery(approved);
        let allowed = damage.starts_with("original_");
        assert_eq!(
            matches!(
                result,
                Ok(RecoveryApplied::RegularMoveResumed | RecoveryApplied::RetiredMoveFinished)
            ),
            allowed,
            "{damage}: {result:?}"
        );
        for (path, state) in before {
            if allowed && path == wrapper {
                continue;
            }
            assert_eq!(snapshot(&path), state, "{damage} at {path:?}");
        }
        assert_eq!(
            service.get(record.id).unwrap().unwrap().state == OperationState::Completed,
            allowed,
            "{damage}"
        );
        pair.protected();
    }
}
#[test]
fn missing_source_without_new_pending_proof_and_rebound_original_inode_never_finish() {
    for old in [true, false] {
        let pair = Pair::new();
        pair.child(if old { "old_marker" } else { "delete_started" });
        let service = OperationService::new(pair.source.open());
        let record = service.list(OperationId(0), 10).unwrap().remove(0);
        let hold = record
            .mutation_progress
            .move_retirement
            .as_ref()
            .unwrap()
            .path
            .clone();
        if old {
            assert!(record.regular_retirement.is_none());
            assert!(!hold.exists());
        } else {
            fs::rename(&hold, pair.input()).unwrap();
            assert_eq!(identity(&pair.input()), record.intent.sources[0].identity);
        }
        let target = snapshot(&pair.output());
        let original = (!old).then(|| snapshot(&pair.input()));
        if let Some(plan) = service.prepare_held_move_recovery(record.id).unwrap() {
            assert!(!matches!(
                service.apply_recovery(plan),
                Ok(RecoveryApplied::RegularMoveResumed | RecoveryApplied::RetiredMoveFinished)
            ));
        }
        assert_ne!(
            service.get(record.id).unwrap().unwrap().state,
            OperationState::Completed
        );
        assert_eq!(snapshot(&pair.output()), target);
        if let Some(original) = original {
            assert_eq!(snapshot(&pair.input()), original);
        }
        pair.protected();
    }
}

/// Explicit scratch-block acceptance. The caller owns all device operations.
#[test]
#[ignore = "requires explicit disposable mounted target and offline/online control script"]
fn pending_regular_unlink_refuses_offline_block_target_then_recovers_after_online() {
    let base = PathBuf::from(
        std::env::var_os("JWM_REGULAR_UNLINK_BLOCK_TARGET")
            .expect("provide disposable mounted target"),
    );
    let control = PathBuf::from(
        std::env::var_os("JWM_REGULAR_UNLINK_BLOCK_CONTROL")
            .expect("provide explicit offline/online control script"),
    );
    assert!(base.is_absolute() && control.is_absolute());
    let pair = Pair::with_target_base(&base);
    pair.child("unlinked");
    let service = OperationService::new(pair.source.open());
    let before = service.list(OperationId(0), 10).unwrap().remove(0);
    let pending = before.regular_retirement.unwrap();
    let hold = before
        .mutation_progress
        .move_retirement
        .as_ref()
        .unwrap()
        .path
        .clone();
    assert!(!pair.input().exists() && !hold.exists());
    let output = snapshot(&pair.output());
    let approval = service
        .prepare_held_move_recovery(before.id)
        .unwrap()
        .unwrap();
    let status = Command::new(&control)
        .arg("offline")
        .env("JWM_REGULAR_UNLINK_FIXTURE_TARGET", &pair.target.0)
        .status()
        .unwrap();
    assert!(status.success(), "offline control failed");
    let result = service.apply_recovery(approval.clone());
    assert!(
        !matches!(
            result,
            Ok(RecoveryApplied::RegularMoveResumed | RecoveryApplied::RetiredMoveFinished)
        ),
        "offline target cannot authorize completion: {result:?}"
    );
    let stopped = service.get(before.id).unwrap().unwrap();
    assert_ne!(stopped.state, OperationState::Completed);
    assert!(!stopped.move_regular.unwrap().source_retired);
    assert_eq!(stopped.regular_retirement, Some(pending));
    assert!(!pair.input().exists() && !hold.exists());
    let status = Command::new(&control)
        .arg("online")
        .env("JWM_REGULAR_UNLINK_FIXTURE_TARGET", &pair.target.0)
        .status()
        .unwrap();
    assert!(status.success(), "online control failed");
    assert_eq!(snapshot(&pair.output()), output);
    let fresh = service
        .prepare_held_move_recovery(before.id)
        .unwrap()
        .unwrap();
    assert!(matches!(
        service.apply_recovery(fresh.clone()).unwrap(),
        RecoveryApplied::RegularMoveResumed
    ));
    assert!(service.apply_recovery(fresh).is_err());
    assert!(service.apply_recovery(approval).is_err());
    assert_eq!(snapshot(&pair.output()), output);
    assert_eq!(
        service.get(before.id).unwrap().unwrap().state,
        OperationState::Completed
    );
    pair.protected();
}

#[test]
fn absent_held_source_without_delete_marker_never_authorizes_retirement() {
    let pair = Pair::new();
    pair.child("prepared");
    let service = OperationService::new(pair.source.open());
    let record = service.list(OperationId(0), 10).unwrap().remove(0);
    assert!(record.regular_retirement.is_some());
    assert!(
        !record
            .mutation_progress
            .move_hold_binding
            .unwrap()
            .deletion_started
    );
    let hold = record
        .mutation_progress
        .move_retirement
        .as_ref()
        .unwrap()
        .path
        .clone();
    fs::remove_file(&hold).unwrap();
    let wrapper = snapshot(hold.parent().unwrap());
    let output = snapshot(&pair.output());
    if let Some(plan) = service.prepare_held_move_recovery(record.id).unwrap() {
        assert!(!matches!(
            service.apply_recovery(plan),
            Ok(RecoveryApplied::RegularMoveResumed | RecoveryApplied::RetiredMoveFinished)
        ));
    }
    assert_ne!(
        service.get(record.id).unwrap().unwrap().state,
        OperationState::Completed
    );
    assert_eq!(snapshot(hold.parent().unwrap()), wrapper);
    assert_eq!(snapshot(&pair.output()), output);
    pair.protected();
}
