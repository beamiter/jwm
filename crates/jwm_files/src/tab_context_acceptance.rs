use crate::{copy_ui, row_model::FileRowModel};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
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
        assert!(Instant::now() < deadline, "tab context timed out: {why}");
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}
fn settle() {
    let deadline = Instant::now() + Duration::from_millis(150);
    while Instant::now() < deadline {
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(2));
    }
}
fn is_x11() -> bool {
    std::env::var("GDK_BACKEND").as_deref() == Ok("x11")
}

fn xdo(args: &[&str]) -> String {
    let out = std::process::Command::new("xdotool")
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn window_id() -> String {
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
    xid.trim().to_owned()
}

fn popup(window: &gtk::Window, anchor: &gtk::Button) -> gtk::PopoverMenu {
    until(
        || anchor.is_mapped() && anchor.width() > 0,
        "tab anchor allocated",
    );
    if is_x11() {
        let xid = window_id();
        xdo(&["windowfocus", "--sync", &xid]);
        let b = anchor.compute_bounds(window).unwrap();
        let x = (b.x() + b.width() / 2.0).round() as i32;
        let y = (b.y() + b.height() / 2.0).round() as i32;
        xdo(&[
            "mousemove",
            "--window",
            &xid,
            &x.to_string(),
            &y.to_string(),
        ]);
        xdo(&["click", "3"]);
    } else {
        use glib::translate::IntoGlib;
        assert!(anchor.grab_focus());
        until(
            || anchor.has_focus(),
            "tab anchor has native keyboard focus",
        );
        let controllers = anchor.observe_controllers();
        let mut consumed = false;
        for i in 0..controllers.n_items() {
            if let Some(key) = controllers
                .item(i)
                .and_downcast::<gtk::EventControllerKey>()
            {
                consumed |= key.emit_by_name::<bool>(
                    "key-pressed",
                    &[
                        &gtk::gdk::Key::F10.into_glib(),
                        &0u32,
                        &gtk::gdk::ModifierType::SHIFT_MASK,
                    ],
                );
            }
        }
        assert!(consumed, "tab focused ShiftF10 controller handles menu");
    }
    let mut menu = None;
    until(
        || {
            menu = descendants(window.upcast_ref())
                .into_iter()
                .find(|w| w.widget_name() == "jwm-files-tab-menu" && w.is_mapped())
                .and_then(|w| w.downcast::<gtk::PopoverMenu>().ok());
            menu.is_some()
        },
        "native scoped tab context popup mapped",
    );
    menu.unwrap()
}

#[test]
#[ignore = "requires a private X11 or native Wayland display (X11 uses xdotool); run in its own process"]
fn native_tab_menu_closes_groups_and_reopens_without_reloading_the_survivor() {
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(
        std::env::temp_dir().join(format!("jwm-tab-context-{}-{nonce}", std::process::id())),
    );
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let paths = ["A", "B", "C", "D"].map(|name| fixture.0.join(name));
    for (path, marker) in paths
        .iter()
        .zip(["marker-a", "marker-b", "marker-c", "marker-d"])
    {
        fs::create_dir(path).unwrap();
        fs::write(path.join(marker), marker.as_bytes()).unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.TabContextAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &paths[0],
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
    let id = |button: &gtk::Button| button.action_target_value().unwrap().get::<u64>().unwrap();
    let at = |path: &Path, marker: &str| {
        until(
            || {
                window.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str())
                    && model.n_items() == 1
                    && model.native_name_at(0).as_deref() == Some(std::ffi::OsStr::new(marker))
                    && status.text() != "正在读取目录…"
            },
            "exact tab model committed",
        )
    };
    let navigate = |path: &Path, marker: &str| {
        action("win.location");
        let entry = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|w| w.downcast::<gtk::Entry>().ok())
            .unwrap();
        entry.set_text(&crate::native_path::path_text(path).0);
        entry.emit_activate();
        at(path, marker);
    };
    at(&paths[0], "marker-a");
    for index in 1..4 {
        action("win.new-tab");
        until(|| tabs().len() == index + 1, "new fixture tab created");
        navigate(
            &paths[index],
            ["marker-a", "marker-b", "marker-c", "marker-d"][index],
        );
    }
    let initial = tabs();
    let original_ids = initial.iter().map(id).collect::<Vec<_>>();
    initial[0].emit_clicked();
    at(&paths[0], "marker-a");
    selection.select_item(0, true);
    let survivor_row = model.item(0).unwrap();
    let survivor_selection = selection.selection().copy();
    let menu = popup(&window, &initial[1]);
    gtk::prelude::WidgetExt::activate_action(&menu, "tab.close-right", None).unwrap();
    until(
        || tabs().len() == 2,
        "background anchor closed only tabs to its right",
    );
    assert_eq!(
        window.title().as_deref(),
        Some(crate::browser_title(paths[0].as_os_str()).as_str())
    );
    assert_eq!(
        model.item(0).unwrap(),
        survivor_row,
        "surviving active tab does not reload its model"
    );
    assert!(selection.selection().equals(&survivor_selection));
    assert!(tabs()[0].has_css_class("suggested-action"));
    for expected in [3, 4] {
        if is_x11() {
            assert!(list.grab_focus());
            let xid = window_id();
            xdo(&["windowfocus", "--sync", &xid]);
            xdo(&["key", "--clearmodifiers", "ctrl+shift+t"]);
        } else {
            action("win.reopen-tab");
        }
        until(
            || tabs().len() == expected && status.text() != "正在读取目录…",
            "closed tab reopened with fresh identity",
        );
    }
    let reopened = tabs();
    for (button, path) in reopened.iter().zip(&paths) {
        assert!(
            button
                .tooltip_text()
                .unwrap()
                .contains(&jwm_file_core::display_native_name(path.as_os_str())),
            "reopen restores original tab position/order"
        );
    }
    assert_ne!(id(&reopened[2]), original_ids[2]);
    assert_ne!(id(&reopened[3]), original_ids[3]);
    // Old popup authority cannot survive even a reorder that keeps the anchor tab alive.
    let stale = popup(&window, &reopened[1]);
    let parameter = (id(&reopened[1]), id(&reopened[3]), true).to_variant();
    gtk::prelude::WidgetExt::activate_action(&window, "win.move-tab", Some(&parameter)).unwrap();
    until(
        || id(tabs().last().unwrap()) == original_ids[1],
        "anchor reordered after rightmost tab",
    );
    let before = tabs().iter().map(id).collect::<Vec<_>>();
    let _ = gtk::prelude::WidgetExt::activate_action(&stale, "tab.close", None);
    settle();
    assert_eq!(
        tabs().iter().map(id).collect::<Vec<_>>(),
        before,
        "stale reordered popup cannot close any tab"
    );
    let anchor = tabs().last().unwrap().clone();
    assert!(
        !anchor.has_css_class("suggested-action"),
        "kept close-others target starts inactive"
    );
    let menu = popup(&window, &anchor);
    gtk::prelude::WidgetExt::activate_action(&menu, "tab.close-others", None).unwrap();
    until(
        || tabs().len() == 1,
        "close others retained only inactive anchored target",
    );
    at(&paths[1], "marker-b");
    assert_eq!(id(&tabs()[0]), original_ids[1]);
    assert!(tabs()[0].has_css_class("suggested-action"));
    window.close();
    println!(
        "GTK4 tab context: background grouped close preserved active model/selection, reopen restored order with fresh IDs, stale reorder scope refused, inactive close-others activated survivor"
    );
}

