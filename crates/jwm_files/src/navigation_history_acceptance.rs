use crate::{copy_ui, row_model::FileRowModel};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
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
fn until(mut ready: impl FnMut() -> bool, description: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "history menu timed out: {description}"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}
fn settle() {
    let deadline = Instant::now() + Duration::from_millis(250);
    while Instant::now() < deadline {
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(2));
    }
}
#[test]
#[ignore = "requires a private native X11 or Wayland display; run in its own process"]
fn native_history_menu_uses_exact_tab_visits_and_rejects_stale_rows() {
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(
        std::env::temp_dir().join(format!("jwm-history-menu-{}-{nonce}", std::process::id())),
    );
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let a = fixture.0.join("A");
    let b = fixture.0.join(OsStr::from_bytes(b"B-%\x80"));
    let c = fixture.0.join("C");
    let d = fixture.0.join("D");
    let raw_item = OsStr::from_bytes(b"chosen-%\x81");
    for path in [&a, &b, &c, &d] {
        fs::create_dir(path).unwrap();
        fs::write(path.join(raw_item), b"selected native marker").unwrap();
        fs::write(path.join("other"), b"other").unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.HistoryMenuAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(&app, &a, &fixture.0, &[], &copy_ui::CopyBuffer::default());
    let window = app.active_window().unwrap();
    let list = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::ListView>().ok())
        .find(|v| v.model().is_some_and(|m| m.is::<gtk::MultiSelection>()))
        .unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    let at = |path: &Path| {
        until(
            || {
                window.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str())
                    && model.n_items() == 2
            },
            "exact history location committed",
        )
    };
    let navigate = |path: &Path| {
        action("win.location");
        let entry = descendants(window.upcast_ref())
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Entry>().ok())
            .find(|entry| entry.widget_name() != "jwm-files-history-entry")
            .unwrap();
        entry.set_text(&crate::native_path::path_text(path).0);
        entry.emit_activate();
        at(path);
    };
    let select_raw = || {
        let position = (0..model.n_items())
            .find(|i| model.native_name_at(*i).as_deref() == Some(raw_item))
            .unwrap();
        selection.select_item(position, true);
    };
    let selected_raw = || {
        selection.selection().size() == 1
            && (0..model.n_items()).any(|i| {
                selection.is_selected(i) && model.native_name_at(i).as_deref() == Some(raw_item)
            })
    };
    let button = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-history-button")
        .unwrap()
        .downcast::<gtk::MenuButton>()
        .unwrap();
    let popup = || {
        button.popup();
        let mut found = None;
        until(
            || {
                found = descendants(window.upcast_ref())
                    .into_iter()
                    .find(|w| w.widget_name() == "jwm-files-history-list" && w.is_mapped())
                    .and_then(|w| w.downcast::<gtk::ListBox>().ok());
                found.is_some()
            },
            "history popup mapped",
        );
        found.unwrap()
    };
    let rows_match = |history: &gtk::ListBox, paths: &[&Path], current: usize| {
        for (i, path) in paths.iter().enumerate() {
            let row = history.row_at_index(i as i32).unwrap();
            let labels = descendants(row.upcast_ref())
                .into_iter()
                .filter_map(|w| w.downcast::<gtk::Label>().ok())
                .map(|l| l.text().to_string())
                .collect::<Vec<_>>();
            assert!(
                labels.contains(&jwm_file_core::display_native_name(path.as_os_str())),
                "exact escaped path in row{i}: {labels:?}"
            );
            assert_eq!(labels.iter().any(|s| s == "当前"), i == current);
            assert_eq!(row.is_activatable(), i != current);
        }
        assert!(history.row_at_index(paths.len() as i32).is_none());
    };
    let activate = |history: &gtk::ListBox, index: i32| {
        let row = history.row_at_index(index).unwrap();
        history.emit_by_name::<()>("row-activated", &[&row]);
    };
    at(&a);
    select_raw();
    navigate(&b);
    select_raw();
    navigate(&c);
    select_raw();
    action("win.back");
    at(&b);
    until(selected_raw, "Back restored exact native selection");
    assert!(list.grab_focus());
    if std::env::var("GDK_BACKEND").as_deref() == Ok("x11") {
        let xdo = |arguments: &[&str]| {
            let output = std::process::Command::new("xdotool")
                .args(arguments)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let xid = xdo(&[
            "search",
            "--onlyvisible",
            "--pid",
            &std::process::id().to_string(),
            "--name",
            "^JWM Files",
        ]);
        assert_eq!(xid.lines().count(), 1);
        xdo(&["windowfocus", "--sync", xid.trim()]);
        xdo(&["key", "--clearmodifiers", "alt+Down"]);
    } else {
        action("win.navigation-history");
    }
    until(
        || {
            descendants(window.upcast_ref())
                .into_iter()
                .any(|w| w.widget_name() == "jwm-files-history-popup" && w.is_mapped())
        },
        "primary Alt+Down mapped native history popup",
    );
    let history = popup();
    rows_match(&history, &[&a, &b, &c], 1);
    activate(&history, 0);
    at(&a);
    until(selected_raw, "row0 restored A selection");
    let history = popup();
    rows_match(&history, &[&a, &b, &c], 0);
    activate(&history, 2);
    at(&c);
    until(selected_raw, "row2 restored C selection");
    action("win.back");
    at(&b);
    // Failed target scans must leave the selected history occurrence unchanged.
    let held_c = fixture.0.join("held-C");
    fs::rename(&c, &held_c).unwrap();
    let history = popup();
    activate(&history, 2);
    let status = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-directory-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    until(
        || status.text().starts_with("无法读取目录："),
        "failed history target reported",
    );
    settle();
    assert_eq!(
        window.title().as_deref(),
        Some(crate::browser_title(b.as_os_str()).as_str())
    );
    let history = popup();
    rows_match(&history, &[&a, &b, &c], 1);
    let stale = history.row_at_index(2).unwrap();
    button.popdown();
    navigate(&d);
    // Holding an old widget must not authorize an index that now belongs to a new branch.
    history.emit_by_name::<()>("row-activated", &[&stale]);
    settle();
    at(&d);
    let fresh = popup();
    rows_match(&fresh, &[&a, &b, &d], 2);
    let stale_a = fresh.row_at_index(0).unwrap();
    button.popdown();
    action("win.new-tab");
    settle();
    fresh.emit_by_name::<()>("row-activated", &[&stale_a]);
    settle();
    at(&d);
    let tab_history = popup();
    rows_match(&tab_history, &[&d], 0);
    button.popdown();
    let mut long_paths = vec![d.as_path()];
    for index in 0..24 {
        let path = if index % 2 == 0 { &a } else { &b };
        navigate(path);
        long_paths.push(path.as_path());
    }
    let long_history = popup();
    rows_match(&long_history, &long_paths, 24);
    let mut ancestor = long_history.parent();
    let scroll = loop {
        let widget = ancestor.take().expect("history list is inside a scroller");
        if let Ok(scroll) = widget.clone().downcast::<gtk::ScrolledWindow>() {
            break scroll;
        }
        ancestor = widget.parent();
    };
    until(
        || {
            let adjustment = scroll.vadjustment();
            adjustment.page_size() > 0.0
                && adjustment.upper() > adjustment.page_size()
                && adjustment.value() > 0.0
        },
        "long history is bounded and scrolled to current visit near end",
    );
    assert!(long_history.height() > scroll.height());
    button.popdown();
    window.close();
    println!(
        "GTK4 history menu: exact native chronological visits and saved selections; failed target and stale branch/tab rows refused"
    );
}

