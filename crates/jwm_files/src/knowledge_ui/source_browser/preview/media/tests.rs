use super::*;
use std::{
    fs,
    path::PathBuf,
    process::Command,
    time::{Duration, Instant},
};

#[test]
#[ignore = "requires isolated Xvfb, xdotool, FFmpeg and GStreamer"]
fn native_video_click_toggles_playback_without_stealing_the_seek_bar() {
    assert_eq!(std::env::var("GDK_BACKEND").unwrap(), "x11");
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    assert!(data.starts_with("/tmp"));
    let file = data.join("click-test.mp4");
    assert!(
        Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=blue:s=160x96:r=25",
                "-t",
                "15",
                "-an",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p"
            ])
            .arg(&file)
            .status()
            .unwrap()
            .success()
    );
    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_gtk_enable_animations(false);
    let pane = Pane::new();
    let window = gtk::Window::builder()
        .title("JWM video click regression")
        .default_width(1100)
        .default_height(700)
        .child(pane.widget())
        .build();
    window.present();
    let stream = Stream::for_uri(gio::File::for_path(&file).uri().as_str()).unwrap();
    pane.attach(stream.clone(), File::open(file).unwrap(), None, false);
    wait(
        || stream.is_prepared() && pane.video.height() > 100,
        "video preroll",
    );
    let xid = Command::new("xdotool")
        .args([
            "search",
            "--onlyvisible",
            "--name",
            "^JWM video click regression$",
        ])
        .output()
        .unwrap();
    assert!(xid.status.success());
    let xid = String::from_utf8(xid.stdout).unwrap();
    let click = |widget: &gtk::Widget| {
        let bounds = widget.compute_bounds(&window).unwrap();
        let x = (bounds.x() + bounds.width() / 2.0).round().to_string();
        let y = (bounds.y() + bounds.height() / 2.0).round().to_string();
        assert!(
            Command::new("xdotool")
                .args(["mousemove", "--window", xid.trim(), &x, &y, "click", "1"])
                .status()
                .unwrap()
                .success()
        );
    };
    assert!(!stream.is_playing());
    click(pane.video.upcast_ref());
    wait(
        || stream.is_playing() && stream.timestamp() > 500_000,
        "center starts playback",
    );
    assert_eq!(pane.play.label().as_deref(), Some("暂停"));
    click(pane.video.upcast_ref());
    wait(|| !stream.is_playing(), "second click pauses playback");
    let seek = crate::knowledge_ui::tests::find(pane.video.upcast_ref(), &|w: &gtk::Scale| {
        w.is_mapped() && w.width() > 100
    })
    .expect("GtkVideo's own seek bar");
    click(seek.upcast_ref());
    wait(|| stream.timestamp() > 5_000_000, "embedded slider seeks");
    assert!(!stream.is_playing());
    window.close();
}
#[test]
#[ignore = "requires isolated GTK/XDG, ffmpeg and GST_PLUGIN_FEATURE_RANK=avdec_ffv1:NONE"]
fn native_local_decoder_fallback_rechecks_scope_preserves_state_and_cancels() {
    assert!(
        std::env::var("GST_PLUGIN_FEATURE_RANK")
            .unwrap_or_default()
            .contains("avdec_ffv1:NONE")
    );
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    assert!(data.starts_with("/tmp"));
    let folder = data.join("local-compat");
    fs::create_dir(&folder).unwrap();
    let path = folder.join("source.mkv");
    let result = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x96:r=25",
            "-t",
            "5",
            "-an",
            "-c:v",
            "ffv1",
        ])
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let mut store = jwm_knowledge::store::Store::from_environment().unwrap();
    let space = store
        .create_space("Local compatible decoder acceptance")
        .unwrap();
    let identity = jwm_knowledge::local_source::root_identity(&folder).unwrap();
    store
        .allow_root(space, &folder, &identity.key_bytes())
        .unwrap();
    let file = crate::knowledge_ui::source_browser::catalog::scan_roots(
        &store.roots(space).unwrap(),
        &[],
        &jwm_file_core::Cancellation::default(),
    )
    .unwrap()
    .files
    .remove(0);
    let original_version = PreviewVersion::from(&fs::metadata(&path).unwrap());
    gtk::init().unwrap();
    let pane = Pane::new();
    let window = gtk::Window::builder()
        .default_width(720)
        .default_height(540)
        .child(pane.widget())
        .build();
    window.present();
    pane.rate.set_active_id(Some("1.5"));
    pane.show(
        File::open(&path).unwrap(),
        true,
        space,
        file.clone(),
        original_version,
    );
    wait(
        || {
            pane.attempted.get()
                && pane.pending.borrow().is_none()
                && pane
                    .active
                    .borrow()
                    .as_ref()
                    .is_some_and(|a| a._compat.is_some() && a.stream.is_prepared())
        },
        "real unsupported FFV1 decoder triggers compatible H264 playback",
    );
    let first = pane.current().unwrap();
    assert!(first.error().is_none());
    assert!(
        !first.is_playing(),
        "initial failed preroll must not autoplay"
    );
    assert!((first.rate() - 1.5).abs() < 0.01);
    let original_output = pane
        .active
        .borrow()
        .as_ref()
        .unwrap()
        ._compat
        .as_ref()
        .unwrap()
        .path()
        .to_path_buf();
    assert!(original_output.is_file());
    let whole: gtk::ToggleButton = named(pane.widget().upcast_ref(), "jwm-media-review-loop");
    whole.set_active(true);
    pane.play.emit_clicked();
    wait(
        || first.is_playing() && first.timestamp() > 600_000,
        "user starts compatible video",
    );
    let position = first.timestamp();
    first.set_error(glib::Error::new(
        gio::IOErrorEnum::NotSupported,
        "test subsequent decoder failure",
    ));
    wait(
        || pane.retry.is_visible() && pane.pending.borrow().is_none(),
        "failed compatible decoder offers explicit retry",
    );
    pane.retry.emit_clicked();
    wait(
        || {
            pane.active.borrow().as_ref().is_some_and(|a| {
                a._compat
                    .as_ref()
                    .is_some_and(|p| p.path() != original_output)
                    && a.stream.is_prepared()
                    && a.stream.is_playing()
            })
        },
        "explicit retry resumes requested playback",
    );
    let second = pane.current().unwrap();
    assert!((second.rate() - 1.5).abs() < 0.01);
    assert!(
        whole.is_active() && second.is_loop(),
        "review whole-loop survives decoder replacement"
    );
    assert!(
        second.timestamp() >= position.saturating_sub(100_000),
        "seek position survives decoder replacement: expected >= {position}, actual {}",
        second.timestamp()
    );
    assert!(
        !original_output.exists(),
        "superseded compatible artifacts are removed"
    );
    store.revoke_root(space, &folder).unwrap();
    let second_output = pane
        .active
        .borrow()
        .as_ref()
        .unwrap()
        ._compat
        .as_ref()
        .unwrap()
        .path()
        .to_path_buf();
    pane.compatibility(true);
    wait(
        || pane.pending.borrow().is_none() && pane.status.text().contains("移除"),
        "retry refuses revoked original root before materialization",
    );
    assert_eq!(
        pane.active
            .borrow()
            .as_ref()
            .unwrap()
            ._compat
            .as_ref()
            .unwrap()
            .path(),
        second_output
    );
    assert_eq!(
        PreviewVersion::from(&fs::metadata(&path).unwrap()),
        original_version
    );
    pane.clear();
    assert!(!second_output.exists());
    assert!(pane.active.borrow().is_none() && pane.original.borrow().is_none());
    assert!(!second.is_playing());
    store
        .allow_root(space, &folder, &identity.key_bytes())
        .unwrap();
    pane.show(
        File::open(&path).unwrap(),
        true,
        space,
        file,
        original_version,
    );
    wait(
        || pane.pending.borrow().is_some(),
        "fresh decoder failure begins materialization",
    );
    pane.clear();
    let settling = Instant::now();
    while settling.elapsed() < Duration::from_millis(500) {
        let context = glib::MainContext::default();
        while context.pending() {
            context.iteration(false);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        pane.active.borrow().is_none()
            && pane.original.borrow().is_none()
            && pane.pending.borrow().is_none(),
        "clear cancels materialization and prevents stale publication"
    );
    window.close();
}
fn named<T: IsA<gtk::Widget> + 'static>(root: &gtk::Widget, name: &str) -> T {
    let mut pending = vec![root.clone()];
    while let Some(w) = pending.pop() {
        if w.widget_name() == name
            && let Ok(v) = w.clone().downcast()
        {
            return v;
        }
        let mut child = w.first_child();
        while let Some(c) = child {
            child = c.next_sibling();
            pending.push(c);
        }
    }
    panic!("missing {name}");
}
fn wait(check: impl Fn() -> bool, message: &str) {
    let context = glib::MainContext::default();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(25) {
        while context.pending() {
            context.iteration(false);
        }
        if check() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("{message}");
}
