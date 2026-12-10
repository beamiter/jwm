use super::*;
use crate::remote_location::RemoteLocation;
use jwm_knowledge::store::Store;
use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant, UNIX_EPOCH},
};

#[test]
#[ignore = "requires an isolated native display and private SFTP history fixture"]
fn native_history_cursor_bridges_ssh_and_local_and_restores_pages() {
    let uri = std::env::var("JWM_HISTORY_SFTP").unwrap();
    let remote = RemoteLocation::parse(&uri).unwrap().unwrap();
    assert!(matches!(&remote, RemoteLocation::Sftp { server, path }
        if server.contains("@127.0.0.1:") && path.starts_with("/tmp")));
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    assert!(data.starts_with(std::env::temp_dir()));
    let local = data.join("history-local");
    fs::create_dir(&local).unwrap();
    for i in 0..49 {
        let path = local.join(format!("record-{i:03}.md"));
        fs::write(&path, format!("# Report\nlocal history body {i:03}\n")).unwrap();
        fs::File::open(&path)
            .unwrap()
            .set_times(
                fs::FileTimes::new()
                    .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_010_000 + i)),
            )
            .unwrap();
    }
    let outside: PathBuf = std::iter::repeat_n("nested", 9).collect();
    fs::create_dir_all(local.join(&outside)).unwrap();
    let outside = local.join(outside).join("unranked.md");
    fs::write(&outside, "# Beyond history horizon").unwrap();
    fs::File::open(&outside)
        .unwrap()
        .set_times(
            fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_000)),
        )
        .unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Cursor history acceptance").unwrap();
    let identity = jwm_knowledge::local_source::root_identity(&local).unwrap();
    store
        .allow_root(space, &local, &identity.key_bytes())
        .unwrap();
    store.add_remote_source(space, &uri).unwrap();

    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.HistoryAcceptance")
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
    let main = app.active_window().unwrap();
    main.activate_action("win.knowledge", None).unwrap();
    let open: gtk::Button = named(main.upcast_ref(), "jwm-knowledge-history");
    wait(
        || open.is_sensitive(),
        "history entry in the live knowledge workspace",
    );
    open.emit_clicked();
    let history = gtk::Window::list_toplevels()
        .into_iter()
        .find(|window| window.widget_name() == "jwm-knowledge-history-window")
        .unwrap()
        .downcast::<gtk::Window>()
        .unwrap();
    let root = history.upcast_ref::<gtk::Widget>();
    let results: gtk::ListBox = named(root, "jwm-knowledge-history-results");
    let info: gtk::Label = named(root, "jwm-knowledge-history-summary");
    let page: gtk::Label = named(root, "jwm-knowledge-history-page");
    wait(
        || count(&results) == 24 && first(&results) == "record-048.md",
        "newest first, 24 rows",
    );
    assert!(info.text().contains("2 个位置"));
    assert_eq!(page.text(), "第 1 页");

    let order: gtk::ComboBoxText = named(root, "jwm-knowledge-history-sort");
    assert!(order.set_active_id(Some("oldest")));
    let details: gtk::Expander = named(root, "jwm-knowledge-history-coverage-details");
    let coverage: gtk::Label = named(&details.child().unwrap(), "jwm-knowledge-history-coverage");
    assert!(
        until(|| count(&results) == 24 && first(&results) == "report.md"),
        "oldest SSH row before local rows. First {:?}. {}. {}",
        first(&results),
        info.text(),
        coverage.text()
    );
    wait(
        || visible_text(root, "remote history preview"),
        "real SSH inline preview opened",
    );
    let next: gtk::Button = named(root, "jwm-knowledge-history-next");
    let previous: gtk::Button = named(root, "jwm-knowledge-history-previous");
    assert!(!previous.is_sensitive());
    assert!(next.is_sensitive());
    next.emit_clicked();
    wait(
        || count(&results) == 24 && first(&results) == "record-023.md" && page.text() == "第 2 页",
        "exclusive cursor starts after the first page",
    );
    let local_preview = "local history body 023";
    wait(
        || visible_text(root, local_preview),
        "local page opens the exact first file",
    );
    next.emit_clicked();
    wait(
        || count(&results) == 2 && first(&results) == "record-047.md" && page.text() == "第 3 页",
        "final two entries on third page",
    );
    assert!(!next.is_sensitive());
    previous.emit_clicked();
    wait(
        || count(&results) == 24 && first(&results) == "record-023.md" && page.text() == "第 2 页",
        "previous replays the same cursor page",
    );

    let query: gtk::Entry = named(root, "jwm-knowledge-history-query");
    query.set_text("record-04");
    query.emit_activate();
    wait(
        || count(&results) == 9 && first(&results) == "record-040.md" && page.text() == "第 1 页",
        "new filename query starts from page one",
    );
    assert!(!previous.is_sensitive());
    assert!(!next.is_sensitive());

    let scope: gtk::ComboBoxText = named(root, "jwm-knowledge-history-scope");
    query.set_text("");
    assert!(scope.set_active_id(Some(&uri)));
    wait(
        || count(&results) == 1 && first(&results) == "report.md",
        "scope selects this saved SSH root",
    );
    assert!(scope.set_active_id(Some("all")));
    wait(
        || count(&results) == 24 && next.is_sensitive(),
        "fresh mixed cursor",
    );
    store.remove_remote_source(space, &uri).unwrap();
    next.emit_clicked();
    wait(
        || !info.text().contains("正在读取") && !info.text().contains("24 项资料"),
        "revocation invalidates an established cursor",
    );
    assert_eq!(
        count(&results),
        0,
        "invalidated rows must not remain selectable"
    );
    assert!(!next.is_sensitive(), "stale next cursor must be discarded");
    assert!(
        !previous.is_sensitive(),
        "stale previous navigation must be discarded"
    );
    assert!(page.text().is_empty());
    assert!(
        !visible_text(root, "remote history preview"),
        "invalidated preview must be cleared"
    );
    assert_eq!(query.text(), "");
    assert_eq!(scope.active_id().as_deref(), Some("all"));
    query.emit_activate();
    wait(
        || {
            count(&results) == 24
                && first(&results) == "record-000.md"
                && page.text() == "第 1 页"
                && next.is_sensitive()
        },
        "fresh query rebuilds authorized local history from page one",
    );
    assert!(!previous.is_sensitive());
    next.emit_clicked();
    wait(
        || count(&results) == 24 && first(&results) == "record-024.md" && page.text() == "第 2 页",
        "fresh navigation does not reuse the invalidated mixed cursor",
    );
    assert!(store.documents(space, None).unwrap().is_empty());
    history.close();

    let source_list: gtk::ListBox = named(main.upcast_ref(), "jwm-knowledge-source-files");
    wait(
        || source_list.is_mapped(),
        "primary knowledge browser remains open",
    );
    main.close();
}

