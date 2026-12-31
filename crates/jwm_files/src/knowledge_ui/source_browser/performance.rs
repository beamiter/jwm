//! Opt-in GTK timing probe. Use a private XDG profile and optionally a real source.
use super::*;
use crate::find_selection_acceptance::assert_filter_busy;
use std::{
    fs,
    time::{Duration, Instant},
};

fn source_window() -> (gtk::Application, gtk::Window) {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    assert!(data.starts_with(std::env::temp_dir()));
    let source = std::env::var_os("JWM_KNOWLEDGE_BENCH_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let source = data.join("many-sources");
            fs::create_dir_all(&source).unwrap();
            for i in 0..=DEFER_FILTER_AT {
                fs::write(source.join(format!("report-{i:04}.txt")), "report").unwrap();
            }
            source
        });
    glib::set_application_name("JWM Files");
    gtk::init().unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Bench").unwrap();
    let identity = jwm_knowledge::local_source::root_identity(&source).unwrap();
    store
        .allow_root(space, &source, &identity.key_bytes())
        .unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.LargeSourceProbe")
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
    (app, window)
}

#[test]
#[ignore = "requires an isolated HOME, XDG directories and GTK's built-in file chooser"]
fn native_source_export_cancellation_and_snapshot() {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    assert!(home.starts_with(std::env::temp_dir()));
    let output = home.join(OsStr::from_bytes(b"saved \x80 data"));
    fs::create_dir(&output).unwrap();
    let destination = output.join("knowledge assets.md");
    assert!(!destination.exists());
    let (_app, window) = source_window();
    let find = |name| super::tests::named(window.upcast_ref(), name).unwrap();
    let list = find("jwm-knowledge-source-files")
        .downcast::<gtk::ListBox>()
        .unwrap();
    let filter = find("jwm-knowledge-source-filter")
        .downcast::<gtk::Entry>()
        .unwrap();
    let summary = find("jwm-knowledge-source-summary")
        .downcast::<gtk::Label>()
        .unwrap();
    let export = find("jwm-knowledge-source-export")
        .downcast::<gtk::Button>()
        .unwrap();
    let status = find("jwm-knowledge-status")
        .downcast::<gtk::Label>()
        .unwrap();
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    super::tests::wait(|| list.row_at_index(PAGE_SIZE as i32 - 1).is_some());
    let count = summary
        .text()
        .rsplit_once(" 个文件")
        .unwrap()
        .0
        .split_whitespace()
        .last()
        .unwrap()
        .parse::<usize>()
        .unwrap();
    let first = list.row_at_index(0).unwrap().tooltip_text().unwrap();
    let open = || {
        let started = Instant::now();
        export.emit_clicked();
        eprintln!("export-probe files={count} open={:?}", started.elapsed());
        crate::knowledge_ui::tests::save_dialog(&window, "knowledge-assets.md", &destination)
    };
    let chooser = open();
    let started = Instant::now();
    chooser.response(gtk::ResponseType::Cancel);
    eprintln!("export-probe cancel={:?}", started.elapsed());
    super::tests::wait(|| !chooser.is_visible());
    assert!(!destination.exists());

    let batch = find("jwm-knowledge-source-batch-toggle")
        .downcast::<gtk::ToggleButton>()
        .unwrap();
    batch.set_active(true);
    let check = find("jwm-knowledge-source-batch-check")
        .downcast::<gtk::CheckButton>()
        .unwrap();
    check.set_active(true);
    let chooser = open();
    // A mark update completing while the chooser is open and a replacement
    // query must not change the previously chosen snapshot.
    let star = find("jwm-knowledge-source-batch-star")
        .downcast::<gtk::Button>()
        .unwrap();
    star.emit_clicked();
    super::tests::wait(|| status.text() == "已更新 1 份所选资料。" && export.is_sensitive());
    filter.set_text("no-such-export-source-34713873");
    super::tests::wait(|| list.row_at_index(0).is_none());
    assert_eq!(
        chooser.file().and_then(|file| file.path()).as_ref(),
        Some(&destination)
    );
    let started = Instant::now();
    chooser.response(gtk::ResponseType::Accept);
    eprintln!("export-probe save={:?}", started.elapsed());
    super::tests::wait(|| status.text() == "已导出 Markdown 资料清单。" && !chooser.is_visible());
    let report = fs::read_to_string(&destination).unwrap();
    eprintln!(
        "export-probe completed={:?} bytes={}",
        started.elapsed(),
        report.len()
    );
    assert!(report.contains(&format!("{count} 个文件 · 0 个星标文件")));
    assert_eq!(
        report
            .lines()
            .filter(|line| line.starts_with("- ["))
            .count(),
        count
    );
    let link = format!("<{}>", gio::File::for_path(first.as_str()).uri());
    assert!(report.contains(&link));
    // Batch export follows the explicitly selected files and their updated
    // marks, even while the visible query has no results.
    let picked = output.join("picked.md");
    find("jwm-knowledge-source-batch-export")
        .downcast::<gtk::Button>()
        .unwrap()
        .emit_clicked();
    let chooser = crate::knowledge_ui::tests::save_dialog(&window, "knowledge-assets.md", &picked);
    chooser.response(gtk::ResponseType::Accept);
    super::tests::wait(|| {
        !chooser.is_visible() && picked.exists() && status.text() == "已导出 Markdown 资料清单。"
    });
    let report = fs::read_to_string(&picked).unwrap();
    assert!(report.contains("1 个文件 · 1 个星标文件"));
    assert!(report.contains(&link));
    window.close();
}

