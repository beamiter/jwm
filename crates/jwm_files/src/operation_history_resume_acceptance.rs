//! Real-process persistent-copy interruption followed by explicit GTK consent.
use super::{RECOVERY_TITLE, RESUME_COPY, TITLE};
use crate::{copy_operations::Client, operation_history, trash_ui::display_path};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{
    Cancellation, CopyDestination, CopyProgress, CopySource, DirectoryHandle, FileIdentity,
    file_sha256, open_files_operation_state_root,
};
use jwm_file_ops::{
    CancellationOrigin, LocalCopyRequest, OperationId, OperationService, OperationState,
    OperationStore,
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

const SELECTOR: &str = "operation_history::resume_acceptance::native_history_resume_recovers_synced_prefix_after_process_exit";
const CHILD_ROOT: &str = "JWM_HISTORY_RESUME_ACCEPTANCE_ROOT";
const SIZE: u64 = 48 * 1024 * 1024 + 257;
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
    OsString::from_vec(b"target-%\x81.bin".to_vec())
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
    let target_path = root.join("target");
    let source = DirectoryHandle::open(&source_path).unwrap();
    let target = DirectoryHandle::open(&target_path).unwrap();
    let state = open_files_operation_state_root(Some(&home), None, true).unwrap();
    let service = OperationService::new(OperationStore::open(&state).unwrap());
    let source_name = source_name();
    let target_name = target_name();
    let result = service.execute_resumable_local_copy(
        LocalCopyRequest {
            request_key: service.issue_request_key().unwrap(),
            source: CopySource {
                parent: &source,
                displayed_parent: &source_path,
                name: &source_name,
                expected_file: identity(&source_path.join(&source_name)),
            },
            destination: CopyDestination {
                displayed_parent: &target_path,
                name: &target_name,
            },
            target: &target,
            journal_paths: None,
            cancellation_origin: CancellationOrigin::System,
        },
        &Cancellation::default(),
        &|progress| {
            if matches!(progress, CopyProgress::Staging { completed, .. } if completed >= PREFIX) {
                let records = service.list(OperationId(0), 10).unwrap();
                if records.iter().any(|record| {
                    record
                        .copy_staging
                        .as_ref()
                        .is_some_and(|saved| saved.stage.synced_bytes >= PREFIX)
                }) {
                    // Bypass every Rust Drop. Only a recorded, fsynced prefix permits
                    // this exit, even if a later uncommitted tail was already written.
                    std::process::exit(73);
                }
            }
        },
    );
    panic!("persistent copy finished before the recorded interruption boundary: {result:?}");
}

#[test]
#[ignore = "requires a private native display and isolated session bus"]
fn native_history_resume_recovers_synced_prefix_after_process_exit() {
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        interrupted_worker(Path::new(&root));
    }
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
    let target_dir = fixture.0.join("target");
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
    let exit = Command::new(std::env::current_exe().unwrap())
        .args([SELECTOR, "--exact", "--ignored", "--nocapture"])
        .env(CHILD_ROOT, &fixture.0)
        .status()
        .unwrap();
    assert_eq!(exit.code(), Some(73));
    let state = open_files_operation_state_root(Some(&home), None, false).unwrap();
    let observer = OperationStore::open_existing(&state).unwrap().unwrap();
    let before = observer.list(OperationId(0), 10).unwrap().remove(0);
    assert_eq!(before.state, OperationState::Running);
    let saved = before.copy_staging.as_ref().unwrap();
    assert!(saved.stage.synced_bytes >= PREFIX && saved.stage.synced_bytes < SIZE);
    assert_eq!(saved.stage.source.metadata.size, SIZE);
    let wrapper = target_dir.join(&saved.stage.staging_name);
    assert_eq!(identity(&wrapper), saved.stage.staging_identity);
    assert_eq!(fs::metadata(&wrapper).unwrap().mode() & 0o777, 0o700);
    let payload = wrapper.join("payload");
    assert_eq!(identity(&payload), saved.stage.payload_identity);
    assert_eq!(fs::metadata(&payload).unwrap().nlink(), 1);
    assert_eq!(fs::metadata(&payload).unwrap().mode() & 0o777, 0o600);
    assert!(!target.exists());
    let stage_digest = file_sha256(
        &payload,
        saved.stage.payload_identity,
        &Cancellation::default(),
    )
    .unwrap()
    .hex();

    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.CopyResumeConsentAcceptance")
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
        .find(|window| window.title().as_deref() == Some(TITLE))
        .unwrap();
    let resumes = || {
        descendants(popup.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
            .filter(|button| {
                button.widget_name() == "jwm-files-operation-history-recover"
                    && button.label().as_deref() == Some(RESUME_COPY)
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
    assert!(description.contains(
        glib::format_size_full(saved.stage.synced_bytes, glib::FormatSizeFlags::IEC_UNITS).as_str()
    ));
    assert!(
        description
            .contains(glib::format_size_full(SIZE, glib::FormatSizeFlags::IEC_UNITS).as_str())
    );
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    dialog.response(gtk::ResponseType::Cancel);
    until(|| refresh.is_sensitive() && resumes().len() == 1 && resumes()[0].is_sensitive());
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    assert_eq!(
        file_sha256(
            &payload,
            saved.stage.payload_identity,
            &Cancellation::default()
        )
        .unwrap()
        .hex(),
        stage_digest
    );
    assert!(!target.exists());
    dialog.response(gtk::ResponseType::Accept);
    for _ in 0..32 {
        glib::MainContext::default().iteration(false);
    }
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    resumes()[0].emit_clicked();
    until(|| confirmation().is_some());
    let dialog = confirmation().unwrap();
    dialog.response(gtk::ResponseType::Accept);
    until(|| refresh.is_sensitive() && status.text() == "续传复制已完成。");
    let completed = observer.get(before.id).unwrap().unwrap();
    assert_eq!(completed.state, OperationState::Completed);
    assert_eq!(observer.list(OperationId(0), 10).unwrap().len(), 1);
    assert_eq!(identity(&target), saved.stage.payload_identity);
    assert_eq!(fs::metadata(&target).unwrap().size(), SIZE);
    let expected = file_sha256(&source, identity(&source), &Cancellation::default()).unwrap();
    assert_eq!(
        file_sha256(&target, identity(&target), &Cancellation::default())
            .unwrap()
            .hex(),
        expected.hex()
    );
    assert!(!payload.exists());
    assert!(resumes().is_empty());
    dialog.response(gtk::ResponseType::Accept);
    for _ in 0..32 {
        glib::MainContext::default().iteration(false);
    }
    assert_eq!(observer.get(before.id).unwrap(), Some(completed));
    assert_eq!(identity(&target), saved.stage.payload_identity);
    popup.close();
    parent.close();
}
