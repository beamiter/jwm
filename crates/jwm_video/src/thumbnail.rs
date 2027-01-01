//! One bounded child and a latest-request mailbox. GTK only handles snapshots.
use super::*;
use std::{
    collections::VecDeque,
    io::{Read, Write},
    os::unix::{net::UnixDatagram, process::CommandExt},
    process::{Command, Stdio},
    sync::Condvar,
    thread::{self, JoinHandle},
};
const WIDTH: u32 = 160;
const HEIGHT: u32 = 90;
const BYTES: usize = 160 * 90 * 4;
const HEADER: usize = 24;
// Exactly eight decoded 160×90 RGBA frames (460,800 pixel bytes, plus
// their fixed packet headers). Consumers share the immutable packet.
const CACHE_FRAMES: usize = 8;
const MAGIC: &[u8; 8] = b"JWMTILE1";
const VALID: &[u8; 8] = b"JWMVALID";
const CHANGED: &[u8; 8] = b"JWMVFAIL";
/// Immutable, shared decoded RGBA pixels. Retain the validated packet rather
/// than allocating and copying its payload for both the cache and GTK.
#[derive(Clone, Debug)]
pub struct ThumbnailPixels(Arc<PixelPacket>);

#[derive(Debug)]
struct PixelPacket {
    bytes: Box<[u8]>,
}

impl ThumbnailPixels {
    fn from_packet(bytes: Vec<u8>) -> Self {
        debug_assert_eq!(bytes.len(), HEADER + BYTES);
        Self(Arc::new(PixelPacket {
            bytes: bytes.into_boxed_slice(),
        }))
    }
}

impl AsRef<[u8]> for ThumbnailPixels {
    fn as_ref(&self) -> &[u8] {
        &self.0.bytes[HEADER..]
    }
}

impl std::ops::Deref for ThumbnailPixels {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.as_ref()
    }
}

#[derive(Clone, Debug)]
pub struct Thumbnail {
    pub source_id: u64,
    pub requested_seconds: f64,
    pub actual_seconds: f64,
    pub width: u32,
    pub height: u32,
    pub rgba: ThumbnailPixels,
}
struct Selection {
    id: u64,
    path: PathBuf,
    version: FileVersion,
    stamp: Vec<u8>,
    file: File,
}
struct Request {
    epoch: u64,
    selection: Selection,
    seconds: f64,
    validation: bool,
    cache_only: bool,
}
// Worker-local only: never persist previews or reuse across source or
// executable generations. A hit still requires the bounded validation child.
struct CacheSource {
    id: u64,
    path: PathBuf,
    version: FileVersion,
    stamp: Vec<u8>,
    executable: FileVersion,
}
#[derive(Default)]
struct FrameCache {
    source: Option<CacheSource>,
    frames: VecDeque<Thumbnail>,
}
impl FrameCache {
    fn prepare(&mut self, selection: &Selection, executable: Option<FileVersion>) {
        let same = self.source.as_ref().is_some_and(|source| {
            Some(source.executable) == executable
                && source.id == selection.id
                && source.path.as_os_str() == selection.path.as_os_str()
                && source.version == selection.version
                && source.stamp == selection.stamp
        });
        if !same {
            self.clear();
            self.source = executable.map(|executable| CacheSource {
                id: selection.id,
                path: selection.path.clone(),
                version: selection.version,
                stamp: selection.stamp.clone(),
                executable,
            });
        }
    }

    fn clear(&mut self) {
        self.source = None;
        self.frames.clear();
    }

    fn take(&mut self, seconds: f64) -> Option<Thumbnail> {
        let index = self
            .frames
            .iter()
            .position(|frame| frame.requested_seconds.to_bits() == seconds.to_bits())?;
        self.frames.remove(index)
    }

    fn remember(&mut self, frame: &Thumbnail) {
        if self
            .source
            .as_ref()
            .is_none_or(|source| source.id != frame.source_id)
            || frame.width != WIDTH
            || frame.height != HEIGHT
            || frame.rgba.len() != BYTES
        {
            return;
        }
        let _ = self.take(frame.requested_seconds);
        if self.frames.len() == CACHE_FRAMES {
            self.frames.pop_back();
        }
        self.frames.push_front(frame.clone());
    }
}

// A bounded advisory mirror for early cache-only admission. The worker's
// cache, executable and selection identity remain authoritative.
fn update_cached_targets(shared: &Shared, cache: &FrameCache) {
    if let Ok(mut mailbox) = shared.mailbox.lock() {
        mailbox.cached_targets.clear();
        mailbox.cached_targets.extend(
            cache
                .frames
                .iter()
                .map(|frame| (frame.source_id, frame.requested_seconds.to_bits())),
        );
    }
}

fn executable_version(path: &Path) -> Option<FileVersion> {
    let metadata = std::fs::metadata(path).ok()?;
    metadata.is_file().then(|| FileVersion::from(&metadata))
}

