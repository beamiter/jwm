use crate::{copy_ui, row_model::FileRowModel};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    cell::RefCell,
    ffi::OsStr,
    fs,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt},
    },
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
fn descendants(w: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut found = vec![w.clone()];
    let mut next = w.first_child();
    while let Some(child) = next {
        next = child.next_sibling();
        found.extend(descendants(&child));
    }
    found
}
#[track_caller]
fn until(mut ready: impl FnMut() -> bool, why: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(Instant::now() < deadline, "duplicate timed out: {why}");
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}
fn settle() {
    let deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < deadline {
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(2));
    }
}
#[test]
#[ignore = "requires a private X11 or Wayland display (X11 uses xdotool); run in its own process"]
fn native_duplicate_preserves_native_source_clipboard_and_existing_siblings() {
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture =
        Fixture(std::env::temp_dir().join(format!("jwm-duplicate-{}-{nonce}", std::process::id())));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let source = fixture.0.join("source");
    fs::create_dir(&source).unwrap();
    let raw = OsStr::from_bytes(b"archive-%\x80.tar.gz");
    let peer = OsStr::new("archive-%�.tar.gz");
    let occupied = OsStr::from_bytes(b"archive-%\x80 (copy).tar.gz");
    let copied = OsStr::from_bytes(b"archive-%\x80 (copy 2).tar.gz");
    let forbidden = OsStr::from_bytes(b"archive-%\x80 (copy 3).tar.gz");
    let payload = b"exact native archive payload";
    fs::write(source.join(raw), payload).unwrap();
    fs::write(source.join(peer), b"lookalike must not copy").unwrap();
    fs::write(source.join(occupied), b"existing copy sentinel").unwrap();
    let original = fs::metadata(source.join(raw)).unwrap();
    let sentinel = fs::metadata(source.join(occupied)).unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.DuplicateAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::CopyBuffer::default();
    crate::open_window(&app, &source, &fixture.0, &[], &buffer);
    let window = app.active_window().unwrap();
    let list = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::ListView>().ok())
        .find(|v| v.model().is_some_and(|m| m.is::<gtk::MultiSelection>()))
        .unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    let status = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-directory-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    until(
        || model.n_items() == 3 && status.text() != "正在读取目录…",
        "committed native source",
    );
    let rank = || {
        (0..model.n_items())
            .find(|i| model.native_name_at(*i).as_deref() == Some(raw))
            .unwrap()
    };
    selection.select_item(rank(), true);
    let clipboard = gtk::prelude::WidgetExt::display(&window).clipboard();
    clipboard.set_text("duplicate must preserve clipboard: 原样");
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    assert!(list.grab_focus());
    if std::env::var("GDK_BACKEND").as_deref() == Ok("x11") {
        let xdo = |args: &[&str]| {
            let out = std::process::Command::new("xdotool")
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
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
        xdo(&["key", "--clearmodifiers", "ctrl+shift+d"]);
    } else {
        action("win.duplicate-file");
    }
    until(
        || source.join(copied).exists() && model.n_items() == 4 && status.text() != "正在读取目录…",
        "unique copy2 published and refreshed",
    );
    assert_eq!(fs::read(source.join(copied)).unwrap(), payload);
    assert_eq!(fs::read(source.join(raw)).unwrap(), payload);
    assert_eq!(
        fs::metadata(source.join(raw)).unwrap().ino(),
        original.ino()
    );
    assert_eq!(
        fs::read(source.join(occupied)).unwrap(),
        b"existing copy sentinel"
    );
    assert_eq!(
        fs::metadata(source.join(occupied)).unwrap().ino(),
        sentinel.ino()
    );
    assert_eq!(
        fs::read(source.join(peer)).unwrap(),
        b"lookalike must not copy"
    );
    assert!(!source.join(forbidden).exists());
    assert_eq!(selection.selection().size(), 1);
    assert!(selection.is_selected(rank()));
    assert!(copy_ui::clipboard_source_paths(&buffer).is_empty());
    let clipboard_text = Rc::new(RefCell::new(None));
    clipboard.read_text_async(gio::Cancellable::NONE, {
        let text = clipboard_text.clone();
        move |result| {
            text.replace(Some(result.unwrap()));
        }
    });
    until(|| clipboard_text.borrow().is_some(), "clipboard text read");
    assert_eq!(
        clipboard_text.borrow().as_ref().unwrap().as_deref(),
        Some("duplicate must preserve clipboard: 原样")
    );
    let operation_status = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-operation-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    let exact_report = format!(
        "已复制为副本：{}",
        jwm_file_core::display_native_name(copied)
    );
    until(
        || operation_status.text().contains(&exact_report),
        "exact native duplicate result",
    );
    // Keep the old inode alive but replace its observed basename before dispatching the action.
    let held = fixture.0.join("held-original");
    fs::rename(source.join(raw), &held).unwrap();
    fs::write(source.join(raw), b"replacement must not duplicate").unwrap();
    action("win.duplicate-file");
    until(
        || operation_status.text() == "源或目标已改变，未写入目标文件。",
        "observed source replacement guard refused job",
    );
    settle();
    assert!(
        !source.join(forbidden).exists(),
        "same-name replacement cannot inherit observed source authority"
    );
    assert_eq!(fs::read(&held).unwrap(), payload);
    assert_eq!(fs::metadata(&held).unwrap().ino(), original.ino());
    assert_eq!(
        fs::read(source.join(raw)).unwrap(),
        b"replacement must not duplicate"
    );
    assert_eq!(fs::read(source.join(copied)).unwrap(), payload);
    window.close();
    println!(
        "GTK4 duplicate: exact native KeepBoth copy2, original selection/inode and clipboard preserved; replaced source refused"
    );
}

