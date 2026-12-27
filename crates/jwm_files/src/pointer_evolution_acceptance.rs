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
fn until(mut ready: impl FnMut() -> bool, reason: &str) {
    let deadline = Instant::now() + Duration::from_secs(12);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "pointer evolution acceptance timed out: {reason}"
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

    // 5. GridView rubber-band selection + empty-space click clear.
    WidgetExt::activate_action(&window, "win.show-grid", None).unwrap();
    until(
        || grid.is_mapped() && visible_label(grid.upcast_ref(), "alpha.txt").is_some(),
        "GridView mapped",
    );
    selection.unselect_all();
    pump_for(80);
    let (g_start_x, g_start_y) = window_point(&window, &grid, 0.88, 0.72);
    let g_alpha = visible_label(grid.upcast_ref(), "alpha.txt").unwrap();
    let (g_end_x, g_end_y) = window_point(&window, &g_alpha, 0.5, 0.5);
    move_to(g_start_x, g_start_y);
    pump_for(60);
    xd(&["mousedown", "1"]);
    pump_for(120);
    for step in 1..=8 {
        let t = step as f32 / 8.0;
        let mx = (g_start_x as f32 + (g_end_x - g_start_x) as f32 * t).round() as i32;
        let my = (g_start_y as f32 + (g_end_y - g_start_y) as f32 * t).round() as i32;
        move_to(mx, my);
        pump_for(30);
    }
    xd(&["mouseup", "1"]);
    until(
        || selection.selection().size() >= 2,
        "GridView rubber-band selected multiple tiles",
    );
    move_to(g_start_x, g_start_y);
    pump_for(50);
    xd(&["click", "1"]);
    until(
        || selection.selection().is_empty(),
        "clicking empty space in GridView cleared selection",
    );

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
    let crumb_a = visible_label(list.upcast_ref(), "crumb-a.txt").unwrap();
    let loc_bar: gtk::Stack = named(window.upcast_ref(), "jwm-files-location-bar");
    let find_workspace_crumb = || {
        descendants(loc_bar.upcast_ref())
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Button>().ok())
            .find(|b| {
                b.is_mapped()
                    && b.compute_bounds(&window).is_some()
                    && descendants(b.upcast_ref())
                        .into_iter()
                        .filter_map(|w| w.downcast::<gtk::Label>().ok())
                        .any(|l| l.text().as_str() == "workspace")
            })
    };
    until(
        || find_workspace_crumb().is_some(),
        "workspace breadcrumb button mapped and allocated",
    );
    let workspace_crumb = find_workspace_crumb().expect("workspace breadcrumb button");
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
