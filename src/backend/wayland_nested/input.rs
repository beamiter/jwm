//! Host events enter here after winit or X11 has translated them to Smithay
//! events. Both hosts use the last submitted IME hit regions.

use super::{Host, NestedOutput, SharedState, binding_mods};
use crate::backend::api::{BackendEvent, HitTarget, KeyOps, SystemUiOverlay};
use crate::backend::common_define::{OutputId, WindowId};
use crate::backend::error::BackendError;
use crate::backend::scroll::ScrollMode;
use crate::backend::wayland::state::JwmWaylandState;
use crate::backend::wayland_dummy_ops::{
    SharedInputOps, SharedInputSnapshot, mirrors_key_release_to_wm,
};
use crate::backend::wayland_key_ops::{
    BindingAwareKeyOps, UdevKeyOps, mods_from_smithay, pointer_button_detail,
};
use crate::backend::wayland_scroll;
use crate::sync_ext::MutexExt;
use smithay::backend::input::{
    AbsolutePositionEvent, ButtonState, Event, InputBackend, InputEvent, InputTime, KeyState,
    KeyboardKeyEvent, Keycode, PointerButtonEvent, PointerMotionEvent,
};
use smithay::desktop::WindowSurfaceType;
use smithay::desktop::utils::under_from_surface_tree;
use smithay::input::keyboard::{FilterResult, ModifiersState};
use smithay::input::pointer::{ButtonEvent, MotionEvent};
use smithay::reexports::wayland_server::{self, Resource, protocol::wl_surface::WlSurface};
use smithay::utils::{Logical, Point, Rectangle, SERIAL_COUNTER};
use smithay::wayland::shell::wlr_layer::{KeyboardInteractivity, Layer};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

/// Motion has no button. During an implicit grab a release can still belong to
/// the IME even when the pointer has left its popup.
struct ImeTarget {
    focus: Option<(WlSurface, Point<f64, Logical>)>,
    captured: bool,
    locked_release: bool,
}

/// The managed toplevel and surface origin used by the last successful submit.
pub(super) struct ImePointerRegion {
    pub(super) parent: WindowId,
    pub(super) surface: wayland_server::Weak<WlSurface>,
    pub(super) origin: Point<i32, Logical>,
    pub(super) output: Rectangle<i32, Logical>,
}

fn nested_ime_pointer_focus(
    state: &JwmWaylandState,
    shared: &Mutex<SharedState>,
    location: Point<f64, Logical>,
    ordinary_hit: Option<WindowId>,
) -> Option<(WlSurface, Point<f64, Logical>)> {
    let parent = ordinary_hit?;
    let pointer = state.seat.get_pointer()?;
    // Only promote the popup over its own focused managed client. Higher
    // surfaces, an XDG grab, a WM overlay and ordinary drags take precedence.
    if state.session_locked
        || state.point_in_monitor_shade(location)
        || state.active_toplevel != Some(parent)
        || state.popup_grab_toplevel.is_some()
        || state.terminal_exit_visual.is_some()
        || state.popup_surface_under(location).is_some()
        || pointer.is_grabbed()
    {
        return None;
    }
    let shared = shared.lock_safe();
    if shared.system_ui_grab_active {
        return None;
    }
    shared.ime_pointer_regions.iter().find_map(|region| {
        if region.parent != parent || !region.output.to_f64().contains(location) {
            return None;
        }
        let root = region.surface.upgrade().ok()?;
        let (surface, origin) =
            under_from_surface_tree(&root, location, region.origin, WindowSurfaceType::ALL)?;
        Some((surface, origin.to_f64()))
    })
}

fn update_ime_button_capture(
    buttons: &mut HashSet<u32>,
    button: u32,
    pressed: bool,
    start: bool,
    retain_grab: bool,
) -> bool {
    if !pressed {
        return buttons.remove(&button);
    }
    if start || (retain_grab && !buttons.is_empty()) {
        buttons.insert(button);
        true
    } else {
        false
    }
}