struct ResultFrame {
    epoch: u64,
    id: u64,
    version: FileVersion,
    frame: Result<Thumbnail, String>,
}
#[derive(Default)]
struct Mailbox {
    cached_targets: Vec<(u64, u64)>,
    request: Option<Request>,
    result: Option<ResultFrame>,
    closed: bool,
}
struct Shared {
    mailbox: Mutex<Mailbox>,
    wake: Condvar,
    epoch: AtomicU64,
    closed: AtomicBool,
    result_wake: Option<UnixDatagram>,
}
pub struct Thumbnailer {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}
impl Engine {
    pub fn source_generation(&self) -> Option<u64> {
        self.inner
            .source
            .lock()
            .ok()
            .and_then(|s| s.as_ref().map(|s| s.id))
    }
    pub fn seek_for_source(&self, id: u64, seconds: f64) -> Result<(), String> {
        if self.source_generation() != Some(id) {
            return Err("The selected video changed before seeking".into());
        }
        self.seek(seconds)
    }
}
fn snapshot(engine: &Engine) -> Result<Selection, String> {
    let source = engine.inner.source.lock().map_err(|e| e.to_string())?;
    let source = source.as_ref().ok_or("Open a video to preview")?;
    let local = source
        .local()
        .ok_or("Thumbnails are available for local videos")?;
    if local.display_path_only {
        return Err("Thumbnail previews require a directly opened path".into());
    }
    Ok(Selection {
        id: source.id,
        path: local.path.clone(),
        version: local.version,
        stamp: local.stamp.clone(),
        file: local.file.try_clone().map_err(|e| e.to_string())?,
    })
}
fn publish(shared: &Shared, request: &Request, frame: Result<Thumbnail, String>) {
    if shared.epoch.load(Ordering::Acquire) != request.epoch {
        return;
    }
    let mut mailbox = shared.mailbox.lock().unwrap();
    if !mailbox.closed && shared.epoch.load(Ordering::Acquire) == request.epoch {
        let notify = mailbox.result.is_none();
        mailbox.result = Some(ResultFrame {
            epoch: request.epoch,
            id: request.selection.id,
            version: request.selection.version,
            frame,
        });
        drop(mailbox);
        // The mailbox remains authoritative; a datagram is only a wake hint.
        // A full socket already has a pending hint, and the old timer is the
        // fallback for any other notification failure.
        if notify && let Some(wake) = &shared.result_wake {
            let _ = wake.send(&[1]);
        }
    }
}
impl Thumbnailer {
    pub fn new() -> Result<Self, String> {
        Self::with_executable(PathBuf::from("/proc/self/exe"))
    }
    pub fn with_executable(executable: PathBuf) -> Result<Self, String> {
        Self::with_executable_and_wake(executable, None)
    }

