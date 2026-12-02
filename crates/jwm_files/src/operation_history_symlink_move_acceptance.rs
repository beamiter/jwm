//! Native confirmation after real no-follow symlink publication/unlink exits.
use super::{RECOVERY_TITLE, TITLE};
use crate::{copy_operations::Client, operation_history, trash_ui::display_path};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{
    Cancellation, DirectoryHandle, FileIdentity, MoveCheckpoint, RegularMoveSource,
    move_symlink_across_mounts_resumable_with_receipt, open_files_operation_state_root,
};
use jwm_file_ops::{
    Destination, FileReference, OperationId, OperationIntent, OperationKind, OperationService,
    OperationState, OperationStore,
};
use std::{
    ffi::OsString,
    fs,
    os::unix::{
        ffi::OsStringExt,
        fs::{DirBuilderExt, MetadataExt, symlink},
    },
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
const SELECTOR: &str = "operation_history::symlink_move_acceptance::native_history_resumes_raw_symlink_move_after_process_exit";
const CHILD_ROOT: &str = "JWM_HISTORY_SYMLINK_MOVE_ROOT";
fn raw_target() -> OsString {
    OsString::from_vec(b"../opaque-\xff/dangling".to_vec())
}
fn present(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => panic!("lstat {path:?}: {error}"),
    }
}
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
            panic!("symlink move consent timed out at {caller}; labels {labels:?}");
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
    let source_path = root.join("source");
    let target_path = PathBuf::from(std::env::var_os("JWM_HISTORY_SYMLINK_MOVE_TARGET").unwrap());
    let cut = std::env::var("JWM_HISTORY_SYMLINK_MOVE_CUT").unwrap();
    let parent = DirectoryHandle::open(&source_path).unwrap();
    let target = DirectoryHandle::open(&target_path).unwrap();
    assert_ne!(parent.identity().device, target.identity().device);
    let source = source_path.join(source_name());
    let state = open_files_operation_state_root(Some(&root.join("home")), None, true).unwrap();
    let service = OperationService::new(OperationStore::open(&state).unwrap());
    let name = source_name();
    let selected = identity(&source);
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
            name: Some(name.clone()),
        }),
    };
    let result = service.execute_mutation_reversible::<()>(
        service.issue_request_key().unwrap(),
        intent,
        "native interrupted literal symlink move",
        |persist| {
            let checkpoint = |event: MoveCheckpoint| {
                let stop = match &event {
                    MoveCheckpoint::SymlinkStaging(_) => cut == "stage",
                    MoveCheckpoint::SymlinkPublished => cut == "published",
                    MoveCheckpoint::SymlinkRetirementUnlinked => cut == "unlinked",
                    _ => false,
                };
                jwm_file_ops::record_move_checkpoint(event, persist, |_| {
                    panic!("cross-volume link cannot grant reversal")
                })?;
                if stop {
                    std::process::exit(73);
                }
                Ok(())
            };
            let value = move_symlink_across_mounts_resumable_with_receipt(
                RegularMoveSource {
                    parent: &parent,
                    displayed_parent: &source_path,
                    name: &name,
                    identity: selected,
                },
                &target,
                &target_path,
                &Cancellation::default(),
                &|_| {},
                &checkpoint,
            );
            panic!("symlink missed native cut: {value:?}")
        },
    );
    panic!("symlink admission failed: {result:?}")
}
#[test]
#[ignore = "requires a private native display and isolated session bus"]
fn native_history_resumes_raw_symlink_move_after_process_exit() {
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        interrupted_worker(Path::new(&root));
    }
    for cut in ["stage", "published", "unlinked"] {
        run_scenario(cut);
    }
}
fn run_scenario(cut: &str) {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "jwm-native-symlink-move-{}-{stamp}",
        std::process::id()
    )));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let home = fixture.0.join("home");
    let source_parent = fixture.0.join("source");
    let target_fixture = Fixture(Path::new("/dev/shm").join(fixture.0.file_name().unwrap()));
    for path in [&home, &source_parent, &target_fixture.0] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    let source = source_parent.join(source_name());
    let target = target_fixture.0.join(target_name());
    let raw = raw_target();
    symlink(&raw, &source).unwrap();
    let original = identity(&source);
    fs::write(source_parent.join("protected"), b"source victim unchanged").unwrap();
    fs::write(
        target_fixture.0.join("protected"),
        b"target victim unchanged",
    )
    .unwrap();
    let status = Command::new("/proc/self/exe")
        .args([SELECTOR, "--exact", "--ignored", "--nocapture"])
        .env(CHILD_ROOT, &fixture.0)
        .env("JWM_HISTORY_SYMLINK_MOVE_TARGET", &target_fixture.0)
        .env("JWM_HISTORY_SYMLINK_MOVE_CUT", cut)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(73));
    let state = open_files_operation_state_root(Some(&home), None, false).unwrap();
    let observer = OperationStore::open_existing(&state).unwrap().unwrap();
    let before = observer.list(OperationId(0), 10).unwrap().remove(0);
    assert_eq!(before.state, OperationState::Committing);
    let proof = before.move_symlink.as_ref().unwrap();
    assert_eq!(proof.stage.evidence.target, raw);
    assert_eq!(proof.stage.evidence.source.metadata.file, original);
    assert!(!proof.source_retired);
    let candidate = proof.stage.candidate.metadata.file;
    let stage = target_fixture.0.join(&proof.stage.wrapper_name);
    let observed = if cut == "stage" {
        assert!(!present(&target));
        assert_eq!(identity(&stage), proof.stage.wrapper_identity);
        stage.join("payload")
    } else {
        if cut == "published" {
            assert_eq!(identity(&stage), proof.stage.wrapper_identity);
            fs::remove_dir(&stage).unwrap();
        }
        target.clone()
    };
    assert_eq!(identity(&observed), candidate);
    assert_eq!(fs::read_link(&observed).unwrap().into_os_string(), raw);
    let hold = before
        .mutation_progress
        .move_retirement
        .as_ref()
        .map(|entry| entry.path.clone());
    if cut == "unlinked" {
        let hold = hold.as_ref().unwrap();
        assert!(proof.retirement.is_some());
        assert!(
            before
                .mutation_progress
                .move_hold_binding
                .unwrap()
                .deletion_started
        );
        assert!(!present(hold) && !present(&source));
        assert_eq!(fs::read_dir(hold.parent().unwrap()).unwrap().count(), 0);
    } else {
        assert_eq!(identity(&source), original);
    }
    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id(match cut {
            "stage" => "org.jwm.Files.SymlinkStageConsentAcceptance",
            "published" => "org.jwm.Files.SymlinkPublishedConsentAcceptance",
            _ => "org.jwm.Files.SymlinkUnlinkConsentAcceptance",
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
    let label = if cut == "unlinked" {
        "继续移动保留的符号链接"
    } else {
        "继续移动符号链接"
    };
    let actions = || {
        descendants(popup.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
            .filter(|button| {
                button.widget_name() == "jwm-files-operation-history-recover"
                    && button.label().as_deref() == Some(label)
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
    until(|| refresh.is_sensitive() && actions().len() == 1 && actions()[0].is_sensitive());
    actions()[0].emit_clicked();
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
    assert!(description.contains("链接目标"));
    assert!(description.contains(&display_path(&raw)));
    if let Some(hold) = &hold {
        assert!(description.contains(&display_path(hold.as_os_str())));
    }
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    dialog.response(gtk::ResponseType::Cancel);
    until(|| refresh.is_sensitive() && actions().len() == 1 && actions()[0].is_sensitive());
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    assert_eq!(identity(&observed), candidate);
    assert_eq!(fs::read_link(&observed).unwrap().into_os_string(), raw);
    if cut == "unlinked" {
        let hold = hold.as_ref().unwrap();
        assert!(!present(hold) && !present(&source));
        assert_eq!(
            identity(hold.parent().unwrap()),
            before
                .mutation_progress
                .move_hold_binding
                .unwrap()
                .hold_parent
        );
        assert_eq!(fs::read_dir(hold.parent().unwrap()).unwrap().count(), 0);
    } else {
        assert_eq!(identity(&source), original);
        assert_eq!(fs::read_link(&source).unwrap().into_os_string(), raw);
    }
    dialog.response(gtk::ResponseType::Accept);
    for _ in 0..32 {
        glib::MainContext::default().iteration(false);
    }
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    actions()[0].emit_clicked();
    until(|| confirmation().is_some());
    let dialog = confirmation().unwrap();
    dialog.response(gtk::ResponseType::Accept);
    until(|| refresh.is_sensitive() && status.text() == "符号链接移动已完成。");
    let complete = observer.get(before.id).unwrap().unwrap();
    assert_eq!(complete.state, OperationState::Completed);
    assert!(complete.move_symlink.as_ref().unwrap().source_retired);
    assert_eq!(complete.move_symlink.as_ref().unwrap().stage, proof.stage);
    assert_eq!(observer.list(OperationId(0), 10).unwrap().len(), 1);
    assert!(!present(&source));
    assert_eq!(identity(&target), candidate);
    assert_eq!(fs::read_link(&target).unwrap().into_os_string(), raw);
    assert!(
        fs::symlink_metadata(&target)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(actions().is_empty());
    assert_eq!(
        fs::read(source_parent.join("protected")).unwrap(),
        b"source victim unchanged"
    );
    assert_eq!(
        fs::read(target_fixture.0.join("protected")).unwrap(),
        b"target victim unchanged"
    );
    dialog.response(gtk::ResponseType::Accept);
    for _ in 0..32 {
        glib::MainContext::default().iteration(false);
    }
    assert_eq!(observer.get(before.id).unwrap(), Some(complete));
    assert_eq!(identity(&target), candidate);
    popup.close();
    parent.close();
}
