//! Native file Undo/Redo uses the shared journal, while text retains its own undo.
use crate::{copy_operations, copy_ui, row_model::FileRowModel};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::FileIdentity;
use jwm_file_ops::{
    OperationId, OperationKind, OperationRecord, OperationState, ReversalDirection,
};
use std::{
    ffi::OsStr,
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn descendants(root: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut widgets = vec![root.clone()];
    let mut child = root.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        widgets.extend(descendants(&widget));
    }
    widgets
}
#[track_caller]
fn until(mut ready: impl FnMut() -> bool, why: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "operation shortcuts timed out: {why}"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}
fn identity(path: &Path) -> FileIdentity {
    let m = fs::symlink_metadata(path).unwrap();
    FileIdentity {
        device: m.dev(),
        inode: m.ino(),
    }
}
fn records(home: &Path, state: &Path) -> Vec<OperationRecord> {
    let root =
        jwm_file_core::open_files_operation_state_root(Some(home), Some(state), false).unwrap();
    jwm_file_ops::OperationStore::open_existing(&root)
        .unwrap()
        .unwrap()
        .list(OperationId(0), 100)
        .unwrap()
}
fn dialog(title: &str) -> Option<gtk::Dialog> {
    gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Dialog>().ok())
        .find(|dialog| dialog.is_mapped() && dialog.title().as_deref() == Some(title))
}
fn reversal() -> Option<gtk::Dialog> {
    dialog("JWM Files · 确认撤销或重做")
}
fn operation_status(window: &gtk::Window) -> gtk::Label {
    descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
        .find(|label| label.widget_name() == "jwm-files-operation-status")
        .unwrap()
}
fn xdo(args: &[&str]) -> String {
    let result = Command::new("xdotool").args(args).output().unwrap();
    assert!(
        result.status.success(),
        "xdotool {args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap()
}
fn key(window: &gtk::Window, chord: &str) {
    let ids = xdo(&[
        "search",
        "--onlyvisible",
        "--pid",
        &std::process::id().to_string(),
        "--name",
        "^JWM Files · ",
    ]);
    // xdotool's active-window choice is made explicit for this exact GtkWindow.
    window.present();
    let title = window.title().unwrap();
    let id = ids
        .lines()
        .find(|id| xdo(&["getwindowname", id]).trim() == title.as_str())
        .unwrap();
    xdo(&["windowfocus", "--sync", id]);
    xdo(&["key", chord]);
}
fn primary(window: &gtk::Window) -> (gtk::ListView, FileRowModel) {
    let list = descendants(window.upcast_ref())
        .into_iter()
        .find(|widget| widget.widget_name() == "jwm-files-list")
        .unwrap()
        .downcast::<gtk::ListView>()
        .unwrap();
    let rows = list
        .model()
        .and_downcast::<gtk::MultiSelection>()
        .unwrap()
        .model()
        .and_downcast::<FileRowModel>()
        .unwrap();
    (list, rows)
}
#[track_caller]
fn consent(from: &Path, to: &Path, root: OperationId) -> gtk::Dialog {
    until(|| reversal().is_some(), "exact reversal consent mapped");
    let dialog = reversal().unwrap();
    let description = descendants(dialog.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
        .find(|label| label.widget_name() == "jwm-files-operation-reversal-description")
        .unwrap()
        .text();
    assert!(description.contains(&crate::trash_ui::display_path(from.as_os_str())));
    assert!(description.contains(&crate::trash_ui::display_path(to.as_os_str())));
    assert!(description.contains(&format!("#{}", root.0)));
    dialog
}

#[test]
#[ignore = "requires a private X11 display, xdotool and isolated session bus; run in its own process"]
fn native_file_undo_redo_cross_windows_preserves_consent_lineage_and_text_undo() {
    gtk::init().unwrap();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "jwm-operation-shortcuts-{}-{stamp}",
        std::process::id()
    )));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let source = fixture.0.join("source");
    let other = fixture.0.join("other-window");
    let state = fixture.0.join("operation-state");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&other).unwrap();
    fs::write(other.join("unrelated.txt"), b"second window focus row").unwrap();
    let old = source.join("before.txt");
    let new = source.join("after.txt");
    fs::write(&old, b"exact namespace through journal shortcuts").unwrap();
    let original = identity(&old);
    let buffer = copy_ui::ClipboardState::with_operations(copy_operations::Client::for_profile(
        &fixture.0,
        Some(state.clone()),
    ));
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.OperationShortcutsAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(&app, &source, &fixture.0, &[], &buffer);
    let first = app.active_window().unwrap();
    let (list, rows) = primary(&first);
    until(|| rows.n_items() == 1, "first window source committed");
    list.model()
        .and_downcast::<gtk::MultiSelection>()
        .unwrap()
        .select_item(0, true);
    list.grab_focus();
    first.activate_action("win.rename", None).unwrap();
    until(
        || dialog("JWM Files · Rename").is_some(),
        "real rename dialog",
    );
    let rename = dialog("JWM Files · Rename").unwrap();
    let entry = descendants(rename.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    entry.set_text("after.txt");
    rename.response(gtk::ResponseType::Accept);
    until(
        || {
            new.exists()
                && !old.exists()
                && records(&fixture.0, &state).iter().any(|record| {
                    record.state == OperationState::Completed && record.reversal_evidence.is_some()
                })
        },
        "forward rename journal completed",
    );
    let forward = records(&fixture.0, &state)
        .into_iter()
        .find(|record| record.reversal_evidence.is_some())
        .unwrap();
    assert_eq!(identity(&new), original);
    crate::open_window(&app, &other, &fixture.0, &[], &buffer);
    let second = app
        .windows()
        .into_iter()
        .find(|window| window != &first)
        .unwrap();
    let (second_list, second_rows) = primary(&second);
    until(
        || second_list.is_mapped() && second_rows.n_items() == 1,
        "second window ready",
    );
    second_list
        .model()
        .and_downcast::<gtk::MultiSelection>()
        .unwrap()
        .select_item(0, true);
    second_list.grab_focus();
    second.activate_action("win.undo", None).unwrap();
    let cancel = consent(&new, &old, forward.id);
    assert_eq!(cancel.transient_for().as_ref(), Some(&second));
    first.activate_action("win.undo", None).unwrap();
    assert_eq!(operation_status(&first).text(), "已有撤销或重做正在处理。",);
    assert_eq!(reversal().as_ref(), Some(&cancel));
    let before_cancel = records(&fixture.0, &state);
    cancel.response(gtk::ResponseType::Cancel);
    until(|| reversal().is_none(), "cancel closed consent");
    assert_eq!(records(&fixture.0, &state), before_cancel);
    assert_eq!(identity(&new), original);
    assert!(!old.exists());

    second.activate_action("win.undo", None).unwrap();
    let occupied_undo = consent(&new, &old, forward.id);
    fs::write(&old, b"new occupant after consent was shown").unwrap();
    let occupant = identity(&old);
    occupied_undo.response(gtk::ResponseType::Accept);
    let second_status = operation_status(&second);
    until(
        || second_status.text().contains("原名称已被占用"),
        "late destination conflict rejected from the shortcut dialog",
    );
    assert_eq!(identity(&old), occupant);
    assert_eq!(identity(&new), original);
    assert_eq!(records(&fixture.0, &state), before_cancel);
    fs::remove_file(&old).unwrap();

    second_list.grab_focus();
    key(&second, "ctrl+z");
    consent(&new, &old, forward.id).response(gtk::ResponseType::Accept);
    until(
        || {
            old.exists()
                && !new.exists()
                && second_status.text() == "已撤销此操作。"
                && records(&fixture.0, &state).iter().any(|record| {
                    record.state == OperationState::Completed
                        && record.reversal_link.as_ref().is_some_and(|link| {
                            link.root == forward.id && link.direction == ReversalDirection::Undo
                        })
                })
        },
        "second window undid first window rename",
    );
    let undone = records(&fixture.0, &state)
        .into_iter()
        .find(|record| {
            record
                .reversal_link
                .as_ref()
                .is_some_and(|link| link.direction == ReversalDirection::Undo)
        })
        .unwrap();
    assert_eq!(undone.reversal_link.as_ref().unwrap().previous, forward.id);
    assert_eq!(identity(&old), original);
    until(
        || rows.native_name_at(0).as_deref() == Some(OsStr::new("before.txt")),
        "the first window refreshed the committed name after Undo",
    );
    second.activate_action("win.redo", None).unwrap();
    let cancelled_redo = consent(&old, &new, forward.id);
    let before_redo_cancel = records(&fixture.0, &state);
    cancelled_redo.response(gtk::ResponseType::Cancel);
    until(|| reversal().is_none(), "redo cancel closed consent");
    assert_eq!(records(&fixture.0, &state), before_redo_cancel);
    assert_eq!(identity(&old), original);
    assert!(!new.exists());
    second_list.grab_focus();
    key(&second, "ctrl+shift+z");
    consent(&old, &new, forward.id).response(gtk::ResponseType::Accept);
    until(
        || {
            new.exists()
                && !old.exists()
                && second_status.text() == "已重做此操作。"
                && records(&fixture.0, &state).iter().any(|record| {
                    record.state == OperationState::Completed
                        && record
                            .reversal_link
                            .as_ref()
                            .is_some_and(|link| link.direction == ReversalDirection::Redo)
                })
        },
        "global redo completed",
    );
    let redone = records(&fixture.0, &state)
        .into_iter()
        .find(|record| {
            record
                .reversal_link
                .as_ref()
                .is_some_and(|link| link.direction == ReversalDirection::Redo)
        })
        .unwrap();
    let link = redone.reversal_link.unwrap();
    assert_eq!(link.root, forward.id);
    assert_eq!(link.previous, undone.id);
    assert_eq!(identity(&new), original);
    until(
        || rows.native_name_at(0).as_deref() == Some(OsStr::new("after.txt")),
        "the first window refreshed the committed name after Redo",
    );
    assert_eq!(
        fs::read(&new).unwrap(),
        b"exact namespace through journal shortcuts"
    );
    let before_text = records(&fixture.0, &state);
    second.activate_action("win.location", None).unwrap();
    let entry = descendants(second.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    entry.set_enable_undo(true);
    entry.set_text("");
    entry.grab_focus();
    key(&second, "a");
    until(|| entry.text() == "a", "native editable receives text");
    key(&second, "ctrl+z");
    until(
        || entry.text().is_empty(),
        "editable retains native text undo",
    );
    assert!(reversal().is_none(), "text undo must not open file consent");
    assert_eq!(records(&fixture.0, &state), before_text);
    assert_eq!(identity(&new), original);
    assert!(!old.exists());

    list.model()
        .and_downcast::<gtk::MultiSelection>()
        .unwrap()
        .select_item(0, true);
    assert!(list.grab_focus());
    first.activate_action("win.cut-file", None).unwrap();
    assert!(second_list.grab_focus());
    second.activate_action("win.paste-file", None).unwrap();
    let moved = other.join("after.txt");
    let move_root = || {
        records(&fixture.0, &state).into_iter().find(|record| {
            record.intent.kind == OperationKind::Move
                && record.reversal_link.is_none()
                && record.state == OperationState::Completed
                && record.reversal_evidence.is_some()
        })
    };
    until(
        || {
            moved.exists()
                && !new.exists()
                && move_root().is_some()
                && second_status.text().starts_with("已移动：")
        },
        "cut and paste performed a verified same-mount move",
    );
    let move_id = move_root().unwrap().id;
    assert_eq!(identity(&moved), original);
    second.activate_action("win.undo", None).unwrap();
    consent(&moved, &new, move_id).response(gtk::ResponseType::Accept);
    let completed_move_reversal = |direction| {
        records(&fixture.0, &state).iter().any(|record| {
            record.state == OperationState::Completed
                && record
                    .reversal_link
                    .as_ref()
                    .is_some_and(|link| link.root == move_id && link.direction == direction)
        })
    };
    until(
        || {
            new.exists()
                && !moved.exists()
                && completed_move_reversal(ReversalDirection::Undo)
                && second_status.text() == "已撤销此操作。"
        },
        "Undo returned the same-mount move to the source window",
    );
    assert_eq!(identity(&new), original);
    second.activate_action("win.redo", None).unwrap();
    consent(&new, &moved, move_id).response(gtk::ResponseType::Accept);
    until(
        || moved.exists() && !new.exists() && completed_move_reversal(ReversalDirection::Redo),
        "Redo published the same-mount move to the destination window",
    );
    assert_eq!(identity(&moved), original);
    second.close();
    first.close();
}

#[test]
#[ignore = "requires a private native display and isolated session bus; run in its own process"]
fn native_regular_copy_undo_redo_survives_profile_reopen_without_original_source() {
    gtk::init().unwrap();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(
        std::env::temp_dir().join(format!("jwm-copy-reversal-{}-{stamp}", std::process::id())),
    );
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let source = fixture.0.join("source");
    let target = fixture.0.join("target");
    let state = fixture.0.join("operation-state");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&target).unwrap();
    let name = "copied.txt";
    let original = source.join(name);
    let published = target.join(name);
    let bytes = b"published copy belongs to its own exact inode";
    fs::write(&original, bytes).unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.CopyReversalAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::ClipboardState::with_operations(copy_operations::Client::for_profile(
        &fixture.0,
        Some(state.clone()),
    ));
    crate::open_window(&app, &source, &fixture.0, &[], &buffer);
    let window = app.active_window().unwrap();
    let (list, rows) = primary(&window);
    until(|| rows.n_items() == 1, "ordinary copy source listed");
    list.model()
        .and_downcast::<gtk::MultiSelection>()
        .unwrap()
        .select_item(0, true);
    window.activate_action("win.copy-file", None).unwrap();
    window.activate_action("win.location", None).unwrap();
    let address = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .find(gtk::prelude::WidgetExt::is_mapped)
        .unwrap();
    address.set_text(&crate::native_path::path_text(&target).0);
    address.emit_activate();
    until(
        || {
            window.title().as_deref() == Some(crate::browser_title(target.as_os_str()).as_str())
                && rows.n_items() == 0
        },
        "copy destination committed",
    );
    window.activate_action("win.paste-file", None).unwrap();
    until(
        || {
            published.exists()
                && records(&fixture.0, &state).iter().any(|record| {
                    record.intent.kind == jwm_file_ops::OperationKind::Copy
                        && record.state == OperationState::Completed
                })
        },
        "ordinary regular copy durably completed",
    );
    let copied = identity(&published);
    let forward = records(&fixture.0, &state)
        .into_iter()
        .find(|record| {
            record.intent.kind == jwm_file_ops::OperationKind::Copy
                && record.state == OperationState::Completed
        })
        .unwrap();
    assert_ne!(copied, identity(&original));
    assert_eq!(fs::read(&published).unwrap(), bytes);
    // This removes any possibility of implementing Redo as a fresh source copy.
    fs::write(&original, b"source changed after successful copy").unwrap();
    fs::remove_file(&original).unwrap();
    window.close();
    drop(window);
    drop(buffer);
    let reopened = copy_ui::ClipboardState::with_operations(copy_operations::Client::for_profile(
        &fixture.0,
        Some(state.clone()),
    ));
    crate::open_window(&app, &target, &fixture.0, &[], &reopened);
    let window = app.active_window().unwrap();
    let (list, rows) = primary(&window);
    until(
        || list.is_mapped() && rows.n_items() == 1,
        "new profile client lists published copy",
    );
    let status = descendants(window.upcast_ref())
        .into_iter()
        .find(|widget| widget.widget_name() == "jwm-files-operation-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    window.activate_action("win.undo", None).unwrap();
    until(|| reversal().is_some(), "copy Undo exact consent");
    let undo_dialog = reversal().unwrap();
    let description = descendants(undo_dialog.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
        .find(|label| label.widget_name() == "jwm-files-operation-reversal-description")
        .unwrap()
        .text();
    let hold_root = target.join(".jwm-files-copy-undo-v1");
    assert!(description.contains(&crate::trash_ui::display_path(published.as_os_str())));
    assert!(description.contains(".jwm-files-copy-undo-v1"));
    assert!(description.contains(&format!("#{}", forward.id.0)));
    undo_dialog.response(gtk::ResponseType::Accept);
    until(
        || {
            !published.exists()
                && status.text() == "已撤销此操作。"
                && records(&fixture.0, &state).iter().any(|record| {
                    record.state == OperationState::Completed
                        && record.reversal_link.as_ref().is_some_and(|link| {
                            link.root == forward.id && link.direction == ReversalDirection::Undo
                        })
                })
        },
        "copy moved to durable private Undo hold",
    );
    let held: Vec<_> = fs::read_dir(&hold_root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            fs::symlink_metadata(path).is_ok_and(|metadata| {
                metadata.is_file()
                    && FileIdentity {
                        device: metadata.dev(),
                        inode: metadata.ino(),
                    } == copied
            })
        })
        .collect();
    assert_eq!(held.len(), 1, "private hold contains exact published inode");
    let held = held[0].clone();
    assert_eq!(fs::read(&held).unwrap(), bytes);
    let private = fs::symlink_metadata(&hold_root).unwrap();
    assert_eq!(private.mode() & 0o777, 0o700);
    let undone = records(&fixture.0, &state)
        .into_iter()
        .find(|record| {
            record.reversal_link.as_ref().is_some_and(|link| {
                link.root == forward.id && link.direction == ReversalDirection::Undo
            })
        })
        .unwrap();
    assert_eq!(undone.intent.kind, jwm_file_ops::OperationKind::Move);
    assert_eq!(undone.reversal_link.as_ref().unwrap().previous, forward.id);
    window.activate_action("win.redo", None).unwrap();
    let cancelled = consent(&held, &published, forward.id);
    let before_cancel = records(&fixture.0, &state);
    cancelled.response(gtk::ResponseType::Cancel);
    until(|| reversal().is_none(), "copy Redo cancel closed");
    assert_eq!(records(&fixture.0, &state), before_cancel);
    assert_eq!(identity(&held), copied);
    assert!(!published.exists());
    window.activate_action("win.redo", None).unwrap();
    let collision = consent(&held, &published, forward.id);
    fs::write(&published, b"foreign target after exact Redo consent").unwrap();
    let foreign = identity(&published);
    collision.response(gtk::ResponseType::Accept);
    until(
        || {
            status.text().contains("未确认")
                || status.text().contains("占用")
                || status.text().contains("需要核对")
        },
        "late Redo collision reported",
    );
    assert_eq!(identity(&published), foreign);
    assert_eq!(
        fs::read(&published).unwrap(),
        b"foreign target after exact Redo consent"
    );
    assert_eq!(identity(&held), copied);
    assert_eq!(fs::read(&held).unwrap(), bytes);
    fs::remove_file(&published).unwrap();
    window.activate_action("win.redo", None).unwrap();
    consent(&held, &published, forward.id).response(gtk::ResponseType::Accept);
    until(
        || {
            published.exists()
                && !held.exists()
                && status.text() == "已重做此操作。"
                && records(&fixture.0, &state).iter().any(|record| {
                    record.state == OperationState::Completed
                        && record.reversal_link.as_ref().is_some_and(|link| {
                            link.root == forward.id && link.direction == ReversalDirection::Redo
                        })
                })
        },
        "copy Redo restored same held inode",
    );
    assert_eq!(identity(&published), copied);
    assert_eq!(fs::read(&published).unwrap(), bytes);
    assert!(!original.exists());
    let redone = records(&fixture.0, &state)
        .into_iter()
        .find(|record| {
            record.state == OperationState::Completed
                && record.reversal_link.as_ref().is_some_and(|link| {
                    link.root == forward.id && link.direction == ReversalDirection::Redo
                })
        })
        .unwrap();
    assert_eq!(redone.intent.kind, jwm_file_ops::OperationKind::Move);
    assert_eq!(redone.reversal_link.as_ref().unwrap().previous, undone.id);

    window
        .activate_action("win.operation-history", None)
        .unwrap();
    let history_action = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
            .find(|popup| {
                popup.is_mapped()
                    && popup.title().as_deref() == Some(crate::operation_history::TITLE)
            })
            .and_then(|popup| {
                descendants(popup.upcast_ref())
                    .into_iter()
                    .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
                    .find(|button| {
                        button.widget_name() == "jwm-files-operation-history-reversal"
                            && button.label().as_deref() == Some("撤销此操作")
                    })
            })
    };
    until(
        || history_action().is_some(),
        "copy root offers its own History action",
    );
    history_action().unwrap().emit_clicked();
    consent(&published, &held, forward.id).response(gtk::ResponseType::Cancel);
    until(
        || reversal().is_none(),
        "copy History cancellation closed consent",
    );
    assert_eq!(identity(&published), copied);
    assert!(!held.exists());
    window.close();
}
