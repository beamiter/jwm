use super::*;
use jwm_knowledge::store::{RemoteMarkTarget, Store};
use std::{
    fs,
    time::{Duration, Instant},
};

#[test]
#[ignore = "requires a private loopback SFTP fixture and isolated GTK display"]
fn native_unified_locations_preview_and_batch() {
    let remote = RemoteLocation::parse(&std::env::var("JWM_NATIVE_UNIFIED_SFTP").unwrap())
        .unwrap()
        .unwrap();
    assert!(matches!(&remote, RemoteLocation::Sftp { server, path }
        if server.contains("@127.0.0.1:") && path.starts_with("/tmp")));
    let isolated = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    assert!(isolated.starts_with(std::env::temp_dir()));
    let local = isolated.join("local");
    fs::create_dir(&local).unwrap();
    let local_file = local.join("local-review.md");
    fs::write(&local_file, "# Local report\nmixed needle local preview\n").unwrap();
    fs::write(local.join("other.log"), "An unrelated local log\n").unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Unified acceptance").unwrap();
    let identity = jwm_knowledge::local_source::root_identity(&local).unwrap();
    store
        .allow_root(space, &local, &identity.key_bytes())
        .unwrap();
    store.add_remote_source(space, &remote.uri()).unwrap();
    let target = RemoteMarkTarget {
        root: remote.uri(),
        uri: remote
            .child(std::ffi::OsStr::new("report.md"))
            .unwrap()
            .uri(),
    };

    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.UnifiedAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &local,
        &local,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    window.set_default_size(1200, 800);
    window.activate_action("win.knowledge", None).unwrap();
    let root = window.upcast_ref::<gtk::Widget>();
    let locations: gtk::ComboBoxText = named(root, "jwm-knowledge-locations");
    wait(
        || locations.is_sensitive() && locations.active_id().as_deref() == Some("local"),
        "knowledge opened with its existing local browse view",
    );
    let toplevels = gtk::Window::list_toplevels().len();
    assert!(locations.set_active_id(Some("all")));
    let list: gtk::ListBox = named(root, "jwm-knowledge-unified-list");
    wait(
        || count(&list) == 3,
        "default mixed inventory contains two local and one SSH file",
    );
    wait(
        || visible_text(root, "mixed needle") || visible_text(root, "An unrelated local log"),
        "default inventory opens a readable preview",
    );

    let query: gtk::Entry = named(root, "jwm-knowledge-unified-query");
    let mode: gtk::ComboBoxText = named(root, "jwm-knowledge-unified-mode");
    query.set_text("mixed needle");
    assert!(mode.set_active_id(Some("content")));
    wait(
        || count(&list) == 2,
        "supported body queries merge local and SSH matches",
    );
    let layout: gtk::ComboBoxText = named(root, "jwm-knowledge-unified-layout");
    assert!(layout.set_active_id(Some("grouped")));
    wait(
        || {
            list.row_at_index(0)
                .is_some_and(|row| row.header().is_some())
                && list
                    .row_at_index(1)
                    .is_some_and(|row| row.header().is_some())
        },
        "grouped results separate the two exact source projects",
    );
    assert!(layout.set_active_id(Some("list")));
    assert_eq!(query.text(), "mixed needle");

    let local_row = row_with(&list, "local-review.md");
    list.select_row(Some(&local_row));
    wait(
        || visible_text(root, "mixed needle local preview"),
        "exact local report preview inline",
    );
    let remote_row = row_with(&list, "report.md");
    list.select_row(Some(&remote_row));
    wait(
        || visible_text(root, "mixed needle remote preview"),
        "exact SFTP report preview inline",
    );
    assert_eq!(query.text(), "mixed needle");
    assert_eq!(count(&list), 2);
    assert_eq!(gtk::Window::list_toplevels().len(), toplevels);
    let earlier: gtk::Button = named(root, "jwm-knowledge-unified-preview-previous");
    let later: gtk::Button = named(root, "jwm-knowledge-unified-preview-next");
    if earlier.is_sensitive() {
        earlier.emit_clicked();
    } else {
        later.emit_clicked();
    }
    wait(
        || visible_text(root, "mixed needle local preview"),
        "preview navigation selects the other result",
    );
    let expand: gtk::ToggleButton = named(root, "jwm-knowledge-unified-fullscreen");
    expand.set_active(true);
    wait(
        || !list.is_mapped() && expand.is_mapped(),
        "full-screen reading hides the list",
    );
    expand.set_active(false);
    wait(
        || list.is_mapped() && count(&list) == 2,
        "the filtered list returns after reading",
    );
    let more: gtk::MenuButton = named(root, "jwm-knowledge-unified-more");
    let popover = more.popover().unwrap();
    let locate: gtk::Button = named(popover.upcast_ref(), "jwm-knowledge-unified-locate-source");
    locate.emit_clicked();
    let local_listing: gtk::ListBox = named(root, "jwm-knowledge-source-files");
    wait(
        || local_listing.is_mapped() && visible_text(root, "mixed needle local preview"),
        "locate opens the verified local containing directory",
    );
    assert!(locations.set_active_id(Some("all")));
    wait(
        || list.is_mapped() && count(&list) == 2,
        "returning to combined keeps both hits",
    );
    assert_eq!(query.text(), "mixed needle");
    list.select_row(Some(&row_with(&list, "report.md")));
    let separate: gtk::Button = named(
        popover.upcast_ref(),
        "jwm-knowledge-unified-separate-preview",
    );
    separate.emit_clicked();
    let other_window = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .find(|window| window.widget_name() == "jwm-knowledge-unified-separate-preview")
    };
    wait(
        || other_window().is_some(),
        "SSH preview opens in its own window",
    );
    let opened = other_window().unwrap().downcast::<gtk::Window>().unwrap();
    wait(
        || visible_text(opened.upcast_ref(), "mixed needle remote preview"),
        "new window verifies and renders the SSH file",
    );
    opened.close();
    let close: gtk::Button = named(root, "jwm-knowledge-unified-preview-close");
    close.emit_clicked();
    assert!(list.selected_row().is_none());
    assert_eq!(query.text(), "mixed needle");

    let batch: gtk::ToggleButton = named(root, "jwm-knowledge-unified-batch");
    batch.set_active(true);
    let check_page: gtk::Button = named(root, "jwm-knowledge-unified-batch-select-page");
    check_page.emit_clicked();
    let batch_count: gtk::Label = named(root, "jwm-knowledge-unified-batch-count");
    assert!(batch_count.text().contains("已选 2"));
    let star: gtk::Button = named(root, "jwm-knowledge-unified-batch-star");
    star.emit_clicked();
    let status: gtk::Label = named(root, "jwm-knowledge-unified-batch-status");
    wait(
        || status.text().contains("已更新 2"),
        "mixed batch commits both selected marks",
    );
    assert!(
        store
            .source_mark(space, &local_file)
            .unwrap()
            .unwrap()
            .starred
    );
    assert!(store.remote_mark(space, &target).unwrap().unwrap().starred);
    assert!(
        store
            .source_mark(space, &local.join("other.log"))
            .unwrap()
            .is_none()
    );
    let compare: gtk::Button = named(root, "jwm-knowledge-unified-batch-compare");
    assert!(compare.is_sensitive());
    compare.emit_clicked();
    let comparison = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .find(|window| window.widget_name() == "jwm-knowledge-unified-comparison")
    };
    wait(
        || comparison().is_some(),
        "exact mixed selection opens comparison",
    );
    let comparison = comparison().unwrap().downcast::<gtk::Window>().unwrap();
    wait(
        || {
            let comparable = comparison.upcast_ref::<gtk::Widget>();
            visible_text(comparable, "mixed needle local preview")
                && visible_text(comparable, "mixed needle remote preview")
        },
        "both authorized files are readable side by side",
    );
    comparison.close();
    assert_eq!(query.text(), "mixed needle");

    let marks: gtk::ComboBoxText = named(root, "jwm-knowledge-unified-marks");
    assert!(marks.set_active_id(Some("starred")));
    wait(
        || count(&list) == 2 && row_with_name(&list, "★ report.md").is_some(),
        "both marked results are discoverable with the star filter",
    );
    let scope: gtk::ComboBoxText = named(root, "jwm-knowledge-unified-scope");
    assert!(scope.set_active_id(Some("local")));
    wait(
        || count(&list) == 1 && row_with_name(&list, "★ local-review.md").is_some(),
        "local scope excludes the SSH result",
    );
    assert!(scope.set_active_id(Some("sftp")));
    wait(
        || count(&list) == 1 && row_with_name(&list, "★ report.md").is_some(),
        "SSH scope excludes the local result",
    );
    assert_eq!(query.text(), "mixed needle");

    assert!(locations.set_active_id(Some(&remote.uri())));
    let window_opened = || {
        descendants(root).into_iter().any(|widget| {
            widget.is_mapped()
                && widget.widget_name() == "jwm-knowledge-remote-files"
                && widget
                    .downcast::<gtk::ListBox>()
                    .is_ok_and(|list| count(&list) == 1)
        })
    };
    if !until(window_opened) {
        let status = descendants(root)
            .into_iter()
            .filter_map(|widget| {
                if widget.widget_name() != "jwm-knowledge-remote-status" {
                    return None;
                }
                widget
                    .downcast::<gtk::Label>()
                    .ok()
                    .map(|label| (label.is_mapped(), label.text()))
            })
            .collect::<Vec<_>>();
        panic!("saved SSH directory failed to open in the shared content area: {status:?}");
    }
    assert!(locations.set_active_id(Some("all")));
    wait(
        || list.is_mapped() && count(&list) == 1,
        "combined scope restores previous query",
    );
    assert_eq!(query.text(), "mixed needle");
    assert!(store.documents(space, None).unwrap().is_empty());

    query.set_text("");
    assert!(mode.set_active_id(Some("filename")));
    wait(|| count(&list) == 1, "fresh remote filename inventory");
    let RemoteLocation::Sftp { path, .. } = &remote else {
        unreachable!();
    };
    assert_eq!(path.parent(), isolated.parent());
    assert_eq!(
        path.file_name().and_then(|name| name.to_str()),
        Some("source")
    );
    let unavailable = path.with_file_name("offline-source");
    fs::rename(path, &unavailable).unwrap();
    let restore = RestoreFixture {
        original: path.clone(),
        moved: unavailable,
    };
    let submit: gtk::Button = named(root, "jwm-knowledge-unified-submit");
    submit.emit_clicked();
    wait(
        || {
            count(&list) == 1
                && descendants(root).into_iter().any(|widget| {
                    widget.widget_name() == "jwm-knowledge-unified-origin"
                        && widget
                            .downcast::<gtk::Label>()
                            .is_ok_and(|label| label.text().contains("离线索引"))
                })
        },
        "unavailable SSH directory keeps clearly marked cached names",
    );
    query.set_text("mixed needle");
    assert!(mode.set_active_id(Some("content")));
    let summary: gtk::Label = named(root, "jwm-knowledge-unified-summary");
    wait(
        || count(&list) == 0 && summary.text().contains("覆盖不完整"),
        "offline text search does not return cached bodies",
    );
    drop(restore);
    window.close();
}

