//! Explicit microphone capture into a private, temporary WAV attachment.
//! Creating a Recording is the only operation that starts microphone access.
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, Sender, TryRecvError},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_DURATION: Duration = Duration::from_secs(300);
const MAX_BYTES: u64 = 32 * 1024 * 1024;
const STOP_GRACE: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(40);

enum Request {
    Stop,
    Cancel,
}

pub(crate) struct Recording {
    directory: PrivateDirectory,
    requests: Sender<Request>,
    result: Receiver<Result<PathBuf, String>>,
    worker: Option<JoinHandle<()>>,
    started: Instant,
    stopping: bool,
    delivered: bool,
}

impl Recording {
    /// An idle recording session for UI tests. It never opens an input device.
    #[cfg(all(test, feature = "accessibility"))]
    pub(crate) fn fixture() -> Self {
        let directory = PrivateDirectory::create().unwrap();
        let (requests, incoming) = mpsc::channel();
        let (outgoing, result) = mpsc::channel();
        let worker = thread::spawn(move || {
            let _ = incoming.recv();
            let _ = outgoing.send(Err("模拟录音已结束。".into()));
        });
        Self {
            directory,
            requests,
            result,
            worker: Some(worker),
            started: Instant::now(),
            stopping: false,
            delivered: false,
        }
    }

    pub(crate) fn start() -> Result<Self, String> {
        let directory = PrivateDirectory::create()
            .map_err(|error| format!("无法创建私有录音临时目录：{error}"))?;
        let path = directory.0.join("语音便签.wav");
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|error| format!("无法创建录音文件：{error}"))?;
        let child = ChildGuard(Some(spawn_recorder(&path)?));
        let (requests, incoming) = mpsc::channel();
        let (outgoing, result) = mpsc::channel();
        let started = Instant::now();
        let worker = thread::Builder::new()
            .name("jwm-notes-recording".into())
            .spawn(move || {
                let result = monitor(child, incoming, &path, started);
                if result.is_err() {
                    let _ = fs::remove_file(&path);
                }
                let _ = outgoing.send(result);
            })
            .map_err(|error| format!("无法启动录音监控：{error}"))?;
        Ok(Self {
            directory,
            requests,
            result,
            worker: Some(worker),
            started,
            stopping: false,
            delivered: false,
        })
    }

    /// Ask the recorder to close its WAV header before handing it to import.
    pub(crate) fn request_stop(&mut self) {
        if !self.stopping && !self.delivered {
            self.stopping = true;
            let _ = self.requests.send(Request::Stop);
        }
    }

    /// The returned path remains owned by this Recording until it is dropped.
    /// Keep the object alive until descriptor-pinned attachment import finishes.
    pub(crate) fn poll(&mut self) -> Result<Option<PathBuf>, String> {
        if self.delivered {
            return Ok(None);
        }
        match self.result.try_recv() {
            Ok(result) => {
                self.delivered = true;
                self.stopping = true;
                if result.is_err() {
                    self.directory.clean();
                }
                result.map(Some)
            }
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => {
                self.delivered = true;
                self.directory.clean();
                Err("录音监控意外退出，未修改笔记。".into())
            }
        }
    }

    pub(crate) fn status(&self) -> String {
        if self.delivered {
            return "录音已结束".into();
        }
        if self.finishing() {
            return "正在结束录音并保存 WAV…".into();
        }
        let seconds = self.started.elapsed().as_secs().min(MAX_DURATION.as_secs());
        format!("正在录音 {:02}:{:02} / 05:00", seconds / 60, seconds % 60)
    }

    pub(crate) fn finishing(&self) -> bool {
        self.stopping || self.started.elapsed() >= MAX_DURATION
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let _ = self.requests.send(Request::Cancel);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.directory.clean();
    }
}

