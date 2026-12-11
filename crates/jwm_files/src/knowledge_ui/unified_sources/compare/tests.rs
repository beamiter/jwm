use super::*;
use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};

#[test]
#[ignore = "requires isolated GTK and private JWM_NATIVE_UNIFIED_SFTP loopback fixture with report.md, large.wav and red/blue 96×64 videos"]
fn native_mixed_compare_text_scroll_diff_and_media_controls() {
    let uri = std::env::var("JWM_NATIVE_UNIFIED_SFTP").unwrap();
    let remote = crate::remote_location::RemoteLocation::parse(&uri)
        .unwrap()
        .unwrap();
    assert!(
        matches!(&remote, crate::remote_location::RemoteLocation::Sftp{server,path} if server.contains("@127.0.0.1:") && path.starts_with("/tmp"))
    );
    let isolated = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    assert!(isolated.starts_with("/tmp"));
    let local = isolated.join("local-compare");
    fs::create_dir(&local).unwrap();
    let body = (0..200)
        .map(|i| format!("common report line {i}\n"))
        .collect::<String>();
    fs::write(
        local.join("report.md"),
        format!("local unique change\n{body}"),
    )
    .unwrap();
    let crate::remote_location::RemoteLocation::Sftp { path, .. } = &remote else {
        unreachable!()
    };
    fs::copy(path.join("large.wav"), local.join("local.wav")).unwrap();
    fs::copy(
        path.parent().unwrap().join("local-video.mp4"),
        local.join("local-video.mp4"),
    )
    .unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Mixed comparison acceptance").unwrap();
    let identity = jwm_knowledge::local_source::root_identity(&local).unwrap();
    store
        .allow_root(space, &local, &identity.key_bytes())
        .unwrap();
    store.add_remote_source(space, &uri).unwrap();
    gtk::init().unwrap();
    let red = gtk::gdk::MemoryTexture::new(
        2,
        2,
        gtk::gdk::MemoryFormat::R8g8b8a8,
        &glib::Bytes::from_owned(vec![255u8, 0, 0, 255].repeat(4)),
        8,
    );
    red.save_to_png(local.join("local-image.png")).unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.MixedCompareAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &local,
        &local,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let owner = app.active_window().unwrap();
    owner.set_default_size(1200, 800);
    owner.activate_action("win.knowledge", None).unwrap();
    let root = owner.upcast_ref::<gtk::Widget>();
    let locations: gtk::ComboBoxText = named(root, "jwm-knowledge-locations");
    wait(
        || locations.is_sensitive() && locations.active_id().as_deref() == Some("local"),
        "knowledge ready",
    );
    locations.set_active_id(Some("all"));
    let query: gtk::Entry = named(root, "jwm-knowledge-unified-query");
    let list: gtk::ListBox = named(root, "jwm-knowledge-unified-list");
    let mode: gtk::ComboBoxText = named(root, "jwm-knowledge-unified-mode");
    assert!(mode.set_active_id(Some("filename")));
    query.set_text("report.md");
    query.emit_activate();
    wait(|| count(&list) == 2, "two matched text files");
    let batch: gtk::ToggleButton = named(root, "jwm-knowledge-unified-batch");
    batch.set_active(true);
    let page: gtk::Button = named(root, "jwm-knowledge-unified-batch-select-page");
    page.emit_clicked();
    let compare: gtk::Button = named(root, "jwm-knowledge-unified-batch-compare");
    compare.emit_clicked();
    let window = comparison();
    let r = window.upcast_ref::<gtk::Widget>();
    wait(
        || text(r, "local unique change") && text(r, "remote unique change"),
        "two exact readable report snapshots",
    );
    let left: gtk::Box = named(r, "jwm-knowledge-comparison-left");
    let right: gtk::Box = named(r, "jwm-knowledge-comparison-right");
    let adjustment = |w: &gtk::Widget| {
        descendants(w)
            .into_iter()
            .find_map(|w| w.downcast::<gtk::TextView>().ok().filter(|w| w.is_mapped()))
            .unwrap()
            .ancestor(gtk::ScrolledWindow::static_type())
            .unwrap()
            .downcast::<gtk::ScrolledWindow>()
            .unwrap()
            .vadjustment()
    };
    let a = adjustment(left.upcast_ref());
    let b = adjustment(right.upcast_ref());
    wait(
        || a.upper() > a.page_size() + 100.0 && b.upper() > b.page_size() + 100.0,
        "scrollable report bodies",
    );
    a.set_value((a.upper() - a.page_size()) * 0.6);
    wait(
        || ((b.value() / (b.upper() - b.page_size())) - 0.6).abs() < 0.04,
        "report scroll proportion synchronized",
    );
    let diff: gtk::ToggleButton = named(r, "jwm-knowledge-comparison-difference");
    wait(|| diff.is_sensitive(), "verified diff ready");
    diff.set_active(true);
    wait(
        || {
            (text(r, "− local unique change") && text(r, "+ remote unique change"))
                || (text(r, "+ local unique change") && text(r, "− remote unique change"))
        },
        "real added and removed text diff",
    );
    diff.set_active(false);
    window.close();
    assert_eq!(query.text(), "report.md");
    let clear: gtk::Button = named(root, "jwm-knowledge-unified-batch-clear");
    clear.emit_clicked();
    query.set_text(".wav");
    query.emit_activate();
    wait(
        || {
            count(&list) == 2
                && descendants(list.upcast_ref()).into_iter().any(|w| {
                    w.downcast::<gtk::Label>()
                        .is_ok_and(|l| l.text() == "local.wav")
                })
        },
        "two mixed media files",
    );
    page.emit_clicked();
    compare.emit_clicked();
    let window = comparison();
    let r = window.upcast_ref::<gtk::Widget>();
    let streams = || {
        [
            "jwm-knowledge-comparison-left",
            "jwm-knowledge-comparison-right",
        ]
        .into_iter()
        .filter_map(|name| {
            let side: gtk::Box = named(r, name);
            descendants(side.upcast_ref())
                .into_iter()
                .find_map(|w| w.downcast::<gtk::Video>().ok()?.media_stream())
        })
        .collect::<Vec<_>>()
    };
    wait(
        || {
            let s = streams();
            s.len() == 2 && s.iter().all(|s| s.is_prepared() && s.error().is_none())
        },
        "both local and verified SSH range streams prepared",
    );
    let streams = streams();
    let play: gtk::Button = named(r, "jwm-knowledge-compare-sync-play");
    wait(|| play.is_sensitive(), "shared controls ready");
    play.emit_clicked();
    wait(
        || {
            streams
                .iter()
                .all(|s| s.is_playing() && s.timestamp() > 300_000)
        },
        "both media clocks advance",
    );
    let rate: gtk::ComboBoxText = named(r, "jwm-knowledge-compare-rate");
    assert!(rate.set_active_id(Some("1.5")));
    wait(
        || {
            streams
                .iter()
                .all(|s| (s.property::<f64>("playback-rate") - 1.5).abs() < 0.01)
        },
        "shared real backend rate applied",
    );
    play.emit_clicked();
    wait(|| streams.iter().all(|s| !s.is_playing()), "shared pause");
    let seek: gtk::Scale = named(r, "jwm-knowledge-compare-timeline");
    seek.set_value(5.0);
    wait(
        || {
            streams
                .iter()
                .all(|s| (s.timestamp() - 5_000_000).abs() < 250_000 && !s.is_seeking())
        },
        "shared seek",
    );
    let step_forward: gtk::Button = named(r, "jwm-knowledge-compare-step-forward");
    let step_back: gtk::Button = named(r, "jwm-knowledge-compare-step-back");
    let time_lock: gtk::CheckButton = named(r, "jwm-knowledge-compare-time-lock");
    assert!(time_lock.is_active());
    step_forward.emit_clicked();
    wait(
        || {
            streams.iter().all(|s| {
                !s.is_playing() && !s.is_seeking() && (s.timestamp() - 5_040_000).abs() < 20_000
            })
        },
        "mixed streams advance together by exactly 40 milliseconds",
    );
    step_back.emit_clicked();
    wait(
        || {
            streams
                .iter()
                .all(|s| !s.is_seeking() && (s.timestamp() - 5_000_000).abs() < 20_000)
        },
        "mixed streams step backward together",
    );
    streams[1].seek(8_000_000);
    wait(
        || {
            streams
                .iter()
                .all(|s| !s.is_seeking() && (s.timestamp() - 8_000_000).abs() < 80_000)
        },
        "seeking the right remote stream aligns the left local stream",
    );
    time_lock.set_active(false);
    streams[1].seek(10_000_000);
    wait(
        || !streams[1].is_seeking() && (streams[1].timestamp() - 10_000_000).abs() < 80_000,
        "unlocked right stream seeks independently",
    );
    assert!((streams[0].timestamp() - 8_000_000).abs() < 80_000);
    let capture: gtk::Button = named(r, "jwm-knowledge-compare-capture");
    assert!(
        !capture.is_sensitive(),
        "audio pairs cannot capture video frames"
    );
    time_lock.set_active(true);
    play.emit_clicked();
    wait(|| streams.iter().all(|s| s.is_playing()), "resume both");
    window.close();
    wait(
        || streams.iter().all(|s| !s.is_playing()),
        "closing cancels playback and stream bridges",
    );
    assert_eq!(query.text(), ".wav");
    assert_eq!(count(&list), 2);
    clear.emit_clicked();
    query.set_text(".png");
    query.emit_activate();
    wait(
        || {
            count(&list) == 2
                && descendants(list.upcast_ref()).into_iter().any(|w| {
                    w.downcast::<gtk::Label>()
                        .is_ok_and(|l| l.text() == "local-image.png")
                })
        },
        "two verified image results",
    );
    page.emit_clicked();
    compare.emit_clicked();
    let window = comparison();
    let r = window.upcast_ref::<gtk::Widget>();
    let diff: gtk::ToggleButton = named(r, "jwm-knowledge-comparison-difference");
    wait(
        || diff.is_sensitive(),
        "two decoded original image snapshots ready",
    );
    diff.set_active(true);
    let picture: gtk::Picture = named(r, "jwm-knowledge-image-comparison");
    let pixels = || {
        picture
            .paintable()
            .and_then(|p| p.downcast::<gtk::gdk::Texture>().ok())
            .map(|t| {
                let mut p = vec![0; 16];
                t.download(&mut p, 8);
                p
            })
    };
    wait(
        || pixels().is_some_and(|p| p[..4] == [255, 0, 255, 255]),
        "real red-blue pixel difference",
    );
    let image_mode: gtk::ComboBoxText = named(r, "jwm-knowledge-image-comparison-mode");
    image_mode.set_active_id(Some("blend"));
    wait(
        || pixels().is_some_and(|p| (p[0] as i32 - 128).abs() < 2 && (p[2] as i32 - 128).abs() < 2),
        "real transparent image overlay",
    );
    image_mode.set_active_id(Some("wipe"));
    wait(
        || pixels().is_some_and(|p| p[..4] != p[4..8]),
        "real image wipe boundary",
    );
    // Returning to the originals must retain both mapped verified inspectors;
    // opening differences again must reuse their existing snapshots.
    diff.set_active(false);
    let left: gtk::Box = named(r, "jwm-knowledge-comparison-left");
    let right: gtk::Box = named(r, "jwm-knowledge-comparison-right");
    wait(
        || left.is_mapped() && right.is_mapped() && left.is_sensitive() && right.is_sensitive(),
        "original image panes restored without reload",
    );
    image_mode.set_active_id(Some("difference"));
    diff.set_active(true);
    wait(
        || pixels().is_some_and(|p| p[..4] == [255, 0, 255, 255]),
        "reopening image differences retains both original snapshots",
    );
    window.close();
    assert_eq!(query.text(), ".png");
    clear.emit_clicked();
    query.set_text(".mp4");
    query.emit_activate();
    wait(
        || {
            count(&list) == 2
                && descendants(list.upcast_ref()).into_iter().any(|widget| {
                    widget
                        .downcast::<gtk::Label>()
                        .is_ok_and(|label| label.text() == "local-video.mp4")
                })
        },
        "one local video and one SSH video discovered",
    );
    page.emit_clicked();
    compare.emit_clicked();
    let window = comparison();
    let r = window.upcast_ref::<gtk::Widget>();
    let video_streams = || {
        [
            "jwm-knowledge-comparison-left",
            "jwm-knowledge-comparison-right",
        ]
        .into_iter()
        .filter_map(|name| {
            let side: gtk::Box = named(r, name);
            descendants(side.upcast_ref())
                .into_iter()
                .find_map(|widget| widget.downcast::<gtk::Video>().ok()?.media_stream())
        })
        .collect::<Vec<_>>()
    };
    wait(
        || {
            let streams = video_streams();
            streams.len() == 2
                && streams.iter().all(|stream| {
                    assert!(stream.error().is_none(), "{:?}", stream.error());
                    stream.is_prepared()
                        && stream.has_video()
                        && stream.current_image().intrinsic_width() == 96
                        && stream.current_image().intrinsic_height() == 64
                })
        },
        "both actual comparison streams decode their 96×64 poster frames",
    );
    let streams = video_streams();
    let capture: gtk::Button = named(r, "jwm-knowledge-compare-capture");
    wait(
        || capture.is_sensitive(),
        "mixed video screenshot action enabled",
    );
    let play: gtk::Button = named(r, "jwm-knowledge-compare-sync-play");
    play.emit_clicked();
    wait(
        || {
            streams
                .iter()
                .all(|stream| stream.is_playing() && stream.timestamp() > 300_000)
        },
        "both decoded local and SSH video clocks advance",
    );
    play.emit_clicked();
    wait(
        || streams.iter().all(|stream| !stream.is_playing()),
        "both videos pause before capturing their displayed frames",
    );
    let source_frames: Vec<gtk::gdk::Texture> = streams
        .iter()
        .map(|stream| stream.current_image().downcast().unwrap())
        .collect();
    let blue = gtk::gdk::MemoryTexture::new(
        2,
        2,
        gtk::gdk::MemoryFormat::R8g8b8a8,
        &glib::Bytes::from_owned([0u8, 0, 255, 255].repeat(4)),
        8,
    );
    let red_pixel = texture_pixel(red.upcast_ref(), 0, 0);
    let blue_pixel = texture_pixel(blue.upcast_ref(), 0, 0);
    let first_pixel = texture_pixel(&source_frames[0], 48, 32);
    let second_pixel = texture_pixel(&source_frames[1], 48, 32);
    assert!(
        (near_pixel(first_pixel, red_pixel) && near_pixel(second_pixel, blue_pixel))
            || (near_pixel(first_pixel, blue_pixel) && near_pixel(second_pixel, red_pixel)),
        "real decoded source frames must be red and blue: {first_pixel:?}, {second_pixel:?}"
    );
    // Use the screenshot compositor called by the actual capture action. The
    // platform save chooser is bypassed while encoding and reloading the PNG.
    let renderer = window.renderer().unwrap();
    let texture = crate::knowledge_ui::source_browser::tools::MediaCompareControls::frame_texture(
        &renderer,
        &streams[0].current_image(),
        &streams[1].current_image(),
    )
    .expect("both decoded video frames compose into a screenshot");
    assert_eq!((texture.width(), texture.height()), (200, 64));
    let screenshot = isolated.join("mixed-video-comparison.png");
    texture.save_to_png(&screenshot).unwrap();
    let saved = gtk::gdk::Texture::from_file(&gio::File::for_path(&screenshot)).unwrap();
    assert_eq!((saved.width(), saved.height()), (200, 64));
    assert!(near_pixel(texture_pixel(&saved, 48, 32), first_pixel));
    assert!(near_pixel(texture_pixel(&saved, 152, 32), second_pixel));
    assert!(near_pixel(texture_pixel(&saved, 100, 32), [0, 0, 0, 255]));
    println!(
        "mixed-video capture saved={} dimensions=200x64 left={first_pixel:?} right={second_pixel:?}",
        screenshot.display()
    );
    window.close();
    wait(
        || streams.iter().all(|stream| !stream.is_playing()),
        "closing mixed video releases playback",
    );
    owner.close();
}
fn descendants(root: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut out = vec![];
    let mut pending = vec![root.clone()];
    while let Some(w) = pending.pop() {
        let mut child = w.first_child();
        while let Some(c) = child {
            child = c.next_sibling();
            pending.push(c);
        }
        out.push(w);
    }
    out
}
fn named<T: IsA<gtk::Widget> + 'static>(root: &gtk::Widget, name: &str) -> T {
    descendants(root)
        .into_iter()
        .find_map(|w| {
            (w.widget_name() == name)
                .then(|| w.downcast().ok())
                .flatten()
        })
        .unwrap_or_else(|| panic!("missing {name}"))
}
fn count(list: &gtk::ListBox) -> usize {
    (0..).map_while(|i| list.row_at_index(i)).count()
}
fn text(root: &gtk::Widget, needle: &str) -> bool {
    descendants(root).into_iter().any(|w| {
        w.is_mapped()
            && w.downcast::<gtk::TextView>().is_ok_and(|v| {
                let b = v.buffer();
                b.text(&b.start_iter(), &b.end_iter(), false)
                    .contains(needle)
            })
    })
}
fn wait(check: impl Fn() -> bool, message: &str) {
    let context = glib::MainContext::default();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(30) {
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
fn comparison() -> gtk::Window {
    wait(
        || {
            gtk::Window::list_toplevels()
                .iter()
                .any(|w| w.widget_name() == "jwm-knowledge-unified-comparison")
        },
        "comparison window",
    );
    gtk::Window::list_toplevels()
        .into_iter()
        .find(|w| w.widget_name() == "jwm-knowledge-unified-comparison")
        .unwrap()
        .downcast()
        .unwrap()
}

fn texture_pixel(texture: &gtk::gdk::Texture, x: usize, y: usize) -> [u8; 4] {
    let stride = texture.width() as usize * 4;
    let mut pixels = vec![0; stride * texture.height() as usize];
    texture.download(&mut pixels, stride);
    pixels[y * stride + x * 4..y * stride + x * 4 + 4]
        .try_into()
        .unwrap()
}
fn near_pixel(actual: [u8; 4], expected: [u8; 4]) -> bool {
    actual
        .into_iter()
        .zip(expected)
        .all(|(a, b)| a.abs_diff(b) <= 12)
}
