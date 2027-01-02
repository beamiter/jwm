//! Fixed concurrency for TLS and static assets. Only the owner thread can
//! authorize a request or access the display.
use super::{
    http::{self, Request},
    media::{Subscription, Video, segments},
    services::Services,
    session::{FeedbackRegistry, Reply, Session},
    shared::Frontend,
};
use jwm::remote::{RemoteResult, audio, relay::PhoneRelay};
use nix::poll::{PollFd, PollFlags, poll};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use signal_hook::{
    consts::{SIGHUP, SIGINT, SIGTERM},
    flag,
};
use std::io::{self, IoSlice, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsFd;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

// The Hub can launch many consecutive sessions in one process. Install a
// single set of signal actions and preserve normal termination between them.
static OUTSIDE_SHARE: AtomicBool = AtomicBool::new(true);
static EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);

pub(super) fn exit_requested() -> bool {
    EXIT_REQUESTED.load(Ordering::Acquire)
}

pub(super) struct ShareSignals;

impl ShareSignals {
    pub(super) fn install() -> io::Result<Self> {
        static INSTALLED: OnceLock<io::Result<()>> = OnceLock::new();
        let result = INSTALLED.get_or_init(|| {
            for signal in [SIGINT, SIGTERM, SIGHUP] {
                flag::register_conditional_default(signal, &OUTSIDE_SHARE)?;
                flag::register(signal, &EXIT_REQUESTED)?;
            }
            Ok(())
        });
        if let Err(error) = result {
            return Err(io::Error::new(error.kind(), error.to_string()));
        }
        OUTSIDE_SHARE.store(false, Ordering::SeqCst);
        Ok(Self)
    }
}

impl Drop for ShareSignals {
    fn drop(&mut self) {
        OUTSIDE_SHARE.store(true, Ordering::SeqCst);
    }
}

pub(super) enum Action {
    Api(Request),
    Capture(Arc<Subscription>, u64),
    #[cfg(feature = "remote-direct")]
    Channel(Arc<Subscription>, super::direct::Operation),
}

struct Exchange {
    queued: Instant,
    request: Action,
    reply: mpsc::Sender<Reply>,
}

fn dispatch_one(send: &mpsc::Sender<Exchange>, request: Action) -> RemoteResult<Reply> {
    let (reply, received) = mpsc::channel();
    send.send(Exchange {
        queued: Instant::now(),
        request,
        reply,
    })
    .map_err(|_| "phone sharing ended")?;
    Ok(received.recv()?)
}

pub(super) enum Incoming {
    Local(TcpListener),
    Relay(Box<PhoneRelay>),
}

