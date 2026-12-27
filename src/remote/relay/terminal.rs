//! Terminal-only routes use ordinary H/V rendezvous. No relay server upgrade,
//! desktop permissions, display connection, or desktop key is involved.
pub mod wire;

use super::{Access, RelayTarget, RemoteResult, SETUP_TIMEOUT, TcpStreamDeadline, wait_for_retry};
use crate::remote::client::{CONNECT_TIMEOUT, connect_with_timeout};
use crate::remote::protocol::{MessageKind, SessionReader, SessionWriter, terminal_handshake};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use wire::{MAX_REPLY, MAX_REQUEST, Reply, Request};
use zeroize::Zeroizing;

const PREFIX: &str = "term-";
const IDLE: Duration = Duration::from_secs(10);
const RESPONSE: Duration = Duration::from_secs(4);

/// Keep an explicitly started terminal listener available through a transient
/// relay outage. Reuse the authenticated registration, pinned browser port
/// and shutdown flag. Never retry a rejected registration or an API request.
pub fn accept_phone(
    relay: &super::PhoneRelay,
    stop: &AtomicBool,
    interrupted: &AtomicBool,
) -> RemoteResult<Option<TcpStream>> {
    let mut delay = Duration::from_millis(250);
    while !stop.load(Ordering::Acquire) {
        match relay.accept(stop) {
            Err(error) if super::transient_io(super::relay_io_kind(error.as_ref())) => {
                interrupted.store(true, Ordering::Release);
                wait_for_retry(delay, stop);
                delay = (delay * 2).min(Duration::from_secs(8));
            }
            other => return other,
        }
    }
    Ok(None)
}

pub struct Route {
    target: RelayTarget,
    relay: Zeroizing<Vec<u8>>,
    key: Zeroizing<Vec<u8>>,
}

impl Route {
    pub fn new(target: &RelayTarget, relay: &[u8], key: &[u8]) -> RemoteResult<Self> {
        if relay.len() != 32 || key.len() != 32 || relay == key {
            return Err("use independent 32-byte relay and terminal keys".into());
        }
        let target = format!("{PREFIX}{target}")
            .parse::<RelayTarget>()
            .map_err(|_| "use a terminal machine ID of at most 43 characters")?;
        Ok(Self {
            target,
            relay: Zeroizing::new(relay.to_vec()),
            key: Zeroizing::new(key.to_vec()),
        })
    }

    fn access(&self) -> Access<'_> {
        Access {
            target: &self.target,
            key: self.relay.clone(),
            host_registered: false,
        }
    }

    /// The phone gateway joins each configured terminal host independently.
    pub fn connect(&self) -> RemoteResult<Link> {
        let socket = connect_with_timeout(self.target.address(), CONNECT_TIMEOUT)?;
        let stream = self.access().join(socket)?;
        Link::start(stream, &self.key, self.target.id(), false)
    }

    /// A disconnected viewer relinquishes its slot. Never carry a request,
    /// an acknowledgement or a partially read frame into the next connection.
    pub fn serve(&self, stop: &AtomicBool, handle: impl Fn(Request) -> Reply) -> RemoteResult<()> {
        let mut access = self.access();
        while let Some(stream) = access.next_host_stream(stop, |_| {})? {
            if let Ok(mut link) = Link::start(stream, &self.key, self.target.id(), true) {
                eprintln!("jwm-remote: authenticated terminal gateway connected");
                while link.wait_for_request(stop) {
                    let Ok(request) = link.next_request() else {
                        break;
                    };
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let reply = if request.valid() {
                        handle(request)
                    } else {
                        Reply::Invalid
                    };
                    if link.reply(&reply).is_err() {
                        break;
                    }
                }
            }
            wait_for_retry(Duration::from_millis(250), stop);
        }
        Ok(())
    }
}

// Enforce a wall-clock budget over all reads/writes of a record. A
// per-system-call timeout alone would allow an indefinitely slow peer.
struct Socket {
    stream: TcpStream,
    until: Instant,
}

impl Socket {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            until: Instant::now(),
        }
    }

    fn remaining(&self) -> io::Result<Duration> {
        self.until
            .checked_duration_since(Instant::now())
            .filter(|time| !time.is_zero())
            .ok_or(io::ErrorKind::TimedOut.into())
    }
}

impl Read for Socket {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        self.stream.read(data)
    }
}