fn ime_target(
    state: &JwmWaylandState,
    shared: &Mutex<SharedState>,
    location: Point<f64, Logical>,
    hit: Option<WindowId>,
    button: Option<(u32, ButtonState)>,
) -> ImeTarget {
    let focus = match button {
        Some((_, ButtonState::Released)) => None,
        _ => nested_ime_pointer_focus(state, shared, location, hit),
    };
    let Some((code, button_state)) = button else {
        let captured = focus.is_some()
            || (!state.session_locked
                && !state.point_in_monitor_shade(location)
                && state.seat.get_pointer().is_some_and(|p| p.is_grabbed())
                && !shared.lock_safe().ime_pressed_buttons.is_empty());
        return ImeTarget {
            focus,
            captured,
            locked_release: false,
        };
    };
    let pressed = button_state == ButtonState::Pressed;
    let retain_grab = state.seat.get_pointer().is_some_and(|p| p.is_grabbed())
        && !state.session_locked
        && !state.point_in_monitor_shade(location);
    let captured = update_ime_button_capture(
        &mut shared.lock_safe().ime_pressed_buttons,
        code,
        pressed,
        focus.is_some(),
        retain_grab,
    );
    let locked_release =
        captured && !pressed && (state.session_locked || state.point_in_monitor_shade(location));
    ImeTarget {
        focus,
        captured,
        locked_release,
    }
}

pub(crate) fn input_ops(
    shared: &Arc<Mutex<SharedState>>,
) -> Result<(SharedInputOps, BindingAwareKeyOps), BackendError> {
    // Alt+Tab must see the real held modifier even before the next host event.
    let input = SharedInputOps::new({
        let shared = shared.clone();
        move || {
            let s = shared.lock_safe();
            SharedInputSnapshot {
                pointer_x: s.pointer_x,
                pointer_y: s.pointer_y,
                mods: s.mods_state,
            }
        }
    });
    let mut keys = BindingAwareKeyOps::new(Box::new(UdevKeyOps::new()?), {
        let shared = shared.clone();
        move |bindings| shared.lock_safe().replace_key_bindings(bindings)
    });
    // Match policy's unmodified symbols, including non-Latin layouts.
    let mut s = shared.lock_safe();
    for keycode in u8::MIN..=u8::MAX {
        s.keysym_table[keycode as usize] = keys.keysym_from_keycode(keycode)?;
    }
    Ok((input, keys))
}

impl Host {
    pub(crate) fn focus(
        self,
        state: &mut JwmWaylandState,
        shared: &Mutex<SharedState>,
        focused: bool,
    ) {
        shared.lock_safe().focused = focused;
        let debug_keys = std::env::var("JWM_DEBUG_KEYS")
            .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        if focused {
            // Preserve modifiers that might still be held on refocus.
            if let Ok(mut s) = shared.lock() {
                s.suppressed_keycodes.clear();
            }
            if debug_keys && let Some(kbd) = state.seat.get_keyboard() {
                log::info!(
                    "[{}] focus_gained: smithay_mods={:?} cached_mods=0x{:x}",
                    self.name(),
                    kbd.modifier_state(),
                    shared.lock().map_or(0, |s| s.mods_state),
                );
            }
            return;
        }

        // A release can be lost when the host window loses focus. Drop
        // focus first so no client receives our synthetic releases.
        let serial = SERIAL_COUNTER.next_serial();
        if let Some(kbd) = state.seat.get_keyboard() {
            if debug_keys {
                log::info!(
                    "[{}] focus_lost: pressed_keys={} smithay_mods={:?} cached_mods=0x{:x}",
                    self.name(),
                    kbd.pressed_keys().len(),
                    kbd.modifier_state(),
                    shared.lock().map_or(0, |s| s.mods_state),
                );
            }
            kbd.set_focus(state, None, serial);
            for key in kbd.pressed_keys() {
                kbd.input(
                    state,
                    key,
                    KeyState::Released,
                    serial,
                    InputTime::from_millis(0),
                    |_, _, _| FilterResult::<()>::Forward,
                );
            }
            let _ = kbd.set_modifier_state(ModifiersState::default());
        }
        if let Ok(mut s) = shared.lock() {
            s.ime_pressed_buttons.clear();
            s.mods_state = 0;
            s.suppressed_keycodes.clear();
        }
    }
}

impl SharedState {
    fn scroll_mode(&self, state: &JwmWaylandState) -> ScrollMode {
        if state.session_locked {
            ScrollMode::Locked(state.session_lock_epoch)
        } else if self.system_ui_grab_active {
            ScrollMode::SystemUi
        } else {
            ScrollMode::Client
        }
    }

