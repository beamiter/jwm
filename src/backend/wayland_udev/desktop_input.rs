//! A confirmed desktop session feeds the existing seat dispatchers one edge
//! at a time. Physical input has priority. No remote request enters the VT
//! or the local consent shortcut handlers.
use super::*;
use crate::backend::{
    common_define::keys,
    scroll::ScrollSource,
    wayland_scroll,
    wayland_udev::remote_desktop::{self, SeatEvent, drag},
};
use smithay::{
    backend::input::{Axis, AxisSource, ButtonState, InputTime, KeyState},
    input::{keyboard::Keycode, pointer::AxisFrame},
    wayland::text_input::TextInputSeat,
};

pub(super) const DEVICE: &str = "jwm-remote-desktop";

#[derive(Default)]
pub(super) struct DesktopInput {
    held_keys: Vec<u8>,
    held_buttons: Vec<u32>,
    swallowed: HashSet<u32>,
    local_shortcut: Option<Keycode>,
    // Smithay also reflects virtual keyboards. Consent requires *all*
    // parts of the chord to originate in the local libinput seat.
    physical_modifiers: HashSet<Keycode>,
}

impl DesktopInput {
    pub(super) fn forget_key(&mut self, key: Keycode) {
        self.physical_modifiers.remove(&key);
        if self.local_shortcut == Some(key) {
            self.local_shortcut = None;
        }
    }

    pub(super) fn forget_modifiers(&mut self) {
        self.physical_modifiers.clear();
    }

    pub(super) fn physical_key(
        &mut self,
        state: &mut JwmWaylandState,
        shared: &Arc<Mutex<SharedState>>,
        key: Keycode,
        edge: KeyState,
    ) -> bool {
        if edge == KeyState::Released {
            let swallowed = self.local_shortcut == Some(key);
            self.forget_key(key);
            return swallowed;
        }
        if self.local_shortcut == Some(key) {
            return true;
        }
        let Ok(code) = u8::try_from(u32::from(key)) else {
            return false;
        };
        let sym = shared.lock_safe().keysym_table[code as usize];
        if matches!(
            sym,
            keys::KEY_Control_L | keys::KEY_Control_R | keys::KEY_Shift_L | keys::KEY_Shift_R
        ) {
            self.physical_modifiers.insert(key);
        }
        if !state.remote_desktop.engaged() {
            return false;
        }
        if sym == keys::KEY_Escape && state.remote_desktop.pending() {
            remote_desktop::revoke(state);
        } else if sym == keys::KEY_F12
            && {
                let s = shared.lock_safe();
                let mut symbols = self
                    .physical_modifiers
                    .iter()
                    .map(|k| s.keysym_table[u32::from(*k) as usize]);
                symbols
                    .clone()
                    .any(|sym| matches!(sym, keys::KEY_Control_L | keys::KEY_Control_R))
                    && symbols.any(|sym| matches!(sym, keys::KEY_Shift_L | keys::KEY_Shift_R))
            }
            && state.seat.get_keyboard().is_some_and(|keyboard| {
                let mods = keyboard.modifier_state();
                mods.ctrl
                    && mods.shift
                    && !mods.alt
                    && !mods.logo
                    && !mods.iso_level3_shift
                    && !mods.iso_level5_shift
            })
        {
            remote_desktop::confirm(state);
        } else {
            return false;
        }
        self.local_shortcut = Some(key);
        cancel_key_repeat_timer(&state.loop_handle, shared);
        true
    }

    pub(super) fn local_activity(
        &mut self,
        state: &mut JwmWaylandState,
        shared: &Arc<Mutex<SharedState>>,
    ) {
        if state.remote_desktop.controls_seat() {
            state.remote_desktop.interrupt();
        }
        if !self.held_keys.is_empty() || !self.held_buttons.is_empty() {
            self.release(state, shared);
        }
    }

    fn release(&mut self, state: &mut JwmWaylandState, shared: &Arc<Mutex<SharedState>>) {
        let time = InputTime::now();
        if self.held_buttons.contains(&272) {
            drag::cancel_grab(state);
        }
        let blocked = state.any_output_locked()
            || state.toplevel_capture_authorities.blocked != 0
            || !shared.lock_safe().session_active;
        if blocked {
            // Retire the old grab without sending an up to a new lock surface.
            reconcile_button_routes(state, shared);
            let mut s = shared.lock_safe();
            s.button_routes.remove_device(DEVICE);
            for code in self.held_buttons.drain(..) {
                s.button_routes.buttons.remove(&code);
                s.button_routes.skip_wm_release.remove(&code);
            }
            self.swallowed.clear();
        } else {
            while let Some(code) = self.held_buttons.pop() {
                self.button(state, shared, code, ButtonState::Released, time);
            }
        }
        while let Some(code) = self.held_keys.pop() {
            let key = Keycode::new(code.into());
            if blocked {
                keyboard_input::retire(state, shared, key, time);
            } else {
                keyboard_input::key(state, shared, key, KeyState::Released, time);
            }
        }
    }

    fn button(
        &mut self,
        state: &mut JwmWaylandState,
        shared: &Arc<Mutex<SharedState>>,
        code: u32,
        edge: ButtonState,
        time: InputTime,
    ) {
        if let Some(event) = pointer_input::button(
            state,
            shared,
            &mut self.swallowed,
            pointer_input::ButtonSource::Desktop,
            code,
            edge,
            time,
        ) {
            state.pending_events.lock_safe().push_back(event);
        }
    }

