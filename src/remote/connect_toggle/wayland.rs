//! A compositor name and a destination identify one foreground viewer.
//! Abstract Unix sockets release ownership on process exit, including a
//! crash. Both ends check the peer before sending or accepting any action.
use super::{ConnectToggle, ControlState, RemoteResult};
use jwm_ipc_transport::verify_same_user;
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, PollTimeout, poll},
};
use sha2::{Digest, Sha256};
use std::{
    io::{self, Read, Write},
    os::{
        fd::AsFd,
        linux::net::SocketAddrExt,
        unix::{
            ffi::OsStrExt,
            net::{SocketAddr, UnixListener, UnixStream},
        },
    },
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_millis(500);

impl ConnectToggle {
    pub(in crate::remote) fn claim_wayland(
        display: Option<&str>,
        endpoint: &str,
        next_source: bool,
    ) -> RemoteResult<Option<Self>> {
        let display = crate::remote::wayland_capture::socket_path(display)?;
        let mut digest = Sha256::new();
        digest.update(display.as_os_str().as_bytes());
        digest.update([0]);
        digest.update(endpoint.as_bytes());
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let mut name = format!("jwm-remote-{uid}-").into_bytes();
        name.extend_from_slice(&digest.finalize());
        let address = SocketAddr::from_abstract_name(&name)?;
        let listener = match UnixListener::bind_addr(&address) {
            Ok(listener) => listener,
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
                let mut peer = UnixStream::connect_addr(&address)?;
                verify_same_user(&peer)?;
                peer.set_write_timeout(Some(TIMEOUT))?;
                peer.set_read_timeout(Some(TIMEOUT))?;
                let action = u8::from(next_source);
                peer.write_all(&[action])?;
                let mut accepted = [0];
                peer.read_exact(&mut accepted)?;
                if accepted != [action] {
                    return Err("Wayland viewer did not acknowledge the shortcut".into());
                }
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        listener.set_nonblocking(true)?;
        Self::watch(next_source, move |stop, state| {
            watch(&listener, stop, state)
        })
        .map(Some)
    }
}

fn watch(listener: &UnixListener, stop: &UnixStream, state: &ControlState) -> RemoteResult<()> {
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
        match action {
            [0] => state.close(),
            [1] => state.next_source(),
            _ => continue,
        }
        let _ = peer.write_all(&action);
    }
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
