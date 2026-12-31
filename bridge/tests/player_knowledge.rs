use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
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

// Failure-only evidence from the isolated native fixture. Never change the
// window search or the playback gate based on this snapshot.
const WINDOW_PROBE_LIMIT: usize = 24;
const WINDOW_PROBE_BYTES: u64 = 64 * 1024;

fn probe_window_command(deadline: Instant, program: &str, args: &[&str]) -> Option<String> {
    let remaining = deadline.checked_duration_since(Instant::now())?;
    let seconds = remaining.min(Duration::from_millis(250)).as_secs_f64();
    if seconds < 0.001 {
        return None;
    }
    // GNU timeout is already part of the Linux native test environment.
    // Bound time and retained output; never send a signal to the player.
    let mut child = Command::new("timeout")
        .args(["--kill-after=0.1s", &format!("{seconds:.3}s"), program])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .map(|stdout| stdout.take(WINDOW_PROBE_BYTES + 1).read_to_end(&mut bytes));
    let status = child.wait().ok()?;
    if !read.is_some_and(|result| result.is_ok())
        || !status.success()
        || bytes.len() as u64 > WINDOW_PROBE_BYTES
    {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn probe_window_ids(tree: &str) -> (Vec<u64>, usize) {
    let mut ids = Vec::new();
    let mut omitted = 0;
    for line in tree.lines() {
        let Some(token) = line.split_whitespace().next() else {
            continue;
        };
        let Some(id) = token
            .strip_prefix("0x")
            .and_then(|hex| u64::from_str_radix(hex, 16).ok())
            .filter(|&id| id != 0)
        else {
            continue;
        };
        if ids.contains(&id) {
            continue;
        }
        if ids.len() == WINDOW_PROBE_LIMIT {
            omitted += 1;
        } else {
            ids.push(id);
        }
    }
    (ids, omitted)
}

fn probe_owned_pids(root: u32) -> Vec<u32> {
    let mut pids = vec![root];
    let mut index = 0;
    while index < pids.len() && pids.len() < WINDOW_PROBE_LIMIT {
        let pid = pids[index];
        index += 1;
        let Ok(file) = File::open(format!("/proc/{pid}/task/{pid}/children")) else {
            continue;
        };
        let mut children = String::new();
        if file.take(4097).read_to_string(&mut children).is_err() || children.len() > 4096 {
            continue;
        }
        for child in children
            .split_whitespace()
            .filter_map(|v| v.parse::<u32>().ok())
        {
            if !pids.contains(&child) {
                pids.push(child);
                if pids.len() == WINDOW_PROBE_LIMIT {
                    break;
                }
            }
        }
    }
    pids
}

fn probe_window_names(properties: &str) -> Option<(&str, &str)> {
    let value = properties
        .lines()
        .find_map(|line| line.strip_prefix("WM_CLASS = "))?;
    let (instance, class) = value
        .strip_prefix('"')?
        .strip_suffix('"')?
        .split_once("\", \"")?;
    if instance.contains(['"', '\\']) || class.contains(['"', '\\']) {
        return None;
    }
    Some((instance, class))
}

fn probe_window_properties(properties: &str) -> (Option<u32>, Option<[bool; 2]>) {
    let pid = properties
        .lines()
        .find_map(|line| line.strip_prefix("_NET_WM_PID = "))
        .and_then(|value| value.trim().parse().ok());
    let class = probe_window_names(properties)
        .map(|(instance, class)| [instance == "jwm-player", class == "jwm-player"]);
    (pid, class)
}

fn probe_class_categories(properties: &str) -> Option<[&'static str; 2]> {
    fn category(value: &str) -> &'static str {
        match value {
            "jwm-player" => "jwm-player",
            "mpv" => "mpv",
            "MPV" => "MPV",
            _ => "other",
        }
    }
    probe_window_names(properties).map(|(instance, class)| [category(instance), category(class)])
}

fn probe_proc_identity(stat: &str) -> Option<(u32, u64)> {
    // The command name can contain both spaces and parentheses. The kernel
    // fields after the final closing parenthesis begin at state (field 3).
    let (_, fields) = stat.rsplit_once(") ")?;
    let mut fields = fields.split_whitespace();
    let parent = fields.nth(1)?.parse().ok()?;
    let start = fields.nth(17)?.parse().ok()?;
    Some((parent, start))
}

fn probe_decoder_start(pid: u32, parent: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (actual_parent, start) = probe_proc_identity(&stat)?;
    let exe = fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    // Read only the local fixture process witness, never record the path.
    if actual_parent != parent || exe.file_name()? != "mpv" {
        return None;
    }
    Some(start)
}

fn probe_map_state(stats: &str) -> Option<&'static str> {
    match stats
        .lines()
        .find_map(|line| line.trim().strip_prefix("Map State: "))
    {
        Some("IsViewable") => Some("viewable"),
        Some("IsUnviewable") => Some("unviewable"),
        Some("IsUnMapped") => Some("unmapped"),
        _ => None,
    }
}

