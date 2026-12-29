//! Native GTK4 + XTEST acceptance tests for rubber-band selection, multi-file
//! drag-and-drop, empty-canvas clear, middle-click folder tabs, mouse side
//! buttons, type-ahead quick jump, and adaptive selection quick-bar polish.
use crate::{copy_ui, drop_copy_ui, row_model::FileRowModel, selection, view_preferences};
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

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "jwm-pointer-evolution-{}-{nonce}",
            std::process::id()
        ));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        Self(root)
    }
}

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

fn pump_for(millis: u64) {
    let deadline = Instant::now() + Duration::from_millis(millis);
    while Instant::now() < deadline {
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

#[track_caller]
fn until(ready: impl FnMut() -> bool, reason: &str) {
    until_with_context(ready, reason, String::new);
}

#[track_caller]
fn until_with_context(mut ready: impl FnMut() -> bool, reason: &str, context: impl Fn() -> String) {
    let deadline = Instant::now() + Duration::from_secs(12);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "pointer evolution acceptance timed out: {reason}{}",
            context()
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn named<T: IsA<gtk::Widget>>(root: &gtk::Widget, name: &str) -> T {
    descendants(root)
        .into_iter()
        .find(|w| w.widget_name() == name)
        .and_then(|w| w.downcast::<T>().ok())
        .unwrap_or_else(|| panic!("missing widget {name}"))
}

fn xd(args: &[&str]) -> String {
    let output = Command::new("xdotool")
        .args(args)
        .output()
        .expect("xdotool available in private X11 test display");
    assert!(
        output.status.success(),
        "xdotool {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn window_point(
    window: &gtk::ApplicationWindow,
    widget: &impl IsA<gtk::Widget>,
    fx: f32,
    fy: f32,
) -> (i32, i32) {
    let bounds = widget
        .compute_bounds(window)
        .expect("mapped widget has window bounds");
    let (tx, ty) = window.surface_transform();
    let x = f64::from(bounds.x() + bounds.width() * fx) - tx;
    let y = f64::from(bounds.y() + bounds.height() * fy) - ty;
    (x.round() as i32, y.round() as i32)
}

fn visible_label(root: &gtk::Widget, text: &str) -> Option<gtk::Label> {
    descendants(root)
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::Label>().ok())
        .find(|label| label.is_mapped() && label.text().as_str() == text)
}

fn selected_names(selection: &gtk::MultiSelection, model: &FileRowModel) -> Vec<String> {
    selection::positions(&selection.selection())
        .filter_map(|pos| {
            model
                .native_name_at(pos)
                .map(|n| jwm_file_core::display_native_name(&n))
        })
        .collect()
}

fn workspace_parent(root: &gtk::Widget, workspace: &std::path::Path) -> Option<gtk::Button> {
    // TMPDIR may itself be under a directory named "workspace". The overflow
    // menu is visited first, so identify the intended parent by its full path.
    let path = jwm_file_core::display_native_name(workspace.as_os_str());
    descendants(root)
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::Button>().ok())
        .find(|b| {
            b.child()
                .and_downcast::<gtk::Label>()
                .is_some_and(|l| l.text().as_str() == "workspace")
                && b.tooltip_text()
                    .is_some_and(|text| text.lines().next() == Some(path.as_str()))
        })
}

fn inline_target(window: &gtk::Widget, button: &gtk::Button) -> bool {
    if !button.is_mapped() || button.ancestor(gtk::Popover::static_type()).is_some() {
        return false;
    }
    let Some(bounds) = button.compute_bounds(window) else {
        return false;
    };
    let x = f64::from(bounds.x() + bounds.width() / 2.0);
    let y = f64::from(bounds.y() + bounds.height() / 2.0);
    bounds.width() > 0.0
        && bounds.height() > 0.0
        && window
            .pick(x, y, gtk::PickFlags::DEFAULT)
            .is_some_and(|w| w == *button || w.is_ancestor(button))
}

#[test]
#[ignore = "requires a private X11 or Wayland display; run in its own process"]
fn native_breadcrumb_parent_remaps_after_compact_layout() {
    gtk::init().unwrap();
    let bar = crate::breadcrumb::Breadcrumb::with_new_tab(|_| {}, |_| {});
    let workspace = std::path::Path::new("/workspace/home/workspace");
    bar.show(&workspace.join("00-dest-folder"));
    let window = gtk::Window::builder()
        .child(&bar.container)
        .default_width(190)
        .build();
    window.present();
    let parent = || workspace_parent(bar.container.upcast_ref(), workspace);
    until(
        || {
            window.is_mapped()
                && parent().is_some_and(|b| {
                    !b.is_mapped() && b.ancestor(gtk::Popover::static_type()).is_some()
                })
        },
        "workspace parent in closed compact menu",
    );
    window.set_default_size(760, 100);
    until(
        || parent().is_some_and(|b| inline_target(window.upcast_ref(), &b)),
        "workspace parent hit-testable after expansion",
    );
    window.close();
}

#[test]
#[ignore = "requires a private X11 display with xdotool; run in its own process"]
fn native_files_rubberband_multi_drag_middle_click_side_buttons_and_type_ahead() {
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let home = fixture.0.join("home");
    let state_dir = fixture.0.join("state");
    let workspace = home.join("workspace");
    let dest_folder = workspace.join("00-dest-folder");
    for dir in [&home, &state_dir, &workspace, &dest_folder] {
        fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
    }
    fs::write(workspace.join("alpha.txt"), b"alpha payload").unwrap();
    fs::write(workspace.join("beta.txt"), b"beta payload").unwrap();
    fs::write(workspace.join("gamma.txt"), b"gamma payload").unwrap();
    fs::write(workspace.join("delta.txt"), b"delta payload").unwrap();

    view_preferences::initialize_for_test(Some(home.clone()), Some(state_dir.clone()));
    until(view_preferences::is_idle, "view preferences loaded");

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.PointerEvolutionAcceptance")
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
    window.set_default_size(1100, 720);
    window.present();

    let list: gtk::ListView = named(window.upcast_ref(), "jwm-files-list");
    let grid: gtk::GridView = named(window.upcast_ref(), "jwm-files-grid");
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();

    assert!(list.enables_rubberband(), "ListView enables rubber-band");
    assert!(grid.enables_rubberband(), "GridView enables rubber-band");

    until(
        || {
            window.is_mapped()
                && list.is_mapped()
                && model.n_items() == 5
                && visible_label(list.upcast_ref(), "alpha.txt").is_some()
                && visible_label(list.upcast_ref(), "gamma.txt").is_some()
        },
        "workspace listing mapped with all 5 entries",
    );

    let xid = xd(&[
        "search",
        "--onlyvisible",
        "--name",
        "JWM Files · .*workspace",
    ]);
    let xid = xid.lines().next().expect("window xid").to_owned();
    xd(&["windowsize", &xid, "1280", "760"]);
    xd(&["windowmove", &xid, "40", "40"]);
    xd(&["windowfocus", "--sync", &xid]);
    pump_for(250);

    let move_to = |x: i32, y: i32| {
        xd(&[
            "mousemove",
            "--window",
            &xid,
            &x.to_string(),
            &y.to_string(),
        ]);
    };

    // 1. Rubber-band selection in ListView starting from the blank trailing
    //    whitespace on the right side of an unselected row!
    selection.unselect_all();
    until(
        || selection.selection().is_empty(),
        "selection cleared before rubberband",
    );
    let alpha_label = visible_label(list.upcast_ref(), "alpha.txt").unwrap();
    let delta_label = visible_label(list.upcast_ref(), "delta.txt").unwrap();
    let (start_x, start_y) = window_point(&window, &alpha_label, 0.85, 0.5);
    let (end_x, end_y) = window_point(&window, &delta_label, 0.72, 0.5);
    move_to(start_x, start_y);
    pump_for(60);
    xd(&["mousedown", "1"]);
    pump_for(120);
    for step in 1..=8 {
        let t = step as f32 / 8.0;
        let mx = (start_x as f32 + (end_x - start_x) as f32 * t).round() as i32;
        let my = (start_y as f32 + (end_y - start_y) as f32 * t).round() as i32;
        move_to(mx, my);
        pump_for(30);
    }
    xd(&["mouseup", "1"]);
    until(
        || {
            let names = selected_names(&selection, &model);
            names.iter().any(|n| n == "alpha.txt")
                && names.iter().any(|n| n == "beta.txt")
                && names.iter().any(|n| n == "delta.txt")
        },
        "ListView rubber-band from trailing row whitespace selected multiple files",
    );
    let selected_after_marquee = selected_names(&selection, &model);
    assert!(
        selected_after_marquee.len() >= 3,
        "expected >=3 rubber-band selected files, got {selected_after_marquee:?}"
    );

    // Adaptive quick-bar: preview hidden on multi-selection, rename tooltip says batch!
    let quick_bar: gtk::Box = named(window.upcast_ref(), "jwm-files-selection-quick-bar");
    let quick_preview: gtk::Button = named(window.upcast_ref(), "jwm-files-quick-preview");
    let quick_rename: gtk::Button = named(window.upcast_ref(), "jwm-files-quick-rename");
    let quick_cut: gtk::Button = named(window.upcast_ref(), "jwm-files-quick-cut");
    let quick_clear: gtk::Button = named(window.upcast_ref(), "jwm-files-quick-clear");
    until(
        || quick_bar.is_visible() && !quick_preview.is_visible(),
        "quick bar adapts to multi-selection",
    );
    assert!(quick_cut.is_visible());
    assert!(quick_clear.is_visible());
    assert_eq!(
        quick_rename.tooltip_text().as_deref(),
        Some("批量重命名（F2）")
    );
    let drag_handle = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::Label>().ok())
        .find(|l| l.has_css_class("jwm-drop-handle") && l.text().starts_with(drop_copy_ui::SOURCE))
        .expect("visible multi-selection drag handle");
    until(
        || {
            drag_handle.is_visible()
                && drag_handle
                    .text()
                    .contains(&format!("{} 项", selected_after_marquee.len()))
        },
        "drag handle reflects multi-selection count",
    );

    // 2. Multi-file drag & drop: drag the rubber-band-selected files into 00-dest-folder!
    let list_drag = {
        let controllers = list.observe_controllers();
        (0..controllers.n_items())
            .find_map(|i| controllers.item(i)?.downcast::<gtk::DragSource>().ok())
            .expect("DragSource on list")
    };
    let beta_label = visible_label(list.upcast_ref(), "beta.txt").unwrap();
    let folder_label = visible_label(list.upcast_ref(), "▸ 00-dest-folder").unwrap();
    let folder_row = folder_label.parent().expect("folder row widget");
    let (bx, by) = window_point(&window, &beta_label, 0.1, 0.5);
    let (fx, fy) = window_point(&window, &folder_label, 0.1, 0.5);
    move_to(bx, by);
    pump_for(60);
    xd(&["mousedown", "1"]);
    pump_for(180);
    move_to(bx + 28, by);
    until(|| list_drag.drag().is_some(), "multi-file drag started");
    move_to(fx, fy);
    pump_for(150);
    move_to(fx + 4, fy);
    until(
        || {
            folder_row
                .state_flags()
                .contains(gtk::StateFlags::DROP_ACTIVE)
        },
        "destination folder highlighted for multi-file drop",
    );
    xd(&["mouseup", "1"]);
    until(
        || {
            list_drag.drag().is_none()
                && dest_folder.join("alpha.txt").exists()
                && dest_folder.join("beta.txt").exists()
                && dest_folder.join("delta.txt").exists()
        },
        "multi-file drop copied all rubber-band selected files into subfolder",
    );
    assert_eq!(
        fs::read(dest_folder.join("alpha.txt")).unwrap(),
        b"alpha payload"
    );
    assert_eq!(
        fs::read(dest_folder.join("beta.txt")).unwrap(),
        b"beta payload"
    );
    assert_eq!(
        fs::read(dest_folder.join("delta.txt")).unwrap(),
        b"delta payload"
    );
    assert!(
        workspace.join("alpha.txt").exists(),
        "copy kept original source"
    );

    // 3. Click empty space below last row to clear selection.
    let (empty_x, empty_y) = window_point(&window, &list, 0.5, 0.85);
    move_to(empty_x, empty_y);
    pump_for(50);
    xd(&["click", "1"]);
    until(
        || selection.selection().is_empty(),
        "clicking empty space in ListView cleared selection",
    );

    // 4. Type-ahead quick jump in ListView.
    assert!(list.grab_focus());
    pump_for(60);
    xd(&["key", "g"]);
    let pill: gtk::Box = named(window.upcast_ref(), "jwm-files-type-ahead-pill");
    let pill_label: gtk::Label = named(window.upcast_ref(), "jwm-files-type-ahead-label");
    until(
        || {
            pill.is_visible()
                && pill_label.text().as_str() == "g"
                && selected_names(&selection, &model) == vec!["gamma.txt"]
        },
        "type-ahead jumped to gamma.txt and showed pill",
    );
    until(
        || {
            quick_preview.is_visible()
                && quick_rename.tooltip_text().as_deref() == Some("重命名（F2）")
        },
        "quick bar adapted back to single regular file",
    );
    xd(&["key", "Escape"]);
    until(|| !pill.is_visible(), "Escape dismissed type-ahead pill");

    // 5. Exercise the real grid hit regions. Five columns keep the directory
    // and four named files in one row, with untouched neighbours on both sides.
    WidgetExt::activate_action(&window, "win.show-grid", None).unwrap();
    grid.set_max_columns(5);
    grid.set_min_columns(5);
    until(
        || grid.is_mapped() && visible_label(grid.upcast_ref(), "gamma.txt").is_some(),
        "five-column GridView mapped",
    );
    pump_for(150);
    let grid_drag = {
        let controllers = grid.observe_controllers();
        (0..controllers.n_items())
            .find_map(|i| controllers.item(i)?.downcast::<gtk::DragSource>().ok())
            .expect("DragSource on grid")
    };
    let tile = |name| {
        let label = visible_label(grid.upcast_ref(), name).expect("mapped grid filename");
        let tile = label.parent().expect("filename tile");
        assert!(tile.has_css_class("jwm-file-tile"));
        tile
    };
    let click_file = |name| {
        let label = visible_label(grid.upcast_ref(), name).unwrap();
        let (x, y) = window_point(&window, &label, 0.5, 0.5);
        move_to(x, y);
        pump_for(50);
        xd(&["click", "1"]);
        until(
            || selected_names(&selection, &model) == [name],
            "a normal grid filename click selects exactly that file",
        );
    };
    let blank_point = |from_delta: bool, below_row: bool| {
        let beta = tile("beta.txt");
        let delta = tile("delta.txt");
        let (beta_right, beta_top) = window_point(&window, &beta, 1.0, 0.0);
        let (delta_left, delta_top) = window_point(&window, &delta, 0.0, 0.0);
        let (_, beta_bottom) = window_point(&window, &beta, 1.0, 1.0);
        let (_, grid_bottom) = window_point(&window, &grid, 1.0, 1.0);
        assert_eq!(beta_top, delta_top, "fixture files must share one grid row");
        assert!(
            delta_left - beta_right > 12,
            "tiles need an actual blank gap"
        );
        // Exercise whitespace inside each neighbouring grid cell. Neither
        // endpoint sits on a column boundary or within the delta tile.
        let x = if from_delta {
            delta_left - 5
        } else {
            beta_right + 5
        };
        let y = if below_row {
            assert!(
                grid_bottom > beta_bottom + 40,
                "blank canvas below the icon row"
            );
            beta_bottom + 32
        } else {
            (beta_top + beta_bottom) / 2
        };
        assert!(x > beta_right && x < delta_left);
        let alpha = tile("alpha.txt");
        let (alpha_left, alpha_top) = window_point(&window, &alpha, 0.0, 0.0);
        assert!(x > alpha_left + 2 && y > alpha_top + 2);
        ((x, y), (alpha_left + 2, alpha_top + 2))
    };
    let drag_blank = |from_delta, below_row| {
        let ((sx, sy), (ex, ey)) = blank_point(from_delta, below_row);
        move_to(sx, sy);
        pump_for(60);
        xd(&["mousedown", "1"]);
        pump_for(100);
        for step in 1..=10 {
            let t = step as f32 / 10.0;
            move_to(
                (sx as f32 + (ex - sx) as f32 * t).round() as i32,
                (sy as f32 + (ey - sy) as f32 * t).round() as i32,
            );
            pump_for(30);
            assert!(
                grid_drag.drag().is_none(),
                "blank-canvas drag must stay a marquee"
            );
        }
        xd(&["mouseup", "1"]);
        pump_for(120);
        assert_eq!(
            selected_names(&selection, &model),
            ["alpha.txt", "beta.txt"],
            "untouched directory, neighbouring delta and previous gamma stay unselected",
        );
    };
    let clear_grid = || {
        let ((x, y), _) = blank_point(true, true);
        move_to(x, y);
        pump_for(50);
        xd(&["click", "1"]);
        until(
            || selection.selection().is_empty(),
            "a blank grid canvas click cleared the exact selection",
        );
    };

    clear_grid();
    drag_blank(false, false);
    // A click in the unpainted part of a selected slot is a canvas click.
    let ((gap_x, gap_y), _) = blank_point(false, false);
    move_to(gap_x, gap_y);
    xd(&["click", "1"]);
    pump_for(100);
    assert!(selection.selection().is_empty());
    clear_grid();
    click_file("gamma.txt");
    drag_blank(true, false);
    clear_grid();
    click_file("gamma.txt");
    drag_blank(true, true);

    // Starting on a selected filename must still create a file drag. Cancel
    // before release to keep the fixture and all source files in place.
    let alpha = visible_label(grid.upcast_ref(), "alpha.txt").unwrap();
    let (ax, ay) = window_point(&window, &alpha, 0.5, 0.5);
    move_to(ax, ay);
    pump_for(60);
    xd(&["mousedown", "1"]);
    pump_for(120);
    move_to(ax + 28, ay);
    until(
        || grid_drag.drag().is_some(),
        "selected grid filename starts a file drag",
    );
    xd(&["key", "Escape"]);
    xd(&["mouseup", "1"]);
    until(
        || grid_drag.drag().is_none(),
        "Escape cancelled the grid file drag",
    );
    assert_eq!(
        selected_names(&selection, &model),
        ["alpha.txt", "beta.txt"]
    );
    assert_eq!(fs::read_dir(&workspace).unwrap().count(), 5);
    clear_grid();

    // 6. Middle-click folder in ListView opens it in a new tab.
    WidgetExt::activate_action(&window, "win.show-list", None).unwrap();
    until(
        || list.is_mapped() && visible_label(list.upcast_ref(), "▸ 00-dest-folder").is_some(),
        "returned to ListView",
    );
    let tab_bar: gtk::Box = named(window.upcast_ref(), "jwm-files-tab-bar");
    let tab_count = || {
        descendants(tab_bar.upcast_ref())
            .into_iter()
            .filter(|w| w.has_css_class("jwm-tab-item"))
            .count()
    };
    let tabs_before = tab_count();
    let folder_label = visible_label(list.upcast_ref(), "▸ 00-dest-folder").unwrap();
    let (mx, my) = window_point(&window, &folder_label, 0.1, 0.5);
    move_to(mx, my);
    pump_for(60);
    xd(&["click", "2"]);
    until(
        || {
            tab_count() == tabs_before + 1
                && window
                    .title()
                    .as_deref()
                    .is_some_and(|t| t.contains("00-dest-folder"))
        },
        "middle-clicking folder opened new tab at 00-dest-folder",
    );
    WidgetExt::activate_action(&window, "win.close-tab", None).unwrap();
    until(
        || {
            tab_count() == tabs_before
                && window
                    .title()
                    .as_deref()
                    .is_some_and(|t| t.ends_with("workspace"))
        },
        "closed middle-clicked tab and returned to workspace",
    );

    // 7. Mouse side buttons (8 = Back, 9 = Forward).
    let folder_pos = (0..model.n_items())
        .find(|&pos| model.native_name_at(pos).as_deref() == Some(OsStr::new("00-dest-folder")))
        .expect("folder position");
    list.emit_by_name::<()>("activate", &[&folder_pos]);
    until(
        || {
            window
                .title()
                .as_deref()
                .is_some_and(|t| t.contains("00-dest-folder"))
        },
        "entered 00-dest-folder",
    );
    let (cx, cy) = window_point(&window, &list, 0.5, 0.5);
    move_to(cx, cy);
    pump_for(60);
    xd(&["click", "8"]);
    until(
        || {
            window
                .title()
                .as_deref()
                .is_some_and(|t| t.ends_with("workspace"))
        },
        "mouse side button 8 navigated Back to workspace",
    );
    xd(&["click", "9"]);
    until(
        || {
            window
                .title()
                .as_deref()
                .is_some_and(|t| t.contains("00-dest-folder"))
        },
        "mouse side button 9 navigated Forward to 00-dest-folder",
    );

    // 8. Multi-file drag onto Breadcrumb ancestor button ("workspace")!
    fs::write(dest_folder.join("crumb-a.txt"), b"from child a").unwrap();
    fs::write(dest_folder.join("crumb-b.txt"), b"from child b").unwrap();
    until(
        || {
            visible_label(list.upcast_ref(), "crumb-a.txt")
                .is_some_and(|l| l.compute_bounds(&window).is_some())
                && visible_label(list.upcast_ref(), "crumb-b.txt")
                    .is_some_and(|l| l.compute_bounds(&window).is_some())
        },
        "crumb test files visible in 00-dest-folder",
    );
    let pos_a = (0..model.n_items())
        .find(|&pos| model.native_name_at(pos).as_deref() == Some(OsStr::new("crumb-a.txt")))
        .unwrap();
    let pos_b = (0..model.n_items())
        .find(|&pos| model.native_name_at(pos).as_deref() == Some(OsStr::new("crumb-b.txt")))
        .unwrap();
    selection.unselect_all();
    selection.select_item(pos_a, false);
    selection.select_item(pos_b, false);
    pump_for(80);
    let loc_bar: gtk::Stack = named(window.upcast_ref(), "jwm-files-location-bar");
    let viewport = loc_bar
        .child_by_name("path")
        .unwrap()
        .first_child()
        .and_downcast::<gtk::ScrolledWindow>()
        .unwrap();
    let workspace_button = || workspace_parent(viewport.upcast_ref(), &workspace);
    // Toolbar text metrics and transfer history can push the parent into
    // the closed overflow menu at 1280. Only this drag needs a wide layout.
    let before = viewport.hadjustment().page_size();
    let overflow =
        workspace_button().is_some_and(|b| b.ancestor(gtk::Popover::static_type()).is_some());
    xd(&["windowsize", &xid, "1500", "760"]);
    until_with_context(
        || {
            viewport.hadjustment().page_size() > before
                && workspace_button().is_some_and(|b| inline_target(window.upcast_ref(), &b))
        },
        "workspace breadcrumb button mapped and allocated",
        || {
            format!(
                "; title={:?} window={} page={:?} viewport={before}->{} overflow_before={overflow} target(mapped,width,overflow)={:?} selected={:?}",
                window.title(),
                window.width(),
                loc_bar.visible_child_name(),
                viewport.hadjustment().page_size(),
                workspace_button().map(|b| (
                    b.is_mapped(),
                    b.width(),
                    b.ancestor(gtk::Popover::static_type()).is_some()
                )),
                selected_names(&selection, &model)
            )
        },
    );
    assert_eq!(
        selected_names(&selection, &model),
        ["crumb-a.txt", "crumb-b.txt"]
    );
    let crumb_a = visible_label(list.upcast_ref(), "crumb-a.txt").unwrap();
    let workspace_crumb = workspace_button().expect("workspace breadcrumb button");
    let after = viewport.hadjustment().page_size();
    let (sx, sy) = window_point(&window, &crumb_a, 0.1, 0.5);
    let (tx, ty) = window_point(&window, &workspace_crumb, 0.5, 0.5);
    move_to(sx, sy);
    pump_for(60);
    xd(&["mousedown", "1"]);
    pump_for(180);
    move_to(sx + 28, sy);
    until(
        || list_drag.drag().is_some(),
        "breadcrumb multi-drag started",
    );
    move_to(tx, ty);
    pump_for(160);
    move_to(tx + 2, ty);
    until(
        || {
            workspace_crumb
                .state_flags()
                .contains(gtk::StateFlags::DROP_ACTIVE)
        },
        "workspace breadcrumb highlighted as drop target",
    );
    xd(&["mouseup", "1"]);
    until(
        || {
            list_drag.drag().is_none()
                && workspace.join("crumb-a.txt").exists()
                && workspace.join("crumb-b.txt").exists()
        },
        "multi-file drop onto breadcrumb copied both files to workspace",
    );
    assert_eq!(
        fs::read(workspace.join("crumb-a.txt")).unwrap(),
        b"from child a"
    );
    assert_eq!(
        fs::read(workspace.join("crumb-b.txt")).unwrap(),
        b"from child b"
    );

    println!(
        "GTK4 X11 breadcrumb drop: viewport={before}->{after} overflow_before={overflow} exact_files=2"
    );

    // 9. Multi-file drag onto Sidebar Place ("主目录")!
    let sidebar: gtk::Box = named(window.upcast_ref(), "jwm-files-sidebar");
    let home_place = descendants(sidebar.upcast_ref())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::ListBoxRow>().ok())
        .find(|row| {
            row.is_mapped()
                && descendants(row.upcast_ref())
                    .into_iter()
                    .filter_map(|w| w.downcast::<gtk::Label>().ok())
                    .any(|l| l.text().as_str() == "主目录")
        })
        .expect("home place sidebar row");
    let (hx, hy) = window_point(&window, &home_place, 0.5, 0.5);
    move_to(sx, sy);
    pump_for(60);
    xd(&["mousedown", "1"]);
    pump_for(180);
    move_to(sx + 28, sy);
    until(
        || list_drag.drag().is_some(),
        "sidebar place multi-drag started",
    );
    move_to(hx, hy);
    pump_for(160);
    move_to(hx + 2, hy);
    until(
        || {
            home_place
                .state_flags()
                .contains(gtk::StateFlags::DROP_ACTIVE)
        },
        "sidebar home place highlighted as drop target",
    );
    xd(&["mouseup", "1"]);
    until(
        || {
            list_drag.drag().is_none()
                && home.join("crumb-a.txt").exists()
                && home.join("crumb-b.txt").exists()
        },
        "multi-file drop onto sidebar place copied both files to home",
    );
    assert_eq!(fs::read(home.join("crumb-a.txt")).unwrap(), b"from child a");
    assert_eq!(fs::read(home.join("crumb-b.txt")).unwrap(), b"from child b");

    println!(
        "GTK4 X11 pointer evolution acceptance passed: ListView & GridView rubberband, multi-file subfolder/breadcrumb/sidebar drop, empty-space clear, middle-click folder tab, side buttons 8/9, type-ahead jump, and adaptive quick bar"
    );
    window.close();
}

