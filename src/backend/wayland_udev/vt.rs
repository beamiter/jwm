//! Physical-seat VT switching and recovery. The libinput source alone can
//! request a VT. Client virtual keyboards never pass through this filter.
use super::*;
use crate::backend::common_define::keys::{KEY_F1, KEY_F12};
use crate::backend::wayland_udev::{remote_keyboard, viewer_handoff};
use smithay::backend::input::{InputTime, KeyState};
use smithay::input::keyboard::Keycode;

/// Smithay sees all libinput keyboards as one physical source. The seat
/// count is for this keycode, after the edge. Ignore a second keyboard's
/// duplicate press and keep modifiers held until the last release.
pub(super) fn physical_transition(edge: KeyState, seat_count: u32) -> bool {
    matches!(
        (edge, seat_count),
        (KeyState::Pressed, 1) | (KeyState::Released, 0)
    )
}

/// Reserve Ctrl+Alt+F1..F12 before locks, popups, inhibitors and bindings.
/// The F key never enters Smithay, even if libseat refuses the switch. Keep
/// its release paired with the press even when Ctrl/Alt are released first.
pub(super) fn route_key(
    state: &JwmWaylandState,
    shared: &Arc<Mutex<SharedState>>,
    key: Keycode,
    edge: KeyState,
    switch: impl FnOnce(i32),
) -> bool {
    let Ok(code) = u8::try_from(u32::from(key)) else {
        return false;
    };
    let number = {
        let mut s = shared.lock_safe();
        if edge == KeyState::Released {
            return s.vt_keys.remove(&code);
        }
        if s.vt_keys.contains(&code) {
            return true;
        }
        let sym = s.keysym_table[code as usize];
        if !(KEY_F1..=KEY_F12).contains(&sym) {
            return false;
        }
        (sym - KEY_F1 + 1) as i32
    };
    let Some(keyboard) = state.seat.get_keyboard() else {
        return false;
    };
    let m = keyboard.modifier_state();
    if !m.ctrl
        || !m.alt
        || m.shift
        || m.logo
        || m.iso_level3_shift
        || m.iso_level5_shift
        || keyboard.pressed_keys().contains(&key)
    {
        return false;
    }
    shared.lock_safe().vt_keys.insert(code);
    cancel_key_repeat_timer(&state.loop_handle, shared);
    switch(number);
    true
}

/// libinput drops devices without matching ups. Cancel delivery first, then
/// forget physical sequences so a reused touch slot or key works immediately.
pub(super) fn pause_input(state: &mut JwmWaylandState, shared: &Arc<Mutex<SharedState>>) {
    state.pending_pointer_dispatch = None;
    state.pending_pointer_warp = None;
    state.virtual_input_blocked = true;
    remote_keyboard::revoke(state, remote_keyboard::SEAT);
    viewer_handoff::escape(state);
    cancel_key_repeat_timer(&state.loop_handle, shared);
    {
        let mut s = shared.lock_safe();
        s.session_active = false;
        s.kms_pause_pending = true;
        s.vt_keys.clear();
        s.vt_handoff = Handoff::default();
        s.suppressed_keycodes.clear();
        s.mods_state = 0;
    }
    // Preserve structural events and terminate any gesture already known to
    // policy, including a queued End whose device owner has been cleared.
    state.pending_events.lock_safe().retain_mut(|event| {
        use crate::backend::gesture_swipe::SwipeInput;
        match event {
            BackendEvent::GestureSwipe(SwipeInput::End { cancelled, .. }) => {
                *cancelled = true;
                true
            }
            BackendEvent::KeyPress { .. }
            | BackendEvent::WmKeyboardShortcut { .. }
            | BackendEvent::KeyRelease { .. }
            | BackendEvent::ButtonPress { .. }
            | BackendEvent::ButtonRelease { .. }
            | BackendEvent::PointerScroll { .. }
            | BackendEvent::MotionNotify { .. }
            | BackendEvent::GestureSwipeAction { .. }
            | BackendEvent::GestureSwipe(_)
            | BackendEvent::MoveResizeRequest { .. } => false,
            _ => true,
        }
    });
    cancel_native_swipe(state);
    state.gesture_swipe_device = None;
    reconcile_touch_routes(state, shared);
    state.ime_pressed_buttons.clear();
    {
        let mut s = shared.lock_safe();
        s.touch_routes.cancel();
        s.button_routes.buttons.clear();
        s.button_routes.skip_wm_release.clear();
    }

    if let Some(keyboard) = state.seat.get_keyboard() {
        // Release only the physical source through XKB. Preserve toggle
        // locks, as well as any key another input source still holds. Do not
        // send fabricated releases to a new focus or for intercepted keys.
        let mut retired = Vec::new();
        for key in keyboard.pressed_keys() {
            if keyboard
                .input(
                    state,
                    key,
                    KeyState::Released,
                    SCOUNTER.next_serial(),
                    InputTime::now(),
                    |_, _, _| FilterResult::Intercept(()),
                )
                .is_some()
            {
                retired.push(key);
            }
        }
        keyboard.retire_forwarded_keys(&retired);
        state.reset_vt_keyboard_delivery(!retired.is_empty());
        let mods = mods_from_smithay(&keyboard.modifier_state()).bits();
        shared.lock_safe().mods_state = mods;
    }
    viewer_handoff::quarantine_key_finished(state);
    state.request_client_flush();
}

