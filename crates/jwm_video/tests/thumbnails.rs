use jwm_video::{
    Engine,
    thumbnail::{Thumbnail, Thumbnailer},
};
use std::{
    os::unix::fs::DirBuilderExt,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};
fn movie(path: &Path, color: &str) {
    assert!(
        Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                &format!("color=c={color}:size=320x180:rate=30"),
                "-t",
                "4",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "30",
                "-pix_fmt",
                "yuv420p"
            ])
            .arg(path)
            .status()
            .unwrap()
            .success()
    );
}
fn pump(engine: &Engine) {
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
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("player readiness timed out")
}
fn preview(worker: &Thumbnailer, engine: &Engine) -> Thumbnail {
    let began = Instant::now();
    loop {
        pump(engine);
        if let Some(frame) = worker.poll(engine) {
            return frame.unwrap();
        }
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "preview result timed out"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}
fn center(frame: &Thumbnail) -> [u8; 3] {
    let i = (frame.height as usize / 2 * frame.width as usize + frame.width as usize / 2) * 4;
    [frame.rgba[i], frame.rgba[i + 1], frame.rgba[i + 2]]
}
#[test]
#[ignore = "requires ffmpeg and real GStreamer decoding"]
fn pinned_worker_real_tiles_latest_request_and_source_guard() {
    let root = std::env::temp_dir().join(format!("jwm-thumbnail-{}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .unwrap();
    let moviepath = root.join("tiles.mp4");
    assert!(
        Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:size=320x180:rate=30:duration=2",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:size=320x180:rate=30:duration=2",
                "-filter_complex",
                "[0:v][1:v]concat=n=2:v=1:a=0[out]",
                "-map",
                "[out]",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "30",
                "-pix_fmt",
                "yuv420p"
            ])
            .arg(&moviepath)
            .status()
            .unwrap()
            .success()
    );
    let av = root.join("with-audio.mp4");
    assert!(
        Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-i"])
            .arg(&moviepath)
            .args([
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=4",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-c:v",
                "copy",
                "-c:a",
                "aac",
                "-t",
                "4"
            ])
            .arg(&av)
            .status()
            .unwrap()
            .success()
    );
    std::fs::rename(&av, &moviepath).unwrap();
    let engine = Engine::new(true).unwrap();
    engine.set_software_decoding(true).unwrap();
    engine.open(&moviepath).unwrap();
    until(&engine, || engine.decoded_frames() > 0);
    engine.pause().unwrap();
    until(&engine, || engine.is_paused());
    engine.seek(0.5).unwrap();
    until(&engine, || {
        engine.is_paused() && (engine.position() - 0.5).abs() < 0.05
    });
    engine.set_playback_speed(2.).unwrap();
    until(&engine, || {
        engine.is_paused()
            && engine
                .last_sink_frame()
                .is_some_and(|frame| (frame.rate - 2.).abs() < 0.001)
    });
    std::thread::sleep(Duration::from_millis(50));
    pump(&engine);
    let cue = root.join("selected.srt");
    std::fs::write(&cue, b"1\n00:00:00,000 --> 00:00:04,000\nSELECTED CUE\n\n").unwrap();
    engine.load_subtitle(&cue).unwrap();
    until(&engine, || {
        !engine.subtitles_loading() && engine.is_paused() && engine.last_sink_frame().is_some()
    });
    let began = Instant::now();
    loop {
        match engine.set_subtitle_delay(0.25) {
            Ok(()) => break,
            Err(error) if error.starts_with("Wait") && began.elapsed() < Duration::from_secs(4) => {
                pump(&engine);
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("{error}"),
        }
    }
    std::thread::sleep(Duration::from_millis(100));
    pump(&engine);
    let selected = engine.selected_subtitle();
    let audio = engine.selected_audio();
    let uri = engine.external_subtitle_uri();
    assert!(selected.is_some());
    assert_eq!(audio, 0);
    let before = engine.position();
    let (wake, receiver) = std::os::unix::net::UnixDatagram::pair().unwrap();
    receiver
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut worker =
        Thumbnailer::with_executable_and_wake(env!("CARGO_BIN_EXE_jwm-video").into(), Some(wake))
            .unwrap();
    worker.request(&engine, 1.).unwrap();
    // The worker must publish a real frame before waking the consumer.
    let mut hint = [0];
    assert_eq!(receiver.recv(&mut hint).unwrap(), 1);
    let red = worker
        .poll(&engine)
        .expect("published before notification")
        .unwrap();
    println!("THUMBNAIL_RESULT_WAKE real red frame published before notification");
    assert_eq!((red.width, red.height), (160, 90));
    assert_eq!(red.rgba.len(), 57600);
    assert!((red.actual_seconds - 1.).abs() < 0.04);
    assert!(center(&red)[0] > 240 && center(&red)[2] < 10);
    println!(
        "THUMBNAIL red requested=1 actual={} rgb={:?}",
        red.actual_seconds,
        center(&red)
    );
    worker.request(&engine, 3.).unwrap();
    let blue = preview(&worker, &engine);
    assert!((blue.actual_seconds - 3.).abs() < 0.04);
    assert!(center(&blue)[2] > 240 && center(&blue)[0] < 10);
    println!(
        "THUMBNAIL blue requested=3 actual={} rgb={:?}",
        blue.actual_seconds,
        center(&blue)
    );
    assert!(engine.is_paused());
    assert_eq!(engine.playback_speed(), 2.);
    assert_eq!(engine.selected_subtitle(), selected);
    assert_eq!(engine.selected_audio(), audio);
    assert_eq!(engine.external_subtitle_uri(), uri);
    assert_eq!(engine.subtitle_delay(), 0.25);
    assert!(
        !red.rgba
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[..3].iter().all(|channel| *channel > 200))
    );
    assert!(
        (engine.position() - before).abs() < 0.05,
        "main position changed {before}→{}",
        engine.position()
    );
    worker.request(&engine, 3.).unwrap();
    worker.request(&engine, 1.).unwrap();
    assert!(center(&preview(&worker, &engine))[0] > 240);
    worker.request(&engine, 3.).unwrap();
    worker.cancel();
    std::thread::sleep(Duration::from_millis(150));
    assert!(worker.poll(&engine).is_none());
    let old = engine.source_generation().unwrap();
    let green = root.join("green.mp4");
    movie(&green, "lime");
    worker.request(&engine, 3.).unwrap();
    engine.open(&green).unwrap();
    until(&engine, || engine.decoded_frames() > 0);
    assert!(engine.seek_for_source(old, 2.).is_err());
    std::thread::sleep(Duration::from_millis(200));
    assert!(worker.poll(&engine).is_none());
    worker.request(&engine, 1.).unwrap();
    let frame = preview(&worker, &engine);
    assert!(center(&frame)[1] > 240 && center(&frame)[0] < 10);
    engine.pause().unwrap();
    until(&engine, || engine.is_paused());
    let sleeper = root.join("sleep-worker");
    std::fs::write(&sleeper, b"#!/bin/sh\nexec sleep 10\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&sleeper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut bounded = Thumbnailer::with_executable(sleeper).unwrap();
    bounded.request(&engine, 1.).unwrap();
    let began = Instant::now();
    let error = loop {
        if let Some(result) = bounded.poll(&engine) {
            break result.unwrap_err();
        }
        assert!(began.elapsed() < Duration::from_secs(3));
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(error.contains("timed out"));
    println!("THUMBNAIL_BOUND timeout_ms={}", began.elapsed().as_millis());
    let queued = Instant::now();
    bounded.revalidate(&engine).unwrap();
    assert!(queued.elapsed() < Duration::from_millis(50));
    std::thread::sleep(Duration::from_millis(100));
    let began = Instant::now();
    bounded.shutdown();
    assert!(began.elapsed() < Duration::from_millis(50));
    assert!(bounded.request(&engine, 1.).is_err());
    println!(
        "THUMBNAIL_BOUND cancel_join_ms={}",
        began.elapsed().as_millis()
    );
    let replacement = root.join("replacement.mp4");
    movie(&replacement, "blue");
    std::fs::rename(&replacement, &green).unwrap();
    worker.request(&engine, 1.).unwrap();
    let began = Instant::now();
    loop {
        if let Some(result) = worker.poll(&engine) {
            assert!(result.is_err());
            break;
        }
        assert!(began.elapsed() < Duration::from_secs(4));
        std::thread::sleep(Duration::from_millis(5));
    }
    worker.shutdown();
    engine.shutdown().unwrap();
    drop(engine);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "requires ffmpeg and real GStreamer decoding"]
fn exact_revisited_tiles_validate_before_reuse_and_match_fresh_decodes() {
    use std::os::unix::{fs::PermissionsExt, net::UnixDatagram};
    let root = std::env::temp_dir().join(format!("jwm-thumbnail-cache-{}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .unwrap();
    let path = root.join("timeline.mp4");
    assert!(
        Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=30:duration=4",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "30",
                "-pix_fmt",
                "yuv420p"
            ])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let engine = Engine::new(true).unwrap();
    engine.set_software_decoding(true).unwrap();
    engine.open(&path).unwrap();
    until(&engine, || engine.decoded_frames() > 0);
    engine.pause().unwrap();
    until(&engine, || engine.is_paused());
    let position = engine.position();
    let source = engine.source_generation().unwrap();

    // The private wrapper records the actual bounded child's requested
    // mode, then execs the real product binary. No decoder or validator
    // is replaced. Both arms use exactly the same executable and wake.
    let modes = root.join("modes");
    let wrapper = root.join("worker");
    let quote = |value: &str| format!("'{}'", value.replace('\'', "'\"'\"'"));
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$1\" >> {}\nexec {} \"$@\"\n",
            quote(modes.to_str().unwrap()),
            quote(env!("CARGO_BIN_EXE_jwm-video"))
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let create = || {
        let (wake, receiver) = UnixDatagram::pair().unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let worker = Thumbnailer::with_executable_and_wake(wrapper.clone(), Some(wake)).unwrap();
        (worker, receiver)
    };
    let read_modes = || std::fs::read_to_string(&modes).unwrap_or_default();
    let fetch = |worker: &Thumbnailer, receiver: &UnixDatagram, seconds: f64, mode: &str| {
        let before = read_modes().lines().count();
        let start = Instant::now();
        worker.request(&engine, seconds).unwrap();
        assert_eq!(receiver.recv(&mut [0u8]).unwrap(), 1);
        let frame = worker.poll(&engine).expect("frame before wake").unwrap();
        let ms = start.elapsed().as_secs_f64() * 1000.;
        let observed = read_modes();
        let observed: Vec<_> = observed.lines().skip(before).collect();
        assert_eq!(observed, [mode]);
        assert_eq!(frame.source_id, source);
        assert_eq!(frame.requested_seconds.to_bits(), seconds.to_bits());
        assert!((frame.actual_seconds - seconds).abs() < 0.04);
        assert_eq!(
            (frame.width, frame.height, frame.rgba.len()),
            (160, 90, 57600)
        );
        (frame, ms)
    };
    let (mut cached, cached_rx) = create();
    let (one, _) = fetch(&cached, &cached_rx, 1., "--thumbnail-worker");
    let (three, _) = fetch(&cached, &cached_rx, 3., "--thumbnail-worker");
    assert_ne!(one.rgba.as_ref(), three.rgba.as_ref());
    let mut pairs = Vec::new();
    for trial in 0..14 {
        let seconds = if trial % 2 == 0 { 1. } else { 3. };
        let (mut fresh, fresh_rx) = create();
        let (a, b) = if trial % 2 == 0 {
            (
                fetch(&fresh, &fresh_rx, seconds, "--thumbnail-worker"),
                fetch(&cached, &cached_rx, seconds, "--thumbnail-validate"),
            )
        } else {
            let b = fetch(&cached, &cached_rx, seconds, "--thumbnail-validate");
            (fetch(&fresh, &fresh_rx, seconds, "--thumbnail-worker"), b)
        };
        assert_eq!(a.0.actual_seconds.to_bits(), b.0.actual_seconds.to_bits());
        assert_eq!(a.0.rgba.as_ref(), b.0.rgba.as_ref());
        assert_eq!(
            a.0.rgba.as_ref(),
            if seconds == 1. {
                one.rgba.as_ref()
            } else {
                three.rgba.as_ref()
            }
        );
        assert!(engine.is_paused());
        assert!((engine.position() - position).abs() < 0.05);
        pairs.push([a.1, b.1]);
        fresh.shutdown();
    }
    // An immediate exact revisit still goes through the same bounded
    // validation child, never the decoder path. An unremembered target
    // has no early request/packet and retains the UI's cold deadline.
    let before = read_modes().lines().count();
    assert!(!cached.request_cached(&engine, 2.125).unwrap());
    assert_eq!(read_modes().lines().count(), before);
    assert!(cached.request_cached(&engine, 3.).unwrap());
    assert_eq!(cached_rx.recv(&mut [0u8]).unwrap(), 1);
    let early = cached.poll(&engine).expect("cached-only frame").unwrap();
    assert_eq!(
        early.actual_seconds.to_bits(),
        three.actual_seconds.to_bits()
    );
    assert_eq!(early.rgba.as_ref(), three.rgba.as_ref());
    assert_eq!(
        read_modes().lines().skip(before).collect::<Vec<_>>(),
        ["--thumbnail-validate"]
    );
    assert!(engine.is_paused());
    assert!((engine.position() - position).abs() < 0.05);
    // Distinct exact timestamps do not alias; the 8-frame cap evicts
    // the earlier tiles. Every displayed hit still goes through validation.
    for i in 0..8 {
        let seconds = 0.125 + i as f64 * 0.25;
        fetch(&cached, &cached_rx, seconds, "--thumbnail-worker");
    }
    assert!(!cached.request_cached(&engine, 3.).unwrap());
    fetch(&cached, &cached_rx, 3., "--thumbnail-worker");
    fetch(&cached, &cached_rx, 3., "--thumbnail-validate");

    let replacement = root.join("replacement.mp4");
    movie(&replacement, "lime");
    std::fs::rename(&replacement, &path).unwrap();
    let before = read_modes().lines().count();
    assert!(cached.request_cached(&engine, 3.).unwrap());
    assert_eq!(cached_rx.recv(&mut [0u8]).unwrap(), 1);
    assert!(cached.poll(&engine).unwrap().is_err());
    let observed = read_modes();
    assert_eq!(
        observed.lines().skip(before).collect::<Vec<_>>(),
        ["--thumbnail-validate"]
    );
    cached.shutdown();
    engine.shutdown().unwrap();
    drop(engine);
    println!("THUMBNAIL_EARLY_CACHE exact=1 miss=1 eviction=1 replaced=1");
    println!("THUMBNAIL_CACHE pairs=14 exact_pixels=14 validation_hits=14 raw_ms={pairs:?}");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "requires ffmpeg and real GStreamer decoding"]
fn video_only_thumbnail_is_byte_identical_with_two_aac_tracks() {
    two_audio_tracks_match_video_packet("aac", "mp4", "THUMBNAIL_AAC_EXACT", false);
}

#[test]
#[ignore = "requires ffmpeg and real GStreamer decoding"]
fn video_only_thumbnail_is_byte_identical_with_two_opus_tracks() {
    two_audio_tracks_match_video_packet("libopus", "mkv", "THUMBNAIL_OPUS_EXACT", true);
}

fn two_audio_tracks_match_video_packet(codec: &str, container: &str, marker: &str, stereo: bool) {
    use std::process::Stdio;

    let root = std::env::temp_dir().join(format!("jwm-thumbnail-{codec}-{}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .unwrap();
    struct OwnedFixture(std::path::PathBuf);
    impl Drop for OwnedFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let fixture = OwnedFixture(root);
    let video = fixture.0.join(format!("video.{container}"));
    let av = fixture.0.join(format!("two-audio.{container}"));
    assert!(
        Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=30",
                "-t",
                "4",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-threads",
                "2",
                "-g",
                "120",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&video)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-i"])
            .arg(&video)
            .args([
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=300:sample_rate=48000",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=700:sample_rate=48000",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:a",
                "-t",
                "4",
                "-c:v",
                "copy",
                "-c:a",
                codec,
            ])
            .args(if stereo { &["-ac", "2"][..] } else { &[] })
            // Preserve Opus preroll before zero. FFmpeg 4.4 otherwise
            // shifts every copied Matroska video packet forward by 7 ms.
            .args(if codec == "libopus" {
                &["-avoid_negative_ts", "disabled"][..]
            } else {
                &[]
            })
            .arg(&av)
            .status()
            .unwrap()
            .success()
    );
    let decode = |file: &Path, seconds: &str| {
        let stamp = jwm_video::resume::stamp(&std::fs::metadata(file).unwrap())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let output = Command::new(env!("CARGO_BIN_EXE_jwm-video"))
            .args(["--thumbnail-worker", seconds, &stamp])
            .arg(file)
            .stdin(Stdio::from(std::fs::File::open(file).unwrap()))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "worker failure: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout.len(), 24 + 160 * 90 * 4);
        assert_eq!(&output.stdout[..8], b"JWMTILE1");
        assert_eq!(&output.stdout[8..12], &160u32.to_le_bytes());
        assert_eq!(&output.stdout[12..16], &90u32.to_le_bytes());
        output.stdout
    };
    for seconds in ["0", "0.75", "1.5", "2.5"] {
        let without = decode(&video, seconds);
        let with = decode(&av, seconds);
        assert!(
            without == with,
            "video packet differed at {seconds}s starting at byte {:?}",
            without.iter().zip(&with).position(|(a, b)| a != b)
        );
        println!("{marker} two audio tracks at {seconds}s");
    }
}
