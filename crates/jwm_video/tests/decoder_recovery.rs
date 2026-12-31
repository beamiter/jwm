//! Explicit fault gate. Requires an actual hardware decoder whose first GTK
//! host-memory frame fails to map, e.g. vaapidecodebin on a private Xvfb.
//! A normal software or working hardware run cannot satisfy this gate.
use gstreamer::prelude::PluginFeatureExtManual;
use gtk::{glib, prelude::*};
use jwm_video::{
    Engine,
    resume::{self, ResumeStore, SavedPlayback},
};
use std::os::unix::fs::DirBuilderExt;
use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};
#[path = "support/queue.rs"]
mod queue;
use queue::{fixture, pixel};

// This dedicated test executable needs the original broken postprocessor to
// reach the actual stream-error path. Never change the decoder's own rank.
struct OriginalVppRank(gstreamer::ElementFactory, gstreamer::Rank);

impl Drop for OriginalVppRank {
    fn drop(&mut self) {
        self.0.set_rank(self.1);
    }
}

fn wait(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        for _ in 0..16 {
            if !glib::MainContext::default().pending() {
                break;
            }
            glib::MainContext::default().iteration(false);
        }
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("Timed out waiting for native decoder state");
}

// Leave the actual bus error pending, as if the GTK loop had not yet run.
fn wait_for_unpresented_frame(engine: &Engine, expected: &str) {
    wait(|| engine.last_sink_frame().is_some());
    assert_eq!(engine.decoded_frames(), 1);
    assert_eq!(engine.presentation_qos(), Some((0, 0)));
    assert!(!engine.is_playing() && !engine.is_paused());
    let report = engine.capabilities();
    assert!(!report.software_only);
    assert!(
        report.active_video_decoders.iter().any(
            |(name, class)| name == expected && class.split('/').any(|part| part == "Hardware")
        ),
        "{report:?}"
    );
}

fn sequence(state: &Path) -> i64 {
    rusqlite::Connection::open(state.join("resume.sqlite3"))
        .unwrap()
        .query_row("SELECT coalesce(max(updated),0) FROM playback", [], |row| {
            row.get(0)
        })
        .unwrap()
}

fn retry_once(engine: &Engine, expected: &str) {
    let original = engine.source_generation().unwrap();
    let mut events = Vec::new();
    wait(|| {
        events.extend(engine.events());
        engine.using_software_recovery()
    });
    assert_eq!(events.len(), 1, "{events:?}");
    let message = events.pop().unwrap().unwrap_err();
    assert!(
        message.contains(expected) && message.contains("Switched to software decoding"),
        "{message}"
    );
    assert_eq!(engine.source_generation(), Some(original));
    assert!(engine.capabilities().software_only);
}

