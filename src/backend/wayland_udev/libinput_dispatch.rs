//! Physical seat events. A single calloop dispatch can drain a whole
//! shortcut sequence or a press, motion and release. Let policy handle the
//! first edge before deciding who owns subsequent events in that batch.
use super::*;
use crate::backend::wayland::input::InputBatch;
use crate::backend::wayland_udev::input_config::InputDevices;
use smithay::backend::input::{
    AbsolutePositionEvent, Event as InputEventExt, GestureBeginEvent as GestureBeginEventTrait,
    GestureEndEvent as GestureEndEventTrait,
    GesturePinchUpdateEvent as GesturePinchUpdateEventTrait,
    GestureSwipeUpdateEvent as GestureSwipeUpdateEventTrait, InputEvent, KeyboardKeyEvent,
    PointerButtonEvent, PointerMotionEvent, TouchEvent as TouchEventTrait,
};

type PhysicalEvent = InputEvent<LibinputInputBackend>;

fn device_event(event: &PhysicalEvent) -> bool {
    matches!(
        event,
        InputEvent::DeviceAdded { .. } | InputEvent::DeviceRemoved { .. }
    )
}

pub(super) struct PhysicalInput {
    shared: Arc<Mutex<SharedState>>,
    session: LibSeatSession,
    devices: Rc<RefCell<InputDevices>>,
    toast_swallowed_buttons: HashSet<u32>,
    desktop: desktop_input::DesktopInput,
    batch: InputBatch<LibinputInputBackend>,
}

impl PhysicalInput {
    pub(super) fn new(
        shared: Arc<Mutex<SharedState>>,
        session: LibSeatSession,
        devices: Rc<RefCell<InputDevices>>,
    ) -> Self {
        Self {
            shared,
            session,
            devices,
            toast_swallowed_buttons: HashSet::new(),
            batch: InputBatch::new(),
            desktop: Default::default(),
        }
    }

    pub(super) fn receive(&mut self, state: &mut JwmWaylandState, event: PhysicalEvent) {
        if !device_event(&event) {
            let shared = self.shared.lock_safe();
            if !shared.session_active || shared.kms_pause_pending {
                return;
            }
        }
        if let Some(sample) = self.batch.receive(state, event) {
            self.dispatch(state, sample.event, sample.received);
        }
    }

    pub(super) fn pause(&mut self) {
        self.batch.pause();
        self.desktop = Default::default();
        self.toast_swallowed_buttons.clear();
    }

    pub(super) fn resume_desktop(&mut self, state: &mut JwmWaylandState) -> bool {
        self.desktop.dispatch_next(state, &self.shared)
    }

    pub(super) fn resume(&mut self, state: &mut JwmWaylandState) -> bool {
        let Some(sample) = self.batch.resume() else {
            return false;
        };
        if !device_event(&sample.event) && sample.stale(state) {
            self.retire_stale(state, sample.event);
        } else {
            self.dispatch(state, sample.event, sample.received);
        }
        true
    }

    // A lock transition cancels delivery. Still retire physical holds whose
    // release was already read, so an old modifier or drag cannot get stuck.
    fn retire_stale(&mut self, state: &mut JwmWaylandState, event: PhysicalEvent) {
        use smithay::backend::input::{ButtonState, KeyState};
        reconcile_touch_routes(state, &self.shared);
        match event {
            InputEvent::Keyboard { event }
                if event.state() == KeyState::Released
                    && vt::physical_transition(event.state(), event.seat_key_count()) =>
            {
                self.desktop.forget_key(event.key_code());
                keyboard_input::retire(state, &self.shared, event.key_code(), event.time());
            }
            InputEvent::PointerButton { event } if event.state() == ButtonState::Released => {
                let code = event.button_code();
                self.toast_swallowed_buttons.remove(&code);
                let mut shared = self.shared.lock_safe();
                shared.button_routes.button(code, false, false);
                shared.button_routes.skip_wm_release.remove(&code);
            }
            InputEvent::TouchUp { event } => {
                self.shared.lock_safe().touch_routes.up(event.slot());
            }
            _ => {}
        }
    }

