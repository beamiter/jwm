//! Pointer regression for grid context authority across a watched model replacement.
use crate::{copy_ui, row_model::FileRowModel, view_preferences};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    ffi::OsStr,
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
fn descendants(root: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut found = vec![root.clone()];
    let mut child = root.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        found.extend(descendants(&widget));
    }
    found
}
fn until(mut ready: impl FnMut() -> bool, reason: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "grid row context timed out: {reason}"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}
fn xdo(args: &[&str]) -> String {
    let output = Command::new("xdotool").args(args).output().unwrap();
    assert!(
        output.status.success(),
        "xdotool {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}
fn menu(window: &gtk::ApplicationWindow) -> Option<gtk::PopoverMenu> {
    descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let popup = widget.downcast::<gtk::PopoverMenu>().ok()?;
            (popup.widget_name() == "jwm-files-row-menu" && popup.is_mapped()).then_some(popup)
        })
}
fn click_row(window: &gtk::ApplicationWindow, id: &str, name: &str) -> gtk::PopoverMenu {
    let find = || {
        descendants(window.upcast_ref())
            .into_iter()
            .find_map(|widget| {
                let label = widget.downcast::<gtk::Label>().ok()?;
                (label.is_mapped()
                    && label.text() == name
                    && label.allocated_width() > 8
                    && label.allocated_height() > 8)
                    .then_some(label)
            })
    };
    until(|| find().is_some(), "current grid label mapped");
    let point = find()
        .unwrap()
        .compute_point(window, &gtk::graphene::Point::new(4.0, 4.0))
        .unwrap();
    xdo(&["windowfocus", "--sync", id]);
    xdo(&[
        "mousemove",
        "--window",
        id,
        &(point.x().round() as i32).to_string(),
        &(point.y().round() as i32).to_string(),
    ]);
    xdo(&["click", "3"]);
    until(|| menu(window).is_some(), "pointer opens row menu");
    menu(window).unwrap()
}
fn names(rows: &FileRowModel, expected: &[&str]) -> bool {
    rows.n_items() == expected.len() as u32
        && expected.iter().enumerate().all(|(index, name)| {
            rows.native_name_at(index as u32).as_deref() == Some(OsStr::new(name))
        })
}

#[test]
#[ignore = "requires a private X11 display and xdotool; run in its own process"]
fn native_grid_pointer_rejects_watched_stale_anchor_and_rebinds_exact_row() {
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "jwm-grid-row-context-{}-{nonce}",
        std::process::id()
    )));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let home = fixture.0.join("home");
    let state = fixture.0.join("state");
    let source = home.join("source");
    fs::create_dir_all(source.join("m-current")).unwrap();
    fs::create_dir(source.join("z-old")).unwrap();
    fs::write(source.join("m-current/current-marker"), b"current").unwrap();
    fs::write(source.join("z-old/old-marker"), b"old").unwrap();
    fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
    view_preferences::initialize_for_test(Some(home.clone()), Some(state));
    until(view_preferences::is_idle, "private preferences loaded");
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.GridRowContextAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(&app, &source, &home, &[], &copy_ui::CopyBuffer::default());
    let window = app
        .windows()
        .into_iter()
        .next()
        .unwrap()
        .downcast::<gtk::ApplicationWindow>()
        .unwrap();
    let grid = descendants(window.upcast_ref())
        .into_iter()
        .find(|widget| widget.widget_name() == "jwm-files-grid")
        .unwrap()
        .downcast::<gtk::GridView>()
        .unwrap();
    let selection = grid.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let rows = selection.model().and_downcast::<FileRowModel>().unwrap();
    until(
        || names(&rows, &["m-current", "z-old"]),
        "initial committed rows",
    );
    gtk::prelude::WidgetExt::activate_action(&window, "win.show-grid", None).unwrap();
    until(
        || grid.is_mapped() && grid.factory().is_some(),
        "primary grid activated",
    );
    let ids = xdo(&[
        "search",
        "--onlyvisible",
        "--pid",
        &std::process::id().to_string(),
        "--name",
        "^JWM Files · ",
    ]);
    let id = ids.lines().next().unwrap();
    selection.select_item(0, true);
    let selected = selection.selection().copy();
    let stale = click_row(&window, id, "z-old");
    assert!(stale.menu_model().is_some());
    assert!(selection.selection().equals(&selected));
    // Keep the old popup alive while the real watcher replaces its clicked row.
    fs::rename(source.join("z-old"), fixture.0.join("parked-old")).unwrap();
    fs::create_dir(source.join("a-new")).unwrap();
    until(
        || names(&rows, &["a-new", "m-current"]),
        "watch commits reordered replacement",
    );
    grid.queue_draw();
    until(
        || stale.menu_model().is_none(),
        "watch refresh retires popup authority",
    );
    assert!(
        stale
            .activate_action("row.open-folder-in-tab", None)
            .is_err()
    );
    assert_eq!(app.windows().len(), 1);
    assert!(names(&rows, &["a-new", "m-current"]));
    selection.select_item(0, true);
    let selected = selection.selection().copy();
    let fresh = click_row(&window, id, "m-current");
    assert_eq!(selection.selection().size(), 1);
    assert!(selection.selection().equals(&selected));
    assert!(
        fresh
            .activate_action("row.open-folder-in-tab", None)
            .is_ok()
    );
    until(
        || names(&rows, &["current-marker"]),
        "new pointer scope opens exact current directory",
    );
    assert_eq!(app.windows().len(), 1);
    until(view_preferences::is_idle, "explicit view preference saved");
    window.close();
}
