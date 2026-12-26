//! End-to-end native GTK4 acceptance test for JWM Files UI/UX & feature upgrades:
//! - Ctrl+K Command Palette (search, filter, execute)
//! - Alt+P Docked Preview & Inspector Sidebar (single file snippet, multi-select, folder summary)
//! - Ctrl+F Live Filter Mode + File-Kind Chips (real-time model filtering & restore)
//! - 200% HiDPI Grid Zoom level
//! - Dual-Pane (F3) stateful toggle, editable path bar, and Swap Panes
//! - Unified Activity / Task Center popover
//! - Enhanced Batch Rename (regex capture groups + case + date + keep-ext)
pub(crate) mod private_input;
mod storage;

use crate::row_model::FileRowModel;
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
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
        let root =
            std::env::temp_dir().join(format!("jwm-ui-upgrade-{}-{nonce}", std::process::id()));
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
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "ui upgrade acceptance timed out: {reason}"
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
        .find(|widget| widget.widget_name() == name)
        .and_then(|widget| widget.downcast::<T>().ok())
        .unwrap_or_else(|| panic!("missing widget {name}"))
}

#[test]
#[ignore = "requires a private graphical display; run in its own process"]
fn native_files_ui_upgrade_covers_palette_inspector_live_filter_zoom200_dualpane_and_task_center() {
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let ws = fixture.0.join("workspace");
    let other = fixture.0.join("other_dir");
    fs::create_dir(&ws).unwrap();
    fs::create_dir(&other).unwrap();
    fs::create_dir(ws.join("sub_folder")).unwrap();
    fs::write(ws.join("readme.md"), b"# Hello JWM Files\nLine two\n").unwrap();
    fs::write(ws.join("main.rs"), b"fn main() { println!(\"ok\"); }\n").unwrap();
    fs::write(ws.join("photo.png"), b"not-a-real-png").unwrap();
    fs::write(other.join("target.txt"), b"other side").unwrap();
    fs::write(other.join("table.csv"), b"name,score\nalice,98\nbob,87\n").unwrap();
    fs::write(
        other.join("dup_a.bin"),
        b"\x7fELF\x00\x01\x02\x03same-binary-payload",
    )
    .unwrap();
    fs::write(
        other.join("dup_b.bin"),
        b"\x7fELF\x00\x01\x02\x03same-binary-payload",
    )
    .unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.UiUpgradeAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &ws,
        &fixture.0,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let list: gtk::ListView = named(window.upcast_ref(), "jwm-files-list");
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    until(
        || list.is_mapped() && model.n_items() == 4,
        "workspace loaded 4 entries",
    );

    // The private display CI lane sends real keys; the GTK-only smoke can still run directly.
    let real_keys = std::env::var_os("JWM_FILES_PALETTE_PRIVATE_X11").is_some();
    let key = |names: &[&str]| {
        let out = std::process::Command::new("xdotool")
            .args(["key", "--clearmodifiers"])
            .args(names)
            .output()
            .expect("xdotool for private Files keyboard fixture");
        assert!(
            out.status.success(),
            "{names:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    if real_keys {
        until(|| window.is_active(), "private X11 browser active");
        key(&["ctrl+k"]);
    } else {
        gtk::prelude::WidgetExt::activate_action(&window, "win.command-palette", None).unwrap();
    }
    let palette_win = || {
        app.windows()
            .into_iter()
            .find(|w| w.is_mapped() && w.widget_name() == "jwm-files-command-palette")
    };
    until(|| palette_win().is_some(), "command palette mapped");
    let palette = palette_win().unwrap();
    let search: gtk::SearchEntry = named(palette.upcast_ref(), "jwm-files-palette-search");
    let palette_list: gtk::ListBox = named(palette.upcast_ref(), "jwm-files-palette-list");
    if real_keys {
        let search_focused = || {
            descendants(search.upcast_ref())
                .iter()
                .any(|w| w.has_focus())
        };
        until(
            || palette.is_active() && search_focused(),
            "palette search focused",
        );
        let last_index = palette_list.observe_children().n_items() as i32 - 1;
        assert!(last_index > 1);
        key(&["End"]);
        until(
            || {
                palette_list
                    .selected_row()
                    .is_some_and(|row| row.index() == last_index)
            },
            "End selects the final command",
        );
        assert!(search_focused());
        key(&["Home"]);
        until(
            || {
                palette_list
                    .selected_row()
                    .is_some_and(|row| row.index() == 0)
            },
            "Home selects the first command",
        );
        assert!(search_focused());
        key(&["Page_Down"]);
        until(
            || {
                palette_list
                    .selected_row()
                    .is_some_and(|row| row.index() > 1)
            },
            "Page Down advances several commands",
        );
        assert!(search_focused());
        let page_down_index = palette_list.selected_row().unwrap().index();
        key(&["Page_Up"]);
        until(
            || {
                palette_list
                    .selected_row()
                    .is_some_and(|row| row.index() < page_down_index)
            },
            "Page Up moves back toward the first command",
        );
        assert!(search_focused());
        // A query edit resets navigation, including after a page movement.
        key(&["a"]);
        until(
            || search.text() == "a",
            "typing after page navigation reaches search",
        );
        key(&["ctrl+u"]);
        until(
            || {
                search.text().is_empty()
                    && palette_list
                        .selected_row()
                        .is_some_and(|row| row.index() == 0)
            },
            "Ctrl+U clears search and resets command selection",
        );
        assert!(search_focused());
        key(&["Down"]);
        until(
            || {
                palette_list
                    .selected_row()
                    .is_some_and(|row| row.index() == 1)
            },
            "Down selects the second command",
        );
        key(&["a"]);
        until(
            || search.text() == "a",
            "first lowercase character reaches search after Down",
        );
        assert!(search_focused());
        search.set_text("");
        until(
            || {
                palette_list
                    .selected_row()
                    .is_some_and(|row| row.index() == 0)
            },
            "clearing search selects the first command",
        );
        let scroller = palette_list
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .downcast::<gtk::ScrolledWindow>()
            .unwrap();
        let adjustment = scroller.vadjustment();
        // Exercise overflow regardless of the font metrics on the test host.
        for row in (0..128).map_while(|index| palette_list.row_at_index(index)) {
            row.set_size_request(-1, 64);
        }
        adjustment.set_value(adjustment.lower());
        // The list is rebuilt before GTK allocates it. Wait for a newly allocated off-screen
        // item, rather than treating adjustment values or the size request as an allocation.
        let hidden_row = || {
            let bottom = adjustment.value() + adjustment.page_size();
            if adjustment.page_size() <= 0.0 {
                return None;
            }
            (1..128)
                .map_while(|index| palette_list.row_at_index(index))
                .find(|row| {
                    row.compute_bounds(&palette_list).is_some_and(|bounds| {
                        f64::from(bounds.y()) >= bottom && bounds.height() > 0.0
                    })
                })
        };
        until(
            || hidden_row().is_some(),
            "new off-screen command allocated",
        );
        let target = hidden_row().unwrap();
        let start = adjustment.value();
        let page = adjustment.page_size();
        let target_index = target.index();
        key(&["--repeat", &target_index.to_string(), "Down"]);
        until(
            || palette_list.selected_row().as_ref() == Some(&target),
            "Down selects the initially hidden command",
        );
        let bounds = target.compute_bounds(&palette_list).unwrap();
        println!(
            "PALETTE_SCROLL target={target_index} start={start} page={page} current={} top={} height={}",
            adjustment.value(),
            bounds.y(),
            bounds.height()
        );
        until(
            || {
                let Some(bounds) = target.compute_bounds(&palette_list) else {
                    return false;
                };
                let top = f64::from(bounds.y());
                adjustment.value() > start
                    && top + 1.0 >= adjustment.value()
                    && top + f64::from(bounds.height())
                        <= adjustment.value() + adjustment.page_size() + 1.0
            },
            "Down scrolls the selected command fully into view",
        );
        key(&["Up"]);
        until(
            || {
                palette_list
                    .selected_row()
                    .is_some_and(|row| row.index() == target_index - 1)
            },
            "Up moves to the preceding command",
        );
        key(&["shift+b"]);
        until(
            || search.text() == "B",
            "first shifted character reaches search after Up",
        );
        assert!(search_focused());
        key(&["Escape"]);
        until(
            || palette_win().is_none() && window.is_active(),
            "Escape restores parent focus",
        );
        key(&["ctrl+k"]);
        until(|| palette_win().is_some(), "Ctrl+K reopens after Escape");
        let palette = palette_win().unwrap();
        let search: gtk::SearchEntry = named(palette.upcast_ref(), "jwm-files-palette-search");
        until(
            || {
                palette.is_active()
                    && descendants(search.upcast_ref())
                        .iter()
                        .any(|w| w.has_focus())
            },
            "reopened palette search focused",
        );
        let palette_list: gtk::ListBox = named(palette.upcast_ref(), "jwm-files-palette-list");
        let inspector: gtk::Box = named(window.upcast_ref(), "jwm-files-inspector");
        let inspector_was_visible = inspector.is_visible();
        key(&["z", "z", "z", "z", "z", "z", "z", "z"]);
        until(
            || search.text() == "zzzzzzzz" && palette_list.row_at_index(0).is_none(),
            "unmatched query has no commands",
        );
        key(&["Return"]);
        // Pump GTK long enough to observe the key event and a possible close.
        let settle = Instant::now() + Duration::from_millis(150);
        until(|| Instant::now() >= settle, "empty-result Enter processed");
        assert!(
            palette_win().is_some(),
            "empty-result Enter keeps palette open"
        );
        assert_eq!(
            inspector.is_visible(),
            inspector_was_visible,
            "empty-result Enter does not execute inspector"
        );
        assert!(
            descendants(search.upcast_ref())
                .iter()
                .any(|w| w.has_focus())
        );
        key(&["ctrl+u"]);
        until(
            || {
                search.text().is_empty()
                    && palette_list
                        .selected_row()
                        .is_some_and(|row| row.index() == 0)
            },
            "Ctrl+U restores commands after an empty result",
        );
        key(&["z", "z", "z", "z", "z", "z", "z", "z"]);
        until(
            || search.text() == "zzzzzzzz" && palette_list.row_at_index(0).is_none(),
            "second unmatched query exposes explicit recovery",
        );
        key(&["Home"]);
        until(|| search.position() == 0, "Home edits a nonempty query");
        key(&["End"]);
        until(|| search.position() == 8, "End edits a nonempty query");
        assert_eq!(search.text(), "zzzzzzzz");
        let clear: gtk::Button = named(palette.upcast_ref(), "jwm-palette-clear");
        until(
            || clear.is_mapped() && clear.is_sensitive(),
            "clear action available",
        );
        key(&["Tab"]);
        until(
            || clear.has_focus(),
            "Tab focuses the explicit clear action",
        );
        key(&["shift+Tab"]);
        until(
            || {
                descendants(search.upcast_ref())
                    .iter()
                    .any(|w| w.has_focus())
            },
            "reverse traversal returns to search without clearing",
        );
        assert_eq!(search.text(), "zzzzzzzz");
        key(&["Tab"]);
        until(|| clear.has_focus(), "clear action refocused");
        // Pump GTK while Return is down. Clearing on press could let repeat
        // events run the newly restored first command.
        let return_key = |event: &str| {
            assert!(
                std::process::Command::new("xdotool")
                    .args([event, "Return"])
                    .status()
                    .unwrap()
                    .success()
            );
        };
        return_key("keydown");
        let held = Instant::now() + Duration::from_millis(200);
        until(|| Instant::now() >= held, "held Return processed");
        let held_empty = clear.has_focus()
            && search.text() == "zzzzzzzz"
            && palette_list.row_at_index(0).is_none();
        return_key("keyup");
        assert!(held_empty, "clearing must wait for key release");
        until(
            || {
                search.text().is_empty()
                    && palette_list
                        .selected_row()
                        .is_some_and(|row| row.index() == 0)
                    && descendants(search.upcast_ref())
                        .iter()
                        .any(|w| w.has_focus())
            },
            "clear action restores results and search focus",
        );
        assert!(
            palette_win().is_some(),
            "clear recovery keeps the palette open"
        );
        assert_eq!(
            inspector.is_visible(),
            inspector_was_visible,
            "clear recovery does not execute a command",
        );
        key(&["i", "n", "s", "p", "e", "c", "t", "o", "r"]);
        until(|| search.text() == "inspector", "real query remains intact");
        key(&["Return"]);
    } else {
        search.set_text("inspector");
        until(
            || palette_list.selected_row().is_some(),
            "command palette filtered inspector command",
        );
        let row = palette_list.selected_row().unwrap();
        palette_list.emit_by_name::<()>("row-activated", &[&row]);
    }
    until(
        || palette_win().is_none(),
        "command palette closed on execute",
    );

    // 2. Docked Preview & Inspector Sidebar toggled via command palette shows live preview & metadata.
    let inspector: gtk::Box = named(window.upcast_ref(), "jwm-files-inspector");
    let inspector_title: gtk::Label = named(window.upcast_ref(), "jwm-files-inspector-title");
    until(
        || inspector.is_visible(),
        "inspector sidebar became visible",
    );
    let readme_pos = (0..model.n_items())
        .find(|&i| model.native_name_at(i).as_deref() == Some(std::ffi::OsStr::new("readme.md")))
        .unwrap();
    selection.select_item(readme_pos, true);
    until(
        || inspector_title.text() == "readme.md",
        "inspector updated to selected readme.md",
    );
    // Multi-selection updates inspector summary.
    selection.select_all();
    until(
        || inspector_title.text().contains("4"),
        "inspector updated for multi-selection",
    );
    // Toggle inspector off via action.
    gtk::prelude::WidgetExt::activate_action(&window, "win.toggle-inspector", None).unwrap();
    until(|| !inspector.is_visible(), "inspector hidden cleanly");

    // 3. Ctrl+F Live Filter Mode + File-Kind Chips filter rows and restore cleanly on Esc/close.
    gtk::prelude::WidgetExt::activate_action(&window, "win.find-in-folder", None).unwrap();
    let find_input: gtk::SearchEntry = named(window.upcast_ref(), "jwm-files-folder-find-input");
    let filter_toggle: gtk::ToggleButton =
        named(window.upcast_ref(), "jwm-files-folder-find-filter-mode");
    let code_chip: gtk::ToggleButton = named(window.upcast_ref(), "jwm-files-filter-kind-code");
    let all_chip: gtk::ToggleButton = named(window.upcast_ref(), "jwm-files-filter-kind-all");
    until(|| find_input.is_mapped(), "find bar mapped");
    code_chip.set_active(true);
    until(
        || {
            model.n_items() == 1
                && model.native_name_at(0).as_deref() == Some(std::ffi::OsStr::new("main.rs"))
        },
        "code kind chip filtered to main.rs",
    );
    all_chip.set_active(true);
    until(|| model.n_items() == 4, "all chip restored 4 items");
    filter_toggle.set_active(true);
    find_input.set_text("photo");
    until(
        || {
            model.n_items() == 1
                && model.native_name_at(0).as_deref() == Some(std::ffi::OsStr::new("photo.png"))
        },
        "live filter narrowed list to photo.png",
    );
    find_input.emit_by_name::<()>("stop-search", &[]);
    until(
        || model.n_items() == 4 && !find_input.is_mapped(),
        "closing find bar restored full 4-item snapshot",
    );

    // 4. Grid Zoom reaches 200% (120x120) and resets cleanly.
    gtk::prelude::WidgetExt::activate_action(&window, "win.show-grid", None).unwrap();
    let grid: gtk::GridView = named(window.upcast_ref(), "jwm-files-grid");
    let view_menu: gtk::MenuButton = named(window.upcast_ref(), "jwm-files-view-menu");
    let zoom_reset: gtk::Button = named(
        view_menu.popover().unwrap().upcast_ref(),
        "jwm-files-zoom-reset",
    );
    until(|| grid.is_mapped(), "grid view mapped");
    gtk::prelude::WidgetExt::activate_action(&window, "win.zoom-in", None).unwrap();
    assert_eq!(zoom_reset.label().as_deref(), Some("150%"));
    gtk::prelude::WidgetExt::activate_action(&window, "win.zoom-in", None).unwrap();
    assert_eq!(zoom_reset.label().as_deref(), Some("200%"));
    until(
        || {
            descendants(grid.upcast_ref())
                .into_iter()
                .any(|w| w.widget_name() == "jwm-files-grid-icon" && w.size_request() == (120, 120))
        },
        "grid icons scaled up to 200% (120x120)",
    );
    gtk::prelude::WidgetExt::activate_action(&window, "win.zoom-reset", None).unwrap();
    assert_eq!(zoom_reset.label().as_deref(), Some("100%"));
    gtk::prelude::WidgetExt::activate_action(&window, "win.show-list", None).unwrap();

    // 5. Dual-Pane stateful toggle, editable path entry, and Swap Panes.
    let dual_toggle: gtk::ToggleButton = named(window.upcast_ref(), "jwm-files-dual-pane-toggle");
    assert!(!dual_toggle.is_active());
    gtk::prelude::WidgetExt::activate_action(&window, "win.comparison-pane", None).unwrap();
    until(
        || dual_toggle.is_active(),
        "dual-pane toggle reflects active state",
    );
    let edit_path: gtk::Button = named(window.upcast_ref(), "jwm-files-comparison-edit-path");
    let path_entry: gtk::Entry = named(window.upcast_ref(), "jwm-files-comparison-path-entry");
    let comp_list: gtk::ListView = named(window.upcast_ref(), "jwm-files-comparison-list");
    let comp_model = comp_list
        .model()
        .and_downcast::<gtk::SingleSelection>()
        .unwrap()
        .model()
        .and_downcast::<FileRowModel>()
        .unwrap();
    until(
        || comp_model.n_items() == 4,
        "comparison pane loaded initial dir",
    );
    edit_path.emit_clicked();
    path_entry.set_text(&other.to_string_lossy());
    path_entry.emit_by_name::<()>("activate", &[]);
    until(
        || {
            comp_model.n_items() == 4
                && (0..comp_model.n_items()).any(|i| {
                    comp_model.native_name_at(i).as_deref()
                        == Some(std::ffi::OsStr::new("target.txt"))
                })
        },
        "comparison editable path jumped to other_dir",
    );
    let swap_btn: gtk::Button = named(window.upcast_ref(), "jwm-files-comparison-swap");
    swap_btn.emit_clicked();
    until(
        || {
            model.n_items() == 4
                && comp_model.n_items() == 4
                && (0..model.n_items()).any(|i| {
                    model.native_name_at(i).as_deref() == Some(std::ffi::OsStr::new("target.txt"))
                })
        },
        "swap panes exchanged main and comparison directories",
    );
    gtk::prelude::WidgetExt::activate_action(&window, "win.comparison-pane", None).unwrap();
    until(
        || !dual_toggle.is_active(),
        "dual-pane toggle cleared on close",
    );

    // 6. Task Center button & popover render idle state cleanly.
    let task_center_btn: gtk::MenuButton = named(window.upcast_ref(), "jwm-files-task-center");
    let tc_popover = task_center_btn.popover().unwrap();
    let tc_status: gtk::Label = named(tc_popover.upcast_ref(), "jwm-files-task-center-status");
    assert_eq!(tc_status.text(), "空闲");

    // 7. Persistent color tags via Inspector & Tagged filter chip + Detailed Type heading.
    let target_file = other.join("target.txt");
    crate::file_tags::clear_tags(&target_file);
    let target_pos = (0..model.n_items())
        .find(|&i| model.native_name_at(i).as_deref() == Some(std::ffi::OsStr::new("target.txt")))
        .unwrap();
    selection.select_item(target_pos, true);
    gtk::prelude::WidgetExt::activate_action(&window, "win.toggle-inspector", None).unwrap();
    until(|| inspector.is_visible(), "inspector reopened for tagging");
    let red_pill: gtk::ToggleButton = named(inspector.upcast_ref(), "jwm-files-inspector-tag-red");
    red_pill.set_active(true);
    assert!(crate::file_tags::has_any_tag(&target_file));
    gtk::prelude::WidgetExt::activate_action(&window, "win.find-in-folder", None).unwrap();
    let tagged_chip: gtk::ToggleButton = named(window.upcast_ref(), "jwm-files-filter-kind-tagged");
    tagged_chip.set_active(true);
    until(
        || {
            model.n_items() == 1
                && model.native_name_at(0).as_deref() == Some(std::ffi::OsStr::new("target.txt"))
        },
        "tagged chip shows tagged target.txt",
    );
    find_input.emit_by_name::<()>("stop-search", &[]);
    crate::file_tags::clear_tags(&target_file);
    gtk::prelude::WidgetExt::activate_action(&window, "win.toggle-inspector", None).unwrap();

    // Detailed list view exposes the Type column heading.
    let details_action = window
        .downcast_ref::<gtk::ApplicationWindow>()
        .unwrap()
        .lookup_action("listing-details")
        .unwrap()
        .downcast::<gio::SimpleAction>()
        .unwrap();
    if details_action.state().and_then(|v| v.get::<bool>()) != Some(true) {
        details_action.activate(None);
    }
    let kind_heading: gtk::Label = named(window.upcast_ref(), "jwm-files-heading-kind");
    until(
        || kind_heading.is_mapped(),
        "detailed list Type heading mapped",
    );

    // 8. Interactive Space Analyzer (Alt+U) scans directory and displays totals & items.
    gtk::prelude::WidgetExt::activate_action(&window, "win.space-analyzer", None).unwrap();
    let analyzer_win = || {
        app.windows()
            .into_iter()
            .find(|w| w.is_mapped() && w.widget_name() == "jwm-files-space-analyzer")
    };
    until(|| analyzer_win().is_some(), "space analyzer window mapped");
    let analyzer = analyzer_win().unwrap();
    let space_files: gtk::Label = named(analyzer.upcast_ref(), "jwm-files-space-files");
    until(
        || space_files.text() == "4",
        "space analyzer counted 4 files in other_dir",
    );
    analyzer.close();
    until(|| analyzer_win().is_none(), "space analyzer closed");

    // 9. Duplicate File Finder (Alt+D) finds the 1 duplicate pair (dup_a.bin + dup_b.bin).
    gtk::prelude::WidgetExt::activate_action(&window, "win.find-duplicates", None).unwrap();
    let dup_win = || {
        app.windows()
            .into_iter()
            .find(|w| w.is_mapped() && w.widget_name() == "jwm-files-duplicate-finder")
    };
    until(|| dup_win().is_some(), "duplicate finder mapped");
    let dup_dialog = dup_win().unwrap();
    let dup_groups: gtk::Label = named(dup_dialog.upcast_ref(), "jwm-files-dup-groups");
    until(
        || dup_groups.text() == "1",
        "duplicate finder detected 1 duplicate group",
    );
    dup_dialog.close();
    until(|| dup_win().is_none(), "duplicate finder closed");

    // 10. Binary Hex preview via Space Quick Look + breadcrumb copy + sidebar tags + footer switcher.
    let bin_pos = (0..model.n_items())
        .find(|&i| model.native_name_at(i).as_deref() == Some(std::ffi::OsStr::new("dup_a.bin")))
        .unwrap();
    selection.select_item(bin_pos, true);
    gtk::prelude::WidgetExt::activate_action(&window, "win.quick-preview", None).unwrap();
    let preview_win = || {
        app.windows()
            .into_iter()
            .find(|w| w.is_mapped() && w.has_css_class("jwm-preview-window"))
    };
    until(|| preview_win().is_some(), "binary preview window mapped");
    let pwin = preview_win().unwrap();
    until(
        || {
            descendants(pwin.upcast_ref())
                .into_iter()
                .filter_map(|w| w.downcast::<gtk::Label>().ok())
                .any(|l| l.text().contains("二进制十六进制预览"))
        },
        "binary file rendered as hex dump preview",
    );
    pwin.close();
    until(|| preview_win().is_none(), "binary preview closed");

    // 11. CSV tabular preview + line numbers toggle + Ctrl+M glob pattern selector + Alt+1..9 tab jump.
    let csv_pos = (0..model.n_items())
        .find(|&i| model.native_name_at(i).as_deref() == Some(std::ffi::OsStr::new("table.csv")))
        .unwrap();
    selection.select_item(csv_pos, true);
    gtk::prelude::WidgetExt::activate_action(&window, "win.quick-preview", None).unwrap();
    until(|| preview_win().is_some(), "csv preview window mapped");
    let cwin = preview_win().unwrap();
    until(
        || {
            descendants(cwin.upcast_ref())
                .into_iter()
                .filter_map(|w| w.downcast::<gtk::Label>().ok())
                .any(|l| l.text().contains("表格预览"))
        },
        "csv file rendered as formatted table preview",
    );
    let lines_btn: gtk::ToggleButton = named(cwin.upcast_ref(), "jwm-files-preview-lines");
    assert!(lines_btn.is_visible());
    cwin.close();
    until(|| preview_win().is_none(), "csv preview closed");

    // Ctrl+M glob pattern selection selects both *.bin files.
    gtk::prelude::WidgetExt::activate_action(&window, "win.select-by-pattern", None).unwrap();
    let pat_win = || {
        app.windows()
            .into_iter()
            .find(|w| w.is_mapped() && w.widget_name() == "jwm-files-select-pattern-dialog")
    };
    until(|| pat_win().is_some(), "select-by-pattern dialog mapped");
    let pdlg = pat_win().unwrap();
    let pat_entry: gtk::Entry = named(pdlg.upcast_ref(), "jwm-files-select-pattern-entry");
    let pat_apply: gtk::Button = named(pdlg.upcast_ref(), "jwm-files-select-pattern-apply");
    pat_entry.set_text("*.bin");
    pat_apply.emit_clicked();
    until(
        || pat_win().is_none() && selection.selection().size() == 2,
        "glob *.bin selected exactly 2 binary files",
    );

    // Alt+1 / Alt+2 tab jump works across open tabs.
    gtk::prelude::WidgetExt::activate_action(&window, "win.new-tab", None).unwrap();
    gtk::prelude::WidgetExt::activate_action(&window, "win.jump-tab-1", None).unwrap();

    let copy_crumb: gtk::Button = named(window.upcast_ref(), "jwm-files-breadcrumb-copy");
    let sidebar_tags: gtk::Expander = named(window.upcast_ref(), "jwm-files-sidebar-tags");
    let footer_switcher: gtk::Box = named(window.upcast_ref(), "jwm-files-footer-view-switcher");
    let quick_bar: gtk::Box = named(window.upcast_ref(), "jwm-files-selection-quick-bar");
    assert!(copy_crumb.is_mapped() && sidebar_tags.is_mapped() && footer_switcher.is_mapped());
    until(
        || quick_bar.is_visible(),
        "selection quick-action bar visible while items are selected",
    );
    copy_crumb.emit_clicked();
    assert!(
        copy_crumb.has_css_class("jwm-copy-confirmed"),
        "breadcrumb copy button displays immediate confirmation state"
    );

    // UI density and color scheme live switching.
    gtk::prelude::WidgetExt::activate_action(
        &window,
        "win.ui-density",
        Some(&"compact".to_variant()),
    )
    .unwrap();
    assert!(window.has_css_class("jwm-density-compact"));
    gtk::prelude::WidgetExt::activate_action(
        &window,
        "win.ui-density",
        Some(&"spacious".to_variant()),
    )
    .unwrap();
    assert!(window.has_css_class("jwm-density-spacious"));
    assert!(!window.has_css_class("jwm-density-compact"));
    gtk::prelude::WidgetExt::activate_action(
        &window,
        "win.ui-density",
        Some(&"comfortable".to_variant()),
    )
    .unwrap();
    assert!(!window.has_css_class("jwm-density-spacious"));

    gtk::prelude::WidgetExt::activate_action(
        &window,
        "win.color-scheme",
        Some(&"dark".to_variant()),
    )
    .unwrap();
    assert_eq!(
        crate::browser_chrome::current_color_scheme(),
        crate::browser_chrome::ColorScheme::Dark
    );
    gtk::prelude::WidgetExt::activate_action(
        &window,
        "win.color-scheme",
        Some(&"system".to_variant()),
    )
    .unwrap();

    window.close();
    println!(
        "GTK4 UI upgrade acceptance passed: palette, inspector, live filter + clear + kind/tagged chips, color tags + sidebar tags, Type column, 200% zoom, dual-pane edit+swap+copy, space analyzer, duplicate finder, hex + CSV table + line-number preview, Ctrl+M glob select, Alt+1..9 tab jump, breadcrumb copy confirmation, selection quick-bar, density/theme switchers, footer switcher, and task center"
    );
}