impl Write for Socket {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// Each direction has one reader, a bounded record ceiling and one request
/// in flight. Drop the whole link on any error, including unexpected replies.
pub struct Link {
    reader: SessionReader<Socket>,
    writer: SessionWriter<Socket>,
}

impl Link {
    fn start(mut socket: TcpStream, key: &[u8], id: &str, host: bool) -> RemoteResult<Self> {
        socket.set_nodelay(true)?;
        socket.set_read_timeout(Some(if host { IDLE } else { RESPONSE }))?;
        socket.set_write_timeout(Some(RESPONSE))?;
        let _deadline = TcpStreamDeadline::arm(&socket, SETUP_TIMEOUT)?;
        let keys = terminal_handshake(&mut socket, key, id, host)?;
        let (rx, tx) = if host {
            keys.into_server()
        } else {
            keys.into_client()
        };
        let mut reader = SessionReader::new(Socket::new(socket.try_clone()?), rx);
        // The transport includes a padding marker inside the authenticated length.
        reader.set_max_payload_len(1 + if host { MAX_REQUEST } else { MAX_REPLY });
        Ok(Self {
            reader,
            writer: SessionWriter::new(Socket::new(socket), tx),
        })
    }

    fn send(
        &mut self,
        kind: MessageKind,
        value: &impl serde::Serialize,
        max: usize,
    ) -> RemoteResult<()> {
        let data = serde_json::to_vec(value)?;
        if data.len() > max {
            return Err(io::Error::from(io::ErrorKind::InvalidData).into());
        }
        self.writer.write_message(kind, &data)?;
        self.writer.flush()?;
        Ok(())
    }

    fn read<T: serde::de::DeserializeOwned>(&mut self, expected: MessageKind) -> RemoteResult<T> {
        let (kind, body) = self.reader.read_message()?;
        if kind != expected {
            return Err(io::Error::from(io::ErrorKind::InvalidData).into());
        }
        Ok(serde_json::from_slice(&body)?)
    }

    fn wait_for_request(&self, stop: &AtomicBool) -> bool {
        let start = Instant::now();
        while !stop.load(Ordering::Acquire) && start.elapsed() < IDLE {
            match super::readable(&self.reader.get_ref().stream, 150) {
                Ok(true) => return true,
                Ok(false) => continue,
                Err(_) => break,
            }
        }
        false
    }

    fn next_request(&mut self) -> RemoteResult<Request> {
        self.reader.get_mut().until = Instant::now() + RESPONSE;
        self.read(MessageKind::SourceRequest)
    }

    fn reply(&mut self, reply: &Reply) -> RemoteResult<()> {
        self.writer.get_mut().until = Instant::now() + RESPONSE;
        self.send(MessageKind::Frame, reply, MAX_REPLY)
    }

    pub fn exchange(&mut self, request: &Request) -> RemoteResult<Reply> {
        let until = Instant::now() + RESPONSE;
        self.writer.get_mut().until = until;
        self.reader.get_mut().until = until;
        self.send(MessageKind::SourceRequest, request, MAX_REQUEST)?;
        self.read(MessageKind::Frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::TcpListener, thread};

    #[test]
    fn terminal_keys_are_route_scoped_and_not_relay_keys() {
        let target = "desk@127.0.0.1:48221".parse().unwrap();
        assert!(Route::new(&target, &[1; 32], &[1; 32]).is_err());
        assert_eq!(
            Route::new(&target, &[1; 32], &[2; 32]).unwrap().target.id(),
            "term-desk"
        );
        for (id, matching) in [("term-desk", true), ("term-elsewhere", false)] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let host = thread::spawn(move || {
                let stream = listener.accept().unwrap().0;
                let link = Link::start(stream, &[2; 32], "term-desk", true);
                assert_eq!(link.is_ok(), matching);
                if let Ok(mut link) = link {
                    assert!(matches!(link.next_request().unwrap(), Request::List));
                    link.reply(&Reply::Catalog { panes: Vec::new() }).unwrap();
                }
            });
            let viewer = Link::start(TcpStream::connect(addr).unwrap(), &[2; 32], id, false);
            assert_eq!(viewer.is_ok(), matching);
            if let Ok(mut viewer) = viewer {
                assert!(matches!(
                    viewer.exchange(&Request::List),
                    Ok(Reply::Catalog { .. })
                ));
            }
            host.join().unwrap();
        }
    }
}
