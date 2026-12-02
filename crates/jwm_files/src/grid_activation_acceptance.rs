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
