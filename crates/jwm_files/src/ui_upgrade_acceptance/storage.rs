//! End-to-end tests for read-only disk usage and duplicate browsing.
use super::*;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::process::Command;

fn xdotool(args: &[&str]) -> String {
    let output = Command::new("timeout")
        .args(["5s", "xdotool"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "xdotool {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// The script explicitly supplies an isolated Xvfb display. A GTK-only run
/// never sends events to the desktop.
fn focus_private_x11(window: &gtk::Window) -> Option<String> {
    let display = std::env::var("JWM_FILE_STORAGE_PRIVATE_DISPLAY").ok()?;
    assert!(
        display
            .strip_prefix(':')
            .and_then(|d| d.parse::<u32>().ok())
            .is_some_and(|d| d > 0)
    );
    assert_eq!(std::env::var("DISPLAY"), Ok(display));
    assert_eq!(std::env::var("GDK_BACKEND").as_deref(), Ok("x11"));
    let pid = std::process::id().to_string();
    let ids = xdotool(&["search", "--onlyvisible", "--pid", &pid]);
    let id = ids
        .lines()
        .find(|id| window.title().as_deref() == Some(xdotool(&["getwindowname", id]).as_str()))
        .unwrap_or_else(|| panic!("no X11 window for {:?}", window.title()));
    xdotool(&["windowfocus", "--sync", id]);
    until(|| window.is_active(), "active X11 storage window");
    Some(id.to_owned())
}

fn key(window: &gtk::Window, chord: &str, fallback: impl FnOnce()) {
    if focus_private_x11(window).is_some() {
        xdotool(&["key", "--clearmodifiers", chord]);
    } else {
        fallback();
    }
}

fn panel(app: &gtk::Application, name: &str) -> Option<gtk::Window> {
    app.windows()
        .into_iter()
        .find(|w| w.is_mapped() && w.widget_name() == name)
}

fn list(window: &gtk::Window, name: &str) -> (gtk::ListView, gtk::SingleSelection) {
    until(
        || {
            descendants(window.upcast_ref())
                .iter()
                .any(|w| w.widget_name() == name)
        },
        "results created",
    );
    let list: gtk::ListView = named(window.upcast_ref(), name);
    let model = list.model().and_downcast::<gtk::SingleSelection>().unwrap();
    (list, model)
}

fn read_clipboard(window: &gtk::Window) -> String {
    glib::MainContext::default()
        .block_on(window.clipboard().read_text_future())
        .unwrap()
        .unwrap()
        .to_string()
}

#[test]
#[ignore = "requires a private GTK display, run separately"]
fn native_storage_tools_filter_all_rows_and_reveal_verified_native_names() {
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let root = fixture.0.join("workspace");
    let large = root.join("many");
    fs::create_dir_all(&large).unwrap();
    for i in 0..1024 {
        fs::write(large.join(format!("copy-{i:04}.bin")), b"same data").unwrap();
    }
    for i in 0..90 {
        let data = format!("payload-{i}");
        for suffix in ["a", "b"] {
            fs::write(root.join(format!("{i:02}-{suffix}.txt")), &data).unwrap();
        }
    }
    let raw = OsStr::from_bytes(b"native-\xff.txt");
    fs::write(root.join(raw), b"invalid-utf8-duplicate").unwrap();
    fs::write(root.join("plain name"), b"invalid-utf8-duplicate").unwrap();
    fs::File::create(root.join("sparse.img"))
        .unwrap()
        .set_len(1 << 30)
        .unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.StorageAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &root,
        &fixture.0,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let owner = app.active_window().unwrap();
    let files: gtk::ListView = named(owner.upcast_ref(), "jwm-files-list");
    let selection = files.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    until(
        || files.is_mapped() && model.n_items() == 184,
        "workspace loaded",
    );

    key(&owner, "alt+u", || {
        owner.activate_action("win.space-analyzer", None).unwrap()
    });
    let space = || panel(&app, "jwm-files-space-analyzer");
    until(|| space().is_some(), "space panel");
    let window = space().unwrap();
    let (rows, ranking) = list(&window, "jwm-files-space-items");
    let logical: gtk::ToggleButton = named(window.upcast_ref(), "jwm-storage-logical");
    let physical: gtk::ToggleButton = named(window.upcast_ref(), "jwm-storage-physical");
    let enter: gtk::Button = named(window.upcast_ref(), "jwm-storage-enter");
    let up: gtk::Button = named(window.upcast_ref(), "jwm-storage-up");
    let category: gtk::DropDown = named(window.upcast_ref(), "jwm-storage-category");
    let query: gtk::SearchEntry = named(window.upcast_ref(), "jwm-storage-search");
    let copy: gtk::Button = named(window.upcast_ref(), "jwm-storage-copy");
    let folder: gtk::Label = named(window.upcast_ref(), "jwm-storage-folder");
    until(
        || ranking.n_items() == 184 && copy.is_sensitive(),
        "complete on-disk ranking",
    );
    assert!(physical.is_active());
    copy.emit_clicked();
    assert_eq!(read_clipboard(&window), large.to_str().unwrap());
    if let Some(id) = focus_private_x11(&window) {
        until(
            || logical.is_mapped() && logical.width() > 0,
            "mapped size control",
        );
        let bounds = logical.compute_bounds(&window).unwrap();
        let (tx, ty) = window.surface_transform();
        let scale = f64::from(window.scale_factor());
        let x = (((bounds.x() + bounds.width() * 0.5) as f64 - tx) * scale).round() as i32;
        let y = (((bounds.y() + bounds.height() * 0.5) as f64 - ty) * scale).round() as i32;
        xdotool(&[
            "mousemove",
            "--window",
            &id,
            &x.to_string(),
            &y.to_string(),
            "click",
            "1",
        ]);
    } else {
        logical.set_active(true);
    }
    until(
        || ranking.selected() == 1 && copy.is_sensitive(),
        "preserve folder when sparse file moves to first",
    );
    ranking.set_selected(0);
    copy.emit_clicked();
    assert_eq!(
        read_clipboard(&window),
        root.join("sparse.img").to_str().unwrap()
    );
    category.set_selected(3); // documents
    until(
        || ranking.n_items() == 181 && copy.is_sensitive(),
        "document category includes all matching entries",
    );
    query.set_text("89-b");
    assert!(!copy.is_sensitive());
    until(
        || ranking.n_items() == 1 && copy.is_sensitive(),
        "matching beyond original top 80",
    );
    copy.emit_clicked();
    assert_eq!(
        read_clipboard(&window),
        root.join("89-b.txt").to_str().unwrap()
    );
    query.set_text("not-present");
    until(
        || ranking.n_items() == 0 && !copy.is_sensitive(),
        "empty results retire selection",
    );
    query.set_text("many");
    category.set_selected(0);
    until(
        || ranking.n_items() == 1 && enter.is_sensitive() && copy.is_sensitive(),
        "folder selected",
    );
    rows.emit_by_name::<()>("activate", &[&0u32]);
    until(
        || up.is_sensitive() && folder.text().ends_with("/many"),
        "drill down into observed folder",
    );
    let (_, inside) = list(&window, "jwm-files-space-items");
    until(|| inside.n_items() == 1024, "large folder stays reachable");
    let metric: gtk::ToggleButton = named(window.upcast_ref(), "jwm-storage-logical");
    assert!(metric.is_active());
    assert!(query.text().is_empty());
    let metric: gtk::ToggleButton = named(window.upcast_ref(), "jwm-storage-physical");
    metric.set_active(true);
    key(&window, "alt+Left", || up.emit_clicked());
    until(
        || !up.is_sensitive() && folder.text().ends_with("/workspace") && copy.is_sensitive(),
        "return to previous scan",
    );
    let metric: gtk::ToggleButton = named(window.upcast_ref(), "jwm-storage-logical");
    assert!(metric.is_active());
    assert_eq!(query.text().as_str(), "many");
    copy.emit_clicked();
    assert_eq!(read_clipboard(&window), large.to_str().unwrap());
    let refresh: gtk::Button = named(window.upcast_ref(), "jwm-storage-refresh");
    refresh.emit_clicked();
    refresh.emit_clicked();
    until(
        || refresh.is_sensitive() && !copy.is_sensitive() && !query.is_sensitive(),
        "cancelled scan does not republish a report",
    );
    refresh.emit_clicked();
    // A device detach cancels on the GTK thread. Its acknowledgement
    // must not arrive until the worker has released its directory FDs.
    let mut waits = crate::directory_usage_ui::release_on_mount(&|path| path == root);
    assert_eq!(waits.len(), 1);
    let released = waits.pop().unwrap();
    assert_eq!(
        released.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    );
    until(
        || released.try_recv().is_ok(),
        "device release acknowledged",
    );
    assert!(!copy.is_sensitive());
    refresh.emit_clicked();
    until(
        || query.is_sensitive() && copy.is_sensitive(),
        "refresh after cancellation",
    );
    key(&window, "ctrl+f", || {
        query.grab_focus();
    });
    until(
        || {
            gtk::prelude::GtkWindowExt::focus(&window)
                .is_some_and(|widget| widget == query || widget.is_ancestor(&query))
        },
        "keyboard focuses search",
    );
    key(&window, "Escape", || {
        query.emit_by_name::<()>("stop-search", &[])
    });
    until(
        || query.text().is_empty() && copy.is_sensitive(),
        "Escape clears filter before closing",
    );
    assert!(window.is_visible());
    key(&window, "Escape", || window.close());
    until(|| space().is_none(), "space panel closes");

    // Exceed the depth budget without adding any visible files or groups.
    // This report must remain marked as partial, including after copying.
    fs::create_dir_all(large.join("deep/".repeat(52))).unwrap();
    let started = Instant::now();
    key(&owner, "alt+d", || {
        owner.activate_action("win.find-duplicates", None).unwrap()
    });
    let duplicates = || panel(&app, "jwm-files-duplicate-finder");
    until(|| duplicates().is_some(), "duplicates panel");
    let window = duplicates().unwrap();
    let (_, groups) = list(&window, "jwm-files-dup-items");
    let (paths, members) = list(&window, "jwm-files-dup-members");
    let query: gtk::SearchEntry = named(window.upcast_ref(), "jwm-storage-search");
    let copy: gtk::Button = named(window.upcast_ref(), "jwm-storage-copy");
    let reveal: gtk::Button = named(window.upcast_ref(), "jwm-storage-reveal");
    let digest: gtk::Button = named(window.upcast_ref(), "jwm-dup-copy-digest");
    let partial: gtk::Label = named(window.upcast_ref(), "jwm-storage-partial");
    until(
        || groups.n_items() == 92 && members.n_items() == 1024 && copy.is_sensitive(),
        "all groups and copies",
    );
    until(
        || paths.is_mapped() && paths.height() > 0,
        "mapped member rows",
    );
    let live_rows = descendants(paths.upcast_ref())
        .iter()
        .filter(|w| w.has_css_class("jwm-space-row"))
        .count();
    assert!((1..500).contains(&live_rows));
    eprintln!(
        "files-storage-v1 groups={} members={} member_widgets={live_rows} request_to_rows_ms={}",
        groups.n_items(),
        members.n_items(),
        started.elapsed().as_millis(),
    );
    digest.emit_clicked();
    assert!(partial.is_visible());
    assert!(partial.tooltip_text().is_some_and(|text| !text.is_empty()));
    let hash = read_clipboard(&window);
    assert_eq!(hash.len(), 64);
    assert!(hash.bytes().all(|c| c.is_ascii_hexdigit()));
    query.set_text("copy-1023");
    until(
        || {
            groups.n_items() == 1
                && members.n_items() == 1024
                && members.selected() == 1023
                && copy.is_sensitive()
        },
        "matching copy selected with all peers visible",
    );
    until(
        || {
            descendants(paths.upcast_ref()).iter().any(|widget| {
                widget.is_mapped()
                    && widget
                        .downcast_ref::<gtk::Label>()
                        .is_some_and(|label| label.text() == "copy-1023.bin")
                    && widget.compute_bounds(&paths).is_some_and(|bounds| {
                        bounds.y() >= 0. && bounds.y() < paths.height() as f32
                    })
            })
        },
        "matching far end of large group is scrolled into view",
    );
    paths.grab_focus();
    key(&window, "ctrl+c", || copy.emit_clicked());
    until(
        || read_clipboard(&window) != hash,
        "copy keyboard shortcut writes a new path",
    );
    assert_eq!(
        read_clipboard(&window),
        large.join("copy-1023.bin").to_str().unwrap()
    );
    query.set_text(&hash[8..24].to_ascii_uppercase());
    until(
        || groups.n_items() == 1 && members.selected() == 1023 && copy.is_sensitive(),
        "digest match preserves the active copy",
    );
    query.set_text("");
    until(
        || groups.n_items() == 92 && members.selected() == 1023 && copy.is_sensitive(),
        "clearing the query keeps the active group and its copy",
    );
    query.set_text("89-b.txt");
    until(
        || {
            groups.n_items() == 1
                && members.n_items() == 2
                && members.selected() == 1
                && reveal.is_sensitive()
        },
        "group beyond original top 60",
    );
    let stale = root.join("89-b.txt");
    fs::rename(&stale, fixture.0.join("retained")).unwrap();
    fs::write(&stale, b"replacement").unwrap();
    let status: gtk::Label = named(window.upcast_ref(), "jwm-files-dup-status");
    let old = status.text();
    reveal.emit_clicked();
    until(
        || window.is_sensitive() && status.text() != old,
        "changed file cannot be revealed as old hit",
    );
    assert!(window.is_visible());
    assert_eq!(fs::read(&stale).unwrap(), b"replacement");
    query.set_text("native-\\xFF");
    assert!(!reveal.is_sensitive());
    until(
        || {
            groups.n_items() == 1
                && members.n_items() == 2
                && members.selected() == 0
                && reveal.is_sensitive()
        },
        "escaped native name selected",
    );
    copy.emit_clicked();
    let uri = read_clipboard(&window);
    assert!(
        uri.starts_with("file://") && uri.ends_with("native-%FF.txt"),
        "{uri:?}"
    );
    query.grab_focus();
    query.set_text("native-\\xFF.txt");
    key(&window, "Return", || {
        query.emit_by_name::<()>("activate", &[])
    });
    until(|| duplicates().is_none(), "successful native reveal");
    until(
        || {
            (0..model.n_items()).any(|i| {
                selection.is_selected(i) && model.native_name_at(i).as_deref() == Some(raw)
            })
        },
        "exact non-UTF-8 file selected in browser",
    );
    owner.close();
}
