//! An explicitly configured HTTPS ingress for one authenticated phone host.
//! Each host registration accepts one browser connection. Only that host
//! terminates TLS, verifies the PIN and grants desktop access.

use super::*;
use std::sync::{Condvar, Mutex};

// Leave room for replacement sockets while previous exchanges drain.
const MAX_SLOTS: usize = 8;
const HANDOFF_LIMIT: Duration = Duration::from_millis(125);
type SessionId = [u8; 16];

mod routes;
pub(super) use routes::Routes;

#[derive(Clone)]
struct Port {
    id: String,
    configured: SocketAddr,
    address: SocketAddr,
    active: Weak<Session>,
}

struct Session {
    tag: SessionId,
    listener: TcpListener,
    replacement: Mutex<Replacement>,
    ready: Condvar,
}

#[derive(Default)]
struct Replacement {
    waiting: usize,
    confirmed: u8,
    handoff: bool,
}

impl Replacement {
    fn can_hold(&self) -> bool {
        self.confirmed == 2 && self.waiting == 0 && !self.handoff
    }
}

struct WaitingSlot<'a>(&'a Session);

impl Drop for WaitingSlot<'_> {
    fn drop(&mut self) {
        self.0.replacement.lock().unwrap().waiting -= 1;
    }
}

impl Session {
    fn waiting(&self) -> WaitingSlot<'_> {
        let mut state = self.replacement.lock().unwrap();
        state.waiting += 1;
        state.confirmed = (state.confirmed + 1).min(2);
        self.ready.notify_one();
        WaitingSlot(self)
    }

    fn hold_during_handoff(&self, shutdown: &AtomicBool) {
        let mut state = self.replacement.lock().unwrap();
        // A one-shot HTTPS doctor only confirms one slot and has no replacement.
        // Release its route normally, including when another doctor starts next.
        if !state.can_hold() || shutdown.load(Ordering::Acquire) {
            return;
        }
        // The one completed slot keeps the original listener alive only until
        // a same-session replacement can accept, or this tight bound expires.
        // The old slot never accepts a second browser and other slots retire.
        state.handoff = true;
        let (mut state, _) = self
            .ready
            .wait_timeout_while(state, HANDOFF_LIMIT, |s| {
                s.waiting == 0 && !shutdown.load(Ordering::Acquire)
            })
            .unwrap();
        state.handoff = false;
    }
}

impl Port {
    fn new(address: SocketAddr, id: &str) -> RemoteResult<Self> {
        if !valid_id(id) {
            return Err("invalid --phone-id, expected a relay routing ID".into());
        }
        Ok(Self {
            id: id.to_owned(),
            configured: address,
            address,
            active: Weak::new(),
        })
    }

    fn claim(&mut self, tag: SessionId) -> Result<Arc<Session>, &'static [u8]> {
        if let Some(active) = self.active.upgrade() {
            if active.tag != tag {
                return Err(DUPLICATE);
            }
            // Every worker holds exactly one strong reference, including
            // this tentative claim. All admissions pass through this lock.
            if Arc::strong_count(&active) > MAX_SLOTS {
                return Err(FULL);
            }
            return Ok(active);
        }

        // The last slot closes the listener and discards any queued sockets.
        // Never deliver a previous session's queued browser to a new host.
        let listener = TcpListener::bind(self.address).map_err(|_| BUSY)?;
        listener.set_nonblocking(true).map_err(|_| BUSY)?;
        // Retain the assigned port even across brief gaps when using :0.
        self.address = listener.local_addr().map_err(|_| BUSY)?;
        let session = Arc::new(Session {
            tag,
            listener,
            replacement: Mutex::default(),
            ready: Condvar::new(),
        });
        self.active = Arc::downgrade(&session);
        Ok(session)
    }
}

fn overlaps(left: SocketAddr, right: SocketAddr) -> bool {
    left.port() != 0
        && left.port() == right.port()
        && (left.ip().to_canonical() == right.ip().to_canonical()
            || left.ip().to_canonical().is_unspecified()
            || right.ip().to_canonical().is_unspecified())
}

fn ports(routes: &[(SocketAddr, String)]) -> RemoteResult<Vec<Port>> {
    let mut ports = Vec::new();
    for (index, (address, id)) in routes.iter().enumerate() {
        if routes[..index]
            .iter()
            .any(|(other, name)| name == id || overlaps(*address, *other))
        {
            return Err(
                "each --phone-id needs a unique ID and a dedicated --phone-listen address".into(),
            );
        }
        ports.push(Port::new(*address, id)?);
    }
    Ok(ports)
}

