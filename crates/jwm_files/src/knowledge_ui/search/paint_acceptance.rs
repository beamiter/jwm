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
const WARMUPS: usize = 8;
const SAMPLES: usize = 48;
const MAX_P95: Duration = Duration::from_millis(200);

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Expectation {
    query: &'static str,
    title: String,
    first_path: String,
    last_path: String,
    count: i32,
}

impl Expectation {
    fn new(source: &Path, query: &'static str, first: usize, last: usize, count: usize) -> Self {
        Self {
            query,
            title: title(first),
            first_path: display_path(&source.join(relative_path(first))),
            last_path: display_path(&source.join(relative_path(last))),
            count: count as i32,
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
        let Some(label) = first
            .child()
            .and_then(|body| body.first_child())
            .and_downcast::<gtk::Label>()
        else {
            return false;
        };
        label.is_mapped()
            && label.text() == self.title
            && label.compute_bounds(viewport).is_some_and(|bounds| {
                bounds.width() > 0.0
                    && bounds.height() > 0.0
                    && bounds.x() >= 0.0
                    && bounds.y() >= 0.0
                    && bounds.x() < viewport.width() as f32
                    && bounds.y() + bounds.height() <= viewport.height() as f32
            })
    }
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

fn write_corpus(source: &Path) -> usize {
    let filler =
        "A baseline text document keeps enough repeated surrounding words for lexical retrieval.\n"
            .repeat(11);
    let mut corpus_bytes = 0;
    for number in 0..DOCUMENTS {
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

fn wait_for_ready(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(12);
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
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG_DATA_HOME"));
    let state = PathBuf::from(std::env::var_os("XDG_STATE_HOME").expect("isolated XDG_STATE_HOME"));
    assert!(data.starts_with(std::env::temp_dir()) && state.starts_with(std::env::temp_dir()));
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let fixture = Fixture(data.join(format!("knowledge-first-paint-{nonce}")));
    let source = fixture.0.join("Documents");
    let corpus_bytes = write_corpus(&source);
    let mut store = Store::from_environment().unwrap();
    let space_name = format!("Research 10k {nonce}");
    let space = store.create_space(&space_name).unwrap();
    text_workspace::attach_root(&mut store, space, &source).unwrap();
    let root = store.roots(space).unwrap().remove(0);
    let index = TextIndex::from_environment().unwrap();
    let scan = index
        .rebuild(&store, space, &root, &Cancellation::default())
        .unwrap();
    assert_eq!((scan.indexed, scan.skipped), (DOCUMENTS, 0));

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
    let widget = window.upcast_ref::<gtk::Widget>();
    let find = |name| named(widget, name).unwrap();
    let spaces: gtk::ComboBoxText = find("jwm-knowledge-spaces").downcast().unwrap();
    let entry: gtk::Entry = find("jwm-knowledge-query").downcast().unwrap();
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
    entry.grab_focus();
    let queries = Rc::new([
        Expectation::new(
            &source,
            "\"contact constraint\"",
            0,
            (SEARCH_RESULT_LIMIT - 1) * 2,
            SEARCH_RESULT_LIMIT,
        ),
        Expectation::new(
            &source,
            "jwm_core playlist-pos",
            1,
            (SEARCH_RESULT_LIMIT - 1) * 3 + 1,
            SEARCH_RESULT_LIMIT,
        ),
        Expectation::new(
            &source,
            "研究",
            3,
            (SEARCH_RESULT_LIMIT - 1) * 5 + 3,
            SEARCH_RESULT_LIMIT,
        ),
        Expectation::new(&source, "archive-id-09999", DOCUMENTS - 1, DOCUMENTS - 1, 1),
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
    for attempt in 0..WARMUPS + SAMPLES {
        let query = attempt % queries.len();
        entry.set_text(queries[query].query);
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
        }
    }
    clock.disconnect(handler);
    window.destroy();

    samples.sort_unstable();
    let nearest_rank = |percent: usize| samples[(samples.len() * percent).div_ceil(100) - 1];
    let p95 = nearest_rank(95);
    let millis = |elapsed: Duration| elapsed.as_secs_f64() * 1000.0;
    println!(
        "knowledge-search-first-paint documents={DOCUMENTS} corpus_bytes={corpus_bytes} backend={} gtk={}.{}.{} release={} warmups={WARMUPS} samples={SAMPLES} p50_ms={:.3} p95_ms={:.3} max_ms={:.3}",
        std::env::var("GDK_BACKEND").unwrap_or_else(|_| "default".into()),
        gtk::major_version(),
        gtk::minor_version(),
        gtk::micro_version(),
        !cfg!(debug_assertions),
        millis(nearest_rank(50)),
        millis(p95),
        millis(*samples.last().unwrap())
    );
    if !cfg!(debug_assertions) {
        assert!(
            p95 <= MAX_P95,
            "warm GTK result first paint P95 {p95:?} exceeded {MAX_P95:?}"
        );
    }
}
