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
        assert!(Instant::now() < deadline, "duplicate tab timed out: {why}");
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}
fn settle() {
    let deadline = Instant::now() + Duration::from_millis(120);
    while Instant::now() < deadline {
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(2));
    }
}
fn menu_has(menu: &gio::MenuModel, label: &str) -> bool {
    (0..menu.n_items()).any(|i| {
        menu.item_attribute_value(i, "label", None)
            .and_then(|v| v.str().map(str::to_owned))
            .as_deref()
            == Some(label)
            || ["submenu", "section"].into_iter().any(|link| {
                menu.item_link(i, link)
                    .is_some_and(|child| menu_has(&child, label))
            })
    })
}
#[test]
#[ignore = "requires a private X11 or native Wayland display; run in its own process"]
fn native_duplicate_tab_preserves_view_and_independent_history() {
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(
        std::env::temp_dir().join(format!("jwm-duplicate-tab-{}-{nonce}", std::process::id())),
    );
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let a = fixture.0.join(OsStr::from_bytes(b"A-%\x80"));
    let b = fixture.0.join("B");
    let c = fixture.0.join("C");
    for path in [&a, &b, &c] {
        fs::create_dir(path).unwrap();
    }
    for i in 0..400 {
        fs::write(a.join(format!("a-{i:03}")), b"decoy").unwrap();
    }
    let raw = OsStr::from_bytes(b"zz-native-%\x81");
    let literal = OsStr::new(r"zz-native-%\x81");
    let peer = OsStr::new("zz-native-%�");
    for name in [raw, literal, peer] {
        fs::write(a.join(name), b"exact native selection").unwrap();
    }
    fs::write(b.join("marker-b"), b"clone history B").unwrap();
    fs::write(c.join("marker-c"), b"original history C").unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.DuplicateTabAcceptance")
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
    let status = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-directory-status")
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
            "exact duplicate-tab location committed",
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
    let tabs = || {
        descendants(window.upcast_ref())
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Button>().ok())
            .filter(|b| b.action_name().as_deref() == Some("win.activate-tab"))
            .collect::<Vec<_>>()
    };
    let id = |button: &gtk::Button| button.action_target_value().unwrap().get::<u64>().unwrap();
    let selected = || {
        (0..model.n_items())
            .filter(|i| selection.is_selected(*i))
            .map(|i| model.native_name_at(i).unwrap())
            .collect::<HashSet<_>>()
    };
    let rank = |name: &OsStr| {
        (0..model.n_items())
            .find(|i| model.native_name_at(*i).as_deref() == Some(name))
            .unwrap()
    };
    assert!(
        descendants(window.upcast_ref())
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::MenuButton>().ok())
            .filter_map(|button| button.menu_model())
            .any(|menu| menu_has(&menu, "复制当前标签页")),
        "Operation menu exposes current tab duplication"
    );
    at(&a, 403);
    assert_eq!(tabs().len(), 1);
    let original = tabs()[0].clone();
    let original_id = id(&original);
    selection.select_item(rank(raw), true);
    selection.select_item(rank(literal), false);
    let exact = HashSet::from([raw.to_os_string(), literal.to_os_string()]);
    assert_eq!(selected(), exact);
    let mut ancestor = list.parent();
    let scroll = loop {
        let widget = ancestor.take().unwrap();
        if let Ok(scroll) = widget.clone().downcast::<gtk::ScrolledWindow>() {
            break scroll;
        }
        ancestor = widget.parent();
    };
    let adjustment = scroll.vadjustment();
    until(
        || adjustment.upper() > adjustment.page_size() && adjustment.page_size() > 0.0,
        "native source list scrollable",
    );
    adjustment.set_value((adjustment.upper() - adjustment.page_size()).max(0.0));
    settle();
    let saved_scroll = adjustment.value();
    assert!(saved_scroll > 0.0);
    action("win.duplicate-current-tab");
    until(|| tabs().len() == 2, "current tab duplicated adjacent");
    at(&a, 403);
    let clone = tabs()[1].clone();
    let clone_id = id(&clone);
    assert_ne!(clone_id, original_id);
    assert!(clone.has_css_class("suggested-action"));
    assert_eq!(id(&tabs()[0]), original_id);
    until(
        || selected() == exact && (adjustment.value() - saved_scroll).abs() <= 2.0,
        "duplicated exact raw group and nonzero scroll restored",
    );
    assert!(!selected().contains(peer));
    navigate(&b, 1);
    action("win.back");
    at(&a, 403);
    until(
        || selected() == exact && (adjustment.value() - saved_scroll).abs() <= 2.0,
        "clone Back restored its saved native view",
    );
    action("win.forward");
    at(&b, 1);
    original.emit_clicked();
    at(&a, 403);
    until(
        || selected() == exact && (adjustment.value() - saved_scroll).abs() <= 2.0,
        "original view stayed independent of clone navigation",
    );
    action("win.forward");
    settle();
    assert_eq!(
        window.title().as_deref(),
        Some(crate::browser_title(a.as_os_str()).as_str())
    );
    assert_eq!(selected(), exact);
    navigate(&c, 1);
    clone.emit_clicked();
    at(&b, 1);
    action("win.back");
    at(&a, 403);
    until(
        || selected() == exact,
        "clone retained its independent A/B history",
    );
    action("win.forward");
    at(&b, 1);
    original.emit_clicked();
    at(&c, 1);
    // Exact inactive-ID duplication must use that tab's B view, rather than the currently active C view.
    gtk::prelude::WidgetExt::activate_action(
        &window,
        "win.duplicate-tab-by-id",
        Some(&clone_id.to_variant()),
    )
    .unwrap();
    until(
        || tabs().len() == 3,
        "inactive source cloned by exact tab identity",
    );
    at(&b, 1);
    let ordered = tabs();
    assert_eq!(id(&ordered[0]), original_id);
    assert_eq!(id(&ordered[1]), clone_id);
    assert_ne!(id(&ordered[2]), clone_id);
    assert_ne!(id(&ordered[2]), original_id);
    assert!(ordered[2].has_css_class("suggested-action"));
    original.emit_clicked();
    at(&c, 1);
    action("win.back");
    at(&a, 403);
    until(
        || selected() == exact,
        "original independent A/C history still restores exact selection",
    );
    // The inactive tab's own context action targets the same B visit.
    {
        use glib::translate::IntoGlib;
        assert!(clone.grab_focus());
        let controllers = clone.observe_controllers();
        let mut consumed = false;
        for i in 0..controllers.n_items() {
            if let Some(keys) = controllers
                .item(i)
                .and_downcast::<gtk::EventControllerKey>()
            {
                consumed |= keys.emit_by_name::<bool>(
                    "key-pressed",
                    &[
                        &gtk::gdk::Key::F10.into_glib(),
                        &0u32,
                        &gtk::gdk::ModifierType::SHIFT_MASK,
                    ],
                );
            }
        }
        assert!(consumed);
        let mut menu = None;
        until(
            || {
                menu = descendants(window.upcast_ref())
                    .into_iter()
                    .find(|w| w.widget_name() == "jwm-files-tab-menu" && w.is_mapped());
                menu.is_some()
            },
            "inactive tab duplicate context mapped",
        );
        gtk::prelude::WidgetExt::activate_action(&menu.unwrap(), "tab.duplicate", None).unwrap();
        until(
            || tabs().len() == 4,
            "inactive context duplicate inserted adjacent",
        );
        at(&b, 1);
        assert_eq!(id(&tabs()[1]), clone_id);
        assert!(tabs()[2].has_css_class("suggested-action"));
        assert_ne!(id(&tabs()[2]), clone_id);
    }
    window.close();
    println!(
        "GTK4 duplicate tab: adjacent fresh identity preserves native group and scroll, clone/original histories independent, inactive exact-ID target uses its own view"
    );
}
