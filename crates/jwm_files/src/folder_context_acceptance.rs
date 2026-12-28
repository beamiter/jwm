use crate::{copy_ui, row_model::FileRowModel};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    ffi::{OsStr, OsString},
    fs,
    os::unix::{ffi::OsStringExt, fs::DirBuilderExt},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("jwm-folder-menu-{}-{nonce}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        Self(root)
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

#[track_caller]
fn until(mut ready: impl FnMut() -> bool, reason: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "folder context timed out: {reason}"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn xdo(arguments: &[&str]) -> String {
    let output = Command::new("xdotool").args(arguments).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn context_key(key: &str) {
    xdo(&["key", "--clearmodifiers", key]);
}

fn primary(window: &gtk::Window) -> (gtk::MultiSelection, FileRowModel) {
    descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let view = widget.downcast::<gtk::ListView>().ok()?;
            let selection = view.model().and_downcast::<gtk::MultiSelection>()?;
            let model = selection.model().and_downcast::<FileRowModel>()?;
            Some((selection, model))
        })
        .unwrap()
}

fn current_view(window: &gtk::Window) -> gtk::Widget {
    descendants(window.upcast_ref())
        .into_iter()
        .find(|widget| {
            let model = if let Some(view) = widget.downcast_ref::<gtk::ListView>() {
                view.model()
            } else if let Some(view) = widget.downcast_ref::<gtk::GridView>() {
                view.model()
            } else {
                None
            };
            widget.is_mapped() && model.is_some_and(|model| model.is::<gtk::MultiSelection>())
        })
        .unwrap()
}

fn mapped_menu(window: &gtk::Window, name: &str) -> Option<gtk::PopoverMenu> {
    descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let menu = widget.downcast::<gtk::PopoverMenu>().ok()?;
            (menu.widget_name() == name && menu.is_mapped()).then_some(menu)
        })
}

fn secondary_click(
    window: &gtk::Window,
    id: &str,
    widget: &gtk::Widget,
    point: gtk::graphene::Point,
) {
    pointer_click(window, id, widget, point, "3");
}

fn pointer_click(
    window: &gtk::Window,
    id: &str,
    widget: &gtk::Widget,
    point: gtk::graphene::Point,
    button: &str,
) {
    let point = widget.compute_point(window, &point).unwrap();
    let (tx, ty) = window.surface_transform();
    gtk::prelude::WidgetExt::display(window).sync();
    xdo(&["windowraise", id]);
    xdo(&["windowfocus", "--sync", id]);
    xdo(&[
        "mousemove",
        "--window",
        id,
        &((f64::from(point.x()) - tx).round() as i32).to_string(),
        &((f64::from(point.y()) - ty).round() as i32).to_string(),
    ]);
    xdo(&["click", button]);
}

fn blank_menu(window: &gtk::Window, id: &str) -> gtk::PopoverMenu {
    let view = current_view(window);
    until(
        || view.allocated_width() > 48 && view.allocated_height() > 48,
        "primary view has usable blank space",
    );
    let point = gtk::graphene::Point::new(
        view.allocated_width() as f32 / 2.0,
        view.allocated_height() as f32 - 20.0,
    );
    assert!(
        view.pick(point.x() as f64, point.y() as f64, gtk::PickFlags::DEFAULT)
            .as_ref()
            == Some(&view),
        "the physical click must land on blank primary space"
    );
    secondary_click(window, id, &view, point);
    until(
        || mapped_menu(window, "jwm-files-folder-menu").is_some(),
        "blank-area context menu is mapped",
    );
    assert!(mapped_menu(window, "jwm-files-row-menu").is_none());
    mapped_menu(window, "jwm-files-folder-menu").unwrap()
}

fn row_label(window: &gtk::Window, name: &str) -> gtk::Label {
    let mut label = None;
    until(
        || {
            let view = current_view(window);
            label = descendants(&view).into_iter().find_map(|widget| {
                let label = widget.downcast::<gtk::Label>().ok()?;
                let text = label.text();
                if (text != name && text.strip_prefix("▸ ") != Some(name))
                    || !crate::visible_in_file_view(label.upcast_ref(), &view)
                {
                    return None;
                }
                let bounds = label.compute_bounds(window)?;
                let x = f64::from(bounds.x() + bounds.width() / 2.0);
                let y = f64::from(bounds.y() + bounds.height() / 2.0);
                (window.pick(x, y, gtk::PickFlags::DEFAULT).as_ref() == Some(label.upcast_ref()))
                    .then_some(label)
            });
            label.is_some()
        },
        &format!("row {name} is visible in {:?}", window.title()),
    );
    label.unwrap()
}

