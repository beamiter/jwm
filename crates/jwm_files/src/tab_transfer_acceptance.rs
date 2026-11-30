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
impl Fixture {
    fn new(name: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("jwm-{name}-{}-{nonce}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        Self(root)
    }
}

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
        assert!(Instant::now() < deadline, "tab transfer timed out: {why}");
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
fn primary(window: &gtk::Window) -> (gtk::ListView, gtk::MultiSelection, FileRowModel) {
    let list = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::ListView>().ok())
        .find(|v| v.model().is_some_and(|m| m.is::<gtk::MultiSelection>()))
        .unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    (list, selection, model)
}
fn label(window: &gtk::Window, name: &str) -> gtk::Label {
    descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == name)
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap()
}
fn tabs(window: &gtk::Window) -> Vec<gtk::Button> {
    descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::Button>().ok())
        .filter(|b| b.action_name().as_deref() == Some("win.activate-tab"))
        .collect()
}
fn id(button: &gtk::Button) -> u64 {
    button.action_target_value().unwrap().get().unwrap()
}
fn selected(selection: &gtk::MultiSelection, model: &FileRowModel) -> HashSet<std::ffi::OsString> {
    (0..model.n_items())
        .filter(|i| selection.is_selected(*i))
        .map(|i| model.native_name_at(i).unwrap())
        .collect()
}
fn adjustment(list: &gtk::ListView) -> gtk::Adjustment {
    let mut parent = list.parent();
    loop {
        let widget = parent.take().unwrap();
        if let Ok(scroll) = widget.clone().downcast::<gtk::ScrolledWindow>() {
            return scroll.vadjustment();
        }
        parent = widget.parent();
    }
}
#[test]
#[ignore = "requires a private X11 or native Wayland display (X11 uses xdotool); run in its own process"]
fn native_moves_exact_tab_to_ready_window_without_losing_source() {
    gtk::init().unwrap();
    let fixture = Fixture::new("tab-transfer");
    let a = fixture.0.join("A");
    let b = fixture.0.join(OsStr::from_bytes(b"B-%\x80"));
    let c = fixture.0.join("C");
    let next = fixture.0.join("B-next");
    for path in [&a, &b, &c, &next] {
        fs::create_dir(path).unwrap();
    }
    fs::write(a.join("marker-a"), b"A").unwrap();
    fs::write(c.join("marker-c"), b"C").unwrap();
    fs::write(next.join("marker-next"), b"next").unwrap();
    for i in 0..400 {
        fs::write(b.join(format!("a-{i:03}")), b"decoy").unwrap();
    }
    let raw = OsStr::from_bytes(b"zz-native-%\x81");
    let literal = OsStr::new(r"zz-native-%\x81");
    for name in [raw, literal] {
        fs::write(b.join(name), b"B native selection").unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.TabTransferAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(&app, &a, &fixture.0, &[], &copy_ui::CopyBuffer::default());
    let source = app.active_window().unwrap();
    let (list, selection, model) = primary(&source);
    let status = label(&source, "jwm-files-directory-status");
    let operation = label(&source, "jwm-files-operation-status");
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&source, name, None).unwrap();
    let at = |path: &Path, count: u32| {
        until(
            || {
                source.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str())
                    && model.n_items() == count
                    && status.text() != "正在读取目录…"
            },
            "source exact tab snapshot committed",
        )
    };
    let navigate = |path: &Path, count: u32| {
        action("win.location");
        let entry = descendants(source.upcast_ref())
            .into_iter()
            .find_map(|w| w.downcast::<gtk::Entry>().ok())
            .unwrap();
        entry.set_text(&crate::native_path::path_text(path).0);
        entry.emit_activate();
        at(path, count);
    };
    at(&a, 1);
    action("win.new-tab");
    until(|| tabs(&source).len() == 2, "B tab created");
    navigate(&b, 402);
    let rank = |name: &OsStr| {
        (0..model.n_items())
            .find(|i| model.native_name_at(*i).as_deref() == Some(name))
            .unwrap()
    };
    selection.select_item(rank(raw), true);
    selection.select_item(rank(literal), false);
    let exact = HashSet::from([raw.to_os_string(), literal.to_os_string()]);
    let scroll = adjustment(&list);
    until(
        || scroll.upper() > scroll.page_size() && scroll.page_size() > 0.0,
        "source B list scrollable",
    );
    scroll.set_value(scroll.upper() - scroll.page_size());
    settle();
    let saved_scroll = scroll.value();
    assert!(saved_scroll > 0.0);
    navigate(&next, 1);
    action("win.back");
    at(&b, 402);
    until(
        || selected(&selection, &model) == exact && (scroll.value() - saved_scroll).abs() <= 2.0,
        "B history view captured before transfer",
    );
    action("win.new-tab");
    until(|| tabs(&source).len() == 3, "C tab created");
    navigate(&c, 1);
    selection.select_item(0, true);
    let c_row = model.item(0).unwrap();
    let c_selection = selection.selection().copy();
    let original = tabs(&source);
    let ids = original.iter().map(id).collect::<Vec<_>>();
    // Actual background-tab context routes the exact inactive B identity to the window action.
    let anchor = &original[1];
    if std::env::var("GDK_BACKEND").as_deref() == Ok("x11") {
        let xdo = |args: &[&str]| {
            let output = std::process::Command::new("xdotool")
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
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
        let bounds = anchor.compute_bounds(&source).unwrap();
        let x = (bounds.x() + bounds.width() / 2.0).round() as i32;
        let y = (bounds.y() + bounds.height() / 2.0).round() as i32;
        xdo(&[
            "mousemove",
            "--window",
            xid.trim(),
            &x.to_string(),
            &y.to_string(),
        ]);
        xdo(&["click", "3"]);
    } else {
        use glib::translate::IntoGlib;
        assert!(anchor.grab_focus());
        let controllers = anchor.observe_controllers();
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
    }
    let mut popup = None;
    until(
        || {
            popup = descendants(source.upcast_ref())
                .into_iter()
                .find(|w| w.widget_name() == "jwm-files-tab-menu" && w.is_mapped());
            popup.is_some()
        },
        "inactive B context menu opened",
    );
    let popup = popup.unwrap();
    assert!(
        descendants(&popup)
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Label>().ok())
            .any(|l| l.text() == "移到新窗口")
    );
    gtk::prelude::WidgetExt::activate_action(&popup, "tab.move-window", None).unwrap();
    let mut recipient = None;
    until(
        || {
            recipient = app.windows().into_iter().find(|w| {
                w != &source
                    && w.title().as_deref() == Some(crate::browser_title(b.as_os_str()).as_str())
            });
            recipient
                .as_ref()
                .is_some_and(|w| primary(w).2.n_items() == 402)
                && tabs(&source).len() == 2
        },
        "recipient ready before exact source tab removed",
    );
    let recipient = recipient.unwrap();
    let (recipient_list, recipient_selection, recipient_model) = primary(&recipient);
    let recipient_status = label(&recipient, "jwm-files-directory-status");
    let recipient_scroll = adjustment(&recipient_list);
    until(
        || {
            recipient.is_mapped()
                && recipient_list.is_mapped()
                && recipient_scroll.page_size() > 0.0
                && recipient_scroll.upper() > recipient_scroll.page_size()
                && selected(&recipient_selection, &recipient_model) == exact
                && (recipient_scroll.value()
                    - saved_scroll
                        .min((recipient_scroll.upper() - recipient_scroll.page_size()).max(0.0)))
                .abs()
                    <= 2.0
        },
        "recipient exact raw group and B scroll restored",
    );
    assert_eq!(tabs(&recipient).len(), 1);
    assert_eq!(
        tabs(&source).iter().map(id).collect::<Vec<_>>(),
        vec![ids[0], ids[2]]
    );
    assert_eq!(
        source.title().as_deref(),
        Some(crate::browser_title(c.as_os_str()).as_str())
    );
    assert_eq!(
        model.item(0).unwrap(),
        c_row,
        "inactive transfer does not reload surviving source C"
    );
    assert!(selection.selection().equals(&c_selection));
    assert!(tabs(&source)[1].has_css_class("suggested-action"));
    let recipient_action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&recipient, name, None).unwrap();
    recipient_action("win.forward");
    until(
        || {
            recipient.title().as_deref() == Some(crate::browser_title(next.as_os_str()).as_str())
                && recipient_model.n_items() == 1
                && recipient_status.text() != "正在读取目录…"
        },
        "recipient retains transferred forward history",
    );
    recipient_action("win.back");
    until(
        || {
            recipient.title().as_deref() == Some(crate::browser_title(b.as_os_str()).as_str())
                && recipient_model.n_items() == 402
                && selected(&recipient_selection, &recipient_model) == exact
                && (recipient_scroll.value()
                    - saved_scroll
                        .min((recipient_scroll.upper() - recipient_scroll.page_size()).max(0.0)))
                .abs()
                    <= 2.0
        },
        "recipient Back restores transferred view",
    );
    assert_eq!(
        source.title().as_deref(),
        Some(crate::browser_title(c.as_os_str()).as_str())
    );
    action("win.reopen-tab");
    until(
        || status.text() == "此窗口没有可恢复的标签页。",
        "moving does not add to source closed-tab history",
    );
    assert_eq!(tabs(&source).len(), 2);
    // A same-turn source strip change revokes the pending transfer before it can remove anything.
    gtk::prelude::WidgetExt::activate_action(
        &source,
        "win.move-tab-to-window",
        Some(&ids[0].to_variant()),
    )
    .unwrap();
    gtk::prelude::WidgetExt::activate_action(
        &source,
        "win.move-tab",
        Some(&(ids[0], ids[2], true).to_variant()),
    )
    .unwrap();
    until(
        || operation.text() == "标签页状态已变化，未移到新窗口。",
        "reordered source cancels asynchronous transfer",
    );
    assert_eq!(app.windows().len(), 2);
    assert_eq!(
        tabs(&source).iter().map(id).collect::<Vec<_>>(),
        vec![ids[2], ids[0]]
    );
    assert_eq!(
        source.title().as_deref(),
        Some(crate::browser_title(c.as_os_str()).as_str())
    );
    let held = fixture.0.join("held-A");
    fs::rename(&a, &held).unwrap();
    fs::create_dir(&a).unwrap();
    fs::write(a.join("replacement-marker"), b"never transferred").unwrap();
    gtk::prelude::WidgetExt::activate_action(
        &source,
        "win.move-tab-to-window",
        Some(&ids[0].to_variant()),
    )
    .unwrap();
    until(
        || operation.text() == "目录已变化或不可访问，未移到新窗口。",
        "known inactive directory replacement refused",
    );
    assert_eq!(app.windows().len(), 2);
    assert_eq!(tabs(&source).len(), 2);
    assert_eq!(
        source.title().as_deref(),
        Some(crate::browser_title(c.as_os_str()).as_str())
    );
    assert_eq!(fs::read(held.join("marker-a")).unwrap(), b"A");
    assert_eq!(
        fs::read(a.join("replacement-marker")).unwrap(),
        b"never transferred"
    );
    // Restore A's exact directory so the active C transfer can leave a usable adjacent survivor.
    fs::remove_dir_all(&a).unwrap();
    fs::rename(&held, &a).unwrap();
    gtk::prelude::WidgetExt::activate_action(
        &source,
        "win.move-tab-to-window",
        Some(&ids[2].to_variant()),
    )
    .unwrap();
    action("win.pin-current-tab");
    until(
        || operation.text() == "标签页状态已变化，未移到新窗口。" && app.windows().len() == 2,
        "pinning without reordering revokes a pending transfer",
    );
    assert_eq!(
        tabs(&source).iter().map(id).collect::<Vec<_>>(),
        [ids[2], ids[0]]
    );
    assert!(tabs(&source)[0].has_css_class("jwm-files-tab-pinned"));
    gtk::prelude::WidgetExt::activate_action(
        &source,
        "win.move-tab-to-window",
        Some(&ids[2].to_variant()),
    )
    .unwrap();
    assert_eq!(
        tabs(&source).len(),
        2,
        "the source is retained during the first scan"
    );
    assert_eq!(
        app.windows()
            .iter()
            .filter(|window| *window != &source && *window != &recipient && !window.is_mapped())
            .count(),
        1,
        "the receiving window stays hidden during the first scan"
    );
    let mut active_recipient = None;
    until(
        || {
            active_recipient = app.windows().into_iter().find(|w| {
                w != &source
                    && w != &recipient
                    && w.title().as_deref() == Some(crate::browser_title(c.as_os_str()).as_str())
            });
            active_recipient.as_ref().is_some_and(|w| {
                let (_, selected, rows) = primary(w);
                w.is_mapped()
                    && rows.n_items() == 1
                    && selected.selection().size() == 1
                    && rows.native_name_at(0).as_deref() == Some(OsStr::new("marker-c"))
            }) && tabs(&source).len() == 1
        },
        "active C transfers only after receiving its exact ready selected view",
    );
    let active_recipient = active_recipient.unwrap();
    assert_eq!(tabs(&active_recipient).len(), 1);
    assert!(tabs(&active_recipient)[0].has_css_class("jwm-files-tab-pinned"));
    assert!(tabs(&active_recipient)[0].is_mapped());
    at(&a, 1);
    assert_eq!(id(&tabs(&source)[0]), ids[0]);
    assert_eq!(app.windows().len(), 3);
    assert_eq!(
        recipient.title().as_deref(),
        Some(crate::browser_title(b.as_os_str()).as_str())
    );
    action("win.reopen-tab");
    until(
        || status.text() == "此窗口没有可恢复的标签页。",
        "active transfer also stays out of closed history",
    );
    gtk::prelude::WidgetExt::activate_action(
        &source,
        "win.move-tab-to-window",
        Some(&ids[0].to_variant()),
    )
    .unwrap();
    until(
        || operation.text() == "标签页状态已变化，未移到新窗口。",
        "last source tab cannot be transferred away",
    );
    assert_eq!(app.windows().len(), 3);
    assert_eq!(tabs(&source).len(), 1);
    at(&a, 1);
    active_recipient.close();
    recipient.close();
    source.close();
    println!(
        "GTK4 transfer tab: exact inactive B reaches ready new window with native selection/scroll/history, source C survives unchanged, moves excluded from reopen, reordered and replaced scopes refused"
    );
}

