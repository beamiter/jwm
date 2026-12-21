use super::*;
use crate::remote::key::generate_key_file;
use crate::remote::protocol::{client_handshake, relay_server_handshake, server_handshake};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::thread;

const RELAY_KEY: [u8; 32] = [19; 32];
const DESKTOP_KEY: [u8; 32] = [73; 32];

struct Relay {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<RemoteResult<()>>>,
}

impl Relay {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = shutdown.clone();
        let worker = thread::spawn(move || server::serve(listener, &RELAY_KEY, &stop));
        Self {
            addr,
            shutdown,
            worker: Some(worker),
        }
    }

    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect_timeout(&self.addr, Duration::from_secs(2)).unwrap();
        configure(&stream).unwrap();
        stream
    }

    fn target(&self, id: &str) -> RelayTarget {
        format!("{id}@{}", self.addr).parse().unwrap()
    }

    fn host(&self, id: &str) -> RemoteResult<Control> {
        let mut host = access(&self.target(id)).register(self.connect(), HOST)?;
        host.expect_status(WAITING)?;
        Ok(host)
    }

    fn viewer(&self, id: &str) -> RemoteResult<TcpStream> {
        access(&self.target(id)).join(self.connect())
    }

    fn pair(&self, id: &str) -> (TcpStream, TcpStream) {
        let mut host = self.host(id).unwrap();
        let viewer = self.viewer(id).unwrap();
        host.expect_status(PAIRED).unwrap();
        let host = host.into_stream().unwrap();
        for stream in [&host, &viewer] {
            assert_eq!(stream.read_timeout().unwrap(), None);
            assert_eq!(stream.write_timeout().unwrap(), None);
            configure(stream).unwrap();
        }
        (host, viewer)
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.worker.take().unwrap().join().unwrap().unwrap();
    }
}

fn access(target: &RelayTarget) -> Access<'_> {
    Access {
        target,
        key: Zeroizing::new(RELAY_KEY.to_vec()),
        host_registered: false,
    }
}

fn relay_key_file() -> tempfile::NamedTempFile {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    writeln!(file, "{}", crate::remote::key::printable_key(&RELAY_KEY)).unwrap();
    file
}

#[test]
fn check_config_validates_named_listeners_without_binding() {
    let key = relay_key_file();
    let endpoint = "localhost:48221";
    let conflict = [("0.0.0.0:48221".parse().unwrap(), "office".into())];
    let error = check_relay_config(endpoint, key.path(), &conflict, None).unwrap_err();
    assert!(error.to_string().contains("conflicts with the relay"));
    let ok = [("127.0.0.1:8443".parse().unwrap(), "office".into())];
    assert_eq!(
        check_relay_config(endpoint, key.path(), &ok, None).unwrap(),
        1
    );
}

#[test]
fn desktop_only_relay_explains_disabled_phone_routes_for_long_ids() {
    let relay = Relay::start();
    let key = relay_key_file();
    for length in [1, 47, 48] {
        let target = relay.target(&"p".repeat(length));
        let error = PhoneRelay::connect(target.clone(), key.path())
            .err()
            .expect("no phone listener is configured");
        assert!(
            error.to_string().contains("phone relay disabled"),
            "{error}"
        );
        assert_eq!(probe_status(&target, key.path()).unwrap(), HostStatus::Free);
    }
}

#[test]
fn presence_does_not_reserve_or_consume_a_room() {
    let relay = Relay::start();
    let id = "k".repeat(48);
    let target = relay.target(&id);
    let key = relay_key_file();
    let status = || probe_status(&target, key.path()).unwrap();

    // Keep an authenticated, non-reading client open. Other checks and a
    // real registration must still see the ID as unoccupied.
    let mut pending = access(&target).register(relay.connect(), STATUS).unwrap();
    pending.expect_status(OFFLINE).unwrap();
    assert_eq!(status(), HostStatus::Free);
    assert_eq!(probe(&target, key.path()).unwrap(), ProbeStatus::Free);
    let mut host = relay.host(&id).unwrap();
    assert_eq!(status(), HostStatus::Waiting);
    assert_eq!(probe(&target, key.path()).unwrap(), ProbeStatus::HostOnline);
    assert_eq!(
        probe_status(&relay.target("K"), key.path()).unwrap(),
        HostStatus::Free
    );
    let mut viewer = relay.viewer(&id).unwrap();
    host.expect_status(PAIRED).unwrap();
    assert_eq!(status(), HostStatus::Busy);
    assert_eq!(probe(&target, key.path()).unwrap(), ProbeStatus::HostOnline);
    let mut stream = host.into_stream().unwrap();
    configure(&stream).unwrap();
    viewer.write_all(b"unchanged").unwrap();
    let mut bytes = [0; 9];
    stream.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"unchanged");
}

