use crate::backend::api::Backend;
use crate::jwm::WMArgEnum;
use libc::{SIG_DFL, SIGCHLD, setsid, sigaction, sigemptyset};
use log::{debug, error, info, warn};
use nix::errno::Errno;
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use super::Jwm;

pub(crate) const TRANSIENT_CHILD_HANDOFF_ENV: &str = "JWM_TRANSIENT_CHILD_HANDOFF_V1";
const TRANSIENT_CHILD_HANDOFF_VERSION: u32 = 1;
const MAX_TRANSIENT_CHILD_HANDOFF_BYTES: usize = 16 * 1024;
const MAX_TRANSIENT_CHILDREN: usize = 1024;
/// Backends without a SIGCHLD source still need to reap exact child handles,
/// but checking every live application on every animation/update tick turns
/// into `children * frame_rate` wait syscalls. One second keeps the fallback
/// bounded without making frame production the polling clock.
const TRANSIENT_CHILD_FALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(1);

fn files_session_enabled(environment: &crate::child_environment::ChildEnvironment) -> bool {
    let Ok(desktop) = environment.var("XDG_CURRENT_DESKTOP") else {
        return false;
    };
    // Nested udev sessions publish jwm to children but deliberately clear
    // the session bus to isolate them from the host desktop.
    desktop
        .split(':')
        .find(|name| !name.is_empty())
        .is_some_and(|name| name.eq_ignore_ascii_case("jwm"))
        && !environment
            .var_os("DBUS_SESSION_BUS_ADDRESS")
            .is_some_and(|address| address.is_empty())
}

fn files_session_defaults_command(
    environment: &crate::child_environment::ChildEnvironment,
) -> Option<Command> {
    if !files_session_enabled(environment) {
        return None;
    }
    let mut command = Command::new("jwm-files-default");
    command.arg("enable-jwm-session");
    environment.apply(&mut command);
    Some(command)
}

fn files_session_service_command(
    environment: &crate::child_environment::ChildEnvironment,
) -> Option<Command> {
    if !files_session_enabled(environment) {
        return None;
    }
    let mut command = Command::new("jwm-files");
    command.args([
        "--file-manager-service",
        "--jwm-session",
        &std::process::id().to_string(),
    ]);
    environment.apply(&mut command);
    Some(command)
}

fn transient_child_reap_next_wakeup(
    has_children: bool,
    last_reap_at: Option<Instant>,
    now: Instant,
) -> Option<Duration> {
    if !has_children {
        return None;
    }
    Some(last_reap_at.map_or(Duration::ZERO, |last| {
        TRANSIENT_CHILD_FALLBACK_POLL_INTERVAL.saturating_sub(now.saturating_duration_since(last))
    }))
}

fn transient_child_reap_is_due(force: bool, last_reap_at: Option<Instant>, now: Instant) -> bool {
    force
        || last_reap_at.is_none_or(|last| {
            now.saturating_duration_since(last) >= TRANSIENT_CHILD_FALLBACK_POLL_INTERVAL
        })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireTransientChildHandoff {
    version: u32,
    parent_pid: u32,
    pids: Vec<u32>,
}

/// Validated exact-PID ownership transferred across one same-process exec.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TransientChildRestartHandoff {
    parent_pid: u32,
    pids: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TransientChildHandoffError {
    PayloadTooLarge { bytes: usize },
    InvalidJson(String),
    UnsupportedVersion(u32),
    InvalidParentPid(u32),
    ParentPidMismatch { expected: u32, actual: u32 },
    TooManyChildren { children: usize },
    InvalidChildPid { index: usize, pid: u32 },
    DuplicateChildPid(u32),
}

impl fmt::Display for TransientChildHandoffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PayloadTooLarge { bytes } => write!(
                f,
                "transient-child restart handoff is {bytes} bytes (maximum {MAX_TRANSIENT_CHILD_HANDOFF_BYTES})"
            ),
            Self::InvalidJson(error) => {
                write!(f, "malformed transient-child restart handoff: {error}")
            }
            Self::UnsupportedVersion(version) => {
                write!(f, "unsupported transient-child handoff version {version}")
            }
            Self::InvalidParentPid(pid) => {
                write!(f, "invalid transient-child parent PID {pid}")
            }
            Self::ParentPidMismatch { expected, actual } => write!(
                f,
                "transient-child parent PID {actual} does not match this process {expected}"
            ),
            Self::TooManyChildren { children } => write!(
                f,
                "transient-child handoff has {children} PIDs (maximum {MAX_TRANSIENT_CHILDREN})"
            ),
            Self::InvalidChildPid { index, pid } => {
                write!(
                    f,
                    "invalid transient child PID {pid} at handoff entry {index}"
                )
            }
            Self::DuplicateChildPid(pid) => {
                write!(f, "duplicate transient child PID {pid} in restart handoff")
            }
        }
    }
}

impl std::error::Error for TransientChildHandoffError {}

impl TransientChildRestartHandoff {
    fn new(parent_pid: u32, pids: Vec<u32>) -> Result<Self, TransientChildHandoffError> {
        let wire = WireTransientChildHandoff {
            version: TRANSIENT_CHILD_HANDOFF_VERSION,
            parent_pid,
            pids,
        };
        validate_transient_child_handoff(&wire)?;
        Ok(Self {
            parent_pid: wire.parent_pid,
            pids: wire.pids,
        })
    }

