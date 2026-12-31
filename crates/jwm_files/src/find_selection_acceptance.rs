mod comparison;
mod live_filter_bench;
mod metadata;
mod tabs;

use crate::{copy_ui, find_in_folder, row_model::FileRowModel, selection};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    ffi::{OsStr, OsString},
    fs,
    os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("jwm-find-selection-{}-{nonce}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut found = vec![widget.clone()];
    let mut child = widget.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        found.extend(descendants(&widget));
    }
    found
}

pub(crate) fn until(mut ready: impl FnMut() -> bool, reason: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "find selection timed out: {reason}"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

pub(crate) fn named<T: IsA<gtk::Widget>>(window: &gtk::Window, name: &str) -> T {
    descendants(window.upcast_ref())
        .into_iter()
        .find(|widget| widget.widget_name() == name)
        .unwrap()
        .downcast()
        .unwrap_or_else(|_| panic!("unexpected finder control type {name}"))
}

fn primary(window: &gtk::Window) -> (gtk::ListView, gtk::MultiSelection, FileRowModel) {
    descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let list = widget.downcast::<gtk::ListView>().ok()?;
            let selection = list.model().and_downcast::<gtk::MultiSelection>()?;
            let model = selection.model().and_downcast::<FileRowModel>()?;
            Some((list, selection, model))
        })
        .unwrap()
}

fn selected(selection: &gtk::MultiSelection, model: &FileRowModel) -> Vec<OsString> {
    let mut names = selection::positions(&selection.selection())
        .map(|row| model.native_name_at(row).unwrap())
        .collect::<Vec<_>>();
    names.sort();
    names
}

fn action(window: &gtk::Window, name: &str) {
    gtk::prelude::WidgetExt::activate_action(window, name, None).unwrap();
}

pub(crate) fn assert_filter_busy(view: &impl IsA<gtk::Widget>, busy: bool) {
    if std::env::var("GTK_A11Y").as_deref() != Ok("test") {
        return;
    }
    #[link(name = "gtk-4")]
    unsafe extern "C" {
        fn gtk_test_accessible_check_state(
            accessible: *mut gtk::ffi::GtkAccessible,
            state: gtk::ffi::GtkAccessibleState,
            ...
        ) -> *mut std::ffi::c_char;
    }
    // SAFETY: Busy takes one promoted gboolean. A diagnostic, if present,
    // is an owned string returned by GTK.
    let failure: Option<glib::GString> = unsafe {
        glib::translate::from_glib_full(gtk_test_accessible_check_state(
            view.as_ref().as_ptr().cast(),
            gtk::ffi::GTK_ACCESSIBLE_STATE_BUSY,
            i32::from(busy),
        ))
    };
    assert!(failure.is_none(), "filter Busy={busy}: {failure:?}");
}

fn find_shortcut(entry: &gtk::SearchEntry, key: gtk::gdk::Key, modifiers: gtk::gdk::ModifierType) {
    entry.grab_focus();
    assert!(send_shortcut(
        entry,
        "jwm-files-folder-find-shortcuts",
        key,
        modifiers
    ));
}

pub(crate) fn send_shortcut(
    widget: &impl IsA<gtk::Widget>,
    name: &str,
    key: gtk::gdk::Key,
    modifiers: gtk::gdk::ModifierType,
) -> bool {
    use glib::translate::IntoGlib;

    let controllers = widget.observe_controllers();
    let shortcuts = (0..controllers.n_items())
        .find_map(|index| {
            let keys = controllers
                .item(index)
                .and_downcast::<gtk::EventControllerKey>()?;
            (keys.name().as_deref() == Some(name)).then_some(keys)
        })
        .unwrap_or_else(|| panic!("missing key controller {name}"));
    shortcuts.emit_by_name::<bool>("key-pressed", &[&key.into_glib(), &0u32, &modifiers])
}

