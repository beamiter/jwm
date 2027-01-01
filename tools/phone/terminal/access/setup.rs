//! Hand a one-time invitation from the service to its live local controller.
//! Neither the systemd unit nor the settings file contains a pairing secret.
//! Closing the window before a successful scan closes the pending service.
use super::{LockGuard, Profile, UNIT, bookmark, device, shared, systemctl};
use crate::phone::session::PAIR_WINDOW;
use crate::phone::terminal::save_new;
use crate::picker_ui::{PhoneCode, PhoneWindow};
use jwm::remote::{RemoteResult, relay_setup::current_remote_dir};
use jwm_ipc_transport::{read_frame_until, verify_same_user, write_all_with_timeout};
use serde::{Deserialize, Serialize};
use std::io::{self, BufReader, Read};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

const SETUP_TIMEOUT: Duration = Duration::from_secs(8);
const READY: u8 = 1;
const REQUEST_STARTUP: u8 = 2;
const STARTUP_ENABLED: u8 = 3;
const COMMITTED: u8 = 4;

/// A deliberate cancellation needs no error dialog. Other setup failures
/// have different recovery steps in the desktop manager.
#[derive(Debug)]
pub(super) enum End {
    Cancelled,
    Expired,
    Interrupted,
    ScreenBusy,
    WorkerUnavailable,
}

impl std::fmt::Display for End {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Cancelled => "Terminal pairing cancelled.",
            Self::Expired => "Terminal pairing timed out.",
            Self::Interrupted => "Terminal pairing ended before approval. Open a new invitation.",
            Self::ScreenBusy => "End desktop sharing before showing a terminal QR code. No need to revoke the existing desktop pairing.",
            Self::WorkerUnavailable => "Terminal service unavailable. Stop any previous share for these applications and check the phone route.",
        })
    }
}

impl std::error::Error for End {}

fn address() -> RemoteResult<SocketAddr> {
    let dir = current_remote_dir()?;
    let hash = device::digest(dir.as_os_str().as_bytes());
    let name = format!("jterm-enable-v1-{}-{hash}", unsafe { libc::geteuid() });
    Ok(SocketAddr::from_abstract_name(name.as_bytes())?)
}

fn route_id(route: &shared::Route) -> String {
    device::digest(format!(
        "{}\n{}\n{}\n{}",
        route.target.as_str(),
        route.authority,
        route.fingerprint,
        route.binding
    ))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    profile: Profile,
    route: String,
    previous: Option<String>,
}

pub(super) struct Pending {
    stream: UnixStream,
    route: String,
    previous: Option<String>,
}

impl Pending {
    pub(super) fn connect() -> RemoteResult<Option<(Profile, Self)>> {
        let stream = match UnixStream::connect_addr(&address()?) {
            Ok(stream) => stream,
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        verify_same_user(&stream)?;
        let mut reader = BufReader::new(stream);
        let frame = read_frame_until(&mut reader, 1024, Instant::now() + SETUP_TIMEOUT)?;
        let Request {
            profile,
            route,
            previous,
        } = serde_json::from_slice(&frame)?;
        profile.check()?;
        Ok(Some((
            profile,
            Self {
                stream: reader.into_inner(),
                route,
                previous,
            },
        )))
    }

    pub(super) fn invite(
        &mut self,
        route: &shared::Route,
        device: &device::Device,
    ) -> RemoteResult<()> {
        if self.route != route_id(route) {
            return Err("Phone route changed while enabling terminal access.".into());
        }
        if let Some(previous) = &self.previous
            && *previous != device.pairing_binding()?
        {
            return Err("The paused terminal browser changed. Review access again.".into());
        }
        let ticket = Zeroizing::new(format!("{}\n", device.ticket().unwrap_or_default()));
        write_all_with_timeout(&mut self.stream, ticket.as_bytes(), SETUP_TIMEOUT)?;
        // Do not register a new route if the window could not open or local
        // access was cancelled. Do not retain any setup socket after approval.
        self.stream.set_read_timeout(Some(SETUP_TIMEOUT))?;
        let mut ready = [0];
        self.stream
            .read_exact(&mut ready)
            .map_err(|_| End::Interrupted)?;
        if ready != [READY] {
            return Err("Terminal setup cancelled.".into());
        }
        self.stream.set_nonblocking(true)?;
        Ok(())
    }

    pub(super) fn check(&mut self) -> RemoteResult<()> {
        match self.stream.read(&mut [0]) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
            _ => Err("Terminal setup closed.".into()),
        }
    }

    // The local controller owns the systemd operation. Wait for it before
    // changing a retained pairing or handing out the first session token.
    pub(super) fn enable_startup(&mut self) -> RemoteResult<()> {
        self.check()?;
        self.stream.set_nonblocking(false)?;
        write_all_with_timeout(&mut self.stream, &[REQUEST_STARTUP], SETUP_TIMEOUT)?;
        self.stream.set_read_timeout(Some(SETUP_TIMEOUT))?;
        let mut reply = [0];
        self.stream.read_exact(&mut reply)?;
        if reply != [STARTUP_ENABLED] {
            return Err("Terminal startup was not enabled.".into());
        }
        self.stream.set_nonblocking(true)?;
        Ok(())
    }

    pub(super) fn done(&mut self) -> RemoteResult<()> {
        self.stream.set_nonblocking(false)?;
        write_all_with_timeout(&mut self.stream, &[COMMITTED], SETUP_TIMEOUT)?;
        Ok(())
    }
}

pub(super) struct Controller(UnixListener);

