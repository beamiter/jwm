use crate::{copy_ui, row_model::FileRowModel};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    fs,
    os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut found = vec![widget.clone()];
    let mut next = widget.first_child();
    while let Some(child) = next {
        next = child.next_sibling();
        found.extend(descendants(&child));
    }
    found
}
fn until(mut ready: impl FnMut() -> bool, why: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "path completion timed out: {why}"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn completion_keys(entry: &gtk::Entry) -> gtk::EventControllerKey {
    let controllers = entry.observe_controllers();
    (0..controllers.n_items())
        .find_map(|index| {
            let keys = controllers
                .item(index)
                .and_downcast::<gtk::EventControllerKey>()?;
            (keys.name().as_deref() == Some("jwm-files-location-completion-keys")).then_some(keys)
        })
        .unwrap()
}

#[test]
#[ignore = "requires a private X11 or Wayland display (X11 uses xdotool); run in its own process"]
fn native_location_tab_completion_preserves_native_paths_and_rejects_stale_edits() {
    use glib::translate::IntoGlib;
    let backend = std::env::var("GDK_BACKEND").unwrap();
    assert!(matches!(backend.as_str(), "x11" | "wayland"));
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "jwm-path-completion-{}-{nonce}",
        std::process::id()
    )));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let base = fixture.0.join("browse");
    let home = fixture.0.join("home");
    let unique = base.join("unique%20");
    let alpha = base.join("choice alpha");
    let beta = base.join("choice beta");
    let gamma = base.join("choice gamma");
    let raw = base.join(std::ffi::OsStr::from_bytes(b"raw%\x80"));
    let lookalike = base.join("raw%�");
    let home_choice = home.join("home-choice");
    for directory in [
        &unique,
        &alpha,
        &beta,
        &gamma,
        &raw,
        &lookalike,
        &home_choice,
    ] {
        fs::create_dir_all(directory).unwrap();
        fs::write(directory.join("marker"), b"completion target marker").unwrap();
    }
    fs::write(base.join("unique-file"), b"not a directory candidate").unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.LocationCompletionAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(&app, &base, &home, &[], &copy_ui::CopyBuffer::default());
    let browser = app.active_window().unwrap();
    let widgets = descendants(browser.upcast_ref());
    let entry = widgets
        .iter()
        .find_map(|widget| widget.clone().downcast::<gtk::Entry>().ok())
        .unwrap();
    let selection = widgets
        .iter()
        .filter_map(|widget| widget.clone().downcast::<gtk::ListView>().ok())
        .find_map(|list| list.model().and_downcast::<gtk::MultiSelection>())
        .unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    let status = widgets
        .iter()
        .find(|widget| widget.widget_name() == "jwm-files-directory-status")
        .unwrap()
        .clone()
        .downcast::<gtk::Label>()
        .unwrap();
    let keys = completion_keys(&entry);
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&browser, name, None).unwrap();
    let at = |path: &Path, count| {
        until(
            || {
                browser.title().as_deref().is_some_and(|title| {
                    title.trim_end_matches('/')
                        == crate::browser_title(path.as_os_str()).trim_end_matches('/')
                }) && model.n_items() == count
            },
            &format!("the native completion destination {path:?} committed with {count} rows"),
        )
    };
    let edit = |text: &str| {
        action("win.location");
        until(|| entry.is_mapped(), "the address entry mapped");
        assert!(entry.grab_focus());
        entry.set_text(text);
        entry.set_position(-1);
        let end = text.chars().count() as i32;
        entry.select_region(end, end);
    };
    let signal = |key: gtk::gdk::Key, modifiers: gtk::gdk::ModifierType| {
        keys.emit_by_name::<bool>("key-pressed", &[&key.into_glib(), &0u32, &modifiers])
    };
    let tab = || {
        assert!(
            signal(gtk::gdk::Key::Tab, gtk::gdk::ModifierType::empty()),
            "Tab declined text={:?} position={} selection={:?} mapped={} focus={:?}",
            entry.text(),
            entry.position(),
            entry.selection_bounds(),
            entry.is_mapped(),
            gtk::prelude::GtkWindowExt::focus(&browser).map(|widget| widget.type_().name())
        )
    };
    let resolved =
        || crate::native_path::resolve_location(entry.text().as_str(), &base, &home).unwrap();
    let matched = |path: &Path| {
        until(
            || resolved() == path && entry.text().ends_with('/'),
            "the exact directory completion appeared",
        )
    };
    let settle = || {
        let deadline = Instant::now() + Duration::from_millis(300);
        until(
            || Instant::now() >= deadline,
            "canceled local completion had an opportunity to arrive",
        );
    };
    let visit_base = || {
        edit(&crate::native_path::path_text(&base).0);
        entry.emit_activate();
        at(&base, 7);
    };
    at(&base, 7);
    let initial_title = browser.title();
    let pointer = |arguments: &[&str]| {
        let output = std::process::Command::new("xdotool")
            .args(arguments)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    if backend == "x11" {
        let xid = pointer(&[
            "search",
            "--onlyvisible",
            "--pid",
            &std::process::id().to_string(),
            "--name",
            "^JWM Files",
        ]);
        assert_eq!(xid.lines().count(), 1);
        pointer(&["windowfocus", "--sync", xid.trim()]);
        pointer(&["key", "--clearmodifiers", "ctrl+l"]);
        until(
            || {
                entry.has_focus()
                    || gtk::prelude::GtkWindowExt::focus(&browser)
                        .is_some_and(|focus| focus.is_ancestor(&entry))
            },
            "Ctrl+L focused the address entry",
        );
        pointer(&["type", "--clearmodifiers", "uni"]);
        pointer(&["key", "--clearmodifiers", "Tab"]);
        matched(&unique);
        assert_eq!(entry.text(), "unique%20/");
        assert_eq!(browser.title(), initial_title);
        pointer(&["key", "--clearmodifiers", "Return"]);
    } else {
        edit("uni");
        tab();
        matched(&unique);
        assert_eq!(entry.text(), "unique%20/");
        assert_eq!(browser.title(), initial_title);
        entry.emit_activate();
    }
    at(&unique, 1);
    assert_eq!(
        model.native_name_at(0).as_deref(),
        Some(std::ffi::OsStr::new("marker"))
    );
    visit_base();

    edit(&format!("{}/choice", base.display()));
    let cycle = |backward| {
        if backend == "x11" {
            let chord = if backward { "Shift+Tab" } else { "Tab" };
            pointer(&["key", "--clearmodifiers", chord]);
        } else if backward {
            assert!(signal(
                gtk::gdk::Key::ISO_Left_Tab,
                gtk::gdk::ModifierType::SHIFT_MASK
            ));
        } else {
            tab();
        }
    };
    cycle(false);
    matched(&alpha);
    assert_eq!(browser.title(), initial_title);
    cycle(true);
    matched(&gamma);
    cycle(true);
    matched(&beta);
    cycle(false);
    matched(&gamma);
    cycle(false);
    matched(&alpha);
    assert_eq!(browser.title(), initial_title);
    if backend == "x11" {
        pointer(&["key", "--clearmodifiers", "Return"]);
    } else {
        entry.emit_activate();
    }
    at(&alpha, 1);
    println!(
        "GTK4 {backend} location completion: Shift+Tab cycled backward through three exact paths"
    );
    visit_base();

    for prefix in ["~/", "~//"] {
        edit(&format!("{prefix}hom"));
        tab();
        matched(&home_choice);
        assert_eq!(entry.text().as_str(), format!("{prefix}home-choice/"));
        entry.emit_activate();
        at(&home_choice, 1);
        visit_base();
    }

    fs::write(raw.join(".hidden"), b"hidden refresh marker").unwrap();
    let raw_uri = gio::File::for_path(&raw).uri().to_string();
    edit(&raw_uri);
    tab();
    matched(&raw);
    assert_eq!(entry.text(), format!("{raw_uri}/"));
    entry.emit_activate();
    at(&raw, 1);
    assert!(browser.title().unwrap().contains(r"raw%\x80"));

    // Submit New Folder, then start editing before the main loop can
    // dispatch its completion. A successful mkdir alone is not a GTK receipt.
    action("win.new-folder");
    let form = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Dialog>().ok())
            .find(|d| d.is_mapped() && d.transient_for().as_ref() == Some(&browser))
    };
    until(|| form().is_some(), "New Folder mapped");
    let dialog = form().unwrap();
    let name = descendants(dialog.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-name")
        .unwrap()
        .downcast::<gtk::Entry>()
        .unwrap();
    let proof = "raw-uri-proof";
    name.set_text(proof);
    dialog.response(gtk::ResponseType::Accept);
    action("win.location");
    assert!(entry.is_mapped());
    let draft = unique.to_str().unwrap();
    entry.set_text(draft);
    entry.set_position(-1);
    until(
        || {
            model.n_items() == 2
                && (0..model.n_items()).any(|i| {
                    selection.is_selected(i)
                        && model.native_name_at(i).as_deref() == Some(std::ffi::OsStr::new(proof))
                })
        },
        "created directory selected after mutation refresh",
    );
    assert!(raw.join(proof).is_dir());
    assert!(!lookalike.join(proof).exists());
    assert_eq!(entry.text(), draft);
    assert_eq!(entry.position(), draft.chars().count() as i32);
    assert_eq!(entry.selection_bounds(), None);
    assert!(
        entry.has_focus()
            || gtk::prelude::GtkWindowExt::focus(&browser)
                .is_some_and(|focus| focus.is_ancestor(&entry))
    );
    // A plain Refresh must also leave a nonempty text selection intact.
    entry.select_region(1, 4);
    action("win.show-hidden");
    at(&raw, 3);
    assert_eq!(entry.text(), draft);
    assert_eq!(entry.selection_bounds(), Some((1, 4)));
    assert_eq!(entry.position(), 4);
    entry.emit_activate();
    at(&unique, 1);
    println!(
        "GTK4 {backend} location: New Folder refresh preserved the literal %20 draft and focus"
    );
    visit_base();

    edit("no-such-directory-prefix");
    tab();
    until(
        || status.text() == "未找到匹配的目录。",
        "no matches left the address editable",
    );
    assert_eq!(entry.text(), "no-such-directory-prefix");
    assert!(
        entry.has_focus()
            || gtk::prelude::GtkWindowExt::focus(&browser)
                .is_some_and(|focus| focus.is_ancestor(&entry))
    );
    edit("uni");
    assert!(!signal(
        gtk::gdk::Key::ISO_Left_Tab,
        gtk::gdk::ModifierType::SHIFT_MASK
    ));
    entry.select_region(0, -1);
    assert!(!signal(gtk::gdk::Key::Tab, gtk::gdk::ModifierType::empty()));
    settle();
    assert_eq!(entry.text(), "uni");

    edit("uni");
    tab();
    entry.set_text("manual override");
    entry.set_position(-1);
    settle();
    assert_eq!(entry.text(), "manual override");
    edit("uni");
    tab();
    entry.set_position(1);
    settle();
    assert_eq!(entry.text(), "uni");
    assert_eq!(entry.position(), 1);
    edit("uni");
    tab();
    entry.set_text(&crate::native_path::path_text(&home_choice).0);
    entry.emit_activate();
    at(&home_choice, 1);
    settle();
    assert_eq!(
        crate::native_path::resolve_location(entry.text().as_str(), &base, &home).unwrap(),
        home_choice
    );

    // The second editor must use the comparison directory, not the main
    // window's working directory or the process working directory.
    let literal = base.join("quote' and \\ and space ");
    fs::create_dir(&literal).unwrap();
    fs::write(literal.join("literal-marker"), b"literal").unwrap();
    action("win.comparison-pane");
    let comparison = |name: &str| {
        descendants(browser.upcast_ref())
            .into_iter()
            .find(|widget| widget.widget_name() == name)
            .unwrap()
    };
    let right = comparison("jwm-files-comparison-list")
        .downcast::<gtk::ListView>()
        .unwrap();
    let right_model = right
        .model()
        .and_downcast::<gtk::MultiSelection>()
        .unwrap()
        .model()
        .and_downcast::<FileRowModel>()
        .unwrap();
    let right_entry = comparison("jwm-files-comparison-path-entry")
        .downcast::<gtk::Entry>()
        .unwrap();
    let right_status = comparison("jwm-files-comparison-status")
        .downcast::<gtk::Label>()
        .unwrap();
    let has_row = |name: &str| {
        (0..right_model.n_items()).any(|i| right_model.native_name_at(i).is_some_and(|n| n == name))
    };
    until(
        || right.is_mapped() && has_row("marker"),
        "comparison ready",
    );
    let open_right = || {
        assert!(right.grab_focus());
        if backend == "x11" {
            pointer(&["key", "--clearmodifiers", "ctrl+l"]);
        } else {
            action("win.location");
        }
        until(
            || right_entry.is_mapped() && right_entry.selection_bounds().is_some(),
            "Ctrl+L selects the comparison address",
        );
        assert!(!entry.is_mapped());
    };
    let right_tab = |text: &str| {
        right_entry.set_text(text);
        right_entry.set_position(-1);
        let keys = completion_keys(&right_entry);
        assert!(keys.emit_by_name::<bool>(
            "key-pressed",
            &[
                &gtk::gdk::Key::Tab.into_glib(),
                &0u32,
                &gtk::gdk::ModifierType::empty()
            ]
        ));
    };
    open_right();
    right_entry.set_text(base.to_str().unwrap());
    right_entry.emit_activate();
    until(
        || has_row("unique%20"),
        "comparison visited a different directory",
    );
    open_right();
    right_tab("uni");
    until(
        || right_entry.text() == "unique%20/",
        "comparison-relative completion",
    );
    right_tab(&raw_uri);
    until(
        || right_entry.text() == format!("{raw_uri}/"),
        "comparison raw URI completion",
    );
    right_entry.emit_activate();
    until(
        || has_row(proof),
        "comparison opened the raw directory instead of its lookalike",
    );
    open_right();
    assert_eq!(right_entry.text().trim_end_matches('/'), raw_uri);
    let saved = right_status.text();
    right_tab("sftp://elsewhere.invalid/folder");
    assert_eq!(right_status.text(), "仅支持本地目录路径。");
    right_entry.set_text("file://elsewhere.invalid/folder");
    right_entry.emit_activate();
    assert!(right_entry.is_mapped() && has_row(proof));
    assert_eq!(right_status.text(), "仅支持有效的本地文件 URI。");
    right_entry.set_text(literal.to_str().unwrap());
    assert_eq!(right_status.text(), saved);
    right_entry.emit_activate();
    until(
        || has_row("literal-marker"),
        "trailing spaces and literal backslashes preserved",
    );
    open_right();
    assert_eq!(right_entry.text().as_str(), literal.to_str().unwrap());
    right_tab("~/hom");
    until(
        || right_entry.text() == "~/home-choice/",
        "comparison uses the window home",
    );
    right_tab("~///hom");
    until(
        || right_entry.text() == "~///home-choice/",
        "repeated separators keep the comparison address under the window home",
    );
    right_entry.emit_activate();
    until(
        || has_row("marker"),
        "comparison resolved the home-relative address",
    );
    at(&home_choice, 1);
    action("win.comparison-pane");
    browser.close();
    println!(
        "GTK4 location completion: Ctrl+L/Tab/Enter preserved relative, home, literal-percent and raw file-URI directory targets"
    );
    println!(
        "GTK4 location completion: sorted cycling stayed in the entry, and selection, caret, edits and navigation rejected stale work"
    );
}
