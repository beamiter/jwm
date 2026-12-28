//! A compositor name and a destination identify one foreground viewer.
//! Abstract Unix sockets release ownership on process exit, including a
//! crash. Both ends check the peer before sending or accepting any action.
use super::{ConnectToggle, ControlState, Owner, Phase, RemoteResult};
use jwm_ipc_transport::verify_same_user;
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::socket::{Shutdown, shutdown},
};
use sha2::{Digest, Sha256};
use std::{
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd},
        linux::net::SocketAddrExt,
        unix::{
            ffi::OsStrExt,
            net::{SocketAddr, UnixListener, UnixStream},
        },
    },
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_millis(500);
const CLOSE: u8 = 0;
const CYCLE: u8 = 1;
const ATTENTION: u8 = 2;
const STARTING: u8 = 3;

fn address(display: Option<&str>, endpoint: &str, owner: Owner) -> RemoteResult<SocketAddr> {
    let display = crate::remote::wayland_capture::socket_path(display)?;
    let mut digest = Sha256::new();
    digest.update(display.as_os_str().as_bytes());
    digest.update([0]);
    digest.update(endpoint.as_bytes());
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    // Keep the established toggle address. A matching SSH viewer has a
    // separate namespace and is never closed by a repeated launch.
    let mut name = if owner == Owner::Ssh {
        format!("jwm-remote-ssh-{uid}-")
    } else {
        format!("jwm-remote-{uid}-")
    }
    .into_bytes();
    name.extend_from_slice(&digest.finalize());
    Ok(SocketAddr::from_abstract_name(&name)?)
}

fn request(mut peer: UnixStream, action: u8) -> RemoteResult<bool> {
    verify_same_user(&peer)?;
    peer.set_write_timeout(Some(TIMEOUT))?;
    peer.set_read_timeout(Some(TIMEOUT))?;
    peer.write_all(&[action])?;
    let mut accepted = [0];
    peer.read_exact(&mut accepted)?;
    if accepted == [STARTING] {
        return Ok(false);
    }
    if accepted != [action] {
        return Err("Wayland viewer did not acknowledge the request".into());
    }
    Ok(true)
}

impl ConnectToggle {
    pub(in crate::remote) fn claim_wayland(
        display: Option<&str>,
        endpoint: &str,
        next_source: bool,
    ) -> RemoteResult<Option<Self>> {
        let address = address(display, endpoint, Owner::Shortcut)?;
        Self::claim_slot(address, Owner::Shortcut, next_source)
    }

    pub(in crate::remote) fn listen_ssh_wayland(
        display: Option<&str>,
        label: &str,
    ) -> RemoteResult<Self> {
        Self::claim_slot(address(display, label, Owner::Ssh)?, Owner::Ssh, false)?
            .ok_or_else(|| "SSH viewer slot is already open".into())
    }

    fn claim_slot(
        address: SocketAddr,
        owner: Owner,
        next_source: bool,
    ) -> RemoteResult<Option<Self>> {
        let until = Instant::now() + TIMEOUT;
        let listener = loop {
            match UnixListener::bind_addr(&address) {
                Ok(listener) => break listener,
                Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                    if owner == Owner::Shortcut {
                        match UnixStream::connect_addr(&address) {
                            Ok(peer) => {
                                // Never retry after sending, even if the acknowledgement is lost.
                                let action = if next_source { CYCLE } else { CLOSE };
                                if !request(peer, action)? {
                                    return Err(
                                        "Wayland viewer did not acknowledge the shortcut".into()
                                    );
                                }
                                return Ok(None);
                            }
                            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {}
                            Err(e) => return Err(e.into()),
                        }
                    }
                    if Instant::now() >= until {
                        return Err(error.into());
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(error) => return Err(error.into()),
            }
        };
        listener.set_nonblocking(true)?;
        Self::watch(owner, next_source, move |stop, state| {
            let result = watch(&listener, stop, state, owner);
            // A concurrent fork may still hold the close-on-exec descriptor.
            // Refuse new connections immediately, even during that interval.
            let _ = shutdown(listener.as_raw_fd(), Shutdown::Both);
            result
        })
        .map(Some)
    }

    pub(in crate::remote) fn request_ssh_wayland(
        display: Option<&str>,
        label: &str,
        close: bool,
    ) -> RemoteResult<bool> {
        let address = address(display, label, Owner::Ssh)?;
        match UnixStream::connect_addr(&address) {
            Ok(peer) => request(peer, if close { CLOSE } else { ATTENTION }),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                Ok(false)
            }
            Err(e) => Err(e.into()),
        }
    }
}

