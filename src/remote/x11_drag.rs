//! Bind a staged copy to the drop gesture in this session. Only the viewer
//! chooses local coordinates. The host can return a one-use token, never a
//! local window or screen position.

use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(feature = "remote-wayland")]
use super::wayland_desktop;
use super::{x11_drop_source::DropSite, x11_input::InputArea};

const DROP_LIFETIME: Duration = Duration::from_secs(30);

/// Compatibility switch for peers predating the scoped drag input mode.
pub(super) fn enabled() -> bool {
    std::env::var_os("JWM_REMOTE_DRAG_FILES").is_none_or(|v| v != "0")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Destination {
    Host { x: i16, y: i16, geometry: u64 },
    Viewer { token: u32 },
}

enum Site {
    X11(Box<DropSite>),
    #[cfg(feature = "remote-wayland")]
    Wayland(wayland_desktop::DropSite),
}

pub(super) struct Delivery {
    site: Site,
    deadline: Instant,
    geometry: Option<u64>,
}

impl Delivery {
    fn probe(display: Option<&str>, x: i16, y: i16, geometry: Option<u64>) -> Option<Self> {
        let deadline = Instant::now() + DROP_LIFETIME;
        let site = Box::new(DropSite::probe(display, x, y)?);
        Some(Self {
            site: Site::X11(site),
            deadline,
            geometry,
        })
    }
}

enum Target {
    X11,
    #[cfg(feature = "remote-wayland")]
    Wayland(wayland_desktop::DropSender),
}

enum Local {
    X11,
    #[cfg(feature = "remote-wayland")]
    Wayland,
}

enum Role {
    Host(Target, Box<dyn Fn(u64) -> bool + Send + Sync>),
    Viewer(Local, Mutex<Option<(u32, Delivery)>>),
    #[cfg(feature = "remote-wayland")]
    ToHostOnly,
}

pub(super) struct Session {
    display: Option<String>,
    role: Role,
    active: AtomicBool,
    delivering: AtomicBool,
}

impl Session {
    pub(super) fn host(
        display: Option<String>,
        current: impl Fn(u64) -> bool + Send + Sync + 'static,
    ) -> Arc<Self> {
        Self::new(display, Role::Host(Target::X11, Box::new(current)))
    }

    #[cfg(feature = "remote-wayland")]
    pub(super) fn native_host(
        sender: wayland_desktop::DropSender,
        current: impl Fn(u64) -> bool + Send + Sync + 'static,
    ) -> Arc<Self> {
        Self::new(None, Role::Host(Target::Wayland(sender), Box::new(current)))
    }

    pub(super) fn viewer(display: Option<String>) -> Arc<Self> {
        Self::new(display, Role::Viewer(Local::X11, Mutex::new(None)))
    }

    #[cfg(feature = "remote-wayland")]
    pub(super) fn native_viewer(reverse: bool) -> Arc<Self> {
        Self::new(
            None,
            if reverse {
                Role::Viewer(Local::Wayland, Mutex::new(None))
            } else {
                Role::ToHostOnly
            },
        )
    }

    fn new(display: Option<String>, role: Role) -> Arc<Self> {
        Arc::new(Self {
            display,
            role,
            active: AtomicBool::new(true),
            delivering: AtomicBool::new(false),
        })
    }

    pub(super) fn close(&self) {
        self.active.store(false, Ordering::Release);
        if let Role::Viewer(_, pending) = &self.role {
            pending.lock().unwrap_or_else(|p| p.into_inner()).take();
        }
    }

    pub(super) fn active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub(super) fn host_area(&self) -> Option<InputArea> {
        match &self.role {
            Role::Host(Target::X11, _) => Some((0, 0).into()),
            #[cfg(feature = "remote-wayland")]
            Role::Host(Target::Wayland(sender), _) => Some(sender.area),
            _ => None,
        }
    }

    pub(super) fn x11_host_display(&self) -> Option<Option<&str>> {
        matches!(self.role, Role::Host(Target::X11, _)).then_some(self.display.as_deref())
    }

    #[cfg(feature = "remote-wayland")]
    pub(super) fn native_sender(&self) -> Option<&wayland_desktop::DropSender> {
        match &self.role {
            Role::Host(Target::Wayland(sender), _) if self.active() => Some(sender),
            _ => None,
        }
    }

    /// Wire role only. A matching role does not authorize delivery.
    pub(super) fn accepts(&self, dest: Destination) -> bool {
        matches!(
            (&self.role, dest),
            (Role::Host(..), Destination::Host { .. })
                | (Role::Viewer(..), Destination::Viewer { .. })
        )
    }

    /// Called once by the viewer's event loop on a local release. Supersede
    /// the previous target before probing, with no X calls under the lock.
    /// Even an unrecognized target can receive the usual clipboard copy.
    pub(super) fn release_outside(&self, x: i16, y: i16) -> Option<u32> {
        let Role::Viewer(Local::X11, pending) = &self.role else {
            return None;
        };
        self.pin(pending, || {
            Delivery::probe(self.display.as_deref(), x, y, None)
        })
    }

    #[cfg(feature = "remote-wayland")]
    pub(super) fn release_native(&self, site: wayland_desktop::DropSite) -> Option<u32> {
        let Role::Viewer(Local::Wayland, pending) = &self.role else {
            return None;
        };
        self.pin(pending, || {
            Some(Delivery {
                site: Site::Wayland(site),
                deadline: Instant::now() + DROP_LIFETIME,
                geometry: None,
            })
        })
    }

    fn pin(
        &self,
        pending: &Mutex<Option<(u32, Delivery)>>,
        probe: impl FnOnce() -> Option<Delivery>,
    ) -> Option<u32> {
        if !self.active() {
            return None;
        }
        let previous = pending.lock().unwrap_or_else(|p| p.into_inner()).take();
        let mut token = rand::random::<NonZeroU32>().get();
        if previous.is_some_and(|(old, _)| old == token) {
            token = token.wrapping_add(1).max(1);
        }
        let delivery = probe();
        let mut pending = pending.lock().unwrap_or_else(|p| p.into_inner());
        if !self.active() {
            return None;
        }
        *pending = delivery.map(|site| (token, site));
        Some(token)
    }

    pub(super) fn destination(&self, dest: Destination) -> Option<Delivery> {
        if !self.active() {
            return None;
        }
        match (&self.role, dest) {
            (Role::Host(target, current), Destination::Host { x, y, geometry })
                if current(geometry) =>
            {
                match target {
                    Target::X11 => Delivery::probe(self.display.as_deref(), x, y, Some(geometry)),
                    #[cfg(feature = "remote-wayland")]
                    Target::Wayland(sender) => Some(Delivery {
                        site: Site::Wayland(sender.probe(x, y)?),
                        deadline: Instant::now() + DROP_LIFETIME,
                        geometry: Some(geometry),
                    }),
                }
            }
            (Role::Viewer(_, pending), Destination::Viewer { token }) => {
                let mut pending = pending.lock().unwrap_or_else(|p| p.into_inner());
                let (_, delivery) = pending.take_if(|(expected, _)| *expected == token)?;
                (Instant::now() < delivery.deadline).then_some(delivery)
            }
            _ => None,
        }
    }

    fn current(&self, deadline: Instant, geometry: Option<u64>) -> bool {
        self.active()
            && Instant::now() < deadline
            && match (&self.role, geometry) {
                (Role::Host(_, current), Some(epoch)) => current(epoch),
                (Role::Viewer(..), None) => true,
                _ => false,
            }
    }

    /// Drop negotiation can wait on a foreign application. Bound this to one worker
    /// and let the staged clipboard copy stand if delivery cannot proceed.
    pub(super) fn deliver(
        self: &Arc<Self>,
        dest: Delivery,
        paths: Vec<PathBuf>,
        allowed: impl Fn() -> bool + Send + 'static,
    ) {
        if !self.active() || self.delivering.swap(true, Ordering::AcqRel) {
            return;
        }
        let slot = DeliverySlot(Arc::clone(self));
        let _ = std::thread::Builder::new()
            .name("jwm-remote-drop-send".into())
            .spawn(move || {
                let current = || slot.0.current(dest.deadline, dest.geometry) && allowed();
                match dest.site {
                    Site::X11(site) => site.deliver(&paths, current),
                    #[cfg(feature = "remote-wayland")]
                    Site::Wayland(site) => site.deliver(&paths, current),
                };
            });
    }
}

// Also releases the slot if thread creation fails or the worker unwinds.
struct DeliverySlot(Arc<Session>);

impl Drop for DeliverySlot {
    fn drop(&mut self) {
        self.0.delivering.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "remote-wayland")]
    #[test]
    fn one_way_native_viewer_has_no_reverse_drop_target_or_token() {
        let viewer = Session::native_viewer(false);
        assert!(viewer.active());
        assert!(viewer.host_area().is_none());
        assert!(viewer.x11_host_display().is_none());
        assert_eq!(viewer.release_outside(1, 2), None);
        for dest in [
            Destination::Viewer { token: 1 },
            Destination::Host {
                x: 1,
                y: 2,
                geometry: 7,
            },
        ] {
            assert!(!viewer.accepts(dest));
            assert!(viewer.destination(dest).is_none());
        }
        viewer.close();
        assert!(!viewer.active());
    }

    #[cfg(feature = "remote-wayland")]
    #[test]
    fn native_viewer_never_probes_an_x11_target_or_accepts_an_unsolicited_drop() {
        let viewer = Session::native_viewer(true);
        assert!(viewer.release_outside(30, 40).is_none());
        let local = Destination::Viewer { token: 1 };
        assert!(viewer.accepts(local));
        assert!(viewer.destination(local).is_none());
        assert!(!viewer.accepts(Destination::Host {
            x: 0,
            y: 0,
            geometry: 1
        }));
    }

    #[test]
    fn peer_cannot_choose_viewer_coordinates_or_reuse_a_stale_geometry() {
        let host = Session::host(None, |geometry| geometry == 7);
        let viewer = Session::viewer(None);
        let stale = Destination::Host {
            x: 0,
            y: 1,
            geometry: 6,
        };
        let local = Destination::Viewer { token: 1 };
        assert!(host.accepts(stale));
        assert!(!host.accepts(local));
        assert!(viewer.accepts(local));
        assert!(!viewer.accepts(stale));
        assert!(host.destination(stale).is_none());
        assert!(host.release_outside(1, 2).is_none());
        assert!(viewer.destination(stale).is_none());
        assert!(viewer.destination(local).is_none());
    }

    #[test]
    fn delivery_requires_a_live_matching_session_until_completion() {
        let host = Session::host(None, |epoch| epoch == 3);
        let viewer = Session::viewer(None);
        let expires = Instant::now() + DROP_LIFETIME;
        assert!(host.current(expires, Some(3)));
        assert!(!host.current(expires, Some(2)));
        assert!(!host.current(expires, None));
        assert!(!host.current(Instant::now(), Some(3)));
        assert!(!viewer.current(expires, Some(3)));
        assert!(viewer.current(expires, None));
        viewer.close();
        host.close();
        assert!(!viewer.current(expires, None));
        assert!(!host.current(expires, Some(3)));
        assert!(viewer.release_outside(10, 10).is_none());
    }

    #[test]
    fn a_missing_display_still_allows_clipboard_fallback() {
        let viewer = Session::viewer(Some(":invalid".into()));
        let token = viewer.release_outside(0, 0).expect("clipboard fallback");
        assert_ne!(token, 0);
        assert!(viewer.destination(Destination::Viewer { token }).is_none());
    }

    #[test]
    #[ignore = "requires a dedicated owned JWM_TEST_X11_DISPLAY Xvfb server"]
    fn only_the_latest_viewer_release_can_be_claimed_once() -> super::super::RemoteResult<()> {
        use super::super::x11_drop_target::DropTarget;
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, WindowClass};

        let display = std::env::var("JWM_TEST_X11_DISPLAY")?;
        assert!(!display.is_empty());
        let (conn, root) = super::super::x11_viewer::open_root(Some(&display))?;
        let window = conn.generate_id()?;
        conn.create_window(
            0,
            window,
            root,
            0,
            0,
            100,
            100,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().override_redirect(1),
        )?;
        let _target = DropTarget::new(&conn, window)?;
        conn.map_window(window)?.check()?;
        let viewer = Session::viewer(Some(display));
        let release = || Destination::Viewer {
            token: viewer.release_outside(30, 40).unwrap(),
        };
        let old = release();
        let newest = release();
        assert_ne!(old, newest);
        assert!(viewer.destination(old).is_none());
        assert!(viewer.destination(newest).is_some());
        assert!(viewer.destination(newest).is_none());
        let pending = release();
        viewer.close();
        assert!(viewer.destination(pending).is_none());
        Ok(())
    }
}
