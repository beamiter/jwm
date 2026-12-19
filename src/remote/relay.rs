//! A private rendezvous for desktops behind NAT. Both endpoints dial out.
//!
//! The relay's own Noise session carries only a role, a routing ID, status
//! and idle heartbeats. After the last authenticated "paired" record, both
//! endpoints switch to the *ordinary* desktop handshake on the same socket.
//! No buffered reader may read ahead across that boundary.

use super::RemoteResult;
use super::deadline::TcpStreamDeadline;
use super::key::load_key_file;
use super::protocol::{
    MAC_LEN, MessageKind, ProtocolError, SessionReader, SessionWriter, relay_client_handshake,
};
use super::usability::normalize_address;
use nix::poll::{PollFd, PollFlags, poll};
use std::fmt;
use std::io;
use std::net::TcpStream;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

mod phone_host;
mod server;
pub use phone_host::PhoneRelay;
pub use server::{run_relay, run_relay_with_phone, run_relay_with_phones};

const SETUP_TIMEOUT: Duration = Duration::from_secs(8);
// After pairing, the desktop handshake through HelloAck takes about 3.5
// end-to-end RTTs. A 1.5s RTT already exceeds the direct session's 5s budget.
// Both desktops still enforce one absolute deadline for this phase.
pub(super) const DESKTOP_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const KEEPALIVE: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_MS: u16 = 200;
const HOST: u8 = b'H';
const VIEWER: u8 = b'V';
const PHONE: u8 = b'P';
const WAITING: &[u8] = b"waiting";
const PAIRED: &[u8] = b"paired";
const OFFLINE: &[u8] = b"offline";
const BUSY: &[u8] = b"busy";
const FULL: &[u8] = b"full";
const DUPLICATE: &[u8] = b"duplicate";

/// Case-sensitive routing label and the relay's normalized TCP endpoint.
/// The ID is visible to the relay and is never a credential.
#[derive(Clone, Debug, Eq, Hash, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String")]
pub struct RelayTarget(String);

fn valid_id(id: &str) -> bool {
    (1..=48).contains(&id.len())
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
}

impl FromStr for RelayTarget {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (id, host) = value
            .split_once('@')
            .ok_or("use ID@HOST[:PORT] for --relay")?;
        if !valid_id(id) {
            return Err("relay ID must be 1..48 ASCII letters, digits, '.', '-' or '_', starting with a letter or digit".into());
        }
        let address = normalize_address(host)?;
        if host.contains(['@', '?', '#', '&', '=']) || host.starts_with('-') || address.len() > 260
        {
            return Err("invalid relay address; use ID@HOST[:PORT]".into());
        }
        let address = super::usability::canonical_address(&address);
        Ok(Self(format!("{id}@{address}")))
    }
}

impl TryFrom<String> for RelayTarget {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl fmt::Display for RelayTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl RelayTarget {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn parts(&self) -> (&str, &str) {
        self.0.split_once('@').expect("validated relay target")
    }

    pub fn address(&self) -> &str {
        self.parts().1
    }

    pub fn id(&self) -> &str {
        self.parts().0
    }
}

/// A direct TCP endpoint or one explicit relay route. There is no fallback
/// between these modes, including during codec retries and reconnects.
#[derive(Clone, Debug)]
pub enum Endpoint {
    Direct(String),
    Relay {
        target: RelayTarget,
        key_file: PathBuf,
    },
}

impl From<&str> for Endpoint {
    fn from(value: &str) -> Self {
        Self::Direct(value.into())
    }
}

impl From<String> for Endpoint {
    fn from(value: String) -> Self {
        Self::Direct(value)
    }
}

impl Endpoint {
    pub(super) fn tcp_address(&self) -> &str {
        match self {
            Self::Direct(address) => address,
            Self::Relay { target, .. } => target.address(),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Direct(address) => address.clone(),
            Self::Relay { target, .. } => format!("{} via {}", target.id(), target.address()),
        }
    }

    pub fn history_target(&self) -> String {
        match self {
            Self::Direct(address) => format!("lan:{address}"),
            Self::Relay { target, .. } => format!("relay:{target}"),
        }
    }

    pub(super) fn relay_access(&self, desktop_key: &[u8]) -> RemoteResult<Option<Access<'_>>> {
        let Self::Relay { target, key_file } = self else {
            return Ok(None);
        };
        let key = load_relay_key(key_file)?;
        if key.as_slice() == desktop_key {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "relay and desktop keys must be different; generate a separate --relay-key-file",
            )
            .into());
        }
        Ok(Some(Access {
            target,
            key,
            host_registered: false,
        }))
    }
}

