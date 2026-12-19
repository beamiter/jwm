use crate::{copy_ui, row_model::FileRowModel};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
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
fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut result = vec![widget.clone()];
    let mut next = widget.first_child();
    while let Some(child) = next {
        next = child.next_sibling();
        result.extend(descendants(&child));
    }
    result
}
#[track_caller]
fn until(mut predicate: impl FnMut() -> bool, why: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !predicate() {
        assert!(Instant::now() < deadline, "tab switcher timed out: {why}");
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}
fn named<T: IsA<gtk::Widget> + IsA<glib::Object>>(window: &gtk::Window, name: &str) -> T {
    descendants(window.upcast_ref())
        .into_iter()
        .find(|widget| widget.widget_name() == name)
        .unwrap_or_else(|| panic!("missing {name}"))
        .downcast::<T>()
        .unwrap()
}
fn action(window: &gtk::Window, name: &str, value: Option<&glib::Variant>) {
    gtk::prelude::WidgetExt::activate_action(window, name, value).unwrap();
}
fn tab_buttons(window: &gtk::Window) -> Vec<gtk::Button> {
    descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
        .filter(|button| button.action_name().as_deref() == Some("win.activate-tab"))
        .collect()
}
fn active_id(window: &gtk::Window) -> u64 {
    tab_buttons(window)
        .into_iter()
        .find(|button| button.has_css_class("suggested-action"))
        .unwrap()
        .action_target_value()
        .unwrap()
        .get()
        .unwrap()
}
fn rows(list: &gtk::ListBox) -> Vec<gtk::ListBoxRow> {
    let mut rows = Vec::new();
    let mut child = list.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        if let Ok(row) = widget.downcast::<gtk::ListBoxRow>() {
            rows.push(row);
        }
    }
    rows
}
fn row_text(row: &gtk::ListBoxRow) -> String {
    descendants(row.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
        .map(|label| label.text().to_string())
        .collect::<Vec<_>>()
        .join(" ")
}
fn controls(
    window: &gtk::Window,
) -> (
    gtk::Popover,
    gtk::Entry,
    gtk::ListBox,
    gtk::EventControllerKey,
) {
    let popup = named(window, "jwm-files-tab-switcher-popup");
    let entry: gtk::Entry = named(window, "jwm-files-tab-switcher-entry");
    let list = named(window, "jwm-files-tab-switcher-list");
    let controllers = entry.observe_controllers();
    let keys = (0..controllers.n_items())
        .find_map(|index| {
            let keys = controllers
                .item(index)
                .and_downcast::<gtk::EventControllerKey>()?;
            (keys.name().as_deref() == Some("jwm-files-tab-switcher-keys")).then_some(keys)
        })
        .unwrap();
    (popup, entry, list, keys)
}
fn key(keys: &gtk::EventControllerKey, value: gtk::gdk::Key) -> bool {
    use glib::translate::IntoGlib;
    keys.emit_by_name::<bool>(
        "key-pressed",
        &[&value.into_glib(), &0u32, &gtk::gdk::ModifierType::empty()],
    )
}
fn at(window: &gtk::Window, path: &Path) {
    until(
        || window.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str()),
        "the exact stable-ID directory committed",
    );
}
fn visit(window: &gtk::Window, path: &Path) {
    action(window, "win.location", None);
    let address = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .find(|entry| entry.widget_name() != "jwm-files-tab-switcher-entry")
        .unwrap();
    address.set_text(&crate::native_path::path_text(path).0);
    address.emit_activate();
    at(window, path);
}
fn settle() {
    let end = Instant::now() + Duration::from_millis(100);
    until(|| Instant::now() >= end, "stale row dispatch settled");
}

