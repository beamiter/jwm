//! A bounded worker owns mpv and its private IPC socket. No shell, shared
//! filesystem socket, libmpv linkage, or compositor-thread I/O is involved.

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::cli::{MAX_FILES, MAX_INPUT_BYTES, Mode, Open};
use super::eva;
use super::knowledge::Invocation;
use super::model::State;
use std::collections::VecDeque;

mod knowledge;
pub(super) use knowledge::playback as knowledge_playback;

type EvaReceipts = Arc<Mutex<VecDeque<Value>>>;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const FRAME_LIMIT: usize = 1024 * 1024;
const QUEUE_CAPACITY: usize = 32;
pub type SharedState = Arc<Mutex<State>>;

#[derive(Debug)]
pub enum Action {
    Theme(Value),
    Open(Open),
    OpenEva { open: Open, request: Value },
    Play,
    Pause,
    Toggle,
    Stop,
    Next,
    Previous,
    Seek(i64),
    SetPosition { track: String, position: i64 },
    Volume(f64),
    Rate(f64),
    Loop(String),
    Shuffle(bool),
    Fullscreen(bool),
    Raise,
    Quit,
}

struct Request {
    action: Action,
    reply: oneshot::Sender<Result<(), String>>,
    deadline: Instant,
}

#[derive(Clone)]
pub struct Controller {
    tx: mpsc::SyncSender<Request>,
    pub state: SharedState,
    pub eva_receipts: EvaReceipts,
}

pub struct Worker {
    rx: mpsc::Receiver<Request>,
    state: SharedState,
    eva_receipts: EvaReceipts,
}

impl Controller {
    pub fn new() -> (Self, Worker) {
        let (tx, rx) = mpsc::sync_channel(QUEUE_CAPACITY);
        let state = Arc::new(Mutex::new(State::default()));
        let eva_receipts = Arc::new(Mutex::new(VecDeque::new()));
        (
            Self {
                tx,
                state: state.clone(),
                eva_receipts: eva_receipts.clone(),
            },
            Worker {
                rx,
                state,
                eva_receipts,
            },
        )
    }

    pub fn snapshot(&self) -> State {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub async fn submit(&self, action: Action) -> zbus::fdo::Result<()> {
        let (reply, result) = oneshot::channel();
        self.tx
            .try_send(Request {
                action,
                reply,
                deadline: Instant::now() + REQUEST_TIMEOUT,
            })
            .map_err(|error| {
                zbus::fdo::Error::Failed(match error {
                    mpsc::TrySendError::Full(_) => "player command queue is full".into(),
                    mpsc::TrySendError::Disconnected(_) => "player has exited".into(),
                })
            })?;
        tokio::time::timeout(REQUEST_TIMEOUT, result)
            .await
            .map_err(|_| zbus::fdo::Error::Failed("player command timed out".into()))?
            .map_err(|_| zbus::fdo::Error::Failed("player has exited".into()))?
            .map_err(zbus::fdo::Error::Failed)
    }
}

// mpv acknowledges playlist selection before asynchronous file loading finishes.
// An idle player can therefore already have a selected entry that must not be
// replaced by a later enqueue request. Only an unselected queue needs starting.
fn enqueue_should_start(idle: bool, playlist_pos: i64) -> bool {
    idle && playlist_pos == -1
}

fn check_action_deadline(now: Instant, deadline: Instant) -> Result<(), String> {
    if now >= deadline {
        Err("player request expired before execution".into())
    } else {
        Ok(())
    }
}

fn open_load_flag(enqueue: bool, start_enqueued: bool, index: usize) -> &'static str {
    match (enqueue, start_enqueued, index) {
        (false, _, 0) => "replace",
        (true, true, 0) => "append-play",
        _ => "append",
    }
}

impl Worker {
    pub(super) fn spawn_inner(
        self,
        initial: Open,
        headless: bool,
    ) -> oneshot::Receiver<Result<(), String>> {
        self.spawn_eva(initial, headless, None)
    }
    pub(super) fn spawn_eva(
        self,
        initial: Open,
        headless: bool,
        request: Option<Value>,
    ) -> oneshot::Receiver<Result<(), String>> {
        let (done, result) = oneshot::channel();
        let _ = std::thread::Builder::new()
            .name("jwm-player-ipc".into())
            .spawn(move || {
                let result = self.run(initial, headless, request);
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.alive = false;
                state.loaded = false;
                if let Err(error) = &result {
                    state.failure(error.clone());
                }
                drop(state);
                let _ = done.send(result);
            });
        result
    }

