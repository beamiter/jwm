//! Maintain physical event order across a calloop batch. The first key,
//! button or scroll can start or end a policy grab. Dispatch later input
//! only after policy has handled that edge, still before the next render.
use super::state::JwmWaylandState;
use crate::backend::wayland_scroll;
use smithay::backend::input::{InputBackend, InputEvent, InputTime};
use smithay::input::pointer::{self, MotionEvent};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, SERIAL_COUNTER};
use std::collections::VecDeque;
#[cfg(feature = "backend-wayland-udev")]
use std::time::Instant;

pub(crate) struct Sample<B: InputBackend> {
    pub(crate) event: InputEvent<B>,
    owner: (bool, u64),
    #[cfg(feature = "backend-wayland-udev")]
    pub(crate) received: Instant,
}

impl<B: InputBackend> Sample<B> {
    pub(crate) fn stale(&self, state: &JwmWaylandState) -> bool {
        self.owner != (state.session_locked, state.session_lock_epoch)
    }

    fn needs_policy(&self) -> bool {
        !self.owner.0
            && matches!(
                self.event,
                InputEvent::Keyboard { .. }
                    | InputEvent::PointerButton { .. }
                    | InputEvent::PointerAxis { .. }
            )
    }
}

pub(crate) struct InputBatch<B: InputBackend> {
    awaiting_policy: bool,
    deferred: VecDeque<Sample<B>>,
}

impl<B: InputBackend> InputBatch<B> {
    pub(crate) fn new() -> Self {
        Self {
            awaiting_policy: false,
            deferred: VecDeque::new(),
        }
    }

    /// Pure motion stays on the normal path, without allocating or queueing.
    pub(crate) fn receive(
        &mut self,
        state: &JwmWaylandState,
        event: InputEvent<B>,
    ) -> Option<Sample<B>> {
        let sample = Sample {
            event,
            owner: (state.session_locked, state.session_lock_epoch),
            #[cfg(feature = "backend-wayland-udev")]
            received: Instant::now(),
        };
        if self.awaiting_policy {
            self.deferred.push_back(sample);
            None
        } else {
            self.awaiting_policy = sample.needs_policy();
            Some(sample)
        }
    }

    /// Drain one sample at a time. Callers drop the borrow before invoking
    /// policy or dispatching any other source (including the VT notifier).
    pub(crate) fn resume(&mut self) -> Option<Sample<B>> {
        let next = self.deferred.pop_front();
        self.awaiting_policy =
            !self.deferred.is_empty() || next.as_ref().is_some_and(Sample::needs_policy);
        next
    }

    /// The host has retired all physical holds on focus loss or VT pause.
    /// Device changes still have to reach the backend when the seat resumes.
    pub(crate) fn pause(&mut self) {
        self.deferred.retain(|sample| {
            matches!(
                sample.event,
                InputEvent::DeviceAdded { .. } | InputEvent::DeviceRemoved { .. }
            )
        });
        self.awaiting_policy = !self.deferred.is_empty();
    }
}

/// Clear a grab without restoring its previous pending focus. Smithay's
/// public unset_grab restores that focus and can send an old client motion.
/// A following None motion removes this synchronous fence without restoring focus.
struct FocusFence(pointer::GrabStartData<JwmWaylandState>);

macro_rules! fence_events {
    ($($name:ident($event:ident);)*) => {$(
        fn $name(&mut self, _: &mut JwmWaylandState, _: &mut pointer::PointerInnerHandle<'_, JwmWaylandState>, _: &pointer::$event) {}
    )*};
}

impl pointer::PointerGrab<JwmWaylandState> for FocusFence {
    fn motion(
        &mut self,
        state: &mut JwmWaylandState,
        handle: &mut pointer::PointerInnerHandle<'_, JwmWaylandState>,
        _: Option<(WlSurface, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        handle.motion(state, None, event);
        handle.unset_grab(self, state, event.serial, event.time, false);
    }
    fn relative_motion(
        &mut self,
        _: &mut JwmWaylandState,
        _: &mut pointer::PointerInnerHandle<'_, JwmWaylandState>,
        _: Option<(WlSurface, Point<f64, Logical>)>,
        _: &pointer::RelativeMotionEvent,
    ) {
    }
    fn axis(
        &mut self,
        _: &mut JwmWaylandState,
        _: &mut pointer::PointerInnerHandle<'_, JwmWaylandState>,
        _: pointer::AxisFrame,
    ) {
    }
    fn frame(
        &mut self,
        _: &mut JwmWaylandState,
        _: &mut pointer::PointerInnerHandle<'_, JwmWaylandState>,
    ) {
    }
    fence_events! {
        button(ButtonEvent);
        gesture_swipe_begin(GestureSwipeBeginEvent);
        gesture_swipe_update(GestureSwipeUpdateEvent);
        gesture_swipe_end(GestureSwipeEndEvent);
        gesture_pinch_begin(GesturePinchBeginEvent);
        gesture_pinch_update(GesturePinchUpdateEvent);
        gesture_pinch_end(GesturePinchEndEvent);
        gesture_hold_begin(GestureHoldBeginEvent);
        gesture_hold_end(GestureHoldEndEvent);
    }
    fn start_data(&self) -> &pointer::GrabStartData<JwmWaylandState> {
        &self.0
    }
    fn unset(&mut self, _: &mut JwmWaylandState) {}
}

pub(crate) fn clear_pointer_focus(
    state: &mut JwmWaylandState,
    pointer: &pointer::PointerHandle<JwmWaylandState>,
) {
    let location = state.pointer_location;
    let event = MotionEvent {
        location,
        serial: SERIAL_COUNTER.next_serial(),
        time: InputTime::from_millis(0),
    };
    if !pointer.is_grabbed() {
        wayland_scroll::motion(pointer, state, None, &event);
        return;
    }
    pointer.set_grab(
        state,
        FocusFence(pointer::GrabStartData {
            focus: None,
            button: 0,
            location,
        }),
        SERIAL_COUNTER.next_serial(),
        pointer::Focus::Clear,
    );
    // Focus::Clear changes focus directly. Dispatch one motion through the
    // temporary grab so it can remove itself without restoring that focus.
    pointer.motion(state, None, &event);
}

/// Retest the scene when a WM grab ends. The pointer may not move again
/// before a click, and the previous surface may have moved or disappeared.
pub(crate) fn restore_pointer_focus(
    state: &mut JwmWaylandState,
    pointer: &pointer::PointerHandle<JwmWaylandState>,
) {
    if state.session_locked || pointer.is_grabbed() {
        return;
    }
    let location = state.pointer_location;
    let focus = state.contact_focus(location);
    wayland_scroll::motion(
        pointer,
        state,
        focus,
        &MotionEvent {
            location,
            serial: SERIAL_COUNTER.next_serial(),
            time: InputTime::now(),
        },
    );
}
