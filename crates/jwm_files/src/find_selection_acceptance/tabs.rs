use super::*;
use std::{cell::Cell, rc::Rc};

#[test]
#[ignore = "requires a private X11 or Wayland display; run in its own process"]
fn native_tab_filters_isolate_and_restore_each_local_view() {
    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", false);
    let fixture = Fixture::new();
    let a = fixture.0.join("A");
    let b = fixture.0.join("B");
    let child = a.join("child");
    fs::create_dir_all(&child).unwrap();
    fs::create_dir(&b).unwrap();
    fs::write(child.join("nested.txt"), b"child").unwrap();
    fs::write(b.join("other.txt"), b"other").unwrap();
    fs::write(b.join("unrelated.txt"), b"unrelated").unwrap();
    let raw = OsStr::from_bytes(b"item-080-\x80.rs");
    let peer = OsStr::new("item-080-\u{fffd}.rs");
    for name in [raw, peer, OsStr::new("item.txt")] {
        fs::write(a.join(name), b"native").unwrap();
    }
    for index in 0..160 {
        fs::write(a.join(format!("item-{index:03}.rs")), b"filler").unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.TabFilterAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let tabs = crate::tabs::Tabs::from_saved(crate::saved_session::SavedTabs {
        paths: vec![a.clone(), b.clone()],
        active: 0,
        pinned: 0,
    })
    .unwrap();
    crate::open_window_with_tabs(
        &app,
        tabs,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
        None,
    );
    let window = app.active_window().unwrap();
    let (list, selection, model) = primary(&window);
    let entry: gtk::SearchEntry = named(&window, "jwm-files-folder-find-input");
    let all: gtk::Button = named(&window, "jwm-files-folder-find-select-matches");
    let live: gtk::ToggleButton = named(&window, "jwm-files-folder-find-filter-mode");
    let code: gtk::ToggleButton = named(&window, "jwm-files-filter-kind-code");
    let more: gtk::ToggleButton = named(&window, "jwm-files-filter-more");
    let size: gtk::DropDown = named(&window, "jwm-files-filter-size");
    let modified: gtk::DropDown = named(&window, "jwm-files-filter-modified");
    let clear: gtk::Button = named(&window, "jwm-files-filter-clear");
    let at = |path: &std::path::Path, count| {
        window.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str())
            && model.n_items() == count
    };
    let filtered = || {
        at(&a, 162)
            && all.is_sensitive()
            && entry.text() == "item"
            && code.is_active()
            && live.is_active()
            && more.is_active()
            && size.selected() == 2
            && modified.selected() == 1
    };
    let fresh = || {
        !entry.is_mapped()
            && entry.text().is_empty()
            && !live.is_active()
            && !code.is_active()
            && !more.is_active()
            && size.selected() == 0
            && modified.selected() == 0
    };
    let exact = || selected(&selection, &model) == [raw.to_owned()];
    until(|| at(&a, 164), "both tabs ready with A active");
    action(&window, "win.find-in-folder");
    more.set_active(true);
    size.set_selected(2);
    modified.set_selected(1);
    code.set_active(true);
    live.set_active(true);
    entry.set_text("item");
    until(filtered, "combined live filter in A");
    let row = (0..model.n_items())
        .find(|row| model.native_name_at(*row).as_deref() == Some(raw))
        .unwrap();
    selection.select_item(row, true);
    let adjustment = list.vadjustment().unwrap();
    until(
        || adjustment.upper() > adjustment.page_size() + 1500.0,
        "projected list laid out its scroll range",
    );
    let scroll = 1200.0;
    adjustment.set_value(scroll);
    assert!(exact());
    action(&window, "win.next-tab");
    until(|| at(&b, 2) && fresh(), "B does not inherit A's filter");
    action(&window, "win.find-in-folder");
    entry.set_text("other");
    entry.emit_activate();
    let ordinary = || {
        at(&b, 2)
            && entry.is_mapped()
            && entry.text() == "other"
            && all.is_sensitive()
            && !live.is_active()
            && selected(&selection, &model) == [OsString::from("other.txt")]
    };
    until(ordinary, "ordinary find in B retains the full listing");

    // Let several GTK frames pass with no rows. The saved offset must be
    // applied after the projection arrives, not against this empty model.
    let (release, finished) = find_in_folder::pause_next_query();
    action(&window, "win.previous-tab");
    until(
        || at(&a, 0) && entry.text() == "item",
        "A awaits its filtered rows",
    );
    let frames = Rc::new(Cell::new(0));
    list.add_tick_callback({
        let frames = frames.clone();
        move |_, _| {
            frames.set(frames.get() + 1);
            if frames.get() < 3 {
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        }
    });
    until(|| frames.get() >= 3, "three empty-view frames");
    assert_eq!(model.n_items(), 0);
    release.send(()).unwrap();
    until(|| finished.try_recv().is_ok(), "A projection released");
    until(
        || filtered() && exact() && (adjustment.value() - scroll).abs() < 35.0,
        "A restored its filtered viewport and exact native selection",
    );
    action(&window, "win.duplicate-current-tab");
    until(|| filtered() && exact(), "duplicate inherited A's view");
    clear.emit_clicked();
    until(|| at(&a, 164) && exact(), "duplicate cleared independently");
    action(&window, "win.close-tab");
    until(
        ordinary,
        "B kept its query and selection after closing the duplicate",
    );
    action(&window, "win.previous-tab");
    until(|| filtered() && exact(), "original A still filtered");
    action(&window, "win.close-tab");
    until(ordinary, "B active after closing A");
    action(&window, "win.reopen-tab");
    until(|| filtered() && exact(), "reopened A kept its own controls");

    // A user operation from a retired query must not reach a fresh tab, even
    // when both tabs point to the very same directory.
    let (release, finished) = find_in_folder::pause_next_query();
    entry.set_text("item-08");
    action(&window, "win.select-find-matches");
    action(&window, "win.new-tab");
    until(|| at(&a, 164) && fresh(), "new tab shows every item");
    release.send(()).unwrap();
    until(|| finished.try_recv().is_ok(), "old queued action retired");
    assert!(selection.selection().is_empty());
    action(&window, "win.close-tab");
    until(ordinary, "B remains next after closing the new tab");
    action(&window, "win.previous-tab");
    until(
        || at(&a, 12) && entry.text() == "item-08" && all.is_sensitive() && exact(),
        "latest query restored without the superseded select-all",
    );

    // Ctrl+Enter commits its destination only after verification, unlike Ctrl+T.
    clear.emit_clicked();
    let folders: gtk::ToggleButton = named(&window, "jwm-files-filter-kind-folders");
    folders.set_active(true);
    until(
        || at(&a, 1) && all.is_sensitive(),
        "only child folder displayed",
    );
    list.grab_focus();
    selection.select_item(0, true);
    action(&window, "win.open-folder-in-tab");
    until(
        || at(&child, 1) && fresh(),
        "verified child starts unfiltered",
    );
    assert_eq!(model.native_name_at(0), Some("nested.txt".into()));

    let reply = Rc::new(Cell::new(None));
    let target = crate::reveal_windows::find_items(&app, &[&a])
        .pop()
        .flatten()
        .unwrap();
    target.submit(
        crate::RevealRequest {
            names: vec!["item.txt".into()],
            indexed: None,
            expires: None,
            expected_selection: None,
            complete: Some(Box::new({
                let reply = reply.clone();
                move |result| reply.set(Some(result))
            })),
        },
        "",
    );
    until(
        || reply.get().is_some(),
        "reveal in the filtered background tab completed",
    );
    assert_eq!(reply.get(), Some(Ok(())));
    assert!(at(&a, 164) && !folders.is_active());
    assert_eq!(selected(&selection, &model), [OsString::from("item.txt")]);
    action(&window, "win.previous-tab");
    until(ordinary, "explicit reveal in A left B untouched");
    window.close();
}
