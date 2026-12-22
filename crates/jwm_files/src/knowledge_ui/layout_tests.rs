use super::*;

#[test]
#[ignore = "requires an isolated native display and XDG data directory"]
fn native_narrow_knowledge_keeps_selection_and_scroll_on_window_resize() {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG_DATA_HOME"));
    assert!(data.starts_with(std::env::temp_dir()));
    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", false);

    let source = data.join(format!("jwm-narrow-knowledge-{}", std::process::id()));
    fs::create_dir_all(&source).unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Resize evidence").unwrap();
    text_workspace::attach_root(&mut store, space, &source).unwrap();
    let cancel = Cancellation::default();
    let content = (0..220)
        .map(|line| format!("Evidence line {line:03} with a saved position.\n"))
        .collect::<String>();
    let selected = 37;
    for row in 0..65 {
        let relative = PathBuf::from(format!("document-{row:02}.txt"));
        let text = if row == selected {
            &content
        } else {
            "Other source\n"
        };
        fs::write(source.join(&relative), text).unwrap();
        text_workspace::register_text(&mut store, space, &source, &relative, &cancel).unwrap();
    }

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.NarrowKnowledgeAcceptance")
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
    let navigation = named("jwm-knowledge-navigation");
    let document_pane = named("jwm-knowledge-document-pane");
    let reader_pane = named("jwm-knowledge-reader-pane");
    let list: gtk::ListBox = named("jwm-knowledge-documents").downcast().unwrap();
    let reader: gtk::TextView = named("jwm-knowledge-reader").downcast().unwrap();
    let collected: gtk::ToggleButton = named("jwm-knowledge-mode-collected").downcast().unwrap();
    let switch: gtk::Button = named("jwm-knowledge-switch-pane").downcast().unwrap();
    let list_scroll = list
        .ancestor(gtk::ScrolledWindow::static_type())
        .and_downcast::<gtk::ScrolledWindow>()
        .unwrap()
        .vadjustment();
    let reader_scroll = reader
        .ancestor(gtk::ScrolledWindow::static_type())
        .and_downcast::<gtk::ScrolledWindow>()
        .unwrap()
        .vadjustment();
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    until(
        || collected.is_mapped() && collected.is_sensitive(),
        "the source browser is ready",
    );
    collected.set_active(true);

    window.set_default_size(660, 680);
    // Source browsing is the documented default and previews the first
    // file. In compact mode it must keep the list open and offer reading.
    until(
        || {
            window.width() < 800
                && document_pane.is_mapped()
                && navigation.is_mapped()
                && !reader_pane.is_mapped()
                && switch.is_visible()
                && list.selected_row().is_none()
        },
        "compact source browsing offers its first preview without hiding the list",
    );
    let collected: gtk::ToggleButton = named("jwm-knowledge-mode-collected").downcast().unwrap();
    collected.set_active(true);
    let last_compact = std::cell::Cell::new(None);
    let viewport = document_pane
        .ancestor(gtk::ScrolledWindow::static_type())
        .and_downcast::<gtk::ScrolledWindow>();
    let pages = document_pane
        .ancestor(gtk::Stack::static_type())
        .and_downcast::<gtk::Stack>();
    until(
        || {
            let state = (
                window.width(),
                viewport.as_ref().map(|view| view.hadjustment().page_size()),
                document_pane.is_mapped(),
                navigation.is_mapped(),
                reader_pane.is_mapped(),
                switch.is_visible(),
                list.selected_row().is_some(),
                pages.as_ref().and_then(gtk::Stack::visible_child_name),
            );
            let (width, page_size, list_mapped, nav_mapped, reader_mapped, switch_visible, selected, page) = &state;
            if last_compact.replace(Some(state.clone())) != Some(state.clone()) {
                eprintln!(
                    "knowledge_compact_window width={width} viewport_page={page_size:?} \
                     list_mapped={list_mapped} nav_mapped={nav_mapped} \
                     reader_mapped={reader_mapped} switch_visible={switch_visible} selected={selected} page={page:?}"
                );
            }
            *width < 800 && *list_mapped && *nav_mapped && !*reader_mapped && !*switch_visible
        },
        "unselected compact collected mode displays only its list",
    );
    window.set_default_size(1120, 680);
    until(
        || {
            window.width() >= 1000
                && list.row_at_index(64).is_some()
                && navigation.is_mapped()
                && document_pane.is_mapped()
                && reader_pane.is_mapped()
        },
        "wide window displays all Knowledge panes",
    );
    assert!(!switch.is_visible());
    gtk::prelude::WidgetExt::activate_action(&window, "win.command-palette", None).unwrap();
    let palette = app
        .windows()
        .into_iter()
        .find(|window| window.widget_name() == "jwm-files-command-palette")
        .unwrap();
    let entries: gtk::ListBox = find(palette.upcast_ref(), &|widget: &gtk::Widget| {
        widget.widget_name() == "jwm-files-palette-list"
    })
    .and_downcast()
    .unwrap();
    let expected = store.documents(space, None).unwrap();
    assert_eq!(expected.len(), 65);
    for (index, doc) in expected.iter().take(64).enumerate() {
        let row = entries.row_at_index(index as i32).unwrap();
        let path = jwm_file_core::display_native_name(doc.path.as_os_str());
        assert!(
            find(row.upcast_ref(), &|widget: &gtk::Widget| {
                widget
                    .downcast_ref::<gtk::Label>()
                    .is_some_and(|label| label.text().as_str() == path)
            })
            .is_some()
        );
    }
    let first_command = entries.row_at_index(64).unwrap();
    assert!(
        find(first_command.upcast_ref(), &|widget: &gtk::Widget| {
            widget
                .downcast_ref::<gtk::Label>()
                .is_some_and(|label| label.text().as_str().starts_with("打开资料："))
        })
        .is_none()
    );
    println!("KNOWLEDGE_QUICK_OPEN ordered=64 catalog=65 unchanged=true");
    palette.close();
    let row = list.row_at_index(selected).unwrap();
    list.select_row(Some(&row));
    let buffer = reader.buffer();
    until(
        || {
            buffer.text(&buffer.start_iter(), &buffer.end_iter(), false) == content
                && reader_scroll.upper() > 900.0
                && list_scroll.upper() > 800.0
        },
        "document and both scrollable panes are ready",
    );
    buffer.select_range(&buffer.iter_at_offset(1400), &buffer.iter_at_offset(1420));
    list_scroll.set_value(520.0);
    reader_scroll.set_value(840.0);
    let list_position = list_scroll.value();
    assert!(list_position > 400.0);

    window.set_default_size(660, 680);
    until(
        || {
            window.width() < 800
                && switch.is_mapped()
                && switch.label().as_deref() == Some("返回资料列表")
                && reader_pane.is_mapped()
                && !document_pane.is_mapped()
                && !navigation.is_mapped()
        },
        "real narrow window keeps the selected reader in view",
    );
    assert_eq!(list.selected_row().as_ref(), Some(&row));
    reader_scroll.set_value(1120.0);
    let reader_position = reader_scroll.value();
    assert!(reader_position > 1000.0);

    switch.emit_clicked();
    until(
        || {
            document_pane.is_mapped()
                && navigation.is_mapped()
                && !reader_pane.is_mapped()
                && document_pane.allocated_width() > 260
        },
        "back shows the existing list and navigation",
    );
    assert_eq!(switch.label().as_deref(), Some("阅读资料"));
    assert_eq!(list.selected_row().as_ref(), Some(&row));
    assert!(
        (list_scroll.value() - list_position).abs() <= 1.0,
        "list moved from {list_position} to {}",
        list_scroll.value()
    );
    switch.emit_clicked();
    until(
        || {
            reader_pane.is_mapped()
                && !document_pane.is_mapped()
                && reader_pane.allocated_width() > 480
                && (reader_scroll.value() - reader_position).abs() <= 1.0
        },
        "reader fills the compact area and restores its scroll offset",
    );
    assert!(
        (reader_scroll.value() - reader_position).abs() <= 1.0,
        "reader moved from {reader_position} to {}",
        reader_scroll.value()
    );
    let (start, end) = buffer.selection_bounds().unwrap();
    assert_eq!((start.offset(), end.offset()), (1400, 1420));

    window.set_default_size(1120, 680);
    until(
        || {
            window.width() >= 1000
                && reader_pane.is_mapped()
                && document_pane.is_mapped()
                && navigation.is_mapped()
                && navigation.allocated_width() > 100
                && document_pane.allocated_width() > 160
                && reader_pane.allocated_width() > 300
                && !switch.is_visible()
        },
        "resizing wide restores both sides",
    );
    assert_eq!(list.selected_row().as_ref(), Some(&row));
    let (start, end) = buffer.selection_bounds().unwrap();
    assert_eq!((start.offset(), end.offset()), (1400, 1420));
    window.destroy();
}
