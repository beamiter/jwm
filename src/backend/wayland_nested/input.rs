//! Host events enter here after winit or X11 has translated them to Smithay
//! events. Both hosts use the last submitted IME hit regions.

use super::{Host, NestedOutput, SharedState, binding_mods};
use crate::backend::api::{BackendEvent, HitTarget, KeyOps, SystemUiOverlay};
use crate::backend::common_define::{Mods, OutputId, WindowId};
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
use smithay::input::pointer::{self, ButtonEvent, MotionEvent};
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
        let (buttons, cancel_panel) = {
            let mut s = shared.lock_safe();
            let mut buttons = std::mem::take(&mut s.client_pressed_buttons);
            buttons.extend(s.modal_pressed_buttons.iter().copied());
            buttons.extend(s.ime_pressed_buttons.drain());
            let wm_drag = !s.wm_pointer_buttons.is_empty();
            buttons.extend(s.wm_pointer_buttons.drain());
            s.wm_pointer_target = None;
            if wm_drag {
                if let Some(code) = s
                    .keysym_table
                    .iter()
                    .position(|&sym| sym == crate::backend::common_define::keys::KEY_Escape)
                {
                    state
                        .pending_events
                        .lock_safe()
                        .push_back(BackendEvent::KeyPress {
                            keycode: code as u8,
                            state: 0,
                            time: 0,
                            repeat: false,
                        });
                }
            }
            s.modal_pressed_buttons.extend(buttons.iter().copied());
            s.mods_state = 0;
            s.suppressed_keycodes.clear();
            (buttons, s.system_ui_grab_active && !state.session_locked)
        };
        if let Some(pointer) = state.seat.get_pointer() {
            // A host-external release cannot finish a click in the old client.
            // Clear focus before balancing Smithay's physical button list.
            clear_pointer_focus(state, &pointer);
            for &button in &buttons {
                pointer.button(
                    state,
                    &ButtonEvent {
                        serial: SERIAL_COUNTER.next_serial(),
                        time: InputTime::from_millis(0),
                        button,
                        state: ButtonState::Released,
                    },
                );
            }
            pointer.frame(state);
        }
        wayland_scroll::cancel(state);
        if cancel_panel {
            // Only panel holds receive a policy cancellation. Its offscreen
            // endpoint cannot match a pressed button and cannot activate it.
            let mut pending = state.pending_events.lock_safe();
            for button in buttons {
                pending.push_back(policy_pointer_event(
                    (-1., -1.).into(),
                    None,
                    InputTime::from_millis(0),
                    Some((button, ButtonState::Released)),
                    0,
                    None,
                ));
            }
        }
        state.request_client_flush();
    }
}