#[test]
#[ignore = "requires a private X11 or native Wayland display; run in its own process"]
fn native_moves_never_displayed_guarded_tabs_and_refuses_replacements() {
    use std::os::unix::fs::MetadataExt;
    gtk::init().unwrap();
    let fixture = Fixture::new("deferred-tab-transfer");
    let root = fixture.0.join("source");
    fs::create_dir(&root).unwrap();
    let names = [
        OsStr::new("a-first"),
        OsStr::from_bytes(b"b-deferred-%\x80"),
        OsStr::from_bytes(b"c-deferred-%\x81"),
    ];
    for (name, marker) in
        names
            .into_iter()
            .zip(["first-marker", "deferred-b-marker", "deferred-c-marker"])
    {
        fs::create_dir(root.join(name)).unwrap();
        fs::write(root.join(name).join(marker), marker.as_bytes()).unwrap();
    }
    let before_b = fs::metadata(root.join(names[1])).unwrap();
    let before_c = fs::metadata(root.join(names[2])).unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.DeferredTabTransferAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &root,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let source = app.active_window().unwrap();
    let (list, selection, model) = primary(&source);
    let status = label(&source, "jwm-files-directory-status");
    let operation = label(&source, "jwm-files-operation-status");
    until(
        || model.n_items() == 3 && status.text() != "正在读取目录…",
        "original directory group committed",
    );
    selection.select_all();
    assert!(list.grab_focus());
    gtk::prelude::WidgetExt::activate_action(&source, "win.open-folder-in-tab", None).unwrap();
    until(
        || {
            tabs(&source).len() == 4
                && source.title().as_deref()
                    == Some(crate::browser_title(root.join(names[0]).as_os_str()).as_str())
                && model.n_items() == 1
                && model.native_name_at(0).as_deref() == Some(OsStr::new("first-marker"))
                && status.text() != "正在读取目录…"
        },
        "first grouped tab activated while remaining tabs stay never displayed",
    );
    let original = tabs(&source);
    let original_ids = original.iter().map(id).collect::<Vec<_>>();
    assert!(original[1].has_css_class("suggested-action"));
    assert!(!original[2].has_css_class("suggested-action"));
    assert!(!original[3].has_css_class("suggested-action"));
    selection.select_item(0, true);
    let first_row = model.item(0).unwrap();
    let first_selection = selection.selection().copy();
    gtk::prelude::WidgetExt::activate_action(
        &source,
        "win.move-tab-to-window",
        Some(&original_ids[2].to_variant()),
    )
    .unwrap();
    let mut receiving = None;
    until(
        || {
            receiving = app.windows().into_iter().find(|w| {
                w != &source
                    && w.is_mapped()
                    && w.title().as_deref()
                        == Some(crate::browser_title(root.join(names[1]).as_os_str()).as_str())
            });
            receiving.as_ref().is_some_and(|w| {
                let (_, _, rows) = primary(w);
                rows.n_items() == 1
                    && rows.native_name_at(0).as_deref() == Some(OsStr::new("deferred-b-marker"))
                    && label(w, "jwm-files-directory-status").text() != "正在读取目录…"
            }) && tabs(&source).len() == 3
        },
        "never-displayed guarded B becomes a ready receiving window before source removal",
    );
    let receiving = receiving.unwrap();
    assert_eq!(
        tabs(&source).iter().map(id).collect::<Vec<_>>(),
        vec![original_ids[0], original_ids[1], original_ids[3]]
    );
    assert_eq!(tabs(&receiving).len(), 1);
    assert_eq!(app.windows().len(), 2);
    assert_eq!(
        source.title().as_deref(),
        Some(crate::browser_title(root.join(names[0]).as_os_str()).as_str())
    );
    assert_eq!(
        model.item(0).unwrap(),
        first_row,
        "deferred background transfer leaves active first tab model intact"
    );
    assert!(selection.selection().equals(&first_selection));
    let current_b = fs::metadata(root.join(names[1])).unwrap();
    assert_eq!(
        (current_b.dev(), current_b.ino()),
        (before_b.dev(), before_b.ino())
    );
    // C has never been activated; keep its observed inode alive while replacing its path.
    let held = fixture.0.join("held-never-displayed-c");
    fs::rename(root.join(names[2]), &held).unwrap();
    fs::create_dir(root.join(names[2])).unwrap();
    fs::write(
        root.join(names[2]).join("replacement-marker"),
        b"never show this replacement",
    )
    .unwrap();
    gtk::prelude::WidgetExt::activate_action(
        &source,
        "win.move-tab-to-window",
        Some(&original_ids[3].to_variant()),
    )
    .unwrap();
    until(
        || operation.text() == "目录已变化或不可访问，未移到新窗口。" && app.windows().len() == 2,
        "never-displayed replaced C refuses transfer and removes any receiving candidate",
    );
    settle();
    assert_eq!(app.windows().len(), 2);
    assert_eq!(
        tabs(&source).iter().map(id).collect::<Vec<_>>(),
        vec![original_ids[0], original_ids[1], original_ids[3]]
    );
    assert_eq!(
        source.title().as_deref(),
        Some(crate::browser_title(root.join(names[0]).as_os_str()).as_str())
    );
    assert_eq!(model.item(0).unwrap(), first_row);
    assert!(selection.selection().equals(&first_selection));
    assert_eq!(
        receiving.title().as_deref(),
        Some(crate::browser_title(root.join(names[1]).as_os_str()).as_str())
    );
    assert_eq!(
        primary(&receiving).2.native_name_at(0).as_deref(),
        Some(OsStr::new("deferred-b-marker"))
    );
    let held_meta = fs::metadata(&held).unwrap();
    assert_eq!(
        (held_meta.dev(), held_meta.ino()),
        (before_c.dev(), before_c.ino())
    );
    assert_eq!(
        fs::read(held.join("deferred-c-marker")).unwrap(),
        b"deferred-c-marker"
    );
    assert_eq!(
        fs::read(root.join(names[2]).join("replacement-marker")).unwrap(),
        b"never show this replacement"
    );
    receiving.close();
    source.close();
    println!(
        "GTK4 deferred tab transfer: never-displayed native B opens safely with exact source IDs retained; replaced never-displayed C refuses without source loss or stray window"
    );
}

