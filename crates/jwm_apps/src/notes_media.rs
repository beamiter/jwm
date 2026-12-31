//! Local, descriptor-pinned media previews for the native Notes surface.
//! Decoder work runs off the UI thread. Playback always requires an action.
mod clock;
pub(crate) mod links;
use clock::PlaybackClock;

use crate::{
    ui::{self, Rect},
    viewer,
    worker_wake::{Registration, Wake},
};
use jwm_content_core::FileVersion;
use std::{
    cell::Cell,
    fs::{File, OpenOptions},
    io::Read,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{fs::OpenOptionsExt, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, Instant},
};

const MAX_MEDIA_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_IMAGE_BYTES: u64 = 64 * 1024 * 1024;
const FRAME_WIDTH: u32 = 960;
const FRAME_HEIGHT: u32 = 540;
const WAVE_SECONDS: usize = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MediaKind {
    Image,
    Audio,
    Video,
}
impl MediaKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Image => "图片",
            Self::Audio => "语音 / 音频",
            Self::Video => "视频",
        }
    }
}

pub(crate) fn kind(path: &Path) -> Option<MediaKind> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if crate::image_path(path) {
        Some(MediaKind::Image)
    } else if matches!(
        ext.as_str(),
        "wav"
            | "wave"
            | "mp3"
            | "flac"
            | "ogg"
            | "oga"
            | "opus"
            | "m4a"
            | "aac"
            | "aif"
            | "aiff"
            | "amr"
            | "wma"
    ) {
        Some(MediaKind::Audio)
    } else if matches!(
        ext.as_str(),
        "mp4" | "m4v" | "mov" | "mkv" | "webm" | "avi" | "ogv" | "mpeg" | "mpg" | "m2ts" | "wmv"
    ) {
        Some(MediaKind::Video)
    } else {
        None
    }
}

// Select a single container explicitly, excluding manifests, playlists and devices.
fn demuxer(path: &Path) -> Option<&'static str> {
    Some(
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "mp4" | "m4v" | "mov" | "m4a" => "mov",
            "mkv" | "webm" => "matroska",
            "wav" | "wave" => "wav",
            "mp3" => "mp3",
            "flac" => "flac",
            "ogg" | "oga" | "opus" | "ogv" => "ogg",
            "aac" => "aac",
            "aif" | "aiff" => "aiff",
            "amr" => "amr",
            "avi" => "avi",
            "wmv" | "wma" => "asf",
            "mpeg" | "mpg" => "mpeg",
            "m2ts" => "mpegts",
            _ => return None,
        },
    )
}

pub(crate) struct Loaded {
    pub(crate) pixels: Option<viewer::PreparedImage>,
    pub(crate) peaks: Vec<f64>,
    pub(crate) status: String,
    pub(crate) duration: Option<f64>,
}

pub(crate) struct MediaPreview {
    path: PathBuf,
    kind: MediaKind,
    file: File,
    version: FileVersion,
    receiver: Option<Receiver<Result<Loaded, String>>>,
    ready: Registration,
    cancelled: Arc<AtomicBool>,
    image: Option<cairo::ImageSurface>,
    peaks: Vec<f64>,
    status: String,
    child: Option<Child>,
    clock: PlaybackClock,
    paused: bool,
    next_tick: Instant,
    zoom: f64,
    pan: (f64, f64),
    pan_limit: Cell<(f64, f64)>,
}

