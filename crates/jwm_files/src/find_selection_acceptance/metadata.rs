use super::*;
use crate::file_tags::{self, TagColor};

#[test]
#[ignore = "requires a private X11 or Wayland display; run in its own process"]
fn native_combined_filters_follow_tag_edits_and_restore_exact_rows() {
    gtk::init().unwrap();
    file_tags::tests::with_tags(None, |_| exercise_filters());
}

fn exercise_filters() {
    let fixture = Fixture::new();
    let source = &fixture.0;
    let raw = OsStr::from_bytes(b"report-\x80.md");
    let similar = OsStr::new("report-�.md");
    let old = OsStr::new("report-old.md");
    for name in [
        raw,
        similar,
        old,
        OsStr::new("report.rs"),
        OsStr::new("other.md"),
    ] {
        fs::write(source.join(name), b"text").unwrap();
    }
    fs::File::open(source.join(old))
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(60 * 86400))
        .unwrap();
    fs::File::create_new(source.join("report-large.md"))
        .unwrap()
        .set_len(1 << 20)
        .unwrap();
    fs::create_dir(source.join("report-folder.md")).unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.MetadataFilterAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(&app, source, source, &[], &copy_ui::CopyBuffer::default());
    let window = app.active_window().unwrap();
    let (_, selection, model) = primary(&window);
    until(|| model.n_items() == 7, "directory loaded");
    action(&window, "win.find-in-folder");
    let entry: gtk::SearchEntry = named(&window, "jwm-files-folder-find-input");
    let more: gtk::ToggleButton = named(&window, "jwm-files-filter-more");
    let size: gtk::DropDown = named(&window, "jwm-files-filter-size");
    let modified: gtk::DropDown = named(&window, "jwm-files-filter-modified");
    let tag: gtk::DropDown = named(&window, "jwm-files-filter-tag");
    let docs: gtk::ToggleButton = named(&window, "jwm-files-filter-kind-documents");
    let clear: gtk::Button = named(&window, "jwm-files-filter-clear");
    let names_only: gtk::Button = named(&window, "jwm-files-empty-name-only");
    let live: gtk::ToggleButton = named(&window, "jwm-files-folder-find-filter-mode");
    let remove_size: gtk::Button = named(&window, "jwm-files-filter-remove-size");
    let remove_age: gtk::Button = named(&window, "jwm-files-filter-remove-modified");
    let remove_tag: gtk::Button = named(&window, "jwm-files-filter-remove-tag");
    let all: gtk::Button = named(&window, "jwm-files-folder-find-select-matches");
    let status: gtk::Label = named(&window, "jwm-files-folder-find-status");
    more.set_active(true);
    until(
        || size.is_mapped() && modified.is_mapped() && tag.is_mapped(),
        "advanced filters",
    );
    docs.set_active(true);
    size.set_selected(2); // below 1 MiB
    modified.set_selected(1); // last 24 hours
    entry.set_text("report");
    action(&window, "win.select-find-matches");
    let matches = |names: &[&OsStr]| {
        model.n_items() as usize == names.len()
            && names
                .iter()
                .enumerate()
                .all(|(i, name)| model.native_name_at(i as u32).as_deref() == Some(*name))
    };
    until(
        || matches(&[raw, similar]) && selection.selection().size() == 2,
        "type, name, size and time intersect before queued selection",
    );
    let toggle = |color: &str| {
        gtk::prelude::WidgetExt::activate_action(
            &window,
            "win.toggle-tag",
            Some(&color.to_variant()),
        )
        .unwrap();
    };
    selection.select_item(0, true);
    toggle("red");
    assert_eq!(file_tags::tags_for(&source.join(raw)), [TagColor::Red]);
    assert!(file_tags::tags_for(&source.join(similar)).is_empty());
    let (release, finished) = find_in_folder::pause_next_query();
    tag.set_selected(1); // important
    toggle("red");
    until(
        || status.text() == "已筛选 0 / 7 项" && matches(&[]),
        "removing a tag while filtering",
    );
    let empty_clear: gtk::Button = named(&window, "jwm-files-empty-clear-filter");
    until(
        || empty_clear.is_mapped(),
        "filtered empty state has a reset button",
    );
    assert!(names_only.is_mapped());
    assert_eq!(names_only.label().as_deref(), Some("仅按名称显示 6 项"));
    assert!(!remove_size.is_mapped());
    more.set_active(false);
    until(
        || remove_size.is_mapped() && remove_age.is_mapped() && remove_tag.is_mapped(),
        "collapsed filters describe each active condition",
    );
    assert!(remove_size.tooltip_text().unwrap().contains("小于 1 MiB"));
    assert!(remove_age.tooltip_text().unwrap().contains("最近 24 小时"));
    assert!(remove_tag.tooltip_text().unwrap().contains("重要"));
    release.send(()).unwrap();
    until(|| finished.try_recv().is_ok(), "old tag snapshot finished");
    assert!(!all.is_sensitive());
    file_tags::toggle_tag(&source.join(similar), TagColor::Red).unwrap();
    until(
        || matches(&[similar]) && all.is_sensitive(),
        "new tag from another view",
    );
    assert!(!empty_clear.is_mapped() && !names_only.is_mapped());
    action(&window, "win.show-grid");
    entry.emit_activate();
    until(
        || selected(&selection, &model) == [similar.to_owned()],
        "tagged row selected",
    );
    clear.emit_clicked();
    until(
        || model.n_items() == 7 && selected(&selection, &model) == [similar.to_owned()],
        "clear maps visible selection to exact full row",
    );
    assert!(entry.text().is_empty() && !docs.is_active() && !clear.is_visible());
    assert_eq!(
        [size.selected(), modified.selected(), tag.selected()],
        [0; 3]
    );
    size.set_selected(3);
    until(
        || matches(&[OsStr::new("report-large.md")]),
        "exact MiB boundary",
    );
    action(&window, "win.new-file");
    let new_file = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Dialog>().ok())
            .find(|dialog| {
                dialog.is_mapped() && dialog.title().as_deref() == Some("JWM Files · New File")
            })
    };
    until(|| new_file().is_some(), "new file dialog");
    let dialog = new_file().unwrap();
    let name = descendants(dialog.upcast_ref())
        .into_iter()
        .find_map(|widget| widget.downcast::<gtk::Entry>().ok())
        .unwrap();
    name.set_text("other.md");
    let hint: gtk::Label = named(dialog.upcast_ref(), "jwm-files-name-hint");
    assert!(hint.is_visible() && hint.text().contains("已有同名项目"));
    dialog.response(gtk::ResponseType::Cancel);
    until(|| new_file().is_none(), "dismissed name dialog");
    size.set_selected(6);
    until(|| empty_clear.is_mapped(), "no results in grid");
    assert!(!names_only.is_mapped(), "no name to preserve");
    empty_clear.emit_clicked();
    until(
        || !empty_clear.is_mapped() && model.n_items() == 7,
        "clear from empty state",
    );
    docs.set_active(true);
    entry.set_text("report");
    modified.set_selected(1);
    size.set_selected(6);
    until(
        || names_only.is_mapped() && remove_size.is_mapped(),
        "metadata excludes all matches",
    );
    assert!(remove_size.grab_focus());
    remove_size.emit_clicked();
    until(
        || model.n_items() == 3 && !remove_size.is_mapped(),
        "only size removed",
    );
    assert!(
        docs.is_active() && !live.is_active() && remove_age.is_mapped() && !remove_tag.is_mapped()
    );
    assert_eq!(entry.text().as_str(), "report");
    assert_eq!(modified.selected(), 1);
    let focus = gtk::prelude::GtkWindowExt::focus(&window).expect("focus returned to search");
    assert!(focus == *entry.upcast_ref::<gtk::Widget>() || focus.is_ancestor(&entry));
    assert_eq!(entry.selection_bounds(), None);
    assert_eq!(entry.position(), 6);

    size.set_selected(6);
    until(|| names_only.is_mapped(), "name recovery available");
    entry.set_text("unmatched");
    assert!(
        !names_only.is_mapped(),
        "editing retires stale recovery immediately"
    );
    names_only.emit_clicked();
    until(|| status.text() == "已筛选 0 / 7 项", "no name matches");
    assert!(!names_only.is_mapped() && docs.is_active() && size.selected() == 6);
    entry.set_text("report");
    until(|| names_only.is_mapped(), "name matches again");
    names_only.emit_clicked();
    until(
        || live.is_active() && model.n_items() == 6,
        "only matching names remain",
    );
    assert_eq!(entry.text().as_str(), "report");
    assert!(!docs.is_active() && !remove_age.is_mapped() && !remove_size.is_mapped());
    assert_eq!(
        [size.selected(), modified.selected(), tag.selected()],
        [0; 3]
    );
    clear.emit_clicked();
    entry.set_text("report");
    assert!(!live.is_active());
    find_shortcut(
        &entry,
        gtk::gdk::Key::Escape,
        gtk::gdk::ModifierType::SHIFT_MASK,
    );
    until(
        || live.is_active() && model.n_items() == 6,
        "Shift+Esc enables name-only filtering",
    );
    clear.emit_clicked();
    docs.set_active(true);
    until(|| model.n_items() == 5, "document filter in grid");
    entry.emit_stop_search();
    until(
        || !entry.is_mapped() && model.n_items() == 7,
        "escape restores directory",
    );
    assert!(selection.selection().is_empty());
    window.close();
}