fn row_menu(window: &gtk::Window, id: &str, name: &str) -> gtk::PopoverMenu {
    let label = row_label(window, name);
    let center = gtk::graphene::Point::new(
        label.allocated_width() as f32 / 2.0,
        label.allocated_height() as f32 / 2.0,
    );
    secondary_click(window, id, label.upcast_ref(), center);
    until(
        || mapped_menu(window, "jwm-files-row-menu").is_some(),
        &format!(
            "row context menu owns its click on {name} in {:?}",
            window.title()
        ),
    );
    assert!(mapped_menu(window, "jwm-files-folder-menu").is_none());
    mapped_menu(window, "jwm-files-row-menu").unwrap()
}

fn activate_menu_item(menu: &gtk::PopoverMenu, label: &str) {
    let mut item = descendants(menu.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let text = widget.downcast::<gtk::Label>().ok()?;
            (text.is_mapped() && text.text() == label).then(|| text.upcast::<gtk::Widget>())
        })
        .unwrap();
    while !item.is_focusable() {
        item = item
            .parent()
            .expect("menu label belongs to a focusable action");
    }
    assert!(item.grab_focus());
    context_key("Return");
}

fn navigate(window: &gtk::Window, path: &Path) {
    gtk::prelude::WidgetExt::activate_action(window, "win.location", None).unwrap();
    let address = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    address.set_text(&crate::native_path::path_text(path).0);
    address.emit_activate();
}

fn has_name(model: &FileRowModel, name: &OsStr) -> bool {
    (0..model.n_items()).any(|position| model.native_name_at(position).as_deref() == Some(name))
}

fn primary_stack(window: &gtk::Window) -> gtk::Widget {
    let mut widget = current_view(window);
    while !widget.is::<gtk::Stack>() {
        widget = widget.parent().expect("primary view belongs to a stack");
    }
    widget
}

fn primary_has_focus(window: &gtk::Window) -> bool {
    let stack = primary_stack(window);
    gtk::prelude::GtkWindowExt::focus(window)
        .is_some_and(|focus| focus == stack || focus.is_ancestor(&stack))
}

fn assert_no_primary_popup(window: &gtk::Window, context: &str) {
    let deadline = Instant::now() + Duration::from_millis(140);
    while Instant::now() < deadline {
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        assert!(
            mapped_menu(window, "jwm-files-row-menu").is_none(),
            "{context}"
        );
        assert!(
            mapped_menu(window, "jwm-files-folder-menu").is_none(),
            "{context}"
        );
        std::thread::sleep(Duration::from_millis(4));
    }
}

