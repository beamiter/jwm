use gst::prelude::*;
use gstreamer as gst;
use gtk::{glib, prelude::*, subclass::prelude::*};
use jwm_video::Engine;
use std::{
    cell::{Cell, RefCell},
    process::Command,
    rc::Rc,
    time::{Duration, Instant},
};

mod imp {
    use super::*;
    #[derive(Default)]
    pub struct Probe {
        pub snapshots: Cell<u64>,
        pub times: RefCell<Vec<Instant>>,
    }
    #[glib::object_subclass]
    impl ObjectSubclass for Probe {
        const NAME: &'static str = "JwmVideoPresentationProbe";
        type Type = super::Probe;
        type ParentType = gtk::Box;
    }
    impl ObjectImpl for Probe {}
    impl WidgetImpl for Probe {
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            self.snapshots.set(self.snapshots.get() + 1);
            self.times.borrow_mut().push(Instant::now());
            self.parent_snapshot(snapshot);
        }
    }
    impl BoxImpl for Probe {}
}
glib::wrapper! {pub struct Probe(ObjectSubclass<imp::Probe>) @extends gtk::Box,gtk::Widget,@implements gtk::Buildable,gtk::ConstraintTarget,gtk::Orientable;}

struct OwnedDirectory(std::path::PathBuf);
impl Drop for OwnedDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn native_caption_pixels(
    engine: &Engine,
    window: &gtk::Window,
    directory: &std::path::Path,
) -> serde_json::Value {
    let pump = || {
        for _ in 0..8 {
            if !glib::MainContext::default().pending() {
                break;
            }
            glib::MainContext::default().iteration(false);
        }
    };
    engine.pause().unwrap();
    engine.seek(1.).unwrap();
    let deadline = Instant::now() + Duration::from_secs(6);
    while (!engine.is_paused() || (engine.position() - 1.).abs() > 0.1) && Instant::now() < deadline
    {
        pump();
        for event in engine.events() {
            event.unwrap();
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let capture = || {
        let paintable = engine.paintable().unwrap();
        let snapshot = gtk::Snapshot::new();
        paintable.snapshot(&snapshot, 384., 216.);
        let node = snapshot.to_node().unwrap();
        let texture = window
            .renderer()
            .unwrap()
            .render_texture(&node, Some(&gtk::graphene::Rect::new(0., 0., 384., 216.)));
        let mut pixels = vec![0; 384 * 216 * 4];
        texture.download(&mut pixels, 384 * 4);
        pixels
    };
    let plain = capture();
    let path = directory.join("native-caption.srt");
    std::fs::write(
        &path,
        b"1\n00:00:00,000 --> 00:00:06,000\nNative GPU subtitle\n\n",
    )
    .unwrap();
    engine.load_subtitle(&path).unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut white_pixels = 0;
    let require_gl = std::env::var_os("JWM_VIDEO_REQUIRE_GL").is_some();
    let mut decoder_caps_history = Vec::new();
    while Instant::now() < deadline {
        pump();
        for event in engine.events() {
            event.expect("native subtitle pipeline must stay valid");
        }
        if !engine.subtitles_loading() && engine.is_paused() && (engine.position() - 1.).abs() < 0.1
        {
            let captioned = capture();
            white_pixels = captioned
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|pixel| pixel[..3].iter().all(|channel| *channel > 120))
                .count();
            let decoder_caps = engine.capabilities().active_video_decoder_caps;
            if decoder_caps_history.last() != Some(&decoder_caps) {
                println!("NATIVE_SUBTITLE_DECODER_CAPS={decoder_caps:?}");
                decoder_caps_history.push(decoder_caps.clone());
            }
            let decoder_ready = !require_gl
                || decoder_caps
                    .iter()
                    .any(|(_, caps)| caps.contains("memory:GLMemory"));
            if captioned != plain && white_pixels > 10 && decoder_ready {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let caps = engine.native_caps().unwrap();
    println!("NATIVE_SUBTITLE_CAPS={caps} WHITE_PIXELS={white_pixels}");
    assert!(
        white_pixels > 10,
        "native subtitle overlay must produce actual caption glyph pixels"
    );
    assert!(
        caps.features(0)
            .is_some_and(|features| features.contains("meta:GstVideoOverlayComposition")),
        "subtitle metadata must remain available to GTK"
    );
    if std::env::var_os("JWM_VIDEO_REQUIRE_GL").is_some() {
        let (memory, non_gl) = engine.decoder_memory_witness();
        assert!(memory.is_some_and(
            |types| !types.is_empty() && types.iter().all(|kind| kind.starts_with("GLMemory"))
        ));
        assert_eq!(non_gl, 0, "every decoded buffer must stay GPU-resident");

        assert!(
            caps.features(0)
                .is_some_and(|features| features.contains("memory:GLMemory")),
            "subtitle composition must preserve GLMemory"
        );
        assert!(
            engine
                .capabilities()
                .active_video_decoder_caps
                .iter()
                .any(|(_, caps)| caps.contains("memory:GLMemory")),
            "captioned decoder output must preserve GLMemory; observed {decoder_caps_history:?}"
        );
    }
    serde_json::json!({"verified":true,"white_pixels":white_pixels,"sink_caps":caps.to_string(),"decoder_caps":engine.capabilities().active_video_decoder_caps})
}

fn rss() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|line| {
            line.strip_prefix("VmRSS:")
                .and_then(|value| value.split_whitespace().next())
                .and_then(|value| value.parse::<u64>().ok())
        })
        .unwrap()
        * 1024
}
fn cpu() -> f64 {
    let mut value = std::mem::MaybeUninit::<libc::timespec>::uninit();
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, value.as_mut_ptr()) },
        0
    );
    let value = unsafe { value.assume_init() };
    value.tv_sec as f64 + value.tv_nsec as f64 / 1e9
}

