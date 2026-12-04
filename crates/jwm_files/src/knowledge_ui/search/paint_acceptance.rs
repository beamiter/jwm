//! Opt-in measurement from GTK search submission to a confirmed result paint.

use super::{TextIndex, display_path, text_workspace};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_content_index::SEARCH_RESULT_LIMIT;
use jwm_file_core::Cancellation;
use jwm_knowledge::store::Store;
use std::{
    cell::Cell,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const DOCUMENTS: usize = 10_000;
const LARGE_DOCUMENTS: usize = 100_000;
const WARMUPS: usize = 8;
const SAMPLES: usize = 48;
const MAX_P95: Duration = Duration::from_millis(200);
const LARGE_MAX_P95: Duration = Duration::from_millis(500);

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Expectation {
    query: String,
    title: String,
    first_path: String,
    last_path: String,
    count: i32,
    viewport_rows: Vec<(String, String)>,
}

impl Expectation {
    fn new(
        source: &Path,
        query: impl Into<String>,
        first: usize,
        last: usize,
        count: usize,
        check_viewport_tail: bool,
    ) -> Self {
        let viewport_rows = if check_viewport_tail {
            let step = (last - first).checked_div(count - 1).unwrap_or(0);
            (0..count)
                .map(|index| {
                    let number = first + index * step;
                    (
                        title(number),
                        display_path(&source.join(relative_path(number))),
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        Self {
            query: query.into(),
            title: title(first),
            first_path: display_path(&source.join(relative_path(first))),
            last_path: display_path(&source.join(relative_path(last))),
            count: count as i32,
            viewport_rows,
        }
    }

    fn painted(&self, results: &gtk::ListBox, viewport: &gtk::ScrolledWindow) -> bool {
        let Some(first) = results.row_at_index(0) else {
            return false;
        };
        if first.tooltip_text().as_deref() != Some(self.first_path.as_str())
            || results.row_at_index(self.count).is_some()
            || results
                .row_at_index(self.count - 1)
                .and_then(|row| row.tooltip_text())
                .as_deref()
                != Some(self.last_path.as_str())
        {
            return false;
        }
        let Some(label) = visible_title(&first, viewport) else {
            return false;
        };
        if label.text() != self.title {
            return false;
        }
        if self.viewport_rows.len() <= 1 {
            return true;
        }
        let visible_tail = (1..self.count)
            .map_while(|index| {
                let row = results.row_at_index(index)?;
                let label = visible_title(&row, viewport)?;
                Some((index as usize, row, label))
            })
            .last();
        visible_tail.is_some_and(|(index, row, label)| {
            let (title, path) = &self.viewport_rows[index];
            label.text() == *title && row.tooltip_text().as_deref() == Some(path.as_str())
        })
    }
}

fn visible_title(row: &gtk::ListBoxRow, viewport: &gtk::ScrolledWindow) -> Option<gtk::Label> {
    let label = row
        .child()
        .and_then(|body| body.first_child())
        .and_downcast::<gtk::Label>()?;
    let visible = label.is_mapped()
        && label.compute_bounds(viewport).is_some_and(|bounds| {
            bounds.width() > 0.0
                && bounds.height() > 0.0
                && bounds.x() >= 0.0
                && bounds.y() >= 0.0
                && bounds.x() < viewport.width() as f32
                && bounds.y() + bounds.height() <= viewport.height() as f32
        });
    visible.then_some(label)
}

fn title(number: usize) -> String {
    format!("Research {number:05}")
}

fn relative_path(number: usize) -> PathBuf {
    let ext = if number.is_multiple_of(2) {
        "md"
    } else {
        "txt"
    };
    PathBuf::from(format!(
        "shelf-{:03}/document-{number:05}.{ext}",
        number / 100
    ))
}

fn write_corpus(source: &Path, documents: usize) -> usize {
    let filler =
        "A baseline text document keeps enough repeated surrounding words for lexical retrieval.\n"
            .repeat(11);
    let mut corpus_bytes = 0;
    for number in 0..documents {
        let path = source.join(relative_path(number));
        if number.is_multiple_of(100) {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        let markdown = if number.is_multiple_of(2) { "# " } else { "" };
        let phrase = if number.is_multiple_of(2) {
            "Contact constraint review"
        } else {
            "Controls experiment"
        };
        let technical = if number % 3 == 1 {
            "jwm_core playlist-pos"
        } else {
            "Terminal work"
        };
        let cjk = if number % 5 == 3 { "研究" } else { "验证" };
        let body = format!(
            "{markdown}{}\n{phrase} · {technical} {cjk} archive-id-{number:05}\n{filler}",
            title(number)
        );
        corpus_bytes += body.len();
        fs::write(path, body).unwrap();
    }
    corpus_bytes
}

fn named(widget: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
    if widget.widget_name() == name {
        return Some(widget.clone());
    }
    let mut child = widget.first_child();
    while let Some(widget) = child {
        if let Some(found) = named(&widget, name) {
            return Some(found);
        }
        child = widget.next_sibling();
    }
    None
}

fn wait_for_ready(ready: impl FnMut() -> bool) {
    wait_until_ready(Duration::from_secs(12), ready);
}

fn wait_until_ready(timeout: Duration, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "GTK Knowledge search did not become ready"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
#[ignore = "requires an isolated native display, XDG directories and a 10,000-document fixture"]
fn native_knowledge_research_10k_warm_first_paint() {
    measure_first_paint(DOCUMENTS, MAX_P95);
}

#[test]
#[ignore = "requires an isolated native display, XDG directories and a 100,000-document fixture"]
fn native_knowledge_research_100k_warm_first_paint() {
    measure_first_paint(LARGE_DOCUMENTS, LARGE_MAX_P95);
}

#[test]
#[ignore = "requires an isolated native display and XDG directories"]
fn native_knowledge_warm_space_switch_and_excerpt_first_paint() {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG_DATA_HOME"));
    let state = PathBuf::from(std::env::var_os("XDG_STATE_HOME").expect("isolated XDG_STATE_HOME"));
    assert!(data.starts_with(std::env::temp_dir()) && state.starts_with(std::env::temp_dir()));
    let fixture = Fixture(data.join(format!("knowledge-workflow-{}", std::process::id())));
    let names = ["A Archive", "B Archive"];
    let mut store = Store::from_environment().unwrap();
    let index = TextIndex::from_environment().unwrap();
    let cancel = Cancellation::default();
    let body = concat!(
        "A previously verified waveform.\n\nAnother verified observation.\n",
        "An indexed reference.\n",
    );
    let ranges = [2..30, 35..62];
    let mut paths = Vec::new();
    for (slot, name) in names.into_iter().enumerate() {
        let space = store.create_space(name).unwrap();
        let source = fixture.0.join(name);
        fs::create_dir_all(&source).unwrap();
        let relative = Path::new("Evidence.md");
        let path = source.join(relative);
        fs::write(&path, body).unwrap();
        paths.push(display_path(&path));
        if slot == 1 {
            fs::write(source.join("Uncollected.txt"), "Second indexed file").unwrap();
        }
        text_workspace::attach_root(&mut store, space, &source).unwrap();
        let opened =
            text_workspace::register_text(&mut store, space, &source, relative, &cancel).unwrap();
        if slot == 0 {
            for (counter, range) in ranges.iter().cloned().enumerate() {
                text_workspace::capture_selection(
                    &mut store,
                    space,
                    &opened,
                    text_workspace::CaptureSelection {
                        request_id: &format!("{:032x}", counter + 1),
                        range,
                        comment: "",
                        markdown_hint: None,
                    },
                )
                .unwrap();
            }
        }
        let root = store.roots(space).unwrap().remove(0);
        assert_eq!(
            index
                .rebuild(&store, space, &root, &cancel)
                .unwrap()
                .indexed,
            slot + 1
        );
    }
    drop(store);

    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", false);
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.KnowledgeWorkflowFirstPaint")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &fixture.0,
        &fixture.0,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let find = |name| named(window.upcast_ref(), name).unwrap();
    let spaces: gtk::ComboBoxText = find("jwm-knowledge-spaces").downcast().unwrap();
    let documents: gtk::ListBox = find("jwm-knowledge-documents").downcast().unwrap();
    let query: gtk::Entry = find("jwm-knowledge-query").downcast().unwrap();
    let results: gtk::ListBox = find("jwm-knowledge-search-results").downcast().unwrap();
    let excerpts: gtk::ListBox = find("jwm-knowledge-excerpts").downcast().unwrap();
    let reader: gtk::TextView = find("jwm-knowledge-reader").downcast().unwrap();
    wait_for_ready(|| window.is_mapped() && window.frame_clock().is_some());
    let clock = window.frame_clock().unwrap();
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    wait_for_ready(|| documents.row_at_index(0).is_some());
    // Measure the indexed source row here. The exact quotation hops below
    // have their own first-paint samples.
    query.set_text("indexed reference");
    query.emit_activate();
    wait_for_ready(|| scoped_first_result(&results, &paths[0]));

    let mut switches = Vec::new();
    for attempt in 0..WARMUPS + SAMPLES {
        let slot = (attempt + 1) % names.len();
        let ready = {
            let results = results.clone();
            let destination = paths[slot].clone();
            move || scoped_first_result(&results, &destination)
        };
        let elapsed = measure_visible_frame(&clock, || spaces.set_active(Some(slot as u32)), ready);
        if attempt >= WARMUPS {
            switches.push(elapsed);
        }
    }
    assert_eq!(spaces.active_text().as_deref(), Some(names[0]));
    query.set_text("");
    wait_for_ready(|| documents.is_mapped());
    documents.select_row(documents.row_at_index(0).as_ref());
    wait_for_ready(|| excerpts.row_at_index(1).is_some());
    let buffer = reader.buffer();
    let tag = buffer.tag_table().lookup(super::super::QUOTE_TAG).unwrap();
    let mut jumps = Vec::new();
    for attempt in 0..WARMUPS + SAMPLES {
        let row_number = attempt % ranges.len();
        let row = excerpts.row_at_index(row_number as i32).unwrap();
        let start = ranges[row_number].start as i32;
        let end = ranges[row_number].end as i32;
        let ready = {
            let reader = reader.clone();
            let buffer = buffer.clone();
            let tag = tag.clone();
            move || {
                reader.is_mapped()
                    && buffer.iter_at_offset(start).starts_tag(Some(&tag))
                    && buffer.iter_at_offset(end).ends_tag(Some(&tag))
            }
        };
        let elapsed = measure_visible_frame(
            &clock,
            || excerpts.emit_by_name::<()>("row-activated", &[&row]),
            ready,
        );
        if attempt >= WARMUPS {
            jumps.push(elapsed);
        }
    }
    window.destroy();
    for (action, samples, budget) in [
        (
            "indexed-space-switch",
            &mut switches,
            Duration::from_millis(200),
        ),
        (
            "cached-excerpt-reopen",
            &mut jumps,
            Duration::from_millis(300),
        ),
    ] {
        samples.sort_unstable();
        let p95 = nearest_rank(samples, 95);
        println!(
            "knowledge-workflow-first-paint action={action} release={} warmups={WARMUPS} samples={SAMPLES} p50_ms={:.3} p95_ms={:.3} max_ms={:.3}",
            !cfg!(debug_assertions),
            millis(nearest_rank(samples, 50)),
            millis(p95),
            millis(*samples.last().unwrap()),
        );
        if !cfg!(debug_assertions) {
            assert!(p95 <= budget, "{action} P95 {p95:?} exceeded {budget:?}");
        }
    }
}

fn scoped_first_result(results: &gtk::ListBox, path: &str) -> bool {
    results
        .row_at_index(0)
        .is_some_and(|row| row.is_mapped() && row.tooltip_text().as_deref() == Some(path))
        && results.row_at_index(1).is_none()
}

fn measure_visible_frame(
    clock: &gtk::gdk::FrameClock,
    action: impl FnOnce(),
    ready: impl Fn() -> bool + 'static,
) -> Duration {
    let start = Rc::new(Cell::new(Instant::now()));
    let painted = Rc::new(Cell::new(None));
    let handler = clock.connect_after_paint({
        let start = start.clone();
        let painted = painted.clone();
        move |_| {
            if painted.get().is_none() && ready() {
                painted.set(Some(start.get().elapsed()));
            }
        }
    });
    start.set(Instant::now());
    action();
    wait_for_ready(|| painted.get().is_some());
    clock.disconnect(handler);
    painted.get().unwrap()
}

fn measure_first_paint(documents: usize, max_p95: Duration) {
    let check_viewport_tail = documents == LARGE_DOCUMENTS;
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG_DATA_HOME"));
    let state = PathBuf::from(std::env::var_os("XDG_STATE_HOME").expect("isolated XDG_STATE_HOME"));
    assert!(data.starts_with(std::env::temp_dir()) && state.starts_with(std::env::temp_dir()));
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(data.join(format!("knowledge-first-paint-{nonce}")));
    let source = fixture.0.join("Documents");
    let started = Instant::now();
    let corpus_bytes = write_corpus(&source, documents);
    let corpus_elapsed = started.elapsed();
    let mut store = Store::from_environment().unwrap();
    let space_name = format!("Research {}k {nonce}", documents / 1000);
    let space = store.create_space(&space_name).unwrap();
    text_workspace::attach_root(&mut store, space, &source).unwrap();
    let root = store.roots(space).unwrap().remove(0);
    let index = TextIndex::from_environment().unwrap();
    let started = Instant::now();
    let scan = index
        .rebuild(&store, space, &root, &Cancellation::default())
        .unwrap();
    if check_viewport_tail {
        eprintln!(
            "knowledge-search-setup documents={documents} corpus_ms={:.3} index_ms={:.3} indexed={} skipped={}",
            millis(corpus_elapsed),
            millis(started.elapsed()),
            scan.indexed,
            scan.skipped,
        );
    }
    assert_eq!((scan.indexed, scan.skipped), (documents, 0));

    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", false);
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.KnowledgeResearchFirstPaint")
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
    if check_viewport_tail {
        let display = gtk::prelude::WidgetExt::display(&window);
        assert!(
            matches!(
                (
                    std::env::var("GDK_BACKEND").as_deref(),
                    display.type_().name()
                ),
                (Ok("x11"), "GdkX11Display") | (Ok("wayland"), "GdkWaylandDisplay")
            ),
            "100k measurement requires an explicitly selected native GDK backend"
        );
    }
    let widget = window.upcast_ref::<gtk::Widget>();
    let find = |name| named(widget, name).unwrap();
    let spaces: gtk::ComboBoxText = find("jwm-knowledge-spaces").downcast().unwrap();
    let entry: gtk::Entry = find("jwm-knowledge-query").downcast().unwrap();
    let index_status: gtk::Label = find("jwm-knowledge-index-status").downcast().unwrap();
    let submit: gtk::Button = find("jwm-knowledge-search").downcast().unwrap();
    let results: gtk::ListBox = find("jwm-knowledge-search-results").downcast().unwrap();
    let viewport = results
        .ancestor(gtk::ScrolledWindow::static_type())
        .and_downcast::<gtk::ScrolledWindow>()
        .unwrap();
    wait_for_ready(|| window.is_mapped() && window.frame_clock().is_some());
    let clock = window.frame_clock().unwrap();
    let files_painted = Rc::new(Cell::new(false));
    let first_frame = clock.connect_after_paint({
        let files_painted = files_painted.clone();
        move |_| files_painted.set(true)
    });
    window.queue_draw();
    wait_for_ready(|| files_painted.get());
    clock.disconnect(first_frame);

    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    wait_for_ready(|| spaces.active_text().as_deref() == Some(space_name.as_str()));
    wait_until_ready(Duration::from_secs(75), || {
        index_status
            .text()
            .contains(&format!("已索引 {documents} 项"))
    });
    entry.grab_focus();
    let queries = Rc::new([
        Expectation::new(
            &source,
            "\"contact constraint\"",
            0,
            (SEARCH_RESULT_LIMIT - 1) * 2,
            SEARCH_RESULT_LIMIT,
            check_viewport_tail,
        ),
        Expectation::new(
            &source,
            "jwm_core playlist-pos",
            1,
            (SEARCH_RESULT_LIMIT - 1) * 3 + 1,
            SEARCH_RESULT_LIMIT,
            check_viewport_tail,
        ),
        Expectation::new(
            &source,
            "研究",
            3,
            (SEARCH_RESULT_LIMIT - 1) * 5 + 3,
            SEARCH_RESULT_LIMIT,
            check_viewport_tail,
        ),
        Expectation::new(
            &source,
            format!("archive-id-{:05}", documents - 1),
            documents - 1,
            documents - 1,
            1,
            check_viewport_tail,
        ),
    ]);
    let pending = Rc::new(Cell::new(None::<(usize, Instant)>));
    let painted = Rc::new(Cell::new(None::<Duration>));
    let event_loop = glib::MainLoop::new(None, false);
    let handler = clock.connect_after_paint({
        let queries = queries.clone();
        let pending = pending.clone();
        let painted = painted.clone();
        let event_loop = event_loop.clone();
        let submit = submit.clone();
        let results = results.clone();
        let viewport = viewport.clone();
        move |_| {
            let frame = Instant::now();
            if let Some((query, submitted)) = pending.get()
                && submit.is_sensitive()
                && queries[query].painted(&results, &viewport)
            {
                pending.set(None);
                painted.set(Some(frame.duration_since(submitted)));
                event_loop.quit();
            }
        }
    });

    let mut samples = Vec::with_capacity(SAMPLES);
    let mut by_query = [const { Vec::new() }; 4];
    for attempt in 0..WARMUPS + SAMPLES {
        let query = attempt % queries.len();
        entry.set_text(&queries[query].query);
        wait_for_ready(|| submit.is_sensitive());
        assert!(results.row_at_index(0).is_none());
        let timeout_loop = event_loop.clone();
        let timed_out = Rc::new(Cell::new(false));
        let timeout = glib::timeout_add_local_once(Duration::from_secs(10), {
            let timed_out = timed_out.clone();
            move || {
                timed_out.set(true);
                timeout_loop.quit();
            }
        });
        painted.set(None);
        pending.set(Some((query, Instant::now())));
        entry.emit_activate();
        if painted.get().is_none() {
            event_loop.run();
        }
        if timed_out.get() && check_viewport_tail {
            eprintln!(
                "knowledge-search-timeout query={:?} first={:?} expected_first={:?} viewport={}x{} results={}x{}",
                queries[query].query,
                results.row_at_index(0).and_then(|row| row.tooltip_text()),
                queries[query].first_path,
                viewport.width(),
                viewport.height(),
                results.width(),
                results.height(),
            );
        }
        assert!(
            !timed_out.get(),
            "No matching after-paint for {:?}",
            queries[query].query
        );
        timeout.remove();
        let elapsed = painted
            .take()
            .unwrap_or_else(|| panic!("No matching after-paint for {:?}", queries[query].query));
        if attempt >= WARMUPS {
            samples.push(elapsed);
            if check_viewport_tail {
                by_query[query].push(elapsed);
            }
        }
    }
    clock.disconnect(handler);
    window.destroy();

    samples.sort_unstable();
    let p95 = nearest_rank(&samples, 95);
    println!(
        "knowledge-search-first-paint documents={documents} corpus_bytes={corpus_bytes} backend={} gtk={}.{}.{} release={} warmups={WARMUPS} samples={SAMPLES} p50_ms={:.3} p95_ms={:.3} max_ms={:.3}",
        std::env::var("GDK_BACKEND").unwrap_or_else(|_| "default".into()),
        gtk::major_version(),
        gtk::minor_version(),
        gtk::micro_version(),
        !cfg!(debug_assertions),
        millis(nearest_rank(&samples, 50)),
        millis(p95),
        millis(*samples.last().unwrap())
    );
    if check_viewport_tail {
        for (expectation, samples) in queries.iter().zip(&mut by_query) {
            samples.sort_unstable();
            println!(
                "knowledge-search-query query={:?} samples={} p50_ms={:.3} p95_ms={:.3} max_ms={:.3}",
                expectation.query,
                samples.len(),
                millis(nearest_rank(samples, 50)),
                millis(nearest_rank(samples, 95)),
                millis(*samples.last().unwrap()),
            );
        }
    }
    if !cfg!(debug_assertions) {
        assert!(
            p95 <= max_p95,
            "warm GTK result first paint P95 {p95:?} exceeded {max_p95:?}"
        );
    }
}

fn nearest_rank(samples: &[Duration], percent: usize) -> Duration {
    samples[(samples.len() * percent).div_ceil(100) - 1]
}

fn millis(elapsed: Duration) -> f64 {
    elapsed.as_secs_f64() * 1000.0
}
