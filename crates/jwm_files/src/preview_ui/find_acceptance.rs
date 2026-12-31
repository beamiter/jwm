use super::*;
use crate::find_selection_acceptance::{named, send_shortcut, until};
use gtk::gdk::{Key, ModifierType};

#[test]
fn find_preserves_character_offsets_after_case_expansions_and_newlines() {
    assert_eq!(find_text_matches("aaaaa", "aa"), [(0, 2), (2, 4)]);
    assert_eq!(find_text_matches("K\nK", "k"), [(0, 1), (2, 3)]);
    assert_eq!(
        find_text_matches("İ中\r\n🦀I\u{307}中", "İ中"),
        [(0, 2), (5, 8)]
    );
    assert_eq!(find_text_matches("İ中\r\n🦀", "中\r\n🦀"), [(1, 5)]);
    assert_eq!(find_text_matches("İ", "i"), [(0, 1)]);
    assert!(find_text_matches("中文", "中文a").is_empty());
    assert_eq!(find_text_matches("ΟΣ", "ΟΣ"), [(0, 2)]);
}

#[test]
fn find_skips_repeated_prefixes_up_to_the_text_preview_limit() {
    let n = jwm_file_core::TEXT_PREVIEW_LIMIT;
    let text = "a".repeat(n - 1) + "B";
    let query = "a".repeat(255) + "b";
    let start = Instant::now();
    let matches = find_text_matches(&text, &query);
    eprintln!(
        "preview-find bytes={n} query={} us={}",
        query.len(),
        start.elapsed().as_micros()
    );
    assert_eq!(matches, [((n - query.len()) as i32, n as i32)]);
}

fn preview() -> (gtk::ApplicationWindow, gtk::Window, View) {
    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.PreviewFind")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let parent = gtk::ApplicationWindow::new(&app);
    parent.present();
    let state = Rc::new(PreviewState::default());
    let (view, window) = state.build_view(&parent);
    view.find_toggle.upgrade().unwrap().set_visible(true);
    view.body.replace(Some(PreviewBody::from_text(
        TextPreview {
            text: "alpha 中文\nİstanbul βeta BeTa\nalpha beta BETA".into(),
            truncated: false,
        },
        Path::new("probe.txt"),
    )));
    view.paint_body(false);
    window.present();
    until(|| window.is_mapped(), "preview mapped");
    (parent, window, view)
}