fn read_clipboard_text(display: &gtk::gdk::Display) -> String {
    let result = std::rc::Rc::new(std::cell::RefCell::new(None::<String>));
    let done = result.clone();
    display
        .clipboard()
        .read_text_async(gio::Cancellable::NONE, move |res| {
            done.replace(Some(
                res.ok()
                    .flatten()
                    .map(|s| s.to_string())
                    .unwrap_or_default(),
            ));
        });
    until(
        || result.borrow().is_some(),
        "clipboard text read completed",
    );
    result.borrow_mut().take().unwrap()
}

#[test]
#[ignore = "requires a private X11 display with xdotool; run in its own process"]
fn native_files_round2_multi_path_tab_tree_drop_folder_menu_and_pane_focus() {
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let home = fixture.0.join("home");
    let state_dir = fixture.0.join("state");
    let workspace = home.join("workspace");
    let child_dir = workspace.join("00-child");
    let tab_target = home.join("tab-target");
    for dir in [&home, &state_dir, &workspace, &child_dir, &tab_target] {
        fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
    }
    fs::write(workspace.join("alpha.txt"), b"alpha round2").unwrap();
    fs::write(workspace.join("beta.txt"), b"beta round2").unwrap();
    fs::write(child_dir.join("child-a.txt"), b"from child").unwrap();

    view_preferences::initialize_for_test(Some(home.clone()), Some(state_dir.clone()));
    until(view_preferences::is_idle, "view preferences loaded");

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.PointerEvolutionRound2")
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
    window.present();

    let list: gtk::ListView = named(window.upcast_ref(), "jwm-files-list");
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    until(
        || {
            window.is_mapped()
                && list.is_mapped()
                && model.n_items() == 3
                && visible_label(list.upcast_ref(), "alpha.txt").is_some()
                && visible_label(list.upcast_ref(), "beta.txt").is_some()
        },
        "workspace listing ready",
    );

    let xid = xd(&[
        "search",
        "--onlyvisible",
        "--name",
        "JWM Files · .*workspace",
    ]);
    let xid = xid.lines().next().expect("window xid").to_owned();
    xd(&["windowsize", &xid, "1280", "760"]);
    xd(&["windowmove", &xid, "40", "40"]);
    xd(&["windowfocus", "--sync", &xid]);
    pump_for(250);

    let move_to = |x: i32, y: i32| {
        xd(&[
            "mousemove",
            "--window",
            &xid,
            &x.to_string(),
            &y.to_string(),
        ]);
    };
    let pos_of = |name: &str| {
        (0..model.n_items())
            .find(|&pos| model.native_name_at(pos).as_deref() == Some(OsStr::new(name)))
            .expect("row position")
    };

    // 1. Contextual quick bar adapts open-in-tab button for folder selection vs file selection.
    let quick_open_tab: gtk::Button = named(window.upcast_ref(), "jwm-files-quick-open-tab");
    let quick_preview: gtk::Button = named(window.upcast_ref(), "jwm-files-quick-preview");
    selection.unselect_all();
    selection.select_item(pos_of("00-child"), true);
    until(
        || quick_open_tab.is_visible() && !quick_preview.is_visible(),
        "quick bar shows open-in-tab when folder is selected",
    );
    selection.select_item(pos_of("alpha.txt"), true);
    until(
        || !quick_open_tab.is_visible() && quick_preview.is_visible(),
        "quick bar hides open-in-tab when regular file is selected",
    );

    // 2. Multi-selection full path copy (Ctrl+Shift+C / win.copy-item-path).
    selection.unselect_all();
    selection.select_item(pos_of("alpha.txt"), false);
    selection.select_item(pos_of("beta.txt"), false);
    pump_for(60);
    WidgetExt::activate_action(&window, "win.copy-item-path", None).unwrap();
    let copied = read_clipboard_text(&WidgetExt::display(&window));
    let expected = format!(
        "{}\n{}",
        workspace.join("alpha.txt").display(),
        workspace.join("beta.txt").display()
    );
    assert_eq!(
        copied, expected,
        "multi-selection copy-item-path copies all paths"
    );
    let op_status: gtk::Label = named(window.upcast_ref(), "jwm-files-operation-status");
    assert_eq!(op_status.text().as_str(), "已复制 2 个完整路径。");

    // 3. Multi-file drag & drop onto another Tab in the tab strip!
    let target_bytes = tab_target.as_os_str().as_encoded_bytes().to_vec();
    WidgetExt::activate_action(
        &window,
        "win.open-path-in-tab",
        Some(&target_bytes.to_variant()),
    )
    .unwrap();
    until(
        || {
            window
                .title()
                .as_deref()
                .is_some_and(|t| t.contains("tab-target"))
        },
        "second tab opened at tab-target",
    );
    WidgetExt::activate_action(&window, "win.jump-tab-1", None).unwrap();
    until(
        || {
            window
                .title()
                .as_deref()
                .is_some_and(|t| t.ends_with("workspace"))
                && visible_label(list.upcast_ref(), "alpha.txt").is_some()
        },
        "returned to tab 1 workspace",
    );
    selection.unselect_all();
    selection.select_item(pos_of("alpha.txt"), false);
    selection.select_item(pos_of("beta.txt"), false);
    pump_for(80);
    let list_drag = {
        let controllers = list.observe_controllers();
        (0..controllers.n_items())
            .find_map(|i| controllers.item(i)?.downcast::<gtk::DragSource>().ok())
            .expect("DragSource on list")
    };
    let tab_bar: gtk::Box = named(window.upcast_ref(), "jwm-files-tab-bar");
    let target_tab_btn = descendants(tab_bar.upcast_ref())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::Button>().ok())
        .find(|b| {
            b.has_css_class("jwm-tab")
                && b.is_mapped()
                && descendants(b.upcast_ref())
                    .into_iter()
                    .filter_map(|w| w.downcast::<gtk::Label>().ok())
                    .any(|l| l.text().as_str() == "tab-target")
        })
        .expect("tab-target tab button");
    let alpha_label = visible_label(list.upcast_ref(), "alpha.txt").unwrap();
    let (ax, ay) = window_point(&window, &alpha_label, 0.1, 0.5);
    let (tx, ty) = window_point(&window, &target_tab_btn, 0.5, 0.5);
    move_to(ax, ay);
    pump_for(60);
    xd(&["mousedown", "1"]);
    pump_for(180);
    move_to(ax + 28, ay);
    until(|| list_drag.drag().is_some(), "tab multi-file drag started");
    move_to(tx, ty);
    pump_for(160);
    move_to(tx + 2, ty);
    until(
        || {
            target_tab_btn
                .state_flags()
                .contains(gtk::StateFlags::DROP_ACTIVE)
        },
        "target tab highlighted for file drop",
    );
    xd(&["mouseup", "1"]);
    until(
        || {
            list_drag.drag().is_none()
                && tab_target.join("alpha.txt").exists()
                && tab_target.join("beta.txt").exists()
        },
        "multi-file drop onto tab copied both files into tab-target",
    );
    assert_eq!(
        fs::read(tab_target.join("alpha.txt")).unwrap(),
        b"alpha round2"
    );
    assert_eq!(
        fs::read(tab_target.join("beta.txt")).unwrap(),
        b"beta round2"
    );

    // 4. Double-click empty space in tab strip opens a new tab.
    let tab_count = || {
        descendants(tab_bar.upcast_ref())
            .into_iter()
            .filter(|w| w.has_css_class("jwm-tab-item"))
            .count()
    };
    let tabs_before = tab_count();
    let tab_scroll: gtk::ScrolledWindow = named(window.upcast_ref(), "jwm-files-tab-strip-scroll");
    let (esx, esy) = window_point(&window, &tab_scroll, 0.85, 0.5);
    move_to(esx, esy);
    pump_for(60);
    xd(&["click", "--repeat", "2", "--delay", "40", "1"]);
    until(
        || tab_count() == tabs_before + 1,
        "double-clicking empty tab bar opened a new tab",
    );
    WidgetExt::activate_action(&window, "win.close-tab", None).unwrap();
    until(|| tab_count() == tabs_before, "closed newly opened tab");

    // 5. Directory Tree drag-and-drop & middle-click open-in-tab.
    WidgetExt::activate_action(&window, "win.jump-tab-1", None).unwrap();
    until(
        || {
            window
                .title()
                .as_deref()
                .is_some_and(|t| t.ends_with("workspace"))
        },
        "on workspace tab before entering child",
    );
    let child_pos = pos_of("00-child");
    list.emit_by_name::<()>("activate", &[&child_pos]);
    until(
        || {
            window
                .title()
                .as_deref()
                .is_some_and(|t| t.contains("00-child"))
                && visible_label(list.upcast_ref(), "child-a.txt").is_some()
        },
        "entered 00-child",
    );
    pump_for(120);
    let tree_list: gtk::ListView = named(window.upcast_ref(), "jwm-files-tree-list");
    let tree_workspace_label = visible_label(tree_list.upcast_ref(), "workspace")
        .expect("workspace folder visible in directory tree");
    let tree_expander = tree_workspace_label
        .ancestor(gtk::TreeExpander::static_type())
        .expect("TreeExpander ancestor");
    let child_a = visible_label(list.upcast_ref(), "child-a.txt").unwrap();
    let (cx, cy) = window_point(&window, &child_a, 0.1, 0.5);
    let (rx, ry) = window_point(&window, &tree_workspace_label, 0.5, 0.5);
    move_to(cx, cy);
    pump_for(60);
    xd(&["mousedown", "1"]);
    pump_for(180);
    move_to(cx + 14, cy);
    pump_for(40);
    move_to(cx + 32, cy);
    until(|| list_drag.drag().is_some(), "tree drag started");
    move_to(rx, ry);
    pump_for(160);
    move_to(rx + 2, ry);
    until(
        || {
            tree_expander
                .state_flags()
                .contains(gtk::StateFlags::DROP_ACTIVE)
        },
        "directory tree row highlighted for drop",
    );
    xd(&["mouseup", "1"]);
    until(
        || list_drag.drag().is_none() && workspace.join("child-a.txt").exists(),
        "dropping onto directory tree copied child-a.txt into workspace",
    );
    assert_eq!(
        fs::read(workspace.join("child-a.txt")).unwrap(),
        b"from child"
    );

    let tabs_before_tree_mid = tab_count();
    move_to(rx, ry);
    pump_for(60);
    xd(&["click", "2"]);
    until(
        || tab_count() == tabs_before_tree_mid + 1,
        "middle-clicking directory tree folder opened a new tab",
    );
    WidgetExt::activate_action(&window, "win.close-tab", None).unwrap();
    until(
        || tab_count() == tabs_before_tree_mid,
        "closed tree middle-click tab",
    );

    // 6. Empty-canvas folder context menu includes select-all and selects all rows.
    WidgetExt::activate_action(&window, "win.jump-tab-1", None).unwrap();
    selection.unselect_all();
    pump_for(60);
    let (ex, ey) = window_point(&window, &list, 0.5, 0.85);
    move_to(ex, ey);
    pump_for(60);
    xd(&["click", "3"]);
    let folder_menu = || {
        descendants(window.upcast_ref())
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::PopoverMenu>().ok())
            .find(|m| m.widget_name() == "jwm-files-folder-menu" && m.is_visible())
    };
    until(
        || folder_menu().is_some(),
        "empty-canvas folder context menu opened",
    );
    let menu = folder_menu().unwrap();
    assert!(menu.activate_action("folder.select-all", None).is_ok());
    until(
        || selection.selection().size() == u64::from(model.n_items()) && model.n_items() > 0,
        "folder context menu select-all selected every item",
    );

    // 7. F6 toggles focus between main pane and comparison dual pane.
    WidgetExt::activate_action(&window, "win.comparison-pane", None).unwrap();
    until(
        || {
            descendants(window.upcast_ref())
                .into_iter()
                .any(|w| w.widget_name() == "jwm-files-comparison-list" && w.is_mapped())
        },
        "comparison dual pane mapped",
    );
    assert!(list.grab_focus());
    pump_for(60);
    assert!(!crate::comparison::has_focus(&window));
    xd(&["key", "F6"]);
    until(
        || crate::comparison::has_focus(&window),
        "F6 moved focus into comparison pane",
    );
    xd(&["key", "F6"]);
    until(
        || !crate::comparison::has_focus(&window),
        "second F6 returned focus to main pane",
    );

    println!(
        "GTK4 X11 round2 pointer evolution acceptance passed: multi-path Ctrl+Shift+C, quick-bar folder tab button, tab-strip multi-drop + double-click new tab, directory tree drop + middle-click, folder menu select-all, and F6 dual-pane focus switch"
    );
    window.close();
}