#[test]
#[ignore = "requires a private X11 display and xdotool; run in its own process"]
fn native_filled_folder_row_paste_keeps_selection_and_targets_current_directory() {
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let source = fixture.0.join("clipboard source");
    fs::DirBuilder::new().mode(0o700).create(&source).unwrap();
    for view in ["grid", "list"] {
        fs::write(
            source.join(format!("{view}-copy.txt")),
            b"original clipboard payload",
        )
        .unwrap();
        fs::write(
            source.join(format!("{view}-move.txt")),
            b"explicit cut payload",
        )
        .unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.FilledFolderPasteAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::CopyBuffer::default();
    crate::open_window(&app, &source, &fixture.0, &[], &buffer);
    let window = app.active_window().unwrap();
    let (selection, model) = primary(&window);
    until(|| window.is_mapped(), "filled-folder window mapped");
    let id = xdo(&[
        "search",
        "--onlyvisible",
        "--pid",
        &std::process::id().to_string(),
        "--name",
        "^JWM Files",
    ])
    .lines()
    .next()
    .unwrap()
    .to_owned();
    let rank = |name: &str| {
        (0..model.n_items())
            .find(|position| model.native_name_at(*position).as_deref() == Some(OsStr::new(name)))
            .unwrap()
    };
    let capture = |name: &str, key: &str| {
        let label = row_label(&window, name);
        pointer_click(
            &window,
            &id,
            label.upcast_ref(),
            gtk::graphene::Point::new(4.0, 4.0),
            "1",
        );
        until(
            || selection.is_selected(rank(name)) && primary_has_focus(&window),
            "source row selected by its primary click",
        );
        context_key(key);
        until(
            || copy_ui::clipboard_source_paths(&buffer) == [source.clone(), source.join(name)],
            "physical shortcut captured original source",
        );
    };
    let folder_menu = || {
        let view = current_view(&window);
        let position = rank("a-clicked-folder");
        view.activate_action("list.scroll-to-item", Some(&position.to_variant()))
            .unwrap();
        row_menu(&window, &id, "a-clicked-folder")
    };
    for grid in [false, true] {
        let destination = fixture
            .0
            .join(if grid { "filled grid" } else { "filled list" });
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&destination)
            .unwrap();
        fs::create_dir(destination.join("a-clicked-folder")).unwrap();
        fs::write(
            destination.join("b-selected.txt"),
            b"preserve selected file",
        )
        .unwrap();
        for index in 0..160 {
            fs::write(
                destination.join(format!("item-{index:03}.txt")),
                b"existing",
            )
            .unwrap();
        }
        let name = if grid {
            "grid-copy.txt"
        } else {
            "list-copy.txt"
        };
        if grid {
            navigate(&window, &source);
        }
        let title = crate::browser_title(source.as_os_str());
        until(
            || {
                window.title().as_deref() == Some(title.as_str())
                    && has_name(&model, OsStr::new(name))
            },
            "clipboard source committed",
        );
        capture(name, "ctrl+c");
        navigate(&window, &destination);
        let title = crate::browser_title(destination.as_os_str());
        until(
            || window.title().as_deref() == Some(title.as_str()) && model.n_items() == 162,
            "filled destination committed",
        );
        gtk::prelude::WidgetExt::activate_action(
            &window,
            if grid {
                "win.show-grid"
            } else {
                "win.show-list"
            },
            None,
        )
        .unwrap();
        until(
            || current_view(&window).is::<gtk::GridView>() == grid,
            "destination view mapped",
        );
        selection.select_item(rank("b-selected.txt"), true);
        let expected = selection.selection().copy();
        let menu = folder_menu();
        assert!(selection.selection().equals(&expected));
        assert_eq!(
            copy_ui::clipboard_source_paths(&buffer),
            [source.clone(), source.join(name)]
        );
        activate_menu_item(&menu, "粘贴到当前目录");
        until(
            || destination.join(name).is_file() && has_name(&model, OsStr::new(name)),
            "row-menu paste published into current directory",
        );
        assert!(!selection.is_selected(rank("a-clicked-folder")));
        assert_eq!(
            fs::read(destination.join(name)).unwrap(),
            b"original clipboard payload"
        );
        assert_eq!(
            fs::read(source.join(name)).unwrap(),
            b"original clipboard payload"
        );
        assert!(!destination.join("a-clicked-folder").join(name).exists());
        assert_eq!(
            fs::read(destination.join("b-selected.txt")).unwrap(),
            b"preserve selected file"
        );

        selection.select_item(rank("b-selected.txt"), true);
        let expected = selection.selection().copy();
        let menu = folder_menu();
        assert!(selection.selection().equals(&expected));
        activate_menu_item(&menu, "复制");
        until(
            || {
                copy_ui::clipboard_source_paths(&buffer)
                    == [destination.clone(), destination.join("a-clicked-folder")]
            },
            "item Copy applies the clicked row only on activation",
        );
        assert_eq!(selection.selection().size(), 1);
        assert!(selection.is_selected(rank("a-clicked-folder")));

        let moved = if grid {
            "grid-move.txt"
        } else {
            "list-move.txt"
        };
        navigate(&window, &source);
        let title = crate::browser_title(source.as_os_str());
        until(
            || {
                window.title().as_deref() == Some(title.as_str())
                    && has_name(&model, OsStr::new(moved))
            },
            "cut source committed",
        );
        capture(moved, "ctrl+x");
        navigate(&window, &destination);
        let title = crate::browser_title(destination.as_os_str());
        until(
            || window.title().as_deref() == Some(title.as_str()) && model.n_items() == 163,
            "filled move destination committed",
        );
        selection.select_item(rank("b-selected.txt"), true);
        let expected = selection.selection().copy();
        let menu = folder_menu();
        assert!(selection.selection().equals(&expected));
        activate_menu_item(&menu, "移动到当前目录");
        until(
            || {
                destination.join(moved).is_file()
                    && !source.join(moved).exists()
                    && has_name(&model, OsStr::new(moved))
            },
            "row-menu move kept its explicit cut intent",
        );
        assert!(!selection.is_selected(rank("a-clicked-folder")));
        assert_eq!(
            fs::read(destination.join(moved)).unwrap(),
            b"explicit cut payload"
        );
        assert!(!destination.join("a-clicked-folder").join(moved).exists());
    }
    window.close();
    println!(
        "GTK4 filled folder paste: list/grid right clicks kept selection and copied into the current directory"
    );
}

