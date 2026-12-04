use super::*;
use std::{
    fs,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn find<T: IsA<gtk::Widget> + Clone + 'static>(
    widget: &gtk::Widget,
    predicate: &impl Fn(&T) -> bool,
) -> Option<T> {
    if let Ok(widget) = widget.clone().downcast::<T>()
        && predicate(&widget)
    {
        return Some(widget);
    }
    let mut child = widget.first_child();
    while let Some(widget) = child {
        if let Some(found) = find(&widget, predicate) {
            return Some(found);
        }
        child = widget.next_sibling();
    }
    None
}

fn until(mut ready: impl FnMut() -> bool, reason: &str) {
    let deadline = Instant::now() + Duration::from_secs(12);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "knowledge acceptance timed out: {reason}"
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
#[ignore = "requires an isolated native display and XDG data directory"]
fn native_text_knowledge_keeps_file_tab_and_reopens_a_saved_excerpt() {
    let isolated = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap();
    assert!(
        isolated.starts_with(std::env::temp_dir()),
        "run with a private temporary XDG_DATA_HOME"
    );
    assert!(matches!(
        std::env::var("GDK_BACKEND").as_deref(),
        Ok("x11" | "wayland")
    ));
    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", false);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let source = isolated.join(format!(
        "jwm-knowledge-native-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&source).unwrap();
    let note = source.join("research.md");
    let original = "# Research\n\n读到研究证据。\n";
    fs::write(&note, original).unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.KnowledgeAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &source,
        &source,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let root = window.upcast_ref::<gtk::Widget>();
    let action = |name| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    let button = |label| {
        find(root, &|button: &gtk::Button| {
            button.label().as_deref() == Some(label)
        })
        .unwrap()
    };
    let entry = |placeholder| {
        find(root, &|entry: &gtk::Entry| {
            entry.placeholder_text().as_deref() == Some(placeholder)
        })
        .unwrap()
    };
    let named = |name| find(root, &|widget: &gtk::Widget| widget.widget_name() == name).unwrap();
    let panel = named("jwm-files-knowledge");
    let add: gtk::Button = named("jwm-knowledge-add").downcast().unwrap();
    let reader: gtk::TextView = named("jwm-knowledge-reader").downcast().unwrap();
    let status: gtk::Label = named("jwm-knowledge-status").downcast().unwrap();
    let excerpts: gtk::ListBox = named("jwm-knowledge-excerpts").downcast().unwrap();
    let collections: gtk::ComboBoxText = named("jwm-knowledge-collections").downcast().unwrap();
    let file_list = find(root, &|list: &gtk::ListView| {
        list.model()
            .and_downcast::<gtk::MultiSelection>()
            .is_some_and(|selection| {
                selection
                    .model()
                    .and_downcast::<crate::row_model::FileRowModel>()
                    .is_some()
            })
    })
    .unwrap();
    let file_selection = file_list
        .model()
        .and_downcast::<gtk::MultiSelection>()
        .unwrap();
    until(
        || file_selection.n_items() == 1 && file_list.is_mapped(),
        "the source directory",
    );
    assert!(file_selection.select_item(0, true));

    action("win.knowledge-add-root");
    until(
        || panel.is_mapped(),
        "the source intake switches to Knowledge",
    );
    let space_name = format!("Research {nonce}");
    entry("新空间名称").set_text(&space_name);
    // The operation is available after the initial catalog read completes.
    until(
        || {
            button("新建空间").emit_clicked();
            add.is_sensitive()
        },
        "created space",
    );
    add.emit_clicked();
    until(
        || status.text().as_str() == "已加入来源目录。" && !add.is_visible(),
        "attached source root",
    );
    let collection_name = "Evidence";
    entry("新集合名称").set_text(collection_name);
    button("新建集合").emit_clicked();
    until(
        || collections.active_text().as_deref() == Some(collection_name),
        "created collection",
    );

    action("win.rename");
    action("win.move-to-home-trash");
    action("win.new-folder");
    assert_eq!(
        app.windows().len(),
        1,
        "file actions must leave the hidden selection alone"
    );
    action("win.files-mode");
    until(
        || file_list.is_mapped() && !panel.is_mapped(),
        "file view restoration",
    );
    assert!(file_selection.is_selected(0));
    action("win.knowledge-add-file");
    until(
        || panel.is_mapped() && add.is_visible() && add.is_sensitive(),
        "file intake",
    );
    add.emit_clicked();
    let body = || {
        let buffer = reader.buffer();
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .to_string()
    };
    until(
        || body() == original,
        "registered text visible in the selected collection",
    );
    let quote = "研究证据";
    let start = original[..original.find(quote).unwrap()].chars().count() as i32;
    let buffer = reader.buffer();
    buffer.select_range(
        &buffer.iter_at_offset(start),
        &buffer.iter_at_offset(start + 4),
    );
    entry("摘录评论（可选）").set_text("source note");
    let save: gtk::Button = named("jwm-knowledge-capture").downcast().unwrap();
    assert!(save.is_sensitive());
    save.emit_clicked();
    until(|| excerpts.row_at_index(0).is_some(), "saved excerpt");
    {
        let store = Store::from_environment().unwrap();
        let space = store
            .spaces()
            .unwrap()
            .into_iter()
            .find(|(_, name)| name == &space_name)
            .unwrap()
            .0;
        let collection = store
            .collections(space)
            .unwrap()
            .into_iter()
            .find(|(_, name)| name == collection_name)
            .unwrap()
            .0;
        let documents = store.documents(space, Some(collection)).unwrap();
        assert_eq!(documents.len(), 1);
        assert_eq!(documents[0].path, note);
        let saved = store.excerpts(space, &documents[0].id).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].anchor.quote(), quote);
        assert_eq!(saved[0].comment, "source note");
    }

    action("win.new-tab");
    until(
        || file_list.is_mapped() && !panel.is_mapped(),
        "new tab uses file mode",
    );
    action("win.previous-tab");
    until(
        || panel.is_mapped() && excerpts.row_at_index(0).is_some(),
        "original tab retains its Knowledge view",
    );

    let reopen =
        || excerpts.emit_by_name::<()>("row-activated", &[&excerpts.row_at_index(0).unwrap()]);
    reopen();
    until(
        || status.text().as_str() == "已定位摘录原文。",
        "reopened on the captured version",
    );
    let edited = format!("新的导言。\n\n{original}");
    fs::write(&note, &edited).unwrap();
    reopen();
    until(
        || status.text().as_str() == "来源已更新，已重新定位摘录。",
        "relocated on the updated version",
    );
    assert_eq!(body(), edited);
    let tag = buffer.tag_table().lookup(QUOTE_TAG).unwrap();
    let character = edited[..edited.find(quote).unwrap()].chars().count() as i32;
    let start = buffer.iter_at_offset(character);
    let end = buffer.iter_at_offset(character + quote.chars().count() as i32);
    assert!(start.starts_tag(Some(&tag)));
    assert!(end.ends_tag(Some(&tag)));
    assert_eq!(buffer.text(&start, &end, false).as_str(), quote);

    fs::rename(&note, source.join("previous.md")).unwrap();
    fs::write(&note, "研究证据 in a different file").unwrap();
    reopen();
    until(
        || status.text().as_str() == "来源已被替换。",
        "same-path replacement blocked",
    );
    assert!(body().is_empty());
    assert!(excerpts.row_at_index(0).is_some());
    window.destroy();
}

