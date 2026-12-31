//! Compatibility boundary for Smithay's virtual input-device API.
//!
//! Virtual input remains client pass-through, as before the migration: it does
//! not re-enter IME grabs, trigger WM shortcuts, authorize popups, or modify the
//! physical keyboard's XKB state. All Wayland backends share this policy.
use super::JwmWaylandState;
use smithay::backend::input::{Event, InputEvent, InputTime, KeyState, KeyboardKeyEvent};
use smithay::input::Seat;
use smithay::input::keyboard::{KeyboardHandle, KeymapFile, ModifiersState};
use smithay::reexports::wayland_server::{
    Resource, backend::ClientId, protocol::wl_surface::WlSurface,
};
use smithay::utils::SERIAL_COUNTER;
use smithay::wayland::input_method::InputMethodSeat;
use smithay::wayland::virtual_keyboard::{
    VirtualKeyboardBackend, VirtualKeyboardDevice, VirtualKeyboardHandler,
    VirtualKeyboardSpecialEvent,
};
use std::collections::HashMap;
use xkbcommon::xkb;

pub(super) struct VirtualKeyboardDelivery {
    keymap: KeymapFile,
    map_text: String,
    lock_epoch: u64,
    xkb: xkb::State,
    modifiers: ModifiersState,
    // A release (including destroy/disconnect cleanup) must not reach a new
    // focus or cross a lock/unlock cycle. wl_keyboard.leave ends the old focus.
    held: HashMap<u32, (WlSurface, u64)>,
}

impl VirtualKeyboardDelivery {
    pub(super) fn has_held(&self) -> bool {
        !self.held.is_empty()
    }
    pub(super) fn clear_held(&mut self) {
        self.held.clear();
    }

    /// Keys this device pressed into `focus` during the current lock epoch.
    fn held_for(&self, focus: &WlSurface, epoch: u64) -> Vec<u32> {
        self.held
            .iter()
            .filter(|(_, (surface, held_epoch))| surface == focus && *held_epoch == epoch)
            .map(|(code, _)| *code)
            .collect()
    }

    fn retire_modifiers(&mut self, released: u32) -> bool {
        let mods = self.modifiers.serialized;
        if mods.depressed & released != 0 {
            self.xkb.update_mask(
                mods.depressed & !released,
                mods.latched,
                mods.locked,
                0,
                0,
                mods.layout_effective,
            );
            self.modifiers.update_with(&self.xkb);
            return true;
        }
        false
    }

    pub(super) fn reset_for_epoch(&mut self, epoch: u64) {
        self.lock_epoch = epoch;
        self.held.clear();
        self.xkb.update_mask(0, 0, 0, 0, 0, 0);
        self.modifiers.update_with(&self.xkb);
    }

    fn new(map: String, lock_epoch: u64) -> Option<Self> {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let map = xkb::Keymap::new_from_string(
            &context,
            map,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )?;
        Some(Self {
            keymap: KeymapFile::new(&map),
            map_text: map.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1),
            lock_epoch,
            xkb: xkb::State::new(&map),
            modifiers: ModifiersState::default(),
            held: HashMap::new(),
        })
    }
}

/// Only the grab owner's exact echo can straddle an input method handoff.
/// A separate virtual keyboard (even one holding the same key) has its own
/// press/release lifecycle. The time is the protocol's wrapping millisecond
/// value, compared for equality only.
pub(super) struct ImeKey {
    client: ClientId,
    focus: WlSurface,
    epoch: u64,
    press_ms: u32,
    added_modifiers: u32,
    echo: Option<VirtualKeyboardDevice>,
    released: Option<InputTime>,
}

impl JwmWaylandState {
    fn ime_handoff_focus(&self, keyboard: &KeyboardHandle<Self>) -> Option<WlSurface> {
        if keyboard.is_grabbed()
            || self.virtual_input_blocked
            || self.session_locked
            || keyboard.with_current_keymap(|_, _| ()).is_none()
        {
            return None;
        }
        keyboard
            .current_focus()
            .filter(|s| s.is_alive() && !self.surface_is_behind_monitor_shade(s))
    }

