use super::*;
#[path = "layout_tests.rs"]
mod layout_tests;
#[path = "organize_tests.rs"]
mod organize_tests;
use std::{
    fs,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[test]
fn reading_stats_and_doc_icons_handle_cjk_latin_and_extensions() {
    assert_eq!(format_reading_stats("   \n\t  "), "");
    assert_eq!(
        format_reading_stats("知识库升级 SOTA UI"),
        "7 字词 · 约 1 分钟"
    );
    let long_cjk = "测".repeat(800);
    assert_eq!(format_reading_stats(&long_cjk), "800 字词 · 约 3 分钟");
    let long_en = "word ".repeat(440);
    assert_eq!(format_reading_stats(&long_en), "440 字词 · 约 2 分钟");

    assert_eq!(
        doc_icon_and_class(Path::new("/docs/note.md")).1,
        Some("jwm-knowledge-file-icon-md")
    );
    assert_eq!(
        doc_icon_and_class(Path::new("/docs/paper.PDF")).1,
        Some("jwm-knowledge-file-icon-pdf")
    );
    assert_eq!(
        doc_icon_and_class(Path::new("/src/main.rs")).1,
        Some("jwm-knowledge-file-icon-code")
    );
    assert_eq!(
        doc_icon_and_class(Path::new("/assets/diagram.png")).1,
        Some("jwm-knowledge-file-icon-image")
    );
    assert_eq!(
        doc_icon_and_class(Path::new("/media/talk.mp4")).1,
        Some("jwm-knowledge-file-icon-media")
    );
    assert_eq!(doc_icon_and_class(Path::new("/docs/plain.txt")).1, None);
}

#[test]
#[ignore = "requires an isolated native display, XDG profile, and default browser handler"]
fn native_web_links_save_in_current_space_and_open_only_on_request() {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    let config = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap());
    assert!(data.starts_with(std::env::temp_dir()));
    assert!(config.starts_with(std::env::temp_dir()));
    let fixture = data.join(format!("jwm-web-link-acceptance-{}", std::process::id()));
    let applications = data.join("applications");
    fs::create_dir_all(&fixture).unwrap();
    fs::create_dir_all(&applications).unwrap();
    fs::create_dir_all(&config).unwrap();
    let recorder = fixture.join("record-browser-url");
    let launched = fixture.join("browser-requests");
    fs::write(
        &recorder,
        "#!/bin/sh\noutput=$1\nshift\nprintf '%s\\n' \"$@\" >> \"$output\"\n",
    )
    .unwrap();
    fs::write(
        applications.join("jwm-test-web-browser.desktop"),
        format!("[Desktop Entry]\nType=Application\nName=Test Browser\nExec=/bin/sh \"{}\" \"{}\" %u\nMimeType=x-scheme-handler/http;x-scheme-handler/https;\n", recorder.display(), launched.display()),
    )
    .unwrap();
    fs::write(
        config.join("mimeapps.list"),
        "[Default Applications]\nx-scheme-handler/http=jwm-test-web-browser.desktop\nx-scheme-handler/https=jwm-test-web-browser.desktop\n",
    )
    .unwrap();

    gtk::init().unwrap();
    let store = Store::from_environment().unwrap();
    let research = store.create_space("A Link research").unwrap();
    let development = store.create_space("B Link development").unwrap();
    store
        .save_web_link(development, "https://private.example/", "Different space")
        .unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.WebLinksAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &fixture,
        &fixture,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    let button: gtk::Button = find(window.upcast_ref(), &|widget: &gtk::Button| {
        widget.widget_name() == "jwm-knowledge-web-links"
    })
    .unwrap();
    let spaces: gtk::ComboBoxText = find(window.upcast_ref(), &|widget: &gtk::ComboBoxText| {
        widget.widget_name() == "jwm-knowledge-spaces"
    })
    .unwrap();
    let open_dialog = || {
        until(
            || button.is_mapped() && button.is_sensitive(),
            "web links enabled",
        );
        button.emit_clicked();
        gtk::Window::list_toplevels()
            .into_iter()
            .find(|window| {
                window.widget_name() == "jwm-knowledge-web-links-dialog" && window.is_visible()
            })
            .unwrap()
            .downcast::<gtk::Dialog>()
            .unwrap()
    };
    let dialog = open_dialog();
    let named = |name| {
        find(dialog.upcast_ref(), &|widget: &gtk::Widget| {
            widget.widget_name() == name
        })
        .unwrap()
    };
    let url = named("jwm-knowledge-web-link-url")
        .downcast::<gtk::Entry>()
        .unwrap();
    let description = named("jwm-knowledge-web-link-description")
        .downcast::<gtk::Entry>()
        .unwrap();
    let status = named("jwm-knowledge-web-link-status")
        .downcast::<gtk::Label>()
        .unwrap();
    let list = named("jwm-knowledge-web-link-list")
        .downcast::<gtk::ListBox>()
        .unwrap();
    let save = named("jwm-knowledge-web-link-save")
        .downcast::<gtk::Button>()
        .unwrap();
    let open = named("jwm-knowledge-web-link-open")
        .downcast::<gtk::Button>()
        .unwrap();
    until(
        || status.text() == "此空间暂无网页链接。",
        "current space starts with an empty list",
    );
    url.set_text("https://name:password@example.test/");
    save.emit_clicked();
    until(
        || status.text().contains("credentials"),
        "userinfo is rejected in the dialog",
    );
    assert!(store.web_links(research).unwrap().is_empty());
    assert!(!launched.exists());

    let canonical = "https://example.test/guide?what=phase-one#reading";
    url.set_text("HTTPS://EXAMPLE.TEST:443/guide?what=phase-one#reading");
    description.set_text("采集记录");
    save.emit_clicked();
    until(
        || status.text() == "网页链接已保存。",
        "URL and description saved",
    );
    let saved = store.web_links(research).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].url(), canonical);
    assert_eq!(saved[0].description, "采集记录");
    let row = list.row_at_index(0).unwrap();
    assert!(
        find(row.upcast_ref(), &|label: &gtk::Label| label.text()
            == canonical)
        .is_some()
    );
    assert!(
        find(row.upcast_ref(), &|label: &gtk::Label| label.text()
            == "采集记录")
        .is_some()
    );
    assert!(list.row_at_index(1).is_none());
    assert!(!launched.exists(), "saving a URL must not start a browser");
    assert!(open.is_sensitive());
    open.emit_clicked();
    until(
        || fs::read_to_string(&launched).is_ok_and(|text| text == format!("{canonical}\n")),
        "default browser receives the exact URL",
    );
    dialog.destroy();

    spaces.set_active(Some(1));
    let dialog = open_dialog();
    let list: gtk::ListBox = find(dialog.upcast_ref(), &|widget: &gtk::ListBox| {
        widget.widget_name() == "jwm-knowledge-web-link-list"
    })
    .unwrap();
    until(
        || list.row_at_index(0).is_some(),
        "other space's own URL appears",
    );
    assert!(
        find(list.upcast_ref(), &|label: &gtk::Label| label.text()
            == "https://private.example/")
        .is_some()
    );
    assert!(
        find(list.upcast_ref(), &|label: &gtk::Label| label.text()
            == canonical)
        .is_none()
    );
    assert_eq!(
        fs::read_to_string(&launched).unwrap(),
        format!("{canonical}\n")
    );
    dialog.destroy();
    window.destroy();
}

pub(super) fn find<T: IsA<gtk::Widget> + Clone + 'static>(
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

/// Drive GTK's local save dialog in a private test process. Wait for the
/// initial folder to settle before choosing the isolated destination.
pub(super) fn save_dialog(
    parent: &gtk::Window,
    suggested: &str,
    destination: &Path,
) -> gtk::FileChooserDialog {
    assert!(destination.starts_with(std::env::temp_dir()));
    assert!(!destination.exists());
    gtk::Settings::default()
        .unwrap()
        .set_gtk_recent_files_enabled(false);
    let dialog = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|window| window.downcast::<gtk::FileChooserDialog>().ok())
            .find(|dialog| {
                dialog.is_mapped()
                    && dialog.transient_for().as_ref() == Some(parent)
                    && dialog.current_folder().is_some()
            })
    };
    until(|| dialog().is_some(), "mapped export dialog");
    let dialog = dialog().unwrap();
    assert_eq!(dialog.current_name().as_deref(), Some(suggested));
    let folder = destination.parent().unwrap();
    dialog
        .set_current_folder(Some(&gio::File::for_path(folder)))
        .unwrap();
    dialog.set_current_name(destination.file_name().unwrap().to_str().unwrap());
    until(
        || {
            dialog
                .current_folder()
                .and_then(|file| file.path())
                .as_deref()
                == Some(folder)
                && dialog.file().and_then(|file| file.path()).as_deref() == Some(destination)
        },
        "exact export destination",
    );
    dialog
}

/// Drive the real application loop until the last window and any confirmed
/// write both finish. A leaked hold must fail the test instead of hanging.
pub(super) fn run_confirmed_export(app: &gtk::Application, chooser: gtk::FileChooserDialog) {
    let timed_out = Rc::new(Cell::new(false));
    let limit = glib::timeout_add_local_once(Duration::from_secs(15), {
        let timed_out = timed_out.clone();
        let app = app.clone();
        move || {
            timed_out.set(true);
            app.quit();
        }
    });
    app.connect_activate(|_| {});
    glib::idle_add_local_once(move || chooser.response(gtk::ResponseType::Accept));
    assert_eq!(app.run_with_args(&["jwm-files"]), glib::ExitCode::SUCCESS);
    assert!(!timed_out.get(), "export did not release the application");
    limit.remove();
}

#[test]
#[ignore = "requires an isolated native display and XDG data directory"]
fn native_markdown_reader_navigates_headings_and_finds_original_text() {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG_DATA_HOME"));
    assert!(data.starts_with(std::env::temp_dir()));
    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", false);

    let source = data.join(format!("jwm-outline-{}", std::process::id()));
    fs::create_dir_all(&source).unwrap();
    let text = concat!(
        "---\nmeta: true\n---\n\n",
        "# 目标 **概要**\n\n",
        "早期证据\n\n",
        "```rust\n# 字面标题\nlet value = 42;\n```\n\n",
        "## 核验 `路径`\n\n",
        "随后证据\n",
    );
    let plain = "Earlier checkpoint. Later checkpoint.\n";
    fs::write(source.join("a-evidence.md"), text).unwrap();
    fs::write(source.join("b-control.txt"), plain).unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Outline and literal search").unwrap();
    text_workspace::attach_root(&mut store, space, &source).unwrap();
    let cancel = Cancellation::default();
    for relative in ["a-evidence.md", "b-control.txt"] {
        text_workspace::register_text(&mut store, space, &source, Path::new(relative), &cancel)
            .unwrap();
    }
    drop(store);

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.MarkdownOutlineAcceptance")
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
    let named = |name| find(widget, &|widget: &gtk::Widget| widget.widget_name() == name).unwrap();
    let documents: gtk::ListBox = named("jwm-knowledge-documents").downcast().unwrap();
    let reader: gtk::TextView = named("jwm-knowledge-reader").downcast().unwrap();
    let menu: gtk::MenuButton = named("jwm-knowledge-text-outline").downcast().unwrap();
    let query: gtk::Entry = named("jwm-knowledge-text-find").downcast().unwrap();
    let previous: gtk::Button = named("jwm-knowledge-text-previous").downcast().unwrap();
    let capture: gtk::Button = named("jwm-knowledge-capture").downcast().unwrap();
    let result: gtk::Label = named("jwm-knowledge-text-find-status").downcast().unwrap();
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    until(
        || documents.row_at_index(1).is_some(),
        "collected Markdown and TXT are visible",
    );
    documents.select_row(documents.row_at_index(0).as_ref());
    until(|| menu.is_mapped(), "the Markdown outline is installed");
    let headings = find(
        menu.popover().unwrap().upcast_ref(),
        &|list: &gtk::ListBox| list.widget_name() == "jwm-knowledge-text-headings",
    )
    .unwrap();
    let labels = [0, 1].map(|index| {
        headings
            .row_at_index(index)
            .unwrap()
            .child()
            .and_downcast::<gtk::Label>()
            .unwrap()
            .text()
            .to_string()
    });
    assert_eq!(labels, ["目标 概要", "核验 路径"]);
    assert!(headings.row_at_index(2).is_none());
    assert!(!reader.is_monospace());

    let buffer = reader.buffer();
    let code = buffer
        .tag_table()
        .lookup("jwm-knowledge-markdown-code")
        .unwrap();
    let offset = |source: &str| text[..text.find(source).unwrap()].chars().count() as i32;
    assert!(buffer.iter_at_offset(offset("let value")).has_tag(&code));
    assert!(!buffer.iter_at_offset(offset("随后证据")).has_tag(&code));
    let raw = || {
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .to_string()
    };
    assert_eq!(raw(), text);

    menu.popup();
    let second = headings.row_at_index(1).unwrap();
    headings.emit_by_name::<()>("row-activated", &[&second]);
    assert_eq!(
        buffer.iter_at_mark(&buffer.get_insert()).offset(),
        offset("## 核验")
    );
    query.set_text("证据");
    query.emit_activate();
    let selected_offset = || {
        buffer.selection_bounds().map(|(start, end)| {
            assert_eq!(buffer.text(&start, &end, false), "证据");
            start.offset()
        })
    };
    assert_eq!(selected_offset(), Some(offset("随后证据") + 2));
    query.emit_activate();
    assert_eq!(selected_offset(), Some(offset("早期证据") + 2));
    previous.emit_clicked();
    assert_eq!(selected_offset(), Some(offset("随后证据") + 2));
    assert!(capture.is_sensitive());
    query.set_text("缺失关键词");
    query.emit_activate();
    assert_eq!(result.text(), "未找到匹配");
    assert_eq!(raw(), text);

    documents.select_row(documents.row_at_index(1).as_ref());
    until(
        || raw() == plain && query.is_mapped(),
        "plain text reader is available",
    );
    assert!(reader.is_monospace());
    assert!(!menu.is_visible());
    assert!(query.text().is_empty());
    query.set_text("CHECKPOINT");
    query.emit_activate();
    let (start, end) = buffer.selection_bounds().unwrap();
    assert_eq!(buffer.text(&start, &end, false), "checkpoint");
    window.destroy();
    fs::remove_dir_all(&source).unwrap();
}