#[test]
#[ignore = "requires a private X11 or Wayland display (X11 uses xdotool); run in its own process"]
fn native_switcher_filters_exact_tabs_and_rejects_stale_rows() {
    let backend = std::env::var("GDK_BACKEND").unwrap();
    assert!(matches!(backend.as_str(), "x11" | "wayland"));
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(
        std::env::temp_dir().join(format!("jwm-tab-switcher-{}-{nonce}", std::process::id())),
    );
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let alpha = fixture.0.join("AlphaParent/shared");
    let beta = fixture.0.join("BetaParent/shared");
    let raw = fixture
        .0
        .join(std::ffi::OsStr::from_bytes(b"RawParent%\x80"))
        .join("shared");
    let lookalike = fixture.0.join("RawParent%�/shared");
    let other = fixture.0.join("OtherWindow/shared");
    let other_next = fixture.0.join("OtherNext/shared");
    for path in [&alpha, &beta, &raw, &lookalike, &other, &other_next] {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("marker"), b"exact tab marker").unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.TabSwitcherAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::CopyBuffer::default();
    crate::open_window(&app, &alpha, &fixture.0, &[], &buffer);
    let window = app.active_window().unwrap();
    at(&window, &alpha);
    let switcher: gtk::MenuButton = named(&window, "jwm-files-tab-switcher-button");
    assert!(
        switcher.popover().is_none(),
        "one tab must not build the popup"
    );
    assert!(
        !window
            .clone()
            .downcast::<gtk::ApplicationWindow>()
            .unwrap()
            .lookup_action("switch-tabs")
            .unwrap()
            .is_enabled()
    );
    for path in [&beta, &raw, &lookalike] {
        action(&window, "win.new-tab", None);
        visit(&window, path);
    }
    let ids: Vec<u64> = tab_buttons(&window)
        .iter()
        .map(|button| button.action_target_value().unwrap().get().unwrap())
        .collect();
    assert_eq!(ids.len(), 4);
    assert!(
        switcher.popover().is_none(),
        "tab updates must leave the popup lazy"
    );
    action(&window, "win.toggle-pin-tab", Some(&ids[0].to_variant()));
    assert!(
        app.accels_for_action("win.switch-tabs")
            .iter()
            .any(|keys| gtk::accelerator_parse(keys.as_str())
                == Some(gtk::accelerator_parse("<Control><Shift>l").unwrap()))
    );
    let selection = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::ListView>().ok())
        .find_map(|view| view.model().and_downcast::<gtk::MultiSelection>())
        .unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    until(
        || model.n_items() == 1,
        "the original main selection was available",
    );
    selection.select_item(0, true);
    if backend == "x11" {
        let run = |args: &[&str]| {
            let output = std::process::Command::new("xdotool")
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let xid = run(&[
            "search",
            "--onlyvisible",
            "--pid",
            &std::process::id().to_string(),
            "--name",
            "^JWM Files",
        ]);
        assert_eq!(xid.lines().count(), 1);
        run(&["windowfocus", "--sync", xid.trim()]);
        run(&["key", "--clearmodifiers", "ctrl+shift+l"]);
    } else {
        action(&window, "win.switch-tabs", None);
    }
    until(
        || switcher.popover().is_some(),
        "the first shortcut lazily created the popup",
    );
    let (popup, entry, list, _keys) = controls(&window);
    let first_popup = popup.clone();
    settle();
    until(
        || popup.is_mapped() && rows(&list).len() == 4,
        "the native switcher mapped all exact tabs",
    );
    assert!(
        rows(&list)
            .iter()
            .any(|row| row_text(row).contains("AlphaParent") && row_text(row).contains("固定"))
    );
    assert!(
        rows(&list)
            .iter()
            .any(|row| row_text(row).contains("RawParent%�") && row_text(row).contains("当前"))
    );
    entry.set_text("is:pinned 状态：本地 shared");
    until(
        || rows(&list).len() == 1 && row_text(&rows(&list)[0]).contains("AlphaParent"),
        "pin and location filters intersected with the folder name",
    );
    entry.set_text("is:remote");
    until(|| rows(&list).is_empty(), "these tabs are all local");
    entry.emit_activate();
    settle();
    assert!(popup.is_visible());
    assert_eq!(active_id(&window), ids[3]);
    entry.set_text("bEtApArEnT is:unpinned SHARED");
    until(
        || rows(&list).len() == 1 && row_text(&rows(&list)[0]).contains("BetaParent"),
        "case-insensitive terms distinguished identical basenames",
    );
    if backend == "x11" {
        assert!(
            std::process::Command::new("xdotool")
                .args(["key", "--clearmodifiers", "Return"])
                .status()
                .unwrap()
                .success()
        );
    } else {
        entry.emit_activate();
    }
    settle();
    at(&window, &beta);
    assert_eq!(active_id(&window), ids[1]);

    switcher.popup();
    let (popup, entry, list, _keys) = controls(&window);
    assert_eq!(
        popup, first_popup,
        "opening the real button reuses its popup"
    );
    entry.set_text(r"\x80 shared 状态：未固定");
    until(
        || rows(&list).len() == 1 && row_text(&rows(&list)[0]).contains(r"RawParent%\x80"),
        "the escaped raw path differed from its UTF-8 lookalike",
    );
    entry.emit_activate();
    at(&window, &raw);
    assert_eq!(active_id(&window), ids[2]);
    assert!(!popup.is_visible());

    action(&window, "win.switch-tabs", None);
    let (popup, entry, list, keys) = controls(&window);
    assert_eq!(popup, first_popup);
    entry.set_text("");
    until(|| rows(&list).len() == 4, "the full list returned");
    list.select_row(Some(&rows(&list)[0]));
    let delegate = entry.delegate().and_downcast::<gtk::Text>().unwrap();
    delegate.emit_by_name::<()>("preedit-changed", &[&"中"]);
    assert!(!key(&keys, gtk::gdk::Key::Down));
    assert!(!key(&keys, gtk::gdk::Key::Escape));
    entry.emit_activate();
    settle();
    assert_eq!(list.selected_row().unwrap().index(), 0);
    assert!(popup.is_visible());
    at(&window, &raw);
    delegate.emit_by_name::<()>("preedit-changed", &[&""]);
    key(&keys, gtk::gdk::Key::Down);
    assert_eq!(list.selected_row().unwrap().index(), 1);
    key(&keys, gtk::gdk::Key::Up);
    assert_eq!(list.selected_row().unwrap().index(), 0);
    entry.emit_activate();
    at(&window, &alpha);
    assert_eq!(active_id(&window), ids[0]);
    assert!(!popup.is_visible());
    selection.select_item(0, true);
    let before = selection.selection().copy();
    action(&window, "win.switch-tabs", None);
    let (popup, entry, list, keys) = controls(&window);
    entry.set_text("no matching tab exists");
    until(
        || {
            rows(&list).is_empty()
                && named::<gtk::Label>(&window, "jwm-files-tab-switcher-empty").is_visible()
        },
        "the no-match state was visible",
    );
    entry.emit_activate();
    settle();
    assert!(popup.is_visible());
    at(&window, &alpha);
    assert_eq!(tab_buttons(&window).len(), 4);
    assert!(before.equals(&selection.selection()));
    key(&keys, gtk::gdk::Key::Escape);
    until(
        || !popup.is_visible(),
        "Escape dismissed without navigation",
    );
    assert!(before.equals(&selection.selection()));

    action(&window, "win.switch-tabs", None);
    let (popup, entry, old_list, _) = controls(&window);
    until(|| popup.is_mapped(), "the stale-order fixture opened");
    assert!(entry.text().is_empty());
    assert!(row_text(&old_list.selected_row().unwrap()).contains("AlphaParent"));
    let old_row = rows(&old_list)[1].clone();
    action(
        &window,
        "win.move-tab",
        Some(&(ids[3], ids[1], false).to_variant()),
    );
    until(
        || !popup.is_visible(),
        "tab reordering retired the old popup",
    );
    old_list.emit_by_name::<()>("row-activated", &[&old_row]);
    settle();
    at(&window, &alpha);
    action(&window, "win.switch-tabs", None);
    let (popup, entry, old_list, _) = controls(&window);
    entry.set_text("BetaParent");
    until(
        || rows(&old_list).len() == 1,
        "the closing-tab row was filtered",
    );
    let closed_row = rows(&old_list)[0].clone();
    action(&window, "win.close-tab-by-id", Some(&ids[1].to_variant()));
    until(|| !popup.is_visible(), "closing retired its exact row");
    action(&window, "win.reopen-tab", None);
    at(&window, &beta);
    let reopened = active_id(&window);
    assert_ne!(reopened, ids[1]);
    action(&window, "win.activate-tab", Some(&ids[0].to_variant()));
    at(&window, &alpha);
    old_list.emit_by_name::<()>("row-activated", &[&closed_row]);
    settle();
    at(&window, &alpha);

    crate::open_window(&app, &other, &fixture.0, &[], &buffer);
    let second = app.active_window().unwrap();
    assert_ne!(window, second);
    at(&second, &other);
    action(&second, "win.new-tab", None);
    visit(&second, &other_next);
    let second_switcher: gtk::MenuButton = named(&second, "jwm-files-tab-switcher-button");
    assert!(second_switcher.popover().is_none());
    second_switcher.popup();
    until(
        || second_switcher.popover().is_some(),
        "the button lazily created the other window's popup",
    );
    let (popup, _, second_list, keys) = controls(&second);
    until(
        || popup.is_mapped() && rows(&second_list).len() == 2,
        "the other window listed only its own tabs",
    );
    second_list.emit_by_name::<()>("row-activated", &[&closed_row]);
    settle();
    at(&second, &other_next);
    at(&window, &alpha);
    assert!(popup.is_visible());
    key(&keys, gtk::gdk::Key::Escape);
    until(|| !popup.is_visible(), "the window-local popup dismissed");
    for _ in 2..16 {
        action(&second, "win.new-tab", None);
        at(&second, &other_next);
    }
    assert_eq!(tab_buttons(&second).len(), 16);
    action(&second, "win.switch-tabs", None);
    let (popup, entry, list, keys) = controls(&second);
    until(
        || popup.is_mapped() && rows(&list).len() == 16,
        "all sixteen tabs appeared in the bounded popup",
    );
    let scroller = descendants(popup.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::ScrolledWindow>().ok())
        .unwrap();
    let selected_visible = || {
        list.selected_row().is_some_and(|row| {
            row.compute_bounds(&scroller).is_some_and(|bounds| {
                bounds.height() > 0.0
                    && bounds.y() >= -1.0
                    && bounds.y() + bounds.height() <= scroller.height() as f32 + 1.0
            })
        })
    };
    settle();
    until(
        || {
            list.selected_row().is_some_and(|row| row.index() == 15)
                && scroller.vadjustment().value() > 0.0
                && selected_visible()
        },
        "the active last tab scrolled into the popup viewport",
    );
    let bottom = scroller.vadjustment().value();
    key(&keys, gtk::gdk::Key::Up);
    until(
        || list.selected_row().is_some_and(|row| row.index() == 14) && selected_visible(),
        "Up kept its selected tab visible",
    );
    list.select_row(Some(&rows(&list)[0]));
    key(&keys, gtk::gdk::Key::Down);
    until(
        || {
            list.selected_row().is_some_and(|row| row.index() == 1)
                && selected_visible()
                && scroller.vadjustment().value() < bottom
        },
        "Down revealed a selected tab near the beginning",
    );
    assert!(
        entry.has_focus()
            || gtk::prelude::GtkWindowExt::focus(&second)
                .is_some_and(|focus| focus.is_ancestor(&entry))
    );
    key(&keys, gtk::gdk::Key::Escape);
    second.close();
    window.close();
    println!(
        "GTK4 tab switcher: exact native IDs, case-insensitive paths, pinned/current markers and keyboard navigation stayed window-local"
    );
    println!(
        "GTK4 tab switcher: empty results, Escape, reordered and closed/reopened rows never navigated a stale tab"
    );
}

