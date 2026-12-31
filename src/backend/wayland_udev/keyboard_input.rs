//! Libinput keyboard edges after the physical seat count and VT filter.
//! The policy queue and the Wayland client see the same ownership decision.
use super::*;
use crate::backend::wayland_udev::viewer_handoff;
use smithay::backend::input::{InputTime, KeyState};
use smithay::input::keyboard::Keycode;

/// Retire a physical release that crossed a lock boundary while waiting
/// for policy. The new focus must never see the previous owner's key.
pub(super) fn retire(
    state: &mut JwmWaylandState,
    shared: &Arc<Mutex<SharedState>>,
    keycode: Keycode,
    time: InputTime,
) {
    cancel_key_repeat_timer(&state.loop_handle, shared);
    let code = u32::from(keycode);
    {
        let mut s = shared.lock_safe();
        s.suppressed_keycodes.remove(&code);
        if let Ok(code) = u8::try_from(code) {
            s.vt_keys.remove(&code);
        }
    }
    let mods = crate::backend::wayland_key_ops::retire_key(state, keycode, time);
    shared.lock_safe().mods_state = mods;
    viewer_handoff::quarantine_key_finished(state);
    state.request_client_flush();
}

pub(super) fn key(
    state: &mut JwmWaylandState,
    shared: &Arc<Mutex<SharedState>>,
    keycode: Keycode,
    edge: KeyState,
    time: InputTime,
) {
    let serial = SCOUNTER.next_serial();
    if state.route_locked_keyboard_input(keycode, edge, serial, time) {
        let mods = state
            .seat
            .get_keyboard()
            .map(|keyboard| mods_from_smithay(&keyboard.modifier_state()).bits())
            .unwrap_or_default();
        {
            let mut s = shared.lock_safe();
            s.suppressed_keycodes.clear();
            s.mods_state = mods;
        }
        cancel_key_repeat_timer(&state.loop_handle, shared);
        return;
    }

    let (grabbed, stale_timer) = {
        let mut s = shared.lock_safe();
        let (_, token) = refresh_shortcut_snapshot(&mut s);
        (s.wm_owns_keyboard(), token)
    };
    if let Some(token) = stale_timer {
        state.loop_handle.remove(token);
    }

    // A handoff with held keys must finish before any best-effort pointer
    // focus. Never hold SharedState across a Smithay focus callback.
    if grabbed || state.exclusive_keyboard_layer().is_some() {
        viewer_handoff::escape(state);
    } else {
        let mut suppressed = std::mem::take(&mut shared.lock_safe().suppressed_keycodes);
        let routed = route_viewer_handoff_keyboard(
            state,
            keycode,
            edge,
            serial,
            time,
            &CONFIG.load(),
            &mut suppressed,
        );
        {
            let mut s = shared.lock_safe();
            s.suppressed_keycodes = suppressed;
            if let Some(outcome) = &routed {
                s.mods_state = outcome.mods;
            }
        }
        if let Some(outcome) = routed {
            cancel_key_repeat_timer(&state.loop_handle, shared);
            if let Some((keycode, mods)) = outcome.wm_key {
                state
                    .pending_events
                    .lock_safe()
                    .push_back(BackendEvent::KeyPress {
                        keycode,
                        state: mods,
                        time: time.millis(),
                        repeat: false,
                    });
            }
            return;
        }
    }

    // Smithay already reports XKB codes (evdev + 8). Only narrow for JWM's
    // shortcut table. The seat still needs both edges of higher keycodes.
    let code = u32::from(keycode);
    let pressed = edge == KeyState::Pressed;
    let (raw_key_state, policy) =
        desktop_key(state, keycode, edge, serial, time, grabbed, |modifiers| {
            let mut s = shared.lock_safe();
            let claim = grabbed
                || (pressed
                    && u8::try_from(code).is_ok_and(|keycode| {
                        let keysym = s.keysym_table[keycode as usize];
                        let mods = mods_from_smithay(modifiers) & allowed_shortcut_mods();
                        s.key_bindings
                            .iter()
                            .any(|binding| binding.keysym == keysym && binding.mods == mods)
                    }));
            filter_key_edge(&mut s.suppressed_keycodes, code, pressed, claim)
        });
    let mods = Mods::from_bits_truncate(raw_key_state).bits();
    shared.lock_safe().mods_state = mods;
    if !policy {
        cancel_key_repeat_timer(&state.loop_handle, shared);
        return;
    }
    let Ok(keycode) = u8::try_from(code) else {
        return;
    };
    let current_mods = Mods::from_bits_truncate(mods) & allowed_shortcut_mods();
    if !pressed {
        let (cancel, moving) = {
            let s = shared.lock_safe();
            (
                s.repeat
                    .is_some_and(|rep| rep.keycode == keycode || current_mods != rep.required_mods),
                s.button_routes.shortcut.is_some(),
            )
        };
        if cancel {
            cancel_key_repeat_timer(&state.loop_handle, shared);
        }
        // Alt-up commits a held switcher, Shift-up toggles precision snap.
        if grabbed || moving {
            state
                .pending_events
                .lock_safe()
                .push_back(BackendEvent::KeyRelease {
                    keycode,
                    state_after: Some(mods),
                    time: time.millis(),
                });
        }
        return;
    }

    if std::env::var("JWM_DEBUG_KEYS").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true")) {
        log::info!(
            "[udev:key->wm] keycode={keycode} evdev_keycode={} mods_state=0x{mods:x} grabbed={grabbed} time={}",
            code.saturating_sub(8),
            time.millis()
        );
    }
    state
        .pending_events
        .lock_safe()
        .push_back(BackendEvent::KeyPress {
            keycode,
            state: raw_key_state,
            time: time.millis(),
            repeat: false,
        });

    cancel_key_repeat_timer(&state.loop_handle, shared);
    let generation = {
        let mut s = shared.lock_safe();
        if !s.repeatable_key(s.keysym_table[keycode as usize], current_mods) {
            return;
        }
        s.repeat_generation = s.repeat_generation.wrapping_add(1);
        let generation = s.repeat_generation;
        s.repeat = Some(RepeatState {
            generation,
            session_lock_epoch: state.session_lock_epoch,
            keycode,
            mods_raw: mods,
            required_mods: current_mods,
            press_time: time.millis(),
            pressed_at: Instant::now(),
            timer_token: None,
        });
        generation
    };
    let timer = arm_key_repeat_timer(
        &state.loop_handle,
        shared.clone(),
        state.pending_events.clone(),
        generation,
    );
    let mut s = shared.lock_safe();
    match timer {
        Ok(token) => {
            if let Some(repeat) = s
                .repeat
                .as_mut()
                .filter(|held| held.generation == generation)
            {
                repeat.timer_token = Some(token);
            } else {
                drop(s);
                state.loop_handle.remove(token);
            }
        }
        Err(error) => {
            log::warn!("[udev/key-repeat] could not arm timer: {error}");
            if s.repeat.is_some_and(|held| held.generation == generation) {
                s.repeat = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::common_define::keys;
    use crate::backend::wayland_udev::image_copy_capture::{
        authority_tests::App,
        wire_test_client::{Event, Server},
    };
    use KeyState::{Pressed, Released};

    struct Seat {
        server: Server,
        app: App,
        keyboard: u32,
        shared: Arc<Mutex<SharedState>>,
        ops: crate::backend::wayland_key_ops::BindingAwareKeyOps,
    }

    impl Seat {
        fn new() -> Self {
            let mut server = Server::new();
            let mut app = App::new(&mut server);
            let seat = app.client.bind("wl_seat", 7);
            let keyboard = app.client.new_id();
            app.client.request(seat, 1, &[keyboard]);
            server.roundtrip();
            server.state.focus_policy_window(Some(app.window));
            server.state.set_active_toplevel(Some(app.window));
            server.roundtrip();
            app.client.events();
            server.backend_events.lock_safe().clear();
            let shared = Arc::new(Mutex::new(SharedState::default()));
            let ops = seat_key_ops(Box::new(UdevKeyOps::new().unwrap()), &shared);
            ops.replace_key_grabs(WindowId::from_raw(0), &[]).unwrap();
            let mut s = shared.lock_safe();
            s.keysym_table[23] = keys::KEY_Tab;
            s.keysym_table[38] = keys::KEY_a;
            s.keysym_table[9] = keys::KEY_Escape;
            drop(s);
            Self {
                server,
                app,
                keyboard,
                shared,
                ops,
            }
        }

        fn send(&mut self, code: u32, edge: KeyState) {
            key(
                &mut self.server.state,
                &self.shared,
                code.into(),
                edge,
                InputTime::now(),
            );
        }

        fn grab(&self) {
            self.ops.grab_keyboard(WindowId::from_raw(0)).unwrap();
        }

        fn events(&mut self) -> Vec<Event> {
            self.server.roundtrip();
            self.app
                .client
                .events()
                .into_iter()
                .filter(|event| event.sender == self.keyboard)
                .collect()
        }

        fn keys(&mut self) -> Vec<(u32, u32)> {
            self.events()
                .into_iter()
                .filter(|e| e.opcode == 3)
                .map(|e| (e.args[2], e.args[3]))
                .collect()
        }
    }

    #[test]
    fn keyboard_groups_travel_on_pressed_keys_only() {
        let mut seat = Seat::new();
        let keyboard = seat.server.state.seat.get_keyboard().unwrap();
        keyboard
            .set_xkb_config(
                &mut seat.server.state,
                smithay::input::keyboard::XkbConfig {
                    rules: "evdev",
                    model: "pc105",
                    layout: "us,de",
                    variant: "",
                    options: Some("grp:alt_shift_toggle".to_owned()),
                },
            )
            .unwrap();
        seat.grab();
        for expected in [1, 0] {
            seat.send(64, Pressed);
            seat.send(50, Pressed);
            seat.send(50, Released);
            seat.send(64, Released);
            assert_eq!(
                keyboard.modifier_state().serialized.layout_effective,
                expected
            );
            seat.server.backend_events.lock_safe().clear();
            seat.send(52, Pressed);
            seat.send(52, Released);
            let mut events = seat.server.backend_events.lock_safe();
            assert!(matches!(
                events.pop_front(),
                Some(BackendEvent::KeyPress { keycode:52, state, .. }) if u32::from(state)==expected<<13
            ));
            assert!(matches!(
                events.pop_front(),
                Some(BackendEvent::KeyRelease {
                    keycode: 52,
                    state_after: Some(0),
                    ..
                })
            ));
            drop(events);
            assert_eq!(seat.shared.lock_safe().mods_state, 0);
        }
        assert!(seat.keys().is_empty());
    }

    #[test]
    fn keyboard_only_grab_owns_unbound_navigation_and_keeps_the_closing_release() {
        let mut seat = Seat::new();
        seat.send(38, Pressed);
        assert_eq!(seat.keys(), [(30, 1)]);
        seat.grab();
        // The original application press still needs its own release.
        seat.send(38, Released);
        assert_eq!(seat.keys(), [(30, 0)]);
        seat.server.backend_events.lock_safe().clear();
        seat.send(23, Pressed);
        seat.send(23, Released);
        seat.send(9, Pressed);
        seat.ops.ungrab_keyboard().unwrap();
        seat.send(9, Released);
        assert!(seat.keys().is_empty());
        let mut events = seat.server.backend_events.lock_safe();
        assert!(matches!(
            events.pop_front(),
            Some(BackendEvent::KeyPress { keycode: 23, .. })
        ));
        assert!(matches!(
            events.pop_front(),
            Some(BackendEvent::KeyRelease { keycode: 23, .. })
        ));
        assert!(matches!(
            events.pop_front(),
            Some(BackendEvent::KeyPress { keycode: 9, .. })
        ));
        assert!(events.is_empty());
        drop(events);
        seat.send(9, Pressed);
        seat.send(9, Released);
        assert_eq!(seat.keys(), [(1, 1), (1, 0)]);
    }

    #[test]
    fn reloading_bindings_or_handing_off_to_a_panel_does_not_end_a_chord_grab() {
        let mut seat = Seat::new();
        seat.grab();
        seat.ops
            .replace_key_grabs(WindowId::from_raw(0), &[])
            .unwrap();
        seat.send(38, Pressed);
        seat.shared.lock_safe().set_system_ui_grab(true, false);
        seat.ops.ungrab_keyboard().unwrap();
        seat.send(38, Released);
        seat.send(9, Pressed);
        seat.shared.lock_safe().set_system_ui_grab(false, false);
        seat.send(9, Released);
        assert!(seat.keys().is_empty());
        assert!(seat.shared.lock_safe().suppressed_keycodes.is_empty());
        seat.send(38, Pressed);
        seat.send(38, Released);
        assert_eq!(seat.keys(), [(30, 1), (30, 0)]);
    }

    #[test]
    fn distinct_extended_keycodes_keep_their_own_release_after_ungrab() {
        let mut seat = Seat::new();
        seat.grab();
        for code in [276, 277] {
            seat.send(code, Pressed);
        }
        seat.ops.ungrab_keyboard().unwrap();
        for code in [277, 276] {
            seat.send(code, Released);
        }
        assert!(seat.keys().is_empty());
        assert!(seat.server.backend_events.lock_safe().is_empty());
        seat.send(276, Pressed);
        seat.send(276, Released);
        assert_eq!(seat.keys(), [(268, 1), (268, 0)]);
    }

    #[test]
    fn deferred_release_during_lock_retires_physical_keys_without_delivery() {
        let mut seat = Seat::new();
        seat.grab();
        seat.send(50, Pressed);
        assert!(seat.keys().is_empty());
        let keyboard = seat.server.state.seat.get_keyboard().unwrap();
        assert!(keyboard.modifier_state().shift);
        seat.server.state.session_lock_epoch += 1;
        retire(
            &mut seat.server.state,
            &seat.shared,
            Keycode::new(50),
            InputTime::now(),
        );
        assert!(!keyboard.modifier_state().shift);
        assert!(!keyboard.pressed_keys().contains(&Keycode::new(50)));
        assert!(seat.shared.lock_safe().suppressed_keycodes.is_empty());
        assert!(seat.keys().is_empty());
        seat.ops.ungrab_keyboard().unwrap();
        seat.send(50, Pressed);
        seat.send(50, Released);
        assert_eq!(seat.keys(), [(42, 1), (42, 0)]);
    }

    #[test]
    fn intercepted_modifier_release_resets_the_mask_on_a_new_recipient() {
        let mut seat = Seat::new();
        seat.grab();
        seat.send(50, Pressed); // Shift
        seat.server.state.focus_policy_window(None);
        seat.server.state.focus_policy_window(Some(seat.app.window));
        assert!(
            seat.events()
                .iter()
                .any(|e| e.opcode == 4 && e.args[1] != 0)
        );
        seat.ops.ungrab_keyboard().unwrap();
        seat.send(50, Released);
        let events = seat.events();
        assert!(!events.iter().any(|e| e.opcode == 3));
        assert!(events.iter().any(|e| e.opcode == 4 && e.args[1] == 0));
        assert_eq!(seat.shared.lock_safe().mods_state & Mods::SHIFT.bits(), 0);
    }

    #[test]
    fn overview_repeats_browsing_but_never_confirmation_or_an_old_timer() {
        let mut seat = Seat::new();
        seat.grab();
        {
            let mut s = seat.shared.lock_safe();
            s.overview_active = true;
            assert!(s.repeatable_key(keys::KEY_Tab, Mods::SHIFT));
            assert!(s.repeatable_key(keys::KEY_Page_Down, Mods::empty()));
            for key in [
                keys::KEY_Left,
                keys::KEY_Right,
                keys::KEY_Up,
                keys::KEY_Down,
            ] {
                assert!(s.repeatable_key(key, Mods::ALT | Mods::CONTROL));
            }
            assert!(!s.repeatable_key(keys::KEY_Tab, Mods::ALT | Mods::CONTROL));
            assert!(!s.repeatable_key(keys::KEY_Return, Mods::empty()));
            assert!(!s.repeatable_key(keys::KEY_space, Mods::empty()));
            assert!(!s.repeatable_key(keys::KEY_Escape, Mods::empty()));
        }
        seat.send(23, Pressed);
        let mut s = seat.shared.lock_safe();
        let held = s.repeat.unwrap();
        let tick = held.pressed_at + KEY_REPEAT_DELAY;
        assert!(matches!(
            s.next_key_repeat(&seat.server.state, held.generation, tick),
            Some(BackendEvent::KeyPress {
                keycode: 23,
                repeat: true,
                ..
            })
        ));
        s.overview_active = false;
        drop(s);
        seat.ops.ungrab_keyboard().unwrap();
        assert!(
            seat.shared
                .lock_safe()
                .next_key_repeat(
                    &seat.server.state,
                    held.generation,
                    tick + KEY_REPEAT_INTERVAL
                )
                .is_none()
        );
        seat.send(23, Released);
        assert!(seat.keys().is_empty());
    }
}
