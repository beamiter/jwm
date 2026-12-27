//! Exercise delayed, invalid and native-byte GTK bookmarks, keyboard focus
//! and context-sensitive commands in a real Files window.
use super::{places::probe, *};
use crate::{row_model::FileRowModel, ui_upgrade_acceptance::private_input::PrivateInput};
use std::{
    ffi::OsStr,
    fs,
    os::unix::{ffi::OsStrExt, fs::DirBuilderExt},
    process::Command,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        probe::HOLD.set(false);
        probe::ROOT.take();
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn widgets(root: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut result = vec![root.clone()];
    let mut next = root.first_child();
    while let Some(widget) = next {
        next = widget.next_sibling();
        result.extend(widgets(&widget));
    }
    result
}

#[track_caller]
fn until(mut ready: impl FnMut() -> bool) {
    let limit = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(Instant::now() < limit, "palette test timed out");
        if !glib::MainContext::default().iteration(false) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn find<T: IsA<gtk::Widget> + IsA<glib::Object>>(root: &gtk::Window, name: &str) -> T {
    widgets(root.upcast_ref())
        .into_iter()
        .find(|w| w.widget_name() == name)
        .unwrap()
        .downcast::<T>()
        .unwrap()
}

fn press(window: &gtk::Window, chord: &str, fallback: impl FnOnce()) {
    if let Some(input) = PrivateInput::focus(window, "JWM_FILE_PALETTE_PRIVATE_DISPLAY") {
        input.key(chord);
    } else {
        fallback();
    }
}

struct Panel {
    window: gtk::Window,
    search: gtk::SearchEntry,
    list: gtk::ListBox,
}

impl Panel {
    fn open(owner: &gtk::Window, app: &gtk::Application) -> Self {
        press(owner, "ctrl+k", || {
            owner.activate_action("win.command-palette", None).unwrap()
        });
        let shown = || {
            app.windows()
                .into_iter()
                .find(|w| w.is_mapped() && w.widget_name() == "jwm-files-command-palette")
        };
        until(|| shown().is_some() && probe::HELD.get() == 1);
        let window = shown().unwrap();
        Self {
            search: find(&window, "jwm-files-palette-search"),
            list: find(&window, "jwm-files-palette-list"),
            window,
        }
    }

    fn first_match(&self, query: &str, expected: &str) {
        self.search.set_text(query);
        let row = self.list.row_at_index(0).expect("at least one match");
        if query.contains('+') || query == "F9" {
            // A path may also fuzzy-match "F9". Only one command should
            // advertise that accelerator, and it must be ranked first.
            let shortcuts = widgets(self.list.upcast_ref())
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Label>().ok())
                .filter(|label| label.has_css_class("jwm-keycap") && label.text() == query)
                .count();
            assert_eq!(shortcuts, 1, "ambiguous shortcut {query}");
        }
        assert!(
            widgets(row.upcast_ref()).into_iter().any(|widget| {
                widget
                    .downcast_ref::<gtk::Label>()
                    .is_some_and(|label| label.text().contains(expected))
            }),
            "missing {expected} for {query}"
        );
    }

    fn dismiss(&self, activate: bool) {
        if activate {
            press(&self.window, "Return", || self.search.emit_activate());
        } else {
            press(&self.window, "Escape", || self.window.close());
        }
        until(|| !self.window.is_visible() && probe::HELD.get() == 0);
    }
}

#[test]
#[ignore = "requires a private GTK display and bus, run in a separate process"]
fn native_palette_late_bookmarks_preserve_selection_context_and_shortcuts() {
    gtk::init().unwrap();
    let lang = Language::current();
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(
        std::env::temp_dir().join(format!("jwm-files-palette-{}-{nonce}", std::process::id())),
    );
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&fixture.0)
        .unwrap();
    let source = fixture.0.join("workspace");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("first.txt"), "A").unwrap();
    fs::write(source.join("second.txt"), "B").unwrap();
    let target = fixture.0.join(OsStr::from_bytes(b"native-\xff"));
    fs::create_dir(&target).unwrap();
    let config = fixture.0.join("config");
    fs::create_dir_all(config.join("gtk-3.0")).unwrap();
    let bookmarks = config.join("gtk-3.0/bookmarks");
    let uri = gio::File::for_path(&target).uri();
    fs::write(&bookmarks, format!(
        "{uri} Delayed target\n{uri} Alias\nssh://guest@host.example/work Remote test\nfile://invalid.example/path Refuse\n"
    )).unwrap();
    probe::ROOT.set(Some(config));
    probe::HOLD.set(true);
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.PaletteTest")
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
    let owner = app.active_window().unwrap();
    let list: gtk::ListView = find(&owner, "jwm-files-list");
    let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
    let rows = selection.model().and_downcast::<FileRowModel>().unwrap();
    until(|| rows.n_items() == 2 && list.is_mapped());
    assert!(selection.select_all());
    let original = selection.selection();

    let old = Panel::open(&owner, &app);
    old.first_match("Alt+D", lang.text("查找重复文件", "Find duplicate files"));
    old.search.set_text("Delayed target");
    assert!(old.list.row_at_index(0).is_none());
    old.dismiss(false);
    assert!(selection.selection().equals(&original));

    // Explicit accelerator overrides must affect both ranking and presentation.
    app.set_accels_for_action("win.toggle-inspector", &["<Control><Shift>i"]);
    let current = Panel::open(&owner, &app);
    current.first_match(
        "Ctrl+Shift+I",
        lang.text("预览与详情侧栏", "Show or hide preview"),
    );
    current.first_match(
        "key:Ctrl inspector",
        lang.text("预览与详情侧栏", "Show or hide preview"),
    );
    current.dismiss(true);
    let inspector: gtk::Box = find(&owner, "jwm-files-inspector");
    until(|| inspector.is_mapped());
    assert!(selection.selection().equals(&original));

    let late = Panel::open(&owner, &app);
    late.search.set_text("Delayed target");
    late.search.select_region(1, 5);
    assert!(late.list.row_at_index(0).is_none());
    probe::HOLD.set(false);
    until(|| late.list.row_at_index(0).is_some());
    assert_eq!(late.search.text(), "Delayed target");
    assert_eq!(late.search.selection_bounds(), Some((1, 5)));
    assert!(old.list.row_at_index(0).is_none());
    late.first_match("Remote test", "Remote test");
    late.search.set_text("key:any Delayed target");
    assert!(late.list.row_at_index(0).is_none());
    late.first_match("快捷键：无 Delayed target", "Delayed target");
    late.dismiss(true);
    until(|| {
        owner
            .title()
            .is_some_and(|t| t == crate::browser_title(target.as_os_str()))
    });

    // Non-regular settings must not block opening or keyboard dispatch.
    fs::remove_file(&bookmarks).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&bookmarks)
            .status()
            .unwrap()
            .success()
    );
    probe::HOLD.set(true);
    let pending = Panel::open(&owner, &app);
    pending.first_match("Alt+K", lang.text("切换到知识库", "Open Knowledge"));
    pending.dismiss(true);
    let knowledge = Panel::open(&owner, &app);
    knowledge.first_match("Alt+D", lang.text("今日笔记", "daily note"));
    knowledge.first_match("Ctrl+F", lang.text("聚焦搜索", "Focus Knowledge search"));
    knowledge.first_match(
        "快捷键：Ｃｔｒｌ＋Ｆ",
        lang.text("聚焦搜索", "Focus Knowledge search"),
    );
    knowledge.first_match("F9", lang.text("左侧导航栏", "Knowledge navigation"));
    knowledge.first_match("Alt+K", lang.text("返回文件浏览", "Return to Files"));
    knowledge.dismiss(true);
    owner.close();
}