struct PrivateDirectory(PathBuf);
impl PrivateDirectory {
    fn create() -> std::io::Result<Self> {
        let mut random = File::open("/dev/urandom")?;
        for _ in 0..16 {
            let mut bytes = [0_u8; 16];
            random.read_exact(&mut bytes)?;
            let name: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            let path = std::env::temp_dir().join(format!("jwm-notes-recording-{name}"));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "无法分配录音临时目录",
        ))
    }
    fn clean(&self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
impl Drop for PrivateDirectory {
    fn drop(&mut self) {
        self.clean();
    }
}

struct ChildGuard(Option<Child>);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn spawn_recorder(path: &Path) -> Result<Child, String> {
    // PulseAudio also covers the PipeWire PulseAudio compatibility server.
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg
        .args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "pulse",
            "-i",
            "default",
            "-t",
            "300",
            "-ac",
            "1",
            "-ar",
            "16000",
            "-c:a",
            "pcm_s16le",
            "-fs",
            "33554432",
            "-f",
            "wav",
        ])
        .arg(path);
    match spawn_limited(&mut ffmpeg) {
        Ok(child) => Ok(child),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut arecord = Command::new("arecord");
            arecord
                .args([
                    "-q", "-t", "wav", "-f", "S16_LE", "-r", "16000", "-c", "1", "-d", "300",
                ])
                .arg(path);
            spawn_limited(&mut arecord).map_err(|error| {
                format!("无法启动录音。请安装支持 PulseAudio 的 ffmpeg 或 ALSA arecord：{error}")
            })
        }
        Err(error) => Err(format!("无法启动录音：{error}")),
    }
}

fn spawn_limited(command: &mut Command) -> std::io::Result<Child> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let parent = std::process::id() as libc::pid_t;
    // These operations are async-signal-safe and allocate no memory after fork.
    unsafe {
        command.pre_exec(move || {
            let limit = libc::rlimit {
                rlim_cur: MAX_BYTES as libc::rlim_t,
                rlim_max: MAX_BYTES as libc::rlim_t,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            #[cfg(target_os = "linux")]
            {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::ECANCELED));
                }
            }
            Ok(())
        });
    }
    command.spawn()
}

fn monitor(
    mut guard: ChildGuard,
    requests: Receiver<Request>,
    path: &Path,
    started: Instant,
) -> Result<PathBuf, String> {
    let mut stopping = None;
    let child = guard.0.as_mut().ok_or("录音进程未启动。")?;
    loop {
        match requests.try_recv() {
            Ok(Request::Cancel) | Err(TryRecvError::Disconnected) => {
                return Err("录音已取消。".into());
            }
            Ok(Request::Stop) => stop(child, &mut stopping),
            Err(TryRecvError::Empty) => {}
        }
        if started.elapsed() >= MAX_DURATION {
            stop(child, &mut stopping);
        }
        if fs::metadata(path).is_ok_and(|metadata| metadata.len() > MAX_BYTES) {
            return Err("录音超过 32 MiB 上限，已放弃。".into());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                // Device clocks may complete the requested 300 seconds a little
                // before the wall-clock timer. Never adopt a truncated error exit.
                let full_duration =
                    status.success() && started.elapsed() >= MAX_DURATION - STOP_GRACE;
                if stopping.is_none() && !full_duration {
                    return Err(
                        "录音失败。请检查默认麦克风、录音权限和 PulseAudio／ALSA 配置。".into(),
                    );
                }
                validate_wav(path)?;
                // Reaped children are removed so Drop never signals a reused PID.
                guard.0 = None;
                return Ok(path.to_path_buf());
            }
            Ok(None) => {}
            Err(error) => return Err(format!("无法读取录音进程状态：{error}")),
        }
        if stopping.is_some_and(|when: Instant| when.elapsed() >= STOP_GRACE) {
            return Err("录音未能完成 WAV 收尾，已放弃。".into());
        }
        thread::sleep(POLL_INTERVAL);
    }
}

fn stop(child: &Child, stopping: &mut Option<Instant>) {
    if stopping.is_none() {
        *stopping = Some(Instant::now());
        unsafe {
            libc::kill(child.id() as libc::pid_t, libc::SIGINT);
        }
    }
}