struct RestoreFixture {
    original: PathBuf,
    moved: PathBuf,
}

impl Drop for RestoreFixture {
    fn drop(&mut self) {
        fs::rename(&self.moved, &self.original).expect("restore the isolated SFTP fixture");
    }
}

fn descendants(root: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut output = Vec::new();
    let mut pending = vec![root.clone()];
    while let Some(widget) = pending.pop() {
        let mut next = widget.first_child();
        while let Some(child) = next {
            next = child.next_sibling();
            pending.push(child);
        }
        output.push(widget);
    }
    output
}

fn named<T: IsA<gtk::Widget> + 'static>(root: &gtk::Widget, name: &str) -> T {
    descendants(root)
        .into_iter()
        .find_map(|widget| {
            (widget.widget_name() == name)
                .then(|| widget.downcast().ok())
                .flatten()
        })
        .unwrap_or_else(|| panic!("missing {name}"))
}

fn row_with_name(list: &gtk::ListBox, name: &str) -> Option<gtk::ListBoxRow> {
    (0..)
        .map_while(|index| list.row_at_index(index))
        .find(|row| {
            let title: gtk::Label = named(row.upcast_ref(), "jwm-knowledge-unified-file-name");
            title.text() == name
        })
}

fn row_with(list: &gtk::ListBox, name: &str) -> gtk::ListBoxRow {
    row_with_name(list, name).unwrap_or_else(|| panic!("missing result {name}"))
}