    fn filter_key(
        &mut self,
        keycode: u8,
        pressed: bool,
        modifiers: &ModifiersState,
    ) -> FilterResult<()> {
        let mods = mods_from_smithay(modifiers);
        self.mods_state = mods.bits();
        let suppressed = if !pressed {
            self.suppressed_keycodes.remove(&keycode)
        } else if self.suppresses_key_binding(keycode, binding_mods(mods)) {
            self.suppressed_keycodes.insert(keycode);
            true
        } else {
            false
        };
        if suppressed {
            FilterResult::Intercept(())
        } else {
            FilterResult::Forward
        }
    }
}

/// A system overlay owns releases even when its triggering press predates
/// the overlay. Discard presses queued before a lock card went up.
pub(crate) fn set_system_ui(
    state: &mut JwmWaylandState,
    shared: &Mutex<SharedState>,
    overlay: Option<SystemUiOverlay>,
) {
    if overlay.as_ref().is_some_and(|overlay| overlay.locked) {
        state
            .pending_events
            .lock_safe()
            .retain(|event| !matches!(event, BackendEvent::KeyPress { .. }));
    }
    let mode = {
        let mut s = shared.lock_safe();
        s.system_ui_grab_active = overlay.is_some();
        s.scroll_mode(state)
    };
    wayland_scroll::set_mode(state, mode);
}

/// Both relative and absolute motion use top-left coordinates, even on
/// winit's flipped output. Motion dismisses a grab on leaving its bounds,
/// while a press must hit an actual popup surface.
fn pointer_event(
    state: &mut JwmWaylandState,
    shared: &Mutex<SharedState>,
    location: Point<f64, Logical>,
    output: Option<OutputId>,
    time: InputTime,
    button: Option<(u32, ButtonState)>,
    mods: u16,
) -> Option<BackendEvent> {
    if button.is_none() {
        state.pointer_location = location;
        state.needs_redraw = true;
    }
    if let Some(win) = state.popup_grab_toplevel {
        let outside = match button {
            None => state.popup_grab_area(win).is_some_and(|area| {
                !area.contains((location.x.round() as i32, location.y.round() as i32))
            }),
            Some((_, ButtonState::Pressed)) => !state
                .popup_rects_for_toplevel(win)
                .iter()
                .any(|(_, rect)| rect.to_f64().contains(location)),
            Some((_, ButtonState::Released)) => false,
        };
        if outside {
            state.dismiss_popups_for_toplevel(win);
            state.needs_redraw = true;
        }
    }

    let under = state.surface_under(location);
    let hit = under.as_ref().and_then(|(win, _, _)| *win);
    let ime = ime_target(state, shared, location, hit, button);
    let focus = ime
        .focus
        .or_else(|| under.map(|(_, surface, origin)| (surface, origin)));

    if let Some(pointer) = state.seat.get_pointer() {
        // Retire captured releases even after a lock or cancelled grab.
        // Never send such a release to another client.
        if ime.locked_release && pointer.is_grabbed() {
            pointer.unset_grab(state, SERIAL_COUNTER.next_serial(), time);
        }
        let focus = if ime.captured
            && matches!(button, Some((_, ButtonState::Released)))
            && (ime.locked_release || !pointer.is_grabbed())
        {
            None
        } else {
            focus
        };
        wayland_scroll::motion(
            &pointer,
            state,
            focus,
            &MotionEvent {
                location,
                serial: SERIAL_COUNTER.next_serial(),
                time,
            },
        );
        if let Some((code, button_state)) = button {
            pointer.button(
                state,
                &ButtonEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                    button: code,
                    state: button_state,
                },
            );
        }
        pointer.frame(state);
    }
    if ime.captured {
        return None;
    }

    let target = hit.map_or(HitTarget::Background { output }, HitTarget::Surface);
    let time = time.millis();
    let (root_x, root_y) = (location.x, location.y);
    Some(match button {
        None => BackendEvent::MotionNotify {
            target,
            root_x,
            root_y,
            time,
        },
        Some((code, ButtonState::Pressed)) => {
            // The button may have changed the surface tree. Re-test before
            // deciding which surface should get keyboard focus.
            if let Some(kbd) = state.seat.get_keyboard()
                && let Some((_, surface, _)) = state.surface_under(location)
            {
                let interactivity = state
                    .layer_shell_state
                    .layer_surfaces()
                    .find(|l| l.wl_surface().id() == surface.id())
                    .map(|l| l.with_cached_state(|d| d.keyboard_interactivity));
                if interactivity != Some(KeyboardInteractivity::None) {
                    let win = state.surface_to_window.get(&surface.id()).copied();
                    kbd.set_focus(state, Some(surface), SERIAL_COUNTER.next_serial());
                    state.set_active_toplevel(win);
                }
            }
            BackendEvent::ButtonPress {
                target,
                state: mods,
                detail: pointer_button_detail(code),
                time,
                root_x,
                root_y,
            }
        }
        Some((code, ButtonState::Released)) => BackendEvent::ButtonRelease {
            target,
            detail: pointer_button_detail(code),
            time,
            root_x,
            root_y,
        },
    })
}

