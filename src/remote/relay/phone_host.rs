//! A phone host opens outbound browser slots on one explicitly configured
//! relay. Registration is authenticated before a QR code or PIN is shown.
//! After PAIRED, the phone and host negotiate their own TLS connection.
use super::*;
use crate::remote::client::{CONNECT_TIMEOUT, connect_with_timeout};
use std::sync::{Mutex, mpsc};

mod check;

// New browser requests queue behind this one dial. Leave time to try
// another connection before the browser's five-second request deadline.
const REFILL_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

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

pub struct PhoneRelay {
    target: RelayTarget,
    key: Zeroizing<Vec<u8>>,
    registration: Vec<u8>,
    port: u16,
    first: Mutex<Option<Control>>,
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
        let (first, port) = register(&target, &key, &registration, CONNECT_TIMEOUT)?;
        Ok(Self {
            target,
            key,
            registration,
            port,
            first: Mutex::new(Some(first)),
            standby: Mutex::default(),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Wait for a single browser. Control never reads ahead into TLS bytes.
    pub fn accept(&self, shutdown: &AtomicBool) -> RemoteResult<Option<TcpStream>> {
        // Multiple machines behind one NAT share the relay's pending
        // handshake limit. Register one slot at a time per machine, then
        // let all registered slots wait for browsers concurrently.
        let mut first = self.first.lock().unwrap();
        let mut delays = [200, 400, 800].into_iter();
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
            match register(
                &self.target,
                &self.key,
                &self.registration,
                REFILL_CONNECT_TIMEOUT,
            ) {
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
        // and resets queued browsers. Give a replacement one poll interval
        // to register. A fully occupied pool must still make progress.
        if let Some(ready) = refill
            && !shutdown.load(Ordering::Acquire)
        {
            let _ = ready.recv_timeout(Duration::from_millis(POLL_MS.into()));
        }
        if shutdown.load(Ordering::Acquire) {
            return Ok(None);
        }
        Ok(stream)
    }
}

fn register(
    target: &RelayTarget,
    key: &[u8],
    request: &[u8],
    connect_timeout: Duration,
) -> RemoteResult<(Control, u16)> {
    let socket = connect_with_timeout(target.address(), connect_timeout)?;
    let mut control = Control::register(socket, key, request)?;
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
