//! Authenticated presence for a single known desktop route. A status
//! response is a snapshot, never a substitute for desktop authentication.
use super::*;
use crate::remote::client::{CONNECT_TIMEOUT, connect_with_timeout};

/// Local feedback for the single-session desktop host. No addresses, viewer
/// identities, contents or keys are forwarded. A relay pairing alone never
/// implies an authenticated desktop viewer.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ShareProgress {
    Connecting,
    Reconnecting,
    Waiting,
    Verifying,
    Connected {
        pointer: bool,
        keyboard: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clipboard: Option<crate::remote::clipboard_policy::ClipboardDirection>,
    },
}

/// Occupancy of a desktop ID. Older relays only report presence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostStatus {
    Free,
    Waiting,
    Busy,
    /// An older relay reports registration but cannot distinguish use.
    HostOnline,
}

/// What a relay reports for one routing ID after an authenticated check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProbeStatus {
    /// Credentials work and no host currently holds the ID.
    Free,
    /// Credentials work and a host holds the ID (waiting or in a session).
    HostOnline,
}

/// Check presence without reserving or connecting to a desktop on relays
/// that support STATUS. On older releases use the original brief registration.
pub fn probe_status(target: &RelayTarget, key_file: &Path) -> RemoteResult<HostStatus> {
    let access = Access {
        target,
        key: load_relay_key(key_file)?,
        host_registered: false,
    };
    query(&access)
}

/// Compatibility for callers which only need to know whether an ID is free.
pub fn probe(target: &RelayTarget, key_file: &Path) -> RemoteResult<ProbeStatus> {
    Ok(match probe_status(target, key_file)? {
        HostStatus::Free => ProbeStatus::Free,
        HostStatus::Waiting | HostStatus::Busy | HostStatus::HostOnline => ProbeStatus::HostOnline,
    })
}

fn query(access: &Access<'_>) -> RemoteResult<HostStatus> {
    let connect = || connect_with_timeout(access.target.address(), CONNECT_TIMEOUT);
    {
        let mut control = access.register(connect()?, STATUS)?;
        // Old relays close immediately on an unknown role. Only use the
        // legacy path after the relay handshake, before *any* reply bytes.
        // Never reinterpret a timeout, invalid record or partial response.
        // peek is a single blocking call with SO_RCVTIMEO. Arming a
        // shutdown guard around it could turn our own timeout into EOF.
        let started = Instant::now();
        match control.socket().peek(&mut [0]) {
            Ok(0) => {}
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
            Err(error) => return Err(error.into()),
            Ok(_) => {
                let _deadline = TcpStreamDeadline::arm(
                    control.socket(),
                    SETUP_TIMEOUT.saturating_sub(started.elapsed()),
                )?;
                let (kind, body) = control.reader.read_message()?;
                return match (kind, body.as_slice()) {
                    (MessageKind::HelloAck, OFFLINE) => Ok(HostStatus::Free),
                    (MessageKind::HelloAck, WAITING) => Ok(HostStatus::Waiting),
                    (MessageKind::HelloAck, BUSY) => Ok(HostStatus::Busy),
                    (MessageKind::HelloAck, FULL) => Err("relay host capacity reached".into()),
                    _ => Err(invalid_response().into()),
                };
            }
        }
    }

    // The fallback still requires the same relay key. Do not retry the
    // registration or wait for a viewer.
    let mut control = access.register(connect()?, HOST)?;
    match control.expect_status(WAITING) {
        Ok(()) => {
            // Legacy servers may poll a waiting host for one full tick
            // before noticing its FIN. A new desktop can start immediately
            // after this check. Do not report the ID as free while our own
            // probe still holds it. The socket retains its setup timeout.
            let socket = control.socket();
            socket.shutdown(std::net::Shutdown::Write)?;
            match socket.peek(&mut [0])? {
                0 => Ok(HostStatus::Free),
                _ => Err(invalid_response().into()),
            }
        }
        Err(error)
            if error.downcast_ref::<io::Error>().map(io::Error::kind)
                == Some(io::ErrorKind::AddrInUse) =>
        {
            Ok(HostStatus::HostOnline)
        }
        Err(error) => Err(error),
    }
}