impl Incoming {
    fn accept(
        &self,
        stop: &AtomicBool,
        terminal_interrupted: Option<&AtomicBool>,
    ) -> RemoteResult<Option<TcpStream>> {
        let socket = match self {
            Self::Relay(relay) => {
                return match terminal_interrupted {
                    Some(reset) => jwm::remote::relay::terminal::accept_phone(relay, stop, reset),
                    None => relay.accept(stop),
                };
            }
            Self::Local(socket) => socket,
        };
        let mut fds = [PollFd::new(socket.as_fd(), PollFlags::POLLIN)];
        while !stop.load(Ordering::Relaxed) {
            match poll(&mut fds, 200u16) {
                Ok(0) | Err(nix::errno::Errno::EINTR) => continue,
                Ok(_) => {}
                Err(error) => return Err(error.into()),
            }
            match socket.accept() {
                Ok((stream, peer)) => {
                    if peer.ip().is_loopback()
                        || matches!(peer.ip(), std::net::IpAddr::V4(ip) if ip.is_private())
                    {
                        return Ok(Some(stream));
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(None)
    }
}

// All handlers reuse the TLS, origin checks, connection budget and
// shutdown path. A terminal listener never constructs a desktop session.
pub(super) enum Handler {
    Desktop(Box<Session>),
    Locked(Box<super::lock_keyboard::Keyboard>),
    LockedTerminals(Box<super::shared::Locked>),
    Terminals(Box<super::terminal::Gateway>),
}

impl Handler {
    fn feedback_registry(&self) -> Option<Arc<FeedbackRegistry>> {
        match self {
            Self::Desktop(session) => Some(session.feedback_registry()),
            Self::Locked(_) | Self::LockedTerminals(_) | Self::Terminals(_) => None,
        }
    }

    fn active(&mut self, shared: Option<&Frontend>) -> RemoteResult<bool> {
        if let Some(frontend) = shared {
            frontend.poll();
        }
        match self {
            Self::Desktop(session) => session.active(),
            Self::Locked(keyboard) => keyboard.active(),
            Self::LockedTerminals(owner) => owner.active(shared.ok_or("Missing terminal route")?),
            Self::Terminals(gateway) => gateway.active(),
        }
    }

    fn answer(
        &mut self,
        request: Action,
        queued: Instant,
        shared: Option<&Frontend>,
    ) -> RemoteResult<Reply> {
        match (self, request) {
            (Self::Terminals(gateway), Action::Api(request)) => {
                if queued.elapsed() > Duration::from_secs(2) {
                    return Ok(Reply::Status(503));
                }
                Ok(gateway.handle(request))
            }
            (Self::Terminals(_), _) => Ok(Reply::Status(404)),
            (Self::Locked(keyboard), Action::Api(request)) => keyboard.handle(request),
            (Self::Locked(_) | Self::LockedTerminals(_), _) => Ok(Reply::Status(403)),
            (Self::Desktop(session), Action::Api(request)) => {
                session.handle(request, || shared.is_some_and(Frontend::available))
            }
            (Self::Desktop(session), Action::Capture(subscription, since)) => {
                session.video(&subscription, since)
            }
            #[cfg(feature = "remote-direct")]
            (Self::Desktop(session), Action::Channel(sub, op)) => session.channel(&sub, op),
        }
    }
}

pub(super) fn serve_terminals(
    incoming: Incoming,
    config: Arc<ServerConfig>,
    authority: &str,
    gateway: super::terminal::Gateway,
    stop: &AtomicBool,
) -> RemoteResult<()> {
    serve_owner(
        incoming,
        config,
        authority,
        Handler::Terminals(Box::new(gateway)),
        None,
        stop,
    )
}

pub(super) fn serve(
    incoming: Incoming,
    config: Arc<ServerConfig>,
    authority: &str,
    session: Handler,
    shared: Option<Frontend>,
) -> RemoteResult<()> {
    serve_owner(
        incoming,
        config,
        authority,
        session,
        shared.as_ref(),
        &AtomicBool::new(false),
    )
}

// Keep two of the relay's eight slots free for connections being drained.
const WORKERS: usize = 6;
const PAIR_LIMIT: usize = 2;

fn serve_owner(
    incoming: Incoming,
    config: Arc<ServerConfig>,
    authority: &str,
    mut session: Handler,
    shared: Option<&Frontend>,
    stop: &AtomicBool,
) -> RemoteResult<()> {
    let terminal_reset = match &session {
        Handler::Terminals(gateway) => Some(gateway.interrupted.clone()),
        Handler::LockedTerminals(_) => {
            Some(shared.ok_or("Missing terminal route")?.interrupted.clone())
        }
        Handler::Desktop(_) | Handler::Locked(_) => None,
    };
    let feedback = session.feedback_registry();
    let terminal = matches!(session, Handler::Terminals(_));
    let desktop = !matches!(session, Handler::LockedTerminals(_));
    if let Incoming::Local(listener) = &incoming {
        listener.set_nonblocking(true)?;
    }
    let _signals = ShareSignals::install()?;
    let failure = OnceLock::new();
    let reusable = AtomicUsize::new(0);
    let media = AtomicUsize::new(0);
    let forwarded = AtomicUsize::new(0);
    let shared_workers = SharedWorkers::default();
    std::thread::scope(|scope| {
        let (send, receive) = mpsc::channel();
        for _ in 0..WORKERS {
            let (source, config, send, stop) = (&incoming, &config, send.clone(), stop);
            let failure = &failure;
            let interrupted = terminal_reset.as_deref();
            let limits = Worker {
                terminal,
                desktop,
                shared,
                relay: match source {
                    Incoming::Relay(value) => Some(value),
                    Incoming::Local(_) => None,
                },
                forwarded: &forwarded,
                pool: Some(&reusable),
                media: &media,
                shared_workers: &shared_workers,
                feedback: feedback.as_deref(),
            };
            scope.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match source.accept(stop, interrupted) {
                        Ok(Some(stream)) => {
                            // A broken browser connection must not revoke another
                            // request. Never log bytes containing credentials.
                            let _ =
                                exchange(stream, config.clone(), authority, &send, &limits, stop);
                        }
                        Ok(None) => break,
                        Err(error) => {
                            // Loss of the authorized route closes the entire grant.
                            // There is no fallback to another network or a local bind.
                            if !stop.swap(true, Ordering::AcqRel) {
                                let _ = failure.set(error);
                            }
                            break;
                        }
                    }
                }
            });
        }
        drop(send);
        let result = dispatch(&receive, &mut session, shared, stop);
        stop.store(true, Ordering::Release);
        drop(receive);
        drop(session); // release any held buttons before waiting for TLS shutdown
        if let Incoming::Relay(relay) = &incoming {
            relay.cancel_pending_registration();
        }
        result
    })?;
    failure.into_inner().map_or(Ok(()), Err)
}

fn dispatch(
    receive: &mpsc::Receiver<Exchange>,
    session: &mut Handler,
    shared: Option<&Frontend>,
    stop: &AtomicBool,
) -> RemoteResult<()> {
    while !stop.load(Ordering::Relaxed) && !exit_requested() && session.active(shared)? {
        match receive.recv_timeout(Duration::from_millis(100)) {
            Ok(Exchange {
                queued,
                request,
                reply,
            }) => {
                if stop.load(Ordering::Relaxed) || exit_requested() || !session.active(shared)? {
                    break;
                }
                let response = session.answer(request, queued, shared)?;
                let _ = reply.send(response);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // The last worker can exit before the next loop condition.
                // Let serve report the original listener error in that case.
                if stop.load(Ordering::Acquire) {
                    break;
                }
                return Err("phone listener stopped".into());
            }
        }
    }
    eprintln!("Phone sharing ended.");
    Ok(())
}

// A per-read timeout alone would allow a partial request to occupy a worker
// indefinitely. Bound the complete handshake and request, then the response.
const IO_LIMIT: Duration = Duration::from_secs(4);
const BORROWED_IDLE: Duration = Duration::from_millis(1500);
const MAX_REQUESTS: usize = 1024;
// One warm idle TLS stream for a desktop document can serve the HTML plus
// up to three immediate sub-assets (CSS, JS, manifest/module) before closing.
const DESKTOP_STATIC_REUSE: usize = 4;

fn is_desktop_subasset(path: &str) -> bool {
    matches!(
        path,
        "/phone.css"
            | "/phone.js"
            | "/media.js"
            | "/direct.js"
            | "/transfer.js"
            | "/offline.js"
            | "/app.webmanifest"
            | "/icon.svg"
            | "/icon-192.png"
            | "/icon-512.png"
    )
}

fn can_continue_static(
    static_remaining: usize,
    terminal: bool,
    method: &str,
    path: &str,
    keep_alive: bool,
) -> bool {
    !terminal && static_remaining > 1 && method == "GET" && keep_alive && is_desktop_subasset(path)
}

struct Socket<'a> {
    stream: TcpStream,
    deadline: Instant,
    stop: &'a AtomicBool,
}

