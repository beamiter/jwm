use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let epoch = SystemTime::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!(
            "jwm-player-knowledge-{}-{epoch}",
            std::process::id()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn witness(file: &File) -> String {
    let m = file.metadata().unwrap();
    [
        m.dev(),
        m.ino(),
        m.size(),
        m.mtime() as u64,
        m.mtime_nsec() as u64,
        m.ctime() as u64,
        m.ctime_nsec() as u64,
    ]
    .into_iter()
    .flat_map(u64::to_le_bytes)
    .map(|byte| format!("{byte:02x}"))
    .collect()
}

fn player(option: &str, file: &File, version: &str) -> Command {
    let fd = file.as_raw_fd();
    assert!(fd >= 3);
    let mut command = Command::new(env!("CARGO_BIN_EXE_jwm-player"));
    command.args([option, &fd.to_string(), version]);
    // SAFETY: the freshly opened fixture stays live until the child starts.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
}

fn inspect(file: &File, path: &Path, version: &str) -> Output {
    player("--inspect-knowledge-media", file, version)
        .arg("--")
        .arg(path)
        .output()
        .unwrap()
}

fn wav(path: &Path) {
    let bytes = 2 * 8_000 * 4_u32;
    let mut wav = File::create(path).unwrap();
    wav.write_all(b"RIFF").unwrap();
    wav.write_all(&(36 + bytes).to_le_bytes()).unwrap();
    wav.write_all(b"WAVEfmt \x10\0\0\0\x01\0\x01\0").unwrap();
    wav.write_all(&8_000_u32.to_le_bytes()).unwrap();
    wav.write_all(&16_000_u32.to_le_bytes()).unwrap();
    wav.write_all(b"\x02\0\x10\0data").unwrap();
    wav.write_all(&bytes.to_le_bytes()).unwrap();
    wav.write_all(&vec![0; bytes as usize]).unwrap();
}

#[test]
fn verified_inspection_reads_only_the_pinned_regular_file() {
    if Command::new("mpv").arg("--version").output().is_err() {
        eprintln!("skipped: mpv is unavailable");
        return;
    }
    let fixture = Fixture::new();
    let display = fixture
        .0
        .join(OsString::from_vec(b"clip-\xff.wav".to_vec()));
    wav(&display);
    let input = File::open(&display).unwrap();
    let held = fixture.0.join("held.wav");
    fs::rename(&display, &held).unwrap();
    fs::write(&display, b"this displayed path is a decoy").unwrap();
    let version = witness(&input);
    let output = inspect(&input, &display, &version);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({"duration_ns": 4_000_000_000_u64, "audio_tracks": 1, "subtitle_tracks": 0})
    );

    let write = OpenOptions::new().append(true).open(&held).unwrap();
    (&write).write_all(b"new revision").unwrap();
    let stale = inspect(&input, &display, &version);
    assert!(!stale.status.success());
    assert!(stale.stdout.is_empty());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("has changed"));

    let writable = inspect(&write, &display, &witness(&write));
    assert!(!writable.status.success());
    assert!(String::from_utf8_lossy(&writable.stderr).contains("read-only"));
    let directory = File::open(&fixture.0).unwrap();
    assert!(
        !inspect(&directory, &display, &witness(&directory))
            .status
            .success()
    );

    let playlist = fixture.0.join("reference.wav");
    fs::write(&playlist, format!("#EXTM3U\n{}\n", held.display())).unwrap();
    let playlist = File::open(&playlist).unwrap();
    let reference = inspect(&playlist, &display, &witness(&playlist));
    assert!(!reference.status.success());
    assert!(reference.stdout.is_empty());
}

struct Player(Child);

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn native_verified_range_plays_on_x11() {
    if std::env::var_os("JWM_TEST_NATIVE_KNOWLEDGE_PLAYER").is_none() {
        eprintln!("skipped: set JWM_TEST_NATIVE_KNOWLEDGE_PLAYER=1 under Xvfb");
        return;
    }
    let fixture = Fixture::new();
    let media = fixture.0.join("saved.mkv");
    let subtitle_a = fixture.0.join("a.srt");
    let subtitle_b = fixture.0.join("b.srt");
    fs::write(&subtitle_a, "1\n00:00:00,000 --> 00:00:03,000\nFirst\n").unwrap();
    fs::write(&subtitle_b, "1\n00:00:00,000 --> 00:00:03,000\nSecond\n").unwrap();
    let output = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x200:rate=25",
        ])
        .arg("-i")
        .arg(subtitle_a)
        .arg("-i")
        .arg(subtitle_b)
        .args([
            "-map", "0:v", "-map", "1:s", "-map", "2:s", "-t", "4", "-c:v", "mpeg4", "-c:s", "srt",
        ])
        .arg(&media)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let input = File::open(&media).unwrap();
    fs::remove_file(&media).unwrap();
    let version = witness(&input);
    let inspection = inspect(&input, &media, &version);
    assert!(
        inspection.status.success(),
        "{}",
        String::from_utf8_lossy(&inspection.stderr)
    );
    let timeline = serde_json::from_slice::<Value>(&inspection.stdout).unwrap();
    assert_eq!(timeline["subtitle_tracks"], 2);
    let anchor = json!({
        "version": 1,
        "timeline": timeline,
        "selection": {"range": {"start_ns": 1_120_000_000_u64, "end_ns": 2_400_000_000_u64}},
        "tracks": {"audio": null, "subtitles": 1}
    });
    let mut player = Player(
        player("--knowledge-media", &input, &version)
            .env("JWM_TEST_KNOWLEDGE_SEEK_TRACE", "1")
            .arg(anchor.to_string())
            .arg("--")
            .arg(&media)
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(8);
    let window = loop {
        assert!(
            player.0.try_wait().unwrap().is_none(),
            "player exited before opening a native window"
        );
        let window = Command::new("xdotool")
            .args(["search", "--onlyvisible", "--classname", "^jwm-player$"])
            .output()
            .unwrap();
        if window.status.success() {
            break String::from_utf8(window.stdout)
                .unwrap()
                .lines()
                .next()
                .unwrap()
                .to_owned();
        }
        assert!(
            Instant::now() < deadline,
            "native player window did not appear"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    // This exceeds the remaining entire file, so an alive player has looped the verified range.
    std::thread::sleep(Duration::from_secs(4));
    assert!(
        player.0.try_wait().unwrap().is_none(),
        "player did not keep playing the saved range"
    );
    assert!(
        Command::new("xdotool")
            .args(["windowclose", &window])
            .status()
            .unwrap()
            .success()
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        if let Some(status) = player.0.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "closing the native window did not release the player"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}