#[test]
#[ignore = "requires an isolated native display and XDG data directory"]
fn native_image_knowledge_captures_oriented_region_and_reopens_a_citation() {
    use jwm_knowledge::{image_anchors::ImageSelection, markdown};
    use std::os::unix::fs::MetadataExt;

    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    assert!(data.starts_with(std::env::temp_dir()));
    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", false);

    let fixture = data.join(format!("jwm-image-acceptance-{}", std::process::id()));
    let source = fixture.join("source");
    fs::create_dir_all(&source).unwrap();
    let image = source.join("Microscope.jpg");
    fs::write(
        &image,
        include_bytes!("../../../jwm_content_image/tests/fixtures/preview-oriented-quadrants.jpg"),
    )
    .unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Image evidence").unwrap();
    text_workspace::attach_root(&mut store, space, &source).unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.ImageAnchorAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let copy_buffer = crate::copy_ui::CopyBuffer::default();
    crate::open_window(&app, &source, &source, &[], &copy_buffer);
    let window = app.active_window().unwrap();
    let widget = window.upcast_ref::<gtk::Widget>();
    let named = |name| find(widget, &|widget: &gtk::Widget| widget.widget_name() == name).unwrap();
    let file_selection = find(widget, &|list: &gtk::ListView| {
        list.model()
            .and_downcast::<gtk::MultiSelection>()
            .is_some_and(|selection| {
                selection
                    .model()
                    .and_downcast::<crate::row_model::FileRowModel>()
                    .is_some()
            })
    })
    .unwrap()
    .model()
    .and_downcast::<gtk::MultiSelection>()
    .unwrap();
    let title = crate::browser_title(source.as_os_str());
    until(
        || file_selection.n_items() == 1 && window.title().as_deref() == Some(title.as_str()),
        "selected image listed in Files",
    );
    assert!(file_selection.select_item(0, true));
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge-add-file", None).unwrap();
    let add: gtk::Button = named("jwm-knowledge-add").downcast().unwrap();
    until(
        || add.is_mapped() && add.is_sensitive(),
        "image can be collected",
    );
    add.emit_clicked();
    let picture: gtk::Picture = named("jwm-knowledge-image-picture").downcast().unwrap();
    let overlay: gtk::DrawingArea = named("jwm-knowledge-image-overlay").downcast().unwrap();
    let image_scroll: gtk::ScrolledWindow = named("jwm-knowledge-image-scroll").downcast().unwrap();
    let zoom_in: gtk::Button = named("jwm-knowledge-image-zoom-in").downcast().unwrap();
    let zoom_out: gtk::Button = named("jwm-knowledge-image-zoom-out").downcast().unwrap();
    let zoom_fit: gtk::Button = named("jwm-knowledge-image-zoom-fit").downcast().unwrap();
    let save: gtk::Button = named("jwm-knowledge-capture").downcast().unwrap();
    until(
        || picture.paintable().is_some() && overlay.is_mapped() && overlay.height() >= 64,
        "EXIF-oriented image painted in the reader",
    );
    let texture = picture
        .paintable()
        .unwrap()
        .downcast::<gtk::gdk::Texture>()
        .unwrap();
    assert_eq!((texture.width(), texture.height()), (32, 64));

    let controllers = overlay.observe_controllers();
    let drag = (0..controllers.n_items())
        .find_map(|index| controllers.item(index).and_downcast::<gtk::GestureDrag>())
        .unwrap();
    let vertical = image_scroll.vadjustment();
    let fit_height = overlay.height();
    assert!(!zoom_out.is_sensitive() && !zoom_fit.is_sensitive());
    assert_eq!(vertical.value(), 0.0);
    let select_region = |row: f64| {
        let width = f64::from(overlay.width());
        let height = f64::from(overlay.height());
        let scale = (width / 32.0).min(height / 64.0);
        let left = (width - 32.0 * scale) / 2.0;
        let top = (height - 64.0 * scale) / 2.0;
        let x = left + 4.25 * scale;
        let y = top + row * scale;
        let dx = 7.5 * scale;
        let dy = 7.5 * scale;
        assert!(y >= vertical.value() && y + dy <= vertical.value() + vertical.page_size());
        drag.emit_by_name::<()>("drag-begin", &[&x, &y]);
        drag.emit_by_name::<()>("drag-update", &[&dx, &dy]);
        drag.emit_by_name::<()>("drag-end", &[&dx, &dy]);
    };
    select_region(8.25);
    until(|| save.is_sensitive(), "a region can be saved");

    zoom_in.emit_clicked();
    zoom_in.emit_clicked();
    until(
        || overlay.height() > fit_height && vertical.upper() > vertical.page_size(),
        "zoom enlarges the actual canvas and makes it scrollable",
    );
    assert!(zoom_out.is_sensitive() && zoom_fit.is_sensitive());
    assert!(
        save.is_sensitive(),
        "zoom preserves the already selected region"
    );
    vertical.set_value((vertical.upper() - vertical.page_size()) / 2.0);
    assert!(vertical.value() > 0.0);
    select_region(24.25);
    assert!(save.is_sensitive());

    let enlarged_height = overlay.height();
    zoom_out.emit_clicked();
    until(
        || overlay.height() < enlarged_height,
        "zoom out reduces the enlarged canvas",
    );
    assert!(overlay.height() > fit_height);
    zoom_fit.emit_clicked();
    until(
        || {
            vertical.value() == 0.0
                && (vertical.upper() - vertical.page_size()).abs() <= 1.0
                && (f64::from(overlay.height()) - vertical.page_size()).abs() <= 1.0
        },
        "Fit restores a viewport-sized canvas and scroll position",
    );
    assert!(
        save.is_sensitive(),
        "Fit preserves the region selected while zoomed"
    );
    assert!(!zoom_out.is_sensitive() && !zoom_fit.is_sensitive());

    let comment = find(widget, &|entry: &gtk::Entry| {
        entry.placeholder_text().as_deref() == Some("摘录评论（可选）")
    })
    .unwrap();
    comment.set_text("Calibration mark");
    save.emit_clicked();
    let excerpts: gtk::ListBox = named("jwm-knowledge-excerpts").downcast().unwrap();
    until(
        || excerpts.row_at_index(0).is_some(),
        "saved image excerpt listed",
    );
    let document = &store.documents(space, None).unwrap()[0].id;
    let records = store.image_excerpts(space, document).unwrap();
    let [excerpt] = records.as_slice() else {
        panic!("expected one image excerpt")
    };
    let ImageSelection::Region(region) = excerpt.anchor.selection() else {
        panic!("expected an image region")
    };
    assert_eq!(region.bounds(), (4, 24, 12, 32));
    assert_eq!(excerpt.anchor.frame().dimensions(), (32, 64));
    assert_eq!(excerpt.comment, "Calibration mark");

    excerpts.select_row(excerpts.row_at_index(0).as_ref());
    let rich: gtk::Button = named("jwm-knowledge-copy-excerpt-source")
        .downcast()
        .unwrap();
    let plain: gtk::Button = named("jwm-knowledge-copy-excerpt-text").downcast().unwrap();
    assert!(!plain.is_sensitive());
    until(|| rich.is_sensitive(), "image citation can be copied");
    let clipboard = window.clipboard();
    clipboard.set_text("");
    rich.emit_clicked();
    until(|| rich.is_sensitive(), "image citation copied");
    let copied = Rc::new(RefCell::new(None));
    let callback = copied.clone();
    clipboard.read_text_async(None::<&gio::Cancellable>, move |result| {
        callback.replace(result.unwrap().map(|value| value.to_string()));
    });
    until(|| copied.borrow().is_some(), "native clipboard readback");
    let citation = copied.take().unwrap();
    assert!(citation.contains("Calibration mark"));
    assert!(citation.contains("Microscope.jpg"));
    assert!(citation.contains(&markdown::excerpt_reference(&excerpt.id).unwrap()));

    let open_citation = || {
        let existing = app.windows();
        crate::open_window_for_anchor(&app, &source, &[], &copy_buffer, excerpt.id.clone());
        let linked = app
            .windows()
            .into_iter()
            .find(|window| !existing.contains(window))
            .unwrap();
        let picture = find(linked.upcast_ref(), &|picture: &gtk::Picture| {
            picture.widget_name() == "jwm-knowledge-image-picture"
        })
        .unwrap();
        let status = find(linked.upcast_ref(), &|label: &gtk::Label| {
            label.widget_name() == "jwm-knowledge-status"
        })
        .unwrap();
        (linked, picture, status)
    };
    let (linked, reopened, status) = open_citation();
    until(
        || {
            reopened.is_mapped()
                && reopened.paintable().is_some()
                && status.text() == "已定位图片摘录原文。"
        },
        "the citation reopens the verified image",
    );
    linked.destroy();
    window.destroy();

    // Use Files' actual Rename action so the written knowledge location is
    // part of the test, not a synthetic database rewrite.
    let original = fs::metadata(&image).unwrap();
    let captured = store.version(excerpt.version).unwrap().unwrap();
    crate::open_window(&app, &source, &source, &[], &copy_buffer);
    let rename_window = app.active_window().unwrap();
    let selection = find(rename_window.upcast_ref(), &|list: &gtk::ListView| {
        list.model()
            .and_downcast::<gtk::MultiSelection>()
            .is_some_and(|selection| {
                selection
                    .model()
                    .and_downcast::<crate::row_model::FileRowModel>()
                    .is_some()
            })
    })
    .unwrap()
    .model()
    .and_downcast::<gtk::MultiSelection>()
    .unwrap();
    let rows = selection
        .model()
        .and_downcast::<crate::row_model::FileRowModel>()
        .unwrap();
    let image_row = || {
        (0..rows.n_items()).find(|&row| {
            rows.native_name_at(row).as_deref() == Some(std::ffi::OsStr::new("Microscope.jpg"))
        })
    };
    let directory_status = find(rename_window.upcast_ref(), &|label: &gtk::Label| {
        label.widget_name() == "jwm-files-directory-status"
    })
    .unwrap();
    until(
        || image_row().is_some() && directory_status.text() != "正在读取目录…",
        "the original picture row loaded",
    );
    assert!(selection.select_item(image_row().unwrap(), true));
    gtk::prelude::WidgetExt::activate_action(&rename_window, "win.rename", None).unwrap();
    let rename_dialog = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|window| window.downcast::<gtk::Dialog>().ok())
            .find(|dialog| {
                dialog.is_mapped() && dialog.title().as_deref() == Some("JWM Files · Rename")
            })
    };
    until(
        || rename_dialog().is_some(),
        "the picture Rename dialog mapped",
    );
    let dialog = rename_dialog().unwrap();
    find(dialog.upcast_ref(), &|_: &gtk::Entry| true)
        .unwrap()
        .set_text("Renamed microscope.jpg");
    dialog.response(gtk::ResponseType::Accept);
    let renamed = source.join("Renamed microscope.jpg");
    until(
        || {
            store
                .locate_excerpt(&excerpt.id)
                .unwrap()
                .is_some_and(|entry| entry.path == renamed)
        },
        "Files committed the renamed picture location",
    );
    let renamed_meta = fs::metadata(&renamed).unwrap();
    assert!(!image.exists());
    assert_eq!(
        (renamed_meta.dev(), renamed_meta.ino()),
        (original.dev(), original.ino())
    );
    assert_eq!(store.version(excerpt.version).unwrap().unwrap(), captured);
    rename_window.destroy();

    let (linked, reopened, status) = open_citation();
    until(
        || {
            reopened.is_mapped()
                && reopened.paintable().is_some()
                && status.text() == "已定位图片摘录原文。"
        },
        "the original citation reopens the renamed picture",
    );
    let texture = reopened
        .paintable()
        .unwrap()
        .downcast::<gtk::gdk::Texture>()
        .unwrap();
    assert_eq!((texture.width(), texture.height()), (32, 64));
    let again = find(linked.upcast_ref(), &|button: &gtk::Button| {
        button.widget_name() == "jwm-knowledge-capture"
    })
    .unwrap();
    // Capturing without a new drag must persist exactly the restored region,
    // rather than merely reporting that the new picture is present.
    until(
        || again.is_sensitive(),
        "the exact reopened selection is active",
    );
    again.emit_clicked();
    until(
        || {
            status.text() == "图片摘录已保存。"
                && store.image_excerpts(space, document).unwrap().len() == 2
        },
        "the restored selection was captured",
    );
    let restored = store.image_excerpts(space, document).unwrap();
    let restored = restored.iter().find(|row| row.id != excerpt.id).unwrap();
    assert_eq!(restored.anchor, excerpt.anchor);
    assert_eq!(restored.version, excerpt.version);
    linked.destroy();

    let withdrawn = fixture.join("original-outside-root.jpg");
    fs::rename(&renamed, &withdrawn).unwrap();
    fs::copy(&withdrawn, &renamed).unwrap();
    assert_ne!(fs::metadata(&renamed).unwrap().ino(), original.ino());
    assert_eq!(fs::read(&withdrawn).unwrap(), fs::read(&renamed).unwrap());
    let (linked, reopened, status) = open_citation();
    until(
        || status.text() == "来源已被替换。",
        "the original citation refuses an identical file with a different inode",
    );
    assert!(reopened.paintable().is_none(), "replacement must not paint");
    assert_eq!(store.version(excerpt.version).unwrap().unwrap(), captured);
    assert_eq!(store.image_excerpts(space, document).unwrap().len(), 2);
    linked.destroy();
    fs::remove_dir_all(&fixture).unwrap();
}

