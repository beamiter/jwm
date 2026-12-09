//! Native acceptance for deferring the primary grid's row factory.
use crate::{copy_ui, row_model::FileRowModel, selection::PrimarySelectionExt, view_preferences};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    cell::Cell,
    ffi::OsStr,
    fs,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn descendants(root: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut widgets = vec![root.clone()];
    let mut child = root.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        widgets.extend(descendants(&widget));
    }
    widgets
}
fn until(mut ready: impl FnMut() -> bool, reason: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "deferred grid timed out: {reason}"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}
struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn named_row(rows: &FileRowModel, name: &str) -> u32 {
    (0..rows.n_items())
        .find(|row| rows.native_name_at(*row).as_deref() == Some(OsStr::new(name)))
        .expect("committed native row")
}
fn selected_name(
    selection: &gtk::MultiSelection,
    rows: &FileRowModel,
) -> Option<std::ffi::OsString> {
    rows.native_name_at(selection.selected())
}
fn assert_shared(
    list: &gtk::ListView,
    grid: &gtk::GridView,
    selection: &gtk::MultiSelection,
    rows: &FileRowModel,
) {
    assert_eq!(
        list.model().as_ref(),
        Some(selection.upcast_ref::<gtk::SelectionModel>())
    );
    assert_eq!(
        grid.model().as_ref(),
        Some(selection.upcast_ref::<gtk::SelectionModel>())
    );
    assert_eq!(
        selection.model().as_ref(),
        Some(rows.upcast_ref::<gio::ListModel>())
    );
}
fn painted_label(grid: &gtk::GridView, name: &str) -> bool {
    descendants(grid.upcast_ref()).into_iter().any(|widget| {
        widget
            .downcast::<gtk::Label>()
            .is_ok_and(|label| label.is_mapped() && label.text().as_str() == name)
    })
}
fn at(window: &gtk::ApplicationWindow, path: &Path, rows: &FileRowModel, count: u32) -> bool {
    window.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str())
        && rows.n_items() == count
}

