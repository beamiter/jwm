use crate::{copy_ui, row_model::FileRowModel};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    ffi::OsStr,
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

fn until(mut ready: impl FnMut() -> bool, description: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "navigation shortcuts timed out: {description}"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

#[test]
#[ignore = "requires a private X11 or Wayland display (X11 uses xdotool); run in its own process"]
fn native_parent_and_refresh_shortcuts_follow_exact_requested_scope() {
    let backend = std::env::var("GDK_BACKEND").unwrap();
    assert!(matches!(backend.as_str(), "x11" | "wayland"));
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(
        std::env::temp_dir().join(format!("jwm-navigation-{}-{nonce}", std::process::id())),
    );
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let ancestor = fixture.0.join(OsStr::from_bytes(b"parent%\x80"));
    let child_name = OsStr::from_bytes(b"child%\x81");
    let child = ancestor.join(child_name);
    fs::create_dir_all(&child).unwrap();
    fs::write(child.join("original.txt"), b"original view").unwrap();
    let elsewhere = fixture.0.join("elsewhere");
    let requested = elsewhere.join("requested-child");
    fs::create_dir_all(&requested).unwrap();
    fs::write(
        elsewhere.join("parent-marker"),
        b"pending destination parent",
    )
    .unwrap();
    fs::write(requested.join("requested-marker"), b"requested child").unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.NavigationShortcutsAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &child,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let browser = app.active_window().unwrap();
    let list = descendants(browser.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::ListView>().ok())
        .find(|list| {
            list.model()
                .is_some_and(|model| model.is::<gtk::MultiSelection>())
        })
        .unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    let address = descendants(browser.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    let status = descendants(browser.upcast_ref())
        .into_iter()
        .find(|widget| widget.widget_name() == "jwm-files-directory-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&browser, name, None).unwrap();
    let at = |path: &Path, names: &[&OsStr]| {
        until(
            || {
                browser.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str())
                    && model.n_items() as usize == names.len()
                    && names.iter().all(|name| {
                        (0..model.n_items())
                            .any(|row| model.native_name_at(row).as_deref() == Some(*name))
                    })
            },
            "the exact native location and entries committed",
        );
    };
    at(&child, &[OsStr::new("original.txt")]);
    for (name, shortcut) in [("up", "<Alt>Up"), ("refresh", "F5")] {
        assert!(
            app.accels_for_action(&format!("win.{name}"))
                .iter()
                .any(|value| value == shortcut)
        );
        assert!(
            descendants(browser.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
                .any(|button| button.action_name().as_deref()
                    == Some(format!("win.{name}").as_str()))
        );
    }
    let key = |shortcut: &str, name: &str| {
        assert!(list.grab_focus());
        if backend == "x11" {
            let pointer = |arguments: &[&str]| {
                let output = std::process::Command::new("xdotool")
                    .args(arguments)
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{output:?}");
                String::from_utf8(output.stdout).unwrap()
            };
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
            pointer(&["key", "--clearmodifiers", shortcut]);
        } else {
            action(name);
        }
    };
    key("alt+Up", "win.up");
    at(&ancestor, &[child_name]);
    selection.select_item(0, true);
    list.emit_by_name::<()>("activate", &[&0u32]);
    at(&child, &[OsStr::new("original.txt")]);
    selection.select_item(0, true);

    // Moving an ancestor leaves the child watch alive. Dirtying that original
    // child must refuse a replacement; F5 is the user's explicit fresh visit.
    let held = fixture.0.join("held-parent");
    fs::rename(&ancestor, &held).unwrap();
    fs::create_dir_all(&child).unwrap();
    fs::write(child.join("replacement.txt"), b"explicit replacement").unwrap();
    fs::write(
        held.join(child_name).join("original-dirty.txt"),
        b"dirty held child",
    )
    .unwrap();
    until(
        || status.text() == "目录已移动或不可用，请刷新或重新打开。",
        "automatic refresh refused the replaced ancestor",
    );
    assert_eq!(model.n_items(), 1);
    assert_eq!(
        model.native_name_at(0).as_deref(),
        Some(OsStr::new("original.txt"))
    );
    assert_eq!(
        browser.title().as_deref(),
        Some(crate::browser_title(child.as_os_str()).as_str())
    );
    key("F5", "win.refresh");
    at(&child, &[OsStr::new("replacement.txt")]);
    fs::write(child.join("accepted-watch.txt"), b"new accepted watch").unwrap();
    at(
        &child,
        &[
            OsStr::new("replacement.txt"),
            OsStr::new("accepted-watch.txt"),
        ],
    );
    assert_eq!(
        fs::read(held.join(child_name).join("original.txt")).unwrap(),
        b"original view"
    );

    // Up follows an outstanding requested location, not the previous view.
    action("win.location");
    address.set_text(&crate::native_path::path_text(&requested).0);
    address.emit_activate();
    action("win.up");
    at(
        &elsewhere,
        &[OsStr::new("requested-child"), OsStr::new("parent-marker")],
    );
    browser.close();
    println!(
        "GTK4 navigation: Alt+Up opened the exact native parent and F5 explicitly accepted a guarded replacement with a fresh watch"
    );
    println!(
        "GTK4 navigation: toolbar actions and shortcuts shared the current requested destination"
    );
}

#[test]
#[ignore = "requires a private X11 or Wayland display (X11 uses xdotool); run in its own process"]
fn native_up_reveals_only_the_exact_exited_directory() {
    let backend = std::env::var("GDK_BACKEND").unwrap();
    assert!(matches!(backend.as_str(), "x11" | "wayland"));
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture =
        Fixture(std::env::temp_dir().join(format!("jwm-up-reveal-{}-{nonce}", std::process::id())));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let parent = fixture.0.join("parent");
    fs::create_dir(&parent).unwrap();
    for index in 0..400 {
        fs::create_dir(parent.join(format!("a-{index:04}"))).unwrap();
    }
    let raw = OsStr::from_bytes(b"zz-late-%\x80");
    let peer = OsStr::new("zz-late-%�");
    let child = parent.join(raw);
    fs::create_dir(&child).unwrap();
    fs::create_dir(parent.join(peer)).unwrap();
    fs::write(parent.join(".hidden-marker"), b"hidden").unwrap();
    fs::write(child.join("child-marker"), b"exact child").unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.UpRevealAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &child,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let list = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::ListView>().ok())
        .find(|v| v.model().is_some_and(|m| m.is::<gtk::MultiSelection>()))
        .unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    let at = |path: &Path| {
        until(
            || window.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str()),
            "exact Up destination committed",
        )
    };
    let navigate = |path: &Path| {
        action("win.location");
        let entry = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|w| w.downcast::<gtk::Entry>().ok())
            .unwrap();
        entry.set_text(&crate::native_path::path_text(path).0);
        entry.emit_activate();
    };
    let view =
        || {
            descendants(window.upcast_ref())
                .into_iter()
                .find(|w| {
                    w.is_mapped()
                        && (w.clone().downcast::<gtk::ListView>().ok().is_some_and(|v| {
                            v.model().is_some_and(|m| m.is::<gtk::MultiSelection>())
                        }) || w.clone().downcast::<gtk::GridView>().ok().is_some_and(|v| {
                            v.model().is_some_and(|m| m.is::<gtk::MultiSelection>())
                        }))
                })
                .unwrap()
        };
    at(&child);
    until(|| model.n_items() == 1, "child snapshot");
    let xdo = |args: &[&str]| {
        let output = std::process::Command::new("xdotool")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    if backend == "x11" {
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
    }
    let up = || {
        assert!(view().grab_focus());
        if backend == "x11" {
            xdo(&["key", "--clearmodifiers", "alt+Up"]);
        } else {
            action("win.up");
        }
    };
    let toggle = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|w| {
            let t = w.downcast::<gtk::ToggleButton>().ok()?;
            (t.label().as_deref() == Some("图标")).then_some(t)
        })
        .unwrap();
    for mode in 0..3 {
        if mode == 1 {
            action("win.listing-details");
        }
        if mode == 2 {
            toggle.set_active(true);
            until(|| view().is::<gtk::GridView>(), "grid view mapped");
        }
        up();
        at(&parent);
        until(
            || {
                model.n_items() == 402
                    && selection.selection().size() == 1
                    && (0..model.n_items()).any(|i| {
                        selection.is_selected(i) && model.native_name_at(i).as_deref() == Some(raw)
                    })
            },
            "only raw exited directory selected",
        );
        let active = view();
        let label_text = jwm_file_core::display_native_name(raw);
        until(
            || {
                descendants(&active)
                    .into_iter()
                    .filter_map(|w| w.downcast::<gtk::Label>().ok())
                    .any(|label| {
                        if (label.text() != label_text && label.text() != format!("▸ {label_text}"))
                            || !label.is_mapped()
                        {
                            return false;
                        }
                        label.compute_bounds(&active).is_some_and(|b| {
                            b.width() > 0.0
                                && b.height() > 0.0
                                && b.y() >= 0.0
                                && b.y() + b.height() <= active.height() as f32
                        })
                    })
            },
            "late selected native directory row is realized and visible",
        );
        assert!(
            !(0..model.n_items())
                .any(|i| model.native_name_at(i).as_deref() == Some(OsStr::new(".hidden-marker")))
        );
        assert_eq!(toggle.is_active(), mode == 2);
        navigate(&child);
        at(&child);
        until(|| model.n_items() == 1, "returned to child");
    }
    // Keep the exited inode alive while replacing its name, so inode reuse cannot mask a mistake.
    let held = fixture.0.join("held-original");
    fs::rename(&child, &held).unwrap();
    fs::create_dir(&child).unwrap();
    up();
    at(&parent);
    until(|| model.n_items() == 402, "parent after replacement");
    assert_eq!(
        selection.selection().size(),
        0,
        "same-name replacement must not inherit reveal authority"
    );
    // Repeated Up must use the pending requested path rather than the old committed view.
    navigate(&child);
    action("win.up");
    action("win.up");
    at(&fixture.0);
    until(|| model.n_items() == 2, "rapid Up reached grandparent");
    assert_eq!(fs::read(held.join("child-marker")).unwrap(), b"exact child");
    window.close();
    println!(
        "GTK4 Up reveal: exact raw directory selected and scrolled in compact/details/grid; replacement skipped and pending Up followed requested paths"
    );
}
