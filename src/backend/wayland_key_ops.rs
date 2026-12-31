use std::collections::{HashMap, HashSet};

use crate::backend::api::KeyOps;
use crate::backend::common_define::{KeySym, Mods, WindowId};
use crate::backend::error::BackendError;
use crate::backend::wayland::state::JwmWaylandState;

use smithay::backend::input::{InputTime, KeyState};
use smithay::input::keyboard::{FilterResult, Keycode, ModifiersState};
use smithay::utils::Serial;
use smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitorSeat;
use xkbcommon::xkb;

// JWM expects X11-like button numbers for shortcuts.
pub(crate) fn pointer_button_detail(button_code: u32) -> u8 {
    match button_code {
        272 => 1, // BTN_LEFT
        273 => 3, // BTN_RIGHT
        274 => 2, // BTN_MIDDLE
        275 => 8, // BTN_SIDE
        276 => 9, // BTN_EXTRA
        _ => (button_code & 0xFF) as u8,
    }
}

/// The QueryPointer mask carries buttons 1–5 in bits 8–12.
pub(crate) fn pointer_button_mask(button_code: u32) -> u16 {
    match pointer_button_detail(button_code) {
        detail @ 1..=5 => 1u16 << (7 + detail),
        _ => 0,
    }
}

pub(crate) fn mods_from_smithay(mods: &ModifiersState) -> Mods {
    let mut out = Mods::empty();

    if mods.shift {
        out |= Mods::SHIFT;
    }
    if mods.ctrl {
        out |= Mods::CONTROL;
    }
    if mods.alt {
        out |= Mods::ALT;
    }
    if mods.logo {
        out |= Mods::SUPER;
    }
    if mods.caps_lock {
        out |= Mods::CAPS;
    }
    if mods.num_lock {
        out |= Mods::NUMLOCK;
    }

    // Smithay exposes the real Mod3/Mod5 flags under their XKB names.
    // Let the keymap decide which level they select for a given key.
    if mods.iso_level3_shift {
        out |= Mods::MOD5;
    }
    if mods.iso_level5_shift {
        out |= Mods::MOD3;
    }

    out
}

/// Only the press chooses an owner. A grab can end on the same press that
/// confirms a selection, or start with application keys already down. Keep
/// the full XKB code here, even for keys outside policy's 8-bit binding table.
pub(crate) fn filter_key_edge(
    suppressed: &mut HashSet<u32>,
    keycode: u32,
    pressed: bool,
    claim: bool,
) -> FilterResult<()> {
    let intercept = if pressed {
        if claim {
            suppressed.insert(keycode);
        }
        claim
    } else {
        suppressed.remove(&keycode)
    };
    if intercept {
        FilterResult::Intercept(())
    } else {
        FilterResult::Forward
    }
}

/// Retire an up already read before a change of lock owner, without
/// forwarding it to the new surface or leaving an old modifier latched.
pub(crate) fn retire_key(state: &mut JwmWaylandState, keycode: Keycode, time: InputTime) -> u16 {
    let Some(keyboard) = state.seat.get_keyboard() else {
        return 0;
    };
    let before = keyboard.modifier_state();
    if keyboard
        .input(
            state,
            keycode,
            KeyState::Released,
            smithay::utils::SERIAL_COUNTER.next_serial(),
            time,
            |_, _, _| FilterResult::Intercept(()),
        )
        .is_some()
    {
        keyboard.retire_forwarded_keys(&[keycode]);
    }
    let after = keyboard.modifier_state();
    if before != after {
        keyboard.advertise_modifier_state(state);
    }
    mods_from_smithay(&after).bits()
}

// Use the same key-state group bits as XKB on X11. Only a key press
// carries these bits. Pointer and binding state remain plain modifiers.
fn keyboard_state(modifiers: &ModifiersState) -> u16 {
    let group = modifiers.serialized.layout_effective;
    let layout = if group <= 3 { (group as u16) << 13 } else { 0 };
    mods_from_smithay(modifiers).bits() | layout
}