#[test]
#[ignore = "requires a private GTK display; run in its own process"]
fn native_preview_search_steps_the_current_input_and_preserves_manual_selection() {
    let (parent, window, view) = preview();
    let entry = view.find.entry.upgrade().unwrap();
    if std::env::var("GTK_A11Y").as_deref() == Ok("test") {
        crate::browser_chrome::assert_accessible_text(
            &entry,
            "在预览中查找",
            Some("Enter 查找下一处，Shift+Enter 查找上一处，Esc 关闭查找"),
        );
    }
    let count = view.find.count.upgrade().unwrap();
    assert_eq!(
        count.property::<gtk::AccessibleRole>("accessible-role"),
        gtk::AccessibleRole::Status
    );
    let buffer = view.text.upgrade().unwrap().buffer();
    let selection = || {
        buffer
            .selection_bounds()
            .map(|(start, end)| buffer.text(&start, &end, false).to_string())
    };

    view.find.open();
    entry.set_text("alpha");
    until(|| count.text().as_str() == "1/2", "initial query");
    entry.set_text("beta");
    entry.emit_activate();
    assert_eq!(selection().as_deref(), Some("BeTa"));
    assert_eq!(count.text().as_str(), "1/3");
    entry.emit_activate();
    assert_eq!(selection().as_deref(), Some("beta"));
    // A queued GtkSearchEntry signal must not rewind a committed match.
    entry.emit_by_name::<()>("search-changed", &[]);
    assert_eq!(count.text().as_str(), "2/3");
    entry.emit_previous_match();
    assert_eq!(selection().as_deref(), Some("BeTa"));
    entry.emit_next_match();
    assert_eq!(selection().as_deref(), Some("beta"));

    entry.set_text("missing");
    assert!(selection().is_none());
    assert!(count.text().is_empty());
    entry.emit_activate();
    assert_eq!(count.text().as_str(), "无匹配");
    entry.set_text("İSTANBUL");
    entry.emit_activate();
    assert_eq!(selection().as_deref(), Some("İstanbul"));
    view.line_numbers_toggle.upgrade().unwrap().set_active(true);
    assert_eq!(selection().as_deref(), Some("İstanbul"));

    entry.set_text("beta");
    assert!(send_shortcut(
        &entry,
        "jwm-files-preview-find-shortcuts",
        Key::Return,
        ModifierType::SHIFT_MASK,
    ));
    assert_eq!(selection().as_deref(), Some("BETA"));
    assert_eq!(count.text().as_str(), "3/3");
    let next: gtk::Button = named(&window, "jwm-files-preview-find-next");
    next.emit_clicked();
    assert_eq!(selection().as_deref(), Some("BeTa"));

    buffer.select_range(&buffer.start_iter(), &buffer.iter_at_offset(5));
    let manual = selection().unwrap();
    entry.set_text("");
    assert_eq!(selection().as_deref(), Some(manual.as_str()));
    entry.set_text("alpha");
    view.find.reset();
    entry.emit_by_name::<()>("search-changed", &[]);
    assert!(!view.find.is_open());
    assert!(count.text().is_empty());
    assert_eq!(selection().as_deref(), Some(manual.as_str()));

    // The formatted JSON has a different byte and character prefix.
    // Switching back to the source must recompute the displayed offsets.
    view.line_numbers_toggle
        .upgrade()
        .unwrap()
        .set_active(false);
    let json = r#"{"city":"İstanbul","label":"多语言"}"#;
    view.body.replace(Some(PreviewBody::from_text(
        TextPreview {
            text: json.into(),
            truncated: false,
        },
        Path::new("document.json"),
    )));
    view.paint_body(false);
    view.find.open();
    entry.set_text("多语言");
    entry.emit_activate();
    let formatted_start = buffer.selection_bounds().unwrap().0.offset();
    assert_eq!(selection().as_deref(), Some("多语言"));
    view.source_toggle.upgrade().unwrap().set_active(true);
    assert_eq!(
        buffer.text(&buffer.start_iter(), &buffer.end_iter(), false),
        json
    );
    assert_ne!(
        buffer.selection_bounds().unwrap().0.offset(),
        formatted_start
    );
    assert_eq!(selection().as_deref(), Some("多语言"));
    window.close();
    parent.close();
}

#[test]
#[ignore = "requires a private GTK display; run in its own process"]
fn native_preview_shortcuts_leave_input_and_button_keys_to_gtk() {
    let (parent, window, view) = preview();
    let key =
        |key, modifiers| send_shortcut(&window, "jwm-files-preview-shortcuts", key, modifiers);
    let editing = |entry: &gtk::SearchEntry| {
        until(|| entry.is_mapped(), "search entry mapped");
        assert!(
            gtk::prelude::GtkWindowExt::focus(&window)
                .is_some_and(|widget| widget == entry.clone().upcast::<gtk::Widget>()
                    || widget.is_ancestor(entry))
        );
        for input in [Key::Right, Key::Left, Key::space] {
            assert!(!key(input, ModifierType::empty()), "editor lost {input:?}");
            assert!(window.is_mapped());
        }
    };
    assert!(key(Key::f, ModifierType::CONTROL_MASK));
    editing(&view.find.entry.upgrade().unwrap());
    for (name, label, help) in [
        (
            "jwm-files-preview-find-previous",
            "上一个匹配",
            "Shift+Enter",
        ),
        ("jwm-files-preview-find-next", "下一个匹配", "Enter"),
        ("jwm-files-preview-find-close", "关闭查找", "Esc"),
    ] {
        let button: gtk::Button = named(&window, name);
        assert!(button.grab_focus());
        assert!(!key(Key::space, ModifierType::empty()));
        if std::env::var("GTK_A11Y").as_deref() == Ok("test") {
            crate::browser_chrome::assert_accessible_text(&button, label, Some(help));
        }
    }
    assert!(key(Key::Escape, ModifierType::empty()));
    assert!(!view.find.is_open());
    let toggle = view.find_toggle.upgrade().unwrap();
    assert_eq!(
        gtk::prelude::GtkWindowExt::focus(&window),
        Some(toggle.clone().upcast())
    );
    toggle.set_visible(false);
    view.archive_filter_bar.upgrade().unwrap().set_visible(true);
    assert!(key(Key::f, ModifierType::CONTROL_MASK));
    let archive = view.archive_filter.upgrade().unwrap();
    editing(&archive);
    archive.set_text("two words");
    assert!(key(Key::Escape, ModifierType::empty()));
    assert!(archive.text().is_empty());
    assert!(window.is_mapped());
    assert!(key(Key::Escape, ModifierType::empty()));
    until(|| !window.is_mapped(), "preview dismissed");
    parent.close();
}

