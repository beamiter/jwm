//! Native consent repairs one synced batch child without replaying its rename.
use super::{RECOVERY_TITLE, TITLE};
use crate::{copy_operations::Client, operation_history, trash_ui::display_path};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{
    DirectoryHandle, FileIdentity, FileKind, RenameBatchRule, RenameBatchSource,
    open_files_operation_state_root, plan_rename_batch,
};
use jwm_file_ops::{
    Destination, FileReference, MutationEffect, MutationExecution, NamespaceOutput,
    NamespaceReversalEvidence, OperationIntent, OperationKind, OperationService, OperationState,
    OperationStore,
};
use std::{
    ffi::OsString,
    fs,
    os::unix::{
        ffi::OsStringExt,
        fs::{DirBuilderExt, MetadataExt},
    },
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn identity(path: &Path) -> FileIdentity {
    let m = fs::symlink_metadata(path).unwrap();
    FileIdentity {
        device: m.dev(),
        inode: m.ino(),
    }
}
fn descendants(root: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut found = vec![root.clone()];
    let mut child = root.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        found.extend(descendants(&widget));
    }
    found
}
#[track_caller]
fn until(mut ready: impl FnMut() -> bool, reason: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "batch member consent timed out: {reason}"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}
fn confirmation() -> Option<gtk::Dialog> {
    gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Dialog>().ok())
        .find(|dialog| dialog.is_mapped() && dialog.title().as_deref() == Some(RECOVERY_TITLE))
}

