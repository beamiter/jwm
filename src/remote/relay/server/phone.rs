//! An explicitly configured HTTPS ingress for one authenticated phone host.
//! Each host registration accepts one browser connection. Only that host
//! terminates TLS, verifies the PIN and grants desktop access.

use super::*;

// Leave room for replacement sockets while previous exchanges drain.
const MAX_SLOTS: usize = 8;
type SessionId = [u8; 16];

pub(super) struct Port {
    id: String,
    state: Mutex<State>,
}

struct State {
    address: SocketAddr,
    active: Weak<Session>,
}

struct Session {
    tag: SessionId,
    listener: TcpListener,
}

impl Port {
    pub(super) fn new(address: SocketAddr, id: &str) -> RemoteResult<Self> {
        if !valid_id(id) {
            return Err("invalid --phone-id, expected a relay routing ID".into());
        }
        Ok(Self {
            id: id.to_owned(),
            state: Mutex::new(State {
                address,
                active: Weak::new(),
            }),
        })
    }

    fn claim(&self, tag: SessionId) -> Result<Arc<Session>, &'static [u8]> {
        let mut state = self.state.lock().unwrap();
        if let Some(active) = state.active.upgrade() {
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
        let listener = TcpListener::bind(state.address).map_err(|_| BUSY)?;
        listener.set_nonblocking(true).map_err(|_| BUSY)?;
        // Retain the assigned port even across brief gaps when using :0.
        state.address = listener.local_addr().map_err(|_| BUSY)?;
        let session = Arc::new(Session { tag, listener });
        state.active = Arc::downgrade(&session);
        Ok(session)
    }
}

pub(super) fn ports(routes: &[(SocketAddr, String)]) -> RemoteResult<Vec<Port>> {
    let mut ports = Vec::new();
    for (index, (address, id)) in routes.iter().enumerate() {
        if routes[..index].iter().any(|(other, name)| {
            name == id
                || (address.port() != 0
                    && address.port() == other.port()
                    && (address.ip() == other.ip()
                        || address.ip().is_unspecified()
                        || other.ip().is_unspecified()))
        }) {
            return Err(
                "each --phone-id needs a unique ID and a dedicated --phone-listen address".into(),
            );
        }
        ports.push(Port::new(*address, id)?);
    }
    Ok(ports)
}

pub(super) fn register(
    ports: &[Port],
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
    let Some(port) = ports.iter().find(|p| p.id == id) else {
        return host.send(MessageKind::HelloAck, OFFLINE);
    };
    let session = match port.claim(*tag) {
        Ok(slot) => slot,
        Err(status) => return host.send(MessageKind::HelloAck, status),
    };
    let listener = &session.listener;
    let mut status = WAITING.to_vec();
    status.extend_from_slice(&listener.local_addr()?.port().to_be_bytes());
    host.send(MessageKind::HelloAck, &status)?;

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
        browser.set_nodelay(true)?;
        host.send(MessageKind::HelloAck, PAIRED)?;
        forward(host.into_stream()?, browser, shutdown)?;
        break;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let port = Port::new(listen, "mobile").unwrap();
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
    fn dedicated_phone_route_cannot_be_joined_by_a_desktop_or_another_host() {
        let id = "f".repeat(48);
        let port = Port::new("127.0.0.1:0".parse().unwrap(), &id).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| {
                serve_with_phone(listener, &KEY, &shutdown, std::slice::from_ref(&port)).unwrap()
            });
            let _stop = Stop(&shutdown);
            hello(addr, PHONE, [1; 16], "other")
                .expect_status(OFFLINE)
                .unwrap();
            assert!(port.state.lock().unwrap().active.upgrade().is_none());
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