#[test]
#[ignore = "private Cairo display and JWM_VIDEO_UNMAPPABLE_DECODER required"]
fn actual_first_frame_failure_recovers_once_without_reopening_the_path() {
    let expected = std::env::var("JWM_VIDEO_UNMAPPABLE_DECODER").unwrap();
    gtk::init().unwrap();
    gstreamer::init().unwrap();
    let _vpp = (expected == "vaapidecodebin").then(|| {
        let vpp = gstreamer::ElementFactory::find("vaapipostproc").unwrap();
        let rank = vpp.rank();
        if rank == gstreamer::Rank::NONE {
            vpp.set_rank(gstreamer::Rank::MARGINAL);
        }
        OriginalVppRank(vpp, rank)
    });
    let root = std::env::temp_dir().join(format!("jwm-video-map-failure-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let red = root.join("red.mp4");
    let green = root.join("green.mp4");
    let blue = root.join("blue.mp4");
    fixture(&red, "red");
    fixture(&green, "lime");
    fixture(&blue, "blue");
    let window = gtk::Window::new();
    gtk::prelude::WidgetExt::realize(&window);
    let make_engine = || {
        let engine = Engine::new_native_for_renderer(true, window.renderer().as_ref()).unwrap();
        window.set_child(Some(&gtk::Picture::for_paintable(
            &engine.paintable().unwrap(),
        )));
        window.present();
        engine
    };
    // No automatic retry for callers requiring their chosen decoder.
    let strict = make_engine();
    let factory = gstreamer::ElementFactory::find(&expected).unwrap();
    let rank = factory.rank();
    strict.open(&red).unwrap();
    wait_for_unpresented_frame(&strict, &expected);
    wait(|| strict.events().iter().any(Result::is_err));
    assert!(!strict.using_software_recovery());
    strict.shutdown().unwrap();
    drop(strict);

    // A saved pause, rate and position must survive the retry. Replace the
    // path before draining the error and verify the original red pixels.
    let state = root.join("paused");
    let saved = SavedPlayback {
        path: red.clone(),
        stamp: resume::stamp(&fs::metadata(&red).unwrap()),
        position: 0.3,
        paused: true,
        speed: 1.5,
    };
    ResumeStore::open(&state).unwrap().save(&saved).unwrap();
    let paused = make_engine();
    paused.enable_first_frame_recovery();
    paused.enable_resume(&state).unwrap();
    paused.open(&red).unwrap();
    wait_for_unpresented_frame(&paused, &expected);
    fs::copy(&blue, root.join("replacement")).unwrap();
    fs::rename(root.join("replacement"), &red).unwrap();
    retry_once(&paused, &expected);
    wait(|| {
        assert!(paused.events().is_empty());
        paused.is_paused()
            && !paused.resuming()
            && (paused.position() - 0.3).abs() < 0.06
            && pixel(&paused, &window).is_some_and(|p| p[0] > 240 && p[2] < 10)
    });
    assert_eq!(paused.playback_speed(), 1.5);
    assert_eq!(paused.playback_history().unwrap(), [saved]);
    assert_eq!(sequence(&state), 1);
    paused.shutdown().unwrap();
    drop(paused);

    let state = root.join("queue");
    let engine = make_engine();
    engine.enable_first_frame_recovery();
    engine.enable_resume(&state).unwrap();
    engine.open(&green).unwrap();
    engine.enqueue(std::slice::from_ref(&blue)).unwrap();
    wait_for_unpresented_frame(&engine, &expected);
    engine.checkpoint().unwrap();
    assert_eq!(sequence(&state), 0);
    retry_once(&engine, &expected);
    wait(|| {
        assert!(engine.events().is_empty());
        engine.is_playing() && pixel(&engine, &window).is_some_and(|p| p[1] > 240)
    });
    assert_eq!(engine.queued_paths(), std::slice::from_ref(&blue));
    assert_eq!(sequence(&state), 0);
    // A preference change during recovery applies to the next item.
    engine.set_software_decoding(true).unwrap();
    wait(|| {
        assert!(engine.events().is_empty());
        engine.queued_paths().is_empty() && pixel(&engine, &window).is_some_and(|p| p[2] > 240)
    });
    assert!(!engine.using_software_recovery() && engine.capabilities().software_only);
    assert_eq!(sequence(&state), 1);
    assert_eq!(engine.playback_history().unwrap()[0].path, green);
    wait(|| {
        let events = engine.events();
        assert!(events.is_empty() || events == [Ok(())], "{events:?}");
        !events.is_empty()
    });
    assert!(engine.events().is_empty());

    // Stop a retry immediately, then switch sources with automatic
    // selection restored. A new source gets its own single attempt.
    engine.set_software_decoding(false).unwrap();
    engine.open(&red).unwrap();
    wait_for_unpresented_frame(&engine, &expected);
    retry_once(&engine, &expected);
    engine.stop().unwrap();
    assert!(!engine.is_playing() && !engine.resuming());
    assert!(engine.events().is_empty());
    engine.open(&blue).unwrap();
    wait_for_unpresented_frame(&engine, &expected);
    retry_once(&engine, &expected);
    engine.shutdown().unwrap();
    assert_eq!(factory.rank(), rank);
    window.close();
    drop(engine);
    fs::remove_dir_all(root).unwrap();
    println!(
        "FIRST_FRAME_RECOVERY decoder={expected} pinned_red=true paused=1.5x history_writes=1 eos=1 stop_and_switch=true"
    );
}
