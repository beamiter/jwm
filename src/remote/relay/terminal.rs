//! Terminal-only routes use ordinary H/V rendezvous. No relay server upgrade,
//! desktop permissions, display connection, or desktop key is involved.
pub mod wire;

use super::{Access, RelayTarget, RemoteResult, SETUP_TIMEOUT, TcpStreamDeadline, wait_for_retry};
use crate::remote::client::{CONNECT_TIMEOUT, connect_with_timeout};
use crate::remote::protocol::{MessageKind, SessionReader, SessionWriter, terminal_handshake};
use serde::{Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use wire::{MAX_REPLY, MAX_REQUEST, Reply, Request};
use zeroize::Zeroizing;

const PREFIX: &str = "term-";
const SESSION_PREFIX: &str = "sess-";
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
        Self::scoped(PREFIX, target, relay, key)
    }

    /// A shared tab never occupies a phone host's rendezvous slot. The
    /// prefixed ID is also part of the end-to-end terminal handshake.
    pub fn session(target: &RelayTarget, relay: &[u8], key: &[u8]) -> RemoteResult<Self> {
        Self::scoped(SESSION_PREFIX, target, relay, key)
    }

    fn scoped(prefix: &str, target: &RelayTarget, relay: &[u8], key: &[u8]) -> RemoteResult<Self> {
        if relay.len() != 32 || key.len() != 32 || relay == key {
            return Err("use independent 32-byte relay and terminal keys".into());
        }
        let target = format!("{prefix}{target}")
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

    /// Two successive shared-tab CLI calls can span the host's 250 ms
    /// re-registration gap. Wait only for explicit offline/busy responses,
    /// never for the phone and never after the end-to-end handshake starts.
    pub fn connect(&self) -> RemoteResult<Link> {
        Self::connect_any(std::slice::from_ref(self))
    }

    /// Try the independent rendezvous routes for one pinned publication.
    /// Only an authenticated offline/busy reply permits trying another
    /// route. A peer handshake, let alone a request, is never replayed.
    pub fn connect_any(routes: &[Self]) -> RemoteResult<Link> {
        Self::connect_preferred(routes, 0).map(|(_, link)| link)
    }

    /// Try a previously selected index first. A stale preference may point
    /// at a busy or no longer registered route, so visit the remaining ones
    /// in their original order, including the legacy route at index zero.
    pub fn connect_preferred(routes: &[Self], preferred: usize) -> RemoteResult<(usize, Link)> {
        Self::connect_using(routes, preferred, Self::join_relay)
    }

    fn join_relay(&self) -> RemoteResult<TcpStream> {
        let socket = connect_with_timeout(self.target.address(), CONNECT_TIMEOUT)?;
        self.access().join(socket)
    }

    fn connect_using(
        routes: &[Self],
        preferred: usize,
        mut join: impl FnMut(&Self) -> RemoteResult<TcpStream>,
    ) -> RemoteResult<(usize, Link)> {
        if routes.is_empty() {
            return Err("missing terminal route".into());
        }
        let first = if preferred < routes.len() {
            preferred
        } else {
            0
        };
        let mut delays = [150, 300, 450].into_iter();
        loop {
            let order = std::iter::once(first).chain((0..routes.len()).filter(|&i| i != first));
            for (attempt, index) in order.enumerate() {
                let route = &routes[index];
                match join(route) {
                    Err(error)
                        if route.target.id().starts_with(SESSION_PREFIX)
                            && error.is::<super::Unpaired>() =>
                    {
                        if attempt + 1 == routes.len() {
                            let Some(delay) = delays.next() else {
                                return Err(error);
                            };
                            std::thread::sleep(Duration::from_millis(delay));
                        }
                    }
                    result => {
                        let link = Link::start(result?, &route.key, route.target.id(), false)?;
                        return Ok((index, link));
                    }
                }
            }
        }
    }

    /// A disconnected viewer relinquishes its slot. Never carry a request,
    /// an acknowledgement or a partially read frame into the next connection.
    pub fn serve(&self, stop: &AtomicBool, handle: impl Fn(Request) -> Reply) -> RemoteResult<()> {
        self.serve_records(stop, || {
            |request: Request| {
                Ok(if request.valid() {
                    handle(request)
                } else {
                    Reply::Invalid
                })
            }
        })
    }

    /// Create a fresh typed handler for each authenticated connection. No
    /// state (in particular, no write authorization) survives a reconnect.
    /// The caller validates its own grammar before admitting each operation.
    pub fn serve_records<Q: DeserializeOwned, R: Serialize, F>(
        &self,
        stop: &AtomicBool,
        open: impl Fn() -> F,
    ) -> RemoteResult<()>
    where
        F: FnMut(Q) -> RemoteResult<R>,
    {
        self.serve_with_progress(stop, |_| {}, open)
    }

    /// Report relay registration independently of end-to-end authentication.
    /// This lets a session pool distinguish a waiting route from a stale one.
    pub fn serve_with_progress<Q: DeserializeOwned, R: Serialize, F>(
        &self,
        stop: &AtomicBool,
        progress: impl Fn(super::ShareProgress) + Copy,
        open: impl Fn() -> F,
    ) -> RemoteResult<()>
    where
        F: FnMut(Q) -> RemoteResult<R>,
    {
        let mut access = self.access();
        while let Some(stream) = access.next_host_stream(stop, progress)? {
            if let Ok(mut link) = Link::start(stream, &self.key, self.target.id(), true) {
                eprintln!("jwm-remote: authenticated terminal gateway connected");
                let mut handle = open();
                while link.wait_for_request(stop) {
                    let Ok(request) = link.next_request() else {
                        break;
                    };
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(reply) = handle(request) else { break };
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

    fn next_request<Q: DeserializeOwned>(&mut self) -> RemoteResult<Q> {
        self.reader.get_mut().until = Instant::now() + RESPONSE;
        self.read(MessageKind::SourceRequest)
    }

    fn reply(&mut self, reply: &impl Serialize) -> RemoteResult<()> {
        self.writer.get_mut().until = Instant::now() + RESPONSE;
        self.send(MessageKind::Frame, reply, MAX_REPLY)
    }

    pub fn exchange(&mut self, request: &Request) -> RemoteResult<Reply> {
        self.exchange_record(request)
    }

    /// One exchange with the same deadlines and record bounds as the phone.
    pub fn exchange_record<R: DeserializeOwned>(
        &mut self,
        request: &impl Serialize,
    ) -> RemoteResult<R> {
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
    fn four_mirrors_prefer_their_own_route_and_can_fill_a_hole() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let routes: Vec<_> = (0..4)
            .map(|index| {
                let target = format!("tab-{index}@{address}").parse().unwrap();
                Route::session(&target, &[1; 32], &[2; 32]).unwrap()
            })
            .collect();
        let stop = AtomicBool::new(false);
        let (ready, waiting) = std::sync::mpsc::channel();
        let stop = &stop;
        thread::scope(|scope| {
            scope.spawn(|| super::super::server::serve(listener, &[1; 32], stop).unwrap());
            for (index, route) in routes.iter().enumerate() {
                let ready = &ready;
                scope.spawn(move || {
                    route
                        .serve_with_progress(
                            stop,
                            |progress| {
                                if progress == super::super::ShareProgress::Waiting {
                                    ready.send(()).unwrap();
                                }
                            },
                            || move |_: ()| Ok(index),
                        )
                        .unwrap()
                });
            }
            // Count real authenticated relay attempts, not elapsed time. Wait
            // for the registration gap between batches so the comparison only
            // measures route selection. Keep successful links simultaneously.
            let batch = |hints: &[usize]| -> RemoteResult<_> {
                for _ in hints {
                    waiting.recv_timeout(Duration::from_secs(5))?;
                }
                let mut links = Vec::new();
                let mut chosen = Vec::new();
                let mut attempts = 0;
                for &hint in hints {
                    let (index, mut link) = Route::connect_using(&routes, hint, |route| {
                        attempts += 1;
                        route.join_relay()
                    })?;
                    let host: usize = link.exchange_record(&())?;
                    if host != index {
                        return Err("wrong session route".into());
                    }
                    links.push(link);
                    chosen.push(index);
                }
                Ok((attempts, chosen, links))
            };
            let run = || -> RemoteResult<_> {
                let (baseline, slots, links) = batch(&[0; 4])?;
                drop(links);
                let (hinted, _, mut links) = batch(&[0, 1, 2, 3])?;
                drop(links.remove(0));
                // Three viewers remain, but the count now points at a busy
                // route. Route zero must be tried immediately afterwards.
                let (hole, filled, replacement) = batch(&[3])?;
                drop((links, replacement));
                let (rejoin, selected, _) = batch(&slots)?;
                Ok((baseline, hinted, hole, filled, rejoin, selected))
            };
            let counts = run();
            stop.store(true, Ordering::Release);
            assert_eq!(counts.unwrap(), (10, 4, 2, vec![0], 4, vec![0, 1, 2, 3]));
        });
    }

    #[test]
    fn failed_peer_handshake_never_visits_a_second_route() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let routes = ["tab", "tab-1"].map(|name| {
            let target = format!("{name}@{address}").parse().unwrap();
            Route::session(&target, &[1; 32], &[2; 32]).unwrap()
        });
        let mut attempts = vec![];
        let result = Route::connect_using(&routes, 1, |route| {
            attempts.push(route.target.id().to_owned());
            let socket = TcpStream::connect(address)?;
            // The chosen peer disappears just after relay pairing.
            drop(listener.accept()?);
            Ok(socket)
        });
        assert!(result.is_err());
        assert_eq!(attempts, ["sess-tab-1"]);
    }

    #[test]
    fn successive_cli_calls_wait_for_registration_and_get_fresh_state() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let target = format!("desk@{}", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let stop = AtomicBool::new(false);
        let route = Route::session(&target, &[1; 32], &[2; 32]).unwrap();
        thread::scope(|scope| {
            let relay = scope.spawn(|| super::super::server::serve(listener, &[1; 32], &stop));
            let host = scope.spawn(|| {
                route.serve_records(&stop, || {
                    let mut count = 0;
                    move |_: u32| {
                        count += 1;
                        Ok(count)
                    }
                })
            });
            let transact = || -> RemoteResult<(u32, u32)> {
                let mut guest = route.connect()?;
                Ok((guest.exchange_record(&1)?, guest.exchange_record(&2)?))
            };
            let first = transact();
            let second = transact();
            stop.store(true, Ordering::Release);
            assert_eq!(first.unwrap(), (1, 2));
            assert_eq!(second.unwrap(), (1, 2));
            host.join().unwrap().unwrap();
            relay.join().unwrap().unwrap();
        });
    }

    #[test]
    fn shared_session_records_use_the_terminal_limits() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let host = thread::spawn(move || {
            let stream = listener.accept().unwrap().0;
            let mut link = Link::start(stream, &[2; 32], "sess-desk", true).unwrap();
            assert_eq!(link.next_request::<String>().unwrap(), "poll");
            link.reply(&42).unwrap();
            assert!(link.reply(&"x".repeat(MAX_REPLY)).is_err());
        });
        let stream = TcpStream::connect(address).unwrap();
        let mut guest = Link::start(stream, &[2; 32], "sess-desk", false).unwrap();
        assert_eq!(guest.exchange_record::<u32>(&"poll").unwrap(), 42);
        assert!(
            guest
                .exchange_record::<u32>(&"x".repeat(MAX_REQUEST))
                .is_err()
        );
        host.join().unwrap();
    }

    #[test]
    fn terminal_keys_are_route_scoped_and_not_relay_keys() {
        let target = "desk@127.0.0.1:48221".parse().unwrap();
        assert!(Route::new(&target, &[1; 32], &[1; 32]).is_err());
        assert_eq!(
            Route::new(&target, &[1; 32], &[2; 32]).unwrap().target.id(),
            "term-desk"
        );
        assert_eq!(
            Route::session(&target, &[1; 32], &[2; 32])
                .unwrap()
                .target
                .id(),
            "sess-desk"
        );
        for (id, matching) in [
            ("term-desk", true),
            ("term-elsewhere", false),
            ("sess-desk", false),
        ] {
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
