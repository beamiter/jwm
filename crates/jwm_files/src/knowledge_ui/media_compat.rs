//! Explicit, bounded compatibility materialization of one verified media file.
//! No source pathname is reopened. Forced single-file demuxers prevent playlist
//! autodetection; MOV external tracks are disabled and only file protocol is allowed.
use crate::remote_ssh;
use gtk4::gio::prelude::FileExt as _;
use gtk4::{gio, glib, prelude::*};
use jwm_file_core::PreviewVersion;
use std::{
    fs::{File, OpenOptions},
    io::Write,
    os::unix::{
        fs::{DirBuilderExt, FileExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

const MAX_BYTES: u64 = 512 * 1024 * 1024;
const MAX_SECONDS: f64 = 1800.0;
const MAX_TIME: Duration = Duration::from_secs(180);
const MAX_LOG: u64 = 64 * 1024;
static ACTIVE: AtomicBool = AtomicBool::new(false);

pub(super) enum Input {
    /// A regular descriptor already opened by the verified preview path.
    Local { input: File, name: PathBuf },
    /// Caller verifies the exact saved grant before and after preparation.
    Remote { uri: String, name: PathBuf },
}
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum OutputKind {
    Video,
    Audio,
}
/// Keep alive as long as the decoder uses the result. Drop removes all artifacts.
pub(super) struct Prepared {
    _scratch: Scratch,
    path: PathBuf,
}
impl Prepared {
    #[cfg(test)]
    pub(super) fn path(&self) -> &Path {
        &self.path
    }
    pub(super) fn uri(&self) -> String {
        gio::File::for_path(&self.path).uri().into()
    }
    pub(super) fn open(&self) -> Result<File, String> {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&self.path)
            .map_err(message)
    }
}
struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Result<Self, String> {
        let path = std::env::temp_dir().join(format!(
            "jwm-media-compat-{}",
            jwm_knowledge::markdown::new_id().map_err(message)?
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(message)?;
        Ok(Self(path))
    }
    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
struct Permit;
impl Permit {
    fn acquire() -> Result<Self, String> {
        ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| "已有媒体兼容转换正在运行，请稍后重试。".to_string())?;
        Ok(Self)
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        ACTIVE.store(false, Ordering::Release)
    }
}
struct CancelOnDrop {
    caller: gio::Cancellable,
    child: gio::Cancellable,
    handler: Option<gio::CancelledHandlerId>,
}
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.child.cancel();
        if let Some(handler) = self.handler.take() {
            self.caller.disconnect_cancelled(handler)
        }
    }
}

/// Cancel the supplied token on preview/source/window changes. Dropping this
/// future also cancels its private worker and kills its private process group.
pub(super) async fn prepare(
    input: Input,
    kind: OutputKind,
    cancel: &gio::Cancellable,
) -> Result<Prepared, String> {
    let child = gio::Cancellable::new();
    if cancel.is_cancelled() {
        child.cancel()
    }
    let watcher = child.clone();
    let handler = cancel.connect_cancelled(move |_| watcher.cancel());
    let guard = CancelOnDrop {
        caller: cancel.clone(),
        child: child.clone(),
        handler,
    };
    let result = glib::future_with_timeout(
        MAX_TIME + Duration::from_secs(5),
        gio::spawn_blocking(move || prepare_worker(input, kind, &child)),
    )
    .await;
    drop(guard);
    result
        .map_err(|_| "媒体兼容转换超时，已取消。".to_string())?
        .map_err(|_| "媒体兼容转换线程失败。".to_string())?
}
fn message(error: impl std::fmt::Display) -> String {
    error.to_string()
}
fn check(cancel: &gio::Cancellable, deadline: Instant) -> Result<(), String> {
    if cancel.is_cancelled() {
        Err("已取消媒体兼容转换。".into())
    } else if Instant::now() >= deadline {
        Err("媒体兼容转换达到时间上限。".into())
    } else {
        Ok(())
    }
}
fn demuxer(name: &Path) -> Result<&'static str, String> {
    let ext = name
        .extension()
        .and_then(|x| x.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "mov" | "m4v" | "m4a" | "3gp" | "3g2" => Ok("mov"),
        "mkv" | "webm" => Ok("matroska"),
        "avi" => Ok("avi"),
        "mpeg" | "mpg" | "vob" => Ok("mpeg"),
        "ts" | "m2ts" => Ok("mpegts"),
        "flv" => Ok("flv"),
        "wmv" | "wma" | "asf" => Ok("asf"),
        "ogg" | "ogv" | "opus" => Ok("ogg"),
        "wav" | "wave" => Ok("wav"),
        "flac" => Ok("flac"),
        "mp3" => Ok("mp3"),
        "aac" => Ok("aac"),
        "aiff" | "aif" => Ok("aiff"),
        _ => Err("此格式不在单文件兼容转换白名单内（不接受播放列表或外部引用）。".into()),
    }
}
enum Witness {
    Local {
        input: File,
        version: PreviewVersion,
    },
    Remote(remote_ssh::MediaReader),
}
impl Witness {
    fn verify(&self) -> Result<(), String> {
        match self {
            Self::Local { input, version } => {
                let now = PreviewVersion::from(&input.metadata().map_err(message)?);
                if &now == version {
                    Ok(())
                } else {
                    Err("原媒体文件在转换期间改变。".into())
                }
            }
            Self::Remote(reader) => reader.verify(),
        }
    }
    fn read_at(&self, offset: u64, bytes: &mut [u8]) -> Result<usize, String> {
        match self {
            Self::Local { input, .. } => input.read_at(bytes, offset).map_err(message),
            Self::Remote(reader) => reader.read_at(offset, bytes),
        }
    }
}
fn prepare_worker(
    input: Input,
    kind: OutputKind,
    cancel: &gio::Cancellable,
) -> Result<Prepared, String> {
    let _permit = Permit::acquire()?;
    let deadline = Instant::now() + MAX_TIME;
    check(cancel, deadline)?;
    let (witness, size, format) = match input {
        Input::Local { input, name } => {
            let format = demuxer(&name)?;
            let metadata = input.metadata().map_err(message)?;
            if !metadata.is_file() {
                return Err("兼容转换仅接受已验证的普通文件。".into());
            }
            let size = metadata.len();
            (
                Witness::Local {
                    input,
                    version: PreviewVersion::from(&metadata),
                },
                size,
                format,
            )
        }
        Input::Remote { uri, name } => {
            let format = demuxer(&name)?;
            let reader = remote_ssh::MediaReader::open(&uri, cancel)?;
            let size = reader.len()?;
            (Witness::Remote(reader), size, format)
        }
    };
    if size == 0 || size > MAX_BYTES {
        return Err("媒体大小超出兼容转换范围（最大 512 MiB）。".into());
    }
    witness.verify()?;
    let scratch = Scratch::new()?;
    let copied = scratch.file("input.media");
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&copied)
        .map_err(message)?;
    let mut buffer = vec![0; 64 * 1024];
    let mut offset = 0;
    while offset < size {
        check(cancel, deadline)?;
        let wanted = buffer.len().min((size - offset) as usize);
        let count = witness.read_at(offset, &mut buffer[..wanted])?;
        if count == 0 {
            return Err("原媒体提前结束，未发布兼容文件。".into());
        }
        output.write_all(&buffer[..count]).map_err(message)?;
        offset += count as u64;
    }
    output.sync_all().map_err(message)?;
    drop(output);
    witness.verify()?;
    let before = inspect(&scratch, &copied, format, cancel, deadline, "source")?;
    let source_duration = validate_duration(&before)?;
    let streams = before["streams"].as_array().ok_or("无法读取媒体流信息。")?;
    if !streams.iter().any(|s| {
        s["codec_type"]
            == if kind == OutputKind::Video {
                "video"
            } else {
                "audio"
            }
    }) {
        return Err("原文件不包含所需的音视频流。".into());
    }
    let partial = scratch.file("result.partial.mp4");
    let log = scratch.file("encode.log");
    let mut command = Command::new("/usr/bin/ffmpeg");
    command.args([
        "-nostdin",
        "-hide_banner",
        "-v",
        "error",
        "-xerror",
        "-max_alloc",
        "67108864",
        "-threads",
        "2",
        "-filter_threads",
        "1",
    ]);
    input_args(&mut command, &copied, format);
    command.args([
        "-map_metadata",
        "-1",
        "-map_metadata:s",
        "-1",
        "-map_chapters",
        "-1",
        "-sn",
        "-dn",
    ]);
    match kind {
        OutputKind::Video => {
            command.args(["-map","0:v:0","-map","0:a:0?","-vf","scale=w='min(1920,iw)':h='min(1080,ih)':force_original_aspect_ratio=decrease:force_divisible_by=2,format=yuv420p","-c:v","libx264","-preset","veryfast","-crf","23","-pix_fmt","yuv420p","-threads","2","-c:a","aac","-b:a","128k"]);
        }
        OutputKind::Audio => {
            command.args(["-map", "0:a:0", "-vn", "-c:a", "aac", "-b:a", "128k"]);
        }
    }
    command
        .args([
            "-t",
            "1801",
            "-movflags",
            "+faststart",
            "-write_tmcd",
            "0",
            "-f",
            "mp4",
            "-n",
        ])
        .arg(&partial);
    run(command, &log, None, &partial, cancel, deadline)?;
    let after = inspect(&scratch, &partial, "mov", cancel, deadline, "result")?;
    let result_duration = validate_duration(&after)?;
    if (result_duration - source_duration).abs() > (source_duration * 0.02).max(1.0) {
        return Err("转换后媒体时长不完整，未发布兼容文件。".into());
    }
    validate_output(&after, kind)?;
    check(cancel, deadline)?;
    witness.verify()?;
    check(cancel, deadline)?;
    let path = scratch.file(if kind == OutputKind::Video {
        "compatible.mp4"
    } else {
        "compatible.m4a"
    });
    std::fs::rename(&partial, &path).map_err(message)?;
    check(cancel, deadline)?;
    Ok(Prepared {
        _scratch: scratch,
        path,
    })
}
fn input_args(command: &mut Command, path: &Path, format: &str) {
    command.args([
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        format,
        "-f",
        format,
    ]);
    if format == "mov" {
        command.args(["-enable_drefs", "0", "-use_absolute_path", "0"]);
    }
    command.arg("-i").arg(path);
}
fn inspect(
    scratch: &Scratch,
    input: &Path,
    format: &str,
    cancel: &gio::Cancellable,
    deadline: Instant,
    label: &str,
) -> Result<serde_json::Value, String> {
    let json = scratch.file(&format!("{label}.json"));
    let log = scratch.file(&format!("{label}.log"));
    let mut command = Command::new("/usr/bin/ffprobe");
    command.args(["-v", "error", "-max_alloc", "67108864"]);
    input_args(&mut command, input, format);
    command.args([
        "-show_entries",
        "format=duration:stream=codec_type,codec_name,pix_fmt,width,height",
        "-of",
        "json",
    ]);
    run(
        command,
        &log,
        Some(&json),
        &json,
        cancel,
        deadline.min(Instant::now() + Duration::from_secs(20)),
    )?;
    let data = std::fs::read(&json).map_err(message)?;
    if data.len() > MAX_LOG as usize {
        return Err("媒体信息超出限制。".into());
    }
    serde_json::from_slice(&data).map_err(message)
}
fn validate_duration(probe: &serde_json::Value) -> Result<f64, String> {
    let duration = probe["format"]["duration"]
        .as_str()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0 && *v <= MAX_SECONDS)
        .ok_or("媒体时长无法核对或超过 30 分钟转换上限。")?;
    Ok(duration)
}
fn validate_output(probe: &serde_json::Value, kind: OutputKind) -> Result<(), String> {
    let streams = probe["streams"].as_array().ok_or("兼容输出没有媒体流。")?;
    let video = streams
        .iter()
        .filter(|s| s["codec_type"] == "video")
        .collect::<Vec<_>>();
    let audio = streams
        .iter()
        .filter(|s| s["codec_type"] == "audio")
        .collect::<Vec<_>>();
    if streams
        .iter()
        .any(|s| s["codec_type"] != "video" && s["codec_type"] != "audio")
        || (kind == OutputKind::Video
            && (video.len() != 1
                || video[0]["codec_name"] != "h264"
                || video[0]["pix_fmt"] != "yuv420p"))
        || audio.iter().any(|s| s["codec_name"] != "aac")
        || (kind == OutputKind::Audio && (audio.len() != 1 || !video.is_empty()))
    {
        return Err("兼容输出编码核对失败。".into());
    }
    Ok(())
}
fn run(
    mut command: Command,
    log: &Path,
    stdout: Option<&Path>,
    output: &Path,
    cancel: &gio::Cancellable,
    deadline: Instant,
) -> Result<(), String> {
    check(cancel, deadline)?;
    // FFmpeg's linked BLAS/OpenMP libraries otherwise eagerly reserve many
    // worker stacks before codec thread limits take effect.
    command
        .env("OPENBLAS_NUM_THREADS", "1")
        .env("OMP_NUM_THREADS", "1")
        .env("MKL_NUM_THREADS", "1");
    let log_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(log)
        .map_err(message)?;
    command.stdin(Stdio::null()).stderr(Stdio::from(log_file));
    if let Some(path) = stdout {
        command.stdout(Stdio::from(
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .map_err(message)?,
        ));
    } else {
        command.stdout(Stdio::null());
    }
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let size = libc::rlimit {
                rlim_cur: MAX_BYTES,
                rlim_max: MAX_BYTES,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &size) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let memory = libc::rlimit {
                rlim_cur: 2 * 1024 * 1024 * 1024,
                rlim_max: 2 * 1024 * 1024 * 1024,
            };
            if libc::setrlimit(libc::RLIMIT_AS, &memory) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().map_err(message)?;
    loop {
        let limit = if stdout.is_some() { MAX_LOG } else { MAX_BYTES };
        let failed = check(cancel, deadline).err().or_else(|| {
            if std::fs::metadata(log).is_ok_and(|m| m.len() > MAX_LOG)
                || std::fs::metadata(output).is_ok_and(|m| m.len() > limit)
            {
                Some("媒体转换输出超出限制。".into())
            } else {
                None
            }
        });
        if let Some(error) = failed {
            stop(&mut child);
            return Err(error);
        }
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => {
                #[cfg(test)]
                eprintln!(
                    "compat diagnostic: {}",
                    std::fs::read_to_string(log).unwrap_or_default()
                );
                return Err("媒体工具无法安全转换此单文件格式。".into());
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(error) => {
                stop(&mut child);
                return Err(message(error));
            }
        }
    }
    if std::fs::metadata(output).map_err(message)?.len() == 0 {
        return Err("媒体工具没有生成完整输出。".into());
    }
    check(cancel, deadline)
}
fn stop(child: &mut std::process::Child) {
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    };
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    fn fixture() -> (Scratch, PathBuf) {
        let scratch = Scratch::new().unwrap();
        let path = scratch.file("source.avi");
        let output = Command::new("/usr/bin/ffmpeg")
            .args([
                "-nostdin",
                "-hide_banner",
                "-v",
                "error",
                "-threads",
                "1",
                "-filter_threads",
                "1",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x90:rate=10",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=44100",
                "-t",
                "1",
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-c:v",
                "ffv1",
                "-pix_fmt",
                "yuv420p10le",
                "-c:a",
                "pcm_s16le",
                "-threads",
                "1",
                "-n",
            ])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        (scratch, path)
    }
    #[test]
    fn native_ten_bit_video_and_pcm_audio_produce_verified_compatible_outputs_and_cleanup() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let (_fixture, path) = fixture();
        let cancel = gio::Cancellable::new();
        let prepared = prepare_worker(
            Input::Local {
                input: File::open(&path).unwrap(),
                name: path.clone(),
            },
            OutputKind::Video,
            &cancel,
        )
        .unwrap();
        let private = prepared.path().parent().unwrap().to_path_buf();
        assert!(prepared.open().unwrap().metadata().unwrap().len() > 0);
        let probe = inspect(
            &prepared._scratch,
            prepared.path(),
            "mov",
            &cancel,
            Instant::now() + Duration::from_secs(20),
            "test-video",
        )
        .unwrap();
        validate_output(&probe, OutputKind::Video).unwrap();
        let streams = probe["streams"].as_array().unwrap();
        assert_eq!(streams.len(), 2);
        assert!(
            streams
                .iter()
                .any(|s| s["codec_name"] == "h264" && s["pix_fmt"] == "yuv420p")
        );
        assert!(streams.iter().any(|s| s["codec_name"] == "aac"));
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(
                &std::fs::metadata(&private).unwrap().permissions()
            ) & 0o777,
            0o700
        );
        drop(prepared);
        assert!(!private.exists());
        let high10 = _fixture.file("high10.mp4");
        let encoded = Command::new("/usr/bin/ffmpeg")
            .args([
                "-nostdin",
                "-hide_banner",
                "-v",
                "error",
                "-filter_threads",
                "1",
                "-i",
            ])
            .arg(&path)
            .args([
                "-map",
                "0:v:0",
                "-map",
                "0:a:0",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p10le",
                "-threads",
                "1",
                "-c:a",
                "aac",
                "-timecode",
                "00:00:00:00",
                "-n",
            ])
            .arg(&high10)
            .output()
            .unwrap();
        assert!(
            encoded.status.success(),
            "{}",
            String::from_utf8_lossy(&encoded.stderr)
        );
        let original = inspect(
            &_fixture,
            &high10,
            "mov",
            &cancel,
            Instant::now() + Duration::from_secs(20),
            "high10-source",
        )
        .unwrap();
        assert!(
            original["streams"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["codec_name"] == "h264" && s["pix_fmt"] == "yuv420p10le")
        );
        assert!(
            original["streams"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["codec_type"] == "data")
        );
        let compatible = prepare_worker(
            Input::Local {
                input: File::open(&high10).unwrap(),
                name: high10,
            },
            OutputKind::Video,
            &cancel,
        )
        .unwrap();
        let normalized = inspect(
            &compatible._scratch,
            compatible.path(),
            "mov",
            &cancel,
            Instant::now() + Duration::from_secs(20),
            "high10-normalized",
        )
        .unwrap();
        validate_output(&normalized, OutputKind::Video).unwrap();
        assert!(
            normalized["streams"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s["codec_type"] != "data")
        );
        assert!(
            normalized["streams"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["pix_fmt"] == "yuv420p")
        );
        let audio = prepare_worker(
            Input::Local {
                input: File::open(&path).unwrap(),
                name: path.clone(),
            },
            OutputKind::Audio,
            &cancel,
        )
        .unwrap();
        let probe = inspect(
            &audio._scratch,
            audio.path(),
            "mov",
            &cancel,
            Instant::now() + Duration::from_secs(20),
            "test-audio",
        )
        .unwrap();
        validate_output(&probe, OutputKind::Audio).unwrap();
        assert_eq!(probe["streams"].as_array().unwrap().len(), 1);
    }
    #[test]
    fn unsafe_or_disguised_playlists_cannot_contact_network_and_fail_without_publication() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        for name in ["x.m3u8", "x.m3u", "x.ffconcat", "x.sdp", "x.mpd"] {
            assert!(demuxer(Path::new(name)).is_err())
        }
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let scratch = Scratch::new().unwrap();
        let path = scratch.file("disguised.mp4");
        std::fs::write(
            &path,
            format!(
                "#EXTM3U\n#EXTINF:1,\nhttp://{}/forbidden.ts\n",
                listener.local_addr().unwrap()
            ),
        )
        .unwrap();
        let result = prepare_worker(
            Input::Local {
                input: File::open(&path).unwrap(),
                name: path,
            },
            OutputKind::Video,
            &gio::Cancellable::new(),
        );
        assert!(result.is_err());
        assert!(matches!(listener.accept(),Err(e) if e.kind()==std::io::ErrorKind::WouldBlock));
    }
    #[test]
    fn cancellation_kills_private_encoder_group_and_scratch_drop_removes_partial_artifact() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let scratch = Scratch::new().unwrap();
        let dir = scratch.0.clone();
        let output = scratch.file("partial.mp4");
        let log = scratch.file("log");
        let cancel = gio::Cancellable::new();
        let watcher = cancel.clone();
        let thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            watcher.cancel()
        });
        let mut command = Command::new("/usr/bin/ffmpeg");
        command
            .args([
                "-nostdin",
                "-hide_banner",
                "-v",
                "error",
                "-re",
                "-f",
                "lavfi",
                "-i",
                "color=size=64x64:rate=5",
                "-t",
                "30",
                "-c:v",
                "libx264",
                "-threads",
                "1",
                "-f",
                "mp4",
            ])
            .arg(&output);
        let started = Instant::now();
        assert!(
            run(
                command,
                &log,
                None,
                &output,
                &cancel,
                Instant::now() + Duration::from_secs(10)
            )
            .is_err()
        );
        thread.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(3));
        drop(scratch);
        assert!(!dir.exists());
        assert!(!ACTIVE.load(Ordering::Acquire));
    }
    #[test]
    fn duration_limits_and_changed_pinned_version_are_rejected() {
        assert!(validate_duration(&serde_json::json!({"format":{"duration":"1801"}})).is_err());
        assert!(validate_duration(&serde_json::json!({"format":{"duration":"NaN"}})).is_err());
        let scratch = Scratch::new().unwrap();
        let path = scratch.file("source.wav");
        std::fs::write(&path, b"first").unwrap();
        let input = File::open(&path).unwrap();
        let version = PreviewVersion::from(&input.metadata().unwrap());
        let witness = Witness::Local { input, version };
        std::fs::write(&path, b"changed-size").unwrap();
        assert!(witness.verify().is_err());
    }
}
