//! Shared integration for JWM's windowed Wayland compositors.

mod cursor;
mod drag;
pub(crate) use super::drag::Drag;
pub(crate) use drag::drag_methods;
mod expose_effects;
pub(crate) use expose_effects::expose_effects;
mod input;
mod output;
mod scene;
mod server;
mod updates;
mod window;

pub(crate) use super::input::InputBatch;
pub(crate) use cursor::NestedCursor;
pub(crate) use input::{
    input_ops, process_input, resume_input, set_expose, set_pair_menu, set_system_ui,
};
pub(crate) use output::Host;
pub(crate) use scene::Scene;
pub(crate) use scene::panel_state;
pub(crate) use server::{Server, disconnect_clients};
pub(crate) use updates::{PolicyUpdates, finish_dispatch};
pub(crate) use window::NestedState;

use crate::backend::common_define::{KeySym, Mods};
use crate::sync_ext::MutexExt;
use output::NestedOutput;
use smithay::backend::renderer::utils::RendererSurfaceStateUserData;
use smithay::desktop::utils::send_frames_surface_tree;
use smithay::output::Output;
use smithay::reexports::wayland_server::{Resource, Weak, protocol::wl_surface::WlSurface};
use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

/// State shared by the host callbacks and the policy adapters.
pub(crate) struct SharedState {
    pub(crate) focused: bool,
    client_pressed_buttons: HashSet<u32>,
    modal_pressed_buttons: HashSet<u32>,
    /// Physical holds claimed by a configured WM client-button action.
    pub(crate) pair_divider: Option<crate::backend::api::PairDivider>,
    wm_pointer_buttons: HashSet<u32>,
    wm_pointer_target: Option<crate::backend::common_define::WindowId>,
    pointer_lock_epoch: (bool, u64),
    pointer_modal_active: bool,
    keyboard_restore: Option<Weak<WlSurface>>,
    pointer_x: f64,
    pointer_y: f64,
    mods_state: u16,
    /// Physical holds survive changes in delivery to clients and modal panels.
    pointer_buttons: u16,
    /// The WM owns the keyboard while an overlay is up, including releases.
    pub(crate) system_ui_grab_active: bool,
    keyboard_grab_active: bool,
    expose_active: bool,
    panel_active: bool,
    pair_menu_active: bool,
    key_bindings: Vec<(Mods, KeySym)>,
    keysym_table: [KeySym; 256],
    suppressed_keycodes: HashSet<u32>,
    output: Option<NestedOutput>,
}

fn binding_mods(mods: Mods) -> Mods {
    mods & (Mods::SHIFT
        | Mods::CONTROL
        | Mods::ALT
        | Mods::SUPER
        | Mods::MOD2
        | Mods::MOD3
        | Mods::MOD5)
}

fn bindings_for_lookup(bindings: impl Iterator<Item = (Mods, KeySym)>) -> Vec<(Mods, KeySym)> {
    bindings
        .map(|(mods, key)| (binding_mods(mods), key))
        .collect()
}

impl SharedState {
    pub(crate) fn new() -> Self {
        Self {
            focused: false,
            client_pressed_buttons: HashSet::new(),
            modal_pressed_buttons: HashSet::new(),
            pair_divider: None,
            wm_pointer_buttons: HashSet::new(),
            wm_pointer_target: None,
            pointer_lock_epoch: (false, 0),
            pointer_modal_active: false,
            keyboard_restore: None,
            pointer_x: 0.0,
            pointer_y: 0.0,
            mods_state: 0,
            pointer_buttons: 0,
            system_ui_grab_active: false,
            keyboard_grab_active: false,
            expose_active: false,
            panel_active: false,
            pair_menu_active: false,
            key_bindings: bindings_for_lookup(
                crate::config::CONFIG
                    .load()
                    .get_keys()
                    .into_iter()
                    .map(|k| (k.mask, k.key_sym)),
            ),
            keysym_table: [0; 256],
            suppressed_keycodes: HashSet::new(),
            output: None,
        }
    }

    fn replace_key_bindings(&mut self, bindings: &[(Mods, KeySym)]) {
        // Releases still belong to intercepted presses after a reload.
        self.key_bindings = bindings_for_lookup(bindings.iter().copied());
    }

    fn suppresses_key_binding(&self, keycode: u8, clean_mods: Mods) -> bool {
        let keysym = self.keysym_table[keycode as usize];
        self.key_bindings
            .iter()
            .any(|&(mods, symbol)| symbol == keysym && mods == clean_mods)
    }
}

// Return an owned event, never a queue guard across a policy callback.
pub(crate) fn pop_pending_event<T>(queue: &Mutex<VecDeque<T>>) -> Option<T> {
    queue.lock_safe().pop_front()
}

/// Host connections may remain readable even when there is no policy
/// input. Use the same refresh interval for pacing and frame callbacks.
pub(crate) fn frame_interval(output: &Output) -> Option<Duration> {
    let refresh = output.current_mode()?.refresh;
    (refresh > 0).then(|| Duration::from_secs_f64(1_000f64 / refresh as f64))
}

/// Only a successful submit earns frame callbacks for visible surfaces.
#[allow(
    clippy::mutable_key_type,
    reason = "Wayland Weak hashes by stable protocol-object identity"
)]
pub(crate) fn send_frames(
    output: &Output,
    roots: &[WlSurface],
    visible: &HashSet<Weak<WlSurface>>,
) {
    let now = crate::backend::wayland::state::frame_callback_time();
    let throttle = frame_interval(output);
    for root in roots {
        send_frames_surface_tree(root, output, now, throttle, |surface, states| {
            let data = states.data_map.get::<RendererSurfaceStateUserData>()?;
            data.lock_safe().view()?;
            visible
                .contains(&surface.downgrade())
                .then(|| output.clone())
        });
    }
}