fn exclusive_keyboard_layer(state: &JwmWaylandState) -> Option<WlSurface> {
    let cfg = crate::config::CONFIG.load();
    let bar_name = cfg.status_bar_name();
    state
        .layer_shell_state
        .layer_surfaces()
        .rev()
        .find_map(|layer| {
            if !bar_name.is_empty()
                && let Some(win) = state.surface_to_window.get(&layer.wl_surface().id())
                && (state.window_title.get(win).is_some_and(|s| s == bar_name)
                    || state.window_app_id.get(win).is_some_and(|s| s == bar_name))
            {
                return None;
            }
            let exclusive = layer.with_cached_state(|data| {
                let zone: i32 = data.exclusive_zone.into();
                data.keyboard_interactivity == KeyboardInteractivity::Exclusive
                    && matches!(data.layer, Layer::Top | Layer::Overlay)
                    && zone != 0
            });
            exclusive.then(|| layer.wl_surface().clone())
        })
}

fn keyboard_input(
    state: &mut JwmWaylandState,
    shared: &Mutex<SharedState>,
    keycode: Keycode,
    key_state: KeyState,
    time: InputTime,
) {
    let serial = SERIAL_COUNTER.next_serial();
    if state.route_locked_keyboard_input(keycode, key_state, serial, time) {
        let mut s = shared.lock_safe();
        s.suppressed_keycodes.clear();
        if let Some(keyboard) = state.seat.get_keyboard() {
            s.mods_state = mods_from_smithay(&keyboard.modifier_state()).bits();
        }
        return;
    }
    let Some(kbd) = state.seat.get_keyboard() else {
        return;
    };
    if kbd.current_focus().is_none()
        && let Some((_, surface, _)) = state.surface_under(state.pointer_location)
    {
        kbd.set_focus(state, Some(surface), serial);
    }
    if let Some(surface) = exclusive_keyboard_layer(state) {
        state.focus_keyboard_layer(surface, serial);
    }

    let pressed = key_state == KeyState::Pressed;
    let code = u8::try_from(u32::from(keycode)).unwrap_or(0);
    state.keyboard_input_for_popup(
        keycode,
        key_state,
        serial,
        time,
        |_, modifiers, _| match shared.lock() {
            Ok(mut s) => s.filter_key(code, pressed, modifiers),
            Err(_) => FilterResult::Forward,
        },
    );

    let (system_ui_grab_active, mods) = {
        let s = shared.lock_safe();
        (s.system_ui_grab_active, s.mods_state)
    };
    if pressed {
        state
            .pending_events
            .lock()
            .unwrap()
            .push_back(BackendEvent::KeyPress {
                keycode: code,
                state: mods,
                time: time.millis(),
                repeat: false,
            });
    } else if mirrors_key_release_to_wm(pressed, system_ui_grab_active) {
        state
            .pending_events
            .lock_safe()
            .push_back(BackendEvent::KeyRelease {
                keycode: code,
                state_after: Some(mods),
                time: time.millis(),
            });
    }
}