    pub(super) fn dispatch_next(
        &mut self,
        state: &mut JwmWaylandState,
        shared: &Arc<Mutex<SharedState>>,
    ) -> bool {
        let Some(event) = state.remote_desktop.take_event() else {
            return false;
        };
        remote_desktop::check(state);
        if event == SeatEvent::ReleaseAll
            || !state.remote_desktop.controls_seat()
            || !shared.lock_safe().session_active
        {
            self.release(state, shared);
            return true;
        }
        if matches!(event, SeatEvent::KeyboardState | SeatEvent::CommitText(_)) {
            let status = self.keyboard_request(state, shared, event).unwrap_or(0);
            state.remote_desktop.input_result(status);
            state.request_client_flush();
            return true;
        }
        // Do not turn a held local modifier or mouse button into part of a
        // remote gesture. Local activity already ended any prior remote hold.
        if state.seat.get_keyboard().is_some_and(|keyboard| {
            keyboard.pressed_keys().iter().any(|&key| {
                u8::try_from(u32::from(key)).map_or(true, |k| !self.held_keys.contains(&k))
            })
        }) || shared
            .lock_safe()
            .button_routes
            .buttons
            .keys()
            .any(|c| !self.held_buttons.contains(c))
        {
            return true;
        }
        let time = InputTime::now();
        state.idle_notifier_state.notify_activity(&state.seat);
        state.last_input = Instant::now();
        match event {
            SeatEvent::Motion(x, y) => {
                if let Some(event) =
                    pointer_input::motion(state, shared, time, |_| (x as f64, y as f64), None)
                {
                    state.pending_events.lock_safe().push_back(event);
                }
            }
            SeatEvent::Key(code, pressed) => {
                if update_hold(&mut self.held_keys, code, pressed) {
                    let edge = if pressed {
                        KeyState::Pressed
                    } else {
                        KeyState::Released
                    };
                    keyboard_input::key(state, shared, Keycode::new(code.into()), edge, time);
                }
            }
            SeatEvent::DragRelease(object) => {
                let primary_alone = self.held_buttons == [272];
                drag::release(state, object, primary_alone);
                if update_hold(&mut self.held_buttons, 272, false) {
                    self.button(state, shared, 272, ButtonState::Released, time);
                }
            }
            SeatEvent::Button(button, pressed) => {
                let (x, y, mode, output, mods) = {
                    let s = shared.lock_safe();
                    let (x, y) = (s.pointer_x, s.pointer_y);
                    (
                        x,
                        y,
                        scroll_mode(state, &s),
                        output_at(s.enabled_outputs(), x, y),
                        s.mods_state,
                    )
                };
                if pressed
                    && !state
                        .remote_desktop
                        .includes_seat(x.floor() as i32, y.floor() as i32)
                {
                    return true;
                }
                if (4..=7).contains(&button) {
                    if pressed {
                        let (axis, delta) = match button {
                            4 => (Axis::Vertical, -1),
                            5 => (Axis::Vertical, 1),
                            6 => (Axis::Horizontal, -1),
                            _ => (Axis::Horizontal, 1),
                        };
                        let frame = AxisFrame::new(time)
                            .source(AxisSource::Wheel)
                            .value(axis, f64::from(delta * 15))
                            .v120(axis, delta * 120);
                        let v120 = frame.v120.map(|(x, y)| (x as f64, y as f64));
                        wayland_scroll::route_frame(
                            state,
                            frame,
                            DEVICE.into(),
                            v120,
                            ScrollSource::Wheel,
                            mode,
                            true,
                            HitTarget::Background { output },
                            mods,
                            x,
                            y,
                        );
                    }
                } else if let Some(code) =
                    (272..=276).find(|&code| pointer_button_detail(code) == button)
                    && update_hold(&mut self.held_buttons, code, pressed)
                {
                    let edge = if pressed {
                        ButtonState::Pressed
                    } else {
                        ButtonState::Released
                    };
                    // Never attribute a pre-existing grab to this press.
                    let start = pressed
                        && self.held_buttons == [272]
                        && state.seat.get_pointer().is_some_and(|p| !p.is_grabbed());
                    self.button(state, shared, code, edge, time);
                    drag::button(state, start);
                }
            }
            SeatEvent::ReleaseAll | SeatEvent::KeyboardState | SeatEvent::CommitText(_) => {
                unreachable!()
            }
        }
        state.request_client_flush();
        true
    }

    fn keyboard_request(
        &self,
        state: &mut JwmWaylandState,
        shared: &Arc<Mutex<SharedState>>,
        event: SeatEvent,
    ) -> Option<u32> {
        let keyboard = state.seat.get_keyboard()?;
        let mods = keyboard.modifier_state();
        if !keyboard.pressed_keys().is_empty()
            || !shared.lock_safe().button_routes.buttons.is_empty()
            || mods.ctrl
            || mods.alt
            || mods.shift
            || mods.logo
            || mods.iso_level3_shift
            || mods.iso_level5_shift
        {
            return None;
        }
        if let SeatEvent::CommitText(text) = event {
            let focus = keyboard.current_focus()?;
            keyboard.snapshot_authorized_keyboard(&focus)?;
            let input = state.seat.text_input();
            let target = input.snapshot_authorized_text(&focus)?;
            return input.commit_authorized_text(&target, &text).then_some(1);
        }
        (mods.serialized.layout_effective == 0).then_some(1 + u32::from(mods.caps_lock))
    }
}

fn update_hold<T: Eq>(held: &mut Vec<T>, code: T, pressed: bool) -> bool {
    match (held.iter().position(|old| old == &code), pressed) {
        (Some(index), false) => {
            held.remove(index);
        }
        (None, true) => held.push(code),
        _ => return false,
    }
    true
}
