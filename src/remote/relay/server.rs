//! Headless relay. One authenticated host owns a routing ID until its
//! connection closes. A viewer can only join an existing host. The server
//! never opens outbound connections or accepts a destination to forward to.

use super::*;
use crate::remote::host::{accept_error_is_transient, bind_listener};
use crate::remote::protocol::relay_server_handshake;
use nix::sys::eventfd::{EfdFlags, EventFd};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread;

mod phone;

const MAX_HOSTS: usize = 32;
const MAX_PENDING: usize = 16;
const MAX_PENDING_PER_IP: usize = 4;
// Keep the previous maximum of 64 simultaneous phone sockets, but reserve
// space for every desktop host and a bounded set of new handshakes. A
// paired desktop forwards both directions in its original host worker.
const MAX_PHONE_SOCKETS: usize = 64;
const MAX_WORKERS: usize = MAX_HOSTS + MAX_PHONE_SOCKETS + MAX_PENDING;

// Each worker owns its socket. Weak references let the accept loop cancel
// even a blocked handshake without keeping dead connections open.
struct Connection {
    socket: TcpStream,
    origin: IpAddr,
    pending: AtomicBool,
}

fn can_accept(workers: &[Weak<Connection>], origin: IpAddr) -> bool {
    if workers.len() >= MAX_WORKERS {
        return false;
    }
    let mut pending = 0;
    let mut same_ip = 0;
    for peer in workers.iter().filter_map(Weak::upgrade) {
        if peer.pending.load(Ordering::Acquire) {
            pending += 1;
            same_ip += usize::from(peer.origin == origin);
        }
    }
    pending < MAX_PENDING && same_ip < MAX_PENDING_PER_IP
}

// Some(waiter) receives exactly one viewer. None reserves the ID while
// forwarding. Never hold the registry lock across socket I/O or a wait.
type Rooms = Mutex<HashMap<String, Option<Waiter>>>;

struct Waiter {
    viewer: mpsc::SyncSender<Control>,
    ready: Arc<EventFd>,
}

impl Waiter {
    fn pair(self, viewer: Control) -> RemoteResult<()> {
        self.viewer.send(viewer).map_err(|_| "host disconnected")?;
        // The channel is authoritative even if notification fails.
        let _ = self.ready.write(1);
        Ok(())
    }
}

struct Registration<'a> {
    rooms: &'a Rooms,
    id: &'a str,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.rooms.lock().unwrap().remove(self.id);
    }
}

pub fn run_relay(listen: &str, key_file: &Path) -> RemoteResult<()> {
    run_relay_with_phones(listen, key_file, &[])
}

/// Also accept browser TLS on a dedicated port while the configured phone
/// host is registered. The public browser never enters the desktop registry.
pub fn run_relay_with_phone(
    listen: &str,
    key_file: &Path,
    phone_listen: SocketAddr,
    phone_id: &str,
) -> RemoteResult<()> {
    run_relay_with_phones(listen, key_file, &[(phone_listen, phone_id.to_owned())])
}

/// Each machine has an explicit, stable HTTPS origin. Forward TLS untouched.
pub fn run_relay_with_phones(
    listen: &str,
    key_file: &Path,
    routes: &[(SocketAddr, String)],
) -> RemoteResult<()> {
    run_relay_configured(listen, key_file, routes, None)
}

/// Read the access key and validate all routes without opening any sockets.
/// The actual listener address is also checked after binding on startup.
pub fn check_relay_config(
    listen: &str,
    key_file: &Path,
    fixed: &[(SocketAddr, String)],
    path: Option<&Path>,
) -> RemoteResult<usize> {
    load_relay_key(key_file)?;
    let addresses = crate::remote::client::resolve_address(listen)?;
    if addresses.is_empty() {
        return Err("relay --listen resolved to no addresses".into());
    }
    Ok(phone::Routes::new(addresses, fixed, path)?.len())
}

/// Fixed CLI routes are retained when the optional mappings file is reloaded.
pub fn run_relay_configured(
    listen: &str,
    key_file: &Path,
    fixed: &[(SocketAddr, String)],
    path: Option<&Path>,
) -> RemoteResult<()> {
    let key = load_relay_key(key_file)?;
    let listener = bind_listener(listen).map_err(|error| {
        io::Error::new(error.kind(), format!("cannot bind relay {listen}: {error}"))
    })?;
    let phone = phone::Routes::new(Some(listener.local_addr()?), fixed, path)?;
    let shutdown = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(SIGINT, Arc::clone(&shutdown))?;
    signal_hook::flag::register(SIGTERM, Arc::clone(&shutdown))?;
    signal_hook::flag::register(SIGHUP, Arc::clone(&phone.reload))?;
    eprintln!("jwm-remote: relay listening on {}", listener.local_addr()?);
    if phone.configured() {
        eprintln!("jwm-remote: {} phone routes configured", phone.len());
    }
    serve_with_phone(listener, &key, &shutdown, &phone)
}

