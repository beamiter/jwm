use crate::{copy_ui, row_model::FileRowModel};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    ffi::OsStr,
    fs,
    io::Write,
    os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
    path::PathBuf,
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
            "sort headings timed out: {description}"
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
fn native_sort_headings_toggle_order_and_preserve_the_exact_selection() {
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(
        std::env::temp_dir().join(format!("jwm-sort-headings-{}-{nonce}", std::process::id())),
    );
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let source = fixture.0.join("source");
    fs::create_dir(&source).unwrap();
    let raw = OsStr::from_bytes(b"m-%\x80");
    let peer = OsStr::new("m-%�");
    let small = OsStr::new("a-small");
    let large = OsStr::new("z-large");
    for (name, bytes, seconds) in [
        (small, 10, 100),
        (raw, 100, 200),
        (peer, 200, 300),
        (large, 1000, 400),
    ] {
        let path = source.join(name);
        fs::write(&path, vec![0u8; bytes]).unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(seconds)))
            .unwrap();
    }
    fs::create_dir(source.join("a-directory")).unwrap();
    fs::create_dir(source.join("z-directory")).unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.SortHeadingsAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &source,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let window = app
        .active_window()
        .unwrap()
        .downcast::<gtk::ApplicationWindow>()
        .unwrap();
    let list = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::ListView>().ok())
        .find(|v| v.model().is_some_and(|m| m.is::<gtk::MultiSelection>()))
        .unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    until(|| model.n_items() == 6, "initial snapshot");
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    action("win.listing-details");
    let header = |name: &str| {
        descendants(window.upcast_ref())
            .into_iter()
            .find(|w| w.widget_name() == name)
            .unwrap()
            .downcast::<gtk::Button>()
            .unwrap()
    };
    let name = header("jwm-files-sort-name");
    let size = header("jwm-files-sort-size");
    let modified = header("jwm-files-sort-modified");
    until(
        || name.is_mapped() && size.is_mapped() && modified.is_mapped(),
        "details headings mapped",
    );
    until(
        || {
            let Some(label) = descendants(list.upcast_ref())
                .into_iter()
                .filter_map(|w| w.downcast::<gtk::Label>().ok())
                .find(|label| label.text() == jwm_file_core::display_native_name(raw))
            else {
                return false;
            };
            let Some(row_size) = label.next_sibling() else {
                return false;
            };
            let Some(row_time) = row_size.next_sibling() else {
                return false;
            };
            [&size, &modified]
                .into_iter()
                .zip([row_size, row_time])
                .all(|(button, row)| {
                    let slot = button.parent().unwrap();
                    let (Some(header), Some(body)) =
                        (slot.compute_bounds(&window), row.compute_bounds(&window))
                    else {
                        return false;
                    };
                    header.width() > 0.0
                        && (header.x() - body.x()).abs() <= 2.0
                        && (header.width() - body.width()).abs() <= 2.0
                })
        },
        "heading metadata slots align with real detailed row metadata",
    );
    let directory_ready = || {
        descendants(window.upcast_ref())
            .into_iter()
            .find(|w| w.widget_name() == "jwm-files-directory-status")
            .unwrap()
            .downcast::<gtk::Label>()
            .unwrap()
            .text()
            != "正在读取目录…"
    };
    until(directory_ready, "initial committed directory status");
    let rank = (0..model.n_items())
        .find(|i| model.native_name_at(*i).as_deref() == Some(raw))
        .unwrap();
    selection.select_item(rank, true);
    let state = || {
        window
            .lookup_action("listing-order")
            .unwrap()
            .state()
            .unwrap()
            .str()
            .unwrap()
            .to_owned()
    };
    let xdo = |args: &[&str]| {
        let output = std::process::Command::new("xdotool")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let click = |button: &gtk::Button| {
        if std::env::var("GDK_BACKEND").as_deref() == Ok("x11") {
            assert!(button.grab_focus());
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
            xdo(&["key", "--clearmodifiers", "space"]);
        } else {
            button.emit_clicked();
        }
    };
    let verify = |key: &str,
                  regular: &[&OsStr],
                  active: &gtk::Button,
                  ascending: bool,
                  preserve_selection: bool| {
        until(
            || {
                state() == key
                    && directory_ready()
                    && (!preserve_selection || selection.selection().size() == 1)
                    && regular.iter().enumerate().all(|(i, name)| {
                        model.native_name_at(i as u32 + 2).as_deref() == Some(*name)
                    })
            },
            key,
        );
        let dirs = [
            model.native_name_at(0).unwrap(),
            model.native_name_at(1).unwrap(),
        ];
        assert!(dirs.iter().any(|n| n == "a-directory"));
        assert!(dirs.iter().any(|n| n == "z-directory"));
        if preserve_selection {
            assert_eq!(selection.selection().size(), 1);
            assert!((0..model.n_items()).any(
                |i| selection.is_selected(i) && model.native_name_at(i).as_deref() == Some(raw)
            ));
        } else {
            assert!(selection.selection().is_empty());
        }
        for button in [&name, &size, &modified] {
            let arrow = descendants(button.upcast_ref())
                .into_iter()
                .find(|w| w.widget_name() == "jwm-files-sort-direction")
                .unwrap()
                .downcast::<gtk::Image>()
                .unwrap();
            assert_eq!(arrow.opacity(), if button == active { 1.0 } else { 0.0 });
            if button == active {
                assert_eq!(
                    arrow.icon_name().as_deref(),
                    Some(if ascending {
                        "pan-up-symbolic"
                    } else {
                        "pan-down-symbolic"
                    })
                );
            }
        }
    };
    if std::env::var("GDK_BACKEND").as_deref() == Ok("x11") {
        let xid = xdo(&[
            "search",
            "--onlyvisible",
            "--pid",
            &std::process::id().to_string(),
            "--name",
            "^JWM Files",
        ]);
        xdo(&["windowfocus", "--sync", xid.trim()]);
        let bounds = size.compute_bounds(&window).unwrap();
        let x = (bounds.x() + bounds.width() / 2.0).round() as i32;
        let y = (bounds.y() + bounds.height() / 2.0).round() as i32;
        xdo(&[
            "mousemove",
            "--sync",
            "--window",
            xid.trim(),
            &x.to_string(),
            &y.to_string(),
        ]);
        xdo(&["click", "1"]);
    } else {
        size.emit_clicked();
    }
    verify("size-desc", &[large, peer, raw, small], &size, false, true);
    click(&size);
    verify("size-asc", &[small, raw, peer, large], &size, true, true);
    click(&modified);
    verify(
        "modified-desc",
        &[large, peer, raw, small],
        &modified,
        false,
        true,
    );
    click(&modified);
    verify(
        "modified-asc",
        &[small, raw, peer, large],
        &modified,
        true,
        true,
    );
    let check_details = |seconds, bytes| {
        let stamp = UNIX_EPOCH + Duration::from_secs(seconds);
        let date = |format| crate::primary_list::format_modified(stamp, format).unwrap();
        until(
            || {
                let Some(file) = descendants(list.upcast_ref())
                    .into_iter()
                    .filter_map(|w| w.downcast::<gtk::Label>().ok())
                    .find(|label| label.text() == jwm_file_core::display_native_name(raw))
                else {
                    return false;
                };
                let size = file.next_sibling().and_downcast::<gtk::Label>().unwrap();
                let time = size.next_sibling().and_downcast::<gtk::Label>().unwrap();
                time.text() == date("%Y-%m-%d %H:%M")
                    && time.tooltip_text() == Some(date("%Y-%m-%d %H:%M:%S"))
                    && size.tooltip_text().as_deref() == Some(format!("{bytes} 字节").as_str())
            },
            "visible size and timestamp follow the current row",
        );
    };
    // Setting just mtime through a read-only handle need not generate
    // IN_ATTRIB or IN_CLOSE_WRITE on Linux.
    fs::File::open(source.join(raw))
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(500))
        .unwrap();
    verify(
        "modified-asc",
        &[small, peer, large, raw],
        &modified,
        true,
        true,
    );
    check_details(500, 100);
    let mut writer = fs::OpenOptions::new()
        .append(true)
        .open(source.join(raw))
        .unwrap();
    until(
        || {
            writer.write_all(b"x").unwrap();
            model
                .snapshot()
                .iter()
                .any(|row| row.name == raw && row.bytes.is_some_and(|bytes| bytes > 100))
        },
        "continuous writes update an open file before close",
    );
    writer.set_len(150).unwrap();
    writer
        .set_modified(UNIX_EPOCH + Duration::from_secs(150))
        .unwrap();
    drop(writer);
    verify(
        "modified-asc",
        &[small, raw, peer, large],
        &modified,
        true,
        true,
    );
    check_details(150, 150);
    click(&name);
    verify("name-asc", &[small, raw, peer, large], &name, true, true);
    click(&name);
    verify("name-desc", &[large, peer, raw, small], &name, false, true);
    gtk::prelude::WidgetExt::activate_action(
        &window,
        "win.listing-order",
        Some(&"size-desc".to_variant()),
    )
    .unwrap();
    verify("size-desc", &[large, peer, raw, small], &size, false, true);
    action("win.listing-details");
    until(|| !name.is_mapped(), "compact view hides headings");
    action("win.listing-details");
    until(|| name.is_mapped(), "details restores headings");
    action("win.show-grid");
    until(|| !name.is_mapped(), "grid hides headings");
    action("win.show-list");
    until(|| name.is_mapped(), "list restores detailed headings");
    // A failed ordered refresh must return menu and direction state to the committed order.
    let held = fixture.0.join("held-source");
    fs::rename(&source, &held).unwrap();
    click(&modified);
    let status = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-directory-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    until(
        || {
            status.text().starts_with("无法读取目录：")
                || status.text() == "目录已移动或不可用，请刷新或重新打开。"
        },
        "missing parent refresh failure",
    );
    verify("size-desc", &[large, peer, raw, small], &size, false, false);
    window.close();
    println!(
        "GTK4 sortable headings: physical activation, exact native selection, directory-first ordering, menu arrows and failed-refresh rollback"
    );
}