    fn run(&self, initial: Open, headless: bool, request: Option<Value>) -> Result<(), String> {
        let mut mpv = Mpv::spawn(self.state.clone(), initial.mode, headless)?;
        mpv.eva_receipts = self.eva_receipts.clone();
        for (id, property) in [
            "pause",
            "idle-active",
            "time-pos",
            "duration",
            "seekable",
            "volume",
            "mute",
            "fullscreen",
            "speed",
            "media-title",
            "metadata",
            "path",
            "playlist-pos",
            "playlist",
            "loop-file",
            "loop-playlist",
            "shuffle",
            "play-direction",
        ]
        .iter()
        .enumerate()
        {
            mpv.command(json!(["observe_property", id + 1, property]))?;
        }
        if let Some(request) = request {
            mpv.open_eva(initial, request, Instant::now() + REQUEST_TIMEOUT);
        } else {
            mpv.open(initial, Instant::now() + REQUEST_TIMEOUT)?;
        }
        let mut requested_quit = false;
        loop {
            // Capability readback failure is not player failure. Keep transport
            // exit handling below live, and permit Stop/Quit/Open regardless.
            let _ = mpv.refresh_loaded_properties();
            // One request per iteration keeps streaming property events and
            // child exit handling live even under a sustained command burst.
            match self.rx.try_recv() {
                Ok(request) if request.reply.is_closed() || Instant::now() >= request.deadline => {
                    let _ = request
                        .reply
                        .send(Err("player request expired before execution".into()));
                }
                Ok(request) => {
                    let quit = matches!(request.action, Action::Quit);
                    let result = mpv.action(request.action, request.deadline);
                    let _ = request.reply.send(result);
                    if quit {
                        requested_quit = true;
                        break;
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    requested_quit = true;
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
            match mpv.next_message() {
                Ok(Some(message)) => mpv.event(&message),
                Ok(None) => {}
                Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(error) => return Err(format!("mpv IPC failed: {error}")),
            }
            if mpv.refresh_position {
                mpv.refresh_position = false;
                mpv.publish_seek_position();
            }
            if let Some(status) = mpv.child.try_wait().map_err(|e| e.to_string())? {
                return if status.success() {
                    // Native window close can exit before we process the
                    // already-written end-file event and its final position.
                    if mpv.resume.is_some() {
                        for _ in 0..128 {
                            let Ok(Some(message)) = mpv.next_message() else {
                                break;
                            };
                            mpv.event(&message);
                        }
                    }
                    Ok(())
                } else {
                    Err(format!("mpv exited with {status}"))
                };
            }
        }
        if requested_quit {
            return Ok(());
        }
        // EOF is also how a decoder crash arrives. Preserve its failure
        // status instead of silently treating every closed socket as Quit.
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            if let Some(status) = mpv.child.try_wait().map_err(|e| e.to_string())? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(format!("mpv exited with {status}"))
                };
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Err("mpv disconnected unexpectedly".into())
    }
}

#[derive(Default)]
struct LoadRefresh {
    generation: u64,
    exhausted: bool,
    pending: Option<u64>,
    failure: Option<String>,
    retry_after: Option<Instant>,
    failures: u8,
}

impl LoadRefresh {
    fn event(&mut self, event: Option<&str>) {
        match event {
            Some("start-file" | "end-file" | "shutdown") => {
                self.pending = None;
                self.failure = None;
                self.retry_after = None;
                self.failures = 0;
                if let Some(next) = self.generation.checked_add(1) {
                    self.generation = next;
                } else {
                    self.exhausted = true;
                }
            }
            Some("file-loaded") if !self.exhausted => self.pending = Some(self.generation),
            _ => {}
        }
    }

    fn failed(&mut self, error: String, now: Instant) {
        self.failure = Some(error);
        self.failures = self.failures.saturating_add(1);
        self.retry_after = Some(now + Duration::from_millis(250));
        if self.failures >= 3 {
            self.pending = None;
        }
    }

    fn current(&self, generation: u64) -> bool {
        !self.exhausted && self.generation == generation && self.pending == Some(generation)
    }
}

struct Mpv {
    socket: UnixStream,
    child: Child,
    buffer: Vec<u8>,
    request_id: u64,
    state: SharedState,
    resume_index: usize,
    refresh_position: bool,
    load_refresh: LoadRefresh,
    seek_pending: bool,
    knowledge_seek_trace: Option<knowledge::SeekTrace>,
    _ui: Option<super::ui::Script>,
    eva_receipts: EvaReceipts,
    last_open_command_id: Option<u64>,
    mode: Mode,
    resume: Option<super::resume::Store>,
    allow_resume: bool,
}

// Keep IPC away from stdin: graphics/device initialization in mpv can close
// fd 0 and reuse it. Reserve a real descriptor before Command creates its exec
// error pipe; never dup2 onto a fixed number in pre_exec.
fn duplicate_for_decoder(fd: i32) -> std::io::Result<OwnedFd> {
    // Always duplicate with CLOEXEC, including when a closed standard stream
    // caused socketpair to allocate fd 0, 1 or 2. Other concurrent execs must not
    // inherit this endpoint while we prepare the decoder.
    let raw = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    if raw == -1 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fcntl returned a new descriptor owned only by this scope.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

// mpv's native X11 output honors --x11-name; the SDL X11 fallback
// instead takes both WM_CLASS atoms from SDL_VIDEO_X11_WMCLASS. Keep the
// existing native X11/Wayland arguments and renderer selection unchanged.
// Scope the SDL identity to this decoder process, never the parent desktop.
fn configure_decoder_window_identity(command: &mut Command) {
    command.env("SDL_VIDEO_X11_WMCLASS", "jwm-player");
}

fn spawn_decoder(
    mut command: Command,
    child_socket: UnixStream,
    input: Option<&std::fs::File>,
) -> std::io::Result<Child> {
    let ipc_fd = duplicate_for_decoder(child_socket.as_raw_fd())?;
    let media_fd = input
        .map(|file| duplicate_for_decoder(file.as_raw_fd()))
        .transpose()?;
    let ipc_raw = ipc_fd.as_raw_fd();
    let media_raw = media_fd.as_ref().map(AsRawFd::as_raw_fd);
    command
        .arg(format!("--input-ipc-client=fd://{ipc_raw}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    if let Some(raw) = media_raw {
        command.arg("--").arg(format!("fdclose://{raw}"));
    }
    // SAFETY: only async-signal-safe fcntl is called after fork. The owned fds
    // remain live through spawn, and only the child's copies lose CLOEXEC.
    unsafe {
        command.pre_exec(move || {
            for fd in [Some(ipc_raw), media_raw].into_iter().flatten() {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    // Retain the original CLOEXEC endpoint too: if it occupied stdin, do not
    // free fd 0 while Command is preparing its /dev/null standard streams.
    let result = command.spawn();
    // Also close on spawn failure. The parent must not keep a second endpoint
    // alive and hide decoder EOF from the worker.
    drop(ipc_fd);
    drop(child_socket);
    result
}

impl Mpv {
    fn spawn(state: SharedState, mode: Mode, headless: bool) -> Result<Self, String> {
        let resume = (!headless && mode == Mode::Video)
            .then(super::resume::Store::for_user)
            .flatten();
        Self::spawn_with_resume(state, mode, headless, resume)
    }

    fn spawn_with_resume(
        state: SharedState,
        mode: Mode,
        headless: bool,
        resume: Option<super::resume::Store>,
    ) -> Result<Self, String> {
        Self::spawn_with_input(state, mode, headless, resume, None)
    }

    fn spawn_with_input(
        state: SharedState,
        mode: Mode,
        headless: bool,
        resume: Option<super::resume::Store>,
        knowledge: Option<&Invocation>,
    ) -> Result<Self, String> {
        let (socket, child_socket) = UnixStream::pair().map_err(|e| e.to_string())?;
        socket
            .set_read_timeout(Some(Duration::from_millis(25)))
            .map_err(|e| e.to_string())?;
        socket
            .set_write_timeout(Some(COMMAND_TIMEOUT))
            .map_err(|e| e.to_string())?;
        let ui = knowledge
            .is_none_or(|invocation| !invocation.inspect)
            .then(super::ui::Script::create)
            .transpose()
            .map_err(|e| format!("cannot prepare player UI: {e}"))?;
        let mut command = Command::new("mpv");
        command.env_remove(eva::ENV);
        configure_decoder_window_identity(&mut command);
        command.args([
            "--no-config",
            "--no-terminal",
            "--input-terminal=no",
            "--idle=yes",
            "--force-window=yes",
            "--keep-open=no",
            "--title=JWM Player${?media-title: — ${media-title}}",
            "--wayland-app-id=jwm-player",
            "--x11-name=jwm-player",
            "--volume-max=100",
            "--ytdl=no",
            "--load-scripts=no",
            "--access-references=no",
            "--load-unsafe-playlists=no",
            "--osc=no",
            "--osd-bar=no",
            "--border=no",
            "--hwdec=auto-safe",
            "--sub-auto=fuzzy",
            "--input-default-bindings=yes",
            "--input-vo-keyboard=yes",
        ]);
        // Keep the audio output open across Music queue boundaries even when
        // adjacent tracks have different formats. mpv reconfigures its filters.
        if mode == Mode::Music {
            command.arg("--gapless-audio=yes");
        }
        // Keep JWM playback history independent of the user's mpv profile.
        command.args(["--resume-playback=no", "--save-position-on-quit=no"]);
        if let Some(ui) = &ui {
            command.arg(format!("--script={}", ui.path().display()));
        }
        // Leave audio-display at mpv's version-specific default: old mpv
        // calls it `attachment`, newer mpv `embedded-first`. Both show art.
        command.arg(if mode == Mode::Music {
            "--geometry=560x420"
        } else {
            "--autofit=80%x80%"
        });
        if headless {
            command.args(["--ao=null", "--vo=null", "--force-window=no"]);
        }
        if let Some(invocation) = knowledge {
            invocation.verify()?;
            command.args([
                "--pause=yes",
                "--idle=no",
                "--autoload-files=no",
                "--sub-auto=no",
                "--audio-file-auto=no",
            ]);
            // Metadata inspection has no window or drop target. Older mpv
            // releases lack this option, while graphical playback requires it
            // to keep external drops from replacing the verified source.
            if !headless {
                command.arg("--drag-and-drop=no");
            }
            command.arg(format!("--force-media-title={}", invocation.title));
        }
        let child = spawn_decoder(command, child_socket, knowledge.map(|value| &value.input))
            .map_err(|error| {
                format!("cannot start mpv: {error}. Install the mpv package to enable playback.")
            })?;
        Ok(Self {
            socket,
            child,
            buffer: Vec::new(),
            request_id: 0,
            state,
            resume_index: 0,
            refresh_position: false,
            load_refresh: LoadRefresh::default(),
            seek_pending: false,
            knowledge_seek_trace: None,
            _ui: ui,
            eva_receipts: Arc::new(Mutex::new(VecDeque::new())),
            last_open_command_id: None,
            mode,
            resume,
            allow_resume: !headless && knowledge.is_none(),
        })
    }

    fn snapshot(&self) -> State {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn event(&mut self, message: &Value) {
        if message["event"] == "start-file" {
            if let Some(store) = &mut self.resume {
                store.deactivate();
            }
        }
        if message["event"] == "end-file" {
            let state = self.snapshot();
            if let Some(store) = &mut self.resume {
                if message["reason"] == "eof" {
                    store.finished();
                } else if message["reason"] == "quit" {
                    store.save(state.position_us);
                }
            }
        }
        self.load_refresh.event(message["event"].as_str());
        if let Some(trace) = &mut self.knowledge_seek_trace {
            trace.event(message, self.load_refresh.generation, self.request_id);
        }
        match message["event"].as_str() {
            Some("seek") => self.seek_pending = true,
            Some("playback-restart") if self.seek_pending => {
                self.seek_pending = false;
                self.refresh_position = true;
            }
            Some("start-file" | "end-file") => {
                self.seek_pending = false;
                self.refresh_position = false;
            }
            _ => {}
        }
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .event(message);
    }

    fn next_message(&mut self) -> std::io::Result<Option<Value>> {
        loop {
            if let Some(end) = self.buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<_> = self.buffer.drain(..=end).collect();
                if line.len() == 1 {
                    continue;
                }
                // mpv documents that tags can contain invalid UTF-8. Replace
                // those bytes without dropping the entire state connection.
                let text = String::from_utf8_lossy(&line);
                let message = serde_json::from_str(&text)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                return Ok(Some(message));
            }
            if self.buffer.len() >= FRAME_LIMIT {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "mpv JSON frame exceeds 1 MiB",
                ));
            }
            let mut chunk = [0u8; 8192];
            let capacity = chunk.len().min(FRAME_LIMIT - self.buffer.len());
            match self.socket.read(&mut chunk[..capacity]) {
                Ok(0) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "mpv closed IPC",
                    ));
                }
                Ok(length) => self.buffer.extend_from_slice(&chunk[..length]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    fn send(&mut self, command: Value) -> Result<u64, String> {
        self.request_id += 1;
        let mut frame =
            serde_json::to_vec(&json!({"command": command, "request_id": self.request_id}))
                .map_err(|e| e.to_string())?;
        frame.push(b'\n');
        self.socket
            .write_all(&frame)
            .map_err(|e| format!("cannot write mpv command: {e}"))?;
        Ok(self.request_id)
    }

    fn command(&mut self, command: Value) -> Result<Value, String> {
        let trace_command = self
            .knowledge_seek_trace
            .as_ref()
            .and_then(|_| knowledge::SeekTrace::command_kind(&command));
        let id = self.send(command)?;
        let deadline = Instant::now() + COMMAND_TIMEOUT;
        if let (Some(trace), Some(kind)) = (&mut self.knowledge_seek_trace, trace_command) {
            trace.record(kind, self.load_refresh.generation, id);
        }
        while Instant::now() < deadline {
            if let Some(message) = self.next_message().map_err(|e| e.to_string())? {
                if message["request_id"].as_u64() == Some(id) {
                    if let (Some(trace), Some(kind)) =
                        (&mut self.knowledge_seek_trace, trace_command)
                    {
                        trace.reply(kind, self.load_refresh.generation, id, &message);
                    }
                    if message["error"] == "success" {
                        return Ok(message["data"].clone());
                    }
                    return Err(format!(
                        "mpv: {}",
                        message["error"].as_str().unwrap_or("command failed")
                    ));
                }
                self.event(&message);
            }
        }
        Err("mpv command timed out".into())
    }

    fn get(&mut self, property: &str) -> Result<Value, String> {
        let result = self.command(json!(["get_property", property]))?;
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .property(property, &result);
        Ok(result)
    }

    fn refresh_loaded_properties(&mut self) -> Result<(), String> {
        if self
            .load_refresh
            .retry_after
            .is_some_and(|at| Instant::now() < at)
        {
            return Err("player capabilities are awaiting readback".into());
        }
        let result = self.read_loaded_properties();
        if let Err(error) = &result {
            // Never advertise stale seek permission after a failed readback.
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.seekable = false;
            state.duration_us = None;
            // Three bounded attempts per load, spaced apart. A new load resets
            // the budget; a permanently failing property cannot busy-loop.
            if self.load_refresh.pending.is_some() {
                self.load_refresh.failed(error.clone(), Instant::now());
            }
        }
        result
    }

    fn read_loaded_properties(&mut self) -> Result<(), String> {
        // Property notifications are coalesced. A same-file loop can retain
        // identical mpv values while start-file cleared our cached capabilities.
        // Never call command from event(): replies can themselves dispatch events.
        for _ in 0..4 {
            if self.load_refresh.exhausted {
                return Err("player load generation exhausted".into());
            }
            let Some(generation) = self.load_refresh.pending else {
                return self.load_refresh.failure.clone().map_or(Ok(()), Err);
            };
            // Raw command replies must not mutate State before the generation
            // check: another start/end-file can arrive while waiting for either.
            let seekable = self.command(json!(["get_property", "seekable"]));
            if !self.load_refresh.current(generation) {
                continue;
            }
            let seekable = seekable?;
            let duration = self.command(json!(["get_property", "duration"]));
            if !self.load_refresh.current(generation) {
                continue;
            }
            // Streams may legitimately have no duration. Other failures are not
            // successful refreshes and must not admit a dependent command.
            let duration = match duration {
                Ok(value) => value,
                Err(error) if error == "mpv: property unavailable" => Value::Null,
                Err(error) => return Err(error),
            };
            if !seekable.is_boolean() {
                return Err("mpv returned an invalid seekability value".into());
            }
            if !duration.is_null() && super::model::microseconds(&duration).is_none() {
                return Err("mpv returned an invalid duration value".into());
            }
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.loaded {
                return Err("player load changed during capability refresh".into());
            }
            state.property("seekable", &seekable);
            state.property("duration", &duration);
            self.load_refresh.pending = None;
            self.load_refresh.failure = None;
            self.load_refresh.retry_after = None;
            self.load_refresh.failures = 0;
            drop(state);
            if self.resume.is_some() {
                let tracks = self.command(json!(["get_property", "track-list"]))?;
                let has_video = tracks.as_array().is_some_and(|tracks| {
                    tracks
                        .iter()
                        .any(|track| track["type"] == "video" && track["albumart"] != true)
                });
                if !has_video {
                    self.resume.as_mut().unwrap().deactivate();
                    return Ok(());
                }
                let path = self.command(json!(["get_property", "path"]))?;
                if self.load_refresh.generation != generation || self.load_refresh.exhausted {
                    continue;
                }
                let position = self
                    .resume
                    .as_mut()
                    .and_then(|store| store.activate(path.as_str().unwrap_or_default()));
                if let Some(position) = position {
                    self.command(json!([
                        "seek",
                        position as f64 / 1_000_000.0,
                        "absolute+exact"
                    ]))?;
                }
            }
            return Ok(());
        }
        Err("player load kept changing during capability refresh".into())
    }

    fn publish_seek_position(&mut self) {
        let track = self.snapshot().track_id;
        if let Ok(position) = self.command(json!(["get_property", "time-pos"])) {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.track_id == track
                && state.loaded
                && super::model::microseconds(&position).is_some()
            {
                state.property("time-pos", &position);
                state.seek_serial = state.seek_serial.wrapping_add(1);
            }
        }
    }

    fn open(&mut self, open: Open, deadline: Instant) -> Result<(), String> {
        self.last_open_command_id = None;
        if open.files.is_empty() {
            return self.raise();
        }
        let count = if open.enqueue {
            self.get("playlist-count")?.as_u64().unwrap_or(0) as usize
        } else {
            0
        };
        if count.saturating_add(open.files.len()) > MAX_FILES {
            return Err(format!(
                "playlist limit is {MAX_FILES} files; replace the playlist to open more"
            ));
        }
        let existing_bytes = if open.enqueue {
            self.get("playlist")?
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|entry| entry["filename"].as_str())
                .map(str::len)
                .sum::<usize>()
        } else {
            0
        };
        if existing_bytes.saturating_add(open.files.iter().map(String::len).sum::<usize>())
            > MAX_INPUT_BYTES
        {
            return Err(
                "playlist paths exceed the 128 KiB limit; replace the playlist to open more".into(),
            );
        }
        if !open.enqueue {
            check_action_deadline(Instant::now(), deadline)?;
            if (open.mode == Mode::Music) != (self.mode == Mode::Music) {
                let setting = if open.mode == Mode::Music {
                    "yes"
                } else {
                    "weak"
                };
                self.command(json!(["set_property", "gapless-audio", setting]))?;
            }
            self.mode = open.mode;
            if self.allow_resume {
                if open.mode == Mode::Video && self.resume.is_none() {
                    self.resume = super::resume::Store::for_user();
                } else if open.mode != Mode::Video {
                    self.resume = None;
                }
            }
        }
        let idle = self.get("idle-active")?.as_bool().unwrap_or(true);
        let start_enqueued = if open.enqueue && idle {
            let selected = self
                .get("playlist-pos")?
                .as_i64()
                .filter(|position| *position >= -1)
                .ok_or("mpv returned an invalid playlist position")?;
            enqueue_should_start(idle, selected)
        } else {
            false
        };
        // Local normalization happens at every API boundary, not in a shell.
        // These three-argument loadfile forms work before and after mpv 0.38.
        // append-play selects and starts an unselected queue atomically. Do not
        // append then set playlist-pos: startup prepare_playlist can select the
        // same index between those commands, making the setter a no-op while
        // mpv remains idle. append-play also preserves an already selected entry.
        for (index, file) in open.files.iter().enumerate() {
            if Instant::now() >= deadline {
                return Err(
                    "opening the playlist timed out; some earlier files may already be queued"
                        .into(),
                );
            }
            let flag = open_load_flag(open.enqueue, start_enqueued, index);
            self.command(json!(["loadfile", file, flag]))?;
            self.last_open_command_id = Some(self.request_id);
        }
        if !open.enqueue {
            self.resume_index = 0;
        }
        if start_enqueued {
            self.resume_index = count;
        }
        if !open.enqueue || start_enqueued {
            self.command(json!(["set_property", "pause", false]))?;
        }
        Ok(())
    }

    fn open_eva(&mut self, open: Open, request: Value, deadline: Instant) {
        if self
            .eva_receipts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .any(|old| eva::same_operation(old, &request))
        {
            return;
        }
        self.last_open_command_id = None;
        let mut entry_id = 0;
        let result = (|| -> Result<Value, String> {
            eva::check_open(&request, &open)?;
            let before = self.get("playlist")?;
            let before_ids = before
                .as_array()
                .ok_or("mpv playlist unavailable")?
                .iter()
                .filter_map(|entry| entry["id"].as_u64())
                .collect::<std::collections::BTreeSet<_>>();
            let before_count = before.as_array().unwrap().len();
            let enqueue = open.enqueue;
            self.open(open, deadline)?;
            let after = self.get("playlist")?;
            let entries = after.as_array().ok_or("mpv playlist unavailable")?;
            let matching = entries
                .iter()
                .filter(|entry| {
                    entry["id"]
                        .as_u64()
                        .is_some_and(|id| id > 0 && !before_ids.contains(&id))
                        && entry["filename"].as_str().is_some_and(|path| {
                            super::cli::file_uri(path) == request["resource_uri"]
                        })
                })
                .collect::<Vec<_>>();
            if matching.len() != 1 || entries.len() != if enqueue { before_count + 1 } else { 1 } {
                return Err("ambiguous mpv playlist update".into());
            }
            entry_id = matching[0]["id"].as_u64().unwrap();
            if enqueue {
                return Ok(json!({"completion":"resource_queued_observed"}));
            }
            loop {
                let path_ready = match self.get("path") {
                    Ok(_) => true,
                    // loadfile's acknowledgement precedes file-loaded. A
                    // first player has no path until that asynchronous event.
                    Err(error) if error == "mpv: property unavailable" => false,
                    Err(error) => return Err(error),
                };
                self.get("pause")?;
                self.get("idle-active")?;
                let state = self.snapshot();
                if path_ready
                    && state.track_id == Some(entry_id)
                    && state.status() == "Playing"
                    && super::cli::file_uri(&state.path) == request["resource_uri"]
                {
                    return Ok(
                        json!({"status":state.status(),"track_url":super::cli::file_uri(&state.path),"track_id":state.track_path(),"completion":"resource_playing_observed"}),
                    );
                }
                if Instant::now() >= deadline {
                    return Err("mpv open postcondition timed out".into());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        })();
        let mut receipt = eva::receipt(
            &request,
            self.last_open_command_id.unwrap_or(0),
            entry_id,
            result.is_ok(),
            result.as_ref().err().map(|_| "unknown"),
        );
        if let Ok(extra) = result {
            for (key, value) in extra.as_object().unwrap() {
                receipt[key] = value.clone();
            }
        }
        let mut receipts = self
            .eva_receipts
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        while receipts.len() >= eva::RECEIPT_CAPACITY {
            receipts.pop_front();
        }
        receipts.push_back(receipt);
    }

    fn raise(&mut self) -> Result<(), String> {
        // Wayland may refuse to unminimize a surface without an activation
        // token. This hint is best effort; media commands still succeed.
        let _ = self.command(json!(["set_property", "window-minimized", false]));
        self.command(json!(["show-text", "JWM Player", 1200]))
            .map(|_| ())
    }

    fn play(&mut self) -> Result<(), String> {
        let idle = self.get("idle-active")?.as_bool().unwrap_or(true);
        if idle {
            let count = self.get("playlist-count")?.as_u64().unwrap_or(0) as usize;
            if count == 0 {
                return Ok(());
            }
            self.command(json!([
                "set_property",
                "playlist-pos",
                self.resume_index.min(count - 1)
            ]))?;
        }
        self.command(json!(["set_property", "pause", false]))
            .map(|_| ())
    }

    fn theme_revision(&mut self) -> Result<Value, String> {
        // mpv >= 0.38 removed shared-script-properties. Read the modern native
        // leaf first; legacy versions without user-data retain their old map.
        match self.get("user-data/jwm-player/theme-revision") {
            Ok(revision) => Ok(revision),
            Err(error)
                if error == "mpv: property not found" || error == "mpv: property unavailable" =>
            {
                self.get("shared-script-properties")
                    .map(|properties| properties["jwm-theme-revision"].clone())
            }
            Err(error) => Err(error),
        }
    }

    fn action(&mut self, action: Action, deadline: Instant) -> Result<(), String> {
        check_action_deadline(Instant::now(), deadline)?;
        if matches!(
            action,
            Action::Seek(_) | Action::SetPosition { .. } | Action::Rate(_)
        ) {
            self.refresh_loaded_properties()?;
            // Readback can consume the remaining request budget. Never execute
            // a delayed seek/rate command after its caller's authority expires.
            check_action_deadline(Instant::now(), deadline)?;
        }
        match action {
            Action::Theme(theme) => {
                self.command(json!(["script-message", "jwm-theme", theme.to_string()]))?;
                if self.theme_revision()? != theme["config_revision"] {
                    return Err("player theme is awaiting its Lua readback".into());
                }
                Ok(())
            }
            Action::Open(open) => self.open(open, deadline),
            Action::OpenEva { open, request } => {
                self.open_eva(open, request, deadline);
                Ok(())
            }
            Action::Play => self.play(),
            Action::Pause => self
                .command(json!(["set_property", "pause", true]))
                .map(|_| ()),
            Action::Toggle => {
                if self.get("idle-active")?.as_bool().unwrap_or(true) {
                    self.play()
                } else {
                    self.command(json!(["cycle", "pause"])).map(|_| ())
                }
            }
            Action::Stop => {
                if let Some(pos) = self.get("playlist-pos")?.as_u64() {
                    self.resume_index = pos as usize;
                }
                self.command(json!(["set_property", "playlist-pos", -1]))
                    .map(|_| ())
            }
            Action::Next => {
                let state = self.snapshot();
                if state.can_next() && state.playlist_pos == Some(state.playlist.len() - 1) {
                    self.command(json!(["set_property", "playlist-pos", 0]))
                        .map(|_| ())
                } else if state.can_next() {
                    self.command(json!(["playlist-next", "weak"])).map(|_| ())
                } else {
                    Ok(())
                }
            }
            Action::Previous => {
                let state = self.snapshot();
                if state.can_previous() && state.playlist_pos == Some(0) {
                    self.command(json!([
                        "set_property",
                        "playlist-pos",
                        state.playlist.len() - 1
                    ]))
                    .map(|_| ())
                } else if state.can_previous() {
                    self.command(json!(["playlist-prev", "weak"])).map(|_| ())
                } else {
                    Ok(())
                }
            }
            Action::Seek(offset) => {
                if !self.snapshot().seekable {
                    return Ok(());
                }
                self.command(json!(["seek", offset as f64 / 1_000_000.0, "relative"]))
                    .map(|_| ())
            }
            Action::SetPosition { track, position } => {
                let state = self.snapshot();
                if !state.seekable
                    || position < 0
                    || track != state.track_path()
                    || state
                        .duration_us
                        .is_some_and(|duration| position > duration)
                {
                    return Ok(());
                }
                self.command(json!([
                    "seek",
                    position as f64 / 1_000_000.0,
                    "absolute+exact"
                ]))
                .map(|_| ())
            }
            Action::Volume(volume) => {
                if !volume.is_finite() {
                    return Err("volume must be finite".into());
                }
                self.command(json!([
                    "set_property",
                    "volume",
                    volume.clamp(0.0, 1.0) * 100.0
                ]))
                .map(|_| ())
            }
            Action::Rate(rate) => {
                if !rate.is_finite() || !(0.25..=4.0).contains(&rate.abs()) {
                    return Err("rate magnitude must be between 0.25 and 4".into());
                }
                let state = self.snapshot();
                if rate < 0.0 && state.loaded && !state.seekable {
                    return Err("reverse playback requires a seekable file".into());
                }
                if let Err(error) = self.command(json!([
                    "set_property",
                    "play-direction",
                    if rate < 0.0 { "backward" } else { "forward" }
                ])) {
                    if error != "mpv: property not found" {
                        return Err(error);
                    }
                    if rate < 0.0 {
                        return Err("this mpv build does not support reverse playback".into());
                    }
                }
                self.command(json!(["set_property", "speed", rate.abs()]))
                    .map(|_| ())
            }
            Action::Shuffle(enabled) => {
                let already = self.get("shuffle")?.as_bool().unwrap_or(false);
                if enabled != already {
                    self.command(json!([if enabled {
                        "playlist-shuffle"
                    } else {
                        "playlist-unshuffle"
                    }]))?;
                    self.command(json!(["set_property", "shuffle", enabled]))?;
                }
                Ok(())
            }
            Action::Loop(status) => {
                let (file, playlist) = match status.as_str() {
                    "None" => ("no", "no"),
                    "Track" => ("inf", "no"),
                    "Playlist" => ("no", "inf"),
                    _ => return Err("LoopStatus must be None, Track, or Playlist".into()),
                };
                self.command(json!(["set_property", "loop-file", file]))?;
                self.command(json!(["set_property", "loop-playlist", playlist]))
                    .map(|_| ())
            }
            Action::Fullscreen(fullscreen) => self
                .command(json!(["set_property", "fullscreen", fullscreen]))
                .map(|_| ()),
            Action::Raise => self.raise(),
            Action::Quit => {
                let generation = self.load_refresh.generation;
                let position = self
                    .command(json!(["get_property", "time-pos"]))
                    .ok()
                    .and_then(|value| super::model::microseconds(&value));
                if self.load_refresh.generation == generation {
                    if let (Some(store), Some(position)) = (&mut self.resume, position) {
                        store.save(position);
                        store.deactivate();
                    }
                }
                self.send(json!(["quit"])).map(|_| ())
            }
        }
    }
}

impl Drop for Mpv {
    fn drop(&mut self) {
        let _ = self.send(json!(["quit"]));
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
        let _ = self.child.kill();
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => return,
            }
        }
        // A process stuck in uninterruptible kernel I/O cannot be reaped
        // synchronously. The helper is exiting and init will reap it later;
        // do not turn player shutdown into an unbounded waitpid.
        log::warn!("mpv did not exit after SIGKILL; leaving final reap to the process supervisor");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // No GUI or mpv installation needed: the fake decoder deliberately closes
    // and reuses stdin, then exchanges JSON over the actual inherited IPC fd.
    fn check_decoder_dedicated_fd(mut socket: UnixStream, child_socket: UnixStream) {
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let parent_link =
            std::fs::read_link(format!("/proc/self/fd/{}", socket.as_raw_fd())).unwrap();
        let child_link =
            std::fs::read_link(format!("/proc/self/fd/{}", child_socket.as_raw_fd())).unwrap();
        let mut command = Command::new("python3");
        command.args([
            "-c",
            r#"
import json, os, socket, sys
fd = int(sys.argv[1].split('fd://')[1])
assert fd >= 3
assert os.read(0, 1) == b''  # stdin starts as /dev/null, not IPC
os.close(0)
assert os.open('/dev/null', os.O_RDONLY) == 0
links = []
for name in os.listdir('/proc/self/fd'):
    try: links.append(os.readlink('/proc/self/fd/' + name))
    except FileNotFoundError: pass
assert os.environ['PARENT_LINK'] not in links
assert links.count(os.environ['CHILD_LINK']) == 1
ipc = socket.socket(fileno=fd)
assert json.loads(ipc.recv(4096)) == {'command': ['show-text', 'reuse']}
ipc.sendall(b'{"error":"success"}\n')
"#,
        ]);
        command
            .env("PARENT_LINK", parent_link)
            .env("CHILD_LINK", child_link);
        let mut child = spawn_decoder(command, child_socket, None).unwrap();
        // The parent's endpoint is still CLOEXEC; only the child inherited IPC.
        assert_ne!(
            unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        socket
            .write_all(b"{\"command\":[\"show-text\",\"reuse\"]}\n")
            .unwrap();
        let mut reply = [0u8; 20];
        socket.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"{\"error\":\"success\"}\n");
        assert!(child.wait().unwrap().success());
        // No parent-side duplicate may keep the peer alive after decoder exit.
        assert_eq!(socket.read(&mut [0u8; 1]).unwrap(), 0);
    }

    #[test]
    fn decoder_window_identity_is_scoped_to_the_child() {
        const KEY: &str = "SDL_VIDEO_X11_WMCLASS";
        let parent = std::env::var_os(KEY);
        // An explicit inherited/overridden class must not escape the JWM
        // identity. Exercise the real child environment, not global mutation.
        let mut child = Command::new("sh");
        child
            .env(KEY, "unrelated-player")
            .args(["-c", "printf '%s' \"$SDL_VIDEO_X11_WMCLASS\""]);
        configure_decoder_window_identity(&mut child);
        let output = child.output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"jwm-player");
        assert_eq!(std::env::var_os(KEY), parent);
    }

    #[test]
    fn decoder_ipc_survives_stdin_close_and_reuse() {
        let (socket, child_socket) = UnixStream::pair().unwrap();
        check_decoder_dedicated_fd(socket, child_socket);
    }

    #[test]
    fn decoder_spawn_failure_closes_private_endpoint() {
        let (mut socket, child_socket) = UnixStream::pair().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let result = spawn_decoder(
            Command::new("/no/such/jwm-test-decoder"),
            child_socket,
            None,
        );
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::NotFound);
        assert_eq!(socket.read(&mut [0u8; 1]).unwrap(), 0);
        assert_ne!(
            unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
    }

    #[test]
    fn decoder_ipc_handles_closed_parent_stdin() {
        // Isolate closing standard descriptors from the parallel test runner.
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "player::backend::tests::decoder_closed_stdin_child",
                "--nocapture",
            ])
            .env("JWM_TEST_CLOSED_STDIN", "1")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn decoder_closed_stdin_child() {
        if std::env::var_os("JWM_TEST_CLOSED_STDIN").is_none() {
            return;
        }
        unsafe {
            libc::close(0);
        }
        // The parent's endpoint obtains 0 and must not leak into the decoder.
        let (socket, child_socket) = UnixStream::pair().unwrap();
        assert_eq!(socket.as_raw_fd(), 0);
        check_decoder_dedicated_fd(socket, child_socket);
        // Also cover the child endpoint obtaining a standard descriptor.
        let (child_socket, socket) = UnixStream::pair().unwrap();
        assert_eq!(child_socket.as_raw_fd(), 0);
        check_decoder_dedicated_fd(socket, child_socket);
    }

    #[test]
    fn action_deadline_is_rechecked_after_capability_readback() {
        let start = Instant::now();
        let deadline = start + Duration::from_secs(1);
        assert!(check_action_deadline(start, deadline).is_ok());
        assert!(check_action_deadline(deadline, deadline).is_err());
        assert!(check_action_deadline(deadline + Duration::from_nanos(1), deadline).is_err());
        assert!(check_action_deadline(deadline - Duration::from_nanos(1), deadline).is_ok());
    }

    #[test]
    fn capability_readback_failures_are_bounded_and_new_load_can_recover() {
        let mut refresh = LoadRefresh::default();
        refresh.event(Some("start-file"));
        refresh.event(Some("file-loaded"));
        let now = Instant::now();
        for attempt in 1..=3 {
            refresh.failed("mpv: property unavailable".into(), now);
            assert_eq!(refresh.failures, attempt);
            assert_eq!(refresh.retry_after, Some(now + Duration::from_millis(250)));
            assert_eq!(refresh.pending.is_some(), attempt < 3);
        }
        assert!(refresh.failure.is_some());
        refresh.event(Some("start-file"));
        refresh.event(Some("file-loaded"));
        assert!(refresh.pending.is_some());
        assert!(refresh.failure.is_none());
        assert!(refresh.retry_after.is_none());
        assert_eq!(refresh.failures, 0);
    }

    #[test]
    fn loaded_refresh_rejects_old_replies_even_for_same_track_reload() {
        let mut refresh = LoadRefresh::default();
        let mut state = State::default();
        for cycle in 0..2 {
            let start = json!({"event":"start-file", "playlist_entry_id":2});
            refresh.event(start["event"].as_str());
            state.event(&start);
            refresh.event(Some("file-loaded"));
            state.event(&json!({"event":"file-loaded"}));
            assert!(!state.seekable);
            assert_eq!(state.duration_us, None);
            let generation = refresh.pending.unwrap();
            assert!(refresh.current(generation));
            // Simulate actual readback values, not a repeated property event.
            state.property("seekable", &json!(true));
            state.property("duration", &json!(4.0));
            refresh.pending = None;
            assert!(state.seekable);
            assert_eq!(state.duration_us, Some(4_000_000));
            if cycle == 0 {
                refresh.event(Some("end-file"));
                assert!(!refresh.current(generation));
            }
        }
        refresh.event(Some("file-loaded"));
        let stale = refresh.pending.unwrap();
        refresh.event(Some("start-file"));
        refresh.event(Some("file-loaded"));
        assert!(!refresh.current(stale));
        assert!(refresh.current(refresh.pending.unwrap()));
        refresh.event(Some("shutdown"));
        assert!(refresh.pending.is_none());
        refresh.generation = u64::MAX;
        refresh.event(Some("start-file"));
        refresh.event(Some("file-loaded"));
        assert!(refresh.exhausted);
        assert!(refresh.pending.is_none());
    }

    #[test]
    fn enqueue_does_not_reselect_a_track_while_initial_loading_is_pending() {
        // First launch selected index 0, but file-loaded has not arrived yet.
        // A forwarded enqueue must append, not skip to its new index 1.
        assert!(!enqueue_should_start(true, 0));
        assert!(!enqueue_should_start(true, 4));
        assert!(!enqueue_should_start(false, 0));
    }

    #[test]
    fn enqueue_starts_a_genuinely_idle_unselected_playlist() {
        assert!(enqueue_should_start(true, -1));
        assert!(!enqueue_should_start(false, -1));
        assert!(!enqueue_should_start(true, -2));
    }

    #[test]
    fn load_flags_start_only_the_first_unselected_enqueue_atomically() {
        assert_eq!(open_load_flag(false, false, 0), "replace");
        assert_eq!(open_load_flag(false, false, 1), "append");
        assert_eq!(open_load_flag(true, true, 0), "append-play");
        assert_eq!(open_load_flag(true, true, 1), "append");
        assert_eq!(open_load_flag(true, false, 0), "append");
        assert_eq!(open_load_flag(true, false, 1), "append");
    }

    #[test]
    fn atomic_enqueue_has_no_append_select_startup_gap() {
        // A model of mpv's documented command.c/loadfile.c transitions, not a
        // substitute for the real concurrent-launch private-bus integration.
        #[derive(Default)]
        struct Queue {
            count: usize,
            current: Option<usize>,
            started: bool,
        }
        impl Queue {
            fn prepare(&mut self) {
                if self.count > 0 {
                    self.current = Some(0);
                }
            }
            fn load(&mut self, flag: &str) {
                let added = self.count;
                self.count += 1;
                if flag == "append-play" && self.current.is_none() {
                    self.current = Some(added);
                    self.started = true;
                }
            }
            fn select(&mut self, index: usize) {
                // mpv's playlist-pos setter returns immediately for same index.
                if self.current != Some(index) {
                    self.current = Some(index);
                    self.started = true;
                }
            }
        }
        let mut old = Queue::default();
        old.load("append");
        old.prepare();
        old.select(0);
        assert!(!old.started, "old two-command startup can remain idle");
        for prepare_before in [false, true] {
            let mut queue = Queue::default();
            if prepare_before {
                queue.prepare();
            }
            queue.load(open_load_flag(true, enqueue_should_start(true, -1), 0));
            if !prepare_before {
                queue.prepare();
            }
            assert!(queue.started);
            assert_eq!(queue.current, Some(0));
            // A stale unselected observation must still not replace a current
            // entry when the atomic command executes.
            queue.load(open_load_flag(true, true, 0));
            assert_eq!(queue.current, Some(0));
            assert_eq!(queue.count, 2);
        }
        let mut unselected = Queue {
            count: 3,
            ..Queue::default()
        };
        unselected.load(open_load_flag(true, enqueue_should_start(true, -1), 0));
        assert_eq!(unselected.current, Some(3));
        assert_eq!(unselected.count, 4);
        assert!(unselected.started);
        for already_started in [false, true] {
            let mut selected = Queue {
                count: 5,
                current: Some(2),
                started: already_started,
            };
            // Even a stale observation that requested append-play cannot
            // restart or replace a nonzero current selection.
            selected.load(open_load_flag(true, true, 0));
            assert_eq!(selected.current, Some(2));
            assert_eq!(selected.count, 6);
            assert_eq!(selected.started, already_started);
        }
    }

    #[test]
    fn fragmented_events_and_unrelated_replies_do_not_confuse_command_reply() {
        use std::io::{BufRead, BufReader};
        let (socket, peer) = UnixStream::pair().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        socket.set_write_timeout(Some(COMMAND_TIMEOUT)).unwrap();
        let state = Arc::new(Mutex::new(State::default()));
        let mut mpv = Mpv {
            socket,
            child: Command::new("true").spawn().unwrap(),
            buffer: Vec::new(),
            request_id: 0,
            state,
            resume_index: 0,
            refresh_position: false,
            load_refresh: LoadRefresh::default(),
            seek_pending: false,
            knowledge_seek_trace: None,
            _ui: None,
            eva_receipts: Arc::new(Mutex::new(VecDeque::new())),
            last_open_command_id: None,
            mode: Mode::Auto,
            resume: None,
            allow_resume: false,
        };
        let filename = "/tmp/音乐 \"q\"\n${title}.flac";
        let server = std::thread::spawn(move || {
            let mut peer = BufReader::new(peer);
            let mut line = String::new();
            peer.read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["command"][1], filename);
            peer.get_mut().write_all(b"{\"event\":\"property-").unwrap();
            std::thread::sleep(Duration::from_millis(30));
            peer.get_mut().write_all(b"change\",\"name\":\"pause\",\"data\":true}\n{\"request_id\":999,\"error\":\"success\"}\n").unwrap();
            writeln!(
                peer.get_mut(),
                "{}",
                json!({"request_id":request["request_id"],"error":"success","data":17})
            )
            .unwrap();
        });
        assert_eq!(
            mpv.command(json!(["loadfile", filename, "replace"]))
                .unwrap(),
            17
        );
        assert!(mpv.snapshot().paused);
        server.join().unwrap();
    }

    #[test]
    fn knowledge_trace_observes_existing_ipc_order_without_sending_commands() {
        use std::io::{BufRead, BufReader};
        let (socket, peer) = UnixStream::pair().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        socket.set_write_timeout(Some(COMMAND_TIMEOUT)).unwrap();
        let mut mpv = Mpv {
            socket,
            child: Command::new("true").spawn().unwrap(),
            buffer: Vec::new(),
            request_id: 0,
            state: Arc::new(Mutex::new(State::default())),
            resume_index: 0,
            refresh_position: false,
            load_refresh: LoadRefresh::default(),
            seek_pending: false,
            knowledge_seek_trace: Some(knowledge::SeekTrace::new(1_120_000_000)),
            _ui: None,
            eva_receipts: Arc::new(Mutex::new(VecDeque::new())),
            last_open_command_id: None,
            mode: Mode::Auto,
            resume: None,
            allow_resume: false,
        };
        let server = std::thread::spawn(move || {
            let mut reader = BufReader::new(peer);
            for (expected, event, data) in [
                (json!(["seek", 1.12, "absolute+exact"]), "seek", Value::Null),
                (
                    json!(["get_property", "seeking"]),
                    "playback-restart",
                    json!(false),
                ),
                (
                    json!(["get_property", "time-pos"]),
                    "property-change",
                    json!(1.08),
                ),
            ] {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["command"], expected);
                writeln!(
                    reader.get_mut(),
                    "{}",
                    json!({"event":event,"data":"private path"})
                )
                .unwrap();
                writeln!(
                    reader.get_mut(),
                    "{}",
                    json!({"request_id":request["request_id"],
                    "error":"success","data":data})
                )
                .unwrap();
            }
            // No further IPC is expected. The exact count is checked on the
            // client side before leaving its three original requests.
        });
        mpv.command(json!(["seek", 1.12, "absolute+exact"]))
            .unwrap();
        assert_eq!(mpv.get("seeking").unwrap(), false);
        assert_eq!(mpv.get("time-pos").unwrap(), 1.08);
        assert_eq!(mpv.request_id, 3);
        let result = mpv.knowledge_seek_trace.take().unwrap().summary(false);
        let rows = result["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 8);
        assert_eq!(rows[1]["kind"], "event-seek");
        assert_eq!(rows[4]["kind"], "event-playback-restart");
        assert_eq!(rows[7]["reply"]["value"], 1.08);
        assert!(!result.to_string().contains("private path"));
        server.join().unwrap();
    }

    #[test]
    fn oversized_unterminated_ipc_frame_is_rejected() {
        let (socket, _peer) = UnixStream::pair().unwrap();
        let mut mpv = Mpv {
            socket,
            child: Command::new("true").spawn().unwrap(),
            buffer: vec![b'x'; FRAME_LIMIT],
            request_id: 0,
            state: Arc::new(Mutex::new(State::default())),
            resume_index: 0,
            refresh_position: false,
            load_refresh: LoadRefresh::default(),
            seek_pending: false,
            knowledge_seek_trace: None,
            _ui: None,
            eva_receipts: Arc::new(Mutex::new(VecDeque::new())),
            last_open_command_id: None,
            mode: Mode::Auto,
            resume: None,
            allow_resume: false,
        };
        assert_eq!(
            mpv.next_message().unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn unknown_native_open_is_recorded_once_without_replaying_loadfile() {
        use std::io::{BufRead, BufReader};
        let (socket, peer) = UnixStream::pair().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let mut mpv = Mpv {
            socket,
            child: Command::new("true").spawn().unwrap(),
            buffer: Vec::new(),
            request_id: 0,
            state: Arc::new(Mutex::new(State::default())),
            resume_index: 0,
            refresh_position: false,
            load_refresh: LoadRefresh::default(),
            seek_pending: false,
            knowledge_seek_trace: None,
            _ui: None,
            eva_receipts: Arc::new(Mutex::new(VecDeque::new())),
            last_open_command_id: None,
            mode: Mode::Auto,
            resume: None,
            allow_resume: false,
        };
        let server = std::thread::spawn(move || {
            let mut peer = BufReader::new(peer);
            let mut loads = 0;
            loop {
                let mut line = String::new();
                if peer.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let request: Value = serde_json::from_str(&line).unwrap();
                let command = &request["command"];
                let data = match command[1].as_str() {
                    Some("playlist") => json!([]),
                    Some("playlist-count") => json!(0),
                    Some("idle-active") => json!(false),
                    _ => Value::Null,
                };
                if command[0] == "loadfile" {
                    loads += 1;
                    // The mutation was received, then its reply disappeared.
                    break;
                }
                writeln!(
                    peer.get_mut(),
                    "{}",
                    json!({"request_id":request["request_id"],"error":"success","data":data})
                )
                .unwrap();
            }
            loads
        });
        let open = Open {
            files: vec!["/tmp/one.wav".into()],
            enqueue: true,
            mode: Mode::Music,
        };
        let request=eva::parse(r#"{"operation_id":"a","wm_instance_id":"wm","sequence":1,"resource_uri":"file:///tmp/one.wav","enqueue":true,"target_player":"jwm","target_bus_owner":null,"target_pid":null}"#).unwrap();
        mpv.open_eva(
            open.clone(),
            request.clone(),
            Instant::now() + REQUEST_TIMEOUT,
        );
        let receipt = mpv.eva_receipts.lock().unwrap()[0].clone();
        assert_eq!(receipt["verified"], false);
        assert_eq!(receipt["error"], "unknown");
        assert_eq!(receipt["mpv_command_ack"], false);
        mpv.open_eva(open, request, Instant::now() + REQUEST_TIMEOUT);
        assert_eq!(mpv.eva_receipts.lock().unwrap().len(), 1);
        // Close the fake IPC before joining; Mpv's drop may attempt Quit but
        // must never issue another resource load.
        let _ = mpv.socket.shutdown(std::net::Shutdown::Both);
        assert_eq!(server.join().unwrap(), 1);
    }

    #[tokio::test]
    async fn stopped_worker_and_full_queue_fail_without_blocking() {
        let (controller, worker) = Controller::new();
        drop(worker);
        assert!(controller.submit(Action::Play).await.is_err());
        let (controller, _worker) = Controller::new();
        for _ in 0..QUEUE_CAPACITY {
            let (reply, _result) = oneshot::channel();
            controller
                .tx
                .try_send(Request {
                    action: Action::Play,
                    reply,
                    deadline: Instant::now(),
                })
                .unwrap();
        }
        assert!(
            controller
                .submit(Action::Play)
                .await
                .unwrap_err()
                .to_string()
                .contains("queue is full")
        );
    }

    // An opt-in integration gate: RUN_JWM_MPV_TESTS=1 enables the real decoder
    // with null audio/video sinks, so tests never play sound or open a window.
    #[tokio::test]
    async fn real_mpv_load_pause_seek_stop_resume_and_video() {
        if std::env::var_os("RUN_JWM_MPV_TESTS").is_none() {
            return;
        }
        let directory =
            std::env::temp_dir().join(format!("jwm-player-test-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let wave = directory.join("歌曲 \"quoted\" ${literal}.wav");
        let video = directory.join("video.mp4");
        for (path, source, video_mode) in [
            (&wave, "sine=frequency=440:duration=4", false),
            (&video, "testsrc=size=64x64:rate=10:duration=4", true),
        ] {
            let mut command = Command::new("ffmpeg");
            command.args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                source,
            ]);
            if video_mode {
                command.args(["-c:v", "mpeg4", "-pix_fmt", "yuv420p"]);
            }
            assert!(command.arg(path).status().unwrap().success());
        }
        let (controller, worker) = Controller::new();
        let done = worker.spawn_inner(
            Open {
                files: vec![
                    wave.to_str().unwrap().into(),
                    video.to_str().unwrap().into(),
                ],
                enqueue: false,
                mode: Mode::Auto,
            },
            true,
        );
        wait_for(&controller, |s| {
            s.status() == "Playing" && s.position_us > 50_000 && s.playlist.len() == 2
        })
        .await;
        controller.submit(Action::Pause).await.unwrap();
        wait_for(&controller, |s| s.status() == "Paused").await;
        let track = controller.snapshot().track_path();
        controller
            .submit(Action::SetPosition {
                track,
                position: 1_500_000,
            })
            .await
            .unwrap();
        // A paused audio-only clock includes the sink's buffered samples.
        // Allow its documented/device-dependent latency while proving a
        // large seek actually occurred, rather than asserting a fake clock.
        wait_for(&controller, |s| {
            s.seek_serial > 0 && (1_200_000..=1_700_000).contains(&s.position_us)
        })
        .await;
        let before_stale_seek = controller.snapshot().seek_serial;
        controller
            .submit(Action::SetPosition {
                track: "/org/jwm/Player/track_9999".into(),
                position: 3_500_000,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(controller.snapshot().seek_serial, before_stale_seek);
        assert!(controller.snapshot().position_us < 2_000_000);
        controller.submit(Action::Volume(0.42)).await.unwrap();
        wait_for(&controller, |s| (s.volume - 0.42).abs() < 0.001).await;
        controller
            .submit(Action::Loop("Playlist".into()))
            .await
            .unwrap();
        wait_for(&controller, |s| s.loop_status() == "Playlist").await;
        controller.submit(Action::Stop).await.unwrap();
        wait_for(&controller, |s| s.status() == "Stopped").await;
        assert_eq!(controller.snapshot().playlist.len(), 2);
        controller.submit(Action::Play).await.unwrap();
        wait_for(&controller, |s| s.status() == "Playing").await;
        controller.submit(Action::Next).await.unwrap();
        wait_for(&controller, |s| {
            s.path.ends_with("video.mp4") && s.status() == "Playing" && s.position_us > 50_000
        })
        .await;
        controller.submit(Action::Next).await.unwrap();
        wait_for(&controller, |s| {
            s.path.ends_with(".wav") && s.status() == "Playing"
        })
        .await;
        controller.submit(Action::Previous).await.unwrap();
        wait_for(&controller, |s| {
            s.path.ends_with("video.mp4") && s.status() == "Playing"
        })
        .await;
        controller
            .submit(Action::Loop("Track".into()))
            .await
            .unwrap();
        wait_for(&controller, |s| s.loop_status() == "Track").await;
        controller
            .submit(Action::SetPosition {
                track: controller.snapshot().track_path(),
                position: 3_400_000,
            })
            .await
            .unwrap();
        wait_for(&controller, |s| s.position_us > 3_100_000).await;
        wait_for(&controller, |s| {
            s.position_us < 1_000_000 && s.status() == "Playing"
        })
        .await;
        controller.submit(Action::Pause).await.unwrap();
        wait_for(&controller, |s| s.status() == "Paused").await;
        controller
            .submit(Action::SetPosition {
                track: controller.snapshot().track_path(),
                position: 2_500_000,
            })
            .await
            .unwrap();
        wait_for(&controller, |s| s.position_us > 2_200_000).await;
        match controller.submit(Action::Rate(-1.0)).await {
            Ok(()) => {
                wait_for(&controller, |s| s.playback_rate() == -1.0).await;
                controller.submit(Action::Play).await.unwrap();
                wait_for(&controller, |s| {
                    s.status() == "Playing" && s.position_us < 1_900_000
                })
                .await;
            }
            Err(error) => {
                assert!(
                    error
                        .to_string()
                        .contains("does not support reverse playback")
                );
                assert!(controller.snapshot().playback_rate() > 0.0);
            }
        }
        controller.submit(Action::Rate(1.25)).await.unwrap();
        wait_for(&controller, |s| s.playback_rate() == 1.25).await;
        controller.submit(Action::Rate(1.0)).await.unwrap();
        wait_for(&controller, |s| s.playback_rate() == 1.0).await;
        controller.submit(Action::Shuffle(true)).await.unwrap();
        wait_for(&controller, |s| s.shuffle).await;
        controller.submit(Action::Shuffle(false)).await.unwrap();
        wait_for(&controller, |s| !s.shuffle).await;
        controller.submit(Action::Quit).await.unwrap();
        tokio::time::timeout(Duration::from_secs(4), done)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!controller.snapshot().alive);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[tokio::test]
    async fn real_mpv_common_audio_containers_and_wave_encodings() {
        if std::env::var_os("RUN_JWM_MPV_TESTS").is_none() {
            return;
        }
        let directory =
            std::env::temp_dir().join(format!("jwm-audio-formats-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let mut files = Vec::new();
        for (name, codec, options) in [
            ("pcm16.wav", "pcm_s16le", vec![]),
            ("pcm24.wav", "pcm_s24le", vec![]),
            ("pcm32.wav", "pcm_s32le", vec![]),
            ("float32.wav", "pcm_f32le", vec![]),
            ("rf64.wav", "pcm_s16le", vec!["-rf64", "always"]),
            ("wave64.w64", "pcm_s16le", vec![]),
            ("lossless.flac", "flac", vec![]),
            ("music.mp3", "libmp3lame", vec![]),
            ("music.mp2", "mp2", vec![]),
            ("music.aac", "aac", vec![]),
            ("music.m4a", "aac", vec![]),
            ("apple-lossless.m4a", "alac", vec![]),
            ("music.ogg", "libvorbis", vec![]),
            ("music.opus", "libopus", vec![]),
            ("music.wv", "wavpack", vec![]),
            ("music.wma", "wmav2", vec![]),
            ("music.aiff", "pcm_s16be", vec![]),
            ("music.au", "pcm_mulaw", vec![]),
            ("music.caf", "pcm_s16le", vec![]),
            ("music.tta", "tta", vec![]),
            ("music.ac3", "ac3", vec![]),
            ("music.eac3", "eac3", vec![]),
            ("music.mka", "flac", vec![]),
        ] {
            let path = directory.join(name);
            let output = Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:duration=2",
                    "-c:a",
                    codec,
                ])
                .args(options)
                .arg(&path)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "generate {name}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            files.push(path);
        }
        // Content probing must also work for a filename with no recognized suffix.
        for name in ["recording", "recording.unknown"] {
            let path = directory.join(name);
            std::fs::copy(&files[0], &path).unwrap();
            files.push(path);
        }
        let (controller, worker) = Controller::new();
        let done = worker.spawn_inner(
            Open {
                files: vec![],
                enqueue: false,
                mode: Mode::Music,
            },
            true,
        );
        for path in &files {
            let path = path.to_str().unwrap();
            controller
                .submit(Action::Open(Open {
                    files: vec![path.to_owned()],
                    enqueue: false,
                    mode: Mode::Music,
                }))
                .await
                .unwrap();
            wait_for(&controller, |state| {
                state.path == path
                    && state.status() == "Playing"
                    && state.position_us > 0
                    && state.duration_us.is_some_and(|duration| duration > 0)
            })
            .await;
        }
        controller.submit(Action::Quit).await.unwrap();
        tokio::time::timeout(Duration::from_secs(4), done)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn real_mpv_music_gapless_queue_advances_without_another_open() {
        if std::env::var_os("RUN_JWM_MPV_TESTS").is_none() {
            return;
        }
        let directory =
            std::env::temp_dir().join(format!("jwm-music-gapless-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let mut files = Vec::new();
        for (name, rate) in [("first.wav", "44100"), ("second.wav", "48000")] {
            let path = directory.join(name);
            let output = Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:duration=1",
                    "-ar",
                    rate,
                ])
                .arg(&path)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            files.push(path.to_str().unwrap().to_owned());
        }
        let mut decoder =
            Mpv::spawn(Arc::new(Mutex::new(State::default())), Mode::Music, true).unwrap();
        assert_eq!(decoder.get("gapless-audio").unwrap(), json!(true));
        decoder
            .open(
                Open {
                    files: files.clone(),
                    enqueue: false,
                    mode: Mode::Video,
                },
                Instant::now() + REQUEST_TIMEOUT,
            )
            .unwrap();
        assert_eq!(decoder.get("gapless-audio").unwrap(), json!("weak"));
        decoder
            .open(
                Open {
                    files: files.clone(),
                    enqueue: false,
                    mode: Mode::Music,
                },
                Instant::now() + REQUEST_TIMEOUT,
            )
            .unwrap();
        assert_eq!(decoder.get("gapless-audio").unwrap(), json!(true));
        drop(decoder);
        let (controller, worker) = Controller::new();
        let done = worker.spawn_inner(
            Open {
                files: files.clone(),
                enqueue: false,
                mode: Mode::Music,
            },
            true,
        );
        wait_for(&controller, |state| state.path == files[0] && state.loaded).await;
        wait_for(&controller, |state| {
            state.path == files[1] && state.loaded && state.position_us > 0
        })
        .await;
        assert_eq!(controller.snapshot().playlist.len(), 2);
        assert_eq!(controller.snapshot().error, None);
        controller.submit(Action::Quit).await.unwrap();
        tokio::time::timeout(Duration::from_secs(4), done)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn real_mpv_video_resume_survives_quit_and_rejects_replacement() {
        if std::env::var_os("RUN_JWM_MPV_TESTS").is_none() {
            return;
        }
        let root = std::env::temp_dir().join(format!("jwm-video-resume-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let movie = root.join("movie.mp4");
        assert!(
            Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=size=64x64:rate=10:duration=15",
                    "-c:v",
                    "mpeg4",
                    "-pix_fmt",
                    "yuv420p"
                ])
                .arg(&movie)
                .status()
                .unwrap()
                .success()
        );
        let start = || {
            let mut decoder = Mpv::spawn_with_resume(
                Arc::new(Mutex::new(State::default())),
                Mode::Video,
                true,
                super::super::resume::Store::new(root.join("state")),
            )
            .unwrap();
            for (id, property) in ["path", "time-pos", "seekable", "duration", "pause"]
                .iter()
                .enumerate()
            {
                decoder
                    .command(json!(["observe_property", id + 1, property]))
                    .unwrap();
            }
            decoder
                .open(
                    Open {
                        files: vec![movie.to_str().unwrap().into()],
                        enqueue: false,
                        mode: Mode::Video,
                    },
                    Instant::now() + REQUEST_TIMEOUT,
                )
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                let _ = decoder.get("seekable");
                let _ = decoder.refresh_loaded_properties();
                let loaded = decoder.snapshot().loaded && decoder.load_refresh.pending.is_none();
                if loaded {
                    decoder
                        .command(json!(["set_property", "pause", true]))
                        .unwrap();
                    break;
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
            decoder
        };
        let mut decoder = start();
        decoder
            .command(json!(["seek", 6, "absolute+exact"]))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while decoder.get("time-pos").unwrap().as_f64().unwrap_or(0.0) < 5.5 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        decoder
            .action(Action::Quit, Instant::now() + REQUEST_TIMEOUT)
            .unwrap();
        drop(decoder);
        let mut decoder = start();
        let deadline = Instant::now() + Duration::from_secs(3);
        while decoder.get("time-pos").unwrap().as_f64().unwrap_or(0.0) < 5.5 {
            assert!(Instant::now() < deadline, "saved position was not restored");
            std::thread::sleep(Duration::from_millis(10));
        }
        decoder
            .action(Action::Quit, Instant::now() + REQUEST_TIMEOUT)
            .unwrap();
        drop(decoder);
        let replacement = root.join("replacement.mp4");
        std::fs::copy(&movie, &replacement).unwrap();
        std::fs::rename(replacement, &movie).unwrap();
        let mut decoder = start();
        assert!(decoder.get("time-pos").unwrap().as_f64().unwrap_or(0.0) < 2.0);
        drop(decoder);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn real_mpv_theme_message_is_applied_before_receipt_and_invalid_updates_are_retained() {
        if std::env::var_os("RUN_JWM_MPV_TESTS").is_none() {
            return;
        }
        let mut mpv =
            Mpv::spawn(Arc::new(Mutex::new(State::default())), Mode::Video, true).unwrap();
        let theme = json!({"protocol_version":1,"native_colors":vec![[0.2,0.3,0.4,1.0];8],"font":"Sans 18","surface_opacity":0.85,"config_revision":"style-1"});
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match mpv.action(Action::Theme(theme.clone()), deadline) {
                Ok(()) => break,
                Err(error) => assert!(
                    Instant::now() < deadline,
                    "real mpv never applied a valid theme: {error}; revision={:?}",
                    mpv.theme_revision()
                ),
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let invalid = json!({"protocol_version":1,"native_colors":[],"font":"Sans 11","config_revision":"invalid"});
        assert!(
            mpv.action(
                Action::Theme(invalid),
                Instant::now() + Duration::from_secs(2)
            )
            .is_err()
        );
        assert_eq!(mpv.theme_revision().unwrap(), "style-1");
    }
    #[test]
    fn real_mpv_crash_reaps_child_and_removes_ui() {
        if std::env::var_os("RUN_JWM_MPV_TESTS").is_none() {
            return;
        }
        let mut mpv =
            Mpv::spawn(Arc::new(Mutex::new(State::default())), Mode::Video, true).unwrap();
        mpv.command(json!(["get_property", "mpv-version"])).unwrap();
        let script = mpv._ui.as_ref().unwrap().path().to_owned();
        assert!(script.exists());
        mpv.child.kill().unwrap();
        let status = mpv.child.wait().unwrap();
        assert!(!status.success());
        assert!(mpv.command(json!(["get_property", "pause"])).is_err());
        let started = Instant::now();
        drop(mpv);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!script.exists());
    }

    async fn wait_for(controller: &Controller, predicate: impl Fn(&State) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            let state = controller.snapshot();
            if predicate(&state) {
                return;
            }
            assert!(state.alive, "player exited: {:?}", state.error);
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("state transition timed out: {:?}", controller.snapshot());
    }
}