#[test]
#[ignore = "requires Poppler, qpdf, an isolated native display and XDG data directory"]
fn native_anchor_window_reopens_exact_text_and_pdf_without_fallback() {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    fn named<T: IsA<gtk::Widget> + Clone + 'static>(window: &gtk::Window, name: &str) -> T {
        find(window.upcast_ref(), &|widget: &T| {
            widget.widget_name() == name
        })
        .unwrap()
    }

    fn text(reader: &gtk::TextView) -> String {
        let buffer = reader.buffer();
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .to_string()
    }

    fn highlighted(reader: &gtk::TextView, text: &str, offset: usize, quote: &str) {
        let start = text[..offset].chars().count() as i32;
        let buffer = reader.buffer();
        let tag = buffer.tag_table().lookup(QUOTE_TAG).unwrap();
        assert!(buffer.iter_at_offset(start).starts_tag(Some(&tag)));
        assert!(
            buffer
                .iter_at_offset(start + quote.chars().count() as i32)
                .ends_tag(Some(&tag))
        );
    }

    let isolated = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap();
    assert!(
        isolated.starts_with(std::env::temp_dir()),
        "run with a private temporary XDG_DATA_HOME"
    );
    gtk::init().unwrap();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&isolated)
        .unwrap();
    let fixture = isolated.join(format!("jwm-anchor-acceptance-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&fixture).unwrap();
    let source = fixture.join("source");
    fs::create_dir(&source).unwrap();
    let mut store = Store::from_environment().unwrap();
    store.create_space("A Default space").unwrap();
    let owner = store.create_space("B Anchor owner").unwrap();
    text_workspace::attach_root(&mut store, owner, &source).unwrap();
    let cancel = Cancellation::default();
    let body = "第一次证据。\n这是不同的上下文。\n第二次证据。\n";
    let quote = "证据";
    let mut text_path = source.join("source.txt");
    fs::write(&text_path, body).unwrap();
    let target =
        text_workspace::register_text(&mut store, owner, &source, Path::new("source.txt"), &cancel)
            .unwrap();
    let text_offset = body.rfind(quote).unwrap();
    for (id, offset, comment) in [
        (
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            body.find(quote).unwrap(),
            "first occurrence",
        ),
        (
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            text_offset,
            "linked occurrence",
        ),
    ] {
        text_workspace::capture_selection(
            &mut store,
            owner,
            &target,
            CaptureSelection {
                request_id: id,
                range: offset..offset + quote.len(),
                comment,
                markdown_hint: None,
            },
        )
        .unwrap();
    }
    let pdf_path = source.join("paper.pdf");
    fs::write(
        &pdf_path,
        include_bytes!("../../../jwm_pdf/tests/fixtures/labeled.pdf"),
    )
    .unwrap();
    let metadata = fs::metadata(&pdf_path).unwrap();
    let pdf = pdf_workspace::register_expected_pdf(
        &mut store,
        owner,
        &source,
        Path::new("paper.pdf"),
        FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        },
        None,
        &cancel,
    )
    .unwrap();
    let page = pdf_workspace::read_page(&mut store, &pdf, 2, 360, &cancel).unwrap();
    let pdf_quote = "Rotated evidence";
    assert_eq!(page.text(), pdf_quote);
    assert_eq!(page.display_label(), Some("ii"));
    let pdf_excerpt = pdf_workspace::capture_selection(
        &mut store,
        owner,
        &page,
        pdf_workspace::PdfSelection {
            request_id: "cccccccccccccccccccccccccccccccc",
            range: 0..pdf_quote.len(),
            comment: "linked PDF page",
        },
    )
    .unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.AnchorWindowAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let copy_buffer = crate::copy_ui::CopyBuffer::default();
    crate::open_window(&app, &fixture, &fixture, &[], &copy_buffer);
    let files = app.active_window().unwrap();
    let open = |id: &str| {
        let existing = app.windows();
        let uri = jwm_markdown::references::excerpt_uri(id).unwrap();
        crate::launch_directory(&fixture, ["--open-anchor".into(), uri.into()])
            .unwrap()
            .open(&app, &fixture, &[], &copy_buffer);
        app.windows()
            .into_iter()
            .find(|window| !existing.contains(window))
            .expect("anchor request opened a dedicated window")
    };

    let linked = open("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    let panel: gtk::Box = named(&linked, "jwm-files-knowledge");
    let spaces: gtk::ComboBoxText = named(&linked, "jwm-knowledge-spaces");
    let documents: gtk::ListBox = named(&linked, "jwm-knowledge-documents");
    let excerpts: gtk::ListBox = named(&linked, "jwm-knowledge-excerpts");
    let reader: gtk::TextView = named(&linked, "jwm-knowledge-reader");
    let status: gtk::Label = named(&linked, "jwm-knowledge-status");
    until(
        || panel.is_mapped() && status.text() == "已定位摘录原文。",
        "the referenced text excerpt resolved",
    );
    assert_eq!(spaces.active_text().as_deref(), Some("B Anchor owner"));
    assert_eq!(documents.selected_row().unwrap().index(), 1);
    assert_eq!(excerpts.selected_row().unwrap().index(), 1);
    assert_eq!(text(&reader), body);
    highlighted(&reader, body, text_offset, quote);
    assert!(!named::<gtk::Box>(&files, "jwm-files-knowledge").is_mapped());
    linked.destroy();

    let (_, source_key) = store
        .document_binding(owner, target.document_id())
        .unwrap()
        .unwrap();
    if source_key.len() == 29
        && source_key[16] == 1
        && jwm_knowledge::local_source::root_identity(&source)
            .unwrap()
            .birth_time
            .is_some()
    {
        let renamed = source.join("renamed source.txt");
        fs::rename(&text_path, &renamed).unwrap();
        let linked = open("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let reader: gtk::TextView = named(&linked, "jwm-knowledge-reader");
        let status: gtk::Label = named(&linked, "jwm-knowledge-status");
        until(
            || reader.is_mapped() && status.text() == "已定位摘录原文。",
            "the same citation reopened the renamed text",
        );
        assert_eq!(text(&reader), body);
        highlighted(&reader, body, text_offset, quote);
        let current = store
            .locate_excerpt("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
            .unwrap()
            .unwrap();
        assert_eq!(current.path, renamed);
        assert_eq!(current.document, target.document_id());
        assert_eq!(
            store
                .version(target.version())
                .unwrap()
                .unwrap()
                .captured_path,
            text_path
        );
        linked.destroy();
        text_path = renamed;
    }

    let profile = fixture.join("operation-state");
    let rename_clipboard = crate::copy_ui::ClipboardState::with_operations(
        crate::copy_operations::Client::for_profile(&fixture, Some(profile)),
    );
    crate::open_window(&app, &source, &fixture, &[], &rename_clipboard);
    let rename_window = app.active_window().unwrap();
    let selection = find(rename_window.upcast_ref(), &|list: &gtk::ListView| {
        list.model()
            .and_downcast::<gtk::MultiSelection>()
            .and_then(|selection| selection.model())
            .is_some_and(|model| model.is::<crate::row_model::FileRowModel>())
    })
    .unwrap()
    .model()
    .and_downcast::<gtk::MultiSelection>()
    .unwrap();
    let rows = selection
        .model()
        .and_downcast::<crate::row_model::FileRowModel>()
        .unwrap();
    let directory_status: gtk::Label = named(&rename_window, "jwm-files-directory-status");
    let pdf_row = || {
        (0..rows.n_items()).find(|&row| {
            rows.native_name_at(row).as_deref() == Some(std::ffi::OsStr::new("paper.pdf"))
        })
    };
    until(
        || pdf_row().is_some() && directory_status.text() != "正在读取目录…",
        "the PDF row loaded",
    );
    assert!(selection.select_item(pdf_row().unwrap(), true));
    gtk::prelude::WidgetExt::activate_action(&rename_window, "win.rename", None).unwrap();
    let rename_dialog = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|window| window.downcast::<gtk::Dialog>().ok())
            .find(|dialog| {
                dialog.is_mapped() && dialog.title().as_deref() == Some("JWM Files · Rename")
            })
    };
    until(|| rename_dialog().is_some(), "the PDF Rename dialog mapped");
    let dialog = rename_dialog().unwrap();
    let name = find(dialog.upcast_ref(), &|_: &gtk::Entry| true).unwrap();
    name.set_text("renamed paper.pdf");
    dialog.response(gtk::ResponseType::Accept);
    let renamed_pdf = source.join("renamed paper.pdf");
    let captured = store.version(pdf_excerpt.version).unwrap().unwrap();
    until(
        || {
            store
                .locate_excerpt(&pdf_excerpt.id)
                .unwrap()
                .is_some_and(|target| target.path == renamed_pdf)
        },
        "Files committed the new PDF location before trying the citation",
    );
    assert!(!pdf_path.exists());
    assert_eq!(fs::metadata(&renamed_pdf).unwrap().ino(), metadata.ino());
    let relocated = store.locate_excerpt(&pdf_excerpt.id).unwrap().unwrap();
    assert_eq!(relocated.document, captured.document_id);
    assert_eq!(
        store.version(pdf_excerpt.version).unwrap().unwrap(),
        captured
    );
    rename_window.destroy();

    let linked = open(&pdf_excerpt.id);
    let status: gtk::Label = named(&linked, "jwm-knowledge-status");
    let page: gtk::Label = named(&linked, "jwm-knowledge-pdf-page");
    let reader: gtk::TextView = named(&linked, "jwm-knowledge-pdf-text");
    let picture: gtk::Picture = named(&linked, "jwm-knowledge-pdf-picture");
    until(
        || status.text() == "已定位 PDF 摘录原文。" && picture.paintable().is_some(),
        "the referenced PDF excerpt rendered",
    );
    assert_eq!(page.text(), "2 / 3 · 页标 ii");
    assert_eq!(text(&reader), pdf_quote);
    highlighted(&reader, pdf_quote, 0, pdf_quote);
    linked.destroy();

    let withdrawn_pdf = fixture.join("original-paper-outside-root.pdf");
    fs::rename(&renamed_pdf, &withdrawn_pdf).unwrap();
    fs::copy(&withdrawn_pdf, &renamed_pdf).unwrap();
    assert_ne!(fs::metadata(&renamed_pdf).unwrap().ino(), metadata.ino());
    assert_eq!(
        fs::read(&renamed_pdf).unwrap(),
        fs::read(&withdrawn_pdf).unwrap()
    );
    let linked = open(&pdf_excerpt.id);
    let status: gtk::Label = named(&linked, "jwm-knowledge-status");
    let picture: gtk::Picture = named(&linked, "jwm-knowledge-pdf-picture");
    let reader: gtk::TextView = named(&linked, "jwm-knowledge-pdf-text");
    until(
        || status.text() == "来源已被替换。",
        "the same citation refused an identical replacement PDF",
    );
    assert!(picture.paintable().is_none());
    assert!(text(&reader).is_empty());
    let retained = store.locate_excerpt(&pdf_excerpt.id).unwrap().unwrap();
    assert_eq!(retained.document, captured.document_id);
    linked.destroy();

    let linked = open("dddddddddddddddddddddddddddddddd");
    let status: gtk::Label = named(&linked, "jwm-knowledge-status");
    until(
        || status.text().contains("找不到此摘录"),
        "an unknown citation reports failure",
    );
    assert!(text(&named(&linked, "jwm-knowledge-reader")).is_empty());
    assert!(
        named::<gtk::ListBox>(&linked, "jwm-knowledge-documents")
            .selected_row()
            .is_none()
    );
    linked.destroy();

    fs::rename(&text_path, fixture.join("old-source.txt")).unwrap();
    fs::write(&text_path, body).unwrap();
    let linked = open("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    let status: gtk::Label = named(&linked, "jwm-knowledge-status");
    until(
        || status.text() == "来源已被替换。",
        "same-path replacement refused",
    );
    assert!(text(&named(&linked, "jwm-knowledge-reader")).is_empty());
    assert_eq!(
        named::<gtk::ListBox>(&linked, "jwm-knowledge-excerpts")
            .selected_row()
            .unwrap()
            .index(),
        1,
    );
    linked.destroy();
    files.destroy();
}

#[test]
#[ignore = "requires an isolated native display and XDG data directory"]
fn native_contextual_backlinks_verify_and_highlight_citing_note() {
    use jwm_knowledge::text_index::TextIndex;

    let isolated = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap();
    assert!(
        isolated.starts_with(std::env::temp_dir()),
        "run with a private temporary XDG_DATA_HOME"
    );
    gtk::init().unwrap();
    let fixture = isolated.join(format!("jwm-backlink-acceptance-{}", std::process::id()));
    let source = fixture.join("space");
    let other_source = fixture.join("other-space");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&other_source).unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("A Reference workspace").unwrap();
    let other_space = store.create_space("B Other workspace").unwrap();
    text_workspace::attach_root(&mut store, space, &source).unwrap();
    text_workspace::attach_root(&mut store, other_space, &other_source).unwrap();
    let cancel = Cancellation::default();
    let original = "已收藏的来源证据。\n";
    fs::write(source.join("a source.txt"), original).unwrap();
    let target = text_workspace::register_text(
        &mut store,
        space,
        &source,
        Path::new("a source.txt"),
        &cancel,
    )
    .unwrap();
    let excerpt = text_workspace::capture_selection(
        &mut store,
        space,
        &target,
        CaptureSelection {
            request_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            range: 0..original.trim_end().len(),
            comment: "",
            markdown_hint: None,
        },
    )
    .unwrap();
    fs::write(source.join("z other.txt"), "A different source.\n").unwrap();
    text_workspace::register_text(
        &mut store,
        space,
        &source,
        Path::new("z other.txt"),
        &cancel,
    )
    .unwrap();
    let reference = markdown::excerpt_reference(&excerpt.id).unwrap();
    let nearby = "方法和上下文。";
    let citing = source.join("analysis.md");
    let note = format!("# 研究笔记\n\n{nearby}\n{reference}\n结论。\n");
    fs::write(&citing, &note).unwrap();
    fs::write(
        other_source.join("outside.md"),
        format!("# Other space\n\n{reference}\n"),
    )
    .unwrap();
    let index = TextIndex::from_environment().unwrap();
    let root = store.roots(space).unwrap().remove(0);
    index.rebuild(&store, space, &root, &cancel).unwrap();
    let other_root = store.roots(other_space).unwrap().remove(0);
    index
        .rebuild(&store, other_space, &other_root, &cancel)
        .unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.ContextualBacklinkAcceptance")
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
    let documents: gtk::ListBox = named("jwm-knowledge-documents").downcast().unwrap();
    let spaces: gtk::ComboBoxText = named("jwm-knowledge-spaces").downcast().unwrap();
    let reader: gtk::TextView = named("jwm-knowledge-reader").downcast().unwrap();
    let open: gtk::Button = named("jwm-knowledge-backlinks-open").downcast().unwrap();
    let pane = named("jwm-knowledge-backlinks");
    let hits: gtk::ListBox = named("jwm-knowledge-backlinks-results").downcast().unwrap();
    let summary: gtk::Label = named("jwm-knowledge-backlinks-summary").downcast().unwrap();
    let detail: gtk::Label = named("jwm-knowledge-backlinks-location")
        .downcast()
        .unwrap();
    let context: gtk::TextView = named("jwm-knowledge-backlinks-context").downcast().unwrap();
    let read = |view: &gtk::TextView| {
        let buffer = view.buffer();
        buffer.text(&buffer.start_iter(), &buffer.end_iter(), false)
    };
    let activate_hit =
        || hits.emit_by_name::<()>("row-activated", &[&hits.row_at_index(0).unwrap()]);

    action("win.knowledge");
    until(
        || documents.row_at_index(1).is_some() && documents.is_sensitive(),
        "the space shows its two collected sources",
    );
    assert!(!open.is_mapped());
    documents.select_row(documents.row_at_index(0).as_ref());
    until(
        || open.is_mapped() && read(&reader) == original,
        "the target reader and its explicit backlinks action are ready",
    );
    assert!(!pane.is_mapped());
    open.emit_clicked();
    until(
        || hits.row_at_index(0).is_some(),
        "the authorized note cites the captured source",
    );
    assert!(hits.row_at_index(1).is_none());
    assert!(summary.text().contains("找到 1 条反向引用"));
    activate_hit();
    until(
        || context.is_mapped() && read(&context).contains(nearby),
        "opening the hit shows nearby text in the citing note",
    );
    let location = detail.text();
    assert!(location.contains("研究笔记"));
    assert!(location.contains(citing.to_str().unwrap()));
    assert!(location.contains("第 4 行"));
    let buffer = context.buffer();
    let tag = buffer.tag_table().lookup(QUOTE_TAG).unwrap();
    let mut start = buffer.start_iter();
    if !start.starts_tag(Some(&tag)) {
        assert!(start.forward_to_tag_toggle(Some(&tag)));
    }
    let mut end = start;
    end.forward_to_tag_toggle(Some(&tag));
    assert_eq!(buffer.text(&start, &end, false), reference);
    assert_eq!(read(&reader), original);
    assert_eq!(store.documents(space, None).unwrap().len(), 2);

    fs::rename(&citing, fixture.join("archived.md")).unwrap();
    fs::write(&citing, "# An unrelated replacement\n").unwrap();
    activate_hit();
    until(
        || detail.text().contains("引用已过期"),
        "an obsolete hit cannot open a replacement file",
    );
    assert!(!context.is_mapped());
    assert!(read(&context).is_empty());
    assert_eq!(read(&reader), original);
    index.rebuild(&store, space, &root, &cancel).unwrap();
    open.emit_clicked();
    until(
        || summary.text().contains("未找到反向引用"),
        "explicit refresh discards results from the old index",
    );
    assert!(hits.row_at_index(0).is_none());
    documents.select_row(documents.row_at_index(1).as_ref());
    until(
        || read(&reader) == "A different source.\n",
        "a new selected document keeps its own reader state",
    );
    assert!(!pane.is_mapped());
    open.emit_clicked();
    until(
        || pane.is_mapped(),
        "backlinks opened for the second source",
    );
    action("win.new-tab");
    until(
        || !pane.is_mapped(),
        "tab change clears the backlink surface",
    );
    action("win.previous-tab");
    until(
        || open.is_mapped() && read(&reader) == "A different source.\n",
        "original tab restores its reader",
    );
    assert!(!pane.is_mapped());
    open.emit_clicked();
    spaces.set_active(Some(1));
    until(
        || !pane.is_mapped() && !open.is_mapped() && documents.is_sensitive(),
        "a space change clears both backlink context and its target",
    );
    window.destroy();
}

#[test]
#[ignore = "requires native GTK, isolated XDG data and a local Git sandbox"]
fn native_code_citation_reopens_a_committed_revision_after_edit() {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG_DATA_HOME"));
    assert!(data.starts_with(std::env::temp_dir()));
    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", false);

    let source = data.join(format!("jwm-code-citation-{}", std::process::id()));
    fs::create_dir_all(&source).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(&source)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "-c",
                "user.name=Code Fixture",
                "-c",
                "user.email=fixture@example.test",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let original = "fn main() {\n    let answer = 42;\n    println!(\"{answer}\");\n}\n";
    let quote = "    let answer = 42;\n    println!(\"{answer}\");\n";
    let path = source.join("main.rs");
    git(&["init", "-q"]);
    fs::write(&path, original).unwrap();
    git(&["add", "--", "main.rs"]);
    git(&["commit", "-qm", "Original code"]);
    let commit = git(&["rev-parse", "HEAD"]);
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Code evidence").unwrap();
    text_workspace::attach_root(&mut store, space, &source).unwrap();
    drop(store);

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.CodeCitationAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let copy_buffer = crate::copy_ui::CopyBuffer::default();
    crate::open_window(&app, &source, &source, &[], &copy_buffer);
    let window = app.active_window().unwrap();
    let named = |window: &gtk::Window, name: &str| {
        find(window.upcast_ref(), &|widget: &gtk::Widget| {
            widget.widget_name() == name
        })
        .unwrap()
    };
    let selection = find(window.upcast_ref(), &|list: &gtk::ListView| {
        list.model()
            .and_downcast::<gtk::MultiSelection>()
            .is_some_and(|selection| {
                selection
                    .model()
                    .and_downcast::<crate::row_model::FileRowModel>()
                    .is_some()
            })
    })
    .unwrap()
    .model()
    .and_downcast::<gtk::MultiSelection>()
    .unwrap();
    let title = crate::browser_title(source.as_os_str());
    until(
        || selection.n_items() == 1 && window.title().as_deref() == Some(title.as_str()),
        "source code is listed in Files",
    );
    assert!(selection.select_item(0, true));
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge-add-file", None).unwrap();
    let collect: gtk::Button = named(&window, "jwm-knowledge-add").downcast().unwrap();
    until(
        || collect.is_mapped() && collect.is_sensitive(),
        "source code can be collected",
    );
    collect.emit_clicked();

    let reader: gtk::TextView = named(&window, "jwm-knowledge-reader").downcast().unwrap();
    let buffer = reader.buffer();
    let read = |buffer: &gtk::TextBuffer| {
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .to_string()
    };
    until(|| read(&buffer) == original, "the read-only code is opened");
    assert!(!reader.is_editable() && reader.is_monospace());
    assert!(!named(&window, "jwm-knowledge-edit-notes").is_visible());
    assert!(!named(&window, "jwm-knowledge-edit-vim").is_visible());
    assert!(named(&window, "jwm-knowledge-reread-text").is_visible());
    let save: gtk::Button = named(&window, "jwm-knowledge-capture").downcast().unwrap();
    assert_eq!(save.label().as_deref(), Some("保存代码行"));
    buffer.select_range(
        &buffer.iter_at_offset(original.find("answer =").unwrap() as i32),
        &buffer.iter_at_offset(original.find("println!").unwrap() as i32 + 3),
    );
    assert!(save.is_sensitive());
    save.emit_clicked();
    let excerpts: gtk::ListBox = named(&window, "jwm-knowledge-excerpts").downcast().unwrap();
    until(
        || excerpts.row_at_index(0).is_some(),
        "saved code lines are listed",
    );
    let store = Store::from_environment().unwrap();
    let documents = store.documents(space, None).unwrap();
    let records = store.excerpts(space, &documents[0].id).unwrap();
    let [excerpt] = records.as_slice() else {
        panic!("expected one code citation")
    };
    let anchor = excerpt.anchor.code().unwrap();
    assert_eq!(anchor.lines(), CodeLineRange::new(2, 3).unwrap());
    assert_eq!(anchor.git().unwrap().commit(), commit);
    assert_eq!(excerpt.anchor.quote(), quote);
    drop(store);

    excerpts.select_row(excerpts.row_at_index(0).as_ref());
    let rich: gtk::Button = named(&window, "jwm-knowledge-copy-excerpt-source")
        .downcast()
        .unwrap();
    assert!(rich.is_sensitive());
    let clipboard = window.clipboard();
    clipboard.set_text("");
    rich.emit_clicked();
    until(|| rich.is_sensitive(), "the code citation was copied");
    let copied = Rc::new(RefCell::new(None));
    let result = copied.clone();
    clipboard.read_text_async(None::<&gio::Cancellable>, move |value| {
        result.replace(value.unwrap().map(|text| text.to_string()));
    });
    until(
        || copied.borrow().is_some(),
        "native clipboard data is available",
    );
    let citation = copied.take().unwrap();
    assert!(citation.contains("代码第 2–3 行"));
    assert!(citation.contains(&commit));
    let uri = jwm_markdown::references::excerpt_uri(&excerpt.id).unwrap();
    assert!(citation.contains(&uri));

    fs::write(
        &path,
        "fn main() { println!(\"different working tree\"); }\n",
    )
    .unwrap();
    let existing = app.windows();
    crate::launch_directory(&source, ["--open-anchor".into(), uri.into()])
        .unwrap()
        .open(&app, &source, &[], &copy_buffer);
    let linked = app
        .windows()
        .into_iter()
        .find(|window| !existing.contains(window))
        .unwrap();
    let status: gtk::Label = named(&linked, "jwm-knowledge-status").downcast().unwrap();
    until(
        || status.text() == "已定位保存提交中的代码行。",
        "the URI opens the original commit",
    );
    let linked_reader: gtk::TextView = named(&linked, "jwm-knowledge-reader").downcast().unwrap();
    let linked_buffer = linked_reader.buffer();
    assert_eq!(read(&linked_buffer), original);
    let (start, end) = linked_buffer.selection_bounds().unwrap();
    assert_eq!(linked_buffer.text(&start, &end, false), quote);
    assert!(!named(&linked, "jwm-knowledge-capture").is_sensitive());
    for window in app.windows() {
        window.destroy();
    }
    fs::remove_dir_all(&source).unwrap();
}

#[test]
#[ignore = "requires Poppler, qpdf, an isolated native display and XDG data directory"]
fn native_saved_excerpts_copy_exact_quote_and_durable_source() {
    use std::os::unix::fs::MetadataExt;

    let isolated = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap();
    assert!(
        isolated.starts_with(std::env::temp_dir()),
        "run with a private temporary XDG_DATA_HOME"
    );
    gtk::init().unwrap();
    let source = isolated.join(format!("jwm-clipboard-acceptance-{}", std::process::id()));
    fs::create_dir_all(&source).unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Clipboard acceptance").unwrap();
    text_workspace::attach_root(&mut store, space, &source).unwrap();
    let cancel = Cancellation::default();
    let text_name = "a [研究].txt";
    let text_prefix = "前文\n\n";
    let decoy = "cccccccccccccccccccccccccccccccc";
    let quote =
        format!("  原文\n~~~~~~\n[嵌入链接](jwm-knowledge:excerpt/{decoy})\n[[id:{decoy}|示例]]  ");
    let text = format!("{text_prefix}{quote}\n后文。\n");
    fs::write(source.join(text_name), &text).unwrap();
    let opened =
        text_workspace::register_text(&mut store, space, &source, Path::new(text_name), &cancel)
            .unwrap();
    let range = text_prefix.len()..text_prefix.len() + quote.len();
    let text_excerpt = text_workspace::capture_selection(
        &mut store,
        space,
        &opened,
        CaptureSelection {
            request_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            range: range.clone(),
            comment: "研究评论",
            markdown_hint: None,
        },
    )
    .unwrap();
    let pdf_name = "b reference.pdf";
    let path = source.join(pdf_name);
    fs::write(
        &path,
        include_bytes!("../../../jwm_pdf/tests/fixtures/labeled.pdf"),
    )
    .unwrap();
    let metadata = fs::metadata(&path).unwrap();
    let pdf = pdf_workspace::register_expected_pdf(
        &mut store,
        space,
        &source,
        Path::new(pdf_name),
        FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        },
        None,
        &cancel,
    )
    .unwrap();
    let page = pdf_workspace::read_page(&mut store, &pdf, 2, 360, &cancel).unwrap();
    let pdf_quote = "Rotated evidence";
    assert_eq!(page.text(), pdf_quote);
    let pdf_excerpt = pdf_workspace::capture_selection(
        &mut store,
        space,
        &page,
        pdf_workspace::PdfSelection {
            request_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            range: 0..pdf_quote.len(),
            comment: "",
        },
    )
    .unwrap();
    assert_eq!(pdf_excerpt.anchor.page_index(), 1);
    assert_eq!(pdf_excerpt.anchor.display_label(), Some("ii"));
    // The test copies a real saved PDF excerpt with its original source offline.
    fs::rename(&path, source.join("offline-copy.pdf")).unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.ExcerptClipboardAcceptance")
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
    let named = |name| find(widget, &|widget: &gtk::Widget| widget.widget_name() == name).unwrap();
    let documents: gtk::ListBox = named("jwm-knowledge-documents").downcast().unwrap();
    let excerpts: gtk::ListBox = named("jwm-knowledge-excerpts").downcast().unwrap();
    let plain: gtk::Button = named("jwm-knowledge-copy-excerpt-text").downcast().unwrap();
    let rich: gtk::Button = named("jwm-knowledge-copy-excerpt-source")
        .downcast()
        .unwrap();
    let status: gtk::Label = named("jwm-knowledge-status").downcast().unwrap();
    let clipboard = window.clipboard();
    let read = || {
        let value = Rc::new(RefCell::new(None));
        let callback = value.clone();
        clipboard.read_text_async(None::<&gio::Cancellable>, move |result| {
            callback.replace(Some(result.unwrap()));
        });
        until(|| value.borrow().is_some(), "native clipboard readback");
        value.take().unwrap().unwrap().to_string()
    };
    clipboard.set_text("untouched");

    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    until(
        || documents.row_at_index(1).is_some() && documents.is_sensitive(),
        "both registered documents appear",
    );
    assert!(!plain.is_mapped());
    documents.select_row(documents.row_at_index(0).as_ref());
    until(
        || excerpts.row_at_index(0).is_some(),
        "the stored text excerpt is visible",
    );
    assert!(!plain.is_sensitive() && !rich.is_sensitive());
    excerpts.select_row(excerpts.row_at_index(0).as_ref());
    assert!(plain.is_sensitive() && rich.is_sensitive());
    assert_eq!(read(), "untouched");
    plain.emit_clicked();
    assert_eq!(read(), quote);
    rich.emit_clicked();
    until(|| rich.is_sensitive(), "copied text citation");
    let cited = read();
    let expected = format!(
        "~~~~~~~\n{quote}\n~~~~~~~\n\n评论：\n\n~~~\n研究评论\n~~~\n\n原始来源：a \\[研究\\].txt · UTF-8 字节 {}–{}（从 0 开始，左闭右开） · [来源](jwm-knowledge:excerpt/{})\n",
        range.start, range.end, text_excerpt.id
    );
    assert_eq!(cited, expected);
    assert!(markdown::links(&cited).is_empty());
    assert!(!cited.contains(source.to_str().unwrap()));
    excerpts.emit_by_name::<()>("row-activated", &[&excerpts.row_at_index(0).unwrap()]);
    until(
        || status.text() == "已定位摘录原文。",
        "excerpt activation still opens and highlights source",
    );
    assert_eq!(read(), cited);

    documents.select_row(documents.row_at_index(1).as_ref());
    until(
        || excerpts.row_at_index(0).is_some() && !status.text().is_empty(),
        "the offline PDF's persisted excerpt remains visible",
    );
    let offline_status = status.text();
    let excerpt_row = excerpts.row_at_index(0).unwrap();
    let excerpt_label: gtk::Label = find(excerpt_row.upcast_ref(), &|_: &gtk::Label| true).unwrap();
    assert_eq!(
        excerpt_label.text(),
        "第 2 页（页标 ii） · Rotated evidence"
    );
    excerpts.select_row(excerpts.row_at_index(0).as_ref());
    assert!(plain.is_sensitive() && rich.is_sensitive());
    plain.emit_clicked();
    assert_eq!(read(), pdf_quote);
    rich.emit_clicked();
    until(|| rich.is_sensitive(), "copied offline PDF citation");
    assert_eq!(
        read(),
        format!(
            "~~~\n{pdf_quote}\n~~~\n\n原始来源：{pdf_name} · PDF 第 2 页（物理页码） · 页标 ii · [来源](jwm-knowledge:excerpt/{})\n",
            pdf_excerpt.id
        )
    );
    assert_eq!(status.text(), offline_status);
    window.destroy();
}