impl Socket<'_> {
    fn remaining(&self) -> io::Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|t| !t.is_zero())
            .ok_or(io::ErrorKind::TimedOut.into())
    }
}

impl Read for Socket<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // An idle browser must not delay a local stop until its next request.
        while !self.stop.load(Ordering::Relaxed) {
            let wait = self.remaining()?.min(Duration::from_millis(200));
            self.stream.set_read_timeout(Some(wait))?;
            match self.stream.read(buf) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                result => return result,
            }
        }
        Err(io::ErrorKind::ConnectionAborted.into())
    }
}

impl Write for Socket<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

// Some browsers open a fresh connection for every request even when the
// previous stream is reusable. Limit persistent connections and active RPCs
// independently, and always return their slots on failure.
struct Persistent<'a>(&'a AtomicUsize);

impl<'a> Persistent<'a> {
    // A landing page may borrow one unused connection. Only do this
    // when no other request is keeping an API connection warm.
    fn when_idle(pool: &'a AtomicUsize) -> Option<Self> {
        pool.compare_exchange(0, 1, Ordering::Relaxed, Ordering::Relaxed)
            .ok()
            .map(|_| Self(pool))
    }

    fn acquire(pool: &'a AtomicUsize) -> Option<Self> {
        let mut active = pool.load(Ordering::Relaxed);
        loop {
            if active >= PAIR_LIMIT {
                return None;
            }
            match pool.compare_exchange_weak(
                active,
                active + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self(pool)),
                Err(current) => active = current,
            }
        }
    }
}

impl Drop for Persistent<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

// Two live desktop streams can both keep a control connection warm with
// video feedback. In that case only, let a signed-in terminal reuse one of
// the remaining workers briefly. Yield it when the last worker is in use,
// including when the browser has started a speculative TLS handshake.
#[derive(Default)]
struct SharedWorkers {
    occupied: AtomicUsize,
    borrowed: AtomicUsize,
}

impl SharedWorkers {
    fn enter(&self) -> Persistent<'_> {
        self.occupied.fetch_add(1, Ordering::Relaxed);
        Persistent(&self.occupied)
    }

    fn has_room(&self) -> bool {
        self.occupied.load(Ordering::Relaxed) < WORKERS
    }

    fn can_wait_for_document(&self, number: usize, path: &str) -> bool {
        matches!((number, path), (1, "/" | "/connect")) && self.has_room()
    }

    fn borrow(&self, media: &AtomicUsize) -> Option<Persistent<'_>> {
        if media.load(Ordering::Relaxed) != PAIR_LIMIT || !self.has_room() {
            return None;
        }
        Persistent::when_idle(&self.borrowed)
    }
}

struct Worker<'a> {
    terminal: bool,
    desktop: bool,
    shared: Option<&'a Frontend>,
    relay: Option<&'a PhoneRelay>,
    forwarded: &'a AtomicUsize,
    pool: Option<&'a AtomicUsize>,
    media: &'a AtomicUsize,
    shared_workers: &'a SharedWorkers,
    feedback: Option<&'a FeedbackRegistry>,
}

