//! Optional terminal application on the existing automatic phone route.
//!
//! The relay still forwards TLS unchanged to the original desktop owner.
//! Only that owner parses browser headers and checks Host and Origin. A
//! separate process owns every terminal grant, terminal socket and PTY
//! operation. A desktop pairing cannot authorize terminal requests.
mod bridge;

use super::{
    access::Access,
    device::{self, Device, SavedPhone},
    http::Request,
    lock::LockGuard,
    session::Reply,
    terminal::Gateway,
    transport,
};
use bridge::{Channel, Endpoint, Role};
use jwm::remote::{RemoteResult, relay::RelayTarget};
use nix::poll::{PollFd, PollFlags, poll};
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn binding(access: &Access, authority: &str, fingerprint: &str) -> String {
    device::digest(format!(
        "jwm-jterm-v1\n{}\n{}\n{authority}\n{fingerprint}",
        access.target, access.binding
    ))
}

// Changing or removing a saved pairing must also end the independent
// terminal worker, even when the desktop has lost contact with the relay.
// Check the public identity again only when its private file changed, not
// on every keystroke. A file stamp is never used to enroll a browser.
struct RouteFiles {
    dir: PathBuf,
    certificate: Option<(u64, u64, i64, i64)>,
}

impl RouteFiles {
    fn validate(&mut self, route: &Route) -> RemoteResult<()> {
        let changed = "The saved JWM phone route changed. Review phone access.";
        let phone = SavedPhone::read(&self.dir).ok_or(changed)?;
        if !route.grant.matches(&phone)
            || super::authority(&phone.host, phone.port) != route.authority
        {
            return Err(changed.into());
        }
        let path = device::certificate_path(&self.dir, &phone.host);
        let meta = path.symlink_metadata().map_err(|_| changed)?;
        let stamp = (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec());
        if self.certificate != Some(stamp) {
            if device::digest(device::certificate(&phone)?) != route.fingerprint {
                return Err(changed.into());
            }
            self.certificate = Some(stamp);
        }
        Ok(())
    }
}

/// Public route identity. This object holds no desktop tokens or private key.
pub(super) struct Route {
    pub target: RelayTarget,
    pub authority: String,
    pub fingerprint: String,
    pub binding: String,
    grant: Access,
    normal: Option<UnixListener>,
}

impl Route {
    pub fn current() -> RemoteResult<Self> {
        Ok(Self::current_with_phone()?.0)
    }

    pub fn current_with_phone() -> RemoteResult<(Self, SavedPhone)> {
        let grant = super::access::read()?.ok_or("Enable automatic JWM phone access first.")?;
        let phone = grant
            .saved_phone()?
            .ok_or("Review the saved JWM phone route first.")?;
        Ok((Self::from_saved(&grant, &phone)?, phone))
    }

    fn from_saved(grant: &Access, phone: &SavedPhone) -> RemoteResult<Self> {
        let authority = super::authority(&phone.host, phone.port);
        let fingerprint = device::digest(device::certificate(phone)?);
        // Route hints are conveniences, not authority to change the origin.
        // Match the exact persisted TLS identity to the desktop grant.
        let device = Device::load(
            &device::directory(&phone.target)?,
            &phone.target,
            &authority,
            &fingerprint,
            phone.monitor.clone(),
            phone.control,
        )?;
        if !grant.matches(phone) || device.pairing_binding()? != grant.binding {
            return Err("The phone relay or certificate changed. Review phone access.".into());
        }
        Ok(Self {
            target: phone.target.clone(),
            binding: binding(grant, &authority, &fingerprint),
            authority,
            fingerprint,
            grant: grant.clone(),
            normal: None,
        })
    }

    pub fn probe(&self) -> RemoteResult<bool> {
        Ok(Endpoint::new(&self.binding, Role::Owner).present()?)
    }

    fn check_grant(&self) -> RemoteResult<()> {
        if !self.grant.current()? {
            return Err("The automatic JWM phone route is no longer enabled.".into());
        }
        Ok(())
    }

