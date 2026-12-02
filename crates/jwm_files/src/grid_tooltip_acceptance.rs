//! Native tooltip targeting and live grid zoom acceptance.
use crate::{copy_ui, row_model::FileRowModel, view_preferences};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    cell::RefCell,
    ffi::OsStr,
    fs,
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    process::Command,
    rc::Rc,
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
            "grid tooltip timed out: {reason}"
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
fn label(grid: &gtk::GridView, name: &str) -> Option<gtk::Label> {
    descendants(grid.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let label = widget.downcast::<gtk::Label>().ok()?;
            (label.is_mapped()
                && label.width() > 8
                && label.height() > 8
                && label.text() == name
                && label
                    .parent()
                    .is_some_and(|tile| tile.has_css_class("jwm-file-tile")))
            .then_some(label)
        })
}
fn tooltip_in(window: &gtk::ApplicationWindow, text: &str) -> bool {
    // GTK 4's tooltip is a GtkWidget parented below the window, with its
    // own native surface. It is outside the GtkWindow toplevel list.
    descendants(window.upcast_ref())
        .into_iter()
        .filter(|root| root.is_mapped() && root.type_().name() == "GtkTooltipWindow")
        .any(|root| {
            descendants(&root).iter().any(|widget| {
                widget
                    .downcast_ref::<gtk::Label>()
                    .is_some_and(|label| label.is_mapped() && label.text() == text)
            })
        })
}
fn hover(window: &gtk::ApplicationWindow, id: &str, label: &gtk::Label) {
    let point = label
        .compute_point(
            window,
            &gtk::graphene::Point::new(label.width() as f32 / 2.0, label.height() as f32 / 2.0),
        )
        .unwrap();
    xdo(&["windowfocus", "--sync", id]);
    xdo(&[
        "mousemove",
        "--window",
        id,
        &(point.x().round() as i32).to_string(),
        &(point.y().round() as i32).to_string(),
    ]);
}
fn assert_zoom(grid: &gtk::GridView, name: &str, icon: i32, height: i32, width: i32) {
    let label = label(grid, name).unwrap();
    let tile = label.parent().unwrap().downcast::<gtk::Box>().unwrap();
    let image = tile.first_child().and_downcast::<gtk::Image>().unwrap();
    assert_eq!(image.pixel_size(), icon);
    assert_eq!(tile.height_request(), height);
    assert_eq!(label.width_chars(), width);
}

#[test]
#[ignore = "requires a private X11 display and xdotool; run in its own process"]
fn native_grid_tooltips_follow_exact_pointer_focus_watch_and_live_zoom() {
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(
        std::env::temp_dir().join(format!("jwm-grid-tooltip-{}-{nonce}", std::process::id())),
    );
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let home = fixture.0.join("home");
    let state = fixture.0.join("state");
    let source = home.join("source");
    fs::create_dir_all(&source).unwrap();
    let long = "a-very-long-grid-filename-that-needs-its-exact-tooltip.txt";
    fs::write(source.join(long), b"long").unwrap();
    fs::write(source.join("z-current.txt"), b"current").unwrap();
    fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
    view_preferences::initialize_for_test(Some(home.clone()), Some(state));
    until(view_preferences::is_idle, "private preferences loaded");
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.GridTooltipAcceptance")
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
    let tooltip_visible = |text| tooltip_in(&window, text);
    let observed = Rc::new(RefCell::new(None));
    // Connect before activating the grid, so the observer sees the real
    // GtkTooltip supplied by the display before the handler claims it.
    let observe = grid.connect_query_tooltip({
        let observed = observed.clone();
        move |_, _, _, _, tooltip| {
            *observed.borrow_mut() = Some(tooltip.clone());
            false
        }
    });
    until(|| rows.n_items() == 2, "initial committed rows");
    let activate = |name| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    activate("win.show-grid");
    until(|| label(&grid, long).is_some(), "grid labels mapped");
    let ids = xdo(&[
        "search",
        "--onlyvisible",
        "--pid",
        &std::process::id().to_string(),
        "--name",
        "^JWM Files · ",
    ]);
    let id = ids.lines().next().unwrap();
    let first = label(&grid, long).unwrap();
    hover(&window, id, &first);
    until(
        || tooltip_visible(long),
        "real hover shows exact full filename",
    );
    let tooltip = observed
        .borrow_mut()
        .take()
        .expect("tooltip from GTK hover");
    grid.disconnect(observe);
    let shown = descendants(window.upcast_ref())
        .into_iter()
        .find(|widget| widget.is_mapped() && widget.type_().name() == "GtkTooltipWindow")
        .unwrap();
    let current = label(&grid, "z-current.txt").unwrap();
    let cell = current.parent().unwrap().parent().unwrap();
    selection.select_item(0, true);
    gtk::prelude::GtkWindowExt::set_focus(&window, Some(&cell));
    assert_eq!(gtk::prelude::GtkWindowExt::focus(&window), Some(cell));
    // GTK supplies undefined pointer coordinates in keyboard mode. Reuse
    // the managed tooltip to exercise the exact query and its visible text.
    assert!(grid.emit_by_name::<bool>("query-tooltip", &[&-1000_i32, &-1000_i32, &true, &tooltip]));
    assert!(
        descendants(&shown).iter().any(|widget| {
            widget
                .downcast_ref::<gtk::Label>()
                .is_some_and(|label| label.text().as_str() == "z-current.txt")
        }),
        "keyboard tooltip uses the focused tile away from the pointer"
    );
    activate("win.show-list");
    activate("win.show-grid");
    until(|| grid.is_mapped(), "grid restored");
    assert_zoom(&grid, long, 40, 70, 14);
    activate("win.zoom-in");
    assert_zoom(&grid, long, 56, 104, 16);
    activate("win.show-list");
    activate("win.show-grid");
    until(|| label(&grid, long).is_some(), "zoomed rows remapped");
    assert_zoom(&grid, long, 56, 104, 16);
    activate("win.zoom-reset");
    assert_zoom(&grid, long, 40, 70, 14);
    hover(&window, id, &label(&grid, long).unwrap());
    until(
        || tooltip_visible(long),
        "old row tooltip visible before watch replacement",
    );
    fs::remove_file(source.join(long)).unwrap();
    fs::write(source.join("a-replacement.txt"), b"replacement").unwrap();
    until(
        || {
            rows.n_items() == 2
                && rows.native_name_at(0).as_deref() == Some(OsStr::new("a-replacement.txt"))
        },
        "watch replaces old row",
    );
    until(
        || !tooltip_visible(long),
        "old tooltip retires after watched row replacement",
    );
    until(
        || label(&grid, "a-replacement.txt").is_some(),
        "replacement mapped",
    );
    let current = label(&grid, "a-replacement.txt").unwrap();
    hover(&window, id, &current);
    until(
        || tooltip_visible("a-replacement.txt"),
        "hover uses current recycled binding",
    );
    let blank_y = grid.allocated_height() - 12;
    let blank = grid
        .compute_point(
            &window,
            &gtk::graphene::Point::new((grid.allocated_width() / 2) as f32, blank_y as f32),
        )
        .unwrap();
    xdo(&[
        "mousemove",
        "--window",
        id,
        &(blank.x().round() as i32).to_string(),
        &(blank.y().round() as i32).to_string(),
    ]);
    until(
        || !tooltip_visible("a-replacement.txt"),
        "blank hover dismisses row tooltip",
    );
    until(view_preferences::is_idle, "explicit view preference saved");
    window.close();
}
