//! Explicit persistent History Undo/Redo for an exact native dependency chain.
use super::{REVERSAL_TITLE, TITLE};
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
        .find(|dialog| dialog.is_mapped() && dialog.title().as_deref() == Some(REVERSAL_TITLE))
}

#[test]
#[ignore = "requires a private native display and isolated session bus; run in its own process"]
fn native_history_batch_undo_redo_reopens_exact_raw_dependency_chain() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "jwm-batch-reversal-consent-{}-{stamp}",
        std::process::id()
    )));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let home = fixture.0.join("home");
    let source = fixture
        .0
        .join(OsString::from_vec(b"directory-%\x82".to_vec()));
    for path in [&home, &source] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    let names = [
        OsString::from_vec(b"x\x80".to_vec()),
        OsString::from_vec(b"ax\x80".to_vec()),
    ];
    let payloads: [&[u8]; 2] = [b"first exact original", b"second dependency original"];
    for (name, bytes) in names.iter().zip(payloads) {
        fs::write(source.join(name), bytes).unwrap();
    }
    let sources: Vec<_> = names
        .iter()
        .map(|name| RenameBatchSource {
            name: name.clone(),
            identity: identity(&source.join(name)),
            kind: FileKind::Regular,
        })
        .collect();
    let plan = plan_rename_batch(
        &sources,
        &RenameBatchRule {
            prefix: "a".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(plan.execution_order(), [1, 0]);
    assert_eq!(plan.dependency_for(0), Some(1));
    let parent_dir = DirectoryHandle::open(&source).unwrap();
    let state = open_files_operation_state_root(Some(&home), None, true).unwrap();
    let service = Arc::new(OperationService::new(OperationStore::open(&state).unwrap()));
    let session = service.begin_rename_batch(&parent_dir, &plan).unwrap();
    let batch = session.id();
    for &index in plan.execution_order() {
        let entry = &plan.entries()[index];
        let result = session
            .execute_member(
                OperationIntent {
                    kind: OperationKind::Rename,
                    sources: vec![FileReference {
                        path: source.join(&entry.source.name),
                        identity: entry.source.identity,
                    }],
                    destination: Some(Destination {
                        directory: FileReference {
                            path: source.clone(),
                            identity: parent_dir.identity(),
                        },
                        name: Some(entry.target.clone()),
                    }),
                },
                "native durable dependency group",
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
                            detail: "native dependency rename and sync".into(),
                        },
                        Some(NamespaceOutput {
                            name: entry.target.clone(),
                            identity: entry.source.identity,
                        }),
                        Some(NamespaceReversalEvidence {
                            original_parent: parent_dir.identity(),
                            output,
                        }),
                    )
                },
            )
            .unwrap();
        assert!(result.record_error.is_none());
    }
    let forward = session.finish(None).unwrap();
    assert_eq!(forward.root.state, OperationState::Completed);
    assert!(forward.members.iter().all(|member| member.is_confirmed()));
    drop(service);
    let observer = OperationService::new(OperationStore::open_existing(&state).unwrap().unwrap());
    let assert_names = |undone: bool| {
        assert_eq!(fs::read_dir(&source).unwrap().count(), 2);
        for (index, entry) in plan.entries().iter().enumerate() {
            let name = if undone {
                &entry.source.name
            } else {
                &entry.target
            };
            assert_eq!(identity(&source.join(name)), entry.source.identity);
            assert_eq!(fs::read(source.join(name)).unwrap(), payloads[index]);
        }
    };
    assert_names(false);
    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.BatchReversalConsentAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let open_history = || {
        let parent = gtk::ApplicationWindow::new(&app);
        operation_history::install(&parent, Arc::new(Client::for_profile(&home, None)));
        parent.present();
        gtk::prelude::WidgetExt::activate_action(&parent, "win.operation-history", None).unwrap();
        let popup = gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
            .find(|window| window.title().as_deref() == Some(TITLE) && window.is_visible())
            .unwrap();
        (parent, popup)
    };
    let choose = |popup: &gtk::Window, caption: &str, undone: bool| {
        let button = || {
            descendants(popup.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
                .find(|button| {
                    button.widget_name() == "jwm-files-operation-history-batch-reversal"
                        && button.label().as_deref() == Some(caption)
                        && button.is_sensitive()
                })
        };
        until(|| button().is_some(), "exact root batch direction offered");
        button().unwrap().emit_clicked();
        until(
            || confirmation().is_some(),
            "batch direction consent mapped",
        );
        let dialog = confirmation().unwrap();
        let description = descendants(dialog.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
            .find(|label| label.widget_name() == "jwm-files-operation-reversal-description")
            .unwrap()
            .text();
        assert!(description.contains(&format!("#{}", batch.0)));
        assert!(description.contains("共 2 项"));
        for entry in plan.entries() {
            let (from, to) = if undone {
                (&entry.source.name, &entry.target)
            } else {
                (&entry.target, &entry.source.name)
            };
            assert!(description.contains(&format!(
                "从 {}",
                display_path(source.join(from).as_os_str())
            )));
            assert!(
                description.contains(&format!("到 {}", display_path(source.join(to).as_os_str())))
            );
        }
        dialog
    };
    let status = |popup: &gtk::Window| {
        descendants(popup.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
            .find(|label| label.widget_name() == "jwm-files-operation-history-status")
            .unwrap()
    };
    let (parent, popup) = open_history();
    let before = observer.list(jwm_file_ops::OperationId(0), 100).unwrap();
    choose(&popup, "撤销此批量重命名", false).response(gtk::ResponseType::Cancel);
    until(
        || status(&popup).text() == "撤销批量重命名已取消。",
        "cancelled batch inverse reported",
    );
    assert_eq!(
        observer.list(jwm_file_ops::OperationId(0), 100).unwrap(),
        before
    );
    assert_names(false);
    choose(&popup, "撤销此批量重命名", false).response(gtk::ResponseType::Accept);
    until(
        || status(&popup).text() == "已撤销此批量重命名。",
        "explicit group Undo completed",
    );
    assert_names(true);
    popup.close();
    parent.close();
    drop(popup);
    drop(parent);
    let (parent, popup) = open_history();
    choose(&popup, "重做此批量重命名", true).response(gtk::ResponseType::Accept);
    until(
        || status(&popup).text() == "已重做此批量重命名。",
        "fresh client explicit group Redo completed",
    );
    assert_names(false);
    popup.close();
    parent.close();
}