#[test]
#[ignore = "requires an isolated native display and XDG data directory"]
fn native_knowledge_creates_and_hands_off_a_markdown_note() {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG_DATA_HOME"));
    assert!(data.starts_with(std::env::temp_dir()));
    gtk::init().unwrap();
    fs::create_dir_all(&data).unwrap();
    let source = data.join(format!("jwm-create-note-{}", std::process::id()));
    fs::create_dir(&source).unwrap();
    let file = source.join("实验记录.md");
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Create Markdown acceptance").unwrap();
    text_workspace::attach_root(&mut store, space, &source).unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.CreateMarkdownAcceptance")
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
    let filename: gtk::Entry = named("jwm-knowledge-draft-name").downcast().unwrap();
    let create: gtk::Button = named("jwm-knowledge-create-draft").downcast().unwrap();
    let spaces: gtk::ComboBoxText = named("jwm-knowledge-spaces").downcast().unwrap();
    let documents: gtk::ListBox = named("jwm-knowledge-documents").downcast().unwrap();
    let notes: gtk::Button = named("jwm-knowledge-edit-notes").downcast().unwrap();
    let vim: gtk::Button = named("jwm-knowledge-edit-vim").downcast().unwrap();
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    until(|| spaces.active().is_some(), "knowledge spaces loaded");
    spaces.set_active(Some(
        store
            .spaces()
            .unwrap()
            .iter()
            .position(|(id, _)| *id == space)
            .unwrap() as u32,
    ));
    until(
        || create.is_visible() && create.is_sensitive(),
        "draft action in the attached root",
    );
    filename.set_text("实验记录");
    filename.emit_activate();
    until(
        || file.is_file() && notes.is_mapped() && notes.is_sensitive() && vim.is_mapped(),
        "new note opened in the existing editor handoff view",
    );
    let recorded = store.documents(space, None).unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].path, file);
    let bytes = fs::read_to_string(&file).unwrap();
    assert_eq!(
        jwm_knowledge::markdown::document_id(&bytes)
            .unwrap()
            .as_deref(),
        Some(recorded[0].id.as_str())
    );
    let cancel = Cancellation::default();
    let displayed = text_workspace::open_text(&mut store, space, &recorded[0].id, &cancel).unwrap();
    assert_eq!(
        text_workspace::prepare_notes_launch(&store, &displayed, &cancel)
            .unwrap()
            .file,
        file
    );
    assert!(documents.row_at_index(0).is_some());
    assert_eq!(fs::read_dir(&source).unwrap().count(), 1);
    window.destroy();
}

