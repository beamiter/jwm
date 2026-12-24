//! Optional desktop clock child. Its lifecycle is independent of edge panels.
use crate::child_environment::ChildEnvironment;
use std::ffi::OsString;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

const CLOCK: &str = "jwm-desktop-clock";

struct DesktopClock(Child);

impl DesktopClock {
    fn spawn(environment: &ChildEnvironment, toolkit: &str) -> Option<Self> {
        let display = if toolkit == "x11" {
            "DISPLAY"
        } else {
            "WAYLAND_DISPLAY"
        };
        if environment
            .var_os(display)
            .is_none_or(|value| value.is_empty())
        {
            return None;
        }
        let mut command = Command::new(CLOCK);
        command
            .arg("--desktop")
            .env("GDK_BACKEND", toolkit)
            .stdin(Stdio::null());
        environment.apply(&mut command);
        crate::external_command::unblock_sigchld_in_child(&mut command);
        match command.spawn() {
            Ok(child) => {
                log::info!("[desktop clock] launched on {toolkit} (pid {})", child.id());
                Some(Self(child))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                log::info!("[desktop clock] skipped: {CLOCK} not found on PATH");
                None
            }
            Err(error) => {
                log::warn!("[desktop clock] unable to start optional widget: {error}");
                None
            }
        }
    }
}

impl Drop for DesktopClock {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Only an explicit capability report may select the XWayland fallback.
/// Older helpers that do not understand the probe keep their native launch.
fn needs_xwayland(capabilities: &[u8], gdk_backends: Option<&str>) -> bool {
    let allowed = gdk_backends.is_none_or(|list| {
        list.split(',')
            .any(|part| matches!(part.trim(), "x11" | "*"))
    });
    let lines = String::from_utf8_lossy(capabilities);
    allowed
        && lines.lines().any(|line| line == "x11-desktop=yes")
        && lines.lines().any(|line| line == "wayland-layer-shell=no")
        && !lines.lines().any(|line| line == "wayland-layer-shell=yes")
}

struct WaylandLaunch {
    cancel: mpsc::Sender<Option<OsString>>,
    worker: thread::JoinHandle<Option<DesktopClock>>,
}

#[derive(Default)]
pub(crate) struct SessionClock {
    _child: Option<DesktopClock>,
    wayland: Option<WaylandLaunch>,
}

impl Drop for SessionClock {
    fn drop(&mut self) {
        if let Some(launch) = self.wayland.take() {
            // An XWM failure must never stall shutdown or start a helper in
            // the next session. Joining also takes back the child for reaping.
            let _ = launch.cancel.send(None);
            drop(launch.worker.join());
        }
    }
}

pub(crate) fn start(backend: &str) -> SessionClock {
    let mut clock = SessionClock::default();
    if std::env::var_os("JWM_DESKTOP_CLOCK").is_some_and(|value| value != "1") {
        return clock;
    }
    let environment = crate::child_environment::current_or_default();
    if matches!(backend, "xcb" | "x11rb") {
        clock._child = DesktopClock::spawn(&environment, "x11");
    } else if backend.starts_with("wayland") {
        // Neither probing a GTK binary nor awaiting XWayland may block
        // calloop: it owns the handshake that publishes DISPLAY.
        let (cancel, ready) = mpsc::channel();
        let notify = cancel.clone();
        let worker = thread::Builder::new()
            .name("jwm-clock-launch".into())
            .spawn(move || {
                let probe = crate::external_command::output_with_limits(
                    CLOCK,
                    &["--desktop-capabilities"],
                    Duration::from_millis(750),
                    1024,
                );
                if matches!(ready.try_recv(), Ok(None)) {
                    return None;
                }
                let fallback = probe.is_ok_and(|result| {
                    result.status.success()
                        && needs_xwayland(
                            &result.stdout,
                            environment.var("GDK_BACKEND").ok().as_deref(),
                        )
                });
                if fallback {
                    environment.when_display_ready(notify);
                    let display = ready.recv().ok()??;
                    if environment.var_os("DISPLAY") != Some(display) {
                        return None;
                    }
                    DesktopClock::spawn(&environment, "x11")
                } else {
                    DesktopClock::spawn(&environment, "wayland")
                }
            });
        match worker {
            Ok(worker) => clock.wayland = Some(WaylandLaunch { cancel, worker }),
            Err(error) => log::warn!("[desktop clock] unable to start launcher: {error}"),
        }
    }
    clock
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_clock_fallback_requires_an_x11_build_and_a_permitted_toolkit() {
        let x11 = b"x11-desktop=yes\nwayland-layer-shell=no\n";
        assert!(needs_xwayland(x11, None));
        assert!(needs_xwayland(x11, Some("wayland, x11")));
        assert!(!needs_xwayland(x11, Some("wayland")));
        assert!(!needs_xwayland(b"wayland-layer-shell=no\n", None));
        assert!(!needs_xwayland(b"", None));
        assert!(!needs_xwayland(
            b"x11-desktop=yes\nwayland-layer-shell=yes\n",
            None
        ));
    }
}
