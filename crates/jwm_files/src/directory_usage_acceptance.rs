use crate::{copy_ui, row_model::FileRowModel};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    ffi::OsStr,
    fs,
    os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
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
        let path = std::env::temp_dir().join(format!(
            "jwm-directory-usage-{}-{nonce}",
            std::process::id()
        ));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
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

fn until(mut ready: impl FnMut() -> bool, description: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "directory usage timed out: {description}"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn primary_selection(window: &gtk::Window) -> gtk::MultiSelection {
    descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::ListView>().ok())
        .find_map(|list| list.model().and_downcast::<gtk::MultiSelection>())
        .unwrap()
}

fn properties(app: &gtk::Application) -> Option<gtk::Window> {
    app.windows().into_iter().find(|window| {
        window.is_visible() && window.title().as_deref() == Some("JWM Files · Properties")
    })
}

fn widget<T: glib::object::IsA<gtk::Widget> + glib::object::IsA<glib::Object>>(
    panel: &gtk::Window,
    name: &str,
) -> T {
    descendants(panel.upcast_ref())
        .into_iter()
        .find(|widget| widget.widget_name() == name)
        .unwrap_or_else(|| panic!("missing directory Properties control {name}"))
        .downcast::<T>()
        .unwrap_or_else(|_| panic!("unexpected widget type for {name}"))
}

fn calculation_controls(panel: &gtk::Window) -> (gtk::Button, gtk::Label) {
    (
        widget(panel, "jwm-files-directory-usage-calculate"),
        widget(panel, "jwm-files-directory-usage-status"),
    )
}

fn completed(status: &gtk::Label) -> bool {
    let text = status.text();
    text.contains("文件大小：8 字节")
        && text.contains("文件占用空间：")
        && text.contains("3 个文件 · 2 个子目录 · 1 个符号链接 · 0 个其他项目")
}