fn report_window_timeout(player_pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(3);
    let pids = probe_owned_pids(player_pid);
    let decoder_candidates: Vec<_> = pids
        .iter()
        .skip(1)
        .filter_map(|&pid| probe_decoder_start(pid, player_pid).map(|start| (pid, start)))
        .collect();
    let Some(tree) = probe_window_command(deadline, "xwininfo", &["-root", "-tree"]) else {
        eprintln!(
            "JWM_KNOWLEDGE_WINDOW_TRACE {}",
            json!({"tree_available": false})
        );
        return;
    };
    let (ids, omitted) = probe_window_ids(&tree);
    let retained = ids.len();
    let mut windows = Vec::new();
    let mut unknown = 0;
    let mut examined = 0;
    for id in ids {
        if Instant::now() >= deadline {
            break;
        }
        examined += 1;
        let hex = format!("0x{id:x}");
        let props = probe_window_command(
            deadline,
            "xprop",
            &["-notype", "-id", &hex, "_NET_WM_PID", "WM_CLASS"],
        );
        let Some((pid, class)) = props.as_deref().map(probe_window_properties) else {
            unknown += 1;
            continue;
        };
        // A matching PID is only a witness, not proof of ownership. Unknown
        // windows are counted, not disclosed. Include expected-class windows
        // even if PID is absent, to distinguish the exact query from ownership.
        let matched_pid = pid.filter(|pid| pids.contains(pid));
        if matched_pid.is_none() && !class.is_some_and(|v| v[0] || v[1]) {
            unknown += 1;
            continue;
        }
        let stats = probe_window_command(deadline, "xwininfo", &["-id", &hex, "-stats"]);
        let exact_decoder = match decoder_candidates.as_slice() {
            [(decoder, start)] => {
                pid == Some(*decoder) && probe_decoder_start(*decoder, player_pid) == Some(*start)
            }
            _ => false,
        };
        windows.push(json!({
            "id": id,
            "pid_matches_exact_decoder_start": exact_decoder,
            "class_categories": props.as_deref().and_then(probe_class_categories),
            "pid_matches_player_tree": matched_pid.is_some(),
            "expected_instance_and_class": class,
            "map_state": stats.as_deref().and_then(probe_map_state),
        }));
    }
    eprintln!(
        "JWM_KNOWLEDGE_WINDOW_TRACE {}",
        json!({"tree_available": true, "examined": examined, "omitted_tree_rows": omitted, "unexamined_retained": retained - examined,
               "unknown": unknown, "windows": windows, "pid_candidates": pids.len(),
               "direct_mpv_candidates": decoder_candidates.len(),
               "deadline_exhausted": Instant::now() >= deadline})
    );
}

#[test]
fn window_timeout_probe_parses_only_bounded_numeric_ids() {
    let tree = "xwininfo: Window id: 0xff (the root window)\n  0x0 (none)\n   0x20 title withheld\n   0x20 repeated\n";
    let tree = format!(
        "{tree}{}",
        (0x30..0x60)
            .map(|id| format!("   0x{id:x} private name\n"))
            .collect::<String>()
    );
    let (ids, omitted) = probe_window_ids(&tree);
    assert_eq!(ids.len(), WINDOW_PROBE_LIMIT);
    assert_eq!(ids[0], 0x20);
    assert_eq!(omitted, 25);
}