#[test]
#[ignore = "requires a private X11 display with xdotool; run in its own process"]
fn native_files_round3_comparison_rubberband_filter_bidirectional_copy_and_same_kind_select() {
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let home = fixture.0.join("home");
    let state_dir = fixture.0.join("state");
    let workspace = home.join("workspace");
    let sub_a = workspace.join("00-sub-a");
    let sub_b = workspace.join("01-sub-b");
    let dest_dir = home.join("dest-pane");
    for dir in [&home, &state_dir, &workspace, &sub_a, &sub_b, &dest_dir] {
        fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
    }
    fs::write(workspace.join("alpha.rs"), b"fn alpha() {}").unwrap();
    fs::write(workspace.join("BETA.RS"), b"fn beta() {}").unwrap();
    fs::write(workspace.join("notes.txt"), b"notes").unwrap();
    fs::write(dest_dir.join("gamma.md"), b"gamma content").unwrap();
    fs::write(dest_dir.join("delta.md"), b"delta content").unwrap();
    fs::write(dest_dir.join("other.log"), b"log content").unwrap();

    view_preferences::initialize_for_test(Some(home.clone()), Some(state_dir.clone()));
    until(view_preferences::is_idle, "view preferences loaded");

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.PointerEvolutionRound3")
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
    window.present();

    let list: gtk::ListView = named(window.upcast_ref(), "jwm-files-list");
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    until(
        || {
            window.is_mapped()
                && list.is_mapped()
                && model.n_items() == 5
                && visible_label(list.upcast_ref(), "alpha.rs").is_some()
                && visible_label(list.upcast_ref(), "BETA.RS").is_some()
        },
        "round3 workspace listing ready",
    );

    let xid = xd(&[
        "search",
        "--onlyvisible",
        "--name",
        "JWM Files · .*workspace",
    ]);
    let xid = xid.lines().next().expect("window xid").to_owned();
    xd(&["windowsize", &xid, "1320", "760"]);
    xd(&["windowmove", &xid, "40", "40"]);
    xd(&["windowfocus", "--sync", &xid]);
    pump_for(250);

    let move_to = |x: i32, y: i32| {
        xd(&[
            "mousemove",
            "--window",
            &xid,
            &x.to_string(),
            &y.to_string(),
        ]);
    };
    let pos_of = |m: &FileRowModel, name: &str| {
        (0..m.n_items())
            .find(|&pos| m.native_name_at(pos).as_deref() == Some(OsStr::new(name)))
            .expect("row position")
    };

    // 1. Select same kind / extension via Ctrl+Shift+M (case-folded .rs/.RS) and via action (folders).
    assert!(list.grab_focus());
    selection.unselect_all();
    selection.select_item(pos_of(&model, "alpha.rs"), true);
    pump_for(80);
    xd(&["key", "ctrl+shift+m"]);
    until(
        || {
            selection.selection().size() == 2
                && selection.is_selected(pos_of(&model, "alpha.rs"))
                && selection.is_selected(pos_of(&model, "BETA.RS"))
        },
        "Ctrl+Shift+M selected both alpha.rs and BETA.RS",
    );

    selection.select_item(pos_of(&model, "00-sub-a"), true);
    pump_for(60);
    WidgetExt::activate_action(&window, "win.select-same-kind", None).unwrap();
    until(
        || {
            selection.selection().size() == 2
                && selection.is_selected(pos_of(&model, "00-sub-a"))
                && selection.is_selected(pos_of(&model, "01-sub-b"))
        },
        "win.select-same-kind selected both folders",
    );

    // 2. Open comparison pane, navigate to dest_dir, verify rubber-band multi-select & empty click clear.
    WidgetExt::activate_action(&window, "win.comparison-pane", None).unwrap();
    until(
        || {
            descendants(window.upcast_ref())
                .into_iter()
                .any(|w| w.widget_name() == "jwm-files-comparison-list" && w.is_mapped())
        },
        "comparison pane mapped",
    );
    let comp_list: gtk::ListView = named(window.upcast_ref(), "jwm-files-comparison-list");
    assert!(
        comp_list.enables_rubberband(),
        "comparison list must enable rubber-band multi-selection"
    );
    let comp_selection = comp_list
        .model()
        .and_downcast::<gtk::MultiSelection>()
        .unwrap();
    let comp_model = comp_selection
        .model()
        .and_downcast::<FileRowModel>()
        .unwrap();

    let edit_path: gtk::Button = named(window.upcast_ref(), "jwm-files-comparison-edit-path");
    let path_entry: gtk::Entry = named(window.upcast_ref(), "jwm-files-comparison-path-entry");
    edit_path.emit_clicked();
    until(|| path_entry.is_mapped(), "comparison path entry mapped");
    path_entry.set_text(&dest_dir.to_string_lossy());
    path_entry.emit_by_name::<()>("activate", &[]);
    until(
        || {
            comp_model.n_items() == 3
                && visible_label(comp_list.upcast_ref(), "gamma.md").is_some()
                && visible_label(comp_list.upcast_ref(), "delta.md").is_some()
                && visible_label(comp_list.upcast_ref(), "other.log").is_some()
        },
        "comparison pane loaded dest_dir",
    );

    comp_selection.unselect_all();
    pump_for(80);
    let (rb_x0, rb_y0) = window_point(&window, &comp_list, 0.85, 0.85);
    let (rb_x1, rb_y1) = window_point(&window, &comp_list, 0.40, 0.08);
    move_to(rb_x0, rb_y0);
    pump_for(60);
    xd(&["mousedown", "1"]);
    pump_for(120);
    for step in 1..=6 {
        let sx = rb_x0 + (rb_x1 - rb_x0) * step / 6;
        let sy = rb_y0 + (rb_y1 - rb_y0) * step / 6;
        move_to(sx, sy);
        pump_for(40);
    }
    xd(&["mouseup", "1"]);
    until(
        || comp_selection.selection().size() >= 2,
        "rubber-band drag selected multiple items in comparison pane",
    );

    let (clear_x, clear_y) = window_point(&window, &comp_list, 0.50, 0.90);
    move_to(clear_x, clear_y);
    pump_for(60);
    xd(&["click", "1"]);
    until(
        || comp_selection.selection().is_empty(),
        "empty-canvas click cleared comparison selection",
    );

    // 3. Comparison live name filter via Ctrl+F and clear via Escape.
    assert!(comp_list.grab_focus());
    until(
        || crate::comparison::has_focus(&window),
        "comparison list focused",
    );
    xd(&["key", "ctrl+f"]);
    let comp_filter: gtk::SearchEntry = named(window.upcast_ref(), "jwm-files-comparison-filter");
    until(
        || comp_filter.is_visible() && comp_filter.is_mapped(),
        "Ctrl+F opened comparison live filter",
    );
    comp_filter.set_text(".md");
    until(
        || {
            comp_model.n_items() == 2
                && visible_label(comp_list.upcast_ref(), "gamma.md").is_some()
                && visible_label(comp_list.upcast_ref(), "delta.md").is_some()
        },
        "comparison live filter narrowed list to .md files",
    );
    assert!(comp_filter.grab_focus());
    pump_for(60);
    xd(&["key", "Escape"]);
    until(
        || !comp_filter.is_visible() && comp_filter.text().is_empty() && comp_model.n_items() == 3,
        "Escape cleared and closed comparison live filter",
    );

    // 4. Bidirectional one-click multi-item copy without clobbering system clipboard.
    let display = WidgetExt::display(&window);
    display.clipboard().set_text("sentinel-clipboard-keep");
    pump_for(60);

    selection.unselect_all();
    selection.select_item(pos_of(&model, "alpha.rs"), false);
    selection.select_item(pos_of(&model, "BETA.RS"), false);
    let copy_from_main: gtk::Button =
        named(window.upcast_ref(), "jwm-files-comparison-copy-from-main");
    until(
        || {
            copy_from_main.is_sensitive()
                && copy_from_main.label().as_deref() == Some("从主栏复制（2）")
        },
        "copy-from-main reflects 2 selected main items",
    );
    copy_from_main.emit_clicked();
    until(
        || {
            dest_dir.join("alpha.rs").exists()
                && dest_dir.join("BETA.RS").exists()
                && comp_model.n_items() == 5
        },
        "copy-from-main copied both .rs files into comparison pane",
    );
    assert_eq!(
        fs::read(dest_dir.join("alpha.rs")).unwrap(),
        b"fn alpha() {}"
    );
    assert_eq!(fs::read(dest_dir.join("BETA.RS")).unwrap(), b"fn beta() {}");
    assert_eq!(
        read_clipboard_text(&display),
        "sentinel-clipboard-keep",
        "copy-from-main must not overwrite system clipboard"
    );

    comp_selection.unselect_all();
    comp_selection.select_item(pos_of(&comp_model, "gamma.md"), false);
    comp_selection.select_item(pos_of(&comp_model, "delta.md"), false);
    let copy_to_main: gtk::Button = named(window.upcast_ref(), "jwm-files-comparison-copy-to-main");
    until(
        || {
            copy_to_main.is_sensitive()
                && copy_to_main.label().as_deref() == Some("复制到主栏（2）")
        },
        "copy-to-main reflects 2 selected comparison items",
    );
    copy_to_main.emit_clicked();
    until(
        || workspace.join("gamma.md").exists() && workspace.join("delta.md").exists(),
        "copy-to-main copied both .md files into main pane",
    );
    assert_eq!(
        fs::read(workspace.join("gamma.md")).unwrap(),
        b"gamma content"
    );
    assert_eq!(
        fs::read(workspace.join("delta.md")).unwrap(),
        b"delta content"
    );
    assert_eq!(
        read_clipboard_text(&display),
        "sentinel-clipboard-keep",
        "copy-to-main must not overwrite system clipboard"
    );

    println!(
        "GTK4 X11 round3 pointer evolution acceptance passed: Ctrl+Shift+M same-kind selection, comparison rubber-band + empty click clear, comparison Ctrl+F live filter, and bidirectional multi-item pane copy"
    );
    window.close();
}