    pub(crate) fn encode(&self) -> Result<String, TransientChildHandoffError> {
        let payload = serde_json::to_string(&WireTransientChildHandoff {
            version: TRANSIENT_CHILD_HANDOFF_VERSION,
            parent_pid: self.parent_pid,
            pids: self.pids.clone(),
        })
        .map_err(|error| TransientChildHandoffError::InvalidJson(error.to_string()))?;
        if payload.len() > MAX_TRANSIENT_CHILD_HANDOFF_BYTES {
            return Err(TransientChildHandoffError::PayloadTooLarge {
                bytes: payload.len(),
            });
        }
        Ok(payload)
    }

    pub(crate) fn decode_for_parent_pid(
        payload: &str,
        expected_parent_pid: u32,
    ) -> Result<Self, TransientChildHandoffError> {
        if payload.len() > MAX_TRANSIENT_CHILD_HANDOFF_BYTES {
            return Err(TransientChildHandoffError::PayloadTooLarge {
                bytes: payload.len(),
            });
        }
        let wire: WireTransientChildHandoff = serde_json::from_str(payload)
            .map_err(|error| TransientChildHandoffError::InvalidJson(error.to_string()))?;
        validate_transient_child_handoff(&wire)?;
        if wire.parent_pid != expected_parent_pid {
            return Err(TransientChildHandoffError::ParentPidMismatch {
                expected: expected_parent_pid,
                actual: wire.parent_pid,
            });
        }
        Ok(Self {
            parent_pid: wire.parent_pid,
            pids: wire.pids,
        })
    }
}

fn validate_transient_child_handoff(
    wire: &WireTransientChildHandoff,
) -> Result<(), TransientChildHandoffError> {
    if wire.version != TRANSIENT_CHILD_HANDOFF_VERSION {
        return Err(TransientChildHandoffError::UnsupportedVersion(wire.version));
    }
    if wire.parent_pid == 0 || wire.parent_pid > i32::MAX as u32 {
        return Err(TransientChildHandoffError::InvalidParentPid(
            wire.parent_pid,
        ));
    }
    if wire.pids.len() > MAX_TRANSIENT_CHILDREN {
        return Err(TransientChildHandoffError::TooManyChildren {
            children: wire.pids.len(),
        });
    }

    let mut seen = HashSet::with_capacity(wire.pids.len());
    for (index, &pid) in wire.pids.iter().enumerate() {
        if pid == 0 || pid > i32::MAX as u32 || pid == wire.parent_pid {
            return Err(TransientChildHandoffError::InvalidChildPid { index, pid });
        }
        if !seen.insert(pid) {
            return Err(TransientChildHandoffError::DuplicateChildPid(pid));
        }
    }
    Ok(())
}

/// Owns only fire-and-forget children explicitly launched by JWM.
///
/// Keeping the `Child` handles makes reaping backend-neutral and prevents a
/// broad `waitpid(-1, ...)` from consuming exit status owned by bars, ffmpeg,
/// or another subsystem.
#[derive(Debug, Default)]
pub(crate) struct TransientChildSupervisor {
    children: Vec<Child>,
    /// Children inherited across `exec`. They remain exact children of the
    /// unchanged JWM process PID, but stable Rust cannot reconstruct `Child`.
    inherited_pids: Vec<u32>,
    /// Last exact-PID reap pass. SIGCHLD bypasses this throttle; it only limits
    /// the backend-neutral insurance poll used by ordinary update ticks.
    last_reap_at: Option<Instant>,
}

impl TransientChildSupervisor {
    fn next_reap_wakeup(&self, now: Instant) -> Option<Duration> {
        transient_child_reap_next_wakeup(
            !self.children.is_empty() || !self.inherited_pids.is_empty(),
            self.last_reap_at,
            now,
        )
    }

    fn supervise(&mut self, child: Child) {
        if self.children.is_empty() && self.inherited_pids.is_empty() {
            // A newly non-empty supervisor gets one prompt insurance poll even
            // if it was empty for less than the fallback interval.
            self.last_reap_at = None;
        }
        self.children.push(child);
    }

    fn restart_handoff(
        &self,
        parent_pid: u32,
    ) -> Result<TransientChildRestartHandoff, TransientChildHandoffError> {
        let pids = self
            .children
            .iter()
            .map(Child::id)
            .chain(self.inherited_pids.iter().copied())
            .collect();
        TransientChildRestartHandoff::new(parent_pid, pids)
    }

    fn install_restart_handoff(
        &mut self,
        handoff: TransientChildRestartHandoff,
        current_pid: u32,
    ) -> Result<(), TransientChildHandoffError> {
        if handoff.parent_pid != current_pid {
            return Err(TransientChildHandoffError::ParentPidMismatch {
                expected: current_pid,
                actual: handoff.parent_pid,
            });
        }

        let owned: HashSet<_> = self.children.iter().map(Child::id).collect();
        for pid in handoff.pids {
            if !owned.contains(&pid) && !self.inherited_pids.contains(&pid) {
                self.inherited_pids.push(pid);
            }
        }
        if !self.inherited_pids.is_empty() && self.children.is_empty() {
            self.last_reap_at = None;
        }
        Ok(())
    }