#[test]
fn presence_falls_back_once_when_an_older_relay_closes_on_unknown_roles() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target: RelayTarget = format!("test@{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let (release, released) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        for reply in [WAITING, DUPLICATE] {
            drop(accept_role(&listener, b"Stest"));
            let mut legacy = accept_registration(&listener);
            legacy.send(MessageKind::HelloAck, reply).unwrap();
            assert_eq!(legacy.socket().read(&mut [0]).unwrap(), 0);
            if reply == WAITING {
                // Simulate the older server's delayed registration cleanup.
                thread::sleep(Duration::from_millis(80));
                release.send(()).unwrap();
            }
        }
        let mut bad = accept_role(&listener, b"Stest");
        bad.send(MessageKind::HelloAck, PAIRED).unwrap();
        // Even a truncated response must not trigger a new registration.
        let partial = accept_role(&listener, b"Stest");
        partial.socket().write_all(&[0x01]).unwrap();
    });
    let key = relay_key_file();
    let status = || probe_status(&target, key.path());
    assert_eq!(status().unwrap(), HostStatus::Free);
    released
        .try_recv()
        .expect("probe still held the desktop ID");
    assert_eq!(status().unwrap(), HostStatus::HostOnline);
    assert!(
        status()
            .unwrap_err()
            .to_string()
            .contains("invalid relay response")
    );
    let error = status().unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ProtocolError>(),
        Some(ProtocolError::Io(_))
    ));
    server.join().unwrap();
}

#[test]
fn routes_use_normal_addresses_but_never_contain_credentials_or_extra_components() {
    for (spec, expected) in [
        (
            "My-Desk_1.2@relay.example.org",
            "My-Desk_1.2@relay.example.org:48221",
        ),
        ("A@203.0.113.1:443", "A@203.0.113.1:443"),
        ("A@2001:db8::1", "A@[2001:db8::1]:48221"),
        ("A@[2001:db8::1]:123", "A@[2001:db8::1]:123"),
    ] {
        let target: RelayTarget = spec.parse().unwrap();
        assert_eq!(target.to_string(), expected);
        let endpoint = Endpoint::Relay {
            target,
            lan: None,
            key_file: "/private/file".into(),
        };
        assert_eq!(endpoint.history_target(), format!("relay:{expected}"));
        assert!(!endpoint.label().contains("private"));
    }
    for spec in [
        "alice",
        "@host",
        "id@",
        "id@host:0",
        "id@a@b",
        "-id@host",
        "id:pw@host",
        "id\n@host",
        "id@host/other",
        "id@host?key=value",
        "id@host#fragment",
        "id@-host",
        "id@https://host",
        &format!("{}@host", "a".repeat(49)),
    ] {
        assert!(spec.parse::<RelayTarget>().is_err(), "{spec:?}");
    }
}

#[test]
fn distinct_files_with_the_same_key_are_rejected_before_connection() {
    let dir = tempfile::tempdir().unwrap();
    let desktop = dir.path().join("desktop.key");
    let relay = dir.path().join("relay.key");
    generate_key_file(&desktop).unwrap();
    std::fs::copy(&desktop, &relay).unwrap();
    let endpoint = Endpoint::Relay {
        target: "x@localhost".parse().unwrap(),
        lan: None,
        key_file: relay,
    };
    let key = load_key_file(&desktop).unwrap();
    let err = endpoint.relay_access(&key).err().unwrap().to_string();
    assert!(err.contains("must be different"));
    assert!(!err.contains(std::fs::read_to_string(desktop).unwrap().trim()));
}