#[test]
#[ignore = "requires an isolated native display and XDG data directory"]
fn native_text_knowledge_hands_off_verified_notes_member() {
    use std::{
        ffi::OsString,
        os::unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::PermissionsExt,
        },
    };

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
    let fixture = isolated.join(format!("jwm-editor-acceptance-{}", std::process::id()));
    let source = fixture.join("notebook");
    fs::create_dir_all(&source).unwrap();
    let name = OsString::from_vec(b"--- raw%\x80.md".to_vec());
    let file = source.join(&name);
    let original = "# Original\n\nRead this exact revision.\n";
    fs::write(&file, original).unwrap();
    let program = fixture.join("jwm-notes");
    let receipt = fixture.join("receipt");
    fs::write(
        &program,
        r#"#!/usr/bin/python3
import os
import sys

values = sys.argv[1:] + [
    os.environ.get("DISPLAY", ""),
    os.environ.get("WAYLAND_DISPLAY", ""),
    os.environ.get("WAYLAND_SOCKET", ""),
    os.environ.get("DBUS_SESSION_BUS_ADDRESS", ""),
]
location = os.path.join(os.path.dirname(sys.argv[0]), "receipt")
with open(location + ".new", "wb") as stream:
    stream.write(b'\0'.join(map(os.fsencode, values)))
os.rename(location + ".new", location)
"#,
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    notes::TEST_NOTES_PROGRAM.with(|path| path.replace(Some(program)));

    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Editor acceptance").unwrap();
    text_workspace::attach_root(&mut store, space, &source).unwrap();
    let registered = text_workspace::register_text(
        &mut store,
        space,
        &source,
        Path::new(&name),
        &Cancellation::default(),
    )
    .unwrap();
    let expected =
        text_workspace::prepare_notes_launch(&store, &registered, &Cancellation::default())
            .unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.EditorHandoffAcceptance")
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
    let named = |name| find(root, &|widget: &gtk::Widget| widget.widget_name() == name).unwrap();
    let documents: gtk::ListBox = named("jwm-knowledge-documents").downcast().unwrap();
    let reader: gtk::TextView = named("jwm-knowledge-reader").downcast().unwrap();
    let launch: gtk::Button = named("jwm-knowledge-edit-notes").downcast().unwrap();
    let vim: gtk::Button = named("jwm-knowledge-edit-vim").downcast().unwrap();
    let reread: gtk::Button = named("jwm-knowledge-reread-text").downcast().unwrap();
    let status: gtk::Label = named("jwm-knowledge-status").downcast().unwrap();
    let shown_text = || {
        let buffer = reader.buffer();
        buffer.text(&buffer.start_iter(), &buffer.end_iter(), true)
    };
    let display = gtk::prelude::WidgetExt::display(&window);
    let check_receipt = |expected: &text_workspace::NotesLaunch| {
        let raw = fs::read(&receipt).unwrap();
        let fields: Vec<_> = raw.split(|byte| *byte == 0).collect();
        assert_eq!(fields.len(), 12);
        assert_eq!(fields[0], b"--notebook");
        assert_eq!(fields[1], source.as_os_str().as_bytes());
        assert_eq!(fields[2], b"--expect-member");
        assert_eq!(fields[3], expected.verification.encode().as_bytes(),);
        assert_eq!(fields[4], b"--registered-note-route");
        assert_eq!(fields[5], expected.registered_route.encode().as_bytes());
        assert_eq!(fields[6], b"--");
        assert_eq!(fields[7], file.as_os_str().as_bytes());
        let expected_display = display.name();
        if display.type_().name() == "GdkX11Display" {
            assert_eq!(fields[8], expected_display.as_bytes());
            assert!(fields[9].is_empty());
        } else {
            assert!(fields[8].is_empty());
            assert_eq!(fields[9], expected_display.as_bytes());
        }
        assert!(fields[10].is_empty());
        assert_eq!(
            fields[11],
            std::env::var_os("DBUS_SESSION_BUS_ADDRESS")
                .unwrap_or_default()
                .as_bytes()
        );
        fs::remove_file(&receipt).unwrap();
    };

    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    until(
        || documents.row_at_index(0).is_some() && documents.is_sensitive(),
        "registered note appears in the knowledge catalog",
    );
    assert!(!launch.is_mapped());
    documents.select_row(documents.row_at_index(0).as_ref());
    until(
        || shown_text() == original && launch.is_mapped() && launch.is_sensitive(),
        "reading the registered note enables both editor actions",
    );
    assert!(vim.is_mapped() && vim.is_sensitive());
    launch.emit_clicked();
    until(
        || receipt.exists() && launch.is_sensitive(),
        "Notes receives the raw, version-bound launch request",
    );
    check_receipt(&expected);

    let revised = "# Edited\n\nLonger text in the current revision.\n";
    fs::write(&file, revised).unwrap();
    launch.emit_clicked();
    until(
        || status.text().contains("请重新打开资料后再编辑") && launch.is_sensitive(),
        "an edited source cannot launch from the stale reader",
    );
    assert!(!receipt.exists());
    assert_eq!(shown_text(), original);
    reread.emit_clicked();
    until(
        || shown_text() == revised && launch.is_sensitive(),
        "reread explicitly loads the current revision",
    );
    let current = text_workspace::open_text(
        &mut store,
        space,
        registered.document_id(),
        &Cancellation::default(),
    )
    .unwrap();
    let latest =
        text_workspace::prepare_notes_launch(&store, &current, &Cancellation::default()).unwrap();
    assert_ne!(expected.verification.file, latest.verification.file);
    launch.emit_clicked();
    until(
        || receipt.exists() && launch.is_sensitive(),
        "Notes receives the reread version",
    );
    check_receipt(&latest);
    window.destroy();
    notes::TEST_NOTES_PROGRAM.with(|path| path.replace(None));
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
        || status.text().starts_with("已加入来源目录。") && !add.is_visible(),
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
    use crate::find_selection_acceptance::assert_filter_busy as assert_busy;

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
    let original = "# Active Research\n\n<!-- jwm-tags: Engineering -->\n\n读到研究证据。\n";
    let query = "研究证据";
    fs::write(&note, original).unwrap();
    let code = source.join("player.rs");
    fs::write(&code, "const POSITION: &str = \"playlist-pos\";\n").unwrap();
    let log = source.join("ci.log");
    let failure = "链接失败";
    let tail = "build detail\n".repeat(6_000);
    let late = "深处回归诊断";
    let log_text = format!("Building player\n{failure}\n{tail}{late}\n");
    fs::write(&log, &log_text).unwrap();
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
        rebuild.is_sensitive(),
        "all sources can explicitly be indexed"
    );
    assert_eq!(rebuild.label().as_deref(), Some("更新全部来源索引"));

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
    assert!(index_status.text().contains("已索引 3 项"));
    assert!(summary.text().contains(&format!(
        "{} KiB",
        jwm_knowledge::text_index::TEXT_BODY_INDEX_BYTES / 1024
    )));
    assert!(
        results.row_at_index(1).is_none(),
        "the other space was already indexed but stays out of scope"
    );
    let retired = results.row_at_index(0).unwrap();
    entry.set_text("superseded query");
    entry.emit_activate();
    assert_busy(&results, true);
    entry.set_text(query);
    assert_busy(&results, false);
    entry.emit_activate();
    assert_busy(&results, true);
    until(
        || summary.text().starts_with("1 个命中") && results.row_at_index(0).is_some(),
        "latest query wins after a rapid edit",
    );
    assert_busy(&results, false);
    results.emit_by_name::<()>("row-activated", &[&retired]);
    assert!(
        submit.is_sensitive(),
        "a retired result must not start a job"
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

    let replaced_row = results.row_at_index(0);
    rebuild.emit_clicked();
    until(
        || {
            results
                .row_at_index(0)
                .is_some_and(|row| Some(row) != replaced_row)
                && submit.is_sensitive()
        },
        "updated source indexed",
    );
    results.select_row(results.row_at_index(0).as_ref());
    collect.emit_clicked();
    until(
        || body() == edited && status.text().as_str() == "已收藏并定位正文匹配。",
        "exact hit registered and opened at its matched passage",
    );
    let buffer = reader.buffer();
    let (start, end) = buffer.selection_bounds().unwrap();
    assert_eq!(buffer.text(&start, &end, false), query);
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

    let select_result = |query: &str, path: &std::path::Path| {
        until(
            || submit.is_sensitive(),
            "search is ready for the next filter",
        );
        entry.set_text(query);
        entry.emit_activate();
        let expected = display_path(path);
        until(
            || {
                results
                    .row_at_index(0)
                    .is_some_and(|row| row.tooltip_text().as_deref() == Some(expected.as_str()))
            },
            &format!("filtered result shows {expected} for {query}"),
        );
        assert!(results.row_at_index(1).is_none());
        results.select_row(results.row_at_index(0).as_ref());
    };
    let selection = || {
        let buffer = reader.buffer();
        buffer
            .selection_bounds()
            .map(|(start, end)| buffer.text(&start, &end, false))
    };
    select_result(r#"type:code "playlist-pos""#, &code);
    collect.emit_clicked();
    until(
        || selection().as_deref() == Some("playlist-pos"),
        "code hit highlights the original token",
    );
    assert!(!reader.is_editable() && reader.is_monospace());
    assert!(!named("jwm-knowledge-edit-notes").is_visible());

    select_result("type:log 链接失败", &log);
    let result = results.row_at_index(0).unwrap();
    assert!(
        find(result.upcast_ref(), &|label: &gtk::Label| {
            label.text().contains("正文已索引全文")
        })
        .is_some()
    );
    collect.emit_clicked();
    until(
        || body() == log_text && selection().as_deref() == Some(failure),
        "CI text is opened and the original Chinese match is selected",
    );
    assert!(!named("jwm-knowledge-edit-vim").is_visible());
    let capture: gtk::Button = named("jwm-knowledge-capture").downcast().unwrap();
    until(|| capture.is_sensitive(), "log evidence can be saved");
    capture.emit_clicked();
    let excerpts: gtk::ListBox = named("jwm-knowledge-excerpts").downcast().unwrap();
    until(
        || excerpts.row_at_index(0).is_some(),
        "saved log evidence is visible",
    );
    let docs = store.documents(space, Some(evidence)).unwrap();
    let saved = docs.iter().find(|doc| doc.path == log).unwrap();
    let excerpts = store.excerpts(space, &saved.id).unwrap();
    assert_eq!(excerpts[0].anchor.quote(), failure);
    select_result("type:log 深处回归诊断", &log);
    collect.emit_clicked();
    until(
        || selection().as_deref() == Some(late),
        "the indexed log opens on a match beyond the previous 64 KiB prefix",
    );
    select_result(
        "type:log collection:Evidence status:unread has:annotation",
        &log,
    );
    let details: gtk::Button = named("jwm-knowledge-document-metadata").downcast().unwrap();
    until(
        || details.is_sensitive(),
        "saved source metadata is available",
    );
    details.emit_clicked();
    let metadata_window = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
            .find(|window| window.widget_name() == "jwm-knowledge-metadata-dialog")
    };
    until(|| metadata_window().is_some(), "metadata editor opens");
    let editor = metadata_window().unwrap();
    let control = |name| {
        find(editor.upcast_ref(), &|widget: &gtk::Widget| {
            widget.widget_name() == name
        })
        .unwrap()
    };
    let tags: gtk::Entry = control("jwm-knowledge-metadata-tags").downcast().unwrap();
    tags.set_text("Engineering, 编译");
    let save_tags: gtk::Button = control("jwm-knowledge-metadata-save-tags")
        .downcast()
        .unwrap();
    save_tags.emit_clicked();
    let feedback: gtk::Label = control("jwm-knowledge-metadata-status").downcast().unwrap();
    until(
        || feedback.text() == "已保存标签。" && submit.is_sensitive(),
        "tag save refreshes the source",
    );
    let states: gtk::ComboBoxText = control("jwm-knowledge-metadata-reading-state")
        .downcast()
        .unwrap();
    states.set_active(Some(1));
    let save_reading: gtk::Button = control("jwm-knowledge-metadata-save-reading")
        .downcast()
        .unwrap();
    save_reading.emit_clicked();
    until(
        || feedback.text() == "已保存阅读状态。",
        "reading state is saved",
    );
    editor.close();
    assert_eq!(
        store.document_tags(space, &saved.id).unwrap(),
        ["engineering", "编译"]
    );
    assert_eq!(fs::read_to_string(&log).unwrap(), log_text);
    select_result("type:log tag:ENGINEERING tag:编译 status:reading", &log);
    select_result("编译", &log);
    let result = results.row_at_index(0).unwrap();
    assert!(
        find(result.upcast_ref(), &|label: &gtk::Label| {
            label.text().contains("命中 标签")
        })
        .is_some()
    );
    select_result("type:note tag:Engineering 研究证据", &note);
    select_result(r#"type:note "Active Research""#, &note);
    let result = results.row_at_index(0).unwrap();
    assert!(
        find(result.upcast_ref(), &|label: &gtk::Label| {
            label.text().contains("命中 标题") && label.text().contains("正文已索引全文")
        })
        .is_some()
    );
    entry.set_text("即将关闭");
    entry.emit_activate();
    assert_busy(&results, true);
    window.destroy();
    assert_busy(&results, false);
}

#[test]
#[ignore = "requires an isolated native display and XDG data/state directories"]
fn native_saved_search_lists_scoped_offline_evidence_and_explains_the_match() {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    assert!(data.starts_with(std::env::temp_dir()));
    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", false);
    let source = data.join(format!("jwm-saved-source-{}", std::process::id()));
    fs::create_dir_all(&source).unwrap();
    let path = source.join("offline.md");
    let quote = "复查 Rust crate::Case 的技术边界";
    fs::write(&path, quote).unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Saved evidence").unwrap();
    text_workspace::attach_root(&mut store, space, &source).unwrap();
    let open = text_workspace::register_text(
        &mut store,
        space,
        &source,
        std::path::Path::new("offline.md"),
        &Cancellation::default(),
    )
    .unwrap();
    let saved = text_workspace::capture_selection(
        &mut store,
        space,
        &open,
        CaptureSelection {
            request_id: "19283746556473829192837465564738",
            range: 0..quote.len(),
            comment: " 已完成台架核对 ",
            markdown_hint: None,
        },
    )
    .unwrap();
    assert_eq!(saved.anchor.quote(), quote);
    fs::rename(&source, source.with_extension("offline")).unwrap();
    drop(store);

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.SavedSearchAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &data,
        &data,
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
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    let entry: gtk::Entry = named("jwm-knowledge-query").downcast().unwrap();
    let submit: gtk::Button = named("jwm-knowledge-search").downcast().unwrap();
    until(
        || named("jwm-files-knowledge").is_mapped(),
        "Knowledge is visible",
    );
    entry.set_text(r#""crate::Case" 台架核对 has:annotation"#);
    until(
        || submit.is_sensitive(),
        "offline workspace can still search",
    );
    entry.emit_activate();
    let results: gtk::ListBox = named("jwm-knowledge-search-results").downcast().unwrap();
    until(
        || results.row_at_index(0).is_some(),
        "saved evidence is searchable without the source",
    );
    let result = results.row_at_index(0).unwrap();
    assert!(
        find(result.upcast_ref(), &|label: &gtk::Label| {
            label.text().contains("命中引文和评论")
        })
        .is_some()
    );
    results.select_row(Some(&result));
    let open: gtk::Button = named("jwm-knowledge-search-collect").downcast().unwrap();
    assert_eq!(open.label().as_deref(), Some("打开摘录原文"));
    open.emit_clicked();
    let excerpts: gtk::ListBox = named("jwm-knowledge-excerpts").downcast().unwrap();
    let status: gtk::Label = named("jwm-knowledge-status").downcast().unwrap();
    until(
        || excerpts.row_at_index(0).is_some() && status.text().contains("暂不可用"),
        "opening the offline source keeps its saved evidence visible",
    );
    window.destroy();
}

#[test]
#[ignore = "requires an isolated native display and XDG data directory"]
fn native_inbox_filters_references_and_smart_collections_rerun_searches() {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    assert!(data.starts_with(std::env::temp_dir()));
    gtk::init().unwrap();
    let source = data.join(format!("jwm-smart-collection-{}", std::process::id()));
    fs::create_dir_all(&source).unwrap();
    let unread = "a-unread.md";
    let organized = "b-organized.md";
    fs::write(source.join(unread), "Unread evidence").unwrap();
    fs::write(source.join(organized), "Organized evidence").unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Smart collection evidence").unwrap();
    text_workspace::attach_root(&mut store, space, &source).unwrap();
    let cancel = Cancellation::default();
    for relative in [unread, organized] {
        let opened =
            text_workspace::register_text(&mut store, space, &source, Path::new(relative), &cancel)
                .unwrap();
        if relative == organized {
            store
                .set_reading_state(space, opened.document_id(), ReadingState::Organized)
                .unwrap();
        }
    }
    jwm_knowledge::text_index::TextIndex::from_environment()
        .unwrap()
        .rebuild(&store, space, &store.roots(space).unwrap()[0], &cancel)
        .unwrap();
    drop(store);

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.SmartCollectionsAcceptance")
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
    let row_has = |list: &gtk::ListBox, name: &str| {
        list.row_at_index(0).is_some_and(|row| {
            find(row.upcast_ref(), &|label: &gtk::Label| {
                label.text().contains(name)
            })
            .is_some()
        })
    };
    let documents: gtk::ListBox = named("jwm-knowledge-documents").downcast().unwrap();
    let inbox: gtk::ToggleButton = named("jwm-knowledge-inbox").downcast().unwrap();
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    until(
        || inbox.is_sensitive() && documents.row_at_index(1).is_some(),
        "all references are visible",
    );
    inbox.set_active(true);
    until(
        || row_has(&documents, unread) && documents.row_at_index(1).is_none(),
        "the inbox shows the unread reference",
    );

    let query: gtk::Entry = named("jwm-knowledge-query").downcast().unwrap();
    let save: gtk::Button = named("jwm-knowledge-smart-save").downcast().unwrap();
    let picker: gtk::ComboBoxText = named("jwm-knowledge-smart-collections").downcast().unwrap();
    let open: gtk::Button = named("jwm-knowledge-smart-open").downcast().unwrap();
    let remove: gtk::Button = named("jwm-knowledge-smart-remove").downcast().unwrap();
    query.set_text("status:organized");
    save.emit_clicked();
    let dialog = gtk::Window::list_toplevels()
        .into_iter()
        .find_map(|widget| {
            (widget.widget_name() == "jwm-knowledge-smart-dialog")
                .then(|| widget.downcast::<gtk::Dialog>().unwrap())
        })
        .unwrap();
    let name = find(dialog.upcast_ref(), &|entry: &gtk::Entry| {
        entry.widget_name() == "jwm-knowledge-smart-name"
    })
    .unwrap();
    until(
        || {
            gtk::prelude::GtkWindowExt::focus(&dialog).is_some_and(|focus| {
                focus == name.clone().upcast::<gtk::Widget>() || focus.is_ancestor(&name)
            })
        },
        "smart collection editor focuses its name",
    );
    name.set_text("   ");
    assert!(
        !dialog
            .widget_for_response(gtk::ResponseType::Accept)
            .unwrap()
            .is_sensitive()
    );
    dialog.response(gtk::ResponseType::Accept);
    assert!(dialog.is_visible(), "blank names keep the editor open");
    name.set_text("已整理的资料");
    dialog.response(gtk::ResponseType::Accept);
    dialog.response(gtk::ResponseType::Accept);
    until(
        || open.is_sensitive() && picker.active_id().as_deref() == Some("已整理的资料"),
        "the saved query is selected",
    );

    query.set_text("unrelated text");
    open.emit_clicked();
    let results: gtk::ListBox = named("jwm-knowledge-search-results").downcast().unwrap();
    until(
        || row_has(&results, organized) && remove.is_sensitive(),
        "the smart collection reruns its saved filter",
    );
    assert!(!inbox.is_active());
    assert_eq!(query.text(), "status:organized");
    assert!(results.row_at_index(1).is_none());
    remove.emit_clicked();
    until(
        || picker.active_id().is_none() && !open.is_sensitive(),
        "the saved query was removed",
    );
    assert!(row_has(&results, organized));
    assert_eq!(
        fs::read_to_string(source.join(organized)).unwrap(),
        "Organized evidence"
    );
    window.destroy();
}

#[test]
#[ignore = "requires Poppler and an isolated native display and XDG data directory"]
fn native_pdf_knowledge_reads_pages_and_reopens_a_saved_excerpt() {
    const FIXTURE: &[u8] = include_bytes!("../../../jwm_pdf/tests/fixtures/layout.pdf");
    let isolated = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap();
    assert!(
        isolated.starts_with(std::env::temp_dir()),
        "run with a private temporary XDG_DATA_HOME"
    );
    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", false);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let source = isolated.join(format!("jwm-knowledge-pdf-{nonce}"));
    fs::create_dir_all(&source).unwrap();
    let path = source.join("Reference.PDF");
    fs::write(&path, FIXTURE).unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store
        .create_space(&format!("PDF Research {nonce}"))
        .unwrap();
    text_workspace::attach_root(&mut store, space, &source).unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.KnowledgePdfAcceptance")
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
    let pdf_panel = named("jwm-knowledge-pdf");
    let picture: gtk::Picture = named("jwm-knowledge-pdf-picture").downcast().unwrap();
    let page_label: gtk::Label = named("jwm-knowledge-pdf-page").downcast().unwrap();
    let previous: gtk::Button = named("jwm-knowledge-pdf-previous").downcast().unwrap();
    let next: gtk::Button = named("jwm-knowledge-pdf-next").downcast().unwrap();
    let pdf_text: gtk::TextView = named("jwm-knowledge-pdf-text").downcast().unwrap();
    let reader: gtk::TextView = named("jwm-knowledge-reader").downcast().unwrap();
    let find_text: gtk::Entry = named("jwm-knowledge-pdf-find").downcast().unwrap();
    let no_text: gtk::Label = named("jwm-knowledge-pdf-no-text").downcast().unwrap();
    let add: gtk::Button = named("jwm-knowledge-add").downcast().unwrap();
    let save: gtk::Button = named("jwm-knowledge-capture").downcast().unwrap();
    let excerpts: gtk::ListBox = named("jwm-knowledge-excerpts").downcast().unwrap();
    let documents: gtk::ListBox = named("jwm-knowledge-documents").downcast().unwrap();
    let status: gtk::Label = named("jwm-knowledge-status").downcast().unwrap();
    let comment = find(widget, &|entry: &gtk::Entry| {
        entry.placeholder_text().as_deref() == Some("摘录评论（可选）")
    })
    .unwrap();
    let file_list = find(widget, &|list: &gtk::ListView| {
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
    let directory_title = crate::browser_title(source.as_os_str());
    until(
        || {
            file_selection.n_items() == 1
                && window.title().as_deref() == Some(directory_title.as_str())
        },
        "PDF file listed in Files",
    );
    assert!(file_selection.select_item(0, true));
    action("win.knowledge-add-file");
    until(
        || panel.is_mapped() && add.is_visible() && add.is_sensitive(),
        "PDF collected through its native file selection",
    );
    add.emit_clicked();
    let page = || page_label.text().to_string();
    let read = |view: &gtk::TextView| {
        let buffer = view.buffer();
        buffer
            .text(&buffer.start_iter(), &buffer.end_iter(), false)
            .to_string()
    };
    until(
        || page() == "1 / 3" && picture.paintable().is_some() && next.is_sensitive(),
        "rendered first PDF page",
    );
    assert!(pdf_panel.is_mapped());
    let original = read(&pdf_text);
    let quote = "Café evidence";
    assert!(original.contains(quote));
    assert!(!original.contains("Outside the crop"));
    assert!(!previous.is_sensitive());
    let check_tag = |text: &str, phrase: &str| {
        let buffer = pdf_text.buffer();
        let start = text[..text.find(phrase).unwrap()].chars().count() as i32;
        let tag = buffer.tag_table().lookup(QUOTE_TAG).unwrap();
        assert!(buffer.iter_at_offset(start).starts_tag(Some(&tag)));
        assert!(
            buffer
                .iter_at_offset(start + phrase.chars().count() as i32)
                .ends_tag(Some(&tag))
        );
    };
    find_text.set_text("Café");
    find_text.emit_activate();
    assert_eq!(status.text().as_str(), "已定位本页匹配文本。");
    check_tag(&original, "Café");

    // Only the first page has Café. Going around the other two pages
    // should return to this hit, including when searching backwards.
    let find_previous: gtk::Button = named("jwm-knowledge-pdf-find-prev").downcast().unwrap();
    let find_next: gtk::Button = named("jwm-knowledge-pdf-find-next").downcast().unwrap();
    let check_pending = |pending: bool| {
        assert!(find_text.is_sensitive());
        assert!(find_next.is_sensitive());
        assert_eq!(find_previous.is_sensitive(), !pending);
        let label = if pending {
            "取消查找"
        } else {
            "查找下一处"
        };
        assert_eq!(find_next.label().as_deref(), Some(label));
        crate::find_selection_acceptance::assert_filter_busy(&pdf_text, pending);
        if std::env::var("GTK_A11Y").as_deref() == Ok("test") {
            crate::browser_chrome::assert_accessible_text(&find_next, label, None);
        }
    };
    find_text.set_text("Rotated");
    for use_escape in [false, true] {
        find_text.emit_activate();
        check_pending(true);
        if use_escape {
            assert!(crate::find_selection_acceptance::send_shortcut(
                &pdf_panel,
                "jwm-knowledge-pdf-shortcuts",
                gtk::gdk::Key::Escape,
                gtk::gdk::ModifierType::empty(),
            ));
        } else {
            find_next.emit_clicked();
        }
        check_pending(false);
        assert_eq!(status.text().as_str(), "已取消 PDF 查找。");
    }
    find_text.emit_activate();
    check_pending(true);
    find_text.set_text("Café");
    check_pending(false);
    find_text.emit_activate();
    check_tag(&original, "Café");
    find_text.emit_activate();
    until(|| find_previous.is_sensitive(), "wrapped PDF find");
    check_pending(false);
    let wrapped = status.text();
    assert_eq!(page(), "1 / 3");
    check_tag(&original, "Café");

    let buffer = pdf_text.buffer();
    let tag = buffer.tag_table().lookup(QUOTE_TAG).unwrap();
    let evidence = original
        .match_indices("evidence")
        .map(|(pos, _)| original[..pos].chars().count() as i32)
        .collect::<Vec<_>>();
    assert_eq!(evidence.len(), 2);
    let selected = |index: usize| {
        buffer
            .iter_at_offset(evidence[index])
            .starts_tag(Some(&tag))
    };
    find_text.set_text("EVIDENCE");
    find_text.emit_activate();
    assert!(selected(0));
    find_text.emit_activate();
    assert!(selected(1));
    find_previous.emit_clicked();
    assert!(selected(0));
    find_text.emit_activate();
    assert!(
        selected(1) && wrapped.as_str() == "已回到本页第 1/1 处匹配。",
        "direction change: {}, wrapped: {wrapped}",
        status.text()
    );
    find_text.emit_activate();
    until(
        || page() == "2 / 3" && find_previous.is_sensitive(),
        "forward PDF find across pages",
    );
    check_tag(&read(&pdf_text), "evidence");
    find_previous.emit_clicked();
    until(
        || page() == "1 / 3" && find_previous.is_sensitive(),
        "backwards PDF find across pages",
    );
    assert!(selected(1));
    find_previous.emit_clicked();
    assert!(selected(0));
    find_text.set_text("Café");
    find_previous.emit_clicked();
    until(
        || find_previous.is_sensitive(),
        "wrapped backwards PDF find",
    );
    assert_eq!(page(), "1 / 3");
    check_tag(&original, "Café");

    let start = original[..original.find(quote).unwrap()].chars().count() as i32;
    buffer.select_range(
        &buffer.iter_at_offset(start),
        &buffer.iter_at_offset(start + quote.chars().count() as i32),
    );
    comment.set_text("Exact PDF evidence");
    assert!(save.is_sensitive());
    save.emit_clicked();
    until(
        || excerpts.row_at_index(0).is_some() && next.is_sensitive(),
        "PDF excerpt saved",
    );
    let saved = store.documents(space, None).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].path, path);
    let saved_excerpts = store.pdf_excerpts(space, &saved[0].id).unwrap();
    assert_eq!(saved_excerpts.len(), 1);
    assert_eq!(saved_excerpts[0].anchor.quote(), quote);
    assert_eq!(saved_excerpts[0].anchor.page_index(), 0);
    assert_eq!(saved_excerpts[0].anchor.rectangles().len(), 2);
    assert_eq!(saved_excerpts[0].comment, "Exact PDF evidence");

    next.emit_clicked();
    until(
        || page() == "2 / 3" && next.is_sensitive(),
        "rotated PDF page",
    );
    assert_eq!(read(&pdf_text), "Rotated evidence");
    find_text.set_text("Café");
    find_text.emit_activate();
    check_pending(true);
    action("win.new-tab");
    until(
        || !panel.is_mapped(),
        "new file tab preserves independent mode",
    );
    crate::find_selection_acceptance::assert_filter_busy(&pdf_text, false);
    action("win.previous-tab");
    until(
        || page() == "2 / 3" && next.is_sensitive(),
        "tab restores PDF page",
    );
    next.emit_clicked();
    until(
        || page() == "3 / 3" && no_text.is_visible(),
        "image-only PDF page",
    );
    assert!(picture.paintable().is_some());
    assert!(!find_text.is_sensitive());
    assert!(!save.is_sensitive());
    assert!(!next.is_sensitive());

    let reopen =
        || excerpts.emit_by_name::<()>("row-activated", &[&excerpts.row_at_index(0).unwrap()]);
    reopen();
    until(
        || page() == "1 / 3" && status.text().as_str() == "已定位 PDF 摘录原文。",
        "exact PDF excerpt reopened",
    );
    check_tag(&original, quote);
    let mut revision = FIXTURE.to_vec();
    let old_order = b"/Kids [ 3 0 R 7 0 R 9 0 R ]";
    let new_order = b"/Kids [ 7 0 R 3 0 R 9 0 R ]";
    let offset = revision
        .windows(old_order.len())
        .position(|window| window == old_order)
        .unwrap();
    revision[offset..offset + old_order.len()].copy_from_slice(new_order);
    fs::write(&path, &revision).unwrap();
    next.emit_clicked();
    until(
        || status.text().contains("PDF 版本或来源授权已变化"),
        "turning pages refuses a changed revision",
    );
    assert!(picture.paintable().is_none());
    reopen();
    until(
        || page() == "2 / 3" && status.text().as_str() == "PDF 已更新，已重新定位摘录。",
        "verified excerpt moves to its current PDF page",
    );
    check_tag(&read(&pdf_text), quote);
    assert_eq!(
        store.pdf_excerpts(space, &saved[0].id).unwrap(),
        saved_excerpts
    );

    fs::rename(&path, source.join("archived.pdf")).unwrap();
    fs::write(&path, &revision).unwrap();
    reopen();
    until(
        || status.text().as_str() == "来源已被替换。",
        "same-path PDF replacement refused",
    );
    assert!(picture.paintable().is_none());
    assert!(read(&pdf_text).is_empty());
    assert!(excerpts.row_at_index(0).is_some());

    let plain = "Text reader stays available after PDFs.";
    fs::write(source.join("plain.txt"), plain).unwrap();
    text_workspace::register_text(
        &mut store,
        space,
        &source,
        Path::new("plain.txt"),
        &Cancellation::default(),
    )
    .unwrap();
    action("win.knowledge-refresh");
    until(
        || documents.row_at_index(1).is_some() && documents.is_sensitive(),
        "catalog refreshed with plain text",
    );
    documents.select_row(documents.row_at_index(1).as_ref());
    until(
        || read(&reader) == plain && !pdf_panel.is_mapped(),
        "plain text reader restored",
    );
    window.destroy();
}

#[test]
#[ignore = "requires an isolated native display and XDG data directory"]
fn native_knowledge_first_use_from_view_adds_only_confirmed_directory() {
    first_use_from_view(false);
}

#[test]
#[ignore = "requires an isolated native display and XDG data directory"]
fn native_knowledge_first_use_combines_confirmed_source_and_index() {
    first_use_from_view(true);
}

fn first_use_from_view(index_on_attach: bool) {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG_DATA_HOME"));
    assert!(data.starts_with(std::env::temp_dir()));
    gtk::init().unwrap();
    let source = data.join(format!("jwm-knowledge-first-use-{}", std::process::id()));
    fs::create_dir_all(&source).unwrap();
    let payload = "Opening workspace evidence: cedarcheckpoint\n";
    fs::write(source.join("evidence.txt"), payload).unwrap();
    assert!(
        Store::from_environment()
            .unwrap()
            .spaces()
            .unwrap()
            .is_empty()
    );

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.KnowledgeFirstUseAcceptance")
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
    let named = |name| find(widget, &|child: &gtk::Widget| child.widget_name() == name).unwrap();
    let file_view: gtk::ListView = named("jwm-files-list").downcast().unwrap();
    until(
        || file_view.model().is_some_and(|model| model.n_items() == 1),
        "local Files directory ready",
    );
    let action = |name| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    action("win.knowledge");
    let hint: gtk::Label = named("jwm-knowledge-setup-hint").downcast().unwrap();
    let name: gtk::Entry = named("jwm-knowledge-space-name").downcast().unwrap();
    let create: gtk::Button = named("jwm-knowledge-create-space").downcast().unwrap();
    let pick: gtk::Button = named("jwm-knowledge-use-current-folder")
        .downcast()
        .unwrap();
    let spaces: gtk::ComboBoxText = named("jwm-knowledge-spaces").downcast().unwrap();
    let roots: gtk::ComboBoxText = named("jwm-knowledge-roots").downcast().unwrap();
    let status: gtk::Label = named("jwm-knowledge-index-status").downcast().unwrap();
    let source_preview = named("jwm-knowledge-source-preview");
    let preview_has = |expected: &str| {
        find(&source_preview, &|text: &gtk::TextView| {
            let buffer = text.buffer();
            buffer
                .text(&buffer.start_iter(), &buffer.end_iter(), false)
                .contains(expected)
        })
        .is_some()
    };
    // Opening Knowledge mode from the current path auto-creates the default space,
    // attaches the directory, loads previews, and queues background indexing.
    until(
        || {
            spaces.active_text().as_deref() == Some(auto_attach::DEFAULT_SPACE_NAME)
                && roots.active() == Some(1)
                && preview_has("cedarcheckpoint")
                && status.text().contains("已索引 1 项")
        },
        "fresh Knowledge auto-attaches current directory, loads preview, and indexes it",
    );
    let default_space = Store::from_environment().unwrap().spaces().unwrap()[0].0;
    let default_roots = Store::from_environment()
        .unwrap()
        .roots(default_space)
        .unwrap();
    assert_eq!(default_roots.len(), 1);
    assert_eq!(default_roots[0].path, source);

    // Creating a second space ("First library", sorted before "默认空间") still supports
    // explicit folder staging and confirmation via knowledge-add-root on a separate directory.
    let secondary = data.join(format!("jwm-knowledge-secondary-{}", std::process::id()));
    fs::create_dir_all(&secondary).unwrap();
    let secondary_payload = "Secondary workspace evidence: maplecheckpoint\n";
    fs::write(secondary.join("secondary.txt"), secondary_payload).unwrap();

    name.set_text("First library");
    create.emit_clicked();
    until(
        || {
            spaces.active_text().as_deref() == Some("First library")
                && pick.is_sensitive()
                && hint.text().contains("还没有来源")
        },
        "empty space gives an actionable source step",
    );
    action("win.files-mode");
    until(
        || file_view.is_mapped(),
        "returned to the original file tab",
    );
    window.close();

    crate::open_window(
        &app,
        &secondary,
        &secondary,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let widget = window.upcast_ref::<gtk::Widget>();
    let named = |name| find(widget, &|child: &gtk::Widget| child.widget_name() == name).unwrap();
    let file_view: gtk::ListView = named("jwm-files-list").downcast().unwrap();
    until(
        || file_view.model().is_some_and(|model| model.n_items() == 1),
        "secondary Files directory ready",
    );
    let action = |name| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    action("win.knowledge-add-root");
    let hint: gtk::Label = named("jwm-knowledge-setup-hint").downcast().unwrap();
    let confirm: gtk::Button = named("jwm-knowledge-add").downcast().unwrap();
    let confirm_index: gtk::Button = named("jwm-knowledge-add-index").downcast().unwrap();
    let spaces: gtk::ComboBoxText = named("jwm-knowledge-spaces").downcast().unwrap();
    let roots: gtk::ComboBoxText = named("jwm-knowledge-roots").downcast().unwrap();
    let rebuild: gtk::Button = named("jwm-knowledge-index-rebuild").downcast().unwrap();
    let query: gtk::Entry = named("jwm-knowledge-query").downcast().unwrap();
    let submit: gtk::Button = named("jwm-knowledge-search").downcast().unwrap();
    let hits: gtk::ListBox = named("jwm-knowledge-search-results").downcast().unwrap();
    let status: gtk::Label = named("jwm-knowledge-index-status").downcast().unwrap();
    until(
        || {
            spaces.active_text().as_deref() == Some("First library")
                && confirm.is_visible()
                && confirm.is_sensitive()
                && confirm_index.is_visible()
        },
        "secondary directory is staged for explicit confirmation",
    );
    assert!(!rebuild.is_sensitive());
    let space = Store::from_environment()
        .unwrap()
        .spaces()
        .unwrap()
        .into_iter()
        .find(|(_, label)| label == "First library")
        .unwrap()
        .0;
    assert!(
        Store::from_environment()
            .unwrap()
            .roots(space)
            .unwrap()
            .is_empty()
    );

    if index_on_attach {
        confirm_index.emit_clicked();
        until(
            || !confirm_index.is_visible() && roots.active() == Some(1) && rebuild.is_sensitive(),
            "fresh source was explicitly attached and indexed",
        );
    } else {
        confirm.emit_clicked();
        until(
            || hint.text().contains("尚未索引") && !confirm.is_visible() && roots.is_sensitive(),
            "attached-only source retains actionable indexing guidance",
        );
        assert_eq!(roots.active(), Some(1));
        assert!(rebuild.is_sensitive());
        assert_eq!(rebuild.label().as_deref(), Some("更新所选来源索引"));
        roots.set_active(Some(0));
        until(
            || rebuild.is_sensitive() && rebuild.label().as_deref() == Some("更新全部来源索引"),
            "all sources can explicitly be indexed without a hidden selection step",
        );
        rebuild.emit_clicked();
    }
    until(
        || status.text().contains("已索引 1 项"),
        "index published for the confirmed source",
    );
    let stored = Store::from_environment().unwrap().roots(space).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].path, secondary);
    assert!(hint.text().contains("搜索正文"));
    query.set_text("maplecheckpoint");
    until(|| submit.is_sensitive(), "local lexical search enabled");
    submit.emit_clicked();
    until(
        || hits.row_at_index(0).is_some(),
        "newly indexed document appeared in Knowledge",
    );
    assert!(hits.row_at_index(1).is_none());
    assert_eq!(
        fs::read_to_string(secondary.join("secondary.txt")).unwrap(),
        secondary_payload
    );
    assert_eq!(
        fs::read_to_string(source.join("evidence.txt")).unwrap(),
        payload
    );
    action("win.files-mode");
    until(
        || file_view.is_mapped(),
        "returned to the secondary file tab",
    );
    window.close();
    println!(
        "Native Knowledge first use: explicit folder confirmation, local index, exact hit and return verified"
    );
}

#[test]
#[ignore = "requires an isolated native display and XDG data directory"]
fn native_knowledge_source_browser_keyboard_create_and_root_removal() {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG_DATA_HOME"));
    assert!(data.starts_with(std::env::temp_dir()));
    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", false);

    let source = data.join(format!("jwm-knowledge-browse-{}", std::process::id()));
    let nested = source.join("guides");
    let ignored = source.join("node_modules");
    fs::create_dir_all(&nested).unwrap();
    fs::create_dir_all(&ignored).unwrap();
    let note_body = "# Architecture Guide\n\nKnowledge source browser opens this note directly.\n";
    fs::write(nested.join("arch.md"), note_body).unwrap();
    fs::write(source.join("main.rs"), "fn main() {}\n").unwrap();
    fs::write(ignored.join("skip.md"), "ignored dependency\n").unwrap();
    std::thread::sleep(Duration::from_millis(30));
    let recent_body = "Most recently added source opens before any search.\n";
    fs::write(source.join("recent.txt"), recent_body).unwrap();

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.KnowledgeBrowseAcceptance")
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
    let named = |name| find(widget, &|child: &gtk::Widget| child.widget_name() == name).unwrap();
    let action = |name| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();

    let panel = named("jwm-files-knowledge");
    let kb_button: gtk::Button = named("jwm-files-knowledge-button").downcast().unwrap();
    assert!(kb_button.is_visible());

    // Toggle into Knowledge mode via win.toggle-knowledge (Alt+K).
    action("win.toggle-knowledge");
    let spaces: gtk::ComboBoxText = named("jwm-knowledge-spaces").downcast().unwrap();
    let space_name: gtk::Entry = named("jwm-knowledge-space-name").downcast().unwrap();
    let collection_name: gtk::Entry = named("jwm-knowledge-collection-name").downcast().unwrap();
    let collections: gtk::ComboBoxText = named("jwm-knowledge-collections").downcast().unwrap();
    let pick: gtk::Button = named("jwm-knowledge-use-current-folder")
        .downcast()
        .unwrap();
    let add: gtk::Button = named("jwm-knowledge-add").downcast().unwrap();
    let roots: gtk::ComboBoxText = named("jwm-knowledge-roots").downcast().unwrap();
    let remove_root: gtk::Button = named("jwm-knowledge-remove-root").downcast().unwrap();
    let browse_toggle: gtk::ToggleButton = named("jwm-knowledge-mode-browse").downcast().unwrap();
    let source_filter: gtk::Entry = named("jwm-knowledge-source-filter").downcast().unwrap();
    let source_files: gtk::ListBox = named("jwm-knowledge-source-files").downcast().unwrap();
    let source_kind: gtk::ComboBoxText = named("jwm-knowledge-source-kind").downcast().unwrap();
    let source_sort: gtk::ComboBoxText = named("jwm-knowledge-source-sort").downcast().unwrap();
    let source_preview = named("jwm-knowledge-source-preview");
    let documents: gtk::ListBox = named("jwm-knowledge-documents").downcast().unwrap();
    let reader: gtk::TextView = named("jwm-knowledge-reader").downcast().unwrap();
    let status: gtk::Label = named("jwm-knowledge-status").downcast().unwrap();

    let create_space: gtk::Button = named("jwm-knowledge-create-space").downcast().unwrap();
    let preview_has = |expected: &str| {
        find(&source_preview, &|text: &gtk::TextView| {
            let buffer = text.buffer();
            buffer
                .text(&buffer.start_iter(), &buffer.end_iter(), false)
                .contains(expected)
        })
        .is_some()
    };
    // Toggling into Knowledge mode immediately creates the default space, attaches the
    // current directory, lists its files (skipping node_modules), and previews the newest file.
    until(
        || {
            panel.is_mapped()
                && create_space.is_sensitive()
                && spaces.active_text().as_deref() == Some(auto_attach::DEFAULT_SPACE_NAME)
                && browse_toggle.is_active()
                && source_files.row_at_index(2).is_some()
                && source_files.row_at_index(3).is_none()
                && preview_has(recent_body.trim())
        },
        "Knowledge mode auto-attaches current directory and previews the newest file",
    );
    // Empty submit shows validation hint instead of failing silently.
    space_name.emit_activate();
    until(
        || status.text().contains("请输入知识空间名称"),
        "empty space name hint shown",
    );

    // Pressing Enter creates a space and a collection.
    space_name.set_text("Workspace KB");
    space_name.emit_activate();
    until(
        || spaces.active_text().as_deref() == Some("Workspace KB") && pick.is_sensitive(),
        "space created via Enter key",
    );
    collection_name.set_text("Design");
    collection_name.emit_activate();
    until(
        || collections.active_text().as_deref() == Some("Design"),
        "collection created via Enter key",
    );

    // Attach current folder (works even if background file scan is still in progress).
    pick.emit_clicked();
    until(|| add.is_visible() && add.is_sensitive(), "folder staged");
    add.emit_clicked();
    until(
        || roots.active() == Some(1) && remove_root.is_sensitive(),
        "source root attached and removable",
    );

    // The source landing page opens populated, with the newest source previewed.
    until(
        || {
            browse_toggle.is_active()
                && source_files.row_at_index(2).is_some()
                && source_files.row_at_index(3).is_none()
        },
        "default source browser lists files and skips node_modules without a search",
    );
    assert_eq!(source_kind.active_id().as_deref(), Some("all"));
    assert_eq!(source_sort.active_id().as_deref(), Some("recently-added"));
    let first = source_files.row_at_index(0).unwrap();
    assert!(
        find(first.upcast_ref(), &|label: &gtk::Label| label.text()
            == "recent.txt")
        .is_some()
    );
    until(
        || preview_has(recent_body.trim()),
        "newest file has a read-only preview before collection",
    );
    let store = Store::from_environment().unwrap();
    let space = store
        .spaces()
        .unwrap()
        .into_iter()
        .find(|(_, label)| label == "Workspace KB")
        .unwrap()
        .0;
    assert!(store.documents(space, None).unwrap().is_empty());

    source_kind.set_active_id(Some("markdown"));
    until(
        || {
            source_files.row_at_index(0).is_some()
                && source_files.row_at_index(1).is_none()
                && preview_has("Knowledge source browser opens this note directly.")
        },
        "Markdown category narrows files and updates the automatic preview",
    );
    assert!(store.documents(space, None).unwrap().is_empty());

    source_kind.set_active_id(Some("all"));
    source_filter.set_text("arch");
    until(
        || source_files.row_at_index(0).is_some() && source_files.row_at_index(1).is_none(),
        "source browser filters by filename",
    );
    action("win.files-mode");
    until(
        || !panel.is_mapped(),
        "file browser opens from the source landing page",
    );
    action("win.knowledge");
    until(
        || {
            panel.is_mapped()
                && browse_toggle.is_active()
                && source_filter.text() == "arch"
                && source_kind.active_id().as_deref() == Some("all")
                && source_sort.active_id().as_deref() == Some("recently-added")
                && source_files.selected_row().is_some()
                && preview_has("Knowledge source browser opens this note directly.")
        },
        "source filters, selection, and preview survive a return from Files mode",
    );
    let row = source_files.row_at_index(0).unwrap();
    assert_eq!(source_files.selected_row(), Some(row.clone()));
    source_files.emit_by_name::<()>("row-activated", &[&row]);
    let buffer = reader.buffer();
    until(
        || {
            buffer.text(&buffer.start_iter(), &buffer.end_iter(), false) == note_body
                && documents.row_at_index(0).is_some()
        },
        "clicking source file collects and opens it in reader",
    );

    // Remove the selected source root and confirm original files remain untouched.
    remove_root.emit_clicked();
    let confirm_dialog = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|win| win.downcast::<gtk::Dialog>().ok())
            .find(|dialog| {
                dialog.widget_name() == "jwm-knowledge-confirm-root-removal" && dialog.is_mapped()
            })
    };
    until(
        || confirm_dialog().is_some(),
        "root removal confirmation dialog mapped",
    );
    confirm_dialog()
        .unwrap()
        .response(gtk::ResponseType::Accept);
    until(
        || {
            roots.active() == Some(0)
                && !remove_root.is_sensitive()
                && status.text().contains("已从当前知识空间移除来源目录")
        },
        "source root revoked",
    );
    assert!(nested.join("arch.md").exists());

    // Toggle back to Files mode via win.toggle-knowledge.
    action("win.toggle-knowledge");
    until(|| !panel.is_mapped(), "returned to Files mode via toggle");
    window.close();
}