#[test]
#[ignore = "requires a private X11 display with xdotool; run in its own process"]
fn native_files_round4_comparison_drag_out_context_menu_shortcuts_and_copy_names() {
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let home = fixture.0.join("home");
    let state_dir = fixture.0.join("state");
    let workspace = home.join("workspace");
    let source_pane = home.join("source-pane");
    let child_dir = source_pane.join("00-child-dir");
    for dir in [&home, &state_dir, &workspace, &source_pane, &child_dir] {
        fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
    }
    fs::write(workspace.join("base.txt"), b"base").unwrap();
    fs::write(workspace.join("extra.txt"), b"extra").unwrap();
    fs::write(source_pane.join("one.rs"), b"fn one() {}").unwrap();
    fs::write(source_pane.join("two.RS"), b"fn two() {}").unwrap();
    fs::write(source_pane.join("doc.md"), b"doc payload").unwrap();

    view_preferences::initialize_for_test(Some(home.clone()), Some(state_dir.clone()));
    until(view_preferences::is_idle, "view preferences loaded");

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.PointerEvolutionRound4")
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
    window.present();

    let list: gtk::ListView = named(window.upcast_ref(), "jwm-files-list");
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    until(
        || {
            window.is_mapped()
                && list.is_mapped()
                && model.n_items() == 2
                && visible_label(list.upcast_ref(), "base.txt").is_some()
                && visible_label(list.upcast_ref(), "extra.txt").is_some()
        },
        "round4 workspace listing ready",
    );

    let xid = xd(&[
        "search",
        "--onlyvisible",
        "--name",
        "JWM Files · .*workspace",
    ]);
    let xid = xid.lines().next().expect("window xid").to_owned();
    xd(&["windowsize", &xid, "1320", "760"]);
    xd(&["windowmove", &xid, "40", "40"]);
    xd(&["windowfocus", "--sync", &xid]);
    pump_for(250);

    let move_to = |x: i32, y: i32| {
        xd(&[
            "mousemove",
            "--window",
            &xid,
            &x.to_string(),
            &y.to_string(),
        ]);
    };
    let pos_of = |m: &FileRowModel, name: &str| {
        (0..m.n_items())
            .find(|&pos| m.native_name_at(pos).as_deref() == Some(OsStr::new(name)))
            .expect("row position")
    };
    let display = WidgetExt::display(&window);
    let op_status: gtk::Label = named(window.upcast_ref(), "jwm-files-operation-status");

    // 1. Copy item name(s) via Ctrl+Alt+C (single) and win.copy-item-name (multi).
    assert!(list.grab_focus());
    selection.select_item(pos_of(&model, "base.txt"), true);
    pump_for(80);
    xd(&["key", "ctrl+alt+c"]);
    until(
        || op_status.text().as_str() == "已复制名称。",
        "Ctrl+Alt+C copied single item name",
    );
    assert_eq!(read_clipboard_text(&display), "base.txt");

    selection.select_all();
    pump_for(60);
    WidgetExt::activate_action(&window, "win.copy-item-name", None).unwrap();
    assert_eq!(op_status.text().as_str(), "已复制 2 个名称。");
    assert_eq!(read_clipboard_text(&display), "base.txt\nextra.txt");

    // 2. Open comparison pane, navigate to source_pane, and drag multiple files OUT to Main Pane.
    WidgetExt::activate_action(&window, "win.comparison-pane", None).unwrap();
    until(
        || {
            descendants(window.upcast_ref())
                .into_iter()
                .any(|w| w.widget_name() == "jwm-files-comparison-list" && w.is_mapped())
        },
        "comparison pane mapped",
    );
    let comp_list: gtk::ListView = named(window.upcast_ref(), "jwm-files-comparison-list");
    let comp_selection = comp_list
        .model()
        .and_downcast::<gtk::MultiSelection>()
        .unwrap();
    let comp_model = comp_selection
        .model()
        .and_downcast::<FileRowModel>()
        .unwrap();

    let edit_path: gtk::Button = named(window.upcast_ref(), "jwm-files-comparison-edit-path");
    let path_entry: gtk::Entry = named(window.upcast_ref(), "jwm-files-comparison-path-entry");
    edit_path.emit_clicked();
    until(|| path_entry.is_mapped(), "comparison path entry mapped");
    path_entry.set_text(&source_pane.to_string_lossy());
    path_entry.emit_by_name::<()>("activate", &[]);
    until(
        || {
            comp_model.n_items() == 4
                && visible_label(comp_list.upcast_ref(), "one.rs").is_some()
                && visible_label(comp_list.upcast_ref(), "two.RS").is_some()
                && visible_label(comp_list.upcast_ref(), "doc.md").is_some()
        },
        "comparison pane loaded source_pane",
    );

    let comp_drag = {
        let controllers = comp_list.observe_controllers();
        (0..controllers.n_items())
            .find_map(|i| controllers.item(i)?.downcast::<gtk::DragSource>().ok())
            .expect("DragSource on comparison list")
    };
    display.clipboard().set_text("round4-keep-clipboard");
    pump_for(60);

    comp_selection.unselect_all();
    comp_selection.select_item(pos_of(&comp_model, "one.rs"), false);
    comp_selection.select_item(pos_of(&comp_model, "two.RS"), false);
    pump_for(80);
    let one_label = visible_label(comp_list.upcast_ref(), "one.rs").unwrap();
    let (sx, sy) = window_point(&window, &one_label, 0.15, 0.5);
    let (tx, ty) = window_point(&window, &list, 0.50, 0.85);
    move_to(sx, sy);
    pump_for(60);
    xd(&["mousedown", "1"]);
    pump_for(180);
    move_to(sx - 28, sy);
    until(
        || comp_drag.drag().is_some(),
        "comparison multi-file drag started",
    );
    move_to(tx, ty);
    pump_for(160);
    move_to(tx + 2, ty);
    pump_for(120);
    xd(&["mouseup", "1"]);
    until(
        || {
            comp_drag.drag().is_none()
                && workspace.join("one.rs").exists()
                && workspace.join("two.RS").exists()
        },
        "dragging multiple files out of comparison pane copied both into main pane",
    );
    assert_eq!(fs::read(workspace.join("one.rs")).unwrap(), b"fn one() {}");
    assert_eq!(fs::read(workspace.join("two.RS")).unwrap(), b"fn two() {}");
    assert_eq!(
        read_clipboard_text(&display),
        "round4-keep-clipboard",
        "comparison drag-out must not overwrite clipboard"
    );

    // 3. Comparison keyboard shortcuts: Ctrl+A, Ctrl+Shift+A, Ctrl+Shift+M, Ctrl+Shift+C, Ctrl+Alt+C, Alt+Up, Alt+Left.
    assert!(comp_list.grab_focus());
    until(
        || crate::comparison::has_focus(&window),
        "comparison list focused for shortcuts",
    );
    xd(&["key", "ctrl+a"]);
    until(
        || comp_selection.selection().size() == 4,
        "Ctrl+A selected all 4 items in comparison pane",
    );
    xd(&["key", "ctrl+shift+a"]);
    until(
        || comp_selection.selection().is_empty(),
        "Ctrl+Shift+A cleared comparison selection",
    );
    let main_selection = selection.selection().copy();
    xd(&["key", "ctrl+alt+z"]);
    until(
        || comp_selection.selection().size() == 4,
        "comparison restores the cleared bulk selection",
    );
    xd(&["key", "ctrl+alt+z"]);
    until(
        || comp_selection.selection().is_empty(),
        "comparison restore toggles back",
    );
    assert!(selection.selection().equals(&main_selection));
    comp_selection.select_item(pos_of(&comp_model, "one.rs"), true);
    pump_for(60);
    xd(&["key", "ctrl+shift+m"]);
    until(
        || {
            comp_selection.selection().size() == 2
                && comp_selection.is_selected(pos_of(&comp_model, "one.rs"))
                && comp_selection.is_selected(pos_of(&comp_model, "two.RS"))
        },
        "Ctrl+Shift+M selected both .rs/.RS files in comparison pane",
    );
    xd(&["key", "ctrl+alt+z"]);
    until(
        || {
            comp_selection.selection().size() == 1
                && comp_selection.is_selected(pos_of(&comp_model, "one.rs"))
        },
        "comparison same-kind expansion restores its original row",
    );
    xd(&["key", "ctrl+alt+z"]);
    until(
        || comp_selection.selection().size() == 2,
        "comparison same-kind expansion reapplies",
    );
    xd(&["key", "ctrl+shift+c"]);
    until(
        || op_status.text().as_str() == "已复制 2 个完整路径。",
        "Ctrl+Shift+C copied both comparison full paths",
    );
    let expected_paths = format!(
        "{}\n{}",
        source_pane.join("one.rs").display(),
        source_pane.join("two.RS").display()
    );
    assert_eq!(read_clipboard_text(&display), expected_paths);

    xd(&["key", "ctrl+alt+c"]);
    until(
        || op_status.text().as_str() == "已复制 2 个名称。",
        "Ctrl+Alt+C copied both comparison item names",
    );
    assert_eq!(read_clipboard_text(&display), "one.rs\ntwo.RS");

    xd(&["key", "alt+Up"]);
    until(
        || {
            visible_label(comp_list.upcast_ref(), "▸ source-pane").is_some()
                && window
                    .title()
                    .as_deref()
                    .is_some_and(|t| t.ends_with("workspace"))
        },
        "Alt+Up navigated comparison pane to parent while keeping main pane at workspace",
    );
    let after_navigation = comp_selection.selection().copy();
    assert!(comp_list.grab_focus());
    xd(&["key", "ctrl+alt+z"]);
    pump_for(80);
    assert!(
        comp_selection.selection().equals(&after_navigation),
        "old comparison indices expire after navigation"
    );
    assert!(comp_list.grab_focus());
    pump_for(60);
    xd(&["key", "alt+Left"]);
    until(
        || {
            comp_model.n_items() == 4
                && visible_label(comp_list.upcast_ref(), "doc.md").is_some()
                && visible_label(comp_list.upcast_ref(), "▸ 00-child-dir").is_some()
        },
        "Alt+Left navigated comparison pane back to source_pane",
    );

    // 4. Comparison right-click context menu: copy-to-main & open-in-tab.
    let comp_menu = || {
        descendants(window.upcast_ref())
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::PopoverMenu>().ok())
            .find(|m| m.widget_name() == "jwm-files-comparison-menu" && m.is_visible())
    };
    let doc_label = visible_label(comp_list.upcast_ref(), "doc.md").unwrap();
    let (dx, dy) = window_point(&window, &doc_label, 0.25, 0.5);
    move_to(dx, dy);
    pump_for(60);
    xd(&["click", "3"]);
    until(
        || comp_menu().is_some(),
        "comparison row context menu opened for doc.md",
    );
    let menu = comp_menu().unwrap();
    assert!(menu.activate_action("comp.copy-to-main", None).is_ok());
    menu.popdown();
    until(
        || comp_menu().is_none() && workspace.join("doc.md").exists(),
        "comparison context menu copy-to-main copied doc.md into workspace",
    );
    assert_eq!(fs::read(workspace.join("doc.md")).unwrap(), b"doc payload");

    until(
        || menu.menu_model().is_none(),
        "closed menu released its previous model",
    );
    assert_eq!(menu.parent().as_ref(), Some(comp_list.upcast_ref()));
    assert!(menu.activate_action("comp.copy-to-main", None).is_err());

    let tab_bar: gtk::Box = named(window.upcast_ref(), "jwm-files-tab-bar");
    let tab_count = || {
        descendants(tab_bar.upcast_ref())
            .into_iter()
            .filter(|w| w.has_css_class("jwm-tab-item"))
            .count()
    };
    let tabs_before = tab_count();
    let child_label = visible_label(comp_list.upcast_ref(), "▸ 00-child-dir").unwrap();
    let (cx, cy) = window_point(&window, &child_label, 0.25, 0.5);
    move_to(cx, cy);
    pump_for(60);
    xd(&["click", "3"]);
    until(
        || comp_menu().is_some(),
        "comparison row context menu opened for 00-child-dir",
    );
    assert_eq!(comp_menu().as_ref(), Some(&menu), "reuse the native popup");
    assert!(menu.activate_action("comp.open-in-tab", None).is_ok());
    menu.popdown();
    until(
        || {
            comp_menu().is_none()
                && tab_count() == tabs_before + 1
                && window
                    .title()
                    .as_deref()
                    .is_some_and(|t| t.contains("00-child-dir"))
        },
        "comparison context menu open-in-tab opened 00-child-dir in a new tab",
    );

    println!(
        "GTK4 X11 round4 pointer evolution acceptance passed: Ctrl+Alt+C copy-item-name, comparison multi-file drag-out to main pane, comparison keyboard shortcuts (Ctrl+A/Shift+A/Shift+M/Shift+C/Alt+C/Alt+Up/Alt+Left), and comparison right-click context menu"
    );
    window.close();
}