pub(crate) fn process_input<B: InputBackend>(
    event: InputEvent<B>,
    state: &mut JwmWaylandState,
    shared: &Mutex<SharedState>,
) {
    crate::backend::wayland_udev::remote_keyboard::revoke(
        state,
        crate::backend::wayland_udev::remote_keyboard::LOCAL,
    );
    let pointer = match event {
        InputEvent::PointerMotion { event, .. } => {
            let delta = event.delta();
            let time = event.time();
            let (location, output) = {
                let mut s = shared.lock_safe();
                s.pointer_x += delta.x;
                s.pointer_y += delta.y;
                let output = s.output_at(s.pointer_x as i32, s.pointer_y as i32);
                ((s.pointer_x, s.pointer_y).into(), output)
            };
            pointer_event(state, shared, location, output, time, None, 0)
        }
        InputEvent::PointerMotionAbsolute { event, .. } => {
            let time = event.time();
            let (location, output) = {
                let mut s = shared.lock_safe();
                let (size, output) = match s.output {
                    Some(o) => ((o.width.max(1), o.height.max(1)), Some(NestedOutput::ID)),
                    None => ((1280, 720), None),
                };
                let pos = event.position_transformed(size.into());
                s.pointer_x = pos.x;
                s.pointer_y = pos.y;
                ((s.pointer_x, s.pointer_y).into(), output)
            };
            pointer_event(state, shared, location, output, time, None, 0)
        }
        InputEvent::PointerButton { event, .. } => {
            let time = event.time();
            let button = (event.button_code(), event.state());
            let (location, output, mods) = {
                let s = shared.lock_safe();
                let output = s.output_at(s.pointer_x as i32, s.pointer_y as i32);
                ((s.pointer_x, s.pointer_y).into(), output, s.mods_state)
            };
            pointer_event(state, shared, location, output, time, Some(button), mods)
        }
        InputEvent::Keyboard { event, .. } => {
            let time = Event::time(&event);
            return keyboard_input(state, shared, event.key_code(), event.state(), time);
        }
        InputEvent::PointerAxis { event, .. } => {
            let (mode, x, y, output, mods) = {
                let s = shared.lock_safe();
                let (x, y) = (s.pointer_x, s.pointer_y);
                // Axis routing uses the fractional pointer position at the edges.
                let output = s
                    .output
                    .filter(|o| x >= 0.0 && y >= 0.0 && x < o.width as f64 && y < o.height as f64)
                    .map(|_| NestedOutput::ID);
                (s.scroll_mode(state), x, y, output, s.mods_state)
            };
            wayland_scroll::axis(
                state,
                &event,
                mode,
                false,
                HitTarget::Background { output },
                mods,
                x,
                y,
            );
            return state.discard_locked_wm_input();
        }
        _ => return state.discard_locked_wm_input(),
    };
    if let Some(event) = pointer {
        state.pending_events.lock().unwrap().push_back(event);
        state.discard_locked_wm_input();
    }
}

#[cfg(test)]
mod nested_input_tests {
    use super::*;
    use crate::backend::common_define::{KeySym, Mods};

    #[test]
    fn pointer_buttons_use_policy_numbers() {
        for (evdev, expected) in [(272, 1), (273, 3), (274, 2), (275, 8), (276, 9)] {
            assert_eq!(pointer_button_detail(evdev), expected);
        }
        assert_eq!(
            pointer_button_detail(300),
            44,
            "retain the fallback for unknown buttons"
        );
    }

    #[test]
    fn shifted_and_caps_locked_shortcuts_use_the_policy_base_symbol() {
        let mut shared = SharedState::new();
        shared.keysym_table[56] = b'b' as KeySym;
        shared.replace_key_bindings(&[(Mods::ALT | Mods::SHIFT, b'b' as KeySym)]);
        // Shift can make the delivered symbol B, but policy resolves base b.
        assert!(shared.suppresses_key_binding(56, Mods::ALT | Mods::SHIFT));
        shared.replace_key_bindings(&[(Mods::ALT, b'b' as KeySym)]);
        // Caps is removed by the input handler's clean modifier mask.
        assert!(shared.suppresses_key_binding(56, Mods::ALT));
        assert!(!shared.suppresses_key_binding(56, Mods::empty()));
        assert!(!shared.suppresses_key_binding(57, Mods::ALT));
    }

