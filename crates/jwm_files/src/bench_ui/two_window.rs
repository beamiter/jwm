use super::*;

mod keyboard;

struct Pane {
    window: gtk::Window,
    address: gtk::Entry,
    list: gtk::ListView,
}

impl Pane {
    fn open(app: &gtk::Application, empty: &Path, root: &Path) -> Self {
        let before = app.windows();
        open_window(app, empty, root, &[], &copy_ui::CopyBuffer::default());
        let window = app
            .windows()
            .into_iter()
            .find(|window| !before.contains(window))
            .expect("distinct Files window");
        let mut address = None;
        assert!(visit(window.upcast_ref(), &mut |widget| {
            address = widget.clone().downcast::<gtk::Entry>().ok();
            address.is_some()
        }));
        let list = primary_list(&window);
        Self {
            window,
            address: address.unwrap(),
            list,
        }
    }

    fn navigate(&self, path: &Path) -> Instant {
        let start = Instant::now();
        gtk::prelude::WidgetExt::activate_action(&self.window, "win.location", None).unwrap();
        self.address.set_text(&native_path::path_text(path).0);
        self.address.emit_activate();
        start
    }
}

struct Target {
    path: PathBuf,
    marker: String,
    last: String,
    total: u32,
}

type FirstPaint = (Instant, u32, bool);

struct Receipt {
    clock: gtk::gdk::FrameClock,
    handler: glib::SignalHandlerId,
    first: Rc<Cell<Option<FirstPaint>>>,
    end: Rc<Cell<Option<Instant>>>,
    first_frame: Rc<Cell<Option<i64>>>,
    end_frame: Rc<Cell<Option<i64>>>,
}

impl Receipt {
    fn observe(pane: &Pane, target: &Target) -> Self {
        let clock = pane.window.frame_clock().expect("mapped native window");
        let first = Rc::new(Cell::new(None));
        let end = Rc::new(Cell::new(None));
        let first_frame = Rc::new(Cell::new(None));
        let end_frame = Rc::new(Cell::new(None));
        let handler = clock.connect_after_paint({
            let (first, end) = (first.clone(), end.clone());
            let (first_frame, end_frame) = (first_frame.clone(), end_frame.clone());
            let (window, list) = (pane.window.clone(), pane.list.clone());
            let title = crate::browser_title(target.path.as_os_str());
            let (marker, last, total) = (target.marker.clone(), target.last.clone(), target.total);
            move |clock| {
                if end.get().is_some()
                    || !window.is_mapped()
                    || !visit(list.upcast_ref(), &mut |widget| {
                        widget.downcast_ref::<gtk::Label>().is_some_and(|label| {
                            label.text().as_str() == marker && visible_in_file_view(widget, &list)
                        })
                    })
                {
                    return;
                }
                let selection = list.model().expect("visible file selection");
                let provisional = selection.is::<gtk::NoSelection>();
                let rows = if provisional {
                    selection
                        .clone()
                        .downcast::<gtk::NoSelection>()
                        .unwrap()
                        .model()
                        .and_downcast::<row_model::FileRowModel>()
                } else {
                    committed_rows(&list)
                };
                let Some(rows) = rows else { return };
                if rows
                    .native_name_at(0)
                    .is_none_or(|name| name != marker.as_str())
                {
                    return;
                }
                let now = Instant::now();
                if first.get().is_none() {
                    first.set(Some((now, rows.n_items(), provisional)));
                    first_frame.set(Some(clock.frame_counter()));
                }
                if !provisional
                    && rows.n_items() == total
                    && rows
                        .native_name_at(total - 1)
                        .is_some_and(|name| name == last.as_str())
                    && window.title().as_deref() == Some(title.as_str())
                {
                    end.set(Some(now));
                    end_frame.set(Some(clock.frame_counter()));
                }
            }
        });
        Self {
            clock,
            handler,
            first,
            end,
            first_frame,
            end_frame,
        }
    }

    fn wait(&self) {
        wait_for(Duration::from_secs(15), || self.end.get().is_some());
    }

    fn record(self, mode: &str, sample: usize, pane: usize, turn: Instant, start: Instant) {
        self.clock.disconnect(self.handler);
        let (first, first_rows, provisional) =
            self.first.get().expect("first correct client paint");
        let end = self.end.get().expect("committed client paint");
        assert!(turn <= start && start <= first && first <= end);
        println!(
            "files-two-window mode={mode} sample={sample} pane={pane} dispatch_ms={:.3} first_ms={:.3} final_ms={:.3} first_rows={first_rows} provisional={provisional}",
            display_ms(start.duration_since(turn)),
            display_ms(first.duration_since(start)),
            display_ms(end.duration_since(start)),
        );
    }
}

fn fixture(root: &Path, name: &str, total: u32) -> Target {
    let path = root.join(name);
    fs::create_dir(&path).unwrap();
    let marker = format!("00-{name}");
    fs::File::create_new(path.join(&marker)).unwrap();
    let entry = |index| format!("{name}-entry-{index:06}");
    for index in 1..total {
        fs::File::create_new(path.join(entry(index))).unwrap();
    }
    let last = if total > 1 {
        entry(total - 1)
    } else {
        marker.clone()
    };
    Target {
        path,
        marker,
        last,
        total,
    }
}

fn xdotool(args: &[&str]) -> String {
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
    String::from_utf8(output.stdout).unwrap()
}

