use super::*;
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, symlink},
    path::PathBuf,
    time::{Duration, Instant},
};

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn widgets(root: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut found = vec![root.clone()];
    let mut next = root.first_child();
    while let Some(child) = next {
        next = child.next_sibling();
        found.extend(widgets(&child));
    }
    found
}

#[track_caller]
fn until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for inspector");
        if !glib::MainContext::default().iteration(false) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[test]
#[ignore = "requires a private X11 or Wayland display; run in its own process"]
fn native_large_inspector_summary_yields_and_rejects_stale_results() {
    gtk::init().unwrap();
    let lang = Language::current();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture =
        Fixture(std::env::temp_dir().join(format!("jwm-inspector-{}-{nonce}", std::process::id())));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let source = fixture.0.join("source");
    fs::create_dir(&source).unwrap();
    for index in 0..2200 {
        fs::write(source.join(format!("file-{index:04}")), b"abc").unwrap();
    }
    fs::create_dir(source.join("folder")).unwrap();
    fs::write(source.join("folder/ignored"), [0; 500]).unwrap();
    symlink("folder/ignored", source.join("link")).unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.InspectorSelection")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &source,
        &fixture.0,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let named = |name: &str| {
        widgets(window.upcast_ref())
            .into_iter()
            .find(|w| w.widget_name() == name)
            .unwrap()
    };
    let list = named("jwm-files-list").downcast::<gtk::ListView>().unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    until(|| model.n_items() == 2202 && list.is_mapped());
    gtk::prelude::WidgetExt::activate_action(&window, "win.toggle-inspector", None).unwrap();
    let inspector = named("jwm-files-inspector");
    let summary = named("jwm-files-inspector-subtitle")
        .downcast::<gtk::Label>()
        .unwrap();
    until(|| inspector.is_mapped());

    let sizes = || {
        widgets(&inspector)
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Label>().ok())
            .filter(|label| label.text().ends_with(lang.text(" 字节）", " bytes)")))
            .map(|label| label.text().to_string())
            .collect::<Vec<_>>()
    };
    let idle_turn = || {
        let ran = Rc::new(Cell::new(false));
        glib::idle_add_local_once({
            let ran = ran.clone();
            move || ran.set(true)
        });
        until(|| ran.get());
    };
    selection.select_all();
    assert_eq!(
        summary.text(),
        lang.text("正在统计选区…", "Counting selected items…")
    );
    idle_turn();
    assert_eq!(
        summary.text(),
        lang.text("正在统计选区…", "Counting selected items…")
    );

    // Replace an in-progress total with a sparse selection spanning more
    // than one idle turn. The old work must not publish even briefly.
    let sparse = gtk::Bitset::new_empty();
    for row in 0..model.n_items() {
        let name = model.native_name_at(row).unwrap();
        let name = name.to_str().unwrap();
        if name.starts_with("file-") && name.ends_with(['0', '2', '4', '6', '8']) {
            sparse.add(row);
        }
    }
    selection.set_selection(&sparse, &gtk::Bitset::new_range(0, model.n_items()));
    until(|| summary.text() != lang.text("正在统计选区…", "Counting selected items…"));
    assert_eq!(summary.text(), lang.text("1100 个文件", "1100 files"));
    assert_eq!(sizes(), [lang.exact_size(3300)]);
    selection.select_all();
    until(|| {
        summary.text()
            == lang.text(
                "2200 个文件 · 1 个文件夹 · 1 个链接",
                "2200 files · 1 folder · 1 link",
            )
    });
    assert_eq!(sizes(), [lang.exact_size(6600)]);

    selection.set_selection(&sparse, &gtk::Bitset::new_range(0, model.n_items()));
    selection.unselect_all();
    for _ in 0..3 {
        idle_turn();
    }
    assert!(
        summary
            .text()
            .starts_with(lang.text("当前目录", "Current folder"))
    );
    assert!(sizes().is_empty());
    window.close();
}