#[test]
#[ignore = "requires a private X11 display with xdotool; run in its own process"]
fn native_terminal_arguments_copy_keeps_exact_bytes_across_views_and_text_focus() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    gtk::init().unwrap();
    let fixture = Fixture::new();
    let home = fixture.0.join("home");
    let state_dir = fixture.0.join("state");
    let workspace = home.join("terminal arguments");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir(&state_dir).unwrap();
    let names = [
        OsString::from("plain.txt"),
        OsString::from("quote ' dollar $(printf expanded).txt"),
        OsString::from("line\nbreak.txt"),
        OsString::from_vec(b"native-\x80\n'\\.txt".to_vec()),
    ];
    for name in &names {
        fs::write(workspace.join(name), b"synthetic filename fixture").unwrap();
    }
    view_preferences::initialize_for_test(Some(home.clone()), Some(state_dir.clone()));
    until(
        view_preferences::is_idle,
        "terminal argument preferences loaded",
    );
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.TerminalArgumentsAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::ClipboardState::with_operations(
        crate::copy_operations::Client::for_profile(&home, Some(state_dir)),
    );
    crate::open_window(&app, &workspace, &home, &[], &buffer);
    let window = app.windows()[0]
        .clone()
        .downcast::<gtk::ApplicationWindow>()
        .unwrap();
    let list: gtk::ListView = named(window.upcast_ref(), "jwm-files-list");
    let grid: gtk::GridView = named(window.upcast_ref(), "jwm-files-grid");
    let selected = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let rows = selected.model().and_downcast::<FileRowModel>().unwrap();
    let status: gtk::Label = named(window.upcast_ref(), "jwm-files-operation-status");
    until(
        || window.is_mapped() && rows.n_items() == 4,
        "terminal argument fixture committed",
    );
    let xid = xd(&[
        "search",
        "--onlyvisible",
        "--name",
        "JWM Files · .*terminal arguments",
    ]);
    let xid = xid.lines().next().unwrap();
    xd(&["windowfocus", "--sync", xid]);
    let display = WidgetExt::display(&window);
    let plain = (0..rows.n_items())
        .find(|&index| rows.native_name_at(index).as_ref() == Some(&names[0]))
        .unwrap();
    selected.select_item(plain, true);
    WidgetExt::activate_action(&window, "win.copy-file", None).unwrap();
    until(
        || !copy_ui::clipboard_source_paths(&buffer).is_empty(),
        "file clipboard captured before text export",
    );
    let file_clipboard = copy_ui::clipboard_source_paths(&buffer);
    let verify_arguments = |model: &FileRowModel, selection: &gtk::MultiSelection| {
        let text = read_clipboard_text(&display);
        assert!(!text.contains(['\n', '\r', '\t']));
        let expected: Vec<_> = selection::positions(&selection.selection())
            .flat_map(|index| {
                let path = workspace.join(model.native_name_at(index).unwrap());
                let mut bytes = path.as_os_str().as_encoded_bytes().to_vec();
                bytes.push(0);
                bytes
            })
            .collect();
        let output = Command::new("bash")
            .args([
                "--noprofile",
                "--norc",
                "-c",
                &format!("printf '%s\\0' {text}"),
            ])
            .env("BASH_ENV", "/dev/null")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            output.stdout, expected,
            "clipboard exports shell words with exact native bytes"
        );
        assert_eq!(copy_ui::clipboard_source_paths(&buffer), file_clipboard);
    };
    for icons in [false, true] {
        WidgetExt::activate_action(
            &window,
            if icons {
                "win.show-grid"
            } else {
                "win.show-list"
            },
            None,
        )
        .unwrap();
        until(
            || {
                if icons {
                    grid.is_mapped()
                } else {
                    list.is_mapped()
                }
            },
            "terminal export view mapped",
        );
        selected.select_all();
        assert!(if icons {
            grid.grab_focus()
        } else {
            list.grab_focus()
        });
        display.clipboard().set_text("terminal export sentinel");
        status.set_text("waiting for terminal export");
        xd(&["key", "--clearmodifiers", "ctrl+alt+shift+c"]);
        until(
            || status.text().as_str() == "已复制 4 个终端参数（Bash/Zsh）。",
            "physical terminal export shortcut",
        );
        verify_arguments(&rows, &selected);
    }
    display.clipboard().set_text("text editor sentinel");
    WidgetExt::activate_action(&window, "win.location", None).unwrap();
    let address = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    address.set_text("editable address");
    assert!(address.grab_focus());
    xd(&["key", "--clearmodifiers", "ctrl+alt+shift+c"]);
    pump_for(100);
    assert_eq!(address.text(), "editable address");
    assert_eq!(read_clipboard_text(&display), "text editor sentinel");
    xd(&["key", "Escape"]);
    pump_for(100);

    WidgetExt::activate_action(&window, "win.comparison-pane", None).unwrap();
    until(
        || {
            descendants(window.upcast_ref()).into_iter().any(|widget| {
                widget.widget_name() == "jwm-files-comparison-list" && widget.is_mapped()
            })
        },
        "comparison terminal export view mapped",
    );
    let comparison: gtk::ListView = named(window.upcast_ref(), "jwm-files-comparison-list");
    let comparison_selection = comparison
        .model()
        .and_downcast::<gtk::MultiSelection>()
        .unwrap();
    let comparison_rows = comparison_selection
        .model()
        .and_downcast::<FileRowModel>()
        .unwrap();
    let edit: gtk::Button = named(window.upcast_ref(), "jwm-files-comparison-edit-path");
    edit.emit_clicked();
    let address: gtk::Entry = named(window.upcast_ref(), "jwm-files-comparison-path-entry");
    address.set_text(&workspace.to_string_lossy());
    address.emit_activate();
    until(
        || comparison.is_mapped() && comparison_rows.n_items() == 4,
        "comparison export fixture ready",
    );
    comparison_selection.select_all();
    assert!(comparison.grab_focus());
    display.clipboard().set_text("comparison export sentinel");
    status.set_text("waiting for comparison export");
    xd(&["key", "--clearmodifiers", "ctrl+alt+shift+c"]);
    until(
        || status.text().as_str() == "已复制 4 个终端参数（Bash/Zsh）。",
        "comparison terminal export shortcut",
    );
    verify_arguments(&comparison_rows, &comparison_selection);
    WidgetExt::activate_action(&window, "win.comparison-pane", None).unwrap();

    for index in 0..129 {
        fs::write(
            workspace.join(format!("limit-{index:03}.txt")),
            b"limit fixture",
        )
        .unwrap();
    }
    WidgetExt::activate_action(&window, "win.refresh", None).unwrap();
    until(|| rows.n_items() == 133, "over-limit directory committed");
    selected.select_all();
    assert!(grid.grab_focus());
    display.clipboard().set_text("limit sentinel");
    xd(&["key", "--clearmodifiers", "ctrl+alt+shift+c"]);
    until(
        || status.text().contains("128"),
        "terminal export retains the batch limit",
    );
    assert_eq!(read_clipboard_text(&display), "limit sentinel");
    assert_eq!(copy_ui::clipboard_source_paths(&buffer), file_clipboard);
    window.close();
}