#[test]
#[ignore = "requires its own process, private HOME/XDG profile and GTK's built-in chooser"]
fn native_confirmed_export_finishes_after_last_window_closes() {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    assert!(home.starts_with(std::env::temp_dir()));
    let destination = home.join("confirmed.md");
    let (app, window) = source_window();
    let find = |name| super::tests::named(window.upcast_ref(), name).unwrap();
    let list = find("jwm-knowledge-source-files")
        .downcast::<gtk::ListBox>()
        .unwrap();
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    super::tests::wait(|| list.row_at_index(PAGE_SIZE as i32 - 1).is_some());
    find("jwm-knowledge-source-export")
        .downcast::<gtk::Button>()
        .unwrap()
        .emit_clicked();
    let chooser =
        crate::knowledge_ui::tests::save_dialog(&window, "knowledge-assets.md", &destination);
    // Close on the very next turn after confirmation, before the worker
    // can finish. Only GApplication is allowed to keep the main loop alive.
    let confirmed = Rc::new(Cell::new(false));
    let status = find("jwm-knowledge-status")
        .downcast::<gtk::Label>()
        .unwrap();
    status.connect_label_notify({
        let confirmed = confirmed.clone();
        let window = window.downgrade();
        move |status| {
            if status.text() == "正在导出 Markdown 资料清单…" && !confirmed.replace(true)
            {
                let window = window.clone();
                glib::idle_add_local_once(move || {
                    if let Some(window) = window.upgrade() {
                        window.close();
                    }
                });
            }
        }
    });
    let started = Instant::now();
    crate::knowledge_ui::tests::run_confirmed_export(&app, chooser);
    assert!(confirmed.get() && !window.is_visible());
    let report = fs::read_to_string(&destination).unwrap_or_default();
    eprintln!(
        "export-probe exit={:?} bytes={}",
        started.elapsed(),
        report.len()
    );
    assert!(report.starts_with("# 知识库复盘摘要"));
    let entries = report
        .lines()
        .filter(|line| line.starts_with("- ["))
        .count();
    assert!(entries > PAGE_SIZE);
    assert!(report.contains(&format!("· {entries} 个文件 ·")));
}