fn widgets(root: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut pending = vec![root.clone()];
    let mut found = Vec::new();
    while let Some(widget) = pending.pop() {
        let mut child = widget.first_child();
        while let Some(next) = child {
            child = next.next_sibling();
            pending.push(next);
        }
        found.push(widget);
    }
    found
}

fn named<T: IsA<gtk::Widget> + 'static>(root: &gtk::Widget, name: &str) -> T {
    widgets(root)
        .into_iter()
        .find_map(|widget| {
            (widget.widget_name() == name)
                .then(|| widget.downcast().ok())
                .flatten()
        })
        .unwrap_or_else(|| panic!("missing widget {name}"))
}

fn first(list: &gtk::ListBox) -> glib::GString {
    let Some(row) = list.row_at_index(0) else {
        return glib::GString::new();
    };
    let title: gtk::Label = named(row.upcast_ref(), "jwm-knowledge-history-name");
    title.text()
}

fn count(list: &gtk::ListBox) -> usize {
    (0..).map_while(|index| list.row_at_index(index)).count()
}

fn visible_text(root: &gtk::Widget, needle: &str) -> bool {
    widgets(root).into_iter().any(|widget| {
        widget.is_mapped()
            && widget.downcast::<gtk::TextView>().is_ok_and(|view| {
                let buffer = view.buffer();
                buffer
                    .text(&buffer.start_iter(), &buffer.end_iter(), false)
                    .contains(needle)
            })
    })
}

fn wait(check: impl Fn() -> bool, note: &str) {
    assert!(until(check), "{note}");
}

fn until(check: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(25);
    let context = glib::MainContext::default();
    while Instant::now() < deadline {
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