fn watch(
    listener: &UnixListener,
    stop: &UnixStream,
    state: &ControlState,
    owner: Owner,
) -> RemoteResult<()> {
    let mut fds = [
        PollFd::new(stop.as_fd(), PollFlags::POLLIN),
        PollFd::new(listener.as_fd(), PollFlags::POLLIN),
    ];
    loop {
        match poll(&mut fds, PollTimeout::NONE) {
            Err(Errno::EINTR) => continue,
            Err(error) => return Err(error.into()),
            Ok(_) if fds[0].revents().is_some_and(|flags| !flags.is_empty()) => return Ok(()),
            Ok(_) => {}
        }
        let mut peer = match listener.accept() {
            Ok((peer, _)) => peer,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        let mut action = [0];
        if verify_same_user(&peer).is_err()
            || peer.set_read_timeout(Some(TIMEOUT)).is_err()
            || peer.set_write_timeout(Some(TIMEOUT)).is_err()
            || peer.read_exact(&mut action).is_err()
        {
            continue;
        }
        match (owner, action) {
            (Owner::Shortcut, [CLOSE]) => state.close(),
            (Owner::Shortcut, [CYCLE]) => state.next_source(),
            (Owner::Ssh, [ATTENTION | CLOSE]) => {
                let mut session = state.session.lock().unwrap();
                if let Phase::Viewing(wake) = &session.phase {
                    if action == [CLOSE] {
                        drop(session);
                        state.close();
                    } else {
                        let _ = wake.signal();
                        session.attention = true;
                    }
                } else {
                    action = [STARTING];
                }
            }
            _ => continue,
        }
        let _ = peer.write_all(&action);
    }
}

#[test]
fn a_retired_viewer_listener_cannot_absorb_a_fresh_open() {
    let path = format!("/retired-viewer-test-{}", std::process::id());
    let addr = address(Some(&path), "one", Owner::Shortcut).unwrap();
    let listener = UnixListener::bind_addr(&addr).unwrap();
    let inherited = listener.try_clone().unwrap();
    shutdown(listener.as_raw_fd(), Shutdown::Both).unwrap();
    drop(listener);
    let releasing = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(12));
        drop(inherited);
    });
    let new = ConnectToggle::claim_wayland(Some(&path), "one", false)
        .unwrap()
        .unwrap();
    releasing.join().unwrap();
    assert!(!new.close_requested());
}

#[test]
fn native_desktop_toggle_is_scoped_to_the_viewer_display_and_endpoint() {
    let path = format!("/private-test-{}-a", std::process::id());
    let other = format!("{path}-b");
    let claim = |display: &str, target: &str, next| {
        ConnectToggle::claim_wayland(Some(display), target, next).unwrap()
    };
    let owner = claim(&path, "one", false).unwrap();
    let second = claim(&other, "one", false).unwrap();
    let third = claim(&path, "two", false).unwrap();
    assert!(claim(&path, "one", true).is_none());
    assert_eq!(owner.take_next_source(), (None, true));
    assert!(!second.next_source_pending() && !third.next_source_pending());
    assert!(claim(&path, "one", false).is_none());
    assert!(owner.close_requested());
    assert!(!second.close_requested() && !third.close_requested());
    drop(owner);
    assert!(claim(&path, "one", false).is_some());
}
