use crate::{copy_ui, row_model::FileRowModel, view_preferences};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    cell::RefCell,
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut result = vec![widget.clone()];
    let mut next = widget.first_child();
    while let Some(child) = next {
        next = child.next_sibling();
        result.extend(descendants(&child));
    }
    result
}
#[track_caller]
fn until(mut ready: impl FnMut() -> bool, description: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "view preferences timed out: {description}"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}
fn primary(window: &gtk::ApplicationWindow) -> (gtk::MultiSelection, FileRowModel) {
    descendants(window.upcast_ref())
        .into_iter()
        .find_map(|w| {
            let list = w.downcast::<gtk::ListView>().ok()?;
            let selection = list.model().and_downcast::<gtk::MultiSelection>()?;
            let model = selection.model().and_downcast::<FileRowModel>()?;
            Some((selection, model))
        })
        .unwrap()
}
fn icons(window: &gtk::ApplicationWindow) -> gtk::ToggleButton {
    descendants(window.upcast_ref())
        .into_iter()
        .find_map(|w| {
            let button = w.downcast::<gtk::ToggleButton>().ok()?;
            (button.label().as_deref() == Some("图标")).then_some(button)
        })
        .unwrap()
}
fn details(window: &gtk::ApplicationWindow) -> bool {
    window
        .lookup_action("listing-details")
        .unwrap()
        .state()
        .unwrap()
        .get::<bool>()
        .unwrap()
}
fn order(window: &gtk::ApplicationWindow) -> String {
    window
        .lookup_action("listing-order")
        .unwrap()
        .state()
        .unwrap()
        .str()
        .unwrap()
        .to_owned()
}
fn files(path: &std::path::Path) -> Vec<(PathBuf, Vec<u8>, u64, i64, i64)> {
    let mut result = Vec::new();
    for entry in fs::read_dir(path).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            result.extend(files(&path));
        } else {
            let metadata = fs::metadata(&path).unwrap();
            result.push((
                path.clone(),
                fs::read(path).unwrap(),
                metadata.ino(),
                metadata.mtime(),
                metadata.mtime_nsec(),
            ));
        }
    }
    result.sort();
    result
}
#[test]
#[ignore = "requires a private native X11 or Wayland display; run in its own process"]
fn native_view_preferences_survive_new_windows_and_reload_without_reveal_writes() {
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "jwm-view-preferences-{}-{nonce}",
        std::process::id()
    )));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let home = fixture.0.join("home");
    let state = fixture.0.join("state");
    let source = home.join("source");
    fs::create_dir_all(&source).unwrap();
    fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
    fs::write(source.join(".hidden"), b"hidden").unwrap();
    fs::write(source.join("a-small"), [0u8; 10]).unwrap();
    fs::write(source.join("z-large"), [0u8; 2048]).unwrap();
    view_preferences::initialize_for_test(Some(home.clone()), Some(state.clone()));
    until(view_preferences::is_idle, "initial preferences loaded");
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.ViewPreferencesAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::CopyBuffer::default();
    let open = || {
        let prior = app.windows();
        crate::open_window(&app, &source, &home, &[], &buffer);
        let window = app
            .windows()
            .into_iter()
            .find(|w| !prior.contains(w))
            .unwrap()
            .downcast::<gtk::ApplicationWindow>()
            .unwrap();
        until(|| primary(&window).1.n_items() == 2, "new window committed");
        window
    };
    let action = |window: &gtk::ApplicationWindow, name: &str| {
        gtk::prelude::WidgetExt::activate_action(window, name, None).unwrap()
    };
    let sort = |window: &gtk::ApplicationWindow, value: &str| {
        gtk::prelude::WidgetExt::activate_action(
            window,
            "win.listing-order",
            Some(&value.to_variant()),
        )
        .unwrap()
    };
    let first = open();
    action(&first, "win.listing-details");
    sort(&first, "size-desc");
    until(
        || {
            view_preferences::is_idle()
                && details(&first)
                && order(&first) == "size-desc"
                && primary(&first).1.native_name_at(0).as_deref()
                    == Some(std::ffi::OsStr::new("z-large"))
        },
        "explicit details and size order persisted",
    );
    for (key, command, grid) in [
        ("ctrl+2", "win.show-grid", true),
        ("ctrl+1", "win.show-list", false),
    ] {
        if std::env::var("GDK_BACKEND").as_deref() == Ok("x11") {
            let view = descendants(first.upcast_ref())
                .into_iter()
                .find(|w| w.is_mapped() && (w.is::<gtk::ListView>() || w.is::<gtk::GridView>()))
                .unwrap();
            assert!(view.grab_focus());
            let xdo = |args: &[&str]| {
                let output = std::process::Command::new("xdotool")
                    .args(args)
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{output:?}");
                String::from_utf8(output.stdout).unwrap()
            };
            let xid = xdo(&[
                "search",
                "--onlyvisible",
                "--pid",
                &std::process::id().to_string(),
                "--name",
                "^JWM Files",
            ]);
            assert_eq!(xid.lines().count(), 1);
            xdo(&["windowfocus", "--sync", xid.trim()]);
            xdo(&["key", "--clearmodifiers", key]);
        } else {
            action(&first, command);
        }
        until(
            || icons(&first).is_active() == grid && view_preferences::is_idle(),
            "explicit view shortcut saved",
        );
    }
    let second = open();
    assert!(details(&second));
    assert_eq!(order(&second), "size-desc");
    assert_eq!(
        primary(&second).1.native_name_at(0).as_deref(),
        Some(std::ffi::OsStr::new("z-large"))
    );
    let views = descendants(second.upcast_ref())
        .into_iter()
        .find(|widget| widget.widget_name() == "jwm-files-view-menu")
        .unwrap()
        .downcast::<gtk::MenuButton>()
        .unwrap();
    let choices = descendants(views.upcast_ref());
    let choice = |label: &str| {
        choices
            .iter()
            .find_map(|widget| {
                let toggle = widget.downcast_ref::<gtk::ToggleButton>()?;
                (toggle.label().as_deref() == Some(label)).then_some(toggle)
            })
            .unwrap()
    };
    views.popup();
    until(|| choice("列表").is_mapped(), "view choices opened");
    assert!(choice("列表").is_active());
    choice("隐藏项").emit_clicked();
    until(
        || primary(&second).1.n_items() == 3,
        "view menu shows hidden file",
    );
    action(&second, "win.show-hidden");
    until(
        || primary(&second).1.n_items() == 2,
        "hidden shortcut and menu agree",
    );
    assert!(!choice("隐藏项").is_active());
    // Distinct windows edit distinct fields without reverting each other's current preferences.
    choice("图标").emit_clicked();
    until(
        || {
            icons(&second).is_active()
                && !choice("列表").is_active()
                && !choice("图标").is_mapped()
                && view_preferences::is_idle()
        },
        "toolbar grid preference saved",
    );
    sort(&first, "name-desc");
    until(view_preferences::is_idle, "other window order saved");
    let third = open();
    assert!(icons(&third).is_active());
    assert!(details(&third));
    assert_eq!(order(&third), "name-desc");
    for window in [&first, &second, &third] {
        window.close();
    }
    view_preferences::initialize_for_test(Some(home.clone()), Some(state.clone()));
    until(
        view_preferences::is_idle,
        "preferences reloaded from isolated store",
    );
    let reloaded = open();
    assert!(icons(&reloaded).is_active());
    assert!(details(&reloaded));
    assert_eq!(order(&reloaded), "name-desc");
    let persisted = files(&state);
    assert!(
        !persisted.is_empty(),
        "explicit preferences created isolated persisted state"
    );
    // Reusing an already open icon window must also keep the persisted default untouched.
    let reused_reply = Rc::new(RefCell::new(None));
    let mut target = None;
    until(
        || {
            target = crate::reveal_windows::find(&app, &source);
            target.is_some()
        },
        "existing icon window is available for reveal",
    );
    let request = crate::RevealRequest {
        names: vec!["z-large".into()],
        indexed: None,
        expires: None,
        expected_selection: None,
        complete: Some(Box::new({
            let reply = reused_reply.clone();
            move |result| {
                reply.replace(Some(result));
            }
        })),
    };
    target.unwrap().submit(request, "");
    until(
        || reused_reply.borrow().is_some(),
        "same-window reveal completed",
    );
    assert!(reused_reply.borrow().as_ref().unwrap().is_ok());
    assert!(
        !icons(&reloaded).is_active(),
        "same-window reveal forces a local list"
    );
    until(view_preferences::is_idle, "same-window reveal stayed idle");
    assert_eq!(
        files(&state),
        persisted,
        "same-window reveal did not rewrite persisted state"
    );
    let prior = app.windows();
    let reply = Rc::new(RefCell::new(None));
    crate::open_window_with_reveal(
        &app,
        &source,
        &home,
        &[],
        &buffer,
        Some(crate::RevealRequest {
            names: vec!["a-small".into()],
            indexed: None,
            expires: None,
            expected_selection: None,
            complete: Some(Box::new({
                let reply = reply.clone();
                move |result| {
                    reply.replace(Some(result));
                }
            })),
        }),
    );
    let reveal = app
        .windows()
        .into_iter()
        .find(|w| !prior.contains(w))
        .unwrap()
        .downcast::<gtk::ApplicationWindow>()
        .unwrap();
    until(|| reply.borrow().is_some(), "internal reveal completed");
    assert!(reply.borrow().as_ref().unwrap().is_ok());
    assert!(!icons(&reveal).is_active(), "reveal uses a local list view");
    until(view_preferences::is_idle, "reveal coordinator idle");
    assert_eq!(
        files(&state),
        persisted,
        "internal reveal did not write preferences"
    );
    let ordinary = open();
    assert!(
        icons(&ordinary).is_active(),
        "next ordinary window retains saved grid preference"
    );
    assert_eq!(files(&state), persisted);
    for window in app.windows() {
        window.close();
    }
    println!(
        "GTK4 view preferences: explicit fields merged across windows and reload; internal reveal stayed local without persisted writes"
    );
}