#[test]
#[ignore = "requires a private X11 display; run this native test in its own process"]
fn native_properties_measure_nested_directory_without_following_links() {
    assert_eq!(std::env::var("GDK_BACKEND").as_deref(), Ok("x11"));
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let parent = fixture.0.join("parent");
    let outside = fixture.0.join("outside");
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&outside).unwrap();
    let name = OsStr::from_bytes(b"folder space%\x80");
    let folder = parent.join(name);
    fs::create_dir_all(folder.join("nested/empty")).unwrap();
    fs::write(folder.join("a.txt"), b"abc").unwrap();
    fs::write(folder.join("nested/b.txt"), b"12345").unwrap();
    fs::hard_link(folder.join("a.txt"), folder.join("nested/a-hard-link")).unwrap();
    fs::write(outside.join("excluded.txt"), vec![b'x'; 4096]).unwrap();
    std::os::unix::fs::symlink(&outside, folder.join("outside-link")).unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.DirectoryUsageAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::CopyBuffer::default();
    crate::open_window(&app, &parent, &fixture.0, &[], &buffer);
    let browser = app.active_window().unwrap();
    let selection = primary_selection(&browser);
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    until(
        || {
            browser.is_mapped()
                && (0..model.n_items())
                    .any(|row| model.native_name_at(row).as_deref() == Some(name))
        },
        "the exact native directory appeared in the browser",
    );
    let row = (0..model.n_items())
        .find(|row| model.native_name_at(*row).as_deref() == Some(name))
        .unwrap();
    selection.select_item(row, true);
    let open = || {
        gtk::prelude::WidgetExt::activate_action(&browser, "win.item-properties", None).unwrap();
        until(
            || {
                properties(&app).is_some_and(|panel| {
                    panel.is_mapped()
                        && descendants(panel.upcast_ref()).iter().any(|widget| {
                            widget.widget_name() == "jwm-files-directory-usage-calculate"
                                && widget.is_mapped()
                                && widget.is_sensitive()
                        })
                })
            },
            "listed-folder Properties offered the explicit calculation button",
        );
        properties(&app).unwrap()
    };
    let panel = open();
    let (calculate, status) = calculation_controls(&panel);
    assert!(
        !completed(&status),
        "opening Properties must wait for an explicit calculation"
    );

    // Stop before dispatching the worker's GTK completion. This exercises the
    // cancellation lifecycle with a small fixture regardless of disk speed.
    calculate.emit_clicked();
    assert_eq!(calculate.label().as_deref(), Some("取消计算"));
    calculate.emit_clicked();
    until(
        || {
            calculate.is_sensitive()
                && calculate.label().as_deref() != Some("取消计算")
                && status.text().contains("取消")
        },
        "the cancelled calculation released its busy state",
    );
    calculate.emit_clicked();
    until(
        || completed(&status),
        "nested usage counted unique payload bytes and excluded the external link",
    );
    assert_eq!(calculate.label().as_deref(), Some("重新计算"));
    assert_eq!(
        fs::read(outside.join("excluded.txt")).unwrap(),
        vec![b'x'; 4096]
    );

    calculate.emit_clicked();
    let released = crate::directory_usage_ui::release_on_mount(&|path| path == folder.as_path());
    assert_eq!(released.len(), 1);
    until(
        || released[0].try_recv().is_ok(),
        "device preparation waited for the cancelled directory reader",
    );
    assert!(status.text().contains("取消"));

    calculate.emit_clicked();
    assert_eq!(calculate.label().as_deref(), Some("取消计算"));
    panel.close();
    until(
        || !panel.is_visible(),
        "closing Properties cancelled its current calculation",
    );
    let reopened = open();
    assert_ne!(panel, reopened);
    let (recalculate, new_status) = calculation_controls(&reopened);
    let deadline = Instant::now() + Duration::from_millis(50);
    until(
        || Instant::now() >= deadline,
        "closed-panel completions had an opportunity to arrive",
    );
    assert!(
        !completed(&new_status),
        "the old Properties calculation must not fill a newly opened panel"
    );
    recalculate.emit_clicked();
    until(
        || completed(&new_status),
        "the reopened panel computed its own result",
    );
    assert_eq!(fs::read(folder.join("a.txt")).unwrap(), b"abc");
    assert_eq!(fs::read(folder.join("nested/b.txt")).unwrap(), b"12345");
    assert!(folder.join("outside-link").is_symlink());
    reopened.close();
    until(
        || properties(&app).is_none(),
        "the listed-folder Properties window closed",
    );

    // FileManager1 properties requests have no pre-existing browser identity.
    // Their metadata lookup must still bind the later calculation to that
    // same directory instead of accepting a replacement at the displayed path.
    assert!(crate::properties_ui::show(
        &app,
        None,
        &folder,
        None,
        buffer.operations(&fixture.0)
    ));
    until(
        || {
            properties(&app).is_some_and(|panel| {
                descendants(panel.upcast_ref()).iter().any(|widget| {
                    widget.widget_name() == "jwm-files-directory-usage-calculate"
                        && widget.is_mapped()
                })
            })
        },
        "parentless Properties bound the queried directory identity",
    );
    let parentless = properties(&app).unwrap();
    let (stale_calculate, stale_status) = calculation_controls(&parentless);
    let held = parent.join("held-original");
    fs::rename(&folder, &held).unwrap();
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("replacement.txt"), vec![b'r'; 1000]).unwrap();
    stale_calculate.emit_clicked();
    until(
        || stale_status.text().contains("已变化"),
        "parentless Properties rejected a same-path replacement",
    );
    assert!(!stale_status.text().contains("文件大小："));
    assert_eq!(
        fs::read(folder.join("replacement.txt")).unwrap(),
        vec![b'r'; 1000]
    );
    assert_eq!(fs::read(held.join("a.txt")).unwrap(), b"abc");
    parentless.close();
    browser.close();
    println!(
        "GTK4 directory Properties: explicit calculation counted nested files, hard links and exact native paths without following an outside symlink"
    );
    println!(
        "GTK4 directory Properties: cancellation, device release and close/reopen preserved independent panel results"
    );
    println!(
        "GTK4 directory Properties: parentless requests refused a replaced directory before calculating its contents"
    );
}