/// A successful request only acknowledges queuing. The seat may reject a
/// same-VT or unavailable target without ever sending PauseSession. Do not
/// extend the deadline under repeated requests or change session ownership.
#[derive(Default)]
pub(super) struct Handoff(Option<Instant>);

impl Handoff {
    const LIMIT: Duration = Duration::from_millis(500);

    pub(super) fn requested(&mut self, now: Instant) {
        self.0.get_or_insert(now + Self::LIMIT);
    }

    pub(super) fn next_wait(&mut self) -> Option<Duration> {
        self.0?;
        self.remaining(Instant::now())
    }

    fn remaining(&mut self, now: Instant) -> Option<Duration> {
        let wait = self.0?.saturating_duration_since(now);
        if wait.is_zero() {
            // One last nonblocking dispatch handles a notification that
            // arrived while another callback occupied the event loop.
            self.0 = None;
        }
        Some(wait)
    }
}

/// Input can return independently of DRM. Keep a single retry deadline so
/// libinput can recover even with no working output and no frame timer.
#[derive(Default)]
pub(super) struct InputResume {
    next: Option<Instant>,
    failures: u32,
}

impl InputResume {
    pub(super) fn suspend(&mut self, now: Instant) {
        self.next = Some(now);
        self.failures = 0;
    }

    pub(super) fn wakeup(&self, active: bool, now: Instant) -> Option<Duration> {
        self.next
            .filter(|_| active)
            .map(|t| t.saturating_duration_since(now))
    }

