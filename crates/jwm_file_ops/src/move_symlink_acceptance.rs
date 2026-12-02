//! Real restart cuts for literal, no-follow, cross-volume symlink movement.
use crate::{
    Destination, EffectState, FileReference, IssuedRequestKey, MutationAdmissionError, OperationId,
    OperationIntent, OperationKind, OperationService, OperationState, RecoveryApplied, Transition,
    tests::Fixture,
};
use jwm_file_core::{
    Cancellation, CopyProgress, DirectoryHandle, FileIdentity, MoveCheckpoint, RegularMoveSource,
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
const CHILD: &str = "move_symlink_acceptance::symlink_move_process_child";
const ROOT: &str = "JWM_SYMLINK_MOVE_PROCESS_ROOT";
const TARGET: &str = "JWM_SYMLINK_MOVE_PROCESS_TARGET";
const CUT: &str = "JWM_SYMLINK_MOVE_PROCESS_CUT";
fn name() -> OsString {
    OsString::from_vec(b"link-\x80".to_vec())
}
fn raw_target() -> OsString {
    OsString::from_vec(b"../opaque-\xff/missing".to_vec())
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
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => panic!("lstat {path:?}: {error}"),
    }
}
struct Pair {
    source: Fixture,
    target: Fixture,
    raw: OsString,
}
impl Pair {
    fn new() -> Self {
        Self::with_base(Path::new("/dev/shm"), "raw")
    }
    fn with_base(base: &Path, mode: &str) -> Self {
        let source = Fixture::new();
        let target = Fixture(base.join(source.0.file_name().unwrap()));
        fs::DirBuilder::new().mode(0o700).create(&target.0).unwrap();
        assert_ne!(identity(&source.0).device, identity(&target.0).device);
        fs::write(source.0.join("protected"), b"protected source victim").unwrap();
        fs::write(target.0.join("protected"), b"protected target victim").unwrap();
        let raw = match mode {
            "absolute" => source.0.join("protected").into_os_string(),
            "relative" => OsString::from("protected"),
            _ => raw_target(),
        };
        let pair = Self {
            source,
            target,
            raw,
        };
        symlink(&pair.raw, pair.input()).unwrap();
        fs::write(
            pair.source.0.join("foreign-regular"),
            b"foreign original regular",
        )
        .unwrap();
        fs::create_dir(pair.source.0.join("foreign-directory")).unwrap();
        fs::write(
            pair.source.0.join("foreign-directory/item"),
            b"foreign original directory",
        )
        .unwrap();
        symlink(
            "foreign-original-dangling",
            pair.source.0.join("foreign-link"),
        )
        .unwrap();
        pair
    }
    fn input(&self) -> PathBuf {
        self.source.0.join(name())
    }
    fn output(&self) -> PathBuf {
        self.target.0.join(name())
    }
    fn child(&self, cut: &str) {
        let status = Command::new("/proc/self/exe")
            .args([CHILD, "--exact", "--ignored", "--nocapture"])
            .env(ROOT, &self.source.0)
            .env(TARGET, &self.target.0)
            .env(CUT, cut)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(96), "symlink child missed {cut}");
    }
    fn protected(&self) {
        assert_eq!(
            fs::read(self.source.0.join("protected")).unwrap(),
            b"protected source victim"
        );
        assert_eq!(
            fs::read(self.target.0.join("protected")).unwrap(),
            b"protected target victim"
        );
    }
    fn output_is_raw(&self) {
        assert!(
            fs::symlink_metadata(self.output())
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_link(self.output()).unwrap().into_os_string(),
            self.raw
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
        Ok(RecoveryApplied::SymlinkMoveResumed | RecoveryApplied::RetiredSymlinkMoveFinished)
    )
}
#[test]
#[ignore = "internal subprocess for typed symlink publication and source-unlink cuts"]
fn symlink_move_process_child() {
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
        "real typed raw symlink move cut",
        |persist| {
            let checkpoint = |event: MoveCheckpoint| {
                if cut == "published"
                    && matches!(&event, MoveCheckpoint::SymlinkDestinationSynced { .. })
                {
                    std::process::exit(96);
                }
                let stop = match &event {
                    MoveCheckpoint::SymlinkStaging(_) => cut == "stage",
                    MoveCheckpoint::PublicationCandidate { .. } => cut == "candidate",
                    MoveCheckpoint::SymlinkPublished => cut == "publication_syscall",
                    MoveCheckpoint::SymlinkDestinationSynced { .. } => cut == "destination",
                    MoveCheckpoint::RetirementBound { .. } => cut == "bound",
                    MoveCheckpoint::SymlinkRetirementPrepared(_) => cut == "prepared",
                    MoveCheckpoint::SourceDeleteStarted => cut == "delete_started",
                    MoveCheckpoint::SymlinkRetirementUnlinked => {
                        matches!(cut.as_str(), "unlinked" | "old_marker")
                    }
                    MoveCheckpoint::SymlinkRetirementSynced => cut == "synced",
                    MoveCheckpoint::SymlinkSourceRetired => cut == "retired",
                    _ => false,
                };
                if !(cut == "old_marker"
                    && matches!(&event, MoveCheckpoint::SymlinkRetirementPrepared(_)))
                {
                    crate::record_move_checkpoint(event, persist, |_| {
                        panic!("cross-volume symlink cannot grant reversal")
                    })?;
                }
                if stop {
                    std::process::exit(96);
                }
                Ok(())
            };
            let result = move_symlink_across_mounts_resumable_with_receipt(
                RegularMoveSource {
                    parent: &parent,
                    displayed_parent: &root,
                    name: &name,
                    identity: selected,
                },
                &target,
                &target_path,
                &Cancellation::default(),
                &|progress| {
                    if cut == "held" && progress == CopyProgress::Retiring {
                        std::process::exit(96);
                    }
                },
                &checkpoint,
            );
            panic!("symlink worker missed {cut}: {result:?}")
        },
    );
    panic!("symlink admission failed: {result:?}")
}
fn approve(service: &OperationService, record: &crate::OperationRecord) -> crate::PreparedRecovery {
    if record.mutation_progress.move_retirement.is_some()
        && !record.move_symlink.as_ref().unwrap().source_retired
    {
        service
            .prepare_held_move_recovery(record.id)
            .unwrap()
            .unwrap()
    } else {
        service.prepare_recovery(record.id).unwrap().unwrap()
    }
}
#[test]
fn symlink_process_boundaries_resume_one_raw_link_and_request() {
    for cut in [
        "stage",
        "candidate",
        "publication_syscall",
        "published",
        "destination",
        "bound",
        "held",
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
        let proof = record.move_symlink.as_ref().unwrap();
        assert_eq!(proof.stage.evidence.source.metadata.file, original);
        assert_eq!(proof.stage.evidence.target, pair.raw);
        assert_eq!(proof.source_retired, cut == "retired");
        assert_eq!(proof.stage.evidence.source_parent, identity(&pair.source.0));
        assert_eq!(
            proof.stage.evidence.destination_parent,
            identity(&pair.target.0)
        );
        let candidate = proof.stage.candidate.metadata.file;
        let wrapper = pair.target.0.join(&proof.stage.wrapper_name);
        if matches!(cut, "stage" | "candidate") {
            assert!(!present(&pair.output()));
            assert_eq!(identity(&wrapper), proof.stage.wrapper_identity);
            assert_eq!(identity(&wrapper.join("payload")), candidate);
            assert_eq!(
                fs::read_link(wrapper.join("payload"))
                    .unwrap()
                    .into_os_string(),
                pair.raw
            );
        } else {
            pair.output_is_raw();
            assert_eq!(identity(&pair.output()), candidate);
        }
        if matches!(cut, "unlinked" | "synced" | "retired") {
            assert!(!present(&pair.input()));
            assert!(!present(
                &record
                    .mutation_progress
                    .move_retirement
                    .as_ref()
                    .unwrap()
                    .path
            ));
        }
        if matches!(
            cut,
            "prepared" | "delete_started" | "unlinked" | "synced" | "retired"
        ) {
            assert!(proof.retirement.is_some());
        }
        let plan = approve(&service, &record);
        let blocker = service
            .lock()
            .unwrap()
            .acquire_mutation_lease(record.request_key, false)
            .unwrap();
        assert!(service.prepare_recovery(record.id).unwrap().is_none());
        assert!(service.apply_recovery(plan.clone()).is_err());
        drop(blocker);
        let plan = if cut == "synced" {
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
                        detail: "symlink pending unlink review".into(),
                    },
                )
                .unwrap();
            assert!(service.apply_recovery(plan).is_err());
            approve(&service, &service.get(record.id).unwrap().unwrap())
        } else {
            plan
        };
        let result = service.apply_recovery(plan.clone());
        assert!(success(&result), "{cut}: {result:?}");
        assert!(service.apply_recovery(plan).is_err());
        assert!(!present(&pair.input()));
        pair.output_is_raw();
        assert_eq!(identity(&pair.output()), candidate);
        pair.protected();
        let complete = service.get(record.id).unwrap().unwrap();
        assert_eq!(complete.state, OperationState::Completed);
        assert!(complete.move_symlink.as_ref().unwrap().source_retired);
        assert_eq!(complete.move_symlink.as_ref().unwrap().stage, proof.stage);
        assert_eq!(service.list(OperationId(0), 10).unwrap().len(), 1);
        assert!(
            matches!(service.execute_mutation_checkpointed::<()>(IssuedRequestKey::from_bytes(record.request_key).unwrap(),record.intent.clone(),"known symlink request",|_|panic!("known symlink replayed")),Err(MutationAdmissionError::Known(id))if id==record.id)
        );
        drop(service);
        assert_eq!(pair.source.open().get(record.id).unwrap(), Some(complete));
    }
}
#[test]
fn symlink_recovery_rejects_replaced_paths_and_missing_bound_stage() {
    for damage in [
        "stage_lost",
        "stage_rebound",
        "stage_payload",
        "stage_foreign",
        "stage_target_occupied",
        "stage_target_alias",
        "stage_mode",
        "source_rebound",
        "source_raw",
        "target_rebound",
        "target_raw",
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
        let cut = if damage.starts_with("stage") || damage.starts_with("source") {
            "stage"
        } else if damage.starts_with("target") {
            "published"
        } else {
            "unlinked"
        };
        pair.child(cut);
        let service = OperationService::new(pair.source.open());
        let record = service.list(OperationId(0), 10).unwrap().remove(0);
        let proof = record.move_symlink.as_ref().unwrap();
        let plan = approve(&service, &record);
        let stage = pair.target.0.join(&proof.stage.wrapper_name);
        let parked = pair.source.0.join("parked");
        let parked_target = pair.target.0.join("parked");
        let mut paths = vec![];
        if present(&stage) {
            paths.push(stage.clone());
        }
        if present(&pair.input()) {
            paths.push(pair.input());
        }
        if present(&pair.output()) {
            paths.push(pair.output());
        }
        let hold = record
            .mutation_progress
            .move_retirement
            .as_ref()
            .map(|entry| entry.path.clone());
        if let Some(hold) = &hold {
            paths.push(hold.parent().unwrap().to_path_buf());
        }
        let mut absent = vec![];
        match damage {
            "stage_lost" => {
                fs::rename(&stage, &parked_target).unwrap();
                paths.retain(|path| path != &stage);
                paths.push(parked_target.clone());
                absent.push(stage.clone());
            }
            "stage_rebound" => {
                fs::rename(&stage, &parked_target).unwrap();
                fs::DirBuilder::new().mode(0o700).create(&stage).unwrap();
                symlink(&pair.raw, stage.join("payload")).unwrap();
                paths.push(parked_target.clone());
            }
            "stage_payload" => {
                fs::rename(stage.join("payload"), &parked_target).unwrap();
                symlink(&pair.raw, stage.join("payload")).unwrap();
                paths.push(parked_target.clone());
            }
            "stage_target_occupied" => {
                fs::write(pair.output(), b"foreign literal target").unwrap();
                paths.push(pair.output());
            }
            "stage_target_alias" => {
                fs::hard_link(stage.join("payload"), pair.output()).unwrap();
                assert_eq!(
                    identity(&pair.output()),
                    proof.stage.candidate.metadata.file
                );
                paths.push(pair.output());
            }
            "stage_foreign" => fs::write(stage.join("foreign"), b"foreign stage member").unwrap(),
            "stage_mode" => fs::set_permissions(&stage, fs::Permissions::from_mode(0o755)).unwrap(),
            "source_rebound" | "source_raw" => {
                fs::rename(pair.input(), &parked).unwrap();
                symlink(
                    if damage == "source_raw" {
                        OsString::from("different-source-target")
                    } else {
                        pair.raw.clone()
                    },
                    pair.input(),
                )
                .unwrap();
                paths.push(parked.clone());
            }
            "target_rebound" | "target_raw" | "target_missing" => {
                fs::rename(pair.output(), &parked_target).unwrap();
                paths.push(parked_target.clone());
                if damage == "target_missing" {
                    paths.retain(|path| *path != pair.output());
                    absent.push(pair.output());
                } else {
                    symlink(
                        if damage == "target_raw" {
                            OsString::from("different-target")
                        } else {
                            pair.raw.clone()
                        },
                        pair.output(),
                    )
                    .unwrap();
                }
            }
            "hold_missing" | "hold_rebound" => {
                let wrapper = hold.as_ref().unwrap().parent().unwrap();
                fs::rename(wrapper, &parked).unwrap();
                paths.push(parked.clone());
                if damage == "hold_missing" {
                    paths.retain(|path| path != wrapper);
                    absent.push(wrapper.to_path_buf());
                } else {
                    fs::DirBuilder::new().mode(0o700).create(wrapper).unwrap();
                }
            }
            "hold_mode" => fs::set_permissions(
                hold.as_ref().unwrap().parent().unwrap(),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap(),
            "hold_foreign" => fs::write(
                hold.as_ref().unwrap().parent().unwrap().join("foreign"),
                b"foreign held member",
            )
            .unwrap(),
            "hold_item" => symlink(&pair.raw, hold.as_ref().unwrap()).unwrap(),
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
        let result = service.apply_recovery(plan);
        let reused = damage.starts_with("original_");
        assert_eq!(success(&result), reused, "{damage}: {result:?}");
        for (path, state) in before {
            if reused
                && (path == stage
                    || hold
                        .as_ref()
                        .is_some_and(|hold| path == hold.parent().unwrap()))
            {
                continue;
            }
            assert_eq!(snapshot(&path), state, "{damage} at {path:?}");
        }
        for path in absent {
            assert!(!present(&path), "{damage} recreated {path:?}");
        }
        assert_eq!(
            service.get(record.id).unwrap().unwrap().state == OperationState::Completed,
            reused,
            "{damage}"
        );
        pair.protected();
    }
}
#[test]
fn raw_live_absolute_and_dangling_targets_are_not_followed() {
    for mode in ["raw", "absolute", "relative"] {
        let pair = Pair::with_base(Path::new("/dev/shm"), mode);
        let a = snapshot(&pair.source.0.join("protected"));
        let b = snapshot(&pair.target.0.join("protected"));
        pair.child("unlinked");
        let service = OperationService::new(pair.source.open());
        let record = service.list(OperationId(0), 10).unwrap().remove(0);
        let output = identity(&pair.output());
        assert!(success(&service.apply_recovery(approve(&service, &record))));
        pair.output_is_raw();
        assert_eq!(identity(&pair.output()), output);
        assert_eq!(snapshot(&pair.source.0.join("protected")), a);
        assert_eq!(snapshot(&pair.target.0.join("protected")), b);
        pair.protected();
    }
}
#[test]
fn symlink_missing_source_without_delete_marker_or_new_proof_and_same_source_original_refuse() {
    for cut in ["old_marker", "prepared", "delete_started"] {
        let pair = Pair::new();
        pair.child(cut);
        let service = OperationService::new(pair.source.open());
        let record = service.list(OperationId(0), 10).unwrap().remove(0);
        let hold = &record
            .mutation_progress
            .move_retirement
            .as_ref()
            .unwrap()
            .path;
        if cut == "prepared" {
            assert!(
                !record
                    .mutation_progress
                    .move_hold_binding
                    .unwrap()
                    .deletion_started
            );
            fs::remove_file(hold).unwrap();
        } else if cut == "delete_started" {
            fs::rename(hold, pair.input()).unwrap();
            assert_eq!(identity(&pair.input()), record.intent.sources[0].identity);
        } else {
            assert!(record.move_symlink.as_ref().unwrap().retirement.is_none());
            assert!(!present(hold));
        }
        let target = snapshot(&pair.output());
        let original = present(&pair.input()).then(|| snapshot(&pair.input()));
        if let Some(plan) = service.prepare_held_move_recovery(record.id).unwrap() {
            assert!(!success(&service.apply_recovery(plan)));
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
#[test]
#[ignore = "requires explicit disposable mounted target and offline/online control script"]
fn pending_symlink_unlink_refuses_offline_block_target_then_recovers_after_online() {
    let base = PathBuf::from(
        std::env::var_os("JWM_FILES_BLOCK_FAULT_MOUNT").expect("provide disposable mount"),
    );
    let control = PathBuf::from(
        std::env::var_os("JWM_FILES_BLOCK_FAULT_CONTROL").expect("provide explicit control script"),
    );
    assert!(base.is_absolute() && control.is_absolute());
    let pair = Pair::with_base(&base, "raw");
    pair.child("unlinked");
    let service = OperationService::new(pair.source.open());
    let record = service.list(OperationId(0), 10).unwrap().remove(0);
    let plan = approve(&service, &record);
    let output = snapshot(&pair.output());
    assert!(
        Command::new(&control)
            .arg("offline")
            .env("JWM_FILES_BLOCK_FAULT_FIXTURE_TARGET", &pair.target.0)
            .status()
            .unwrap()
            .success()
    );
    let result = service.apply_recovery(plan.clone());
    assert!(!success(&result), "offline target: {result:?}");
    assert_ne!(
        service.get(record.id).unwrap().unwrap().state,
        OperationState::Completed
    );
    assert!(
        Command::new(&control)
            .arg("online")
            .env("JWM_FILES_BLOCK_FAULT_FIXTURE_TARGET", &pair.target.0)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(snapshot(&pair.output()), output);
    let fresh = approve(&service, &service.get(record.id).unwrap().unwrap());
    assert!(success(&service.apply_recovery(fresh.clone())));
    assert!(service.apply_recovery(fresh).is_err());
    assert!(service.apply_recovery(plan).is_err());
    assert_eq!(snapshot(&pair.output()), output);
    pair.output_is_raw();
    pair.protected();
}
