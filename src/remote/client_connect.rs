//! TCP connection attempts share one elapsed-time budget after name resolution.
//! DNS resolution and the authenticated handshake have separate lifetimes.

use super::super::RemoteResult;
use super::Startup;
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, poll};
use nix::sys::socket::{self, AddressFamily, SockFlag, SockType, SockaddrStorage};
use std::io;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::{AsFd, AsRawFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub(in crate::remote) fn connect_with_timeout(
    address: &str,
    timeout: Duration,
) -> RemoteResult<TcpStream> {
    connect(address, timeout, None, io::ErrorKind::InvalidData)
}

/// Phone relay replacements must stop promptly during a lock-screen handoff,
/// even if the network disappeared during DNS resolution or the TCP dial.
pub(in crate::remote) fn connect_until_shutdown(
    address: &str,
    timeout: Duration,
    shutdown: &AtomicBool,
) -> RemoteResult<TcpStream> {
    let check = || {
        if shutdown.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    };
    // Only an already registered phone route uses this path. A network
    // change can interrupt DNS. Retry with a fresh lookup within the
    // existing replacement budget, without caching an address.
    connect(
        address,
        timeout,
        Some(&check),
        io::ErrorKind::HostUnreachable,
    )
}

pub(super) fn connect_for_viewer(
    address: &str,
    timeout: Duration,
    startup: Option<&Startup>,
) -> RemoteResult<TcpStream> {
    match startup {
        Some(progress) => connect(
            address,
            timeout,
            Some(&|| progress.check_cancelled()),
            io::ErrorKind::InvalidData,
        ),
        None => connect_with_timeout(address, timeout),
    }
}

fn connect(
    address: &str,
    timeout: Duration,
    check: Option<&dyn Fn() -> io::Result<()>>,
    lookup_failure: io::ErrorKind,
) -> RemoteResult<TcpStream> {
    let resolved = match check {
        Some(check) => resolve_cancellable(address, check),
        None => resolve_address(address),
    }
    .map_err(|error| {
        let kind = match error.kind() {
            io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => io::ErrorKind::InvalidData,
            _ => lookup_failure,
        };
        io::Error::new(kind, format!("cannot resolve {address}: {error}"))
    })?;
    if resolved.is_empty() {
        return Err(io::Error::new(
            lookup_failure,
            format!("{address} resolved to no addresses"),
        )
        .into());
    }
    let started = Instant::now();
    connect_resolved(
        &resolved,
        timeout,
        || started.elapsed(),
        |address, allowance| match check {
            Some(check) => connect_cancellable(address, allowance, check),
            None => TcpStream::connect_timeout(address, allowance),
        },
    )
    .map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("cannot reach {address} within {timeout:?} after resolution: {error}"),
        )
        .into()
    })
}

const CANCEL_POLL: Duration = Duration::from_millis(50);

fn resolve_cancellable(
    address: &str,
    check: &dyn Fn() -> io::Result<()>,
) -> io::Result<Vec<SocketAddr>> {
    check()?;
    if let Ok(address) = address.parse() {
        return Ok(vec![address]);
    }
    // The system resolver is synchronous. Only the name may outlive Cancel:
    // this worker has no keys, cannot dial and cannot start a session.
    // A stalled NSS module must not accumulate an unlimited number of
    // threads when the user cancels several attempts in succession.
    static LOOKUPS: AtomicUsize = AtomicUsize::new(0);
    struct Slot;
    impl Drop for Slot {
        fn drop(&mut self) {
            LOOKUPS.fetch_sub(1, Ordering::Relaxed);
        }
    }
    let previous = LOOKUPS.fetch_add(1, Ordering::Relaxed);
    let slot = Slot;
    if previous >= 4 {
        return Err(io::Error::other(
            "previous name lookups are still pending, try again shortly",
        ));
    }
    let name = address.to_owned();
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("jwm-remote-resolve".into())
        .spawn(move || {
            let result = resolve_address(&name);
            drop(slot);
            let _ = sender.send(result);
        })?;
    loop {
        check()?;
        match receiver.recv_timeout(CANCEL_POLL) {
            Ok(result) => return result,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => return Err(io::Error::other("name resolver stopped")),
        }
    }
}