fn exchange(
    socket: TcpStream,
    config: Arc<ServerConfig>,
    authority: &str,
    send: &mpsc::Sender<Exchange>,
    worker: &Worker<'_>,
    stop: &AtomicBool,
) -> RemoteResult<()> {
    use std::io::BufRead;

    let _active =
        (worker.shared.is_some() || worker.relay.is_some()).then(|| worker.shared_workers.enter());
    socket.set_nonblocking(false)?;
    socket.set_nodelay(true)?;
    // StreamOwned implements BufRead. Keep the same TLS buffer throughout
    // the exchange, including bytes already read from the next request.
    let mut stream = StreamOwned::new(
        ServerConnection::new(config)?,
        Socket {
            stream: socket,
            deadline: Instant::now() + IO_LIMIT,
            stop,
        },
    );
    let mut persistent = None;
    let mut static_remaining = 0usize;
    let mut borrowed = false;
    for number in 1..=MAX_REQUESTS {
        // Reusing the first TLS connection saves a relay registration for
        // the next resource. Wait at most one second for it to start. Every
        // request still passes through the full parser and origin checks.
        let started = Instant::now();
        stream.sock.deadline = started
            + if static_remaining > 0 {
                Duration::from_secs(1)
            } else if borrowed {
                BORROWED_IDLE
            } else {
                IO_LIMIT
            };
        if stop.load(Ordering::Relaxed) || stream.fill_buf()?.is_empty() {
            break;
        }
        stream.sock.deadline = started + IO_LIMIT;
        let request = if worker.shared.is_some() {
            http::read_shared_request(&mut stream, authority, worker.desktop)
        } else if worker.terminal {
            http::read_terminal_request(&mut stream, authority).map(|request| (request, true))
        } else {
            http::read_request(&mut stream, authority).map(|request| (request, false))
        };
        stream.sock.deadline = Instant::now() + IO_LIMIT;
        let (request, terminal) = match request {
            Ok(request) => request,
            Err(rejection) => {
                rejection.respond(&mut stream)?;
                break;
            }
        };
        // Only a successful authenticated response can keep this extra
        // connection. A later request always gets its own origin, path,
        // bearer and admission checks, even on an already-open TLS stream.
        let terminal_api = terminal
            && worker.shared.is_some()
            && request.bearer.is_some()
            && matches!(
                request.path.as_str(),
                "/list" | "/frame" | "/history" | "/input" | "/open"
            );
        // The catalog can be opened before either desktop starts streaming.
        // Yield its ordinary slot on the next authenticated request so both
        // desktops can renew feedback connections, including at MAX_REQUESTS.
        if terminal_api
            && request.keep_alive
            && !borrowed
            && worker.media.load(Ordering::Relaxed) == PAIR_LIMIT
        {
            persistent = worker.shared_workers.borrow(worker.media);
            borrowed = persistent.is_some();
        } else if number == 1 && request.keep_alive && request.path != "/challenge" {
            persistent = match request.method.as_str() {
                "GET"
                    if matches!(request.path.as_str(), "/" | "/connect")
                        && worker.media.load(Ordering::Relaxed) == 0 =>
                {
                    worker.pool.and_then(Persistent::when_idle)
                }
                "GET" => None,
                _ => worker.pool.and_then(Persistent::acquire),
            };
        }
        let keep = if static_remaining > 0 {
            persistent.is_some()
                && number < MAX_REQUESTS
                && can_continue_static(
                    static_remaining,
                    terminal,
                    &request.method,
                    &request.path,
                    request.keep_alive,
                )
        } else {
            persistent.is_some()
                && number < MAX_REQUESTS
                && request.keep_alive
                && (!borrowed || terminal_api && worker.shared_workers.has_room())
        };
        let reply;
        // Advertise only this connection's idle budget on a successful
        // authenticated terminal frame. No desktop or device details.
        let mut hint = (keep && borrowed && terminal_api && request.path == "/frame")
            .then_some(http::ResponseHint::TerminalIdle(BORROWED_IDLE));
        let (status, mime, body): (u16, &str, &[u8]) = if request.method == "GET" && terminal {
            if worker.shared.is_some_and(|frontend| !frontend.available()) {
                http::terminal_unavailable(&mut stream, &request.path)?;
                break;
            }
            if request.path == "/connect/" {
                http::redirect_terminal(&mut stream, worker.shared.is_some())?;
                break;
            }
            // Only a new TLS connection measures the current path. A
            // keep-alive request may have been buffered before a handoff.
            if let Some(relay) = worker.relay {
                let latency = started.elapsed();
                if number == 1 {
                    relay.observe_page_request(latency);
                }
                if worker
                    .shared_workers
                    .can_wait_for_document(number, &request.path)
                    && !relay.wait_for_page_refill(latency, stop)
                {
                    break;
                }
            }
            stream.sock.deadline = Instant::now() + IO_LIMIT;
            if http::respond_terminal_asset(
                &mut stream,
                &request.path,
                request.accept_gzip,
                keep && number == 1,
            )? {
                static_remaining = 1;
                continue;
            }
            break;
        } else if request.method == "GET" {
            if let Some(relay) = worker.relay {
                let latency = started.elapsed();
                if number == 1 {
                    relay.observe_page_request(latency);
                }
                if worker
                    .shared_workers
                    .can_wait_for_document(number, &request.path)
                    && !relay.wait_for_page_refill(latency, stop)
                {
                    break;
                }
            }
            stream.sock.deadline = Instant::now() + IO_LIMIT;
            let reuse = keep
                && (number == 1 && matches!(request.path.as_str(), "/" | "/connect")
                    || static_remaining > 1);
            let Some(reused) = http::respond_desktop_asset(
                &mut stream,
                &request.path,
                request.accept_gzip,
                reuse,
            )?
            else {
                return Err("unrecognized phone asset".into());
            };
            if reused {
                static_remaining = if number == 1 {
                    DESKTOP_STATIC_REUSE - 1
                } else {
                    static_remaining.saturating_sub(1)
                };
                continue;
            }
            break;
        } else {
            // Even two streaming clients must leave room for input and
            // revocation. Other clients can still poll JPEG.
            let bridge = worker.shared.filter(|_| terminal);
            let budget = if bridge.is_some() {
                Some(worker.forwarded)
            } else if matches!(request.path.as_str(), "/stream" | "/direct") {
                Some(worker.media)
            } else {
                None
            };
            let _slot = if let Some(budget) = budget {
                let Some(slot) = Persistent::acquire(budget) else {
                    http::respond(&mut stream, 429, "text/plain", &[], false, None)?;
                    break;
                };
                Some(slot)
            } else {
                None
            };
            // A slow remote PTY must not block desktop lock monitoring,
            // revocation, release of held buttons or video processing.
            // Video /feedback receipts bypass the owner mpsc queue whenever
            // the bearer matches an active, non-blocked subscription.
            let response = match bridge {
                Some(frontend) => frontend.forward(authority, &request, stop),
                None if !terminal
                    && request.path == "/feedback"
                    && !stop.load(Ordering::Acquire) =>
                {
                    if let Some(code) = worker
                        .feedback
                        .and_then(|reg| reg.handle_http(request.bearer.as_deref(), &request.body))
                    {
                        Reply::Status(code)
                    } else {
                        dispatch_one(send, Action::Api(request))?
                    }
                }
                None => dispatch_one(send, Action::Api(request))?,
            };
            reply = match response {
                Reply::EncodeJpeg(job) => {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let encoded = job.finish()?;
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    encoded
                }
                Reply::Service(services, path, body) => services.handle(&path, &body),
                Reply::Claim(socket) => {
                    let invite = super::join::collect(socket)?;
                    if !stop.load(Ordering::Acquire) {
                        http::respond(&mut stream, 200, "text/plain", &invite, false, None)?;
                    }
                    break;
                }
                reply => reply,
            };
            match &reply {
                Reply::Status(status) => (*status, "text/plain", &[]),
                Reply::Json(data) => (200, "application/json", data),
                Reply::Jpeg(id, data) => {
                    hint = Some(http::ResponseHint::DesktopFrame(*id));
                    (200, "image/jpeg", data)
                }
                Reply::Stream(subscription) => {
                    drop(persistent);
                    stream_video(&mut stream, send, Video::new(subscription.clone()))?;
                    break;
                }
                #[cfg(feature = "remote-direct")]
                Reply::Direct(subscription, ip, offer) => {
                    drop(persistent);
                    let Ok((path, answer)) = super::direct::Path::answer(*ip, offer) else {
                        http::respond(&mut stream, 422, "text/plain", &[], false, None)?;
                        break;
                    };
                    http::respond(&mut stream, 200, "application/json", &answer, false, None)?;
                    stream.conn.send_close_notify();
                    stream.flush()?;
                    drop(stream);
                    return path.run(subscription.clone(), worker.feedback, stop, |action| {
                        dispatch_one(send, action)
                    });
                }
                Reply::Audio(grant, _slot) => {
                    drop(persistent);
                    stream_audio(&mut stream, grant)?;
                    break;
                }
                Reply::Pixels(..)
                | Reply::VideoDeferred(_)
                | Reply::EncodeJpeg(..)
                | Reply::Service(..)
                | Reply::Claim(..) => {
                    return Err("unexpected phone reply".into());
                }
            }
        };
        if terminal {
            // Terminal RPCs have their own bounded round-trip budget.
            stream.sock.deadline = Instant::now() + IO_LIMIT;
        }
        if !http::respond(&mut stream, status, mime, body, keep, hint)? {
            break;
        }
    }
    stream.conn.send_close_notify();
    stream.flush()?;
    Ok(())
}