#[test]
#[ignore = "requires a private X11 or native Wayland display; run in its own process"]
fn native_primary_grid_factory_is_deferred_and_activation_keeps_shared_state() {
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "jwm-grid-activation-{}-{nonce}",
        std::process::id()
    )));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let home = fixture.0.join("home");
    let state = fixture.0.join("state");
    let source = home.join("source");
    let child = source.join("child");
    fs::create_dir_all(&child).unwrap();
    fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
    fs::write(source.join("alpha.txt"), b"alpha").unwrap();
    fs::write(source.join("beta.txt"), b"beta").unwrap();
    fs::write(child.join("inside.txt"), b"inside").unwrap();
    view_preferences::initialize_for_test(Some(home.clone()), Some(state));
    until(view_preferences::is_idle, "private list preference loaded");
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.GridActivationAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(&app, &source, &home, &[], &copy_ui::CopyBuffer::default());
    assert_eq!(app.windows().len(), 1);
    let window = app
        .windows()
        .into_iter()
        .next()
        .unwrap()
        .downcast::<gtk::ApplicationWindow>()
        .unwrap();
    let widgets = descendants(window.upcast_ref());
    let list = widgets
        .iter()
        .find(|widget| widget.widget_name() == "jwm-files-list")
        .unwrap()
        .clone()
        .downcast::<gtk::ListView>()
        .unwrap();
    let grid = widgets
        .iter()
        .find(|widget| widget.widget_name() == "jwm-files-grid")
        .unwrap()
        .clone()
        .downcast::<gtk::GridView>()
        .unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let rows = selection.model().and_downcast::<FileRowModel>().unwrap();
    until(
        || at(&window, &source, &rows, 3) && list.is_mapped(),
        "real initial list committed",
    );
    assert_shared(&list, &grid, &selection, &rows);
    assert!(
        grid.factory().is_none(),
        "hidden grid eagerly installed its row factory"
    );
    assert!(!grid.is_mapped());
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    let thumbnails = window
        .lookup_action("grid-thumbnails")
        .expect("thumbnail action exists before grid activation");
    let enabled = || {
        thumbnails
            .state()
            .and_then(|state| state.get::<bool>())
            .unwrap()
    };
    assert!(enabled());
    action("win.grid-thumbnails");
    assert!(!enabled());
    assert!(
        grid.factory().is_none(),
        "thumbnail preference constructed hidden rows"
    );
    selection.set_selected(named_row(&rows, "alpha.txt"));
    let factory_changes = Rc::new(Cell::new(0));
    let changed = grid.connect_notify_local(Some("factory"), {
        let count = factory_changes.clone();
        move |_, _| count.set(count.get() + 1)
    });
    action("win.show-grid");
    until(
        || {
            grid.is_mapped()
                && grid.factory().is_some()
                && painted_label(&grid, "alpha.txt")
                && painted_label(&grid, "child")
        },
        "first grid toggle attached real row widgets",
    );
    let factory = grid.factory().unwrap();
    assert_eq!(factory_changes.get(), 1);
    assert_shared(&list, &grid, &selection, &rows);
    assert_eq!(
        selected_name(&selection, &rows).as_deref(),
        Some(OsStr::new("alpha.txt"))
    );
    assert_eq!(
        window.lookup_action("grid-thumbnails").as_ref(),
        Some(&thumbnails)
    );
    assert!(
        !enabled(),
        "deferred activation reset the thumbnail preference"
    );
    action("win.grid-thumbnails");
    assert!(
        enabled(),
        "one thumbnail action did not cause exactly one effective toggle"
    );
    action("win.show-list");
    until(|| list.is_mapped(), "list restored");
    action("win.grid-thumbnails");
    assert!(!enabled());
    for _ in 0..3 {
        action("win.show-grid");
        until(
            || grid.is_mapped() && painted_label(&grid, "beta.txt"),
            "repeated grid activation",
        );
        assert_eq!(grid.factory().as_ref(), Some(&factory));
        assert_shared(&list, &grid, &selection, &rows);
        assert_eq!(
            selected_name(&selection, &rows).as_deref(),
            Some(OsStr::new("alpha.txt"))
        );
        action("win.show-list");
        until(|| list.is_mapped(), "repeated list activation");
    }
    assert_eq!(factory_changes.get(), 1);
    assert_eq!(
        window.lookup_action("grid-thumbnails").as_ref(),
        Some(&thumbnails)
    );
    assert!(!enabled());

    // A real watched-directory rescan must update both views without replacing
    // their shared selection/model or reinstalling the grid factory.
    fs::write(source.join("gamma.txt"), b"gamma").unwrap();
    until(
        || {
            at(&window, &source, &rows, 4)
                && selected_name(&selection, &rows).as_deref() == Some(OsStr::new("alpha.txt"))
        },
        "watch refresh preserved the selected native entry",
    );
    assert_shared(&list, &grid, &selection, &rows);
    selection.set_selected(named_row(&rows, "gamma.txt"));
    action("win.show-grid");
    until(
        || grid.is_mapped() && painted_label(&grid, "gamma.txt"),
        "refreshed grid shows the new actual row",
    );
    assert_eq!(
        selected_name(&selection, &rows).as_deref(),
        Some(OsStr::new("gamma.txt"))
    );
    assert_eq!(grid.factory().as_ref(), Some(&factory));
    assert_eq!(factory_changes.get(), 1);
    assert!(!window.lookup_action("back").unwrap().is_enabled());
    selection.set_selected(named_row(&rows, "child"));
    grid.emit_by_name::<()>("activate", &[&selection.selected()]);
    until(
        || at(&window, &child, &rows, 1) && painted_label(&grid, "inside.txt"),
        "one grid activation opened the real child",
    );
    assert_eq!(app.windows().len(), 1);
    assert_shared(&list, &grid, &selection, &rows);
    assert!(window.lookup_action("back").unwrap().is_enabled());
    action("win.back");
    until(
        || at(&window, &source, &rows, 4) && painted_label(&grid, "gamma.txt"),
        "one Back restored the parent listing",
    );
    assert!(
        !window.lookup_action("back").unwrap().is_enabled(),
        "grid activation duplicated navigation history"
    );
    assert_shared(&list, &grid, &selection, &rows);
    assert_eq!(grid.factory().as_ref(), Some(&factory));
    assert_eq!(factory_changes.get(), 1);
    assert_eq!(
        window.lookup_action("grid-thumbnails").as_ref(),
        Some(&thumbnails)
    );
    assert!(!enabled());
    grid.disconnect(changed);
    until(view_preferences::is_idle, "explicit preferences saved");
    window.close();
    until(|| !window.is_visible(), "test window closed");
    println!(
        "GTK deferred primary grid: initial list factory absent; first toggle realized native rows; shared model/selection survived switches and watch scan; thumbnail action retained; one activation/Back history step"
    );
}