    /// Claim the unlocked route before publishing an invitation. A browser
    /// can open a freshly written link while the directory is still syncing.
    /// The worker still checks the grant and lock before acting on requests.
    pub fn reserve(mut self) -> RemoteResult<Self> {
        self.check_grant()?;
        let endpoint = Endpoint::new(&self.binding, Role::Unlocked);
        self.normal = Some(endpoint.listen().map_err(|error| {
            if error.kind() == io::ErrorKind::AddrInUse {
                io::Error::new(
                    error.kind(),
                    "A terminal share already uses this phone route",
                )
            } else {
                error
            }
        })?);
        Ok(self)
    }

    pub fn serve(
        self,
        gateway: Gateway,
        stop: &AtomicBool,
        allow_when_locked: bool,
    ) -> RemoteResult<()> {
        let result = self.run(gateway, stop, allow_when_locked);
        stop.store(true, Ordering::Release);
        result
    }

    fn run(
        &self,
        mut gateway: Gateway,
        stop: &AtomicBool,
        allow_when_locked: bool,
    ) -> RemoteResult<()> {
        let _signals = transport::ShareSignals::install()?;
        let mut files = RouteFiles {
            dir: device::directory(&self.target)?,
            certificate: None,
        };
        let normal = self
            .normal
            .as_ref()
            .ok_or("Missing terminal route reservation")?;
        let mut locked = None;
        let mut lock_guard = None;
        let mut last_unlock_check = None;
        let mut checked = None;
        let mut epoch = None;
        while !stop.load(Ordering::Acquire) && !transport::exit_requested() {
            if checked.is_none_or(|t: Instant| t.elapsed() >= Duration::from_millis(250)) {
                self.check_grant()?;
                files.validate(self)?;
                checked = Some(Instant::now());
            }
            // An unpaired invitation must close even with no incoming traffic.
            // A recent per-request check already covers this idle poll. With
            // DPMS off a second synchronous IPC call can take a full second.
            if !gateway.trusted()
                && last_unlock_check
                    .is_none_or(|t: Instant| t.elapsed() >= Duration::from_millis(250))
            {
                require_unlocked(&mut lock_guard)?;
                last_unlock_check = Some(Instant::now());
            }
            if !gateway.active()? {
                break;
            }
            // A second, distinct listener exists only after the owner has
            // opted in AND the browser has actually signed the enrollment.
            // A temporary PIN can never establish this listener.
            let allow_locked = allow_when_locked && gateway.trusted();
            if allow_locked && locked.is_none() {
                locked = Some(Endpoint::new(&self.binding, Role::Locked).listen()?);
            } else if !allow_locked {
                locked = None;
            }

            let Some(stream) = accept(normal, locked.as_ref())? else {
                continue;
            };
            let Ok((channel, incoming, request)) =
                Channel::read_request(stream, &self.authority, stop)
            else {
                // A presence check connects and immediately drops its end.
                continue;
            };
            // A desktop worker is replaced after lock/unlock or loss of the
            // relay. Preserve the valid login, retire the previous write view.
            if epoch.replace(incoming) != Some(incoming) {
                gateway.interrupted.store(true, Ordering::Release);
            }
            if !allow_locked {
                // Never use a previous check to authorize a new operation.
                if require_unlocked(&mut lock_guard).is_err() {
                    gateway.interrupted.store(true, Ordering::Release);
                    let _ = channel.respond(Reply::Status(423));
                    if !gateway.trusted() {
                        break;
                    }
                    continue;
                }
                last_unlock_check = Some(Instant::now());
            }
            if matches!(request.path.as_str(), "/pair" | "/input" | "/open") {
                files.validate(self)?;
            }
            if !gateway.active()? || stop.load(Ordering::Acquire) || transport::exit_requested() {
                break;
            }
            self.check_grant()?;
            let _ = channel.respond(gateway.handle(request));
        }
        Ok(())
    }
}

fn require_unlocked(guard: &mut Option<LockGuard>) -> RemoteResult<()> {
    if let Some(known) = guard {
        if let Err(error) = known.check() {
            *guard = None;
            return Err(error);
        }
    } else {
        *guard = Some(LockGuard::require_jwm()?);
    }
    Ok(())
}

