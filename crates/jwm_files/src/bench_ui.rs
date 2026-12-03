use super::*;
use std::time::Instant;
use std::{
    fs,
    time::{SystemTime, UNIX_EPOCH},
};

mod thumbnail_probe;

const COUNTS: [usize; 4] = [100, 1_000, 10_000, 100_000];
const MILLION_ENTRIES: usize = 1_000_000;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("jwm-files-ui-bench-{}-{nonce}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn visit(widget: &gtk::Widget, accept: &mut impl FnMut(&gtk::Widget) -> bool) -> bool {
    if accept(widget) {
        return true;
    }
    let mut child = widget.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        if visit(&widget, accept) {
            return true;
        }
    }
    false
}

fn until(ready: impl FnMut() -> bool) {
    wait_for(Duration::from_secs(8), ready);
}

fn wait_for(timeout: Duration, mut ready: impl FnMut() -> bool) {
    let context = glib::MainContext::default();
    let end = Instant::now() + timeout;
    while !ready() {
        assert!(
            Instant::now() < end,
            "timed out waiting for visible listing"
        );
        if !context.iteration(false) {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

pub(crate) fn listing_trace_start() -> Option<Instant> {
    (std::env::var("JWM_FILE_LIST_TRACE").as_deref() == Ok("1")).then(Instant::now)
}

fn display_ms(value: Duration) -> f64 {
    value.as_secs_f64() * 1_000.0
}

fn bench_size_supported(entries: usize) -> bool {
    COUNTS.contains(&entries) || entries == MILLION_ENTRIES
}

fn listing_timeout(entries: usize) -> Duration {
    Duration::from_secs(if entries == MILLION_ENTRIES { 90 } else { 8 })
}

fn process_peak_rss_kib() -> Option<u64> {
    fs::read_to_string("/proc/self/status")
        .ok()?
        .lines()
        .find_map(|line| {
            let mut value = line.strip_prefix("VmHWM:")?.split_whitespace();
            let kibibytes = value.next()?.parse::<u64>().ok()?;
            (value.next()? == "kB").then_some(kibibytes)
        })
}

#[test]
#[ignore = "opt-in benchmark requiring a private graphic display"]
fn native_listing_benchmark() {
    gtk::init().unwrap();
    let display = gtk::gdk::Display::default().unwrap();
    let samples =
        std::env::var("JWM_FILE_BENCH_SAMPLES").map_or(20, |value| value.parse::<usize>().unwrap());
    assert!((5..=100).contains(&samples));
    let sizes = std::env::var("JWM_FILE_BENCH_ENTRIES").map_or_else(
        |_| COUNTS.to_vec(),
        |value| vec![value.parse::<usize>().unwrap()],
    );
    assert!(sizes.iter().copied().all(bench_size_supported));
    let fixture = Fixture::new();
    let base = fixture.0.join("baseline");
    fs::create_dir(&base).unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.ListingBenchmark")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(None::<&gio::Cancellable>).unwrap();
    open_window(
        &app,
        &base,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    until(|| window.is_mapped() && window.frame_clock().is_some());
    let clock = window.frame_clock().unwrap();
    let mut address = None;
    assert!(visit(window.upcast_ref(), &mut |widget| {
        address = widget.clone().downcast::<gtk::Entry>().ok();
        address.is_some()
    }));
    let address = address.unwrap();
    let primary = primary_list(&window);

    let navigate = |target: &Path| {
        gtk::prelude::WidgetExt::activate_action(&window, "win.location", None).unwrap();
        address.set_text(&target.to_string_lossy());
        address.emit_activate();
    };
    let first_row = |name: &str| {
        committed_rows(&primary).is_some_and(|model| {
            model.native_name_at(0).as_deref() == Some(std::ffi::OsStr::new(name))
        }) && visit(primary.upcast_ref(), &mut |widget| {
            widget.is_mapped()
                && widget
                    .downcast_ref::<gtk::Label>()
                    .is_some_and(|label| label.text().as_str() == name)
        })
    };
    let at = |path: &Path| {
        window
            .title()
            .is_some_and(|value| value.as_str() == crate::browser_title(path.as_os_str()))
    };
    println!(
        "measure: warm directory switch to confirmed client paint; {}; GTK {}.{}.{}; fixture: {}",
        display.type_().name(),
        gtk::major_version(),
        gtk::minor_version(),
        gtk::micro_version(),
        fixture.0.display()
    );
    println!("entries,samples,p50_ms,p95_ms,max_ms");
    for entries in sizes {
        let path = fixture.0.join(entries.to_string());
        fs::create_dir(&path).unwrap();
        let marker = format!("00-benchmark-entry-{entries}");
        fs::File::create_new(path.join(&marker)).unwrap();
        for index in 1..entries {
            fs::File::create_new(path.join(format!("entry-{index:06}"))).unwrap();
        }
        navigate(&path);
        wait_for(listing_timeout(entries), || at(&path) && first_row(&marker));

        let mut results = Vec::with_capacity(samples);
        for _ in 0..samples {
            navigate(&base);
            until(|| at(&base) && !first_row(&marker));
            let start = Instant::now();
            navigate(&path);
            wait_for(listing_timeout(entries), || at(&path) && first_row(&marker));
            let painted = Rc::new(Cell::new(false));
            let handler = clock.connect_after_paint({
                let painted = painted.clone();
                move |_| painted.set(true)
            });
            window.queue_draw();
            until(|| painted.get());
            results.push(start.elapsed());
            clock.disconnect(handler);
        }
        results.sort_unstable();
        let ranked = |rank: usize| display_ms(results[(samples * rank).div_ceil(100) - 1]);
        println!(
            "{entries},{samples},{:.3},{:.3},{:.3}",
            ranked(50),
            ranked(95),
            display_ms(results[samples - 1])
        );
        if entries == 100_000 {
            let model = committed_rows(&primary).unwrap();
            assert_eq!(model.n_items(), entries as u32);
            assert_eq!(model.native_name_at(0), Some(marker.as_str().into()));
            for position in 1..model.n_items() {
                assert_eq!(
                    model.native_name_at(position),
                    Some(format!("entry-{position:06}").into())
                );
            }
            navigate(&base);
            until(|| at(&base) && model.n_items() == 0);
            let chosen = Rc::new(Cell::new(false));
            let handler = select_provisional_first_row(&primary, &chosen, || {});
            navigate(&path);
            until(|| at(&path) && first_row(&marker));
            primary.disconnect(handler);
            assert!(
                chosen.get(),
                "large directory never showed a selectable prefix"
            );
            let committed = primary.model().unwrap();
            assert_eq!(committed.selection().size(), 1);
            assert!(committed.is_selected(0));
            navigate(&base);
            until(|| at(&base) && model.n_items() == 0);

            let intermediate = fixture.0.join("middle");
            let target = fixture.0.join("final");
            fs::create_dir(&intermediate).unwrap();
            fs::create_dir(&target).unwrap();
            fs::File::create_new(intermediate.join("middle-only")).unwrap();
            fs::File::create_new(target.join("final-only")).unwrap();

            chosen.set(false);
            let handler = select_provisional_first_row(&primary, &chosen, {
                let (address, target) = (address.clone(), target.clone());
                move || {
                    address.set_text(&native_path::path_text(&target).0);
                    address.emit_activate();
                }
            });
            navigate(&path);
            confirm_native_listing(&window, &target, "final-only");
            primary.disconnect(handler);
            assert!(chosen.get(), "large directory prefix was never superseded");
            assert!(primary.model().unwrap().selection().is_empty());
            gtk::prelude::WidgetExt::activate_action(&window, "win.back", None).unwrap();
            until(|| at(&base) && model.n_items() == 0);
            println!(
                "files-list-prefix native selection survived commit and was discarded on supersession"
            );

            let published = Rc::new(RefCell::new(Vec::new()));
            let changed = model.connect_items_changed({
                let published = published.clone();
                move |model, _, _, _| {
                    if let Some(name) = model.native_name_at(0) {
                        published.borrow_mut().push(name);
                    }
                }
            });
            // Submit the burst in one GTK input turn. The scan worker can run
            // concurrently, but only the final request may commit.
            for destination in [&path, &intermediate, &path, &target] {
                navigate(destination);
            }
            confirm_native_listing(&window, &target, "final-only");
            assert_eq!(committed_rows(&primary).unwrap(), model);
            assert_eq!(model.n_items(), 1);
            assert_eq!(model.native_name_at(0), Some("final-only".into()));
            let published = published.borrow();
            assert!(!published.is_empty());
            assert!(published.iter().all(|name| name == "final-only"));
            model.disconnect(changed);
            gtk::prelude::WidgetExt::activate_action(&window, "win.back", None).unwrap();
            until(|| at(&base) && model.n_items() == 0);
            println!(
                "files-list-burst 100000/middle/100000/final committed only final; Back returned to baseline"
            );
        } else {
            navigate(&base);
            until(|| at(&base) && !first_row(&marker));
        }
        fs::remove_dir_all(path).unwrap();
    }
    window.close();
}

fn select_provisional_first_row(
    list: &gtk::ListView,
    chosen: &Rc<Cell<bool>>,
    after: impl Fn() + 'static,
) -> glib::SignalHandlerId {
    let chosen = chosen.clone();
    list.connect_model_notify(move |list| {
        if displayed_rows(list).is_some_and(|rows| rows.is_provisional()) && !chosen.replace(true) {
            list.activate_action("list.select-item", Some(&(0u32, false, false).to_variant()))
                .unwrap();
            assert!(list.model().unwrap().is_selected(0));
            after();
        }
    })
}

const PREFIX_OPEN_DOCUMENT: &str = "00-prefix document.txt";

#[derive(Default)]
pub(super) struct PrefixOpenGate(std::sync::Mutex<Option<mpsc::Receiver<()>>>);

impl PrefixOpenGate {
    fn hold_next(&self) -> mpsc::Sender<()> {
        let (resume, paused) = mpsc::channel();
        assert!(self.0.lock().unwrap().replace(paused).is_none());
        resume
    }

    pub(super) fn signal(&self, wake: &Wake) {
        let paused = self.0.lock().unwrap().take();
        wake.signal();
        if let Some(paused) = paused {
            // Dropping the sender on failure also lets the worker exit.
            let _ = paused.recv_timeout(Duration::from_secs(12));
        }
    }
}

thread_local! {
    static PREFIX_OPEN_GATE: RefCell<Option<Arc<PrefixOpenGate>>> = const { RefCell::new(None) };
}

pub(super) fn take_prefix_open_gate() -> Option<Arc<PrefixOpenGate>> {
    PREFIX_OPEN_GATE.with(RefCell::take)
}

#[test]
#[ignore = "requires private GTK/X11 and a D-Bus session"]
fn native_provisional_open_dispatches_only_the_witnessed_file_before_commit() {
    let fixture = Fixture::new();
    let config = fixture.0.join("config");
    let data = fixture.0.join("data");
    fs::create_dir(&config).unwrap();
    fs::create_dir_all(data.join("applications")).unwrap();
    fs::write(
        config.join("mimeapps.list"),
        "[Default Applications]\ntext/plain=org.jwm.PrefixOpenTest.desktop;\n",
    )
    .unwrap();
    let handler = fixture.0.join("record.py");
    fs::write(
        &handler,
        r#"import os, pathlib, sys
path = pathlib.Path(sys.argv[1])
with pathlib.Path(__file__).with_name('opened').open('ab') as receipt:
    receipt.write(os.fsencode(path) + b'\0' + path.read_bytes() + b'\0')
"#,
    )
    .unwrap();
    fs::write(
        data.join("applications/org.jwm.PrefixOpenTest.desktop"),
        format!(
            "[Desktop Entry]\nName=Prefix Open Test\nType=Application\nExec=/usr/bin/python3 \"{}\" %f\nMimeType=text/plain;\nNoDisplay=true\n",
            handler.display()
        ),
    )
    .unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "bench_ui::provisional_open_child",
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("JWM_FILE_PREFIX_OPEN_ROOT", &fixture.0)
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_CONFIG_DIRS", &config)
        .env("XDG_DATA_HOME", &data)
        .env("XDG_STATE_HOME", fixture.0.join("state"))
        .env("XDG_CACHE_HOME", fixture.0.join("cache"))
        .status()
        .unwrap();
    assert!(
        result.success(),
        "native prefix Open child exited with {result}"
    );
}

#[test]
#[ignore = "internal child for the isolated prefix Open regression"]
fn provisional_open_child() {
    use std::os::unix::ffi::OsStrExt;

    let root = PathBuf::from(std::env::var_os("JWM_FILE_PREFIX_OPEN_ROOT").unwrap());
    let initial = root.join("initial");
    let large = root.join("large");
    let superseding = root.join("superseding");
    for path in [&initial, &large, &superseding] {
        fs::create_dir(path).unwrap();
    }
    fs::write(initial.join("initial.txt"), b"initial\n").unwrap();
    fs::write(superseding.join("superseding.txt"), b"superseding\n").unwrap();
    let document = large.join(PREFIX_OPEN_DOCUMENT);
    fs::write(&document, b"witnessed prefix\n").unwrap();
    for index in 0..100_000 {
        fs::File::create_new(large.join(format!("entry-{index:06}"))).unwrap();
    }
    let receipt = root.join("opened");
    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.PrefixOpenAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let gate = Arc::new(PrefixOpenGate::default());
    PREFIX_OPEN_GATE.with(|slot| slot.replace(Some(gate.clone())));
    open_window(&app, &initial, &root, &[], &copy_ui::CopyBuffer::default());
    let window = app.active_window().unwrap();
    let primary = primary_list(&window);
    let mut address = None;
    assert!(visit(window.upcast_ref(), &mut |widget| {
        address = widget.clone().downcast::<gtk::Entry>().ok();
        address.is_some()
    }));
    let address = address.unwrap();
    let mut status = None;
    assert!(visit(window.upcast_ref(), &mut |widget| {
        if widget.widget_name() == "jwm-files-directory-status" {
            status = widget.clone().downcast::<gtk::Label>().ok();
        }
        status.is_some()
    }));
    let status = status.unwrap();
    let navigate = |path: &Path| {
        gtk::prelude::WidgetExt::activate_action(&window, "win.location", None).unwrap();
        address.set_text(&native_path::path_text(path).0);
        address.emit_activate();
    };
    let names = || committed_rows(&primary).map(|rows| rows.n_items());
    let capture = |path: &Path| crate::browser_title(path.as_os_str());
    let committed = |path: &Path, count| {
        window.title().as_deref() == Some(capture(path).as_str()) && names() == Some(count)
    };
    until(|| committed(&initial, 1));

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Trial {
        BeforeCommit,
        Replaced,
        Superseded,
    }

    let mut expected = document.as_os_str().as_bytes().to_vec();
    expected.extend_from_slice(b"\0witnessed prefix\n\0");
    for trial in [Trial::BeforeCommit, Trial::Replaced, Trial::Superseded] {
        let chosen = Rc::new(Cell::new(false));
        let activation_started = Rc::new(Cell::new(false));
        let handler = select_provisional_first_row(&primary, &chosen, {
            let (window, address, primary, status) = (
                window.clone(),
                address.clone(),
                primary.clone(),
                status.clone(),
            );
            let (root, document, superseding) =
                (root.clone(), document.clone(), superseding.clone());
            let activation_started = activation_started.clone();
            move || {
                if trial == Trial::Replaced {
                    fs::rename(&document, root.join("old-original.txt")).unwrap();
                    fs::write(&document, b"substitute file\n").unwrap();
                }
                if trial == Trial::BeforeCommit {
                    gtk::prelude::WidgetExt::activate_action(&window, "win.open-selection", None)
                        .unwrap();
                } else {
                    primary.emit_by_name::<()>("activate", &[&0u32]);
                }
                activation_started.set(status.text() == "正在核对所选文件…");
                if trial == Trial::Superseded {
                    address.set_text(&native_path::path_text(&superseding).0);
                    address.emit_activate();
                }
            }
        });
        // Hold the genuine scanner after it posts the prefix, so launch and
        // MIME validation must run before it can finish reading the tail.
        let resume = gate.hold_next();
        navigate(&large);
        until(|| chosen.get());
        assert!(
            activation_started.get(),
            "did not start checking the provisional row in {trial:?}"
        );
        if trial == Trial::BeforeCommit {
            until(|| fs::read(&receipt).is_ok_and(|bytes| bytes == expected));
            assert_eq!(window.title().as_deref(), Some(capture(&initial).as_str()));
            assert!(displayed_rows(&primary).is_some_and(|rows| rows.is_provisional()));
        } else if trial == Trial::Replaced {
            until(|| status.text() == crate::index_search_ui::CHANGED_ITEM);
        }
        resume.send(()).unwrap();
        let (destination, count) = if trial == Trial::Superseded {
            (&superseding, 1)
        } else {
            (&large, 100_001)
        };
        until(|| committed(destination, count));
        primary.disconnect(handler);
        if trial == Trial::Superseded {
            let deadline = Instant::now() + Duration::from_millis(400);
            while Instant::now() < deadline {
                if !glib::MainContext::default().iteration(false) {
                    thread::sleep(Duration::from_millis(2));
                }
            }
        }
        assert_eq!(
            fs::read(&receipt).unwrap(),
            expected,
            "unexpected default-app launch in {trial:?}"
        );
        navigate(&initial);
        until(|| committed(&initial, 1));
    }
    println!(
        "Files opened the witnessed prefix before commit and refused replaced and superseded rows"
    );
    window.close();
}

#[test]
#[ignore = "opt-in directory switching benchmark requiring a private graphic display"]
fn directory_switch_benchmark() {
    const SWITCHES: usize = 1_000;
    const REQUESTS_PER_BURST: usize = 10;
    const ENTRIES: u32 = 128;

    gtk::init().unwrap();
    let fixture = Fixture::new();
    let directory = |name: &str, marker: &str| {
        let path = fixture.0.join(name);
        fs::create_dir(&path).unwrap();
        fs::File::create_new(path.join(marker)).unwrap();
        for index in 1..ENTRIES {
            fs::File::create_new(path.join(format!("{name}-entry-{index:03}"))).unwrap();
        }
        path
    };
    let baseline = directory("baseline", "00-switch-baseline");
    let targets = [
        (directory("steady-a", "00-steady-a"), "00-steady-a"),
        (directory("steady-b", "00-steady-b"), "00-steady-b"),
    ];
    let intermediate = [
        (
            directory("intermediate-a", "00-intermediate-a"),
            "00-intermediate-a",
        ),
        (
            directory("intermediate-b", "00-intermediate-b"),
            "00-intermediate-b",
        ),
    ];
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.DirectorySwitchBenchmark")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(None::<&gio::Cancellable>).unwrap();
    open_window(
        &app,
        &baseline,
        &fixture.0,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    until(|| window.is_mapped() && window.frame_clock().is_some());
    let list = primary_list(&window);
    let mut address = None;
    assert!(visit(window.upcast_ref(), &mut |widget| {
        address = widget.clone().downcast::<gtk::Entry>().ok();
        address.is_some()
    }));
    let address = address.unwrap();
    let navigate = |path: &Path| {
        gtk::prelude::WidgetExt::activate_action(&window, "win.location", None).unwrap();
        address.set_text(&native_path::path_text(path).0);
        address.emit_activate();
    };
    let committed_paint = |path: &Path, marker: &'static str| {
        let title = crate::browser_title(path.as_os_str());
        let clock = window.frame_clock().unwrap();
        let painted = Rc::new(Cell::new(None));
        let handler = clock.connect_after_paint({
            let (painted, window, list) = (painted.clone(), window.clone(), list.clone());
            move |_| {
                if painted.get().is_none()
                    && window.title().as_deref() == Some(title.as_str())
                    && committed_rows(&list).is_some_and(|rows| {
                        rows.n_items() == ENTRIES
                            && rows.native_name_at(0).is_some_and(|name| name == marker)
                    })
                    && visit(list.upcast_ref(), &mut |widget| {
                        widget.downcast_ref::<gtk::Label>().is_some_and(|label| {
                            label.text().as_str() == marker && visible_in_file_view(widget, &list)
                        })
                    })
                {
                    painted.set(Some(Instant::now()));
                }
            }
        });
        window.queue_draw();
        until(|| painted.get().is_some());
        clock.disconnect(handler);
        painted.get().unwrap()
    };

    committed_paint(&baseline, "00-switch-baseline");
    // Prime both measured directories before collecting warm samples.
    for (path, marker) in targets.iter().rev() {
        navigate(path);
        committed_paint(path, marker);
    }
    navigate(&targets[1].0);
    committed_paint(&targets[1].0, targets[1].1);
    let rows = committed_rows(&list).unwrap();
    let expected = Rc::new(Cell::new(targets[1].1));
    let stale = Rc::new(Cell::new(0usize));
    let commit_events = Rc::new(Cell::new(0usize));
    let inspect = Rc::new({
        let (expected, stale) = (expected.clone(), stale.clone());
        move |event: &row_model::FileRowModel| {
            let marker = expected.get();
            let directory = marker.strip_prefix("00-").unwrap();
            let matches = event.native_name_at(0).is_some_and(|name| name == marker)
                && (1..event.n_items()).all(|index| {
                    let expected_name = format!("{directory}-entry-{index:03}");
                    event
                        .native_name_at(index)
                        .is_some_and(|name| name == expected_name.as_str())
                });
            if !matches {
                stale.set(stale.get() + 1);
            }
        }
    });
    let committed = rows.connect_items_changed({
        let (inspect, commits) = (inspect.clone(), commit_events.clone());
        move |rows, _, _, _| {
            commits.set(commits.get() + 1);
            inspect(rows);
        }
    });
    let preview = list.connect_model_notify(move |list| {
        // Returning to the previous committed selection while another scan
        // runs is legitimate. A new provisional model must be for this request.
        if let Some(rows) = displayed_rows(list).filter(row_model::FileRowModel::is_provisional) {
            inspect(&rows);
        }
    });
    let mut samples = Vec::with_capacity(SWITCHES);
    for switch in 0..SWITCHES {
        let (path, marker) = &targets[switch % targets.len()];
        expected.set(marker);
        let start = Instant::now();
        navigate(path);
        samples.push(committed_paint(path, marker).duration_since(start));
        assert_eq!(committed_rows(&list).unwrap(), rows);
    }

    let burst_commits = SWITCHES / REQUESTS_PER_BURST;
    for burst in 0..burst_commits {
        let before = commit_events.get();
        // The workers may run during the burst, but the GTK main context is
        // serviced only after the last request has superseded every earlier one.
        for request in 0..REQUESTS_PER_BURST - 1 {
            let (path, marker) = &intermediate[request % intermediate.len()];
            expected.set(marker);
            navigate(path);
        }
        let (path, marker) = &targets[burst % targets.len()];
        expected.set(marker);
        navigate(path);
        committed_paint(path, marker);
        assert_eq!(
            commit_events.get(),
            before + 1,
            "burst must commit exactly its final request"
        );
        assert_eq!(committed_rows(&list).unwrap(), rows);
    }
    rows.disconnect(committed);
    list.disconnect(preview);
    assert_eq!(stale.get(), 0, "stale scan rows reached the main model");
    assert!(commit_events.get() >= SWITCHES + burst_commits);
    let peak = process_peak_rss_kib().expect("Linux process peak RSS");
    for (index, duration) in samples.iter().enumerate() {
        println!(
            "files-switch-sample switch={} latency_ms={:.3}",
            index + 1,
            display_ms(*duration)
        );
    }
    println!(
        "files-switch-result sequential={SWITCHES} burst_requests={SWITCHES} burst_commits={burst_commits} stale_events={} process_peak_rss_kib={peak}",
        stale.get()
    );
    window.close();
}

// The directory tree has its own ListView. Restrict receipts to the main pane's
// file model so titles, sidebars and stale labels cannot satisfy a row check.
fn primary_list(window: &gtk::Window) -> gtk::ListView {
    let mut found = None;
    visit(window.upcast_ref(), &mut |widget| {
        let Some(list) = widget.downcast_ref::<gtk::ListView>() else {
            return false;
        };
        if displayed_rows(list).is_some() {
            found = Some(list.clone());
            return true;
        }
        false
    });
    found.expect("primary file pane")
}

fn committed_rows(list: &gtk::ListView) -> Option<row_model::FileRowModel> {
    displayed_rows(list).filter(|rows| !rows.is_provisional())
}

fn displayed_rows(list: &gtk::ListView) -> Option<row_model::FileRowModel> {
    let selection = list.model()?;
    let model = if let Some(selection) = selection.downcast_ref::<gtk::MultiSelection>() {
        selection.model()
    } else {
        selection.downcast_ref::<gtk::NoSelection>()?.model()
    };
    model.and_downcast()
}

const FRESH_FIRST_ROW: &str = "JWM_FILES_FIRST_CORRECT_ROW_PAINTED";
const FRESH_RSS_MARKER: &str = "JWM_FILES_FRESH_PEAK_RSS_KIB=";
const FRESH_SCROLL_MARKER: &str = "JWM_FILES_SCROLL_FRAME_US=";
const FRESH_WINDOW_MARKER: &str = "JWM_FILES_FRESH_WINDOW_PAINTED";
const FRESH_GRID_MARKER: &str = "JWM_FILES_FRESH_GRID_PAINT_MS=";
const FRESH_FILE: &str = "00-fresh-window-probe";

fn scroll_frame_count() -> usize {
    let frames = std::env::var("JWM_FILE_FRESH_WINDOW_SCROLL_FRAMES")
        .map_or(0, |value| value.parse::<usize>().unwrap());
    assert!(frames == 0 || (60..=400).contains(&frames));
    frames
}

fn client_scroll_intervals(
    view: &(impl IsA<gtk::Widget> + IsA<gtk::Scrollable>),
    frames: usize,
) -> Vec<Duration> {
    let adjustment = view.vadjustment().expect("scrollable file view");
    assert!(adjustment.upper() > adjustment.page_size() + adjustment.lower());
    let clock = view.frame_clock().unwrap();
    let scroll_tick = Rc::new(Cell::new(None));
    let start_value = adjustment.value();
    let tick = view.add_tick_callback({
        let (adjustment, scroll_tick) = (adjustment.clone(), scroll_tick.clone());
        let direction = Cell::new(1.0);
        move |view, clock| {
            let current = adjustment.value();
            let lower = adjustment.lower();
            let upper = adjustment.upper() - adjustment.page_size();
            if upper <= lower {
                return glib::ControlFlow::Continue;
            }
            if (direction.get() > 0.0 && current >= upper)
                || (direction.get() < 0.0 && current <= lower)
            {
                direction.set(-direction.get());
            }
            adjustment.set_value((current + direction.get() * 48.0).clamp(lower, upper));
            scroll_tick.set(Some(clock.frame_counter()));
            view.queue_draw();
            glib::ControlFlow::Continue
        }
    });
    let intervals = Rc::new(RefCell::new(Vec::with_capacity(frames)));
    let max_displacement = Rc::new(Cell::new(0.0_f64));
    let painted = clock.connect_after_paint({
        let intervals = intervals.clone();
        let max_displacement = max_displacement.clone();
        let last = Cell::new(None::<(Instant, f64)>);
        move |clock| {
            if intervals.borrow().len() >= frames
                || scroll_tick.get() != Some(clock.frame_counter())
            {
                return;
            }
            let value = adjustment.value();
            if value == last.get().map_or(start_value, |(_, previous)| previous) {
                return;
            }
            max_displacement.set(max_displacement.get().max((value - start_value).abs()));
            let now = Instant::now();
            if let Some((previous, _)) = last.replace(Some((now, value))) {
                intervals.borrow_mut().push(now.duration_since(previous));
            }
        }
    });
    wait_for(Duration::from_secs(30), || {
        intervals.borrow().len() == frames
    });
    tick.remove();
    clock.disconnect(painted);
    assert!(
        max_displacement.get() > 48.0,
        "scroll did not move the viewport"
    );
    intervals.take()
}

fn measure_first_grid_paint(window: &gtk::Window, entries: u32) -> (Duration, gtk::GridView) {
    let mut grid = None;
    assert!(visit(window.upcast_ref(), &mut |widget| {
        if widget.widget_name() == "jwm-files-grid" {
            grid = widget.clone().downcast::<gtk::GridView>().ok();
        }
        grid.is_some()
    }));
    let grid = grid.unwrap();
    let clock = window.frame_clock().unwrap();
    let painted = Rc::new(Cell::new(None));
    let handler = clock.connect_after_paint({
        let painted = painted.clone();
        let grid = grid.clone();
        move |_| {
            if painted.get().is_none()
                && grid.is_mapped()
                && grid
                    .model()
                    .and_downcast::<gtk::MultiSelection>()
                    .is_some_and(|selection| selection.n_items() == entries)
                && visit(grid.upcast_ref(), &mut |widget| {
                    widget.downcast_ref::<gtk::Label>().is_some_and(|label| {
                        label.text().as_str() == FRESH_FILE && visible_in_file_view(widget, &grid)
                    })
                })
            {
                painted.set(Some(Instant::now()));
            }
        }
    });
    let start = Instant::now();
    gtk::prelude::WidgetExt::activate_action(window, "win.show-grid", None).unwrap();
    let dispatched = Instant::now();
    window.queue_draw();
    until(|| painted.get().is_some());
    clock.disconnect(handler);
    let confirmed = painted.get().unwrap();
    if std::env::var("JWM_FILE_LIST_TRACE").as_deref() == Ok("1") {
        eprintln!(
            "files-grid-first action_ms={:.3} action_return_to_paint_ms={:.3}",
            display_ms(dispatched.duration_since(start)),
            display_ms(confirmed.saturating_duration_since(dispatched)),
        );
    }
    (confirmed.duration_since(start), grid)
}

#[test]
#[ignore = "internal child for the private fresh-process UI benchmark"]
fn fresh_window_child() {
    let fixture = PathBuf::from(std::env::var_os("JWM_FILE_FRESH_WINDOW_ROOT").unwrap());
    assert!(fixture.is_absolute());
    let scroll_frames = scroll_frame_count();
    let child_start = Instant::now();
    let trace = std::env::var("JWM_FILE_LIST_TRACE").as_deref() == Ok("1");
    let measure_first =
        trace || std::env::var("JWM_FILE_MEASURE_FIRST_PAINT").as_deref() == Ok("1");
    let measure_grid = std::env::var("JWM_FILE_MEASURE_GRID_PAINT").as_deref() == Ok("1");
    let thumbnail_images = std::env::var("JWM_FILE_FRESH_THUMBNAIL_IMAGES")
        .ok()
        .map(|value| value.parse::<u32>().unwrap());
    eprintln!("fresh-window child: initializing GTK");
    gtk::init().unwrap();
    let gtk_ready = Instant::now();
    eprintln!("fresh-window child: GTK initialized");
    if let Ok(backend) = std::env::var("GDK_BACKEND") {
        let display = gtk::gdk::Display::default().expect("initialized display");
        match backend.as_str() {
            "x11" => assert_eq!(display.type_().name(), "GdkX11Display"),
            "wayland" => assert_eq!(display.type_().name(), "GdkWaylandDisplay"),
            _ => {}
        }
    }
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.FreshWindowBenchmark")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(None::<&gio::Cancellable>).unwrap();
    let registered = Instant::now();
    eprintln!("fresh-window child: application registered");
    open_window(
        &app,
        &fixture,
        &fixture,
        &[],
        &copy_ui::CopyBuffer::default(),
    );
    let opened = Instant::now();
    eprintln!("fresh-window child: open_window returned");
    let window = app.active_window().unwrap();
    let expected_title = crate::browser_title(fixture.as_os_str());
    let list = primary_list(&window);
    let expected: u32 = std::env::var("JWM_FILE_FRESH_WINDOW_ENTRIES")
        .unwrap()
        .parse()
        .unwrap();
    if let Some(images) = thumbnail_images {
        assert!(measure_grid && images >= 100 && images.is_multiple_of(2));
        assert_eq!(
            images.checked_mul(2).and_then(|value| value.checked_add(1)),
            Some(expected)
        );
    }
    let first_paint = measure_first.then(|| {
        until(|| window.frame_clock().is_some());
        let clock = window.frame_clock().unwrap();
        let observed = Rc::new(Cell::new(None));
        let handler = clock.connect_after_paint({
            let observed = observed.clone();
            let list = list.clone();
            move |_| {
                if observed.get().is_none()
                    && visit(list.upcast_ref(), &mut |widget| {
                        widget.downcast_ref::<gtk::Label>().is_some_and(|label| {
                            label.text().as_str() == FRESH_FILE
                                && widget.width() > 0
                                && visible_in_file_view(widget, &list)
                        })
                    })
                {
                    let selection = list.model().expect("visible file model");
                    observed.set(Some((
                        selection.n_items(),
                        displayed_rows(&list).is_some_and(|rows| rows.is_provisional()),
                    )));
                    println!("{FRESH_FIRST_ROW}");
                    std::io::Write::flush(&mut std::io::stdout()).unwrap();
                }
            }
        });
        (clock, handler, observed)
    });
    wait_for(listing_timeout(expected as usize), || {
        window.is_mapped()
            && window.title().as_deref() == Some(&expected_title)
            && committed_rows(&list).is_some_and(|model| model.n_items() == expected)
            && visit(list.upcast_ref(), &mut |widget| {
                widget.downcast_ref::<gtk::Label>().is_some_and(|label| {
                    label.text().as_str() == FRESH_FILE
                        && widget.width() > 0
                        && visible_in_file_view(widget, &list)
                })
            })
    });
    let allocated = Instant::now();
    eprintln!("fresh-window child: known row allocated");
    let clock = window.frame_clock().expect("mapped Files frame clock");
    let painted = Rc::new(Cell::new(false));
    let handler = clock.connect_after_paint({
        let painted = painted.clone();
        move |_| painted.set(true)
    });
    window.queue_draw();
    until(|| painted.get());
    eprintln!("fresh-window child: confirmed after-paint");
    clock.disconnect(handler);
    let confirmed = Instant::now();
    // Take the process high-water mark after the committed frame. Report it
    // separately so /proc timing does not enter either paint receipt.
    println!("{FRESH_WINDOW_MARKER}");
    std::io::Write::flush(&mut std::io::stdout()).unwrap();
    let peak = process_peak_rss_kib().expect("Linux process peak RSS");
    println!("{FRESH_RSS_MARKER}{peak}");
    if let Some((clock, handler, observed)) = first_paint {
        clock.disconnect(handler);
        let (first_rows, provisional) = observed
            .get()
            .expect("no correct first row in a painted viewport");
        let model = committed_rows(&list).unwrap();
        assert_eq!(model.n_items(), expected);
        assert_eq!(
            model.native_name_at(0).as_deref(),
            Some(std::ffi::OsStr::new(FRESH_FILE))
        );
        let last = thumbnail_images.map_or_else(
            || format!("entry-{:06}", expected - 1),
            |images| format!("entry-{:06}.txt", images - 1),
        );
        assert_eq!(model.native_name_at(expected - 1), Some(last.into()));
        let mut labels = 0usize;
        visit(list.upcast_ref(), &mut |widget| {
            labels += usize::from(widget.is::<gtk::Label>());
            false
        });
        if expected >= 10_000 {
            assert!(
                (1..2048).contains(&labels),
                "expected viewport-sized label allocation, got {labels}"
            );
        }
        if trace {
            eprintln!(
                "files-list-gtk gtk_init_ms={:.3} app_register_ms={:.3} open_window_ms={:.3} open_return_to_committed_row_ms={:.3} committed_row_to_confirmed_paint_ms={:.3} model_rows={expected} realized_labels={labels} first_painted_rows={first_rows} provisional={provisional}",
                display_ms(gtk_ready - child_start),
                display_ms(registered - gtk_ready),
                display_ms(opened - registered),
                display_ms(allocated - opened),
                display_ms(confirmed - allocated)
            );
        }
    }
    let grid = measure_grid.then(|| {
        let start = Instant::now();
        let (elapsed, grid) = measure_first_grid_paint(&window, expected);
        println!("{FRESH_GRID_MARKER}{:.3}", display_ms(elapsed));
        if let Some(images) = thumbnail_images {
            thumbnail_probe::measure(&window, &grid, images, start);
        }
        grid
    });
    if scroll_frames > 0 {
        let intervals = if let Some(grid) = grid {
            client_scroll_intervals(&grid, scroll_frames)
        } else {
            client_scroll_intervals(&list, scroll_frames)
        };
        for elapsed in intervals {
            println!("{FRESH_SCROLL_MARKER}{}", elapsed.as_micros());
        }
    }
    if thumbnail_images.is_some() {
        thumbnail_probe::report();
    }
    window.close();
}

#[test]
#[ignore = "opt-in fresh-process benchmark requiring a private graphic display"]
fn fresh_window_benchmark() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let samples = std::env::var("JWM_FILE_FRESH_WINDOW_SAMPLES")
        .map_or(20, |value| value.parse::<usize>().unwrap());
    assert!((5..=100).contains(&samples));
    let entries = std::env::var("JWM_FILE_FRESH_WINDOW_ENTRIES")
        .map_or(100, |value| value.parse::<usize>().unwrap());
    assert!(bench_size_supported(entries));
    let scroll_frames = scroll_frame_count();
    let fixture = Fixture::new();
    fs::File::create_new(fixture.0.join(FRESH_FILE)).unwrap();
    for index in 1..entries {
        fs::File::create_new(fixture.0.join(format!("entry-{index:06}"))).unwrap();
    }
    // A new test process and GTK application per sample. The synthetic
    // fixture is reused; this does not flush kernel disk caches.
    let executable = std::env::current_exe().unwrap();
    let mut result = Vec::with_capacity(samples);
    let mut first_rows = Vec::new();
    for sample in 1..=samples {
        let frames = if sample == 1 { scroll_frames } else { 0 };
        let mut command = Command::new(&executable);
        command
            .args([
                "bench_ui::fresh_window_child",
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("JWM_FILE_FRESH_WINDOW_ROOT", &fixture.0)
            .env("JWM_FILE_FRESH_WINDOW_ENTRIES", entries.to_string())
            .env("JWM_FILE_FRESH_WINDOW_SCROLL_FRAMES", frames.to_string())
            .stdout(Stdio::piped());
        let (send, receive) = mpsc::sync_channel(1);
        let start = Instant::now();
        let mut child = command.spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let read = thread::spawn(move || {
            let mut first_row = None;
            let mut peak = None;
            let mut scroll = Vec::with_capacity(frames);
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if line.ends_with(FRESH_FIRST_ROW) {
                    first_row = Some(start.elapsed());
                } else if line.ends_with(FRESH_WINDOW_MARKER) {
                    let _ = send.send((start.elapsed(), first_row));
                } else if let Some(value) = line.strip_prefix(FRESH_RSS_MARKER) {
                    assert!(peak.is_none(), "duplicate GTK child peak RSS receipt");
                    peak = Some(value.parse::<u64>().unwrap());
                } else if let Some(value) = line.strip_prefix(FRESH_SCROLL_MARKER) {
                    scroll.push(Duration::from_micros(value.parse::<u64>().unwrap()));
                }
            }
            (peak, scroll)
        });
        let measurement = receive.recv_timeout(listing_timeout(entries) + Duration::from_secs(4));
        let deadline = Instant::now() + Duration::from_secs(if frames == 0 { 3 } else { 34 });
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if measurement.is_err() || Instant::now() >= deadline {
                let _ = child.kill();
                break child.wait().unwrap();
            }
            thread::sleep(Duration::from_millis(2));
        };
        let (peak, scroll) = read.join().unwrap();
        let (latency, first) = measurement.expect("fresh Files never confirmed a painted listing");
        assert!(status.success(), "fresh Files child exited with {status}");
        let peak = peak.expect("missing GTK child peak RSS receipt");
        assert_eq!(scroll.len(), frames);
        println!(
            "files-list-sample sample={sample} entries={entries} committed_paint_ms={:.3}",
            display_ms(latency)
        );
        println!("files-list-sample sample={sample} entries={entries} process_peak_rss_kib={peak}");
        if let Some(first) = first {
            first_rows.push(first);
            println!(
                "files-list-sample sample={sample} entries={entries} first_correct_paint_ms={:.3}",
                display_ms(first)
            );
        }
        for (index, duration) in scroll.iter().enumerate() {
            println!(
                "files-scroll-sample frame={} entries={entries} frame_interval_ms={:.3}",
                index + 1,
                display_ms(*duration)
            );
        }
        result.push(latency);
    }
    if std::env::var("JWM_FILE_LIST_TRACE").as_deref() == Ok("1") {
        assert_eq!(
            first_rows.len(),
            samples,
            "missing traced first-row paint receipt"
        );
        first_rows.sort_unstable();
        println!(
            "files-list-first-correct samples={samples} p50_ms={:.3} p95_ms={:.3}",
            display_ms(first_rows[samples.div_ceil(2) - 1]),
            display_ms(first_rows[(samples * 95).div_ceil(100) - 1]),
        );
    }
    result.sort_unstable();
    let ranked = |rank: usize| display_ms(result[(samples * rank).div_ceil(100) - 1]);
    let backend = std::env::var("GDK_BACKEND").unwrap_or_else(|_| "auto".into());
    println!(
        "measure: spawn fresh GTK test client to confirmed first Files listing paint; \
         GDK_BACKEND={backend}; warm OS cache; fixture has {entries} entries"
    );
    println!("samples,p50_ms,p95_ms,max_ms");
    println!(
        "{samples},{:.3},{:.3},{:.3}",
        ranked(50),
        ranked(95),
        display_ms(result[samples - 1])
    );
}

const NAV_READY: &str = "JWM_FILES_KEYBOARD_NAV_READY";
const NAV_PAINT: &str = "JWM_FILES_KEYBOARD_NAV_CONFIRMED_PAINT";
const NAV_BASE_ROW: &str = "00-start-visible";
const NAV_TARGET_ROW: &str = "00-target-visible";

fn confirm_native_listing(window: &gtk::Window, path: &Path, marker: &str) {
    let title = crate::browser_title(path.as_os_str());
    until(|| {
        window.is_mapped()
            && window.title().as_deref() == Some(title.as_str())
            && visit(window.upcast_ref(), &mut |widget| {
                widget.is_mapped()
                    && widget.width() > 0
                    && widget.height() > 0
                    && widget
                        .downcast_ref::<gtk::Label>()
                        .is_some_and(|label| label.text().as_str() == marker)
            })
    });
    let clock = window.frame_clock().unwrap();
    let painted = Rc::new(Cell::new(false));
    let handler = clock.connect_after_paint({
        let painted = painted.clone();
        move |_| painted.set(true)
    });
    window.queue_draw();
    until(|| painted.get());
    clock.disconnect(handler);
}

#[test]
#[ignore = "internal native keyboard navigation benchmark child"]
fn keyboard_navigation_child() {
    let root = PathBuf::from(std::env::var_os("JWM_FILE_KEYBOARD_ROOT").unwrap());
    let initial = root.join("start");
    let target = root.join("target with spaces 文件");
    gtk::init().unwrap();
    let display = gtk::gdk::Display::default().unwrap();
    assert_eq!(display.type_().name(), "GdkX11Display");
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.KeyboardNavigationBenchmark")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(None::<&gio::Cancellable>).unwrap();
    open_window(&app, &initial, &root, &[], &copy_ui::CopyBuffer::default());
    let window = app.active_window().unwrap();
    confirm_native_listing(&window, &initial, NAV_BASE_ROW);
    println!("{NAV_READY}");
    std::io::Write::flush(&mut std::io::stdout()).unwrap();
    confirm_native_listing(&window, &target, NAV_TARGET_ROW);
    println!("{NAV_PAINT}");
    std::io::Write::flush(&mut std::io::stdout()).unwrap();
    window.close();
}

#[test]
#[ignore = "opt-in real keyboard benchmark requiring an owned private X11 display and session bus"]
fn keyboard_navigation_benchmark() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let display = std::env::var("DISPLAY").expect("private X11 display");
    let guard = std::env::var("JWM_FILE_KEYBOARD_PRIVATE_DISPLAY")
        .expect("run only inside the private Xvfb validation command");
    assert_eq!(display, guard);
    assert!(!display.is_empty());
    assert!(std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some());

    let samples =
        std::env::var("JWM_FILE_KEYBOARD_SAMPLES").map_or(5, |raw| raw.parse::<usize>().unwrap());
    assert!((5..=30).contains(&samples));
    let fixture = Fixture::new();
    let initial = fixture.0.join("start");
    let target = fixture.0.join("target with spaces 文件");
    fs::create_dir(&initial).unwrap();
    fs::create_dir(&target).unwrap();
    fs::File::create_new(initial.join(NAV_BASE_ROW)).unwrap();
    fs::File::create_new(target.join(NAV_TARGET_ROW)).unwrap();
    let uri = gio::File::for_path(&target).uri();
    let opening = crate::browser_title(initial.as_os_str());
    let exe = std::env::current_exe().unwrap();
    let mut timings = Vec::with_capacity(samples);

    for _ in 0..samples {
        let mut child = Command::new(&exe)
            .args([
                "bench_ui::keyboard_navigation_child",
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("JWM_FILE_KEYBOARD_ROOT", &fixture.0)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, receive) = mpsc::sync_channel(2);
        let pipe = thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if line.contains(NAV_READY) {
                    let _ = send.send((NAV_READY, Instant::now()));
                } else if line.contains(NAV_PAINT) {
                    let _ = send.send((NAV_PAINT, Instant::now()));
                }
            }
        });
        let xdo = |args: &[&str]| -> Result<String, String> {
            let output = Command::new("xdotool")
                .args(args)
                .output()
                .map_err(|e| e.to_string())?;
            if !output.status.success() {
                return Err(format!("xdotool {args:?} exited {:?}", output.status));
            }
            String::from_utf8(output.stdout).map_err(|e| e.to_string())
        };
        let step: Result<Duration, String> = (|| {
            let (phase, _) = receive
                .recv_timeout(Duration::from_secs(12))
                .map_err(|_| "initial listing was not confirmed".to_string())?;
            if phase != NAV_READY {
                return Err("unexpected initial readiness message".into());
            }
            let pid = child.id().to_string();
            let windows = xdo(&["search", "--onlyvisible", "--pid", &pid])?;
            let window = windows
                .lines()
                .find(|id| {
                    xdo(&["getwindowname", id]).is_ok_and(|title| title.trim_end() == opening)
                })
                .ok_or_else(|| "no mapped Files window with the expected PID/title".to_owned())?;
            xdo(&["windowfocus", "--sync", window])?;
            xdo(&["key", "--clearmodifiers", "ctrl+l", "ctrl+a", "BackSpace"])?;
            xdo(&["type", "--clearmodifiers", "--delay", "0", uri.as_str()])?;
            let sent = Instant::now();
            xdo(&["key", "--clearmodifiers", "Return"])?;
            let (phase, painted) = receive
                .recv_timeout(Duration::from_secs(10))
                .map_err(|_| "one Ctrl+L and Return did not reveal the target row".to_owned())?;
            if phase != NAV_PAINT {
                return Err("unexpected navigation acknowledgement".into());
            }
            Ok(painted.saturating_duration_since(sent))
        })();
        let end = Instant::now() + Duration::from_secs(3);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if step.is_err() || Instant::now() >= end {
                let _ = child.kill();
                break child.wait().unwrap();
            }
            thread::sleep(Duration::from_millis(2));
        };
        pipe.join().unwrap();
        timings.push(step.expect("single keyboard path workflow failed"));
        assert!(
            status.success(),
            "native navigation child exited with {status}"
        );
    }
    timings.sort_unstable();
    let median = display_ms(timings[samples.div_ceil(2) - 1]);
    let max = display_ms(timings[samples - 1]);
    println!("GTK4 X11 keyboard: one Ctrl+L/Return reached exact path and painted target row");
    println!("samples,missed_commits,p50_ms,max_ms");
    println!("{samples},0,{median:.3},{max:.3}");
}