#[test]
#[ignore = "requires controlled X11 or nested native Wayland input"]
fn native_grid_ctrl_wheel_changes_icons_without_hijacking_normal_scroll() {
    use crate::bench_ui::wheel_probe::{native_target, xdotool};

    let display = std::env::var("JWM_FILES_GRID_WHEEL_PRIVATE_DISPLAY").unwrap();
    assert!(
        display
            .strip_prefix(':')
            .is_some_and(|id| id.parse::<u32>().is_ok())
    );
    let nested = std::env::var_os("JWM_FILE_WHEEL_PARENT_WINDOW").is_some();
    if nested {
        assert!(std::env::var_os("DISPLAY").is_none());
        assert!(std::env::var_os("WAYLAND_DISPLAY").is_some());
    } else {
        assert_eq!(std::env::var("DISPLAY").as_deref(), Ok(display.as_str()));
    }
    gtk::init().unwrap();
    assert_eq!(
        gtk::gdk::Display::default().unwrap().type_().name(),
        if nested {
            "GdkWaylandDisplay"
        } else {
            "GdkX11Display"
        }
    );
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(
        std::env::temp_dir().join(format!("jwm-grid-wheel-{}-{nonce}", std::process::id())),
    );
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let source = fixture.0.join("directory");
    let state = fixture.0.join("state");
    fs::create_dir(&source).unwrap();
    fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
    for i in 0..180 {
        fs::write(source.join(format!("row-{i:03}.txt")), b"sample").unwrap();
    }
    view_preferences::initialize_for_test(Some(fixture.0.clone()), Some(state));
    until(
        view_preferences::is_idle,
        "private wheel preferences loaded",
    );
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.GridWheelAcceptance")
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
    let window = app
        .active_window()
        .unwrap()
        .downcast::<gtk::ApplicationWindow>()
        .unwrap();
    let find = |name: &str| {
        descendants(window.upcast_ref())
            .into_iter()
            .find(|widget| widget.widget_name() == name)
            .unwrap()
    };
    let grid = find("jwm-files-grid").downcast::<gtk::GridView>().unwrap();
    let list = find("jwm-files-list").downcast::<gtk::ListView>().unwrap();
    let zoom = find("jwm-files-zoom-reset")
        .downcast::<gtk::Button>()
        .unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let rows = selection.model().and_downcast::<FileRowModel>().unwrap();
    let wheel = |args: &[&str]| xdotool(&display, args);
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    until(
        || at(&window, &source, &rows, 180) && list.is_mapped(),
        "wheel fixture mapped",
    );
    until(
        || window.is_active() || !nested,
        "owned native Wayland focus",
    );
    let (id, left, top) = native_target(window.upcast_ref(), &display, nested);
    wheel(&["windowfocus", "--sync", &id]);
    until(
        || window.is_active(),
        "Files window active after host focus",
    );
    let point_to = |view: &gtk::Widget| {
        let hover = nested.then(gtk::EventControllerMotion::new);
        let point = if let Some(hover) = &hover {
            view.add_controller(hover.clone());
            wheel(&["mousemove", "--window", &id, "1", "1"]);
            let start = Instant::now();
            until(
                || start.elapsed() >= Duration::from_millis(100),
                "host pointer moved to known position",
            );
            gtk::graphene::Point::new(view.width() as f32 * 0.65, 110.0)
        } else {
            gtk::graphene::Point::new(35.0, 40.0)
        };
        let p = view.compute_point(&window, &point).unwrap();
        let x = p.x().round() as i32;
        let y = p.y().round() as i32;
        assert!((0..window.width()).contains(&x) && (0..window.height()).contains(&y));
        wheel(&[
            "mousemove",
            "--window",
            &id,
            &(left + x).to_string(),
            &(top + y).to_string(),
        ]);
        if let Some(hover) = hover {
            until(
                || hover.contains_pointer(),
                "GTK saw the pointer over the exact view",
            );
            view.remove_controller(&hover);
        }
    };
    let scroller = |view: &gtk::Widget| {
        view.ancestor(gtk::ScrolledWindow::static_type())
            .and_downcast::<gtk::ScrolledWindow>()
            .unwrap()
    };
    let has_tile_size = |pixels: i32| {
        descendants(grid.upcast_ref()).into_iter().any(|widget| {
            widget
                .downcast::<gtk::Box>()
                .ok()
                .filter(|tile| tile.has_css_class("jwm-file-tile") && tile.is_mapped())
                .and_then(|tile| tile.first_child().and_downcast::<gtk::Image>())
                .is_some_and(|image| image.pixel_size() == pixels)
        })
    };
    let ctrl = |button| {
        wheel(&[
            "keydown",
            "Control_L",
            "click",
            button,
            "keyup",
            "Control_L",
        ]);
    };
    let settle = || {
        let start = Instant::now();
        until(
            || start.elapsed() >= Duration::from_millis(350),
            "native scroll settled",
        );
    };

    selection.set_selected(named_row(&rows, "row-000.txt"));
    action("win.show-grid");
    let vertical = scroller(grid.upcast_ref()).vadjustment();
    until(
        || grid.is_mapped() && has_tile_size(40) && vertical.upper() > vertical.page_size(),
        "the icon grid has its normal icon size and can scroll",
    );
    point_to(grid.upcast_ref());
    ctrl("4");
    until(
        || zoom.label().as_deref() == Some("150%") && has_tile_size(56),
        "Ctrl+wheel up enlarges the actual tile icon",
    );
    ctrl("4");
    until(
        || zoom.label().as_deref() == Some("200%") && has_tile_size(72),
        "Ctrl+wheel up reaches the fourth zoom level",
    );
    ctrl("4");
    settle();
    assert_eq!(zoom.label().as_deref(), Some("200%"));
    assert!(has_tile_size(72));
    ctrl("5");
    until(
        || zoom.label().as_deref() == Some("150%") && has_tile_size(56),
        "Ctrl+wheel down returns to the third zoom level",
    );
    ctrl("5");
    until(|| has_tile_size(40), "Ctrl+wheel down returns to normal");
    ctrl("5");
    until(
        || zoom.label().as_deref() == Some("75%") && has_tile_size(32),
        "Ctrl+wheel down shrinks the actual tile icon",
    );
    vertical.set_value(0.0);
    ctrl("5");
    settle();
    assert!(vertical.value().abs() < f64::EPSILON);
    assert_eq!(zoom.label().as_deref(), Some("75%"));
    wheel(&["click", "5"]);
    until(
        || vertical.value() > 0.0,
        "plain wheel still scrolls the grid",
    );
    assert_eq!(zoom.label().as_deref(), Some("75%"));
    assert_eq!(
        selected_name(&selection, &rows).as_deref(),
        Some(OsStr::new("row-000.txt"))
    );

    action("win.show-list");
    until(|| list.is_mapped(), "list mode mapped again");
    point_to(list.upcast_ref());
    ctrl("4");
    settle();
    assert_eq!(zoom.label().as_deref(), Some("75%"));
    action("win.zoom-reset");
    assert_eq!(zoom.label().as_deref(), Some("100%"));
    window.close();
    let backend = if nested { "JWM Wayland" } else { "X11" };
    println!(
        "Native {backend} grid wheel: 75/100/150/200%, exact selection, bounds, normal scroll and list isolation verified"
    );
}