#[test]
#[ignore = "requires a private display and a fixture filesystem exposing birth time and inode reuse"]
fn native_refuses_inode_reuse_for_a_visited_inactive_tab() {
    use std::os::unix::fs::MetadataExt;

    gtk::init().unwrap();
    let fixture = Fixture::new("tab-transfer-inode-reuse");
    let visited = fixture.0.join("visited");
    let survivor = fixture.0.join("survivor");
    fs::create_dir(&visited).unwrap();
    fs::create_dir(&survivor).unwrap();
    fs::write(survivor.join("active-marker"), b"survivor").unwrap();
    let original = fs::metadata(&visited).unwrap();
    let Ok(original_birth) = original.created() else {
        println!("Actual tab inode reuse proof unavailable because birth time is unsupported");
        return;
    };

    let mut initial_tabs = crate::Tabs::new(visited.clone());
    let visited_id = initial_tabs.active_id();
    assert!(initial_tabs.new_next_at(survivor.clone()));
    let survivor_id = initial_tabs.active_id();
    assert!(initial_tabs.activate(visited_id));
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.RecycledTabTransferAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window_with_tabs(
        &app,
        initial_tabs,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
        None,
    );
    let source = app.active_window().unwrap();
    let (_, selection, model) = primary(&source);
    let status = label(&source, "jwm-files-directory-status");
    let operation = label(&source, "jwm-files-operation-status");
    let at = |path: &Path, count: u32| {
        until(
            || {
                source.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str())
                    && status.text() == format!("{count} 项")
                    && model.n_items() == count
            },
            "source directory committed",
        )
    };
    at(&visited, 0);
    gtk::prelude::WidgetExt::activate_action(
        &source,
        "win.activate-tab",
        Some(&survivor_id.action_parameter().to_variant()),
    )
    .unwrap();
    at(&survivor, 1);
    selection.select_item(0, true);
    let survivor_row = model.item(0).unwrap();
    settle();

    fs::remove_dir(&visited).unwrap();
    let reuse = (1..=4096).find(|_| {
        fs::create_dir(&visited).unwrap();
        let current = fs::metadata(&visited).unwrap();
        if (current.dev(), current.ino()) == (original.dev(), original.ino())
            && current.created().is_ok_and(|birth| birth != original_birth)
        {
            return true;
        }
        fs::remove_dir(&visited).unwrap();
        false
    });
    let Some(attempt) = reuse else {
        println!("Actual tab inode reuse proof unavailable within 4096 directory creations");
        source.close();
        return;
    };
    fs::write(visited.join("wrong-directory"), b"replacement").unwrap();
    gtk::prelude::WidgetExt::activate_action(
        &source,
        "win.move-tab-to-window",
        Some(&visited_id.action_parameter().to_variant()),
    )
    .unwrap();
    until(
        || operation.text() == "目录已变化或不可访问，未移到新窗口。" && app.windows().len() == 1,
        "recycled directory refused before removing its source tab",
    );
    assert_eq!(
        tabs(&source).iter().map(id).collect::<Vec<_>>(),
        [
            visited_id.action_parameter(),
            survivor_id.action_parameter()
        ]
    );
    at(&survivor, 1);
    assert_eq!(model.item(0).unwrap(), survivor_row);
    assert!(selection.is_selected(0));
    source.close();
    println!(
        "GTK4 visited tab transfer: replacement with same device/inode and different birth time refused after {attempt} creation(s)"
    );
}