#[test]
#[ignore = "requires a private X11 or Wayland display; run in its own process"]
fn native_tab_strip_reveals_active_tab_without_stealing_focus() {
    use std::{cell::Cell, rc::Rc};
    let backend = std::env::var("GDK_BACKEND").unwrap();
    assert!(matches!(backend.as_str(), "x11" | "wayland"));
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "jwm-tab-strip-scroll-{}-{nonce}",
        std::process::id()
    )));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let selected_name = std::ffi::OsStr::from_bytes(b"selected%\x80.txt");
    let paths = (0..16)
        .map(|index| {
            fixture.0.join(format!(
                "long-directory-label-{index:02}-with-native-context"
            ))
        })
        .collect::<Vec<_>>();
    for path in &paths {
        fs::create_dir(path).unwrap();
        fs::write(path.join("marker.txt"), b"unselected marker").unwrap();
        fs::write(path.join(selected_name), b"exact selected row").unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.TabStripScrollAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window_with_tabs(
        &app,
        crate::tabs::Tabs::from_saved(crate::saved_session::SavedTabs {
            paths: paths.clone(),
            active: 15,
            pinned: 0,
        })
        .unwrap(),
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
        None,
    );
    let window = app.active_window().unwrap();
    let list = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::ListView>().ok())
        .find(|list| {
            list.model()
                .is_some_and(|model| model.is::<gtk::MultiSelection>())
        })
        .unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    let ready = |path: &Path| {
        at(&window, path);
        until(
            || model.n_items() == 2,
            "the exact selected-row fixture committed",
        );
    };
    let choose = || {
        let row = (0..model.n_items())
            .find(|row| model.native_name_at(*row).as_deref() == Some(selected_name))
            .unwrap();
        selection.select_item(row, true);
        assert!(list.grab_focus());
    };
    let exact_selection = || {
        let selected = selection.selection();
        selected.size() == 1
            && model.native_name_at(selected.minimum()).as_deref() == Some(selected_name)
    };
    ready(&paths[15]);
    choose();
    let ids = tab_buttons(&window)
        .iter()
        .map(|button| button.action_target_value().unwrap().get::<u64>().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), 16);
    let scroll: gtk::ScrolledWindow = named(&window, "jwm-files-tab-strip-scroll");
    let adjustment = scroll.hadjustment();
    settle();
    until(
        || adjustment.upper() > adjustment.page_size() + 500.0,
        "sixteen long labels caused actual horizontal overflow",
    );
    let visible = |id| {
        tab_buttons(&window)
            .into_iter()
            .find(|button| button.action_target_value().unwrap().get::<u64>() == Some(id))
            .is_some_and(|button| {
                button.is_mapped()
                    && button.compute_bounds(&scroll).is_some_and(|bounds| {
                        bounds.width() > 0.0
                            && bounds.x() >= -1.0
                            && bounds.x() + bounds.width() <= scroll.width() as f32 + 1.0
                    })
            })
    };
    let primary_focus = || {
        gtk::prelude::GtkWindowExt::focus(&window).is_some_and(|focus| {
            focus == *list.upcast_ref::<gtk::Widget>() || focus.is_ancestor(&list)
        })
    };
    until(
        || visible(ids[15]) && adjustment.value() > 0.0,
        "the initial last active tab was revealed",
    );
    assert!(primary_focus());
    assert!(exact_selection());
    action(&window, "win.activate-tab", Some(&ids[0].to_variant()));
    ready(&paths[0]);
    until(
        || visible(ids[0]) && adjustment.value() < 2.0,
        "the first tab was revealed at the leading edge",
    );
    assert!(primary_focus());
    choose();
    assert!(exact_selection());
    action(&window, "win.activate-tab", Some(&ids[15].to_variant()));
    ready(&paths[15]);
    until(
        || visible(ids[15]),
        "the last tab returned fully inside the viewport",
    );
    assert!(primary_focus());
    assert!(exact_selection());

    // A late first-tab reveal must not win against the immediately newer last.
    action(&window, "win.activate-tab", Some(&ids[0].to_variant()));
    action(&window, "win.activate-tab", Some(&ids[15].to_variant()));
    ready(&paths[15]);
    until(
        || visible(ids[15]),
        "rapid switching retained only the latest reveal target",
    );
    settle();
    assert!(visible(ids[15]));
    assert!(exact_selection());
    assert!(primary_focus());
    action(&window, "win.activate-tab", Some(&ids[0].to_variant()));
    ready(&paths[0]);
    until(
        || visible(ids[0]),
        "the first tab retained its own saved selection",
    );
    assert!(exact_selection());
    assert!(primary_focus());
    action(&window, "win.activate-tab", Some(&ids[15].to_variant()));
    ready(&paths[15]);
    until(
        || visible(ids[15]),
        "the last tab retained its own saved selection",
    );
    assert!(exact_selection());
    assert!(primary_focus());
    let changes = Rc::new(Cell::new(0));
    model.connect_items_changed({
        let changes = changes.clone();
        move |_, _, _, _| changes.set(changes.get() + 1)
    });
    let before_selection = selection.selection().copy();
    let before_focus = gtk::prelude::GtkWindowExt::focus(&window);
    let manual = ((adjustment.upper() - adjustment.page_size()) / 2.0).floor();
    adjustment.set_value(manual);
    settle();
    assert!(
        (adjustment.value() - manual).abs() < 2.0,
        "manual scrolling was recentered without a presentation change"
    );
    assert_eq!(changes.get(), 0);
    assert!(before_selection.equals(&selection.selection()));
    assert_eq!(gtk::prelude::GtkWindowExt::focus(&window), before_focus);
    assert_eq!(active_id(&window), ids[15]);
    fs::write(
        paths[15].join("watch-refresh.txt"),
        b"automatic listing refresh",
    )
    .unwrap();
    until(
        || model.n_items() == 3 && changes.get() > 0,
        "an actual watched worker commit refreshed the current directory",
    );
    settle();
    assert!(
        (adjustment.value() - manual).abs() < 2.0,
        "an unchanged tab presentation recentered after a watched listing commit"
    );
    assert!(exact_selection());
    assert!(primary_focus());
    assert_eq!(active_id(&window), ids[15]);
    window.close();
    println!(
        "GTK4 tab strip: sixteen long labels revealed first and last active tabs without stealing primary selection or focus"
    );
    println!(
        "GTK4 tab strip: rapid switching discarded stale reveals and manual scrolling did not reload or recenter the view"
    );
}


