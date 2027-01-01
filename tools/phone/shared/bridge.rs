//! One local request per connection. Only the authenticated same-user peer
//! receives the validated terminal POST. No desktop cookies, display headers,
//! invitations in filenames, raw TCP forwarding or automatic replay.
use super::super::{http, session::Reply};
use jwm_ipc_transport::verify_same_user;
use nix::sys::socket::{self, AddressFamily, SockFlag, SockType, UnixAddr};
use std::io::{self, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

const READY: &[u8; 4] = b"JTR1";
const MAX_JSON: usize = 1024 * 1024;
const ADMISSION: Duration = Duration::from_secs(2);
const LOCAL_IO: Duration = Duration::from_millis(500);
// The terminal broker can wait 4.5 seconds for a separately invited host.
const RESPONSE: Duration = Duration::from_millis(5500);

#[derive(Clone, Copy)]
pub(super) enum Role {
    Owner,
    Unlocked,
    Locked,
}

/// Abstract sockets disappear on exit. Names separate routes, never serve as
/// proof of identity. Each side checks kernel credentials before transferring
/// even a single byte. No browser can supply a socket name or local address.
pub(super) struct Endpoint(String);

impl Endpoint {
    pub(super) fn new(binding: &str, role: Role) -> Self {
        let kind = match role {
            Role::Owner => "owner",
            Role::Unlocked => "open",
            Role::Locked => "lock",
        };
        Self(format!("jwm-jterm-v1-{}-{kind}-{binding}", unsafe {
            libc::geteuid()
        }))
    }

    pub(super) fn listen(&self) -> io::Result<UnixListener> {
        let listener = UnixListener::bind_addr(&SocketAddr::from_abstract_name(&self.0)?)?;
        listener.set_nonblocking(true)?;
        Ok(listener)
    }

    fn connect(&self) -> io::Result<UnixStream> {
        // With AF_UNIX a full queue returns EAGAIN immediately. A busy peer
        // must never stall desktop handling or a local Stop request.
        let fd = socket::socket(
            AddressFamily::Unix,
            SockType::Stream,
            SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
            None,
        )?;
        let addr = UnixAddr::new_abstract(self.0.as_bytes())?;
        socket::connect(fd.as_raw_fd(), &addr)?;
        let stream = UnixStream::from(fd);
        verify_same_user(&stream)?;
        stream.set_nonblocking(false)?;
        Ok(stream)
    }

    pub(super) fn present(&self) -> io::Result<bool> {
        match self.connect() {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(super) fn forward(
        &self,
        authority: &str,
        current_epoch: impl FnOnce() -> u64,
        request: &http::Request,
        stop: &AtomicBool,
    ) -> io::Result<Reply> {
        let mut io = Channel::new(self.connect()?, stop, ADMISSION);
        // Wait for admission before handing a request to the owner. If a
        // previous slow operation uses up the queue budget, no write follows.
        let mut ready = [0; 4];
        io.read_exact(&mut ready)?;
        if &ready != READY || request.method != "POST" {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut header = Zeroizing::new(format!(
            "POST {} HTTP/1.1\r\nHost: {authority}\r\nOrigin: https://{authority}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n",
            request.path,
            request.body.len(),
        ));
        if let Some(token) = &request.bearer {
            header.push_str("Authorization: Bearer ");
            header.push_str(token);
            header.push_str("\r\n");
        }
        if let Some(revision) = request.catalog {
            header.push_str(&format!("X-JTerm-Catalog: {revision}\r\n"));
        }
        header.push_str("\r\n");
        // A slow prior request can span a relay interruption. Snapshot
        // the connection generation in admission order, not queue order.
        io.write_all(&current_epoch().to_be_bytes())?;
        io.write_all(header.as_bytes())?;
        io.write_all(&request.body)?;
        io.deadline = Instant::now() + RESPONSE;
        io.receive()
    }
}

pub(super) struct Channel<'a> {
    stream: UnixStream,
    stop: &'a AtomicBool,
    deadline: Instant,
}

impl<'a> Channel<'a> {
    fn new(stream: UnixStream, stop: &'a AtomicBool, budget: Duration) -> Self {
        Self {
            stream,
            stop,
            deadline: Instant::now() + budget,
        }
    }

    fn remaining(&self) -> io::Result<Duration> {
        if self.stop.load(Ordering::Acquire) || super::super::transport::exit_requested() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|t| !t.is_zero())
            .ok_or_else(|| io::ErrorKind::TimedOut.into())
    }

    pub(super) fn read_request(
        stream: UnixStream,
        authority: &str,
        stop: &'a AtomicBool,
    ) -> io::Result<(Self, u64, http::Request)> {
        verify_same_user(&stream)?;
        let mut io = Self::new(stream, stop, LOCAL_IO);
        io.write_all(READY)?;
        let mut epoch = [0; 8];
        io.read_exact(&mut epoch)?;
        let request = http::read_terminal_request(&mut BufReader::new(&mut io), authority)
            .map_err(|_| io::ErrorKind::InvalidData)?;
        if request.method != "POST" {
            return Err(io::ErrorKind::InvalidData.into());
        }
        io.remaining()?;
        Ok((io, u64::from_be_bytes(epoch), request))
    }

    pub(super) fn respond(mut self, reply: Reply) -> io::Result<()> {
        self.deadline = Instant::now() + LOCAL_IO;
        let (status, data) = match reply {
            Reply::Json(data) if (1..=MAX_JSON).contains(&data.len()) => (200, data),
            Reply::Status(code) if valid_status(code) => (code, Vec::new()),
            _ => (500, Vec::new()),
        };
        self.write_all(&status.to_be_bytes())?;
        self.write_all(&(data.len() as u32).to_be_bytes())?;
        self.write_all(&data)
    }

    fn receive(&mut self) -> io::Result<Reply> {
        let mut header = [0; 6];
        self.read_exact(&mut header)?;
        let status = u16::from_be_bytes(header[..2].try_into().unwrap());
        let count = u32::from_be_bytes(header[2..].try_into().unwrap()) as usize;
        match (status, count) {
            (200, 1..=MAX_JSON) => {
                let mut data = vec![0; count];
                self.read_exact(&mut data)?;
                Ok(Reply::Json(data))
            }
            (code, 0) if valid_status(code) => Ok(Reply::Status(code)),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }
}

fn valid_status(code: u16) -> bool {
    matches!(
        code,
        204 | 400 | 401 | 403 | 404 | 409 | 413 | 422 | 423 | 429 | 500 | 503
    )
}

impl Read for Channel<'_> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        loop {
            let time = self.remaining()?.min(Duration::from_millis(150));
            self.stream.set_read_timeout(Some(time))?;
            match self.stream.read(data) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue;
                }
                result => return result,
            }
        }
    }
}