    fn reap_exited_if_due(&mut self, now: Instant) -> Vec<u32> {
        self.reap_exited_at(now, false)
    }

    fn reap_exited_immediately(&mut self) -> Vec<u32> {
        self.reap_exited_at(Instant::now(), true)
    }

    fn reap_exited_at(&mut self, now: Instant, force: bool) -> Vec<u32> {
        if self.children.is_empty() && self.inherited_pids.is_empty() {
            self.last_reap_at = None;
            return Vec::new();
        }
        if !transient_child_reap_is_due(force, self.last_reap_at, now) {
            return Vec::new();
        }

        self.last_reap_at = Some(now);
        let retired = self.reap_exited();
        if self.children.is_empty() && self.inherited_pids.is_empty() {
            self.last_reap_at = None;
        }
        retired
    }

    /// Reap exited children through their owning handles and return every PID
    /// whose handle was retired. A status-query error also retires the handle:
    /// without a usable owner handle, retrying forever would retain stale PIDs.
    fn reap_exited(&mut self) -> Vec<u32> {
        let mut retired = Vec::new();
        self.children.retain_mut(|child| {
            let pid = child.id();
            match child.try_wait() {
                Ok(None) => true,
                Ok(Some(status)) => {
                    info!("Transient child {pid} exited with status {status}");
                    retired.push(pid);
                    false
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => true,
                Err(error) => {
                    warn!("Could not query transient child {pid}: {error}; retiring its handle");
                    retired.push(pid);
                    false
                }
            }
        });

        self.inherited_pids.retain(|&raw_pid| {
            let pid = Pid::from_raw(raw_pid as i32);
            match waitpid(pid, Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::StillAlive) => true,
                Ok(WaitStatus::Exited(_, status)) => {
                    info!("Inherited transient child {raw_pid} exited with status {status}");
                    retired.push(raw_pid);
                    false
                }
                Ok(WaitStatus::Signaled(_, signal, _)) => {
                    info!("Inherited transient child {raw_pid} exited on signal {signal}");
                    retired.push(raw_pid);
                    false
                }
                Ok(_) => true,
                Err(Errno::EINTR) => true,
                Err(Errno::ECHILD) => {
                    warn!(
                        "Inherited transient PID {raw_pid} is no longer a child; retiring exact-PID ownership"
                    );
                    retired.push(raw_pid);
                    false
                }
                Err(error) => {
                    warn!("Could not reap inherited transient child {raw_pid}: {error}");
                    true
                }
            }
        });
        retired
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.children.is_empty() && self.inherited_pids.is_empty()
    }
}