#[test]
#[ignore = "requires the private nested Wayland and real offline Fcitx diagnostic"]
fn diagonal_native_fcitx_tab_switcher_commit_never_activates_a_tab() {
    assert_eq!(std::env::var("GDK_BACKEND").as_deref(), Ok("wayland"));
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
    let receipt = runtime.join("files-pinyin-acceptance");
    assert!(receipt.is_dir());
    gtk::init().unwrap();
    let fixture = Fixture(runtime.join("files-tab-ime-fixture"));
    fs::create_dir(&fixture.0).unwrap();
    let alpha = fixture.0.join("Alpha");
    let cjk = fixture.0.join("你好");
    let beta = fixture.0.join("Beta");
    for dir in [&alpha, &cjk, &beta] {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join("marker"), b"isolated tab witness").unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.TabImeAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let clipboard = copy_ui::CopyBuffer::default();
    crate::open_window(&app, &alpha, &fixture.0, &[], &clipboard);
    let window = app.active_window().unwrap();
    at(&window, &alpha);
    for path in [&cjk, &beta] {
        action(&window, "win.new-tab", None);
        visit(&window, path);
    }
    let cjk_id = tab_buttons(&window)[1].action_target_value().unwrap().get::<u64>().unwrap();
    let origin_id = active_id(&window);
    assert_ne!(cjk_id, origin_id);
    window.set_title(Some("JWM Files · Tab IME Probe"));
    let mark = |name: &str| fs::write(receipt.join(name), b"").unwrap();
    let go = |name: &str| until(|| receipt.join(name).is_file(), name);
    mark("ready");
    go("native-parent-focused");
    until(|| window.is_active(), "Wayland parent activation before focus snapshot");
    let button = named::<gtk::MenuButton>(&window, "jwm-files-tab-switcher-button");
    let bounds = button.compute_bounds(&window).expect("mapped native menu button geometry");
    assert!(bounds.width() > 8.0 && bounds.height() > 8.0);
    let center = format!("{} {}",
        (bounds.x() + bounds.width() / 2.0).round() as i32,
        (bounds.y() + bounds.height() / 2.0).round() as i32);
    fs::write(receipt.join("switcher-button-center"), center).unwrap();
    mark("origin-captured");
    until(|| named::<gtk::MenuButton>(&window, "jwm-files-tab-switcher-button")
        .popover().is_some_and(|popup| popup.is_visible()), "physical pointer opens the tab switcher");
    let (popup, entry, list, _) = controls(&window);
    until(|| popup.is_visible() && list.selected_row().is_some(), "tab switcher ready");
    let composing = std::rc::Rc::new(std::cell::Cell::new(false));
    entry.delegate().and_downcast::<gtk::Text>().unwrap().connect_preedit_changed({
        let composing = composing.clone();
        move |_, preedit| composing.set(!preedit.is_empty())
    });
    let focused_entry = || {
        gtk::prelude::GtkWindowExt::focus(&window)
            .is_some_and(|focus| focus == entry.clone().upcast::<gtk::Widget>()
                || focus.is_ancestor(&entry))
    };
    let initial = list.selected_row().unwrap().index();
    mark("switcher-visible");
    until(|| list.selected_row().is_some_and(|row| row.index()!=initial), "first native Down selected another row");
    assert!(focused_entry());
    let selected = list.selected_row().unwrap().index();
    mark("down");
    until(|| composing.get(), "real GTK preedit reached tab entry");
    assert_eq!(entry.text(), "");
    assert_eq!(list.selected_row().unwrap().index(), selected);
    assert_eq!(active_id(&window), origin_id);
    mark("preedit");
    go("first-escape");
    until(|| !composing.get(), "first Escape clears preedit");
    assert!(popup.is_visible() && focused_entry());
    assert_eq!(active_id(&window), origin_id);
    assert_eq!(list.selected_row().unwrap().index(), selected);
    mark("escape-retained");
    until(|| !popup.is_visible(), "second Escape closes switcher");
    until(|| window.is_active() && !focused_entry(), "parent window regained native focus");
    // A pointer click is allowed to focus the button, not the previous widget.
    // Exact prior-widget restoration is a separate keyboard-opening test.
    assert_eq!(active_id(&window), origin_id);
    mark("escape-closed");
    until(|| popup.is_visible() && focused_entry(), "physical pointer reopened the tab switcher");
    mark("reopened");
    until(|| entry.text()=="你好" && !composing.get(), "exact composed Chinese text");
    until(|| rows(&list).len()==1 && row_text(&rows(&list)[0]).contains("你好"), "one correct Chinese tab");
    assert!(popup.is_visible() && focused_entry());
    assert_eq!(active_id(&window), origin_id);
    mark("committed");
    until(|| active_id(&window)==cjk_id && !popup.is_visible(), "separate Enter activates exact tab");
    at(&window, &cjk);
    window.close();
    println!("files-tab-pinyin-pointer-v1 down_focus=true escape_cancel_only=true parent_focus=true exact_commit_no_activation=true explicit_single_tab=true");
}
