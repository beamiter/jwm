//! Bounded XTEST wheel input, distinct from the adjustment-driven benchmark.
use super::*;
use std::process::Command;

const WHEEL_STEPS: usize = 12;

fn xdotool(display: &str, args: &[&str]) -> String {
    let result = Command::new("timeout")
        .env("DISPLAY", display)
        .args(["4s", "xdotool"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "xdotool {args:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap().trim().to_owned()
}

fn native_target(window: &gtk::Window, display: &str, nested: bool) -> (String, i32, i32) {
    let title = window.title().unwrap();
    let pid = std::process::id().to_string();
    if !nested {
        let xwin = xdotool(display, &["search", "--onlyvisible", "--pid", &pid]);
        assert!(
            xwin.parse::<u64>().is_ok(),
            "ambiguous owned window: {xwin}"
        );
        assert_eq!(xdotool(display, &["getwindowpid", &xwin]), pid);
        assert_eq!(xdotool(display, &["getwindowname", &xwin]), title.as_str());
        return (xwin, 0, 0);
    }

    let xwin = std::env::var("JWM_FILE_WHEEL_PARENT_WINDOW").unwrap();
    let parent_pid = std::env::var("JWM_FILE_WHEEL_JWM_PID").unwrap();
    assert!(xwin.parse::<u64>().is_ok());
    assert_eq!(xdotool(display, &["getwindowpid", &xwin]), parent_pid);
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
    let root = runtime.parent().unwrap();
    assert_eq!(runtime, root.join("runtime"));
    assert!(
        root.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("jwm-files-wayland-"),)
    );
    let tool = PathBuf::from(std::env::var_os("JWM_FILE_WHEEL_JWM_TOOL").unwrap());
    assert!(tool.is_absolute() && tool.is_file());
    let output = Command::new("timeout")
        .arg("5s")
        .arg(tool)
        .args(["msg", "get_windows", "--raw"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    let receipt: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["success"].as_bool(), Some(true));
    let mut rows = receipt["data"].as_array().unwrap().iter().filter(|row| {
        row["pid"].as_u64() == Some(u64::from(std::process::id()))
            && row["name"].as_str() == Some(title.as_str())
            && row["is_on_view"].as_bool() == Some(true)
    });
    let row = rows.next().expect("exact private Files surface");
    assert!(rows.next().is_none());
    let coord = |key: &str| i32::try_from(row[key].as_i64().unwrap()).unwrap();
    assert!(coord("w") >= 250 && coord("h") >= 250);
    (xwin, coord("x"), coord("y"))
}

pub(super) fn measure(window: &gtk::Window, list: &gtk::ListView, entries: u32) {
    let display = std::env::var("JWM_FILE_FRESH_NATIVE_WHEEL_DISPLAY").unwrap();
    let nested = std::env::var_os("JWM_FILE_WHEEL_PARENT_WINDOW").is_some();
    if nested {
        assert!(std::env::var_os("DISPLAY").is_none());
        assert!(std::env::var_os("WAYLAND_DISPLAY").is_some());
        assert!(
            display
                .strip_prefix(':')
                .is_some_and(|n| n.parse::<u32>().is_ok())
        );
    } else {
        assert_eq!(std::env::var("DISPLAY").as_deref(), Ok(display.as_str()));
    }
    assert!(std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some());
    assert_eq!(
        gtk::gdk::Display::default().unwrap().type_().name(),
        if nested {
            "GdkWaylandDisplay"
        } else {
            "GdkX11Display"
        }
    );
    wait_for(Duration::from_secs(2), || window.is_active() || !nested);
    let (xwin, left, top) = native_target(window, &display, nested);
    xdotool(&display, &["windowfocus", "--sync", &xwin]);
    wait_for(Duration::from_secs(2), || window.is_active());
    let point = list
        .compute_point(
            window,
            &gtk::graphene::Point::new(list.width() as f32 * 0.65, 110.0),
        )
        .expect("list pointer target mapped in the focused window");
    let x = point.x().round() as i32;
    let y = point.y().round() as i32;
    assert!((0..window.width()).contains(&x) && (0..window.height()).contains(&y));
    let hover = gtk::EventControllerMotion::new();
    if nested {
        list.add_controller(hover.clone());
        // Drive from a known position before requiring GTK delivery.
        xdotool(&display, &["mousemove", "--window", &xwin, "1", "1"]);
        let wait = Instant::now();
        while wait.elapsed() < Duration::from_millis(100) {
            for _ in 0..32 {
                if !glib::MainContext::default().iteration(false) {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    xdotool(
        &display,
        &[
            "mousemove",
            "--window",
            &xwin,
            &(left + x).to_string(),
            &(top + y).to_string(),
        ],
    );
    if nested {
        wait_for(Duration::from_secs(2), || hover.contains_pointer());
        println!("files-native-wheel-ingress backend=jwm-wayland-winit focus=exact hover=list");
    }

    let adjustment = list.vadjustment().unwrap();
    assert!(adjustment.upper() > adjustment.page_size() + adjustment.lower());
    let event = Rc::new(Cell::new(None::<(Instant, f64)>));
    let press_count = Rc::new(Cell::new(0_u32));
    let old_adjustment = Rc::new(Cell::new(0.0_f64));
    let painted = Rc::new(Cell::new(None::<(Instant, f64)>));
    let clock = list.frame_clock().unwrap();
    // Test-only observation. None of these handlers request a GDK frame.
    let phase_probe = nested && std::env::var_os("JWM_FILE_WHEEL_FRAME_PROBE").is_some();
    let input_phase = Rc::new(Cell::new(None::<i64>));
    let adjustment_phase = Rc::new(Cell::new(None::<Instant>));
    let before_paint = Rc::new(Cell::new((0_i64, None::<Instant>)));
    let paint = Rc::new(Cell::new((0_i64, None::<Instant>)));
    let recorded = Rc::new(Cell::new(None::<(i64, Option<Instant>, Option<Instant>, i64)>));
    let phase_handlers = phase_probe.then(|| {
        let before = before_paint.clone();
        let at_paint = paint.clone();
        let input = input_phase.clone();
        let changed = adjustment_phase.clone();
        let origin = old_adjustment.clone();
        (
            clock.connect_before_paint(move |clock| {
                before.set((clock.frame_counter(), Some(Instant::now())));
            }),
            clock.connect_paint(move |clock| {
                at_paint.set((clock.frame_counter(), Some(Instant::now())));
            }),
            adjustment.connect_value_changed(move |adjustment| {
                if input.get().is_some()
                    && adjustment.value() > origin.get()
                    && changed.get().is_none()
                {
                    changed.set(Some(Instant::now()));
                }
            }),
        )
    });
    let mouse = gtk::EventControllerScroll::new(
        gtk::EventControllerScrollFlags::VERTICAL | gtk::EventControllerScrollFlags::DISCRETE,
    );
    mouse.set_propagation_phase(gtk::PropagationPhase::Capture);
    mouse.connect_scroll({
        let (event, press_count) = (event.clone(), press_count.clone());
        let (clock, phase) = (clock.clone(), input_phase.clone());
        move |_, _, dy| {
            press_count.set(press_count.get() + 1);
            event.set(Some((Instant::now(), dy)));
            if phase_probe && phase.get().is_none() {
                phase.set(Some(clock.frame_counter()));
            }
            glib::Propagation::Proceed
        }
    });
    window.add_controller(mouse.clone());
    let connection = clock.connect_after_paint({
        let (event, old_adjustment, painted, adjustment) = (
            event.clone(),
            old_adjustment.clone(),
            painted.clone(),
            adjustment.clone(),
        );
        let before = before_paint.clone();
        let paint = paint.clone();
        let recorded = recorded.clone();
        move |clock| {
            let updated = adjustment.value();
            if event.get().is_some() && updated > old_adjustment.get() && painted.get().is_none() {
                painted.set(Some((Instant::now(), updated)));
                if phase_probe {
                    let frame = clock.frame_counter();
                    let (before_frame, before_at) = before.get();
                    let (paint_frame, paint_at) = paint.get();
                    recorded.set(Some((
                        frame,
                        if before_frame == frame { before_at } else { None },
                        if paint_frame == frame { paint_at } else { None },
                        clock.frame_time(),
                    )));
                }
            }
        }
    });

    if nested {
        let baseline = adjustment.value();
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(120) {
            for _ in 0..32 {
                if !glib::MainContext::default().iteration(false) {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(press_count.get(), 0, "wheel event before injection");
        assert_eq!(adjustment.value().to_bits(), baseline.to_bits());
        println!("files-native-wheel-control quiet_without_input entries={entries}");
    }
    for step in 1..=WHEEL_STEPS {
        assert_eq!(xdotool(&display, &["getwindowfocus"]), xwin);
        assert!(window.is_active());
        let baseline = adjustment.value();
        old_adjustment.set(baseline);
        event.set(None);
        press_count.set(0);
        painted.set(None);
        if phase_probe {
            input_phase.set(None);
            adjustment_phase.set(None);
            recorded.set(None);
        }
        let requested = Instant::now();
        // Do not block GTK while xdotool emits the wheel event. Its default
        // click delay blocked the original fixture and inflated request time.
        let mut injector = Command::new("timeout")
            .env("DISPLAY", &display)
            .args(["3s", "xdotool", "click", "--delay", "0", "5"])
            .spawn()
            .unwrap();
        let spawned = Instant::now();
        wait_for(Duration::from_secs(3), || painted.get().is_some());
        assert!(injector.wait().unwrap().success());
        let (received, dy) = event.get().expect("native scroll event");
        let (receipt, moved) = painted.get().unwrap();
        assert_eq!(press_count.get(), 1);
        assert!(dy > 0.0 && requested <= received && received <= receipt);
        if phase_probe {
            let input_frame = input_phase.get().expect("GTK input phase");
            let (frame, before_at, paint_at, frame_time) =
                recorded.get().expect("GTK paint trace");
            // Use the exact same captured input and after-paint endpoints as
            // the original receipt. All host intervals share the request Instant.
            let from_request_us = |at: Instant| at.duration_since(requested).as_micros();
            let input_us = from_request_us(received);
            let after_us = from_request_us(receipt);
            let adjusted_us = adjustment_phase.get().map_or(0, from_request_us);
            let before_us = before_at.map_or(0, from_request_us);
            let paint_us = paint_at.map_or(0, from_request_us);
            assert!(frame >= input_frame && input_us <= after_us);
            let presentation_us = clock
                .timings(frame)
                .map_or(0, |timing| timing.presentation_time());
            println!(
                "files-native-wheel-gtk-phase step={step} entries={entries} input_frame={input_frame} paint_frame={frame} clock=instant-from-request input_us={input_us} adjusted_us={adjusted_us} before_us={before_us} paint_us={paint_us} after_us={after_us} frame_time_us={frame_time} presentation_us={presentation_us}"
            );
        }
        println!(
            "files-native-wheel step={step} entries={entries} request_to_paint_ms={:.3} event_to_paint_ms={:.3} request_to_event_ms={:.3} helper_spawn_ms={:.3} adjustment_delta={:.3}",
            display_ms(receipt - requested),
            display_ms(receipt - received),
            display_ms(received - requested),
            display_ms(spawned - requested),
            moved - baseline
        );
    }
    clock.disconnect(connection);
    if let Some((before, paint, changed)) = phase_handlers {
        clock.disconnect(before);
        clock.disconnect(paint);
        adjustment.disconnect(changed);
    }
    window.remove_controller(&mouse);
    if nested {
        list.remove_controller(&hover);
    }
    println!("files-native-wheel-result entries={entries} steps={WHEEL_STEPS}");
}