    /// Called after desktop policy accepts a physical edge, before Smithay
    /// delivers it. Return true only if a matching virtual release has
    /// already reached the same focus and the grab has ended.
    pub(super) fn track_ime_key(
        &mut self,
        keyboard: &KeyboardHandle<Self>,
        code: u32,
        edge: KeyState,
        time: InputTime,
        modifiers: (u32, u32),
    ) -> bool {
        let owner = self.seat.input_method().keyboard_grab_client();
        if edge == KeyState::Pressed {
            self.ime_keys.remove(&code);
            if let (Some(client), Some(focus)) = (owner, keyboard.current_focus()) {
                self.ime_keys.insert(
                    code,
                    ImeKey {
                        client: client.id(),
                        focus,
                        epoch: self.session_lock_epoch,
                        press_ms: time.millis(),
                        added_modifiers: modifiers.1 & !modifiers.0,
                        echo: None,
                        released: None,
                    },
                );
            }
            return false;
        }

        let std::collections::hash_map::Entry::Occupied(mut entry) = self.ime_keys.entry(code)
        else {
            return false;
        };
        if owner.is_some_and(|client| client.id() == entry.get().client) {
            entry.get_mut().released = Some(time);
            return false;
        }
        let key = entry.remove();
        if key.epoch != self.session_lock_epoch
            || self.ime_handoff_focus(keyboard).as_ref() != Some(&key.focus)
        {
            return false;
        }
        let Some(delivery) = key
            .echo
            .and_then(|device| self.virtual_keyboards.get_mut(&device))
        else {
            return false;
        };
        delivery.retire_modifiers(key.added_modifiers & !modifiers.1);
        // The physical release is sufficient if the client is still holding
        // the echo. Otherwise the virtual device has already sent a release.
        delivery.held.remove(&code).is_none()
    }

    /// An IME can deactivate and discard a release already in flight to its
    /// old grab. Balance only echoed keys that went up during that grab, on
    /// the same surface and seat map, after processing the peer's own releases.
    pub(crate) fn finish_ime_key_releases(&mut self) {
        if self.ime_keys.is_empty() || self.seat.input_method().keyboard_grabbed() {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            self.ime_keys.clear();
            return;
        };
        let Some(focus) = self.ime_handoff_focus(&keyboard) else {
            self.ime_keys.clear();
            return;
        };
        let mut releases = Vec::new();
        let mut modifiers_changed = false;
        let depressed = keyboard.modifier_state().serialized.depressed;
        self.ime_keys.retain(|&code, key| {
            let Some(delivery) = key
                .echo
                .as_ref()
                .and_then(|device| self.virtual_keyboards.get_mut(device))
            else {
                return false;
            };
            if key.epoch != self.session_lock_epoch || focus != key.focus {
                return false;
            }
            let Some(time) = key.released else {
                return true;
            };
            modifiers_changed |= delivery.retire_modifiers(key.added_modifiers & !depressed);
            if delivery.held.remove(&code).is_some() {
                releases.push((code, time));
            }
            false
        });
        if releases.is_empty() && modifiers_changed {
            keyboard.advertise_modifier_state(self);
            self.request_client_flush();
        }
        for (code, time) in releases {
            keyboard.input_forward(
                self,
                code.into(),
                KeyState::Released,
                SERIAL_COUNTER.next_serial(),
                time,
                true,
            );
            self.request_client_flush();
        }
    }
}