impl SharedState {
    fn scroll_mode(&self, state: &JwmWaylandState) -> ScrollMode {
        if state.session_locked {
            ScrollMode::Locked(state.session_lock_epoch)
        } else if self.system_ui_grab_active || !self.wm_pointer_buttons.is_empty() {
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
            self.suppressed_keycodes.remove(&keycode) || self.system_ui_grab_active
        } else if self.system_ui_grab_active
            || self.suppresses_key_binding(keycode, binding_mods(mods))
        {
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
    overlay: Option<&SystemUiOverlay>,
) {
    if overlay.as_ref().is_some_and(|overlay| overlay.locked) {
        state
            .pending_events
            .lock_safe()
            .retain(|event| !matches!(event, BackendEvent::KeyPress { .. }));
    }
    set_modal(state, shared, |s| s.panel_active = overlay.is_some());
}

pub(crate) fn set_expose(state: &mut JwmWaylandState, shared: &Mutex<SharedState>, active: bool) {
    set_modal(state, shared, |s| s.expose_active = active);
}

// A delayed panel update must not release Exposé's keyboard or cursor.
// Restore the original seat only after the last modal surface closes.
pub(crate) fn set_pair_menu(
    state: &mut JwmWaylandState,
    shared: &Mutex<SharedState>,
    active: bool,
) {
    if shared.lock_safe().pair_menu_active != active {
        set_modal(state, shared, |s| s.pair_menu_active = active);
    }
}

fn set_modal(
    state: &mut JwmWaylandState,
    shared: &Mutex<SharedState>,
    update: impl FnOnce(&mut SharedState),
) {
    let (opened, closed, mode) = {
        let mut s = shared.lock_safe();
        update(&mut s);
        let active = s.expose_active || s.panel_active || s.pair_menu_active;
        let changed = s.system_ui_grab_active != active;
        s.system_ui_grab_active = active;
        (changed && active, changed && !active, s.scroll_mode(state))
    };
    wayland_scroll::set_mode(state, mode);
    if opened {
        if let Some(kbd) = state.seat.get_keyboard() {
            let held: Vec<_> = kbd.pressed_keys().into_iter().collect();
            let mut s = shared.lock_safe();
            s.keyboard_restore = kbd.current_focus().map(|focus| focus.downgrade());
            s.suppressed_keycodes.extend(
                held.iter()
                    .filter_map(|code| u8::try_from(u32::from(*code)).ok()),
            );
            drop(s);
            kbd.retire_forwarded_keys(&held);
            kbd.unset_grab(state);
            kbd.set_focus(state, None, SERIAL_COUNTER.next_serial());
        }
    } else if closed {
        let restore = shared.lock_safe().keyboard_restore.take();
        if !state.session_locked
            && shared.lock_safe().focused
            && let Some(kbd) = state.seat.get_keyboard()
            && kbd.current_focus().is_none()
        {
            let focus = state
                .active_toplevel
                .and_then(|win| state.surface_for_window(win))
                .or_else(|| restore.and_then(|surface| surface.upgrade().ok()))
                .filter(Resource::is_alive);
            state.set_keyboard_focus(focus, SERIAL_COUNTER.next_serial());
        }
    }
    reconcile_pointer_owner(state, shared);
    state.needs_redraw = true;
    state.request_client_flush();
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

fn clear_pointer_focus(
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

/// Retire client holds before a modal or lock changes their owner. Physical
/// releases remain suppressed until they arrive, even if the modal has closed.
fn reconcile_pointer_owner(state: &mut JwmWaylandState, shared: &Mutex<SharedState>) {
    let (releases, opened, epoch_changed) = {
        let mut s = shared.lock_safe();
        let epoch = (state.session_locked, state.session_lock_epoch);
        let epoch_changed = s.pointer_lock_epoch != epoch;
        s.pointer_lock_epoch = epoch;
        let modal = s.system_ui_grab_active && !state.session_locked;
        let opened = modal && !s.pointer_modal_active;
        s.pointer_modal_active = modal;
        if !opened && !epoch_changed {
            return;
        }
        let releases: Vec<_> = s.client_pressed_buttons.drain().collect();
        s.modal_pressed_buttons.extend(releases.iter().copied());
        s.ime_pressed_buttons.clear();
        let wm_buttons: Vec<_> = s.wm_pointer_buttons.drain().collect();
        s.modal_pressed_buttons.extend(wm_buttons);
        s.wm_pointer_target = None;
        (releases, opened, epoch_changed)
    };
    let Some(pointer) = state.seat.get_pointer() else {
        return;
    };
    let time = InputTime::from_millis(0);
    // Keep a client release paired with its original press. A lock transition
    // drops focus first so an old release cannot reach either app or locker.
    if epoch_changed {
        clear_pointer_focus(state, &pointer);
    }
    for button in releases {
        pointer.button(
            state,
            &ButtonEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time,
                button,
                state: ButtonState::Released,
            },
        );
    }
    if opened && !epoch_changed {
        clear_pointer_focus(state, &pointer);
    }
    pointer.frame(state);
}

fn policy_pointer_event(
    location: Point<f64, Logical>,
    output: Option<OutputId>,
    time: InputTime,
    button: Option<(u32, ButtonState)>,
    mods: u16,
    hit: Option<WindowId>,
) -> BackendEvent {
    let target = hit.map_or(HitTarget::Background { output }, HitTarget::Surface);
    let time = time.millis();
    let (root_x, root_y) = (location.x, location.y);
    match button {
        None => BackendEvent::MotionNotify {
            target,
            root_x,
            root_y,
            time,
        },
        Some((code, ButtonState::Pressed)) => BackendEvent::ButtonPress {
            target,
            state: mods,
            detail: pointer_button_detail(code),
            time,
            root_x,
            root_y,
        },
        Some((code, ButtonState::Released)) => BackendEvent::ButtonRelease {
            target,
            detail: pointer_button_detail(code),
            time,
            root_x,
            root_y,
        },
    }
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
    reconcile_pointer_owner(state, shared);
    let (modal, swallowed_release) = {
        let mut s = shared.lock_safe();
        let modal = s.system_ui_grab_active && !state.session_locked;
        let swallowed = match button {
            Some((code, ButtonState::Pressed)) if modal => {
                s.modal_pressed_buttons.insert(code);
                false
            }
            Some((code, ButtonState::Pressed)) => {
                // A fresh press supersedes a release lost outside the host.
                s.modal_pressed_buttons.remove(&code);
                false
            }
            Some((code, ButtonState::Released)) => s.modal_pressed_buttons.remove(&code),
            _ => false,
        };
        (modal, swallowed)
    };
    if modal {
        return Some(policy_pointer_event(
            location, output, time, button, mods, None,
        ));
    }
    if swallowed_release {
        return None;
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
    let starts_wm_action = matches!(button,Some((code,ButtonState::Pressed))
        if !state.session_locked
            && !state.point_in_monitor_shade(location)
            && state.popup_grab_toplevel.is_none()
            && hit.is_some_and(|window| !state.layer_surfaces.contains_key(&window))
            && state.seat.get_pointer().is_none_or(|pointer| !pointer.is_grabbed())
            && crate::config::CONFIG.load().claims_client_button(pointer_button_detail(code),mods));
    // The handle can span a compositor-drawn border with no surface under
    // the pointer. Keep the whole hold with the WM, including its release
    // after cancellation. A previously grabbed application keeps ownership.
    let starts_divider = matches!(button, Some((code, ButtonState::Pressed))
    if matches!(pointer_button_detail(code),1|3)
        && !state.session_locked
        && !state.point_in_monitor_shade(location)
        && state.popup_grab_toplevel.is_none()
        && state.seat.get_pointer().is_none_or(|p| !p.is_grabbed())
        && matches!(binding_mods(Mods::from_bits_truncate(mods)), m if m.is_empty() || m==Mods::ALT)
        && shared.lock_safe().pair_divider.as_ref().and_then(crate::backend::compositor_common::pair_divider::geometry)
           .is_some_and(|g| {
               let [x,y,w,h]=g.hit;
               let (px,py)=(location.x as f32,location.y as f32);
               px>=x && px<x+w && py>=y && py<y+h
           }));
    let wm_target = {
        let mut s = shared.lock_safe();
        let starting = (starts_wm_action || starts_divider)
            && s.wm_pointer_buttons.is_empty()
            && s.client_pressed_buttons.is_empty();
        if starting {
            s.wm_pointer_target = hit;
        }
        let target = (starting || !s.wm_pointer_buttons.is_empty()).then_some(s.wm_pointer_target);
        if target.is_some() {
            match button {
                Some((code, ButtonState::Pressed)) => {
                    s.wm_pointer_buttons.insert(code);
                }
                Some((code, ButtonState::Released)) => {
                    s.wm_pointer_buttons.remove(&code);
                    if s.wm_pointer_buttons.is_empty() {
                        s.wm_pointer_target = None;
                    }
                }
                None => {}
            }
        }
        target
    };
    if let Some(window) = wm_target {
        if let Some(pointer) = state.seat.get_pointer() {
            clear_pointer_focus(state, &pointer);
            pointer.frame(state);
        }
        return Some(policy_pointer_event(
            location, output, time, button, mods, window,
        ));
    }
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
            let mut s = shared.lock_safe();
            if button_state == ButtonState::Pressed {
                s.client_pressed_buttons.insert(code);
            } else {
                s.client_pressed_buttons.remove(&code);
            }
            drop(s);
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

    if matches!(button, Some((_, ButtonState::Pressed))) {
        // The button may have changed the surface tree. Re-test before focus.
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
    }
    Some(policy_pointer_event(
        location, output, time, button, mods, hit,
    ))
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
    if !shared.lock_safe().system_ui_grab_active {
        if kbd.current_focus().is_none()
            && let Some((_, surface, _)) = state.surface_under(state.pointer_location)
        {
            kbd.set_focus(state, Some(surface), serial);
        }
        if let Some(surface) = exclusive_keyboard_layer(state) {
            state.focus_keyboard_layer(surface, serial);
        }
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

    shared.lock_safe().mods_state = mods_from_smithay(&kbd.modifier_state()).bits();
    let (system_ui_grab_active, mods) = {
        let s = shared.lock_safe();
        (
            s.system_ui_grab_active || !s.wm_pointer_buttons.is_empty(),
            s.mods_state,
        )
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

    struct ModalApp {
        app: crate::backend::wayland_udev::image_copy_capture::authority_tests::App,
        pointer: u32,
        keyboard: u32,
    }

    impl ModalApp {
        fn new(
            server: &mut crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server,
        ) -> Self {
            let mut app =
                crate::backend::wayland_udev::image_copy_capture::authority_tests::App::new(server);
            let seat = app.client.bind("wl_seat", 7);
            let pointer = app.client.new_id();
            app.client.request(seat, 0, &[pointer]);
            let keyboard = app.client.new_id();
            app.client.request(seat, 1, &[keyboard]);
            server.roundtrip();
            let surface = server.state.surface_for_window(app.window).unwrap();
            server
                .state
                .set_keyboard_focus(Some(surface), SERIAL_COUNTER.next_serial());
            server.state.set_active_toplevel(Some(app.window));
            server.roundtrip();
            app.client.events();
            Self {
                app,
                pointer,
                keyboard,
            }
        }

        fn input_events(
            &mut self,
            server: &mut crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server,
        ) -> Vec<(u32, u16, Vec<u32>)> {
            server.roundtrip();
            self.app
                .client
                .events()
                .into_iter()
                .filter(|event| {
                    (event.sender == self.pointer && matches!(event.opcode, 2 | 3 | 4))
                        || (event.sender == self.keyboard && event.opcode == 3)
                })
                .map(|event| (event.sender, event.opcode, event.args))
                .collect()
        }
    }

    #[test]
    fn claimed_wm_drag_tracks_its_original_target_and_never_forwards_client_buttons() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server;
        let mut server = Server::new();
        let shared = Mutex::new(SharedState::new());
        let mut app = ModalApp::new(&mut server);
        let time = InputTime::from_millis(27);
        pointer_event(
            &mut server.state,
            &shared,
            (10., 10.).into(),
            None,
            time,
            None,
            0,
        );
        app.input_events(&mut server);
        shared.lock_safe().wm_pointer_target = Some(app.app.window);
        let pressed = pointer_event(
            &mut server.state,
            &shared,
            (10., 10.).into(),
            None,
            time,
            Some((272, ButtonState::Pressed)),
            Mods::ALT.bits(),
        )
        .unwrap();
        assert!(
            matches!(pressed,BackendEvent::ButtonPress {target:HitTarget::Surface(win),..} if win==app.app.window)
        );
        let motion = pointer_event(
            &mut server.state,
            &shared,
            (1200., 700.).into(),
            None,
            time,
            None,
            0,
        )
        .unwrap();
        assert!(
            matches!(motion,BackendEvent::MotionNotify {target:HitTarget::Surface(win),..} if win==app.app.window)
        );
        let released = pointer_event(
            &mut server.state,
            &shared,
            (1200., 700.).into(),
            None,
            time,
            Some((272, ButtonState::Released)),
            0,
        )
        .unwrap();
        assert!(
            matches!(released,BackendEvent::ButtonRelease {target:HitTarget::Surface(win),..} if win==app.app.window)
        );
        assert!(app.input_events(&mut server).is_empty());
        assert!(shared.lock_safe().wm_pointer_buttons.is_empty());
        assert!(shared.lock_safe().wm_pointer_target.is_none());
        for state in [ButtonState::Pressed, ButtonState::Released] {
            pointer_event(
                &mut server.state,
                &shared,
                (10., 10.).into(),
                None,
                time,
                Some((272, state)),
                0,
            );
        }
        assert_eq!(
            app.input_events(&mut server)
                .iter()
                .filter(|(id, op, _)| *id == app.pointer && *op == 3)
                .count(),
            2
        );
    }

    #[test]
    fn wm_drag_key_release_reaches_policy_without_replaying_intercepted_shift() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server;
        let mut server = Server::new();
        let shared = Mutex::new(SharedState::new());
        let mut app = ModalApp::new(&mut server);
        {
            let mut s = shared.lock_safe();
            s.wm_pointer_buttons.insert(272);
            s.wm_pointer_target = Some(app.app.window);
            s.suppressed_keycodes.insert(50);
        }
        keyboard_input(
            &mut server.state,
            &shared,
            Keycode::new(50),
            KeyState::Released,
            InputTime::from_millis(19),
        );
        assert!(matches!(
            server.backend_events.lock_safe().back(),
            Some(BackendEvent::KeyRelease { keycode: 50, .. })
        ));
        assert!(app.input_events(&mut server).is_empty());
    }

    #[test]
    fn modal_pointer_cancels_client_hold_and_consumes_release_after_close() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server;
        let mut server = Server::new();
        let shared = Mutex::new(SharedState::new());
        shared.lock_safe().focused = true;
        let mut app = ModalApp::new(&mut server);
        let location = (10., 10.).into();
        let time = InputTime::from_millis(20);
        pointer_event(&mut server.state, &shared, location, None, time, None, 0);
        pointer_event(
            &mut server.state,
            &shared,
            location,
            None,
            time,
            Some((272, ButtonState::Pressed)),
            0,
        );
        let events = app.input_events(&mut server);
        assert!(
            events
                .iter()
                .any(|(id, opcode, args)| *id == app.pointer && *opcode == 3 && args[3] == 1)
        );
        let pointer = server.state.seat.get_pointer().unwrap();
        assert!(pointer.is_grabbed());
        set_system_ui(
            &mut server.state,
            &shared,
            Some(&SystemUiOverlay::default()),
        );
        let events = app.input_events(&mut server);
        assert_eq!(
            events
                .iter()
                .filter(|(id, opcode, args)| *id == app.pointer && *opcode == 3 && args[3] == 0)
                .count(),
            1
        );
        assert!(!pointer.has_pressed_buttons() && !pointer.is_grabbed());
        assert!(pointer.current_focus().is_none());
        for button in [
            None,
            Some((273, ButtonState::Pressed)),
            Some((272, ButtonState::Released)),
        ] {
            assert!(
                pointer_event(&mut server.state, &shared, location, None, time, button, 0)
                    .is_some()
            );
        }
        assert!(app.input_events(&mut server).is_empty());
        set_system_ui(&mut server.state, &shared, None);
        assert!(
            pointer_event(
                &mut server.state,
                &shared,
                location,
                None,
                time,
                Some((273, ButtonState::Released)),
                0
            )
            .is_none()
        );
        assert!(app.input_events(&mut server).is_empty());
        pointer_event(
            &mut server.state,
            &shared,
            location,
            None,
            time,
            Some((272, ButtonState::Pressed)),
            0,
        );
        pointer_event(
            &mut server.state,
            &shared,
            location,
            None,
            time,
            Some((272, ButtonState::Released)),
            0,
        );
        assert_eq!(
            app.input_events(&mut server)
                .iter()
                .filter(|(id, op, _)| *id == app.pointer && *op == 3)
                .count(),
            2
        );
    }

    #[test]
    fn modal_keyboard_preserves_focus_and_does_not_replay_held_keys() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server;
        let mut server = Server::new();
        let shared = Mutex::new(SharedState::new());
        shared.lock_safe().focused = true;
        shared.lock_safe().replace_key_bindings(&[]);
        let mut app = ModalApp::new(&mut server);
        let original = server.state.seat.get_keyboard().unwrap().current_focus();
        let time = InputTime::from_millis(31);
        keyboard_input(
            &mut server.state,
            &shared,
            Keycode::new(38),
            KeyState::Pressed,
            time,
        );
        assert_eq!(app.input_events(&mut server).len(), 1);
        set_system_ui(
            &mut server.state,
            &shared,
            Some(&SystemUiOverlay::default()),
        );
        assert!(
            server
                .state
                .seat
                .get_keyboard()
                .unwrap()
                .current_focus()
                .is_none()
        );
        keyboard_input(
            &mut server.state,
            &shared,
            Keycode::new(38),
            KeyState::Released,
            time,
        );
        keyboard_input(
            &mut server.state,
            &shared,
            Keycode::new(56),
            KeyState::Pressed,
            time,
        );
        assert!(app.input_events(&mut server).is_empty());
        set_system_ui(&mut server.state, &shared, None);
        assert_eq!(
            server.state.seat.get_keyboard().unwrap().current_focus(),
            original
        );
        server.roundtrip();
        let enters: Vec<_> = app
            .app
            .client
            .events()
            .into_iter()
            .filter(|e| e.sender == app.keyboard && e.opcode == 1)
            .collect();
        assert_eq!(enters.len(), 1);
        assert_eq!(
            enters[0].args[2], 0,
            "modal held key must not replay in keyboard.enter"
        );
        keyboard_input(
            &mut server.state,
            &shared,
            Keycode::new(56),
            KeyState::Released,
            time,
        );
        assert!(app.input_events(&mut server).is_empty());
        keyboard_input(
            &mut server.state,
            &shared,
            Keycode::new(56),
            KeyState::Pressed,
            time,
        );
        keyboard_input(
            &mut server.state,
            &shared,
            Keycode::new(56),
            KeyState::Released,
            time,
        );
        assert_eq!(app.input_events(&mut server).len(), 2);
        assert!(
            server
                .backend_events
                .lock_safe()
                .iter()
                .any(|e| matches!(e, BackendEvent::KeyRelease { keycode: 38, .. }))
        );
    }

    #[test]
    fn modal_lock_transition_retires_buttons_without_unlock_delivery() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server;
        let mut server = Server::new();
        let shared = Mutex::new(SharedState::new());
        let mut app = ModalApp::new(&mut server);
        let location = (10., 10.).into();
        let time = InputTime::from_millis(20);
        pointer_event(
            &mut server.state,
            &shared,
            location,
            None,
            time,
            Some((272, ButtonState::Pressed)),
            0,
        );
        app.input_events(&mut server);
        server.state.session_locked = true;
        server.state.session_lock_epoch += 1;
        pointer_event(&mut server.state, &shared, location, None, time, None, 0);
        assert!(app.input_events(&mut server).is_empty());
        assert!(
            !server
                .state
                .seat
                .get_pointer()
                .unwrap()
                .has_pressed_buttons()
        );
        assert!(!server.state.seat.get_pointer().unwrap().is_grabbed());
        server.state.session_locked = false;
        assert!(
            pointer_event(
                &mut server.state,
                &shared,
                location,
                None,
                time,
                Some((272, ButtonState::Released)),
                0
            )
            .is_none()
        );
        assert!(app.input_events(&mut server).is_empty());
        pointer_event(
            &mut server.state,
            &shared,
            location,
            None,
            time,
            Some((272, ButtonState::Pressed)),
            0,
        );
        pointer_event(
            &mut server.state,
            &shared,
            location,
            None,
            time,
            Some((272, ButtonState::Released)),
            0,
        );
        assert_eq!(
            app.input_events(&mut server)
                .iter()
                .filter(|(id, op, _)| *id == app.pointer && *op == 3)
                .count(),
            2
        );
    }

    #[test]
    fn modal_host_focus_loss_cancels_holds_without_activating_a_control() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server;
        let mut server = Server::new();
        let shared = Mutex::new(SharedState::new());
        shared.lock_safe().focused = true;
        let mut app = ModalApp::new(&mut server);
        let location = (10., 10.).into();
        let time = InputTime::from_millis(20);
        pointer_event(
            &mut server.state,
            &shared,
            location,
            None,
            time,
            Some((272, ButtonState::Pressed)),
            0,
        );
        app.input_events(&mut server);
        Host::Winit.focus(&mut server.state, &shared, false);
        let pointer = server.state.seat.get_pointer().unwrap();
        assert!(pointer.current_focus().is_none());
        assert!(!pointer.has_pressed_buttons() && !pointer.is_grabbed());
        assert!(app.input_events(&mut server).is_empty());
        assert!(
            !server
                .backend_events
                .lock_safe()
                .iter()
                .any(|e| matches!(e, BackendEvent::ButtonRelease { .. })),
            "ordinary application holds get no policy release"
        );

        Host::Winit.focus(&mut server.state, &shared, true);
        set_system_ui(
            &mut server.state,
            &shared,
            Some(&SystemUiOverlay::default()),
        );
        pointer_event(
            &mut server.state,
            &shared,
            location,
            None,
            time,
            Some((272, ButtonState::Pressed)),
            0,
        );
        server.backend_events.lock_safe().clear();
        Host::Winit.focus(&mut server.state, &shared, false);
        assert!(matches!(
            server.backend_events.lock_safe().back(),
            Some(BackendEvent::ButtonRelease {
                detail: 1,
                root_x: -1.,
                root_y: -1.,
                ..
            })
        ));
        assert!(!pointer.has_pressed_buttons() && !pointer.is_grabbed());
        assert!(app.input_events(&mut server).is_empty());
        Host::Winit.focus(&mut server.state, &shared, true);
        set_system_ui(&mut server.state, &shared, None);
        // No old physical release arrived. A new press still owns its release.
        pointer_event(
            &mut server.state,
            &shared,
            location,
            None,
            time,
            Some((272, ButtonState::Pressed)),
            0,
        );
        pointer_event(
            &mut server.state,
            &shared,
            location,
            None,
            time,
            Some((272, ButtonState::Released)),
            0,
        );
        assert_eq!(
            app.input_events(&mut server)
                .iter()
                .filter(|(id, op, _)| *id == app.pointer && *op == 3)
                .count(),
            2
        );
    }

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
    fn closing_one_modal_surface_preserves_the_other_seat_grab() {
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server;
        let mut server = Server::new();
        let shared = Mutex::new(SharedState::new());
        let state = &mut server.state;
        set_expose(state, &shared, true);
        set_system_ui(state, &shared, None);
        assert!(shared.lock_safe().system_ui_grab_active);
        set_system_ui(state, &shared, Some(&SystemUiOverlay::default()));
        set_expose(state, &shared, false);
        assert!(shared.lock_safe().system_ui_grab_active);
        set_pair_menu(state, &shared, true);
        set_system_ui(state, &shared, None);
        assert!(shared.lock_safe().system_ui_grab_active);
        set_pair_menu(state, &shared, false);
        assert!(!shared.lock_safe().system_ui_grab_active);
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
        set_system_ui(state, &shared, Some(&SystemUiOverlay::default()));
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
            Some(&SystemUiOverlay {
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
