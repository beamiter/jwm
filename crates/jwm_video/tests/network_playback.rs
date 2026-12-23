use jwm_video::Engine;
use std::{
    io::{BufRead, BufReader},
    os::unix::fs::DirBuilderExt,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
fn until(engine: &Engine, mut condition: impl FnMut() -> bool) -> Vec<String> {
    let began = Instant::now();
    let mut errors = vec![];
    while began.elapsed() < Duration::from_secs(10) {
        for event in engine.events() {
            if let Err(error) = event {
                errors.push(error)
            }
        }
        if condition() {
            return errors;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!(
        "network wait: {errors:?}; status={} generation={:?} frames={} position={}",
        engine.network_status(),
        engine.source_generation(),
        engine.decoded_frames(),
        engine.position()
    )
}
#[test]
#[ignore = "controlled loopback HTTP(S) server and real GStreamer"]
fn selected_http_media_range_live_cancel_error_and_local_recovery() {
    let root = std::env::temp_dir().join(format!("jwm-network-{}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .unwrap();
    let video = root.join("video.mp4");
    assert!(
        Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x90:rate=30",
                "-t",
                "4",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "30",
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+faststart"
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
            .args(["-c", "copy", "-f", "mpegts"])
            .arg(root.join("live.ts"))
            .status()
            .unwrap()
            .success()
    );
    let cert = root.join("cert.pem");
    let key = root.join("key.pem");
    assert!(
        Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-days",
                "1",
                "-subj",
                "/CN=localhost",
                "-addext",
                "subjectAltName=DNS:localhost",
                "-addext",
                "basicConstraints=critical,CA:TRUE",
                "-keyout"
            ])
            .arg(&key)
            .arg("-out")
            .arg(&cert)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    );
    let mut server = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/http_fixture.py"
        ))
        .arg("--root")
        .arg(&root)
        .arg("--cert")
        .arg(&cert)
        .arg("--key")
        .arg(&key)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(server.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let ports: serde_json::Value = serde_json::from_str(&line).unwrap();
    let base = format!("http://127.0.0.1:{}", ports["http"]);
    struct OwnedServer(std::process::Child);
    impl Drop for OwnedServer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut server = OwnedServer(server);
    fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut bytes = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(body);
        bytes
    }
    let destination = format!("{base}/forbidden.mp4\0");
    let mut redirect = vec![0; 4];
    redirect.extend_from_slice(b"url ");
    redirect.extend_from_slice(&(destination.len() as u32).to_be_bytes());
    redirect.extend_from_slice(destination.as_bytes());
    let reference = atom(
        b"moov",
        &atom(b"rmra", &atom(b"rmda", &atom(b"rdrf", &redirect))),
    );
    let reference_path = root.join("reference.mov");
    std::fs::write(&reference_path, &reference).unwrap();
    for remote in [false, true] {
        let player = Engine::new(true).unwrap();
        if remote {
            player.open_url(&format!("{base}/reference.mov")).unwrap();
        } else {
            player.open(&reference_path).unwrap();
        }
        let began = Instant::now();
        let errors = loop {
            let errors = player
                .events()
                .into_iter()
                .filter_map(Result::err)
                .collect::<Vec<_>>();
            if !errors.is_empty() {
                break errors;
            }
            assert!(began.elapsed() < Duration::from_secs(6));
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(
            errors
                .iter()
                .any(|error| error.contains("Indirect media sources")),
            "reference fixture must hit source policy: {errors:?}"
        );
        assert_eq!(player.decoded_frames(), 0);
        player.shutdown().unwrap();
        println!("NETWORK reference remote={remote} blocked before target activation");
    }

    let metadata = std::fs::metadata(&reference_path).unwrap();
    let stamp = jwm_video::resume::stamp(&metadata)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let preview = Command::new(env!("CARGO_BIN_EXE_jwm-video"))
        .args(["--thumbnail-worker", "0", &stamp])
        .arg(&reference_path)
        .stdin(Stdio::from(std::fs::File::open(&reference_path).unwrap()))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("OPENBLAS_NUM_THREADS", "1")
        .env("OMP_NUM_THREADS", "1")
        .output()
        .unwrap();
    assert!(
        !preview.status.success(),
        "reference thumbnail must be refused"
    );
    println!("NETWORK thumbnail reference blocked before target activation");
    use gtk::gio::prelude::*;
    let tls_url = format!("https://localhost:{}/video.mp4", ports["https"]);
    let untrusted = Engine::new(true).unwrap();
    untrusted.open_url(&tls_url).unwrap();
    let began = Instant::now();
    loop {
        if untrusted.events().iter().any(Result::is_err) {
            break;
        }
        assert!(began.elapsed() < Duration::from_secs(6));
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(untrusted.decoded_frames(), 0);
    untrusted.shutdown().unwrap();
    let database = gtk::gio::TlsFileDatabase::new(&cert).unwrap();
    gtk::gio::TlsBackend::default().set_default_database(Some(&database));
    let trusted = Engine::new(true).unwrap();
    trusted.set_software_decoding(true).unwrap();
    trusted.open_url(&tls_url).unwrap();
    let errors = until(&trusted, || trusted.decoded_frames() > 0);
    assert!(errors.is_empty(), "{errors:?}");
    println!("NETWORK HTTPS strict trusted fixture decoded; untrusted certificate refused");
    trusted.shutdown().unwrap();
    let engine = Engine::new(true).unwrap();
    engine.set_software_decoding(true).unwrap();
    engine.enable_resume(&root.join("state")).unwrap();
    let began = Instant::now();
    engine.open_url(&(base.clone() + "/video.mp4")).unwrap();
    let errors = until(&engine, || {
        engine.decoded_frames() > 0 && engine.is_seekable()
    });
    assert!(errors.is_empty(), "{errors:?}");
    println!(
        "NETWORK first_frame_ms={} duration={:?} seekable={}",
        began.elapsed().as_millis(),
        engine.stream_duration(),
        engine.is_seekable()
    );
    assert!(engine.is_remote());
    assert!(
        engine
            .stream_duration()
            .is_some_and(|d| (d - 4.).abs() < 0.1)
    );
    engine.pause().unwrap();
    until(&engine, || engine.is_paused());
    engine.seek(2.).unwrap();
    until(&engine, || (engine.position() - 2.).abs() < 0.1);
    assert!(engine.enqueue(std::slice::from_ref(&video)).is_err());
    engine.checkpoint().unwrap();
    assert!(engine.playback_history().unwrap().is_empty());
    let previous = engine.source_generation();
    engine.stop().unwrap();
    engine.play().unwrap();
    // A decoded preroll frame is not a playback acknowledgement.
    let mut first_playing_position = None;
    let errors = until(&engine, || {
        if engine.source_generation() == previous
            || engine.decoded_frames() == 0
            || engine.network_status() != "Playing"
        {
            return false;
        }
        let generation = engine.source_generation();
        let position = engine.position();
        let (first_generation, first_position) =
            *first_playing_position.get_or_insert((generation, position));
        if first_generation != generation {
            first_playing_position = Some((generation, position));
            return false;
        }
        position > first_position + 0.05
    });
    assert!(errors.is_empty(), "{errors:?}");
    assert_ne!(engine.source_generation(), previous);
    assert_eq!(engine.network_status(), "Playing");
    engine.open_url(&(base.clone() + "/live.ts")).unwrap();
    until(&engine, || engine.decoded_frames() > 0);
    println!(
        "NETWORK live duration={:?} seekable={}",
        engine.stream_duration(),
        engine.is_seekable()
    );
    assert!(engine.stream_duration().is_none());
    assert!(!engine.is_seekable());
    assert!(engine.seek(1.).is_err());
    let cancel = Instant::now();
    engine.cancel_network().unwrap();
    assert!(cancel.elapsed() < Duration::from_secs(1));
    let errors_before = Instant::now();
    engine.open_url(&(base.clone() + "/missing")).unwrap();
    let errors = loop {
        let events = engine
            .events()
            .into_iter()
            .filter_map(Result::err)
            .collect::<Vec<_>>();
        if !events.is_empty() {
            break events;
        }
        assert!(errors_before.elapsed() < Duration::from_secs(6));
        std::thread::sleep(Duration::from_millis(10));
    };
    println!(
        "NETWORK errors {errors:?} elapsed={:?}",
        errors_before.elapsed()
    );
    engine.open_url(&(base.clone() + "/stall")).unwrap();
    std::thread::sleep(Duration::from_millis(150));
    let cancel = Instant::now();
    engine.cancel_network().unwrap();
    println!("NETWORK stalled_cancel_ms={}", cancel.elapsed().as_millis());
    assert!(cancel.elapsed() < Duration::from_secs(1));
    for path in ["/redirect", "/playlist.m3u8"] {
        engine.open_url(&(base.clone() + path)).unwrap();
        let began = Instant::now();
        loop {
            let events = engine.events();
            if events.iter().any(Result::is_err) {
                break;
            }
            assert!(began.elapsed() < Duration::from_secs(8));
            std::thread::sleep(Duration::from_millis(10));
        }
        engine.cancel_network().unwrap();
    }
    let requests = std::fs::read_to_string(root.join("requests.jsonl")).unwrap();
    assert!(!requests.contains("/forbidden"));
    engine.open(&video).unwrap();
    until(&engine, || engine.decoded_frames() > 0);
    assert!(!engine.is_remote());
    engine.shutdown().unwrap();
    let _ = server.0.kill();
    let _ = server.0.wait();
    std::fs::remove_dir_all(root).unwrap();
}
