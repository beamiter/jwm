//! Fixed concurrency for TLS and static assets. Only the owner thread can
//! authorize a request or access the display.
use super::{
    http::{self, Request},
    media::{Subscription, Video, segments},
    services::Services,
    session::{Reply, Session},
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

struct ShareSignals;

impl ShareSignals {
    fn install() -> io::Result<Self> {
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
    Terminals(Box<super::terminal::Gateway>),
}

impl Handler {
    fn active(&mut self) -> RemoteResult<bool> {
        match self {
            Self::Desktop(session) => session.active(),
            Self::Locked(keyboard) => keyboard.active(),
            Self::Terminals(gateway) => gateway.active(),
        }
    }

    fn answer(&mut self, request: Action, queued: Instant) -> RemoteResult<Reply> {
        match (self, request) {
            (Self::Terminals(gateway), Action::Api(request)) => {
                if queued.elapsed() > Duration::from_secs(2) {
                    return Ok(Reply::Status(503));
                }
                Ok(gateway.handle(request))
            }
            (Self::Terminals(_), _) => Ok(Reply::Status(404)),
            (Self::Locked(keyboard), Action::Api(request)) => keyboard.handle(request),
            (Self::Locked(_), _) => Ok(Reply::Status(403)),
            (Self::Desktop(session), Action::Api(request)) => session.handle(request),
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
        stop,
    )
}

pub(super) fn serve(
    incoming: Incoming,
    config: Arc<ServerConfig>,
    authority: &str,
    session: Handler,
) -> RemoteResult<()> {
    serve_owner(
        incoming,
        config,
        authority,
        session,
        &AtomicBool::new(false),
    )
}

fn serve_owner(
    incoming: Incoming,
    config: Arc<ServerConfig>,
    authority: &str,
    mut session: Handler,
    stop: &AtomicBool,
) -> RemoteResult<()> {
    let terminal_reset = match &session {
        Handler::Terminals(gateway) => Some(gateway.interrupted.clone()),
        Handler::Desktop(_) | Handler::Locked(_) => None,
    };
    let terminal = terminal_reset.is_some();
    let relayed = matches!(incoming, Incoming::Relay(_));
    if let Incoming::Local(listener) = &incoming {
        listener.set_nonblocking(true)?;
    }
    let _signals = ShareSignals::install()?;
    let failure = OnceLock::new();
    let reusable = AtomicUsize::new(0);
    let media = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        // PhoneRelay serializes registrations. Leave two of the relay's
        // eight slots for draining exchanges. Two video streams and two
        // warm API connections still leave two workers for new tabs.
        let (send, receive) = mpsc::channel();
        let workers = 6;
        for _ in 0..workers {
            let (source, config, send, stop) = (&incoming, &config, send.clone(), stop);
            let failure = &failure;
            let interrupted = terminal_reset.as_deref();
            let limits = Worker {
                terminal,
                pool: (relayed || terminal).then_some(&reusable),
                media: &media,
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
        let result = dispatch(&receive, &mut session, stop);
        stop.store(true, Ordering::Relaxed);
        drop(receive);
        drop(session); // release any held buttons before waiting for TLS shutdown
        result
    })?;
    failure.into_inner().map_or(Ok(()), Err)
}

fn dispatch(
    receive: &mpsc::Receiver<Exchange>,
    session: &mut Handler,
    stop: &AtomicBool,
) -> RemoteResult<()> {
    while !stop.load(Ordering::Relaxed) && !exit_requested() && session.active()? {
        match receive.recv_timeout(Duration::from_millis(100)) {
            Ok(Exchange {
                queued,
                request,
                reply,
            }) => {
                if stop.load(Ordering::Relaxed) || exit_requested() || !session.active()? {
                    break;
                }
                let response = session.answer(request, queued)?;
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
const MAX_REQUESTS: usize = 128;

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
// previous stream is reusable. Leave two relay workers for new requests.
struct Persistent<'a>(&'a AtomicUsize);

impl<'a> Persistent<'a> {
    fn acquire(pool: &'a AtomicUsize) -> Option<Self> {
        let mut active = pool.load(Ordering::Relaxed);
        loop {
            if active >= 2 {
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

struct Worker<'a> {
    terminal: bool,
    pool: Option<&'a AtomicUsize>,
    media: &'a AtomicUsize,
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
    for number in 1..=MAX_REQUESTS {
        stream.sock.deadline = Instant::now() + IO_LIMIT;
        if stop.load(Ordering::Relaxed) || stream.fill_buf()?.is_empty() {
            break;
        }
        let request = if worker.terminal {
            http::read_terminal_request(&mut stream, authority)
        } else {
            http::read_request(&mut stream, authority)
        };
        stream.sock.deadline = Instant::now() + IO_LIMIT;
        let request = match request {
            Ok(request) => request,
            Err(rejection) => {
                rejection.respond(&mut stream)?;
                break;
            }
        };
        if number == 1 && request.keep_alive && request.path != "/challenge" {
            persistent = worker.pool.and_then(Persistent::acquire);
        }
        let keep = persistent.is_some() && number < MAX_REQUESTS && request.keep_alive;
        let reply;
        let mut frame_id = None;
        let (status, mime, body): (u16, &str, &[u8]) = if request.method == "GET" && worker.terminal
        {
            super::terminal::asset(&request.path)
        } else if request.method == "GET" {
            match request.path.as_str() {
                "/" | "/connect" => (
                    200,
                    "text/html; charset=utf-8",
                    include_bytes!("index.html"),
                ),
                "/phone.css" => (200, "text/css; charset=utf-8", include_bytes!("phone.css")),
                "/phone.js" => (
                    200,
                    "text/javascript; charset=utf-8",
                    include_bytes!("phone.js"),
                ),
                "/media.js" => (
                    200,
                    "text/javascript; charset=utf-8",
                    include_bytes!("media.js"),
                ),
                "/direct.js" => (
                    200,
                    "text/javascript; charset=utf-8",
                    include_bytes!("direct.js"),
                ),
                "/transfer.js" => (
                    200,
                    "text/javascript; charset=utf-8",
                    include_bytes!("transfer.js"),
                ),
                "/app.webmanifest" => (
                    200,
                    "application/manifest+json",
                    include_bytes!("app.webmanifest"),
                ),
                "/offline.js" => (
                    200,
                    "text/javascript; charset=utf-8",
                    include_bytes!("offline.js"),
                ),
                "/icon-192.png" => (200, "image/png", include_bytes!("icon-192.png")),
                "/icon-512.png" => (200, "image/png", include_bytes!("icon-512.png")),
                _ => return Err("unrecognized phone asset".into()),
            }
        } else {
            // Even two streaming clients must leave room for input and
            // revocation. Other clients can still poll JPEG.
            let _slot = if matches!(request.path.as_str(), "/stream" | "/direct") {
                let Some(slot) = Persistent::acquire(worker.media) else {
                    http::respond(&mut stream, 429, "text/plain", &[], false, None)?;
                    break;
                };
                Some(slot)
            } else {
                None
            };
            reply = match dispatch_one(send, Action::Api(request))? {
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
                    frame_id = Some(*id);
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
                    return path.run(subscription.clone(), stop, |action| {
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
                | Reply::Service(..)
                | Reply::Claim(..) => {
                    return Err("unexpected phone reply".into());
                }
            }
        };
        if worker.terminal {
            // Terminal RPCs have their own bounded round-trip budget.
            stream.sock.deadline = Instant::now() + IO_LIMIT;
        }
        if !http::respond(&mut stream, status, mime, body, keep, frame_id)? {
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
}