fn load_relay_key(path: &Path) -> RemoteResult<Zeroizing<Vec<u8>>> {
    load_key_file(path).map(Zeroizing::new).map_err(|error| {
        let kind = error
            .downcast_ref::<io::Error>()
            .map_or(io::ErrorKind::Other, io::Error::kind);
        io::Error::new(kind, format!("cannot load --relay-key-file: {error}")).into()
    })
}

pub(super) struct Access<'a> {
    target: &'a RelayTarget,
    key: Zeroizing<Vec<u8>>,
    // Only a host which held this ID may wait for a stale registration.
    host_registered: bool,
}

impl Access<'_> {
    /// Renew a lost registration without changing destinations or permissions.
    /// Bad credentials and invalid protocol messages are terminal.
    pub(super) fn next_host_stream(
        &mut self,
        shutdown: &AtomicBool,
    ) -> RemoteResult<Option<TcpStream>> {
        let mut backoff = Duration::from_secs(1);
        let mut conflict_since = None;
        while !shutdown.load(Ordering::Acquire) {
            let connection = super::client::connect_with_timeout(
                self.target.address(),
                super::client::CONNECT_TIMEOUT,
            );
            let connect_failed = connection.is_err();
            let error = match connection.and_then(|stream| self.wait(stream, shutdown)) {
                Ok(stream) => return Ok(stream),
                Err(_) if shutdown.load(Ordering::Acquire) => return Ok(None),
                Err(error) => error,
            };
            let kind = error
                .downcast_ref::<io::Error>()
                .map(io::Error::kind)
                .or_else(|| match error.downcast_ref::<ProtocolError>() {
                    Some(ProtocolError::Io(error)) => Some(error.kind()),
                    _ => None,
                });
            // After a route change the old socket may still look alive at
            // the relay. Let its heartbeat or idle deadline expire without
            // ever evicting an existing host. New hosts fail immediately.
            let stale =
                self.host_registered && !connect_failed && kind == Some(io::ErrorKind::AddrInUse);
            if stale {
                if conflict_since.get_or_insert_with(Instant::now).elapsed() >= IDLE_TIMEOUT {
                    return Err(error);
                }
                backoff = backoff.min(Duration::from_secs(4));
            } else {
                conflict_since = None;
            }
            // The shared connector reports lookup failures as InvalidData.
            // Retry DNS for known routes, never malformed protocol replies.
            let lookup =
                self.host_registered && connect_failed && kind == Some(io::ErrorKind::InvalidData);
            if !stale
                && !lookup
                && !matches!(
                    kind,
                    Some(
                        io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::UnexpectedEof
                            | io::ErrorKind::BrokenPipe
                            | io::ErrorKind::NotConnected
                            | io::ErrorKind::NetworkUnreachable
                            | io::ErrorKind::HostUnreachable
                    )
                )
            {
                return Err(error);
            }
            let delay = backoff.as_secs();
            if stale {
                eprintln!(
                    "jwm-remote: previous relay registration may still be active; retrying in {delay}s"
                );
            } else {
                eprintln!("jwm-remote: relay unavailable ({error}); retrying in {delay}s");
            }
            let until = Instant::now() + backoff;
            while Instant::now() < until && !shutdown.load(Ordering::Acquire) {
                std::thread::sleep(
                    (until - Instant::now()).min(Duration::from_millis(POLL_MS.into())),
                );
            }
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
        Ok(None)
    }

    pub(super) fn join(&self, stream: TcpStream) -> RemoteResult<TcpStream> {
        let mut control = self.register(stream, VIEWER)?;
        // A viewer is never queued for a future, possibly different host.
        control.expect_status(PAIRED)?;
        control.into_stream()
    }

    fn wait(
        &mut self,
        stream: TcpStream,
        shutdown: &AtomicBool,
    ) -> RemoteResult<Option<TcpStream>> {
        let mut control = self.register(stream, HOST)?;
        control.expect_status(WAITING)?;
        self.host_registered = true;
        eprintln!(
            "jwm-remote: registered at relay {}; waiting for a viewer",
            self.target
        );
        control.wait_for_pairing(shutdown)
    }

    fn register(&self, stream: TcpStream, role: u8) -> RemoteResult<Control> {
        let mut request = vec![role];
        request.extend_from_slice(self.target.id().as_bytes());
        Control::register(stream, &self.key, &request)
    }
}

/// What a relay reports for one routing ID after an authenticated check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProbeStatus {
    /// Credentials work and no host currently holds the ID.
    Free,
    /// Credentials work and a host holds the ID (waiting or in a session).
    HostOnline,
}

