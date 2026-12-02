//! Explicit journal-only completion after a real synced copy and terminal write failure.
use super::{RECOVERY_TITLE, TITLE};
use crate::{copy_operations::Client, operation_history, trash_ui::display_path};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{
    Cancellation, CopyDestination, CopyProgress, CopySource, DirectoryHandle, FileIdentity,
    file_sha256, open_files_operation_state_root,
};
use jwm_file_ops::{
    CancellationOrigin, LocalCopyError, LocalCopyFilesystemOutcome, LocalCopyRequest, OperationId,
    OperationService, OperationState, OperationStore,
};
use std::{
    ffi::OsString,
    fs,
    os::unix::{
        ffi::OsStringExt,
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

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
            panic!("copy publication consent timed out at {caller}; labels {labels:?}");
        }
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        thread::sleep(Duration::from_millis(4));
    }
}

#[test]
#[ignore = "requires a private native display and isolated session bus"]
fn native_history_finishes_synced_copy_with_offline_directories_after_consent() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "jwm-copy-publication-consent-{}-{stamp}",
        std::process::id()
    )));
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
    let source_path = source_dir.join(source_name());
    let target_path = target_dir.join(target_name());
    fs::write(
        &source_path,
        b"durably published copy requires only explicit journal completion",
    )
    .unwrap();
    let source = DirectoryHandle::open(&source_dir).unwrap();
    let target = DirectoryHandle::open(&target_dir).unwrap();
    let state = open_files_operation_state_root(Some(&home), None, true).unwrap();
    let service = OperationService::new(OperationStore::open(&state).unwrap());
    let database = jwm_file_ops::canonical_journal_parent(&state)
        .unwrap()
        .join("jwm-files-operations-v1/operations.sqlite3");
    let faults = rusqlite::Connection::open(database).unwrap();
    faults.execute_batch("CREATE TRIGGER stop_copy_completion BEFORE UPDATE OF state ON operations WHEN new.state=4 BEGIN SELECT RAISE(ABORT,'native synced copy fixture'); END").unwrap();
    let source_leaf = source_name();
    let target_leaf = target_name();
    let result = service.execute_resumable_local_copy(
        LocalCopyRequest {
            request_key: service.issue_request_key().unwrap(),
            source: CopySource {
                parent: &source,
                displayed_parent: &source_dir,
                name: &source_leaf,
                expected_file: identity(&source_path),
            },
            destination: CopyDestination {
                displayed_parent: &target_dir,
                name: &target_leaf,
            },
            target: &target,
            journal_paths: None,
            cancellation_origin: CancellationOrigin::User,
        },
        &Cancellation::default(),
        &|_| {},
    );
    assert!(
        matches!(result, Err(LocalCopyError::StateUnavailable(failure)) if matches!(failure.filesystem, LocalCopyFilesystemOutcome::Publication(_)))
    );
    let observer = OperationStore::open_existing(&state).unwrap().unwrap();
    let before = observer.list(OperationId(0), 10).unwrap().remove(0);
    assert_eq!(before.state, OperationState::Committing);
    let proof = before.copy_sync.unwrap().observation.unwrap();
    assert_eq!(identity(&target_path), proof.metadata.file);
    let target_identity = identity(&target_path);
    let digest = file_sha256(&target_path, target_identity, &Cancellation::default())
        .unwrap()
        .hex();
    faults
        .execute_batch("DROP TRIGGER stop_copy_completion")
        .unwrap();
    drop(service);
    drop(source);
    drop(target);
    let offline_source = fixture.0.join("offline-source");
    let offline_target = fixture.0.join("offline-target");
    fs::rename(&source_dir, &offline_source).unwrap();
    fs::rename(&target_dir, &offline_target).unwrap();
    assert!(!source_dir.exists() && !target_dir.exists());

    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.CopyPublicationConsentAcceptance")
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
    let actions = |caption: &str| {
        descendants(popup.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
            .filter(|button| {
                button.widget_name() == "jwm-files-operation-history-recover"
                    && button.label().as_deref() == Some(caption)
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
    let finish_actions = || actions("补记已同步的复制");
    until(|| {
        refresh.is_sensitive() && finish_actions().len() == 1 && finish_actions()[0].is_sensitive()
    });
    finish_actions()[0].emit_clicked();
    until(|| confirmation().is_some());
    let dialog = confirmation().unwrap();
    let description = descendants(dialog.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
        .find(|label| label.widget_name() == "jwm-files-operation-recovery-description")
        .unwrap()
        .text();
    assert!(description.contains(&display_path(source_path.as_os_str())));
    assert!(description.contains(&display_path(target_path.as_os_str())));
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    dialog.response(gtk::ResponseType::Cancel);
    until(|| {
        refresh.is_sensitive() && finish_actions().len() == 1 && finish_actions()[0].is_sensitive()
    });
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    dialog.response(gtk::ResponseType::Accept);
    for _ in 0..32 {
        glib::MainContext::default().iteration(false);
    }
    assert_eq!(observer.get(before.id).unwrap(), Some(before.clone()));
    finish_actions()[0].emit_clicked();
    until(|| confirmation().is_some());
    let dialog = confirmation().unwrap();
    dialog.response(gtk::ResponseType::Accept);
    until(|| refresh.is_sensitive() && status.text() == "已补记复制完成状态。");
    let completed = observer.get(before.id).unwrap().unwrap();
    assert_eq!(completed.state, OperationState::Completed);
    assert_eq!(completed.copy_sync, before.copy_sync);
    assert_eq!(completed.copy_staging, before.copy_staging);
    assert_eq!(observer.list(OperationId(0), 10).unwrap().len(), 1);
    assert!(!source_dir.exists() && !target_dir.exists());
    let kept_target = offline_target.join(target_name());
    assert_eq!(identity(&kept_target), target_identity);
    assert_eq!(
        file_sha256(&kept_target, target_identity, &Cancellation::default())
            .unwrap()
            .hex(),
        digest
    );
    assert!(offline_source.join(source_name()).exists());
    assert!(finish_actions().is_empty());
    dialog.response(gtk::ResponseType::Accept);
    for _ in 0..32 {
        glib::MainContext::default().iteration(false);
    }
    assert_eq!(observer.get(before.id).unwrap(), Some(completed));
    assert_eq!(identity(&kept_target), target_identity);

    // Interrupt another real copy after its gate and before the rename.
    let preserved = fixture.0.join("first-completed-copy");
    fs::rename(kept_target, &preserved).unwrap();
    fs::rename(offline_source, &source_dir).unwrap();
    fs::rename(offline_target, &target_dir).unwrap();
    let source = DirectoryHandle::open(&source_dir).unwrap();
    let target = DirectoryHandle::open(&target_dir).unwrap();
    let service = OperationService::new(OperationStore::open(&state).unwrap());
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        service.execute_resumable_local_copy(
            LocalCopyRequest {
                request_key: service.issue_request_key().unwrap(),
                source: CopySource {
                    parent: &source,
                    displayed_parent: &source_dir,
                    name: &source_leaf,
                    expected_file: identity(&source_path),
                },
                destination: CopyDestination {
                    displayed_parent: &target_dir,
                    name: &target_leaf,
                },
                target: &target,
                journal_paths: None,
                cancellation_origin: CancellationOrigin::User,
            },
            &Cancellation::default(),
            &|phase| {
                if phase == CopyProgress::Finalizing {
                    let running = observer.list(before.id, 2).unwrap().remove(0);
                    let staging = running.copy_staging.unwrap();
                    OperationStore::open(&state)
                        .unwrap()
                        .enter_copy_publication(
                            running.id,
                            running.revision,
                            staging.stage.payload_identity,
                        )
                        .unwrap();
                    panic!("intentional interruption before copy publication");
                }
            },
        )
    }));
    assert!(interrupted.is_err());
    let gated = observer.list(before.id, 2).unwrap().remove(0);
    let stage = &gated.copy_staging.as_ref().unwrap().stage;
    let payload = target_dir.join(&stage.staging_name).join("payload");
    assert_eq!(gated.state, OperationState::Committing);
    assert!(gated.copy_sync.unwrap().observation.is_none());
    assert_eq!(identity(&payload), stage.payload_identity);
    assert!(!target_path.exists());

    let continue_actions = || actions("继续发布复制");
    let choose_continue = || {
        until(|| {
            refresh.is_sensitive()
                && continue_actions().len() == 1
                && continue_actions()[0].is_sensitive()
        });
        continue_actions()[0].emit_clicked();
        until(|| confirmation().is_some());
        confirmation().unwrap()
    };
    refresh.emit_clicked();
    let dialog = choose_continue();
    fs::write(&target_path, b"later target occupant").unwrap();
    let occupant = identity(&target_path);
    dialog.response(gtk::ResponseType::Accept);
    until(|| refresh.is_sensitive() && status.text().starts_with("继续发布已停止。"));
    let pending = observer.get(gated.id).unwrap().unwrap();
    assert_eq!(pending.state, OperationState::Committing);
    assert!(pending.copy_sync.unwrap().observation.is_none());
    assert_eq!(identity(&payload), stage.payload_identity);
    assert_eq!(identity(&target_path), occupant);
    assert_eq!(fs::read(&target_path).unwrap(), b"later target occupant");

    fs::rename(&target_path, fixture.0.join("protected-occupant")).unwrap();
    // Model a worker that finished the no-replace rename and lost its empty stage
    // before it could record the destination sync.
    let source_meta = fs::metadata(&source_path).unwrap();
    fs::set_permissions(
        &payload,
        fs::Permissions::from_mode(source_meta.mode() & 0o777),
    )
    .unwrap();
    fs::File::open(&payload)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(source_meta.modified().unwrap()))
        .unwrap();
    assert_eq!(identity(&payload), stage.payload_identity);
    fs::rename(&payload, &target_path).unwrap();
    fs::remove_dir(payload.parent().unwrap()).unwrap();
    let dialog = choose_continue();
    dialog.response(gtk::ResponseType::Accept);
    until(|| refresh.is_sensitive() && status.text() == "复制发布已完成。");
    assert_eq!(
        observer.get(gated.id).unwrap().unwrap().state,
        OperationState::Completed
    );
    assert!(continue_actions().is_empty());
    assert!(!payload.exists());
    assert_eq!(identity(&target_path), stage.payload_identity);
    assert_eq!(
        file_sha256(
            &target_path,
            stage.payload_identity,
            &Cancellation::default()
        )
        .unwrap()
        .hex(),
        digest
    );
    assert_eq!(identity(&preserved), target_identity);
    assert_eq!(identity(&fixture.0.join("protected-occupant")), occupant);
    assert_eq!(observer.list(OperationId(0), 10).unwrap().len(), 2);
    popup.close();
    parent.close();
}