impl VirtualKeyboardHandler for JwmWaylandState {
    fn process_virtual_keyboard_event(&mut self, event: InputEvent<VirtualKeyboardBackend>) {
        crate::backend::wayland_udev::remote_keyboard::revoke(
            self,
            crate::backend::wayland_udev::remote_keyboard::LOCAL,
        );
        use VirtualKeyboardSpecialEvent::{KeymapChanged, Modifiers};
        let device = match &event {
            InputEvent::DeviceAdded { device }
            | InputEvent::DeviceRemoved { device }
            | InputEvent::Special(KeymapChanged { device })
            | InputEvent::Special(Modifiers { device, .. }) => device.clone(),
            InputEvent::Keyboard { event } => event.device(),
            _ => return,
        };
        // Do not unwrap a client-supplied seat: an inert/replaced seat is valid
        // protocol input but is not a destination for this compositor.
        if Seat::<Self>::from_resource(device.wl_seat()).as_ref() != Some(&self.seat) {
            return;
        }
        if matches!(&event, InputEvent::DeviceRemoved { .. }) {
            self.ime_keys
                .retain(|_, key| key.echo.as_ref() != Some(&device));
            self.virtual_keyboards.remove(&device);
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        if matches!(
            &event,
            InputEvent::DeviceAdded { .. } | InputEvent::Special(KeymapChanged { .. })
        ) {
            let map = device
                .keymap()
                .map(|map| map.to_string())
                .unwrap_or_else(|| {
                    keyboard.with_xkb_state(self, |context| {
                        context.xkb().lock().unwrap().keymap_as_string()
                    })
                });
            self.ime_keys
                .retain(|_, key| key.echo.as_ref() != Some(&device));
            if let Some(mut delivery) = VirtualKeyboardDelivery::new(map, self.session_lock_epoch) {
                if let Some(old) = self.virtual_keyboards.remove(&device) {
                    // Preserve balanced key releases across a keymap update.
                    delivery.held = old.held;
                    delivery.lock_epoch = old.lock_epoch;
                    delivery.modifiers = old.modifiers;
                    let mods = old.modifiers.serialized;
                    delivery.xkb.update_mask(
                        mods.depressed,
                        mods.latched,
                        mods.locked,
                        0,
                        0,
                        mods.layout_effective,
                    );
                    delivery.modifiers.update_with(&delivery.xkb);
                }
                self.virtual_keyboards.insert(device, delivery);
            }
            return;
        }
        let focus = keyboard
            .current_focus()
            .filter(|surface| surface.is_alive());
        // Desktop virtual keyboards must never type into a locker or an app
        // behind it, including devices created before the lock. Physical lock
        // input continues through route_locked_keyboard_input.
        if self.session_locked {
            if let Some(delivery) = self.virtual_keyboards.get_mut(&device) {
                delivery.reset_for_epoch(self.session_lock_epoch);
            }
            return;
        }
        // JWM's own lock card and shell panels, an interactive capture and an
        // inactive session keep physical keys from clients without moving
        // keyboard focus; virtual keys bypass that filter, so they stop here.
        // So does a focused window behind a monitor-lock shade.
        if self.virtual_input_blocked
            || focus
                .as_ref()
                .is_some_and(|surface| self.surface_is_behind_monitor_shade(surface))
        {
            self.ime_keys.clear();
            let time = match &event {
                InputEvent::Keyboard { event } => event.time(),
                _ => smithay::backend::input::InputTime::from_millis(0),
            };
            if let Some(mut delivery) = self.virtual_keyboards.remove(&device) {
                // Focus stays put, so no wl_keyboard.leave ends a key that was
                // down when the block began: release it to the window that got
                // the press, or the client repeats it forever.
                let released = focus
                    .as_ref()
                    .map(|focus| delivery.held_for(focus, self.session_lock_epoch))
                    .unwrap_or_default();
                delivery.clear_held();
                for code in released {
                    keyboard.forward_virtual_keyboard(
                        self,
                        &delivery.keymap,
                        delivery.modifiers,
                        Some((
                            code.into(),
                            KeyState::Released,
                            SERIAL_COUNTER.next_serial(),
                            time,
                        )),
                    );
                    self.request_client_flush();
                }
                self.virtual_keyboards.insert(device, delivery);
            }
            return;
        }
        let Some(mut delivery) = self.virtual_keyboards.remove(&device) else {
            return;
        };
        // no_keymap follows a configured seat-map reload without replacing it.
        if device.keymap().is_none() {
            let map = keyboard.with_xkb_state(self, |context| {
                context.xkb().lock().unwrap().keymap_as_string()
            });
            if map != delivery.map_text {
                if let Some(mut replacement) =
                    VirtualKeyboardDelivery::new(map, delivery.lock_epoch)
                {
                    replacement.held = std::mem::take(&mut delivery.held);
                    let mods = delivery.modifiers.serialized;
                    replacement.xkb.update_mask(
                        mods.depressed,
                        mods.latched,
                        mods.locked,
                        0,
                        0,
                        mods.layout_effective,
                    );
                    replacement.modifiers.update_with(&replacement.xkb);
                    delivery = replacement;
                }
            }
        }
        if delivery.lock_epoch != self.session_lock_epoch {
            delivery.reset_for_epoch(self.session_lock_epoch);
        }
        match event {
            InputEvent::Keyboard { event } => {
                let Some(focus) = focus else {
                    self.virtual_keyboards.insert(device, delivery);
                    return;
                };
                let code = event.key_code();
                let raw = u32::from(code);
                let target = (focus, self.session_lock_epoch);
                let forward = match event.state() {
                    KeyState::Pressed => {
                        delivery.held.insert(raw, target);
                        true
                    }
                    KeyState::Released => delivery.held.remove(&raw).as_ref() == Some(&target),
                };
                if forward {
                    keyboard.forward_virtual_keyboard(
                        self,
                        &delivery.keymap,
                        delivery.modifiers,
                        Some((
                            code,
                            event.state(),
                            SERIAL_COUNTER.next_serial(),
                            event.time(),
                        )),
                    );
                    self.request_client_flush();
                    if let Some(key) = self.ime_keys.get_mut(&raw) {
                        if event.state() == KeyState::Pressed {
                            if key.press_ms == event.time().millis()
                                && key.echo.as_ref().is_none_or(|source| source == &device)
                                && device
                                    .client()
                                    .is_some_and(|client| client.id() == key.client)
                                && keyboard.with_current_keymap(|_, _| ()).is_some()
                            {
                                key.echo = Some(device.clone());
                            } else if key.echo.as_ref() == Some(&device) {
                                self.ime_keys.remove(&raw);
                            }
                        } else if key.echo.as_ref() == Some(&device)
                            && key.released.is_some()
                            && key.added_modifiers == 0
                        {
                            self.ime_keys.remove(&raw);
                        }
                    }
                }
            }
            InputEvent::Special(Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            }) => {
                delivery
                    .xkb
                    .update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);
                delivery.modifiers.update_with(&delivery.xkb);
                keyboard.forward_virtual_keyboard(self, &delivery.keymap, delivery.modifiers, None);
                self.request_client_flush();
            }
            _ => {}
        }
        self.virtual_keyboards.insert(device, delivery);
    }
}