#[test]
#[ignore = "requires a private X11 display and xdotool"]
fn native_keyboard_context_uses_the_primary_selection_and_empty_folder() {
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let filled = fixture.0.join("keyboard source");
    let empty = fixture.0.join("keyboard empty");
    for path in [&filled, &empty] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    let raw = OsString::from_vec(b"raw-%\x80.txt".to_vec());
    let peer = OsStr::new("raw-%�.txt");
    fs::write(filled.join(&raw), b"raw selected payload").unwrap();
    fs::write(filled.join(peer), b"unselected replacement-character name").unwrap();
    fs::write(filled.join("second.txt"), b"second selected payload").unwrap();
    fs::create_dir(filled.join("folder")).unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.KeyboardContextAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::CopyBuffer::default();
    crate::open_window(&app, &filled, &fixture.0, &[], &buffer);
    let window = app.active_window().unwrap();
    let (selection, model) = primary(&window);
    until(
        || window.is_mapped() && model.n_items() == 4 && has_name(&model, &raw),
        "keyboard source snapshot committed",
    );
    let id = xdo(&[
        "search",
        "--onlyvisible",
        "--pid",
        &std::process::id().to_string(),
        "--name",
        "^JWM Files",
    ])
    .lines()
    .next()
    .unwrap()
    .to_owned();
    xdo(&["windowraise", &id]);
    xdo(&["windowfocus", "--sync", &id]);
    let rank = |name: &OsStr| {
        (0..model.n_items())
            .find(|position| model.native_name_at(*position).as_deref() == Some(name))
            .unwrap()
    };
    let toggle = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let toggle = widget.downcast::<gtk::ToggleButton>().ok()?;
            (toggle.label().as_deref() == Some("图标")).then_some(toggle)
        })
        .unwrap();
    for mode in 0..3 {
        if mode == 1 {
            gtk::prelude::WidgetExt::activate_action(&window, "win.listing-details", None).unwrap();
        } else if mode == 2 {
            toggle.set_active(true);
            until(
                || current_view(&window).is::<gtk::GridView>(),
                "keyboard grid view mapped",
            );
        }
        for (key, grouped) in [("Menu", false), ("shift+F10", true)] {
            assert!(current_view(&window).grab_focus());
            selection.select_item(rank(&raw), true);
            if grouped {
                selection.select_item(rank(OsStr::new("second.txt")), false);
            }
            let expected = selection.selection().copy();
            context_key(key);
            until(
                || mapped_menu(&window, "jwm-files-row-menu").is_some(),
                "physical primary keyboard context mapped",
            );
            assert!(mapped_menu(&window, "jwm-files-folder-menu").is_none());
            assert!(selection.selection().equals(&expected));
            let menu = mapped_menu(&window, "jwm-files-row-menu").unwrap();
            activate_menu_item(&menu, "复制");
            until(
                || {
                    mapped_menu(&window, "jwm-files-row-menu").is_none()
                        && primary_has_focus(&window)
                },
                "keyboard Copy returned primary focus",
            );
            let paths = copy_ui::clipboard_source_paths(&buffer);
            assert!(paths.contains(&filled.join(&raw)));
            assert!(!paths.contains(&filled.join(peer)));
            assert_eq!(paths.contains(&filled.join("second.txt")), grouped);
            assert!(selection.selection().equals(&expected));
            context_key(key);
            until(
                || mapped_menu(&window, "jwm-files-row-menu").is_some(),
                "keyboard popup reopened for Escape",
            );
            context_key("Escape");
            until(
                || {
                    mapped_menu(&window, "jwm-files-row-menu").is_none()
                        && primary_has_focus(&window)
                },
                "Escape restored primary focus",
            );
            assert!(selection.selection().equals(&expected));
        }
        for excluded in ["ctrl+Menu", "ctrl+shift+F10", "alt+Menu"] {
            context_key(excluded);
            assert_no_primary_popup(&window, &format!("mode {mode}, excluded {excluded}"));
            context_key("Escape");
            assert_no_primary_popup(
                &window,
                "excluded-key Escape fully dispatched before changing focus",
            );
        }
    }

    gtk::prelude::WidgetExt::activate_action(&window, "win.location", None).unwrap();
    let address = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    let before = address.text();
    assert!(address.grab_focus());
    context_key("Menu");
    assert_no_primary_popup(&window, "Menu while the address editor owns focus");
    context_key("Escape");
    assert_no_primary_popup(
        &window,
        "address Escape fully dispatched before opening search",
    );
    assert_eq!(address.text(), before);
    gtk::prelude::WidgetExt::activate_action(&window, "win.find-in-folder", None).unwrap();
    let search = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let entry = widget.downcast::<gtk::SearchEntry>().ok()?;
            (entry.widget_name() == "jwm-files-folder-find-input").then_some(entry)
        })
        .unwrap();
    until(|| search.is_mapped(), "search entry is mapped");
    search.set_text("editable query");
    assert!(search.grab_focus());
    context_key("shift+F10");
    assert_no_primary_popup(&window, "Shift+F10 while the search entry owns focus");
    context_key("Escape");
    assert_no_primary_popup(
        &window,
        "search Escape fully dispatched before changing focus",
    );
    assert_eq!(search.text(), "editable query");
    gtk::prelude::WidgetExt::activate_action(&window, "win.comparison-pane", None).unwrap();
    let mut comparison = None;
    until(
        || {
            comparison = descendants(window.upcast_ref())
                .into_iter()
                .find(|widget| widget.has_css_class(crate::comparison::FOCUS_CLASS));
            comparison.as_ref().is_some_and(|pane| pane.is_mapped())
        },
        "comparison pane mapped",
    );
    let refresh = descendants(comparison.as_ref().unwrap())
        .into_iter()
        .find_map(|widget| {
            let button = widget.downcast::<gtk::Button>().ok()?;
            (button.label().as_deref() == Some("刷新")).then_some(button)
        })
        .unwrap();
    assert!(refresh.grab_focus());
    assert!(crate::comparison::has_focus(&window));
    context_key("Menu");
    assert_no_primary_popup(&window, "Menu while comparison pane owns focus");
    context_key("Escape");
    assert_no_primary_popup(
        &window,
        "comparison Escape fully dispatched before closing pane",
    );
    gtk::prelude::WidgetExt::activate_action(&window, "win.comparison-pane", None).unwrap();

    navigate(&window, &empty);
    let empty_title = crate::browser_title(empty.as_os_str());
    until(
        || window.title().as_deref() == Some(empty_title.as_str()) && model.n_items() == 0,
        "empty keyboard directory committed",
    );
    for grid in [true, false] {
        toggle.set_active(grid);
        until(
            || current_view(&window).is::<gtk::GridView>() == grid,
            "empty primary mode mapped",
        );
        for key in ["Menu", "shift+F10"] {
            let stack = primary_stack(&window);
            assert!(stack.grab_focus());
            assert!(selection.selection().is_empty());
            context_key(key);
            until(
                || mapped_menu(&window, "jwm-files-folder-menu").is_some(),
                "empty stack keyboard context mapped",
            );
            assert!(mapped_menu(&window, "jwm-files-row-menu").is_none());
            assert!(selection.selection().is_empty());
            context_key("Escape");
            until(
                || {
                    mapped_menu(&window, "jwm-files-folder-menu").is_none()
                        && primary_has_focus(&window)
                },
                "empty Escape restored primary focus",
            );
        }
    }
    assert!(primary_stack(&window).grab_focus());
    context_key("Menu");
    until(
        || mapped_menu(&window, "jwm-files-folder-menu").is_some(),
        "keyboard folder menu ready for Paste",
    );
    activate_menu_item(
        &mapped_menu(&window, "jwm-files-folder-menu").unwrap(),
        "粘贴",
    );
    until(
        || model.n_items() == 2 && empty.join(&raw).is_file() && empty.join("second.txt").is_file(),
        "keyboard Paste copied exact selected native group",
    );
    assert_eq!(fs::read(empty.join(&raw)).unwrap(), b"raw selected payload");
    assert_eq!(
        fs::read(empty.join("second.txt")).unwrap(),
        b"second selected payload"
    );
    assert!(!empty.join(peer).exists());
    window.close();
    println!(
        "GTK4 keyboard context: Menu/Shift+F10 kept exact list/grid selections and empty-stack actions while text and comparison stayed native"
    );
}

