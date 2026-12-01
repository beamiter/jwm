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
    entry.set_text("payload.txt");
    assert!(hint.is_visible());
    assert!(hint.text().contains("已有同名项目"));
    entry.set_text("notes.md");
    assert!(!hint.is_visible());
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
    rdialog.response(gtk::ResponseType::Cancel);
    until(|| rename_dialog().is_none(), "rename dialog closed");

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
