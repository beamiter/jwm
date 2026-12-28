//! COPY a staged selection into the native application under the release.
//! This is independent of pointer focus and never installs a seat grab.
#[path = "remote_desktop_drag.rs"]
pub(crate) mod drag;
#[path = "remote_desktop_drop_viewer.rs"]
mod viewer;
pub(super) use viewer::{ViewerPress, revoke_viewer, watch};
pub(in crate::backend::wayland_udev) use viewer::{before_button, released};

use super::{CLIPBOARD, FILE_DROP, INPUT, JwmRemoteDesktopV1, JwmWaylandState, Screen};
use crate::{
    backend::{clipboard_offer::URI_LIST_MIME, common_define::WindowId},
    remote_desktop_protocol::server::jwm_remote_file_drop_v1::{
        JwmRemoteFileDropV1 as Object, Request,
    },
    sync_ext::MutexExt,
};
use smithay::{
    backend::input::InputTime,
    input::dnd::{DndAction, DndFocus, OfferData, Source, SourceMetadata},
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, Resource, backend::ClientId,
        protocol::wl_surface::WlSurface,
    },
    utils::{IsAlive, Logical, Point, SERIAL_COUNTER},
    wayland::selection::data_device::{WlOfferData, current_data_device_selection_userdata},
};
use std::{
    os::fd::{AsFd, OwnedFd},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const MAX_AGE: Duration = Duration::from_secs(30);
const RESPONSE: Duration = Duration::from_secs(3);
const REQUIRED: u32 = INPUT | CLIPBOARD | FILE_DROP;

pub(super) fn whole_desktop(state: &JwmWaylandState, screens: &[Screen]) -> bool {
    state
        .outputs
        .iter()
        .filter(|o| state.output_enabled(o))
        .all(|o| screens.iter().any(|s| s.output == *o))
}

#[derive(PartialEq)]
struct Site {
    window: WindowId,
    surface: WlSurface,
    origin: Point<f64, Logical>,
    rect: (i32, i32, u32, u32, u32),
}

impl Site {
    fn at(state: &JwmWaylandState, at: Point<i32, Logical>) -> Option<Self> {
        if super::blocked(state)
            || state.popup_grab_toplevel.is_some()
            || state.seat.get_pointer()?.is_grabbed()
            || state.seat.get_touch().is_some_and(|t| t.is_grabbed())
            || state.dnd_icon.is_some()
        {
            return None;
        }
        Self::application(state, at)
    }

    fn application(state: &JwmWaylandState, at: Point<i32, Logical>) -> Option<Self> {
        // Only a real application hit. Layer, popup, border and XWayland
        // hits must never turn into a drop on the surface behind them.
        let hit = state.seat_hit(at.to_f64());
        let window = hit.window?;
        let (surface, origin) = hit.focus?;
        let g = state.window_geometry.get(&window)?;
        if hit.popup_parent.is_some()
            || state.x11_surfaces.contains_key(&window)
            || !surface.is_alive()
            || !surface
                .id()
                .same_client_as(&state.surface_for_window(window)?.id())
            || at.x < g.x
            || at.y < g.y
            || at.x.abs_diff(g.x) >= g.w
            || at.y.abs_diff(g.y) >= g.h
        {
            return None;
        }
        Some(Self {
            window,
            surface,
            origin,
            rect: (g.x, g.y, g.w, g.h, g.border),
        })
    }
}

#[derive(Default)]
struct Choice {
    accepted: bool,
    copy: bool,
    dropped: bool,
    sent: bool,
    stopped: bool,
}

impl Choice {
    fn ready(&self) -> bool {
        self.accepted && self.copy && !self.stopped
    }

    fn claim(&mut self, mime: &str) -> bool {
        if !self.ready() || !self.dropped || self.sent || mime != URI_LIST_MIME {
            return false;
        }
        self.sent = true;
        true
    }
}

enum Grant {
    Desktop(Weak<AtomicBool>),
    Viewer(viewer::Origin),
}

impl Grant {
    fn authorized(&self, state: &JwmWaylandState, at: Point<i32, Logical>) -> bool {
        match self {
            Self::Desktop(_) => state.remote_desktop.share.as_ref().is_some_and(|share| {
                share.flags & REQUIRED == REQUIRED
                    && share.deadline.is_none()
                    && share.frame_ready.load(Ordering::Acquire)
                    && share.live(state)
                    && whole_desktop(state, &share.screens)
                    && state.remote_desktop.includes_seat(at.x, at.y)
            }),
            Self::Viewer(origin) => origin.current(state) && origin.outside(at),
        }
    }
}

struct Staged {
    object: Object,
    grant: Grant,
    choice: Mutex<Choice>,
}

impl IsAlive for Staged {
    fn alive(&self) -> bool {
        self.object.is_alive()
            && match &self.grant {
                Grant::Desktop(grant) => grant.upgrade().is_some_and(|g| g.load(Ordering::Acquire)),
                Grant::Viewer(origin) => origin.alive(),
            }
            && !self.choice.lock_safe().stopped
    }
}

impl Source for Staged {
    fn metadata(&self) -> Option<SourceMetadata> {
        self.alive().then(|| {
            let mut meta = SourceMetadata::default();
            meta.mime_types.push(URI_LIST_MIME.into());
            meta.dnd_actions.push(DndAction::Copy);
            meta
        })
    }

    fn accepted(&self, mime: Option<String>) {
        self.choice.lock_safe().accepted = mime.as_deref() == Some(URI_LIST_MIME);
    }

    fn choose_action(&self, action: DndAction) {
        self.choice.lock_safe().copy = action == DndAction::Copy;
    }

    fn drop_performed(&self) {
        self.choice.lock_safe().dropped = true;
    }

    fn send(&self, mime: &str, fd: OwnedFd) {
        if self.alive() && self.choice.lock_safe().claim(mime) {
            self.object.send(fd.as_fd());
        }
    }

    fn cancel(&self) {
        let mut choice = self.choice.lock_safe();
        if !choice.stopped && self.object.is_alive() {
            self.object.stopped();
        }
        choice.stopped = true;
    }

    fn finished(&self) {
        self.cancel();
    }
}

pub(super) struct Pending {
    at: Point<i32, Logical>,
    site: Site,
    source: Arc<Staged>,
    offer: Option<WlOfferData<Staged>>,
    deadline: Instant,
}

impl Pending {
    pub(super) fn cancel(&self) {
        self.source.cancel();
    }

    fn current(&self, state: &JwmWaylandState) -> bool {
        self.source.alive()
            && Instant::now() < self.deadline
            && self.source.grant.authorized(state, self.at)
            && Site::at(state, self.at).as_ref() == Some(&self.site)
    }

    fn withdraw(mut self: Box<Self>, state: &mut JwmWaylandState) {
        self.cancel();
        if let Some(offer) = &mut self.offer {
            let seat = state.seat.clone();
            if !self.source.choice.lock_safe().dropped {
                DndFocus::leave(&self.site.surface, state, Some(offer), &seat);
            }
            offer.disable();
        }
        state.request_client_flush();
    }

    fn enter(&mut self, state: &mut JwmWaylandState) {
        let seat = state.seat.clone();
        let local = self.at.to_f64() - self.site.origin;
        // Ensure selection seat data exists even if no client bound a device.
        drop(current_data_device_selection_userdata(&seat));
        self.deadline = self.deadline.min(Instant::now() + RESPONSE);
        self.offer = DndFocus::enter(
            &self.site.surface,
            state,
            &state.display_handle.clone(),
            self.source.clone(),
            &seat,
            local,
            &SERIAL_COUNTER.next_serial(),
        );
        self.site
            .surface
            .motion(state, self.offer.as_mut(), &seat, local, InputTime::now());
        state.request_client_flush();
    }
}

pub(super) fn prepare(
    state: &mut JwmWaylandState,
    owner: &JwmRemoteDesktopV1,
    object: Object,
    x: i32,
    y: i32,
) {
    let Some(share) = state
        .remote_desktop
        .share
        .as_ref()
        .filter(|share| share.owner == *owner)
    else {
        object.stopped();
        return;
    };
    let Some(at) = state.remote_desktop.seat_point(x, y) else {
        object.stopped();
        return;
    };
    let grant = Grant::Desktop(Arc::downgrade(&share.frame_ready));
    pin(state, object, grant, at.into());
}

fn pin(state: &mut JwmWaylandState, object: Object, grant: Grant, at: Point<i32, Logical>) {
    let Some(site) = Site::at(state, at).filter(|_| grant.authorized(state, at)) else {
        object.stopped();
        return;
    };
    if let Some(previous) = state.remote_desktop.file_drop.take() {
        previous.withdraw(state);
    }
    state.remote_desktop.file_drop = Some(Box::new(Pending {
        at,
        site,
        offer: None,
        deadline: Instant::now() + MAX_AGE,
        source: Arc::new(Staged {
            object,
            grant,
            choice: Mutex::default(),
        }),
    }));
}

pub(super) fn check(state: &mut JwmWaylandState) {
    viewer::expire(state);
    let Some(mut pending) = state.remote_desktop.file_drop.take() else {
        return;
    };
    if !pending.current(state) {
        pending.withdraw(state);
        return;
    }
    let ready = {
        let choice = pending.source.choice.lock_safe();
        choice.ready() && !choice.dropped
    };
    if ready
        && let Some(offer) = &mut pending.offer
        && offer.validated()
    {
        let seat = state.seat.clone();
        DndFocus::drop(&pending.site.surface, state, Some(offer), &seat);
        OfferData::drop(offer);
        pending.source.drop_performed();
        DndFocus::leave(&pending.site.surface, state, Some(offer), &seat);
        state.request_client_flush();
    }
    state.remote_desktop.file_drop = Some(pending);
}

impl Dispatch<Object, ()> for JwmWaylandState {
    fn request(
        state: &mut Self,
        _: &Client,
        object: &Object,
        request: Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let Some(mut pending) = state.remote_desktop.file_drop.take() else {
            return;
        };
        if &pending.source.object == object {
            if !matches!(request, Request::Commit)
                || pending.offer.is_some()
                || !pending.current(state)
            {
                pending.withdraw(state);
                return;
            }
            pending.enter(state);
            if pending.offer.is_none() {
                pending.withdraw(state);
                return;
            }
        }
        state.remote_desktop.file_drop = Some(pending);
    }

    fn destroyed(state: &mut Self, _: ClientId, object: &Object, _: &()) {
        if state
            .remote_desktop
            .viewer_press
            .as_ref()
            .is_some_and(|p| &p.object == object)
        {
            state.remote_desktop.viewer_press = None;
        }
        if state
            .remote_desktop
            .file_drop
            .as_ref()
            .is_some_and(|p| &p.source.object == object)
            && let Some(pending) = state.remote_desktop.file_drop.take()
        {
            pending.withdraw(state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_pipe_needs_copy_acceptance_and_a_performed_drop() {
        let mut choice = Choice::default();
        assert!(!choice.claim(URI_LIST_MIME));
        choice.copy = true;
        assert!(!choice.claim(URI_LIST_MIME));
        choice.accepted = true;
        assert!(!choice.claim(URI_LIST_MIME));
        choice.dropped = true;
        assert!(!choice.claim("text/plain"));
        choice.copy = false;
        assert!(!choice.claim(URI_LIST_MIME));
        choice.copy = true;
        assert!(choice.claim(URI_LIST_MIME));
        assert!(!choice.claim(URI_LIST_MIME));
    }

    #[test]
    fn revocation_or_rejection_prevents_a_late_receive() {
        let mut choice = Choice {
            copy: true,
            accepted: true,
            dropped: true,
            ..Default::default()
        };
        choice.accepted = false;
        assert!(!choice.claim(URI_LIST_MIME));
        choice.accepted = true;
        choice.stopped = true;
        assert!(!choice.claim(URI_LIST_MIME));
    }
}
