use crate::{copy_ui, row_model::FileRowModel};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    cell::Cell,
    ffi::OsStr,
    fs,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, symlink},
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
fn descendants(widget: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut found = vec![widget.clone()];
    let mut next = widget.first_child();
    while let Some(child) = next {
        next = child.next_sibling();
        found.extend(descendants(&child));
    }
    found
}
#[track_caller]
fn until(mut ready: impl FnMut() -> bool, description: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "selection summary timed out: {description}"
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
#[ignore = "requires a private native X11 or Wayland display; run in its own process"]
fn native_primary_selection_summary_tracks_exact_observed_regular_bytes() {
    gtk::init().unwrap();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "jwm-selection-summary-{}-{nonce}",
        std::process::id()
    )));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let source = fixture.0.join("source");
    let empty = fixture.0.join("empty");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&empty).unwrap();
    let raw = OsStr::from_bytes(b"raw-%\x80");
    let peer = OsStr::new("raw-%�");
    fs::write(source.join(raw), vec![1u8; 2048]).unwrap();
    fs::write(source.join(peer), vec![2u8; 8192]).unwrap();
    fs::write(source.join("ordinary"), vec![3u8; 1024]).unwrap();
    fs::create_dir(source.join("directory")).unwrap();
    fs::write(source.join("directory/large-descendant"), vec![0u8; 65536]).unwrap();
    symlink("directory/large-descendant", source.join("link")).unwrap();
    for i in 0..2200 {
        fs::write(source.join(format!("bulk-{i:03}")), [0u8; 17]).unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.SelectionSummaryAcceptance")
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
    let summary = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-selection-summary")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    let directory_status = descendants(window.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == "jwm-files-directory-status")
        .unwrap()
        .downcast::<gtk::Label>()
        .unwrap();
    let action =
        |name: &str| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    until(|| model.n_items() == 2205, "source snapshot committed");
    assert!(!summary.is_visible());
    let rank = |name: &OsStr| {
        (0..model.n_items())
            .find(|i| model.native_name_at(*i).as_deref() == Some(name))
            .unwrap()
    };
    let expect = |count: u64, bytes: u64| {
        let text = format!(
            "已选 {count} 项 · 普通文件 {}",
            glib::format_size_full(bytes, glib::FormatSizeFlags::IEC_UNITS)
        );
        until(|| summary.is_visible() && summary.text() == text, &text);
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
            until(
                || {
                    descendants(window.upcast_ref())
                        .into_iter()
                        .any(|w| w.is_mapped() && w.is::<gtk::GridView>())
                },
                "grid mode mapped",
            );
        }
        let status_before = directory_status.text();
        selection.select_item(rank(OsStr::new("directory")), true);
        selection.select_item(rank(OsStr::new("link")), false);
        until(
            || summary.is_visible() && summary.text() == "已选 2 项",
            "directory and link have no ordinary byte suffix",
        );
        selection.select_item(rank(raw), true);
        expect(1, 2048);
        selection.select_item(rank(OsStr::new("ordinary")), false);
        selection.select_item(rank(OsStr::new("directory")), false);
        selection.select_item(rank(OsStr::new("link")), false);
        expect(4, 3072);
        assert!(!selection.is_selected(rank(peer)));
        assert_eq!(directory_status.text(), status_before);
        selection.select_all();
        // Observe a real bounded intermediate calculation, then supersede it.
        let deadline = Instant::now() + Duration::from_secs(3);
        while !summary.text().contains("正在统计大小") {
            assert!(
                Instant::now() < deadline,
                "large selection published an intermediate calculation: {:?}",
                summary.text()
            );
            glib::MainContext::default().iteration(false);
        }
        selection.select_item(rank(raw), true);
        expect(1, 2048);
        selection.select_all();
        expect(2205, 2048 + 8192 + 1024 + 2200 * 17);
        // Several synchronous replacements must publish only the final current selection.
        for _ in 0..20 {
            selection.select_all();
            selection.select_item(rank(peer), true);
            selection.unselect_all();
        }
        selection.select_item(rank(raw), true);
        expect(1, 2048);
        selection.unselect_all();
        until(|| !summary.is_visible(), "cleared summary hidden");
    }
    selection.select_item(rank(raw), true);
    selection.select_item(rank(OsStr::new("ordinary")), false);
    expect(2, 3072);
    action("win.location");
    let entry = descendants(window.upcast_ref())
        .into_iter()
        .find_map(|w| w.downcast::<gtk::Entry>().ok())
        .unwrap();
    entry.set_text(&crate::native_path::path_text(&empty).0);
    entry.emit_activate();
    assert!(
        !summary.is_visible(),
        "navigation immediately clears the previous directory summary"
    );
    until(
        || {
            window.title().as_deref() == Some(crate::browser_title(empty.as_os_str()).as_str())
                && model.n_items() == 0
        },
        "empty navigation committed",
    );
    assert!(!summary.is_visible());
    assert!(selection.selection().is_empty());
    action("win.back");
    until(
        || {
            window.title().as_deref() == Some(crate::browser_title(source.as_os_str()).as_str())
                && model.n_items() == 2205
        },
        "history returned to source",
    );
    expect(2, 3072);
    assert!(selection.is_selected(rank(raw)));
    assert!(selection.is_selected(rank(OsStr::new("ordinary"))));
    assert!(!selection.is_selected(rank(peer)));

    // GTK moves intact selections on items-changed alone. The footer and
    // comparison controls must still reflect the current native selection.
    action("win.comparison-pane");
    let button = |name: &str| {
        descendants(window.upcast_ref())
            .into_iter()
            .find(|widget| widget.widget_name() == name)
            .unwrap()
            .downcast::<gtk::Button>()
            .unwrap()
    };
    let copy = button("jwm-files-comparison-copy-from-main");
    let preview = button("jwm-files-quick-preview");
    let rename = button("jwm-files-quick-rename");
    let check = |tip: &str, label: &str, single: bool| {
        until(
            || copy.is_sensitive() && copy.label().as_deref() == Some(label),
            "comparison reflects the primary selection",
        );
        assert_eq!(preview.is_visible(), single);
        assert_eq!(rename.tooltip_text().as_deref(), Some(tip));
        if std::env::var("GTK_A11Y").as_deref() == Ok("test") {
            crate::browser_chrome::assert_accessible_text(&rename, tip, None);
        }
    };
    check("批量重命名（F2）", "从主栏复制（2）", false);
    let held = model.item(rank(raw)).unwrap();
    let original = source.join("ordinary");
    fs::hard_link(&original, source.join("ordinary-alias")).unwrap();
    fs::remove_file(&original).unwrap();
    fs::write(&original, vec![3u8; 1024]).unwrap();
    until(|| model.n_items() == 2206, "watched replacement committed");
    expect(1, 2048);
    assert_eq!(model.item(rank(raw)), Some(held));
    assert!(selection.is_selected(rank(raw)));
    check("重命名（F2）", "从主栏复制", true);
    // Changing data in place still selects the same file, even though its
    // old presentation must be replaced to update its metadata.
    fs::write(source.join(raw), vec![1u8; 6144]).unwrap();
    expect(1, 6144);
    assert!(selection.is_selected(rank(raw)));
    // A later change made during GTK notification must win over the
    // pending restore, even if that later selection is empty.
    selection.select_item(rank(peer), false);
    expect(2, 6144 + 8192);
    let cleared = Rc::new(Cell::new(false));
    let changed = rank(raw) as usize;
    let handler = model.connect_items_changed({
        let cleared = cleared.clone();
        let selection = selection.downgrade();
        move |model, _, _, _| {
            if model.snapshot().get(changed).and_then(|row| row.bytes) == Some(7168)
                && !cleared.replace(true)
            {
                selection.upgrade().unwrap().unselect_all();
            }
        }
    });
    fs::write(source.join(raw), vec![1u8; 7168]).unwrap();
    until(
        || cleared.get() && !summary.is_visible(),
        "intervening clear takes precedence over watched selection",
    );
    model.disconnect(handler);
    assert!(selection.selection().is_empty());
    selection.select_item(rank(raw), true);
    expect(1, 7168);
    fs::remove_file(source.join(raw)).unwrap();
    until(
        || model.n_items() == 2205 && !summary.is_visible() && !copy.is_sensitive(),
        "removed last selection disables comparison copy",
    );
    assert!(selection.selection().is_empty());
    window.close();
    println!(
        "GTK4 selection summary: exact observed regular bytes across compact/details/grid, raw names, bulk replacement, navigation and history"
    );
}