pub(super) fn register(
    routes: &Routes<'_>,
    mut host: Control,
    body: &[u8],
    shutdown: &AtomicBool,
) -> RemoteResult<()> {
    let (tag, id) = body
        .split_first_chunk::<16>()
        .ok_or_else(invalid_response)?;
    let id = std::str::from_utf8(id)?;
    if !valid_id(id) {
        return Err(invalid_response().into());
    }
    let session = match routes.claim(id, *tag) {
        Ok(slot) => slot,
        Err(status) => return host.send(MessageKind::HelloAck, status),
    };
    let listener = &session.listener;
    let mut status = WAITING.to_vec();
    status.extend_from_slice(&listener.local_addr()?.port().to_be_bytes());
    host.send(MessageKind::HelloAck, &status)?;
    let mut waiting = Some(session.waiting());

    let mut heartbeat = Instant::now();
    while !shutdown.load(Ordering::Acquire) {
        if heartbeat.elapsed() >= KEEPALIVE {
            ping(&mut host)?;
            heartbeat = Instant::now();
        }
        let mut fds = [
            PollFd::new(host.socket().as_fd(), PollFlags::POLLIN),
            PollFd::new(listener.as_fd(), PollFlags::POLLIN),
        ];
        match poll(&mut fds, POLL_MS) {
            Ok(0) | Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => return Err(io::Error::from(error).into()),
            Ok(_) => {}
        }
        // FIN or unsolicited host data cancels a registration, even if a
        // browser arrived simultaneously.
        if fds[0].revents() != Some(PollFlags::empty()) {
            break;
        }
        let (browser, _) = match listener.accept() {
            Ok(client) => client,
            // Another slot may have won a simultaneous accept.
            Err(error) if retry_io(&error) || error.kind() == io::ErrorKind::ConnectionAborted => {
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        drop(waiting.take());
        browser.set_nodelay(true)?;
        host.send(MessageKind::HelloAck, PAIRED)?;
        let forwarded = forward(host.into_stream()?, browser, shutdown);
        session.hold_during_handoff(shutdown);
        forwarded?;
        break;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_only_holds_a_drained_slot_pool() {
        let mut route = Port::new("127.0.0.1:0".parse().unwrap(), "phone").unwrap();
        let session = route.claim([1; 16]).unwrap();

        drop(session.waiting());
        assert!(!session.replacement.lock().unwrap().can_hold());

        let spare = session.waiting();
        let current = session.waiting();
        drop(current);
        assert!(!session.replacement.lock().unwrap().can_hold());
        drop(spare);
        let mut state = session.replacement.lock().unwrap();
        assert!(state.can_hold());
        state.handoff = true;
        assert!(!state.can_hold());
    }

    #[test]
    fn phone_machines_must_have_distinct_ids_and_listeners() {
        let home = ("0.0.0.0:8443".parse().unwrap(), "home".to_string());
        let office = ("0.0.0.0:8444".parse().unwrap(), "office".to_string());
        assert!(ports(&[home.clone(), office.clone()]).is_ok());
        assert!(ports(&[home.clone(), (office.0, home.1.clone())]).is_err());
        assert!(ports(&[home, ("127.0.0.1:8443".parse().unwrap(), office.1)]).is_err());
    }

    const KEY: [u8; 32] = [31; 32];

    #[test]
    fn only_one_session_can_hold_the_bounded_port_and_reuse_cannot_inherit_a_queue() {
        let listen = "127.0.0.1:0".parse().unwrap();
        assert!(Port::new(listen, "bad:id").is_err());
        let mut port = Port::new(listen, "mobile").unwrap();
        let mut slots: Vec<_> = (0..MAX_SLOTS)
            .map(|_| port.claim([1; 16]).unwrap())
            .collect();
        let address = slots[0].listener.local_addr().unwrap();
        assert_eq!(port.claim([1; 16]).err(), Some(FULL));
        assert_eq!(port.claim([2; 16]).err(), Some(DUPLICATE));
        slots.truncate(1);
        assert_eq!(
            port.claim([1; 16]).unwrap().listener.local_addr().unwrap(),
            address
        );
        assert_eq!(port.claim([2; 16]).err(), Some(DUPLICATE));
        let _waiting = TcpStream::connect(address).unwrap();
        drop(slots);
        let next = port.claim([2; 16]).unwrap();
        assert_eq!(next.listener.local_addr().unwrap(), address);
        assert_eq!(
            next.listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    // Use real authenticated relay records in both directions, independent
    // of the client CLI. A public browser only sees the post-pairing bytes.
    fn hello(addr: SocketAddr, role: u8, tag: SessionId, id: &str) -> Control {
        let mut data = vec![role];
        if role == PHONE {
            data.extend_from_slice(&tag);
        }
        data.extend_from_slice(id.as_bytes());
        Control::register(TcpStream::connect(addr).unwrap(), &KEY, &data).unwrap()
    }

    struct Stop<'a>(&'a AtomicBool);

    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[test]
    fn full_phone_pool_keeps_desktop_and_status_capacity() {
        let listen = "127.0.0.1:0".parse().unwrap();
        let fixed: Vec<_> = (0..=MAX_PHONE_SOCKETS / MAX_SLOTS)
            .map(|n| (listen, format!("phone-{n}")))
            .collect();
        let routes = Routes::new(None, &fixed, None).unwrap();
        let listener = TcpListener::bind(listen).unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| serve_with_phone(listener, &KEY, &shutdown, &routes).unwrap());
            let _stop = Stop(&shutdown);
            let mut pending = Vec::new();
            for n in 0..MAX_PHONE_SOCKETS {
                let mut slot = hello(addr, PHONE, [1; 16], &fixed[n / MAX_SLOTS].1);
                let (kind, response) = slot.reader.read_message().unwrap();
                assert_eq!(kind, MessageKind::HelloAck);
                assert!(response.starts_with(WAITING));
                pending.push(slot);
            }
            let extra = &fixed.last().unwrap().1;
            hello(addr, PHONE, [1; 16], extra)
                .expect_status(FULL)
                .unwrap();
            let mut host = hello(addr, HOST, [0; 16], "office");
            host.expect_status(WAITING).unwrap();
            hello(addr, STATUS, [0; 16], "office")
                .expect_status(WAITING)
                .unwrap();
            let mut viewer = hello(addr, VIEWER, [0; 16], "office");
            viewer.expect_status(PAIRED).unwrap();
            host.expect_status(PAIRED).unwrap();
            hello(addr, STATUS, [0; 16], "office")
                .expect_status(BUSY)
                .unwrap();
        });
    }

    #[test]
    fn https_check_uses_only_the_configured_phone_port_and_releases_it() {
        let listen = "127.0.0.1:0".parse().unwrap();
        let fixed = [(listen, "phone".into())];
        let routes = Routes::new(None, &fixed, None).unwrap();
        let listener = TcpListener::bind(listen).unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = AtomicBool::new(false);
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(file, "{}", crate::remote::key::printable_key(&KEY)).unwrap();
        thread::scope(|scope| {
            scope.spawn(|| serve_with_phone(listener, &KEY, &shutdown, &routes).unwrap());
            let _stop = Stop(&shutdown);
            let connect =
                |id| PhoneRelay::connect(format!("{id}@{addr}").parse().unwrap(), file.path());
            assert!(connect("missing").is_err());
            let probe = connect("phone").unwrap();
            let public = probe.port();
            assert_ne!(public, 0);
            assert!(connect("phone").is_err());
            hello(addr, STATUS, [0; 16], "phone")
                .expect_status(OFFLINE)
                .unwrap();
            probe.check_https("127.0.0.1", &shutdown).unwrap();
            let until = Instant::now() + Duration::from_secs(3);
            while routes.is_active("phone") {
                assert!(Instant::now() < until, "probe left its listener open");
                thread::sleep(Duration::from_millis(10));
            }
            let next = connect("phone").unwrap();
            assert_eq!(next.port(), public);
            assert!(
                next.check_https("127.0.0.1", &AtomicBool::new(true))
                    .unwrap_err()
                    .to_string()
                    .contains("cancelled")
            );
        });
    }

    #[test]
    fn dedicated_phone_route_cannot_be_joined_by_a_desktop_or_another_host() {
        let id = "f".repeat(48);
        let fixed = [("127.0.0.1:0".parse().unwrap(), id.clone())];
        let routes = Routes::new(None, &fixed, None).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| serve_with_phone(listener, &KEY, &shutdown, &routes).unwrap());
            let _stop = Stop(&shutdown);
            hello(addr, PHONE, [1; 16], "other")
                .expect_status(OFFLINE)
                .unwrap();
            assert!(!routes.is_active(&id));
            let mut host = hello(addr, PHONE, [1; 16], &id);
            let (kind, response) = host.reader.read_message().unwrap();
            assert_eq!(kind, MessageKind::HelloAck);
            let port_bytes = response.strip_prefix(WAITING).unwrap();
            let public = u16::from_be_bytes(port_bytes.try_into().unwrap());
            assert_ne!(public, 0);
            hello(addr, PHONE, [2; 16], &id)
                .expect_status(DUPLICATE)
                .unwrap();
            hello(addr, VIEWER, [0; 16], &id)
                .expect_status(OFFLINE)
                .unwrap();

            let mut browser = TcpStream::connect(("127.0.0.1", public)).unwrap();
            configure(&browser).unwrap();
            browser.write_all(b"client hello").unwrap();
            host.expect_status(PAIRED).unwrap();
            let mut host = host.into_stream().unwrap();
            configure(&host).unwrap();
            let mut data = [0; 12];
            host.read_exact(&mut data).unwrap();
            assert_eq!(&data, b"client hello");
            // A host typically closes after sending its JPEG. Exercise
            // more than one relay chunk with FIN immediately after data.
            const SIZE: usize = 512 * 1024 + 7;
            scope.spawn(move || {
                host.write_all(&vec![9; SIZE]).unwrap();
                host.shutdown(Shutdown::Write).unwrap();
            });
            let mut received = Vec::new();
            browser.read_to_end(&mut received).unwrap();
            assert_eq!(received.len(), SIZE);
            assert!(received.iter().all(|&b| b == 9));
        });
    }
}