#[test]
#[ignore = "requires a private GTK display, run separately"]
fn native_inspector_keeps_only_the_last_request_under_load() {
    use super::scheduler::probe;
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, process::Command};

    gtk::init().unwrap();
    let lang = Language::current();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture =
        Fixture(std::env::temp_dir().join(format!("jwm-inspector-{}-{nonce}", std::process::id())));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let source = fixture.0.join("workspace");
    let large = source.join("large");
    fs::create_dir_all(&large).unwrap();
    for i in 0..=jwm_file_core::DIRECTORY_PREVIEW_LIMIT {
        fs::File::create(large.join(i.to_string())).unwrap();
    }
    let raw_archive = OsStr::from_bytes(b"native-\xff.zip");
    let archives = r#"
import sys, zipfile
for path, count in zip(sys.argv[1:], [13, 501]):
    with zipfile.ZipFile(path, 'w') as archive:
        for i in range(count):
            archive.writestr(f'item-{i}.txt', b'content')
"#;
    assert!(
        Command::new("python3")
            .args(["-I", "-S", "-c", archives])
            .arg(source.join(raw_archive))
            .arg(source.join("excerpt.zip"))
            .status()
            .unwrap()
            .success()
    );
    fs::write(source.join("old.txt"), "old detail").unwrap();
    fs::write(source.join("new.txt"), "last detail").unwrap();
    fs::hard_link(source.join("new.txt"), source.join("alias")).unwrap();
    symlink(raw_archive, source.join("link")).unwrap();
    let pixels = glib::Bytes::from_owned(vec![255u8; 2 * 3 * 4]);
    gdk::MemoryTexture::new(2, 3, gdk::MemoryFormat::R8g8b8a8, &pixels, 8)
        .save_to_png(source.join("sample.png"))
        .unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.InspectorDetails")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &source,
        &fixture.0,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let named = |name: &str| {
        widgets(window.upcast_ref())
            .into_iter()
            .find(|w| w.widget_name() == name)
            .unwrap()
    };
    let list = named("jwm-files-list").downcast::<gtk::ListView>().unwrap();
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let model = selection.model().and_downcast::<FileRowModel>().unwrap();
    until(|| model.n_items() == 8 && list.is_mapped());
    selection.unselect_all();
    let toggle =
        || gtk::prelude::WidgetExt::activate_action(&window, "win.toggle-inspector", None).unwrap();
    toggle();
    let inspector = named("jwm-files-inspector");
    let snippet = named("jwm-files-inspector-snippet")
        .downcast::<gtk::Label>()
        .unwrap();
    let caption = named("jwm-files-inspector-caption")
        .downcast::<gtk::Label>()
        .unwrap();
    let contains = |text: &str| {
        widgets(&inspector).iter().any(|widget| {
            widget
                .downcast_ref::<gtk::Label>()
                .is_some_and(|label| label.text() == text)
        })
    };
    let select = |name: &OsStr| {
        let row = (0..model.n_items())
            .find(|&i| model.native_name_at(i).as_deref() == Some(name))
            .unwrap();
        assert!(selection.select_item(row, true));
    };
    until(|| inspector.is_mapped());
    let published = Rc::new(RefCell::new(Vec::new()));
    let handler = snippet.connect_label_notify({
        let published = published.clone();
        move |label| {
            if !label.text().is_empty() {
                published.borrow_mut().push(label.text().to_string());
            }
        }
    });

    // Keep both worker completions pending, then replace the queued
    // directory with many selections before its read can begin.
    probe::HOLD.set(true);
    select(OsStr::new("old.txt"));
    until(|| probe::HELD.get() == 1);
    select(raw_archive);
    until(|| probe::HELD.get() == 2);
    select(OsStr::new("large"));
    until(|| probe::pending() == 1);
    for _ in 0..30 {
        select(raw_archive);
        select(OsStr::new("new.txt"));
    }
    until(|| probe::pending() == 1);
    assert_eq!(probe::STARTED.get(), 2);
    assert!(snippet.text().is_empty());
    probe::HOLD.set(false);
    until(|| snippet.text() == "last detail");
    assert_eq!(probe::STARTED.get(), 3);
    assert_eq!(published.borrow().as_slice(), ["last detail"]);
    assert!(
        contains(lang.text("硬链接数", "Hard links")) && contains(lang.text("磁盘占用", "On disk"))
    );
    snippet.disconnect(handler);

    // Hiding the inspector revokes an already-finished archive read.
    probe::HOLD.set(true);
    select(raw_archive);
    assert!(snippet.text().is_empty());
    until(|| probe::HELD.get() == 1);
    toggle();
    probe::HOLD.set(false);
    until(|| probe::HELD.get() == 0);
    assert!(!inspector.is_visible() && snippet.text().is_empty());
    toggle();
    until(|| caption.text() == lang.text("归档摘要 · 13 项", "Archive · 13 items"));
    assert!(snippet.text().contains("item-7.txt"));
    assert!(!snippet.text().contains("item-8.txt"));
    assert!(contains(lang.text("解压后大小", "Uncompressed size")));
    #[cfg(target_os = "linux")]
    if let Some(input) = crate::ui_upgrade_acceptance::private_input::PrivateInput::focus(
        &window,
        "JWM_FILE_INSPECTOR_PRIVATE_DISPLAY",
    ) {
        let preview = || {
            app.windows()
                .into_iter()
                .find(|other| other.is_mapped() && other.has_css_class("jwm-preview-window"))
        };
        // A click on a selectable snippet opens a full preview. A text
        // selection by dragging through the same snippet must not.
        input.click(&snippet);
        until(|| preview().is_some());
        preview().unwrap().close();
        until(|| preview().is_none());
        let input = crate::ui_upgrade_acceptance::private_input::PrivateInput::focus(
            &window,
            "JWM_FILE_INSPECTOR_PRIVATE_DISPLAY",
        )
        .unwrap();
        snippet.select_region(0, 0);
        input.select_text(&snippet);
        until(|| snippet.selection_bounds().is_some());
        assert!(preview().is_none());
    }
    select(OsStr::new("excerpt.zip"));
    until(|| caption.text() == lang.text("归档节选 · 501 项", "Archive excerpt · 501 items"));
    assert!(
        snippet
            .text()
            .contains(lang.text("已统计 501 个条目", "501 entries scanned"))
    );
    assert!(contains(lang.text(
        "已统计条目的解压后大小",
        "Uncompressed size of scanned entries"
    )));
    select(OsStr::new("sample.png"));
    let image = widgets(&inspector)
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Picture>().ok())
        .unwrap();
    until(|| image.paintable().is_some());
    assert_eq!(caption.text(), "PNG · 2 × 3");
    assert_eq!(
        image.alternative_text().as_deref(),
        Some("sample.png · PNG · 2 × 3")
    );
    assert!(contains(lang.text("图像尺寸", "Image dimensions")));
    select(OsStr::new("large"));
    assert!(image.paintable().is_none() && image.alternative_text().is_none());
    assert!(snippet.text().is_empty());
    until(|| {
        caption
            .text()
            .starts_with(lang.text("仅统计前 1000 项", "First 1000 entries only"))
    });
    select(OsStr::new("link"));
    until(|| contains(&display_native_name(raw_archive)));
    assert!(contains(lang.text("链接目标", "Link target")));
    // The selected folder may be the root of a mounted device, while
    // its parent and all the neighboring rows are on another volume.
    probe::HOLD.set(true);
    select(OsStr::new("large"));
    until(|| probe::HELD.get() == 1);
    let mut waits = crate::device_release::release_reads(&|path| path == large);
    assert_eq!(waits.len(), 1);
    let released = waits.pop().unwrap();
    assert_eq!(
        released.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    );
    probe::HOLD.set(false);
    until(|| released.try_recv().is_ok());
    assert!(caption.text().is_empty());
    select(OsStr::new("link"));
    select(OsStr::new("large"));
    let new_tab = widgets(&inspector)
        .into_iter()
        .filter_map(|widget| widget.downcast::<gtk::Button>().ok())
        .find(|button| button.action_name().as_deref() == Some("inspector.folder-tab"))
        .unwrap();
    #[cfg(target_os = "linux")]
    let clicked = crate::ui_upgrade_acceptance::private_input::PrivateInput::focus(
        &window,
        "JWM_FILE_INSPECTOR_PRIVATE_DISPLAY",
    )
    .map(|input| input.click(&new_tab))
    .is_some();
    #[cfg(not(target_os = "linux"))]
    let clicked = false;
    if !clicked {
        assert!(new_tab.grab_focus());
        new_tab.emit_clicked();
    }
    until(|| {
        window
            .title()
            .is_some_and(|title| title.ends_with("/large"))
    });
    window.close();
}
