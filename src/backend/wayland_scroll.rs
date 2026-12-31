//! Preserve precision for compositor UI and fence interrupted client scrolls.

use crate::backend::api::{BackendEvent, HitTarget};
use crate::backend::scroll::{
    PointerScroll, ScrollMode, ScrollPhase, ScrollSource, ScrollTermination,
};
use crate::backend::wayland::state::JwmWaylandState;
use smithay::backend::input::{Axis, AxisSource, Device, InputBackend, PointerAxisEvent};
use smithay::input::pointer::{AxisFrame, MotionEvent, PointerHandle, PointerTarget};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point};

fn send_stop(state: &mut JwmWaylandState, termination: ScrollTermination<WlSurface>) {
    if termination.wm_owned {
        cancel_wm_device(state, &termination.device, termination.time);
        return;
    }
    let Some(surface) = termination.focus else {
        return;
    };
    let source = match termination.source {
        ScrollSource::Finger => AxisSource::Finger,
        ScrollSource::Continuous => AxisSource::Continuous,
        ScrollSource::Wheel => return,
    };
    let mut frame = AxisFrame::new(smithay::backend::input::InputTime::from_millis(
        termination.time,
    ))
    .source(source);
    if termination.axes.0 {
        frame = frame.stop(Axis::Horizontal);
    }
    if termination.axes.1 {
        frame = frame.stop(Axis::Vertical);
    }
    let seat = state.seat.clone();
    PointerTarget::axis(&surface, &seat, state, frame);
    PointerTarget::frame(&surface, &seat, state);
    state.request_client_flush();
}

/// A physical hold or removal also stops inertia after its axis sequence has
/// already ended. It is a WM cancellation packet, never a client axis event.
pub(crate) fn cancel_wm_device(state: &mut JwmWaylandState, device: &str, time: u32) {
    let scroll = PointerScroll {
        device: device.to_owned(),
        phase: ScrollPhase::Cancelled,
        time,
        owner_epoch: state.scroll_routes.epoch(),
        ..Default::default()
    };
    state
        .pending_events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(BackendEvent::PointerScroll {
            target: HitTarget::Background { output: None },
            state: 0,
            root_x: state.pointer_location.x,
            root_y: state.pointer_location.y,
            scroll,
        });
}

pub(crate) fn cancel(state: &mut JwmWaylandState) {
    for termination in state.scroll_routes.invalidate() {
        send_stop(state, termination);
    }
}

pub(crate) fn prepare_focus_change(state: &mut JwmWaylandState, focus: Option<&WlSurface>) {
    for termination in state.scroll_routes.change_focus(focus) {
        send_stop(state, termination);
    }
}

/// Keep an axis sequence's termination ordered before its wl_pointer.leave.
pub(crate) fn motion(
    pointer: &PointerHandle<JwmWaylandState>,
    state: &mut JwmWaylandState,
    focus: Option<(WlSurface, Point<f64, Logical>)>,
    event: &MotionEvent,
) {
    state.track_popup_click_motion(event.location);
    let local = if pointer.is_grabbed() {
        None
    } else {
        prepare_focus_change(state, focus.as_ref().map(|(surface, _)| surface));
        focus.as_ref().map(|(_, origin)| event.location - *origin)
    };
    pointer.motion(state, focus, event);
    // A region can begin inside the surface, after wl_pointer.enter.
    if let Some(local) = local
        && let Some(surface) = pointer.current_focus()
    {
        state.activate_focused_constraint(&surface, pointer, local);
    }
}

pub(crate) fn set_mode(state: &mut JwmWaylandState, mode: ScrollMode) {
    for termination in state.scroll_routes.set_mode(mode) {
        send_stop(state, termination);
    }
}

#[cfg(feature = "backend-wayland-udev")]
pub(crate) fn remove_device(state: &mut JwmWaylandState, device: &str) {
    state.cancel_popup_click();
    if let Some(termination) = state.scroll_routes.remove(device) {
        send_stop(state, termination);
    }
    cancel_wm_device(state, device, 0);
}