/// Return the remaining wait while the worker has not requested startup.
fn startup_wait(stream: &mut UnixStream, deadline: Instant) -> Result<Option<Duration>, End> {
    let mut answer = [0];
    let result = stream.read(&mut answer);
    // Both sides enforce the invitation deadline. If the worker expired
    // between GUI polls, its EOF is a timeout, not a network interruption.
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(End::Expired);
    }
    match result {
        Ok(1) if answer == [REQUEST_STARTUP] => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(Some(remaining)),
        _ => Err(End::Interrupted),
    }
}

impl Controller {
    pub(super) fn bind() -> RemoteResult<Self> {
        let listener = UnixListener::bind_addr(&address()?)?;
        listener.set_nonblocking(true)?;
        Ok(Self(listener))
    }

    fn accept(self) -> RemoteResult<UnixStream> {
        let until = Instant::now() + SETUP_TIMEOUT;
        while Instant::now() < until {
            match self.0.accept() {
                Ok((stream, _)) => {
                    if verify_same_user(&stream).is_ok() {
                        return Ok(stream);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(40));
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err("The terminal service did not start. Check its systemd user status.".into())
    }

    pub(super) fn wait(
        self,
        profile: &Profile,
        route: &shared::Route,
        pair_file: Option<PathBuf>,
        mut guard: LockGuard,
        previous: Option<String>,
    ) -> RemoteResult<()> {
        let mut stream = self.accept()?;
        let mut request = serde_json::to_vec(&Request {
            profile: profile.clone(),
            route: route_id(route),
            previous,
        })?;
        request.push(b'\n');
        write_all_with_timeout(&mut stream, &request, SETUP_TIMEOUT)?;
        let mut reader = BufReader::new(stream);
        let ticket = Zeroizing::new(
            read_frame_until(&mut reader, 64, Instant::now() + SETUP_TIMEOUT)
                .map_err(|_| End::WorkerUnavailable)?,
        );
        let mut stream = reader.into_inner();
        guard.check()?;
        let mut window = None;
        let deadline = Instant::now() + PAIR_WINDOW;
        if !ticket.is_empty() {
            if ticket.len() != 64 || !ticket.iter().all(u8::is_ascii_hexdigit) {
                return Err("Invalid terminal invitation.".into());
            }
            let url = Zeroizing::new(format!(
                "{}#pair={}",
                bookmark(&route.authority),
                std::str::from_utf8(&ticket)?
            ));
            if let Some(path) = pair_file {
                save_new(
                    &path,
                    &serde_json::json!({
                        "url":url.as_str(), "fingerprint":route.fingerprint
                    }),
                )?;
                eprintln!(
                    "Private 2-minute invitation written to {}. Remove it after pairing.",
                    path.display()
                );
            } else {
                let mut qr = PhoneWindow::new(
                    &url,
                    PhoneCode::SharedTerminals(""),
                    &route.fingerprint,
                    profile.input,
                    Some(&profile.name),
                    false,
                )
                .map_err(|error| {
                    if error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|e| e.kind() == io::ErrorKind::AlreadyExists)
                    {
                        End::ScreenBusy.into()
                    } else {
                        error
                    }
                })?;
                if !qr.poll(false, PAIR_WINDOW.as_secs(), 0)? {
                    return Err(End::Cancelled.into());
                }
                window = Some(qr);
            }
        }
        drop(ticket);
        write_all_with_timeout(&mut stream, &[READY], SETUP_TIMEOUT)?;
        stream.set_nonblocking(true)?;
        while let Some(remaining) = startup_wait(&mut stream, deadline)? {
            guard.check()?;
            if let Some(qr) = &mut window
                && !qr.poll(false, remaining.as_millis().div_ceil(1000) as u64, 0)?
            {
                return Err(End::Cancelled.into());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(End::Expired.into());
        }
        if let Some(qr) = &mut window
            && !qr.poll(false, remaining.as_millis().div_ceil(1000) as u64, 0)?
        {
            return Err(End::Cancelled.into());
        }
        drop(window);
        systemctl(&["enable", UNIT])?;
        guard.check()?;
        stream.set_nonblocking(false)?;
        write_all_with_timeout(&mut stream, &[STARTUP_ENABLED], SETUP_TIMEOUT)?;
        stream.set_read_timeout(Some(SETUP_TIMEOUT))?;
        let mut committed = [0];
        stream
            .read_exact(&mut committed)
            .map_err(|_| "Terminal service stopped before saving the pairing.")?;
        if committed != [COMMITTED] {
            return Err("Terminal setup did not finish.".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invitation_timeout_wins_over_worker_eof_or_a_late_request() {
        let (mut controller, mut worker) = UnixStream::pair().unwrap();
        controller.set_nonblocking(true).unwrap();
        let expired = Instant::now();
        let active = expired + PAIR_WINDOW;
        assert!(startup_wait(&mut controller, active).unwrap().is_some());
        write_all_with_timeout(&mut worker, &[REQUEST_STARTUP], SETUP_TIMEOUT).unwrap();
        assert!(startup_wait(&mut controller, active).unwrap().is_none());
        write_all_with_timeout(&mut worker, &[REQUEST_STARTUP], SETUP_TIMEOUT).unwrap();
        assert!(matches!(
            startup_wait(&mut controller, expired),
            Err(End::Expired)
        ));
        drop(worker);
        assert!(matches!(
            startup_wait(&mut controller, active),
            Err(End::Interrupted)
        ));
        assert!(matches!(
            startup_wait(&mut controller, expired),
            Err(End::Expired)
        ));
    }
}