#[test]
#[ignore = "requires a private X11 display with xdotool; run in its own process"]
fn native_grid_modified_marquee_preserves_original_selection_and_exact_tile_bounds() {
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let home = fixture.0.join("home");
    let state_dir = fixture.0.join("state");
    let workspace = home.join("modified-marquee");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir(&state_dir).unwrap();
    for name in [
        "alpha.txt",
        "beta.txt",
        "delta.txt",
        "gamma.txt",
        "omega.txt",
    ] {
        fs::write(workspace.join(name), b"selection fixture").unwrap();
    }
    view_preferences::initialize_for_test(Some(home.clone()), Some(state_dir.clone()));
    until(
        view_preferences::is_idle,
        "modified selection preferences loaded",
    );
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.ModifiedMarqueeAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::ClipboardState::with_operations(
        crate::copy_operations::Client::for_profile(&home, Some(state_dir)),
    );
    crate::open_window(&app, &workspace, &home, &[], &buffer);
    let window = app.windows()[0]
        .clone()
        .downcast::<gtk::ApplicationWindow>()
        .unwrap();
    window.set_default_size(1280, 760);
    window.present();
    let grid: gtk::GridView = named(window.upcast_ref(), "jwm-files-grid");
    let selected = grid.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let rows = selected.model().and_downcast::<FileRowModel>().unwrap();
    WidgetExt::activate_action(&window, "win.show-grid", None).unwrap();
    grid.set_max_columns(5);
    grid.set_min_columns(5);
    until(
        || {
            grid.is_mapped()
                && rows.n_items() == 5
                && visible_label(grid.upcast_ref(), "omega.txt").is_some()
        },
        "modified selection grid ready",
    );
    let xid = xd(&[
        "search",
        "--onlyvisible",
        "--name",
        "JWM Files · .*modified-marquee",
    ]);
    let xid = xid.lines().next().unwrap();
    xd(&["windowsize", xid, "1280", "760"]);
    xd(&["windowfocus", "--sync", xid]);
    pump_for(200);
    let source = {
        let controllers = grid.observe_controllers();
        (0..controllers.n_items())
            .find_map(|i| controllers.item(i)?.downcast::<gtk::DragSource>().ok())
            .unwrap()
    };
    let move_to = |x: i32, y: i32| {
        xd(&["mousemove", "--window", xid, &x.to_string(), &y.to_string()]);
    };
    let seed = || {
        selected.unselect_all();
        for name in ["alpha.txt", "gamma.txt"] {
            let index = (0..rows.n_items())
                .find(|&index| rows.native_name_at(index).as_deref() == Some(OsStr::new(name)))
                .unwrap();
            selected.select_item(index, false);
        }
    };
    let points = || {
        let tile = |name| {
            visible_label(grid.upcast_ref(), name)
                .unwrap()
                .parent()
                .unwrap()
        };
        let beta = tile("beta.txt");
        let delta = tile("delta.txt");
        let alpha = tile("alpha.txt");
        let (right, top) = window_point(&window, &beta, 1.0, 0.0);
        let (_, bottom) = window_point(&window, &beta, 1.0, 1.0);
        let (left, _) = window_point(&window, &delta, 0.0, 0.0);
        assert!(left - right > 12);
        let start = (left - 5, (top + bottom) / 2);
        let (ax, ay) = window_point(&window, &alpha, 0.0, 0.0);
        (start, (ax + 2, ay + 2), (start.0, bottom + 30))
    };
    let drag = |modifiers: &[&str], reverse: bool, early_release: bool, empty: bool| {
        let (mut start, mut end, gap_end) = points();
        if empty {
            end = gap_end;
        }
        if reverse {
            std::mem::swap(&mut start, &mut end);
        }
        move_to(start.0, start.1);
        pump_for(60);
        for modifier in modifiers {
            xd(&["keydown", modifier]);
        }
        xd(&["mousedown", "1"]);
        pump_for(80);
        for step in 1..=10 {
            let t = step as f32 / 10.0;
            move_to(
                (start.0 as f32 + (end.0 - start.0) as f32 * t).round() as i32,
                (start.1 as f32 + (end.1 - start.1) as f32 * t).round() as i32,
            );
            pump_for(25);
            assert!(
                source.drag().is_none(),
                "modified drag belongs to selection"
            );
        }
        if early_release {
            for modifier in modifiers.iter().rev() {
                xd(&["keyup", modifier]);
            }
            pump_for(30);
        }
        xd(&["mouseup", "1"]);
        if !early_release {
            for modifier in modifiers.iter().rev() {
                xd(&["keyup", modifier]);
            }
        }
        pump_for(100);
    };
    for reverse in [false, true] {
        for (modifiers, expected) in [
            (
                &["Shift_L"][..],
                &["alpha.txt", "beta.txt", "gamma.txt"][..],
            ),
            (&["Control_L"][..], &["beta.txt", "gamma.txt"][..]),
            (
                &["Control_L", "Shift_L"][..],
                &["beta.txt", "gamma.txt"][..],
            ),
        ] {
            seed();
            drag(modifiers, reverse, false, false);
            assert_eq!(selected_names(&selected, &rows), expected);
            seed();
            drag(modifiers, false, true, true);
            assert_eq!(
                selected_names(&selected, &rows),
                ["alpha.txt", "gamma.txt"],
                "zero tile hits must preserve the complete original set"
            );
        }
    }
    seed();
    drag(&["Control_L"], false, true, false);
    assert_eq!(
        selected_names(&selected, &rows),
        ["beta.txt", "gamma.txt"],
        "releasing Ctrl before the mouse must preserve the initial toggle mode"
    );

    seed();
    let (start, end, _) = points();
    move_to(start.0, start.1);
    xd(&["mousedown", "1"]);
    pump_for(60);
    xd(&["keydown", "Control_L"]);
    move_to(end.0, end.1);
    pump_for(80);
    xd(&["mouseup", "1"]);
    xd(&["keyup", "Control_L"]);
    pump_for(100);
    assert_eq!(
        selected_names(&selected, &rows),
        ["alpha.txt", "beta.txt"],
        "adding Ctrl after the mouse press must not reinterpret a replacement drag"
    );

    let click = |name, modifiers: &[&str]| {
        let label = visible_label(grid.upcast_ref(), name).unwrap();
        let (x, y) = window_point(&window, &label, 0.5, 0.5);
        move_to(x, y);
        pump_for(60);
        for modifier in modifiers {
            xd(&["keydown", modifier]);
        }
        xd(&["click", "1"]);
        for modifier in modifiers.iter().rev() {
            xd(&["keyup", modifier]);
        }
        pump_for(100);
    };
    click("delta.txt", &[]);
    assert_eq!(selected_names(&selected, &rows), ["delta.txt"]);
    click("beta.txt", &["Control_L"]);
    assert_eq!(selected_names(&selected, &rows), ["beta.txt", "delta.txt"]);
    click("beta.txt", &["Control_L"]);
    assert_eq!(selected_names(&selected, &rows), ["delta.txt"]);
    click("alpha.txt", &[]);
    click("delta.txt", &["Shift_L"]);
    assert_eq!(
        selected_names(&selected, &rows),
        ["alpha.txt", "beta.txt", "delta.txt"]
    );
    assert!(grid.grab_focus());
    xd(&["key", "ctrl+a"]);
    until(
        || selected.selection().size() == 5,
        "Ctrl+A still owns keyboard selection",
    );

    // Replacing the selection model while a native sequence is active must
    // retire both the old index geometry and its captured selection.
    let (start, end, _) = points();
    move_to(start.0, start.1);
    xd(&["keydown", "Control_L"]);
    xd(&["mousedown", "1"]);
    pump_for(80);
    move_to(end.0, end.1);
    pump_for(80);
    let replacement = gtk::MultiSelection::new(Some(rows.clone()));
    grid.set_model(Some(&replacement));
    replacement.select_item(4, true);
    xd(&["mouseup", "1"]);
    xd(&["keyup", "Control_L"]);
    pump_for(100);
    assert_eq!(
        selected_names(&replacement, &rows),
        ["omega.txt"],
        "an old gesture must not overwrite the replacement model's selection"
    );
    grid.set_model(Some(&selected));
    assert_eq!(fs::read_dir(&workspace).unwrap().count(), 5);
    window.close();
}

