use crate::{copy_ui, row_model::FileRowModel, selection};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    cell::RefCell,
    ffi::OsStr,
    fs,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt},
    },
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);

struct HeldPreview(&'static str);

impl HeldPreview {
    fn new(path: &'static str) -> Self {
        crate::index_search_ui::hold_test_preview_path(path, true);
        Self(path)
    }
}

impl Drop for HeldPreview {
    fn drop(&mut self) {
        crate::index_search_ui::hold_test_preview_path(self.0, false);
    }
}

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("jwm-index-native-{}-{nonce}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_copy_destination(path: &Path, payloads: &[&OsStr]) {
    let mut actual = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    let mut expected = payloads
        .iter()
        .map(|name| name.to_os_string())
        .collect::<Vec<_>>();
    expected.push(jwm_file_core::COPY_UNDO_VAULT.into());
    actual.sort();
    expected.sort();
    assert_eq!(actual, expected);

    // Ordinary reversible copies retain this private namespace for later Undo.
    let vault = path.join(jwm_file_core::COPY_UNDO_VAULT);
    let metadata = fs::symlink_metadata(&vault).unwrap();
    assert!(metadata.is_dir());
    assert!(!metadata.file_type().is_symlink());
    assert_eq!(metadata.mode() & 0o7777, 0o700);
    // geteuid has no caller preconditions.
    assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
    assert_eq!(fs::read_dir(vault).unwrap().count(), 0);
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

fn until(mut ready: impl FnMut() -> bool, reason: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "native index timed out: {reason}"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn named<T: IsA<gtk::Widget>>(window: &gtk::Window, name: &str) -> T {
    descendants(window.upcast_ref())
        .into_iter()
        .find(|widget| widget.widget_name() == name)
        .unwrap()
        .downcast()
        .unwrap_or_else(|_| panic!("unexpected index control {name}"))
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

fn action(window: &gtk::Window, name: &str) {
    gtk::prelude::WidgetExt::activate_action(window, name, None).unwrap();
}

fn panel(app: &gtk::Application) -> Option<gtk::Window> {
    app.windows().into_iter().find(|window| {
        window.is_visible() && window.title().as_deref() == Some("JWM Files · 查找子目录文件名")
    })
}

fn row_text(list: &gtk::ListBox) -> Option<glib::GString> {
    Some(
        list.row_at_index(0)?
            .child()?
            .downcast::<gtk::Label>()
            .ok()?
            .text(),
    )
}

fn row_names(list: &gtk::ListBox) -> Vec<String> {
    let mut names = Vec::new();
    let mut index = 0;
    while let Some(row) = list.row_at_index(index) {
        names.push(
            row.child()
                .and_downcast::<gtk::Label>()
                .unwrap()
                .text()
                .to_string(),
        );
        index += 1;
    }
    names.sort();
    names
}

fn clipboard_text(clipboard: &gtk::gdk::Clipboard) -> String {
    let answer = Rc::new(RefCell::new(None));
    let received = answer.clone();
    clipboard.read_text_async(gio::Cancellable::NONE, move |result| {
        received.replace(Some(result));
    });
    until(
        || answer.borrow().is_some(),
        "the native clipboard returned the indexed path",
    );
    answer.take().unwrap().unwrap().unwrap().to_string()
}

fn private_x11_search_key(key: &str) {
    // Never inject XTEST keys on a display not supplied by the private fixture.
    let display = std::env::var_os("DISPLAY").expect("private X11 display");
    assert_eq!(
        std::env::var_os("JWM_FILE_SEARCH_PRIVATE_DISPLAY").as_deref(),
        Some(display.as_os_str())
    );
    let xdo = |args: &[&str]| private_xdotool(&display, args);
    let pid = std::process::id().to_string();
    let owned = xdo(&[
        "search",
        "--all",
        "--onlyvisible",
        "--pid",
        &pid,
        "--name",
        "^JWM Files · 查找子目录文件名$",
    ]);
    assert_eq!(xdo(&["getwindowpid", &owned]), pid);
    xdo(&["windowfocus", "--sync", &owned]);
    assert_eq!(xdo(&["getwindowfocus"]), owned);
    xdo(&["key", "--clearmodifiers", key]);
}

fn private_xdotool(display: &OsStr, args: &[&str]) -> String {
    let result = std::process::Command::new("timeout")
        .args(["5s", "xdotool"])
        .args(args)
        .env("DISPLAY", display)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "private X11 key injection failed for {args:?}: {}",
        String::from_utf8_lossy(&result.stderr),
    );
    String::from_utf8(result.stdout).unwrap().trim().to_owned()
}

fn private_weston_search_key(window: &gtk::Window, key: &str) {
    // Only the private Weston process gets XTEST events. GTK has no DISPLAY
    // and sees the compositor's real wl_keyboard events.
    assert!(std::env::var_os("DISPLAY").is_none());
    assert_eq!(
        std::env::var_os("WAYLAND_DISPLAY"),
        Some(std::ffi::OsString::from("jwm-files-test"))
    );
    let display = std::env::var_os("JWM_FILE_SEARCH_PRIVATE_WESTON_X_DISPLAY")
        .expect("private nested Weston X11 display");
    let expected = std::env::var("JWM_FILE_SEARCH_PRIVATE_WESTON_WINDOW")
        .expect("Weston window captured at private compositor startup");
    let xdo = |args: &[&str]| private_xdotool(&display, args);
    let owned = xdo(&["search", "--onlyvisible", "--class", "^Weston Compositor$"]);
    assert_eq!(owned, expected);
    xdo(&["windowfocus", "--sync", &owned]);
    assert_eq!(xdo(&["getwindowfocus"]), owned);
    until(|| window.is_active(), "the Wayland search panel has focus");
    xdo(&["key", "--clearmodifiers", key]);
}

fn external_preview_accessibility(mode: &str, path: &str, first_line: &str) {
    assert_eq!(std::env::var("GTK_A11Y").as_deref(), Ok("atspi"));
    let mut observer = std::process::Command::new("timeout")
        .args([
            "7s",
            "/usr/bin/python3",
            "tests/search-preview-atspi.py",
            mode,
            &std::process::id().to_string(),
            path,
            first_line,
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // The AT-SPI client is a different process and calls back into GTK via
    // D-Bus. Let GTK dispatch events while waiting for the observer.
    until(
        || observer.try_wait().unwrap().is_some(),
        "the external AT-SPI observer finished",
    );
    let receipt = observer.wait_with_output().unwrap();
    assert!(
        receipt.status.success(),
        "AT-SPI focus/text receipt failed: {}{}",
        String::from_utf8_lossy(&receipt.stdout),
        String::from_utf8_lossy(&receipt.stderr),
    );
    print!("{}", String::from_utf8(receipt.stdout).unwrap());
}

#[test]
#[ignore = "requires private X11 (JWM_FILE_SEARCH_PRIVATE_DISPLAY, XTEST) or Wayland and a session bus"]
fn native_recursive_search_distinguishes_escaped_names_and_reveals_renamed_inode() {
    let backend = std::env::var("GDK_BACKEND").unwrap();
    assert!(matches!(backend.as_str(), "x11" | "wayland"));
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let root = fixture.0.join("search-root");
    let sub = root.join("sub");
    let destination = fixture.0.join("copied");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir(&destination).unwrap();
    let raw = sub.join(OsStr::from_bytes(b"hit-\x80.txt"));
    let unicode = sub.join("hit-\u{fffd}.txt");
    let literal = sub.join(r"hit-\x80.txt");
    let hidden = sub.join(OsStr::from_bytes(b".hit-\x80.txt"));
    let hidden_parent = root.join(OsStr::from_bytes(b".hidden-dir%\x82"));
    fs::create_dir(&hidden_parent).unwrap();
    let hidden_child = hidden_parent.join("hit-plain.txt");
    fs::write(&hidden_child, b"hidden parent payload").unwrap();
    let regular_kind = sub.join("kind-item-file");
    let directory_name = OsStr::from_bytes(b"kind-item-folder%\x84");
    let directory_kind = sub.join(directory_name);
    let link_kind = sub.join("kind-item-link");
    fs::write(&regular_kind, b"regular kind payload").unwrap();
    fs::create_dir(&directory_kind).unwrap();
    let original_directory = fs::metadata(&directory_kind).unwrap();
    fs::write(directory_kind.join("payload"), b"directory payload").unwrap();
    std::os::unix::fs::symlink("kind-item-file", &link_kind).unwrap();
    fs::write(&raw, b"native raw payload").unwrap();
    fs::write(&unicode, b"genuine Unicode payload").unwrap();
    fs::write(&literal, b"literal backslash payload").unwrap();
    fs::write(&hidden, b"hidden payload stays outside the search scope").unwrap();
    let original = fs::metadata(&raw).unwrap();
    for (folder, payload) in [
        ("alpha", "alpha preview"),
        ("beta", "beta preview"),
        ("error", "\0binary preview"),
    ] {
        let folder = sub.join(folder);
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("same-preview.txt"), payload).unwrap();
    }

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.IndexNativeNameAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::CopyBuffer::default();
    crate::open_window(&app, &root, &fixture.0, &[], &buffer);
    let browser = app.active_window().unwrap();
    let (list, selected, model) = primary(&browser);
    let tabs = || {
        descendants(browser.upcast_ref())
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
            .filter(|button| button.action_name().as_deref() == Some("win.activate-tab"))
            .count()
    };
    until(
        || model.native_name_at(0).as_deref() == Some(OsStr::new("sub")),
        "the recursive search root committed",
    );
    let open = || {
        action(&browser, "win.search-subdirectories");
        until(
            || panel(&app).is_some_and(|window| window.is_mapped()),
            "the native recursive search panel mapped",
        );
        let window = panel(&app).unwrap();
        let status: gtk::Label = named(&window, "jwm-files-index-status");
        until(
            || status.text().starts_with("目录已读取"),
            "the complete recursive index became ready",
        );
        window
    };
    let first = open();
    let query: gtk::Entry = named(&first, "jwm-files-index-query");
    let results: gtk::ListBox = named(&first, "jwm-files-index-results");
    let copy: gtk::Button = named(&first, "jwm-files-index-copy-path");
    let preview: gtk::Button = named(&first, "jwm-files-index-preview");
    let preview_path: gtk::Label = named(&first, "jwm-files-index-preview-path");
    let preview_text: gtk::TextView = named(&first, "jwm-files-index-preview-text");
    let read_preview = || {
        let text = preview_text.buffer();
        text.text(&text.start_iter(), &text.end_iter(), true)
    };
    let clipboard = gtk::prelude::WidgetExt::display(&browser).clipboard();
    let relevance: gtk::CheckButton = named(&first, "jwm-files-index-relevance");
    for ranked in [false, true] {
        relevance.set_active(ranked);
        for (term, expected, path, payload) in [
            (r"\x80", r"sub/hit-\x80.txt", &raw, "native raw payload"),
            (
                "\u{fffd}",
                "sub/hit-\u{fffd}.txt",
                &unicode,
                "genuine Unicode payload",
            ),
            (
                r"\\x80",
                r"sub/hit-\\x80.txt",
                &literal,
                "literal backslash payload",
            ),
        ] {
            query.set_text(term);
            query.emit_activate();
            until(
                || {
                    row_text(&results).as_deref() == Some(expected)
                        && results.row_at_index(1).is_none()
                },
                "one exact native name matched its distinct displayed query",
            );
            assert!(read_preview().is_empty());
            results.select_row(results.row_at_index(0).as_ref());
            until(
                || preview.is_sensitive(),
                "the selected text can be previewed",
            );
            preview.emit_clicked();
            until(
                || read_preview().as_str() == payload,
                "the exact native text was previewed",
            );
            assert!(first.is_visible());
            assert!(preview_path.is_mapped());
            assert_eq!(preview_path.text().as_str(), expected);
            assert_eq!(preview_path.tooltip_text().as_deref(), Some(expected));
            assert_eq!(panel(&app).as_ref(), Some(&first));
            assert!(copy.is_sensitive());
            copy.emit_clicked();
            let text = clipboard_text(&clipboard);
            if path == &raw {
                assert!(text.starts_with("file://"));
                assert_eq!(gio::File::for_uri(&text).path().as_ref(), Some(path));
            } else {
                assert_eq!(text, path.to_str().unwrap());
            }
        }
    }
    query.set_text("same-preview.txt");
    query.emit_activate();
    let preview_rows = [
        "sub/alpha/same-preview.txt",
        "sub/beta/same-preview.txt",
        "sub/error/same-preview.txt",
    ];
    until(
        || row_names(&results) == preview_rows,
        "distinct text and binary paths for the same filename are visible",
    );
    let alpha = results.row_at_index(0).unwrap();
    let beta = results.row_at_index(1).unwrap();
    let error = results.row_at_index(2).unwrap();
    let previews_idle =
        || crate::index_search_ui::device_preflight(&|path| path == root.as_path()).is_ok();
    results.select_row(Some(&alpha));
    preview.emit_clicked();
    // Preserve cancellation before dispatch as well as the held-completion races below.
    results.select_row(Some(&beta));
    assert!(read_preview().is_empty() && preview_path.text().is_empty());
    until(
        previews_idle,
        "selection before worker dispatch cancels the old preview",
    );
    assert!(read_preview().is_empty());
    for (held_row, held_path, outcome) in [
        (&alpha, "sub/alpha/same-preview.txt", "success"),
        (&error, "sub/error/same-preview.txt", "error"),
    ] {
        until(previews_idle, "earlier preview callbacks drained");
        let held = HeldPreview::new(held_path);
        results.select_row(Some(held_row));
        assert!(preview.is_sensitive());
        preview.emit_clicked();
        until(
            || crate::index_search_ui::test_preview_completion_waiting_for(held_path),
            "the old success or error completion is paused",
        );
        let started = Instant::now();
        results.select_row(Some(&beta));
        assert!(read_preview().is_empty());
        assert!(preview_path.text().is_empty());
        assert!(preview_path.tooltip_text().is_none());
        assert!(
            preview.is_sensitive(),
            "a cancelled callback cannot gate the next preview"
        );
        preview.emit_clicked();
        until(
            || read_preview().as_str() == "beta preview",
            "beta publishes while the cancelled completion is still held",
        );
        let elapsed_us = started.elapsed().as_micros();
        assert!(crate::index_search_ui::test_preview_completion_waiting_for(
            held_path
        ));
        assert!(
            !previews_idle(),
            "device release must still see the old request"
        );
        assert!(preview_text.grab_focus());
        drop(held);
        until(
            previews_idle,
            "the old completion released only its own slot",
        );
        assert_eq!(read_preview().as_str(), "beta preview");
        assert_eq!(preview_path.text().as_str(), "sub/beta/same-preview.txt");
        assert!(
            preview_text.has_focus(),
            "a stale completion cannot move focus"
        );
        println!(
            "files-search-preview-latest-v1 backend={backend} stale={outcome} new_text_before_old_release=true request_to_text_us={elapsed_us}"
        );
    }

    let before = crate::index_search_ui::test_preview_started_count();
    let held_alpha = HeldPreview::new("sub/alpha/same-preview.txt");
    let held_beta = HeldPreview::new("sub/beta/same-preview.txt");
    for (row, path) in [(&alpha, held_alpha.0), (&beta, held_beta.0)] {
        results.select_row(Some(row));
        preview.emit_clicked();
        until(
            || crate::index_search_ui::test_preview_completion_waiting_for(path),
            "both bounded read slots have held completions",
        );
    }
    for step in 0..33 {
        results.select_row(Some(if step % 2 == 0 { &alpha } else { &beta }));
        assert!(preview.is_sensitive());
        preview.emit_clicked();
        assert_eq!(
            crate::index_search_ui::test_preview_started_count(),
            before + 2
        );
        assert!(read_preview().is_empty());
    }
    drop(held_alpha);
    until(
        || read_preview().as_str() == "alpha preview",
        "only the last queued alpha starts when a slot becomes available",
    );
    assert_eq!(
        crate::index_search_ui::test_preview_started_count(),
        before + 3
    );
    assert!(crate::index_search_ui::test_preview_completion_waiting_for(
        held_beta.0
    ));
    drop(held_beta);
    until(
        previews_idle,
        "the second stale read releases the final old slot",
    );
    assert_eq!(read_preview().as_str(), "alpha preview");
    assert_eq!(
        crate::index_search_ui::test_preview_started_count(),
        before + 3
    );
    println!(
        "files-search-preview-bound-v1 backend={backend} requests=35 started=3 held_slots=2 latest=alpha"
    );
    assert_eq!(panel(&app).as_ref(), Some(&first));
    let weston_keys = std::env::var_os("JWM_FILE_SEARCH_PRIVATE_WESTON_WINDOW").is_some();
    if backend == "x11" || weston_keys {
        let send_key = |key| {
            if backend == "x11" {
                private_x11_search_key(key);
            } else {
                private_weston_search_key(&first, key);
            }
        };
        send_key("Escape");
        until(|| read_preview().is_empty(), "Escape closes the preview");
        assert!(alpha.grab_focus());
        send_key("space");
        until(
            || read_preview().as_str() == "alpha preview",
            "Space on the result opens the same scoped preview",
        );
        send_key("Escape");
        until(
            || read_preview().is_empty(),
            "clear the ready preview before holding a read",
        );
        let held = HeldPreview::new("sub/alpha/same-preview.txt");
        send_key("space");
        until(
            || crate::index_search_ui::test_preview_completion_waiting_for(held.0),
            "the alpha preview read is held before keyboard navigation",
        );
        send_key("Down");
        until(
            || {
                beta.has_focus()
                    && results.selected_row().as_ref() == Some(&beta)
                    && preview_path.text().as_str() == "sub/beta/same-preview.txt"
                    && read_preview().as_str() == "beta preview"
            },
            "Down renders the exact next preview without waiting for the old read",
        );
        drop(held);
        until(
            || {
                !crate::index_search_ui::test_preview_completion_waiting_for(
                    "sub/alpha/same-preview.txt",
                )
            },
            "the canceled alpha preview completed without publication",
        );
        assert_eq!(preview_path.text().as_str(), "sub/beta/same-preview.txt");
        assert_eq!(read_preview().as_str(), "beta preview");
        send_key("Up");
        until(
            || {
                alpha.has_focus()
                    && results.selected_row().as_ref() == Some(&alpha)
                    && preview_path.text().as_str() == "sub/alpha/same-preview.txt"
                    && read_preview().as_str() == "alpha preview"
            },
            "Up restores the preceding row and its exact preview",
        );
        send_key("Up");
        let boundary_pressed = Instant::now();
        until(
            || {
                assert!(alpha.has_focus());
                assert_eq!(results.selected_row().as_ref(), Some(&alpha));
                assert_eq!(read_preview().as_str(), "alpha preview");
                boundary_pressed.elapsed() >= Duration::from_millis(150)
            },
            "Up on the first row keeps the current preview and does not wrap",
        );
        println!("GTK4 {backend} search: Up/Down followed the exact text preview without wrapping");
        send_key("Tab");
        until(
            || preview_text.has_focus(),
            "Tab brings keyboard focus into the read-only preview",
        );
        send_key("Down");
        let body_down = Instant::now();
        until(
            || {
                assert!(preview_text.has_focus());
                assert_eq!(results.selected_row().as_ref(), Some(&alpha));
                assert_eq!(read_preview().as_str(), "alpha preview");
                body_down.elapsed() >= Duration::from_millis(150)
            },
            "Down in the preview body remains a text-navigation key",
        );
        let reads_before_return = crate::index_search_ui::test_preview_started_count();
        send_key("Shift+Tab");
        until(
            || {
                alpha.has_focus()
                    && results.selected_row().as_ref() == Some(&alpha)
                    && preview_path.text().as_str() == "sub/alpha/same-preview.txt"
                    && read_preview().as_str() == "alpha preview"
            },
            "Shift+Tab returns to the exact result without closing the preview",
        );
        assert_eq!(
            crate::index_search_ui::test_preview_started_count(),
            reads_before_return
        );
        send_key("Tab");
        until(
            || preview_text.has_focus() && read_preview().as_str() == "alpha preview",
            "Tab re-enters the retained preview",
        );
        println!("GTK4 {backend} search: Shift+Tab returned to the exact row without rereading");
        send_key("Escape");
        until(
            || read_preview().is_empty() && alpha.has_focus(),
            "Escape from the preview text returns focus to the selected result",
        );
        preview.emit_clicked();
        until(
            || read_preview().as_str() == "alpha preview",
            "the explicit button also opens the selected text",
        );
        preview.emit_clicked();
        until(
            || read_preview().is_empty(),
            "the button also closes the preview",
        );
        if std::env::var_os("JWM_FILE_SEARCH_PREVIEW_ATSPI").is_some() {
            for (row, path, first_line) in [
                (&alpha, "sub/alpha/same-preview.txt", "alpha preview"),
                (&beta, "sub/beta/same-preview.txt", "beta preview"),
            ] {
                results.select_row(Some(row));
                assert!(row.grab_focus());
                external_preview_accessibility("row_before", path, "");
                let hold = first_line == "alpha preview";
                crate::index_search_ui::hold_test_preview_completion(hold);
                send_key("space");
                if hold {
                    until(
                        crate::index_search_ui::test_preview_completion_waiting,
                        "the completed preview is held before publication",
                    );
                } else {
                    until(
                        || read_preview().as_str() == first_line,
                        "the expected preview loaded before the external AT-SPI check",
                    );
                }
                send_key("Tab");
                until(
                    || preview_text.has_focus(),
                    "the preview text has GTK focus",
                );
                if hold {
                    assert!(read_preview().is_empty());
                    external_preview_accessibility("preview_loading", path, "");
                    crate::index_search_ui::hold_test_preview_completion(false);
                    until(
                        || read_preview().as_str() == first_line && preview_text.has_focus(),
                        "the completed read publishes without stealing preview focus",
                    );
                }
                external_preview_accessibility("preview", path, first_line);
                send_key("Escape");
                until(
                    || read_preview().is_empty() && row.has_focus(),
                    "Escape restores GTK focus to the exact row",
                );
                external_preview_accessibility("row_after", path, "");
            }
            let held = HeldPreview::new("sub/alpha/same-preview.txt");
            results.select_row(Some(&alpha));
            assert!(alpha.grab_focus());
            send_key("space");
            until(
                || crate::index_search_ui::test_preview_completion_waiting_for(held.0),
                "AT-SPI rapid switching holds the old alpha completion",
            );
            results.select_row(Some(&beta));
            assert!(beta.grab_focus());
            send_key("space");
            until(
                || read_preview().as_str() == "beta preview",
                "keyboard beta preview bypasses the held alpha completion",
            );
            send_key("Tab");
            until(
                || preview_text.has_focus(),
                "the latest beta text has focus",
            );
            external_preview_accessibility("preview", "sub/beta/same-preview.txt", "beta preview");
            assert!(crate::index_search_ui::test_preview_completion_waiting_for(
                held.0
            ));
            drop(held);
            until(
                previews_idle,
                "the held alpha completion drained after the AT-SPI check",
            );
            assert!(preview_text.has_focus());
            external_preview_accessibility("preview", "sub/beta/same-preview.txt", "beta preview");
            send_key("Escape");
            until(
                || read_preview().is_empty() && beta.has_focus(),
                "Escape after the late completion restores the exact beta row",
            );
            external_preview_accessibility("row_after", "sub/beta/same-preview.txt", "");
            println!(
                "files-search-preview-atspi-latest-v1 backend={backend} text_and_focus_preserved=true"
            );
        }
        if std::env::var_os("JWM_FILE_SEARCH_PREVIEW_WARM_RECEIPTS").is_some() {
            let mut samples_us = Vec::new();
            for trial in 0..30 {
                let (row, label, payload) = if trial % 2 == 0 {
                    (&alpha, "alpha", "alpha preview")
                } else {
                    (&beta, "beta", "beta preview")
                };
                results.select_row(Some(row));
                assert!(row.grab_focus());
                assert!(read_preview().is_empty());
                let started = Instant::now();
                send_key("space");
                until(
                    || read_preview().as_str() == payload,
                    "keyboard preview displays the exact selected text",
                );
                let elapsed_us = started.elapsed().as_micros();
                assert!(preview_text.is_visible());
                assert_eq!(
                    preview_path.text().as_str(),
                    format!("sub/{label}/same-preview.txt")
                );
                assert_eq!(panel(&app).as_ref(), Some(&first));
                samples_us.push(elapsed_us);
                println!(
                    "files-search-preview-warm-v1 backend={backend} trial={} row={label} driver_to_text_us={elapsed_us}",
                    trial + 1,
                );
                send_key("Escape");
                until(
                    || {
                        read_preview().is_empty()
                            && preview_path.text().is_empty()
                            && row.has_focus()
                    },
                    "Escape clears preview and returns focus to the selected result",
                );
            }
            samples_us.sort_unstable();
            // Nearest-rank percentiles for exactly 30 samples. Timing includes
            // the key driver's target/focus checks, not compositor paint.
            println!(
                "files-search-preview-warm-summary-v1 backend={backend} n=30 p50_us={} p95_us={}",
                samples_us[14], samples_us[28],
            );
        }
        results.select_row(Some(&alpha));
        assert!(alpha.grab_focus());
        send_key("ctrl+f");
        until(
            || {
                gtk::prelude::GtkWindowExt::focus(&first).is_some_and(|focus| {
                    focus == *query.upcast_ref::<gtk::Widget>() || focus.is_ancestor(&query)
                }) && query.selection_bounds() == Some((0, query.text_length().into()))
            },
            "Ctrl+F focuses the same search and selects the entire previous query",
        );
        send_key("alt+Down");
        until(
            || alpha.has_focus() && results.selected_row().as_ref() == Some(&alpha),
            "Alt+Down restores focus to the exact selected result",
        );
        assert!(read_preview().is_empty());
        send_key("ctrl+f");
        until(
            || query.selection_bounds() == Some((0, query.text_length().into())),
            "Ctrl+F can return to and select the previous query",
        );
        send_key("k");
        until(
            || query.text().as_str() == "k" && results.row_at_index(0).is_none(),
            "typing replaces the query without running a new search",
        );
        send_key("alt+Down");
        let entry_focused = || {
            gtk::prelude::GtkWindowExt::focus(&first).is_some_and(|focus| {
                focus == *query.upcast_ref::<gtk::Widget>() || focus.is_ancestor(&query)
            })
        };
        let empty_key = Instant::now();
        until(
            || {
                assert!(entry_focused());
                assert!(results.row_at_index(0).is_none());
                empty_key.elapsed() >= Duration::from_millis(150)
            },
            "Alt+Down is inert before new results exist",
        );
        send_key("Return");
        until(
            || {
                let names = row_names(&results);
                names.len() == 3 && names.iter().all(|name| name.starts_with("sub/kind-item-"))
            },
            "Return runs the new query in the same panel",
        );
        assert_eq!(panel(&app).as_ref(), Some(&first));
        println!("GTK4 {backend} search: Ctrl+F reused the panel for a different query");

        assert!(results.selected_row().is_none());
        assert!(query.grab_focus());
        let first_result = results.row_at_index(0).unwrap();
        send_key("alt+Down");
        until(
            || first_result.has_focus() && results.selected_row().as_ref() == Some(&first_result),
            "Alt+Down focuses the first displayed result when none was selected",
        );
        assert!(read_preview().is_empty());
        println!(
            "GTK4 {backend} search: Alt+Down focused selected or first result, not an empty query"
        );

        assert!(query.grab_focus());
        send_key("space");
        until(
            || query.text().contains(' '),
            "Space in the query remains literal input",
        );
        assert!(read_preview().is_empty());
        assert_eq!(panel(&app).as_ref(), Some(&first));
        println!("GTK4 {backend} search preview: Space and Escape verified via native keyboard");
    }

    let queue_while_held = || {
        until(
            previews_idle,
            "prior preview callbacks finished before cancellation coverage",
        );
        query.set_text("");
        query.set_text("same-preview.txt");
        query.emit_activate();
        until(
            || row_names(&results) == preview_rows,
            "the duplicate-name results are ready for cancellation coverage",
        );
        let before = crate::index_search_ui::test_preview_started_count();
        let held_alpha = HeldPreview::new("sub/alpha/same-preview.txt");
        let held_beta = HeldPreview::new("sub/beta/same-preview.txt");
        for (index, path) in [(0, held_alpha.0), (1, held_beta.0)] {
            results.select_row(results.row_at_index(index).as_ref());
            assert!(preview.is_sensitive());
            preview.emit_clicked();
            until(
                || crate::index_search_ui::test_preview_completion_waiting_for(path),
                "the cancellation fixture occupies both read slots",
            );
        }
        results.select_row(results.row_at_index(0).as_ref());
        preview.emit_clicked();
        assert_eq!(
            crate::index_search_ui::test_preview_started_count(),
            before + 2
        );
        (held_alpha, held_beta, before)
    };
    for mode in ["dismiss", "query"] {
        let (held_alpha, held_beta, before) = queue_while_held();
        if mode == "dismiss" {
            preview.emit_clicked();
        } else {
            query.set_text("changed query cancels the queued preview");
        }
        assert!(read_preview().is_empty() && preview_path.text().is_empty());
        assert!(!previews_idle());
        drop((held_alpha, held_beta));
        until(
            previews_idle,
            "cancelled requests drained without starting queued work",
        );
        assert_eq!(
            crate::index_search_ui::test_preview_started_count(),
            before + 2
        );
        assert!(read_preview().is_empty() && preview_path.text().is_empty());
        println!(
            "files-search-preview-cancel-v1 backend={backend} mode={mode} queued_started=false"
        );
    }

    let overlong = "\u{fffd}".repeat(jwm_file_core::NameQuery::MAX_BYTES / 3 + 1);
    query.set_text(&overlong);
    query.emit_activate();
    assert_eq!(query.text().as_str(), overlong);
    let status: gtk::Label = named(&first, "jwm-files-index-status");
    assert!(status.text().contains("UTF-8 字节"));
    assert!(!copy.is_sensitive());
    assert!(results.row_at_index(0).is_none());
    let (held_alpha, held_beta, before) = queue_while_held();
    first.close();
    until(
        || !first.is_visible(),
        "the first indexed view closed while its watched root remained cached",
    );
    assert!(
        !previews_idle(),
        "closed panels must not hide live reads from device preflight"
    );
    let reopened = open();
    let reopened_query: gtk::Entry = named(&reopened, "jwm-files-index-query");
    let reopened_results: gtk::ListBox = named(&reopened, "jwm-files-index-results");
    let reopened_preview: gtk::Button = named(&reopened, "jwm-files-index-preview");
    let reopened_text: gtk::TextView = named(&reopened, "jwm-files-index-preview-text");
    let reopened_content = || {
        let buffer = reopened_text.buffer();
        buffer.text(&buffer.start_iter(), &buffer.end_iter(), true)
    };
    reopened_query.set_text("same-preview.txt");
    reopened_query.emit_activate();
    until(
        || row_names(&reopened_results) == preview_rows,
        "the reopened panel has its own result scope while old callbacks remain held",
    );
    reopened_results.select_row(reopened_results.row_at_index(0).as_ref());
    reopened_preview.emit_clicked();
    assert_eq!(
        crate::index_search_ui::test_preview_started_count(),
        before + 2
    );
    assert!(
        reopened_content().is_empty(),
        "reopening must not bypass the process read limit"
    );
    drop(held_alpha);
    until(
        || reopened_content().as_str() == "alpha preview",
        "the reopened panel starts its latest request in the released slot",
    );
    assert!(!previews_idle());
    drop(held_beta);
    until(
        previews_idle,
        "closed-panel reads drained without resurrecting their queued preview",
    );
    assert_eq!(
        crate::index_search_ui::test_preview_started_count(),
        before + 3
    );
    assert!(read_preview().is_empty() && preview_path.text().is_empty());
    assert_eq!(reopened_content().as_str(), "alpha preview");
    reopened.close();
    println!(
        "files-search-preview-cancel-v1 backend={backend} mode=close queued_started=false preflight_waited=true reopened_started=1"
    );
    assert_eq!(
        browser.title().as_deref(),
        Some(crate::browser_title(root.as_os_str()).as_str()),
        "closing the search without Reveal does not change the browser directory",
    );
    let renamed_name = OsStr::from_bytes(b"hit-\x81.txt");
    let renamed = sub.join(renamed_name);
    fs::rename(&raw, &renamed).unwrap();
    let second = open();
    let query: gtk::Entry = named(&second, "jwm-files-index-query");
    let results: gtk::ListBox = named(&second, "jwm-files-index-results");
    let status: gtk::Label = named(&second, "jwm-files-index-status");
    query.set_text(r"\x80");
    query.emit_activate();
    until(
        || status.text() == "没有匹配的文件名。",
        "the reopened watched index removed the old native spelling",
    );
    assert!(results.row_at_index(0).is_none());
    query.set_text(r"\x81");
    query.emit_activate();
    until(
        || {
            row_text(&results).as_deref() == Some(r"sub/hit-\x81.txt")
                && results.row_at_index(1).is_none()
        },
        "the reopened watched index found the renamed native bytes",
    );
    results.select_row(results.row_at_index(0).as_ref());
    let reveal: gtk::Button = named(&second, "jwm-files-index-reveal");
    assert!(reveal.is_sensitive());
    if backend == "x11" {
        assert!(results.row_at_index(0).unwrap().grab_focus());
        private_x11_search_key("ctrl+Return");
    } else {
        reveal.emit_clicked();
    }
    until(
        || {
            !second.is_visible()
                && selection::positions(&selected.selection())
                    .map(|row| model.native_name_at(row).unwrap())
                    .collect::<Vec<_>>()
                    == [renamed_name.to_owned()]
        },
        "the indexed result revealed and selected the exact renamed native row",
    );
    assert_eq!(
        browser.title().as_deref(),
        Some(crate::browser_title(sub.as_os_str()).as_str())
    );
    assert_eq!(tabs(), 2, "the selected directory opened in a separate tab");
    let renamed_meta = fs::metadata(&renamed).unwrap();
    assert_eq!(
        (renamed_meta.dev(), renamed_meta.ino()),
        (original.dev(), original.ino())
    );
    until(
        || {
            gtk::prelude::GtkWindowExt::focus(&browser).is_some_and(|focus| {
                focus == *list.upcast_ref::<gtk::Widget>() || focus.is_ancestor(&list)
            })
        },
        "successful indexed Reveal returned keyboard focus to the primary list",
    );
    action(&browser, "win.search-subdirectories");
    until(|| second.is_mapped(), "the previous search panel returned");
    assert_eq!(panel(&app).as_ref(), Some(&second));
    assert_eq!(query.text().as_str(), r"\x81");
    assert_eq!(results.selected_row(), results.row_at_index(0));
    assert_eq!(row_text(&results).as_deref(), Some(r"sub/hit-\x81.txt"));
    assert!(reveal.is_sensitive());
    second.close();
    list.grab_focus();
    action(&browser, "win.copy-file");
    let previous = app.windows();
    crate::open_window(&app, &destination, &fixture.0, &[], &buffer);
    let target = app
        .windows()
        .into_iter()
        .find(|window| !previous.contains(window))
        .unwrap();
    until(
        || {
            target.title().as_deref()
                == Some(crate::browser_title(destination.as_os_str()).as_str())
        },
        "the exact indexed selection's paste destination committed",
    );
    let status: gtk::Label = named(&target, "jwm-files-operation-status");
    let copied = format!(
        "已复制：{} → {}",
        crate::trash_ui::display_path(renamed.as_os_str()),
        crate::trash_ui::display_path(destination.as_os_str())
    );
    action(&target, "win.paste-file");
    until(
        || {
            // Publication precedes the durable copy's staging cleanup and completion notice.
            status.text().as_str() == copied
                && fs::read(destination.join(renamed_name))
                    .is_ok_and(|bytes| bytes == b"native raw payload")
        },
        "native Copy/Paste completed the revealed renamed payload and staging cleanup",
    );
    assert_copy_destination(&destination, &[renamed_name]);
    assert_eq!(fs::read(&unicode).unwrap(), b"genuine Unicode payload");
    assert_eq!(fs::read(&literal).unwrap(), b"literal backslash payload");
    assert_eq!(
        fs::read(&hidden).unwrap(),
        b"hidden payload stays outside the search scope"
    );
    action(&browser, "win.location");
    let address = descendants(browser.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    address.set_text(&crate::native_path::path_text(&root).0);
    address.emit_activate();
    until(
        || browser.title().as_deref() == Some(crate::browser_title(root.as_os_str()).as_str()),
        "the original search root reopened for the hidden opt-in",
    );
    let hidden_panel = open();
    let query: gtk::Entry = named(&hidden_panel, "jwm-files-index-query");
    let results: gtk::ListBox = named(&hidden_panel, "jwm-files-index-results");
    let show_hidden: gtk::CheckButton = named(&hidden_panel, "jwm-files-index-show-hidden");
    let copy: gtk::Button = named(&hidden_panel, "jwm-files-index-copy-path");
    assert!(!show_hidden.is_active());
    let rows = || row_names(&results);
    let mut visible = [
        r"sub/hit-\x81.txt",
        "sub/hit-\u{fffd}.txt",
        r"sub/hit-\\x80.txt",
    ]
    .map(str::to_owned)
    .to_vec();
    visible.sort();
    let hidden_child_label = r".hidden-dir%\x82/hit-plain.txt";
    let mut complete = visible.clone();
    complete.extend([
        r"sub/.hit-\x80.txt".to_owned(),
        hidden_child_label.to_owned(),
    ]);
    complete.sort();
    query.set_text("hit-");
    query.emit_activate();
    until(
        || rows() == visible,
        "the default query excluded the hidden file and directory",
    );
    results.select_row(results.row_at_index(0).as_ref());
    assert!(copy.is_sensitive());
    show_hidden.set_active(true);
    assert!(
        show_hidden.is_sensitive(),
        "hidden scope remains adjustable while its read is pending"
    );
    assert!(results.selected_row().is_none() && !copy.is_sensitive());
    show_hidden.set_active(false);
    show_hidden.set_active(true);
    until(
        || rows() == complete,
        "the latest rapid toggle rebuilt the same query with hidden items",
    );
    assert_eq!(query.text().as_str(), "hit-");
    assert!(results.selected_row().is_none() && !copy.is_sensitive());
    let choose_hidden_parent = || {
        let row = (0..5)
            .find_map(|index| {
                let row = results.row_at_index(index)?;
                let label = row.child().and_downcast::<gtk::Label>()?;
                (label.text() == hidden_child_label).then_some(row)
            })
            .unwrap();
        results.select_row(Some(&row));
    };
    choose_hidden_parent();
    show_hidden.set_active(false);
    assert!(results.selected_row().is_none() && !copy.is_sensitive());
    until(
        || rows() == visible,
        "turning hidden items off left no rows from the opted-in cache",
    );
    assert_eq!(query.text().as_str(), "hit-");
    show_hidden.set_active(true);
    until(
        || rows() == complete,
        "hidden results returned only after an explicit fresh opt-in",
    );
    assert!(results.selected_row().is_none());
    choose_hidden_parent();
    copy.emit_clicked();
    let hidden_uri = clipboard_text(&clipboard);
    assert!(hidden_uri.starts_with("file://"));
    assert_eq!(
        gio::File::for_uri(&hidden_uri).path().as_ref(),
        Some(&hidden_child)
    );
    let reveal: gtk::Button = named(&hidden_panel, "jwm-files-index-reveal");
    reveal.emit_clicked();
    until(
        || {
            !hidden_panel.is_visible()
                && browser.title().as_deref()
                    == Some(crate::browser_title(hidden_parent.as_os_str()).as_str())
                && selection::positions(&selected.selection())
                    .map(|row| model.native_name_at(row).unwrap())
                    .collect::<Vec<_>>()
                    == [OsStr::new("hit-plain.txt").to_owned()]
        },
        "a plain file beneath the hidden native parent was revealed exactly",
    );
    let hidden_toggle = descendants(browser.upcast_ref())
        .into_iter()
        .find_map(|widget| {
            let toggle = widget.downcast::<gtk::ToggleButton>().ok()?;
            (toggle.label().as_deref() == Some("隐藏项")).then_some(toggle)
        })
        .unwrap();
    assert!(
        hidden_toggle.is_active(),
        "an opted-in hidden parent reveal enables the primary hidden view"
    );
    list.grab_focus();
    action(&browser, "win.copy-file");
    let copied = format!(
        "已复制：{} → {}",
        crate::trash_ui::display_path(hidden_child.as_os_str()),
        crate::trash_ui::display_path(destination.as_os_str())
    );
    action(&target, "win.paste-file");
    until(
        || {
            status.text().as_str() == copied
                && fs::read(destination.join("hit-plain.txt"))
                    .is_ok_and(|bytes| bytes == b"hidden parent payload")
        },
        "the hidden-parent reveal copied its exact payload through the normal action",
    );
    assert_copy_destination(&destination, &[renamed_name, OsStr::new("hit-plain.txt")]);
    assert_eq!(fs::read(&hidden_child).unwrap(), b"hidden parent payload");
    action(&browser, "win.search-subdirectories");
    until(|| hidden_panel.is_mapped(), "the opted-in panel returned");
    assert!(show_hidden.is_active());
    hidden_panel.close();
    action(&browser, "win.location");
    address.set_text(&crate::native_path::path_text(&root).0);
    address.emit_activate();
    until(
        || browser.title().as_deref() == Some(crate::browser_title(root.as_os_str()).as_str()),
        "the opted-in panel's original root reopened again",
    );
    let default_panel = open();
    let default_hidden: gtk::CheckButton = named(&default_panel, "jwm-files-index-show-hidden");
    assert!(!default_hidden.is_active());
    let default_query: gtk::Entry = named(&default_panel, "jwm-files-index-query");
    let default_results: gtk::ListBox = named(&default_panel, "jwm-files-index-results");
    default_query.set_text("hit-");
    default_query.emit_activate();
    until(
        || row_names(&default_results) == visible,
        "a fresh default panel reused no hidden results from the last opted-in cache",
    );
    let kind: gtk::DropDown = named(&default_panel, "jwm-files-index-kind");
    let relevance: gtk::CheckButton = named(&default_panel, "jwm-files-index-relevance");
    let copy: gtk::Button = named(&default_panel, "jwm-files-index-copy-path");
    let reveal: gtk::Button = named(&default_panel, "jwm-files-index-reveal");
    assert_eq!(kind.selected(), 0);
    default_query.set_text("kind-item");
    default_query.emit_activate();
    let all_kinds = [
        "sub/kind-item-file",
        r"sub/kind-item-folder%\x84",
        "sub/kind-item-link",
    ]
    .map(str::to_owned);
    for ranked in [false, true] {
        relevance.set_active(ranked);
        kind.set_selected(0);
        until(
            || row_names(&default_results) == all_kinds,
            "Any included the regular file, directory and named symlink",
        );
        let symlink_row = (0..3)
            .find_map(|index| {
                let row = default_results.row_at_index(index)?;
                let label = row.child().and_downcast::<gtk::Label>()?;
                (label.text() == "sub/kind-item-link").then_some(row)
            })
            .unwrap();
        default_results.select_row(Some(&symlink_row));
        assert!(copy.is_sensitive() && !reveal.is_sensitive());
        kind.set_selected(1);
        assert!(default_results.selected_row().is_none() && !copy.is_sensitive());
        until(
            || row_names(&default_results) == ["sub/kind-item-file"],
            "the Regular filter reran the same query without following the symlink",
        );
        assert_eq!(default_query.text().as_str(), "kind-item");
        default_results.select_row(default_results.row_at_index(0).as_ref());
        assert!(copy.is_sensitive() && reveal.is_sensitive());
        kind.set_selected(2);
        assert!(default_results.selected_row().is_none() && !copy.is_sensitive());
        until(
            || row_names(&default_results) == [r"sub/kind-item-folder%\x84"],
            "the Directory filter reran the same query without another Enter",
        );
        assert_eq!(default_query.text().as_str(), "kind-item");
        default_results.select_row(default_results.row_at_index(0).as_ref());
        assert!(copy.is_sensitive() && reveal.is_sensitive());
        copy.emit_clicked();
        let uri = clipboard_text(&clipboard);
        assert!(uri.starts_with("file://"));
        assert_eq!(
            gio::File::for_uri(&uri).path().as_ref(),
            Some(&directory_kind)
        );
    }
    reveal.emit_clicked();
    until(
        || {
            !default_panel.is_visible()
                && browser.title().as_deref()
                    == Some(crate::browser_title(sub.as_os_str()).as_str())
                && selection::positions(&selected.selection())
                    .map(|row| model.native_name_at(row).unwrap())
                    .collect::<Vec<_>>()
                    == [directory_name.to_owned()]
        },
        "the indexed directory revealed its actual parent and selected the exact native folder",
    );
    let directory_row = selection::positions(&selected.selection()).next().unwrap();
    let item = model
        .item(directory_row)
        .and_downcast::<glib::BoxedAnyObject>()
        .unwrap();
    assert_eq!(
        item.borrow::<crate::row_model::RowPresentation>().kind,
        jwm_file_core::FileKind::Directory
    );
    let revealed_directory = fs::metadata(&directory_kind).unwrap();
    assert_eq!(
        (revealed_directory.dev(), revealed_directory.ino()),
        (original_directory.dev(), original_directory.ino())
    );

    action(&browser, "win.search-subdirectories");
    until(
        || default_panel.is_mapped(),
        "the directory-filtered panel returned",
    );
    assert_eq!(kind.selected(), 2);
    default_panel.close();
    let regular_panel = open();
    let query: gtk::Entry = named(&regular_panel, "jwm-files-index-query");
    let results: gtk::ListBox = named(&regular_panel, "jwm-files-index-results");
    let kind: gtk::DropDown = named(&regular_panel, "jwm-files-index-kind");
    let reveal: gtk::Button = named(&regular_panel, "jwm-files-index-reveal");
    kind.set_selected(1);
    query.set_text("kind-item");
    query.emit_activate();
    until(
        || row_names(&results) == ["kind-item-file"],
        "the final Regular result retained its reveal capability",
    );
    results.select_row(results.row_at_index(0).as_ref());
    reveal.emit_clicked();
    until(
        || {
            !regular_panel.is_visible()
                && selection::positions(&selected.selection())
                    .map(|row| model.native_name_at(row).unwrap())
                    .collect::<Vec<_>>()
                    == [OsStr::new("kind-item-file").to_owned()]
        },
        "the filtered regular result revealed the exact native item",
    );
    list.grab_focus();
    action(&browser, "win.copy-file");
    let copied = format!(
        "已复制：{} → {}",
        crate::trash_ui::display_path(regular_kind.as_os_str()),
        crate::trash_ui::display_path(destination.as_os_str())
    );
    action(&target, "win.paste-file");
    until(
        || {
            status.text().as_str() == copied
                && fs::read(destination.join("kind-item-file"))
                    .is_ok_and(|bytes| bytes == b"regular kind payload")
        },
        "the filtered regular reveal copied its exact payload",
    );
    assert_copy_destination(
        &destination,
        &[
            renamed_name,
            OsStr::new("hit-plain.txt"),
            OsStr::new("kind-item-file"),
        ],
    );
    assert_eq!(
        fs::read(directory_kind.join("payload")).unwrap(),
        b"directory payload"
    );
    assert_eq!(
        fs::read_link(&link_kind).unwrap(),
        PathBuf::from("kind-item-file")
    );
    target.close();
    browser.close();
    println!(
        "GTK4 recursive index: raw bytes, genuine Unicode and a literal backslash displayed and queried as distinct names"
    );
    println!(
        "GTK4 recursive index: watched reopen observed a native rename and revealed/copied its exact original inode"
    );
    println!(
        "GTK4 recursive index: hidden opt-in reran the same query, cleared selections and revealed an exact hidden parent without cache leakage"
    );
    println!(
        "GTK4 recursive index: type changes reran both sort modes and exact directory and regular reveals preserved their native kinds"
    );
}

#[test]
#[ignore = "requires a private X11 or Wayland display and session bus; run in its own process"]
fn native_stale_pagination_recovers_first_page_without_rebinding_selection() {
    assert!(matches!(
        std::env::var("GDK_BACKEND").unwrap().as_str(),
        "x11" | "wayland"
    ));
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let root = fixture.0.join("paged-root");
    let sub = root.join("sub");
    fs::create_dir_all(&sub).unwrap();
    for index in 0..61 {
        fs::write(
            sub.join(format!("page-{index:03}.txt")),
            format!("payload {index}"),
        )
        .unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.StalePaginationAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &root,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let browser = app.active_window().unwrap();
    let (_, _, model) = primary(&browser);
    until(
        || model.native_name_at(0).as_deref() == Some(OsStr::new("sub")),
        "the pagination root committed",
    );
    action(&browser, "win.search-subdirectories");
    until(
        || panel(&app).is_some_and(|window| window.is_mapped()),
        "the paginated search panel mapped",
    );
    let panel = panel(&app).unwrap();
    let query: gtk::Entry = named(&panel, "jwm-files-index-query");
    let status: gtk::Label = named(&panel, "jwm-files-index-status");
    let results: gtk::ListBox = named(&panel, "jwm-files-index-results");
    let search: gtk::Button = named(&panel, "jwm-files-index-search");
    let next: gtk::Button = named(&panel, "jwm-files-index-next-page");
    let previous: gtk::Button = named(&panel, "jwm-files-index-previous-page");
    let copy: gtk::Button = named(&panel, "jwm-files-index-copy-path");
    let open: gtk::Button = named(&panel, "jwm-files-index-open");
    let reveal: gtk::Button = named(&panel, "jwm-files-index-reveal");
    let hidden: gtk::CheckButton = named(&panel, "jwm-files-index-show-hidden");
    let relevance: gtk::CheckButton = named(&panel, "jwm-files-index-relevance");
    let kind: gtk::DropDown = named(&panel, "jwm-files-index-kind");
    until(
        || status.text().starts_with("目录已读取"),
        "the initial index completed",
    );
    hidden.set_active(true);
    relevance.set_active(true);
    kind.set_selected(1);
    query.set_text("page-");
    query.emit_activate();
    let first_page = || {
        status.text().starts_with("第 1–50 项")
            && next.is_sensitive()
            && !previous.is_sensitive()
            && results.row_at_index(49).is_some()
            && results.row_at_index(50).is_none()
    };
    until(
        first_page,
        "the first bounded page became ready with the chosen filters",
    );
    #[cfg(feature = "watched-name-search")]
    assert_eq!(
        crate::index_search_ui::test_uses_hint_backend(&panel),
        Some(std::env::var_os("JWM_FILES_WATCHED_SEARCH").is_some_and(|v| v == "1"))
    );

    let choose = |name: &str| {
        let row = (0..50)
            .find_map(|index| {
                let row = results.row_at_index(index)?;
                let label = row.child().and_downcast::<gtk::Label>()?;
                (label.text() == name).then_some(row)
            })
            .unwrap();
        results.select_row(Some(&row));
    };
    let selected_text = || {
        results
            .selected_row()?
            .child()?
            .downcast::<gtk::Label>()
            .ok()
            .map(|label| label.text())
    };
    let same_options = || {
        assert!(hidden.is_active() && relevance.is_active());
        assert_eq!(kind.selected(), 1);
    };
    let wait_stale = || {
        until(
            || status.text() == "目录已更新。按 Enter 或点击「查找」重新查找。",
            "the timer marked the old generation stale",
        );
        assert!(search.is_sensitive());
        assert!(!next.is_sensitive() && !previous.is_sensitive());
        assert!(!copy.is_sensitive() && !reveal.is_sensitive());
    };
    choose("sub/page-005.txt");
    let original = fs::metadata(sub.join("page-005.txt")).unwrap();
    fs::rename(sub.join("page-060.txt"), sub.join("retired-060.txt")).unwrap();
    wait_stale();
    let clipboard = gtk::prelude::WidgetExt::display(&browser).clipboard();
    clipboard.set_text("stale pagination guard");
    copy.emit_clicked();
    reveal.emit_clicked();
    assert_eq!(clipboard_text(&clipboard), "stale pagination guard");
    assert!(panel.is_visible());
    query.emit_activate();
    until(
        || first_page() && selected_text().as_deref() == Some("sub/page-005.txt"),
        "Enter recovered the first page and the unchanged exact selected inode",
    );
    #[cfg(feature = "watched-name-search")]
    assert_eq!(
        crate::index_search_ui::test_uses_hint_backend(&panel),
        Some(false)
    );

    same_options();
    copy.emit_clicked();
    assert_eq!(
        clipboard_text(&clipboard),
        sub.join("page-005.txt").to_str().unwrap()
    );
    let held = fixture.0.join("held-original-005");
    fs::rename(sub.join("page-005.txt"), &held).unwrap();
    fs::write(
        sub.join("page-005.txt"),
        b"replacement must not be reselected",
    )
    .unwrap();
    assert_ne!(
        fs::metadata(sub.join("page-005.txt")).unwrap().ino(),
        original.ino()
    );
    assert!(open.is_sensitive());
    open.emit_clicked();
    until(
        || {
            status.text() == crate::index_search_ui::CHANGED_ITEM
                || status.text() == "目录已更新。按 Enter 或点击「查找」重新查找。"
        },
        "direct activation rejected the replaced selected inode",
    );
    assert!(!open.is_sensitive() && !reveal.is_sensitive());
    assert!(panel.is_visible());
    search.emit_clicked();
    until(
        first_page,
        "the Search button recovered the current literal after inode replacement",
    );
    assert!(results.selected_row().is_none() && !copy.is_sensitive() && !reveal.is_sensitive());
    same_options();

    choose("sub/page-006.txt");
    assert!(next.is_sensitive());
    // Do not dispatch GTK between the mutation and click: this reaches the
    // worker's old-cursor rejection before the UI's stale timer can run.
    fs::rename(sub.join("page-059.txt"), sub.join("retired-059.txt")).unwrap();
    next.emit_clicked();
    assert!(!next.is_sensitive());
    until(
        first_page,
        "an immediate Next click retried the latest first page after rejecting its old cursor",
    );
    assert_eq!(selected_text().as_deref(), Some("sub/page-006.txt"));
    same_options();
    next.emit_clicked();
    until(
        || {
            status.text().starts_with("第 51–59 项")
                && previous.is_sensitive()
                && results.row_at_index(8).is_some()
                && results.row_at_index(9).is_none()
        },
        "the refreshed second page committed",
    );
    choose("sub/page-055.txt");
    assert!(results.selected_row().unwrap().grab_focus());
    fs::rename(sub.join("page-001.txt"), sub.join("retired-001.txt")).unwrap();
    previous.emit_clicked();
    assert!(!previous.is_sensitive());
    until(
        first_page,
        "an immediate Previous click recovered the latest first page",
    );
    assert!(
        results.selected_row().is_none(),
        "recovery must not resurrect an older page bookmark's selection, got {:?}; removed page-001 still listed = {}",
        selected_text(),
        row_names(&results)
            .iter()
            .any(|name| name == "sub/page-001.txt"),
    );
    assert!(!copy.is_sensitive() && !reveal.is_sensitive());
    same_options();
    assert_eq!(query.text().as_str(), "page-");

    fs::rename(sub.join("page-058.txt"), root.join("changed-literal.txt")).unwrap();
    wait_stale();
    query.set_text("changed-literal");
    query.emit_activate();
    until(
        || row_names(&results) == ["changed-literal.txt"],
        "a different literal ran immediately from a stale view",
    );
    assert!(!next.is_sensitive() && !previous.is_sensitive());
    until(
        || {
            (0..model.n_items()).any(|row| {
                model.native_name_at(row).as_deref() == Some(OsStr::new("changed-literal.txt"))
            })
        },
        "the main same-root listing refreshed while the search remained usable",
    );
    choose("changed-literal.txt");
    assert!(copy.is_sensitive() && reveal.is_sensitive());
    copy.emit_clicked();
    assert_eq!(
        clipboard_text(&clipboard),
        root.join("changed-literal.txt").to_str().unwrap()
    );
    same_options();
    assert_eq!(fs::metadata(&held).unwrap().ino(), original.ino());
    assert_eq!(fs::read(&held).unwrap(), b"payload 5");
    assert_eq!(
        fs::read(sub.join("page-005.txt")).unwrap(),
        b"replacement must not be reselected"
    );
    query.set_text("page-");
    query.emit_activate();
    until(first_page, "the multi-page results returned");
    choose("sub/page-045.txt");
    let scroll = descendants(panel.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::ScrolledWindow>().ok())
        .find(|scroll| results.is_ancestor(scroll))
        .unwrap()
        .vadjustment();
    until(
        || scroll.page_size() > 0.0 && scroll.upper() > scroll.page_size(),
        "the results have a scrollable allocation",
    );
    assert!(results.selected_row().unwrap().grab_focus());
    scroll.set_value(scroll.upper() - scroll.page_size());
    let position = scroll.value();
    assert!(position > 0.0);
    let rows = row_names(&results);
    reveal.emit_clicked();
    until(
        || !panel.is_visible(),
        "revealing the selected result hid the panel",
    );
    action(&browser, "win.search-subdirectories");
    until(|| panel.is_mapped(), "the same paginated panel reopened");
    assert_eq!(query.text().as_str(), "page-");
    assert_eq!(selected_text().as_deref(), Some("sub/page-045.txt"));
    assert_eq!(row_names(&results), rows);
    assert_eq!(scroll.value(), position);
    assert!(next.is_sensitive() && !previous.is_sensitive());
    same_options();
    panel.close();
    browser.close();
    println!(
        "GTK4 recursive pagination: stale Enter/Search recovered exact selections while replacement inodes stayed unselected"
    );
    println!(
        "GTK4 recursive pagination: immediate Next/Previous discarded old pagination and recovered the latest first page with the same filters"
    );
    println!(
        "GTK4 recursive pagination: a changed literal ran from a stale view without manual refresh"
    );
}

#[test]
#[ignore = "requires the private nested JWM and real Fcitx Pinyin driver"]
fn native_fcitx_pinyin_commit_does_not_submit_filename_search() {
    assert_eq!(std::env::var("GDK_BACKEND").as_deref(), Ok("wayland"));
    assert!(std::env::var_os("DISPLAY").is_none());
    assert!(std::env::var_os("GTK_IM_MODULE").is_none());
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
    let receipt = runtime.join("files-pinyin-acceptance");
    assert!(receipt.is_dir());
    let shortcut_flow = std::env::var_os("JWM_FILES_PINYIN_SHORTCUTS").is_some();
    assert_eq!(crate::index_search_ui::test_submitted_query_count(), 0);

    gtk::init().unwrap();
    let fixture = Fixture::new();
    let sub = fixture.0.join("search-root").join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("你好.txt"), b"exact Unicode target").unwrap();
    fs::write(sub.join("nihao.txt"), b"Latin decoy").unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.PinyinAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let root = sub.parent().unwrap();
    let buffer = copy_ui::CopyBuffer::default();
    crate::open_window(&app, root, &fixture.0, &[], &buffer);
    let browser = app.active_window().unwrap();
    let (_, _, model) = primary(&browser);
    until(
        || model.native_name_at(0).as_deref() == Some(OsStr::new("sub")),
        "the Pinyin fixture directory committed",
    );
    action(&browser, "win.search-subdirectories");
    until(
        || panel(&app).is_some_and(|window| window.is_mapped()),
        "the Pinyin fixture search panel mapped",
    );
    let window = panel(&app).unwrap();
    let query: gtk::Entry = named(&window, "jwm-files-index-query");
    let results: gtk::ListBox = named(&window, "jwm-files-index-results");
    let status: gtk::Label = named(&window, "jwm-files-index-status");
    until(
        || status.text().starts_with("目录已读取"),
        "the Pinyin fixture index is ready",
    );
    assert!(query.grab_focus());
    assert!(query.text().is_empty());
    assert!(results.row_at_index(0).is_none());
    let preedit = Rc::new(RefCell::new(Vec::new()));
    if shortcut_flow {
        let text = descendants(query.upcast_ref())
            .into_iter()
            .find_map(|widget| widget.downcast::<gtk::Text>().ok())
            .expect("GTK entry's editable text widget");
        let observed = preedit.clone();
        text.connect_preedit_changed(move |_, value| observed.borrow_mut().push(value.to_owned()));
    }
    fs::write(receipt.join("ready"), b"").unwrap();

    let count = crate::index_search_ui::test_submitted_query_count;
    let preview_text: gtk::TextView = named(&window, "jwm-files-index-preview-text");
    let preview_path: gtk::Label = named(&window, "jwm-files-index-preview-path");
    let read_preview = || {
        let buffer = preview_text.buffer();
        buffer.text(&buffer.start_iter(), &buffer.end_iter(), true)
    };
    if shortcut_flow {
        until(
            || {
                assert!(window.is_mapped());
                assert!(query.text().is_empty());
                assert!(results.row_at_index(0).is_none());
                assert_eq!(count(), 0);
                let preedit = preedit.borrow();
                receipt.join("escape-delivered").is_file()
                    && preedit.iter().any(|value| value == "ni hao")
                    && preedit.last().is_some_and(String::is_empty)
            },
            "real Escape cleared GTK preedit without searching or closing the panel",
        );
        assert!(
            gtk::prelude::GtkWindowExt::focus(&window).is_some_and(|focus| {
                focus == *query.upcast_ref::<gtk::Widget>() || focus.is_ancestor(&query)
            })
        );
        assert!(read_preview().is_empty());
        fs::write(receipt.join("escape-checked"), b"").unwrap();
    }
    until(
        || {
            assert_eq!(count(), 0, "preedit or its commit submitted a search");
            assert!(results.row_at_index(0).is_none());
            assert!(read_preview().is_empty());
            query.text().as_str() == "你好"
        },
        "the chosen key committed the first real Pinyin candidate, exactly 你好",
    );
    // Keep pumping the GTK main loop before the driver can submit with Return.
    let committed = Instant::now();
    until(
        || {
            assert_eq!(count(), 0, "candidate commit queued a delayed search");
            assert_eq!(query.text().as_str(), "你好");
            assert!(results.row_at_index(0).is_none());
            committed.elapsed() >= Duration::from_millis(350)
        },
        "the IME commit settled with no query",
    );
    fs::write(receipt.join("committed"), b"").unwrap();

    until(
        || {
            assert!(count() <= 1, "Return submitted more than once");
            count() == 1 && row_names(&results) == ["sub/你好.txt"]
        },
        "a distinct real Return returned only the exact Unicode path",
    );
    let answered = Instant::now();
    until(
        || {
            assert_eq!(count(), 1);
            assert_eq!(row_names(&results), ["sub/你好.txt"]);
            answered.elapsed() >= Duration::from_millis(350)
        },
        "the exact result settled with no duplicate search",
    );
    if shortcut_flow {
        assert!(query.grab_focus());
        // GTK selects the whole entry when it receives focus from a
        // different widget. Start an additive preedit, not a replacement of
        // the already committed query whose results are under test.
        let end = query.text_length().into();
        query.select_region(end, end);
        assert!(query.selection_bounds().is_none());
        assert_eq!(query.position(), end);
        let query_has_focus = || {
            gtk::prelude::GtkWindowExt::focus(&window).is_some_and(|focus| {
                focus == *query.upcast_ref::<gtk::Widget>() || focus.is_ancestor(&query)
            })
        };
        fs::write(receipt.join("result-ready"), b"").unwrap();
        until(
            || preedit.borrow().last().is_some_and(|text| !text.is_empty()),
            "real Pinyin preedit started with the existing results still visible",
        );
        assert!(query_has_focus());
        assert_eq!(query.text().as_str(), "你好");
        assert_eq!(row_names(&results), ["sub/你好.txt"]);
        assert_eq!(count(), 1);
        fs::write(receipt.join("result-preedit"), b"").unwrap();
        until(
            || receipt.join("result-preedit-shortcut-sent").is_file(),
            "the driver pressed Alt+Down during preedit",
        );
        let shortcut_sent = Instant::now();
        until(
            || {
                assert!(query_has_focus());
                assert!(preedit.borrow().last().is_some_and(|text| !text.is_empty()));
                assert_eq!(query.text().as_str(), "你好");
                assert_eq!(row_names(&results), ["sub/你好.txt"]);
                assert_eq!(count(), 1);
                shortcut_sent.elapsed() >= Duration::from_millis(300)
            },
            "Alt+Down kept focus and existing results intact during composition",
        );
        fs::write(receipt.join("result-preedit-shortcut-checked"), b"").unwrap();
        until(
            || {
                query_has_focus()
                    && preedit.borrow().last().is_some_and(String::is_empty)
                    && query.text().as_str() == "你好"
            },
            "Escape cleared the second preedit without committing or moving focus",
        );
        fs::write(receipt.join("result-preedit-cleared"), b"").unwrap();
        let row = results.row_at_index(0).unwrap();
        let row_has_focus = || {
            results.selected_row().as_ref() == Some(&row)
                && gtk::prelude::GtkWindowExt::focus(&window).is_some_and(|focus| {
                    focus == *row.upcast_ref::<gtk::Widget>() || focus.is_ancestor(&row)
                })
        };
        until(
            row_has_focus,
            "native Alt+Down selected and focused the exact Unicode result",
        );
        assert!(read_preview().is_empty());
        fs::write(receipt.join("result-focused"), b"").unwrap();
        until(
            || {
                assert_eq!(count(), 1, "Space on the result submitted another search");
                read_preview().as_str() == "exact Unicode target"
                    && preview_path.text().as_str() == "sub/你好.txt"
            },
            "native Space on the exact result opened its read-only preview",
        );
        assert!(!preview_text.is_editable());
        fs::write(receipt.join("preview-ready"), b"").unwrap();
        until(
            || read_preview().is_empty() && preview_path.text().is_empty() && row_has_focus(),
            "native Escape closed only the preview and returned to the exact result",
        );
        assert_eq!(count(), 1);
        assert_eq!(query.text().as_str(), "你好");
        assert!(window.is_mapped());
        println!(
            "files-pinyin-shortcuts-v1 escape_cancel=true space_commit_queries=0 submit_queries=1 preview_exact=true escape_focus=true"
        );
    } else {
        println!("files-pinyin-search-v1 commit_queries=0 submit_queries=1 unicode_exact=true");
    }
    window.close();
    browser.close();
}

#[test]
#[ignore = "requires an isolated native GTK display and session bus"]
fn native_search_replaces_visible_panel_after_its_directory_changes() {
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let alpha = fixture.0.join("scope-alpha");
    let beta = fixture.0.join("scope-beta");
    fs::create_dir_all(alpha.join("alpha")).unwrap();
    fs::create_dir_all(beta.join("beta")).unwrap();
    fs::write(alpha.join("alpha/continuation.txt"), b"alpha").unwrap();
    fs::write(beta.join("beta/continuation.txt"), b"beta").unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.SearchScopeAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &alpha,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let browser = app.active_window().unwrap();
    let (_, _, model) = primary(&browser);
    until(
        || model.native_name_at(0).as_deref() == Some(OsStr::new("alpha")),
        "the original scope is loaded",
    );
    let search = || {
        action(&browser, "win.search-subdirectories");
        until(
            || panel(&app).is_some_and(|window| window.is_mapped()),
            "search panel mapped",
        );
        panel(&app).unwrap()
    };
    let enter = |window: &gtk::Window| {
        let query: gtk::Entry = named(window, "jwm-files-index-query");
        query.set_text("continuation");
        query.emit_activate();
        named::<gtk::ListBox>(window, "jwm-files-index-results")
    };

    let toolbar_search: gtk::Button = named(&browser, "jwm-files-find-recursive");
    assert_eq!(toolbar_search.label().as_deref(), Some("搜子目录"));
    assert_eq!(
        toolbar_search.action_name().as_deref(),
        Some("win.search-subdirectories")
    );
    assert!(toolbar_search.is_visible() && toolbar_search.is_sensitive());
    toolbar_search.emit_clicked();
    until(
        || panel(&app).is_some_and(|window| window.is_mapped()),
        "recursive search toolbar action mapped the panel",
    );
    let old = panel(&app).unwrap();
    let results = enter(&old);
    until(
        || row_text(&results).as_deref() == Some("alpha/continuation.txt"),
        "alpha result in the original panel",
    );
    assert_eq!(search(), old, "the same live scope must reuse its panel");

    action(&browser, "win.location");
    let address = descendants(browser.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    address.set_text(&crate::native_path::path_text(&beta).0);
    address.emit_activate();
    let beta_title = crate::browser_title(beta.as_os_str());
    until(
        || {
            browser.title().as_deref() == Some(beta_title.as_str())
                && model.native_name_at(0).as_deref() == Some(OsStr::new("beta"))
        },
        "the same browsing tab committed a different directory",
    );
    assert!(
        old.is_visible(),
        "fixture requires an already visible search panel"
    );

    let new = search();
    assert_ne!(
        new, old,
        "SCOPE_GATE: visible stale search panel intercepted the action"
    );
    assert!(!old.is_visible(), "an invalidated search panel must close");
    assert_eq!(search(), new, "the new live scope must reuse its panel");
    let new_results = enter(&new);
    until(
        || row_text(&new_results).as_deref() == Some("beta/continuation.txt"),
        "only the current directory's result is shown",
    );
    assert!(new_results.row_at_index(1).is_none());
    new.close();
    browser.close();
    println!("SCOPE_GATE: stale visible panel was replaced and exact new scope opened");
}

#[test]
#[ignore = "requires a private X11 display with XTEST and a session bus"]
fn native_search_preview_copies_only_selected_unicode_text() {
    let display = std::env::var_os("JWM_FILE_SEARCH_PRIVATE_DISPLAY").expect("private display");
    assert_eq!(
        std::env::var_os("DISPLAY").as_deref(),
        Some(display.as_os_str())
    );
    assert_eq!(std::env::var("GDK_BACKEND").as_deref(), Ok("x11"));
    assert!(std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some());
    gtk::init().unwrap();

    let fixture = Fixture::new();
    let root = fixture.0.join("copy-preview-root");
    let cases = [
        ("alpha", "洞口 α / café %203"),
        ("beta", "北京 β / cafe\u{0301} +4"),
    ];
    let body = |which: usize| {
        let (folder, extract) = cases[which];
        format!("{folder} first line\n{extract}\n{folder} last line")
    };
    for (which, (folder, _)) in cases.iter().enumerate() {
        fs::create_dir_all(root.join(folder)).unwrap();
        fs::write(root.join(folder).join("same-preview.txt"), body(which)).unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.SelectedPreviewCopyAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &root,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let browser = app.active_window().unwrap();
    let (_, _, model) = primary(&browser);
    until(|| model.n_items() == 2, "preview test root loaded");
    action(&browser, "win.search-subdirectories");
    until(
        || panel(&app).is_some_and(|window| window.is_mapped()),
        "search exists on the private display",
    );
    let pane = panel(&app).unwrap();
    let query: gtk::Entry = named(&pane, "jwm-files-index-query");
    let results: gtk::ListBox = named(&pane, "jwm-files-index-results");
    let status: gtk::Label = named(&pane, "jwm-files-index-status");
    let preview: gtk::TextView = named(&pane, "jwm-files-index-preview-text");
    let path: gtk::Label = named(&pane, "jwm-files-index-preview-path");
    until(
        || status.text().starts_with("目录已读取"),
        "recursive index ready",
    );
    query.set_text("same-preview.txt");
    query.emit_activate();
    until(
        || results.row_at_index(1).is_some() && results.row_at_index(2).is_none(),
        "both same-name matches present",
    );

    let clipboard = gtk::prelude::WidgetExt::display(&browser).clipboard();
    let changed = Rc::new(std::cell::Cell::new(false));
    let handler = clipboard.connect_changed({
        let changed = changed.clone();
        move |_| changed.set(true)
    });

    let read_external = || {
        let mut consumer = std::process::Command::new("timeout")
            .args([
                "5s",
                "xclip",
                "-selection",
                "clipboard",
                "-t",
                "UTF8_STRING",
                "-out",
            ])
            .env("DISPLAY", &display)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        until(
            || consumer.try_wait().unwrap().is_some(),
            "separate X11 clipboard client returned",
        );
        let output = consumer.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "external clipboard read failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };

    clipboard.set_text("private UTF-8 receiver control");
    assert_eq!(read_external(), b"private UTF-8 receiver control");
    for order in [[0_usize, 1], [1, 0]] {
        clipboard.set_text("private stale clipboard sentinel");
        for which in order {
            let (folder, extract) = cases[which];
            let expected_path = format!("{folder}/same-preview.txt");
            let expected_body = body(which);
            let row = results.row_at_index(i32::try_from(which).unwrap()).unwrap();
            assert_eq!(
                row.child()
                    .and_downcast::<gtk::Label>()
                    .unwrap()
                    .text()
                    .as_str(),
                expected_path.as_str()
            );
            if results.selected_row().as_ref() != Some(&row) || !row.has_focus() {
                private_x11_search_key("alt+Down");
                until(
                    || results.selected_row().is_some_and(|row| row.has_focus()),
                    "search focus moved to an exact result",
                );
                if results.selected_row().as_ref() != Some(&row) {
                    private_x11_search_key(if which == 0 { "Up" } else { "Down" });
                }
            }
            until(
                || row.has_focus() && results.selected_row().as_ref() == Some(&row),
                "native navigation selected the exact same-name result",
            );
            private_x11_search_key("space");
            let buffer = preview.buffer();
            until(
                || {
                    path.text().as_str() == expected_path.as_str()
                        && buffer
                            .text(&buffer.start_iter(), &buffer.end_iter(), true)
                            .as_str()
                            == expected_body.as_str()
                },
                "preview loaded the exact three lines",
            );
            private_x11_search_key("Tab");
            until(
                || preview.has_focus(),
                "native Tab focused the read-only body",
            );
            assert!(!preview.is_editable());
            for key in ["ctrl+Home", "Down", "Home", "shift+End"] {
                private_x11_search_key(key);
            }
            until(
                || {
                    buffer.selection_bounds().is_some_and(|(start, end)| {
                        start.line() == 1 && buffer.text(&start, &end, true).as_str() == extract
                    })
                },
                "native keys selected line two without its newline",
            );
            changed.set(false);
            private_x11_search_key("ctrl+c");
            until(|| changed.get(), "native copy published selected text");
            assert_eq!(clipboard_text(&clipboard).as_bytes(), extract.as_bytes());
            assert!(preview.has_focus());

            assert_eq!(read_external(), extract.as_bytes());
            private_x11_search_key("Escape");
            until(
                || !preview.is_mapped() && row.has_focus(),
                "Escape returned to the exact result",
            );
            assert_eq!(
                fs::read(root.join(folder).join("same-preview.txt")).unwrap(),
                body(which).as_bytes()
            );
        }
    }
    clipboard.disconnect(handler);
    pane.close();
    browser.close();
    println!(
        "Native X11 preview copy: four exact UTF-8 selections reached an independent clipboard client; source bytes and result focus preserved"
    );
}

#[test]
#[ignore = "requires a private native browser and synthetic search corpus"]
#[cfg(feature = "watched-name-search")]
fn native_first_search_negative_and_deep() {
    gtk::init().unwrap();
    let root = PathBuf::from(std::env::var_os("JWM_DIAGNOSTIC_SEARCH_ROOT").unwrap());
    let scenario = std::env::var("JWM_DIAGNOSTIC_SEARCH_SCENARIO").unwrap();
    let hint = std::env::var_os("JWM_FILES_WATCHED_SEARCH").is_some_and(|value| value == "1");
    assert!(root.starts_with(std::env::temp_dir()));
    let expected_rows = if scenario == "deep" {
        1
    } else {
        assert_eq!(scenario, "empty");
        0
    };
    let query_text = if expected_rows == 1 {
        "深层唯一标志.txt"
    } else {
        "正文中的唯一干扰词"
    };
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.DeepSearchDiagnostic")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &root,
        &root,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let browser = app.active_window().unwrap();
    let (_, _, model) = primary(&browser);
    until(|| model.n_items() >= 100, "the diagnostic root committed");
    let started = Instant::now();
    action(&browser, "win.search-subdirectories");
    until(
        || panel(&app).is_some_and(|window| window.is_mapped()),
        "the native search panel mapped",
    );
    let pane = panel(&app).unwrap();
    let query: gtk::Entry = named(&pane, "jwm-files-index-query");
    let status: gtk::Label = named(&pane, "jwm-files-index-status");
    let results: gtk::ListBox = named(&pane, "jwm-files-index-results");
    let copy: gtk::Button = named(&pane, "jwm-files-index-copy-path");
    let open: gtk::Button = named(&pane, "jwm-files-index-open");
    let preview: gtk::Button = named(&pane, "jwm-files-index-preview");
    query.set_text(query_text);
    query.emit_activate();
    until(
        || {
            if expected_rows == 1 {
                status.text().starts_with("第 1–1 项") && results.row_at_index(0).is_some()
            } else {
                status.text().as_str() == "没有匹配的文件名。"
            }
        },
        "the first search produced its expected result state",
    );
    let result_ms = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(crate::index_search_ui::test_uses_hint_backend(&pane), Some(hint));
    assert!(results.row_at_index(expected_rows).is_none());
    if expected_rows == 1 {
        let row = results.row_at_index(0).unwrap();
        let label = row.child().and_downcast::<gtk::Label>().unwrap();
        let expected = (0..12).fold(PathBuf::new(), |parent, n| parent.join(format!("d{n:02}")));
        let expected = expected.join(query_text);
        assert_eq!(label.text().as_str(), expected.to_str().unwrap());
        results.select_row(Some(&row));
        assert!(preview.is_sensitive());
        preview.emit_clicked();
        let view: gtk::TextView = named(&pane, "jwm-files-index-preview-text");
        until(
            || {
                let buffer = view.buffer();
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), true).as_str()
                    == "deep-content-proof\n"
            },
            "the exact deep file contents were previewed",
        );
    } else {
        assert!(results.selected_row().is_none());
        assert!(!copy.is_sensitive() && !open.is_sensitive() && !preview.is_sensitive());
    }
    println!(
        "files-first-scope-v1 scenario={scenario} hint={hint} rows={expected_rows} result_ms={result_ms:.3}"
    );
    pane.close();
    browser.close();
}