/// Poll a single connection, never redial in slices. Hosts may accept just
/// one session. Keep the same per-address and overall budgets as the CLI.
fn connect_cancellable(
    address: &SocketAddr,
    allowance: Duration,
    check: &dyn Fn() -> io::Result<()>,
) -> io::Result<TcpStream> {
    check()?;
    let deadline = Instant::now() + allowance;
    let family = if address.is_ipv4() {
        AddressFamily::Inet
    } else {
        AddressFamily::Inet6
    };
    let fd = socket::socket(
        family,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
        None,
    )?;
    let stream = TcpStream::from(fd);
    match socket::connect(stream.as_raw_fd(), &SockaddrStorage::from(*address)) {
        Ok(()) => {}
        Err(Errno::EINPROGRESS) => loop {
            check()?;
            let now = Instant::now();
            if now >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let timeout = super::poll_timeout_until(now, deadline.min(now + CANCEL_POLL));
            let mut fds = [PollFd::new(stream.as_fd(), PollFlags::POLLOUT)];
            match poll(&mut fds, timeout) {
                Ok(0) | Err(Errno::EINTR) => continue,
                Err(error) => return Err(error.into()),
                Ok(_) => {
                    if let Some(error) = stream.take_error()? {
                        return Err(error);
                    }
                    break;
                }
            }
        },
        Err(error) => return Err(error.into()),
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

/// Rust's string endpoint resolver keeps the brackets for a named IPv6 zone
/// when its SocketAddr fast path fails. Pass the host separately so getaddrinfo
/// can resolve an interface name. Numeric scopes and ordinary endpoints keep
/// the same system resolution and connect-budget behavior.
pub(in crate::remote) fn resolve_address(address: &str) -> io::Result<Vec<SocketAddr>> {
    if let Some(bracketed) = address.strip_prefix('[')
        && let Some((host, port)) = bracketed.split_once("]:")
        && host.contains('%')
    {
        let port = port
            .parse::<u16>()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid scoped IPv6 port"))?;
        return (host, port).to_socket_addrs().map(Iterator::collect);
    }
    address.to_socket_addrs().map(Iterator::collect)
}

/// Recompute a fair share from the remaining budget after each attempt, rather
/// than multiplying a per-address minimum by the number of DNS answers. Fast
/// failures leave their unused share for later addresses. Repeated answers do
/// not consume another attempt. The injected clock/connector keep deadline
/// regressions deterministic without relying on external black-holed routes.
fn connect_resolved<T>(
    resolved: &[SocketAddr],
    timeout: Duration,
    elapsed: impl Fn() -> Duration,
    mut connect: impl FnMut(&SocketAddr, Duration) -> io::Result<T>,
) -> io::Result<T> {
    if timeout.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "zero TCP connect timeout",
        ));
    }
    let mut seen = std::collections::HashSet::new();
    let addresses: Vec<_> = resolved
        .iter()
        .filter(|address| seen.insert(**address))
        .collect();
    let mut last_error = io::Error::new(io::ErrorKind::InvalidInput, "no TCP addresses");
    for (index, address) in addresses.iter().enumerate() {
        let remaining = timeout.saturating_sub(elapsed());
        if remaining.is_zero() {
            return Err(deadline_expired());
        }
        let count = u32::try_from(addresses.len() - index).unwrap_or(u32::MAX);
        let share = remaining / count;
        if share.is_zero() {
            return Err(deadline_expired());
        }
        let result = connect(address, share);
        // A connector (or descheduled caller) may return after its allowance.
        // Do not start another attempt or accept a late socket after the budget.
        if elapsed() >= timeout {
            return Err(deadline_expired());
        }
        match result {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

fn deadline_expired() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "TCP connection budget exhausted")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn endpoints(count: u16) -> Vec<SocketAddr> {
        (1..=count)
            .map(|port| SocketAddr::from(([127, 0, 0, 1], port)))
            .collect()
    }

    #[test]
    fn only_a_registered_phone_retries_a_missing_network_interface() {
        // A scoped address on a disappeared interface fails during name
        // resolution without contacting a relay or requiring a DNS server.
        let missing = "[fe80::1%jwm-no-such-interface]:1234";
        let stop = AtomicBool::new(false);
        let budget = Duration::from_secs(1);
        let kind = |result: RemoteResult<TcpStream>| {
            result
                .unwrap_err()
                .downcast_ref::<io::Error>()
                .unwrap()
                .kind()
        };
        assert_eq!(
            kind(connect_with_timeout(missing, budget)),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            kind(connect_until_shutdown(missing, budget, &stop)),
            io::ErrorKind::HostUnreachable
        );
        assert_eq!(
            kind(connect_until_shutdown(
                "[fe80::1%lo]:no-port",
                budget,
                &stop
            )),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn relay_shutdown_prevents_a_new_dial_and_leaves_existing_connections_alone() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let stop = AtomicBool::new(false);
        let dial = || connect_until_shutdown(&address, Duration::from_secs(2), &stop);
        let mut client = dial().unwrap();
        let mut server = listener.accept().unwrap().0;
        listener.set_nonblocking(true).unwrap();
        stop.store(true, Ordering::Release);
        assert!(dial().is_err());
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        server.write_all(b"ok").unwrap();
        let mut bytes = [0; 2];
        client.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"ok");
    }

    #[test]
    fn cancellation_after_starting_resolution_prevents_a_connect() {
        let first = Cell::new(true);
        let check = || {
            if first.replace(false) {
                Ok(())
            } else {
                Err(io::ErrorKind::Interrupted.into())
            }
        };
        let error = resolve_cancellable("localhost:1234", &check).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn scoped_ipv6_resolution_accepts_local_interface_names_and_numeric_ids() {
        let scope = unsafe { nix::libc::if_nametoindex(c"lo".as_ptr()) };
        assert_ne!(scope, 0, "Linux loopback interface must exist");
        for zone in ["lo".to_owned(), scope.to_string()] {
            let endpoint =
                crate::remote::usability::normalize_address(&format!("[fe80::1%{zone}]:1234"))
                    .unwrap();
            let resolved = resolve_address(&endpoint).unwrap();
            assert!(!resolved.is_empty());
            for address in resolved {
                let SocketAddr::V6(address) = address else {
                    panic!("expected IPv6")
                };
                assert_eq!(
                    *address.ip(),
                    "fe80::1".parse::<std::net::Ipv6Addr>().unwrap()
                );
                assert_eq!(address.scope_id(), scope);
                assert_eq!(address.port(), 1234);
            }
        }
        assert!(resolve_address("[fe80::1%jwm-no-such-interface]:1234").is_err());
        assert!(resolve_address("[fe80::1%lo]:no-port").is_err());
        assert_eq!(
            resolve_address("[::1]:1234").unwrap(),
            ["[::1]:1234".parse::<SocketAddr>().unwrap()]
        );
        assert_eq!(
            resolve_address("127.0.0.1:1234").unwrap(),
            ["127.0.0.1:1234".parse::<SocketAddr>().unwrap()]
        );
    }

    #[test]
    fn many_slow_addresses_share_one_budget_without_a_one_second_floor() {
        let elapsed = Cell::new(Duration::ZERO);
        let mut attempts = 0;
        let error = connect_resolved::<()>(
            &endpoints(20),
            Duration::from_secs(10),
            || elapsed.get(),
            |_, allowance| {
                assert_eq!(allowance, Duration::from_millis(500));
                attempts += 1;
                elapsed.set(elapsed.get() + allowance);
                Err(io::Error::from(io::ErrorKind::TimedOut))
            },
        )
        .unwrap_err();
        assert_eq!(attempts, 20);
        assert_eq!(elapsed.get(), Duration::from_secs(10));
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn fast_failure_preserves_time_for_fallback() {
        let elapsed = Cell::new(Duration::ZERO);
        let mut allowances = Vec::new();
        let value = connect_resolved(
            &endpoints(2),
            Duration::from_secs(10),
            || elapsed.get(),
            |_, allowance| {
                allowances.push(allowance);
                if allowances.len() == 1 {
                    elapsed.set(Duration::from_millis(50));
                    Err(io::Error::from(io::ErrorKind::ConnectionRefused))
                } else {
                    Ok(7)
                }
            },
        )
        .unwrap();
        assert_eq!(value, 7);
        assert_eq!(
            allowances,
            [Duration::from_secs(5), Duration::from_millis(9950)]
        );
    }

    #[test]
    fn duplicate_addresses_are_attempted_once_in_resolver_order() {
        let addresses = endpoints(2);
        let mut attempted = Vec::new();
        let error = connect_resolved::<()>(
            &[addresses[0], addresses[0], addresses[1], addresses[0]],
            Duration::from_secs(10),
            || Duration::ZERO,
            |address, _| {
                attempted.push(*address);
                Err(io::Error::from(io::ErrorKind::ConnectionRefused))
            },
        )
        .unwrap_err();
        assert_eq!(attempted, addresses);
        assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);
    }

    #[test]
    fn late_success_is_dropped_and_never_starts_a_second_attempt() {
        struct Socket<'a>(&'a Cell<bool>);
        impl Drop for Socket<'_> {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }
        let elapsed = Cell::new(Duration::ZERO);
        let dropped = Cell::new(false);
        let mut attempts = 0;
        let result = connect_resolved(
            &endpoints(2),
            Duration::from_secs(1),
            || elapsed.get(),
            |_, _| {
                attempts += 1;
                elapsed.set(Duration::from_secs(2));
                Ok(Socket(&dropped))
            },
        );
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::TimedOut));
        assert_eq!(attempts, 1);
        assert!(dropped.get());
    }

    #[test]
    fn zero_or_exhausted_budget_never_calls_connector() {
        for (timeout, elapsed, expected) in [
            (Duration::ZERO, Duration::ZERO, io::ErrorKind::InvalidInput),
            (
                Duration::from_secs(1),
                Duration::from_secs(1),
                io::ErrorKind::TimedOut,
            ),
            (
                Duration::from_nanos(1),
                Duration::ZERO,
                io::ErrorKind::TimedOut,
            ),
        ] {
            let result = connect_resolved::<()>(
                &endpoints(2),
                timeout,
                || elapsed,
                |_, _| panic!("no connect allowance"),
            );
            assert_eq!(result.unwrap_err().kind(), expected);
        }
    }

    #[test]
    fn refused_attempt_falls_back_to_real_loopback_stream() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        // Inject the first refusal rather than racing reuse of an unbound port.
        let refused_address = SocketAddr::from(([127, 0, 0, 1], 0));
        let started = Instant::now();
        let mut stream = connect_resolved(
            &[refused_address, listener.local_addr().unwrap()],
            Duration::from_secs(2),
            || started.elapsed(),
            |address, timeout| {
                if *address == refused_address {
                    Err(io::Error::from(io::ErrorKind::ConnectionRefused))
                } else {
                    TcpStream::connect_timeout(address, timeout)
                }
            },
        )
        .unwrap();
        assert_eq!(stream.peer_addr().unwrap(), listener.local_addr().unwrap());
        stream.write_all(b"live").unwrap();
        let (mut accepted, _) = listener.accept().unwrap();
        accepted
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut bytes = [0; 4];
        accepted.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"live");
    }

    #[test]
    fn public_numeric_address_path_connects() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = connect_with_timeout(
            &listener.local_addr().unwrap().to_string(),
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(stream.peer_addr().unwrap(), listener.local_addr().unwrap());
    }
}
