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
fn until(mut ready: impl FnMut() -> bool, why: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(Instant::now() < deadline, "recent tabs timed out: {why}");
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}
fn settle() {
    let end = Instant::now() + Duration::from_millis(150);
    until(|| Instant::now() >= end, "queued tab callbacks settled");
}
fn submenu(menu: &gio::MenuModel, label: &str) -> Option<gio::MenuModel> {
    for index in 0..menu.n_items() {
        if menu
            .item_attribute_value(index, "label", None)
            .and_then(|value| value.get::<String>())
            .as_deref()
            == Some(label)
        {
            return menu.item_link(index, "submenu");
        }
        for link in ["section", "submenu"] {
            if let Some(found) = menu
                .item_link(index, link)
                .and_then(|child| submenu(&child, label))
            {
                return Some(found);
            }
        }
    }
    None
}
fn entries(menu: &gio::MenuModel) -> Vec<(String, String, u64)> {
    let mut result = Vec::new();
    for index in 0..menu.n_items() {
        let action = menu
            .item_attribute_value(index, "action", None)
            .and_then(|value| value.get::<String>());
        if let Some(action) = action
            && action == "win.reopen-closed-tab"
        {
            let label = menu
                .item_attribute_value(index, "label", None)
                .unwrap()
                .get::<String>()
                .unwrap();
            let id = menu
                .item_attribute_value(index, "target", None)
                .unwrap()
                .get::<u64>()
                .unwrap();
            result.push((label, action, id));
        }
        for link in ["section", "submenu"] {
            if let Some(child) = menu.item_link(index, link) {
                result.extend(entries(&child));
            }
        }
    }
    result
}
fn active_id(window: &gtk::Window) -> u64 {
    descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
        .find(|button| {
            button.action_name().as_deref() == Some("win.activate-tab")
                && button.has_css_class("suggested-action")
        })
        .unwrap()
        .action_target_value()
        .unwrap()
        .get()
        .unwrap()
}
fn tab_count(window: &gtk::Window) -> usize {
    descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
        .filter(|button| button.action_name().as_deref() == Some("win.activate-tab"))
        .count()
}
fn model_button(window: &gtk::Window, label: &str) -> Option<gtk::Widget> {
    descendants(window.upcast_ref()).into_iter().find(|widget| {
        widget.type_().name() == "GtkModelButton"
            && widget.is_mapped()
            && descendants(widget)
                .into_iter()
                .filter_map(|child| child.downcast::<gtk::Label>().ok())
                .any(|child| child.text() == label)
    })
}

