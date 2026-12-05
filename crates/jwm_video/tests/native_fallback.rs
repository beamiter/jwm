use gtk::{glib, prelude::*};
use jwm_video::Engine;
use std::{
    os::unix::fs::DirBuilderExt,
    process::Command,
    time::{Duration, Instant},
};
#[test]
#[ignore = "owned GTK display with GST_GL_PLATFORM=invalid to exercise error recovery"]
fn failed_gl_setup_recovers_to_real_host_pixels() {
    // A dummy window can still support a surfaceless EGL context. Reject the
    // GStreamer context platform after GTK has set up its own GL context.
    assert_eq!(std::env::var("GST_GL_PLATFORM").as_deref(), Ok("invalid"));
    gtk::init().unwrap();
    let root = std::env::temp_dir().join(format!("jwm-native-fallback-{}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .unwrap();
    let path = root.join("green.mp4");
    assert!(
        Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=lime:size=160x90:rate=30",
                "-t",
                "2",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p"
            ])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let engine = Engine::new_native(true).unwrap();
    let paintable = engine.paintable().unwrap();
    assert!(
        paintable
            .property::<Option<gtk::gdk::GLContext>>("gl-context")
            .is_some(),
        "the fallback test requires a realized GTK GL context"
    );
    let picture = gtk::Picture::for_paintable(&paintable);
    let window = gtk::Window::builder().child(&picture).build();
    window.present();
    engine.open(&path).unwrap();
    let began = Instant::now();
    let mut errors = Vec::new();
    let mut pixel = None;
    while began.elapsed() < Duration::from_secs(10) {
        for _ in 0..16 {
            if !glib::MainContext::default().pending() {
                break;
            }
            glib::MainContext::default().iteration(false);
        }
        for event in engine.events() {
            if let Err(error) = event {
                errors.push(error);
            }
        }
        if engine.decoded_frames() > 0 && engine.is_playing() {
            let paintable = engine.paintable().unwrap();
            picture.set_paintable(Some(&paintable));
            let snapshot = gtk::Snapshot::new();
            paintable.snapshot(&snapshot, 160., 90.);
            if let Some(node) = snapshot.to_node() {
                let texture = window.renderer().unwrap().render_texture(&node, None);
                let stride = texture.width() as usize * 4;
                let mut rgba = vec![0; stride * texture.height() as usize];
                texture.download(&mut rgba, stride);
                let index =
                    (texture.height() as usize / 2) * stride + (texture.width() as usize / 2) * 4;
                let rgb = [rgba[index + 2], rgba[index + 1], rgba[index]];
                if rgb[1] > 220 && rgb[0] < 20 && rgb[2] < 20 {
                    pixel = Some(rgb);
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(pixel.is_some(), "no recovered green pixels: {errors:?}");
    assert!(
        errors
            .iter()
            .any(|error| error.contains("retrying system memory")),
        "GL error recovery must be explicit: {errors:?}"
    );
    let caps = engine.native_caps().unwrap();
    assert!(
        caps.features(0)
            .is_some_and(|features| features.contains("memory:SystemMemory")),
        "fallback must negotiate host memory: {caps}"
    );
    println!(
        "HOST_FALLBACK_PIXEL {pixel:?} memory={:?} errors={errors:?}",
        engine.decoder_memory_witness()
    );
    engine.shutdown().unwrap();
    window.close();
    std::fs::remove_dir_all(root).unwrap();
}