impl Jwm {
    pub(crate) fn start_files_session_defaults(&mut self, backend: &dyn Backend) {
        let environment = backend.child_environment();
        for (label, command) in [
            (
                "session defaults",
                files_session_defaults_command(&environment),
            ),
            (
                "session folder service",
                files_session_service_command(&environment),
            ),
        ] {
            let Some(mut command) = command else {
                continue;
            };
            Self::setup_smithay_child_env(&mut command, backend);
            command
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::inherit());
            Self::apply_child_pre_exec(&mut command);
            match command.spawn() {
                Ok(child) => self.supervise_transient_child(child),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    debug!("JWM Files {label} is unavailable");
                }
                Err(error) => warn!("Could not start JWM Files {label}: {error}"),
            }
        }
    }

    pub(crate) fn transient_child_next_wakeup(&self, now: Instant) -> Option<Duration> {
        self.transient_children.next_reap_wakeup(now)
    }

    fn is_smithay_backend(backend: &dyn Backend) -> bool {
        #[allow(unused_mut)]
        let mut is_smithay = Self::is_udev_backend(backend);
        #[cfg(feature = "backend-wayland-nested")]
        {
            is_smithay = is_smithay
                || backend
                    .as_any()
                    .is::<crate::backend::wayland_x11::backend::WaylandX11Backend>()
                || backend
                    .as_any()
                    .is::<crate::backend::wayland_winit::backend::WaylandWinitBackend>();
        }
        is_smithay
    }

    /// Returns `true` if `backend` is the udev/KMS backend (no Xwayland, no X11 DISPLAY).
    pub(super) fn is_udev_backend(backend: &dyn Backend) -> bool {
        #[cfg(feature = "backend-wayland-udev")]
        {
            backend
                .as_any()
                .is::<crate::backend::wayland_udev::backend::UdevBackend>()
        }
        #[cfg(not(feature = "backend-wayland-udev"))]
        {
            let _ = backend;
            false
        }
    }

    /// Set Wayland-related environment variables on a child `Command` so that
    /// toolkits can connect to this compositor.  When running the udev backend
    /// we propagate the XWayland DISPLAY so X11 apps can connect.
    pub(super) fn setup_smithay_child_env(command: &mut Command, backend: &dyn Backend) {
        let environment = backend.child_environment();
        environment.apply(command);
        // Share the session's Xcursor theme/size with every launched client so
        // its *own* windows use the same pointer. On X11 the WM cannot re-cursor
        // a client's content window; libXcursor in the client reads these env
        // vars (or the root RESOURCE_MANAGER the XCB backend also publishes).
        // Idempotent on Wayland, where the session env already carries them.
        let (cursor_theme, cursor_size) = crate::config::CONFIG.load().resolved_cursor();
        command.env("XCURSOR_THEME", &cursor_theme);
        command.env("XCURSOR_SIZE", cursor_size.to_string());

        if Self::is_smithay_backend(backend) {
            if let Ok(v) = environment.var("WAYLAND_DISPLAY") {
                command.env("WAYLAND_DISPLAY", &v);
            }
            if let Ok(v) = std::env::var("XDG_RUNTIME_DIR") {
                command.env("XDG_RUNTIME_DIR", &v);
            }
            if environment.var_os("XDG_SESSION_TYPE").is_none() {
                command.env("XDG_SESSION_TYPE", "wayland");
            }
            command.env(
                "XDG_CURRENT_DESKTOP",
                environment
                    .var("XDG_CURRENT_DESKTOP")
                    .unwrap_or_else(|_| "jwm".to_string()),
            );
            command.env(
                "XDG_SESSION_DESKTOP",
                environment
                    .var("XDG_SESSION_DESKTOP")
                    .unwrap_or_else(|_| "jwm".to_string()),
            );
            command.env(
                "DESKTOP_SESSION",
                environment
                    .var("DESKTOP_SESSION")
                    .unwrap_or_else(|_| "jwm".to_string()),
            );
            if std::env::var_os("WINIT_UNIX_BACKEND").is_none() {
                command.env("WINIT_UNIX_BACKEND", "wayland");
            }
        }
        if Self::is_udev_backend(backend) {
            // With XWayland running, DISPLAY is set to e.g. ":0" and is valid.
            // Propagate it so X11 apps can connect via XWayland.
            if let Ok(display) = environment.var("DISPLAY") {
                command.env("DISPLAY", &display);
            }
            // In nested mode (JWM running inside another Wayland compositor),
            // backend.rs overrides DBUS_SESSION_BUS_ADDRESS in the child session
            // environment so children don't reach the parent compositor's session bus
            // (gnome-terminal-server in the parent would steal the window).
            // In primary-session mode (launched from a login manager), the env
            // var holds the real session bus address that children actually need.
            // Propagate the effective child session value: if empty, isolate; if set,
            // let children use it (e.g. gnome-terminal-server activation).
            let dbus_addr = environment
                .var("DBUS_SESSION_BUS_ADDRESS")
                .unwrap_or_default();
            if dbus_addr.is_empty() {
                command.env("DBUS_SESSION_BUS_ADDRESS", "");
                // GTK4 apps block indefinitely on IBus/fcitx5 D-Bus negotiation
                // when a bus is reachable. Only suppress IM in nested/no-bus mode.
                command.env("GTK_IM_MODULE", "none");
                command.env("QT_IM_MODULE", "none");
                command.env("XMODIFIERS", "");
            }
            // In unprivileged DRM sessions the GTK4 GSK GL renderer uses EGL
            // to render into wl_egl_window buffers (DMA-buf or wl_drm), but
            // jwm in nested/unprivileged mode can't complete the DMA-buf
            // feedback exchange, so those buffers contain zero pixels (black).
            // GSK_RENDERER=cairo forces CPU Cairo rendering into plain wl_shm
            // buffers which always contain correct content regardless of DRM
            // master status.  Disable vulkan+dmabuf to prevent feedback hangs.
            // NOTE: GTK4 apps here run with GDK paths for Vulkan/DMABuf disabled
            // while `GSK_RENDERER=cairo` forces the fallback Cairo+wl_shm path.
            // GTK3 apps (e.g. terminator/VTE) may use GL via wl_egl_window which
            // also produces DMA-buf buffers with zero pixels in unprivileged mode.
            // GDK_GL=disable turns off the GL renderer in GTK3 so it falls back
            // to Cairo wl_shm, which always has correct pixel content.
            //
            // These are defaults, not policy: a value the user set (for
            // example `GSK_RENDERER=ngl` to get GPU rendering back) is kept,
            // as the bar's launcher already does.
            for (name, value) in udev_gtk_render_defaults(|name| environment.var_os(name)) {
                command.env(name, value);
            }
        }
    }

    /// Apply common child-process isolation: `setsid()`, restore the
    /// `SIGCHLD` default disposition and unblock `SIGCHLD`
    /// ([`crate::external_command::unblock_sigchld_in_child`]).
    pub(super) fn apply_child_pre_exec(command: &mut Command) {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(move || {
                setsid();
                let mut sa: sigaction = std::mem::zeroed();
                sigemptyset(&mut sa.sa_mask);
                sa.sa_flags = 0;
                sa.sa_sigaction = SIG_DFL;
                sigaction(SIGCHLD, &sa, std::ptr::null_mut());
                Ok(())
            });
        }
        // Registered after the hook above, so it runs after it.
        crate::external_command::unblock_sigchld_in_child(command);
    }

    pub(crate) fn spawn(
        &mut self,
        _backend: &mut dyn Backend,
        arg: &WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        info!("[spawn]");

        if matches!(arg, WMArgEnum::StringVec(v) if v.first().is_some_and(|s| s == "jwm-launcher"))
        {
            return self.app_launcher(_backend, &WMArgEnum::Int(0));
        }

        let mut mut_arg: WMArgEnum = arg.clone();
        if let WMArgEnum::StringVec(ref mut v) = mut_arg {
            info!("[spawn] spawning command: {:?}", v);

            let Some(program) = v.first().filter(|program| !program.trim().is_empty()) else {
                return Err("spawn requires a non-empty command program".into());
            };
            let mut command = Command::new(program);
            command.args(&v[1..]);

            Self::setup_smithay_child_env(&mut command, _backend);

            // Redirect child stderr to /tmp/jwm-{name}-stderr.log so Python
            // exceptions and other error output survive when JWM runs as daemon.
            let cmd_name = std::path::Path::new(program)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("child");
            let stderr_path = format!("/tmp/jwm-{}-stderr.log", cmd_name);
            let stderr_file = open_child_stderr_log(std::path::Path::new(&stderr_path))
                .map_or_else(std::process::Stdio::inherit, std::process::Stdio::from);

            command
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::inherit())
                .stderr(stderr_file);

            Self::apply_child_pre_exec(&mut command);

            match command.spawn() {
                Ok(child) => {
                    let pid = child.id();
                    debug!("[spawn] successfully spawned process with PID: {}", pid);
                    self.supervise_transient_child(child);
                }
                Err(e) => {
                    error!("[spawn] failed to spawn command {:?}: {}", v, e);
                    return Err(e.into());
                }
            }
        }

        Ok(())
    }

    /// Register a JWM-owned fire-and-forget child for backend-neutral reaping.
    pub(crate) fn supervise_transient_child(&mut self, child: Child) {
        // Every window this child (or its descendants) maps is the user's
        // explicit doing at the pointer's monitor/tag, not a candidate for
        // the closed-placement memory.
        self.note_jwm_launch(child.id(), Instant::now());
        self.transient_children.supervise(child);
    }
}