#[test]
#[ignore = "requires a private X11 or Wayland display (X11 uses xdotool); run in its own process"]
fn native_duplicate_folder_preserves_tree_and_never_overwrites_siblings() {
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "jwm-duplicate-folder-{}-{nonce}",
        std::process::id()
    )));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let source = fixture.0.join("source");
    fs::create_dir(&source).unwrap();
    let raw = OsStr::from_bytes(b"folder-%\x80.tar.gz");
    let peer = OsStr::new("folder-%�.tar.gz");
    let occupied = OsStr::from_bytes(b"folder-%\x80.tar.gz (copy)");
    let copied = OsStr::from_bytes(b"folder-%\x80.tar.gz (copy 2)");
    let forbidden = OsStr::from_bytes(b"folder-%\x80.tar.gz (copy 3)");
    let native_child = OsStr::from_bytes(b"payload-%\x81.bin");
    let original_path = source.join(raw);
    fs::create_dir(&original_path).unwrap();
    fs::create_dir(original_path.join("nested")).unwrap();
    fs::create_dir(original_path.join("nested/empty")).unwrap();
    fs::write(
        original_path.join("nested").join(native_child),
        b"exact nested native payload",
    )
    .unwrap();
    let link_target = PathBuf::from("nested").join(native_child);
    std::os::unix::fs::symlink(&link_target, original_path.join("link")).unwrap();
    fs::create_dir(source.join(peer)).unwrap();
    fs::write(source.join(peer).join("peer-marker"), b"peer untouched").unwrap();
    fs::create_dir(source.join(occupied)).unwrap();
    fs::write(
        source.join(occupied).join("sentinel"),
        b"occupied tree untouched",
    )
    .unwrap();
    let original = fs::metadata(&original_path).unwrap();
    let sentinel = fs::metadata(source.join(occupied)).unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.DuplicateFolderAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::CopyBuffer::default();
    crate::open_window(&app, &source, &fixture.0, &[], &buffer);
    let window = app.active_window().unwrap();
    let list = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::ListView>().ok())
        .find(|v| v.model().is_some_and(|m| m.is::<gtk::MultiSelection>()))
        .unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    let status = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-directory-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    let operation_status = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-operation-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    until(
        || model.n_items() == 3 && status.text() != "正在读取目录…",
        "folder source snapshot committed",
    );
    let rank = || {
        (0..model.n_items())
            .find(|i| model.native_name_at(*i).as_deref() == Some(raw))
            .unwrap()
    };
    selection.select_item(rank(), true);
    let clipboard = gtk::prelude::WidgetExt::display(&window).clipboard();
    clipboard.set_text("folder duplicate keeps clipboard: 原样");
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    assert!(list.grab_focus());
    if std::env::var("GDK_BACKEND").as_deref() == Ok("x11") {
        let xdo = |args: &[&str]| {
            let out = std::process::Command::new("xdotool")
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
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
        xdo(&["key", "--clearmodifiers", "ctrl+shift+d"]);
    } else {
        action("win.duplicate-file");
    }
    let exact_report = format!(
        "已复制为副本：{}",
        jwm_file_core::display_native_name(copied)
    );
    until(
        || {
            model.n_items() == 4
                && status.text() != "正在读取目录…"
                && operation_status.text().contains(&exact_report)
        },
        "folder copy2 published and exact report committed",
    );
    let target = source.join(copied);
    assert!(target.is_dir());
    assert_eq!(
        fs::read(target.join("nested").join(native_child)).unwrap(),
        b"exact nested native payload"
    );
    assert_eq!(
        fs::read_dir(target.join("nested/empty")).unwrap().count(),
        0
    );
    assert!(
        fs::symlink_metadata(target.join("link"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(target.join("link")).unwrap(), link_target);
    assert_eq!(fs::metadata(&original_path).unwrap().ino(), original.ino());
    assert_eq!(
        fs::read(original_path.join("nested").join(native_child)).unwrap(),
        b"exact nested native payload"
    );
    assert_eq!(
        fs::read_link(original_path.join("link")).unwrap(),
        link_target
    );
    assert_eq!(
        fs::metadata(source.join(occupied)).unwrap().ino(),
        sentinel.ino()
    );
    assert_eq!(
        fs::read(source.join(occupied).join("sentinel")).unwrap(),
        b"occupied tree untouched"
    );
    assert_eq!(fs::read_dir(source.join(occupied)).unwrap().count(), 1);
    assert_eq!(
        fs::read(source.join(peer).join("peer-marker")).unwrap(),
        b"peer untouched"
    );
    assert!(!source.join(forbidden).exists());
    assert_eq!(
        fs::read_dir(&source).unwrap().count(),
        4,
        "no staging directory left behind"
    );
    assert_eq!(selection.selection().size(), 1);
    assert!(selection.is_selected(rank()));
    assert!(copy_ui::clipboard_source_paths(&buffer).is_empty());
    let clipboard_text = Rc::new(RefCell::new(None));
    clipboard.read_text_async(gio::Cancellable::NONE, {
        let text = clipboard_text.clone();
        move |result| {
            text.replace(Some(result.unwrap()));
        }
    });
    until(
        || clipboard_text.borrow().is_some(),
        "folder duplicate clipboard text read",
    );
    assert_eq!(
        clipboard_text.borrow().as_ref().unwrap().as_deref(),
        Some("folder duplicate keeps clipboard: 原样")
    );
    let pause = copy_ui::TREE_COPY_TEST_GATE.lock().unwrap();
    action("win.duplicate-file");
    until(
        || {
            descendants(window.upcast_ref())
                .into_iter()
                .any(|w| w.widget_name() == "jwm-files-transfer-progress" && w.is_mapped())
        },
        "folder duplicate worker paused before planning",
    );
    action("win.cancel-file-copy");
    drop(pause);
    until(
        || {
            operation_status.text().contains("已取消")
                && !descendants(window.upcast_ref())
                    .into_iter()
                    .any(|w| w.widget_name() == "jwm-files-transfer-progress" && w.is_mapped())
        },
        "folder duplicate cancellation completed before publication",
    );
    assert!(!source.join(forbidden).exists());
    assert_eq!(
        fs::read_dir(&source).unwrap().count(),
        4,
        "cancelled duplicate left no destination or stage"
    );
    // Keep the observed inode alive so replacement cannot inherit authority through inode reuse.
    let held = fixture.0.join("held-original-folder");
    fs::rename(&original_path, &held).unwrap();
    fs::create_dir(&original_path).unwrap();
    fs::write(
        original_path.join("replacement-marker"),
        b"replacement must stay untouched",
    )
    .unwrap();
    action("win.duplicate-file");
    until(
        || {
            operation_status
                .text()
                .starts_with("源文件夹或内容已变化，未发布目标文件夹。")
        },
        "replaced observed directory refused",
    );
    settle();
    assert!(!source.join(forbidden).exists());
    assert_eq!(fs::metadata(&held).unwrap().ino(), original.ino());
    assert_eq!(
        fs::read(held.join("nested").join(native_child)).unwrap(),
        b"exact nested native payload"
    );
    assert_eq!(
        fs::read(original_path.join("replacement-marker")).unwrap(),
        b"replacement must stay untouched"
    );
    assert_eq!(
        fs::read(target.join("nested").join(native_child)).unwrap(),
        b"exact nested native payload"
    );
    window.close();
    println!(
        "GTK4 folder duplicate: dotted raw basename copy2, exact tree/empty directory/symlink, source selection and clipboard preserved; replacement refused"
    );
}

#[test]
#[ignore = "requires a private X11 or Wayland display (X11 uses xdotool); run in its own process"]
fn native_batch_duplicate_reports_actual_names_for_files_folders_and_links() {
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "jwm-batch-duplicate-{}-{nonce}",
        std::process::id()
    )));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let source = fixture.0.join("source");
    fs::create_dir(&source).unwrap();
    let file = OsStr::from_bytes(b"file-%\x80.tar.gz");
    let folder = OsStr::from_bytes(b"folder-%\x81.dotted");
    let link = OsStr::from_bytes(b"link-%\x82");
    let file_first = OsStr::from_bytes(b"file-%\x80 (copy).tar.gz");
    let folder_first = OsStr::from_bytes(b"folder-%\x81.dotted (copy)");
    let link_first = OsStr::from_bytes(b"link-%\x82 (copy)");
    let file_copy = OsStr::from_bytes(b"file-%\x80 (copy 2).tar.gz");
    let folder_copy = OsStr::from_bytes(b"folder-%\x81.dotted (copy 2)");
    let link_copy = OsStr::from_bytes(b"link-%\x82 (copy 2)");
    let file_third = OsStr::from_bytes(b"file-%\x80 (copy 3).tar.gz");
    let folder_third = OsStr::from_bytes(b"folder-%\x81.dotted (copy 3)");
    let link_target = PathBuf::from(OsStr::from_bytes(b"missing-%\x83"));
    fs::write(source.join(file), b"original regular").unwrap();
    fs::create_dir(source.join(folder)).unwrap();
    fs::write(source.join(folder).join("nested"), b"original nested").unwrap();
    std::os::unix::fs::symlink(&link_target, source.join(link)).unwrap();
    for name in [file_first, folder_first, link_first] {
        fs::write(source.join(name), b"occupied sibling sentinel").unwrap();
    }
    let original_file = fs::metadata(source.join(file)).unwrap();
    let original_folder = fs::metadata(source.join(folder)).unwrap();
    let original_link = fs::symlink_metadata(source.join(link)).unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.BatchDuplicateAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let buffer = copy_ui::CopyBuffer::default();
    crate::open_window(&app, &source, &fixture.0, &[], &buffer);
    let window = app.active_window().unwrap();
    let list = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::ListView>().ok())
        .find(|v| v.model().is_some_and(|m| m.is::<gtk::MultiSelection>()))
        .unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    let directory_status = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-directory-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    let operation_status = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-operation-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    until(
        || model.n_items() == 6 && directory_status.text() != "正在读取目录…",
        "mixed duplicate fixture committed",
    );
    let rank = |name: &OsStr| {
        (0..model.n_items())
            .find(|i| model.native_name_at(*i).as_deref() == Some(name))
            .unwrap()
    };
    let chosen = || {
        (0..model.n_items())
            .filter(|i| selection.is_selected(*i))
            .map(|i| model.native_name_at(i).unwrap())
            .collect::<std::collections::HashSet<_>>()
    };
    selection.select_item(rank(file), true);
    selection.select_item(rank(folder), false);
    selection.select_item(rank(link), false);
    let originals = std::collections::HashSet::from([
        file.to_os_string(),
        folder.to_os_string(),
        link.to_os_string(),
    ]);
    assert_eq!(chosen(), originals);
    let clipboard = gtk::prelude::WidgetExt::display(&window).clipboard();
    clipboard.set_text("batch duplicate clipboard untouched");
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    assert!(list.grab_focus());
    if std::env::var("GDK_BACKEND").as_deref() == Ok("x11") {
        let xdo = |args: &[&str]| {
            let out = std::process::Command::new("xdotool")
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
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
        xdo(&["key", "--clearmodifiers", "ctrl+shift+d"]);
    } else {
        action("win.duplicate-file");
    }
    until(
        || {
            model.n_items() == 9
                && directory_status.text() != "正在读取目录…"
                && operation_status.text().contains("批量创建副本")
        },
        "mixed batch published",
    );
    assert_eq!(chosen(), originals);
    assert_eq!(
        fs::read(source.join(file_copy)).unwrap(),
        b"original regular"
    );
    assert_eq!(
        fs::read(source.join(folder_copy).join("nested")).unwrap(),
        b"original nested"
    );
    assert!(
        fs::symlink_metadata(source.join(link_copy))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(source.join(link_copy)).unwrap(), link_target);
    assert_eq!(
        fs::metadata(source.join(file)).unwrap().ino(),
        original_file.ino()
    );
    assert_eq!(
        fs::metadata(source.join(folder)).unwrap().ino(),
        original_folder.ino()
    );
    assert_eq!(
        fs::symlink_metadata(source.join(link)).unwrap().ino(),
        original_link.ino()
    );
    for name in [file_first, folder_first, link_first] {
        assert_eq!(
            fs::read(source.join(name)).unwrap(),
            b"occupied sibling sentinel"
        );
    }
    let report_text = || {
        action("win.batch-copy-result");
        let mut panel = None;
        until(
            || {
                panel = app.windows().into_iter().find(|w| {
                    w.title().as_deref() == Some(crate::batch_copy_result::TITLE) && w.is_visible()
                });
                panel.is_some()
            },
            "batch duplicate exact report opened",
        );
        let panel = panel.unwrap();
        let body = descendants(panel.upcast_ref())
            .into_iter()
            .find(|w| w.widget_name() == "jwm-files-batch-report")
            .unwrap()
            .downcast::<gtk::TextView>()
            .unwrap();
        let text = body.buffer();
        let text = text
            .text(&text.start_iter(), &text.end_iter(), true)
            .to_string();
        panel.close();
        text
    };
    let report = report_text();
    for (original, actual) in [(file, file_copy), (folder, folder_copy), (link, link_copy)] {
        assert!(
            report.contains(&jwm_file_core::display_native_name(original)),
            "report exact source: {report}"
        );
        assert!(
            report.contains(&jwm_file_core::display_native_name(
                source.join(actual).as_os_str()
            )),
            "report actual full sibling destination: {report}"
        );
    }
    let clipboard_text = Rc::new(RefCell::new(None));
    clipboard.read_text_async(gio::Cancellable::NONE, {
        let text = clipboard_text.clone();
        move |result| {
            text.replace(Some(result.unwrap()));
        }
    });
    until(
        || clipboard_text.borrow().is_some(),
        "batch clipboard text read",
    );
    assert_eq!(
        clipboard_text.borrow().as_ref().unwrap().as_deref(),
        Some("batch duplicate clipboard untouched")
    );
    assert!(copy_ui::clipboard_source_paths(&buffer).is_empty());
    // A changed source is reported per item while an independent observed folder still publishes.
    selection.select_item(rank(file), true);
    selection.select_item(rank(folder), false);
    let held = fixture.0.join("held-file");
    fs::rename(source.join(file), &held).unwrap();
    fs::write(source.join(file), b"replacement regular").unwrap();
    action("win.duplicate-file");
    until(
        || {
            source.join(folder_third).is_dir()
                && model.n_items() == 10
                && directory_status.text() != "正在读取目录…"
        },
        "independent folder publishes despite replaced file",
    );
    assert!(!source.join(file_third).exists());
    assert_eq!(fs::read(&held).unwrap(), b"original regular");
    assert_eq!(fs::metadata(&held).unwrap().ino(), original_file.ino());
    assert_eq!(fs::read(source.join(file)).unwrap(), b"replacement regular");
    assert_eq!(
        fs::read(source.join(folder_third).join("nested")).unwrap(),
        b"original nested"
    );
    let partial = report_text();
    assert!(
        partial.contains(&jwm_file_core::display_native_name(file)),
        "failed native source named: {partial}"
    );
    assert!(
        partial.contains(&jwm_file_core::display_native_name(
            source.join(folder_third).as_os_str()
        )),
        "successful actual folder sibling named: {partial}"
    );
    assert!(
        partial.contains("失败") || partial.contains("变化") || partial.contains("改变"),
        "changed source failure visible: {partial}"
    );
    assert_eq!(
        fs::read_dir(&source).unwrap().count(),
        10,
        "no batch staging residue"
    );
    window.close();
    println!(
        "GTK4 batch duplicate: mixed native file/folder/dangling link KeepBoth destinations, exact report/selection/clipboard and independent source failure"
    );
}