impl Write for Channel<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    const HOST: &str = "phone.example:8443";
    const EPOCH: u64 = 0x1234_5678_90ab_cdef;
    static RUNNING: AtomicBool = AtomicBool::new(false);

    fn peer() -> (Endpoint, UnixListener) {
        let binding = format!("{:064x}", rand::random::<u128>());
        let endpoint = Endpoint::new(&binding, Role::Unlocked);
        let listener = endpoint.listen().unwrap();
        listener.set_nonblocking(false).unwrap();
        (endpoint, listener)
    }

    fn request(path: &str, body: &str, headers: &str) -> http::Request {
        let data = format!(
            "POST /terminal{path} HTTP/1.1\r\nHost: {HOST}\r\nOrigin: https://{HOST}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\
             Authorization: Bearer browser-token\r\n{headers}\r\n{body}",
            body.len()
        );
        let (request, terminal) =
            http::read_shared_request(&mut io::Cursor::new(data.as_bytes()), HOST, true).unwrap();
        assert!(terminal);
        request
    }

    #[test]
    fn roles_are_disjoint_and_disappear_on_exit() {
        let binding = format!("{:064x}", rand::random::<u128>());
        let open = Endpoint::new(&binding, Role::Unlocked);
        let locked = Endpoint::new(&binding, Role::Locked);
        let owner = Endpoint::new(&binding, Role::Owner);
        let listener = open.listen().unwrap();
        assert!(open.present().unwrap());
        assert!(!locked.present().unwrap());
        assert!(!owner.present().unwrap());
        assert!(open.listen().is_err());
        let locked_listener = locked.listen().unwrap();
        assert!(locked.present().unwrap());
        drop(locked_listener);
        assert!(open.present().unwrap());
        assert!(!locked.present().unwrap());
        drop(listener);
        assert!(!open.present().unwrap());
    }

    #[test]
    fn forwards_only_validated_terminal_fields_and_typed_responses() {
        let (endpoint, listener) = peer();
        let receiver = thread::spawn(move || {
            for path in ["/list", "/history", "/input"] {
                let (stream, _) = listener.accept().unwrap();
                let (channel, epoch, request) =
                    Channel::read_request(stream, HOST, &RUNNING).unwrap();
                assert_eq!(epoch, EPOCH);
                assert_eq!(request.path, path);
                assert_eq!(request.bearer.as_deref(), Some("browser-token"));
                match path {
                    "/list" => {
                        assert_eq!(request.catalog, Some(u32::MAX));
                        assert!(request.body.is_empty());
                        channel.respond(Reply::Status(204)).unwrap();
                    }
                    "/history" => {
                        assert_eq!(request.catalog, None);
                        assert_eq!(request.body, br#"{"cursor":123}"#);
                        channel.respond(Reply::Json(vec![b'x'; MAX_JSON])).unwrap();
                    }
                    "/input" => {
                        assert_eq!(request.body.len(), http::MAX_BODY);
                        channel.respond(Reply::Status(409)).unwrap();
                    }
                    _ => unreachable!(),
                }
            }
        });
        let send = |req| endpoint.forward(HOST, || EPOCH, &req, &RUNNING).unwrap();
        assert!(matches!(
            send(request("/list", "", "X-JTerm-Catalog: 4294967295\r\n")),
            Reply::Status(204)
        ));
        assert!(matches!(send(request("/history", r#"{"cursor":123}"#, "")),
                         Reply::Json(data) if data.len() == MAX_JSON));
        assert!(matches!(
            send(request("/input", &"x".repeat(http::MAX_BODY), "")),
            Reply::Status(409)
        ));
        receiver.join().unwrap();
    }

    #[test]
    fn a_relay_change_while_waiting_for_admission_retires_the_prior_write_epoch() {
        let (backend, listener) = peer();
        let (_, owner) = peer();
        let frontend = super::super::Frontend {
            owner,
            backend,
            epoch: std::sync::Mutex::new(EPOCH),
            interrupted: std::sync::Arc::new(AtomicBool::new(false)),
        };
        thread::scope(|scope| {
            let client =
                scope.spawn(|| frontend.forward(HOST, &request("/input", "{}", ""), &RUNNING));
            let (stream, _) = listener.accept().unwrap();
            // The input is queued on the local socket, but a prior request
            // has not yet finished. Lose the uplink before sending READY.
            frontend.interrupted.store(true, Ordering::Release);
            let (channel, epoch, input) = Channel::read_request(stream, HOST, &RUNNING).unwrap();
            assert_eq!(input.path, "/input");
            assert_eq!(epoch, EPOCH + 1);
            channel.respond(Reply::Status(409)).unwrap();
            assert!(matches!(client.join().unwrap(), Reply::Status(409)));
        });
    }

    #[test]
    fn invalid_or_cancelled_admission_transfers_no_request() {
        for cancel in [false, true] {
            let (endpoint, listener) = peer();
            let receiver = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                if !cancel {
                    stream.write_all(b"NOPE").unwrap();
                }
                let mut buf = [0; 1];
                assert_eq!(stream.read(&mut buf).unwrap(), 0);
            });
            assert!(
                endpoint
                    .forward(
                        HOST,
                        || panic!("invalid admission consumed a link change"),
                        &request("/input", "{}", ""),
                        &AtomicBool::new(cancel)
                    )
                    .is_err()
            );
            receiver.join().unwrap();
        }
    }

    #[test]
    fn server_rechecks_authority_and_never_replays_lost_input() {
        for host in [HOST, "other.example:8443"] {
            let (endpoint, listener) = peer();
            thread::scope(|scope| {
                scope.spawn(|| {
                    let (stream, _) = listener.accept().unwrap();
                    let read = Channel::read_request(stream, host, &RUNNING);
                    assert_eq!(read.is_ok(), host == HOST);
                    // Simulate a broken connection after processing the command.
                    drop(read);
                });
                assert!(
                    endpoint
                        .forward(HOST, || EPOCH, &request("/input", "{}", ""), &RUNNING)
                        .is_err()
                );
            });
            listener.set_nonblocking(true).unwrap();
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
    }

    #[test]
    fn status_and_lengths_are_bounded_on_both_sides() {
        for (code, size) in [(200u16, 0), (200, MAX_JSON + 1), (204, 1), (302, 0)] {
            let (mut tx, rx) = UnixStream::pair().unwrap();
            tx.write_all(&code.to_be_bytes()).unwrap();
            tx.write_all(&(size as u32).to_be_bytes()).unwrap();
            let mut reader = Channel::new(rx, &RUNNING, LOCAL_IO);
            assert!(matches!(reader.receive(), Err(e) if e.kind() == io::ErrorKind::InvalidData));
        }
        for reply in [
            Reply::Status(302),
            Reply::Json(Vec::new()),
            Reply::Json(vec![0; MAX_JSON + 1]),
        ] {
            let (tx, rx) = UnixStream::pair().unwrap();
            Channel::new(tx, &RUNNING, LOCAL_IO).respond(reply).unwrap();
            let mut reader = Channel::new(rx, &RUNNING, LOCAL_IO);
            assert!(matches!(reader.receive().unwrap(), Reply::Status(500)));
        }
    }
}