#[test]
fn relay_requires_its_own_handshake_before_accepting_a_role() {
    let relay = Relay::start();
    let route = relay.target("home");
    let mut wrong = access(&route);
    wrong.key = Zeroizing::new(DESKTOP_KEY.to_vec());
    let error = wrong.join(relay.connect()).unwrap_err();
    assert!(error.to_string().contains("relay authentication failed"));
    // An ordinary desktop handshake fails even when given the relay key.
    assert!(client_handshake(&mut relay.connect(), &RELAY_KEY, rand::random()).is_err());
    for bytes in [&b"H"[..], b"Hbad:id", b"Xhome", b"Hhome\0", &[b'H'; 80]] {
        let mut stream = relay.connect();
        let keys = relay_client_handshake(&mut stream, &RELAY_KEY).unwrap();
        let mut peer = Control::new(stream, keys.into_client()).unwrap();
        peer.send(MessageKind::Hello, bytes).unwrap();
        assert!(peer.reader.read_message().is_err());
    }
    assert!(
        relay
            .viewer("home")
            .unwrap_err()
            .to_string()
            .contains("no waiting host")
    );
    let _real = relay.host("home").unwrap();
}

#[test]
fn idle_handshakes_are_capped_per_source_and_cancelled_on_shutdown() {
    let relay = Relay::start();
    let mut pending = Vec::new();
    for _ in 0..4 {
        let mut socket = relay.connect();
        let mut prefix = [0; 5];
        socket.read_exact(&mut prefix).unwrap();
        assert_eq!(&prefix, b"JWMRT");
        pending.push(socket);
    }
    let mut excess = relay.connect();
    assert_eq!(excess.read(&mut [0; 1]).unwrap(), 0);
    let start = Instant::now();
    drop(relay);
    assert!(start.elapsed() < Duration::from_secs(2));
    drop(pending);
}

#[test]
fn dropped_waiting_hosts_release_their_id() {
    let relay = Relay::start();
    drop(relay.host("home").unwrap());
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match relay.host("home") {
            Ok(_) => break,
            Err(error) => {
                assert!(error.to_string().contains("already registered"));
                assert!(Instant::now() < deadline, "stale registration");
                thread::sleep(Duration::from_millis(40));
            }
        }
    }
}

#[test]
fn unique_case_sensitive_ids_cannot_be_stolen_or_cross_paired() {
    let relay = Relay::start();
    let mut first = relay.host("Home").unwrap();
    let mut second = relay.host("home").unwrap();
    let duplicate = access(&relay.target("Home"))
        .next_host_stream(&relay.shutdown, |_| {})
        .unwrap_err();
    assert!(duplicate.to_string().contains("already registered"));
    let mut viewer2 = relay.viewer("home").unwrap();
    let mut viewer1 = relay.viewer("Home").unwrap();
    assert!(
        relay
            .viewer("home")
            .unwrap_err()
            .to_string()
            .contains("already in a session")
    );
    first.expect_status(PAIRED).unwrap();
    second.expect_status(PAIRED).unwrap();
    let mut host1 = first.into_stream().unwrap();
    let mut host2 = second.into_stream().unwrap();
    for stream in [&host1, &host2, &viewer1, &viewer2] {
        configure(stream).unwrap();
    }
    viewer2.write_all(b"second").unwrap();
    viewer1.write_all(b"first!").unwrap();
    let mut data = [0; 6];
    host1.read_exact(&mut data).unwrap();
    assert_eq!(&data, b"first!");
    host2.read_exact(&mut data).unwrap();
    assert_eq!(&data, b"second");
    drop(viewer1);
    assert_eq!(host1.read(&mut data).unwrap(), 0);
    host2.write_all(b"alive!").unwrap();
    viewer2.read_exact(&mut data).unwrap();
    assert_eq!(&data, b"alive!");
}

#[test]
fn blocked_video_does_not_block_input_or_lose_the_last_chunk() {
    let relay = Relay::start();
    let (mut host, mut viewer) = relay.pair("slow");
    // Let the viewer stop reading long enough to fill TCP and relay buffers.
    host.set_write_timeout(Some(Duration::from_millis(150)))
        .unwrap();
    let chunk = [0x5a; 32 * 1024];
    let mut sent = 0;
    while sent < 32 * 1024 * 1024 {
        match host.write(&chunk) {
            Ok(0) => panic!("relay closed the stream"),
            Ok(count) => sent += count,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                break;
            }
            Err(error) => panic!("{error}"),
        }
    }
    assert!(sent > 0);
    viewer.write_all(b"input").unwrap();
    let mut input = [0; 5];
    host.read_exact(&mut input).unwrap();
    assert_eq!(&input, b"input");
    host.shutdown(std::net::Shutdown::Write).unwrap();
    let mut received = [0; 32 * 1024];
    while sent > 0 {
        let count = sent.min(received.len());
        viewer.read_exact(&mut received[..count]).unwrap();
        assert_eq!(&received[..count], &chunk[..count]);
        sent -= count;
    }
    assert_eq!(viewer.read(&mut received).unwrap(), 0);
}