#[test]
#[ignore = "requires a private native display and isolated session bus; run in its own process"]
fn native_history_finishes_synced_batch_member_only_after_exact_consent() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "jwm-batch-member-consent-{}-{stamp}",
        std::process::id()
    )));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let home = fixture.0.join("home");
    let source = fixture.0.join(OsString::from_vec(b"names-%\x80".to_vec()));
    for path in [&home, &source] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    let names = [
        OsString::from_vec(b"first-%\x80".to_vec()),
        OsString::from_vec(b"second-%\x81".to_vec()),
    ];
    for name in &names {
        fs::write(source.join(name), name.as_encoded_bytes()).unwrap();
    }
    let entries: Vec<_> = names
        .iter()
        .map(|name| RenameBatchSource {
            name: name.clone(),
            identity: identity(&source.join(name)),
            kind: FileKind::Regular,
        })
        .collect();
    let plan = plan_rename_batch(
        &entries,
        &RenameBatchRule {
            prefix: "renamed-".into(),
            ..Default::default()
        },
    )
    .unwrap();
    let index = plan.execution_order()[0];
    let next = plan.execution_order()[1];
    let entry = &plan.entries()[index];
    let untouched = &plan.entries()[next];
    let old = source.join(&entry.source.name);
    let new = source.join(&entry.target);
    let moved_identity = identity(&old);
    let untouched_identity = identity(&source.join(&untouched.source.name));
    let parent_dir = DirectoryHandle::open(&source).unwrap();
    let state = open_files_operation_state_root(Some(&home), None, true).unwrap();
    let service = Arc::new(OperationService::new(OperationStore::open(&state).unwrap()));
    let session = service.begin_rename_batch(&parent_dir, &plan).unwrap();
    let batch = session.id();
    let database = jwm_file_ops::canonical_journal_parent(&state)
        .unwrap()
        .join("jwm-files-operations-v1/operations.sqlite3");
    let faults = rusqlite::Connection::open(database).unwrap();
    faults.execute_batch("CREATE TRIGGER reject_member_completion BEFORE UPDATE OF state ON operations WHEN NEW.state=4 AND EXISTS(SELECT 1 FROM rename_batch_members WHERE operation_id=NEW.id) BEGIN SELECT RAISE(ABORT,'native synced batch child fixture'); END;").unwrap();
    let result = session
        .execute_member(
            OperationIntent {
                kind: OperationKind::Rename,
                sources: vec![FileReference {
                    path: old.clone(),
                    identity: moved_identity,
                }],
                destination: Some(Destination {
                    directory: FileReference {
                        path: source.clone(),
                        identity: parent_dir.identity(),
                    },
                    name: Some(entry.target.clone()),
                }),
            },
            "native synced batch child",
            |_| {
                let receipt = parent_dir
                    .rename_child_recorded(
                        &source,
                        &entry.source.name,
                        entry.source.identity,
                        &entry.target,
                    )
                    .unwrap()
                    .unwrap();
                parent_dir.sync_entries().unwrap();
                let output = receipt.observe_current(&parent_dir).unwrap();
                (
                    MutationExecution {
                        value: (),
                        effect: MutationEffect::Completed,
                        detail: "real rename and namespace sync".into(),
                    },
                    Some(NamespaceOutput {
                        name: entry.target.clone(),
                        identity: moved_identity,
                    }),
                    Some(NamespaceReversalEvidence {
                        original_parent: parent_dir.identity(),
                        output,
                    }),
                )
            },
        )
        .unwrap();
    assert!(result.record_error.is_some());
    let child = result.id;
    faults
        .execute_batch("DROP TRIGGER reject_member_completion")
        .unwrap();
    drop(faults);
    drop(session);
    drop(service);
    let observer = OperationService::new(OperationStore::open_existing(&state).unwrap().unwrap());
    let pending = observer.get(child).unwrap().unwrap();
    assert_eq!(pending.state, OperationState::Committing);
    let root_before = observer.get(batch).unwrap().unwrap();
    assert_eq!(identity(&new), moved_identity);
    assert!(!old.exists());
    // A replay would encounter this unrelated original-name occupant.
    fs::write(&old, b"foreign original-name occupant").unwrap();
    let foreign = identity(&old);
    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.BatchMemberConsentAcceptance")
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
    let button = |caption: &str| {
        descendants(popup.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
            .find(|button| button.label().as_deref() == Some(caption))
    };
    let status = descendants(popup.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
        .find(|label| label.widget_name() == "jwm-files-operation-history-status")
        .unwrap();
    let choose = || {
        until(
            || button("补记已同步改名成员").is_some_and(|button| button.is_sensitive()),
            "synced member repair offered",
        );
        button("补记已同步改名成员").unwrap().emit_clicked();
        until(|| confirmation().is_some(), "member confirmation mapped");
        let dialog = confirmation().unwrap();
        let text = descendants(dialog.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
            .find(|label| label.widget_name() == "jwm-files-operation-recovery-description")
            .unwrap()
            .text();
        assert!(text.contains(&format!("#{}", batch.0)));
        assert!(text.contains(&format!("#{}", child.0)));
        assert!(text.contains(&display_path(old.as_os_str())));
        assert!(text.contains(&display_path(new.as_os_str())));
        assert!(text.contains("仅更新操作记录"));
        dialog
    };
    let snapshot = observer.list(jwm_file_ops::OperationId(0), 100).unwrap();
    choose().response(gtk::ResponseType::Cancel);
    until(
        || status.text() == "补记已同步改名成员已取消。",
        "cancelled repair reported",
    );
    assert_eq!(
        observer.list(jwm_file_ops::OperationId(0), 100).unwrap(),
        snapshot
    );
    assert_eq!(identity(&old), foreign);
    assert_eq!(identity(&new), moved_identity);
    choose().response(gtk::ResponseType::Accept);
    until(
        || {
            observer.get(child).unwrap().unwrap().state == OperationState::Completed
                && status.text().contains("已补记已同步改名成员")
        },
        "journal-only member repair completed",
    );
    assert_eq!(identity(&old), foreign);
    assert_eq!(fs::read(&old).unwrap(), b"foreign original-name occupant");
    assert_eq!(identity(&new), moved_identity);
    assert_eq!(
        fs::read(&new).unwrap(),
        entry.source.name.as_encoded_bytes()
    );
    assert_eq!(
        identity(&source.join(&untouched.source.name)),
        untouched_identity
    );
    assert!(!source.join(&untouched.target).exists());
    assert_eq!(
        observer.get(batch).unwrap().unwrap(),
        root_before,
        "member repair does not finish parent group"
    );
    let review = observer.inspect_rename_batch(batch).unwrap().unwrap();
    assert!(review.members[0].is_confirmed());
    assert!(review.members[1].operation.is_none());
    until(
        || button("结束批量重命名记录").is_some_and(|button| button.is_sensitive()),
        "separate parent finish remains explicit",
    );
    assert!(button("补记已同步改名成员").is_none());
    popup.close();
    parent.close();
}