#[test]
#[ignore = "requires a private X11 or Wayland display (X11 uses xdotool); run in its own process"]
fn native_batch_locates_only_the_exact_published_copies() {
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(
        std::env::temp_dir().join(format!("jwm-locate-copies-{}-{nonce}", std::process::id())),
    );
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let source = fixture.0.join("source");
    let elsewhere = fixture.0.join("elsewhere");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&elsewhere).unwrap();
    fs::write(elsewhere.join("keep-selected"), b"elsewhere").unwrap();
    for i in 0..200 {
        fs::create_dir(source.join(format!("a-directory-{i:03}"))).unwrap();
    }
    let file = OsStr::from_bytes(b"zz-file-%\x80.txt");
    let folder = OsStr::from_bytes(b"zz-folder-%\x81");
    let link = OsStr::from_bytes(b".zz-link-%\x82");
    let file_copy = OsStr::from_bytes(b"zz-file-%\x80 (copy).txt");
    let folder_copy = OsStr::from_bytes(b"zz-folder-%\x81 (copy)");
    let link_copy = OsStr::from_bytes(b".zz-link-%\x82 (copy)");
    fs::write(source.join(file), b"published file").unwrap();
    fs::create_dir(source.join(folder)).unwrap();
    fs::write(source.join(folder).join("nested"), b"published tree").unwrap();
    std::os::unix::fs::symlink(OsStr::from_bytes(b"missing-%\x83"), source.join(link)).unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.LocateCopiesAcceptance")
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
    let window = app.active_window().unwrap();
    let list = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::ListView>().ok())
        .find(|v| v.model().is_some_and(|m| m.is::<gtk::MultiSelection>()))
        .unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    let status = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-directory-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    let operation = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-operation-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    let at = |path: &std::path::Path, count: u32| {
        until(
            || {
                window.title().as_deref() == Some(crate::browser_title(path.as_os_str()).as_str())
                    && model.n_items() == count
                    && status.text() != "正在读取目录…"
            },
            "exact locate route committed",
        )
    };
    let navigate = |path: &std::path::Path, count: u32| {
        action("win.location");
        let entry = descendants(window.upcast_ref())
            .into_iter()
            .find_map(|w| w.downcast::<gtk::Entry>().ok())
            .unwrap();
        entry.set_text(&crate::native_path::path_text(path).0);
        entry.emit_activate();
        at(path, count);
    };
    let rank = |name: &OsStr| {
        (0..model.n_items())
            .find(|i| model.native_name_at(*i).as_deref() == Some(name))
            .unwrap()
    };
    let chosen = || {
        (0..model.n_items())
            .filter(|i| selection.is_selected(*i))
            .map(|i| model.native_name_at(i).unwrap())
            .collect::<std::collections::HashSet<_>>()
    };
    let grid = || {
        descendants(window.upcast_ref())
            .into_iter()
            .find(|w| w.is_mapped() && w.is::<gtk::GridView>())
    };
    let hidden = descendants(window.upcast_ref())
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::ToggleButton>().ok())
        .find(|button| button.label().as_deref() == Some("隐藏项"))
        .unwrap();
    at(&source, 202);
    hidden.set_active(true);
    at(&source, 203);
    action("win.show-grid");
    until(|| grid().is_some(), "source grid mapped");
    selection.select_item(rank(file), true);
    selection.select_item(rank(folder), false);
    selection.select_item(rank(link), false);
    action("win.duplicate-file");
    until(
        || {
            model.n_items() == 206
                && status.text() != "正在读取目录…"
                && operation.text().contains("批量创建副本")
        },
        "locatable duplicate batch completed",
    );
    let open_report = || {
        action("win.batch-copy-result");
        let mut panel = None;
        until(
            || {
                panel = app.windows().into_iter().find(|w| {
                    w.title().as_deref() == Some(crate::batch_copy_result::TITLE) && w.is_visible()
                });
                panel.is_some()
            },
            "locatable batch report opened",
        );
        panel.unwrap()
    };
    let button = |panel: &gtk::Window, name: &str| {
        descendants(panel.upcast_ref())
            .into_iter()
            .find(|w| w.widget_name() == name)
            .unwrap()
            .downcast::<gtk::Button>()
            .unwrap()
    };
    let click_number = std::cell::Cell::new(0u32);
    let click = |panel: &gtk::Window, button: &gtk::Button| {
        until(
            || button.is_mapped() && button.width() > 0,
            "report button allocated",
        );
        if std::env::var("GDK_BACKEND").as_deref() == Ok("x11") {
            let xdo = |args: &[&str]| {
                let out = std::process::Command::new("xdotool")
                    .args(args)
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{out:?}");
                String::from_utf8(out.stdout).unwrap()
            };
            click_number.set(click_number.get() + 1);
            let native_title = format!("JWM Files Locate Copies Acceptance {}", click_number.get());
            panel.set_title(Some(&native_title));
            gtk::prelude::WidgetExt::display(panel).flush();
            let xid = xdo(&[
                "search",
                "--all",
                "--onlyvisible",
                "--pid",
                &std::process::id().to_string(),
                "--name",
                &native_title,
            ]);
            assert_eq!(xid.lines().count(), 1);
            xdo(&["windowfocus", "--sync", xid.trim()]);
            let bounds = button.compute_bounds(panel).unwrap();
            let x = (bounds.x() + bounds.width() / 2.0).round() as i32;
            let y = (bounds.y() + bounds.height() / 2.0).round() as i32;
            xdo(&[
                "mousemove",
                "--window",
                xid.trim(),
                &x.to_string(),
                &y.to_string(),
            ]);
            xdo(&["click", "1"]);
        } else {
            button.emit_clicked();
        }
    };
    let report = open_report();
    let locate = button(&report, "jwm-files-batch-locate-copies");
    navigate(&elsewhere, 1);
    hidden.set_active(false);
    at(&elsewhere, 1);
    selection.select_item(0, true);
    click(&report, &locate);
    at(&source, 206);
    assert!(hidden.is_active());
    let outputs = std::collections::HashSet::from([
        file_copy.to_os_string(),
        folder_copy.to_os_string(),
        link_copy.to_os_string(),
    ]);
    until(
        || chosen() == outputs,
        "all exact witnessed outputs selected",
    );
    let active = grid().expect("locate preserves grid");
    until(
        || {
            descendants(&active)
                .into_iter()
                .filter_map(|w| w.downcast::<gtk::Label>().ok())
                .any(|label| {
                    label.text() == jwm_file_core::display_native_name(folder_copy)
                        && label.is_mapped()
                        && label.compute_bounds(&active).is_some_and(|b| {
                            b.width() > 0.0
                                && b.y() >= 0.0
                                && b.y() + b.height() <= active.height() as f32
                        })
                })
        },
        "first late selected copy is realized and scrolled visible",
    );
    assert_eq!(fs::read(source.join(file_copy)).unwrap(), b"published file");
    let report = open_report();
    let locate = button(&report, "jwm-files-batch-locate-copies");
    navigate(&elsewhere, 1);
    hidden.set_active(false);
    at(&elsewhere, 1);
    selection.select_item(0, true);
    let before = chosen();
    let title = window.title();
    let original_output = fs::metadata(source.join(file_copy)).unwrap();
    let held = fixture.0.join("held-copy");
    fs::rename(source.join(file_copy), &held).unwrap();
    fs::write(source.join(file_copy), b"replacement copy").unwrap();
    click(&report, &locate);
    until(
        || status.text() == "副本已变化，无法定位。",
        "changed output refused before navigation commit",
    );
    settle();
    assert_eq!(window.title(), title);
    assert_eq!(model.n_items(), 1);
    assert_eq!(chosen(), before);
    assert!(!hidden.is_active());
    assert!(grid().is_some());
    assert_eq!(fs::read(&held).unwrap(), b"published file");
    assert_eq!(fs::metadata(&held).unwrap().ino(), original_output.ino());
    assert_eq!(
        fs::read(source.join(file_copy)).unwrap(),
        b"replacement copy"
    );
    assert!(
        report.is_visible(),
        "group refusal retains the same report for recovery"
    );
    let inline = descendants(report.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-batch-location-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    until(
        || inline.is_visible() && inline.text() == "副本已变化，无法定位。",
        "same report shows asynchronous group refusal inline",
    );
    let choose_one = |name: &OsStr| {
        let menu = descendants(report.upcast_ref())
            .into_iter()
            .find(|w| w.widget_name() == "jwm-files-batch-locate-one")
            .unwrap()
            .downcast::<gtk::MenuButton>()
            .unwrap();
        assert_eq!(menu.label().as_deref(), Some("定位单项"));
        menu.popup();
        let mut list = None;
        until(
            || {
                list = descendants(report.upcast_ref())
                    .into_iter()
                    .find(|w| w.widget_name() == "jwm-files-batch-locate-one-list" && w.is_mapped())
                    .and_then(|w| w.downcast::<gtk::ListBox>().ok());
                list.is_some()
            },
            "single witnessed result popup mapped",
        );
        let list = list.unwrap();
        let expected = [file_copy, folder_copy, link_copy]
            .into_iter()
            .map(jwm_file_core::display_native_name)
            .collect::<std::collections::HashSet<_>>();
        let mut labels = std::collections::HashSet::new();
        let mut selected_row = None;
        let mut index = 0;
        while let Some(row) = list.row_at_index(index) {
            let texts = descendants(row.upcast_ref())
                .into_iter()
                .filter_map(|w| w.downcast::<gtk::Label>().ok())
                .map(|label| label.text().to_string())
                .collect::<Vec<_>>();
            for text in texts {
                if expected.contains(&text) {
                    if text == jwm_file_core::display_native_name(name) {
                        selected_row = Some(row.clone());
                    }
                    labels.insert(text);
                }
            }
            index += 1;
        }
        assert_eq!(
            labels, expected,
            "single-result rows preserve exact escaped copied basenames"
        );
        assert_eq!(index, 3);
        list.emit_by_name::<()>(
            "row-activated",
            &[&selected_row.expect("exact native result row")],
        );
    };
    choose_one(file_copy);
    settle();
    assert!(
        report.is_visible(),
        "changed single result also keeps the same report open"
    );
    assert_eq!(inline.text(), "副本已变化，无法定位。");
    assert_eq!(window.title(), title);
    assert_eq!(model.n_items(), 1);
    assert_eq!(chosen(), before);
    assert!(!hidden.is_active());
    choose_one(folder_copy);
    until(
        || !report.is_visible(),
        "verified surviving single result closes report only after commit",
    );
    at(&source, 204);
    until(
        || chosen() == std::collections::HashSet::from([folder_copy.to_os_string()]),
        "only surviving raw copied folder selected",
    );
    assert!(grid().is_some());
    assert!(
        !hidden.is_active(),
        "nonhidden single result does not enable hidden items"
    );
    // Plain folder navigation remains useful even when the witnessed copies can no longer be selected.
    navigate(&elsewhere, 1);
    selection.select_item(0, true);
    let report = open_report();
    let open = button(&report, "jwm-files-batch-open-destination");
    click(&report, &open);
    at(&source, 204);
    assert!(grid().is_some());
    window.close();
    println!(
        "GTK4 locate copies: exact mixed native output selection and grid scroll; replaced output refused without changing the current view, plain target open retained"
    );
}