#[test]
#[ignore = "requires an isolated native display and XDG data/state directories"]
fn native_knowledge_search_indexes_scoped_text_and_rejects_stale_hits() {
    let private_dir = |variable| {
        let path = std::env::var_os(variable).map(PathBuf::from).unwrap();
        assert!(
            path.starts_with(std::env::temp_dir()),
            "run with a private temporary {variable}"
        );
        path
    };
    let isolated = private_dir("XDG_DATA_HOME");
    private_dir("XDG_STATE_HOME");
    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", false);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let source = isolated.join(format!("jwm-knowledge-query-{nonce}"));
    let other = isolated.join(format!("jwm-knowledge-distinct-{nonce}"));
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&other).unwrap();
    let note = source.join("research.md");
    let original = "# Active Research\n\n读到研究证据。\n";
    let query = "研究证据";
    fs::write(&note, original).unwrap();
    fs::write(other.join("secret.txt"), "Other space contains 研究证据.\n").unwrap();
    let space_name = format!("A Research {nonce}");
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space(&space_name).unwrap();
    let evidence = store.create_collection(space, "Evidence").unwrap();
    text_workspace::attach_root(&mut store, space, &source).unwrap();
    let unrelated = store.create_space(&format!("Z Other {nonce}")).unwrap();
    text_workspace::attach_root(&mut store, unrelated, &other).unwrap();
    let index = jwm_knowledge::text_index::TextIndex::from_environment().unwrap();
    index
        .rebuild(
            &store,
            unrelated,
            &store.roots(unrelated).unwrap()[0],
            &Cancellation::default(),
        )
        .unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.KnowledgeSearchAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &source,
        &source,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let widget = window.upcast_ref::<gtk::Widget>();
    let action = |name| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    let named = |name| find(widget, &|widget: &gtk::Widget| widget.widget_name() == name).unwrap();
    let panel = named("jwm-files-knowledge");
    let spaces: gtk::ComboBoxText = named("jwm-knowledge-spaces").downcast().unwrap();
    let collections: gtk::ComboBoxText = named("jwm-knowledge-collections").downcast().unwrap();
    let roots: gtk::ComboBoxText = named("jwm-knowledge-roots").downcast().unwrap();
    let entry: gtk::Entry = named("jwm-knowledge-query").downcast().unwrap();
    let submit: gtk::Button = named("jwm-knowledge-search").downcast().unwrap();
    let rebuild: gtk::Button = named("jwm-knowledge-index-rebuild").downcast().unwrap();
    let summary: gtk::Label = named("jwm-knowledge-search-summary").downcast().unwrap();
    let index_status: gtk::Label = named("jwm-knowledge-index-status").downcast().unwrap();
    let results: gtk::ListBox = named("jwm-knowledge-search-results").downcast().unwrap();
    let collect: gtk::Button = named("jwm-knowledge-search-collect").downcast().unwrap();
    let reader: gtk::TextView = named("jwm-knowledge-reader").downcast().unwrap();
    let status: gtk::Label = named("jwm-knowledge-status").downcast().unwrap();
    let body = || {
        let buffer = reader.buffer();
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .to_string()
    };

    action("win.knowledge");
    until(
        || spaces.active_text().as_deref() == Some(space_name.as_str()),
        "the research space",
    );
    entry.set_text(query);
    until(|| submit.is_sensitive(), "search available");
    entry.grab_focus();
    entry.emit_activate();
    until(
        || summary.text().contains("尚未索引"),
        "unindexed sources explained",
    );
    assert!(results.row_at_index(0).is_none());
    assert!(
        gtk::prelude::GtkWindowExt::focus(&window).is_some_and(|focus| focus.is_ancestor(&entry))
    );
    assert!(
        !rebuild.is_sensitive(),
        "rebuilding requires an explicit source"
    );

    collections.set_active(Some(1));
    until(
        || roots.is_sensitive() && submit.is_sensitive(),
        "selected collection",
    );
    roots.set_active(Some(1));
    until(
        || rebuild.is_sensitive(),
        "selected source is ready to index",
    );
    rebuild.emit_clicked();
    until(
        || results.row_at_index(0).is_some() && submit.is_sensitive(),
        "source indexed and current query rerun",
    );
    assert!(index_status.text().contains("已索引 1 项"));
    assert!(summary.text().contains("64 KiB"));
    assert!(
        results.row_at_index(1).is_none(),
        "the other space was already indexed but stays out of scope"
    );
    entry.set_text("superseded query");
    entry.emit_activate();
    entry.set_text(query);
    entry.emit_activate();
    until(
        || summary.text().starts_with("1 个命中") && results.row_at_index(0).is_some(),
        "latest query wins after a rapid edit",
    );
    results.select_row(results.row_at_index(0).as_ref());
    assert!(collect.is_sensitive());
    assert!(
        store.documents(space, Some(evidence)).unwrap().is_empty(),
        "selection alone does not collect"
    );

    let edited = format!("{original}\n新版本。\n");
    fs::write(&note, &edited).unwrap();
    collect.emit_clicked();
    until(
        || status.text().contains("命中已过期"),
        "stale search hit refused",
    );
    assert!(body().is_empty());
    assert!(store.documents(space, None).unwrap().is_empty());

    rebuild.emit_clicked();
    until(
        || results.row_at_index(0).is_some() && submit.is_sensitive(),
        "updated source indexed",
    );
    results.select_row(results.row_at_index(0).as_ref());
    collect.emit_clicked();
    until(
        || body() == edited && status.text().as_str() == "已收藏并打开原文。",
        "exact hit registered and opened",
    );
    let docs = store.documents(space, Some(evidence)).unwrap();
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].path, note);

    action("win.new-tab");
    until(|| !panel.is_mapped(), "new tab is a file tab");
    action("win.knowledge");
    until(
        || panel.is_mapped() && entry.text().is_empty(),
        "new tab has independent query",
    );
    action("win.previous-tab");
    until(
        || panel.is_mapped() && entry.text().as_str() == query && results.row_at_index(0).is_some(),
        "switching back restores the query",
    );
    window.destroy();
}
