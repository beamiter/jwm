use super::*;

type Marks = Rc<RefCell<std::collections::BTreeMap<i64, [Option<Instant>; 4]>>>;

fn trace_frame_clock(clock: &gtk::gdk::FrameClock) -> Marks {
    type Hook = fn(&gtk::gdk::FrameClock, &Marks);
    fn before(c: &gtk::gdk::FrameClock, m: &Marks) {
        m.borrow_mut().entry(c.frame_counter()).or_default()[0].get_or_insert_with(Instant::now);
    }
    fn update(c: &gtk::gdk::FrameClock, m: &Marks) {
        m.borrow_mut().entry(c.frame_counter()).or_default()[1].get_or_insert_with(Instant::now);
    }
    fn layout(c: &gtk::gdk::FrameClock, m: &Marks) {
        m.borrow_mut().entry(c.frame_counter()).or_default()[2].get_or_insert_with(Instant::now);
    }
    fn paint(c: &gtk::gdk::FrameClock, m: &Marks) {
        m.borrow_mut().entry(c.frame_counter()).or_default()[3].get_or_insert_with(Instant::now);
    }
    let marks: Marks = Rc::new(RefCell::new(std::collections::BTreeMap::new()));
    macro_rules! connect {
        ($method:ident, $hook:expr) => {{
            let marks = marks.clone();
            let hook: Hook = $hook;
            clock.$method(move |clock| hook(clock, &marks));
        }};
    }
    connect!(connect_before_paint, before);
    connect!(connect_update, update);
    connect!(connect_layout, layout);
    connect!(connect_paint, paint);
    marks
}

#[derive(Clone, Copy)]
struct KeyReceipt {
    at: Instant,
    provisional: bool,
    rows: u32,
    focused: bool,
}

