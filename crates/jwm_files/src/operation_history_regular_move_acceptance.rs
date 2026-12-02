//! Actual cross-mount regular move interruption followed by explicit GTK consent.
use super::{RECOVERY_TITLE, TITLE};
use crate::{copy_operations::Client, operation_history, trash_ui::display_path};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{
    Cancellation, CopyProgress, DirectoryHandle, FileIdentity, MoveCheckpoint, RegularMoveSource,
    file_sha256, move_regular_across_mounts_resumable_with_receipt,
    open_files_operation_state_root,
};
use jwm_file_ops::{
    Destination, FileReference, OperationId, OperationIntent, OperationKind, OperationService,
    OperationState, OperationStore,
};
use std::{
    ffi::OsString,
    fs,
    io::Write,
    os::unix::{
        ffi::OsStringExt,
        fs::{DirBuilderExt, MetadataExt},
    },
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const SELECTOR: &str = "operation_history::regular_move_acceptance::native_history_resumes_regular_move_after_explicit_consent";
const CHILD_ROOT: &str = "JWM_HISTORY_REGULAR_MOVE_ACCEPTANCE_ROOT";
const SIZE: u64 = 24 * 1024 * 1024 + 257;
const PREFIX: u64 = 16 * 1024 * 1024;

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn source_name() -> OsString {
    OsString::from_vec(b"source-%\x80.bin".to_vec())
}
fn target_name() -> OsString {
    source_name()
}
fn identity(path: &Path) -> FileIdentity {
    let metadata = fs::symlink_metadata(path).unwrap();
    FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    }
}
fn descendants(root: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut found = vec![root.clone()];
    let mut next = root.first_child();
    while let Some(child) = next {
        next = child.next_sibling();
        found.extend(descendants(&child));
    }
    found
}
#[track_caller]
fn until(mut ready: impl FnMut() -> bool) {
    let caller = std::panic::Location::caller();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready() {
        if Instant::now() >= deadline {
            let labels = gtk::Window::list_toplevels()
                .into_iter()
                .flat_map(|widget| descendants(&widget))
                .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                .map(|label| label.text().to_string())
                .collect::<Vec<_>>();
            panic!("copy resume consent timed out at {caller}; labels {labels:?}");
        }
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        thread::sleep(Duration::from_millis(4));
    }
}