#[test]
#[ignore = "requires a private X11 display and xdotool"]
fn native_grid_cell_gutters_open_folder_actions_without_changing_selection() {
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let directory = fixture.0.join("icon gutters");
    fs::create_dir(&directory).unwrap();
    fs::create_dir(directory.join("child folder")).unwrap();
    for name in ["alpha.txt", "beta.txt"] {
        fs::write(directory.join(name), name).unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.GridGutterContextAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &directory,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let (selection, model) = primary(&window);
    until(
        || window.is_mapped() && model.n_items() == 3,
        "gutter fixture committed",
    );
    gtk::prelude::WidgetExt::activate_action(&window, "win.show-grid", None).unwrap();
    until(
        || current_view(&window).is::<gtk::GridView>(),
        "gutter icon view mapped",
    );
    let grid = current_view(&window).downcast::<gtk::GridView>().unwrap();
    grid.set_max_columns(3);
    grid.set_min_columns(3);
    until(
        || {
            descendants(grid.upcast_ref()).into_iter().any(|tile| {
                if !tile.has_css_class("jwm-file-tile") || !tile.is_mapped() {
                    return false;
                }
                let Some(content) = tile.compute_bounds(&grid) else {
                    return false;
                };
                tile.parent()
                    .and_then(|cell| cell.compute_bounds(&grid))
                    .is_some_and(|slot| slot.width() - content.width() >= 16.0)
            })
        },
        "three-column grid allocated compact tiles with inner gutters",
    );
    let id = xdo(&[
        "search",
        "--onlyvisible",
        "--pid",
        &std::process::id().to_string(),
        "--name",
        "^JWM Files",
    ])
    .lines()
    .next()
    .unwrap()
    .to_owned();
    selection.select_all();
    let expected = selection.selection().copy();
    let gutter = |left: bool| {
        let tile = row_label(&window, "alpha.txt").parent().unwrap();
        assert!(tile.has_css_class("jwm-file-tile"));
        let cell = tile.parent().unwrap();
        let content = tile.compute_bounds(&grid).unwrap();
        let slot = cell.compute_bounds(&grid).unwrap();
        let (start, end) = if left {
            (slot.x(), content.x())
        } else {
            (content.x() + content.width(), slot.x() + slot.width())
        };
        assert!(end - start >= 4.0, "fixture needs space inside the cell");
        let point =
            gtk::graphene::Point::new((start + end) / 2.0, content.y() + content.height() / 2.0);
        assert_eq!(
            grid.pick(point.x() as f64, point.y() as f64, gtk::PickFlags::DEFAULT),
            Some(cell),
            "the right click must hit GTK's cell outside the file content"
        );
        point
    };
    let open_gutter = |left| {
        secondary_click(&window, &id, grid.upcast_ref(), gutter(left));
        until(
            || mapped_menu(&window, "jwm-files-folder-menu").is_some(),
            "icon gutter opened the folder menu",
        );
        assert!(mapped_menu(&window, "jwm-files-row-menu").is_none());
        assert!(selection.selection().equals(&expected));
        mapped_menu(&window, "jwm-files-folder-menu").unwrap()
    };
    for left in [true, false] {
        open_gutter(left);
        context_key("Escape");
        until(
            || {
                mapped_menu(&window, "jwm-files-folder-menu").is_none()
                    && primary_has_focus(&window)
            },
            "gutter menu Escape restored primary focus",
        );
        assert!(selection.selection().equals(&expected));
        context_key("shift+F10");
        until(
            || mapped_menu(&window, "jwm-files-row-menu").is_some(),
            "keyboard context still follows the preserved file selection",
        );
        context_key("Escape");
        until(
            || mapped_menu(&window, "jwm-files-row-menu").is_none() && primary_has_focus(&window),
            "selection context closed before the next gutter click",
        );
    }
    row_menu(&window, &id, "alpha.txt");
    context_key("Escape");
    until(
        || mapped_menu(&window, "jwm-files-row-menu").is_none(),
        "the file itself still owns its pointer menu",
    );
    assert!(selection.selection().equals(&expected));
    activate_menu_item(&open_gutter(false), "新建文件夹");
    let dialog = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .find_map(|widget| {
                let dialog = widget.downcast::<gtk::Dialog>().ok()?;
                (dialog.is_mapped()
                    && dialog.title().as_deref() == Some("JWM Files · New Folder")
                    && dialog.transient_for().as_ref() == Some(&window))
                .then_some(dialog)
            })
    };
    until(|| dialog().is_some(), "gutter New Folder editor opened");
    let dialog = dialog().unwrap();
    let entry = descendants(dialog.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    entry.set_text("created from icon gutter");
    dialog.response(gtk::ResponseType::Accept);
    until(
        || has_name(&model, OsStr::new("created from icon gutter")),
        "gutter action created a folder in the displayed directory",
    );
    assert!(directory.join("created from icon gutter").is_dir());
    assert!(
        !directory
            .join("child folder")
            .join("created from icon gutter")
            .exists()
    );
    window.close();
}

#[test]
#[ignore = "requires a private X11 display and xdotool"]
fn native_empty_folder_reveals_hidden_items_and_creates_a_folder() {
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let directory = fixture.0.join("browse");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join(".notes"), b"private").unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.EmptyFolderAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &directory,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let (_, model) = primary(&window);
    let panel = descendants(window.upcast_ref())
        .into_iter()
        .find(|widget| widget.widget_name() == "jwm-files-empty-folder")
        .unwrap();
    let title = descendants(&panel)
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Label>().ok())
        .unwrap();
    let button = |label: &str| {
        descendants(&panel)
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
            .find(|button| button.label().as_deref() == Some(label))
            .unwrap()
    };
    until(
        || panel.is_mapped() && title.text() == "没有可见项目",
        "hidden-only listing",
    );

    let id = xdo(&[
        "search",
        "--onlyvisible",
        "--pid",
        &std::process::id().to_string(),
        "--name",
        "^JWM Files",
    ]);
    secondary_click(
        &window,
        id.trim(),
        title.upcast_ref(),
        gtk::graphene::Point::new(3.0, 3.0),
    );
    until(
        || mapped_menu(&window, "jwm-files-folder-menu").is_some(),
        "folder menu over empty panel",
    );
    mapped_menu(&window, "jwm-files-folder-menu")
        .unwrap()
        .popdown();
    gtk::prelude::WidgetExt::activate_action(&window, "win.show-grid", None).unwrap();
    until(
        || current_view(&window).is::<gtk::GridView>() && panel.is_mapped(),
        "grid empty state",
    );
    button("显示隐藏项").emit_clicked();
    until(
        || !panel.is_mapped() && has_name(&model, OsStr::new(".notes")),
        "revealed hidden file",
    );
    fs::remove_file(directory.join(".notes")).unwrap();
    gtk::prelude::WidgetExt::activate_action(&window, "win.refresh", None).unwrap();
    until(
        || panel.is_mapped() && title.text() == "此文件夹为空",
        "confirmed empty directory",
    );
    assert!(!button("显示隐藏项").is_mapped());
    button("新建文件夹").emit_clicked();
    let dialog = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .find_map(|widget| {
                let dialog = widget.downcast::<gtk::Dialog>().ok()?;
                (dialog.is_mapped() && dialog.title().as_deref() == Some("JWM Files · New Folder"))
                    .then_some(dialog)
            })
    };
    until(|| dialog().is_some(), "new folder dialog from empty pane");
    let dialog = dialog().unwrap();
    let name = descendants(dialog.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    name.set_text("第一项");
    dialog.response(gtk::ResponseType::Accept);
    until(
        || !panel.is_mapped() && has_name(&model, OsStr::new("第一项")),
        "first item replaces the empty state",
    );
    assert!(directory.join("第一项").is_dir());
    window.close();
}