    pub(super) fn retry(
        &mut self,
        active: bool,
        now: Instant,
        resume: impl FnOnce() -> bool,
    ) -> bool {
        if self.wakeup(active, now) != Some(Duration::ZERO) {
            return false;
        }
        if resume() {
            self.next = None;
            return true;
        }
        self.next = Some(now + Duration::from_millis(250) * (1 << self.failures));
        self.failures = (self.failures + 1).min(5);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::wayland_udev::image_copy_capture::{
        authority_tests::App, wire_test_client::Server,
    };
    use smithay::input::keyboard::KeyboardSource;

    fn physical(state: &mut JwmWaylandState, code: u32, edge: KeyState) {
        let keyboard = state.seat.get_keyboard().unwrap();
        keyboard.input::<(), _>(
            state,
            code.into(),
            edge,
            SCOUNTER.next_serial(),
            InputTime::now(),
            |_, _, _| FilterResult::Forward,
        );
    }

    #[test]
    fn two_physical_keyboards_share_one_modifier_transition() {
        assert!(physical_transition(KeyState::Pressed, 1));
        assert!(!physical_transition(KeyState::Pressed, 2));
        assert!(!physical_transition(KeyState::Released, 1));
        assert!(physical_transition(KeyState::Released, 0));
    }

    #[test]
    fn physical_vt_chord_reserves_both_edges_even_under_lock() {
        let mut server = Server::new();
        let shared = Arc::new(Mutex::new(SharedState::default()));
        let mut keys = UdevKeyOps::new().unwrap();
        for code in [67u8, 96] {
            shared.lock_safe().keysym_table[code as usize] =
                keys.keysym_from_keycode(code).unwrap();
        }
        let state = &mut server.state;
        let f1 = 67u32.into();
        let f12 = 96u32.into();
        let mut switches = Vec::new();
        let mut route = |state: &JwmWaylandState, key, edge| {
            route_key(state, &shared, key, edge, |number| switches.push(number))
        };
        assert!(!route(state, f1, KeyState::Pressed));
        physical(state, 37, KeyState::Pressed);
        assert!(!route(state, f12, KeyState::Pressed));
        physical(state, 64, KeyState::Pressed);
        physical(state, 50, KeyState::Pressed);
        assert!(!route(state, f1, KeyState::Pressed));
        physical(state, 50, KeyState::Released);
        assert!(route(state, f1, KeyState::Pressed));
        assert!(route(state, f1, KeyState::Pressed));
        state.session_locked = true;
        assert!(route(state, f12, KeyState::Pressed));
        physical(state, 37, KeyState::Released);
        physical(state, 64, KeyState::Released);
        assert!(route(state, f1, KeyState::Released));
        assert!(route(state, f12, KeyState::Released));
        assert!(!route(state, f12, KeyState::Pressed));
        assert_eq!(switches, [1, 12]);
        assert!(state.seat.get_keyboard().unwrap().pressed_keys().is_empty());
    }

    #[test]
    fn pause_resets_physical_keys_and_client_repeat_without_replaying_stale_input() {
        let mut server = Server::new();
        let mut app = App::new(&mut server);
        let seat = app.client.bind("wl_seat", 7);
        let id = app.client.new_id();
        app.client.request(seat, 1, &[id]);
        server.roundtrip();
        let surface = server.state.surface_for_window(app.window).unwrap();
        server
            .state
            .set_keyboard_focus(Some(surface.clone()), SCOUNTER.next_serial());
        let keyboard = server.state.seat.get_keyboard().unwrap();
        physical(&mut server.state, 37, KeyState::Pressed);
        physical(&mut server.state, 64, KeyState::Pressed);
        physical(&mut server.state, 38, KeyState::Pressed);
        server.roundtrip();
        assert!(
            app.client
                .events()
                .iter()
                .any(|e| e.sender == id && e.opcode == 3 && e.args[2] == 30)
        );
        let shared = Arc::new(Mutex::new(SharedState::default()));
        {
            let mut s = shared.lock_safe();
            s.suppressed_keycodes.insert(39);
            s.vt_keys.insert(67);
            s.vt_handoff.requested(Instant::now());
            assert!(s.touch_routes.down(Some(0).into()));
            s.button_routes.button(272, true, false);
            s.button_routes.skip_wm_release.insert(272);
        }
        {
            let mut pending = server.backend_events.lock_safe();
            pending.clear();
            pending.push_back(BackendEvent::ScreenLayoutChanged);
            pending.push_back(BackendEvent::KeyPress {
                keycode: 39,
                state: 0,
                time: 0,
                repeat: true,
            });
            pending.push_back(BackendEvent::MotionNotify {
                target: HitTarget::Background { output: None },
                root_x: 5.0,
                root_y: 9.0,
                time: 0,
            });
        }
        pause_input(&mut server.state, &shared);
        server.roundtrip();
        let events: Vec<_> = app
            .client
            .events()
            .into_iter()
            .filter(|e| e.sender == id)
            .collect();
        assert!(
            events.iter().any(|e| e.opcode == 2),
            "leave stops client repeat"
        );
        assert!(
            events.iter().any(|e| e.opcode == 1 && e.args[2] == 0),
            "enter carries no stale keys"
        );
        assert!(
            !events.iter().any(|e| e.opcode == 3),
            "no synthetic releases"
        );
        assert_eq!(keyboard.current_focus(), Some(surface));
        assert!(keyboard.pressed_keys().is_empty());
        assert!(!keyboard.modifier_state().ctrl && !keyboard.modifier_state().alt);
        assert!(server.state.virtual_input_blocked);
        assert!(matches!(
            server.backend_events.lock_safe().front(),
            Some(BackendEvent::ScreenLayoutChanged)
        ));
        assert!(!server.backend_events.lock_safe().iter().any(|e| matches!(
            e,
            BackendEvent::KeyPress { .. } | BackendEvent::MotionNotify { .. }
        )));
        let mut s = shared.lock_safe();
        assert!(!s.session_active && s.kms_pause_pending);
        assert_eq!(s.vt_handoff.next_wait(), None);
        assert!(s.vt_keys.is_empty() && s.suppressed_keycodes.is_empty());
        assert!(s.button_routes.buttons.is_empty() && s.button_routes.skip_wm_release.is_empty());
        s.touch_routes.set_modal(false);
        assert!(s.touch_routes.down(Some(0).into()));
    }

    #[test]
    fn stale_popup_restore_cannot_replace_a_new_focus_or_cross_a_lock() {
        let mut server = Server::new();
        let old = App::new(&mut server);
        let new = App::new(&mut server);
        let keyboard = server.state.seat.get_keyboard().unwrap();
        let current = server.state.surface_for_window(new.window).unwrap();
        server
            .state
            .set_keyboard_focus(Some(current.clone()), SCOUNTER.next_serial());
        server.state.popup_grab_toplevel = Some(old.window);
        server.state.popup_grab_prev_kbd_focus = server.state.surface_for_window(old.window);
        server.state.reset_vt_keyboard_delivery(true);
        assert_eq!(keyboard.current_focus(), Some(current));
        assert!(server.state.popup_grab_prev_kbd_focus.is_none());
        server.state.session_locked = true;
        server.state.reset_vt_keyboard_delivery(true);
        assert!(
            keyboard.current_focus().is_none(),
            "do not re-enter the desktop while locked"
        );
    }

    #[test]
    fn pause_preserves_auxiliary_holds_and_xkb_locks() {
        let mut server = Server::new();
        let state = &mut server.state;
        let keyboard = state.seat.get_keyboard().unwrap();
        let aux = KeyboardSource::new_auxiliary();
        let key = 38u32.into();
        physical(state, 66, KeyState::Pressed);
        physical(state, 66, KeyState::Released);
        assert!(keyboard.modifier_state().caps_lock);
        physical(state, 38, KeyState::Pressed);
        keyboard.input_from_source::<(), _>(
            aux,
            state,
            key,
            KeyState::Pressed,
            SCOUNTER.next_serial(),
            InputTime::now(),
            |_, _, _| FilterResult::Forward,
        );
        pause_input(state, &Arc::new(Mutex::new(SharedState::default())));
        assert_eq!(keyboard.pressed_keys(), HashSet::from([key]));
        assert!(keyboard.modifier_state().caps_lock);
        keyboard.release_source(state, aux);
        assert!(keyboard.pressed_keys().is_empty());
    }

    #[test]
    fn a_switch_without_pause_expires_even_with_repeated_requests() {
        let mut handoff = Handoff::default();
        let now = Instant::now();
        assert_eq!(handoff.next_wait(), None);
        handoff.requested(now);
        assert_eq!(handoff.remaining(now), Some(Handoff::LIMIT));
        let half = Handoff::LIMIT / 2;
        handoff.requested(now + half);
        assert_eq!(handoff.remaining(now + half), Some(half));
        assert_eq!(
            handoff.remaining(now + Handoff::LIMIT),
            Some(Duration::ZERO)
        );
        assert_eq!(handoff.next_wait(), None);
    }

    #[test]
    fn resume_deadlines_sleep_while_inactive_and_survive_long_device_outages() {
        let mut input = InputResume::default();
        let mut now = Instant::now();
        assert_eq!(input.wakeup(true, now), None);
        input.suspend(now);
        assert!(!input.retry(false, now, || panic!("inactive resume")));
        assert_eq!(input.wakeup(false, now), None);
        for ms in [250, 500, 1000, 2000, 4000, 8000, 8000] {
            assert!(!input.retry(true, now, || false));
            let delay = Duration::from_millis(ms);
            assert_eq!(input.wakeup(true, now), Some(delay));
            assert!(!input.retry(true, now, || panic!("early retry")));
            now += delay;
        }
        assert!(input.retry(true, now, || true));
        assert_eq!(input.wakeup(true, now), None);
        input.suspend(now);
        assert!(input.retry(true, now, || true));
        let mut kms = KmsReinitRetry::default();
        for _ in 0..KmsReinitRetry::MAX_RETRIES {
            assert!(kms.on_probe_failure(true).is_some());
        }
        for _ in 0..3 {
            assert_eq!(kms.on_probe_failure(true), Some(Duration::from_secs(15)));
        }
        assert_eq!(kms.on_probe_failure(false), None);
    }
}