/// Open a launched application's stderr log the way the `/sys` probes open
/// theirs: never follow a symlink, never block, and hand the child nothing
/// but a regular file of this user's. `/tmp` is world-writable and the name
/// follows from the keybindings, so a FIFO planted there would otherwise
/// park the compositor thread in `open(2)` until a reader appeared, and a
/// symlink would append the child's stderr wherever it pointed. Anything
/// untrusted means the child inherits JWM's stderr instead.
///
/// The log is also kept private and bounded: a second hard link (planted
/// while `protected_hardlinks` is off) is refused, an existing file is put
/// back to 0600, and one that grew past `MAX_CHILD_STDERR_LOG_BYTES` — a
/// browser's GPU chatter can write megabytes, and on a tmpfs `/tmp` that is
/// RAM held for the whole uptime — is emptied before the next launch appends.
fn open_child_stderr_log(path: &std::path::Path) -> Option<std::fs::File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !(metadata.is_file()
        && metadata.uid() == unsafe { libc::geteuid() }
        && metadata.nlink() == 1)
    {
        return None;
    }
    if metadata.mode() & 0o7777 != 0o600 {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .ok()?;
    }
    if metadata.len() > MAX_CHILD_STDERR_LOG_BYTES {
        file.set_len(0).ok()?;
    }
    Some(file)
}

/// Size at which a launched application's stderr log is emptied on the next
/// launch.
const MAX_CHILD_STDERR_LOG_BYTES: u64 = 4 * 1024 * 1024;

impl Jwm {
    /// Capture every still-owned transient PID before dropping this `Jwm` for
    /// an exec restart. `exec` preserves the process PID and child relation,
    /// allowing the replacement supervisor to reap each PID exactly.
    pub(crate) fn capture_transient_child_restart_handoff(
        &mut self,
    ) -> Result<TransientChildRestartHandoff, TransientChildHandoffError> {
        self.reap_transient_children_immediately();
        self.transient_children.restart_handoff(std::process::id())
    }

    /// Install a validated same-process restart handoff. This is also used by
    /// the in-process fallback after `exec` fails and the old `Jwm` is gone.
    pub(crate) fn install_transient_child_restart_handoff(
        &mut self,
        handoff: TransientChildRestartHandoff,
    ) -> Result<(), TransientChildHandoffError> {
        self.transient_children
            .install_restart_handoff(handoff, std::process::id())
    }

    fn retire_exited_transient_children(&mut self, exited: Vec<u32>) {
        for pid in exited {
            // Scratchpad spawns share this supervisor. If one dies before its
            // window maps, release the pending-name gate immediately.
            self.remove_exited_pending_scratchpad(pid);
        }
    }

    /// Backend-neutral insurance poll. Ordinary update ticks may call this as
    /// often as they like; exact child status is queried at most once a second.
    pub(super) fn poll_transient_children(&mut self, now: Instant) {
        let exited = self.transient_children.reap_exited_if_due(now);
        self.retire_exited_transient_children(exited);
    }

    /// Immediate exact-PID reap for SIGCHLD and restart handoff boundaries.
    pub(super) fn reap_transient_children_immediately(&mut self) {
        let exited = self.transient_children.reap_exited_immediately();
        self.retire_exited_transient_children(exited);
    }
}

