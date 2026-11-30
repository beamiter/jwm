use crate::{copy_ui, row_model::FileRowModel};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt},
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
    window.close();
    println!(
        "GTK4 private Trash undo locate: verified raw file/folder/link subset, occupied original excluded, grid and current view preserved on stale refusal"
    );
}