#[cfg(test)]
pub(super) fn serve(listener: TcpListener, key: &[u8], shutdown: &AtomicBool) -> RemoteResult<()> {
    let phone = phone::Routes::new(None, &[], None)?;
    serve_with_phone(listener, key, shutdown, &phone)
}

fn serve_with_phone(
    listener: TcpListener,
    key: &[u8],
    shutdown: &AtomicBool,
    phone: &phone::Routes<'_>,
) -> RemoteResult<()> {
    listener.set_nonblocking(true)?;
    let rooms = Rooms::default();
    thread::scope(|scope| {
        let mut workers = Vec::<Weak<Connection>>::new();
        let result = loop {
            if shutdown.load(Ordering::Acquire) {
                break Ok(());
            }
            phone.reload_if_requested();
            let mut fds = [PollFd::new(listener.as_fd(), PollFlags::POLLIN)];
            match poll(&mut fds, POLL_MS) {
                Ok(0) | Err(nix::errno::Errno::EINTR) => continue,
                Err(error) => break Err(io::Error::from(error).into()),
                Ok(_) => {}
            }
            let (socket, addr) = match listener.accept() {
                Ok(accepted) => accepted,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                Err(error) if accept_error_is_transient(&error) => {
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }
                Err(error) => break Err(error.into()),
            };
            workers.retain(|worker| worker.strong_count() > 0);
            let origin = addr.ip().to_canonical();
            if !can_accept(&workers, origin) {
                continue;
            }
            let connection = Arc::new(Connection {
                socket,
                origin,
                pending: AtomicBool::new(true),
            });
            workers.push(Arc::downgrade(&connection));
            let rooms = &rooms;
            let spawned = thread::Builder::new()
                .name("jwm-remote-relay".into())
                .spawn_scoped(scope, move || {
                    // Invalid handshakes and scanners must not fill a public server's logs.
                    let _ = handle(&connection, key, rooms, shutdown, phone);
                });
            if let Err(error) = spawned {
                eprintln!("jwm-remote: cannot start relay worker: {error}");
            }
        };
        shutdown.store(true, Ordering::Release);
        for connection in workers.iter().filter_map(Weak::upgrade) {
            let _ = connection.socket.shutdown(Shutdown::Both);
        }
        result
    })
}

fn handle(
    connection: &Connection,
    key: &[u8],
    rooms: &Rooms,
    shutdown: &AtomicBool,
    phone: &phone::Routes<'_>,
) -> RemoteResult<()> {
    let mut stream = connection.socket.try_clone()?;
    configure(&stream)?;
    let deadline = TcpStreamDeadline::arm(&stream, SETUP_TIMEOUT)?;
    let keys = relay_server_handshake(&mut stream, key)?;
    let mut peer = Control::new(stream, keys.into_server())?;
    // A role byte, 16-byte session tag and 48-byte ID can reach the second
    // padding bucket. Even a desktop-only relay should answer such a request
    // with OFFLINE instead of dropping the authenticated connection.
    peer.reader.set_max_payload_len(256);
    let (kind, request) = peer.reader.read_message()?;
    peer.reader.set_max_payload_len(64);
    let Some((&role, body)) = request.split_first() else {
        return Err(invalid_response().into());
    };
    if kind != MessageKind::Hello {
        return Err(invalid_response().into());
    }
    drop(deadline);
    connection.pending.store(false, Ordering::Release);
    if role == PHONE {
        return phone::register(phone, peer, body, shutdown);
    }
    let id = std::str::from_utf8(body)?;
    if !valid_id(id) {
        return Err(invalid_response().into());
    }
    match role {
        HOST => host(peer, id, rooms, shutdown),
        STATUS => {
            // Snapshot one authenticated ID. Never reserve it, consume a
            // waiting host or hold the lock while replying to a slow client.
            let status = {
                let rooms = rooms.lock().unwrap();
                match rooms.get(id) {
                    Some(Some(_)) => WAITING,
                    Some(None) => BUSY,
                    None if rooms.len() >= MAX_HOSTS => FULL,
                    None => OFFLINE,
                }
            };
            peer.send(MessageKind::HelloAck, status)
        }
        VIEWER => {
            let waiting = rooms.lock().unwrap().get_mut(id).map(Option::take);
            match waiting {
                None => peer.send(MessageKind::HelloAck, OFFLINE),
                Some(None) => peer.send(MessageKind::HelloAck, BUSY),
                Some(Some(waiter)) => waiter.pair(peer),
            }
        }
        _ => Err(invalid_response().into()),
    }
}

