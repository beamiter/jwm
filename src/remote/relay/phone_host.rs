//! A phone host opens outbound browser slots on one explicitly configured
//! relay. Registration is authenticated before a QR code or PIN is shown.
//! After PAIRED, the phone and host negotiate their own TLS connection.
use super::*;
use crate::remote::client::{CONNECT_TIMEOUT, connect_until_shutdown, connect_with_timeout};
use std::sync::{Mutex, mpsc};

mod check;

// New browser requests queue behind this one dial. Leave time to try
// another connection before the browser's five-second request deadline.
const REFILL_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
// A cellular round trip can exceed one poll interval. While another
// worker is registering a replacement, give it room for several trips
// without consuming the browser's five-second request deadline.
const REFILL_WAIT: Duration = Duration::from_millis(1500);
const REFILL_DELAYS_MS: [u64; 3] = [200, 400, 800];
// A fresh TLS request traverses the same relay as the outbound dial.
// Only a much faster new path justifies cutting short an old handshake.
const FRESH_REQUEST: Duration = Duration::from_millis(300);
const STALLED_HANDSHAKE: Duration = Duration::from_millis(1200);
// When the last slot is serving HTML, the browser may immediately need
// several more connections for CSS and JS. Allow one short refill window.
const PAGE_REFILL_WAIT: Duration = Duration::from_millis(350);

// Only authenticated registrations that have not yet paired count here.
// A one-shot signal lets the last pairing observe its replacement even if
// another browser consumes that replacement before the worker wakes up.
#[derive(Default)]
struct Standby {
    waiting: usize,
    refill: Option<mpsc::SyncSender<()>>,
}

impl Standby {
    fn registered(&mut self) {
        self.waiting += 1;
        if let Some(signal) = self.refill.take() {
            // The previous worker may already have reached its deadline.
            let _ = signal.send(());
        }
    }

    fn finish(&mut self, paired: bool) -> Option<mpsc::Receiver<()>> {
        self.waiting -= 1;
        if self.waiting > 0 || !paired {
            return None;
        }
        let (signal, ready) = mpsc::sync_channel(1);
        self.refill = Some(signal);
        Some(ready)
    }
}