    #[test]
    fn configured_non_latin_base_symbols_are_not_replaced_with_latin() {
        let mut shared = SharedState::new();
        let cyrillic_be: KeySym = 0x06c2;
        shared.keysym_table[56] = cyrillic_be;
        shared.replace_key_bindings(&[(Mods::ALT | Mods::SHIFT, cyrillic_be)]);
        assert!(shared.suppresses_key_binding(56, Mods::ALT | Mods::SHIFT));
        shared.replace_key_bindings(&[(Mods::ALT | Mods::SHIFT, b'b' as KeySym)]);
        assert!(!shared.suppresses_key_binding(56, Mods::ALT | Mods::SHIFT));
    }

    #[test]
    fn repeated_bindings_keep_distinct_modifiers_and_ignore_lock_keys() {
        let mut shared = SharedState::new();
        let keys = [
            (Mods::SUPER, 99),
            (Mods::ALT | Mods::CAPS, 12),
            (Mods::CONTROL, 99),
            (Mods::empty(), 41),
            (Mods::ALT, 12),
            (Mods::SHIFT | Mods::NUMLOCK, 41),
        ];
        shared.replace_key_bindings(&keys);
        for symbol in [0, 12, 41, 98, 99, 100] {
            shared.keysym_table[56] = symbol;
            for bits in 0..=Mods::all().bits() {
                let mods = binding_mods(Mods::from_bits_retain(bits));
                let expected = match symbol {
                    12 => mods == Mods::ALT,
                    41 => mods.is_empty() || mods == Mods::SHIFT,
                    99 => mods == Mods::SUPER || mods == Mods::CONTROL,
                    _ => false,
                };
                assert_eq!(shared.suppresses_key_binding(56, mods), expected);
            }
        }
    }

    #[test]
    fn reloaded_bindings_replace_old_shortcuts_without_losing_held_releases() {
        let mut shared = SharedState::new();
        shared.keysym_table[56] = b'b' as KeySym;
        shared.keysym_table[57] = b'c' as KeySym;
        shared.replace_key_bindings(&[(Mods::ALT, b'b' as KeySym)]);
        shared.suppressed_keycodes.insert(56);
        assert!(shared.suppresses_key_binding(56, Mods::ALT));
        shared.replace_key_bindings(&[(Mods::ALT | Mods::CAPS, b'c' as KeySym)]);
        assert!(!shared.suppresses_key_binding(56, Mods::ALT));
        assert!(shared.suppresses_key_binding(57, Mods::ALT));
        assert!(shared.suppressed_keycodes.contains(&56));
        shared.replace_key_bindings(&[]);
        assert!(!shared.suppresses_key_binding(57, Mods::ALT));
    }

    #[test]
    fn input_suppression_is_seeded_from_the_same_keymap_as_policy() {
        let shared = Arc::new(Mutex::new(SharedState::new()));
        let (_, mut keys) = input_ops(&shared).unwrap();
        let root = WindowId::from_raw(0);
        let s = shared.lock_safe();
        for code in u8::MIN..=u8::MAX {
            assert_eq!(
                s.keysym_table[code as usize],
                keys.keysym_from_keycode(code).unwrap()
            );
        }
        let symbol = s.keysym_table[56];
        drop(s);
        keys.replace_key_grabs(root, &[(Mods::ALT, symbol)])
            .unwrap();
        let alt = ModifiersState {
            alt: true,
            ..Default::default()
        };
        assert!(matches!(
            shared.lock_safe().filter_key(56, true, &alt),
            FilterResult::Intercept(())
        ));
        keys.replace_key_grabs(root, &[]).unwrap();
        let mut s = shared.lock_safe();
        assert!(matches!(
            s.filter_key(56, false, &ModifiersState::default()),
            FilterResult::Intercept(())
        ));
        assert!(matches!(
            s.filter_key(56, true, &alt),
            FilterResult::Forward
        ));
    }

