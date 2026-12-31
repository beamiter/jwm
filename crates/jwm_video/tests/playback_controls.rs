use gst::prelude::*;
use gstreamer as gst;
use gtk::prelude::*;
use jwm_video::Engine;
use std::{
    cell::Cell,
    io::Write,
    process::{Command, Stdio},
    rc::Rc,
    time::{Duration, Instant},
};

fn pump(engine: &Engine) {
    for _ in 0..8 {
        if !gtk::glib::MainContext::default().pending() {
            break;
        }
        gtk::glib::MainContext::default().iteration(false);
    }
    for event in engine.events() {
        if let Err(error) = event {
            assert!(
                error.contains("retrying system memory"),
                "controlled playback error: {error}"
            );
            eprintln!("RECOVERED_PRESENTATION {error}");
        }
    }
}
fn wait(engine: &Engine, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        pump(engine);
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!(
        "controlled playback timeout; position={} rate={} repeats={:?} sink={:?} presentation={}",
        engine.position(),
        engine.playback_speed(),
        engine.repeat_markers(),
        engine.last_sink_frame(),
        engine.presentation_description()
    );
}
fn marker(engine: &Engine, window: &gtk::Window) -> Option<u32> {
    let paintable = engine.paintable()?;
    if paintable.intrinsic_width() != 320 {
        return None;
    }
    let snapshot = gtk::Snapshot::new();
    paintable.snapshot(&snapshot, 320., 180.);
    let texture = window.renderer()?.render_texture(
        &snapshot.to_node()?,
        Some(&gtk::graphene::Rect::new(0., 0., 320., 180.)),
    );
    texture_marker(&texture)
}
fn texture_marker(texture: &gtk::gdk::Texture) -> Option<u32> {
    let mut pixels = vec![0u8; 320 * 180 * 4];
    texture.download(&mut pixels, 320 * 4);
    let mut frame = 0;
    for bit in 0..8 {
        let pixel = &pixels[(45 * 320 + 20 + bit * 40) * 4..][..3];
        if pixel.iter().all(|channel| *channel > 200) {
            frame |= 1 << bit;
        } else if !pixel.iter().all(|channel| *channel < 40) {
            return None;
        }
    }
    Some(frame)
}
fn seek_measurement(
    engine: &Engine,
    window: &gtk::Window,
    paints: &Cell<u64>,
    frame: u32,
) -> serde_json::Value {
    let before = paints.get();
    let started = Instant::now();
    let target = frame as f64 / 20.;
    engine.seek(target).unwrap();
    let mut sink_ms = None;
    let mut rendered_ms = None;
    let mut observed = None;
    wait(engine, || {
        let Some(sample) = engine.last_sink_frame() else {
            return false;
        };
        if sample.stream_time_ns.abs_diff((frame as u64) * 50_000_000) > 1 {
            return false;
        }
        if sink_ms.is_none() {
            sink_ms = Some(started.elapsed().as_secs_f64() * 1000.);
        }
        if paints.get() > before && marker(engine, window) == Some(frame) {
            rendered_ms = Some(started.elapsed().as_secs_f64() * 1000.);
            observed = Some(sample);
            true
        } else {
            false
        }
    });
    let sample = observed.unwrap();
    assert_eq!(sample.rate, engine.playback_speed());
    serde_json::json!({"target_frame":frame,"rendered_frame":frame,"requested_seconds":target,
        "sink_pts_ns":sample.pts_ns,"sink_stream_time_ns":sample.stream_time_ns,"rate":sample.rate,
        "command_to_observed_matching_sink_sample_ms":sink_ms.unwrap(),"command_to_verified_gsk_pixels_ms":rendered_ms.unwrap(),
        "frame_clock_paints_after_command":paints.get()-before,"physical_presentation_verified":false})
}
struct Owned(std::path::PathBuf);
impl Drop for Owned {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "owned native speed/AB/rendered-frame seek gate with private display"]
fn native_speed_ab_and_exact_rendered_frame_seek() {
    gtk::init().unwrap();
    gst::init().unwrap();
    let decoder = std::env::var("JWM_VIDEO_EXPECT_DECODER")
        .expect("exact expected hardware decoder required");
    gst::ElementFactory::find(&decoder)
        .unwrap()
        .set_rank(gst::Rank::PRIMARY + 1000);
    let root = std::env::temp_dir().join(format!("jwm-video-controls-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let _owned = Owned(root.clone());
    let path = root.join("frame-index.mp4");
    let mut generator = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgb24",
            "-video_size",
            "320x180",
            "-framerate",
            "20",
            "-i",
            "pipe:0",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "6",
            "-c:v",
            "libx264",
            "-profile:v",
            "high",
            "-crf",
            "12",
            "-g",
            "20",
            "-bf",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
        ])
        .arg(&path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let input = generator.stdin.as_mut().unwrap();
        for index in 0..120u32 {
            let mut frame = vec![0u8; 320 * 180 * 3];
            for y in 0..90 {
                for x in 0..320 {
                    let on = index & (1 << (x / 40)) != 0;
                    let pixel = (y * 320 + x) * 3;
                    frame[pixel..pixel + 3].fill(if on { 255 } else { 0 });
                }
            }
            input.write_all(&frame).unwrap();
        }
    }
    drop(generator.stdin.take());
    assert!(generator.wait().unwrap().success());
    let window = gtk::Window::builder()
        .title("Owned indexed-frame playback controls gate")
        .default_width(320)
        .default_height(180)
        .build();
    // Use the renderer GTK actually chose for this surface, as in the app.
    // An explicit device gate must still exercise the requested path.
    gtk::prelude::WidgetExt::realize(&window);
    let presentation = std::env::var_os("JWM_VIDEO_PRESENTATION");
    let engine = if presentation.is_some() || std::env::var_os("JWM_VIDEO_REQUIRE_GL").is_some() {
        Engine::new_native(true)
    } else {
        Engine::new_native_for_renderer(true, window.renderer().as_ref())
    }
    .unwrap();
    if presentation.as_deref() == Some("system".as_ref()) {
        engine.use_system_memory_presentation().unwrap();
    }
    let picture = gtk::Picture::for_paintable(&engine.paintable().unwrap());
    window.set_child(Some(&picture));
    {
        let engine = engine.clone();
        picture.add_tick_callback(move |picture, _| {
            if let Some(current) = engine.paintable()
                && picture.paintable().as_ref() != Some(&current)
            {
                picture.set_paintable(Some(&current));
            }
            gtk::glib::ControlFlow::Continue
        });
    }
    window.present();
    let paints = Rc::new(Cell::new(0));
    let counted = paints.clone();
    window
        .frame_clock()
        .unwrap()
        .connect_after_paint(move |_| counted.set(counted.get() + 1));
    engine.open(&path).unwrap();
    engine.pause().unwrap();
    assert!(
        engine.open(&root.join("missing.mp4")).is_err(),
        "failed open must preserve pending pause"
    );
    engine.set_playback_speed(1.25).unwrap();
    wait(&engine, || {
        engine.decoded_frames() >= 1
            && engine
                .last_sink_frame()
                .is_some_and(|frame| frame.rate == 1.25)
    });
    assert!(
        engine.is_paused(),
        "pause during initial rate setup must survive preroll"
    );
    let paused_position = engine.position();
    let pause_check = Instant::now();
    while pause_check.elapsed() < Duration::from_millis(100) {
        pump(&engine);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        (engine.position() - paused_position).abs() < 0.02,
        "initial pause must stop the real media clock"
    );
    engine.set_playback_speed(1.).unwrap();
    wait(&engine, || {
        engine
            .last_sink_frame()
            .is_some_and(|frame| frame.rate == 1.)
    });
    let mut measurements = Vec::new();
    for frame in [7, 31, 68, 42, 99, 13] {
        measurements.push(seek_measurement(&engine, &window, &paints, frame));
    }
    let mut stepped = Vec::new();
    for frame in [14, 15, 16] {
        engine.step_frame().unwrap();
        wait(&engine, || {
            !engine.step_in_progress()
                && engine.is_paused()
                && marker(&engine, &window) == Some(frame)
        });
        stepped.push(frame);
    }
    assert_eq!(engine.playback_speed(), 1.);
    let capture = jwm_video::screenshot::Screenshot::capture(
        &picture.paintable().unwrap(),
        &window.renderer().unwrap(),
    )
    .unwrap();
    assert_eq!(texture_marker(capture.texture()), Some(16));
    let cancelled_path = root.join("cancelled.png");
    {
        let cancelled = capture.clone();
        drop(cancelled);
    }
    assert!(
        !cancelled_path.exists(),
        "cancelling capture must not publish any file"
    );
    let screenshot = root.join("frame16.png");
    let writer = capture.clone();
    let destination = screenshot.clone();
    let (written, completion) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = written.send(writer.save_new(&destination));
    });
    let mut result = None;
    wait(&engine, || match completion.try_recv() {
        Ok(outcome) => {
            result = Some(outcome);
            true
        }
        Err(std::sync::mpsc::TryRecvError::Empty) => false,
        Err(error) => panic!("screenshot writer disconnected: {error}"),
    });
    result.unwrap().unwrap();
    let saved = gtk::gdk::Texture::from_file(&gtk::gio::File::for_path(&screenshot)).unwrap();
    assert_eq!((saved.width(), saved.height()), (320, 180));
    assert_eq!(texture_marker(&saved), Some(16));
    assert!(
        capture.save_new(&screenshot).is_err(),
        "existing screenshot must never be replaced"
    );
    let target = root.join("existing.txt");
    std::fs::write(&target, b"keep original").unwrap();
    let link = root.join("screenshot-link.png");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(capture.save_new(&link).is_err());
    assert_eq!(std::fs::read(&target).unwrap(), b"keep original");
    for invalid in [0., -1., f64::NAN, f64::INFINITY, 4.1] {
        assert!(engine.set_playback_speed(invalid).is_err());
    }
    for (rate, frame) in [(0.25, 55), (4., 105)] {
        engine.set_playback_speed(rate).unwrap();
        wait(&engine, || {
            engine
                .last_sink_frame()
                .is_some_and(|sample| sample.rate == rate)
        });
        measurements.push(seek_measurement(&engine, &window, &paints, frame));
    }
    engine.set_playback_speed(2.).unwrap();
    wait(&engine, || {
        engine
            .last_sink_frame()
            .is_some_and(|frame| frame.rate == 2.)
    });
    measurements.push(seek_measurement(&engine, &window, &paints, 25));
    for frame in [26, 27] {
        engine.step_frame().unwrap();
        wait(&engine, || {
            !engine.step_in_progress()
                && engine.is_paused()
                && marker(&engine, &window) == Some(frame)
        });
        stepped.push(frame);
    }
    assert_eq!(engine.playback_speed(), 2.);
    engine.step_frame().unwrap();
    engine.play().unwrap();
    wait(&engine, || {
        engine.is_playing()
            && !engine.step_in_progress()
            && marker(&engine, &window).is_some_and(|frame| frame >= 29)
    });
    engine.pause().unwrap();
    wait(&engine, || engine.is_paused());
    assert_eq!(
        texture_marker(capture.texture()),
        Some(16),
        "frozen capture must retain its selected frame after later steps"
    );
    let frozen = root.join("frozen-frame16.png");
    capture.save_new(&frozen).unwrap();
    assert_eq!(
        texture_marker(&gtk::gdk::Texture::from_file(&gtk::gio::File::for_path(&frozen)).unwrap()),
        Some(16)
    );

    engine.play().unwrap();
    wait(&engine, || engine.is_playing());
    let start = engine.position();
    let clock = Instant::now();
    while clock.elapsed() < Duration::from_millis(350) {
        pump(&engine);
        std::thread::sleep(Duration::from_millis(2));
    }
    let media_advance = engine.position() - start;
    let wall_advance = clock.elapsed().as_secs_f64();
    assert!(
        (media_advance / wall_advance - 2.).abs() < 0.2,
        "2× playback must advance the real media clock at twice wall time"
    );
    engine.pause().unwrap();
    wait(&engine, || engine.is_paused());
    engine.set_ab_repeat(1., 2.).unwrap();
    engine.play().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut wraps = 0;
    let mut previous = None;
    let mut frames = Vec::new();
    let mut last_paint = paints.get();
    while wraps < 3 && Instant::now() < deadline {
        pump(&engine);
        if paints.get() != last_paint {
            last_paint = paints.get();
            if let Some(frame) = marker(&engine, &window) {
                if !(20..40).contains(&frame) {
                    if frames.is_empty() {
                        continue;
                    }
                    panic!("A–B rendering escaped: frame {frame}");
                }
                if previous.is_some_and(|old| old > frame + 3) {
                    wraps += 1;
                }
                previous = Some(frame);
                frames.push(frame);
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(wraps >= 3, "A–B must visibly wrap at least three times");
    engine.pause().unwrap();
    wait(&engine, || engine.is_paused());
    measurements.push(seek_measurement(&engine, &window, &paints, 30));
    let repeat_before_step = engine.repeat_markers();
    engine.step_frame().unwrap();
    wait(&engine, || {
        !engine.step_in_progress() && engine.is_paused() && marker(&engine, &window) == Some(31)
    });
    stepped.push(31);
    assert_eq!(engine.repeat_markers(), repeat_before_step);
    assert_eq!(engine.playback_speed(), 2.);

    engine.play().unwrap();
    let resumed = Instant::now();
    let mut seen_resume = false;
    while resumed.elapsed() < Duration::from_millis(100) {
        pump(&engine);
        if let Some(frame) = marker(&engine, &window) {
            assert!(
                frame >= 31,
                "pause/resume must not restart A before the current segment finishes"
            );
            seen_resume = true;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(seen_resume);
    engine.pause().unwrap();
    wait(&engine, || engine.is_paused());
    engine.clear_ab_repeat().unwrap();
    assert_eq!(engine.repeat_markers(), (None, None));
    measurements.push(seek_measurement(&engine, &window, &paints, 75));
    engine.set_ab_repeat(1., 2.).unwrap();
    measurements.push(seek_measurement(&engine, &window, &paints, 90));
    assert_eq!(
        engine.repeat_markers(),
        (None, None),
        "explicit out-of-range seek clears A–B"
    );
    engine.stop().unwrap();
    engine.play().unwrap();
    wait(&engine, || {
        engine.is_playing()
            && engine
                .last_sink_frame()
                .is_some_and(|frame| frame.rate == 2.)
    });
    assert!(engine.position() < 1.);
    let capabilities = engine.capabilities();
    assert!(
        capabilities
            .active_video_decoders
            .iter()
            .any(|(name, _)| name == &decoder)
    );
    if std::env::var_os("JWM_VIDEO_REQUIRE_GL").is_some() {
        assert!(
            engine
                .native_caps()
                .unwrap()
                .features(0)
                .is_some_and(|features| features.contains("memory:GLMemory"))
        );
        assert!(
            capabilities
                .active_video_decoder_caps
                .iter()
                .any(|(_, caps)| caps.contains("memory:GLMemory"))
        );
    }
    let mut latencies: Vec<f64> = measurements
        .iter()
        .map(|measurement| {
            measurement["command_to_verified_gsk_pixels_ms"]
                .as_f64()
                .unwrap()
        })
        .collect();
    latencies.sort_by(f64::total_cmp);
    let quantile =
        |percent: usize| latencies[(latencies.len() * percent).div_ceil(100).saturating_sub(1)];
    let report = serde_json::json!({"fixture":{"width":320,"height":180,"fps":20,"frames":120,"audio":"AAC440Hz,fake output"},
        "decoder":engine.capabilities().active_video_decoders,"sink_caps":engine.native_caps().map(|caps|caps.to_string()),
        "stepped_frames":stepped,"screenshot_verified_frame":16,"screenshot_no_clobber":true,"screenshot_cancel":true,"measurements":measurements,"verified_seek_ms":{"samples":latencies.len(),"p50":quantile(50),"p95":quantile(95),"max":latencies.last()},"speed_ratio":media_advance/wall_advance,"ab_visible_wraps":wraps,"ab_rendered_frames":frames,
        "physical_refresh_verified":false,"measurement_endpoint":"GSK texture readback after frame-clock paint; includes verification overhead"});
    println!(
        "PLAYBACK_CONTROL_REPORT {}",
        serde_json::to_string_pretty(&report).unwrap()
    );
    if let Some(output) = std::env::var_os("JWM_VIDEO_CONTROL_REPORT") {
        std::fs::write(output, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    }
    window.close();
    drop(engine);
}
