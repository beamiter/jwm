use super::*;
use crate::file_tags::{self, TagColor};

#[test]
#[ignore = "requires an isolated native GTK display and session bus"]
fn native_recursive_filters_follow_folder_query_and_metadata_changes() {
    gtk::init().unwrap();
    file_tags::tests::with_tags(None, |_| exercise());
}

fn exercise() {
    let fixture = Fixture::new();
    let root = fixture.0.join("root");
    let sub = root.join("inbox");
    fs::create_dir_all(&sub).unwrap();
    let raw = OsStr::from_bytes(b"ledger-\x80.MD");
    let literal = "ledger-�.MD";
    let target = sub.join(raw);
    let same_display = sub.join(literal);
    let doc = root.join("ledger.txt");
    let old = sub.join("ledger-old.pdf");
    for path in [
        &target,
        &same_display,
        &doc,
        &old,
        &sub.join("ledger.rs"),
        &sub.join(".ledger.pdf"),
    ] {
        fs::write(path, b"").unwrap();
        if path != &same_display {
            file_tags::toggle_tag(path, TagColor::Red).unwrap();
        }
    }
    fs::File::open(&old)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000_000))
        .unwrap();
    let large = sub.join("ledger-large.md");
    fs::write(&large, b"not empty").unwrap();
    file_tags::toggle_tag(&large, TagColor::Red).unwrap();
    std::os::unix::fs::symlink(&target, sub.join("ledger-link.md")).unwrap();
    for i in 0..56 {
        fs::write(sub.join(format!("pic-{i:02}.JPG")), b"").unwrap();
    }

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.RecursiveFilterAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &root,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let browser = app.active_window().unwrap();
    let (_, _, model) = primary(&browser);
    until(|| model.n_items() == 2, "root ready");
    action(&browser, "win.find-in-folder");
    let local: gtk::SearchEntry = named(&browser, "jwm-files-folder-find-input");
    until(|| local.is_mapped(), "folder search open");
    local.set_text("ledger");
    named::<gtk::ToggleButton>(&browser, "jwm-files-filter-kind-documents").set_active(true);
    for field in ["size", "modified", "tag"] {
        named::<gtk::DropDown>(&browser, &format!("jwm-files-filter-{field}")).set_selected(1);
    }
    until(
        || {
            model.n_items() == 1
                && model.native_name_at(0).as_deref() == Some(OsStr::new("ledger.txt"))
        },
        "folder selection",
    );
    named::<gtk::Button>(&browser, "jwm-files-folder-find-recursive").emit_clicked();
    until(
        || panel(&app).is_some_and(|p| p.is_mapped()),
        "recursive panel",
    );
    let window = panel(&app).unwrap();
    let entry: gtk::Entry = named(&window, "jwm-files-index-query");
    let results: gtk::ListBox = named(&window, "jwm-files-index-results");
    let kind: gtk::DropDown = named(&window, "jwm-files-index-kind");
    let size: gtk::DropDown = named(&window, "jwm-files-index-filter-size");
    let modified: gtk::DropDown = named(&window, "jwm-files-index-filter-modified");
    let tag: gtk::DropDown = named(&window, "jwm-files-index-filter-tag");
    let hidden: gtk::CheckButton = named(&window, "jwm-files-index-show-hidden");
    let search: gtk::Button = named(&window, "jwm-files-index-search");
    let next: gtk::Button = named(&window, "jwm-files-index-next-page");
    let prev: gtk::Button = named(&window, "jwm-files-index-previous-page");
    let info: gtk::Label = named(&window, "jwm-files-index-status");
    assert_eq!(entry.text().as_str(), "ledger");
    assert_eq!(
        [
            kind.selected(),
            size.selected(),
            modified.selected(),
            tag.selected()
        ],
        [4, 1, 1, 1]
    );
    let raw_label = format!("inbox/{}", crate::trash_ui::display_path(raw));
    until(
        || size.is_mapped() && row_names(&results) == [raw_label.as_str(), "ledger.txt"],
        "same conditions applied automatically to all folders",
    );
    results.select_row(results.row_at_index(0).as_ref());
    let details: gtk::Label = named(&window, "jwm-files-index-details");
    assert!(details.text().contains("修改于") && details.text().contains("重要"));
    assert!(details.tooltip_text().unwrap().starts_with("0 字节"));
    file_tags::toggle_tag(&target, TagColor::Red).unwrap();
    assert!(results.selected_row().is_none());
    assert!(details.text().is_empty());
    file_tags::toggle_tag(&same_display, TagColor::Red).unwrap();
    until(
        || row_names(&results) == ["inbox/ledger-�.MD", "ledger.txt"],
        "only latest native tag snapshot may publish",
    );

    hidden.set_active(true);
    until(
        || row_names(&results) == ["inbox/.ledger.pdf", "inbox/ledger-�.MD", "ledger.txt"],
        "opted-in hidden mode retains predicates",
    );
    fs::write(&same_display, b"grew").unwrap();
    until(
        || info.text().contains("目录已更新"),
        "in-place write invalidated search",
    );
    entry.emit_activate();
    until(
        || row_names(&results) == ["inbox/.ledger.pdf", "ledger.txt"],
        "non-empty file excluded after update",
    );
    let clear: gtk::Button = named(&window, "jwm-files-index-filter-clear");
    clear.emit_clicked();
    until(
        || search.is_sensitive() && row_names(&results).len() == 8,
        "one clear removed every condition",
    );
    assert_eq!(entry.text().as_str(), "ledger");
    assert!(hidden.is_active());
    assert_eq!(
        [
            kind.selected(),
            size.selected(),
            modified.selected(),
            tag.selected()
        ],
        [0; 4]
    );

    entry.set_text("");
    assert!(!search.is_sensitive());
    kind.set_selected(3);
    until(
        || next.is_sensitive() && row_names(&results).len() == 50,
        "condition alone can search",
    );
    assert_eq!(row_text(&results).as_deref(), Some("inbox/pic-00.JPG"));
    next.emit_clicked();
    until(
        || prev.is_sensitive() && row_names(&results).len() == 6,
        "next page uses same snapshot",
    );
    assert_eq!(row_text(&results).as_deref(), Some("inbox/pic-50.JPG"));
    prev.emit_clicked();
    until(
        || next.is_sensitive() && row_names(&results).len() == 50,
        "previous returns to filtered page one",
    );
    clear.emit_clicked();
    assert!(results.first_child().is_none() && !search.is_sensitive());
    window.close();
    assert_eq!(local.text().as_str(), "ledger");
    assert_eq!(model.n_items(), 1);
    browser.close();
}