#[test]
fn window_timeout_probe_never_returns_arbitrary_property_text() {
    assert_eq!(
        probe_window_properties("_NET_WM_PID = 42\nWM_CLASS = \"jwm-player\", \"other\"\n"),
        (Some(42), Some([true, false]))
    );
    assert_eq!(
        probe_window_properties("WM_CLASS = \"other\", \"jwm-player\"\n"),
        (None, Some([false, true]))
    );
    assert_eq!(
        probe_window_properties("_NET_WM_PID: not found.\nWM_CLASS = \"x\\\"y\", \"other\""),
        (None, None)
    );
    assert_eq!(
        probe_map_state("  Map State: IsUnviewable\n"),
        Some("unviewable")
    );
    assert_eq!(probe_map_state("Map State: unknown private text\n"), None);
}

#[test]
fn window_timeout_probe_distinguishes_decoder_identity_and_known_classes() {
    assert_eq!(
        probe_class_categories("WM_CLASS = \"jwm-player\", \"mpv\""),
        Some(["jwm-player", "mpv"])
    );
    assert_eq!(
        probe_class_categories("WM_CLASS = \"private text\", \"MPV\""),
        Some(["other", "MPV"])
    );
    let stat = format!(
        "42 (a name ) nested) S 19 {} 12345 0",
        (0..17).map(|_| "0").collect::<Vec<_>>().join(" ")
    );
    assert_eq!(probe_proc_identity(&stat), Some((19, 12345)));
    assert_eq!(probe_proc_identity("42 (short) S 19"), None);
    let current = fs::read_to_string("/proc/self/stat").unwrap();
    assert!(probe_proc_identity(&current).is_some_and(|(_, start)| start > 0));
    assert_eq!(probe_decoder_start(std::process::id(), 0), None);
}

#[test]
fn window_timeout_probe_bounds_subprocess_output_and_failure() {
    let deadline = || Instant::now() + Duration::from_secs(3);
    assert_eq!(
        probe_window_command(deadline(), "printf", &["known"]),
        Some("known".into())
    );
    assert_eq!(probe_window_command(deadline(), "false", &[]), None);
    assert_eq!(
        probe_window_command(deadline(), "head", &["-c", "65537", "/dev/zero"]),
        None
    );
    assert_eq!(probe_window_command(deadline(), "sleep", &["2"]), None);
    assert_eq!(probe_window_command(Instant::now(), "true", &[]), None);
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
            let output = String::from_utf8(window.stdout).unwrap();
            let ids: Vec<_> = output.lines().collect();
            assert_eq!(
                ids.len(),
                1,
                "the exact instance query must identify one window"
            );
            break ids[0].to_owned();
        }
        if Instant::now() >= deadline {
            report_window_timeout(player.0.id());
            panic!("native player window did not appear");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let player_pid = player.0.id();
    let window_hex = format!(
        "0x{:x}",
        window.parse::<u64>().expect("numeric X11 window ID")
    );
    let exact_decoder_window = |expected: Option<(u32, u64)>| {
        let output = probe_window_command(
            Instant::now() + Duration::from_secs(1),
            "xprop",
            &["-notype", "-id", &window_hex, "_NET_WM_PID", "WM_CLASS"],
        )
        .expect("read exact native window identity");
        let (pid, class) = probe_window_properties(&output);
        assert!(
            class.is_some_and(|names| names[0]),
            "exact native instance changed"
        );
        let pid = pid.expect("native decoder window PID");
        let start = probe_decoder_start(pid, player_pid)
            .expect("window belongs to the actual direct mpv decoder");
        if let Some(previous) = expected {
            assert_eq!((pid, start), previous, "native decoder identity changed");
        }
        (pid, start)
    };
    let decoder_window = exact_decoder_window(None);
    // This exceeds the remaining entire file, so an alive player has looped the verified range.
    std::thread::sleep(Duration::from_secs(4));
    assert!(
        player.0.try_wait().unwrap().is_none(),
        "player did not keep playing the saved range"
    );
    exact_decoder_window(Some(decoder_window));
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