#[test]
#[ignore = "requires a private X11 or Wayland display (X11 uses xdotool); run in its own process"]
fn native_grouped_properties_bind_exact_main_selection_and_cancel_stale_scope() {
    use std::{cell::Cell, ffi::OsString, os::unix::fs::MetadataExt, rc::Rc};

    assert!(matches!(
        std::env::var("GDK_BACKEND").as_deref(),
        Ok("x11" | "wayland")
    ));
    gtk::init().unwrap();
    let fixture = Fixture::new();
    let parent = fixture.0.join("grouped");
    let elsewhere = fixture.0.join("elsewhere");
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&elsewhere).unwrap();
    fs::write(elsewhere.join("scope-marker"), b"other scope").unwrap();
    let raw = OsStr::from_bytes(b"pair%\x80");
    let lookalike = OsStr::new("pair%�");
    let literal = OsStr::new(r"pair%\x80");
    let link = OsStr::from_bytes(b"link%\x81");
    fs::write(parent.join(raw), b"1234567").unwrap();
    fs::write(parent.join(lookalike), b"1234567890123").unwrap();
    fs::write(parent.join(literal), b"1234567890123456789").unwrap();
    std::os::unix::fs::symlink(OsStr::from_bytes(b"missing%\x82"), parent.join(link)).unwrap();
    fs::create_dir(parent.join("unselected-folder")).unwrap();
    let bound_names = (0..4)
        .map(|index| OsString::from(format!("bound-{index}")))
        .collect::<Vec<_>>();
    for name in &bound_names {
        fs::write(parent.join(name), b"bounded group").unwrap();
    }

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.GroupedMainPropertiesAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::CopyBuffer::default();
    crate::open_window(&app, &parent, &fixture.0, &[], &buffer);
    let browser = app.active_window().unwrap();
    let selection = primary_selection(&browser);
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    let list = descendants(browser.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::ListView>().ok())
        .find(|list| list.model().as_ref() == Some(selection.upcast_ref()))
        .unwrap();
    let status: gtk::Label = widget(&browser, "jwm-files-directory-status");
    let address = descendants(browser.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    let action = |name| {
        gtk::prelude::WidgetExt::activate_action(&browser, name, None).unwrap();
    };
    let at = |path: &std::path::Path, count| {
        until(
            || {
                browser.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str())
                    && model.n_items() == count
            },
            "the grouped Properties browser committed its native scope",
        );
    };
    let selected = || {
        crate::selection::positions(&selection.selection())
            .map(|row| model.native_name_at(row).unwrap())
            .collect::<Vec<OsString>>()
    };
    let choose = |names: &[&OsStr]| {
        selection.unselect_all();
        for name in names {
            let row = (0..model.n_items())
                .find(|row| model.native_name_at(*row).as_deref() == Some(*name))
                .unwrap();
            selection.select_item(row, false);
        }
        assert!(list.grab_focus());
    };
    let settle = || {
        let deadline = Instant::now() + Duration::from_millis(400);
        until(
            || Instant::now() >= deadline,
            "canceled local GIO completions had an opportunity to arrive",
        );
        assert!(
            properties(&app).is_none(),
            "a canceled group opened a late panel"
        );
    };
    let visit = |path: &std::path::Path, count| {
        action("win.location");
        address.set_text(&crate::native_path::path_text(path).0);
        address.emit_activate();
        at(path, count);
    };
    at(&parent, 9);
    assert!(
        app.accels_for_action("win.item-properties")
            .iter()
            .any(|accelerator| accelerator == "<Alt>Return")
    );
    let names = [raw, lookalike, literal, link];
    choose(&names);
    let committed_selection = selected();
    assert_eq!(committed_selection.len(), 4);
    let title = browser.title();
    let model_changes = Rc::new(Cell::new(0));
    model.connect_items_changed({
        let changes = model_changes.clone();
        move |_, _, _, _| changes.set(changes.get() + 1)
    });
    if std::env::var("GDK_BACKEND").as_deref() == Ok("x11") {
        let pointer = |arguments: &[&str]| {
            let output = std::process::Command::new("xdotool")
                .args(arguments)
                .output()
                .unwrap();
            assert!(output.status.success(), "{:?}", output);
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
        pointer(&["key", "--clearmodifiers", "alt+Return"]);
    } else {
        action("win.item-properties");
    }
    until(
        || properties(&app).is_some_and(|panel| panel.is_mapped()),
        "the selected native group resolved into one Properties panel",
    );
    let panel = properties(&app).unwrap();
    assert_eq!(app.windows().len(), 2);
    let labels = descendants(panel.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
        .filter(|label| {
            matches!(
                label.widget_name().as_str(),
                "jwm-files-property-path" | "jwm-files-property-detail"
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(labels.len(), 8);
    for (pair, name) in labels.as_chunks::<2>().0.iter().zip(&committed_selection) {
        assert_eq!(pair[0].widget_name(), "jwm-files-property-path");
        assert_eq!(pair[1].widget_name(), "jwm-files-property-detail");
        let (suffix, detail) = if name == raw {
            (r"pair%\x80", "大小：7 字节")
        } else if name == lookalike {
            ("pair%�", "大小：13 字节")
        } else if name == literal {
            (r"pair%\\x80", "大小：19 字节")
        } else {
            assert_eq!(name, link);
            (r"link%\x81", "链接指向：missing%\\x82")
        };
        assert_eq!(pair[0].text(), format!("{}/{suffix}", parent.display()));
        assert!(pair[1].text().contains(detail), "{}", pair[1].text());
        if name == link {
            assert!(pair[1].text().starts_with("类型：符号链接"));
        }
    }
    assert_eq!(selected(), committed_selection);
    assert_eq!(browser.title(), title);
    assert_eq!(model_changes.get(), 0);
    panel.close();
    until(|| properties(&app).is_none(), "the grouped panel closed");
    browser.present();

    let mut bounded_names = names.to_vec();
    bounded_names.extend(bound_names.iter().map(OsString::as_os_str));
    choose(&bounded_names);
    action("win.item-properties");
    until(
        || properties(&app).is_some_and(|panel| panel.is_mapped()),
        "the maximum eight-item main selection opened one panel",
    );
    let bounded_panel = properties(&app).unwrap();
    assert_eq!(
        descendants(bounded_panel.upcast_ref())
            .iter()
            .filter(|widget| widget.widget_name() == "jwm-files-property-path")
            .count(),
        8
    );
    bounded_panel.close();
    until(
        || properties(&app).is_none(),
        "the bounded group panel closed",
    );
    browser.present();
    bounded_names.push(OsStr::new("unselected-folder"));
    choose(&bounded_names);
    action("win.item-properties");
    assert_eq!(status.text(), "最多同时查看 8 个项目的属性。");
    assert!(properties(&app).is_none());
    assert_eq!(selection.selection().size(), 9);

    // The old selection returning to the same set must not revive its request.
    choose(&names);
    action("win.item-properties");
    choose(&[OsStr::new("unselected-folder")]);
    choose(&names);
    settle();
    assert_eq!(selected(), committed_selection);
    assert_eq!(browser.title(), title);

    choose(&names);
    action("win.item-properties");
    visit(&elsewhere, 1);
    settle();
    assert_eq!(
        model.native_name_at(0).as_deref(),
        Some(OsStr::new("scope-marker"))
    );
    visit(&parent, 9);

    // Preserve the selected old inode, replace only its native pathname, then
    // invoke before any GTK turn can update the committed browser snapshot.
    choose(&names);
    let original = parent.join(raw);
    let old_identity = fs::symlink_metadata(&original).unwrap();
    let held = fixture.0.join("held-raw-original");
    fs::rename(&original, &held).unwrap();
    fs::write(&original, b"replacement must not be presented").unwrap();
    assert_ne!(fs::metadata(&original).unwrap().ino(), old_identity.ino());
    action("win.item-properties");
    until(
        || status.text() == "选中的项目已改变，请重新选择。",
        "the grouped native snapshot rejected one replaced selected inode",
    );
    assert!(
        properties(&app).is_none(),
        "a refused group opened a partial panel"
    );
    assert_eq!(fs::read(&held).unwrap(), b"1234567");
    assert_eq!(fs::metadata(&held).unwrap().ino(), old_identity.ino());
    assert_eq!(
        fs::read(&original).unwrap(),
        b"replacement must not be presented"
    );
    assert_eq!(fs::read(parent.join(lookalike)).unwrap(), b"1234567890123");
    assert_eq!(
        fs::read(parent.join(literal)).unwrap(),
        b"1234567890123456789"
    );
    assert!(parent.join(link).is_symlink());
    browser.close();
    println!(
        "GTK4 main Properties: Alt+Enter action resolved the exact selected native group and preserved its browser snapshot"
    );
    println!(
        "GTK4 main Properties: selection round trip, navigation and same-name inode replacement admitted no stale or partial panel"
    );
}
