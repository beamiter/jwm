//! Optional desktop clock child. Its lifecycle is independent of edge panels.
use std::process::{Child, Command, Stdio};

struct DesktopClock(Child);

impl DesktopClock {
    fn start(backend: &str) -> Option<Self> {
        if std::env::var_os("JWM_DESKTOP_CLOCK").is_some_and(|value| value != "1") {
            return None;
        }
        let toolkit = match backend {
            "xcb" | "x11rb" => "x11",
            name if name.starts_with("wayland") => "wayland",
            _ => return None,
        };
        let environment = crate::child_environment::current_or_default();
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
        let mut command = Command::new("jwm-desktop-clock");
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
                log::info!("[desktop clock] skipped: jwm-desktop-clock not found on PATH");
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

pub(crate) struct SessionClock {
    _child: Option<DesktopClock>,
}

pub(crate) fn start(backend: &str) -> SessionClock {
    SessionClock {
        _child: DesktopClock::start(backend),
    }
}
