//! Fixed concurrency for TLS and static assets. Only the owner thread can
//! authorize a request or access the display.
use super::{
    http::{self, Request},
    session::{Reply, Session},
};
use jwm::remote::{RemoteResult, relay::PhoneRelay};
use nix::poll::{PollFd, PollFlags, poll};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use signal_hook::{
    consts::{SIGHUP, SIGINT, SIGTERM},
    flag,
};
use std::io::{self, Read, Write};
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

struct Exchange {
    request: Request,
    reply: mpsc::Sender<Reply>,
}

pub(super) enum Incoming {
    Local(TcpListener),
    Relay(Box<PhoneRelay>),
}

impl Incoming {
    fn accept(&self, stop: &AtomicBool) -> RemoteResult<Option<TcpStream>> {
        let socket = match self {
            Self::Relay(relay) => return relay.accept(stop),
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

pub(super) fn serve(
    incoming: Incoming,
    config: Arc<ServerConfig>,
    authority: &str,
    mut session: Session,
) -> RemoteResult<()> {
    let relayed = matches!(incoming, Incoming::Relay(_));
    if let Incoming::Local(listener) = &incoming {
        listener.set_nonblocking(true)?;
    }
    let _signals = ShareSignals::install()?;
    let stop = AtomicBool::new(false);
    let failure = OnceLock::new();
    let reusable = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        // Each worker owns at most one request. The relay limits simultaneous
        // pending registrations from the same source address to four.
        let (send, receive) = mpsc::channel();
        let workers = if relayed { 4 } else { 6 };
        for _ in 0..workers {
            let (source, config, send, stop) = (&incoming, &config, send.clone(), &stop);
            let failure = &failure;
            let pool = relayed.then_some(&reusable);
            scope.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match source.accept(stop) {
                        Ok(Some(stream)) => {
                            // A broken browser connection must not revoke another
                            // request. Never log bytes containing credentials.
                            let _ = exchange(stream, config.clone(), authority, &send, pool, stop);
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
        let result = dispatch(&receive, &mut session, &stop);
        stop.store(true, Ordering::Relaxed);
        drop(receive);
        drop(session); // release any held buttons before waiting for TLS shutdown
        result
    })?;
    failure.into_inner().map_or(Ok(()), Err)
}

fn dispatch(
    receive: &mpsc::Receiver<Exchange>,
    session: &mut Session,
    stop: &AtomicBool,
) -> RemoteResult<()> {
    while !stop.load(Ordering::Relaxed) && !exit_requested() && session.active()? {
        match receive.recv_timeout(Duration::from_millis(100)) {
            Ok(Exchange { request, reply }) => {
                if stop.load(Ordering::Relaxed) || exit_requested() || !session.active()? {
                    break;
                }
                let response = session.handle(request)?;
                let _ = reply.send(response);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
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

fn exchange(
    socket: TcpStream,
    config: Arc<ServerConfig>,
    authority: &str,
    send: &mpsc::Sender<Exchange>,
    pool: Option<&AtomicUsize>,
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
        let request = http::read_request(&mut stream, authority);
        stream.sock.deadline = Instant::now() + IO_LIMIT;
        let request = match request {
            Ok(request) => request,
            Err(rejection) => {
                rejection.respond(&mut stream)?;
                break;
            }
        };
        if number == 1 && request.keep_alive && request.path != "/challenge" {
            persistent = pool.and_then(Persistent::acquire);
        }
        let keep = persistent.is_some() && number < MAX_REQUESTS && request.keep_alive;
        let reply;
        let mut frame_id = None;
        let (status, mime, body): (u16, &str, &[u8]) = if request.method == "GET" {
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
                _ => return Err("unrecognized phone asset".into()),
            }
        } else {
            let (sender, received) = mpsc::channel();
            send.send(Exchange {
                request,
                reply: sender,
            })
            .map_err(|_| "phone sharing ended")?;
            reply = received.recv()?;
            match &reply {
                Reply::Status(status) => (*status, "text/plain", &[]),
                Reply::Json(data) => (200, "application/json", data),
                Reply::Jpeg(id, data) => {
                    frame_id = Some(*id);
                    (200, "image/jpeg", data)
                }
            }
        };
        if !http::respond(&mut stream, status, mime, body, keep, frame_id)? {
            break;
        }
    }
    stream.conn.send_close_notify();
    stream.flush()?;
    Ok(())
}