/// Route a physical key after the session lock and any private seat handoff.
/// A client with exclusive keyboard input or a shortcut inhibitor owns normal
/// desktop input. A grab already taken by policy still has to be escapable.
/// Return post-event keyboard state and whether policy should see this edge.
pub(crate) fn desktop_key(
    state: &mut JwmWaylandState,
    key: Keycode,
    edge: KeyState,
    serial: Serial,
    time: InputTime,
    grabbed: bool,
    filter: impl FnOnce(&ModifiersState) -> FilterResult<()>,
) -> (u16, bool) {
    let Some(keyboard) = state.seat.get_keyboard() else {
        return (0, false);
    };
    let client_owns = if grabbed {
        false
    } else if let Some(surface) = state.exclusive_keyboard_layer() {
        state.focus_keyboard_layer(surface, serial);
        true
    } else {
        if keyboard.current_focus().is_none() {
            state.focus_pointer_target(state.pointer_location, serial, false);
        }
        state.seat.keyboard_shortcuts_inhibited()
    };

    let before = keyboard.modifier_state();
    let mut intercepted = None;
    state.keyboard_input_for_popup(key, edge, serial, time, |_, modifiers, _| {
        let result = if client_owns && edge == KeyState::Pressed {
            FilterResult::Forward
        } else {
            filter(modifiers)
        };
        intercepted = Some(matches!(result, FilterResult::Intercept(())));
        result
    });
    let after = keyboard.modifier_state();
    // An enter during the grab may have advertised a held Shift/Alt. On its
    // intercepted release update the modifier mask without fabricating a key
    // event for a client that never received the press.
    if edge == KeyState::Released && intercepted == Some(true) && before != after {
        keyboard.advertise_modifier_state(state);
    }
    // Smithay absorbs a duplicate held by a second input source before the
    // filter. Do not turn that into a second shortcut or repeat timer.
    (
        keyboard_state(&after),
        !client_owns && intercepted.is_some(),
    )
}

/// Keep the Wayland seat in step with policy's passive shortcut list and its
/// independent, whole-keyboard grab. A chord can own the keyboard without
/// displaying a panel or grabbing the pointer.
pub struct BindingAwareKeyOps {
    inner: Box<dyn KeyOps>,
    bindings_changed: Box<dyn Fn(&[(Mods, KeySym)]) + Send>,
    keyboard_grab_changed: Box<dyn Fn(bool) + Send>,
}

impl BindingAwareKeyOps {
    pub fn new(
        inner: Box<dyn KeyOps>,
        bindings_changed: impl Fn(&[(Mods, KeySym)]) + Send + 'static,
        keyboard_grab_changed: impl Fn(bool) + Send + 'static,
    ) -> Self {
        Self {
            inner,
            bindings_changed: Box::new(bindings_changed),
            keyboard_grab_changed: Box::new(keyboard_grab_changed),
        }
    }
}

impl KeyOps for BindingAwareKeyOps {
    fn grab_keys(&self, root: WindowId, bindings: &[(Mods, KeySym)]) -> Result<(), BackendError> {
        self.inner.grab_keys(root, bindings)?;
        (self.bindings_changed)(bindings);
        Ok(())
    }

    fn clear_key_grabs(&self, root: WindowId) -> Result<(), BackendError> {
        self.inner.clear_key_grabs(root)
    }

    fn replace_key_grabs(
        &self,
        root: WindowId,
        bindings: &[(Mods, KeySym)],
    ) -> Result<(), BackendError> {
        self.inner.replace_key_grabs(root, bindings)?;
        (self.bindings_changed)(bindings);
        Ok(())
    }

    fn grab_keyboard(&self, root: WindowId) -> Result<(), BackendError> {
        self.inner.grab_keyboard(root)?;
        (self.keyboard_grab_changed)(true);
        Ok(())
    }

    fn ungrab_keyboard(&self) -> Result<(), BackendError> {
        self.inner.ungrab_keyboard()?;
        (self.keyboard_grab_changed)(false);
        Ok(())
    }

    fn clean_mods(&self, raw_state: u16) -> Mods {
        self.inner.clean_mods(raw_state)
    }

    fn keysym_from_keycode(&mut self, keycode: u8) -> Result<KeySym, BackendError> {
        self.inner.keysym_from_keycode(keycode)
    }

    fn second_level_keysym(&self, keycode: u8) -> Option<KeySym> {
        self.inner.second_level_keysym(keycode)
    }

    fn mapped_text_keysym(&mut self, keycode: u8, state: u16) -> Option<KeySym> {
        self.inner.mapped_text_keysym(keycode, state)
    }