#[test]
#[ignore = "requires a private X11 or Wayland display (X11 uses xdotool); run in its own process"]
fn native_history_filter_preserves_duplicate_occurrences_and_rejects_stale_rows() {
    use glib::translate::IntoGlib;
    let backend = std::env::var("GDK_BACKEND").unwrap();
    assert!(matches!(backend.as_str(), "x11" | "wayland"));
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(
        std::env::temp_dir().join(format!("jwm-history-filter-{}-{nonce}", std::process::id())),
    );
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let a = fixture.0.join("AlphaParent/shared");
    let b = fixture
        .0
        .join(OsStr::from_bytes(b"RawBeta%\x80"))
        .join("shared");
    let c = fixture.0.join("OtherParent/shared");
    let first = OsStr::new("first-choice");
    let second = OsStr::from_bytes(b"second-choice%\x81");
    for path in [&a, &b, &c] {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join(first), b"first occurrence selection").unwrap();
        fs::write(path.join(second), b"second occurrence selection").unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.HistoryFilterAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(&app, &a, &fixture.0, &[], &copy_ui::CopyBuffer::default());
    let window = app.active_window().unwrap();
    let primary = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::ListView>().ok())
        .find(|view| {
            view.model()
                .is_some_and(|model| model.is::<gtk::MultiSelection>())
        })
        .unwrap();
    let selection = primary
        .model()
        .and_downcast::<gtk::MultiSelection>()
        .unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    let at = |path: &Path| {
        until(
            || {
                window.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str())
                    && model.n_items() == 2
            },
            "the intended chronological visit committed",
        )
    };
    let choose = |name: &OsStr| {
        let row = (0..model.n_items())
            .find(|row| model.native_name_at(*row).as_deref() == Some(name))
            .unwrap();
        selection.select_item(row, true);
    };
    let selected = |name: &OsStr| {
        selection.selection().size() == 1
            && model
                .native_name_at(selection.selection().minimum())
                .as_deref()
                == Some(name)
    };
    let navigate = |path: &Path| {
        action("win.location");
        let address = descendants(window.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Entry>().ok())
            .find(|entry| entry.widget_name() != "jwm-files-history-entry")
            .unwrap();
        address.set_text(&crate::native_path::path_text(path).0);
        address.emit_activate();
        at(path);
    };
    let find = |name: &str| {
        descendants(window.upcast_ref())
            .into_iter()
            .find(|widget| widget.widget_name() == name)
            .unwrap_or_else(|| panic!("missing history widget {name}"))
    };
    let button = find("jwm-files-history-button")
        .downcast::<gtk::MenuButton>()
        .unwrap();
    let controls = || {
        until(
            || button.popover().is_some_and(|popup| popup.is_mapped()),
            "the filterable history popup mapped",
        );
        let entry = find("jwm-files-history-entry")
            .downcast::<gtk::SearchEntry>()
            .unwrap();
        let list = find("jwm-files-history-list")
            .downcast::<gtk::ListBox>()
            .unwrap();
        let keys = entry.observe_controllers();
        let keys = (0..keys.n_items())
            .find_map(|index| {
                let key = keys.item(index).and_downcast::<gtk::EventControllerKey>()?;
                (key.name().as_deref() == Some("jwm-files-history-keys")).then_some(key)
            })
            .unwrap();
        (entry, list, keys)
    };
    let rows = |list: &gtk::ListBox| {
        let mut found = Vec::new();
        let mut next = list.first_child();
        while let Some(widget) = next {
            next = widget.next_sibling();
            if let Ok(row) = widget.downcast::<gtk::ListBoxRow>()
                && row.is_visible()
                && row.is_child_visible()
            {
                found.push(row);
            }
        }
        found
    };
    let text = |row: &gtk::ListBoxRow| {
        descendants(row.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
            .map(|label| label.text().to_string())
            .collect::<Vec<_>>()
            .join(" ")
    };
    at(&a);
    choose(first);
    navigate(&b);
    choose(first);
    navigate(&a);
    choose(second);
    navigate(&c);
    choose(first);
    assert!(primary.grab_focus());
    if backend == "x11" {
        let pointer = |arguments: &[&str]| {
            let output = std::process::Command::new("xdotool")
                .args(arguments)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let xid = pointer(&[
            "search",
            "--onlyvisible",
            "--pid",
            &std::process::id().to_string(),
            "--name",
            "^JWM Files",
        ]);
        assert_eq!(xid.lines().count(), 1);
        pointer(&["windowfocus", "--sync", xid.trim()]);
        pointer(&["key", "--clearmodifiers", "alt+Down"]);
    } else {
        button.popup();
    }
    let (entry, list, keys) = controls();
    let send = |key: gtk::gdk::Key, modifiers: gtk::gdk::ModifierType| {
        keys.emit_by_name::<bool>("key-pressed", &[&key.into_glib(), &0u32, &modifiers])
    };
    let key = |key| assert!(send(key, gtk::gdk::ModifierType::empty()));
    until(|| rows(&list).len() == 4, "all four visits appeared");
    list.select_row(Some(&rows(&list)[2]));
    key(gtk::gdk::Key::Page_Down);
    assert_eq!(
        list.selected_row(),
        Some(rows(&list)[2].clone()),
        "paging skipped the current visit and stopped at the last destination"
    );
    key(gtk::gdk::Key::Down);
    assert_eq!(
        list.selected_row(),
        Some(rows(&list)[0].clone()),
        "arrows still wrap"
    );
    let alt = gtk::gdk::ModifierType::ALT_MASK;
    assert!(send(gtk::gdk::Key::End, alt));
    assert_eq!(
        list.selected_row().unwrap().index(),
        2,
        "Alt+End skipped the current visit"
    );
    entry.set_text("ALPHAPARENT sHaReD");
    until(
        || rows(&list).len() == 2,
        "both repeated paths survived case-insensitive filtering",
    );
    assert!(
        rows(&list)
            .iter()
            .all(|row| text(row).contains("AlphaParent"))
    );
    assert!(text(&rows(&list)[0]).contains("〔1〕"));
    assert!(text(&rows(&list)[1]).contains("〔2〕"));
    let modified = [
        gtk::gdk::ModifierType::CONTROL_MASK,
        gtk::gdk::ModifierType::SHIFT_MASK,
    ];
    let filtered = rows(&list);
    list.select_row(Some(&filtered[1]));
    for modifiers in modified {
        assert!(!send(gtk::gdk::Key::Page_Up, modifiers));
        assert_eq!(list.selected_row().as_ref(), Some(&filtered[1]));
    }
    key(gtk::gdk::Key::Up);
    assert_eq!(list.selected_row().as_ref(), Some(&filtered[0]));
    for modifiers in modified {
        assert!(!send(gtk::gdk::Key::Page_Down, modifiers));
        assert_eq!(list.selected_row().as_ref(), Some(&filtered[0]));
    }
    key(gtk::gdk::Key::Down);
    assert_eq!(list.selected_row(), Some(rows(&list)[1].clone()));
    key(gtk::gdk::Key::KP_Page_Up);
    key(gtk::gdk::Key::Page_Up);
    assert_eq!(list.selected_row(), Some(rows(&list)[0].clone()));
    key(gtk::gdk::Key::KP_Page_Down);
    assert_eq!(list.selected_row(), Some(rows(&list)[1].clone()));
    key(gtk::gdk::Key::Page_Up);
    entry.select_region(1, 6);
    let range = entry.selection_bounds();
    assert!(range.is_some());
    assert!(send(gtk::gdk::Key::KP_End, alt));
    assert_eq!(list.selected_row().as_ref(), Some(&filtered[1]));
    assert!(send(gtk::gdk::Key::KP_Home, alt));
    assert_eq!(list.selected_row().as_ref(), Some(&filtered[0]));
    assert_eq!(entry.selection_bounds(), range);
    assert_eq!(entry.text(), "ALPHAPARENT sHaReD");
    if backend == "x11" {
        assert!(
            std::process::Command::new("xdotool")
                .args(["key", "--clearmodifiers", "Return"])
                .status()
                .unwrap()
                .success()
        );
    } else {
        entry.emit_by_name::<()>("activate", &[]);
    }
    at(&a);
    assert!(selected(first), "the older A retained its own selection");
    action("win.forward");
    at(&b);
    action("win.forward");
    at(&a);
    assert!(selected(second));
    action("win.forward");
    at(&c);
    button.popup();
    let (entry, list, _) = controls();
    entry.set_text("AlphaParent");
    until(
        || rows(&list).len() == 2,
        "both A occurrences remained distinct",
    );
    list.select_row(Some(&rows(&list)[1]));
    entry.emit_by_name::<()>("activate", &[]);
    at(&a);
    assert!(selected(second), "the newer A retained a different view");
    action("win.forward");
    at(&c);
    button.popup();
    let (entry, list, _) = controls();
    entry.set_text(r"\x80 SHARED");
    until(
        || rows(&list).len() == 1 && text(&rows(&list)[0]).contains(r"RawBeta%\x80"),
        "raw escaped path matching preserved native directory bytes",
    );
    list.select_row(Some(&rows(&list)[0]));
    entry.emit_by_name::<()>("activate", &[]);
    at(&b);
    action("win.forward");
    at(&a);
    action("win.forward");
    at(&c);
    choose(first);

    button.popup();
    let (entry, list, keys) = controls();
    entry.set_text("no matching history visit");
    until(
        || rows(&list).is_empty() && find("jwm-files-history-empty").is_visible(),
        "the no-hit placeholder appeared",
    );
    let before = selection.selection().copy();
    entry.emit_by_name::<()>("activate", &[]);
    settle();
    at(&c);
    assert!(button.popover().unwrap().is_visible());
    assert!(before.equals(&selection.selection()));
    keys.emit_by_name::<bool>(
        "key-pressed",
        &[
            &gtk::gdk::Key::Escape.into_glib(),
            &0u32,
            &gtk::gdk::ModifierType::empty(),
        ],
    );
    until(
        || !button.popover().unwrap().is_visible(),
        "Escape dismissed without changing history",
    );
    assert!(before.equals(&selection.selection()));
    button.popup();
    let (entry, list, _) = controls();
    entry.set_text("AlphaParent");
    until(
        || rows(&list).len() == 2,
        "stale query fixture admitted both A rows",
    );
    let stale = rows(&list)[0].clone();
    entry.set_text("OtherParent");
    until(
        || rows(&list).len() == 1,
        "a new query replaced the old matching row",
    );
    list.emit_by_name::<()>("row-activated", &[&stale]);
    settle();
    at(&c);
    assert!(before.equals(&selection.selection()));
    button.popdown();
    window.close();

    let missing = fixture.0.join("never-opened");
    crate::open_window(
        &app,
        &missing,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let unavailable = app.active_window().unwrap();
    assert_ne!(unavailable, window);
    let missing_widget = |name: &str| {
        descendants(unavailable.upcast_ref())
            .into_iter()
            .find(|widget| widget.widget_name() == name)
            .unwrap()
    };
    let status = missing_widget("jwm-files-directory-status")
        .downcast::<gtk::Label>()
        .unwrap();
    until(
        || status.text().starts_with("无法读取目录："),
        "initial unavailable route finished",
    );
    let history = missing_widget("jwm-files-history-button")
        .downcast::<gtk::MenuButton>()
        .unwrap();
    history.popup();
    let empty = missing_widget("jwm-files-history-empty")
        .downcast::<gtk::Label>()
        .unwrap();
    until(
        || empty.is_mapped() && empty.text() == "暂无访问记录",
        "unvisited tab explains its empty history",
    );
    unavailable.close();
    println!(
        "GTK4 history filter: repeated native paths retained chronological selection and different Forward neighbors"
    );
    println!(
        "GTK4 history filter: case-folded/raw matching, no-hit Enter, Escape and stale query rows preserved the current view"
    );
}
