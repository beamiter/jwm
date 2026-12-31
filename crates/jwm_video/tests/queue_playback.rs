use gtk::{glib, prelude::*};
use jwm_video::Engine;
use std::os::unix::fs::DirBuilderExt;
use std::time::{Duration, Instant};
#[path = "support/queue.rs"]
mod queue;
use queue::{fixture, pixel};

fn until(engine: &Engine, mut ready: impl FnMut() -> bool) -> Vec<String> {
    let start = Instant::now();
    let mut errors = vec![];
    while start.elapsed() < Duration::from_secs(8) {
        for _ in 0..8 {
            if !glib::MainContext::default().pending() {
                break;
            }
            glib::MainContext::default().iteration(false);
        }
        for event in engine.events() {
            if let Err(error) = event {
                errors.push(error)
            }
        }
        if ready() {
            return errors;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("queue wait timed out {errors:?}")
}
#[test]
#[ignore = "owned GTK display and actual decoder fixture"]
fn native_queue_eos_order_persistence_history_and_replacement_refusal() {
    gtk::init().unwrap();
    let dir = std::env::temp_dir().join(format!("jwm-video-queue-{}", std::process::id()));
    std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let red = dir.join("red.mp4");
    let green = dir.join("green.mp4");
    let blue = dir.join("blue.mp4");
    fixture(&red, "red");
    fixture(&green, "lime");
    fixture(&blue, "blue");
    let engine = Engine::new_native(true).unwrap();
    engine.use_system_memory_presentation().unwrap();
    engine.set_software_decoding(true).unwrap();
    engine.enable_resume(&dir.join("state")).unwrap();
    let picture = gtk::Picture::for_paintable(&engine.paintable().unwrap());
    let window = gtk::Window::builder().child(&picture).build();
    window.present();
    engine.open(&red).unwrap();
    engine.enqueue(&[green.clone(), blue.clone()]).unwrap();
    until(&engine, || {
        pixel(&engine, &window).is_some_and(|p| p[0] > 240 && p[1] < 10)
    });
    println!("QUEUE_PIXEL red {:?}", pixel(&engine, &window).unwrap());
    engine.pause().unwrap();
    until(&engine, || engine.is_paused());
    let before = engine.position();
    std::thread::sleep(Duration::from_millis(180));
    assert!((engine.position() - before).abs() < 0.04);
    assert_eq!(engine.queued_paths(), [green.clone(), blue.clone()]);
    engine.seek(0.5).unwrap();
    engine.mark_repeat_a().unwrap();
    engine.set_playback_speed(2.).unwrap();
    engine.play().unwrap();
    until(&engine, || {
        pixel(&engine, &window).is_some_and(|p| p[1] > 240 && p[0] < 10)
    });
    println!("QUEUE_PIXEL green {:?}", pixel(&engine, &window).unwrap());
    assert_eq!(engine.playback_speed(), 2.);
    assert_eq!(engine.repeat_markers(), (None, None));
    assert_eq!(engine.queued_paths(), std::slice::from_ref(&blue));
    until(&engine, || {
        pixel(&engine, &window).is_some_and(|p| p[2] > 240 && p[0] < 10)
    });
    println!("QUEUE_PIXEL blue {:?}", pixel(&engine, &window).unwrap());
    assert_eq!(engine.playback_speed(), 2.);
    assert!(engine.queued_paths().is_empty());
    engine.pause().unwrap();
    engine.checkpoint().unwrap();
    let history = engine.playback_history().unwrap();
    assert!(history.iter().any(|s| s.path == red));
    assert!(history.iter().any(|s| s.path == green));
    let saved = history.iter().find(|s| s.path == red).unwrap();
    engine.open_history(saved).unwrap();
    until(&engine, || {
        pixel(&engine, &window).is_some_and(|p| p[0] > 240 && p[1] < 10)
    });
    engine.enqueue(std::slice::from_ref(&green)).unwrap();
    engine.shutdown().unwrap();
    let reopened = Engine::new(true).unwrap();
    reopened.enable_resume(&dir.join("state")).unwrap();
    reopened.restore_queue().unwrap();
    assert_eq!(reopened.queued_paths(), std::slice::from_ref(&green));
    let replacement = dir.join("replacement.mp4");
    fixture(&replacement, "blue");
    std::fs::rename(&replacement, &green).unwrap();
    assert!(reopened.play_next().unwrap_err().contains("changed"));
    assert_eq!(reopened.queued_paths(), std::slice::from_ref(&green));
    assert!(reopened.restore_queue().unwrap_err().contains("changed"));
    assert!(
        engine
            .open_history(history.iter().find(|s| s.path == green).unwrap())
            .unwrap_err()
            .contains("changed")
    );
    println!(
        "QUEUE_NATIVE_PROOF red→green→blue actual GTK pixels; paused seek preserved; retained queue restored; changed queued/history source refused"
    );
    engine.shutdown().unwrap();
    reopened.shutdown().unwrap();
    window.close();
    drop(engine);
    drop(reopened);
    std::fs::remove_dir_all(dir).unwrap();
}