#[test]
#[ignore = "requires GTK and isolated XDG directories"]
fn native_large_source_interactions() {
    let (_app, window) = source_window();
    let find = |name| super::tests::named(window.upcast_ref(), name).unwrap();
    let list = find("jwm-knowledge-source-files")
        .downcast::<gtk::ListBox>()
        .unwrap();
    let results = list.ancestor(gtk::Stack::static_type()).unwrap();
    let filter = find("jwm-knowledge-source-filter")
        .downcast::<gtk::Entry>()
        .unwrap();
    let summary = find("jwm-knowledge-source-summary")
        .downcast::<gtk::Label>()
        .unwrap();
    let next = find("jwm-knowledge-source-next-page")
        .downcast::<gtk::Button>()
        .unwrap();
    let prev = find("jwm-knowledge-source-previous-page")
        .downcast::<gtk::Button>()
        .unwrap();
    let step = find("jwm-knowledge-source-tools")
        .first_child()
        .unwrap()
        .next_sibling()
        .unwrap()
        .downcast::<gtk::Button>()
        .unwrap();
    let start = Instant::now();
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    super::tests::wait(|| list.row_at_index(PAGE_SIZE as i32 - 1).is_some() && next.is_sensitive());
    eprintln!("catalog {:?} {}", start.elapsed(), summary.text());

    let projects = find("jwm-knowledge-source-project")
        .downcast::<gtk::DropDown>()
        .unwrap();
    if projects.model().is_some_and(|model| model.n_items() > 1) {
        let open = find("jwm-knowledge-find-project")
            .downcast::<gtk::Button>()
            .unwrap();
        let started = Instant::now();
        open.emit_clicked();
        let handler = started.elapsed();
        let picker = gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|item| item.downcast::<gtk::Dialog>().ok())
            .find(|dialog| dialog.widget_name() == "jwm-knowledge-project-dialog")
            .unwrap();
        let rows = super::tests::named(picker.upcast_ref(), "jwm-knowledge-project-results")
            .unwrap()
            .downcast::<gtk::ListBox>()
            .unwrap();
        super::tests::wait(|| rows.is_sensitive() && rows.row_at_index(0).is_some());
        eprintln!(
            "project-picker handler={handler:?} ready={:?}",
            started.elapsed()
        );
        picker.response(gtk::ResponseType::Cancel);
    }

    // Measure the synchronous GTK handler separately from preview I/O.
    let measure = |label: &str, action: &mut dyn FnMut()| {
        let mut elapsed = Vec::new();
        for _ in 0..8 {
            let start = Instant::now();
            action();
            elapsed.push(start.elapsed());
        }
        elapsed.sort();
        eprintln!(
            "{label} median {:?}, slowest {:?}",
            (elapsed[3] + elapsed[4]) / 2,
            elapsed[7]
        );
    };
    measure("page", &mut || {
        if prev.is_sensitive() {
            prev.emit_clicked()
        } else {
            next.emit_clicked()
        }
    });
    let first = list.row_at_index(0).unwrap();
    measure("step", &mut || step.emit_clicked());
    assert_eq!(list.selected_row().unwrap().index(), 8);
    assert_eq!(list.row_at_index(0).unwrap(), first);
    list.select_row(list.row_at_index(PAGE_SIZE as i32 - 1).as_ref());
    step.emit_clicked();
    assert!(prev.is_sensitive());
    assert_eq!(list.selected_row().unwrap().index(), 0);
    let backwards = find("jwm-knowledge-source-tools")
        .first_child()
        .unwrap()
        .downcast::<gtk::Button>()
        .unwrap();
    backwards.emit_clicked();
    assert!(!prev.is_sensitive());
    assert_eq!(list.selected_row().unwrap().index(), PAGE_SIZE as i32 - 1);
    let batch = find("jwm-knowledge-source-batch-toggle")
        .downcast::<gtk::ToggleButton>()
        .unwrap();
    let selected = find("jwm-knowledge-source-batch-count")
        .downcast::<gtk::Label>()
        .unwrap();
    let page = find("jwm-knowledge-source-batch-select-page")
        .downcast::<gtk::Button>()
        .unwrap();
    let compare = find("jwm-knowledge-source-compare");
    let export = find("jwm-knowledge-source-export");
    batch.set_active(true);
    let before = selected.text();
    assert!(page.is_sensitive() && compare.is_sensitive() && export.is_sensitive());
    let query = jwm_knowledge::markdown::new_id().unwrap();
    let start = Instant::now();
    for n in 1..=10 {
        filter.set_text(&query[..n]);
    }
    let input = start.elapsed();
    // During debounce the previous 80 rows are visible. Neither keyboard
    // actions nor a previously queued button activation may use those rows.
    let stale_actions = [
        page.is_sensitive(),
        compare.is_sensitive(),
        export.is_sensitive(),
    ];
    assert_filter_busy(&results, true);
    let stale = super::tests::named(
        list.row_at_index(0).unwrap().upcast_ref(),
        "jwm-knowledge-source-batch-check",
    )
    .unwrap()
    .downcast::<gtk::CheckButton>()
    .unwrap();
    stale.set_active(true);
    page.emit_clicked();
    let after = selected.text();
    let context = glib::MainContext::default();
    let mut longest = Duration::ZERO;
    while list.row_at_index(0).is_some() {
        assert!(
            start.elapsed() < Duration::from_secs(12),
            "missing empty result"
        );
        let dispatch = Instant::now();
        if context.iteration(false) {
            longest = longest.max(dispatch.elapsed());
        } else {
            std::thread::sleep(Duration::from_micros(100));
        }
    }
    eprintln!(
        "typing handlers {input:?}, empty results after {:?}, longest GTK dispatch {longest:?}",
        start.elapsed()
    );
    eprintln!(
        "page/compare/export available while pending {stale_actions:?}, batch {before} -> {after}"
    );
    assert_eq!(
        after, before,
        "a stale activation selected rows from the previous filter"
    );
    assert_eq!(stale_actions, [false; 3]);
    assert_filter_busy(&results, false);
    filter.set_text("");
    super::tests::wait(|| list.row_at_index(0).is_some());
    assert!(!prev.is_sensitive());
    assert!(page.is_sensitive() && compare.is_sensitive() && export.is_sensitive());
    page.emit_clicked();
    assert_ne!(selected.text(), before, "the current page can be selected");
    // Replace an in-progress query after its first slice, then leave the
    // workspace during a second query. No partial page may be committed.
    let begin_partial = || {
        let _ = super::filter::take_partial_rows();
        filter.set_text(&query);
        let started = Instant::now();
        loop {
            let progress = super::filter::take_partial_rows();
            if progress != 0 {
                assert!(progress < DEFER_FILTER_AT);
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(12));
            if !context.iteration(false) {
                std::thread::sleep(Duration::from_micros(100));
            }
        }
        assert_filter_busy(&results, true);
        assert!(!page.is_sensitive());
    };
    let selected_before = selected.text();
    begin_partial();
    filter.set_text("");
    super::tests::wait(|| page.is_sensitive());
    assert!(list.row_at_index(PAGE_SIZE as i32 - 1).is_some());
    assert_eq!(selected.text(), selected_before);
    assert_filter_busy(&results, false);

    // Reordering and grouping do not change which files match. Keep the
    // selected file in view even if it moves to a different result page.
    let sort = find("jwm-knowledge-source-sort")
        .downcast::<gtk::ComboBoxText>()
        .unwrap();
    let layout = find("jwm-knowledge-source-layout")
        .downcast::<gtk::ComboBoxText>()
        .unwrap();
    list.select_row(list.row_at_index(37).as_ref());
    let choice = list.selected_row().unwrap().tooltip_text().unwrap();
    let detail = find("jwm-knowledge-source-preview-detail")
        .downcast::<gtk::Label>()
        .unwrap();
    super::tests::wait(|| detail.text() != "正在读取预览…");
    let reloads = Rc::new(Cell::new(0));
    let count = reloads.clone();
    let changed = detail.connect_label_notify(move |label| {
        if label.text() == "正在读取预览…" {
            count.set(count.get() + 1);
        }
    });
    let mut lost = Vec::new();
    for (control, id) in [
        (&sort, "name"),
        (&sort, "priority"),
        (&sort, "size"),
        (&sort, "recently-modified"),
        (&sort, "recently-added"),
        (&layout, "grouped"),
        (&layout, "list"),
    ] {
        while context.pending() {
            context.iteration(false);
        }
        let start = Instant::now();
        assert!(control.set_active_id(Some(id)));
        let handler = start.elapsed();
        assert!(
            !results.is_sensitive(),
            "{id} blocked on the full inventory"
        );
        assert_filter_busy(&results, true);
        assert!(!page.is_sensitive() && !compare.is_sensitive() && !export.is_sensitive());
        let mut longest = Duration::ZERO;
        let mut dispatches = 0;
        while !results.is_sensitive() || list.selected_row().is_none() {
            assert!(start.elapsed() < Duration::from_secs(12), "{id} timed out");
            let dispatch = Instant::now();
            if context.iteration(false) {
                longest = longest.max(dispatch.elapsed());
                dispatches += 1;
            } else {
                std::thread::sleep(Duration::from_micros(100));
            }
        }
        let ready = start.elapsed();
        let retained = list.selected_row().unwrap().tooltip_text().as_ref() == Some(&choice);
        eprintln!(
            "knowledge-source {id} handler={handler:?} ready={ready:?} longest={longest:?} dispatches={dispatches} retained={retained}"
        );
        if !retained {
            lost.push(id);
        }
        assert_eq!(selected.text(), selected_before);
        assert_filter_busy(&results, false);
    }
    assert!(
        lost.is_empty(),
        "reordering lost the selected path on {lost:?}"
    );
    // Replace the first sort after some work has already run, then
    // supersede the second while its callback is still queued.
    let _ = super::filter::take_partial_sort();
    assert!(sort.set_active_id(Some("name")));
    let start = Instant::now();
    while !super::filter::take_partial_sort() {
        assert!(start.elapsed() < Duration::from_secs(12));
        if !context.iteration(false) {
            std::thread::sleep(Duration::from_micros(100));
        }
    }
    assert_filter_busy(&results, true);
    step.emit_clicked();
    assert_eq!(
        list.selected_row().unwrap().tooltip_text().as_ref(),
        Some(&choice)
    );
    page.emit_clicked();
    assert_eq!(selected.text(), selected_before);
    assert!(sort.set_active_id(Some("size")));
    assert!(sort.set_active_id(Some("recently-added")));
    super::tests::wait(|| results.is_sensitive() && list.selected_row().is_some());
    assert_filter_busy(&results, false);
    assert_eq!(list.selected_row().unwrap().tooltip_text(), Some(choice));
    assert_eq!(selected.text(), selected_before);
    detail.disconnect(changed);
    assert_eq!(reloads.get(), 0, "sorting restarted the selected preview");

    // Collect a full batch in page order. The last page and checkbox
    // must respect the cap, even when the rest of the selection is hidden.
    let start = Instant::now();
    let mut slowest = Duration::ZERO;
    for _ in 1..super::batch::MAX_SELECTION.div_ceil(PAGE_SIZE) {
        assert!(next.is_sensitive());
        let clicked = Instant::now();
        next.emit_clicked();
        page.emit_clicked();
        slowest = slowest.max(clicked.elapsed());
    }
    eprintln!(
        "batch 2000 elapsed={:?} slowest_page_and_select={slowest:?}",
        start.elapsed()
    );
    assert!(selected.text().starts_with("已选 2000 "));
    if next.is_sensitive() {
        next.emit_clicked();
        let check = super::tests::named(
            list.row_at_index(0).unwrap().upcast_ref(),
            "jwm-knowledge-source-batch-check",
        )
        .unwrap()
        .downcast::<gtk::CheckButton>()
        .unwrap();
        assert!(!check.is_active());
        check.set_active(true);
        assert!(!check.is_active());
        page.emit_clicked();
        assert!(selected.text().starts_with("已选 2000 "));
    }
    batch.set_active(false);
    page.emit_clicked();
    batch.set_active(true);
    assert_eq!(
        selected.text(),
        before,
        "a retired batch action survived exit"
    );
    begin_partial();
    gtk::prelude::WidgetExt::activate_action(&window, "win.files-mode", None).unwrap();
    super::tests::wait(|| !filter.is_mapped());
    assert_eq!(super::filter::take_partial_rows(), 0);
    assert_filter_busy(&results, false);
    window.close();
}