fn host(mut host: Control, id: &str, rooms: &Rooms, shutdown: &AtomicBool) -> RemoteResult<()> {
    let (sender, receiver) = mpsc::sync_channel(1);
    let ready = Arc::new(EventFd::from_flags(
        EfdFlags::EFD_CLOEXEC | EfdFlags::EFD_NONBLOCK,
    )?);
    let status = {
        let mut registry = rooms.lock().unwrap();
        if registry.contains_key(id) {
            DUPLICATE
        } else if registry.len() >= MAX_HOSTS {
            FULL
        } else {
            let waiter = Waiter {
                viewer: sender,
                ready: Arc::clone(&ready),
            };
            registry.insert(id.to_owned(), Some(waiter));
            WAITING
        }
    };
    if status != WAITING {
        return host.send(MessageKind::HelloAck, status);
    }
    let _registration = Registration { rooms, id };
    host.send(MessageKind::HelloAck, WAITING)?;
    let mut heartbeat = Instant::now();
    let mut viewer = loop {
        if shutdown.load(Ordering::Acquire) {
            return Ok(());
        }
        // Wake on either FIN or a viewer. Waiting just on the channel left
        // a stopped desktop registered for up to a poll period, enough to
        // reject an immediate restart with a narrower monitor grant.
        let mut fds = [
            PollFd::new(host.socket().as_fd(), PollFlags::POLLIN),
            PollFd::new(ready.as_fd(), PollFlags::POLLIN),
        ];
        match poll(&mut fds, POLL_MS) {
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => return Err(io::Error::from(error).into()),
            Ok(_) => {}
        }
        // FIN or unsolicited host data takes priority over a viewer.
        if fds[0].revents() != Some(PollFlags::empty()) {
            return Ok(());
        }
        match receiver.try_recv() {
            Ok(viewer) => break viewer,
            Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if heartbeat.elapsed() >= KEEPALIVE {
            ping(&mut host)?;
            heartbeat = Instant::now();
        }
    };
    drop(ready);
    // Finish both control streams before forwarding any desktop bytes.
    viewer.send(MessageKind::HelloAck, PAIRED)?;
    host.send(MessageKind::HelloAck, PAIRED)?;
    forward(host.into_stream()?, viewer.into_stream()?, shutdown)?;
    Ok(())
}

fn ping(host: &mut Control) -> RemoteResult<()> {
    let _deadline = TcpStreamDeadline::arm(host.socket(), SETUP_TIMEOUT)?;
    host.send(MessageKind::Heartbeat, &[])?;
    let (kind, body) = host.reader.read_message()?;
    if kind != MessageKind::Heartbeat || !body.is_empty() {
        return Err(invalid_response().into());
    }
    Ok(())
}

// Keep the two directions independent. One blocked frame must not stop input
// or acknowledgements. At most one fixed-size chunk is pending each way.
struct Direction {
    bytes: Box<[u8]>,
    pending: std::ops::Range<usize>,
}

impl Direction {
    fn new() -> Self {
        Self {
            bytes: vec![0; 64 * 1024].into_boxed_slice(),
            pending: 0..0,
        }
    }

    fn interests(&self, reverse: &Self) -> PollFlags {
        let mut events = PollFlags::empty();
        if self.pending.is_empty() {
            events |= PollFlags::POLLIN;
        }
        if !reverse.pending.is_empty() {
            events |= PollFlags::POLLOUT;
        }
        events
    }

    // EOF ends the whole desktop session. Never read past a pending chunk.
    fn transfer(
        &mut self,
        mut from: &TcpStream,
        mut to: &TcpStream,
        readable: bool,
    ) -> io::Result<bool> {
        if self.pending.is_empty() && readable {
            match from.read(&mut self.bytes) {
                Ok(0) => return Ok(false),
                Ok(len) => self.pending = 0..len,
                Err(error) if retry_io(&error) => (),
                Err(error) => return Err(error),
            }
        }
        if !self.pending.is_empty() {
            match to.write(&self.bytes[self.pending.clone()]) {
                Ok(0) => return Ok(false),
                Ok(len) => self.pending.start += len,
                Err(error) if retry_io(&error) => (),
                Err(error) => return Err(error),
            }
        }
        Ok(true)
    }
}

fn retry_io(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

fn forward(host: TcpStream, viewer: TcpStream, shutdown: &AtomicBool) -> io::Result<()> {
    host.set_nonblocking(true)?;
    viewer.set_nonblocking(true)?;
    let mut video = Direction::new();
    let mut input = Direction::new();
    let mut activity = Instant::now();
    while !shutdown.load(Ordering::Acquire) && activity.elapsed() < IDLE_TIMEOUT {
        let mut fds = [
            PollFd::new(host.as_fd(), video.interests(&input)),
            PollFd::new(viewer.as_fd(), input.interests(&video)),
        ];
        match poll(&mut fds, POLL_MS) {
            Ok(0) | Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
        let [h, v] = fds.map(|fd| fd.revents().unwrap_or(PollFlags::POLLERR));
        let errors = PollFlags::POLLERR | PollFlags::POLLNVAL | PollFlags::POLLHUP;
        if !video.transfer(&host, &viewer, h.contains(PollFlags::POLLIN))?
            || !input.transfer(&viewer, &host, v.contains(PollFlags::POLLIN))?
            || (h | v).intersects(errors)
        {
            break;
        }
        activity = Instant::now();
    }
    Ok(())
}