#[test]
#[ignore = "requires an isolated native display, GTK media backend, XDG profile, and ffmpeg"]
fn native_knowledge_media_preview_plays_without_collection_and_stops_on_selection() {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG_DATA_HOME"));
    assert!(data.starts_with(std::env::temp_dir()));
    let source = data.join(format!("jwm-media-preview-{}", std::process::id()));
    fs::create_dir_all(&source).unwrap();
    let note_body = "Switching to this text releases the active media preview.\n";
    fs::write(source.join("readme.txt"), note_body).unwrap();
    const SAMPLE_RATE: u32 = 48_000;
    const CHANNELS: u16 = 2;
    const FRAME_BYTES: u16 = CHANNELS * 2;
    const PCM_BYTES: u32 = 8 * SAMPLE_RATE * FRAME_BYTES as u32;
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + PCM_BYTES).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16_u32.to_le_bytes());
    wav.extend(1_u16.to_le_bytes());
    wav.extend(CHANNELS.to_le_bytes());
    wav.extend(SAMPLE_RATE.to_le_bytes());
    wav.extend((SAMPLE_RATE * FRAME_BYTES as u32).to_le_bytes());
    wav.extend(FRAME_BYTES.to_le_bytes());
    wav.extend(16_u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(PCM_BYTES.to_le_bytes());
    wav.resize(44 + PCM_BYTES as usize, 0);
    fs::write(source.join("sample.wav"), wav).unwrap();
    let video = source.join("sample.mp4");
    let encoded = std::process::Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=96x64:r=10",
            "-t",
            "4",
            "-an",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&video)
        .output()
        .expect("ffmpeg media fixture encoder");
    assert!(
        encoded.status.success(),
        "video fixture encoding failed: {}",
        String::from_utf8_lossy(&encoded.stderr)
    );

    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", false);
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Inline media preview").unwrap();
    let identity = jwm_knowledge::local_source::root_identity(&source).unwrap();
    store
        .allow_root(space, &source, &identity.key_bytes())
        .unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.KnowledgeMediaPreviewAcceptance")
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
    let action = |name| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    action("win.knowledge");
    let kind: gtk::ComboBoxText = named("jwm-knowledge-source-kind").downcast().unwrap();
    let preview = named("jwm-knowledge-source-preview");
    let media = find(&preview, &|_: &gtk::Video| true).expect("inline media preview surface");
    let play: gtk::Button = named("jwm-knowledge-source-preview-media-play")
        .downcast()
        .unwrap();
    until(
        || kind.is_sensitive() && kind.is_mapped(),
        "source landing page ready",
    );
    kind.set_active_id(Some("audio"));
    until(
        || media.media_stream().is_some(),
        "audio source connected without collection",
    );
    let audio = media.media_stream().unwrap();
    assert!(!audio.is_playing());
    assert!(store.documents(space, None).unwrap().is_empty());
    audio.set_muted(true);
    assert!(play.is_sensitive());
    play.emit_clicked();
    until(
        || {
            assert!(
                audio.error().is_none(),
                "audio media error: {:?}",
                audio.error()
            );
            audio.is_prepared() && audio.is_playing() && audio.timestamp() > 100_000
        },
        "audio decoder prepares and plays inside preview",
    );
    assert!(audio.has_audio());
    assert!(!audio.has_video());
    assert!(audio.duration() >= 7_000_000);
    play.emit_clicked();
    until(|| !audio.is_playing(), "audio preview pauses");
    assert!(audio.is_seekable());
    audio.seek(3_000_000);
    until(
        || !audio.is_seeking() && (audio.timestamp() - 3_000_000).abs() < 250_000,
        "audio preview seeks to the requested position",
    );
    play.emit_clicked();
    until(|| audio.is_playing(), "audio resumes before source change");

    kind.set_active_id(Some("text"));
    until(
        || {
            let text_ready = find(&preview, &|text: &gtk::TextView| {
                let buffer = text.buffer();
                buffer.text(&buffer.start_iter(), &buffer.end_iter(), false) == note_body
            })
            .is_some();
            text_ready && !audio.is_playing() && media.media_stream().is_none()
        },
        "selecting a text file stops and detaches the previous audio stream",
    );
    assert!(store.documents(space, None).unwrap().is_empty());
    kind.set_active_id(Some("video"));
    until(
        || media.media_stream().is_some(),
        "video source connected without collection",
    );
    let video = media.media_stream().unwrap();
    assert!(!video.is_playing());
    video.set_muted(true);
    assert!(play.is_sensitive());
    play.emit_clicked();
    until(
        || {
            assert!(
                video.error().is_none(),
                "video media error: {:?}",
                video.error()
            );
            video.is_prepared()
                && video.has_video()
                && video.is_playing()
                && video.timestamp() > 100_000
        },
        "video decoder prepares and plays inside preview",
    );
    assert_eq!(video.intrinsic_width(), 96);
    assert_eq!(video.intrinsic_height(), 64);
    until(
        || {
            let snapshot = gtk::Snapshot::new();
            video.snapshot(&snapshot, 96.0, 64.0);
            let Some(node) = snapshot.to_node() else {
                return false;
            };
            let texture = window.renderer().unwrap().render_texture(&node, None);
            let mut pixels = vec![0; texture.width() as usize * texture.height() as usize * 4];
            texture.download(&mut pixels, texture.width() as usize * 4);
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[0] > 180 && pixel[1] < 80 && pixel[2] < 80)
        },
        "decoded blue video frame renders through the GTK preview surface",
    );
    assert!(store.documents(space, None).unwrap().is_empty());
    action("win.files-mode");
    until(
        || !video.is_playing() && media.media_stream().is_none(),
        "leaving Knowledge stops and detaches video playback",
    );
    window.close();
}