#[test]
#[ignore = "owned 4K60 native presentation measurement; requires explicit JWM_VIDEO_EXPECT_DECODER and private display"]
fn native_4k60_presentation_has_bounded_qos_and_real_pixels() {
    let expected =
        std::env::var("JWM_VIDEO_EXPECT_DECODER").expect("explicit decoder factory required");
    gtk::init().unwrap();
    gst::init().unwrap();
    gst::ElementFactory::find(&expected)
        .expect("decoder factory absent")
        .set_rank(gst::Rank::PRIMARY + 1000);
    let directory = std::env::temp_dir().join(format!("jwm-video-4k60-{}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let _owned_directory = OwnedDirectory(directory.clone());
    let path = directory.join("owned-4k60.mp4");
    assert!(
        Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=red:size=3840x2160:rate=60",
                "-vf",
                "scale=in_color_matrix=bt601:out_color_matrix=bt709",
                "-colorspace",
                "bt709",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
                "-t",
                "6",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "60",
                "-pix_fmt",
                "yuv420p"
            ])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let constructing = Instant::now();
    let engine = Engine::new_native(true).unwrap();
    let construction_seconds = constructing.elapsed().as_secs_f64();
    if std::env::var("JWM_VIDEO_PRESENTATION").as_deref() == Ok("system") {
        engine.use_system_memory_presentation().unwrap();
    }
    let paintable = engine
        .paintable()
        .expect("native paintable must initialize");
    let changes = Rc::new(Cell::new(0u64));
    let changed = changes.clone();
    paintable.connect_invalidate_contents(move |_| changed.set(changed.get() + 1));
    let picture = gtk::Picture::for_paintable(&paintable);
    let mut observed_paintable = paintable;
    picture.set_hexpand(true);
    picture.set_vexpand(true);
    let probe: Probe = glib::Object::new();
    probe.append(&picture);
    let window = gtk::Window::builder()
        .title("Owned 4K60 presentation gate")
        .default_width(3840)
        .default_height(2160)
        .child(&probe)
        .build();
    window.present();
    let started = Instant::now();
    let cpu_start = cpu();
    let initial_rss = rss();
    let mut peak_rss = initial_rss;
    let mut diagnostics = Vec::new();
    let mut eos = false;
    let mut first_frame_seconds = None;
    let mut last_sample = Instant::now();
    let thumbnailer = std::env::var_os("JWM_VIDEO_THUMBNAIL_PROBE").map(|_| {
        jwm_video::thumbnail::Thumbnailer::with_executable(env!("CARGO_BIN_EXE_jwm-video").into())
            .unwrap()
    });
    let mut thumbnail_requested = false;
    let mut thumbnail_probe = None;
    engine.open(&path).unwrap();
    while !eos && started.elapsed() < Duration::from_secs(25) {
        for _ in 0..8 {
            if !glib::MainContext::default().pending() {
                break;
            }
            glib::MainContext::default().iteration(false);
        }
        if first_frame_seconds.is_none() && engine.decoded_frames() > 0 {
            first_frame_seconds = Some(started.elapsed().as_secs_f64());
        }
        for event in engine.events() {
            match event {
                Ok(()) => eos = true,
                Err(error) => diagnostics.push(error),
            }
        }
        if let Some(current) = engine.paintable()
            && observed_paintable != current
        {
            let changed = changes.clone();
            current.connect_invalidate_contents(move |_| changed.set(changed.get() + 1));
            picture.set_paintable(Some(&current));
            observed_paintable = current;
        }
        if let Some(worker) = &thumbnailer {
            if !thumbnail_requested && engine.decoded_frames() >= 60 {
                worker.request(&engine, 3.).unwrap();
                thumbnail_requested = true;
            }
            if let Some(frame) = worker.poll(&engine) {
                let frame = frame.unwrap();
                let index = (45 * 160 + 80) * 4;
                assert!(
                    frame.rgba[index] > 240
                        && frame.rgba[index + 1] < 10
                        && frame.rgba[index + 2] < 10
                );
                assert!((frame.actual_seconds - 3.).abs() < 0.04);
                thumbnail_probe = Some(
                    serde_json::json!({"requested":3,"actual":frame.actual_seconds,"rgb":&frame.rgba[index..index+3]}),
                );
            }
        }
        if last_sample.elapsed() > Duration::from_millis(100) {
            peak_rss = peak_rss.max(rss());
            last_sample = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    if thumbnailer.is_some() {
        assert!(
            thumbnail_probe.is_some(),
            "independent 4K thumbnail must arrive during playback"
        );
    }
    let wall = started.elapsed().as_secs_f64();
    let cpu_seconds = cpu() - cpu_start;
    let capabilities = engine.capabilities();
    let policy = engine
        .presentation_policy()
        .expect("native QoS policy required");
    let qos = engine
        .presentation_qos()
        .expect("actual sink stats required");
    let current = engine.paintable().unwrap();
    let snapshot = gtk::Snapshot::new();
    current.snapshot(&snapshot, 3840., 2160.);
    let node = snapshot
        .to_node()
        .expect("paintable must produce actual GTK render node");
    let texture = window
        .renderer()
        .unwrap()
        .render_texture(&node, Some(&gtk::graphene::Rect::new(0., 0., 3840., 2160.)));
    let mut pixels = vec![0u8; 3840 * 2160 * 4];
    texture.download(&mut pixels, 3840 * 4);
    let center = (1080 * 3840 + 1920) * 4;
    let pixel = u32::from_ne_bytes(pixels[center..center + 4].try_into().unwrap());
    let mut intervals: Vec<f64> = probe
        .imp()
        .times
        .borrow()
        .windows(2)
        .map(|times| times[1].duration_since(times[0]).as_secs_f64() * 1000.)
        .collect();
    intervals.sort_by(f64::total_cmp);
    let p95 = intervals
        .get((intervals.len() * 95).div_ceil(100).saturating_sub(1))
        .copied();
    let decoder_memory = engine.decoder_memory_witness();
    let mut report = serde_json::json!({"timeline_thumbnail":thumbnail_probe,"decoder_allocator_types":decoder_memory.0,"non_gl_decoder_buffers":decoder_memory.1,"fixture":{"width":3840,"height":2160,"fps":60,"frames":360,"seconds":6},
        "expected_decoder":expected,"active_decoders":capabilities.active_video_decoders,"decoder_caps":capabilities.active_video_decoder_caps,
        "sink_caps":engine.native_caps().map(|caps|caps.to_string()),"presentation":engine.presentation_description(),
        "wall_seconds":wall,"engine_construction_seconds":construction_seconds,"first_frame_seconds":first_frame_seconds,"process_cpu_seconds":cpu_seconds,"initial_rss_bytes":initial_rss,"peak_rss_bytes":peak_rss,
        "sink_rendered":qos.0,"sink_dropped":qos.1,"buffers_received":engine.decoded_frames(),"gtk_paintable_updates":changes.get(),
        "gtk_snapshots":probe.imp().snapshots.get(),"window_width":window.width(),"window_height":window.height(),"snapshot_interval_p95_ms":p95,"center_argb":format!("{pixel:08x}"),
        "eos":eos,"diagnostics":diagnostics,"physical_refresh_verified":false,"qos_enabled":policy.0,"max_lateness_ns":policy.1,"presentation_verification_readbacks":1,
        "pipeline_60fps_target_met":qos.0>=360&&qos.1==0&&changes.get()>=360&&probe.imp().snapshots.get()>=360});
    println!(
        "PRESENTATION_REPORT {}",
        serde_json::to_string_pretty(&report).unwrap()
    );
    if let Some(output) = std::env::var_os("JWM_VIDEO_PRESENTATION_REPORT") {
        std::fs::write(output, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    }
    assert!(eos, "pipeline did not complete; see report");
    assert!(
        policy.0 && policy.1 >= 0 && policy.1 <= 20_000_000,
        "native sink must use bounded QoS lateness"
    );
    if std::env::var_os("JWM_VIDEO_REQUIRE_FALLBACK").is_some() {
        assert!(
            diagnostics
                .iter()
                .any(|error| error.contains("retrying system memory")),
            "injected GL error must trigger explicit fallback"
        );
        assert!(
            !engine
                .native_caps()
                .unwrap()
                .features(0)
                .is_some_and(|features| features.contains("memory:GLMemory")),
            "fallback must negotiate system memory"
        );
    }
    if std::env::var_os("JWM_VIDEO_REQUIRE_GL").is_some() {
        let (memory, non_gl) = engine.decoder_memory_witness();
        assert!(memory.is_some_and(
            |types| !types.is_empty() && types.iter().all(|kind| kind.starts_with("GLMemory"))
        ));
        assert_eq!(non_gl, 0, "every decoded buffer must stay GPU-resident");

        assert!(
            capabilities
                .active_video_decoder_caps
                .iter()
                .any(|(_, caps)| caps.contains("memory:GLMemory")),
            "hardware decoder output must remain GLMemory"
        );
        assert!(
            engine
                .native_caps()
                .unwrap()
                .features(0)
                .is_some_and(|features| features.contains("memory:GLMemory")),
            "native sink must retain GLMemory"
        );
    }
    if std::env::var_os("JWM_VIDEO_REQUIRE_60FPS").is_some() {
        assert!(
            qos.0 >= 360
                && qos.1 == 0
                && changes.get() >= 360
                && probe.imp().snapshots.get() >= 360,
            "owned 60fps frame-delivery target was not met; see report"
        );
    }

    assert!(
        capabilities
            .active_video_decoders
            .iter()
            .any(|(name, _)| name == &expected),
        "expected decoder must actually be negotiated"
    );
    let caps = engine.native_caps().unwrap();
    let structure = caps.structure(0).unwrap();
    assert_eq!(structure.get::<i32>("width").unwrap(), 3840);
    assert_eq!(structure.get::<i32>("height").unwrap(), 2160);
    assert!(
        qos.0 > 0 && changes.get() > 0 && probe.imp().snapshots.get() > 0,
        "GTK must receive and render frames"
    );
    assert!(
        peak_rss < 2 * 1024 * 1024 * 1024,
        "presentation RSS exceeds the explicit 2GiB test bound"
    );
    assert!(
        pixel >> 24 == 255
            && (pixel >> 16) & 255 > 240
            && (pixel >> 8) & 255 < 16
            && pixel & 255 < 16,
        "actual GTK output must contain decoded red pixels"
    );
    report["native_subtitles"] = native_caption_pixels(&engine, &window, &directory);
    if let Some(output) = std::env::var_os("JWM_VIDEO_PRESENTATION_REPORT") {
        std::fs::write(output, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    }
    window.close();
    drop(engine);
    std::fs::remove_dir_all(directory).unwrap();
}