    fn dispatch(&mut self, state: &mut JwmWaylandState, event: PhysicalEvent, received: Instant) {
        let shared = &self.shared;
        let device_event = device_event(&event);
        if !device_event {
            self.desktop.local_activity(state, shared);
        }
        crate::backend::wayland_udev::remote_keyboard::revoke(
            state,
            crate::backend::wayland_udev::remote_keyboard::LOCAL,
        );
        reconcile_touch_routes(state, shared);
        let (gesture_modal, wm_swipe_allowed, session_active) = {
            let s = shared.lock_safe();
            (
                !s.session_active
                    || (!state.session_locked
                        && (s.screenshot_grab_active
                            || s.system_ui_grab_active
                            || s.button_routes.shortcut.is_some())),
                !state.session_locked
                    && s.allows_wm_swipe(state.gesture_swipe_id, state.gesture_swipe.fingers),
                s.session_active,
            )
        };
        if gesture_modal && !wm_swipe_allowed {
            cancel_native_swipe(state);
        }
        if !device_event {
            state.idle_notifier_state.notify_activity(&state.seat);
            state.last_input = received;
        }
        if matches!(
            &event,
            InputEvent::PointerMotion { .. }
                | InputEvent::PointerMotionAbsolute { .. }
                | InputEvent::PointerButton { .. }
                | InputEvent::PointerAxis { .. }
        ) {
            state.pending_pointer_dispatch =
                (session_active && !state.session_locked).then_some(state.last_input);
            // Validate the old position before motion: an ordinary
            // leave stays resumable; a scene change revokes first.
            refresh_viewer_handoff_pointer_input(state);
        }

        match event {
            InputEvent::DeviceAdded { device } => {
                self.devices
                    .borrow_mut()
                    .added(device, crate::config::CONFIG.load().input());
            }
            InputEvent::DeviceRemoved { device } => {
                self.desktop.forget_modifiers();
                self.devices.borrow_mut().removed(&device);
                shared
                    .lock_safe()
                    .button_routes
                    .remove_device(device.sysname());
                crate::backend::wayland_scroll::remove_device(state, device.sysname());
                if [
                    &state.gesture_swipe_device,
                    &state.gesture_pinch_device,
                    &state.gesture_hold_device,
                ]
                .into_iter()
                .any(|owner| owner.as_deref() == Some(device.sysname()))
                {
                    cancel_native_swipe(state);
                    state.gesture_swipe_device = None;
                }
            }
            InputEvent::PointerMotion { event, .. } => {
                let delta = event.delta();
                let time = event.time();
                if let Some(event) = pointer_input::motion(
                    state,
                    shared,
                    time,
                    |s| (s.pointer_x + delta.x, s.pointer_y + delta.y),
                    Some(RelativeMotionEvent {
                        delta,
                        delta_unaccel: event.delta_unaccel(),
                        time,
                    }),
                ) {
                    state.pending_events.lock_safe().push_back(event);
                }
            }
            InputEvent::PointerMotionAbsolute { event, .. } => {
                if let Some(event) = pointer_input::motion(
                    state,
                    shared,
                    event.time(),
                    |s| {
                        let (w, h, origin_x, origin_y) = output_bounds(s.enabled_outputs());
                        let pos = event.position_transformed(smithay::utils::Size::from((w, h)));
                        (origin_x as f64 + pos.x, origin_y as f64 + pos.y)
                    },
                    None,
                ) {
                    state.pending_events.lock_safe().push_back(event);
                }
            }
            InputEvent::PointerButton { event, .. } => {
                use crate::backend::wayland_udev::remote_desktop::file_drop;
                let release = file_drop::before_button(state, event.button_code(), event.state());
                if let Some(event) = pointer_input::button(
                    state,
                    shared,
                    &mut self.toast_swallowed_buttons,
                    pointer_input::ButtonSource::Local(event.device().sysname()),
                    event.button_code(),
                    event.state(),
                    event.time(),
                ) {
                    state.pending_events.lock_safe().push_back(event);
                }
                if let Some(release) = release {
                    file_drop::released(state, release);
                }
            }
            InputEvent::Keyboard { event, .. } => {
                let time = InputEventExt::time(&event);
                let keycode = event.key_code();
                let state_key = event.state();
                if !vt::physical_transition(state_key, event.seat_key_count()) {
                    return;
                }
                if self.desktop.physical_key(state, shared, keycode, state_key) {
                    return;
                }
                if vt::route_key(state, shared, keycode, state_key, |number| {
                    match self.session.change_vt(number) {
                        Ok(()) => shared.lock_safe().vt_handoff.requested(Instant::now()),
                        Err(error) => log::warn!("[udev] failed to switch to VT {number}: {error}"),
                    }
                }) {
                    return;
                }
                keyboard_input::key(state, shared, keycode, state_key, time);
            }
            InputEvent::PointerAxis { event, .. } => {
                let (mode, x, y, output, mods) = {
                    let s = shared.lock_safe();
                    let mode = scroll_mode(state, &s);
                    let (x, y) = (s.pointer_x, s.pointer_y);
                    (
                        mode,
                        x,
                        y,
                        output_at(s.enabled_outputs(), x, y),
                        s.mods_state,
                    )
                };
                crate::backend::wayland_scroll::axis(
                    state,
                    &event,
                    mode,
                    true,
                    HitTarget::Background { output },
                    mods,
                    x,
                    y,
                );
            }
            InputEvent::TouchDown { event, .. } => {
                let time = event.time();
                let slot = event.slot();
                if !shared.lock_safe().touch_routes.down(slot) {
                    return;
                }
                let (w, h, origin_x, origin_y) = {
                    let s = shared.lock_safe();
                    output_bounds(s.enabled_outputs())
                };
                let pos = event.position_transformed(smithay::utils::Size::from((w, h)));
                let pos: Point<f64, Logical> =
                    (origin_x as f64 + pos.x, origin_y as f64 + pos.y).into();
                let focus = state.contact_focus(pos);
                if let Some(touch) = state.seat.get_touch() {
                    touch.down(
                        state,
                        focus,
                        &smithay::input::touch::DownEvent {
                            slot,
                            location: pos,
                            serial: SCOUNTER.next_serial(),
                            time,
                        },
                    );
                }
            }
            InputEvent::TouchMotion { event, .. } => {
                let time = event.time();
                let slot = event.slot();
                if !shared.lock_safe().touch_routes.motion(slot) {
                    return;
                }
                let (w, h, origin_x, origin_y) = {
                    let s = shared.lock_safe();
                    output_bounds(s.enabled_outputs())
                };
                let pos = event.position_transformed(smithay::utils::Size::from((w, h)));
                let pos: Point<f64, Logical> =
                    (origin_x as f64 + pos.x, origin_y as f64 + pos.y).into();
                let focus = state.contact_focus(pos);
                if let Some(touch) = state.seat.get_touch() {
                    touch.motion(
                        state,
                        focus,
                        &smithay::input::touch::MotionEvent {
                            slot,
                            location: pos,
                            time,
                        },
                    );
                }
            }
            InputEvent::TouchUp { event, .. } => {
                let time = event.time();
                let slot = event.slot();
                if !shared.lock_safe().touch_routes.up(slot) {
                    return;
                }
                if let Some(touch) = state.seat.get_touch() {
                    touch.up(
                        state,
                        &smithay::input::touch::UpEvent {
                            slot,
                            serial: SCOUNTER.next_serial(),
                            time,
                        },
                    );
                }
            }
            InputEvent::TouchCancel { .. } => {
                shared.lock_safe().touch_routes.cancel();
                if let Some(touch) = state.seat.get_touch() {
                    touch.unset_grab(state);
                    touch.cancel(state);
                }
            }
            InputEvent::TouchFrame { .. } => {
                if shared.lock_safe().touch_routes.frame()
                    && let Some(touch) = state.seat.get_touch()
                {
                    touch.frame(state);
                }
            }
            InputEvent::GestureSwipeBegin { event, .. } => {
                use crate::backend::gesture_swipe::{SwipeInput, next_swipe_id};
                let device = event.device().sysname().to_owned();
                if native_gesture_has_other_device(state, &device) {
                    return;
                }
                cancel_native_swipe(state);
                state.gesture_swipe_device = Some(device);
                let fingers = event.fingers();
                let cfg = crate::config::CONFIG.load();
                let accepts_begin = shared.lock_safe().allows_wm_swipe(0, fingers);
                let intercept = accepts_begin
                    && !state.session_locked
                    && gesture_swipe_should_intercept(fingers, &cfg.behavior().gesture_swipe);
                state
                    .gesture_swipe
                    .begin(fingers, intercept || gesture_modal);
                state.gesture_swipe.config_signature = cfg.gesture_swipe_signature();
                if intercept {
                    let id = next_swipe_id();
                    state.gesture_swipe_id = id;
                    state
                        .pending_events
                        .lock_safe()
                        .push_back(BackendEvent::GestureSwipe(SwipeInput::Begin {
                            id,
                            fingers,
                            config_signature: cfg.gesture_swipe_signature(),
                        }));
                } else if !gesture_modal && let Some(pointer) = state.seat.get_pointer() {
                    pointer.gesture_swipe_begin(
                        state,
                        &smithay::input::pointer::GestureSwipeBeginEvent {
                            serial: SCOUNTER.next_serial(),
                            time: event.time(),
                            fingers,
                        },
                    );
                }
            }
            InputEvent::GestureSwipeUpdate { event, .. } => {
                if state.gesture_swipe_device.as_deref() != Some(event.device().sysname()) {
                    return;
                }
                if state.gesture_swipe.intercept {
                    if state.gesture_swipe_id != 0 {
                        let d = event.delta();
                        state
                            .pending_events
                            .lock_safe()
                            .push_back(BackendEvent::GestureSwipe(
                                crate::backend::gesture_swipe::SwipeInput::Update {
                                    id: state.gesture_swipe_id,
                                    dx: d.x,
                                    dy: d.y,
                                    time: event.time().millis(),
                                },
                            ));
                    }
                } else if let Some(pointer) = state.seat.get_pointer() {
                    pointer.gesture_swipe_update(
                        state,
                        &smithay::input::pointer::GestureSwipeUpdateEvent {
                            time: event.time(),
                            delta: event.delta(),
                        },
                    );
                }
            }
            InputEvent::GestureSwipeEnd { event, .. } => {
                if state.gesture_swipe_device.as_deref() != Some(event.device().sysname()) {
                    return;
                }
                if state.gesture_swipe.intercept {
                    if state.gesture_swipe_id != 0 {
                        state
                            .pending_events
                            .lock_safe()
                            .push_back(BackendEvent::GestureSwipe(
                                crate::backend::gesture_swipe::SwipeInput::End {
                                    id: state.gesture_swipe_id,
                                    cancelled: event.cancelled()
                                        || state.session_locked
                                        || (gesture_modal && !wm_swipe_allowed),
                                    time: event.time().millis(),
                                },
                            ));
                    }
                } else if let Some(pointer) = state.seat.get_pointer() {
                    pointer.gesture_swipe_end(
                        state,
                        &smithay::input::pointer::GestureSwipeEndEvent {
                            serial: SCOUNTER.next_serial(),
                            time: event.time(),
                            cancelled: event.cancelled(),
                        },
                    );
                }
                state.gesture_swipe_device = None;
                state.gesture_swipe_id = 0;
                state.gesture_swipe = Default::default();
            }
            InputEvent::GesturePinchBegin { event, .. } => {
                if gesture_modal {
                    return;
                }
                let device = event.device().sysname().to_owned();
                if native_gesture_has_other_device(state, &device) {
                    return;
                }
                cancel_native_swipe(state);
                state.gesture_swipe_device = None;
                state.gesture_pinch_device = Some(device);
                state.gesture_pinch_scale = 1.0;
                if let Some(pointer) = state.seat.get_pointer() {
                    pointer.gesture_pinch_begin(
                        state,
                        &smithay::input::pointer::GesturePinchBeginEvent {
                            serial: SCOUNTER.next_serial(),
                            time: event.time(),
                            fingers: event.fingers(),
                        },
                    );
                }
            }
            InputEvent::GesturePinchUpdate { event, .. } => {
                if state.gesture_pinch_device.as_deref() != Some(event.device().sysname()) {
                    return;
                }
                let scale = event.scale();
                let prev = state.gesture_pinch_scale;
                if scale.is_finite() && scale > 0.0 {
                    state.gesture_pinch_scale = scale;
                }
                if let Some(pointer) = state.seat.get_pointer() {
                    if !gesture_modal
                        && !state.session_locked
                        && pointer.current_focus().is_none()
                        && scale.is_finite()
                        && prev.is_finite()
                        && scale > 0.0
                        && prev > 0.0
                    {
                        let ratio = scale / prev;
                        let steps = (ratio.ln() * 6.0).clamp(-8.0, 8.0);
                        if steps.abs() > 1e-4 {
                            let loc = pointer.current_location();
                            state.push_event(BackendEvent::CelestialPinch {
                                root_x: loc.x,
                                root_y: loc.y,
                                scale_delta: steps,
                            });
                        }
                    } else {
                        pointer.gesture_pinch_update(
                            state,
                            &smithay::input::pointer::GesturePinchUpdateEvent {
                                time: event.time(),
                                delta: event.delta(),
                                scale,
                                rotation: event.rotation(),
                            },
                        );
                    }
                }
            }
            InputEvent::GesturePinchEnd { event, .. } => {
                if state.gesture_pinch_device.as_deref() != Some(event.device().sysname()) {
                    return;
                }
                state.gesture_pinch_device = None;
                state.gesture_pinch_scale = 1.0;
                if let Some(pointer) = state.seat.get_pointer() {
                    pointer.gesture_pinch_end(
                        state,
                        &smithay::input::pointer::GesturePinchEndEvent {
                            serial: SCOUNTER.next_serial(),
                            time: event.time(),
                            cancelled: event.cancelled(),
                        },
                    );
                }
            }
            InputEvent::GestureHoldBegin { event, .. } => {
                if gesture_modal {
                    if state.scroll_routes.belongs_to_wm() {
                        crate::backend::wayland_scroll::cancel_wm_device(
                            state,
                            event.device().sysname(),
                            event.time().millis(),
                        );
                    }
                    return;
                }
                let device = event.device().sysname().to_owned();
                if native_gesture_has_other_device(state, &device) {
                    return;
                }
                cancel_native_swipe(state);
                state.gesture_swipe_device = None;
                state.gesture_hold_device = Some(device);
                if let Some(pointer) = state.seat.get_pointer() {
                    pointer.gesture_hold_begin(
                        state,
                        &smithay::input::pointer::GestureHoldBeginEvent {
                            serial: SCOUNTER.next_serial(),
                            time: event.time(),
                            fingers: event.fingers(),
                        },
                    );
                }
            }
            InputEvent::GestureHoldEnd { event, .. } => {
                if state.gesture_hold_device.as_deref() != Some(event.device().sysname()) {
                    return;
                }
                state.gesture_hold_device = None;
                if let Some(pointer) = state.seat.get_pointer() {
                    pointer.gesture_hold_end(
                        state,
                        &smithay::input::pointer::GestureHoldEndEvent {
                            serial: SCOUNTER.next_serial(),
                            time: event.time(),
                            cancelled: event.cancelled(),
                        },
                    );
                }
            }
            _ => {}
        }

        state.discard_locked_wm_input();
        state.request_client_flush();
    }
}