#[test]
#[ignore = "requires an isolated native display and XDG data directory"]
fn native_source_saved_view_restores_filter_and_opens_comparison() {
    use crate::find_selection_acceptance::assert_filter_busy as assert_busy;
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG_DATA_HOME"));
    assert!(data.starts_with(std::env::temp_dir()));
    gtk::init().unwrap();
    let source = data.join(format!("jwm-native-source-views-{}", std::process::id()));
    let reports = source.join("runs/reports");
    fs::create_dir_all(&reports).unwrap();
    fs::write(
        reports.join("report-a.md"),
        "# Summary\n\nprevious metric\n",
    )
    .unwrap();
    fs::write(reports.join("report-b.md"), "# Summary\n\nnext metric\n").unwrap();
    fs::write(source.join("decoy.txt"), "Outside active filters\n").unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Runs").unwrap();
    let identity = jwm_knowledge::local_source::root_identity(&source).unwrap();
    store
        .allow_root(space, &source, &identity.key_bytes())
        .unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.NativeSourceViewsAcceptance")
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
    window.set_default_size(1280, 850);
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    let named = |name| {
        find(window.upcast_ref(), &|child: &gtk::Widget| {
            child.widget_name() == name
        })
        .unwrap()
    };
    let kind: gtk::ComboBoxText = named("jwm-knowledge-source-kind").downcast().unwrap();
    let input: gtk::Entry = named("jwm-knowledge-source-filter").downcast().unwrap();
    let views: gtk::Button = named("jwm-knowledge-source-views").downcast().unwrap();
    let rows: gtk::ListBox = named("jwm-knowledge-source-files").downcast().unwrap();
    until(
        || views.is_sensitive() && rows.row_at_index(2).is_some(),
        "loaded source catalog",
    );
    kind.set_active_id(Some("markdown"));
    input.set_text("dir:reports");
    let ready = || rows.row_at_index(1).is_some() && rows.row_at_index(2).is_none();
    until(ready, "directory term and format filters agree");

    let views_dialog = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|window| window.downcast::<gtk::Dialog>().ok())
            .find(|dialog| {
                dialog.widget_name() == "jwm-knowledge-source-saved-views" && dialog.is_mapped()
            })
    };
    views.emit_clicked();
    until(|| views_dialog().is_some(), "saved view dialog opened");
    let dialog = views_dialog().unwrap();
    let name = find(dialog.upcast_ref(), &|entry: &gtk::Entry| {
        entry.widget_name() == "jwm-knowledge-source-saved-view-name"
    })
    .unwrap();
    name.set_text("Reports only");
    dialog.response(gtk::ResponseType::Other(1));
    until(
        || {
            store
                .source_views(space)
                .is_ok_and(|views| views.len() == 1)
        },
        "view persisted in the active space",
    );

    kind.set_active_id(Some("text"));
    input.set_text("decoy");
    until(
        || views.is_sensitive() && rows.row_at_index(0).is_some() && rows.row_at_index(1).is_none(),
        "changed current filters",
    );
    views.emit_clicked();
    until(|| views_dialog().is_some(), "saved view reopened");
    views_dialog().unwrap().response(gtk::ResponseType::Apply);
    until(
        || {
            kind.active_id().as_deref() == Some("markdown")
                && input.text() == "dir:reports"
                && ready()
        },
        "restored saved filters",
    );

    let compare_button: gtk::Button = named("jwm-knowledge-source-compare").downcast().unwrap();
    until(
        || compare_button.is_mapped(),
        "source preview toolbar ready",
    );
    compare_button.emit_clicked();
    let comparison = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|window| window.downcast::<gtk::Window>().ok())
            .find(|window| window.title().as_deref() == Some("同屏对比") && window.is_mapped())
    };
    until(|| comparison().is_some(), "two-pane comparison opened");
    let compare = comparison().unwrap();
    let diff = find(compare.upcast_ref(), &|button: &gtk::ToggleButton| {
        button.widget_name() == "jwm-knowledge-comparison-difference"
    })
    .unwrap();
    diff.set_active(true);
    until(
        || {
            find(compare.upcast_ref(), &|text: &gtk::TextView| {
                let buffer = text.buffer();
                let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
                text.contains("− ")
                    && text.contains("+ ")
                    && text.contains("previous metric")
                    && text.contains("next metric")
            })
            .is_some()
        },
        "verified source texts are compared line by line",
    );
    assert!(store.documents(space, None).unwrap().is_empty());
    compare.close();
    assert!(compare.transient_for().is_none());
    // Both loads are pending. Retaining the GTK window must not keep a
    // closed comparison busy or allow it to publish new content.
    compare_button.emit_clicked();
    let pending = comparison().unwrap();
    let page = find(pending.upcast_ref(), &|widget: &gtk::Box| {
        widget.widget_name() == "jwm-knowledge-source-preview"
    })
    .unwrap();
    assert_busy(&page, true);
    pending.destroy();
    assert!(pending.transient_for().is_none());
    assert_busy(&page, false);
    window.close();
}

#[test]
#[ignore = "requires isolated GTK, FFmpeg, and the GTK media backend"]
fn native_comparison_timelines_play_seek_and_lock_together() {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG_DATA_HOME"));
    assert!(data.starts_with(std::env::temp_dir()));
    gtk::init().unwrap();
    let source = data.join(format!("jwm-comparison-timeline-{}", std::process::id()));
    fs::create_dir_all(&source).unwrap();
    for (name, color) in [("left.mp4", "red"), ("right.mp4", "blue")] {
        let input = format!("color={color}:s=96x64:r=25");
        let output = std::process::Command::new("ffmpeg")
            .args([
                "-v", "error", "-f", "lavfi", "-i", &input, "-t", "5", "-an", "-c:v", "libx264",
                "-pix_fmt", "yuv420p",
            ])
            .arg(source.join(name))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Media review").unwrap();
    let identity = jwm_knowledge::local_source::root_identity(&source).unwrap();
    store
        .allow_root(space, &source, &identity.key_bytes())
        .unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.KnowledgeTimelineAcceptance")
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
    window.set_default_size(1280, 820);
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    let compare = find(window.upcast_ref(), &|button: &gtk::Button| {
        button.widget_name() == "jwm-knowledge-source-compare"
    })
    .unwrap();
    until(|| compare.is_mapped(), "source comparison control ready");
    compare.emit_clicked();
    let dialog = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|window| window.downcast::<gtk::Window>().ok())
            .find(|window| window.title().as_deref() == Some("同屏对比") && window.is_mapped())
    };
    until(|| dialog().is_some(), "comparison window mapped");
    let dialog = dialog().unwrap();
    let play = find(dialog.upcast_ref(), &|button: &gtk::Button| {
        button.widget_name() == "jwm-knowledge-compare-sync-play"
    })
    .unwrap();
    let scale = find(dialog.upcast_ref(), &|scale: &gtk::Scale| {
        scale.widget_name() == "jwm-knowledge-compare-timeline"
    })
    .unwrap();
    let panes = find(dialog.upcast_ref(), &|pane: &gtk::Paned| {
        pane.start_child()
            .is_some_and(|child| child.widget_name() == "jwm-knowledge-source-preview")
    })
    .unwrap();
    let left = find(&panes.start_child().unwrap(), &|_: &gtk::Video| true).unwrap();
    let right = find(&panes.end_child().unwrap(), &|_: &gtk::Video| true).unwrap();
    until(
        || play.is_mapped() && play.is_sensitive(),
        "two media streams connected",
    );
    let left = left.media_stream().unwrap();
    let right = right.media_stream().unwrap();
    play.emit_clicked();
    until(
        || left.timestamp() > 200_000 && right.timestamp() > 200_000 && scale.is_sensitive(),
        "both timelines decode and advance",
    );
    let rate = find(dialog.upcast_ref(), &|choice: &gtk::ComboBoxText| {
        choice.widget_name() == "jwm-knowledge-compare-rate"
    })
    .unwrap();
    rate.set_active_id(Some("2"));
    until(
        || {
            [left.clone(), right.clone()]
                .iter()
                .all(|stream| stream.property::<f64>("playback-rate") == 2.0)
        },
        "comparison speed control changes both media segments",
    );
    rate.set_active_id(Some("1"));
    until(
        || {
            [left.clone(), right.clone()]
                .iter()
                .all(|stream| stream.property::<f64>("playback-rate") == 1.0)
        },
        "comparison speed returns to one times on both streams",
    );
    play.emit_clicked();
    until(
        || !left.is_playing() && !right.is_playing(),
        "both streams paused",
    );
    scale.set_value(1.50);
    until(
        || {
            [left.clone(), right.clone()].iter().all(|stream| {
                !stream.is_seeking() && (stream.timestamp() - 1_500_000).abs() <= 120_000
            })
        },
        "shared timeline jumps both streams",
    );
    left.seek(2_750_000);
    until(
        || {
            [left.clone(), right.clone()].iter().all(|stream| {
                !stream.is_seeking() && (stream.timestamp() - 2_750_000).abs() <= 120_000
            })
        },
        "a manual seek mirrors to the second stream",
    );
    let capture = find(dialog.upcast_ref(), &|button: &gtk::Button| {
        button.widget_name() == "jwm-knowledge-compare-capture"
    })
    .unwrap();
    assert!(capture.is_sensitive());
    assert!(store.documents(space, None).unwrap().is_empty());
    dialog.close();
    window.close();
}

#[test]
#[ignore = "requires isolated XDG data and a native display"]
fn native_compare_basket_keeps_pinned_sources_across_filters() {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG_DATA_HOME"));
    assert!(data.starts_with(std::env::temp_dir()));
    gtk::init().unwrap();
    let root = data.join(format!("jwm-compare-basket-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("first.txt"), "First pinned text").unwrap();
    fs::write(root.join("second.txt"), "Second pinned text").unwrap();
    fs::write(root.join("other.txt"), "Unrelated visible file").unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Pinned comparison").unwrap();
    let identity = jwm_knowledge::local_source::root_identity(&root).unwrap();
    store
        .allow_root(space, &root, &identity.key_bytes())
        .unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.CompareBasketAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &root,
        &root,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    window.set_default_size(1280, 820);
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    let filter = find(window.upcast_ref(), &|entry: &gtk::Entry| {
        entry.widget_name() == "jwm-knowledge-source-filter"
    })
    .unwrap();
    let pin = find(window.upcast_ref(), &|button: &gtk::Button| {
        button.widget_name() == "jwm-knowledge-source-compare-pin"
    })
    .unwrap();
    let compare = find(window.upcast_ref(), &|button: &gtk::Button| {
        button.widget_name() == "jwm-knowledge-compare-basket-open"
    })
    .unwrap();
    let title = find(window.upcast_ref(), &|label: &gtk::Label| {
        label.widget_name() == "jwm-knowledge-source-preview-title"
    })
    .unwrap();
    for name in ["first.txt", "second.txt"] {
        filter.set_text(name);
        until(
            || pin.is_mapped() && title.text() == name,
            "requested source is in preview",
        );
        pin.emit_clicked();
    }
    filter.set_text("other.txt");
    until(
        || title.text() == "other.txt" && compare.is_sensitive(),
        "unrelated filter leaves both pins available",
    );
    compare.emit_clicked();
    let compare_window = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|item| item.downcast::<gtk::Window>().ok())
            .find(|item| item.is_mapped() && item.title().as_deref() == Some("同屏对比"))
    };
    until(
        || compare_window().is_some(),
        "pinned comparison window opened",
    );
    let compare_window = compare_window().unwrap();
    until(
        || {
            ["first.txt", "second.txt"].iter().all(|name| {
                find(compare_window.upcast_ref(), &|label: &gtk::Label| {
                    label.widget_name() == "jwm-knowledge-source-preview-title"
                        && label.text() == *name
                })
                .is_some()
            })
        },
        "comparison shows the pinned pair rather than the current filter",
    );
    compare_window.close();
    assert!(store.documents(space, None).unwrap().is_empty());
    window.close();
}

#[test]
#[ignore = "requires an isolated native display and XDG profile"]
fn native_project_picker_matches_notes_and_opens_builtin_view() {
    use crate::find_selection_acceptance::assert_filter_busy;
    use jwm_knowledge::store::{AssetLabel, SourceMarkPatch};
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG data"));
    assert!(data.starts_with(std::env::temp_dir()));
    gtk::init().unwrap();
    let root = data.join(format!("jwm-project-picker-{}", std::process::id()));
    let extra = std::env::var("JWM_KNOWLEDGE_PROJECT_TEST_COUNT")
        .ok()
        .map(|n| n.parse::<u32>().unwrap())
        .unwrap_or(80);
    assert!((80..=10_000).contains(&extra));
    for index in 0..extra {
        let folder = root.join(format!("Project-{index:05}"));
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("report.txt"), "Project report").unwrap();
    }
    for project in ["Alpha", "Beta", "Gamma"] {
        fs::create_dir_all(root.join(project)).unwrap();
        fs::write(
            root.join(project).join("summary.md"),
            format!("# {project}\n"),
        )
        .unwrap();
    }
    fs::write(
        root.join("Gamma/chart.canvas.tsx"),
        "export default () => <p>Chart</p>;",
    )
    .unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Project search").unwrap();
    let identity = jwm_knowledge::local_source::root_identity(&root).unwrap();
    store
        .allow_root(space, &root, &identity.key_bytes())
        .unwrap();
    let saved_root = store.roots(space).unwrap().remove(0);
    store
        .set_source_mark(
            space,
            &saved_root,
            &root.join("Alpha"),
            SourceMarkPatch {
                starred: Some(true),
                note: Some("Torque sweep phase".into()),
                ..SourceMarkPatch::default()
            },
        )
        .unwrap();
    store
        .set_source_mark(
            space,
            &saved_root,
            &root.join("Beta/summary.md"),
            SourceMarkPatch {
                label: Some(AssetLabel::Important),
                ..SourceMarkPatch::default()
            },
        )
        .unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.KnowledgeProjectPickerAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &root,
        &root,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    window.set_default_size(1280, 850);
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    let picker_button = find(window.upcast_ref(), &|button: &gtk::Button| {
        button.widget_name() == "jwm-knowledge-find-project"
    })
    .unwrap();
    let project = find(window.upcast_ref(), &|combo: &gtk::DropDown| {
        combo.widget_name() == "jwm-knowledge-source-project"
    })
    .unwrap();
    until(
        || {
            project
                .model()
                .is_some_and(|model| model.n_items() == extra + 4)
        },
        "projects populated from the source catalog",
    );
    let last = root.join(format!("Project-{:05}", extra - 1));
    let report = display_path(&last.join("report.txt"));
    project.set_selected(extra + 3);
    let source_rows = find(window.upcast_ref(), &|list: &gtk::ListBox| {
        list.widget_name() == "jwm-knowledge-source-files"
    })
    .unwrap();
    until(
        || {
            source_rows.is_sensitive()
                && source_rows
                    .row_at_index(0)
                    .is_some_and(|row| row.tooltip_text().as_deref() == Some(report.as_str()))
        },
        "last project displayed",
    );
    let dialog = |name: &str| {
        gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|item| item.downcast::<gtk::Dialog>().ok())
            .find(|item| item.widget_name() == name && item.is_mapped())
    };
    let started = Instant::now();
    picker_button.emit_clicked();
    let open = started.elapsed();
    until(
        || dialog("jwm-knowledge-project-dialog").is_some(),
        "project finder mapped",
    );
    let picker = dialog("jwm-knowledge-project-dialog").unwrap();
    let rows = find(picker.upcast_ref(), &|list: &gtk::ListBox| {
        list.widget_name() == "jwm-knowledge-project-results"
    })
    .unwrap();
    until(
        || rows.is_sensitive() && rows.selected_row().is_some(),
        "active project selected",
    );
    let restored = rows.selected_row().unwrap().tooltip_text().unwrap();
    let ready = started.elapsed();
    let query = find(picker.upcast_ref(), &|entry: &gtk::SearchEntry| {
        entry.widget_name() == "jwm-knowledge-project-search"
    })
    .unwrap();
    let started = Instant::now();
    let needle = "project-00007";
    for end in 1..=needle.len() {
        query.set_text(&needle[..end]);
    }
    let input = started.elapsed();
    assert!(!rows.is_sensitive());
    assert_filter_busy(&rows, true);
    picker.response(gtk::ResponseType::Accept);
    assert!(picker.is_mapped());
    until(
        || rows.is_sensitive() && rows.row_at_index(0).is_some() && rows.row_at_index(1).is_none(),
        "project search reduced to one row",
    );
    assert_filter_busy(&rows, false);
    assert_eq!(
        rows.row_at_index(0).unwrap().tooltip_text().unwrap(),
        display_path(&root.join("Project-00007"))
    );
    eprintln!(
        "project-picker {extra} open={open:?} ready={ready:?} input={input:?} filtered={:?} restored={restored}",
        started.elapsed()
    );
    query.set_text("");
    let focused = find(picker.upcast_ref(), &|button: &gtk::CheckButton| {
        button.widget_name() == "jwm-knowledge-project-focused"
    })
    .unwrap();
    focused.set_active(true);
    until(
        || rows.row_at_index(1).is_some() && rows.row_at_index(2).is_none(),
        "project flag and marked child count toward focus",
    );
    let retired = rows.row_at_index(1).unwrap();
    query.set_text("Beta");
    query.emit_activate();
    query.set_text("sweep torque");
    until(
        || rows.row_at_index(0).is_some() && rows.row_at_index(1).is_none(),
        "note terms narrow the project choices",
    );
    rows.emit_by_name::<()>("row-activated", &[&retired]);
    eprintln!(
        "project-picker retired activation ignored={}",
        picker.is_mapped()
    );
    assert_eq!(
        restored,
        display_path(&last),
        "opening the picker changed the project"
    );
    assert!(picker.is_mapped(), "an old row activated a new project");
    query.set_text("torque sweep");
    query.emit_activate();
    assert!(picker.is_mapped());
    until(
        || {
            project
                .selected_item()
                .and_downcast::<gtk::StringObject>()
                .is_some_and(|item| item.string().starts_with("Alpha"))
        },
        "note match opens the exact project",
    );
    picker_button.emit_clicked();
    until(
        || dialog("jwm-knowledge-project-dialog").is_some(),
        "project picker reopens",
    );
    let second = dialog("jwm-knowledge-project-dialog").unwrap();
    let results = find(second.upcast_ref(), &|list: &gtk::ListBox| {
        list.widget_name() == "jwm-knowledge-project-results"
    })
    .unwrap();
    let search = find(second.upcast_ref(), &|entry: &gtk::SearchEntry| {
        entry.widget_name() == "jwm-knowledge-project-search"
    })
    .unwrap();
    search.set_text("Beta");
    search.emit_activate();
    assert_filter_busy(&results, true);
    second.response(gtk::ResponseType::Cancel);
    assert_filter_busy(&results, false);
    assert_eq!(project.selected(), 1);
    let views = find(window.upcast_ref(), &|button: &gtk::Button| {
        button.widget_name() == "jwm-knowledge-source-views"
    })
    .unwrap();
    views.emit_clicked();
    until(
        || dialog("jwm-knowledge-source-saved-views").is_some(),
        "source views opened without saved views",
    );
    let presets = dialog("jwm-knowledge-source-saved-views").unwrap();
    let canvas = find(presets.upcast_ref(), &|button: &gtk::Button| {
        button.widget_name() == "jwm-knowledge-view-preset-canvas"
    })
    .unwrap();
    canvas.emit_clicked();
    let rows = find(window.upcast_ref(), &|list: &gtk::ListBox| {
        list.widget_name() == "jwm-knowledge-source-files"
    })
    .unwrap();
    until(
        || {
            rows.row_at_index(0).is_some_and(|row| {
                find(row.upcast_ref(), &|label: &gtk::Label| {
                    label.text() == "chart.canvas.tsx"
                })
                .is_some()
            }) && rows.row_at_index(1).is_none()
        },
        "preset restores all projects and filters Canvas",
    );
    assert!(store.source_views(space).unwrap().is_empty());
    window.close();
}