#[test]
#[ignore = "opt-in native keyboard test: private Xvfb and session bus"]
fn concurrent_native_keyboard() {
    let display = std::env::var("DISPLAY").expect("private X11 display");
    assert_eq!(
        std::env::var("JWM_FILES_TWO_WINDOW_KEY_PRIVATE_DISPLAY").as_deref(),
        Ok(display.as_str())
    );
    assert!(std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some());
    gtk::init().unwrap();
    assert_eq!(
        gtk::gdk::Display::default().unwrap().type_().name(),
        "GdkX11Display"
    );
    let epoch = jwm_file_core::diagnostic_listing_epoch();
    let root = Fixture::new();
    let anchors = [
        fixture(&root.0, "left-key-anchor", 1),
        fixture(&root.0, "right-key-anchor", 1),
    ];
    let targets = [
        fixture(&root.0, "left-key-large", 100_000),
        fixture(&root.0, "right-key-large", 100_000),
    ];
    let replacement = fixture(&root.0, "key-replacement", 1);
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.TwoWindowKeyboard")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(None::<&gio::Cancellable>).unwrap();
    let left = Pane::open(&app, &anchors[0].path, &root.0);
    let right = Pane::open(&app, &anchors[1].path, &root.0);
    confirm_native_listing(&left.window, &anchors[0].path, &anchors[0].marker);
    confirm_native_listing(&right.window, &anchors[1].path, &anchors[1].marker);
    let left_id = place(&left.window, 15);
    let _ = place(&right.window, 975);
    for (pane, target) in [(&left, &targets[0]), (&right, &targets[1])] {
        let frames = Receipt::observe(pane, target);
        pane.navigate(&target.path);
        frames.wait();
        frames.clock.disconnect(frames.handler);
    }

    let frames = trace_frame_clock(&left.window.frame_clock().expect("mapped test window"));
    let focus = || {
        xdotool(&["windowfocus", "--sync", &left_id]);
        assert_eq!(xdotool(&["getwindowfocus"]).trim(), left_id);
        until(|| left.window.is_active());
    };
    let reset = |pane: &Pane, anchor: &Target| {
        let frames = Receipt::observe(pane, anchor);
        pane.navigate(&anchor.path);
        frames.wait();
        frames.clock.disconnect(frames.handler);
    };

    let trial = |sample: usize, mode: &str| {
        reset(&left, &anchors[0]);
        reset(&right, &anchors[1]);
        focus();
        let selection = left
            .list
            .model()
            .and_downcast::<gtk::MultiSelection>()
            .expect("committed selection");
        assert!(selection.selection().is_empty());
        let rows = committed_rows(&left.list).unwrap();
        let received = Rc::new(Cell::<Option<KeyReceipt>>::new(None));
        let selected_at = Rc::new(Cell::<Option<Instant>>::new(None));
        let event = gtk::EventControllerKey::new();
        event.set_propagation_phase(gtk::PropagationPhase::Capture);
        event.connect_key_pressed({
            let (received, list, window) =
                (received.clone(), left.list.clone(), left.window.downgrade());
            move |_, key, _, _| {
                if key == gtk::gdk::Key::Home {
                    let window = window.upgrade().unwrap();
                    let model = list.model().unwrap();
                    let focused = window.is_active()
                        && gtk::prelude::GtkWindowExt::focus(&window).is_some_and(|focus| {
                            let view: &gtk::Widget = list.upcast_ref();
                            &focus == view || focus.is_ancestor(view)
                        });
                    assert!(
                        received
                            .replace(Some(KeyReceipt {
                                at: Instant::now(),
                                provisional: model.is::<gtk::NoSelection>(),
                                rows: model.n_items(),
                                focused,
                            }))
                            .is_none(),
                        "unexpected duplicate native Home"
                    );
                }
                glib::Propagation::Proceed
            }
        });
        left.window.add_controller(event.clone());
        let selected = selection.connect_selection_changed({
            let (selected_at, rows, marker) =
                (selected_at.clone(), rows.clone(), targets[0].marker.clone());
            move |selection, _, _| {
                if selection.is_selected(0)
                    && selection.selection().size() == 1
                    && rows.n_items() == 100_000
                    && rows
                        .native_name_at(0)
                        .is_some_and(|name| name == marker.as_str())
                    && selected_at.get().is_none()
                {
                    selected_at.set(Some(Instant::now()));
                }
            }
        });

        let left_frame = Receipt::observe(&left, &targets[0]);
        let right_frame = Receipt::observe(&right, &targets[1]);
        let idle_probe_enabled = matches!(mode, "provisional-solo" | "provisional-overlap")
            && std::env::var("JWM_FILES_FRAME_IDLE_PROBE").as_deref() == Ok("1");
        let idle_posted = Rc::new(Cell::<Option<Instant>>::new(None));
        let idle_ran = Rc::new(Cell::<Option<Instant>>::new(None));
        let idle_handler = idle_probe_enabled.then(|| {
            let (posted, ran) = (idle_posted.clone(), idle_ran.clone());
            left.list
                .connect_notify_local(Some("model"), move |list, _| {
                    if posted.get().is_some() {
                        return;
                    }
                    let Some(model) = list.model() else { return };
                    if model.n_items() != 64 || !model.is::<gtk::NoSelection>() {
                        return;
                    }
                    posted.set(Some(Instant::now()));
                    let ran = ran.clone();
                    glib::idle_add_local_once(move || ran.set(Some(Instant::now())));
                })
        });
        println!("files-two-window-phase-start sample={sample} mode={mode}");
        let start = left.navigate(&targets[0].path);
        let overlap = mode != "provisional-solo";
        let right_start = overlap.then(|| right.navigate(&targets[1].path));
        wait_for(Duration::from_secs(15), || left_frame.first.get().is_some());
        let (first, first_rows, first_provisional) = left_frame.first.get().unwrap();
        assert_eq!(
            (first_rows, first_provisional),
            (64, true),
            "no provisional first paint"
        );
        if mode == "committed" {
            left_frame.wait();
        }
        if mode != "no-key" {
            assert_eq!(xdotool(&["getwindowfocus"]).trim(), left_id);
            xdotool(&["key", "--clearmodifiers", "--delay", "0", "Home"]);
            wait_for(Duration::from_secs(4), || received.get().is_some());
        }

        let mut replaced = None;
        let stale_commits = Rc::new(Cell::new(0));
        let stale_handler = (mode == "supersede").then(|| {
            rows.connect_items_changed({
                let count = stale_commits.clone();
                let marker = replacement.marker.clone();
                move |model, _, _, _| {
                    if model
                        .native_name_at(0)
                        .is_none_or(|name| name != marker.as_str())
                    {
                        count.set(count.get() + 1);
                    }
                }
            })
        });
        if mode == "supersede" {
            assert!(
                left_frame.end.get().is_none(),
                "old scan fully painted before supersession"
            );
            assert!(
                left.list.model().unwrap().is::<gtk::NoSelection>(),
                "old model committed before supersession"
            );
            let frames = Receipt::observe(&left, &replacement);
            left.navigate(&replacement.path);
            frames.wait();
            replaced = frames.end.get();
            frames.clock.disconnect(frames.handler);
        } else {
            left_frame.wait();
        }
        if overlap {
            right_frame.wait();
        }
        let marks_in_request: Vec<_> = frames
            .borrow()
            .iter()
            .filter_map(|(frame, v)| {
                v[0].filter(|t| *t >= start)
                    .map(|t| (*frame, display_ms(t.duration_since(epoch))))
            })
            .collect();
        println!(
            "files-two-window-frame-series sample={sample} mode={mode} before={marks_in_request:?}"
        );
        for (name, frame, painted) in [
            (
                "first",
                left_frame.first_frame.get(),
                left_frame.first.get().map(|x| x.0),
            ),
            ("final", left_frame.end_frame.get(), left_frame.end.get()),
        ] {
            if let (Some(number), Some(painted)) = (frame, painted) {
                let times = frames.borrow().get(&number).copied().unwrap_or_default();
                let ts = times.map(|v| v.map(|t| display_ms(t.duration_since(epoch))));
                println!(
                    "files-two-window-frame sample={sample} mode={mode} kind={name} frame={number} before_ms={:?} update_ms={:?} layout_ms={:?} paint_ms={:?} receipt_ms={:.3}",
                    ts[0],
                    ts[1],
                    ts[2],
                    ts[3],
                    display_ms(painted.duration_since(epoch))
                );
            }
        }
        if let Some(handler) = idle_handler {
            left.list.disconnect(handler);
            let posted = idle_posted.get().expect("provisional model notification");
            assert!(posted <= first);
            let ran_ms = idle_ran
                .get()
                .map(|at| display_ms(at.duration_since(epoch)));
            println!(
                "files-two-window-idle-probe sample={sample} mode={mode} posted_ms={:.6} ran_ms={ran_ms:?}",
                display_ms(posted.duration_since(epoch)),
            );
        }
        left_frame.clock.disconnect(left_frame.handler);
        right_frame.clock.disconnect(right_frame.handler);
        selection.disconnect(selected);
        if let Some(handler) = stale_handler {
            rows.disconnect(handler);
        }
        assert_eq!(stale_commits.get(), 0, "superseded rows committed");
        left.window.remove_controller(&event);

        let key = received.get();
        if let Some(key) = key {
            assert!(
                key.focused && key.at >= first,
                "Home received outside focused target"
            );
            assert_eq!(
                (key.provisional, key.rows),
                if mode == "committed" {
                    (false, 100_000)
                } else {
                    (true, 64)
                },
                "wrong Home delivery phase"
            );
        }
        let expected_selection = matches!(
            mode,
            "provisional-solo" | "provisional-overlap" | "committed"
        );
        let selected = selected_at.get();
        let live = left
            .list
            .model()
            .and_downcast::<gtk::MultiSelection>()
            .expect("exact committed model");
        assert_eq!(
            live.selection().size(),
            if expected_selection { 1 } else { 0 }
        );
        assert_eq!(selected.is_some(), expected_selection);
        if let Some(t) = selected {
            assert!(live.is_selected(0));
            assert!(t >= key.unwrap().at);
        }
        if mode == "supersede" {
            assert!(left_frame.end.get().is_none() && replaced.is_some());
            assert_eq!(
                committed_rows(&left.list)
                    .unwrap()
                    .native_name_at(0)
                    .as_deref(),
                Some(std::ffi::OsStr::new(&replacement.marker))
            );
        } else {
            assert_eq!(
                committed_rows(&left.list)
                    .unwrap()
                    .native_name_at(0)
                    .as_deref(),
                Some(std::ffi::OsStr::new(&targets[0].marker))
            );
        }
        assert_eq!(
            app.windows().len(),
            2,
            "Home must not open another window or preview"
        );
        println!(
            "files-two-window-phase-client sample={sample} mode={mode} dispatch_ms={:.3} provisional_paint_ms={:.3} committed_ms={:?} selection_ms={:?}",
            display_ms(start.duration_since(epoch)),
            display_ms(first.duration_since(epoch)),
            left_frame
                .end
                .get()
                .map(|t| display_ms(t.duration_since(epoch))),
            selected.map(|t| display_ms(t.duration_since(epoch)))
        );
        let ms = |time: Option<Instant>, origin| time.map(|t| display_ms(t.duration_since(origin)));
        println!(
            "files-two-window-key sample={sample} mode={mode} first_ms={:.3} key_provisional={:?} key_rows={:?} key_focused={:?} key_from_first_ms={:?} selected_from_key_ms={:?} final_from_request_ms={:?} right_final_from_request_ms={:?} replacement_paint_ms={:?} correct_selection={expected_selection}",
            display_ms(first.duration_since(start)),
            key.map(|k| k.provisional),
            key.map(|k| k.rows),
            key.map(|k| k.focused),
            ms(key.map(|k| k.at), first),
            key.and_then(|k| ms(selected, k.at)),
            ms(left_frame.end.get(), start),
            right_start.and_then(|r| ms(right_frame.end.get(), r)),
            ms(replaced, start)
        );
    };

    let pairs: usize = std::env::var("JWM_FILES_TWO_WINDOW_KEY_PAIRS")
        .map_or(8, |n| n.parse().expect("integer measured pair count"));
    assert!((8..=64).contains(&pairs));
    for sample in 0..pairs {
        let modes = if sample % 2 == 0 {
            ["provisional-solo", "provisional-overlap"]
        } else {
            ["provisional-overlap", "provisional-solo"]
        };
        for mode in modes {
            trial(sample, mode);
        }
    }
    println!("files-two-window-phase-result pairs={pairs}");
    left.window.close();
    right.window.close();
}