#[test]
#[ignore = "requires a private X11 display; run this native test in its own process"]
fn native_find_selects_all_exact_matches_and_rejects_stale_intent() {
    assert_eq!(std::env::var("GDK_BACKEND").as_deref(), Ok("x11"));
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let source = fixture.0.join("source");
    let destination = fixture.0.join("destination");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&destination).unwrap();
    let raw = OsStr::from_bytes(b"zz needle%\x80");
    let hidden = OsStr::from_bytes(b".needle-hidden%\x81");
    let lookalike = OsStr::new("zz needle%\u{fffd}");
    let ordinary = OsStr::new("zz needle ordinary.txt");
    for (name, bytes) in [
        (raw, &b"raw"[..]),
        (hidden, &b"hidden"[..]),
        (lookalike, &b"lookalike"[..]),
        (ordinary, &b"ordinary"[..]),
    ] {
        fs::write(source.join(name), bytes).unwrap();
    }
    fs::write(source.join("guard.txt"), b"unselected guard").unwrap();
    let many = jwm_file_core::COPY_BATCH_LIMIT + 1;
    for index in 0..many {
        fs::write(source.join(format!("a-many-{index:03}.txt")), b"many").unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.FindSelectionAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::CopyBuffer::default();
    crate::open_window(&app, &source, &fixture.0, &[], &buffer);
    let window = app.active_window().unwrap();
    let (list, selection, model) = primary(&window);
    until(
        || model.n_items() == u32::try_from(many + 4).unwrap(),
        "the complete visible directory committed",
    );
    let rank = |name: &OsStr| {
        (0..model.n_items())
            .find(|row| model.native_name_at(*row).as_deref() == Some(name))
            .unwrap()
    };
    selection.select_item(rank(OsStr::new("guard.txt")), true);
    action(&window, "win.find-in-folder");
    let entry: gtk::SearchEntry = named(&window, "jwm-files-folder-find-input");
    let all: gtk::Button = named(&window, "jwm-files-folder-find-select-matches");
    until(|| entry.is_mapped(), "the native finder controls mapped");
    let begin = |query: &str| {
        let paused = find_in_folder::pause_next_query();
        entry.set_text(query);
        entry.emit_by_name::<()>("search-changed", &[]);
        action(&window, "win.select-find-matches");
        assert!(!all.is_sensitive());
        paused
    };

    let (release, finished) = begin("NEEDLE");
    assert_eq!(selected(&selection, &model), [OsString::from("guard.txt")]);
    selection.select_item(rank(ordinary), true);
    release.send(()).unwrap();
    until(
        || finished.try_recv().is_ok(),
        "the held query worker completed",
    );
    until(
        || all.is_sensitive(),
        "the result arrived after a manual selection change",
    );
    assert_eq!(selected(&selection, &model), [ordinary.to_owned()]);

    let (release, finished) = begin(" needle ");
    assert_eq!(selected(&selection, &model), [ordinary.to_owned()]);
    release.send(()).unwrap();
    until(
        || finished.try_recv().is_ok(),
        "the queued selection's query worker completed",
    );
    until(
        || selection.selection().size() == 3,
        "one queued intent selected all complete visible matches",
    );
    let mut visible = vec![raw.to_owned(), lookalike.to_owned(), ordinary.to_owned()];
    visible.sort();
    assert_eq!(selected(&selection, &model), visible);
    assert!(selection::positions(&selection.selection()).all(|row| row >= many as u32));

    assert_eq!(entry.text().as_str(), " needle ");
    let mut insertion = 8;
    entry.insert_text("ordinary", &mut insertion);
    assert_eq!(entry.text().as_str(), " needle ordinary");
    entry.emit_by_name::<()>("search-changed", &[]);
    action(&window, "win.select-find-matches");
    until(
        || selected(&selection, &model) == [ordinary.to_owned()],
        "a narrower completed query selected the same native row",
    );
    assert_eq!(find_in_folder::take_refinement_witness(), Some(3));

    // The visible projection is not the complete set of name matches. A
    // narrower query can remove the last visible document and still have
    // recoverable matches of other kinds in the same directory snapshot.
    let live: gtk::ToggleButton = named(&window, "jwm-files-folder-find-filter-mode");
    let docs: gtk::ToggleButton = named(&window, "jwm-files-filter-kind-documents");
    let names_only: gtk::Button = named(&window, "jwm-files-empty-name-only");
    let clear: gtk::Button = named(&window, "jwm-files-filter-clear");
    live.set_active(true);
    entry.set_text("needle");
    entry.emit_by_name::<()>("search-changed", &[]);
    until(
        || all.is_sensitive() && model.n_items() == 3,
        "a sparse live filter matched all three names",
    );
    docs.set_active(true);
    until(
        || {
            all.is_sensitive()
                && model.n_items() == 1
                && model.native_name_at(0).as_deref() == Some(ordinary)
        },
        "only the document remained visible",
    );
    assert_eq!(find_in_folder::take_refinement_witness(), Some(3));
    insertion = 6;
    entry.insert_text("%", &mut insertion);
    entry.emit_by_name::<()>("search-changed", &[]);
    until(
        || model.n_items() == 0 && names_only.is_mapped(),
        "both hidden name matches are available for recovery",
    );
    assert_eq!(find_in_folder::take_refinement_witness(), Some(3));
    assert_eq!(names_only.label().as_deref(), Some("仅按名称显示 2 项"));
    names_only.emit_clicked();
    until(
        || all.is_sensitive() && model.n_items() == 2,
        "removing metadata conditions recovered both native names",
    );
    assert_eq!(find_in_folder::take_refinement_witness(), Some(2));
    entry.insert_text(r"\x80", &mut insertion);
    action(&window, "win.select-find-matches");
    until(
        || model.n_items() == 1 && selected(&selection, &model) == [raw.to_owned()],
        "the exact native byte match retained its original row",
    );
    assert_eq!(find_in_folder::take_refinement_witness(), Some(2));
    clear.emit_clicked();
    until(
        || model.n_items() as usize == many + 4 && selected(&selection, &model) == [raw.to_owned()],
        "clearing remapped the native name to its original directory row",
    );

    let row_label = |name: &OsStr| {
        model
            .item(rank(name))
            .and_downcast::<glib::BoxedAnyObject>()
            .unwrap()
            .borrow::<crate::row_model::RowPresentation>()
            .name
            .clone()
    };
    assert_eq!(row_label(raw), r"zz needle%\x80");
    assert_eq!(row_label(lookalike), "zz needle%\u{fffd}");
    for (query, expected) in [
        (r"\x80", raw),
        ("\u{fffd}", lookalike),
        (r"all: zz needle -ordinary -�", raw),
        (r"组合：needle zz -ordinary -\x80", lookalike),
    ] {
        entry.set_text(query);
        entry.emit_by_name::<()>("search-changed", &[]);
        action(&window, "win.select-find-matches");
        until(
            || selected(&selection, &model) == [expected.to_owned()],
            "native byte escapes and a genuine replacement character selected distinct exact rows",
        );
    }
    entry.set_text("needle");
    entry.emit_by_name::<()>("search-changed", &[]);
    action(&window, "win.select-find-matches");
    until(
        || selected(&selection, &model) == visible,
        "the ordinary query restored all three visible exact matches",
    );

    let (release, finished) = begin("Needle");
    let hidden_toggle = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let toggle = widget.downcast::<gtk::ToggleButton>().ok()?;
            (toggle.label().as_deref() == Some("隐藏项")).then_some(toggle)
        })
        .unwrap();
    hidden_toggle.set_active(true);
    until(
        || (0..model.n_items()).any(|row| model.native_name_at(row).as_deref() == Some(hidden)),
        "the hidden-file toggle committed a new directory snapshot",
    );
    release.send(()).unwrap();
    until(
        || finished.try_recv().is_ok(),
        "the old query finished after snapshot replacement",
    );
    until(
        || all.is_sensitive(),
        "the new snapshot's complete query became available",
    );
    assert!(
        !selected(&selection, &model).contains(&hidden.to_owned()),
        "a stale queued intent selected a new snapshot's hidden row"
    );
    find_shortcut(
        &entry,
        gtk::gdk::Key::a,
        gtk::gdk::ModifierType::CONTROL_MASK | gtk::gdk::ModifierType::SHIFT_MASK,
    );
    let mut exact = visible;
    exact.push(hidden.to_owned());
    exact.sort();
    until(
        || selected(&selection, &model) == exact,
        "an explicit fresh action selected all four exact native names",
    );
    assert!(
        entry.is_mapped(),
        "selecting matches keeps the search bar open"
    );

    let focused = gtk::prelude::GtkWindowExt::focus(&window)
        .expect("selecting search matches restores primary-list keyboard focus");
    assert!(focused == *list.upcast_ref::<gtk::Widget>() || focused.is_ancestor(&list));
    action(&window, "win.copy-file");
    let previous = app.windows();
    crate::open_window(&app, &destination, &fixture.0, &[], &buffer);
    let target = app
        .windows()
        .into_iter()
        .find(|candidate| !previous.contains(candidate))
        .unwrap();
    let title = crate::browser_title(destination.as_os_str());
    until(
        || target.title().as_deref() == Some(title.as_str()),
        "the paste destination committed",
    );
    action(&target, "win.paste-file");
    let copied: gtk::Label = named(&target, "jwm-files-operation-status");
    until(
        || copied.text().starts_with("批量复制：已复制 4"),
        "native Copy/Paste published all selected matches",
    );
    let mut found = fs::read_dir(&destination)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    found.sort();
    assert_eq!(found, exact);
    for name in &exact {
        assert_eq!(
            fs::read(destination.join(name)).unwrap(),
            fs::read(source.join(name)).unwrap()
        );
    }

    let (release, finished) = begin("many");
    entry.set_text("no such fixture");
    entry.emit_by_name::<()>("search-changed", &[]);
    release.send(()).unwrap();
    until(
        || finished.try_recv().is_ok(),
        "a changed query retired its queued select-all intent",
    );
    assert_eq!(selected(&selection, &model), exact);
    entry.set_text("many");
    entry.emit_by_name::<()>("search-changed", &[]);
    until(
        || all.is_sensitive(),
        "the oversized complete match set became ready",
    );
    action(&window, "win.select-find-matches");
    assert_eq!(selection.selection().size(), many as u64);
    assert!(
        selected(&selection, &model)
            .iter()
            .all(|name| name.as_bytes().starts_with(b"a-many-"))
    );
    buffer.take();
    let clipboard = gtk::prelude::WidgetExt::display(&window).clipboard();
    clipboard.set_text("oversized find selection guard");
    list.grab_focus();
    action(&window, "win.copy-file");
    assert!(buffer.borrow().is_none());
    assert!(!crate::system_transfer::has_files(&clipboard));
    let operation: gtk::Label = named(&window, "jwm-files-operation-status");
    assert!(operation.text().contains(&format!(
        "最多操作 {} 个项目",
        jwm_file_core::COPY_BATCH_LIMIT
    )));
    assert_eq!(fs::read_dir(&destination).unwrap().count(), exact.len());
    target.close();
    window.close();
    println!(
        "GTK4 find selection: complete virtual rows retained exact raw and hidden names through native Copy/Paste"
    );
    println!(
        "GTK4 find selection: a native byte escape and genuine Unicode replacement character displayed and selected distinct exact names"
    );
    println!(
        "GTK4 find selection: pending query, user selection and snapshot changes retired stale queued intents without partial results"
    );
    println!(
        "GTK4 find selection: all 129 matches selected and an oversized transfer refused without truncating its selection"
    );
}