#[test]
#[ignore = "requires an isolated native display and XDG data directory"]
fn native_project_picker_disambiguates_roots_and_native_names() {
    use std::os::unix::ffi::OsStrExt;
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    assert!(data.starts_with(std::env::temp_dir()));
    let left = data.join("Left Library");
    let right = data.join("Right Library");
    let raw = left.join(OsStr::from_bytes(b"memo-\x80"));
    let literal = left.join(r"memo-\x80");
    let quote = left.join("Ray's");
    let replacement = left.join("memo-�");
    let first = left.join("Review");
    let second = right.join("Review");
    for project in [&raw, &literal, &quote, &replacement, &first, &second] {
        fs::create_dir_all(project).unwrap();
        fs::write(project.join("report.txt"), "report").unwrap();
    }
    gtk::init().unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Duplicate projects").unwrap();
    for root in [&left, &right] {
        let identity = jwm_knowledge::local_source::root_identity(root).unwrap();
        store
            .allow_root(space, root, &identity.key_bytes())
            .unwrap();
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.ProjectNamesAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &left,
        &left,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    let roots = find(window.upcast_ref(), &|widget: &gtk::ComboBoxText| {
        widget.widget_name() == "jwm-knowledge-roots"
    })
    .unwrap();
    let projects = find(window.upcast_ref(), &|widget: &gtk::DropDown| {
        widget.widget_name() == "jwm-knowledge-source-project"
    })
    .unwrap();
    let model = projects.model().and_downcast::<gtk::StringList>().unwrap();
    let picker = find(window.upcast_ref(), &|widget: &gtk::Button| {
        widget.widget_name() == "jwm-knowledge-find-project"
    })
    .unwrap();
    let source = find(window.upcast_ref(), &|widget: &gtk::ListBox| {
        widget.widget_name() == "jwm-knowledge-source-files"
    })
    .unwrap();
    until(|| model.n_items() == 6, "initial source directories");
    assert!(source.row_at_index(0).is_some());
    roots.set_active(Some(0));
    picker.emit_clicked();
    assert!(
        !gtk::Window::list_toplevels()
            .into_iter()
            .any(|widget| widget.widget_name() == "jwm-knowledge-project-dialog"),
        "the old root's projects were still actionable"
    );
    assert!(!picker.is_sensitive() && source.row_at_index(0).is_none());
    until(
        || roots.active() == Some(0) && model.n_items() == 7,
        "both root inventories",
    );
    assert!(picker.is_sensitive());
    picker.emit_clicked();
    let dialog = gtk::Window::list_toplevels()
        .into_iter()
        .find(|widget| widget.widget_name() == "jwm-knowledge-project-dialog")
        .unwrap();
    let list = find(&dialog, &|widget: &gtk::ListBox| {
        widget.widget_name() == "jwm-knowledge-project-results"
    })
    .unwrap();
    let query = find(&dialog, &|widget: &gtk::SearchEntry| {
        widget.widget_name() == "jwm-knowledge-project-search"
    })
    .unwrap();
    let matches = |text: &str| {
        query.set_text(text);
        until(|| list.is_sensitive(), "project query complete");
        (0..6)
            .filter_map(|index| list.row_at_index(index))
            .map(|row| row.tooltip_text().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        matches("review"),
        [display_path(&first), display_path(&second)]
    );
    let visible_roots = [0, 1].map(|index| {
        let root = if index == 0 {
            "Left Library"
        } else {
            "Right Library"
        };
        find(
            list.row_at_index(index).unwrap().upcast_ref(),
            &|label: &gtk::Label| label.text().contains(root),
        )
        .is_some()
    });
    assert_eq!(visible_roots, [true; 2]);
    assert_eq!(matches(r"\x80"), [display_path(&raw)]);
    assert_eq!(matches("Ray's"), [display_path(&quote)]);
    assert_eq!(matches(r"Ray\'s"), [display_path(&quote)]);
    assert_eq!(matches(r"\\x80"), [display_path(&literal)]);
    assert_eq!(matches("�"), [display_path(&replacement)]);
    query.set_text("right review");
    query.emit_activate();
    until(|| !dialog.is_mapped(), "exact duplicate project opened");
    let selected = projects
        .selected_item()
        .and_downcast::<gtk::StringObject>()
        .unwrap();
    assert!(selected.string().contains("Right Library"));
    let report = display_path(&second.join("report.txt"));
    until(
        || {
            source.is_sensitive()
                && source
                    .row_at_index(0)
                    .is_some_and(|row| row.tooltip_text().as_deref() == Some(report.as_str()))
                && source.row_at_index(1).is_none()
        },
        "opening the right project lists only its own report",
    );
    window.close();
}

#[test]
#[ignore = "requires an isolated native display and XDG data directory"]
fn native_knowledge_auto_attaches_current_path_and_loads_previews() {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG_DATA_HOME"));
    assert!(data.starts_with(std::env::temp_dir()));
    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", false);

    let fixture = data.join(format!("jwm-auto-attach-native-{}", std::process::id()));
    let folder_a = fixture.join("folder-a");
    let nested = folder_a.join("nested");
    let git_repo = fixture.join("git-only-repo");
    fs::create_dir_all(&nested).unwrap();
    fs::create_dir_all(&git_repo).unwrap();

    // Populate folder-a with multiple previewable formats (image, CSV, Markdown).
    let pixbuf =
        gtk::gdk_pixbuf::Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, false, 8, 24, 18).unwrap();
    pixbuf.fill(0x2266ccff);
    pixbuf
        .savev(folder_a.join("diagram.png"), "png", &[])
        .unwrap();
    fs::write(folder_a.join("metrics.csv"), "step,loss\n1,0.42\n").unwrap();
    std::thread::sleep(Duration::from_millis(25));
    fs::write(
        nested.join("summary.md"),
        "# Nested Summary\n\nAuto-attached preview loads immediately.\n",
    )
    .unwrap();

    // Populate a clean Git repository with only git-tracked files.
    let run_git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .current_dir(&git_repo)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    run_git(&["init", "-q"]);
    fs::write(
        git_repo.join("README.md"),
        "# Clean Git Repo\n\nTracked markdown previews automatically.\n",
    )
    .unwrap();
    run_git(&["add", "README.md"]);

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.KnowledgeAutoAttachAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let copy_buffer = crate::copy_ui::CopyBuffer::default();
    crate::open_window(&app, &folder_a, &folder_a, &[], &copy_buffer);
    let window = app.active_window().unwrap();
    let widget = window.upcast_ref::<gtk::Widget>();
    let named = |name| find(widget, &|child: &gtk::Widget| child.widget_name() == name).unwrap();
    let knowledge: gtk::Button = named("jwm-files-knowledge-button").downcast().unwrap();
    assert_eq!(knowledge.label().as_deref(), Some("知识库"));
    knowledge.emit_clicked();
    let spaces: gtk::ComboBoxText = named("jwm-knowledge-spaces").downcast().unwrap();
    let roots: gtk::ComboBoxText = named("jwm-knowledge-roots").downcast().unwrap();
    let rows: gtk::ListBox = named("jwm-knowledge-source-files").downcast().unwrap();
    let kind: gtk::ComboBoxText = named("jwm-knowledge-source-kind").downcast().unwrap();
    let source_preview = named("jwm-knowledge-source-preview");
    let preview_has = |expected: &str| {
        find(&source_preview, &|text: &gtk::TextView| {
            let buffer = text.buffer();
            buffer
                .text(&buffer.start_iter(), &buffer.end_iter(), false)
                .contains(expected)
        })
        .is_some()
    };

    until(
        || {
            spaces.active_text().as_deref() == Some(auto_attach::DEFAULT_SPACE_NAME)
                && roots.active() == Some(1)
                && rows.row_at_index(2).is_some()
                && preview_has("Auto-attached preview loads immediately.")
        },
        "folder-a auto-attached and newest markdown preview loaded",
    );

    // Switching category to image previews diagram.png directly.
    kind.set_active_id(Some("image"));
    until(
        || {
            rows.row_at_index(0).is_some()
                && rows.row_at_index(1).is_none()
                && find(&source_preview, &|label: &gtk::Label| {
                    label.widget_name() == "jwm-knowledge-source-preview-detail"
                        && label.text().contains("图片 24 × 18")
                })
                .is_some()
        },
        "image preview loaded automatically inside auto-attached folder",
    );
    window.close();

    // Opening directly on a subdirectory of an existing root reuses the root and scopes to nested.
    crate::open_window(&app, &nested, &nested, &[], &copy_buffer);
    let sub_window = app.active_window().unwrap();
    let sub_widget = sub_window.upcast_ref::<gtk::Widget>();
    gtk::prelude::WidgetExt::activate_action(&sub_window, "win.knowledge", None).unwrap();
    let sub_rows: gtk::ListBox = find(sub_widget, &|list: &gtk::ListBox| {
        list.widget_name() == "jwm-knowledge-source-files"
    })
    .unwrap();
    let sub_folder_path: gtk::Entry = find(sub_widget, &|entry: &gtk::Entry| {
        entry.widget_name() == "jwm-knowledge-source-folder-path"
    })
    .unwrap();
    until(
        || {
            sub_rows.row_at_index(0).is_some()
                && sub_rows.row_at_index(1).is_none()
                && sub_folder_path.text().ends_with("nested")
        },
        "subdirectory reuses existing root and scopes to nested folder",
    );
    let space = Store::from_environment().unwrap().spaces().unwrap()[0].0;
    assert_eq!(
        Store::from_environment()
            .unwrap()
            .roots(space)
            .unwrap()
            .len(),
        1
    );
    sub_window.close();

    // Opening directly on a clean Git repo via LaunchLocation::Knowledge attaches it,
    // automatically shows Git-tracked files, and loads the README preview.
    crate::browser_launch::LaunchLocation::Knowledge(Some(git_repo.clone())).open(
        &app,
        &git_repo,
        &[],
        &copy_buffer,
    );
    let git_window = app.active_window().unwrap();
    let git_widget = git_window.upcast_ref::<gtk::Widget>();
    let git_rows: gtk::ListBox = find(git_widget, &|list: &gtk::ListBox| {
        list.widget_name() == "jwm-knowledge-source-files"
    })
    .unwrap();
    let git_toggle: gtk::ToggleButton = find(git_widget, &|button: &gtk::ToggleButton| {
        button.widget_name() == "jwm-knowledge-git-tracked-toggle"
    })
    .unwrap();
    let git_preview = find(git_widget, &|child: &gtk::Widget| {
        child.widget_name() == "jwm-knowledge-source-preview"
    })
    .unwrap();
    until(
        || {
            git_toggle.is_active()
                && git_rows.row_at_index(0).is_some()
                && find(&git_preview, &|text: &gtk::TextView| {
                    let buffer = text.buffer();
                    buffer
                        .text(&buffer.start_iter(), &buffer.end_iter(), false)
                        .contains("Tracked markdown previews automatically.")
                })
                .is_some()
        },
        "clean git repo auto-attaches, enables tracked view, and loads preview",
    );
    assert_eq!(
        Store::from_environment()
            .unwrap()
            .roots(space)
            .unwrap()
            .len(),
        2
    );
    git_window.close();
    fs::remove_dir_all(fixture).unwrap();
}

#[test]
#[ignore = "requires two separate processes using the same private XDG profile"]
fn native_knowledge_reopens_exact_document_from_a_cold_process() {
    let isolated = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    assert!(isolated.starts_with(std::env::temp_dir()));
    let phase = std::env::var("JWM_KNOWLEDGE_COLD_PHASE").unwrap();
    assert!(matches!(
        phase.as_str(),
        "save" | "restore" | "restore-other"
    ));
    let initial = phase == "save";
    let source = isolated.join("knowledge-cold-source");
    let expected = "# Exact checkpoint\n\n唯一的恢复证据。\n";
    if initial {
        assert!(session::load().is_none());
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("a-control.md"), "A separate control file").unwrap();
        fs::write(source.join("b-evidence.md"), expected).unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Cold session workspace").unwrap();
        text_workspace::attach_root(&mut store, space, &source).unwrap();
        for relative in ["a-control.md", "b-evidence.md"] {
            text_workspace::register_text(
                &mut store,
                space,
                &source,
                Path::new(relative),
                &Cancellation::default(),
            )
            .unwrap();
        }
    }
    let previous = session::load();
    if !initial {
        let saved = previous.as_ref().unwrap();
        assert!(saved.space_id.is_some() && saved.show_collected && saved.document_id.is_some());
    }

    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", false);
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.KnowledgeColdSessionAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let launch_path = if phase == "restore-other" {
        let other = isolated.join("unrelated-files-folder");
        fs::create_dir_all(&other).unwrap();
        other
    } else {
        source.clone()
    };
    crate::open_window(
        &app,
        &launch_path,
        &launch_path,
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
    let collected: gtk::ToggleButton = named("jwm-knowledge-mode-collected").downcast().unwrap();
    let list: gtk::ListBox = named("jwm-knowledge-documents").downcast().unwrap();
    let reader: gtk::TextView = named("jwm-knowledge-reader").downcast().unwrap();
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    if initial {
        until(
            || collected.is_mapped() && collected.is_sensitive(),
            "private Knowledge workspace opens",
        );
        collected.set_active(true);
        until(
            || list.row_at_index(1).is_some(),
            "both documents are listed",
        );
        list.select_row(list.row_at_index(1).as_ref());
    }
    until(
        || {
            let buffer = reader.buffer();
            reader.is_mapped()
                && buffer.text(&buffer.start_iter(), &buffer.end_iter(), false) == expected
        },
        "the exact second document is visible",
    );
    assert!(collected.is_active());
    let saved = session::load().expect("the opened document is persisted");
    assert!(saved.document_id.is_some() && saved.show_collected);
    if let Some(previous) = previous {
        assert_eq!(saved, previous);
    }
    let store = Store::from_environment().unwrap();
    let roots = store
        .roots(SpaceId::from_raw(saved.space_id.unwrap()))
        .unwrap();
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].path, source);
    println!("KNOWLEDGE_COLD phase={phase} pid={}", std::process::id());
    window.destroy();
}

#[test]
#[ignore = "requires distinct processes on an isolated GTK display with Poppler"]
fn native_knowledge_reopens_exact_pdf_page_from_a_cold_process() {
    const PDF: &[u8] = include_bytes!("../../../jwm_pdf/tests/fixtures/layout.pdf");
    let isolated = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    assert!(isolated.starts_with(std::env::temp_dir()));
    let source = isolated.join("knowledge-cold-pdf-source");
    let phase = std::env::var("JWM_KNOWLEDGE_COLD_PHASE").unwrap();
    assert!(matches!(phase.as_str(), "save" | "restore"));
    let initial = phase == "save";
    let launch = if initial {
        assert!(session::load().is_none());
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("Reference.PDF"), PDF).unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("PDF cold page workspace").unwrap();
        text_workspace::attach_root(&mut store, space, &source).unwrap();
        source.clone()
    } else {
        let saved = session::load().expect("save phase persisted the session");
        assert!(saved.show_collected && saved.document_id.is_some());
        assert_eq!(saved.pdf_page, Some(2), "saved PDF page before launching");
        let other = isolated.join("unrelated-browser-location");
        fs::create_dir_all(&other).unwrap();
        other
    };
    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", false);
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.KnowledgeColdPdfDiagnostic")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &launch,
        &launch,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let widget = window.upcast_ref::<gtk::Widget>();
    let action = |name| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
    let named = |name| find(widget, &|widget: &gtk::Widget| widget.widget_name() == name).unwrap();
    let pdf_panel = named("jwm-knowledge-pdf");
    let page: gtk::Label = named("jwm-knowledge-pdf-page").downcast().unwrap();
    let picture: gtk::Picture = named("jwm-knowledge-pdf-picture").downcast().unwrap();
    let pdf_text: gtk::TextView = named("jwm-knowledge-pdf-text").downcast().unwrap();
    let next: gtk::Button = named("jwm-knowledge-pdf-next").downcast().unwrap();
    let mode: gtk::ToggleButton = named("jwm-knowledge-mode-collected").downcast().unwrap();
    if initial {
        let add: gtk::Button = named("jwm-knowledge-add").downcast().unwrap();
        let list = find(widget, &|list: &gtk::ListView| {
            list.model()
                .and_downcast::<gtk::MultiSelection>()
                .is_some_and(|sel| {
                    sel.model()
                        .and_downcast::<crate::row_model::FileRowModel>()
                        .is_some()
                })
        })
        .unwrap();
        let selection = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
        let title = crate::browser_title(source.as_os_str());
        until(
            || selection.n_items() == 1 && window.title().as_deref() == Some(title.as_str()),
            "the exact PDF is listed in Files",
        );
        assert!(selection.select_item(0, true));
        action("win.knowledge-add-file");
        until(
            || add.is_mapped() && add.is_sensitive(),
            "can add the single selected PDF",
        );
        add.emit_clicked();
        until(
            || page.text() == "1 / 3" && picture.paintable().is_some() && next.is_sensitive(),
            "first PDF page appears after intake",
        );
        mode.set_active(true);
        assert!(mode.is_active());
        let documents: gtk::ListBox = named("jwm-knowledge-documents").downcast().unwrap();
        until(
            || documents.row_at_index(0).is_some() && documents.is_sensitive(),
            "PDF is available in collected mode",
        );
        documents.select_row(None::<&gtk::ListBoxRow>);
        documents.select_row(documents.row_at_index(0).as_ref());
        until(
            || page.text() == "1 / 3" && picture.paintable().is_some() && next.is_sensitive(),
            "the collected PDF's first page appears",
        );
        next.emit_clicked();
    } else {
        action("win.knowledge");
    }
    until(
        || {
            let b = pdf_text.buffer();
            pdf_panel.is_mapped()
                && picture.paintable().is_some()
                && page.text() == "2 / 3"
                && b.text(&b.start_iter(), &b.end_iter(), false) == "Rotated evidence"
        },
        "the exact second PDF page texture and text appear",
    );
    assert!(mode.is_active());
    let saved = session::load().expect("the PDF selection is persisted");
    let space = SpaceId::from_raw(saved.space_id.unwrap());
    assert_eq!(
        saved.pdf_page,
        Some(2),
        "persisted page after exact texture"
    );
    let store = Store::from_environment().unwrap();
    let docs = store.documents(space, None).unwrap();
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].path, source.join("Reference.PDF"));
    assert_eq!(saved.document_id.as_deref(), Some(docs[0].id.as_str()));
    let roots = store.roots(space).unwrap();
    assert_eq!(roots.len(), 1);
    assert_eq!(roots[0].path, source);
    println!(
        "KNOWLEDGE_PDF_COLD phase={phase} page=2 pid={}",
        std::process::id()
    );
    if !initial {
        let path = source.join("Reference.PDF");
        fs::rename(&path, source.join("Original.PDF")).unwrap();
        fs::write(&path, PDF).unwrap();
        assert!(next.is_sensitive());
        next.emit_clicked();
        let status: gtk::Label = named("jwm-knowledge-status").downcast().unwrap();
        until(
            || {
                picture.paintable().is_none()
                    && (status.text().contains("来源已被替换")
                        || status.text().contains("PDF 版本或来源授权已变化"))
            },
            "do not show replacement content on a page turn",
        );
        assert_eq!(session::load(), Some(saved));
        println!("KNOWLEDGE_PDF_COLD_REPLACEMENT_REFUSED saved_page=2");
    }
    window.destroy();
}