fn count(list: &gtk::ListBox) -> usize {
    (0..).map_while(|index| list.row_at_index(index)).count()
}

fn visible_text(root: &gtk::Widget, needle: &str) -> bool {
    descendants(root).into_iter().any(|widget| {
        widget.is_mapped()
            && widget.downcast::<gtk::TextView>().is_ok_and(|text| {
                let buffer = text.buffer();
                buffer
                    .text(&buffer.start_iter(), &buffer.end_iter(), false)
                    .contains(needle)
            })
    })
}

fn wait(check: impl Fn() -> bool, message: &str) {
    assert!(until(check), "{message}");
}

fn until(check: impl Fn() -> bool) -> bool {
    let context = glib::MainContext::default();
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(25) {
        while context.pending() {
            context.iteration(false);
        }
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

#[test]
#[ignore = "requires a private loopback SFTP image fixture and isolated GTK display"]
fn native_unified_gallery_thumbnails_follow_visible_local_and_ssh_results() {
    let remote = RemoteLocation::parse(&std::env::var("JWM_NATIVE_UNIFIED_SFTP").unwrap())
        .unwrap()
        .unwrap();
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    let RemoteLocation::Sftp { server, path } = &remote else {
        unreachable!()
    };
    assert!(server.contains("@127.0.0.1:") && path.starts_with("/tmp"));
    assert_eq!(path.parent(), data.parent());
    let local = data.join("gallery-local");
    fs::create_dir(&local).unwrap();
    fs::copy(path.join("image.png"), local.join("local-image.png")).unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Mixed galleries").unwrap();
    let witness = jwm_knowledge::local_source::root_identity(&local).unwrap();
    store
        .allow_root(space, &local, &witness.key_bytes())
        .unwrap();
    store.add_remote_source(space, &remote.uri()).unwrap();
    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.UnifiedGalleryAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &local,
        &local,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    window.set_default_size(1240, 900);
    window.activate_action("win.knowledge", None).unwrap();
    let root = window.upcast_ref::<gtk::Widget>();
    let locations: gtk::ComboBoxText = named(root, "jwm-knowledge-locations");
    wait(|| locations.is_sensitive(), "knowledge location reached");
    assert!(locations.set_active_id(Some("all")));
    let kind: gtk::ComboBoxText = named(root, "jwm-knowledge-unified-kind");
    assert!(kind.set_active_id(Some("image")));
    let layout: gtk::ComboBoxText = named(root, "jwm-knowledge-unified-layout");
    assert!(layout.set_active_id(Some("gallery")));
    let cards: gtk::FlowBox = named(root, "jwm-knowledge-unified-gallery");
    wait(
        || {
            cards.is_mapped()
                && (0..).map_while(|index| cards.child_at_index(index)).count() == 2
                && descendants(cards.upcast_ref())
                    .into_iter()
                    .filter(|widget| {
                        widget.widget_name() == "jwm-knowledge-unified-thumbnail"
                            && widget.is_mapped()
                            && widget
                                .clone()
                                .downcast::<gtk::Picture>()
                                .is_ok_and(|picture| picture.paintable().is_some())
                    })
                    .count()
                    == 2
        },
        "one local and one SFTP image rendered as real thumbnails",
    );
    let selected = (0..)
        .map_while(|index| cards.child_at_index(index))
        .find(|child| {
            let name: gtk::Label = named(child.upcast_ref(), "jwm-knowledge-unified-gallery-name");
            name.text() == "image.png"
        })
        .unwrap();
    cards.select_child(&selected);
    let previous: gtk::Label = named(root, "jwm-knowledge-unified-page");
    assert_eq!(previous.text(), "1 / 1");
    wait(
        || {
            descendants(root).into_iter().any(|widget| {
                widget.widget_name() == "jwm-knowledge-remote-preview-title"
                    && widget.is_mapped()
                    && widget
                        .downcast::<gtk::Label>()
                        .is_ok_and(|name| name.text() == "image.png")
            })
        },
        "gallery selection uses the normal verified remote reader",
    );
    assert!(layout.set_active_id(Some("compact")));
    let list: gtk::ListBox = named(root, "jwm-knowledge-unified-list");
    assert!(list.is_mapped());
    assert_eq!(count(&list), 2);
    assert_eq!(kind.active_id().as_deref(), Some("image"));
    window.close();
}