/// X11 represents the two wheel axes with separate buttons. A binding on
/// one axis must leave the other half of a diagonal packet with the client.
fn claim_wheel_axes(
    mode: ScrollMode,
    packet: &mut PointerScroll,
    frame: &mut AxisFrame,
    claims: impl Fn(u8) -> bool,
) -> bool {
    if mode != ScrollMode::Client || packet.source != ScrollSource::Wheel {
        return false;
    }
    let (x, y) = packet.v120.unwrap_or(packet.delta);
    let horizontal = x != 0.0 && claims(if x < 0.0 { 6 } else { 7 });
    let vertical = y != 0.0 && claims(if y < 0.0 { 4 } else { 5 });
    if !horizontal && !vertical {
        return false;
    }
    if horizontal {
        frame.axis.0 = 0.0;
        if let Some(v) = &mut frame.v120 {
            v.0 = 0;
        }
    } else {
        packet.delta.0 = 0.0;
        if let Some(v) = &mut packet.v120 {
            v.0 = 0.0;
        }
    }
    if vertical {
        frame.axis.1 = 0.0;
        if let Some(v) = &mut frame.v120 {
            v.1 = 0;
        }
    } else {
        packet.delta.1 = 0.0;
        if let Some(v) = &mut packet.v120 {
            v.1 = 0.0;
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn axis<B: InputBackend>(
    state: &mut JwmWaylandState,
    event: &impl PointerAxisEvent<B>,
    mode: ScrollMode,
    native: bool,
    target: HitTarget,
    modifiers: u16,
    x: f64,
    y: f64,
) {
    let frame = crate::backend::wayland_axis::pointer_axis_frame(event, native);
    let source = match event.source() {
        AxisSource::Finger => ScrollSource::Finger,
        AxisSource::Continuous => ScrollSource::Continuous,
        _ => ScrollSource::Wheel,
    };
    let v120 = event
        .amount_v120(Axis::Horizontal)
        .or(event.amount_v120(Axis::Vertical))
        .map(|_| {
            (
                event.amount_v120(Axis::Horizontal).unwrap_or(0.0),
                event.amount_v120(Axis::Vertical).unwrap_or(0.0),
            )
        });
    route_frame(
        state,
        frame,
        event.device().id(),
        v120,
        source,
        mode,
        native,
        target,
        modifiers,
        x,
        y,
    );
}

/// Route libinput, nested-host and authorized desktop wheel frames through
/// the same focus, popup and configured wheel binding policy.
pub(crate) fn route_frame(
    state: &mut JwmWaylandState,
    mut frame: AxisFrame,
    device: String,
    v120: Option<(f64, f64)>,
    source: ScrollSource,
    mode: ScrollMode,
    native: bool,
    target: HitTarget,
    modifiers: u16,
    x: f64,
    y: f64,
) {
    state.cancel_popup_click();
    set_mode(state, mode);
    let pointer = state.seat.get_pointer();
    // Input regions, menus or candidates can change under a stationary
    // pointer. Re-evaluate before a scroll starts. Keep an implicit grab
    // intact and let the route tracker terminate any displaced sequence.
    let mut wheel_window = None;
    if matches!(mode, ScrollMode::Client | ScrollMode::Passthrough)
        && let Some(pointer) = pointer.as_ref()
        && !pointer.is_grabbed()
    {
        let location = (x, y).into();
        let hit = state.contact_hit(location);
        let desired = hit.focus;
        if source == ScrollSource::Wheel
            && !state.session_locked
            && state.popup_grab_toplevel.is_none()
        {
            wheel_window = hit.window.filter(|win| {
                !state
                    .x11_surfaces
                    .get(win)
                    .is_some_and(|x| x.is_override_redirect())
            });
        }
        if pointer.current_focus().as_ref() != desired.as_ref().map(|(surface, _)| surface) {
            motion(
                pointer,
                state,
                desired,
                &MotionEvent {
                    location,
                    serial: smithay::utils::SERIAL_COUNTER.next_serial(),
                    time: frame.time,
                },
            );
            pointer.frame(state);
        }
    }
    let focus = if mode.belongs_to_wm() {
        None
    } else {
        pointer.as_ref().and_then(|p| p.current_focus())
    };
    let mut packet = PointerScroll {
        device,
        delta: frame.axis,
        v120,
        source,
        stop: frame.stop,
        time: frame.time.millis(),
        ..Default::default()
    };
    // Desktop wheel bindings share the WM's detent accumulator. Absence of
    // pointer focus alone is insufficient during a grab, a pending enter or
    // a monitor shade. Never divert a real client's scroll to the desktop.
    let desktop = mode == ScrollMode::Client
        && matches!(target, HitTarget::Background { .. })
        && focus.is_none()
        && pointer.as_ref().is_some_and(|p| !p.is_grabbed())
        && state.popup_grab_toplevel.is_none()
        && !state.session_locked
        && !state.point_in_monitor_shade((x, y).into())
        && state.surface_under((x, y).into()).is_none();
    let deliver = if desktop {
        state
            .scroll_routes
            .route_with_owner(&mut packet, None, !native, true)
    } else {
        state.scroll_routes.route(&mut packet, focus, !native)
    };
    for termination in state.scroll_routes.take_terminations() {
        send_stop(state, termination);
    }
    if !deliver {
        return;
    }
    // A bound wheel belongs to the managed window under the pointer. A
    // layer, popup, IME candidate, or existing client grab keeps its axes.
    let binding = wheel_window.filter(|_| {
        let cfg = crate::config::CONFIG.load();
        claim_wheel_axes(mode, &mut packet, &mut frame, |detail| {
            cfg.claims_client_button(detail, modifiers)
        })
    });
    if mode.belongs_to_wm() || desktop || binding.is_some() {
        state
            .pending_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(BackendEvent::PointerScroll {
                target: binding.map_or(target, HitTarget::Surface),
                state: modifiers,
                root_x: x,
                root_y: y,
                scroll: packet,
            });
        if binding.is_none() || (frame.axis == (0.0, 0.0) && frame.v120.is_none_or(|v| v == (0, 0)))
        {
            return;
        }
    }
    if let Some(pointer) = pointer {
        pointer.axis(state, frame);
        pointer.frame(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::backend::input::InputTime;

    #[test]
    fn client_wheel_bindings_preserve_unbound_axes_and_fractional_steps() {
        for (sign, horizontal, vertical) in [(-1., 6, 4), (1., 7, 5)] {
            let dx = 7.5 * sign;
            let dy = 3.75 * sign;
            let hx = 60. * sign;
            let vy = 30. * sign;
            for detail in [horizontal, vertical] {
                let mut packet = PointerScroll {
                    delta: (dx, dy),
                    v120: Some((hx, vy)),
                    source: ScrollSource::Wheel,
                    ..Default::default()
                };
                let mut client = AxisFrame::new(InputTime::from_millis(70))
                    .source(AxisSource::Wheel)
                    .value(Axis::Horizontal, dx)
                    .value(Axis::Vertical, dy)
                    .v120(Axis::Horizontal, hx as i32)
                    .v120(Axis::Vertical, vy as i32);
                assert!(claim_wheel_axes(
                    ScrollMode::Client,
                    &mut packet,
                    &mut client,
                    |button| button == detail
                ));
                if detail == horizontal {
                    assert_eq!(packet.delta, (dx, 0.));
                    assert_eq!(packet.v120, Some((hx, 0.)));
                    assert_eq!(client.axis, (0., dy));
                    assert_eq!(client.v120, Some((0, vy as i32)));
                } else {
                    assert_eq!(packet.delta, (0., dy));
                    assert_eq!(packet.v120, Some((0., vy)));
                    assert_eq!(client.axis, (dx, 0.));
                    assert_eq!(client.v120, Some((hx as i32, 0)));
                }
            }
        }
    }

    #[test]
    fn long_screenshot_keeps_even_bound_wheel_axes_with_the_page() {
        let mut packet = PointerScroll {
            delta: (7.5, -15.),
            v120: Some((60., -120.)),
            source: ScrollSource::Wheel,
            ..Default::default()
        };
        let mut client = AxisFrame::new(InputTime::from_millis(70))
            .source(AxisSource::Wheel)
            .value(Axis::Horizontal, 7.5)
            .value(Axis::Vertical, -15.)
            .v120(Axis::Horizontal, 60)
            .v120(Axis::Vertical, -120);
        assert!(!claim_wheel_axes(
            ScrollMode::Passthrough,
            &mut packet,
            &mut client,
            |_| true
        ));
        assert_eq!(client.axis, (7.5, -15.));
        assert_eq!(client.v120, Some((60, -120)));
    }

    #[test]
    fn smooth_and_unbound_scroll_stay_with_clients() {
        for source in [
            ScrollSource::Finger,
            ScrollSource::Continuous,
            ScrollSource::Wheel,
        ] {
            let mut packet = PointerScroll {
                delta: (0., 15.),
                source,
                ..Default::default()
            };
            let mut client = AxisFrame::new(InputTime::from_millis(11)).value(Axis::Vertical, 15.);
            assert!(!claim_wheel_axes(
                ScrollMode::Client,
                &mut packet,
                &mut client,
                |detail| detail == 4 || source != ScrollSource::Wheel
            ));
            assert_eq!(client.axis, (0., 15.));
            if source == ScrollSource::Wheel {
                assert!(claim_wheel_axes(
                    ScrollMode::Client,
                    &mut packet,
                    &mut client,
                    |detail| detail == 5
                ));
                assert_eq!(client.axis, (0., 0.));
                assert_eq!(packet.delta, (0., 15.));
            }
        }
    }
}