#[test]
#[ignore = "requires a private display (X11 uses xdotool) and a disposable XDG_STATE_HOME"]
fn native_pinned_tabs_preserve_view_group_close_and_saved_session() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let scratch =
        PathBuf::from(std::env::var_os("XDG_STATE_HOME").expect("private test state root"));
    let record = scratch.join("jwm-files/tabs-v1");
    assert!(scratch.is_absolute() && scratch.is_dir() && !record.exists());
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture =
        Fixture(std::env::temp_dir().join(format!("jwm-tab-pins-{}-{nonce}", std::process::id())));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let paths = [
        fixture.0.join("A"),
        fixture.0.join(OsStr::from_bytes(b"B-%\x80")),
        fixture.0.join("C"),
        fixture.0.join("D"),
    ];
    for path in &paths {
        fs::create_dir(path).unwrap();
        fs::write(path.join("marker"), b"view witness").unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.PinnedTabAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &paths[0],
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let actions = |target: &gtk::Widget, name: &str, parameter: Option<&glib::Variant>| {
        gtk::prelude::WidgetExt::activate_action(target, name, parameter).unwrap();
    };
    let window_action = |name| actions(window.upcast_ref(), name, None);
    let visible_tabs = |window: &gtk::Window| {
        descendants(window.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
            .filter(|button| button.action_name().as_deref() == Some("win.activate-tab"))
            .collect::<Vec<_>>()
    };
    let id = |button: &gtk::Button| button.action_target_value().unwrap().get::<u64>().unwrap();
    let order = || visible_tabs(&window).iter().map(id).collect::<Vec<_>>();
    let pinned = |button: &gtk::Button| button.has_css_class("jwm-files-tab-pinned");
    let pin_state = |window: &gtk::Window| {
        window
            .downcast_ref::<gtk::ApplicationWindow>()
            .unwrap()
            .lookup_action("pin-current-tab")
            .and_then(|action| action.state())
            .and_then(|state| state.get::<bool>())
            .unwrap()
    };
    let label = |name: &str| {
        descendants(window.upcast_ref())
            .into_iter()
            .find(|widget| widget.widget_name() == name)
            .unwrap()
            .downcast::<gtk::Label>()
            .unwrap()
    };
    let status = label("jwm-files-directory-status");
    let notice = label("jwm-files-operation-status");
    let selection = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::ListView>().ok())
        .find_map(|list| list.model().and_downcast::<gtk::MultiSelection>())
        .unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    let at = |path: &Path| {
        until(
            || {
                window.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str())
                    && model.n_items() == 1
                    && model.native_name_at(0).as_deref() == Some(OsStr::new("marker"))
                    && status.text() != "正在读取目录…"
            },
            "target tab received its exact directory",
        );
    };
    let assert_label = |menu: &gtk::PopoverMenu, text: &str| {
        assert!(
            descendants(menu.upcast_ref()).iter().any(|widget| widget
                .downcast_ref::<gtk::Label>()
                .is_some_and(|label| label.text() == text)),
            "missing menu label {text}"
        );
    };
    at(&paths[0]);
    assert!(!visible_tabs(&window)[0].is_mapped());
    assert!(!pin_state(&window));
    window_action("win.pin-current-tab");
    until(
        || visible_tabs(&window)[0].is_mapped() && pinned(&visible_tabs(&window)[0]),
        "operation action exposes the sole pinned tab",
    );
    assert!(pin_state(&window));
    for path in &paths[1..] {
        window_action("win.new-tab");
        window_action("win.location");
        let entry = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
            .unwrap();
        entry.set_text(&crate::native_path::path_text(path).0);
        entry.emit_activate();
        at(path);
        assert!(!pin_state(&window));
    }
    let original = visible_tabs(&window);
    let ids = original.iter().map(id).collect::<Vec<_>>();
    original[2].emit_clicked();
    at(&paths[2]);
    selection.select_item(0, true);
    let active_row = model.item(0).unwrap();
    let menu = popup(&window, &original[3]);
    assert_label(&menu, "固定标签页");
    actions(menu.upcast_ref(), "tab.toggle-pin", None);
    until(
        || order() == [ids[0], ids[3], ids[1], ids[2]] && pinned(&original[3]),
        "inactive D joins the pinned prefix",
    );
    assert_eq!(model.item(0).unwrap(), active_row);
    assert!(selection.is_selected(0));
    assert!(!pin_state(&window));

    let stale = popup(&window, &original[1]);
    actions(
        window.upcast_ref(),
        "win.toggle-pin-tab",
        Some(&ids[1].to_variant()),
    );
    until(
        || pinned(&original[1]) && !stale.is_mapped(),
        "pin status revokes old popup without moving the anchor",
    );
    let _ = gtk::prelude::WidgetExt::activate_action(&stale, "tab.toggle-pin", None);
    settle();
    assert!(pinned(&original[1]));
    assert_eq!(order(), [ids[0], ids[3], ids[1], ids[2]]);

    actions(
        window.upcast_ref(),
        "win.close-tab-by-id",
        Some(&ids[3].to_variant()),
    );
    assert_eq!(notice.text(), "标签页已固定，取消固定后可关闭。");
    let menu = popup(&window, &original[0]);
    actions(menu.upcast_ref(), "tab.close-right", None);
    until(
        || order() == [ids[0], ids[3], ids[1]],
        "close right preserves the pinned tabs",
    );
    at(&paths[0]);
    assert!(pin_state(&window));
    let menu = popup(&window, &original[3]);
    assert_label(&menu, "取消固定");
    actions(menu.upcast_ref(), "tab.toggle-pin", None);
    until(
        || order() == [ids[0], ids[1], ids[3]] && !pinned(&original[3]),
        "unpin moves D into the ordinary group",
    );
    original[3].emit_clicked();
    at(&paths[3]);
    assert!(!pin_state(&window));

    window_action("win.save-tabs");
    until(
        || status.text() == "已保存此窗口的标签页。",
        "session save committed",
    );
    let bytes = fs::read(&record).unwrap();
    assert!(bytes.starts_with(b"JWMFILE2\x03\x02\x02"));
    let saved = crate::saved_session::SavedTabs::decode(&bytes).unwrap();
    assert_eq!(
        saved.paths,
        [paths[0].clone(), paths[1].clone(), paths[3].clone()]
    );
    assert_eq!((saved.active, saved.pinned), (2, 2));
    window_action("win.restore-tabs");
    until(
        || app.windows().len() == 2,
        "saved pinned session opened another window",
    );
    let restored = app
        .windows()
        .into_iter()
        .find(|other| other != &window)
        .unwrap();
    let restored_tabs = visible_tabs(&restored);
    assert_eq!(restored_tabs.len(), 3);
    assert_eq!(
        restored_tabs.iter().map(pinned).collect::<Vec<_>>(),
        [true, true, false]
    );
    assert!(restored_tabs[2].has_css_class("suggested-action"));
    assert!(!pin_state(&restored));
    until(
        || restored.title().as_deref() == Some(crate::browser_title(paths[3].as_os_str()).as_str()),
        "restored active ordinary tab opens its exact directory",
    );
    restored.close();

    crate::open_window(
        &app,
        &paths[2],
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let second = app
        .windows()
        .into_iter()
        .find(|other| other != &window)
        .unwrap();
    let title = |path: &Path| crate::browser_title(path.as_os_str());
    until(
        || {
            second.title().as_deref() == Some(title(&paths[2]).as_str())
                && descendants(second.upcast_ref()).iter().any(|widget| {
                    widget
                        .downcast_ref::<gtk::ListView>()
                        .and_then(|list| list.model())
                        .is_some_and(|model| model.n_items() == 1)
                })
        },
        "another window has loaded its own directory",
    );
    window_action("win.save-workspace");
    until(
        || status.text() == "已保存所有文件窗口的标签页。",
        "both windows were saved in one record",
    );
    assert_eq!(fs::read(record).unwrap(), bytes);
    let workspace = fs::read(scratch.join("jwm-files/workspace-v1")).unwrap();
    let saved_windows = crate::saved_session::decode_workspace(&workspace).unwrap();
    assert_eq!(saved_windows.len(), 2);
    assert_eq!(saved_windows[0].paths, [paths[2].clone()]);
    assert_eq!(saved_windows[1], saved);

    second.close();
    window_action("win.restore-workspace");
    until(
        || {
            let additional = app.windows().into_iter().filter(|other| other != &window);
            let titles = additional
                .filter_map(|window| window.title())
                .collect::<Vec<_>>();
            titles.iter().any(|text| text.as_str() == title(&paths[2]))
                && titles.iter().any(|text| text.as_str() == title(&paths[3]))
        },
        "both saved windows opened as a group without replacing the current window",
    );
    for restored in app.windows().into_iter().filter(|other| other != &window) {
        if restored.title().as_deref() == Some(title(&paths[3]).as_str()) {
            let tabs = visible_tabs(&restored);
            assert_eq!(
                tabs.iter().map(pinned).collect::<Vec<_>>(),
                [true, true, false]
            );
            assert!(tabs[2].has_css_class("suggested-action"));
        }
        restored.close();
    }
    window.close();
    println!(
        "GTK4 pinned tabs: exact menu scoping, close protection and raw-path save/restore verified"
    );
}