#[test]
#[ignore = "requires a private X11 or Wayland display; run in its own process"]
fn native_reopens_an_exact_closed_tab_from_the_operations_menu() {
    assert!(matches!(
        std::env::var("GDK_BACKEND").as_deref(),
        Ok("x11" | "wayland")
    ));
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(
        std::env::temp_dir().join(format!("jwm-recent-tabs-{}-{nonce}", std::process::id())),
    );
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let shared = fixture
        .0
        .join(std::ffi::OsStr::from_bytes(b"same-directory%\x80"));
    let older_before = fixture.0.join("older-before");
    let older_after = fixture.0.join("older-after");
    let newer_before = fixture.0.join("newer-before");
    let newer_after = fixture.0.join("newer-after");
    let remain = fixture.0.join("remaining");
    let first = std::ffi::OsStr::new("older-selected");
    let second = std::ffi::OsStr::from_bytes(b"newer-selected%\x81");
    for path in [
        &shared,
        &older_before,
        &older_after,
        &newer_before,
        &newer_after,
        &remain,
    ] {
        fs::create_dir(path).unwrap();
        fs::write(path.join(first), b"older selection").unwrap();
        fs::write(path.join(second), b"newer selection").unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.RecentTabsAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &older_before,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let selection = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::ListView>().ok())
        .find_map(|list| list.model().and_downcast::<gtk::MultiSelection>())
        .unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    let action = |name: &str, target: Option<&glib::Variant>| {
        gtk::prelude::WidgetExt::activate_action(&window, name, target).unwrap()
    };
    let at = |path: &Path| {
        until(
            || {
                window.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str())
                    && model.n_items() == 2
            },
            "the exact reopened history view committed",
        )
    };
    let choose = |name: &std::ffi::OsStr| {
        let row = (0..model.n_items())
            .find(|row| model.native_name_at(*row).as_deref() == Some(name))
            .unwrap();
        selection.select_item(row, true);
    };
    let selected = |name: &std::ffi::OsStr| {
        selection.selection().size() == 1
            && model
                .native_name_at(selection.selection().minimum())
                .as_deref()
                == Some(name)
    };
    let visit = |path: &Path| {
        action("win.location", None);
        let entry = descendants(window.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Entry>().ok())
            .find(|entry| entry.widget_name() != "jwm-files-tab-switcher-entry")
            .unwrap();
        entry.set_text(&crate::native_path::path_text(path).0);
        entry.emit_activate();
        at(path);
    };
    let operations = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let button = widget.downcast::<gtk::MenuButton>().ok()?;
            (button.label().as_deref() == Some("操作")).then_some(button)
        })
        .unwrap();
    let recent = || {
        operations.popup();
        until(
            || operations.popover().is_some_and(|popup| popup.is_mapped()),
            "the Operations snapshot refreshed",
        );
        let model = submenu(&operations.menu_model().unwrap(), "最近关闭的标签页").unwrap();
        operations.popdown();
        settle();
        model
    };
    let open_tabs_menu = || {
        operations.popup();
        until(
            || model_button(&window, "标签页").is_some(),
            "the tab commands were available",
        );
        assert!(model_button(&window, "标签页").unwrap().activate());
    };
    at(&older_before);
    assert!(entries(&recent()).is_empty());
    open_tabs_menu();
    until(
        || model_button(&window, "最近关闭的标签页").is_some(),
        "the empty submenu was available",
    );
    assert!(
        model_button(&window, "最近关闭的标签页")
            .unwrap()
            .activate()
    );
    until(
        || model_button(&window, "暂无关闭的标签页").is_some(),
        "the empty placeholder was visible",
    );
    assert!(
        !model_button(&window, "暂无关闭的标签页")
            .unwrap()
            .is_sensitive()
    );
    operations.popdown();
    settle();
    visit(&shared);
    choose(first);
    visit(&older_after);
    action("win.back", None);
    at(&shared);
    let older = active_id(&window);
    assert!(selected(first));
    action("win.new-tab", None);
    visit(&newer_before);
    visit(&shared);
    choose(second);
    visit(&newer_after);
    action("win.back", None);
    at(&shared);
    let newer = active_id(&window);
    assert_ne!(older, newer);
    assert!(selected(second));
    action("win.new-tab", None);
    visit(&remain);
    action("win.close-tab-by-id", Some(&older.to_variant()));
    action("win.close-tab-by-id", Some(&newer.to_variant()));
    assert_eq!(tab_count(&window), 1);
    at(&remain);
    let closed = entries(&recent());
    assert_eq!(
        closed.iter().map(|item| item.2).collect::<Vec<_>>(),
        [newer, older]
    );
    assert_ne!(
        closed[0].0, closed[1].0,
        "same native paths need distinct menu labels"
    );
    assert!(
        closed
            .iter()
            .all(|item| item.0.contains(r"same-directory%\x80"))
    );
    let (_, older_action, older_target) =
        closed.iter().find(|item| item.2 == older).unwrap().clone();
    open_tabs_menu();
    until(
        || model_button(&window, "最近关闭的标签页").is_some(),
        "Operations exposed the recent-tabs submenu with one remaining tab",
    );
    assert!(
        model_button(&window, "最近关闭的标签页")
            .unwrap()
            .activate()
    );
    let older_label = &closed.iter().find(|item| item.2 == older).unwrap().0;
    until(
        || model_button(&window, older_label).is_some(),
        "the exact older closed identity was visible in its submenu",
    );
    assert!(model_button(&window, older_label).unwrap().activate());
    at(&shared);
    let reopened_older = active_id(&window);
    assert_ne!(reopened_older, older);
    assert!(selected(first));
    assert_eq!(
        entries(&recent())
            .iter()
            .map(|item| item.2)
            .collect::<Vec<_>>(),
        [newer]
    );
    action("win.forward", None);
    at(&older_after);
    action("win.back", None);
    at(&shared);
    assert!(selected(first));
    action("win.reopen-tab", None);
    at(&shared);
    let reopened_newer = active_id(&window);
    assert_ne!(reopened_newer, newer);
    assert_ne!(reopened_newer, reopened_older);
    assert!(selected(second));
    action("win.forward", None);
    at(&newer_after);
    action("win.back", None);
    at(&shared);
    assert!(selected(second));
    assert!(entries(&recent()).is_empty());
    action("win.close-tab-by-id", Some(&reopened_older.to_variant()));
    let count = tab_count(&window);
    gtk::prelude::WidgetExt::activate_action(
        &operations,
        &older_action,
        Some(&older_target.to_variant()),
    )
    .unwrap();
    settle();
    assert_eq!(tab_count(&window), count);
    assert_eq!(active_id(&window), reopened_newer);
    assert_eq!(
        entries(&recent())
            .iter()
            .map(|item| item.2)
            .collect::<Vec<_>>(),
        [reopened_older]
    );
    action("win.reopen-tab", None);
    at(&shared);
    assert!(selected(first));
    assert_ne!(active_id(&window), reopened_older);
    window.close();
    println!(
        "GTK4 recent tabs: Operations reopened an exact older native duplicate with its own selection and Forward history"
    );
    println!(
        "GTK4 recent tabs: newest remained available and stale original IDs could not consume a reclosed tab"
    );
}