    fn clear_cache(&mut self) {
        self.inner.clear_cache();
    }
}

/// A state for search text only. Keep the unmodified binding state independent
/// and resolve XKB modifier indices just once for the configured keymap.
struct TextState {
    state: xkb::State,
    shift: u32,
    selectors: [(Mods, u32); 3],
}

impl TextState {
    fn new(keymap: &xkb::Keymap) -> Self {
        let mask = |name: &str| 1u32.checked_shl(keymap.mod_get_index(name)).unwrap_or(0);
        Self {
            state: xkb::State::new(keymap),
            shift: mask(xkb::MOD_NAME_SHIFT),
            selectors: [
                (Mods::NUMLOCK, mask(xkb::MOD_NAME_NUM)),
                (Mods::MOD3, mask(xkb::MOD_NAME_MOD3)),
                (Mods::MOD5, mask(xkb::MOD_NAME_ISO_LEVEL3_SHIFT)),
            ],
        }
    }

    fn symbol(&mut self, code: u8, mods: Mods, group: u32) -> Option<KeySym> {
        let mut selectors = 0;
        for (flag, mask) in self.selectors {
            if mods.contains(flag) {
                selectors |= mask;
            }
        }
        let shift = if mods.contains(Mods::SHIFT) {
            self.shift
        } else {
            0
        };
        self.state.update_mask(selectors | shift, 0, 0, 0, 0, group);
        let key = xkb::Keycode::new(u32::from(code));
        let layout = self.state.key_get_layout(key);
        if layout == xkb::LAYOUT_INVALID
            || (layout == 0 && self.state.key_get_consumed_mods(key) & selectors == 0)
        {
            return None;
        }
        Some(self.state.key_get_one_sym(key).raw())
    }
}

/// Keyboard helpers for the udev/libinput backend.
///
/// JWM's keybinding matching expects an *unmodified* keysym (like X11's "level 0" mapping),
/// while modifiers are matched separately via `Mods`.
pub struct UdevKeyOps {
    #[allow(dead_code)]
    context: xkb::Context,
    keymap: xkb::Keymap,
    base_state: xkb::State,
    text_state: Option<TextState>,
    cache: HashMap<u8, KeySym>,
}

// NOTE: xkbcommon types are not marked Send due to raw pointers internally.
// JWM's udev backend is single-threaded and `UdevKeyOps` never crosses threads,
// so this is safe under that assumption.
unsafe impl Send for UdevKeyOps {}

impl UdevKeyOps {
    pub fn new() -> Result<Self, BackendError> {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);

        // Build a keymap from the conventional environment variables used by wlroots/sway/etc.
        // This makes keyboard mapping work reliably on TTY + udev.
        //
        // If the user doesn't provide anything, fall back to common defaults.
        fn env_nonempty(key: &str) -> Option<String> {
            std::env::var(key).ok().and_then(|v| {
                let v = v.trim().to_string();
                if v.is_empty() { None } else { Some(v) }
            })
        }

        let rules = env_nonempty("XKB_DEFAULT_RULES").unwrap_or_else(|| "evdev".to_string());
        let model = env_nonempty("XKB_DEFAULT_MODEL").unwrap_or_else(|| "pc105".to_string());
        let layout = env_nonempty("XKB_DEFAULT_LAYOUT").unwrap_or_else(|| "us".to_string());
        let variant = env_nonempty("XKB_DEFAULT_VARIANT").unwrap_or_default();
        let options = env_nonempty("XKB_DEFAULT_OPTIONS");

        log::info!(
            "xkb keymap: rules={rules:?} model={model:?} layout={layout:?} variant={variant:?} options={options:?}"
        );

        let keymap = xkb::Keymap::new_from_names(
            &context,
            &rules,
            &model,
            &layout,
            &variant,
            options,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or_else(|| BackendError::Message("xkb keymap creation failed".into()))?;

        let base_state = xkb::State::new(&keymap);

        Ok(Self {
            context,
            keymap,
            base_state,
            text_state: None,
            cache: HashMap::new(),
        })
    }

    fn keysym_from_xkb_keycode_uncached(&self, keycode: u8) -> KeySym {
        let kc = xkb::Keycode::new(keycode as u32);
        let sym = self.base_state.key_get_one_sym(kc);
        sym.raw()
    }
}

