//! A local drag out of a viewer. The only target is the native application
//! under a physical release of this client's own implicit primary grab.
use super::{Grant, JwmRemoteDesktopV1, JwmWaylandState, MAX_AGE, Object, Site, pin};
use crate::backend::wayland_udev::{remote_control, remote_pointer, remote_popup};
use smithay::{
    backend::input::ButtonState,
    input::pointer::ClickGrab,
    reexports::wayland_server::Resource,
    utils::{Logical, Point, Serial},
};
use std::time::Instant;

const PRIMARY: u32 = 272;

fn available(state: &JwmWaylandState) -> bool {
    !super::super::blocked(state)
        && !state.remote_desktop.engaged()
        && !remote_control::active(state)
        && !remote_pointer::active(state)
        && !remote_popup::active(state)
        && state.popup_grab_toplevel.is_none()
}

pub(super) struct Origin {
    owner: JwmRemoteDesktopV1,
    start: Point<i32, Logical>,
    site: Site,
}

impl Origin {
    pub(super) fn alive(&self) -> bool {
        self.owner.is_alive() && self.site.surface.is_alive()
    }

    pub(super) fn current(&self, state: &JwmWaylandState) -> bool {
        self.alive()
            && available(state)
            && Site::application(state, self.start).as_ref() == Some(&self.site)
    }

    pub(super) fn outside(&self, at: Point<i32, Logical>) -> bool {
        let (x, y, w, h, _) = self.site.rect;
        at.x < x || at.y < y || at.x.abs_diff(x) >= w || at.y.abs_diff(y) >= h
    }
}

pub(in crate::backend::wayland_udev) struct ViewerPress {
    pub(super) object: Object,
    origin: Origin,
    serial: Serial,
    until: Instant,
}

fn implicit_press(
    state: &JwmWaylandState,
    owner: &JwmRemoteDesktopV1,
    serial: Serial,
) -> Option<Origin> {
    if !available(state) {
        return None;
    }
    let pointer = state.seat.get_pointer()?;
    let start = pointer.with_grab(|actual, grab| {
        (actual == serial && grab.is::<ClickGrab<JwmWaylandState>>())
            .then(|| grab.start_data().clone())
    })??;
    let (focused, _) = start.focus?;
    if start.button != PRIMARY || !focused.id().same_client_as(&owner.id()) {
        return None;
    }
    let start = start.location.to_i32_floor();
    let site = Site::application(state, start)?;
    if site.surface != focused || state.surface_for_window(site.window)? != focused {
        return None;
    }
    Some(Origin {
        owner: owner.clone(),
        start,
        site,
    })
}

pub(in crate::backend::wayland_udev::remote_desktop) fn watch(
    state: &mut JwmWaylandState,
    owner: &JwmRemoteDesktopV1,
    object: Object,
    serial: Serial,
) {
    let Some(origin) = implicit_press(state, owner, serial) else {
        object.stopped();
        return;
    };
    if state.remote_desktop.viewer_press.is_some() {
        object.stopped();
        return;
    }
    state.remote_desktop.viewer_press = Some(ViewerPress {
        object,
        origin,
        serial,
        until: Instant::now() + MAX_AGE,
    });
}

impl ViewerPress {
    fn current(&self, state: &JwmWaylandState) -> bool {
        self.object.is_alive()
            && Instant::now() < self.until
            && self.origin.current(state)
            && state.seat.get_pointer().is_some_and(|pointer| {
                pointer.with_grab(|serial, grab| {
                    serial == self.serial && grab.is::<ClickGrab<JwmWaylandState>>()
                }) == Some(true)
            })
    }

    fn cancel(self) {
        if self.object.is_alive() {
            self.object.stopped();
        }
    }
}

pub(super) fn expire(state: &mut JwmWaylandState) {
    if state
        .remote_desktop
        .viewer_press
        .as_ref()
        .is_some_and(|press| !press.current(state))
        && let Some(press) = state.remote_desktop.viewer_press.take()
    {
        press.cancel();
    }
}

pub(in crate::backend::wayland_udev::remote_desktop) fn revoke_viewer(state: &mut JwmWaylandState) {
    if let Some(press) = state.remote_desktop.viewer_press.take() {
        press.cancel();
    }
    if state
        .remote_desktop
        .file_drop
        .as_ref()
        .is_some_and(|p| matches!(p.source.grant, Grant::Viewer(_)))
        && let Some(pending) = state.remote_desktop.file_drop.take()
    {
        pending.withdraw(state);
    }
}

// Only the libinput dispatch path calls these two functions. A remote
// release, touch gesture, pointer warp or a client request cannot pin a site.
pub(in crate::backend::wayland_udev) fn before_button(
    state: &mut JwmWaylandState,
    code: u32,
    edge: ButtonState,
) -> Option<ViewerPress> {
    let press = state.remote_desktop.viewer_press.take()?;
    if code == PRIMARY && edge == ButtonState::Released && press.current(state) {
        Some(press)
    } else {
        press.cancel();
        None
    }
}

pub(in crate::backend::wayland_udev) fn released(state: &mut JwmWaylandState, press: ViewerPress) {
    let at = state.pointer_location.to_i32_floor();
    if !press.origin.outside(at) {
        press.cancel();
        return;
    }
    pin(state, press.object, Grant::Viewer(press.origin), at);
}