/// Authenticate to the relay and check whether a host holds `target`'s ID.
///
/// The check briefly registers as a host and closes the socket at once, so
/// the relay vacates the ID immediately. It never pairs with a viewer and
/// never opens a desktop session.
pub fn probe(target: &RelayTarget, key_file: &Path) -> RemoteResult<ProbeStatus> {
    let access = Access {
        target,
        key: load_relay_key(key_file)?,
        host_registered: false,
    };
    let stream =
        super::client::connect_with_timeout(target.address(), super::client::CONNECT_TIMEOUT)?;
    let mut control = access.register(stream, HOST)?;
    let status = match control.expect_status(WAITING) {
        Ok(()) => ProbeStatus::Free,
        Err(error)
            if error.downcast_ref::<io::Error>().map(io::Error::kind)
                == Some(io::ErrorKind::AddrInUse) =>
        {
            ProbeStatus::HostOnline
        }
        Err(error) => return Err(error),
    };
    let _ = control.socket().shutdown(std::net::Shutdown::Both);
    Ok(status)
}

fn readable(socket: &TcpStream, timeout: u16) -> io::Result<bool> {
    let mut fds = [PollFd::new(socket.as_fd(), PollFlags::POLLIN)];
    match poll(&mut fds, timeout) {
        Ok(count) => Ok(count > 0),
        Err(nix::errno::Errno::EINTR) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn configure(stream: &TcpStream) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(SETUP_TIMEOUT))?;
    stream.set_write_timeout(Some(SETUP_TIMEOUT))
}

fn invalid_response() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid relay response")
}

struct Control {
    reader: SessionReader<TcpStream>,
    writer: SessionWriter<TcpStream>,
}

impl Control {
    fn register(mut stream: TcpStream, key: &[u8], request: &[u8]) -> RemoteResult<Self> {
        configure(&stream)?;
        let _deadline = TcpStreamDeadline::arm(&stream, SETUP_TIMEOUT)?;
        let keys = relay_client_handshake(&mut stream, key).map_err(|error| {
            let kind = match error {
                ProtocolError::Io(ref io) => io.kind(),
                _ => io::ErrorKind::PermissionDenied,
            };
            io::Error::new(kind, format!("relay authentication failed; check the relay address and --relay-key-file: {error}"))
        })?;
        let mut control = Self::new(stream, keys.into_client())?;
        control.send(MessageKind::Hello, request)?;
        Ok(control)
    }

    fn wait_for_pairing(mut self, shutdown: &AtomicBool) -> RemoteResult<Option<TcpStream>> {
        let mut last_message = Instant::now();
        while !shutdown.load(Ordering::Acquire) {
            if !readable(self.socket(), POLL_MS)? {
                if last_message.elapsed() > KEEPALIVE + SETUP_TIMEOUT {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "relay heartbeat timed out",
                    )
                    .into());
                }
                continue;
            }
            let _deadline = TcpStreamDeadline::arm(self.socket(), SETUP_TIMEOUT)?;
            let (kind, body) = self.reader.read_message()?;
            match (kind, body.as_slice()) {
                (MessageKind::Heartbeat, []) => self.send(MessageKind::Heartbeat, &[])?,
                (MessageKind::HelloAck, PAIRED) => return self.into_stream().map(Some),
                _ => return Err(invalid_response().into()),
            }
            last_message = Instant::now();
        }
        Ok(None)
    }

    fn new(stream: TcpStream, (rx, tx): ([u8; MAC_LEN], [u8; MAC_LEN])) -> io::Result<Self> {
        let mut reader = SessionReader::new(stream.try_clone()?, rx);
        // Desktop records and phone replies fit the first padding bucket.
        reader.set_max_payload_len(64);
        Ok(Self {
            reader,
            writer: SessionWriter::new(stream, tx),
        })
    }

    fn socket(&self) -> &TcpStream {
        self.reader.get_ref()
    }

    fn send(&mut self, kind: MessageKind, data: &[u8]) -> RemoteResult<()> {
        self.writer.write_message(kind, data)?;
        self.writer.flush()?;
        Ok(())
    }

    fn expect_status(&mut self, expected: &[u8]) -> RemoteResult<()> {
        let _deadline = TcpStreamDeadline::arm(self.socket(), SETUP_TIMEOUT)?;
        let (kind, body) = self.reader.read_message()?;
        if kind != MessageKind::HelloAck {
            return Err(invalid_response().into());
        }
        match body.as_slice() {
            status if status == expected => Ok(()),
            OFFLINE => Err(
                "relay has no waiting host for this ID; check the ID and start the host first"
                    .into(),
            ),
            BUSY => Err("relay host is already in a session".into()),
            FULL => Err("relay host capacity reached".into()),
            DUPLICATE => Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "relay ID is already registered; choose a different ID or stop the other host",
            )
            .into()),
            _ => Err(invalid_response().into()),
        }
    }

    fn into_stream(self) -> RemoteResult<TcpStream> {
        let stream = self.reader.into_inner();
        stream.set_read_timeout(None)?;
        stream.set_write_timeout(None)?;
        Ok(stream)
    }
}

#[cfg(test)]
mod tests;