#[test]
#[ignore = "requires a private GTK display; run in its own process"]
fn native_preview_line_numbers_follow_source_and_keep_find_offsets() {
    let (parent, window, view) = preview();
    let lines = view.line_numbers_toggle.upgrade().unwrap();
    let source = view.source_toggle.upgrade().unwrap();
    let entry = view.find.entry.upgrade().unwrap();
    let buffer = view.text.upgrade().unwrap().buffer();
    let content = || {
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .to_string()
    };
    let selected = || {
        let (start, end) = buffer.selection_bounds().unwrap();
        assert_eq!(buffer.text(&start, &end, false), "杭州");
    };
    lines.set_visible(true);
    source.set_visible(true);
    for (path, raw) in [
        ("readme.md", "# 城市\n\n**杭州**\n"),
        ("data.csv", "城市,代码\n杭州,0571\n"),
    ] {
        lines.set_active(true);
        source.set_active(false);
        view.body.replace(Some(PreviewBody::from_text(
            TextPreview {
                text: raw.into(),
                truncated: false,
            },
            Path::new(path),
        )));
        view.paint_body(false);
        assert!(!lines.is_sensitive());
        if std::env::var("GTK_A11Y").as_deref() == Ok("test") {
            crate::browser_chrome::assert_accessible_text(
                &lines,
                "行号",
                Some("查看源码后可显示行号"),
            );
        }
        view.find.open();
        entry.set_text("杭州");
        entry.emit_activate();
        selected();
        source.set_active(true);
        assert!(lines.is_sensitive() && lines.is_active());
        assert_eq!(content(), with_line_numbers(raw));
        selected();
        lines.set_active(false);
        assert_eq!(content(), raw);
        selected();
        source.set_active(false);
        assert!(!lines.is_sensitive());
        selected();
        view.find.reset();
    }
    // A compact array is one long token in the source and many short
    // lines when formatted. The user's no-wrap choice applies to both.
    let text = view.text.upgrade().unwrap();
    let wrap = view.wrap_toggle.upgrade().unwrap();
    let raw = format!("[{}1]", "0,".repeat(4096));
    view.body.replace(Some(PreviewBody::from_text(
        TextPreview {
            text: raw.clone(),
            truncated: false,
        },
        Path::new("compact.json"),
    )));
    view.paint_body(false);
    assert_eq!(text.wrap_mode(), gtk::WrapMode::WordChar);
    assert!(lines.is_sensitive());
    source.set_active(true);
    assert_eq!(text.wrap_mode(), gtk::WrapMode::Char);
    assert_eq!(content(), raw);
    wrap.set_active(false);
    source.set_active(false);
    assert_eq!(text.wrap_mode(), gtk::WrapMode::None);
    source.set_active(true);
    assert_eq!(text.wrap_mode(), gtk::WrapMode::None);
    wrap.set_active(true);
    assert_eq!(text.wrap_mode(), gtk::WrapMode::Char);
    assert_eq!(content(), raw);
    window.close();
    parent.close();
}

