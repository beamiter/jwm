//! Real X11 keyboard input through Files' list, grid and comparison views.
use crate::{copy_ui, row_model::FileRowModel, selection, view_preferences};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    process::Command,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);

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

fn named<T: IsA<gtk::Widget>>(root: &gtk::Widget, name: &str) -> T {
    descendants(root)
        .into_iter()
        .find(|widget| widget.widget_name() == name)
        .and_then(|widget| widget.downcast::<T>().ok())
        .unwrap_or_else(|| panic!("missing widget {name}"))
}

#[track_caller]
fn until(mut ready: impl FnMut() -> bool, reason: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "type-ahead acceptance timed out: {reason}"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn xd(arguments: &[&str]) -> String {
    let output = Command::new("xdotool").args(arguments).output().unwrap();
    assert!(output.status.success(), "xdotool {arguments:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn key(keys: &[&str]) {
    let mut arguments = vec!["key", "--clearmodifiers", "--delay", "12"];
    arguments.extend_from_slice(keys);
    xd(&arguments);
}

fn selected_names(selection: &gtk::MultiSelection, model: &FileRowModel) -> Vec<String> {
    selection::positions(&selection.selection())
        .map(|row| jwm_file_core::display_native_name(&model.native_name_at(row).unwrap()))
        .collect()
}

struct Feedback {
    pill: gtk::Box,
    label: gtk::Label,
    count: gtk::Label,
}

impl Feedback {
    fn new(window: &gtk::ApplicationWindow, prefix: &str) -> Self {
        Self {
            pill: named(window.upcast_ref(), &format!("{prefix}-pill")),
            label: named(window.upcast_ref(), &format!("{prefix}-label")),
            count: named(window.upcast_ref(), &format!("{prefix}-count")),
        }
    }

    fn expect(
        &self,
        selection: &gtk::MultiSelection,
        model: &FileRowModel,
        query: &str,
        selected: &str,
        count: &str,
    ) {
        until(
            || {
                self.pill.is_visible()
                    && self.label.text() == query
                    && selected_names(selection, model) == [selected]
                    && (if count.is_empty() {
                        !self.count.is_visible()
                    } else {
                        self.count.is_visible() && self.count.text() == count
                    })
            },
            &format!("query {query:?} selected {selected:?} with count {count:?}"),
        );
    }

    fn expect_clear(&self) {
        until(
            || !self.pill.is_visible() && self.label.text().is_empty(),
            "quick-jump query cleared",
        );
    }
}

#[test]
#[ignore = "requires a private X11 display with xdotool; run in its own process"]
fn native_type_ahead_list_grid_comparison_backspace_and_focus_isolation() {
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(
        std::env::temp_dir().join(format!("jwm-type-ahead-{}-{nonce}", std::process::id())),
    );
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let home = fixture.0.join("home");
    let state_dir = fixture.0.join("state");
    let workspace = home.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir(&state_dir).unwrap();
    for name in ["alpha.txt", "beta.txt", "bravo.txt", "zeta_config.toml"] {
        fs::write(workspace.join(name), name).unwrap();
    }
    view_preferences::initialize_for_test(Some(home.clone()), Some(state_dir.clone()));
    until(
        view_preferences::is_idle,
        "isolated view preferences loaded",
    );

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.TypeAheadAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::ClipboardState::with_operations(
        crate::copy_operations::Client::for_profile(&home, Some(state_dir)),
    );
    crate::open_window(&app, &workspace, &home, &[], &buffer);
    let window = app
        .windows()
        .into_iter()
        .next()
        .unwrap()
        .downcast::<gtk::ApplicationWindow>()
        .unwrap();
    window.set_default_size(1200, 760);
    window.present();
    let list: gtk::ListView = named(window.upcast_ref(), "jwm-files-list");
    let grid: gtk::GridView = named(window.upcast_ref(), "jwm-files-grid");
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    until(
        || window.is_mapped() && list.is_mapped() && model.n_items() == 4,
        "list mapped with fixture entries",
    );
    let xid = xd(&[
        "search",
        "--onlyvisible",
        "--pid",
        &std::process::id().to_string(),
        "--name",
        "^JWM Files",
    ]);
    assert_eq!(
        xid.lines().count(),
        1,
        "one Files window on the private display"
    );
    xd(&["windowfocus", "--sync", &xid]);
    selection.unselect_all();
    assert!(list.grab_focus());
    let main = Feedback::new(&window, "jwm-files-type-ahead");

    key(&["b"]);
    main.expect(&selection, &model, "b", "beta.txt", "1/2");
    key(&["b"]);
    main.expect(&selection, &model, "b", "bravo.txt", "2/2");
    key(&["b"]);
    main.expect(&selection, &model, "b", "beta.txt", "1/2");
    key(&["Up"]);
    main.expect(&selection, &model, "b", "bravo.txt", "2/2");
    key(&["Down"]);
    main.expect(&selection, &model, "b", "beta.txt", "1/2");
    key(&["e"]);
    main.expect(&selection, &model, "be", "beta.txt", "");
    key(&["BackSpace"]);
    main.expect(&selection, &model, "b", "beta.txt", "1/2");
    key(&["BackSpace"]);
    main.expect_clear();
    assert_eq!(
        model.n_items(),
        4,
        "erasing query never navigates to the parent"
    );
    assert_eq!(
        window.title().as_deref(),
        Some(crate::browser_title(workspace.as_os_str()).as_str())
    );

    key(&["c", "o", "n", "f", "i", "g"]);
    main.expect(&selection, &model, "config", "zeta_config.toml", "");
    key(&["Escape"]);
    main.expect_clear();
    key(&["q"]);
    until(
        || main.label.text() == "q" && main.pill.has_css_class("jwm-type-ahead-miss"),
        "unmatched query has visible feedback",
    );
    assert_eq!(selected_names(&selection, &model), ["zeta_config.toml"]);
    key(&["Escape"]);
    main.expect_clear();

    key(&["b"]);
    main.expect(&selection, &model, "b", "beta.txt", "1/2");
    main.expect_clear();
    key(&["a"]);
    main.expect(&selection, &model, "a", "alpha.txt", "");
    key(&["Escape"]);
    main.expect_clear();

    key(&["ctrl+2"]);
    until(
        || grid.is_mapped(),
        "grid keyboard shortcut changed the active view",
    );
    assert!(grid.grab_focus());
    key(&["b"]);
    main.expect(&selection, &model, "b", "beta.txt", "1/2");
    key(&["b"]);
    main.expect(&selection, &model, "b", "bravo.txt", "2/2");
    key(&["ctrl+l"]);
    main.expect_clear();
    let focused_entry = || {
        let mut focus = gtk::prelude::GtkWindowExt::focus(&window);
        while let Some(widget) = focus {
            if let Ok(entry) = widget.clone().downcast::<gtk::Entry>() {
                return Some(entry);
            }
            focus = widget.parent();
        }
        None
    };
    until(|| focused_entry().is_some(), "address entry received focus");
    key(&["i", "s", "o", "l", "a", "t", "e", "d"]);
    until(
        || focused_entry().is_some_and(|entry| entry.text() == "isolated"),
        "typing edits the address entry",
    );
    assert_eq!(selected_names(&selection, &model), ["bravo.txt"]);
    assert!(
        !main.pill.is_visible(),
        "address entry typing cannot start file quick-jump"
    );
    key(&["Escape"]);
    assert!(grid.grab_focus());

    key(&["F3"]);
    until(
        || {
            descendants(window.upcast_ref()).iter().any(|widget| {
                widget.widget_name() == "jwm-files-comparison-list" && widget.is_mapped()
            })
        },
        "comparison pane opened by F3",
    );
    let comparison: gtk::ListView = named(window.upcast_ref(), "jwm-files-comparison-list");
    let right_selection = comparison
        .model()
        .and_downcast::<gtk::MultiSelection>()
        .unwrap();
    let right_model = right_selection
        .model()
        .and_downcast::<FileRowModel>()
        .unwrap();
    until(
        || right_model.n_items() == 4,
        "comparison directory snapshot committed",
    );
    key(&["F6"]);
    until(
        || crate::comparison::has_focus(&window),
        "F6 focused comparison listing",
    );
    let right = Feedback::new(&window, "jwm-files-comparison-type-ahead");
    key(&["b"]);
    right.expect(&right_selection, &right_model, "b", "beta.txt", "1/2");
    key(&["b"]);
    right.expect(&right_selection, &right_model, "b", "bravo.txt", "2/2");
    key(&["e"]);
    right.expect(&right_selection, &right_model, "be", "beta.txt", "");
    key(&["BackSpace"]);
    right.expect(&right_selection, &right_model, "b", "beta.txt", "1/2");
    key(&["BackSpace"]);
    right.expect_clear();
    assert_eq!(
        right_model.n_items(),
        4,
        "comparison Backspace erases query before navigating"
    );
    assert_eq!(
        selected_names(&selection, &model),
        ["bravo.txt"],
        "comparison quick-jump preserves primary selection"
    );

    key(&["ctrl+f"]);
    let filter: gtk::SearchEntry = named(window.upcast_ref(), "jwm-files-comparison-filter");
    until(|| filter.is_mapped(), "comparison filter opened");
    key(&["t", "x", "t", "Return"]);
    until(
        || {
            right_model.n_items() == 3
                && selected_names(&right_selection, &right_model) == ["beta.txt"]
        },
        "filter Enter committed the text and preserved a matching selection",
    );
    key(&["ctrl+i"]);
    until(
        || selected_names(&right_selection, &right_model) == ["alpha.txt", "bravo.txt"],
        "inverting the filtered pane only affects visible matches",
    );
    key(&["Escape"]);
    until(
        || {
            right_model.n_items() == 4
                && !filter.is_visible()
                && selected_names(&right_selection, &right_model) == ["alpha.txt", "bravo.txt"]
        },
        "clearing the filter keeps only explicitly selected files",
    );
    key(&["b"]);
    right.expect(&right_selection, &right_model, "b", "beta.txt", "1/2");
    key(&["F6"]);
    right.expect_clear();
    until(
        || !crate::comparison::has_focus(&window),
        "F6 returned focus to primary view",
    );
    key(&["a"]);
    main.expect(&selection, &model, "a", "alpha.txt", "");
    assert_eq!(selected_names(&right_selection, &right_model), ["beta.txt"]);
    key(&["F5"]);
    main.expect_clear();
    until(
        || model.n_items() == 4,
        "refresh committed the current directory",
    );

    // Once the query is empty, Backspace resumes its normal parent navigation.
    key(&["BackSpace"]);
    until(
        || {
            window.title().as_deref() == Some(crate::browser_title(home.as_os_str()).as_str())
                && model.n_items() == 1
                && model
                    .native_name_at(0)
                    .is_some_and(|name| name == "workspace")
        },
        "Backspace with an empty query navigates to the parent",
    );
    window.close();
}

#[test]
#[ignore = "requires a private GTK display; run in its own process"]
fn native_large_quick_jump_yields_and_cancels_on_snapshot_replacement() {
    use crate::{drop_copy_ui::FolderRowTargets, selection::PrimarySelectionExt};
    use glib::translate::IntoGlib;
    use gtk::gdk;
    use jwm_file_core::{FileEntry, FileKind, Location};
    use std::{cell::Cell, rc::Rc, sync::Arc};

    gtk::init().unwrap();
    let entry = |name: &str| FileEntry {
        name: name.into(),
        location: Location::Local(name.into()),
        kind: FileKind::Regular,
        bytes: None,
        modified: None,
        identity: None,
    };
    let mut entries = vec![entry("before-z"); 25_000];
    entries.push(entry("z-final"));
    let model = FileRowModel::new();
    model.replace(Arc::new(entries));
    let selection = gtk::MultiSelection::new(Some(model.clone()));
    let rows = Rc::new(FolderRowTargets::default());
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup({
        let rows = rows.clone();
        move |_, object| {
            let item = object.downcast_ref::<gtk::ListItem>().unwrap();
            let label = gtk::Label::new(Some("entry"));
            rows.setup(item, &label);
            item.set_child(Some(&label));
        }
    });
    let list = gtk::ListView::new(Some(selection.clone()), Some(factory));
    let overlay = gtk::Overlay::new();
    overlay.set_child(Some(&gtk::ScrolledWindow::builder().child(&list).build()));
    crate::type_ahead::install(
        &overlay,
        &[(list.upcast_ref(), &rows)],
        &selection,
        &model,
        "test",
    );
    let window = gtk::Window::builder()
        .default_height(320)
        .default_width(480)
        .child(&overlay)
        .build();
    window.present();
    until(|| list.is_mapped(), "large virtualized directory mapped");
    assert!(list.grab_focus());
    selection.set_selected(1);
    let controllers = overlay.observe_controllers();
    let keys = (0..controllers.n_items())
        .find_map(|i| {
            controllers
                .item(i)
                .and_downcast::<gtk::EventControllerKey>()
        })
        .unwrap();
    let press = |key: gdk::Key| {
        assert!(keys.emit_by_name::<bool>(
            "key-pressed",
            &[&key.into_glib(), &0u32, &gdk::ModifierType::empty(),]
        ));
    };
    let activated = Rc::new(Cell::new(None));
    list.connect_activate({
        let activated = activated.clone();
        move |_, row| activated.set(Some(row))
    });
    press(gdk::Key::z);
    let count: gtk::Label = named(window.upcast_ref(), "test-count");
    assert_eq!(count.text(), "…");
    assert_eq!(selection.selected(), 1);
    press(gdk::Key::Return);
    assert_eq!(
        activated.get(),
        None,
        "pending search must not open the previous file"
    );
    until(
        || selection.selected() == 25_000,
        "last prefix wins over earlier substring hits",
    );
    press(gdk::Key::Return);
    assert_eq!(activated.get(), Some(25_000));

    press(gdk::Key::b);
    assert_eq!(count.text(), "…");
    model.replace(Arc::new(vec![entry("new"), entry("second")]));
    selection.set_selected(1);
    let pill: gtk::Box = named(window.upcast_ref(), "test-pill");
    assert!(!pill.is_visible());
    let idle = Rc::new(Cell::new(false));
    glib::idle_add_local_once({
        let idle = idle.clone();
        move || idle.set(true)
    });
    until(|| idle.get(), "queued scan dispatch retired");
    assert_eq!(selection.selected(), 1);
    assert!(!pill.is_visible(), "an old snapshot cannot revive feedback");
    window.close();
}