#[test]
#[ignore = "requires a private X11 or Wayland display; run in its own process"]
fn native_live_filter_keeps_exact_selection_and_rejects_stale_results() {
    use gtk::gdk::{Key, ModifierType};
    use std::{cell::Cell, rc::Rc};

    gtk::init().unwrap();
    let fixture = Fixture::new();
    let source = fixture.0.join("source");
    fs::create_dir(&source).unwrap();
    let raw = OsStr::from_bytes(b"b-\x80.rs");
    let peer = OsStr::new("b-\u{fffd}.rs");
    let last = OsStr::new("c.rs");
    let excluded = OsStr::new("a.txt");
    for name in [excluded, raw, peer, last, OsStr::new("z.txt")] {
        fs::write(source.join(name), b"fixture").unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.LiveFilterAcceptance")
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
    let (list, selection, model) = primary(&window);
    let results = list.ancestor(gtk::Stack::static_type()).unwrap();
    until(
        || model.n_items() == 5 && crate::reveal_windows::find(&app, &source).is_some(),
        "initial directory committed",
    );
    action(&window, "win.find-in-folder");
    let entry: gtk::SearchEntry = named(&window, "jwm-files-folder-find-input");
    let status: gtk::Label = named(&window, "jwm-files-folder-find-status");
    let all: gtk::Button = named(&window, "jwm-files-folder-find-select-matches");
    let live: gtk::ToggleButton = named(&window, "jwm-files-folder-find-filter-mode");
    let code: gtk::ToggleButton = named(&window, "jwm-files-filter-kind-code");
    let clear: gtk::Button = named(&window, "jwm-files-filter-clear");
    until(|| entry.is_mapped(), "finder mapped");
    let select_matches = || {
        find_shortcut(
            &entry,
            Key::a,
            ModifierType::CONTROL_MASK | ModifierType::SHIFT_MASK,
        );
    };
    let names = || {
        (0..model.n_items())
            .map(|row| model.native_name_at(row).unwrap())
            .collect::<Vec<_>>()
    };
    let matching = [raw.to_owned(), peer.to_owned(), last.to_owned()];
    let filtered =
        || all.is_sensitive() && status.text() == "已筛选 3 / 5 项" && names() == matching;

    // Keep an old select-all request in flight until the new query is usable.
    live.set_active(true);
    selection.unselect_all();
    let (release, finished) = find_in_folder::pause_next_query();
    entry.set_text(".txt");
    select_matches();
    assert!(!all.is_sensitive());
    assert_filter_busy(&results, true);
    entry.set_text(".rs");
    assert_filter_busy(&results, false);
    until(
        filtered,
        "only Rust matches shown before the old query finished",
    );
    release.send(()).unwrap();
    until(|| finished.try_recv().is_ok(), "superseded worker finished");
    let drained = Rc::new(Cell::new(false));
    glib::idle_add_local_once({
        let drained = drained.clone();
        move || drained.set(true)
    });
    until(
        || drained.get(),
        "late completion dispatched on the GTK context",
    );
    assert!(filtered());
    assert_filter_busy(&results, false);
    assert!(selection.selection().is_empty());

    // A replacement passes through an empty SearchEntry internally. Keep
    // nonmatching rows hidden while the new query is being processed.
    entry.set_text("b-");
    assert_eq!(names(), matching);
    until(
        || names() == matching[..2],
        "replacement applied without showing all rows",
    );
    entry.set_text("");
    until(
        || model.n_items() == 5,
        "an actual clear still restored all rows",
    );
    entry.set_text(".rs");
    until(filtered, "restored the Rust filter after clearing");

    entry.emit_by_name::<()>("activate", &[]);
    until(
        || selected(&selection, &model) == [raw.to_owned()],
        "Enter selected the first visible match",
    );
    find_shortcut(&entry, Key::Return, ModifierType::SHIFT_MASK);
    until(
        || selected(&selection, &model) == [last.to_owned()],
        "Shift+Enter wrapped to the last visible match",
    );
    select_matches();
    until(
        || selected(&selection, &model) == matching,
        "Ctrl+Shift+A selected all and only visible matches",
    );
    clear.emit_clicked();
    until(
        || entry.text().is_empty() && !live.is_active() && model.n_items() == 5,
        "clear restored all rows and reset the search",
    );
    code.set_active(true);
    until(
        filtered,
        "the code filter alone matched the same native names",
    );
    selection.select_item(0, true);
    assert_eq!(selected(&selection, &model), [raw.to_owned()]);

    // A nonmatching row precedes the target in each sort order. Neither a
    // stale visible index nor the full snapshot's index can restore it.
    let added = OsStr::new("aa.rs");
    fs::write(source.join(added), b"watch").unwrap();
    until(
        || {
            status.text() == "已筛选 4 / 6 项"
                && all.is_sensitive()
                && names() == [added, raw, peer, last].map(OsStr::to_owned)
        },
        "watch refresh committed the new filtered order",
    );
    assert_eq!(selected(&selection, &model), [raw.to_owned()]);
    gtk::prelude::WidgetExt::activate_action(
        &window,
        "win.listing-order",
        Some(&"name-desc".to_variant()),
    )
    .unwrap();
    until(
        || {
            status.text() == "已筛选 4 / 6 项"
                && all.is_sensitive()
                && names() == [last, peer, raw, added].map(OsStr::to_owned)
        },
        "descending sort committed the new filtered order",
    );
    assert_eq!(selected(&selection, &model), [raw.to_owned()]);

    let reply = Rc::new(Cell::new(None));
    let request = crate::RevealRequest {
        names: vec![excluded.to_owned()],
        indexed: None,
        expires: None,
        expected_selection: None,
        complete: Some(Box::new({
            let reply = reply.clone();
            move |result| reply.set(Some(result))
        })),
    };
    let target = crate::reveal_windows::find(&app, &source).unwrap();
    target.submit(request, "");
    until(|| reply.get().is_some(), "explicit reveal completed");
    assert_eq!(reply.get(), Some(Ok(())));
    assert_eq!(model.n_items(), 6);
    assert_eq!(selected(&selection, &model), [excluded.to_owned()]);
    window.close();
}

#[test]
#[ignore = "requires a private X11 display and xdotool; run in its own process"]
fn native_find_genuine_keyboard_timing() {
    use std::{cell::Cell, rc::Rc};

    assert_eq!(std::env::var("GDK_BACKEND").as_deref(), Ok("x11"));
    assert_eq!(
        std::env::var("JWM_FILES_FIND_KEY_PROBE").as_deref(),
        Ok("owned-xvfb")
    );
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let source = fixture.0.join("source");
    fs::create_dir(&source).unwrap();
    for index in 0..10_000 {
        fs::write(source.join(format!("plain-{index:05}.txt")), b"").unwrap();
    }
    for index in 0..9 {
        fs::write(source.join(format!("jwmprobe-{index}.txt")), b"other").unwrap();
    }
    let target = "jwmprobeanchor";
    let filename = "jwmprobeanchor.txt";
    fs::write(source.join(filename), b"exact input timing target").unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.FindKeyboardProbe")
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
    let (_, selection, model) = primary(&window);
    until(
        || model.n_items() == 10_010,
        "committed 10,010-entry directory",
    );

    let xdo = |arguments: &[&str]| {
        let output = std::process::Command::new("timeout")
            .args(["5s", "xdotool"])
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
    assert_eq!(xid.lines().count(), 1, "{xid}");
    xdo(&["windowfocus", "--sync", xid.trim()]);
    xdo(&["key", "--clearmodifiers", "ctrl+f"]);
    let entry: gtk::SearchEntry = named(&window, "jwm-files-folder-find-input");
    let status: gtk::Label = named(&window, "jwm-files-folder-find-status");
    let all: gtk::Button = named(&window, "jwm-files-folder-find-select-matches");
    until(|| entry.is_mapped(), "real Ctrl+F mapped the native finder");

    let committed = Rc::new(Cell::new(None));
    let dispatched = Rc::new(Cell::new(None));
    let ready = Rc::new(Cell::new(None));
    entry.connect_changed({
        let committed = Rc::clone(&committed);
        move |widget| {
            if widget.text().as_str() == target {
                committed.set(Some(Instant::now()));
            }
        }
    });
    entry.connect_search_changed({
        let dispatched = Rc::clone(&dispatched);
        move |widget| {
            if widget.text().as_str() == target && dispatched.get().is_none() {
                dispatched.set(Some(Instant::now()));
            }
        }
    });
    all.connect_sensitive_notify({
        let ready = Rc::clone(&ready);
        let entry = entry.downgrade();
        move |button| {
            if button.is_sensitive()
                && entry
                    .upgrade()
                    .is_some_and(|widget| widget.text().as_str() == target)
                && ready.get().is_none()
            {
                ready.set(Some(Instant::now()));
            }
        }
    });

    let needle = OsString::from(filename);
    let rank = (0..model.n_items())
        .find(|row| model.native_name_at(*row).as_deref() == Some(OsStr::new("plain-00000.txt")))
        .unwrap();
    for sample in 0..8 {
        for (lane, pause, explicit) in [
            ("paused", true, false),
            ("burst", false, false),
            ("return", false, true),
        ] {
            xdo(&["key", "--clearmodifiers", "ctrl+a", "BackSpace"]);
            until(
                || entry.text().is_empty() && !all.is_sensitive(),
                "bounded keyboard clear",
            );
            selection.select_item(rank, true);
            committed.set(None);
            dispatched.set(None);
            ready.set(None);
            let _ = find_in_folder::take_refinement_witness();
            if pause {
                xdo(&["type", "--delay", "0", "jwmprobe"]);
                until(
                    || status.text().as_str() == "10 个匹配项" && all.is_sensitive(),
                    "the broad real keyboard query completed",
                );
                xdo(&["type", "--delay", "0", "anchor"]);
            } else {
                xdo(&["type", "--delay", "0", target]);
            }
            if explicit {
                xdo(&["key", "--clearmodifiers", "Return"]);
            }
            until(
                || ready.get().is_some(),
                "usable narrow match from real keyboard input",
            );
            let start = committed.get().expect("a real text commitment");
            let completion = ready.get().unwrap();
            let shortlist = find_in_folder::take_refinement_witness();
            assert_eq!(shortlist, pause.then_some(10), "{lane}");
            let dispatch = dispatched
                .get()
                .map(|at| at.duration_since(start).as_micros().to_string())
                .unwrap_or_else(|| "none".to_string());
            let hit_cost = completion.duration_since(start).as_micros();
            if !explicit {
                xdo(&["key", "--clearmodifiers", "Return"]);
            }
            until(
                || selected(&selection, &model).as_slice() == std::slice::from_ref(&needle),
                "Return selected only the exact expected filename",
            );
            println!(
                "folder-find-keyboard lane={lane} sample={sample} dispatch_us={dispatch} usable_us={hit_cost} exact=1"
            );
        }
    }
}