    #[test]
    fn held_modifier_and_release_reach_the_switcher_until_focus_is_lost() {
        use crate::backend::api::InputOps;
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server;
        let mut server = Server::new();
        let shared = Arc::new(Mutex::new(SharedState::new()));
        let (input, _) = input_ops(&shared).unwrap();
        let state = &mut server.state;
        // Fix the physical Alt key even when the host swaps Alt and Super.
        state
            .seat
            .get_keyboard()
            .unwrap()
            .set_xkb_config(
                state,
                smithay::input::keyboard::XkbConfig {
                    rules: "evdev",
                    model: "pc105",
                    layout: "us",
                    variant: "",
                    options: Some(String::new()),
                },
            )
            .unwrap();
        let alt = Keycode::new(64);
        let time = InputTime::from_millis(417);
        keyboard_input(state, &shared, alt, KeyState::Pressed, time);
        assert!(input.query_pointer_root().unwrap().2 & Mods::ALT.bits() != 0);
        set_system_ui(state, &shared, Some(SystemUiOverlay::default()));
        keyboard_input(state, &shared, alt, KeyState::Released, time);
        assert_eq!(input.query_pointer_root().unwrap().2 & Mods::ALT.bits(), 0);
        assert!(matches!(
            server.backend_events.lock_safe().pop_back(),
            Some(BackendEvent::KeyRelease {
                keycode: 64,
                state_after: Some(0),
                time: 417
            })
        ));
        set_system_ui(state, &shared, None);
        keyboard_input(state, &shared, alt, KeyState::Pressed, time);
        keyboard_input(state, &shared, alt, KeyState::Released, time);
        assert!(matches!(
            server.backend_events.lock_safe().back(),
            Some(BackendEvent::KeyPress { keycode: 64, .. })
        ));

        keyboard_input(state, &shared, alt, KeyState::Pressed, time);
        shared.lock_safe().suppressed_keycodes.insert(64);
        Host::X11.focus(state, &shared, true);
        assert!(shared.lock_safe().suppressed_keycodes.is_empty());
        assert_ne!(input.query_pointer_root().unwrap().2 & Mods::ALT.bits(), 0);
        Host::Winit.focus(state, &shared, false);
        assert_eq!(input.query_pointer_root().unwrap().2, 0);
        assert!(state.seat.get_keyboard().unwrap().pressed_keys().is_empty());
    }

    #[test]
    fn lock_discards_pending_presses_without_dropping_layout_events() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server;
        let mut server = Server::new();
        let shared = Mutex::new(SharedState::new());
        let state = &mut server.state;
        server
            .backend_events
            .lock_safe()
            .push_back(BackendEvent::ScreenLayoutChanged);
        let time = InputTime::from_millis(80);
        keyboard_input(state, &shared, Keycode::new(56), KeyState::Pressed, time);
        set_system_ui(
            state,
            &shared,
            Some(SystemUiOverlay {
                locked: true,
                ..Default::default()
            }),
        );
        state.session_locked = true;
        keyboard_input(state, &shared, Keycode::new(56), KeyState::Released, time);
        assert!(matches!(
            server.backend_events.lock_safe().make_contiguous(),
            [BackendEvent::ScreenLayoutChanged]
        ));
    }

    #[test]
    fn locked_ime_release_retires_the_capture_without_retargeting_it() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server;

        let mut server = Server::new();
        server.state.session_locked = true;
        let shared = Mutex::new(SharedState::new());
        shared.lock_safe().ime_pressed_buttons.insert(272);
        let release = || {
            ime_target(
                &server.state,
                &shared,
                (10.0, 10.0).into(),
                None,
                Some((272, ButtonState::Released)),
            )
        };
        let captured = release();
        assert!(captured.captured && captured.locked_release);
        assert!(captured.focus.is_none());
        assert!(!release().captured);
        assert!(shared.lock_safe().ime_pressed_buttons.is_empty());
    }

    #[test]
    fn nested_ime_consumes_only_buttons_covered_by_its_own_grab() {
        let mut buttons = HashSet::new();
        assert!(!update_ime_button_capture(
            &mut buttons,
            272,
            true,
            false,
            true
        ));
        assert!(update_ime_button_capture(
            &mut buttons,
            272,
            true,
            true,
            false
        ));
        assert!(!update_ime_button_capture(
            &mut buttons,
            273,
            true,
            false,
            false
        ));
        assert!(update_ime_button_capture(
            &mut buttons,
            273,
            true,
            false,
            true
        ));
        assert!(!update_ime_button_capture(
            &mut buttons,
            274,
            false,
            false,
            true
        ));
        assert!(update_ime_button_capture(
            &mut buttons,
            272,
            false,
            false,
            true
        ));
        assert!(update_ime_button_capture(
            &mut buttons,
            273,
            false,
            false,
            false
        ));
        assert!(!update_ime_button_capture(
            &mut buttons,
            273,
            false,
            false,
            false
        ));
        assert!(buttons.is_empty());
    }
}
