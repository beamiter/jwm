use crate::{copy_ui, row_model::FileRowModel};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    },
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
fn descendants(w: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut found = vec![w.clone()];
    let mut next = w.first_child();
    while let Some(child) = next {
        next = child.next_sibling();
        found.extend(descendants(&child));
    }
    found
}
#[track_caller]
fn until(mut ready: impl FnMut() -> bool, why: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(Instant::now() < deadline, "Trash restore timed out: {why}");
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}
fn identity(path: &Path) -> (u64, u64) {
    let m = fs::symlink_metadata(path).unwrap();
    (m.dev(), m.ino())
}
#[test]
#[ignore = "requires a private X11 or native Wayland display; reexecs with an isolated HOME and XDG Trash profile"]
fn native_trash_undo_locates_verified_restored_originals() {
    const SELECTOR: &str =
        "trash_restore_acceptance::native_trash_undo_locates_verified_restored_originals";
    const MARKER: &str = "JWM_TRASH_RESTORE_ACCEPTANCE_ROOT";
    let Some(root) = std::env::var_os(MARKER).map(PathBuf::from) else {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let fixture = Fixture(
            std::env::temp_dir().join(format!("jwm-private-trash-{}-{nonce}", std::process::id())),
        );
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&fixture.0)
            .unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([SELECTOR, "--exact", "--ignored", "--nocapture"])
            .env(MARKER, &fixture.0);
        for (key, name) in [
            ("HOME", "home"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_CACHE_HOME", "cache"),
        ] {
            let path = fixture.0.join(name);
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            command.env(key, path);
        }
        let status = command.status().unwrap();
        assert!(status.success(), "isolated Trash child failed: {status}");
        return;
    };
    assert_eq!(
        PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap()),
        root.join("data")
    );
    gtk::init().unwrap();
    assert_eq!(glib::user_data_dir(), root.join("data"));
    let home = root.join("home");
    let source = home.join("source");
    let elsewhere = home.join("elsewhere");
    fs::create_dir(&source).unwrap();
    // A directory created with umask 0002 inside a private user tree.
    fs::set_permissions(&source, fs::Permissions::from_mode(0o775)).unwrap();
    fs::create_dir(&elsewhere).unwrap();
    fs::write(elsewhere.join("keep"), b"prior view").unwrap();
    let regular = OsStr::from_bytes(b"restored-%\x80.txt");
    let folder = OsStr::from_bytes(b"restored-folder-%\x81");
    let link = OsStr::from_bytes(b"restored-link-%\x82");
    let conflict = OsStr::from_bytes(b"occupied-original-%\x83.txt");
    let link_target = PathBuf::from(OsStr::from_bytes(b"missing-%\x84"));
    fs::write(source.join(regular), b"original restored bytes").unwrap();
    fs::create_dir(source.join(folder)).unwrap();
    fs::write(
        source.join(folder).join("nested"),
        b"original restored tree",
    )
    .unwrap();
    std::os::unix::fs::symlink(&link_target, source.join(link)).unwrap();
    fs::write(
        source.join(conflict),
        b"original conflict remains in private Trash",
    )
    .unwrap();
    let ids = [regular, folder, link].map(|name| identity(&source.join(name)));
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.TrashRestoreLocateAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(&app, &source, &home, &[], &copy_ui::CopyBuffer::default());
    let window = app.active_window().unwrap();
    let list = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::ListView>().ok())
        .find(|v| v.model().is_some_and(|m| m.is::<gtk::MultiSelection>()))
        .unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    let status = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-directory-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    let operation = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-operation-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    let at = |path: &Path, count: u32| {
        until(
            || {
                window.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str())
                    && model.n_items() == count
                    && status.text() != "正在读取目录…"
            },
            "exact restore route committed",
        )
    };
    let navigate = |path: &Path, count: u32| {
        action("win.location");
        let entry = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|w| w.downcast::<gtk::Entry>().ok())
            .unwrap();
        entry.set_text(&crate::native_path::path_text(path).0);
        entry.emit_activate();
        at(path, count);
    };
    let selected = || {
        (0..model.n_items())
            .filter(|i| selection.is_selected(*i))
            .map(|i| model.native_name_at(i).unwrap())
            .collect::<HashSet<_>>()
    };
    let grid = || {
        descendants(window.upcast_ref())
            .into_iter()
            .any(|w| w.is_mapped() && w.is::<gtk::GridView>())
    };
    at(&source, 4);
    selection.select_all();
    action("win.move-to-home-trash");
    let mut confirmation = None;
    until(
        || {
            confirmation = gtk::Window::list_toplevels()
                .into_iter()
                .filter_map(|w| w.downcast::<gtk::Dialog>().ok())
                .find(|d| {
                    d.is_visible() && d.title().as_deref() == Some(crate::trash_move_ui::TITLE)
                });
            confirmation.is_some()
        },
        "actual Move to Trash confirmation opened",
    );
    confirmation.unwrap().response(gtk::ResponseType::Accept);
    until(
        || {
            operation.text().starts_with("批量移到回收站")
                && operation.text().contains("已移到回收站 4")
                && model.n_items() == 0
        },
        "four originals moved only to isolated private Trash",
    );
    assert_eq!(fs::read_dir(&source).unwrap().count(), 0);
    assert!(root.join("data/Trash").is_dir());
    let records = || {
        let state = jwm_file_core::open_files_operation_state_root(
            Some(&home),
            Some(&root.join("state")),
            false,
        )
        .unwrap();
        let store = jwm_file_ops::OperationStore::open_existing(&state)
            .unwrap()
            .unwrap();
        let records = store.list(jwm_file_ops::OperationId(0), 100).unwrap();
        for record in &records {
            let history = store.history(record.id).unwrap();
            assert!(
                history
                    .iter()
                    .any(|event| event.state == jwm_file_ops::OperationState::Committing)
            );
        }
        records
    };
    let trashed = records();
    assert_eq!(trashed.len(), 4);
    assert!(trashed.iter().all(
        |record| record.intent.kind == jwm_file_ops::OperationKind::Trash
            && record.state == jwm_file_ops::OperationState::Completed
    ));
    assert_eq!(
        trashed
            .iter()
            .map(|record| record.intent.sources[0].path.clone())
            .collect::<HashSet<_>>(),
        [regular, folder, link, conflict]
            .map(|name| source.join(name))
            .into_iter()
            .collect()
    );

    let x11_display = std::env::var_os("JWM_FILE_TRASH_PRIVATE_DISPLAY");
    let weston_window = std::env::var("JWM_FILE_TRASH_PRIVATE_WESTON_WINDOW").ok();
    if x11_display.is_some() || weston_window.is_some() {
        let (backend, input_display) = if let Some(display) = x11_display {
            assert!(weston_window.is_none());
            assert_eq!(std::env::var_os("DISPLAY"), Some(display.clone()));
            assert_eq!(std::env::var("GDK_BACKEND").as_deref(), Ok("x11"));
            ("x11", display)
        } else {
            assert!(std::env::var_os("DISPLAY").is_none());
            assert_eq!(std::env::var("GDK_BACKEND").as_deref(), Ok("wayland"));
            assert_eq!(
                std::env::var("WAYLAND_DISPLAY").as_deref(),
                Ok("jwm-files-test")
            );
            let socket =
                PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join("jwm-files-test");
            assert!(socket.exists());
            (
                "wayland",
                std::env::var_os("JWM_FILE_SEARCH_PRIVATE_WESTON_X_DISPLAY").unwrap(),
            )
        };
        action("win.home-trash");
        let mut panel = None;
        until(
            || {
                panel = app.windows().into_iter().find(|w| {
                    w.is_visible() && w.title().as_deref() == Some("JWM Files · Home Trash")
                });
                panel.is_some()
            },
            "the actual Home Trash panel maps",
        );
        let panel = panel.unwrap();
        let rows = descendants(&panel.clone().upcast())
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::ListView>().ok())
            .find_map(|v| v.model().and_downcast::<gtk::SingleSelection>())
            .and_then(|model| model.model().and_downcast::<gtk::StringList>())
            .unwrap();
        until(
            || rows.n_items() == 4,
            "initial Home Trash snapshot appears",
        );
        let marker = "external-refresh-marker.txt";
        let trash = root.join("data/Trash");
        let payload = trash.join("files").join(marker);
        let metadata = trash.join("info").join(format!("{marker}.trashinfo"));
        fs::write(&payload, b"external Trash payload").unwrap();
        fs::write(
            &metadata,
            format!(
                "[Trash Info]\nPath={}\nDeletionDate=2026-01-01T00:00:00\n",
                source.join(marker).display()
            ),
        )
        .unwrap();
        assert_eq!(rows.n_items(), 4, "the new item is not in the old snapshot");
        let xdo = |args: &[&str]| {
            let result = Command::new("timeout")
                .args(["5s", "xdotool"])
                .args(args)
                .env("DISPLAY", &input_display)
                .output()
                .unwrap();
            assert!(result.status.success(), "{args:?}: {:?}", result.stderr);
            String::from_utf8(result.stdout).unwrap().trim().to_owned()
        };
        let xid = if let Some(weston) = weston_window {
            let found = xdo(&["search", "--onlyvisible", "--class", "^Weston Compositor$"]);
            assert_eq!(found, weston);
            until(
                || panel.is_active(),
                "the Wayland Trash panel owns the keyboard",
            );
            weston
        } else {
            let pid = std::process::id().to_string();
            let found = xdo(&[
                "search",
                "--all",
                "--onlyvisible",
                "--pid",
                &pid,
                "--name",
                "^JWM Files · Home Trash$",
            ]);
            assert!(found.parse::<u64>().is_ok());
            assert_eq!(xdo(&["getwindowpid", &found]), pid);
            found
        };
        assert!(xid.parse::<u64>().is_ok());
        xdo(&["windowfocus", "--sync", &xid]);
        assert_eq!(xdo(&["getwindowfocus"]), xid);
        xdo(&["key", "--clearmodifiers", "F5"]);
        until(
            || {
                rows.n_items() == 5
                    && (0..rows.n_items())
                        .any(|i| rows.string(i).is_some_and(|s| s.contains(marker)))
            },
            "native F5 refreshes the open Home Trash and shows the exact external item",
        );
        assert_eq!(fs::read(&payload).unwrap(), b"external Trash payload");
        assert!(!source.join(marker).exists());
        assert_eq!(
            records().len(),
            4,
            "refresh must not write operation records"
        );
        fs::remove_file(&metadata).unwrap();
        fs::remove_file(&payload).unwrap();
        xdo(&["key", "--clearmodifiers", "F5"]);
        until(
            || rows.n_items() == 4,
            "the external item is absent again before the held read",
        );
        let reads = crate::trash_ui::test_reads_started();
        crate::trash_ui::test_hold_read(true);
        xdo(&["key", "--clearmodifiers", "F5"]);
        until(
            crate::trash_ui::test_read_waiting,
            "read completion is held",
        );
        fs::write(&payload, b"held read refresh payload").unwrap();
        fs::write(
            &metadata,
            format!(
                "[Trash Info]\nPath={}\nDeletionDate=2026-01-01T00:00:00\n",
                source.join(marker).display()
            ),
        )
        .unwrap();
        let queued_status = |count| {
            crate::trash_ui::test_refreshes_queued() == count
                && descendants(&panel.clone().upcast()).into_iter().any(|w| {
                    w.downcast::<gtk::Label>()
                        .is_ok_and(|label| label.text().contains("完成后将从第一批刷新"))
                })
        };
        let queued = crate::trash_ui::test_refreshes_queued();
        for _ in 0..10 {
            xdo(&["key", "--clearmodifiers", "F5"]);
        }
        until(
            || queued_status(queued + 10),
            "repeated native F5 is visibly queued during the one held read",
        );
        assert_eq!(rows.n_items(), 4);
        assert_eq!(crate::trash_ui::test_reads_started(), reads + 1);
        crate::trash_ui::test_hold_read(false);
        until(
            || rows.n_items() == 5,
            "deferred refresh finds the exact file created after the held read",
        );
        assert_eq!(crate::trash_ui::test_reads_started(), reads + 2);
        assert!((0..rows.n_items()).any(|i| rows.string(i).is_some_and(|s| s.contains(marker))));
        assert_eq!(fs::read(&payload).unwrap(), b"held read refresh payload");
        assert!(!source.join(marker).exists());
        assert_eq!(records().len(), 4);
        fs::remove_file(&metadata).unwrap();
        fs::remove_file(&payload).unwrap();

        let reads = crate::trash_ui::test_reads_started();
        crate::trash_ui::test_hold_read(true);
        xdo(&["key", "--clearmodifiers", "F5"]);
        until(crate::trash_ui::test_read_waiting, "closing read is held");
        let queued = crate::trash_ui::test_refreshes_queued();
        xdo(&["key", "--clearmodifiers", "F5"]);
        until(
            || queued_status(queued + 1),
            "follow-up is queued before window close",
        );
        panel.close();
        crate::trash_ui::test_hold_read(false);
        until(
            || !crate::trash_ui::test_read_waiting(),
            "closed panel releases the held read",
        );
        assert_eq!(crate::trash_ui::test_reads_started(), reads + 1);
        println!("files-trash-refresh-busy-{backend}-v1 repeated=10 followups=1 close_followups=0");
        println!(
            "files-trash-refresh-{backend}-v1 native_f5=true exact_external_item=true read_only=true"
        );
    }

    fs::write(source.join(conflict), b"occupied original sentinel").unwrap();
    let sentinel = identity(&source.join(conflict));
    action("win.undo-trash");
    until(
        || {
            operation.text().starts_with("批量恢复原件")
                && operation.text().contains("已恢复原件 3")
                && operation.text().contains("同名跳过 1")
                && model.n_items() == 4
                && status.text() != "正在读取目录…"
        },
        "Undo restores three verified originals and preserves conflict",
    );
    let undone = records();
    let restores = undone
        .iter()
        .filter(|record| record.intent.kind == jwm_file_ops::OperationKind::Restore)
        .collect::<Vec<_>>();
    assert_eq!(
        restores.len(),
        4,
        "each undo attempt has its own journal record"
    );
    assert_eq!(
        restores
            .iter()
            .filter(|record| record.state == jwm_file_ops::OperationState::Completed)
            .count(),
        3
    );
    assert!(restores.iter().any(|record| {
        record
            .intent
            .destination
            .as_ref()
            .and_then(|target| target.name.as_deref())
            == Some(conflict)
            && record.state != jwm_file_ops::OperationState::Completed
    }));
    for (name, id) in [regular, folder, link].into_iter().zip(ids) {
        assert_eq!(identity(&source.join(name)), id);
    }
    assert_eq!(
        fs::read(source.join(regular)).unwrap(),
        b"original restored bytes"
    );
    assert_eq!(
        fs::read(source.join(folder).join("nested")).unwrap(),
        b"original restored tree"
    );
    assert_eq!(fs::read_link(source.join(link)).unwrap(), link_target);
    assert_eq!(identity(&source.join(conflict)), sentinel);
    assert_eq!(
        fs::read(source.join(conflict)).unwrap(),
        b"occupied original sentinel"
    );
    action("win.show-grid");
    until(grid, "restored source grid mapped");
    let open_report = || {
        action("win.batch-copy-result");
        let mut report = None;
        until(
            || {
                report = app.windows().into_iter().find(|w| {
                    w.is_visible() && w.title().as_deref() == Some(crate::batch_copy_result::TITLE)
                });
                report.is_some()
            },
            "latest restore result report opened",
        );
        report.unwrap()
    };
    let locate = |report: &gtk::Window| {
        let button = descendants(report.upcast_ref())
            .into_iter()
            .find(|w| w.widget_name() == "jwm-files-batch-locate-restored")
            .unwrap()
            .downcast::<gtk::Button>()
            .unwrap();
        assert_eq!(button.label().as_deref(), Some("定位已恢复项目"));
        button
    };
    let report = open_report();
    let button = locate(&report);
    navigate(&elsewhere, 1);
    selection.select_item(0, true);
    until(|| button.is_mapped(), "restore locate button mapped");
    button.emit_clicked();
    at(&source, 4);
    let restored = HashSet::from([
        regular.to_os_string(),
        folder.to_os_string(),
        link.to_os_string(),
    ]);
    until(
        || selected() == restored,
        "locate selects only three witnessed restored originals",
    );
    assert!(grid());
    assert!(!selected().contains(conflict));
    let report = open_report();
    let button = locate(&report);
    navigate(&elsewhere, 1);
    selection.select_item(0, true);
    let before = selected();
    let title = window.title();
    let held = root.join("held-restored-original");
    fs::rename(source.join(regular), &held).unwrap();
    fs::write(source.join(regular), b"restored same-name replacement").unwrap();
    until(|| button.is_mapped(), "stale restored button mapped");
    button.emit_clicked();
    until(
        || status.text() == "恢复结果已变化，无法定位。",
        "changed restored original refused",
    );
    let deadline = Instant::now() + Duration::from_millis(150);
    while Instant::now() < deadline {
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(window.title(), title);
    assert_eq!(model.n_items(), 1);
    assert_eq!(selected(), before);
    assert!(grid());
    assert_eq!(identity(&held), ids[0]);
    assert_eq!(fs::read(&held).unwrap(), b"original restored bytes");
    assert_eq!(
        fs::read(source.join(regular)).unwrap(),
        b"restored same-name replacement"
    );
    assert_eq!(identity(&source.join(conflict)), sentinel);
    fs::remove_file(source.join(conflict)).unwrap();
    action("win.home-trash");
    let mut panel = None;
    until(
        || {
            panel = app.windows().into_iter().find(|window| {
                window.is_visible() && window.title().as_deref() == Some("JWM Files · Home Trash")
            });
            panel.is_some()
        },
        "home Trash panel opened for journaled original restore",
    );
    let panel = panel.unwrap();
    let trash_selection = descendants(panel.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::ListView>().ok())
        .find_map(|list| list.model().and_downcast::<gtk::SingleSelection>())
        .unwrap();
    until(
        || trash_selection.n_items() == 1,
        "only conflicted original remains in Trash",
    );
    trash_selection.set_selected(0);
    let recover_button = descendants(panel.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
        .find(|button| button.label().as_deref() == Some("恢复副本"))
        .unwrap();
    until(
        || recover_button.is_sensitive(),
        "recover copy enabled for exact regular Trash row",
    );
    recover_button.emit_clicked();
    let mut recover_dialog = None;
    until(
        || {
            recover_dialog = gtk::Window::list_toplevels()
                .into_iter()
                .filter_map(|window| window.downcast::<gtk::Dialog>().ok())
                .find(|dialog| {
                    dialog.is_visible()
                        && dialog.title().as_deref() == Some("JWM Files · Recover Copy")
                });
            recover_dialog.is_some()
        },
        "durable recover copy confirmation opened",
    );
    recover_dialog.unwrap().response(gtk::ResponseType::Accept);
    until(
        || {
            descendants(panel.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                .any(|label| label.text() == "已恢复副本，回收站原件保留。")
        },
        "durable recover copy completed with original success receipt",
    );
    assert_eq!(
        fs::read(source.join(conflict)).unwrap(),
        b"original conflict remains in private Trash"
    );
    assert_eq!(
        trash_selection.n_items(),
        1,
        "recover-copy retains the original Trash payload and metadata"
    );
    let copied_records = records();
    assert_eq!(
        copied_records
            .iter()
            .filter(
                |record| record.intent.kind == jwm_file_ops::OperationKind::Restore
                    && record.state == jwm_file_ops::OperationState::Completed
            )
            .count(),
        4
    );
    let copy_record = copied_records.last().unwrap();
    assert_ne!(
        copy_record.intent.sources[0].identity.inode,
        identity(&source.join(conflict)).1
    );
    fs::remove_file(source.join(conflict)).unwrap();
    let restore_button = descendants(panel.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
        .find(|button| button.label().as_deref() == Some("恢复原件"))
        .unwrap();
    until(
        || restore_button.is_sensitive(),
        "original restore enabled for exact selected Trash row",
    );
    restore_button.emit_clicked();
    let mut dialog = None;
    until(
        || {
            dialog = gtk::Window::list_toplevels()
                .into_iter()
                .filter_map(|window| window.downcast::<gtk::Dialog>().ok())
                .find(|dialog| {
                    dialog.is_visible()
                        && dialog.title().as_deref() == Some(crate::trash_ui::RESTORE_TITLE)
                });
            dialog.is_some()
        },
        "exact original restore confirmation opened",
    );
    dialog.unwrap().response(gtk::ResponseType::Accept);
    until(
        || {
            descendants(panel.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                .any(|label| label.text().starts_with("已恢复原件到原位置。"))
        },
        "panel original restore completed",
    );
    assert_eq!(
        fs::read(source.join(conflict)).unwrap(),
        b"original conflict remains in private Trash"
    );
    let restored = records();
    assert_eq!(
        restored
            .iter()
            .filter(
                |record| record.intent.kind == jwm_file_ops::OperationKind::Restore
                    && record.state == jwm_file_ops::OperationState::Completed
            )
            .count(),
        5
    );
    panel.close();
    window.close();
    println!(
        "GTK4 private Trash undo locate: verified raw file/folder/link subset, occupied original excluded, grid and current view preserved on stale refusal"
    );
}
