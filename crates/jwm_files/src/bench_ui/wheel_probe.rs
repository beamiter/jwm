//! Bounded XTEST wheel input, distinct from the adjustment-driven benchmark.
use super::*;
use std::process::Command;

const WHEEL_STEPS: usize = 12;

fn xdotool(args: &[&str]) -> String {
    let result = Command::new("timeout")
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

pub(super) fn measure(window: &gtk::Window, list: &gtk::ListView, entries: u32) {
    let display = std::env::var("DISPLAY").expect("X11 display");
    assert_eq!(
        std::env::var("JWM_FILE_FRESH_NATIVE_WHEEL_DISPLAY").as_deref(),
        Ok(display.as_str())
    );
    assert!(std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some());
    assert_eq!(
        gtk::gdk::Display::default().unwrap().type_().name(),
        "GdkX11Display"
    );
    let pid = std::process::id().to_string();
    let xwin = xdotool(&["search", "--onlyvisible", "--pid", &pid]);
    assert!(
        xwin.parse::<u64>().is_ok(),
        "ambiguous owned window: {xwin}"
    );
    assert_eq!(xdotool(&["getwindowpid", &xwin]), pid);
    let title = window.title().unwrap();
    assert_eq!(xdotool(&["getwindowname", &xwin]).as_str(), title.as_str());
    xdotool(&["windowfocus", "--sync", &xwin]);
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
    xdotool(&[
        "mousemove",
        "--window",
        &xwin,
        &x.to_string(),
        &y.to_string(),
    ]);

    let adjustment = list.vadjustment().unwrap();
    assert!(adjustment.upper() > adjustment.page_size() + adjustment.lower());
    let event = Rc::new(Cell::new(None::<(Instant, f64)>));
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
        move |_, _, dy| {
            press_count.set(press_count.get() + 1);
            event.set(Some((Instant::now(), dy)));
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

    for step in 1..=WHEEL_STEPS {
        assert_eq!(xdotool(&["getwindowfocus"]), xwin);
        assert!(window.is_active());
        let baseline = adjustment.value();
        old_adjustment.set(baseline);
        event.set(None);
        press_count.set(0);
        painted.set(None);
        let requested = Instant::now();
        // Do not block GTK while xdotool emits the wheel event. Its default
        // click delay blocked the original fixture and inflated request time.
        let mut injector = Command::new("timeout")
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
    window.remove_controller(&mouse);
    println!("files-native-wheel-result entries={entries} steps={WHEEL_STEPS}");
}