impl MediaPreview {
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| e.to_string())?;
        Self::from_file(path, file)
    }

    pub(crate) fn from_file(path: &Path, file: File) -> Result<Self, String> {
        let version = FileVersion::from(&file.metadata().map_err(|error| error.to_string())?);
        Self::from_verified(path, file, version)
    }

    pub(crate) fn from_verified(
        path: &Path,
        file: File,
        version: FileVersion,
    ) -> Result<Self, String> {
        let kind = kind(path).ok_or("此文件类型尚不支持媒体预览。")?;
        let file = duplicate_source(&file)?;
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        if !metadata.is_file()
            || metadata.len() > MAX_MEDIA_BYTES
            || (kind == MediaKind::Image && metadata.len() > MAX_IMAGE_BYTES)
        {
            return Err("请选择不超过 4 GiB 的普通媒体文件，图片上限为 64 MiB。".into());
        }
        if FileVersion::from(&metadata) != version {
            return Err("媒体内容已改变，请重新打开。".into());
        }
        let input = file.try_clone().map_err(|e| e.to_string())?;
        let worker_path = path.to_owned();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancelled.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let ready = Registration::default();
        let notifier = ready.notifier();
        thread::Builder::new()
            .name("notes-media-preview".into())
            .spawn(move || {
                let result = load(&worker_path, input, kind, version, &worker_cancel);
                if !worker_cancel.load(Ordering::Relaxed) && tx.send(result).is_ok() {
                    notifier.notify();
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            path: path.to_owned(),
            kind,
            file,
            version,
            receiver: Some(rx),
            ready,
            cancelled,
            image: None,
            peaks: Vec::new(),
            status: "正在读取本地媒体…".into(),
            child: None,
            clock: PlaybackClock::default(),
            paused: false,
            next_tick: Instant::now(),
            zoom: 1.,
            pan: (0., 0.),
            pan_limit: Cell::new((0., 0.)),
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
    pub(crate) fn kind(&self) -> MediaKind {
        self.kind
    }
    pub(crate) fn status(&self) -> &str {
        &self.status
    }
    pub(crate) fn loading(&self) -> bool {
        self.receiver.is_some()
    }
    pub(crate) fn install_wake(&self, wake: &Wake) {
        self.ready.install(wake);
    }
    pub(crate) fn duration(&self) -> Option<f64> {
        self.clock.duration()
    }
    pub(crate) fn position(&self) -> f64 {
        self.clock.position()
    }
    pub(crate) fn paused(&self) -> bool {
        self.paused
    }
    pub(crate) fn playback_label(&self) -> &'static str {
        if self.paused() {
            "继续"
        } else if self.is_playing() {
            "暂停"
        } else {
            "播放"
        }
    }
    pub(crate) fn zoom(&self) -> f64 {
        self.zoom
    }
    pub(crate) fn zoom_by(&mut self, factor: f64) {
        if self.kind == MediaKind::Image && factor.is_finite() && factor > 0. {
            let zoom = (self.zoom * factor).clamp(0.25, 8.);
            let ratio = zoom / self.zoom;
            self.pan = (self.pan.0 * ratio, self.pan.1 * ratio);
            self.zoom = zoom;
            if zoom <= 1. {
                self.pan = (0., 0.);
            }
        }
    }
    pub(crate) fn reset_zoom(&mut self) {
        self.zoom = 1.;
        self.pan = (0., 0.);
        self.pan_limit.set((0., 0.));
    }
    pub(crate) fn can_pan(&self) -> bool {
        self.kind == MediaKind::Image && self.image.is_some() && self.zoom > 1.
    }
    pub(crate) fn pan_by(&mut self, dx: f64, dy: f64) {
        if self.can_pan() && dx.is_finite() && dy.is_finite() {
            let (x, y) = self.pan_limit.get();
            self.pan.0 = (self.pan.0.clamp(-x, x) + dx).clamp(-x, x);
            self.pan.1 = (self.pan.1.clamp(-y, y) + dy).clamp(-y, y);
        }
    }
    /// The same rectangle is painted and registered for pointer seeking.
    pub(crate) fn timeline_rect(&self, area: Rect) -> Option<Rect> {
        (self.is_playable() && self.duration().is_some() && area.w >= 100. && area.h >= 140.).then(
            || {
                Rect::new(
                    area.x + 16.,
                    area.y + area.h - 62.,
                    (area.w - 32.).max(1.),
                    28.,
                )
            },
        )
    }
    pub(crate) fn is_playable(&self) -> bool {
        self.kind != MediaKind::Image
    }
    pub(crate) fn is_playing(&self) -> bool {
        self.child.is_some()
    }

    pub(crate) fn poll(&mut self) -> bool {
        let mut changed = false;
        if let Some(receiver) = &self.receiver {
            let result = match receiver.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("媒体预览任务已结束。".into())),
                Err(mpsc::TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                self.receiver = None;
                match result {
                    Ok(loaded) => {
                        self.clock.set_duration(loaded.duration);
                        if self.child.is_none() && !self.paused {
                            self.status = loaded.status;
                        }
                        self.peaks = loaded.peaks;
                        if let Some(pixels) = loaded.pixels {
                            match viewer::surface(pixels) {
                                Ok(image) => self.image = Some(image),
                                Err(error) => {
                                    if self.child.is_none() {
                                        self.status = error.to_string();
                                    }
                                }
                            }
                        }
                    }
                    Err(error) => {
                        if self.child.is_none() && !self.paused {
                            self.status = error;
                        }
                    }
                }
                changed = true;
            }
        }
        if let Some(child) = &mut self.child {
            match child.try_wait() {
                Ok(Some(exit)) => {
                    self.child = None;
                    self.paused = false;
                    if exit.success() {
                        self.clock.finish();
                    } else {
                        self.clock.pause();
                    }
                    self.status = if exit.success() {
                        "播放已结束。".into()
                    } else {
                        "播放失败，请检查媒体编码及音频设备。".into()
                    };
                    changed = true;
                }
                Err(error) => {
                    self.stop();
                    self.status = error.to_string();
                    changed = true;
                }
                Ok(None) => {}
            }
        }
        if self.is_playing() && !self.paused() && Instant::now() >= self.next_tick {
            self.next_tick = Instant::now() + Duration::from_millis(250);
            changed = true;
        }
        changed
    }

    pub(crate) fn toggle_pause(&mut self) -> Result<(), String> {
        if !self.is_playable() {
            return Err("图片无需播放。".into());
        }
        verify(&self.file, self.version)?;
        if self.child.is_none() {
            if self
                .duration()
                .is_some_and(|duration| self.position() >= duration)
            {
                self.clock.seek(0.);
            }
            return self.start_playback();
        }
        let signal = if self.paused {
            libc::SIGCONT
        } else {
            libc::SIGSTOP
        };
        self.signal_player(signal)?;
        self.paused = !self.paused;
        if self.paused {
            self.clock.pause();
        } else {
            self.clock.start();
        }
        self.status = if self.paused {
            "播放已暂停。"
        } else {
            "正在播放。"
        }
        .into();
        Ok(())
    }

    fn signal_player(&mut self, signal: libc::c_int) -> Result<(), String> {
        let Some(child) = &mut self.child else {
            return Ok(());
        };
        if child
            .try_wait()
            .map_err(|error| error.to_string())?
            .is_some()
        {
            self.child = None;
            self.clock.pause();
            self.paused = false;
            return Err("播放器已结束，请重新播放。".into());
        }
        // The child remains unreaped until this owner observes its exit. Its PID
        // therefore cannot be reused between the status check and the signal.
        if unsafe { libc::kill(child.id() as libc::pid_t, signal) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(())
    }

    fn start_playback(&mut self) -> Result<(), String> {
        verify(&self.file, self.version)?;
        let mut command = playback_command(&self.path, &self.file, self.position(), self.kind)?;
        let child = command
            .spawn()
            .map_err(|error| format!("无法启动本地播放器 ffplay：{error}"))?;
        self.child = Some(child);
        self.paused = false;
        self.clock.start();
        self.next_tick = Instant::now();
        self.status = "正在播放。".into();
        Ok(())
    }

    pub(crate) fn seek_by(&mut self, seconds: f64) -> Result<(), String> {
        if !seconds.is_finite() {
            return Ok(());
        }
        self.seek(self.position() + seconds)
    }

    pub(crate) fn seek_to_fraction(&mut self, fraction: f64) -> Result<(), String> {
        if !fraction.is_finite() {
            return Ok(());
        }
        let duration = self.duration().ok_or("尚未读到媒体时长，暂时无法定位。")?;
        self.seek(duration * fraction.clamp(0., 1.))
    }

    fn seek(&mut self, seconds: f64) -> Result<(), String> {
        if !self.is_playable() {
            return Ok(());
        }
        verify(&self.file, self.version)?;
        let active = self.child.is_some() || self.paused;
        let paused = self.paused;
        self.clock.pause();
        self.clock.seek(seconds);
        self.retire_player();
        self.paused = false;
        // Moving the playhead on an idle preview never starts sound.
        if active
            && self
                .duration()
                .is_none_or(|duration| self.position() < duration)
        {
            if paused {
                // Recreate the player only after explicit resume. Starting and
                // immediately stopping a process could emit a short sound.
                self.paused = true;
                self.status = "播放已暂停。".into();
            } else {
                self.start_playback()?;
            }
        } else {
            self.status = "已定位 · 按空格播放。".into();
        }
        Ok(())
    }

    fn retire_player(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            // SIGKILL also terminates a stopped child. Reap away from the UI.
            let _ = thread::Builder::new()
                .name("notes-media-reap".into())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
    }

    pub(crate) fn stop(&mut self) {
        self.retire_player();
        self.clock.stop();
        self.paused = false;
        self.status = "播放已停止。".into();
    }

    pub(crate) fn draw(&self, cr: &cairo::Context, area: Rect) {
        let _ = cr.save();
        cr.rectangle(area.x, area.y, area.w.max(0.), area.h.max(0.));
        cr.clip();
        ui::fill(cr, area, ui::canvas());
        let body = Rect::new(
            area.x + 12.,
            area.y + 12.,
            (area.w - 24.).max(0.),
            (area.h - if self.is_playable() { 110. } else { 72. }).max(0.),
        );
        let _ = cr.save();
        cr.rectangle(body.x, body.y, body.w, body.h);
        cr.clip();
        if let Some(image) = &self.image {
            let scale = (body.w / f64::from(image.width()))
                .min(body.h / f64::from(image.height()))
                .max(0.)
                * self.zoom;
            if scale > 0. {
                let extent = (
                    (f64::from(image.width()) * scale - body.w).max(0.) / 2.,
                    (f64::from(image.height()) * scale - body.h).max(0.) / 2.,
                );
                self.pan_limit.set(extent);
                let pan = (
                    self.pan.0.clamp(-extent.0, extent.0),
                    self.pan.1.clamp(-extent.1, extent.1),
                );
                let _ = cr.save();
                cr.translate(
                    body.x + (body.w - f64::from(image.width()) * scale) / 2. + pan.0,
                    body.y + (body.h - f64::from(image.height()) * scale) / 2. + pan.1,
                );
                cr.scale(scale, scale);
                if cr.set_source_surface(image, 0., 0.).is_ok() {
                    let _ = cr.paint();
                }
                let _ = cr.restore();
            }
        } else if !self.peaks.is_empty() {
            ui::color(cr, ui::accent());
            let step = body.w / self.peaks.len() as f64;
            for (index, peak) in self.peaks.iter().enumerate() {
                let h = (peak * body.h * 0.8).max(2.);
                cr.rectangle(
                    body.x + index as f64 * step,
                    body.y + (body.h - h) / 2.,
                    (step - 2.).max(1.),
                    h,
                );
            }
            let _ = cr.fill();
        } else {
            ui::text(cr, self.kind.label(), body, 24., ui::muted());
        }
        let _ = cr.restore();
        if let Some(timeline) = self.timeline_rect(area) {
            let fraction = (self.position() / self.duration().unwrap_or(1.)).clamp(0., 1.);
            let line = Rect::new(timeline.x, timeline.y + 10., timeline.w, 4.);
            ui::rounded(cr, line, ui::line());
            ui::rounded(
                cr,
                Rect::new(line.x, line.y, line.w * fraction, line.h),
                ui::accent(),
            );
            ui::fill(
                cr,
                Rect::new(line.x + line.w * fraction - 2., line.y - 3., 4., 10.),
                ui::text_color(),
            );
            ui::text(
                cr,
                &format!(
                    "{} / {}",
                    time_label(self.position()),
                    time_label(self.duration().unwrap_or(0.))
                ),
                Rect::new(timeline.x, timeline.y - 24., timeline.w, 24.),
                12.,
                ui::muted(),
            );
        }
        ui::text(
            cr,
            self.status(),
            Rect::new(
                area.x + 12.,
                area.y + area.h - 30.,
                (area.w - 24.).max(0.),
                26.,
            ),
            12.,
            ui::muted(),
        );
        let _ = cr.restore();
    }
}
impl Drop for MediaPreview {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.stop();
    }
}

fn duplicate_source(file: &File) -> Result<File, String> {
    // Preserve the pinned file when child stdio replaces descriptors 0, 1 or 2.
    let duplicate = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    if duplicate < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    // SAFETY: fcntl returned a descriptor uniquely owned by this File.
    Ok(unsafe { File::from_raw_fd(duplicate) })
}

fn verify(file: &File, version: FileVersion) -> Result<(), String> {
    if FileVersion::from(&file.metadata().map_err(|e| e.to_string())?) != version {
        Err("媒体内容已改变，请重新打开。".into())
    } else {
        Ok(())
    }
}

fn input_command(program: &str, path: &Path, file: &File) -> Result<Command, String> {
    let format = demuxer(path).ok_or("不支持此媒体容器。")?;
    let fd = file.as_raw_fd();
    #[cfg(target_os = "linux")]
    let parent = unsafe { libc::getpid() };
    let mut command = Command::new(program);
    command
        .args([
            "-protocol_whitelist",
            "file,pipe",
            "-format_whitelist",
            format,
            "-f",
            format,
            "-i",
        ])
        .arg(format!("/proc/self/fd/{fd}"));
    // SAFETY: Only this child's copy of the selected descriptor survives exec.
    unsafe {
        command.pre_exec(move || {
            // Close the exit-before-prctl race by checking the creator afterward.
            #[cfg(target_os = "linux")]
            {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
            }
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(command)
}

fn playback_command(
    path: &Path,
    file: &File,
    position: f64,
    kind: MediaKind,
) -> Result<Command, String> {
    let mut command = input_command("ffplay", path, file)?;
    command.args([
        "-autoexit",
        "-loglevel",
        "error",
        "-window_title",
        "JWM Notes 媒体",
    ]);
    if kind == MediaKind::Audio {
        command.arg("-nodisp");
    }
    if position.is_finite() && position > 0. {
        command.arg("-ss").arg(format!("{position:.3}"));
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(command)
}

fn time_label(seconds: f64) -> String {
    let seconds = if seconds.is_finite() {
        seconds.clamp(0., u32::MAX as f64) as u64
    } else {
        0
    };
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

fn run_bounded(
    mut command: Command,
    limit: usize,
    cancelled: &AtomicBool,
) -> Result<Vec<u8>, String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command
        .spawn()
        .map_err(|e| format!("媒体预览需要 ffmpeg / ffprobe：{e}"))?;
    let output = child.stdout.take().ok_or("无法读取媒体解码结果。")?;
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        output
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    let result = loop {
        if cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break Err("媒体预览已取消或超时。".to_owned());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                break if status.success() {
                    Ok(())
                } else {
                    Err("无法解码此媒体，请检查文件和已安装的编解码器。".into())
                };
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(error.to_string());
            }
            Ok(None) => thread::sleep(Duration::from_millis(25)),
        }
    };
    let bytes = reader
        .join()
        .map_err(|_| "媒体解码读取失败。")?
        .map_err(|e| e.to_string())?;
    result?;
    if bytes.len() > limit {
        Err("媒体解码结果超过预览上限。".into())
    } else {
        Ok(bytes)
    }
}

/// Read-only inline media uses the same local decoder as the explicit player.
/// Returning pixels and metadata cannot start a playback process.
pub(crate) fn inline_preview(
    path: &Path,
    file: File,
    version: FileVersion,
    cancelled: &AtomicBool,
) -> Result<Loaded, String> {
    let kind = kind(path)
        .filter(|kind| *kind != MediaKind::Image)
        .ok_or("此链接不是音频或视频。")?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() || metadata.len() > MAX_IMAGE_BYTES {
        return Err("行内媒体预览限于 64 MiB 的本地文件。".into());
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err("媒体预览已取消。".into());
    }
    load(path, duplicate_source(&file)?, kind, version, cancelled)
}

fn load(
    path: &Path,
    file: File,
    kind: MediaKind,
    version: FileVersion,
    cancelled: &AtomicBool,
) -> Result<Loaded, String> {
    verify(&file, version)?;
    let mut loaded = match kind {
        MediaKind::Image => Loaded {
            pixels: Some(viewer::preview_from_file(&file, path, cancelled)?),
            peaks: vec![],
            status: "图片预览 · 适应窗口".into(),
            duration: None,
        },
        MediaKind::Video => {
            let mut command = input_command("ffmpeg", path, &file)?;
            command.args(["-v", "error", "-threads", "1", "-an", "-sn", "-dn", "-frames:v", "1", "-vf",
                "scale=960:540:force_original_aspect_ratio=decrease,pad=960:540:(ow-iw)/2:(oh-ih)/2:color=black,format=rgba",
                "-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"]);
            let data = run_bounded(
                command,
                FRAME_WIDTH as usize * FRAME_HEIGHT as usize * 4,
                cancelled,
            )?;
            if data.len() != FRAME_WIDTH as usize * FRAME_HEIGHT as usize * 4 {
                return Err("视频没有可显示的画面。".into());
            }
            Loaded {
                pixels: Some(viewer::prepare_surface_pixels(viewer::DecodedImage {
                    width: FRAME_WIDTH,
                    height: FRAME_HEIGHT,
                    pixels: data,
                })),
                peaks: vec![],
                status: "视频首帧 · 点击播放在播放器中观看".into(),
                duration: None,
            }
        }
        MediaKind::Audio => {
            let mut command = input_command("ffmpeg", path, &file)?;
            command.args([
                "-v", "error", "-threads", "1", "-vn", "-sn", "-dn", "-t", "30", "-ac", "1", "-ar",
                "8000", "-f", "s16le", "pipe:1",
            ]);
            let data = run_bounded(command, WAVE_SECONDS * 8000 * 2, cancelled)?;
            let peaks = wave_peaks(&data);
            Loaded {
                pixels: None,
                peaks,
                status: format!("语音 / 音频 · 前 {:.1} 秒波形", data.len() as f64 / 16000.),
                duration: None,
            }
        }
    };
    if kind != MediaKind::Image && !cancelled.load(Ordering::Relaxed) {
        let mut probe = input_command("ffprobe", path, &file)?;
        probe.args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "json",
        ]);
        if let Ok(bytes) = run_bounded(probe, 8192, cancelled)
            && let Ok(json) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && let Some(seconds) = json["format"]["duration"]
                .as_str()
                .and_then(|s| s.parse::<f64>().ok())
            && seconds.is_finite()
            && seconds >= 0.
        {
            loaded.duration = (seconds > 0.).then_some(seconds);
            loaded.status.push_str(&format!(
                " · 总时长 {}:{:02}",
                (seconds / 60.) as u64,
                seconds as u64 % 60
            ));
        }
    }
    verify(&file, version)?;
    Ok(loaded)
}

fn wave_peaks(bytes: &[u8]) -> Vec<f64> {
    // Ignore an incomplete trailing PCM sample, as before.
    let (words, _) = bytes.as_chunks::<2>();
    let samples = words.len();
    if samples == 0 {
        return vec![];
    }
    let count = samples.min(96);
    // For long clips, partition by the exact inverse of floor(index *
    // count / samples). Scan each contiguous bin in integer PCM and convert
    // its peak only once. The quotient/remainder split avoids overflow in
    // the equivalent ceil(bin * samples / count) boundary calculation.
    if samples >= 4096 {
        let (whole, remainder) = (samples / count, samples % count);
        let mut start = 0;
        return (1..=count)
            .map(|bin| {
                let end = whole * bin + (remainder * bin).div_ceil(count);
                let peak = words[start..end]
                    .iter()
                    .map(|&sample| i16::from_le_bytes(sample).unsigned_abs())
                    .max()
                    .unwrap_or(0);
                start = end;
                f64::from(peak) / 32768.
            })
            .collect();
    }
    let mut peaks = vec![0_f64; count];
    for (index, &sample) in words.iter().enumerate() {
        let value = f64::from(i16::from_le_bytes(sample)).abs() / 32768.;
        let bin = index * count / samples;
        peaks[bin] = peaks[bin].max(value);
    }
    peaks
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn media_recognition_and_demuxers_exclude_playlists_and_remote_urls() {
        for name in ["语音.M4A", "audio.opus", "film.MP4", "capture.webm"] {
            assert!(kind(Path::new(name)).is_some());
            assert!(demuxer(Path::new(name)).is_some());
        }
        for name in [
            "component.ts",
            "component.mts",
            "stream.m3u8",
            "stream.mpd",
            "list.ffconcat",
            "device",
            "note.html",
        ] {
            assert!(kind(Path::new(name)).is_none());
            assert!(demuxer(Path::new(name)).is_none());
        }
        assert_eq!(kind(Path::new("图片.PNG")), Some(MediaKind::Image));
    }

    #[test]
    fn decoder_arguments_pin_input_and_restrict_container_and_protocols() {
        let file = File::open("/dev/null").unwrap();
        let command = input_command("ffmpeg", Path::new("voice.M4A"), &file).unwrap();
        let args: Vec<_> = command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            &args[..7],
            &[
                "-protocol_whitelist",
                "file,pipe",
                "-format_whitelist",
                "mov",
                "-f",
                "mov",
                "-i"
            ]
        );
        assert_eq!(args[7], format!("/proc/self/fd/{}", file.as_raw_fd()));
        assert!(input_command("ffmpeg", Path::new("list.m3u8"), &file).is_err());
        assert!(MediaPreview::from_file(Path::new("voice.wav"), file).is_err());
    }
    #[test]
    fn waveform_covers_all_samples_and_handles_signed_full_scale() {
        let bytes: Vec<u8> = [i16::MIN, 0, i16::MAX]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        assert_eq!(wave_peaks(&bytes), vec![1., 0., 32767. / 32768.]);
        let mut long = vec![0u8; 1000 * 2];
        long[1998..].copy_from_slice(&i16::MIN.to_le_bytes());
        assert_eq!(wave_peaks(&long).last(), Some(&1.));
        assert!(wave_peaks(&[]).is_empty());
        assert!(wave_peaks(&[0xff]).is_empty());
        let mut odd = bytes.clone();
        odd.push(0xff);
        assert_eq!(wave_peaks(&odd), wave_peaks(&bytes));
    }

    #[test]
    fn long_waveform_bins_match_per_sample_reference() {
        fn reference(bytes: &[u8]) -> Vec<f64> {
            let samples = bytes.len() / 2;
            let count = samples.min(96);
            let mut peaks = vec![0_f64; count];
            let (words, _) = bytes.as_chunks::<2>();
            for (index, &word) in words.iter().enumerate() {
                let value = f64::from(i16::from_le_bytes(word)).abs() / 32768.;
                let bin = index * count / samples;
                peaks[bin] = peaks[bin].max(value);
            }
            peaks
        }
        let mut seed = 1u64;
        let mut bytes = Vec::new();
        for samples in [
            0, 1, 95, 96, 97, 4095, 4096, 4097, 7999, 8000, 8001, 239999, 240000,
        ] {
            while bytes.len() < samples * 2 + 1 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                bytes.push((seed >> 32) as u8);
            }
            for length in [samples * 2, samples * 2 + 1] {
                assert_eq!(wave_peaks(&bytes[..length]), reference(&bytes[..length]));
            }
        }
        // A full-scale impulse at either edge of every bin checks exact
        // ownership independently of the random-input peak comparisons.
        for samples in [4096usize, 4097, 8193] {
            for bin in 0..96 {
                let first = (bin * samples).div_ceil(96);
                let last = ((bin + 1) * samples).div_ceil(96) - 1;
                for index in [first, last] {
                    let mut impulse = vec![0u8; samples * 2];
                    impulse[index * 2..index * 2 + 2].copy_from_slice(&i16::MIN.to_le_bytes());
                    let peaks = wave_peaks(&impulse);
                    assert_eq!(peaks[bin], 1.0);
                    assert_eq!(peaks.iter().sum::<f64>(), 1.0);
                    assert_eq!(peaks, reference(&impulse));
                }
            }
        }
    }

    #[test]
    fn idle_seek_and_image_zoom_do_not_start_a_player_or_change_files() {
        let directory = std::env::temp_dir().join(format!(
            "notes-controls-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        std::fs::create_dir(&directory).unwrap();
        let audio = directory.join("voice.wav");
        std::fs::write(&audio, b"fixture").unwrap();
        let mut preview = MediaPreview::open(&audio).unwrap();
        preview.clock.set_duration(Some(60.));
        preview.seek_to_fraction(0.25).unwrap();
        assert_eq!(preview.position(), 15.);
        assert!(!preview.is_playing());
        preview.seek_by(-30.).unwrap();
        assert_eq!(preview.position(), 0.);
        preview.seek_to_fraction(f64::NAN).unwrap();
        assert_eq!(preview.position(), 0.);
        assert!(
            preview
                .timeline_rect(Rect::new(10., 20., 300., 240.))
                .is_some()
        );
        assert!(
            preview
                .timeline_rect(Rect::new(10., 20., 80., 240.))
                .is_none()
        );
        let image = directory.join("photo.png");
        image::RgbaImage::new(20, 10).save(&image).unwrap();
        let mut image_preview = MediaPreview::open(&image).unwrap();
        assert!(
            image_preview
                .timeline_rect(Rect::new(0., 0., 300., 240.))
                .is_none()
        );
        image_preview.zoom_by(2.);
        assert_eq!(image_preview.zoom(), 2.);
        image_preview.zoom_by(100.);
        assert_eq!(image_preview.zoom(), 8.);
        image_preview.zoom_by(f64::NAN);
        assert_eq!(image_preview.zoom(), 8.);
        image_preview.reset_zoom();
        assert_eq!(image_preview.zoom(), 1.);
        assert!(image::open(&image).is_ok());
        assert_eq!(std::fs::read(&audio).unwrap(), b"fixture");
        drop(preview);
        drop(image_preview);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn zoomed_images_pan_only_inside_painted_viewport_and_fit_recenters() {
        let directory = std::env::temp_dir().join(format!(
            "notes-pan-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("image.png");
        image::RgbaImage::new(320, 180).save(&path).unwrap();
        let mut preview = MediaPreview::open(&path).unwrap();
        preview.image = Some(cairo::ImageSurface::create(cairo::Format::ARgb32, 320, 180).unwrap());
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 640, 480).unwrap();
        let cr = cairo::Context::new(&surface).unwrap();
        let area = Rect::new(20., 30., 400., 280.);
        assert!(!preview.can_pan());
        preview.zoom_by(2.);
        preview.draw(&cr, area);
        assert!(preview.can_pan());
        let limits = preview.pan_limit.get();
        preview.pan_by(100000., -100000.);
        assert_eq!(preview.pan, (limits.0, -limits.1));
        preview.pan_by(f64::NAN, 3.);
        assert_eq!(preview.pan, (limits.0, -limits.1));
        preview.reset_zoom();
        preview.draw(&cr, area);
        assert_eq!(preview.pan, (0., 0.));
        assert!(!preview.can_pan());
        drop(preview);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn playback_seek_arguments_and_time_labels_have_fixed_local_input() {
        let file = File::open("/dev/null").unwrap();
        let command =
            playback_command(Path::new("voice.wav"), &file, 42.125, MediaKind::Audio).unwrap();
        let args: Vec<_> = command
            .get_args()
            .map(|value| value.to_string_lossy())
            .collect();
        assert!(args.windows(2).any(|pair| pair == ["-ss", "42.125"]));
        assert!(args.contains(&"-nodisp".into()));
        assert_eq!(time_label(3661.9), "1:01:01");
        assert_eq!(time_label(-1.), "0:00");
        assert_eq!(time_label(f64::NAN), "0:00");
    }

    #[test]
    #[ignore = "requires FFmpeg; recursively runs with private SDL dummy audio"]
    fn real_pause_resume_seek_and_drop_use_only_dummy_audio() {
        const MARKER: &str = "JWM_NOTES_MEDIA_CONTROL_CHILD";
        if std::env::var_os(MARKER).is_none() {
            assert!(
                Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "notes_media::tests::real_pause_resume_seek_and_drop_use_only_dummy_audio",
                        "--ignored",
                        "--nocapture"
                    ])
                    .env(MARKER, "1")
                    .env("SDL_AUDIODRIVER", "dummy")
                    .env("SDL_VIDEODRIVER", "dummy")
                    .status()
                    .unwrap()
                    .success()
            );
            return;
        }
        assert_eq!(std::env::var("SDL_AUDIODRIVER").unwrap(), "dummy");
        let directory = std::env::temp_dir().join(format!(
            "notes-player-{}",
            jwm_knowledge::markdown::new_id().unwrap()
        ));
        std::fs::create_dir(&directory).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(directory.clone());
        let audio = directory.join("voice.wav");
        assert!(
            Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-nostdin",
                    "-f",
                    "lavfi",
                    "-i",
                    "anullsrc=r=8000:cl=mono",
                    "-t",
                    "5",
                    "-c:a",
                    "pcm_s16le"
                ])
                .arg(&audio)
                .status()
                .unwrap()
                .success()
        );
        let mut preview = MediaPreview::open(&audio).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while preview.loading() {
            preview.poll();
            assert!(Instant::now() < deadline, "metadata deadline");
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(preview.duration(), Some(5.));
        preview.seek_to_fraction(0.2).unwrap();
        assert!(!preview.is_playing());
        preview.toggle_pause().unwrap();
        thread::sleep(Duration::from_millis(200));
        preview.poll();
        let original_pid = preview.child.as_ref().unwrap().id();
        preview.toggle_pause().unwrap();
        assert!(preview.paused());
        let position = preview.position();
        thread::sleep(Duration::from_millis(80));
        assert_eq!(preview.position(), position);
        assert_eq!(preview.playback_label(), "继续");
        preview.seek_to_fraction(0.5).unwrap();
        assert!(preview.paused());
        assert!((2.5..2.6).contains(&preview.position()));
        assert!(
            preview.child.is_none(),
            "paused seek must not start any player"
        );
        preview.toggle_pause().unwrap();
        assert!(!preview.paused());
        assert_ne!(preview.child.as_ref().unwrap().id(), original_pid);
        thread::sleep(Duration::from_millis(120));
        assert!(preview.position() > 2.6);
        preview.seek_by(0.4).unwrap();
        assert!(preview.is_playing());
        preview.stop();
        assert!(!preview.is_playing());
        assert_eq!(preview.position(), 0.);
        preview.toggle_pause().unwrap();
        preview.toggle_pause().unwrap();
        let dropped_pid = preview.child.as_ref().unwrap().id();
        drop(preview);
        let deadline = Instant::now() + Duration::from_secs(3);
        while unsafe { libc::kill(dropped_pid as libc::pid_t, 0) } == 0 {
            assert!(Instant::now() < deadline, "paused player survived Drop");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    #[ignore = "requires ffmpeg, ffprobe and ffplay with SDL dummy audio"]
    fn real_local_media_decoding_and_dummy_playback() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory =
            std::env::temp_dir().join(format!("jwm-notes-media-{}-{unique}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(directory.clone());
        let audio = directory.join("voice.wav");
        let video = directory.join("video.mkv");
        assert!(
            Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-nostdin",
                    "-f",
                    "lavfi",
                    "-i",
                    "anullsrc=r=8000:cl=mono",
                    "-t",
                    "0.2",
                    "-c:a",
                    "pcm_s16le"
                ])
                .arg(&audio)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-nostdin",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=c=red:s=96x64:r=5",
                    "-t",
                    "0.2",
                    "-c:v",
                    "ffv1"
                ])
                .arg(&video)
                .status()
                .unwrap()
                .success()
        );
        let cancelled = AtomicBool::new(false);
        let decode = |path: &Path, media| {
            let input = File::open(path).unwrap();
            let version = FileVersion::from(&input.metadata().unwrap());
            load(path, input, media, version, &cancelled).unwrap()
        };
        let wave = decode(&audio, MediaKind::Audio);
        assert_eq!(wave.peaks.len(), 96);
        assert!(wave.peaks.iter().all(|v| *v == 0.));
        assert!(wave.status.contains("总时长"));
        // Nonzero PCM peaks in distinct bins of a real 31-second WAV.
        // The last second deliberately contains full-scale samples and must
        // not contribute to the first-30-second bounded preview.
        let long_audio = directory.join("long-wave.wav");
        let mut pcm = vec![0u8; 31 * 8000 * 2];
        let samples = 30 * 8000;
        let mut expected = Vec::with_capacity(96);
        for bin in 0..96 {
            let magnitude = (100 + bin * 300) as i16;
            let last = ((bin + 1) * samples) / 96 - 1;
            pcm[last * 2..last * 2 + 2].copy_from_slice(&(-magnitude).to_le_bytes());
            expected.push(f64::from(magnitude) / 32768.);
        }
        for sample in pcm[samples * 2..].as_chunks_mut::<2>().0 {
            *sample = i16::MIN.to_le_bytes();
        }
        let mut wav = b"RIFF".to_vec();
        wav.extend_from_slice(&(36u32 + pcm.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // integer PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&8000u32.to_le_bytes());
        wav.extend_from_slice(&16000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        wav.extend_from_slice(&pcm);
        std::fs::write(&long_audio, &wav).unwrap();
        let long_wave = decode(&long_audio, MediaKind::Audio);
        assert_eq!(long_wave.peaks, expected);
        assert_eq!(long_wave.duration, Some(31.));
        assert!(long_wave.status.contains("前 30.0 秒波形"));
        assert_eq!(std::fs::read(&long_audio).unwrap(), wav);
        let movie = decode(&video, MediaKind::Video);
        let mut frame = viewer::surface(movie.pixels.unwrap()).unwrap();
        assert_eq!(
            (frame.width() as u32, frame.height() as u32),
            (FRAME_WIDTH, FRAME_HEIGHT)
        );
        let center = ((FRAME_HEIGHT / 2 * FRAME_WIDTH + FRAME_WIDTH / 2) * 4) as usize;
        let argb = u32::from_ne_bytes(
            frame.data().unwrap()[center..center + 4]
                .try_into()
                .unwrap(),
        );
        assert!(((argb >> 16) & 255) > 200);
        assert!(((argb >> 8) & 255) < 20);
        assert!(movie.status.contains("总时长"));
        // Container aliases must work with explicit demuxer and format whitelist.
        for (extension, codec, media) in [
            ("m4a", "aac", MediaKind::Audio),
            ("mp3", "libmp3lame", MediaKind::Audio),
            ("flac", "flac", MediaKind::Audio),
            ("opus", "libopus", MediaKind::Audio),
            ("mp4", "mpeg4", MediaKind::Video),
            ("mov", "mpeg4", MediaKind::Video),
            ("webm", "libvpx", MediaKind::Video),
            ("avi", "mpeg4", MediaKind::Video),
        ] {
            let path = directory.join(format!("container.{extension}"));
            let is_video = media == MediaKind::Video;
            assert!(
                Command::new("ffmpeg")
                    .args([
                        "-v",
                        "error",
                        "-nostdin",
                        "-f",
                        "lavfi",
                        "-i",
                        if is_video {
                            "color=c=red:s=96x64:r=10"
                        } else {
                            "anullsrc=r=48000:cl=mono"
                        },
                        "-t",
                        "0.4",
                        if is_video { "-c:v" } else { "-c:a" },
                        codec
                    ])
                    .arg(&path)
                    .status()
                    .unwrap()
                    .success(),
                "fixture {extension}"
            );
            let loaded = decode(&path, media);
            assert!(loaded.status.contains("总时长"), "duration {extension}");
            if is_video {
                assert!(loaded.pixels.is_some(), "frame {extension}");
            } else {
                assert_eq!(loaded.peaks.len(), 96, "waveform {extension}");
            }
        }
        let file = File::open(&audio).unwrap();
        let mut command = input_command("ffplay", &audio, &file).unwrap();
        command
            .args(["-autoexit", "-nodisp", "-loglevel", "error"])
            .env("SDL_AUDIODRIVER", "dummy")
            .env("SDL_VIDEODRIVER", "dummy");
        run_bounded(command, 8192, &cancelled).unwrap();

        // Stop uses kill and a background reaper. A private dummy player never
        // touches the user's output devices or display.
        let mut preview = MediaPreview::open(&audio).unwrap();
        let mut command = input_command("ffplay", &audio, &preview.file).unwrap();
        command
            .args(["-loop", "0", "-nodisp", "-loglevel", "error"])
            .env("SDL_AUDIODRIVER", "dummy")
            .env("SDL_VIDEODRIVER", "dummy")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        preview.child = Some(command.spawn().unwrap());
        let pid = preview.child.as_ref().unwrap().id();
        preview.stop();
        assert!(!preview.is_playing());
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            // SAFETY: signal 0 only queries this known child process.
            if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
                break;
            }
            assert!(Instant::now() < deadline, "player survived stop");
            thread::sleep(Duration::from_millis(10));
        }
    }
}