fn place(window: &gtk::Window, x: u32) -> String {
    let title = window.title().unwrap();
    let ids = xdotool(&[
        "search",
        "--all",
        "--onlyvisible",
        "--maxdepth",
        "1",
        "--pid",
        &std::process::id().to_string(),
        "--name",
        &title,
    ]);
    let mut ids = ids
        .lines()
        .filter(|id| xdotool(&["getwindowname", id]).trim_end() == title.as_str());
    let id = ids.next().expect("one native window with this title");
    assert!(ids.next().is_none(), "ambiguous native Files window");
    let left = x.to_string();
    xdotool(&[
        "windowsize",
        "--sync",
        id,
        "900",
        "760",
        "windowmove",
        "--sync",
        id,
        &left,
        "15",
    ]);
    let geometry = xdotool(&["getwindowgeometry", "--shell", id]);
    for expected in [
        format!("X={x}"),
        "Y=15".into(),
        "WIDTH=900".into(),
        "HEIGHT=760".into(),
    ] {
        assert!(
            geometry.lines().any(|line| line == expected),
            "window placement: {geometry}"
        );
    }
    println!("files-two-window-placement id={id} x={x} y=15 width=900 height=760");
    id.to_owned()
}

#[test]
#[ignore = "opt-in: isolated Xvfb 1920x900, without a window manager, with xdotool"]
fn concurrent_native_listing() {
    gtk::init().unwrap();
    assert_eq!(
        gtk::gdk::Display::default().unwrap().type_().name(),
        "GdkX11Display"
    );
    let total: u32 =
        std::env::var("JWM_FILE_TWO_WINDOW_ENTRIES").map_or(100_000, |s| s.parse().unwrap());
    let samples: usize =
        std::env::var("JWM_FILE_TWO_WINDOW_SAMPLES").map_or(8, |s| s.parse().unwrap());
    assert!([10_000, 100_000].contains(&total) && (2..=64).contains(&samples));
    let root = Fixture::new();
    let anchors = [
        fixture(&root.0, "left-anchor", 1),
        fixture(&root.0, "right-anchor", 1),
    ];
    let targets = [
        fixture(&root.0, "left-large", total),
        fixture(&root.0, "right-large", total),
    ];
    let replacement = fixture(&root.0, "replacement", 1);
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.TwoWindowBenchmark")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(None::<&gio::Cancellable>).unwrap();
    let panes = [
        Pane::open(&app, &anchors[0].path, &root.0),
        Pane::open(&app, &anchors[1].path, &root.0),
    ];
    for i in 0..2 {
        confirm_native_listing(&panes[i].window, &anchors[i].path, &anchors[i].marker);
        let _ = place(&panes[i].window, [15, 975][i]);
        panes[i].window.queue_draw();
        confirm_native_listing(&panes[i].window, &anchors[i].path, &anchors[i].marker);
    }

    let run = |mode: &str, sample: usize, leading: usize, target: &[Target; 2]| {
        let receipt = [
            Receipt::observe(&panes[0], &target[0]),
            Receipt::observe(&panes[1], &target[1]),
        ];
        let turn = Instant::now();
        let trailing = 1 - leading;
        let a = panes[leading].navigate(&target[leading].path);
        if mode == "serial" {
            receipt[leading].wait();
        }
        let b = panes[trailing].navigate(&target[trailing].path);
        assert!(
            mode != "parallel"
                || (receipt[0].end.get().is_none() && receipt[1].end.get().is_none())
        );
        receipt[leading].wait();
        receipt[trailing].wait();
        for (i, r) in receipt.into_iter().enumerate() {
            r.record(mode, sample, i, turn, if i == leading { a } else { b });
        }
    };

    run("warmup", 0, 0, &targets);
    for sample in 0..samples {
        let modes = if sample % 2 == 0 {
            ["serial", "parallel"]
        } else {
            ["parallel", "serial"]
        };
        for mode in modes {
            run("reset", sample, sample % 2, &anchors);
            run(mode, sample, (sample / 2) % 2, &targets);
        }
    }

    run("reset", samples, 0, &anchors);
    let old_model = committed_rows(&panes[0].list).unwrap();
    let stale = Rc::new(Cell::new(0usize));
    let observer = old_model.connect_items_changed({
        let stale = stale.clone();
        let marker = replacement.marker.clone();
        move |model, _, _, _| {
            if model
                .native_name_at(0)
                .is_none_or(|name| name != marker.as_str())
            {
                stale.set(stale.get() + 1);
            }
        }
    });
    let left = Receipt::observe(&panes[0], &replacement);
    let right = Receipt::observe(&panes[1], &targets[1]);
    let turn = Instant::now();
    panes[0].navigate(&targets[0].path);
    let b = panes[1].navigate(&targets[1].path);
    let a = panes[0].navigate(&replacement.path);
    left.wait();
    right.wait();
    old_model.disconnect(observer);
    assert_eq!(
        stale.get(),
        0,
        "superseded committed model appeared in left window"
    );
    left.record("supersede", samples, 0, turn, a);
    right.record("supersede", samples, 1, turn, b);
    println!(
        "files-two-window-result entries={total} pairs={samples} stale_commits=0 process_peak_rss_kib={}",
        process_peak_rss_kib().expect("Linux process RSS")
    );
    for pane in panes {
        pane.window.close();
    }
}