/// The GTK rendering defaults a wayland-udev child gets, leaving out every
/// variable the child environment already sets.
fn udev_gtk_render_defaults(
    existing: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<(&'static str, &'static str)> {
    [
        ("GSK_RENDERER", "cairo"),
        ("GDK_DISABLE", "vulkan,dmabuf"),
        ("GDK_GL", "disable"),
    ]
    .into_iter()
    .filter(|(name, _)| existing(name).is_none())
    .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn files_defaults_follow_the_primary_effective_desktop_and_session_bus() {
        use crate::child_environment::ChildEnvironment;
        use std::ffi::OsStr;

        let environment = ChildEnvironment::default();
        environment.set("DBUS_SESSION_BUS_ADDRESS", "unix:path=/private/session-bus");
        environment.set("WAYLAND_DISPLAY", "jwm-private-wayland");
        for desktop in ["jwm", "JWM", ":JWM:GNOME", "jwm:GNOME"] {
            environment.set("XDG_CURRENT_DESKTOP", desktop);
            let command = super::files_session_defaults_command(&environment).unwrap();
            assert_eq!(command.get_program(), OsStr::new("jwm-files-default"));
            assert_eq!(
                command.get_args().collect::<Vec<_>>(),
                [OsStr::new("enable-jwm-session")]
            );
            assert!(command.get_envs().any(|(name, value)| {
                name == "WAYLAND_DISPLAY" && value == Some(OsStr::new("jwm-private-wayland"))
            }));
            let service = super::files_session_service_command(&environment).unwrap();
            let pid = std::process::id().to_string();
            assert_eq!(service.get_program(), OsStr::new("jwm-files"));
            assert_eq!(
                service.get_args().collect::<Vec<_>>(),
                [
                    OsStr::new("--file-manager-service"),
                    OsStr::new("--jwm-session"),
                    OsStr::new(&pid),
                ]
            );
            assert!(service.get_envs().any(|(name, value)| {
                name == "DBUS_SESSION_BUS_ADDRESS"
                    && value == Some(OsStr::new("unix:path=/private/session-bus"))
            }));
            assert!(service.get_envs().any(|(name, value)| {
                name == "WAYLAND_DISPLAY" && value == Some(OsStr::new("jwm-private-wayland"))
            }));
        }
        for desktop in ["", "GNOME", "GNOME:JWM", "jwm-other", "other-jwm"] {
            environment.set("XDG_CURRENT_DESKTOP", desktop);
            assert!(super::files_session_defaults_command(&environment).is_none());
            assert!(super::files_session_service_command(&environment).is_none());
        }
        environment.set("XDG_CURRENT_DESKTOP", "jwm");
        environment.set("DBUS_SESSION_BUS_ADDRESS", "");
        assert!(super::files_session_defaults_command(&environment).is_none());
        assert!(super::files_session_service_command(&environment).is_none());
        environment.remove("XDG_CURRENT_DESKTOP");
        assert!(super::files_session_defaults_command(&environment).is_none());
        assert!(super::files_session_service_command(&environment).is_none());
    }

    #[test]
    fn udev_gtk_overrides_respect_user_choice() {
        let none = super::udev_gtk_render_defaults(|_| None);
        assert_eq!(
            none,
            [
                ("GSK_RENDERER", "cairo"),
                ("GDK_DISABLE", "vulkan,dmabuf"),
                ("GDK_GL", "disable")
            ]
        );
        let user = super::udev_gtk_render_defaults(|name| {
            (name == "GSK_RENDERER").then(|| std::ffi::OsString::from("ngl"))
        });
        assert_eq!(
            user,
            [("GDK_DISABLE", "vulkan,dmabuf"), ("GDK_GL", "disable")]
        );
    }

    use super::*;
    use crate::external_command::test_support::{
        SigchldBlockedOnThisThread, status_blocks_sigchld,
    };
    use std::process::Stdio;

    /// `cat <path>` prepared by `prepare` and spawned from a thread that
    /// blocks SIGCHLD the way the event loop does; its stdout. `cat` is
    /// exec'd straight from the pre-exec child, so `/proc/self` is it.
    fn cat_from_a_sigchld_blocking_thread(path: &str, prepare: fn(&mut Command)) -> String {
        let _blocked = SigchldBlockedOnThisThread::new();

        let mut command = Command::new("cat");
        command.arg(path).stdin(Stdio::null());
        prepare(&mut command);
        let output = command.output().expect("run cat");
        assert!(output.status.success());
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Regression: std inherits the forking thread's signal mask into the
    /// child, and the event loop runs with SIGCHLD blocked, so every app JWM
    /// launched started with SIGCHLD blocked. The shared pre-exec unblocks
    /// it.
    #[test]
    fn launched_children_start_with_sigchld_unblocked() {
        let status =
            cat_from_a_sigchld_blocking_thread("/proc/self/status", Jwm::apply_child_pre_exec);
        assert!(
            !status_blocks_sigchld(&status),
            "the launched child still blocks SIGCHLD:\n{status}"
        );
    }

    /// The mask-only hook the status bar, session, idle and helper spawns
    /// share: SIGCHLD unblocked, but the child stays in JWM's session (no
    /// `setsid`), which those spawns rely on.
    #[test]
    fn sigchld_unblock_alone_keeps_the_session() {
        let status = cat_from_a_sigchld_blocking_thread(
            "/proc/self/status",
            crate::external_command::unblock_sigchld_in_child,
        );
        assert!(
            !status_blocks_sigchld(&status),
            "the child still blocks SIGCHLD:\n{status}"
        );

        // `/proc/<pid>/stat`: "pid (comm) state ppid pgrp session ...".
        let stat = cat_from_a_sigchld_blocking_thread(
            "/proc/self/stat",
            crate::external_command::unblock_sigchld_in_child,
        );
        let child_session: i32 = stat
            .rsplit_once(')')
            .and_then(|(_, fields)| fields.split_whitespace().nth(3))
            .and_then(|field| field.parse().ok())
            .expect("a session field");
        assert_eq!(child_session, unsafe { libc::getsid(0) });
    }

    #[test]
    fn child_stderr_log_is_private_bounded_and_refuses_hard_links() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "jwm-child-stderr-bound-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&root).unwrap();

        let grown = root.join("grown.log");
        let file = std::fs::File::create(&grown).unwrap();
        file.set_len(MAX_CHILD_STDERR_LOG_BYTES + 1).unwrap();
        drop(file);
        std::fs::set_permissions(&grown, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(open_child_stderr_log(&grown).is_some());
        let metadata = std::fs::metadata(&grown).unwrap();
        assert_eq!(metadata.len(), 0, "an oversized log is emptied");
        assert_eq!(metadata.permissions().mode() & 0o7777, 0o600);

        let small = root.join("small.log");
        std::fs::write(&small, "kept").unwrap();
        assert!(open_child_stderr_log(&small).is_some());
        assert_eq!(std::fs::read_to_string(&small).unwrap(), "kept");

        let victim = root.join("victim.log");
        std::fs::write(&victim, "unchanged").unwrap();
        let link = root.join("hardlink.log");
        std::fs::hard_link(&victim, &link).unwrap();
        assert!(open_child_stderr_log(&link).is_none());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "unchanged");

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn child_stderr_log_never_blocks_on_a_fifo_or_follows_a_symlink() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("jwm-child-stderr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // A FIFO with no reader: a blocking open would never return.
        let fifo = root.join("fifo.log");
        let c_fifo = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let started = Instant::now();
        assert!(open_child_stderr_log(&fifo).is_none());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "opening a planted FIFO blocked the caller"
        );

        // A symlink to somebody else's file: not followed.
        let victim = root.join("victim.log");
        std::fs::write(&victim, "unchanged").unwrap();
        let link = root.join("link.log");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        assert!(open_child_stderr_log(&link).is_none());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "unchanged");

        // A regular file is created private and accepted.
        let log = root.join("app.log");
        assert!(open_child_stderr_log(&log).is_some());
        assert_eq!(
            std::fs::metadata(&log).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(open_child_stderr_log(&log).is_some());

        let _ = std::fs::remove_dir_all(&root);
    }

    fn wait_until_reaped(supervisor: &mut TransientChildSupervisor) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !supervisor.is_empty() && Instant::now() < deadline {
            supervisor.reap_exited();
            if !supervisor.is_empty() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn wait_until_zombie(pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| {
                    stat.rsplit_once(") ")
                        .and_then(|(_, suffix)| suffix.chars().next())
                });
            if state == Some('Z') {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("child {pid} did not become a zombie before the deadline");
    }

    #[test]
    fn fallback_reap_is_rate_limited_but_a_signal_forces_an_immediate_pass() {
        let start = Instant::now();
        assert_eq!(transient_child_reap_next_wakeup(false, None, start), None);
        assert_eq!(
            transient_child_reap_next_wakeup(true, None, start),
            Some(Duration::ZERO)
        );
        assert_eq!(
            transient_child_reap_next_wakeup(
                true,
                Some(start),
                start + TRANSIENT_CHILD_FALLBACK_POLL_INTERVAL - Duration::from_nanos(1),
            ),
            Some(Duration::from_nanos(1))
        );
        assert_eq!(
            transient_child_reap_next_wakeup(
                true,
                Some(start),
                start + TRANSIENT_CHILD_FALLBACK_POLL_INTERVAL,
            ),
            Some(Duration::ZERO)
        );
        assert_eq!(
            transient_child_reap_next_wakeup(true, Some(start + Duration::from_secs(2)), start),
            Some(TRANSIENT_CHILD_FALLBACK_POLL_INTERVAL)
        );
        assert!(transient_child_reap_is_due(false, None, start));
        assert!(!transient_child_reap_is_due(
            false,
            Some(start),
            start + TRANSIENT_CHILD_FALLBACK_POLL_INTERVAL - Duration::from_millis(1),
        ));
        assert!(transient_child_reap_is_due(
            false,
            Some(start),
            start + TRANSIENT_CHILD_FALLBACK_POLL_INTERVAL,
        ));
        assert!(transient_child_reap_is_due(
            true,
            Some(start),
            start + Duration::from_millis(1),
        ));
        assert!(!transient_child_reap_is_due(
            false,
            Some(start + TRANSIENT_CHILD_FALLBACK_POLL_INTERVAL),
            start,
        ));
    }

    #[test]
    fn fallback_reap_retires_an_exit_at_the_next_one_second_boundary() {
        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let child_stdin = child.stdin.take().unwrap();
        let mut supervisor = TransientChildSupervisor::default();
        supervisor.supervise(child);

        let start = Instant::now();
        assert!(supervisor.reap_exited_if_due(start).is_empty());
        drop(child_stdin);
        wait_until_zombie(pid);

        let just_before = start + TRANSIENT_CHILD_FALLBACK_POLL_INTERVAL - Duration::from_millis(1);
        assert!(supervisor.reap_exited_if_due(just_before).is_empty());
        assert!(!supervisor.is_empty());

        assert_eq!(
            supervisor.reap_exited_if_due(start + TRANSIENT_CHILD_FALLBACK_POLL_INTERVAL),
            [pid]
        );
        assert!(supervisor.is_empty());
        assert_eq!(
            waitpid(Pid::from_raw(pid as i32), Some(WaitPidFlag::WNOHANG)),
            Err(Errno::ECHILD)
        );
    }

    #[test]
    fn transient_true_is_removed_and_reaped_via_its_child_handle() {
        let child = Command::new("/bin/true").spawn().unwrap();
        let pid = child.id();
        let mut supervisor = TransientChildSupervisor::default();
        supervisor.supervise(child);

        wait_until_reaped(&mut supervisor);

        assert!(supervisor.is_empty());
        assert_eq!(
            waitpid(Pid::from_raw(pid as i32), Some(WaitPidFlag::WNOHANG)),
            Err(Errno::ECHILD)
        );
    }

    #[test]
    fn long_lived_child_handoff_reaps_after_old_supervisor_is_dropped() {
        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let child_stdin = child.stdin.take().unwrap();
        let mut old = TransientChildSupervisor::default();
        old.supervise(child);

        let handoff = old.restart_handoff(std::process::id()).unwrap();
        let payload = handoff.encode().unwrap();
        let decoded =
            TransientChildRestartHandoff::decode_for_parent_pid(&payload, std::process::id())
                .unwrap();
        drop(old);

        let mut replacement = TransientChildSupervisor::default();
        replacement
            .install_restart_handoff(decoded, std::process::id())
            .unwrap();
        drop(child_stdin);
        wait_until_reaped(&mut replacement);

        assert!(replacement.is_empty());
        assert_eq!(
            waitpid(Pid::from_raw(pid as i32), Some(WaitPidFlag::WNOHANG)),
            Err(Errno::ECHILD)
        );
    }

    #[test]
    fn transient_handoff_payload_is_versioned_bounded_and_pid_scoped() {
        let handoff = TransientChildRestartHandoff::new(8123, vec![9001, 9002]).unwrap();
        let payload = handoff.encode().unwrap();

        assert_eq!(
            TransientChildRestartHandoff::decode_for_parent_pid(&payload, 8123).unwrap(),
            handoff
        );
        assert!(matches!(
            TransientChildRestartHandoff::decode_for_parent_pid(&payload, 8124),
            Err(TransientChildHandoffError::ParentPidMismatch { .. })
        ));

        let wrong_version = serde_json::json!({
            "version": TRANSIENT_CHILD_HANDOFF_VERSION + 1,
            "parent_pid": 8123,
            "pids": [9001]
        })
        .to_string();
        assert!(matches!(
            TransientChildRestartHandoff::decode_for_parent_pid(&wrong_version, 8123),
            Err(TransientChildHandoffError::UnsupportedVersion(_))
        ));

        let duplicate = serde_json::json!({
            "version": TRANSIENT_CHILD_HANDOFF_VERSION,
            "parent_pid": 8123,
            "pids": [9001, 9001]
        })
        .to_string();
        assert!(matches!(
            TransientChildRestartHandoff::decode_for_parent_pid(&duplicate, 8123),
            Err(TransientChildHandoffError::DuplicateChildPid(9001))
        ));

        let too_many = serde_json::json!({
            "version": TRANSIENT_CHILD_HANDOFF_VERSION,
            "parent_pid": 8123,
            "pids": (1..=MAX_TRANSIENT_CHILDREN + 1).collect::<Vec<_>>()
        })
        .to_string();
        assert!(matches!(
            TransientChildRestartHandoff::decode_for_parent_pid(&too_many, 8123),
            Err(TransientChildHandoffError::TooManyChildren { .. })
        ));

        let oversized = "x".repeat(MAX_TRANSIENT_CHILD_HANDOFF_BYTES + 1);
        assert!(matches!(
            TransientChildRestartHandoff::decode_for_parent_pid(&oversized, 8123),
            Err(TransientChildHandoffError::PayloadTooLarge { .. })
        ));
    }

    #[test]
    fn external_child_owner_keeps_its_exit_status() {
        let mut external = Command::new("/bin/true").spawn().unwrap();
        let external_pid = external.id();
        let mut tracked = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let tracked_stdin = tracked.stdin.take().unwrap();
        let mut supervisor = TransientChildSupervisor::default();
        supervisor.supervise(tracked);

        // Keep the tracked child alive while the external child is definitely
        // waitable. A process-wide waitpid(-1) would steal the external status.
        wait_until_zombie(external_pid);
        supervisor.reap_exited();

        assert!(!supervisor.is_empty());
        assert!(external.wait().unwrap().success());

        drop(tracked_stdin);
        wait_until_reaped(&mut supervisor);
        assert!(supervisor.is_empty());
    }
}