fn interrupted_worker(root: &Path) -> ! {
    let home = root.join("home");
    let source_path = root.join("source");
    let target_path = PathBuf::from(std::env::var_os("JWM_HISTORY_REGULAR_MOVE_TARGET").unwrap());
    let source = DirectoryHandle::open(&source_path).unwrap();
    let target = DirectoryHandle::open(&target_path).unwrap();
    let state = open_files_operation_state_root(Some(&home), None, true).unwrap();
    let service = OperationService::new(OperationStore::open(&state).unwrap());
    let name = source_name();
    let selected = identity(&source_path.join(&name));
    assert_ne!(source.identity().device, target.identity().device);
    let intent = OperationIntent {
        kind: OperationKind::Move,
        sources: vec![FileReference {
            path: source_path.join(&name),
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
    let cut: u8 = std::env::var("JWM_HISTORY_REGULAR_MOVE_HELD")
        .unwrap()
        .parse()
        .unwrap();
    let held_cut = cut != 0;
    let result = service.execute_mutation_reversible::<()>(service.issue_request_key().unwrap(), intent, "native interrupted cross-mount regular move", |journal| {
        let checkpoint = |phase: MoveCheckpoint| {
            let stop = (!held_cut && matches!(&phase, MoveCheckpoint::RegularStaging {stage, ..} if stage.synced_bytes >= PREFIX))
                || (cut == 2 && matches!(&phase, MoveCheckpoint::RegularRetirementUnlinked));
            jwm_file_ops::record_move_checkpoint(phase, journal, |_| Ok(()))?;
            if stop { std::process::exit(73); }
            Ok(())
        };
        let result = move_regular_across_mounts_resumable_with_receipt(RegularMoveSource {parent:&source, displayed_parent:&source_path, name:&name, identity:selected}, &target, &target_path, &Cancellation::default(), &|progress| {
            if cut == 1 && progress == CopyProgress::Retiring { std::process::exit(73); }
        }, &checkpoint);
        panic!("move finished before saved prefix interruption: {result:?}")
    });
    panic!("move admission failed: {result:?}")
}

#[test]
#[ignore = "requires a private native display and isolated session bus"]
fn native_history_resumes_regular_move_after_explicit_consent() {
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        interrupted_worker(Path::new(&root));
    }
    run_scenario(0);
    run_scenario(1);
    run_scenario(2);
}

fn run_scenario(cut: u8) {
    let held = cut != 0;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(
        std::env::temp_dir().join(format!("jwm-history-resume-{}-{stamp}", std::process::id())),
    );
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let home = fixture.0.join("home");
    let source_dir = fixture.0.join("source");
    let target_fixture = Fixture(Path::new("/dev/shm").join(fixture.0.file_name().unwrap()));
    let target_dir = target_fixture.0.clone();
    for path in [&home, &source_dir, &target_dir] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    let source = source_dir.join(source_name());
    let target = target_dir.join(target_name());
    let mut file = fs::File::create(&source).unwrap();
    let mut buffer = vec![0; 1024 * 1024];
    let mut offset = 0;
    while offset < SIZE {
        let count = buffer.len().min((SIZE - offset) as usize);
        for (index, byte) in buffer[..count].iter_mut().enumerate() {
            *byte = ((offset + index as u64) % 251) as u8;
        }
        file.write_all(&buffer[..count]).unwrap();
        offset += count as u64;
    }
    file.sync_all().unwrap();
    drop(file);
    let source_identity = identity(&source);
    let expected = file_sha256(&source, source_identity, &Cancellation::default()).unwrap();
    let mut child = Command::new("/proc/self/exe");
    child
        .args([SELECTOR, "--exact", "--ignored", "--nocapture"])
        .env(CHILD_ROOT, &fixture.0)
        .env("JWM_HISTORY_REGULAR_MOVE_TARGET", &target_dir);
    child.env("JWM_HISTORY_REGULAR_MOVE_HELD", cut.to_string());
    let exit = child.status().unwrap();
    assert_eq!(exit.code(), Some(73));
    let state = open_files_operation_state_root(Some(&home), None, false).unwrap();
    let observer = OperationStore::open_existing(&state).unwrap().unwrap();
    let before = observer.list(OperationId(0), 10).unwrap().remove(0);
    assert_eq!(before.state, OperationState::Committing);
    assert!(before.move_regular.is_some());
    let saved = before.copy_staging.as_ref().unwrap();
    assert_eq!(saved.stage.source.metadata.size, SIZE);
    let payload = if held {
        assert_eq!(saved.stage.synced_bytes, SIZE);
        assert!(!source.exists());
        assert_eq!(identity(&target), saved.stage.payload_identity);
        let hold = before.mutation_progress.move_retirement.as_ref().unwrap();
        let binding = before.mutation_progress.move_hold_binding.unwrap();
        assert_eq!(identity(hold.path.parent().unwrap()), binding.hold_parent);
        assert_eq!(binding.deletion_started, cut == 2);
        if cut == 2 {
            let evidence = before.regular_retirement.as_ref().unwrap();
            assert_eq!(evidence.source.metadata.file, source_identity);
            assert!(!before.move_regular.unwrap().source_retired);
            assert!(!hold.path.exists());
            assert_eq!(
                fs::read_dir(hold.path.parent().unwrap()).unwrap().count(),
                0
            );
        } else {
            assert_eq!(identity(&hold.path), source_identity);
        }
        hold.path.clone()
    } else {
        assert!(saved.stage.synced_bytes >= PREFIX && saved.stage.synced_bytes < SIZE);
        let wrapper = target_dir.join(&saved.stage.staging_name);
        assert_eq!(identity(&wrapper), saved.stage.staging_identity);
        assert_eq!(fs::metadata(&wrapper).unwrap().mode() & 0o777, 0o700);
        let payload = wrapper.join("payload");
        assert_eq!(identity(&payload), saved.stage.payload_identity);
        assert_eq!(fs::metadata(&payload).unwrap().nlink(), 1);
        assert_eq!(fs::metadata(&payload).unwrap().mode() & 0o777, 0o600);
        assert!(!target.exists());
        payload
    };
    let retained_identity = if cut == 2 {
        None
    } else {
        Some(identity(&payload))
    };
    let stage_digest = retained_identity.map(|identity| {
        file_sha256(&payload, identity, &Cancellation::default())
            .unwrap()
            .hex()
    });
    let action_label = if held {
        "继续移动保留的源"
    } else {
        "继续移动普通文件"
    };

    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id(match cut {
            0 => "org.jwm.Files.RegularMoveConsentAcceptance",
            1 => "org.jwm.Files.HeldMoveConsentAcceptance",
            _ => "org.jwm.Files.PendingUnlinkMoveConsentAcceptance",
        })
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let parent = gtk::ApplicationWindow::new(&app);
    operation_history::install(&parent, Arc::new(Client::for_profile(&home, None)));
    parent.present();
    gtk::prelude::WidgetExt::activate_action(&parent, "win.operation-history", None).unwrap();
    let popup = gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
        .find(|window| window.is_visible() && window.title().as_deref() == Some(TITLE))
        .unwrap();
    let resumes = || {
        descendants(popup.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
            .filter(|button| {
                button.widget_name() == "jwm-files-operation-history-recover"
                    && button.label().as_deref() == Some(action_label)
            })
            .collect::<Vec<_>>()
    };
    let refresh = descendants(popup.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
        .find(|button| button.label().as_deref() == Some("返回首页并刷新"))
        .unwrap();
    let status = descendants(popup.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
        .find(|label| label.widget_name() == "jwm-files-operation-history-status")
        .unwrap();
    let confirmation = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Dialog>().ok())
            .find(|dialog| dialog.is_visible() && dialog.title().as_deref() == Some(RECOVERY_TITLE))
    };
    until(|| refresh.is_sensitive() && resumes().len() == 1 && resumes()[0].is_sensitive());
    let restores = || {
        descendants(popup.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
            .filter(|button| button.label().as_deref() == Some("恢复保留的源"))
            .collect::<Vec<_>>()
    };
    if cut == 1 {
        assert_eq!(restores().len(), 1);
        assert!(restores()[0].is_sensitive());
    } else if cut == 2 {
        assert!(restores().is_empty());
    }
    resumes()[0].emit_clicked();
    until(|| confirmation().is_some());
    let dialog = confirmation().unwrap();
    let description = descendants(dialog.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
        .find(|label| label.widget_name() == "jwm-files-operation-recovery-description")
        .unwrap()
        .text();
    assert!(description.contains(&display_path(source.as_os_str())));
    assert!(description.contains(&display_path(target.as_os_str())));
    if held {
        assert!(description.contains(&display_path(payload.as_os_str())));
        if cut == 2 {
            assert!(description.contains("上次的源删除待核验"));
        }
    } else {
        assert!(
            description.contains(
                glib::format_size_full(saved.stage.synced_bytes, glib::FormatSizeFlags::IEC_UNITS)
                    .as_str()
            )
        );
        assert!(
            description
                .contains(glib::format_size_full(SIZE, glib::FormatSizeFlags::IEC_UNITS).as_str())
        );
    }
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    dialog.response(gtk::ResponseType::Cancel);
    until(|| refresh.is_sensitive() && resumes().len() == 1 && resumes()[0].is_sensitive());
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    if let Some(identity) = retained_identity {
        assert_eq!(
            file_sha256(&payload, identity, &Cancellation::default())
                .unwrap()
                .hex(),
            *stage_digest.as_ref().unwrap()
        );
        assert_eq!(self::identity(&payload), identity);
    } else {
        assert!(!payload.exists());
        let binding = before.mutation_progress.move_hold_binding.unwrap();
        assert_eq!(identity(payload.parent().unwrap()), binding.hold_parent);
        assert_eq!(fs::read_dir(payload.parent().unwrap()).unwrap().count(), 0);
        assert_eq!(
            file_sha256(
                &target,
                saved.stage.payload_identity,
                &Cancellation::default()
            )
            .unwrap()
            .hex(),
            expected.hex()
        );
    }
    if held {
        assert_eq!(identity(&target), saved.stage.payload_identity);
        assert_eq!(restores().len(), usize::from(cut == 1));
    } else {
        assert!(!target.exists());
    }
    dialog.response(gtk::ResponseType::Accept);
    for _ in 0..32 {
        glib::MainContext::default().iteration(false);
    }
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    resumes()[0].emit_clicked();
    until(|| confirmation().is_some());
    let dialog = confirmation().unwrap();
    dialog.response(gtk::ResponseType::Accept);
    until(|| refresh.is_sensitive() && status.text() == "普通文件移动已完成。");
    let completed = observer.get(before.id).unwrap().unwrap();
    assert_eq!(completed.state, OperationState::Completed);
    assert_eq!(observer.list(OperationId(0), 10).unwrap().len(), 1);
    assert_eq!(identity(&target), saved.stage.payload_identity);
    assert_eq!(fs::metadata(&target).unwrap().size(), SIZE);
    assert!(!source.exists());
    assert_eq!(
        file_sha256(&target, identity(&target), &Cancellation::default())
            .unwrap()
            .hex(),
        expected.hex()
    );
    assert!(!payload.exists());
    assert!(resumes().is_empty());
    if held {
        assert!(restores().is_empty());
    }
    dialog.response(gtk::ResponseType::Accept);
    for _ in 0..32 {
        glib::MainContext::default().iteration(false);
    }
    assert_eq!(observer.get(before.id).unwrap(), Some(completed));
    assert_eq!(identity(&target), saved.stage.payload_identity);
    popup.close();
    parent.close();
}
