use super::*;
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, symlink},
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
            .filter(|label| label.text().ends_with(" 字节）"))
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
    assert_eq!(summary.text(), "正在统计选区…");
    idle_turn();
    assert_eq!(summary.text(), "正在统计选区…");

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
    until(|| summary.text() != "正在统计选区…");
    assert_eq!(summary.text(), "1100 个文件");
    assert_eq!(sizes(), [format!("{}（3300 字节）", format_bytes(3300))]);
    selection.select_all();
    until(|| summary.text() == "2200 个文件 · 1 个文件夹 · 1 个链接");
    assert_eq!(sizes(), [format!("{}（6600 字节）", format_bytes(6600))]);

    selection.set_selection(&sparse, &gtk::Bitset::new_range(0, model.n_items()));
    selection.unselect_all();
    for _ in 0..3 {
        idle_turn();
    }
    assert!(summary.text().starts_with("当前目录"));
    assert!(sizes().is_empty());
    window.close();
}