fn send_chunk(
    stream: &mut StreamOwned<ServerConnection, Socket<'_>>,
    bytes: &[u8],
) -> io::Result<()> {
    stream.sock.deadline = Instant::now() + IO_LIMIT;
    // StreamOwned uses the default scalar fallback for write_vectored. The
    // borrowed rustls Stream can frame the header, body and CRLF together.
    // Keep the explicit flush boundary for every bandwidth probe segment.
    write_chunk(
        &mut rustls::Stream::new(&mut stream.conn, &mut stream.sock),
        bytes,
    )
}

fn write_chunk(stream: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    let mut header = [0; 2 * size_of::<usize>() + 2];
    let mut prefix = io::Cursor::new(&mut header[..]);
    write!(prefix, "{:x}\r\n", bytes.len())?;
    let len = prefix.position() as usize;
    let mut parts = &mut [
        IoSlice::new(&header[..len]),
        IoSlice::new(bytes),
        IoSlice::new(b"\r\n"),
    ][..];
    while !parts.is_empty() {
        match stream.write_vectored(parts) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => IoSlice::advance_slices(&mut parts, n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    stream.flush()
}

fn stream_audio(
    stream: &mut StreamOwned<ServerConnection, Socket<'_>>,
    grant: &Services,
) -> RemoteResult<()> {
    let mut block = [0; audio::BLOCK];
    let active = || grant.active() && !stream.sock.stop.load(Ordering::Acquire);
    let source = audio::Monitor::start_while(active).and_then(|mut source| {
        source.read(active, &mut block)?;
        Ok(source)
    });
    let Ok(mut source) = source else {
        http::respond(stream, 503, "text/plain", &[], false, None)?;
        return Ok(());
    };
    http::start_stream(stream)?;
    while grant.active() && !stream.sock.stop.load(Ordering::Acquire) {
        send_chunk(stream, &block)?;
        source.read(
            || grant.active() && !stream.sock.stop.load(Ordering::Acquire),
            &mut block,
        )?;
    }
    stream.write_all(b"0\r\n\r\n")?;
    Ok(())
}

fn stream_video(
    stream: &mut StreamOwned<ServerConnection, Socket<'_>>,
    send: &mpsc::Sender<Exchange>,
    mut video: Video,
) -> RemoteResult<()> {
    http::start_stream(stream)?;
    while !video.finished && !stream.sock.stop.load(Ordering::Acquire) {
        std::thread::sleep(video.next.saturating_duration_since(Instant::now()));
        if let Some(record) = video
            .poll(|sub, revision| dispatch_one(send, Action::Capture(sub.clone(), revision)))?
        {
            for segment in segments(&record) {
                send_chunk(stream, segment)?;
            }
        }
    }
    stream.write_all(b"0\r\n\r\n")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_first_document_with_a_free_worker_can_wait_for_assets() {
        let workers = SharedWorkers::default();
        for path in ["/", "/connect"] {
            assert!(workers.can_wait_for_document(1, path));
            assert!(!workers.can_wait_for_document(2, path));
        }
        for path in [
            "/terminal.js",
            "/terminal.css",
            "/icon.svg",
            "/pair",
            "/frame",
            "/open",
            "/input",
        ] {
            assert!(!workers.can_wait_for_document(1, path));
        }
        let _active: Vec<_> = (0..WORKERS).map(|_| workers.enter()).collect();
        assert!(!workers.can_wait_for_document(1, "/connect"));
    }

    #[test]
    fn extra_terminal_reuse_is_bounded_and_yields_to_a_new_tab() {
        let workers = SharedWorkers::default();
        let media = AtomicUsize::new(0);
        let _first = Persistent::acquire(&media).unwrap();
        assert!(workers.borrow(&media).is_none());
        let second = Persistent::acquire(&media).unwrap();
        let active: Vec<_> = (0..WORKERS - 1).map(|_| workers.enter()).collect();
        let borrowed = workers.borrow(&media).unwrap();
        assert!(workers.borrow(&media).is_none());
        let tab = workers.enter();
        assert!(!workers.has_room());
        drop(borrowed);
        assert!(workers.borrow(&media).is_none());
        drop(tab);
        assert!(workers.has_room());
        assert!(workers.borrow(&media).is_some());
        drop(second);
        assert!(workers.borrow(&media).is_none());
        drop(active);
        assert_eq!(workers.occupied.load(Ordering::Relaxed), 0);
        assert_eq!(workers.borrowed.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_terminal_document_borrows_one_idle_slot_and_leaves_room_for_an_api() {
        let pool = AtomicUsize::new(0);
        let page = Persistent::when_idle(&pool).unwrap();
        assert!(Persistent::when_idle(&pool).is_none());
        let api = Persistent::acquire(&pool).unwrap();
        assert!(Persistent::acquire(&pool).is_none());
        drop(page);
        assert!(Persistent::when_idle(&pool).is_none());
        assert!(Persistent::acquire(&pool).is_some());
        drop(api);
        assert_eq!(pool.load(Ordering::Relaxed), 0);
    }

    #[derive(Default)]
    struct ChunkSink {
        bytes: Vec<u8>,
        calls: usize,
        flushed: usize,
        interrupt: bool,
        limit: usize,
    }

    impl Write for ChunkSink {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            panic!("expected vectored chunk");
        }

        fn write_vectored(&mut self, parts: &[IoSlice<'_>]) -> io::Result<usize> {
            self.calls += 1;
            if std::mem::take(&mut self.interrupt) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let mut remaining = self.limit;
            for part in parts {
                let n = part.len().min(remaining);
                self.bytes.extend_from_slice(&part[..n]);
                remaining -= n;
            }
            Ok(self.limit - remaining)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushed += 1;
            Ok(())
        }
    }

    #[test]
    fn media_chunk_groups_framing_and_resumes_short_writes() {
        let body = [0x88; 257];
        let expected = [b"101\r\n".as_slice(), &body, b"\r\n"].concat();
        for limit in [1, 4, 5, 6, 260, 262, 263, 264] {
            let mut sink = ChunkSink {
                limit,
                interrupt: limit < expected.len(),
                ..Default::default()
            };
            write_chunk(&mut sink, &body).unwrap();
            assert_eq!(sink.bytes, expected);
            assert_eq!(
                sink.calls,
                expected.len().div_ceil(limit) + usize::from(limit < expected.len())
            );
            assert_eq!(sink.flushed, 1);
        }
    }

    #[test]
    fn media_chunk_stops_on_zero_progress() {
        let mut sink = ChunkSink::default();
        assert_eq!(
            write_chunk(&mut sink, b"x").unwrap_err().kind(),
            io::ErrorKind::WriteZero
        );
        assert_eq!((sink.calls, sink.flushed), (1, 0));
    }

    #[test]
    fn desktop_static_reuse_is_bounded_to_subassets_and_never_extends_to_second_document() {
        assert_eq!(MAX_REQUESTS, 1024);
        assert!(can_continue_static(3, false, "GET", "/phone.css", true));
        assert!(can_continue_static(2, false, "GET", "/phone.js", true));
        assert!(!can_continue_static(1, false, "GET", "/phone.js", true));
        assert!(!can_continue_static(3, false, "GET", "/connect", true));
        assert!(!can_continue_static(3, false, "GET", "/", true));
        assert!(!can_continue_static(3, false, "POST", "/phone.js", true));
        assert!(!can_continue_static(3, false, "GET", "/phone.js", false));
        assert!(!can_continue_static(3, true, "GET", "/phone.css", true));
    }

    #[test]
    fn lan_exchange_reuses_tls_for_desktop_assets_and_api_posts_with_gzip() {
        use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName};
        use rustls::{ClientConfig, ClientConnection, RootCertStore};
        use std::io::BufRead;

        let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let leaf = CertificateDer::from(identity.cert);
        let mut roots = RootCertStore::empty();
        roots.add(leaf.clone()).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let protocol = &[&rustls::version::TLS13];
        let server_cfg = Arc::new(
            ServerConfig::builder_with_provider(provider.clone())
                .with_protocol_versions(protocol)
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![leaf],
                    PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der()).into(),
                )
                .unwrap(),
        );
        let client_cfg = Arc::new(
            ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(protocol)
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let authority = addr.to_string();
        let stop = AtomicBool::new(false);
        let pool = AtomicUsize::new(0);
        let media = AtomicUsize::new(0);
        let forwarded = AtomicUsize::new(0);
        let shared_workers = SharedWorkers::default();

        let read_response = |tls: &mut StreamOwned<ClientConnection, TcpStream>| {
            let mut head = Vec::new();
            loop {
                let n = tls.read_until(b'\n', &mut head).unwrap();
                assert!(n > 0);
                if head.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let head = String::from_utf8(head).unwrap();
            let len = head
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("Content-Length")
                        .then(|| v.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            let mut body = vec![0; len];
            tls.read_exact(&mut body).unwrap();
            (head, body)
        };

        let fb_registry = FeedbackRegistry::new();
        std::thread::scope(|scope| {
            let (tx, rx) = mpsc::channel::<Exchange>();
            let responder = scope.spawn(move || {
                while let Ok(ex) = rx.recv() {
                    let _ = ex.reply.send(Reply::Status(204));
                }
            });

            // 1. Desktop static asset sequence reuses 1 TLS stream for 4 assets and closes on the 4th.
            let tx1 = tx.clone();
            let worker = Worker {
                terminal: false,
                desktop: true,
                shared: None,
                relay: None,
                forwarded: &forwarded,
                pool: Some(&pool),
                media: &media,
                shared_workers: &shared_workers,
                feedback: None,
            };
            let listener = &listener;
            let auth_ref = &authority;
            let cfg_ref = server_cfg.clone();
            let stop_ref = &stop;
            let server_static = scope.spawn(move || {
                let (sock, _) = listener.accept().unwrap();
                exchange(sock, cfg_ref, auth_ref, &tx1, &worker, stop_ref).unwrap();
            });
            let mut client = StreamOwned::new(
                ClientConnection::new(
                    client_cfg.clone(),
                    ServerName::try_from("127.0.0.1").unwrap(),
                )
                .unwrap(),
                TcpStream::connect(addr).unwrap(),
            );
            for (idx, path) in ["/connect", "/phone.css", "/phone.js", "/app.webmanifest"]
                .into_iter()
                .enumerate()
            {
                write!(
                    client,
                    "GET {path} HTTP/1.1\r\nHost: {authority}\r\n\
                     Connection: keep-alive\r\nAccept-Encoding: gzip\r\n\r\n"
                )
                .unwrap();
                client.flush().unwrap();
                let (head, body) = read_response(&mut client);
                assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{path}: {head}");
                assert!(head.contains("Content-Encoding: gzip\r\n"), "{path}");
                assert!(head.contains("Vary: Accept-Encoding\r\n"), "{path}");
                assert!(!body.is_empty());
                let expect = if idx < DESKTOP_STATIC_REUSE - 1 {
                    "Connection: keep-alive\r\n"
                } else {
                    "Connection: close\r\n"
                };
                assert!(head.contains(expect), "{path}: {head}");
            }
            drop(client);
            server_static.join().unwrap();
            assert_eq!(pool.load(Ordering::Relaxed), 0);

            // 2. LAN API POSTs reuse one keep-alive TLS stream cleanly.
            let tx2 = tx.clone();
            let worker2 = Worker {
                terminal: false,
                desktop: true,
                shared: None,
                relay: None,
                forwarded: &forwarded,
                pool: Some(&pool),
                media: &media,
                shared_workers: &shared_workers,
                feedback: None,
            };
            let cfg_ref2 = server_cfg.clone();
            let server_api = scope.spawn(move || {
                let (sock, _) = listener.accept().unwrap();
                exchange(sock, cfg_ref2, auth_ref, &tx2, &worker2, stop_ref).unwrap();
            });
            let mut api_client = StreamOwned::new(
                ClientConnection::new(
                    client_cfg.clone(),
                    ServerName::try_from("127.0.0.1").unwrap(),
                )
                .unwrap(),
                TcpStream::connect(addr).unwrap(),
            );
            for i in 0..3 {
                let conn = if i < 2 { "keep-alive" } else { "close" };
                write!(
                    api_client,
                    "POST /frame HTTP/1.1\r\nHost: {authority}\r\nOrigin: https://{authority}\r\n\
                     Content-Type: application/json\r\nConnection: {conn}\r\n\r\n"
                )
                .unwrap();
                api_client.flush().unwrap();
                let (head, _) = read_response(&mut api_client);
                assert!(head.starts_with("HTTP/1.1 204 No Content\r\n"));
                assert!(head.contains(&format!("Connection: {conn}\r\n")));
            }
            drop(api_client);
            server_api.join().unwrap();
            assert_eq!(pool.load(Ordering::Relaxed), 0);

            // 3. Direct /feedback fast-path succeeds without touching the owner mpsc channel.
            let (stalled_tx, _stalled_rx) = mpsc::channel::<Exchange>();
            let sub = Subscription::new(false);
            let mut video = Video::new(sub.clone());
            let frame = Arc::new(image::RgbImage::from_pixel(64, 64, image::Rgb([1, 2, 3])));
            let pkt = video
                .poll(|_, _| Ok(Reply::Pixels(1, frame.clone())))
                .unwrap()
                .unwrap();
            let stream_id = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
            fb_registry.register_test("fast-token", &sub);
            let worker3 = Worker {
                terminal: false,
                desktop: true,
                shared: None,
                relay: None,
                forwarded: &forwarded,
                pool: Some(&pool),
                media: &media,
                shared_workers: &shared_workers,
                feedback: Some(fb_registry.as_ref()),
            };
            let cfg_ref3 = server_cfg.clone();
            let server_fb = scope.spawn(move || {
                let (sock, _) = listener.accept().unwrap();
                exchange(sock, cfg_ref3, auth_ref, &stalled_tx, &worker3, stop_ref).unwrap();
            });
            let mut fb_client = StreamOwned::new(
                ClientConnection::new(client_cfg, ServerName::try_from("127.0.0.1").unwrap())
                    .unwrap(),
                TcpStream::connect(addr).unwrap(),
            );
            let fb_body = format!(
                r#"{{"stream":{stream_id},"sequence":1,"delay":10,"queue":0,"rate":3800}}"#
            );
            write!(
                fb_client,
                "POST /feedback HTTP/1.1\r\nHost: {authority}\r\nOrigin: https://{authority}\r\n\
                 Authorization: Bearer fast-token\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{fb_body}",
                fb_body.len()
            )
            .unwrap();
            fb_client.flush().unwrap();
            let (head, _) = read_response(&mut fb_client);
            assert!(
                head.starts_with("HTTP/1.1 204 No Content\r\n"),
                "expected fast-path 204 even with stalled owner queue: {head}"
            );
            drop(fb_client);
            server_fb.join().unwrap();

            drop(tx);
            responder.join().unwrap();
        });
    }
}