impl KeyOps for UdevKeyOps {
    fn grab_keys(&self, _root: WindowId, _bindings: &[(Mods, KeySym)]) -> Result<(), BackendError> {
        // No global key grabbing in the udev backend. Its libinput path
        // atomically refreshes suppression/repeat metadata from CONFIG on the
        // first physical key after an ArcSwap generation change.
        Ok(())
    }

    fn clear_key_grabs(&self, _root: WindowId) -> Result<(), BackendError> {
        Ok(())
    }

    fn clean_mods(&self, raw_state: u16) -> Mods {
        // For the udev backend, `raw_state` is already stored as JWM's `Mods` bitflags.
        Mods::from_bits_truncate(raw_state)
    }

    fn keysym_from_keycode(&mut self, keycode: u8) -> Result<KeySym, BackendError> {
        if let Some(&ks) = self.cache.get(&keycode) {
            return Ok(ks);
        }

        let sym = self.keysym_from_xkb_keycode_uncached(keycode);
        self.cache.insert(keycode, sym);
        Ok(sym)
    }

    fn second_level_keysym(&self, keycode: u8) -> Option<KeySym> {
        let code = xkb::Keycode::new(u32::from(keycode));
        let [sym] = self.keymap.key_get_syms_by_level(code, 0, 1) else {
            return None;
        };
        Some(sym.raw())
    }

    fn mapped_text_keysym(&mut self, keycode: u8, state: u16) -> Option<KeySym> {
        let group = u32::from((state >> 13) & 3);
        let mods = self.clean_mods(state);
        if group == 0 && !mods.intersects(Mods::NUMLOCK | Mods::MOD3 | Mods::MOD5) {
            return None;
        }
        self.text_state
            .get_or_insert_with(|| TextState::new(&self.keymap))
            .symbol(keycode, mods, group)
    }

    fn clear_cache(&mut self) {
        self.cache.clear();
    }
}

#[cfg(test)]
mod binding_observer_tests {
    use super::*;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    struct TestKeyOps(Arc<AtomicBool>);
    impl KeyOps for TestKeyOps {
        fn grab_keys(
            &self,
            _root: WindowId,
            _bindings: &[(Mods, KeySym)],
        ) -> Result<(), BackendError> {
            if self.0.load(Ordering::Relaxed) {
                Err(BackendError::Message("test binding update failed".into()))
            } else {
                Ok(())
            }
        }
        fn clear_key_grabs(&self, _root: WindowId) -> Result<(), BackendError> {
            Ok(())
        }
        fn grab_keyboard(&self, root: WindowId) -> Result<(), BackendError> {
            self.grab_keys(root, &[])
        }
        fn ungrab_keyboard(&self) -> Result<(), BackendError> {
            self.grab_keys(WindowId::from_raw(0), &[])
        }
        fn clean_mods(&self, raw: u16) -> Mods {
            Mods::from_bits_truncate(raw)
        }
        fn keysym_from_keycode(&mut self, keycode: u8) -> Result<KeySym, BackendError> {
            Ok(keycode as KeySym)
        }
        fn clear_cache(&mut self) {}
    }