#[test]
#[ignore = "requires a private X11 display and xdotool"]
fn native_blank_folder_menu_preserves_selection_and_dispatches_exact_actions() {
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let source = fixture.0.join("source");
    let destination = fixture.0.join("empty list");
    let other = fixture.0.join("empty grid");
    for path in [&source, &destination, &other] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    let raw = OsString::from_vec(b"copied-%\x80.txt".to_vec());
    let peer = OsStr::new("copied-%�.txt");
    fs::write(source.join(&raw), b"exact native clipboard source").unwrap();
    fs::write(source.join(peer), b"unselected lookalike").unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.FolderContextAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::CopyBuffer::default();
    crate::open_window(&app, &source, &fixture.0, &[], &buffer);
    let from = app.active_window().unwrap();
    let (source_selection, source_model) = primary(&from);
    until(
        || from.is_mapped() && has_name(&source_model, &raw),
        "source snapshot committed",
    );
    let position = (0..source_model.n_items())
        .find(|position| source_model.native_name_at(*position).as_deref() == Some(raw.as_os_str()))
        .unwrap();
    source_selection.select_item(position, true);
    current_view(&from).grab_focus();
    gtk::prelude::WidgetExt::activate_action(&from, "win.copy-file", None).unwrap();
    assert!(!copy_ui::clipboard_source_paths(&buffer).is_empty());

    crate::open_window(&app, &destination, &fixture.0, &[], &buffer);
    let window = app
        .windows()
        .into_iter()
        .find(|window| window != &from)
        .unwrap();
    let (selection, model) = primary(&window);
    let destination_title = crate::browser_title(destination.as_os_str());
    until(
        || {
            window.is_mapped()
                && window.title().as_deref() == Some(destination_title.as_str())
                && model.n_items() == 0
        },
        "empty list committed",
    );
    let id = xdo(&[
        "search",
        "--onlyvisible",
        "--pid",
        &std::process::id().to_string(),
        "--name",
        "^JWM Files",
    ])
    .lines()
    .find(|id| xdo(&["getwindowname", id]).trim_end() == destination_title)
    .unwrap()
    .to_owned();
    let menu = blank_menu(&window, &id);
    activate_menu_item(&menu, "粘贴");
    until(
        || has_name(&model, &raw) && destination.join(&raw).is_file(),
        "blank-list paste committed its exact native source",
    );
    assert_eq!(
        fs::read(destination.join(&raw)).unwrap(),
        b"exact native clipboard source"
    );
    assert!(!destination.join(peer).exists());
    let shown = crate::trash_ui::display_path(&raw);
    row_menu(&window, &id, &shown).popdown();
    until(
        || mapped_menu(&window, "jwm-files-row-menu").is_none(),
        "row popup closed",
    );

    let menu = blank_menu(&window, &id);
    assert!(menu.activate_action("folder.new-folder", None).is_ok());
    let dialog = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .find_map(|widget| {
                let dialog = widget.downcast::<gtk::Dialog>().ok()?;
                (dialog.is_mapped()
                    && dialog.title().as_deref() == Some("JWM Files · New Folder")
                    && dialog.transient_for().as_ref() == Some(&window))
                .then_some(dialog)
            })
    };
    until(|| dialog().is_some(), "blank-area New Folder dialog opened");
    let dialog_window = dialog().unwrap();
    let entry = descendants(dialog_window.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    entry.set_text("created from blank area");
    dialog_window.response(gtk::ResponseType::Accept);
    until(
        || {
            has_name(&model, OsStr::new("created from blank area"))
                && destination.join("created from blank area").is_dir()
        },
        "New Folder created only in its observed directory",
    );
    let before = model.item(0).unwrap();
    let menu = blank_menu(&window, &id);
    assert!(menu.activate_action("folder.refresh", None).is_ok());
    until(
        || model.n_items() == 2 && model.item(0).as_ref() != Some(&before),
        "blank-area Refresh replaced the snapshot",
    );

    selection.select_all();
    let group = selection.selection().copy();
    let menu = blank_menu(&window, &id);
    assert!(selection.selection().equals(&group));
    menu.popdown();
    let toggle = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let toggle = widget.downcast::<gtk::ToggleButton>().ok()?;
            (toggle.label().as_deref() == Some("图标")).then_some(toggle)
        })
        .unwrap();
    toggle.set_active(true);
    until(
        || current_view(&window).is::<gtk::GridView>(),
        "grid view mapped",
    );
    selection.select_all();
    let group = selection.selection().copy();
    let stale = blank_menu(&window, &id);
    assert!(selection.selection().equals(&group));
    stale.popdown();
    row_menu(&window, &id, &shown).popdown();
    until(
        || mapped_menu(&window, "jwm-files-row-menu").is_none(),
        "row popup closed",
    );
    let stale = blank_menu(&window, &id);
    navigate(&window, &other);
    let _ = stale.activate_action("folder.new-folder", None);
    let other_title = crate::browser_title(other.as_os_str());
    until(
        || window.title().as_deref() == Some(other_title.as_str()) && model.n_items() == 0,
        "navigation committed another empty grid directory",
    );
    assert!(
        dialog().is_none(),
        "an old directory popup cannot create a dialog for the new directory"
    );
    let operation_status = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let label = widget.downcast::<gtk::Label>().ok()?;
            (label.widget_name() == "jwm-files-operation-status").then_some(label)
        })
        .unwrap();
    let previous_status = operation_status.text();
    let _ = stale.activate_action("folder.paste-file", None);
    let settle = Instant::now() + Duration::from_millis(350);
    while Instant::now() < settle {
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        assert_eq!(fs::read_dir(&other).unwrap().count(), 0);
        assert_eq!(
            operation_status.text(),
            previous_status,
            "stale paste must not enqueue a transfer"
        );
        std::thread::sleep(Duration::from_millis(4));
    }
    let menu = blank_menu(&window, &id);
    assert!(menu.activate_action("folder.paste-file", None).is_ok());
    until(
        || has_name(&model, &raw) && other.join(&raw).is_file(),
        "blank-grid paste committed the exact native file",
    );
    assert_eq!(
        fs::read(other.join(&raw)).unwrap(),
        b"exact native clipboard source"
    );
    assert!(!other.join(peer).exists());
    assert_eq!(
        fs::read(source.join(&raw)).unwrap(),
        b"exact native clipboard source"
    );
    from.close();
    window.close();
    println!(
        "GTK4 folder context: empty list/grid paste, group preservation, exact actions and stale-popup rejection passed"
    );
}