#[test]
fn fresh_desktop_noise_and_large_records_survive_a_busy_bidirectional_relay() {
    let relay = Relay::start();
    let (mut host, mut viewer) = relay.pair("desktop");
    let server = thread::spawn(move || {
        let keys = server_handshake(&mut host, &DESKTOP_KEY, rand::random()).unwrap();
        let correlation_id = keys.correlation_id;
        let (rx, tx) = keys.into_server();
        let mut input = SessionReader::new(host.try_clone().unwrap(), rx);
        let mut video = SessionWriter::new(host, tx);
        video
            .write_message(MessageKind::Frame, &vec![7; 2 * 1024 * 1024 + 39])
            .unwrap();
        assert_eq!(
            input.read_message().unwrap(),
            (MessageKind::InputBatch, b"input".to_vec())
        );
        correlation_id
    });
    let keys = client_handshake(&mut viewer, &DESKTOP_KEY, rand::random()).unwrap();
    let correlation_id = keys.correlation_id;
    let (rx, tx) = keys.into_client();
    let mut frames = SessionReader::new(viewer.try_clone().unwrap(), rx);
    let mut commands = SessionWriter::new(viewer, tx);
    commands
        .write_message(MessageKind::InputBatch, b"input")
        .unwrap();
    let (kind, frame) = frames.read_message().unwrap();
    assert_eq!(kind, MessageKind::Frame);
    assert_eq!(frame, vec![7; 2 * 1024 * 1024 + 39]);
    assert_eq!(server.join().unwrap(), correlation_id);
}

fn accept_registration(listener: &TcpListener) -> Control {
    accept_role(listener, b"Htest")
}

fn accept_role(listener: &TcpListener, expected: &[u8]) -> Control {
    let mut fds = [PollFd::new(listener.as_fd(), PollFlags::POLLIN)];
    assert_eq!(poll(&mut fds, 6000u16).unwrap(), 1);
    let (mut socket, _) = listener.accept().unwrap();
    configure(&socket).unwrap();
    let keys = relay_server_handshake(&mut socket, &RELAY_KEY).unwrap();
    let mut control = Control::new(socket, keys.into_server()).unwrap();
    assert_eq!(
        control.reader.read_message().unwrap(),
        (MessageKind::Hello, expected.to_vec())
    );
    control
}

#[test]
fn a_registered_host_can_wait_out_a_stale_route_after_network_loss() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target: RelayTarget = format!("test@{}", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let server = thread::spawn(move || {
        // The network drops a successful registration. The relay has yet
        // to notice when this same host reconnects on a different socket.
        accept_registration(&listener)
            .send(MessageKind::HelloAck, WAITING)
            .unwrap();
        accept_registration(&listener)
            .send(MessageKind::HelloAck, DUPLICATE)
            .unwrap();
        let mut renewed = accept_registration(&listener);
        renewed.send(MessageKind::HelloAck, WAITING).unwrap();
        renewed.send(MessageKind::HelloAck, PAIRED).unwrap();
    });
    let shutdown = AtomicBool::new(false);
    assert!(
        access(&target)
            .next_host_stream(&shutdown, |_| {})
            .unwrap()
            .is_some()
    );
    server.join().unwrap();
}

#[test]
fn authenticated_keepalive_never_enters_the_desktop_byte_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let mut control = accept_registration(&listener);
        control.send(MessageKind::HelloAck, WAITING).unwrap();
        for _ in 0..3 {
            control.send(MessageKind::Heartbeat, &[]).unwrap();
            assert_eq!(
                control.reader.read_message().unwrap(),
                (MessageKind::Heartbeat, vec![])
            );
        }
        control.send(MessageKind::HelloAck, PAIRED).unwrap();
        control
            .into_stream()
            .unwrap()
            .write_all(b"desktop")
            .unwrap();
    });
    let route = format!("test@{addr}").parse().unwrap();
    let mut socket = access(&route)
        .wait(
            TcpStream::connect(addr).unwrap(),
            &AtomicBool::new(false),
            |event| {
                assert_eq!(event, ShareProgress::Waiting);
            },
        )
        .unwrap()
        .unwrap();
    configure(&socket).unwrap();
    let mut buf = [0; 7];
    socket.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"desktop");
    server.join().unwrap();
}
