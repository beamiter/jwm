use gtk::{glib, prelude::*};
use jwm_video::Engine;
use std::{
    os::unix::fs::DirBuilderExt,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};
fn pump(engine: &Engine) {
    for _ in 0..16 {
        if !glib::MainContext::default().pending() {
            break;
        }
        glib::MainContext::default().iteration(false);
    }
    for event in engine.events() {
        event.unwrap();
    }
}
fn until(engine: &Engine, mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(8) {
        pump(engine);
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    panic!("subtitle timing wait timed out")
}
fn set_delay(engine: &Engine, seconds: f64) {
    let began = Instant::now();
    loop {
        pump(engine);
        match engine.set_subtitle_delay(seconds) {
            Ok(()) => return,
            Err(error)
                if error.starts_with("Wait for a displayed video")
                    && began.elapsed() < Duration::from_secs(8) =>
            {
                std::thread::sleep(Duration::from_millis(4))
            }
            Err(error) => panic!("{error}"),
        }
    }
}
fn white(engine: &Engine, window: &gtk::Window) -> usize {
    let snapshot = gtk::Snapshot::new();
    engine.paintable().unwrap().snapshot(&snapshot, 320., 180.);
    let node = snapshot.to_node().unwrap();
    let texture = window.renderer().unwrap().render_texture(&node, None);
    let mut pixels = vec![0; texture.width() as usize * texture.height() as usize * 4];
    texture.download(&mut pixels, texture.width() as usize * 4);
    pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[..3].iter().all(|c| *c > 160))
        .count()
}
fn sample(engine: &Engine, window: &gtk::Window, time: f64) -> usize {
    engine.seek(time).unwrap();
    displayed_pixels(engine, window, time)
}
fn displayed_pixels(engine: &Engine, window: &gtk::Window, time: f64) -> usize {
    until(engine, || {
        engine.is_paused()
            && engine
                .last_sink_frame()
                .is_some_and(|f| (f.stream_time_ns as f64 / 1e9 - time).abs() < 0.05)
    });
    for _ in 0..25 {
        pump(engine);
        std::thread::sleep(Duration::from_millis(4));
    }
    white(engine, window)
}
fn video(path: &Path, srt: Option<&Path>) {
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-v",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:size=320x180:rate=30",
    ]);
    if let Some(srt) = srt {
        cmd.arg("-i").arg(srt);
    }
    cmd.args([
        "-t",
        "6",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-pix_fmt",
        "yuv420p",
        "-g",
        "30",
    ]);
    if srt.is_some() {
        cmd.args(["-c:s", "srt"]);
    }
    assert!(cmd.arg(path).status().unwrap().success());
}
#[test]
#[ignore = "requires owned native GTK renderer and GStreamer fixtures"]
fn real_cue_pixels_follow_signed_delay_and_preserve_source_state() {
    gtk::init().unwrap();
    let root =
        std::env::temp_dir().join(format!("jwm-video-subtitle-delay-{}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .unwrap();
    let cue = root.join("cue.srt");
    std::fs::write(&cue, b"1\n00:00:02,000 --> 00:00:03,000\nTIMING MARKER\n\n2\n00:00:03,100 --> 00:00:03,200\nLATER CUE\n\n").unwrap();
    let embedded = root.join("embedded.mkv");
    let external = root.join("external.mp4");
    video(&embedded, Some(&cue));
    video(&external, None);
    let engine = Engine::new_native(true).unwrap();
    if std::env::var_os("JWM_VIDEO_EXPECT_DECODER").is_none() {
        engine.set_software_decoding(true).unwrap();
        engine.use_system_memory_presentation().unwrap();
    }
    let window = gtk::Window::builder()
        .child(&gtk::Picture::for_paintable(&engine.paintable().unwrap()))
        .build();
    window.present();
    for source in [&embedded, &external] {
        engine.open(source).unwrap();
        until(&engine, || engine.last_sink_frame().is_some());
        engine.pause().unwrap();
        until(&engine, || engine.is_paused());
        assert_eq!(engine.subtitle_delay(), 0.);
        if source == &external {
            engine.load_subtitle(&cue).unwrap();
            until(&engine, || {
                !engine.subtitles_loading() && engine.is_paused()
            });
        } else {
            until(&engine, || !engine.subtitle_tracks().is_empty());
            engine.select_subtitle(Some(0)).unwrap();
        }
        let selected = engine.selected_subtitle();
        let uri = engine.external_subtitle_uri();
        for rate in [1., 2.] {
            engine.set_playback_speed(rate).unwrap();
            until(&engine, || {
                engine.is_paused()
                    && !engine.resuming()
                    && !engine.subtitles_loading()
                    && engine
                        .last_sink_frame()
                        .is_some_and(|frame| (frame.rate - rate).abs() < 0.001)
            });
            for delay in [-0.8, 0., 0.8] {
                let position = engine.position();
                set_delay(&engine, delay);
                until(&engine, || {
                    engine.is_paused()
                        && engine.last_sink_frame().is_some_and(|frame| {
                            (frame.stream_time_ns as f64 / 1e9 - position).abs() < 0.05
                        })
                });
                assert!((engine.position() - position).abs() < 0.06);
                let counts = [1.4, 2.4, 3.4].map(|time| sample(&engine, &window, time));
                println!(
                    "SUBTITLE_DELAY source={} rate={rate} delay={delay} white_pixels={counts:?}",
                    source.display()
                );
                assert_eq!(engine.subtitle_delay(), delay);
                assert_eq!(engine.playback_speed(), rate);
                assert!(engine.is_paused());
                assert_eq!(engine.selected_subtitle(), selected);
                assert_eq!(engine.external_subtitle_uri(), uri);
                {
                    assert_eq!(
                        counts.map(|c| c > 10),
                        match delay {
                            d if d < 0. => [true, false, false],
                            d if d > 0. => [false, false, true],
                            _ => [false, true, false],
                        }
                    );
                }
            }
            if source == &external {
                // Check the reset itself. Seeking again could hide a cue
                // clipped against the previous subtitle segment.
                assert_eq!(sample(&engine, &window, 2.4), 0);
                set_delay(&engine, 0.);
                assert!(displayed_pixels(&engine, &window, 2.4) > 10);
            }
        }
        engine.select_subtitle(None).unwrap();
        until(&engine, || {
            engine.is_paused() && engine.last_sink_frame().is_some()
        });
        set_delay(&engine, 0.2);
        assert_eq!(sample(&engine, &window, 2.4), 0);
        assert_eq!(engine.selected_subtitle(), None);
        engine.select_subtitle(selected).unwrap();
        until(&engine, || {
            engine.is_paused() && engine.last_sink_frame().is_some()
        });
        if source == &external {
            set_delay(&engine, -0.8);
            engine.load_subtitle(&cue).unwrap();
            until(&engine, || {
                !engine.subtitles_loading()
                    && engine.is_paused()
                    && engine.last_sink_frame().is_some()
            });
            assert_eq!(engine.subtitle_delay(), -0.8);
            assert!(sample(&engine, &window, 1.4) > 10);
        }
        for invalid in [f64::NAN, f64::INFINITY, -60.001, 60.001] {
            let previous = engine.subtitle_delay();
            assert!(engine.set_subtitle_delay(invalid).is_err());
            assert_eq!(engine.subtitle_delay(), previous);
        }
        let capabilities = engine.capabilities();
        println!(
            "SUBTITLE_DELAY_DECODERS {:?}",
            capabilities.active_video_decoder_caps
        );
        if let Ok(expected) = std::env::var("JWM_VIDEO_EXPECT_DECODER") {
            assert!(
                capabilities
                    .active_video_decoders
                    .iter()
                    .any(|(name, _)| name == &expected)
            );
            if std::env::var_os("JWM_VIDEO_REQUIRE_GL").is_some() {
                let (types, non_gl) = engine.decoder_memory_witness();
                println!("ACTUAL_DECODER_MEMORY {types:?} non_gl={non_gl}");
                assert!(types.as_ref().is_some_and(|types| !types.is_empty()
                    && types.iter().all(|kind| kind.starts_with("GLMemory"))));
                assert_eq!(
                    non_gl, 0,
                    "all decoded buffers must remain GL memory across this source"
                );

                assert!(
                    capabilities
                        .active_video_decoder_caps
                        .iter()
                        .any(|(name, caps)| name == &expected && caps.contains("memory:GLMemory"))
                );
                assert!(
                    engine
                        .native_caps()
                        .unwrap()
                        .features(0)
                        .is_some_and(|features| features.contains("memory:GLMemory"))
                );
            }
        } else {
            assert!(
                capabilities
                    .active_video_decoders
                    .iter()
                    .all(|(_, class)| !class.contains("Hardware"))
            );
        }
        set_delay(&engine, 0.);
        engine.play().unwrap();
        until(&engine, || engine.is_playing());
        set_delay(&engine, 0.25);
        until(&engine, || engine.is_playing());
        assert_eq!(engine.playback_speed(), 2.);
    }
    engine.open(&external).unwrap();
    assert_eq!(engine.subtitle_delay(), 0.);
    engine.shutdown().unwrap();
    window.close();
    std::fs::remove_dir_all(root).unwrap();
}
