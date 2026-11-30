use crate::{copy_ui, row_model::FileRowModel};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    collections::HashSet,
    ffi::OsStr,
    fs,
    os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
    path::{Path, PathBuf},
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
        assert!(Instant::now() < deadline, "batch tabs timed out: {why}");
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}
fn settle() {
    let deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < deadline {
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(2));
    }
}
#[test]
#[ignore = "requires a private X11 or native Wayland display (X11 uses xdotool); run in its own process"]
fn native_opens_selected_directories_in_adjacent_tabs_atomically() {
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(
        std::env::temp_dir().join(format!("jwm-batch-tabs-{}-{nonce}", std::process::id())),
    );
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let source = fixture.0.join("source");
    let poison = fixture.0.join("poison");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&poison).unwrap();
    fs::write(poison.join("must-never-be-listed"), b"symlink replacement").unwrap();
    let a = OsStr::from_bytes(b"a-folder-%\x80");
    let b = OsStr::from_bytes(b"b-folder-%\x81");
    let c = OsStr::from_bytes(b"c-folder-%\x82");
    for (name, marker) in [(a, "marker-a"), (b, "marker-b"), (c, "marker-c")] {
        fs::create_dir(source.join(name)).unwrap();
        fs::write(source.join(name).join(marker), marker.as_bytes()).unwrap();
    }
    fs::write(source.join("ordinary-file"), b"not a directory").unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.BatchTabsAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &source,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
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
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    let tabs = || {
        descendants(window.upcast_ref())
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Button>().ok())
            .filter(|b| b.action_name().as_deref() == Some("win.activate-tab"))
            .collect::<Vec<_>>()
    };
    let at = |path: &Path, count: u32, marker: &OsStr| {
        until(
            || {
                window.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str())
                    && model.n_items() == count
                    && (0..model.n_items())
                        .any(|i| model.native_name_at(i).as_deref() == Some(marker))
                    && status.text() != "正在读取目录…"
            },
            "exact native tab snapshot committed",
        )
    };
    let rank = |name: &OsStr| {
        (0..model.n_items())
            .find(|i| model.native_name_at(*i).as_deref() == Some(name))
            .unwrap()
    };
    let selected = || {
        (0..model.n_items())
            .filter(|i| selection.is_selected(*i))
            .map(|i| model.native_name_at(i).unwrap())
            .collect::<HashSet<_>>()
    };
    at(&source, 4, a);
    assert_eq!(tabs().len(), 1);
    assert!(list.grab_focus());
    selection.select_item(rank(a), true);
    selection.select_item(rank(OsStr::new("ordinary-file")), false);
    let mixed = selected();
    action("win.open-folder-in-tab");
    until(
        || status.text().contains("文件夹"),
        "mixed group refusal reports folder-only scope",
    );
    settle();
    assert_eq!(
        tabs().len(),
        1,
        "mixed selection cannot partially create tabs"
    );
    assert_eq!(selected(), mixed);
    selection.select_item(rank(a), true);
    selection.select_item(rank(b), false);
    selection.select_item(rank(c), false);
    let original_selection = selected();
    let held = fixture.0.join("held-before-request");
    fs::rename(source.join(b), &held).unwrap();
    fs::create_dir(source.join(b)).unwrap();
    fs::write(source.join(b).join("replacement-marker"), b"never open").unwrap();
    action("win.open-folder-in-tab");
    until(
        || status.text() == "文件夹已变化或不可访问，未打开新标签页。",
        "whole-group preflight explicitly refused changed directory",
    );
    settle();
    assert_eq!(
        tabs().len(),
        1,
        "one changed directory refuses the entire group"
    );
    assert_eq!(
        window.title().as_deref(),
        Some(crate::browser_title(source.as_os_str()).as_str())
    );
    assert!(
        !(0..model.n_items())
            .any(|i| model.native_name_at(i).as_deref() == Some(OsStr::new("replacement-marker")))
    );
    fs::remove_dir_all(source.join(b)).unwrap();
    fs::rename(&held, source.join(b)).unwrap();
    action("win.refresh");
    at(&source, 4, a);
    selection.select_item(rank(a), true);
    selection.select_item(rank(b), false);
    selection.select_item(rank(c), false);
    assert_eq!(selected(), original_selection);
    assert!(list.grab_focus());
    action("win.open-folder-in-tab");
    selection.select_item(rank(a), true);
    selection.select_item(rank(b), false);
    selection.select_item(rank(c), false);
    assert_eq!(selected(), original_selection);
    until(
        || status.text() == "目录或选区已变化，未打开新标签页。",
        "same-turn selection epoch rejects stale preflight even after exact group restored",
    );
    assert_eq!(tabs().len(), 1);
    assert_eq!(
        window.title().as_deref(),
        Some(crate::browser_title(source.as_os_str()).as_str())
    );
    assert!(list.grab_focus());
    if std::env::var("GDK_BACKEND").as_deref() == Ok("x11") {
        let xdo = |args: &[&str]| {
            let out = std::process::Command::new("xdotool")
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        let xid = xdo(&[
            "search",
            "--all",
            "--onlyvisible",
            "--pid",
            &std::process::id().to_string(),
            "--name",
            "^JWM Files",
        ]);
        assert_eq!(xid.lines().count(), 1);
        xdo(&["windowfocus", "--sync", xid.trim()]);
        xdo(&["key", "--clearmodifiers", "ctrl+Return"]);
    } else {
        action("win.open-folder-in-tab");
    }
    at(&source.join(a), 1, OsStr::new("marker-a"));
    until(
        || tabs().len() == 4,
        "three adjacent directory tabs published atomically",
    );
    let tab_buttons = tabs();
    for (button, path) in tab_buttons.iter().zip([
        source.clone(),
        source.join(a),
        source.join(b),
        source.join(c),
    ]) {
        assert!(
            button
                .tooltip_text()
                .unwrap()
                .contains(&jwm_file_core::display_native_name(path.as_os_str())),
            "tabs follow original listing order with exact native paths"
        );
    }
    assert!(tab_buttons[1].has_css_class("suggested-action"));
    tab_buttons[0].emit_clicked();
    at(&source, 4, a);
    until(
        || selected() == original_selection,
        "origin restores the exact directory group selection",
    );
    // Inactive tabs retain their observed identity until their first actual scan.
    let held = fixture.0.join("held-inactive-b");
    fs::rename(source.join(b), &held).unwrap();
    std::os::unix::fs::symlink(&poison, source.join(b)).unwrap();
    tab_buttons[2].emit_clicked();
    until(
        || status.text() == "文件夹已变化或不可访问，未加载标签页。",
        "inactive observed directory refuses same-name symlink replacement",
    );
    assert!(!(0..model.n_items()).any(|i|model.native_name_at(i).as_deref()==Some(OsStr::new("must-never-be-listed"))));
    assert_eq!(tabs().len(), 4);
    tab_buttons[3].emit_clicked();
    at(&source.join(c), 1, OsStr::new("marker-c"));
    assert_eq!(fs::read(held.join("marker-b")).unwrap(), b"marker-b");
    assert_eq!(
        fs::read(poison.join("must-never-be-listed")).unwrap(),
        b"symlink replacement"
    );
    window.close();
    println!(
        "GTK4 batch directory tabs: atomic adjacent native listing order, first active/origin selection preserved, mixed and replaced groups refused, inactive symlink replacement guarded"
    );
}