    #[test]
    fn active_layout_levels_change_text_without_rebinding_shortcuts() {
        use crate::backend::common_define::keys;
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(
            &context,
            "evdev",
            "pc105",
            "us,de,fr,ru",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .unwrap();
        let key = u8::try_from(keymap.key_by_name("AB01").unwrap().raw()).unwrap();
        let number = u8::try_from(keymap.key_by_name("AE07").unwrap().raw()).unwrap();
        let letter_q = u8::try_from(keymap.key_by_name("AD01").unwrap().raw()).unwrap();
        let altgr = 1 << keymap.mod_get_index(xkb::MOD_NAME_ISO_LEVEL3_SHIFT);
        let mut seat_state = xkb::State::new(&keymap);
        let inner = UdevKeyOps {
            context,
            base_state: xkb::State::new(&keymap),
            text_state: None,
            keymap,
            cache: HashMap::new(),
        };
        let mut ops = BindingAwareKeyOps::new(Box::new(inner), |_| {}, |_| {});
        let mut mods = ModifiersState::default();
        for (group, letter, shifted_number) in [(1, 'y', '/'), (2, 'w', '7'), (3, 'я', '?')] {
            seat_state.update_mask(0, 0, 0, 0, 0, group);
            mods.update_with(&seat_state);
            let raw = keyboard_state(&mods);
            assert_eq!(ops.clean_mods(raw), Mods::empty());
            let plain = ops.mapped_text_keysym(key, raw).unwrap();
            let shifted = ops
                .mapped_text_keysym(number, raw | Mods::SHIFT.bits())
                .unwrap();
            assert_eq!(
                xkb::keysym_to_utf32(xkb::Keysym::new(plain)),
                u32::from(letter)
            );
            assert_eq!(
                xkb::keysym_to_utf32(xkb::Keysym::new(shifted)),
                u32::from(shifted_number)
            );
            assert_eq!(ops.keysym_from_keycode(key).unwrap(), keys::KEY_z);
            assert_eq!(ops.second_level_keysym(number), Some(keys::KEY_ampersand));
        }
        seat_state.update_mask(altgr, 0, 0, 0, 0, 1);
        mods.update_with(&seat_state);
        let raw = keyboard_state(&mods);
        assert_eq!(ops.clean_mods(raw), Mods::MOD5);
        assert_eq!(ops.mapped_text_keysym(letter_q, raw), Some(keys::KEY_at));
        assert_eq!(ops.keysym_from_keycode(letter_q).unwrap(), keys::KEY_q);
        assert_eq!(ops.mapped_text_keysym(key, Mods::SHIFT.bits()), None);
    }

    #[test]
    fn keypad_and_shift_levels_use_the_base_binding_layout() {
        use crate::backend::common_define::keys;
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(
            &context,
            "evdev",
            "pc105",
            "gb,us",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .unwrap();
        let code = u8::try_from(keymap.key_by_name("KP1").unwrap().raw()).unwrap();
        let digit = u8::try_from(keymap.key_by_name("AE03").unwrap().raw()).unwrap();
        let inner = UdevKeyOps {
            context,
            base_state: xkb::State::new(&keymap),
            text_state: None,
            keymap,
            cache: HashMap::new(),
        };
        let mut ops = BindingAwareKeyOps::new(Box::new(inner), |_| {}, |_| {});
        assert_eq!(ops.keysym_from_keycode(code).unwrap(), keys::KEY_KP_End);
        assert_eq!(ops.second_level_keysym(code), Some(keys::KEY_KP_1));
        assert_eq!(ops.second_level_keysym(digit), Some(keys::KEY_sterling));
        assert_eq!(ops.keysym_from_keycode(digit).unwrap(), keys::KEY_3);
        assert_eq!(ops.keysym_from_keycode(code).unwrap(), keys::KEY_KP_End);
    }

    #[test]
    fn whole_keyboard_grab_is_independent_of_shortcuts_and_only_tracks_success() {
        let fail = Arc::new(AtomicBool::new(true));
        let held = Arc::new(AtomicBool::new(false));
        let observed = held.clone();
        let keys = BindingAwareKeyOps::new(
            Box::new(TestKeyOps(fail.clone())),
            |_| {},
            move |active| observed.store(active, Ordering::Relaxed),
        );
        let root = WindowId::from_raw(0);
        assert!(keys.grab_keyboard(root).is_err());
        assert!(!held.load(Ordering::Relaxed));
        fail.store(false, Ordering::Relaxed);
        keys.grab_keyboard(root).unwrap();
        keys.grab_keyboard(root).unwrap();
        keys.replace_key_grabs(root, &[]).unwrap();
        assert!(held.load(Ordering::Relaxed));
        fail.store(true, Ordering::Relaxed);
        assert!(keys.ungrab_keyboard().is_err());
        assert!(held.load(Ordering::Relaxed));
        fail.store(false, Ordering::Relaxed);
        keys.ungrab_keyboard().unwrap();
        assert!(!held.load(Ordering::Relaxed));
    }

    #[test]
    fn successful_regrabs_replace_added_and_removed_bindings() {
        let snapshot = Arc::new(Mutex::new(Vec::new()));
        let observed = snapshot.clone();
        let keys = BindingAwareKeyOps::new(
            Box::new(TestKeyOps(Arc::new(AtomicBool::new(false)))),
            move |bindings| *observed.lock().unwrap() = bindings.to_vec(),
            |_| {},
        );
        let root = WindowId::from_raw(0);
        let old = [(Mods::ALT, 1)];
        let new = [(Mods::ALT | Mods::SHIFT, 2)];
        keys.grab_keys(root, &old).unwrap();
        assert_eq!(*snapshot.lock().unwrap(), old);
        keys.clear_key_grabs(root).unwrap();
        assert_eq!(*snapshot.lock().unwrap(), old);
        keys.grab_keys(root, &new).unwrap();
        assert_eq!(*snapshot.lock().unwrap(), new);
        keys.grab_keys(root, &[]).unwrap();
        assert!(snapshot.lock().unwrap().is_empty());
    }

    #[test]
    fn a_failed_regrab_keeps_the_previous_snapshot() {
        let fail = Arc::new(AtomicBool::new(false));
        let snapshot = Arc::new(Mutex::new(Vec::new()));
        let observed = snapshot.clone();
        let mut keys = BindingAwareKeyOps::new(
            Box::new(TestKeyOps(fail.clone())),
            move |bindings| *observed.lock().unwrap() = bindings.to_vec(),
            |_| {},
        );
        let root = WindowId::from_raw(0);
        let old = [(Mods::ALT, 1)];
        keys.grab_keys(root, &old).unwrap();
        fail.store(true, Ordering::Relaxed);
        keys.clear_key_grabs(root).unwrap();
        assert!(keys.grab_keys(root, &[(Mods::SUPER, 2)]).is_err());
        assert_eq!(*snapshot.lock().unwrap(), old);
        keys.clear_cache();
        assert_eq!(keys.keysym_from_keycode(42).unwrap(), 42);
        assert_eq!(*snapshot.lock().unwrap(), old);
    }

    struct ReplacementOnlyKeyOps(TestKeyOps);

    impl KeyOps for ReplacementOnlyKeyOps {
        fn grab_keys(
            &self,
            _root: WindowId,
            _bindings: &[(Mods, KeySym)],
        ) -> Result<(), BackendError> {
            Err(BackendError::Message(
                "replacement must not use additive fallback".into(),
            ))
        }

        fn clear_key_grabs(&self, _root: WindowId) -> Result<(), BackendError> {
            Err(BackendError::Message(
                "replacement must retain existing native grabs".into(),
            ))
        }

        fn replace_key_grabs(
            &self,
            root: WindowId,
            bindings: &[(Mods, KeySym)],
        ) -> Result<(), BackendError> {
            self.0.grab_keys(root, bindings)
        }

        fn clean_mods(&self, raw: u16) -> Mods {
            self.0.clean_mods(raw)
        }
        fn keysym_from_keycode(&mut self, keycode: u8) -> Result<KeySym, BackendError> {
            self.0.keysym_from_keycode(keycode)
        }
        fn clear_cache(&mut self) {
            self.0.clear_cache();
        }
    }

    #[test]
    fn replacement_forwards_without_clear_and_publishes_only_successful_updates() {
        let fail = Arc::new(AtomicBool::new(false));
        let snapshot = Arc::new(Mutex::new(Vec::new()));
        let observed = snapshot.clone();
        let keys = BindingAwareKeyOps::new(
            Box::new(ReplacementOnlyKeyOps(TestKeyOps(fail.clone()))),
            move |bindings| *observed.lock().unwrap() = bindings.to_vec(),
            |_| {},
        );
        let root = WindowId::from_raw(0);
        let old = [(Mods::ALT, 1)];
        let new = [(Mods::ALT | Mods::SHIFT, 2)];
        keys.replace_key_grabs(root, &old).unwrap();
        assert_eq!(*snapshot.lock().unwrap(), old);
        fail.store(true, Ordering::Relaxed);
        assert!(keys.replace_key_grabs(root, &new).is_err());
        assert_eq!(*snapshot.lock().unwrap(), old);
        fail.store(false, Ordering::Relaxed);
        keys.replace_key_grabs(root, &new).unwrap();
        assert_eq!(*snapshot.lock().unwrap(), new);
        keys.replace_key_grabs(root, &[]).unwrap();
        assert!(snapshot.lock().unwrap().is_empty());
    }
}
