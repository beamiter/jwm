use crate::{copy_ui, row_model::FileRowModel, selection::PrimarySelectionExt};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    ffi::OsStr,
    fs,
    os::unix::fs::{DirBuilderExt, symlink},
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
        let root =
            std::env::temp_dir().join(format!("jwm-ui-evolution-{}-{nonce}", std::process::id()));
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
            "ui evolution acceptance timed out: {reason}"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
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

fn named<T: IsA<gtk::Widget>>(root: &gtk::Widget, name: &str) -> T {
    descendants(root)
        .into_iter()
        .find(|widget| widget.widget_name() == name)
        .and_then(|widget| widget.downcast::<T>().ok())
        .unwrap_or_else(|| panic!("missing widget {name}"))
}

fn find_row_by_label(list: &gtk::ListView, label_text: &str) -> Option<gtk::Box> {
    descendants(list.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let row = widget.downcast::<gtk::Box>().ok()?;
            if !row.has_css_class("jwm-file-row") {
                return None;
            }
            let icon = row.first_child()?;
            let label = icon.next_sibling()?.downcast::<gtk::Label>().ok()?;
            (label.text() == label_text).then_some(row)
        })
}

#[test]
#[ignore = "requires a private graphical display; run in its own process"]
fn native_files_evolution_covers_new_file_rename_states_archive_preview_sha256_and_shortcuts() {
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let source = fixture.0.join("workspace");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("report.2026.tar.gz"), b"").unwrap();
    fs::write(source.join("payload.txt"), b"abc").unwrap();
    fs::write(source.join(".secret"), b"hidden").unwrap();
    symlink(source.join("payload.txt"), source.join("alias.lnk")).unwrap();

    // Replace placeholder archive with a real .tar.gz archive.
    fs::remove_file(source.join("report.2026.tar.gz")).unwrap();
    let stage = fixture.0.join("stage");
    fs::create_dir(&stage).unwrap();
    fs::write(stage.join("inside.txt"), b"hello archive").unwrap();
    assert!(
        Command::new("tar")
            .args(["-czf"])
            .arg(source.join("report.2026.tar.gz"))
            .arg("-C")
            .arg(&stage)
            .arg("inside.txt")
            .status()
            .unwrap()
            .success()
    );

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.EvolutionAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::CopyBuffer::default();
    crate::open_window(&app, &source, &fixture.0, &[], &buffer);
    let window = app.active_window().unwrap();
    let (list, selection, model) = primary(&window);
    until(
        || window.is_mapped() && model.n_items() == 3,
        "initial visible directory snapshot",
    );

    // 1. Disk space pill appears without altering exact directory status text.
    let dir_status: gtk::Label = named(window.upcast_ref(), "jwm-files-directory-status");
    let disk_space: gtk::Label = named(window.upcast_ref(), "jwm-files-disk-space");
    assert_eq!(dir_status.text(), "3 项");
    assert!(disk_space.is_visible());
    assert!(disk_space.text().starts_with("可用 "));

    // 2. Sidebar Trash shortcut is wired.
    let trash_btn: gtk::Button = named(window.upcast_ref(), "jwm-files-sidebar-trash");
    assert_eq!(trash_btn.action_name().as_deref(), Some("win.home-trash"));

    // 3. Symlink and hidden visual classes + Cut dimming.
    gtk::prelude::WidgetExt::activate_action(&window, "win.show-hidden", None).unwrap();
    until(
        || model.n_items() == 4 && find_row_by_label(&list, ".secret").is_some(),
        "hidden file mapped with class",
    );
    let hidden_row = find_row_by_label(&list, ".secret").unwrap();
    assert!(hidden_row.has_css_class("jwm-entry-hidden"));
    let symlink_row = find_row_by_label(&list, "↪ alias.lnk").unwrap();
    assert!(symlink_row.has_css_class("jwm-entry-symlink"));

    let rank = |name: &str| {
        (0..model.n_items())
            .find(|i| model.native_name_at(*i).as_deref() == Some(OsStr::new(name)))
            .unwrap()
    };
    selection.select_item(rank("payload.txt"), true);
    gtk::prelude::WidgetExt::activate_action(&window, "win.cut-file", None).unwrap();
    let payload_row = find_row_by_label(&list, "payload.txt").unwrap();
    assert!(payload_row.has_css_class("jwm-entry-cut"));

    // Operation banner is dismissible.
    let op_status: gtk::Label = named(window.upcast_ref(), "jwm-files-operation-status");
    assert!(op_status.is_visible());
    let dismiss: gtk::Button = named(window.upcast_ref(), "jwm-files-operation-dismiss");
    dismiss.emit_clicked();
    assert!(!op_status.is_visible());

    // Copying clears cut dimming.
    gtk::prelude::WidgetExt::activate_action(&window, "win.copy-file", None).unwrap();
    assert!(!payload_row.has_css_class("jwm-entry-cut"));

    // 4. New empty file dialog with live duplicate hint + auto-reveal selection.
    gtk::prelude::WidgetExt::activate_action(&window, "win.new-file", None).unwrap();
    let new_file_dialog = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .find_map(|widget| {
                let dialog = widget.downcast::<gtk::Dialog>().ok()?;
                (dialog.is_mapped() && dialog.title().as_deref() == Some("JWM Files · New File"))
                    .then_some(dialog)
            })
    };
    until(|| new_file_dialog().is_some(), "new file dialog mapped");
    let dialog = new_file_dialog().unwrap();
    let entry = descendants(dialog.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    let hint: gtk::Label = named(dialog.upcast_ref(), "jwm-files-name-hint");
    let accept = dialog
        .widget_for_response(gtk::ResponseType::Accept)
        .unwrap();
    for invalid in ["", ".", "..", "nested/name", "payload.txt"] {
        entry.set_text(invalid);
        assert!(
            !accept.is_sensitive(),
            "invalid name {invalid:?} disables creation"
        );
        if !invalid.is_empty() {
            assert!(hint.is_visible(), "invalid name {invalid:?} has a hint");
        }
        dialog.response(gtk::ResponseType::Accept);
        assert!(dialog.is_mapped(), "invalid response keeps creation open");
        assert_eq!(fs::read_dir(&source).unwrap().count(), 4);
        assert_eq!(fs::read(source.join("payload.txt")).unwrap(), b"abc");
    }
    entry.set_text("payload.txt");
    assert!(hint.is_visible());
    assert!(hint.text().contains("已有同名项目"));
    entry.set_text("notes.md");
    assert!(!hint.is_visible());
    assert!(accept.is_sensitive());
    dialog.response(gtk::ResponseType::Accept);
    until(
        || {
            model.n_items() == 5
                && source.join("notes.md").is_file()
                && selection.selected() == rank("notes.md")
        },
        "new empty file created and auto-selected",
    );
    assert_eq!(fs::read(source.join("notes.md")).unwrap(), b"");

    // 5. Smart rename stem selection on compound archive name.
    selection.select_item(rank("report.2026.tar.gz"), true);
    gtk::prelude::WidgetExt::activate_action(&window, "win.rename", None).unwrap();
    let rename_dialog = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .find_map(|widget| {
                let dialog = widget.downcast::<gtk::Dialog>().ok()?;
                (dialog.is_mapped() && dialog.title().as_deref() == Some("JWM Files · Rename"))
                    .then_some(dialog)
            })
    };
    until(|| rename_dialog().is_some(), "rename dialog mapped");
    let rdialog = rename_dialog().unwrap();
    let rentry = descendants(rdialog.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    assert_eq!(rentry.selection_bounds(), Some((0, 11))); // "report.2026"
    let rename_accept = rdialog
        .widget_for_response(gtk::ResponseType::Accept)
        .unwrap();
    assert!(
        !rename_accept.is_sensitive(),
        "unchanged name disables rename"
    );
    rdialog.response(gtk::ResponseType::Accept);
    assert!(rdialog.is_mapped());
    assert!(source.join("report.2026.tar.gz").is_file());
    rentry.set_text("renamed-report.tar.gz");
    assert!(rename_accept.is_sensitive());
    // Keep the original archive for the next preview and verify cancellation.
    rdialog.response(gtk::ResponseType::Cancel);
    until(|| rename_dialog().is_none(), "rename dialog closed");
    assert!(!source.join("renamed-report.tar.gz").exists());

    // 6. Archive Quick Preview lists entries and shows Extract button.
    selection.select_item(rank("report.2026.tar.gz"), true);
    gtk::prelude::WidgetExt::activate_action(&window, "win.quick-preview", None).unwrap();
    let preview_window = || {
        app.windows()
            .into_iter()
            .find(|win| win.is_mapped() && win.title().as_deref() == Some("JWM Files · Preview"))
    };
    until(|| preview_window().is_some(), "archive preview opened");
    let preview = preview_window().unwrap();
    let extract_btn: gtk::Button = named(preview.upcast_ref(), "jwm-files-preview-extract");
    until(
        || {
            extract_btn.is_visible()
                && descendants(preview.upcast_ref()).into_iter().any(|widget| {
                    widget.downcast::<gtk::TextView>().is_ok_and(|view| {
                        let buf = view.buffer();
                        buf.text(&buf.start_iter(), &buf.end_iter(), false)
                            .contains("inside.txt")
                    })
                })
        },
        "archive preview rendered contents and extract action",
    );
    preview.close();
    until(|| preview_window().is_none(), "archive preview closed");

    // 7. Properties panel computes SHA-256 digest on demand.
    selection.select_item(rank("payload.txt"), true);
    gtk::prelude::WidgetExt::activate_action(&window, "win.item-properties", None).unwrap();
    let prop_window = || {
        app.windows()
            .into_iter()
            .find(|win| win.is_mapped() && win.title().as_deref() == Some("JWM Files · Properties"))
    };
    until(|| prop_window().is_some(), "properties panel opened");
    let props = prop_window().unwrap();
    let calc_sha: gtk::Button = named(props.upcast_ref(), "jwm-files-checksum-calculate");
    let sha_value: gtk::Label = named(props.upcast_ref(), "jwm-files-checksum-value");
    let sha_copy: gtk::Button = named(props.upcast_ref(), "jwm-files-checksum-copy");
    until(|| calc_sha.is_visible(), "sha256 button enabled");
    calc_sha.emit_clicked();
    until(
        || {
            sha_value
                .text()
                .contains("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
                && sha_copy.is_visible()
        },
        "sha256 digest computed for abc",
    );
    props.close();
    until(|| prop_window().is_none(), "properties panel closed");

    // 8. Comparison pane supports hidden toggle and sync button.
    gtk::prelude::WidgetExt::activate_action(&window, "win.comparison-pane", None).unwrap();
    let comp_hidden: gtk::ToggleButton = named(window.upcast_ref(), "jwm-files-comparison-hidden");
    let comp_list: gtk::ListView = named(window.upcast_ref(), "jwm-files-comparison-list");
    let comp_model = comp_list
        .model()
        .and_downcast::<gtk::SingleSelection>()
        .unwrap()
        .model()
        .and_downcast::<FileRowModel>()
        .unwrap();
    until(
        || comp_list.is_mapped() && comp_model.n_items() == 4,
        "comparison pane loaded non-hidden entries",
    );
    comp_hidden.set_active(true);
    until(
        || comp_model.n_items() == 5,
        "comparison pane revealed hidden file",
    );

    // 9. Shortcuts overview window opens and closes cleanly.
    gtk::prelude::WidgetExt::activate_action(&window, "win.show-shortcuts", None).unwrap();
    let shortcuts_window = || {
        app.windows()
            .into_iter()
            .find(|win| win.is_mapped() && win.title().as_deref() == Some("JWM Files · 快捷键一览"))
    };
    until(|| shortcuts_window().is_some(), "shortcuts dialog mapped");
    shortcuts_window().unwrap().close();
    until(|| shortcuts_window().is_none(), "shortcuts dialog closed");

    window.close();
    println!(
        "GTK4 evolution acceptance: new file, smart rename, visual states, archive preview, SHA-256, comparison controls, and shortcuts passed"
    );
}

#[test]
#[ignore = "requires a private X11 or native Wayland display; run in its own process"]
fn native_files_round2_covers_zip_symlink_permissions_preview_tools_zoom_and_tabs() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    gtk::init().unwrap();
    let fixture = Fixture::new();
    let sub = fixture.0.join("nested");
    let other = fixture.0.join("other-tab");
    fs::create_dir(&sub).unwrap();
    fs::create_dir(&other).unwrap();
    let target_doc = sub.join("target.txt");
    fs::write(&target_doc, b"alpha line\nbeta target\nalpha again\n").unwrap();
    let script = fixture.0.join("tool.sh");
    fs::write(&script, b"#!/bin/sh\necho alpha\necho Alpha\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(other.join("marker.txt"), b"other tab").unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.Round2Acceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::CopyBuffer::default();
    crate::open_window(&app, &fixture.0, &fixture.0, &[], &buffer);
    let window = app.active_window().unwrap();

    let list: gtk::ListView = named(window.upcast_ref(), "jwm-files-list");
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    let status: gtk::Label = named(window.upcast_ref(), "jwm-files-directory-status");

    until(
        || window.is_mapped() && model.n_items() == 3,
        "round2 initial listing mapped",
    );
    assert_eq!(status.text(), "3 项");
    let tip = status.tooltip_text().unwrap_or_default();
    assert!(
        tip.contains("2 个文件夹") && tip.contains("1 个文件"),
        "got {tip}"
    );

    let rank = |name: &str| {
        (0..model.n_items())
            .find(|i| model.native_name_at(*i).as_deref() == Some(std::ffi::OsStr::new(name)))
            .unwrap_or_else(|| panic!("missing row {name}"))
    };

    // 1. Compress folder + file into .zip and verify auto-reveal & archive preview filter.
    selection.select_item(rank("nested"), true);
    selection.select_item(rank("tool.sh"), false);
    gtk::prelude::WidgetExt::activate_action(&window, "win.create-zip", None).unwrap();
    until(
        || {
            fixture.0.join("归档.zip").is_file()
                && selection.selected() != gtk::INVALID_LIST_POSITION
                && model.native_name_at(selection.selected()).as_deref()
                    == Some(std::ffi::OsStr::new("归档.zip"))
        },
        "zip archive created and auto-revealed",
    );

    gtk::prelude::WidgetExt::activate_action(&window, "win.quick-preview", None).unwrap();
    let preview_window = || {
        app.windows()
            .into_iter()
            .find(|win| win.is_mapped() && win.title().as_deref() == Some("JWM Files · Preview"))
    };
    until(|| preview_window().is_some(), "zip preview opened");
    let preview = preview_window().unwrap();
    let archive_filter: gtk::SearchEntry =
        named(preview.upcast_ref(), "jwm-files-preview-archive-filter");
    let preview_text = |win: &gtk::Window| {
        descendants(win.upcast_ref())
            .into_iter()
            .find_map(|w| w.downcast::<gtk::TextView>().ok())
            .unwrap()
    };
    until(
        || {
            archive_filter.is_visible() && {
                let buf = preview_text(&preview).buffer();
                buf.text(&buf.start_iter(), &buf.end_iter(), false)
                    .contains("target.txt")
            }
        },
        "zip preview rendered with archive filter",
    );
    archive_filter.set_text("tool.sh");
    until(
        || {
            let buf = preview_text(&preview).buffer();
            let text = buf.text(&buf.start_iter(), &buf.end_iter(), false);
            text.contains("tool.sh") && !text.contains("target.txt")
        },
        "archive filter narrowed entries live",
    );
    preview.close();
    until(|| preview_window().is_none(), "zip preview closed");

    // 2. Text Quick Preview wrap toggle & in-preview search.
    selection.select_item(rank("tool.sh"), true);
    gtk::prelude::WidgetExt::activate_action(&window, "win.quick-preview", None).unwrap();
    until(|| preview_window().is_some(), "text preview opened");
    let preview = preview_window().unwrap();
    let wrap_toggle: gtk::ToggleButton = named(preview.upcast_ref(), "jwm-files-preview-wrap");
    let find_toggle: gtk::Button = named(preview.upcast_ref(), "jwm-files-preview-find-toggle");
    let find_entry: gtk::SearchEntry = named(preview.upcast_ref(), "jwm-files-preview-find-entry");
    let find_count: gtk::Label = named(preview.upcast_ref(), "jwm-files-preview-find-count");
    until(
        || wrap_toggle.is_visible() && find_toggle.is_visible(),
        "text preview tools shown",
    );
    wrap_toggle.set_active(false);
    assert_eq!(preview_text(&preview).wrap_mode(), gtk::WrapMode::None);
    find_toggle.emit_clicked();
    find_entry.set_text("alpha");
    until(
        || find_count.text() == "1/2",
        "in-preview text search counted case-insensitive matches",
    );
    preview.close();
    until(|| preview_window().is_none(), "text preview closed");

    // 3. Create symlink via dialog, auto-reveal it, then follow with reveal-symlink-target.
    selection.unselect_all();
    gtk::prelude::WidgetExt::activate_action(&window, "win.new-symlink", None).unwrap();
    let symlink_dialog = || {
        gtk::Window::list_toplevels().into_iter().find_map(|win| {
            let dialog = win.downcast::<gtk::Dialog>().ok()?;
            (dialog.is_mapped() && dialog.title().as_deref() == Some("JWM Files · New Symlink"))
                .then_some(dialog)
        })
    };
    until(|| symlink_dialog().is_some(), "new symlink dialog opened");
    let dialog = symlink_dialog().unwrap();
    let link_name: gtk::Entry = named(dialog.upcast_ref(), "jwm-files-symlink-name");
    let link_target: gtk::Entry = named(dialog.upcast_ref(), "jwm-files-symlink-target");
    link_name.set_text("jump-target");
    let accept = dialog
        .widget_for_response(gtk::ResponseType::Accept)
        .unwrap();
    link_target.set_text("");
    assert!(
        !accept.is_sensitive(),
        "empty link target disables creation"
    );
    dialog.response(gtk::ResponseType::Accept);
    assert!(
        dialog.is_mapped(),
        "empty target response keeps dialog open"
    );
    assert!(fixture.0.join("jump-target").symlink_metadata().is_err());
    link_target.set_text("nested/target.txt");
    assert!(accept.is_sensitive(), "valid link target enables creation");
    dialog.response(gtk::ResponseType::Accept);
    until(
        || {
            fixture.0.join("jump-target").symlink_metadata().is_ok()
                && selection.selected() != gtk::INVALID_LIST_POSITION
                && model.native_name_at(selection.selected()).as_deref()
                    == Some(std::ffi::OsStr::new("jump-target"))
        },
        "symlink created and auto-revealed",
    );
    gtk::prelude::WidgetExt::activate_action(&window, "win.reveal-symlink-target", None).unwrap();
    let nested_title = crate::browser_title(fs::canonicalize(&sub).unwrap().as_os_str());
    until(
        || {
            window.title().as_deref() == Some(nested_title.as_str())
                && selection.selected() != gtk::INVALID_LIST_POSITION
                && model.native_name_at(selection.selected()).as_deref()
                    == Some(std::ffi::OsStr::new("target.txt"))
        },
        "reveal-symlink-target opened target folder and selected target.txt",
    );

    // Return to fixture root for permissions, zoom, and new-tab checks.
    gtk::prelude::WidgetExt::activate_action(&window, "win.back", None).unwrap();
    let root_title = crate::browser_title(fixture.0.as_os_str());
    until(
        || window.title().as_deref() == Some(root_title.as_str()) && model.n_items() == 5,
        "returned to fixture root",
    );

    // 4. Properties permission editing toggles executable bit on disk and updates detail label.
    selection.select_item(rank("tool.sh"), true);
    gtk::prelude::WidgetExt::activate_action(&window, "win.item-properties", None).unwrap();
    let prop_window = || {
        app.windows()
            .into_iter()
            .find(|win| win.is_mapped() && win.title().as_deref() == Some("JWM Files · Properties"))
    };
    until(|| prop_window().is_some(), "properties window opened");
    let props = prop_window().unwrap();
    let exec_check: gtk::CheckButton = named(props.upcast_ref(), "jwm-files-permissions-exec");
    let apply_btn: gtk::Button = named(props.upcast_ref(), "jwm-files-permissions-apply");
    let detail: gtk::Label = named(props.upcast_ref(), "jwm-files-property-detail");
    until(
        || exec_check.is_visible() && !exec_check.is_active() && !apply_btn.is_sensitive(),
        "permissions section initialized for 0644 script",
    );
    exec_check.set_active(true);
    assert!(apply_btn.is_sensitive());
    apply_btn.emit_clicked();
    until(
        || {
            fs::metadata(&script).unwrap().mode() & 0o777 == 0o744
                && detail.text().contains("0744（rwxr--r--）")
        },
        "permissions updated on disk and in detail label",
    );
    props.close();
    until(|| prop_window().is_none(), "properties window closed");

    // 5. Icon Grid zoom updates indicator and tile icon size live.
    gtk::prelude::WidgetExt::activate_action(&window, "win.show-grid", None).unwrap();
    let grid: gtk::GridView = named(window.upcast_ref(), "jwm-files-grid");
    let view_menu: gtk::MenuButton = named(window.upcast_ref(), "jwm-files-view-menu");
    let zoom_reset: gtk::Button = named(
        view_menu.popover().unwrap().upcast_ref(),
        "jwm-files-zoom-reset",
    );
    until(|| grid.is_mapped(), "grid view mapped");
    assert_eq!(zoom_reset.label().as_deref(), Some("100%"));
    gtk::prelude::WidgetExt::activate_action(&window, "win.zoom-in", None).unwrap();
    assert_eq!(zoom_reset.label().as_deref(), Some("150%"));
    until(
        || {
            descendants(grid.upcast_ref())
                .into_iter()
                .any(|w| w.widget_name() == "jwm-files-grid-icon" && w.size_request() == (84, 84))
        },
        "grid icons scaled up to 150%",
    );
    gtk::prelude::WidgetExt::activate_action(&window, "win.zoom-out", None).unwrap();
    gtk::prelude::WidgetExt::activate_action(&window, "win.zoom-out", None).unwrap();
    assert_eq!(zoom_reset.label().as_deref(), Some("75%"));
    gtk::prelude::WidgetExt::activate_action(&window, "win.zoom-reset", None).unwrap();
    assert_eq!(zoom_reset.label().as_deref(), Some("100%"));

    // 6. Open path in a new tab (backing breadcrumb & sidebar middle-click).
    let bytes = other.as_os_str().as_encoded_bytes().to_vec();
    gtk::prelude::WidgetExt::activate_action(
        &window,
        "win.open-path-in-tab",
        Some(&bytes.to_variant()),
    )
    .unwrap();
    let other_title = crate::browser_title(other.as_os_str());
    until(
        || window.title().as_deref() == Some(other_title.as_str()) && model.n_items() == 1,
        "open-path-in-tab opened other directory in new tab",
    );

    window.close();
    println!(
        "GTK4 round2 acceptance: zip creation, archive filter, text find/wrap, symlink create+reveal, permissions edit, grid zoom, and open-path-in-tab passed"
    );
}
