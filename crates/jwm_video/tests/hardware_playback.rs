use gst::prelude::*;
use gstreamer as gst;
use gtk::prelude::*;
use jwm_video::Engine;
use std::process::Command;
use std::time::{Duration, Instant};

fn until(engine: &Engine, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        while gtk::glib::MainContext::default().pending() {
            gtk::glib::MainContext::default().iteration(false);
        }
        for event in engine.events() {
            event.expect("hardware pipeline error");
        }
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "hardware pipeline timeout; observed {:?}",
        engine.capabilities()
    );
}

/// Explicit opt-in. This test intentionally fails if the requested hardware
/// decoder is absent, cannot initialize, or silently falls back to software.
#[test]
#[ignore = "requires explicit JWM_VIDEO_EXPECT_DECODER, GPU driver, X11/Wayland and ffmpeg"]
fn expected_hardware_decoder_renders_with_reported_timeline_capability() {
    let expected = std::env::var("JWM_VIDEO_EXPECT_DECODER")
        .expect("set JWM_VIDEO_EXPECT_DECODER to an exact hardware factory, e.g. nvh264dec");
    gtk::init().unwrap();
    gst::init().unwrap();
    let factory =
        gst::ElementFactory::find(&expected).expect("expected decoder must be registered");
    assert!(
        factory.klass().split('/').any(|part| part == "Hardware"),
        "expected factory must declare Hardware class"
    );
    // Rank changes are confined to this test process. Production remains in
    // automatic selection mode unless its normal software action is chosen.
    factory.set_rank(gst::Rank::PRIMARY + 1000);
    let directory = std::env::temp_dir().join(format!("jwm-video-hardware-{}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("owned-red.mp4");
    let generated = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=red:size=320x180:rate=20",
            "-t",
            "3",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&path)
        .status()
        .unwrap();
    assert!(generated.success());
    let engine = Engine::new(true).unwrap();
    engine.set_software_decoding(false).unwrap();
    let picture = gtk::Picture::new();
    let window = gtk::Window::builder()
        .title("Owned hardware decoder gate")
        .default_width(320)
        .default_height(180)
        .child(&picture)
        .build();
    window.present();
    engine.open(&path).unwrap();
    until(&engine, || engine.decoded_frames() >= 3);
    engine.pause().unwrap();
    until(&engine, || engine.is_paused());
    let report = engine.capabilities();
    println!("EXPECTED_FACTORY={expected}\nOBSERVED_CAPABILITIES={report:?}");
    assert!(!report.software_only);
    assert_eq!(
        report.active_video_decoders.len(),
        1,
        "one negotiated video decoder must be active"
    );
    assert_eq!(
        report.active_video_decoders[0].0, expected,
        "software fallback does not satisfy the hardware gate"
    );
    assert!(
        report
            .active_video_decoder_caps
            .iter()
            .any(|(name, caps)| name == &expected && caps.contains("video/x-raw"))
    );
    let caps = report
        .negotiated_video_caps
        .expect("appsink output must be negotiated");
    assert!(
        caps.contains("RGBA") && caps.contains("320") && caps.contains("180"),
        "unexpected output caps {caps}"
    );
    let texture = engine
        .texture()
        .expect("hardware decoder must deliver actual display pixels");
    assert_eq!((texture.width(), texture.height()), (320, 180));
    let mut pixels = vec![0; 320 * 180 * 4];
    texture.download(&mut pixels, 320 * 4);
    let pixel = u32::from_ne_bytes(
        pixels[(90 * 320 + 160) * 4..(90 * 320 + 160) * 4 + 4]
            .try_into()
            .unwrap(),
    );
    assert!(
        pixel >> 24 == 255
            && (pixel >> 16) & 255 > 240
            && (pixel >> 8) & 255 < 16
            && pixel & 255 < 16,
        "decoded center pixel must be opaque red, got {pixel:08x}"
    );
    picture.set_paintable(Some(&texture));
    let timeline = engine.timeline_capability();
    match &timeline {
        Ok(()) => {
            let frames = engine.decoded_frames();
            engine.seek(1.5).unwrap();
            until(&engine, || {
                engine.decoded_frames() > frames
                    && engine.is_paused()
                    && (engine.position() - 1.5).abs() < 0.1
            });
            assert_eq!(engine.capabilities().active_video_decoders[0].0, expected);
            assert!(engine.texture().is_some());
        }
        Err(reason) => {
            assert!(
                engine.step_frame().is_err(),
                "unsupported legacy stepping must be rejected before the decoder is touched"
            );
            println!("TIMELINE_UNSUPPORTED={reason}");
        }
    }
    engine.play().unwrap();
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut eos = false;
    while !eos && Instant::now() < deadline {
        for event in engine.events() {
            event.expect("hardware EOS pipeline error");
            eos = true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(eos, "hardware decoder must reach end of the owned clip");
    println!(
        "PASS hardware factory {expected}, decoded RGBA center={pixel:08x}, frames={}, timeline={timeline:?}, EOS=true; presentation retains mapped system-memory RGBA",
        engine.decoded_frames()
    );
    window.close();
    drop(engine);
    std::fs::remove_dir_all(directory).unwrap();
}