#[test]
#[ignore = "requires a private X11 display with xdotool; run in its own process"]
fn native_grid_rubberband_autoscroll_keeps_anchor_and_columns() {
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let home = fixture.0.join("home");
    let state_dir = fixture.0.join("state");
    let workspace = home.join("autoscroll");
    fs::create_dir_all(&workspace).unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&state_dir)
        .unwrap();
    for index in 0..400 {
        fs::write(
            workspace.join(format!("item-{index:03}.txt")),
            b"scroll fixture",
        )
        .unwrap();
    }
    view_preferences::initialize_for_test(Some(home.clone()), Some(state_dir.clone()));
    until(
        view_preferences::is_idle,
        "autoscroll view preferences loaded",
    );
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.GridAutoscrollAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::ClipboardState::with_operations(
        crate::copy_operations::Client::for_profile(&home, Some(state_dir)),
    );
    crate::open_window(&app, &workspace, &home, &[], &buffer);
    let window = app.windows()[0]
        .clone()
        .downcast::<gtk::ApplicationWindow>()
        .unwrap();
    window.set_default_size(1280, 760);
    window.present();
    let grid: gtk::GridView = named(window.upcast_ref(), "jwm-files-grid");
    let selected = grid.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let rows = selected.model().and_downcast::<FileRowModel>().unwrap();
    WidgetExt::activate_action(&window, "win.show-grid", None).unwrap();
    grid.set_max_columns(5);
    grid.set_min_columns(5);
    until(
        || {
            grid.is_mapped()
                && rows.n_items() == 400
                && visible_label(grid.upcast_ref(), "item-003.txt").is_some()
        },
        "autoscroll grid ready",
    );
    let xid = xd(&[
        "search",
        "--onlyvisible",
        "--name",
        "JWM Files · .*autoscroll",
    ]);
    let xid = xid.lines().next().unwrap();
    xd(&["windowsize", xid, "1280", "760"]);
    xd(&["windowfocus", "--sync", xid]);
    pump_for(250);
    let scroll = grid
        .ancestor(gtk::ScrolledWindow::static_type())
        .and_downcast::<gtk::ScrolledWindow>()
        .unwrap();
    let adjustment = scroll.vadjustment();
    assert!(adjustment.upper() > adjustment.page_size() * 3.0);
    assert_eq!(adjustment.value(), 0.0);
    let tile = |index| {
        visible_label(grid.upcast_ref(), &format!("item-{index:03}.txt"))
            .unwrap()
            .parent()
            .unwrap()
    };
    let second = tile(1);
    let third = tile(2);
    let fourth = tile(3);
    let (third_right, row_top) = window_point(&window, &third, 1.0, 0.0);
    let (fourth_left, _) = window_point(&window, &fourth, 0.0, 0.0);
    let (_, row_bottom) = window_point(&window, &third, 1.0, 1.0);
    let (end_x, _) = window_point(&window, &second, 0.0, 0.0);
    let (_, viewport_top) = window_point(&window, &scroll, 0.0, 0.0);
    let (_, viewport_bottom) = window_point(&window, &scroll, 1.0, 1.0);
    assert!(
        fourth_left - third_right > 12,
        "start inside real inter-tile whitespace"
    );
    let (start_x, start_y) = (fourth_left - 5, (row_top + row_bottom) / 2);
    let (end_x, end_y) = (end_x + 2, viewport_bottom - 5);
    let initially_visible_max = descendants(grid.upcast_ref())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::Label>().ok())
        .filter(|label| label.is_mapped())
        .filter(|label| {
            let (_, top) = window_point(&window, label, 0.0, 0.0);
            let (_, bottom) = window_point(&window, label, 1.0, 1.0);
            top < viewport_bottom && bottom > viewport_top
        })
        .filter_map(|label| {
            label
                .text()
                .strip_prefix("item-")
                .and_then(|text| text.strip_suffix(".txt"))
                .and_then(|text| text.parse::<u32>().ok())
        })
        .max()
        .expect("initial visible file indices");
    assert!(initially_visible_max < 399);
    let move_to = |x: i32, y: i32| {
        xd(&["mousemove", "--window", xid, &x.to_string(), &y.to_string()]);
    };
    for modifier in [None, Some("Shift_L"), Some("Control_L")] {
        adjustment.set_value(0.0);
        until(
            || {
                adjustment.value() == 0.0
                    && visible_label(grid.upcast_ref(), "item-001.txt").is_some()
            },
            "opening rows rebound for the next scroll gesture",
        );
        pump_for(100);
        selected.unselect_all();
        if modifier.is_some() {
            selected.select_item(1, false);
            selected.select_item(399, false);
        }
        move_to(start_x, start_y);
        pump_for(60);
        if let Some(modifier) = modifier {
            xd(&["keydown", modifier]);
        }
        xd(&["mousedown", "1"]);
        pump_for(100);
        for step in 1..=12 {
            let t = step as f32 / 12.0;
            move_to(
                (start_x as f32 + (end_x - start_x) as f32 * t).round() as i32,
                (start_y as f32 + (end_y - start_y) as f32 * t).round() as i32,
            );
            pump_for(30);
        }
        // Only the native drag advances the viewport during this gesture.
        until(
            || adjustment.value() >= adjustment.page_size(),
            "native edge autoscroll covered at least one page",
        );
        xd(&["mouseup", "1"]);
        if let Some(modifier) = modifier {
            xd(&["keyup", modifier]);
        }
        pump_for(100);
        let positions: Vec<_> = selection::positions(&selected.selection()).collect();
        assert_eq!(
            positions.contains(&1),
            modifier != Some("Control_L"),
            "first-row tile uses the opening selection and modifier: {positions:?}"
        );
        assert!(positions.contains(&2));
        assert!(
            positions
                .iter()
                .any(|&pos| pos > initially_visible_max + 5 && pos != 399)
        );
        assert_eq!(
            positions.contains(&399),
            modifier.is_some(),
            "modified marquee preserves the original selection beyond the visited pages"
        );
        assert!(
            positions
                .iter()
                .all(|pos| matches!(pos % 5, 1 | 2) || (modifier.is_some() && *pos == 399)),
            "marquee may select only columns two and three plus original distant files, got {positions:?}"
        );
    }
    assert_eq!(rows.n_items(), 400);
    window.close();
}
