use super::*;

#[test]
#[ignore = "requires an isolated native display and XDG data directory"]
fn native_virtual_removals_keep_originals_and_scope_excerpt_links() {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG_DATA_HOME"));
    assert!(data.starts_with(std::env::temp_dir()));
    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", false);

    let source = data.join(format!("jwm-virtual-removals-{}", std::process::id()));
    fs::create_dir_all(&source).unwrap();
    let relative = Path::new("evidence.txt");
    let path = source.join(relative);
    let original = "Contact evidence and untampered original\n";
    fs::write(&path, original).unwrap();
    let cancel = Cancellation::default();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("A Research").unwrap();
    let other = store.create_space("B Other research").unwrap();
    for owner in [space, other] {
        text_workspace::attach_root(&mut store, owner, &source).unwrap();
    }
    let alpha = store.create_collection(space, "Alpha").unwrap();
    let beta = store.create_collection(space, "Beta").unwrap();
    let opened =
        text_workspace::register_text(&mut store, space, &source, relative, &cancel).unwrap();
    let independent =
        text_workspace::register_text(&mut store, other, &source, relative, &cancel).unwrap();
    let document = opened.document_id().to_owned();
    assert_eq!(independent.document_id(), document);
    for collection in [alpha, beta] {
        store
            .set_membership(space, collection, &document, true)
            .unwrap();
    }
    store
        .set_reading_state(space, &document, ReadingState::Reading)
        .unwrap();
    let (_, binding) = store.document_binding(space, &document).unwrap().unwrap();
    store
        .set_document_tags(space, &document, &path, &binding, &["contact".into()])
        .unwrap();
    let mut save = |owner, open, comment| {
        text_workspace::capture_selection(
            &mut store,
            owner,
            open,
            text_workspace::CaptureSelection {
                request_id: &jwm_knowledge::markdown::new_id().unwrap(),
                range: 0..7,
                comment,
                markdown_hint: None,
            },
        )
        .unwrap()
    };
    let deleted = save(space, &opened, "Delete only this excerpt");
    let remaining = save(space, &opened, "Keep this excerpt");
    let unrelated = save(other, &independent, "Keep other space's excerpt");

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.VirtualRemovalsAcceptance")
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
    let named = |name| {
        find(window.upcast_ref(), &|widget: &gtk::Widget| {
            widget.widget_name() == name
        })
        .unwrap()
    };
    let top = |name| {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
            .find(|window| window.widget_name() == name && window.is_mapped())
    };
    let control = |dialog: &gtk::Window, name| {
        find(dialog.upcast_ref(), &|button: &gtk::Button| {
            button.widget_name() == name
        })
        .unwrap()
    };
    let respond = |dialog: &gtk::Dialog, response| {
        let button: gtk::Button = dialog
            .widget_for_response(response)
            .unwrap()
            .downcast()
            .unwrap();
        button.emit_clicked();
    };
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    let collections: gtk::ComboBoxText = named("jwm-knowledge-collections").downcast().unwrap();
    let documents: gtk::ListBox = named("jwm-knowledge-documents").downcast().unwrap();
    let excerpts: gtk::ListBox = named("jwm-knowledge-excerpts").downcast().unwrap();
    let metadata: gtk::Button = named("jwm-knowledge-document-metadata").downcast().unwrap();
    let delete: gtk::Button = named("jwm-knowledge-delete-excerpt").downcast().unwrap();
    let status: gtk::Label = named("jwm-knowledge-status").downcast().unwrap();
    let open_document = || {
        until(
            || documents.row_at_index(0).is_some() && collections.is_sensitive(),
            "one document is visible",
        );
        documents.select_row(documents.row_at_index(0).as_ref());
        until(
            || excerpts.row_at_index(1).is_some() && metadata.is_sensitive(),
            "both exact excerpts loaded for the document",
        );
    };
    let open_metadata = || {
        metadata.emit_clicked();
        until(
            || top("jwm-knowledge-metadata-dialog").is_some(),
            "document metadata dialog opened",
        );
        top("jwm-knowledge-metadata-dialog").unwrap()
    };
    until(
        || collections.is_sensitive() && collections.active() == Some(0),
        "collections loaded",
    );

    collections.set_active(Some(1));
    open_document();
    let editor = open_metadata();
    control(&editor, "jwm-knowledge-remove-collection-member").emit_clicked();
    until(
        || status.text() == "已从当前集合移除。" && collections.is_sensitive(),
        "collection removal completed",
    );
    assert!(documents.row_at_index(0).is_none());
    assert!(!store.is_collection_member(space, alpha, &document).unwrap());
    assert!(store.is_collection_member(space, beta, &document).unwrap());
    assert_eq!(
        store.document_reading_state(space, &document).unwrap(),
        Some(ReadingState::Reading)
    );
    assert_eq!(store.document_tags(space, &document).unwrap(), ["contact"]);
    assert!(store.locate_excerpt(&deleted.id).unwrap().is_some());

    collections.set_active(Some(2));
    open_document();
    let editor = open_metadata();
    let unlink = control(&editor, "jwm-knowledge-remove-space-member");
    let space_dialog = || top("jwm-knowledge-confirm-space-removal").and_downcast::<gtk::Dialog>();
    unlink.emit_clicked();
    until(
        || space_dialog().is_some(),
        "space removal presents confirmation",
    );
    let dialog = space_dialog().unwrap();
    assert!(
        find(dialog.upcast_ref(), &|label: &gtk::Label| {
            label.text().contains("Notes") && label.text().contains("原文件")
        })
        .is_some()
    );
    respond(&dialog, gtk::ResponseType::Cancel);
    assert!(store.is_collection_member(space, beta, &document).unwrap());
    assert!(store.locate_excerpt(&deleted.id).unwrap().is_some());
    unlink.emit_clicked();
    until(
        || space_dialog().is_some(),
        "space removal can be confirmed",
    );
    respond(&space_dialog().unwrap(), gtk::ResponseType::Accept);
    until(
        || status.text().contains("已从知识空间移除") && collections.is_sensitive(),
        "space removal completed",
    );
    assert!(store.documents(space, None).unwrap().is_empty());
    assert_eq!(store.documents(other, None).unwrap().len(), 1);
    assert_eq!(store.excerpts(space, &document).unwrap().len(), 2);
    assert!(store.locate_excerpt(&deleted.id).unwrap().is_none());
    assert!(store.locate_excerpt(&unrelated.id).unwrap().is_some());
    assert_eq!(fs::read_to_string(&path).unwrap(), original);

    let again =
        text_workspace::register_text(&mut store, space, &source, relative, &cancel).unwrap();
    assert_eq!(again.document_id(), document);
    assert!(store.locate_excerpt(&deleted.id).unwrap().is_some());
    assert_eq!(
        store.document_reading_state(space, &document).unwrap(),
        Some(ReadingState::Inbox)
    );
    assert!(store.document_tags(space, &document).unwrap().is_empty());
    collections.set_active(Some(0));
    open_document();
    assert!(!delete.is_sensitive());
    excerpts.select_row(excerpts.row_at_index(0).as_ref());
    assert!(delete.is_sensitive());
    let delete_dialog =
        || top("jwm-knowledge-confirm-excerpt-delete").and_downcast::<gtk::Dialog>();
    delete.emit_clicked();
    until(
        || delete_dialog().is_some(),
        "permanent deletion presents confirmation",
    );
    let dialog = delete_dialog().unwrap();
    assert!(
        find(dialog.upcast_ref(), &|label: &gtk::Label| {
            label.text().contains("Notes") && label.text().contains("永久")
        })
        .is_some()
    );
    respond(&dialog, gtk::ResponseType::Cancel);
    assert!(store.locate_excerpt(&deleted.id).unwrap().is_some());
    delete.emit_clicked();
    until(
        || delete_dialog().is_some(),
        "permanent deletion can be confirmed",
    );
    let revision = store.search_metadata_revision(space).unwrap();
    respond(&delete_dialog().unwrap(), gtk::ResponseType::Accept);
    until(
        || status.text() == "摘录已永久删除。" && excerpts.row_at_index(1).is_none(),
        "only selected excerpt removed",
    );
    assert_eq!(store.search_metadata_revision(space).unwrap(), revision + 1);
    assert!(store.locate_excerpt(&deleted.id).unwrap().is_none());
    assert!(store.locate_excerpt(&remaining.id).unwrap().is_some());
    assert!(store.locate_excerpt(&unrelated.id).unwrap().is_some());
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    window.destroy();
}