fn wait_for_refill(
    ready: mpsc::Receiver<()>,
    shutdown: &AtomicBool,
    mut registering: impl FnMut() -> bool,
) {
    let deadline = Instant::now() + REFILL_WAIT;
    while !shutdown.load(Ordering::Acquire) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        let slice = remaining.min(Duration::from_millis(POLL_MS.into()));
        match ready.recv_timeout(slice) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
            // A fully occupied pool cannot refill until a browser finishes.
            Err(mpsc::RecvTimeoutError::Timeout) if !registering() => return,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn wait_for_page_slot(
    latency: Duration,
    shutdown: &AtomicBool,
    mut available: impl FnMut() -> bool,
) -> bool {
    if latency <= FRESH_REQUEST {
        let until = Instant::now() + PAGE_REFILL_WAIT;
        while !shutdown.load(Ordering::Acquire) && !available() {
            let Some(left) = until.checked_duration_since(Instant::now()) else {
                break;
            };
            std::thread::sleep(left.min(Duration::from_millis(15)));
        }
    }
    !shutdown.load(Ordering::Acquire)
}

enum Recovery {
    // All retries and registrations that have already authenticated.
    Disabled,
    EligibleAt(Instant),
    Interrupted,
}

struct Pending {
    socket: TcpStream,
    recovery: Recovery,
}

pub struct PhoneRelay {
    target: RelayTarget,
    key: Zeroizing<Vec<u8>>,
    registration: Vec<u8>,
    port: u16,
    first: Mutex<Option<Control>>,
    // At most one replacement is registering under the first-slot lock.
    // Do not take that lock to wake a stalled handshake during shutdown.
    pending: Mutex<Option<Pending>>,
    standby: Mutex<Standby>,
}

impl PhoneRelay {
    /// Reserve one slot synchronously. Each subsequent browser connection
    /// must join the same registration and use the same public HTTPS port.
    pub fn connect(target: RelayTarget, key_file: &Path) -> RemoteResult<Self> {
        let key = load_relay_key(key_file)?;
        let mut registration = vec![PHONE];
        // Group this process's slots, even if another authorized host later
        // requests the same name. The tag is independent of browser credentials.
        registration.extend_from_slice(&rand::random::<[u8; 16]>());
        registration.extend_from_slice(target.id().as_bytes());
        let socket = connect_with_timeout(target.address(), CONNECT_TIMEOUT)?;
        let (first, port) = register(socket, &key, &registration, || {})?;
        Ok(Self {
            target,
            key,
            registration,
            port,
            first: Mutex::new(Some(first)),
            pending: Mutex::default(),
            standby: Mutex::default(),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Call after setting the shutdown flag. A stalled registration can
    /// otherwise delay a lock-screen handoff until the handshake times out.
    /// Already registered slots and browser streams are never retained here.
    pub fn cancel_pending_registration(&self) {
        let pending = self.pending.lock().unwrap().take();
        if let Some(attempt) = pending {
            let _ = attempt.socket.shutdown(std::net::Shutdown::Both);
        }
    }

    /// A new connection delivered a terminal page request, including TLS,
    /// in this time. After a network change the previous serial dial may
    /// still be waiting for TCP retransmission. If only two spare slots
    /// remain, let the existing retry budget replace that dial once.
    pub fn observe_page_request(&self, latency: Duration) {
        if latency > FRESH_REQUEST {
            return;
        }
        let mut pending = self.pending.lock().unwrap();
        if let Some(attempt) = pending.as_mut()
            && let Recovery::EligibleAt(at) = attempt.recovery
            && Instant::now() >= at
            && self.standby.lock().unwrap().waiting <= 2
        {
            attempt.recovery = match attempt.socket.shutdown(std::net::Shutdown::Both) {
                Ok(()) => Recovery::Interrupted,
                Err(_) => Recovery::Disabled,
            };
        }
    }

    /// Only for a fresh terminal document with a worker free to register.
    /// A timeout still serves the page. A stop cancels the response.
    pub fn wait_for_page_refill(&self, latency: Duration, shutdown: &AtomicBool) -> bool {
        wait_for_page_slot(latency, shutdown, || {
            self.standby.lock().unwrap().waiting > 0
        })
    }

    fn refill(&self, shutdown: &AtomicBool, first_try: bool) -> RemoteResult<(Control, u16)> {
        let socket =
            connect_until_shutdown(self.target.address(), REFILL_CONNECT_TIMEOUT, shutdown)?;
        {
            let mut pending = self.pending.lock().unwrap();
            // Either shutdown already ran, or it will see this socket.
            if shutdown.load(Ordering::Acquire) {
                return Err(io::Error::from(io::ErrorKind::ConnectionAborted).into());
            }
            *pending = Some(Pending {
                socket: socket.try_clone()?,
                recovery: if first_try {
                    Recovery::EligibleAt(Instant::now() + STALLED_HANDSHAKE)
                } else {
                    Recovery::Disabled
                },
            });
        }
        let result = register(socket, &self.key, &self.registration, || {
            if let Some(attempt) = self.pending.lock().unwrap().as_mut()
                && matches!(attempt.recovery, Recovery::EligibleAt(_))
            {
                attempt.recovery = Recovery::Disabled;
            }
        });
        let pending = self.pending.lock().unwrap().take();
        // An EOF caused by our own shutdown does not suggest a bad key.
        // Preserve the actual error for any denial or protocol failure.
        if pending.is_some_and(|attempt| matches!(attempt.recovery, Recovery::Interrupted))
            && let Err(error) = &result
            && let Some(kind) = relay_io_kind(error.as_ref())
            && transient_io(Some(kind))
        {
            return Err(io::Error::new(
                kind,
                "replacing a stalled handshake after the connection recovered",
            )
            .into());
        }
        result
    }

    /// Wait for a single browser. Control never reads ahead into TLS bytes.
    pub fn accept(&self, shutdown: &AtomicBool) -> RemoteResult<Option<TcpStream>> {
        // Multiple machines behind one NAT share the relay's pending
        // handshake limit. Register one slot at a time per machine, then
        // let all registered slots wait for browsers concurrently.
        let mut first = self.first.lock().unwrap();
        let mut delays = REFILL_DELAYS_MS.into_iter();
        let slot = loop {
            if shutdown.load(Ordering::Acquire) {
                return Ok(None);
            }
            if let Some(slot) = first.take() {
                break slot;
            }
            // A failed extra dial does not imply the established streams
            // are dead. Retry only this registration, never a rejected
            // route or a lost pairing.
            match self.refill(shutdown, delays.len() == REFILL_DELAYS_MS.len()) {
                _ if shutdown.load(Ordering::Acquire) => return Ok(None),
                Ok((slot, port)) if port == self.port => break slot,
                Ok(_) => return Err("relay phone port changed, restart phone sharing".into()),
                Err(error) if transient_io(relay_io_kind(error.as_ref())) => {
                    let Some(delay) = delays.next() else {
                        return Err(error);
                    };
                    eprintln!(
                        "jwm-remote: phone relay slot unavailable ({error}), retrying in {delay}ms"
                    );
                    wait_for_retry(Duration::from_millis(delay), shutdown);
                }
                Err(error) => return Err(error),
            }
        };
        self.standby.lock().unwrap().registered();
        drop(first);
        let result = slot.wait_for_pairing(shutdown);
        let refill = self
            .standby
            .lock()
            .unwrap()
            .finish(matches!(result, Ok(Some(_))));
        let stream = result?;
        // A short HTTPS exchange can finish before the next serial dial
        // succeeds. Closing the last slot also closes the relay's listener
        // and resets queued browsers. Only extend the initial grace period
        // while another worker holds the serial registration lock. Never
        // wait on the lock itself or retry the browser's operation.
        if let Some(ready) = refill {
            wait_for_refill(ready, shutdown, || {
                matches!(
                    self.first.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                )
            });
        }
        if shutdown.load(Ordering::Acquire) {
            return Ok(None);
        }
        Ok(stream)
    }
}

fn register(
    socket: TcpStream,
    key: &[u8],
    request: &[u8],
    before_registration: impl FnOnce(),
) -> RemoteResult<(Control, u16)> {
    let mut control = Control::register_with(socket, key, request, before_registration)?;
    let _deadline = TcpStreamDeadline::arm(control.socket(), SETUP_TIMEOUT)?;
    let (kind, body) = control.reader.read_message().map_err(|error| {
        let kind = relay_io_kind(&error).unwrap_or(io::ErrorKind::InvalidData);
        io::Error::new(kind, format!(
            "phone registration failed, check the relay version and configured phone routes: {error}"
        ))
    })?;
    let port = phone_port(kind, &body)?;
    Ok((control, port))
}

fn phone_port(kind: MessageKind, reply: &[u8]) -> RemoteResult<u16> {
    if kind != MessageKind::HelloAck {
        return Err(invalid_response().into());
    }
    match reply {
        OFFLINE => Err("phone relay disabled or --phone-id does not match. Check the ID in the server's [phones] settings or relay command.".into()),
        DUPLICATE => Err("another desktop is already using this phone relay. Stop sharing on this ID before testing or reusing it.".into()),
        BUSY => {
            Err("cannot bind relay browser port. Check the phone route address, port permissions and other services on that port.".into())
        }
        FULL => Err("phone relay is at capacity".into()),
        _ => reply
            .strip_prefix(WAITING)
            .and_then(|bytes| <[u8; 2]>::try_from(bytes).ok())
            .map(u16::from_be_bytes)
            .filter(|port| *port != 0)
            .ok_or_else(|| invalid_response().into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::protocol::relay_server_handshake;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn test_relay(listener: &TcpListener) -> PhoneRelay {
        PhoneRelay {
            target: format!("office@{}", listener.local_addr().unwrap())
                .parse()
                .unwrap(),
            key: Zeroizing::new(vec![19; 32]),
            registration: [PHONE]
                .into_iter()
                .chain([1; 16])
                .chain(*b"office")
                .collect(),
            port: 443,
            first: Mutex::default(),
            pending: Mutex::default(),
            standby: Mutex::default(),
        }
    }

    fn read_registration(relay: &PhoneRelay, mut stream: TcpStream) -> Control {
        configure(&stream).unwrap();
        let keys = relay_server_handshake(&mut stream, &relay.key).unwrap();
        let mut peer = Control::new(stream, keys.into_server()).unwrap();
        let (kind, body) = peer.reader.read_message().unwrap();
        assert_eq!(kind, MessageKind::Hello);
        assert_eq!(body, relay.registration);
        peer
    }

    fn accept_refill(listener: &TcpListener, relay: &PhoneRelay) -> TcpStream {
        let mut fds = [PollFd::new(listener.as_fd(), PollFlags::POLLIN)];
        assert_eq!(poll(&mut fds, 3000u16).unwrap(), 1);
        let stream = listener.accept().unwrap().0;
        let start = Instant::now();
        while relay.pending.lock().unwrap().is_none() {
            assert!(start.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(1));
        }
        stream
    }

    fn can_restart(relay: &PhoneRelay) -> bool {
        let pending = relay.pending.lock().unwrap();
        matches!(pending.as_ref().unwrap().recovery, Recovery::EligibleAt(_))
    }

    #[test]
    fn a_fresh_request_can_interrupt_only_the_initial_stalled_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let relay = test_relay(&listener);
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let slot = scope.spawn(|| relay.accept(&stop).unwrap().unwrap());
            let _stalled = accept_refill(&listener, &relay);
            assert!(can_restart(&relay));
            // A fast page cannot interrupt a new dial. Advance just the
            // pending socket's deadline rather than sleeping in this test.
            relay.observe_page_request(Duration::ZERO);
            assert!(can_restart(&relay));
            {
                let mut pending = relay.pending.lock().unwrap();
                pending.as_mut().unwrap().recovery = Recovery::EligibleAt(Instant::now());
            }
            relay.observe_page_request(FRESH_REQUEST + Duration::from_millis(1));
            assert!(can_restart(&relay));
            relay.standby.lock().unwrap().waiting = 3;
            relay.observe_page_request(Duration::ZERO);
            assert!(can_restart(&relay));
            relay.standby.lock().unwrap().waiting = 2;
            relay.observe_page_request(FRESH_REQUEST);

            // The serial retry must be able to finish even if the mobile
            // browser opens more connections before authentication completes.
            let retry = accept_refill(&listener, &relay);
            assert!(!can_restart(&relay));
            relay.observe_page_request(Duration::ZERO);
            let mut peer = read_registration(&relay, retry);
            peer.send(MessageKind::HelloAck, b"waiting\x01\xbb")
                .unwrap();
            peer.send(MessageKind::HelloAck, PAIRED).unwrap();
            let mut browser = peer.into_stream().unwrap();
            let mut paired = slot.join().unwrap();
            configure(&paired).unwrap();
            browser.write_all(b"hello").unwrap();
            let mut data = [0; 5];
            paired.read_exact(&mut data).unwrap();
            assert_eq!(&data, b"hello");
        });
    }

    #[test]
    fn shutdown_wakes_a_stalled_refill_without_closing_a_paired_browser() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let relay = test_relay(&listener);
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let first = scope.spawn(|| relay.accept(&stop).unwrap().unwrap());
            let mut peer = read_registration(&relay, accept_refill(&listener, &relay));
            // The relay already received a role. Never cancel it for a fast
            // page even while WAITING is still in flight.
            assert!(!can_restart(&relay));
            relay.observe_page_request(Duration::ZERO);
            peer.send(MessageKind::HelloAck, b"waiting\x01\xbb")
                .unwrap();
            peer.send(MessageKind::HelloAck, PAIRED).unwrap();
            let mut browser = peer.into_stream().unwrap();
            let mut paired = first.join().unwrap();
            assert!(relay.pending.lock().unwrap().is_none());
            configure(&paired).unwrap();
            for wait_for_port in [false, true] {
                stop.store(false, Ordering::Release);
                let stalled = scope.spawn(|| relay.accept(&stop).unwrap());
                let stream = accept_refill(&listener, &relay);
                let _peer = if wait_for_port {
                    Some(read_registration(&relay, stream))
                } else {
                    None
                };
                let started = Instant::now();
                stop.store(true, Ordering::Release);
                relay.cancel_pending_registration();
                assert!(stalled.join().unwrap().is_none());
                assert!(started.elapsed() < Duration::from_secs(2));
                assert!(relay.pending.lock().unwrap().is_none());
                relay.cancel_pending_registration();
                browser.write_all(b"hello").unwrap();
                let mut data = [0; 5];
                paired.read_exact(&mut data).unwrap();
                assert_eq!(&data, b"hello");
            }
        });
    }

    #[test]
    fn only_a_fast_page_without_a_spare_can_wait() {
        let stop = AtomicBool::new(false);
        assert!(wait_for_page_slot(
            FRESH_REQUEST + Duration::from_millis(1),
            &stop,
            || { panic!("a slow path should proceed immediately") }
        ));
        let mut probes = 0;
        assert!(wait_for_page_slot(FRESH_REQUEST, &stop, || {
            probes += 1;
            true
        }));
        assert_eq!(probes, 1);
        let start = Instant::now();
        assert!(wait_for_page_slot(Duration::ZERO, &stop, || false));
        assert!(start.elapsed() >= PAGE_REFILL_WAIT);
    }

    #[test]
    fn stopping_during_page_refill_cancels_the_document() {
        let stop = AtomicBool::new(false);
        assert!(!wait_for_page_slot(Duration::ZERO, &stop, || {
            assert!(!stop.swap(true, Ordering::AcqRel));
            false
        }));
        assert!(!wait_for_page_slot(Duration::ZERO, &stop, || panic!(
            "stopped"
        )));
    }

    #[test]
    fn a_slow_registration_can_complete_after_the_first_poll() {
        let (signal, ready) = mpsc::sync_channel(1);
        let mut polls = 0;
        wait_for_refill(ready, &AtomicBool::new(false), || {
            polls += 1;
            signal.try_send(()).unwrap();
            true
        });
        assert_eq!(polls, 1);
    }

    #[test]
    fn a_full_pool_stops_after_one_poll_and_shutdown_does_not_wait() {
        let (_signal, ready) = mpsc::sync_channel(1);
        let mut polls = 0;
        wait_for_refill(ready, &AtomicBool::new(false), || {
            polls += 1;
            false
        });
        assert_eq!(polls, 1);
        let (_signal, ready) = mpsc::sync_channel(1);
        wait_for_refill(ready, &AtomicBool::new(true), || panic!("stopped"));
        let (signal, ready) = mpsc::sync_channel(1);
        drop(signal);
        wait_for_refill(ready, &AtomicBool::new(false), || panic!("disconnected"));
    }

    #[test]
    fn only_the_last_pair_waits_and_a_fast_refill_cannot_lose_its_signal() {
        let mut standby = Standby::default();
        standby.registered();
        standby.registered();
        assert!(standby.finish(true).is_none());
        let last = standby.finish(true).unwrap();
        assert_eq!(last.try_recv(), Err(mpsc::TryRecvError::Empty));
        standby.registered();
        let next = standby.finish(true).unwrap();
        assert_eq!(last.try_recv(), Ok(()));
        assert_eq!(next.try_recv(), Err(mpsc::TryRecvError::Empty));
        drop(next); // A timeout must not prevent the next registration.
        standby.registered();
        assert!(standby.finish(false).is_none());
        assert_eq!(standby.waiting, 0);
    }

    #[test]
    fn only_an_explicit_phone_port_can_authorize_the_browser_address() {
        for malformed in [
            WAITING,
            PAIRED,
            OFFLINE,
            BUSY,
            FULL,
            DUPLICATE,
            b"waiting\0\0",
            b"waiting\0\x01x",
        ] {
            assert!(phone_port(MessageKind::HelloAck, malformed).is_err());
        }
        let reply = b"waiting\x01\xbb";
        assert!(phone_port(MessageKind::Heartbeat, reply).is_err());
        assert_eq!(phone_port(MessageKind::HelloAck, reply).unwrap(), 443);
    }
}