// First search uses XTEST keys; remaining samples use controlled GTK signals.
// These probes measure client paint, not the display or the OS file handler.
#[test]
#[ignore = "opt-in search task pilot requiring an owned X11 session and corpus"]
fn scoped_duplicate_search_pilot() {
    gtk::init().unwrap();
    let display = gtk::gdk::Display::default().unwrap();
    assert!(display.type_().name().contains("X11"));
    let root = PathBuf::from(
        std::env::var_os("JWM_FILE_SEARCH_PILOT_ROOT").expect("private generated search-root"),
    );
    assert!(root.is_absolute());
    let expected = [
        ("projects/alpha/records/机房交接.txt", "alpha-proof-4701"),
        ("projects/beta/records/机房交接.txt", "beta-proof-7193"),
    ];
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.SearchPilot")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(None::<&gio::Cancellable>).unwrap();
    open_window(&app, &root, &root, &[], &copy_ui::CopyBuffer::default());
    let window = app.active_window().unwrap();
    let title = crate::browser_title(root.as_os_str());
    until(|| {
        window.is_mapped()
            && window.title().as_deref() == Some(title.as_str())
            && visit(window.upcast_ref(), &mut |w| {
                w.is_mapped()
                    && w.downcast_ref::<gtk::Label>()
                        .is_some_and(|label| label.text().as_str() == "▸ projects")
            })
    });
    let private_display = std::env::var_os("JWM_FILE_SEARCH_PRIVATE_DISPLAY")
        .expect("run only inside the private Xvfb validation command");
    assert_eq!(std::env::var_os("DISPLAY"), Some(private_display));
    assert!(std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some());
    let xdo = |args: &[&str]| {
        let output = std::process::Command::new("timeout")
            .args(["5s", "xdotool"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "xdotool {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let focus = |title: &str| {
        let pid = std::process::id().to_string();
        let windows = xdo(&["search", "--onlyvisible", "--pid", &pid]);
        let id = windows
            .lines()
            .find(|id| xdo(&["getwindowname", id]) == title)
            .expect("mapped X11 test window with the exact title and PID");
        assert_eq!(xdo(&["getwindowpid", id]), pid);
        xdo(&["windowfocus", "--sync", id]);
        assert_eq!(xdo(&["getwindowfocus"]), id);
    };
    let clipboard = display.clipboard();
    let painted = |surface: &gtk::Window| {
        until(|| surface.frame_clock().is_some());
        let clock = surface.frame_clock().unwrap();
        let done = Rc::new(Cell::new(false));
        let handler = clock.connect_after_paint({
            let done = done.clone();
            move |_| done.set(true)
        });
        surface.queue_draw();
        until(|| done.get());
        clock.disconnect(handler);
    };
    for cycle in 0..3 {
        let panel_title = "JWM Files · 查找子目录文件名";
        let find_panel = || {
            app.windows()
                .into_iter()
                .find(|w| w.is_mapped() && w.title().as_deref() == Some(panel_title))
        };
        let first = if cycle == 0 {
            focus(&title);
            let invoked = Instant::now();
            xdo(&["key", "--clearmodifiers", "ctrl+shift+f"]);
            invoked
        } else {
            let invoked = Instant::now();
            gtk::prelude::WidgetExt::activate_action(&window, "win.search-subdirectories", None)
                .unwrap();
            invoked
        };
        until(|| find_panel().is_some());
        let panel = find_panel().expect("mapped native scoped search panel");
        let field = |name: &str| {
            let mut result = None;
            assert!(visit(panel.upcast_ref(), &mut |widget| {
                if widget.widget_name().as_str() == name {
                    result = Some(widget.clone());
                    true
                } else {
                    false
                }
            }));
            result.unwrap()
        };
        let query = field("jwm-files-index-query")
            .downcast::<gtk::Entry>()
            .unwrap();
        let results = field("jwm-files-index-results")
            .downcast::<gtk::ListBox>()
            .unwrap();
        let copy = field("jwm-files-index-copy-path")
            .downcast::<gtk::Button>()
            .unwrap();
        for iteration in 0..2 {
            let keyboard = cycle == 0 && iteration == 0;
            let start = if keyboard {
                focus(panel_title);
                clipboard.set_text("机房交接");
                xdo(&["key", "--clearmodifiers", "ctrl+v"]);
                until(|| query.text().as_str() == "机房交接");
                let submitted = Instant::now();
                xdo(&["key", "--clearmodifiers", "Return"]);
                submitted
            } else {
                let start = if iteration == 0 {
                    first
                } else {
                    Instant::now()
                };
                query.set_text("机房交接");
                query.emit_activate();
                start
            };
            let names = || {
                (0..3)
                    .filter_map(|i| results.row_at_index(i))
                    .filter_map(|r| r.child().and_downcast::<gtk::Label>())
                    .filter(|l| {
                        l.is_mapped()
                            && l.compute_bounds(&results).is_some_and(|b| {
                                b.height() > 0.0
                                    && b.y() >= 0.0
                                    && b.y() + b.height() <= results.height() as f32
                            })
                    })
                    .map(|l| l.text().to_string())
                    .collect::<Vec<_>>()
            };
            wait_for(Duration::from_secs(45), || names().len() >= 2);
            assert_eq!(
                names(),
                vec![expected[0].0.to_owned(), expected[1].0.to_owned()]
            );
            assert!(results.row_at_index(2).is_none());
            painted(&panel);
            let painted_at = Instant::now();
            let hits = painted_at.saturating_duration_since(start);
            if keyboard {
                println!(
                    "JWM Files search task latency: shortcut-to-rows-ms={:.3}; submit-to-rows-ms={:.3}",
                    display_ms(painted_at.saturating_duration_since(first)),
                    display_ms(hits)
                );
                println!(
                    "GTK4 X11 recursive search keyboard: Ctrl+Shift+F and Return painted two exact Unicode paths; submit-to-rows-ms={:.3}",
                    display_ms(hits)
                );
            }
            let want = (cycle + iteration) % expected.len();
            let (relative, expected_body) = expected[want];
            results.select_row(results.row_at_index(want as i32).as_ref());
            assert!(copy.is_sensitive());
            clipboard.set_text("search-pilot-guard");
            copy.emit_clicked();
            let received = Rc::new(RefCell::new(None));
            clipboard.read_text_async(None::<&gio::Cancellable>, {
                let received = received.clone();
                move |result| {
                    received.replace(Some(result));
                }
            });
            until(|| received.borrow().is_some());
            let text = received.take().unwrap().unwrap().unwrap();
            let path = Path::new(text.as_str());
            assert_eq!(path, root.join(relative));
            // An owned, read-only GTK viewer, not a measurement of the OS handler.
            let body = fs::read_to_string(path).unwrap();
            assert_eq!(body.strip_suffix('\n'), Some(expected_body));
            let label = gtk::Label::new(Some(&body));
            let viewer = gtk::Window::builder()
                .title("Search pilot test viewer")
                .default_width(360)
                .default_height(180)
                .child(&label)
                .build();
            viewer.present();
            until(|| label.is_mapped() && label.width() > 0 && label.height() > 0);
            painted(&viewer);
            println!(
                "JWM Files search pilot: {} {}; {}-to-rows-ms={:.3}; controlled-open-ms={:.3}",
                if keyboard {
                    "keyboard-new-panel"
                } else if iteration == 0 {
                    "new-panel"
                } else {
                    "reused-panel"
                },
                relative,
                if keyboard { "submit" } else { "signal" },
                display_ms(hits),
                display_ms(start.elapsed()),
            );
            viewer.close();
        }
        panel.close();
        until(|| !panel.is_mapped());
    }
    window.close();
}

/// Read-only, real worker benchmark against the --files 100000 fixture.
/// The manifest's synthetic names are an independent, byte-exact pagination oracle.
#[test]
#[ignore = "requires the generated 100k filename search fixture"]
fn search_worker_100k() {
    use crate::index_worker::IndexWorker;
    use jwm_file_index::SearchOrder;

    let root = PathBuf::from(std::env::var_os("JWM_FILE_SEARCH_PILOT_ROOT").unwrap());
    let held = DirectoryHandle::open(&root).unwrap();
    let context = glib::MainContext::new();
    let attach = || {
        let start = Instant::now();
        let (worker, ready) = IndexWorker::start(root.clone(), held.identity()).unwrap();
        let summary = context.block_on(ready).unwrap().unwrap();
        assert!(!summary.incomplete);
        assert_eq!(summary.observed_names, 106_006);
        (worker, display_ms(start.elapsed()))
    };
    let baseline_peak = process_peak_rss_kib();
    let (first, build_ms) = attach();
    let query = |worker: &IndexWorker, literal: &str, cursor| {
        context
            .block_on(
                worker
                    .query(literal.to_owned(), cursor, SearchOrder::Path)
                    .unwrap(),
            )
            .unwrap()
            .unwrap()
    };
    let expected = [
        "projects/alpha/records/机房交接.txt",
        "projects/beta/records/机房交接.txt",
    ];
    let pair = query(&first, "机房交接", None);
    assert_eq!(pair.paths, expected.map(|path| path.as_bytes()));
    let generation = pair.scope.unwrap();
    drop(first);
    let (worker, reopen_ms) = attach();
    assert_eq!(query(&worker, "机房交接", None).scope, Some(generation));

    let mut cursor = None;
    let mut seen = 0;
    let mut page_times = Vec::new();
    loop {
        let start = Instant::now();
        let page = query(&worker, "entry-", cursor);
        page_times.push(display_ms(start.elapsed()));
        assert_eq!(page.scope, Some(generation));
        for raw in page.paths {
            let key = format!(
                "dataset/group-{:03}/section-{:02}/entry-{seen:05}.txt",
                seen / 100,
                seen / 20 % 5
            );
            assert_eq!(raw, key.as_bytes());
            seen += 1;
        }
        cursor = page.next;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen, 99_997);
    page_times.sort_by(f64::total_cmp);
    println!(
        "search-worker-100k files=100000 dirs=6007 first-build-ms={build_ms:.3} reopen-ms={reopen_ms:.3} pages={} page-p50-ms={:.3} page-p95-ms={:.3}",
        page_times.len(),
        page_times[page_times.len().div_ceil(2) - 1],
        page_times[(page_times.len() * 95).div_ceil(100) - 1]
    );
    for (literal, count) in [("机房交接", 2), ("不存在的文件名", 0), ("龘", 0), ("tt", 0)]
    {
        let mut times = Vec::new();
        for _ in 0..100 {
            let start = Instant::now();
            let page = query(&worker, literal, None);
            times.push(display_ms(start.elapsed()));
            assert_eq!(page.paths.len(), count);
        }
        times.sort_by(f64::total_cmp);
        println!(
            "search-worker-100k literal={literal:?} n=100 p50-ms={:.3} p95-ms={:.3}",
            times[49], times[94]
        );
    }
    if let Some(delta) = process_peak_rss_kib()
        .zip(baseline_peak)
        .map(|(end, start)| end.saturating_sub(start))
    {
        println!("search-worker-100k process-peak-growth-kib={delta}");
    }
}