fn validate_wav(path: &Path) -> Result<(), String> {
    let invalid = || "录音文件不完整或格式无效，未修改笔记。".to_owned();
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| invalid())?;
    let metadata = file.metadata().map_err(|_| invalid())?;
    let len = metadata.len();
    if !metadata.is_file() || !(46..=MAX_BYTES).contains(&len) {
        return Err(invalid());
    }
    let mut header = [0_u8; 12];
    file.read_exact(&mut header).map_err(|_| invalid())?;
    if &header[..4] != b"RIFF"
        || &header[8..] != b"WAVE"
        || u32::from_le_bytes(header[4..8].try_into().unwrap()) as u64 + 8 != len
    {
        return Err(invalid());
    }
    let mut offset = 12_u64;
    let mut format = false;
    let mut data = false;
    let mut chunks = 0;
    while offset + 8 <= len {
        chunks += 1;
        if chunks > 1024 {
            return Err(invalid());
        }
        file.seek(SeekFrom::Start(offset)).map_err(|_| invalid())?;
        let mut chunk = [0_u8; 8];
        file.read_exact(&mut chunk).map_err(|_| invalid())?;
        let size = u32::from_le_bytes(chunk[4..].try_into().unwrap()) as u64;
        let next = offset + 8 + size + (size & 1);
        if next > len {
            return Err(invalid());
        }
        match &chunk[..4] {
            b"fmt " if size >= 16 => {
                let mut fmt = [0_u8; 16];
                file.read_exact(&mut fmt).map_err(|_| invalid())?;
                format = u16::from_le_bytes(fmt[0..2].try_into().unwrap()) == 1
                    && u16::from_le_bytes(fmt[2..4].try_into().unwrap()) == 1
                    && u32::from_le_bytes(fmt[4..8].try_into().unwrap()) == 16000
                    && u32::from_le_bytes(fmt[8..12].try_into().unwrap()) == 32000
                    && u16::from_le_bytes(fmt[12..14].try_into().unwrap()) == 2
                    && u16::from_le_bytes(fmt[14..16].try_into().unwrap()) == 16;
            }
            b"data" => {
                data = size > 0 && size.is_multiple_of(2);
            }
            _ => {}
        }
        offset = next;
    }
    if offset == len && format && data {
        Ok(())
    } else {
        Err(invalid())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, os::unix::fs::PermissionsExt};

    fn wave() -> Vec<u8> {
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&38_u32.to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16_u32.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&16000_u32.to_le_bytes());
        bytes.extend_from_slice(&32000_u32.to_le_bytes());
        bytes.extend_from_slice(&2_u16.to_le_bytes());
        bytes.extend_from_slice(&16_u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&2_u32.to_le_bytes());
        bytes.extend_from_slice(&[0, 0]);
        bytes
    }

    #[test]
    fn validates_only_finalized_pcm_recordings() {
        let directory = PrivateDirectory::create().unwrap();
        let path = directory.0.join("test.wav");
        let valid = wave();
        fs::write(&path, &valid).unwrap();
        validate_wav(&path).unwrap();
        for bytes in [&valid[..44], &valid[..12], b"not wave"] {
            fs::write(&path, bytes).unwrap();
            assert!(validate_wav(&path).is_err());
        }
        let mut unfinished = valid.clone();
        unfinished[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        fs::write(&path, unfinished).unwrap();
        assert!(validate_wav(&path).is_err());
        let mut wrong_format = valid;
        wrong_format[22..24].copy_from_slice(&2_u16.to_le_bytes());
        fs::write(&path, wrong_format).unwrap();
        assert!(validate_wav(&path).is_err());
    }

    #[test]
    fn temporary_capture_is_private_and_removed_on_drop() {
        let directory = PrivateDirectory::create().unwrap();
        let path = directory.0.clone();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path.join("recording.wav"))
            .unwrap();
        file.write_all(&wave()).unwrap();
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        drop(file);
        drop(directory);
        assert!(!path.exists());
    }

    #[test]
    fn monitor_accepts_completed_mock_and_cancels_without_microphone() {
        let directory = PrivateDirectory::create().unwrap();
        let path = directory.0.join("mock.wav");
        fs::write(&path, wave()).unwrap();
        let (sender, receiver) = mpsc::channel();
        sender.send(Request::Stop).unwrap();
        let child = ChildGuard(Some(Command::new("/bin/true").spawn().unwrap()));
        assert_eq!(
            monitor(child, receiver, &path, Instant::now()).unwrap(),
            path
        );
        let (sender, receiver) = mpsc::channel();
        sender.send(Request::Cancel).unwrap();
        let child = ChildGuard(Some(Command::new("/bin/sleep").arg("30").spawn().unwrap()));
        assert!(
            monitor(child, receiver, &path, Instant::now())
                .unwrap_err()
                .contains("取消")
        );
    }

    #[test]
    fn drop_cancels_mock_process_and_cleans_temporary_files() {
        let directory = PrivateDirectory::create().unwrap();
        let path = directory.0.join("mock.wav");
        fs::write(&path, wave()).unwrap();
        let retained = directory.0.clone();
        let (requests, incoming) = mpsc::channel();
        let (outgoing, result) = mpsc::channel();
        let child = ChildGuard(Some(Command::new("/bin/sleep").arg("30").spawn().unwrap()));
        let worker = thread::spawn(move || {
            let _ = outgoing.send(monitor(child, incoming, &path, Instant::now()));
        });
        let recording = Recording {
            directory,
            requests,
            result,
            worker: Some(worker),
            started: Instant::now(),
            stopping: false,
            delivered: false,
        };
        drop(recording);
        assert!(!retained.exists());
    }
}