#[test]
#[ignore = "requires a private GTK display; run in its own process"]
fn native_preview_parent_teardown_cancels_a_retained_window() {
    let (parent, window, _view) = preview();
    let owner = parent.downgrade();
    let detached = Rc::new(Cell::new(false));
    window.connect_transient_for_notify({
        let detached = detached.clone();
        move |child| detached.set(child.transient_for().is_none())
    });
    window.set_visible(false);
    assert!(!detached.get());
    assert_eq!(window.transient_for().as_ref(), Some(parent.upcast_ref()));
    window.present();
    until(|| window.is_mapped(), "preview remapped");
    parent.close();
    drop(parent);
    until(|| owner.upgrade().is_none(), "owner released");
    assert!(!window.is_visible());
    assert!(detached.get());
    drop(window);
}

#[test]
#[ignore = "requires nested-pinyin.py --preview with isolated JWM and Fcitx"]
fn native_preview_find_accepts_real_pinyin_and_restores_focus() {
    use std::fs;

    assert_eq!(std::env::var("GDK_BACKEND").as_deref(), Ok("wayland"));
    assert!(std::env::var_os("DISPLAY").is_none());
    assert!(std::env::var_os("GTK_IM_MODULE").is_none());
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
    let receipt = runtime.join("files-pinyin-acceptance");
    assert!(receipt.is_dir());
    let (parent, window, view) = preview();
    let entry = view.find.entry.upgrade().unwrap();
    let count = view.find.count.upgrade().unwrap();
    let text = view.text.upgrade().unwrap();
    let buffer = text.buffer();
    let source = format!("你好 世界\n{}你好。", "示例 ".repeat(16_000));
    buffer.set_text(&source);
    view.find.open();
    until(|| entry.is_mapped(), "preview find mapped");
    let editor = gtk::prelude::GtkWindowExt::focus(&window)
        .and_downcast::<gtk::Text>()
        .expect("focused search editor");
    assert!(editor.is_ancestor(&entry));
    let preedit = Rc::new(RefCell::new(Vec::new()));
    editor.connect_preedit_changed({
        let preedit = preedit.clone();
        move |_, value| preedit.borrow_mut().push(value.to_owned())
    });
    let mark = |name: &str| fs::write(receipt.join(name), b"").unwrap();
    mark("ready");
    until(
        || {
            assert!(window.is_mapped() && view.find.is_open());
            assert!(entry.text().is_empty() && count.text().is_empty());
            assert!(buffer.selection_bounds().is_none());
            let observed = preedit.borrow();
            receipt.join("escape-delivered").is_file()
                && observed.iter().any(|value| value == "ni hao")
                && observed.last().is_some_and(String::is_empty)
        },
        "Escape clears only the composition",
    );
    assert!(editor.has_focus());
    mark("escape-checked");
    let check_hit = |label: &str, offset: i32| {
        until(
            || {
                assert!(window.is_mapped() && view.find.is_open());
                count.text().as_str() == label
            },
            label,
        );
        assert_eq!(entry.text().as_str(), "你好");
        let (start, end) = buffer.selection_bounds().unwrap();
        assert_eq!(start.offset(), offset);
        assert_eq!(buffer.text(&start, &end, false), "你好");
        assert!(editor.has_focus());
    };
    check_hit("1/2", 0);
    mark("committed");
    check_hit("2/2", buffer.char_count() - 3);
    mark("second-match");
    check_hit("1/2", 0);
    mark("first-match");
    until(|| !view.find.is_open(), "Escape closes preview find");
    assert!(window.is_mapped());
    assert!(entry.text().is_empty() && count.text().is_empty());
    assert!(buffer.selection_bounds().is_none());
    assert!(view.find_toggle.upgrade().unwrap().has_focus());
    mark("find-closed");
    until(|| !window.is_visible(), "Escape closes preview");
    parent.close();
    println!(
        "files-pinyin-preview-v1 escape_cancel=true space_commit=true next=true previous=true escape_focus=true"
    );
}