fn accept(
    normal: &UnixListener,
    locked: Option<&UnixListener>,
) -> io::Result<Option<std::os::unix::net::UnixStream>> {
    let mut fds = [
        PollFd::new(normal.as_fd(), PollFlags::POLLIN),
        PollFd::new(locked.unwrap_or(normal).as_fd(), PollFlags::POLLIN),
    ];
    let count = if locked.is_some() { 2 } else { 1 };
    match poll(&mut fds[..count], 100u16) {
        Ok(0) | Err(nix::errno::Errno::EINTR) => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    for (fd, listener) in fds.iter().zip(std::iter::once(normal).chain(locked)) {
        if fd
            .revents()
            .is_some_and(|events| events.contains(PollFlags::POLLIN))
        {
            return match listener.accept() {
                Ok((stream, _)) => Ok(Some(stream)),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    Ok(None)
                }
                Err(error) => Err(error),
            };
        }
    }
    Err(io::Error::other("terminal control socket failed"))
}

/// Only the automatic desktop service can publish a shared route. Manual
/// shares, temporary LAN listeners and native terminal listeners are separate.
pub(super) struct Frontend {
    owner: UnixListener,
    backend: Endpoint,
    epoch: Mutex<u64>,
    pub interrupted: Arc<AtomicBool>,
}

impl Frontend {
    pub(super) fn open(
        access: &Access,
        authority: &str,
        fingerprint: &str,
        locked: bool,
    ) -> io::Result<Self> {
        let id = binding(access, authority, fingerprint);
        Ok(Self {
            owner: Endpoint::new(&id, Role::Owner).listen()?,
            backend: Endpoint::new(&id, if locked { Role::Locked } else { Role::Unlocked }),
            epoch: Mutex::new(rand::random()),
            interrupted: Arc::new(AtomicBool::new(false)),
        })
    }

    pub(super) fn poll(&self) {
        // Only a readiness marker. No data, method or caller-controlled
        // state is ever accepted on this endpoint.
        for _ in 0..8 {
            if self.owner.accept().is_err() {
                break;
            }
        }
    }

    pub(super) fn available(&self) -> bool {
        self.backend.present().unwrap_or(false)
    }

    pub(super) fn forward(&self, authority: &str, request: &Request, stop: &AtomicBool) -> Reply {
        // An input can be the first request on a reconnected link, before
        // the next owner poll. Consume the interruption here, serialized
        // with every worker snapshot, without locking over any I/O.
        let epoch = || {
            let mut epoch = self.epoch.lock().unwrap();
            if self.interrupted.swap(false, Ordering::AcqRel) {
                *epoch = epoch.wrapping_add(1);
            }
            *epoch
        };
        self.backend
            .forward(authority, epoch, request, stop)
            .unwrap_or_else(|error| {
                // A missing receiver is an unavailable application, never
                // a reason to redirect a request to the desktop handler.
                if error.kind() == io::ErrorKind::ConnectionRefused {
                    Reply::Status(404)
                } else {
                    Reply::Status(503)
                }
            })
    }
}

/// A locked desktop normally has no public listener. Only a separate, live
/// terminal worker with an explicitly approved locked-session grant can
/// reserve its route. Failures here must not change desktop access behavior.
pub(super) fn locked_endpoint(
    grant: &Access,
    phone: &SavedPhone,
) -> Option<impl Fn() -> bool + use<>> {
    let route = Route::from_saved(grant, phone).ok()?;
    let endpoint = Endpoint::new(&route.binding, Role::Locked);
    Some(move || endpoint.present().unwrap_or(false))
}

/// This owner has no desktop, lock keyboard, media, clipboard or browser
/// enrollment. It only monitors the original desktop grant and lock state.
pub(super) struct Locked {
    guard: LockGuard,
    device: Device,
    checked: Instant,
}

impl Locked {
    pub(super) fn new(
        mut guard: LockGuard,
        device: Device,
        frontend: &Frontend,
    ) -> RemoteResult<Self> {
        guard.require_session_lock(true)?;
        if !frontend.available() || !device.trusted() || device.join.is_some() {
            return Err("Waiting for the approved terminal worker.".into());
        }
        Ok(Self {
            guard,
            device,
            checked: Instant::now(),
        })
    }

    pub(super) fn active(&mut self, frontend: &Frontend) -> RemoteResult<bool> {
        if self.checked.elapsed() >= Duration::from_millis(500) {
            self.guard.require_session_lock(true)?;
            if !self.device.refresh()? || !frontend.available() {
                return Err("Locked terminal access ended.".into());
            }
            self.checked = Instant::now();
        }
        Ok(true)
    }
}
