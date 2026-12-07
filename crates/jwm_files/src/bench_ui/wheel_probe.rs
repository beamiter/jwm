//! Bounded XTEST wheel input, distinct from the adjustment-driven benchmark.
use super::*;
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

struct PersistentXtest {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl PersistentXtest {
    fn open(display: &str, path: &Path) -> Self {
        assert!(path.is_absolute() && path.is_file());
        let mut child = Command::new("timeout")
            .args(["75s", "python3"])
            .arg(path)
            .arg("--wheel-xtest-helper")
            .env("DISPLAY", display)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut host = Self {
            child,
            stdin,
            stdout,
        };
        let mut ready = String::new();
        host.stdout.read_line(&mut ready).unwrap();
        assert_eq!(ready.trim_end(), "ready");
        host
    }

    fn inject(&mut self) {
        self.stdin.write_all(b"wheel\n").unwrap();
        self.stdin.flush().unwrap();
    }

    fn receipt(&mut self, request_us: i64) -> [i64; 3] {
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let stamps: [i64; 3] = line
            .split_ascii_whitespace()
            .map(|token| token.parse::<i64>().unwrap())
            .collect::<Vec<_>>()
            .try_into()
            .expect("ordered persistent XTEST receipt");
        assert!(request_us <= stamps[0] && stamps[0] <= stamps[1] && stamps[1] <= stamps[2]);
        stamps
    }

    fn finish(&mut self) {
        self.stdin.write_all(b"quit\n").unwrap();
        assert!(self.child.wait().unwrap().success());
    }
}

impl Drop for PersistentXtest {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

const WHEEL_STEPS: usize = 12;

// The private nested Winit axis is stamped in CLOCK_MONOTONIC milliseconds,
// projected to Wayland's u32 wire field. Unwrap against capture on the same host.
// The wire time is quantized down, so it can precede dispatch by at most 999 us.
fn unwrap_nested_axis_us(request_us: i64, capture_us: i64, wire_ms: u32) -> Option<i64> {
    const WRAP_US: i64 = (u32::MAX as i64 + 1) * 1000;
    if wire_ms == 0 || request_us > capture_us || capture_us - request_us > 3_000_000 {
        return None;
    }
    let age = (capture_us - i64::from(wire_ms) * 1000).rem_euclid(WRAP_US);
    let winit_us = capture_us - age;
    (winit_us + 999 >= request_us).then_some(winit_us)
}

#[test]
fn nested_axis_unwrap_checks_request_and_modulo_order() {
    let wrap = (u32::MAX as i64 + 1) * 1000;
    assert_eq!(unwrap_nested_axis_us(1999, 2020, 1), Some(1000));
    assert_eq!(
        unwrap_nested_axis_us(wrap - 1200, wrap + 500, u32::MAX),
        Some(wrap - 1000)
    );
    assert_eq!(
        unwrap_nested_axis_us(wrap + 999, wrap + 1500, 1),
        Some(wrap + 1000)
    );
    assert_eq!(unwrap_nested_axis_us(2000, 2020, 1), None);
    assert_eq!(unwrap_nested_axis_us(1000, 2020, 0), None);
    assert_eq!(unwrap_nested_axis_us(1000, 2020, 3), None);
}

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
    let event = Rc::new(Cell::new(None::<(Instant, f64, Option<(i64, u32)>)>));
    let press_count = Rc::new(Cell::new(0_u32));
    let old_adjustment = Rc::new(Cell::new(0.0_f64));
    let painted = Rc::new(Cell::new(None::<(Instant, f64)>));
    let clock = list.frame_clock().unwrap();
    let mouse = gtk::EventControllerScroll::new(
        gtk::EventControllerScrollFlags::VERTICAL | gtk::EventControllerScrollFlags::DISCRETE,
    );
    mouse.set_propagation_phase(gtk::PropagationPhase::Capture);
    mouse.connect_scroll({
        let (event, press_count) = (event.clone(), press_count.clone());
        move |controller, _, dy| {
            let received = Instant::now();
            let stamp = nested.then(|| (glib::monotonic_time(), controller.current_event_time()));
            press_count.set(press_count.get() + 1);
            event.set(Some((received, dy, stamp)));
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
        move |_| {
            let updated = adjustment.value();
            if event.get().is_some() && updated > old_adjustment.get() && painted.get().is_none() {
                painted.set(Some((Instant::now(), updated)));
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
    let mut warm = std::env::var_os("JWM_FILE_WHEEL_XTEST_HELPER").map(|path| {
        assert!(
            nested,
            "persistent XTEST control is scoped to the private host"
        );
        PersistentXtest::open(&display, Path::new(&path))
    });
    let block = std::env::var("JWM_FILE_WHEEL_XTEST_BLOCK")
        .ok()
        .map_or(0, |raw| raw.parse::<usize>().unwrap());
    assert!(warm.is_none() || (1..=64).contains(&block));
    for step in 1..=WHEEL_STEPS {
        assert_eq!(xdotool(&display, &["getwindowfocus"]), xwin);
        assert!(window.is_active());
        let baseline = adjustment.value();
        old_adjustment.set(baseline);
        event.set(None);
        press_count.set(0);
        painted.set(None);
        let persistent = warm.is_some() && (step + (block - 1) / 2).is_multiple_of(2);
        let requested = Instant::now();
        let request_mono_us = nested.then(glib::monotonic_time);
        // Do not block GTK while xdotool emits the wheel event. Its default
        // click delay blocked the original fixture and inflated request time.
        let injector = if let Some(helper) = warm.as_mut().filter(|_| persistent) {
            helper.inject();
            None
        } else {
            Some(
                Command::new("timeout")
                    .env("DISPLAY", &display)
                    .args(["3s", "xdotool", "click", "--delay", "0", "5"])
                    .spawn()
                    .unwrap(),
            )
        };
        let spawned = Instant::now();
        wait_for(Duration::from_secs(3), || painted.get().is_some());
        if let Some(mut injector) = injector {
            assert!(injector.wait().unwrap().success());
        }
        if let Some(helper) = warm.as_mut() {
            if persistent {
                let [before, flushed, synced] = helper.receipt(request_mono_us.unwrap());
                println!(
                    "files-native-wheel-xtest-arm block={block} step={step} entries={entries} arm=persistent before_us={before} flush_us={flushed} sync_us={synced}",
                );
            } else {
                println!(
                    "files-native-wheel-xtest-arm block={block} step={step} entries={entries} arm=spawn",
                );
            }
        }
        let (received, dy, stamp) = event.get().expect("native scroll event");
        let (receipt, moved) = painted.get().unwrap();
        assert_eq!(press_count.get(), 1);
        assert!(dy > 0.0 && requested <= received && received <= receipt);
        if let Some((capture_us, wire_ms)) = stamp {
            let request_us = request_mono_us.unwrap();
            let winit_us = unwrap_nested_axis_us(request_us, capture_us, wire_ms)
                .expect("native Wayland axis timestamp is inside the owned request interval");
            println!(
                "files-native-wheel-winit-hop step={step} entries={entries} request_to_winit_us={} winit_to_gtk_us={} request_mono_us={request_us} axis_wire_ms={wire_ms} gtk_capture_us={capture_us}",
                winit_us - request_us,
                capture_us - winit_us,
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
    if let Some(ref mut helper) = warm {
        helper.finish();
    }
    clock.disconnect(connection);
    window.remove_controller(&mouse);
    if nested {
        list.remove_controller(&hover);
    }
    println!("files-native-wheel-result entries={entries} steps={WHEEL_STEPS}");
}