    /// Optional nonblocking result notification. The receiver still has to
    /// poll with the current engine; it carries no frame or source identity.
    pub fn with_executable_and_wake(
        executable: PathBuf,
        result_wake: Option<UnixDatagram>,
    ) -> Result<Self, String> {
        if let Some(wake) = &result_wake {
            wake.set_nonblocking(true).map_err(|e| e.to_string())?;
        }
        let shared = Arc::new(Shared {
            mailbox: Mutex::new(Mailbox::default()),
            wake: Condvar::new(),
            epoch: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            result_wake,
        });
        let worker = shared.clone();
        let thread = thread::Builder::new()
            .name("video-thumbnail".into())
            .spawn(move || {
                let mut cache = FrameCache::default();
                loop {
                    let request = {
                        let mut m = worker.mailbox.lock().unwrap();
                        while m.request.is_none() && !m.closed {
                            m = worker.wake.wait(m).unwrap();
                        }
                        if m.closed {
                            break;
                        }
                        m.request.take().unwrap()
                    };
                    let executable_before = executable_version(&executable);
                    cache.prepare(&request.selection, executable_before);
                    if request.validation {
                        if let Err(error) = run_child(&executable, &request, &worker, true) {
                            cache.clear();
                            update_cached_targets(&worker, &cache);
                            publish(&worker, &request, Err(error));
                        } else {
                            update_cached_targets(&worker, &cache);
                        }
                        continue;
                    }
                    let cached = cache.take(request.seconds);
                    if request.cache_only && cached.is_none() {
                        // A stale advisory key can only miss. Never start
                        // a decoder before the normal hover deadline.
                        update_cached_targets(&worker, &cache);
                        continue;
                    }
                    let result = if let Some(frame) = cached {
                        // Even a previously decoded frame is not actionable
                        // until the original descriptor/path/version witness
                        // is rechecked by the same bounded child protocol.
                        run_child(&executable, &request, &worker, true).and_then(|_| {
                            if executable_version(&executable) != executable_before {
                                return Err("Preview worker changed; retry".into());
                            }
                            Ok(frame)
                        })
                    } else {
                        run_child(&executable, &request, &worker, false)
                            .and_then(|bytes| decode_result(&request, bytes))
                    };
                    if executable_version(&executable) != executable_before {
                        cache.clear();
                    }
                    if let Ok(frame) = &result {
                        if !worker.closed.load(Ordering::Acquire)
                            && worker.epoch.load(Ordering::Acquire) == request.epoch
                        {
                            cache.remember(frame);
                        }
                    } else {
                        cache.clear();
                    }
                    update_cached_targets(&worker, &cache);
                    publish(&worker, &request, result);
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }
    pub fn request(&self, engine: &Engine, seconds: f64) -> Result<u64, String> {
        if !seconds.is_finite()
            || seconds < 0.
            || gst::ClockTime::try_from_seconds_f64(seconds).is_err()
        {
            return Err("Preview time is outside the video".into());
        }
        if engine.decoded_frames() == 0 {
            return Err("Wait for a displayed video".into());
        }
        self.enqueue_preview(snapshot(engine)?, seconds, false)
    }

    /// Start only an exact remembered tile's existing validation child.
    /// A stale hint is a silent miss; normal admission remains on its
    /// original deadline. No new decode can originate from this request.
    pub fn request_cached(&self, engine: &Engine, seconds: f64) -> Result<bool, String> {
        if !seconds.is_finite() || seconds < 0. || engine.decoded_frames() == 0 {
            return Ok(false);
        }
        let Some(id) = engine.source_generation() else {
            return Ok(false);
        };
        let key = (id, seconds.to_bits());
        if !self
            .shared
            .mailbox
            .lock()
            .map_err(|e| e.to_string())?
            .cached_targets
            .contains(&key)
        {
            return Ok(false);
        }
        let selection = snapshot(engine)?;
        if selection.id != id {
            return Ok(false);
        }
        self.enqueue_preview(selection, seconds, true).map(|_| true)
    }

    fn enqueue_preview(
        &self,
        selection: Selection,
        seconds: f64,
        cache_only: bool,
    ) -> Result<u64, String> {
        let epoch = self.shared.epoch.fetch_add(1, Ordering::AcqRel) + 1;
        let mut m = self.shared.mailbox.lock().map_err(|e| e.to_string())?;
        if m.closed {
            return Err("Timeline preview is closed".into());
        }
        m.result = None;
        m.request = Some(Request {
            epoch,
            selection,
            seconds,
            validation: false,
            cache_only,
        });
        self.shared.wake.notify_one();
        Ok(epoch)
    }
    /// Coalesced, asynchronous validation of a depicted preview. No filesystem IO here.
    pub fn revalidate(&self, engine: &Engine) -> Result<(), String> {
        let selection = snapshot(engine)?;
        let mut m = self.shared.mailbox.lock().map_err(|e| e.to_string())?;
        if !m.closed && m.request.is_none() {
            m.request = Some(Request {
                epoch: self.shared.epoch.load(Ordering::Acquire),
                selection,
                seconds: 0.,
                validation: true,
                cache_only: false,
            });
            self.shared.wake.notify_one();
        }
        Ok(())
    }
    pub fn cancel(&self) {
        self.shared.epoch.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut m) = self.shared.mailbox.lock() {
            m.request = None;
            m.result = None;
        }
        self.shared.wake.notify_one();
    }
    pub fn poll(&self, engine: &Engine) -> Option<Result<Thumbnail, String>> {
        let result = self.shared.mailbox.lock().ok()?.result.take()?;
        let source = engine.inner.source.lock().ok()?;
        let source = source.as_ref()?;
        if result.epoch != self.shared.epoch.load(Ordering::Acquire)
            || source.id != result.id
            || source
                .local()
                .is_none_or(|local| local.version != result.version)
        {
            return None;
        }
        Some(result.frame)
    }
    pub fn shutdown(&mut self) {
        self.cancel();
        self.shared.closed.store(true, Ordering::Release);
        if let Ok(mut m) = self.shared.mailbox.lock() {
            m.closed = true;
        }
        self.shared.wake.notify_one();
        drop(self.thread.take());
    }
}
impl Drop for Thumbnailer {
    fn drop(&mut self) {
        self.shutdown();
    }
}
fn signal(child: &mut std::process::Child) {
    if matches!(child.try_wait(), Ok(None)) {
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
        let _ = child.kill();
    }
}
fn retire(mut child: std::process::Child) {
    signal(&mut child);
    let _ = thread::Builder::new()
        .name("thumbnail-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        });
}
fn run_child(
    executable: &Path,
    request: &Request,
    shared: &Shared,
    validation: bool,
) -> Result<Vec<u8>, String> {
    let mut command = Command::new(executable);
    command.arg(if validation {
        "--thumbnail-validate"
    } else {
        "--thumbnail-worker"
    });
    if !validation {
        command.arg(request.seconds.to_string());
    }
    command
        .arg(
            request
                .selection
                .stamp
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
        )
        .arg(&request.selection.path)
        .process_group(0)
        .stdin(Stdio::from(
            request
                .selection
                .file
                .try_clone()
                .map_err(|e| e.to_string())?,
        ))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("GST_DEBUG", "0")
        .env("GST_REGISTRY_FORK", "no")
        .env("OPENBLAS_NUM_THREADS", "1")
        .env("OMP_NUM_THREADS", "1")
        .env("MKL_NUM_THREADS", "1");
    let parent = std::process::id();
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent as i32 {
                libc::_exit(125)
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("Preview worker unavailable: {e}"))?;
    let mut output = child.stdout.take().unwrap();
    unsafe {
        let flags = libc::fcntl(output.as_raw_fd(), libc::F_GETFL);
        if flags < 0 || libc::fcntl(output.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) < 0
        {
            retire(child);
            return Err("Cannot read preview worker".into());
        }
    }
    let max = if validation { 8 } else { HEADER + BYTES };
    // A frame may exceed a kernel pipe reduced by the per-user soft limit.
    // Preserve the original frame wait cadence for larger pipes.
    let pipe_capacity = unsafe { libc::fcntl(output.as_raw_fd(), libc::F_GETPIPE_SZ) };
    let drain_ready = pipe_capacity > 0 && (pipe_capacity as usize) < max;
    let mut bytes = Vec::with_capacity(max);
    let mut chunk = [0; 8192];
    let began = Instant::now();
    // A validation child returns only an eight-byte status packet. A
    // Linux pidfd can wake the existing bounded check loop promptly on
    // exit, without accepting a packet before a successful child status.
    // Kernels/sandboxes without pidfd keep the original polling cadence.
    let validation_exit = if validation {
        use std::os::fd::{FromRawFd, OwnedFd};
        // SAFETY: the child is owned and has not been reaped; the
        // syscall takes only its PID and zero flags, no borrowed pointers.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id() as libc::pid_t, 0u32) };
        if fd >= 0 {
            // SAFETY: a successful pidfd_open returns a new owned fd.
            Some(unsafe { OwnedFd::from_raw_fd(fd as std::os::fd::RawFd) })
        } else {
            None
        }
    } else {
        None
    };
    let mut aborted = None;
    let status = loop {
        if shared.closed.load(Ordering::Acquire) {
            retire(child);
            return Err("Preview closed".into());
        }
        if aborted.is_none()
            && (shared.epoch.load(Ordering::Acquire) != request.epoch
                || began.elapsed() > Duration::from_secs(2))
        {
            signal(&mut child);
            aborted = Some("Preview cancelled or timed out".to_owned());
            if shared.epoch.load(Ordering::Acquire) == request.epoch {
                publish(shared, request, Err(aborted.clone().unwrap()));
            }
        }
        let mut made_progress = false;
        match output.read(&mut chunk) {
            Ok(0) => (),
            Ok(count) => {
                if aborted.is_none() {
                    if bytes.len() + count > max {
                        signal(&mut child);
                        aborted = Some("Preview worker exceeded its frame limit".into());
                    } else {
                        bytes.extend_from_slice(&chunk[..count]);
                        made_progress = true;
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => (),
            Err(e) => {
                signal(&mut child);
                aborted = Some(e.to_string());
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => (),
            Err(error) => {
                retire(child);
                return Err(error.to_string());
            }
        }
        if !drain_ready || !made_progress || aborted.is_some() {
            if let Some(exit) = &validation_exit
                && aborted.is_none()
            {
                // Wait for exit, not pipe readability: receiving the packet
                // before the worker exits otherwise incurs another sleep.
                // The original 5 ms cancellation/timeout check bound stays.
                let mut ready = libc::pollfd {
                    fd: exit.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: ready is a live, single pollfd for the duration of the call.
                let polled = unsafe { libc::poll(&mut ready, 1, 5) };
                if (polled < 0
                    && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted)
                    || (polled > 0 && ready.revents & (libc::POLLIN | libc::POLLHUP) == 0)
                {
                    thread::sleep(Duration::from_millis(5));
                }
            } else {
                thread::sleep(Duration::from_millis(5));
            }
        }
    };
    if let Some(error) = aborted {
        return Err(error);
    }
    output
        .take((max + 1 - bytes.len()) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes == CHANGED {
        return Err("Video changed; reopen it to preview".into());
    }
    if !status.success() || bytes.len() != max || validation && bytes != VALID {
        return Err("Preview could not be decoded or validated".into());
    }
    Ok(bytes)
}
fn decode_result(request: &Request, bytes: Vec<u8>) -> Result<Thumbnail, String> {
    if bytes.len() != HEADER + BYTES || &bytes[..8] != MAGIC {
        return Err("Invalid preview response".into());
    }
    let width = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let height = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
    if width != WIDTH || height != HEIGHT {
        return Err("Invalid preview dimensions".into());
    }
    let time = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
    Ok(Thumbnail {
        source_id: request.selection.id,
        requested_seconds: request.seconds,
        actual_seconds: time as f64 / 1e9,
        width,
        height,
        rgba: ThumbnailPixels::from_packet(bytes),
    })
}
fn limits() -> Result<(), String> {
    for (resource, bound) in [
        (libc::RLIMIT_AS, 2u64 * 1024 * 1024 * 1024),
        (libc::RLIMIT_DATA, 512u64 * 1024 * 1024),
        (libc::RLIMIT_CPU, 2u64),
    ] {
        let limit = libc::rlimit {
            rlim_cur: bound,
            rlim_max: bound,
        };
        if unsafe { libc::setrlimit(resource, &limit) } != 0 {
            return Err("Cannot bound preview resources".into());
        }
    }
    Ok(())
}
fn validate(file: &File, expected: &str, path: &Path) -> Result<(), String> {
    let held = file.metadata().map_err(|e| e.to_string())?;
    let current = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    let stamp = resume::stamp(&held)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    if !held.is_file()
        || !current.is_file()
        || FileVersion::from(&held) != FileVersion::from(&current)
        || stamp != expected
    {
        return Err("Video changed".into());
    }
    Ok(())
}
fn input(expected: &str, path: &Path) -> Result<File, String> {
    use std::os::fd::FromRawFd;
    limits()?;
    let file = unsafe { File::from_raw_fd(0) };
    if let Err(error) = validate(&file, expected, path) {
        let _ = std::io::stdout().write_all(CHANGED);
        return Err(error);
    }
    Ok(file)
}
pub fn run_validation(expected: &str, path: &Path) -> Result<(), String> {
    let _file = input(expected, path)?;
    std::io::stdout()
        .write_all(VALID)
        .map_err(|e| e.to_string())
}
// Only verified MPEG-4 AAC caps: do not expose unknown audio, mixed
// alternatives, raw media, container or adaptive-source caps.
fn preview_aac_caps(caps: &gst::CapsRef) -> bool {
    !caps.is_empty()
        && !caps.is_any()
        && caps.iter().all(|structure| {
            structure.name() == "audio/mpeg" && structure.get::<i32>("mpegversion").ok() == Some(4)
        })
}

// Only the independently verified mapping-family-zero Opus mono/stereo
// shape. Leave unfamiliar channel mappings, incomplete headers, raw audio,
// mixed alternatives and every other codec on the existing decode path.
fn preview_opus_caps(caps: &gst::CapsRef) -> bool {
    if !caps.is_fixed() || caps.size() != 1 {
        return false;
    }
    let Some(structure) = caps.structure(0) else {
        return false;
    };
    if structure.name() != "audio/x-opus"
        || structure.get::<i32>("rate").ok() != Some(48000)
        || structure.get::<i32>("channel-mapping-family").ok() != Some(0)
        || structure.get::<i32>("stream-count").ok() != Some(1)
    {
        return false;
    }
    let Ok(channels @ (1 | 2)) = structure.get::<i32>("channels") else {
        return false;
    };
    if structure.get::<i32>("coupled-count").ok() != Some(channels - 1) {
        return false;
    }
    let Ok(headers) = structure.get::<gst::Array>("streamheader") else {
        return false;
    };
    let [head, tags] = headers.as_slice() else {
        return false;
    };
    let (Ok(head), Ok(tags)) = (head.get::<gst::Buffer>(), tags.get::<gst::Buffer>()) else {
        return false;
    };
    // Mapping family zero's identification header has no channel table.
    if head.size() != 19 || tags.size() < 16 || tags.size() > 1024 * 1024 {
        return false;
    }
    let (Ok(head), Ok(tags)) = (head.map_readable(), tags.map_readable()) else {
        return false;
    };
    let head = head.as_slice();
    head.starts_with(b"OpusHead")
        && head[8] == 1
        && head[9] == channels as u8
        && head[18] == 0
        && preview_opus_tags(tags.as_slice())
}

fn preview_opus_tags(bytes: &[u8]) -> bool {
    // Verify the bounded vendor/comment framing without allocating text or
    // interpreting tags. OpusTags permits trailing padding after comments.
    let Some(mut rest) = bytes.strip_prefix(b"OpusTags") else {
        return false;
    };
    fn count(bytes: &mut &[u8]) -> Option<usize> {
        let (length, rest) = bytes.split_first_chunk::<4>()?;
        *bytes = rest;
        usize::try_from(u32::from_le_bytes(*length)).ok()
    }
    let Some(vendor_length) = count(&mut rest) else {
        return false;
    };
    let Some(after_vendor) = rest.get(vendor_length..) else {
        return false;
    };
    rest = after_vendor;
    let Some(comments) = count(&mut rest) else {
        return false;
    };
    if comments > rest.len() / 4 {
        return false;
    }
    for _ in 0..comments {
        let Some(length) = count(&mut rest) else {
            return false;
        };
        let Some(after_comment) = rest.get(length..) else {
            return false;
        };
        rest = after_comment;
    }
    true
}

// A tightly packed mapped plane already has the exact wire layout. Keep
// the frame mapped through the write; padded planes still copy row by row.
fn preview_pixels(data: &[u8], stride: usize) -> Result<std::borrow::Cow<'_, [u8]>, String> {
    let row = WIDTH as usize * 4;
    let height = HEIGHT as usize;
    let required = stride
        .checked_mul(height - 1)
        .and_then(|offset| offset.checked_add(row))
        .filter(|required| stride >= row && *required <= data.len())
        .ok_or("Invalid preview plane")?;
    if stride == row {
        return Ok(std::borrow::Cow::Borrowed(&data[..required]));
    }
    let mut rgba = Vec::with_capacity(BYTES);
    for y in 0..height {
        rgba.extend_from_slice(&data[y * stride..y * stride + row]);
    }
    Ok(std::borrow::Cow::Owned(rgba))
}

pub fn run_worker(seconds: &str, expected: &str, path: &Path) -> Result<(), String> {
    let seconds = seconds.parse::<f64>().map_err(|e| e.to_string())?;
    if !seconds.is_finite() || seconds < 0. {
        return Err("Invalid preview time".into());
    }
    let file = input(expected, path)?;
    gst::init().map_err(|e| e.to_string())?;
    let pipeline = gst::ElementFactory::make("playbin")
        .build()
        .map_err(|e| e.to_string())?;
    network::install(
        &pipeline,
        Arc::new(Mutex::new(None)),
        Arc::new(Mutex::new(vec![
            gtk::gio::File::for_path("/proc/self/fd/0")
                .uri()
                .to_string(),
        ])),
    );
    if let Ok(bin) = pipeline.clone().dynamic_cast::<gst::Bin>() {
        bin.connect_deep_element_added(|_, _, element| {
            // Thumbnail output is video-only. Preserve the earlier source
            // admission handler and expose known compressed audio without
            // constructing its decoder. Never affect regular playback.
            if element
                .factory()
                .is_some_and(|f| f.name() == "uridecodebin")
            {
                element.connect("autoplug-continue", false, |values| {
                    let audio = values[2]
                        .get::<gst::Caps>()
                        .is_ok_and(|caps| preview_aac_caps(&caps) || preview_opus_caps(&caps));
                    Some((!audio).to_value())
                });
            }
            if element
                .factory()
                .is_some_and(|factory| factory.name().starts_with("avdec_"))
                && element.find_property("max-threads").is_some()
            {
                element.set_property("max-threads", 1i32);
            }
        });
    }
    let sink = gst_app::AppSink::builder()
        .caps(
            &gst::Caps::builder("video/x-raw")
                .field("format", "RGBA")
                .field("width", WIDTH as i32)
                .field("height", HEIGHT as i32)
                .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
                .build(),
        )
        .max_buffers(1)
        .drop(true)
        .sync(false)
        .build();
    pipeline.set_property("video-sink", &sink);
    let flags = pipeline.property_value("flags");
    let class = gtk::glib::FlagsClass::with_type(flags.type_()).ok_or("Missing playback flags")?;
    let mut flags = flags;
    for name in ["audio", "text", "vis"] {
        flags = class
            .unset_by_nick(flags, name)
            .map_err(|_| "Missing preview flag")?;
    }
    flags = class
        .set_by_nick(flags, "force-sw-decoders")
        .map_err(|_| "No software preview decoder")?;
    pipeline.set_property_from_value("flags", &flags);
    pipeline.set_property(
        "uri",
        gtk::gio::File::for_path("/proc/self/fd/0").uri().as_str(),
    );
    let result = (|| {
        pipeline
            .set_state(gst::State::Paused)
            .map_err(|e| e.to_string())?;
        let began = Instant::now();
        let pull = || -> Result<gst::Sample, String> {
            loop {
                if let Some(sample) = sink.try_pull_preroll(gst::ClockTime::from_mseconds(10)) {
                    return Ok(sample);
                }
                if began.elapsed() > Duration::from_millis(1700) {
                    return Err("Preview decode timeout".into());
                }
                if let Some(error) = pipeline
                    .bus()
                    .unwrap()
                    .pop_filtered(&[gst::MessageType::Error])
                {
                    return Err(format!("{error:?}"));
                }
            }
        };
        drop(pull()?);
        pipeline
            .seek_simple(
                gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                gst::ClockTime::try_from_seconds_f64(seconds).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
        let sample = pull()?;
        let info = gst_video::VideoInfo::from_caps(sample.caps().ok_or("Missing preview caps")?)
            .map_err(|e| e.to_string())?;
        if info.width() != WIDTH || info.height() != HEIGHT {
            return Err("Invalid preview dimensions".into());
        }
        let buffer = sample.buffer().ok_or("Missing preview frame")?;
        let time = sample
            .segment()
            .and_then(|s| s.downcast_ref::<gst::ClockTime>())
            .and_then(|s| s.to_stream_time(buffer.pts()))
            .ok_or("Missing preview timestamp")?;
        let frame = gst_video::VideoFrame::from_buffer_readable(buffer.to_owned(), &info)
            .map_err(|_| "Preview frame could not be mapped".to_owned())?;
        let data = frame.plane_data(0).map_err(|e| e.to_string())?;
        let stride =
            usize::try_from(frame.plane_stride()[0]).map_err(|_| "Invalid preview stride")?;
        let rgba = preview_pixels(data, stride)?;
        if let Err(error) = validate(&file, expected, path) {
            let _ = std::io::stdout().write_all(CHANGED);
            return Err(error);
        }
        let mut out = std::io::stdout().lock();
        out.write_all(MAGIC)
            .and_then(|_| out.write_all(&WIDTH.to_le_bytes()))
            .and_then(|_| out.write_all(&HEIGHT.to_le_bytes()))
            .and_then(|_| out.write_all(&time.nseconds().to_le_bytes()))
            .and_then(|_| out.write_all(rgba.as_ref()))
            .map_err(|e| e.to_string())
    })();
    let _ = pipeline.set_state(gst::State::Null);
    result
}

#[cfg(test)]
mod result_wake_tests {
    use super::*;

    #[test]
    fn preview_pixels_borrow_packed_and_repack_padded_rows_exactly() {
        let row = WIDTH as usize * 4;
        let expected: Vec<u8> = (0..BYTES)
            .map(|i| (i.wrapping_mul(73) % 251) as u8)
            .collect();
        for padding in [0, 1, 16, 64, 1024] {
            for suffix in [0, 7] {
                let stride = row + padding;
                let length = stride * (HEIGHT as usize - 1) + row;
                let mut data = vec![255; length + suffix];
                for y in 0..HEIGHT as usize {
                    data[y * stride..y * stride + row]
                        .copy_from_slice(&expected[y * row..(y + 1) * row]);
                }
                let pixels = preview_pixels(&data, stride).unwrap();
                assert_eq!(pixels.as_ref(), expected);
                if padding == 0 {
                    assert!(matches!(&pixels, std::borrow::Cow::Borrowed(_)));
                    assert_eq!(pixels.as_ptr(), data.as_ptr());
                } else {
                    assert!(matches!(&pixels, std::borrow::Cow::Owned(_)));
                }
                assert!(preview_pixels(&data[..length - 1], stride).is_err());
            }
        }
        for stride in [0, row - 1, usize::MAX] {
            assert!(preview_pixels(&expected, stride).is_err());
        }
    }

    #[test]
    fn mapped_preview_plane_writes_original_packet_bytes() {
        gst::init().unwrap();
        let info = gst_video::VideoInfo::builder(gst_video::VideoFormat::Rgba, WIDTH, HEIGHT)
            .build()
            .unwrap();
        let expected: Vec<u8> = (0..BYTES)
            .map(|i| (i.wrapping_mul(31) % 251) as u8)
            .collect();
        let buffer = gst::Buffer::from_mut_slice(expected.clone());
        let frame = gst_video::VideoFrame::from_buffer_readable(buffer, &info).unwrap();
        let data = frame.plane_data(0).unwrap();
        let stride = usize::try_from(frame.plane_stride()[0]).unwrap();
        assert_eq!(stride, WIDTH as usize * 4);
        let rgba = preview_pixels(data, stride).unwrap();
        assert_eq!(rgba.as_ptr(), data.as_ptr());
        let mut packet = Vec::with_capacity(HEADER + BYTES);
        packet.write_all(MAGIC).unwrap();
        packet.write_all(&WIDTH.to_le_bytes()).unwrap();
        packet.write_all(&HEIGHT.to_le_bytes()).unwrap();
        packet.write_all(&123u64.to_le_bytes()).unwrap();
        packet.write_all(rgba.as_ref()).unwrap();
        assert_eq!(&packet[HEADER..], expected.as_slice());
    }

    #[test]
    fn preview_aac_admission_is_narrow_and_rejects_mixed_caps() {
        gst::init().unwrap();
        for (caps, expected) in [
            ("audio/mpeg,mpegversion=(int)4", true),
            (
                "audio/mpeg,mpegversion=(int)4,stream-format=(string)raw",
                true,
            ),
            (
                "audio/mpeg,mpegversion=(int)4;audio/mpeg,mpegversion=(int)4",
                true,
            ),
            ("audio/mpeg,mpegversion=(int)1", false),
            ("audio/mpeg,mpegversion=(int)2", false),
            ("audio/mpeg,mpegversion=(int){2,4}", false),
            ("audio/mpeg", false),
            ("audio/x-opus", false),
            ("audio/x-raw", false),
            ("audio/mpeg,mpegversion=(int)4;video/x-h264", false),
            ("application/x-hls", false),
            ("application/vnd.apple.mpegurl", false),
            ("application/dash+xml", false),
            ("ANY", false),
            ("EMPTY", false),
        ] {
            assert_eq!(
                preview_aac_caps(&caps.parse::<gst::Caps>().unwrap()),
                expected,
                "{caps}"
            );
        }
    }

    #[test]
    fn preview_opus_admission_checks_mapping_and_headers() {
        gst::init().unwrap();
        let mono = "audio/x-opus,rate=(int)48000,channels=(int)1,channel-mapping-family=(int)0,stream-count=(int)1,coupled-count=(int)0,streamheader=(buffer)<4f707573486561640101380180bb0000000000,4f707573546167730000000000000000>";
        let stereo = mono
            .replace("channels=(int)1", "channels=(int)2")
            .replace("coupled-count=(int)0", "coupled-count=(int)1")
            .replace("6401013801", "6401023801");
        for caps in [mono.to_owned(), stereo] {
            assert!(
                preview_opus_caps(&caps.parse::<gst::Caps>().unwrap()),
                "{caps}"
            );
        }
        for caps in [
            "audio/x-opus".to_owned(),
            mono.replace("channels=(int)1", "channels=(int)2"),
            mono.replace(
                "channel-mapping-family=(int)0",
                "channel-mapping-family=(int)1",
            ),
            mono.replace("stream-count=(int)1", "stream-count=(int)2"),
            mono.replace("rate=(int)48000", "rate=(int)44100"),
            mono.replace("channels=(int)1", "channels=(int){1,2}"),
            mono.replace("4f70757348656164", "0000000000000000"),
            mono.replace("4f70757354616773", "0000000000000000"),
            mono.replace("4f707573546167730000000000000000", "4f70757354616773"),
            mono.replace(
                "4f707573546167730000000000000000",
                "4f70757354616773ffffffff00000000",
            ),
            mono.replace(
                "4f707573546167730000000000000000",
                "4f707573546167730000000001000000",
            ),
            format!("{mono};audio/x-vorbis"),
            format!("{mono};video/x-h264"),
            "audio/x-vorbis".to_owned(),
            "ANY".to_owned(),
            "EMPTY".to_owned(),
        ] {
            assert!(
                !preview_opus_caps(&caps.parse::<gst::Caps>().unwrap()),
                "{caps}"
            );
        }
    }

    #[test]
    fn decoded_thumbnail_shares_only_payload_and_survives_cache_retirement() {
        let file = File::open("/dev/null").unwrap();
        let request = Request {
            epoch: 1,
            selection: Selection {
                id: 7,
                path: PathBuf::from("/dev/null"),
                version: FileVersion::from(&file.metadata().unwrap()),
                stamp: vec![1],
                file,
            },
            seconds: 3.,
            validation: false,
            cache_only: false,
        };
        let executable = executable_version(Path::new("/proc/self/exe")).unwrap();
        let mut packet = vec![0; HEADER + BYTES];
        packet[..8].copy_from_slice(MAGIC);
        packet[8..12].copy_from_slice(&WIDTH.to_le_bytes());
        packet[12..16].copy_from_slice(&HEIGHT.to_le_bytes());
        packet[16..24].copy_from_slice(&3_125_000_000_u64.to_le_bytes());
        for (i, byte) in packet[HEADER..].iter_mut().enumerate() {
            *byte = (i % 251) as u8;
        }
        let expected = packet[HEADER..].to_vec();
        let ptr = packet[HEADER..].as_ptr();
        let mut bad = packet.clone();
        bad[0] ^= 1;
        assert!(decode_result(&request, bad).is_err());
        let mut bad = packet.clone();
        bad[8] ^= 1;
        assert!(decode_result(&request, bad).is_err());
        assert!(decode_result(&request, packet[..packet.len() - 1].to_vec()).is_err());
        let frame = decode_result(&request, packet).unwrap();
        assert_eq!(frame.actual_seconds, 3.125);
        assert_eq!(frame.rgba.as_ref(), expected);
        assert_eq!(frame.rgba.as_ptr(), ptr);
        let mut cache = FrameCache::default();
        cache.prepare(&request.selection, Some(executable));
        cache.remember(&frame);
        let cached = cache.take(3.).unwrap();
        assert_eq!(cached.rgba.as_ptr(), ptr);
        cache.remember(&cached);
        // GTK's existing Bytes::from_owned owns a clone of the shared
        // immutable payload. Cache clear and producer drop cannot invalidate it.
        let display = gtk::glib::Bytes::from_owned(frame.rgba);
        drop(cached);
        cache.clear();
        assert_eq!(display.as_ref(), expected);
        assert_eq!(display.as_ref().as_ptr(), ptr);
    }

    #[test]
    fn cached_targets_are_bounded_exact_advisory_keys() {
        let file = File::open("/dev/null").unwrap();
        let selection = Selection {
            id: 7,
            path: PathBuf::from("/dev/null"),
            version: FileVersion::from(&file.metadata().unwrap()),
            stamp: vec![1],
            file,
        };
        let shared = Shared {
            mailbox: Mutex::new(Mailbox::default()),
            wake: Condvar::new(),
            epoch: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            result_wake: None,
        };
        let mut cache = FrameCache::default();
        cache.prepare(&selection, executable_version(Path::new("/proc/self/exe")));
        for index in 0..=CACHE_FRAMES {
            cache.remember(&Thumbnail {
                source_id: 7,
                requested_seconds: index as f64,
                actual_seconds: index as f64,
                width: WIDTH,
                height: HEIGHT,
                rgba: ThumbnailPixels::from_packet(vec![0; HEADER + BYTES]),
            });
        }
        update_cached_targets(&shared, &cache);
        let mailbox = shared.mailbox.lock().unwrap();
        assert_eq!(mailbox.cached_targets.len(), CACHE_FRAMES);
        assert!(!mailbox.cached_targets.contains(&(7, 0f64.to_bits())));
        assert!(!mailbox.cached_targets.contains(&(7, 1.000001f64.to_bits())));
        assert!(!mailbox.cached_targets.contains(&(8, 1f64.to_bits())));
        assert!(mailbox.cached_targets.contains(&(7, 1f64.to_bits())));
        drop(mailbox);
        cache.clear();
        update_cached_targets(&shared, &cache);
        assert!(shared.mailbox.lock().unwrap().cached_targets.is_empty());
    }

    #[test]
    fn frame_cache_is_bounded_exact_and_invalidates_source_and_executable() {
        let file = File::open("/dev/null").unwrap();
        let version = FileVersion::from(&file.metadata().unwrap());
        let mut selection = Selection {
            id: 7,
            path: PathBuf::from("/dev/null"),
            version,
            stamp: vec![1],
            file,
        };
        let executable = executable_version(Path::new("/proc/self/exe")).unwrap();
        let mut cache = FrameCache::default();
        cache.prepare(&selection, Some(executable));
        for index in 0..=CACHE_FRAMES {
            let frame = Thumbnail {
                source_id: 7,
                requested_seconds: index as f64,
                actual_seconds: index as f64,
                width: WIDTH,
                height: HEIGHT,
                rgba: ThumbnailPixels::from_packet(vec![index as u8; HEADER + BYTES]),
            };
            cache.remember(&frame);
        }
        assert_eq!(cache.frames.len(), CACHE_FRAMES);
        assert!(cache.take(0.).is_none());
        assert!(cache.take(1.000001).is_none());
        let one = cache.take(1.).unwrap();
        assert_eq!(one.rgba.as_ref(), &[1; BYTES]);
        cache.remember(&one);
        cache.prepare(&selection, Some(executable));
        assert_eq!(cache.take(1.).unwrap().actual_seconds, 1.);
        cache.remember(&one);
        selection.id += 1;
        cache.prepare(&selection, Some(executable));
        assert!(cache.frames.is_empty());
        cache.remember(&one);
        assert!(cache.frames.is_empty());
        let mut one = one;
        one.source_id = selection.id;
        cache.remember(&one);
        selection.version = executable;
        cache.prepare(&selection, Some(executable));
        assert!(cache.frames.is_empty());
        cache.remember(&one);
        selection.stamp.push(2);
        cache.prepare(&selection, Some(executable));
        assert!(cache.frames.is_empty());
        cache.remember(&one);
        selection.path.push("other");
        cache.prepare(&selection, Some(executable));
        assert!(cache.frames.is_empty());
        cache.remember(&one);
        cache.prepare(&selection, Some(version));
        assert!(cache.frames.is_empty());
        cache.remember(&one);
        cache.prepare(&selection, None);
        assert!(cache.frames.is_empty());
        cache.remember(&one);
        assert!(cache.frames.is_empty());
    }

    #[test]
    fn validation_wait_retains_exact_packet_and_successful_exit_gates() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let root = std::env::temp_dir().join(format!(
            "jwm-video-validation-exit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(root.clone());
        let source = root.join("source");
        std::fs::write(&source, b"owned fixture").unwrap();
        let file = File::open(&source).unwrap();
        let metadata = file.metadata().unwrap();
        let request = Request {
            epoch: 1,
            selection: Selection {
                id: 1,
                path: source,
                version: FileVersion::from(&metadata),
                stamp: resume::stamp(&metadata),
                file,
            },
            seconds: 0.,
            validation: true,
            cache_only: false,
        };
        let shared = Shared {
            mailbox: Mutex::new(Mailbox::default()),
            wake: Condvar::new(),
            epoch: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            result_wake: None,
        };
        let script = root.join("worker.sh");
        let set = |command: &str| {
            std::fs::write(&script, format!("#!/bin/sh\n{command}\n")).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        set("printf JWMVALID");
        assert_eq!(run_child(&script, &request, &shared, true).unwrap(), VALID);
        // A complete packet is not proof of successful exit. The worker
        // can emit it long before exiting with a failure.
        for bad in [
            "printf JWMVALID; sleep 0.06; exit 1",
            "printf JWMVALI",
            "printf JWMVALIDX",
            "printf INVALID!",
            "exit 0",
        ] {
            set(bad);
            assert!(
                run_child(&script, &request, &shared, true).is_err(),
                "{bad}"
            );
        }
        set("printf JWMVFAIL; exit 1");
        assert_eq!(
            run_child(&script, &request, &shared, true).unwrap_err(),
            "Video changed; reopen it to preview"
        );
        set("printf JWMVALID");
        assert_eq!(run_child(&script, &request, &shared, true).unwrap(), VALID);
    }

    #[test]
    fn notification_tracks_mailbox_not_stale_epochs_or_closed_receiver() {
        let (sender, receiver) = UnixDatagram::pair().unwrap();
        sender.set_nonblocking(true).unwrap();
        receiver.set_nonblocking(true).unwrap();
        let shared = Shared {
            mailbox: Mutex::new(Mailbox::default()),
            wake: Condvar::new(),
            epoch: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            result_wake: Some(sender),
        };
        let file = File::open("/dev/null").unwrap();
        let mut request = Request {
            epoch: 1,
            selection: Selection {
                id: 17,
                path: PathBuf::from("/dev/null"),
                version: FileVersion::from(&file.metadata().unwrap()),
                stamp: Vec::new(),
                file,
            },
            seconds: 1.,
            validation: false,
            cache_only: false,
        };
        let mut byte = [0; 1];
        let empty = |receiver: &UnixDatagram| {
            assert_eq!(
                receiver.recv(&mut [0; 1]).unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        };
        publish(&shared, &request, Err("first".into()));
        assert_eq!(receiver.recv(&mut byte).unwrap(), 1);
        publish(&shared, &request, Err("latest".into()));
        empty(&receiver);
        assert_eq!(
            shared
                .mailbox
                .lock()
                .unwrap()
                .result
                .take()
                .unwrap()
                .frame
                .unwrap_err(),
            "latest"
        );
        shared.epoch.store(2, Ordering::Release);
        publish(&shared, &request, Err("stale".into()));
        empty(&receiver);
        assert!(shared.mailbox.lock().unwrap().result.is_none());
        request.epoch = 2;
        publish(&shared, &request, Err("current".into()));
        assert_eq!(receiver.recv(&mut byte).unwrap(), 1);
        let frame = shared.mailbox.lock().unwrap().result.take().unwrap();
        assert_eq!((frame.epoch, frame.id), (2, 17));
        assert_eq!(frame.frame.unwrap_err(), "current");
        // A reader disappearing must not prevent fallback polling.
        drop(receiver);
        publish(&shared, &request, Err("fallback".into()));
        assert_eq!(
            shared
                .mailbox
                .lock()
                .unwrap()
                .result
                .take()
                .unwrap()
                .frame
                .unwrap_err(),
            "fallback"
        );
        shared.mailbox.lock().unwrap().closed = true;
        publish(&shared, &request, Err("closed".into()));
        assert!(shared.mailbox.lock().unwrap().result.is_none());
    }
}
