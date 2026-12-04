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
    let (start, end) = buffer.selection_bounds().unwrap();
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
