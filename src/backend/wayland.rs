// Shared Smithay Wayland compositor state (used by udev/KMS and windowed X11 backend).
//
// Keep this as a small shim so the real implementation can live under `wayland_udev/`
// while preserving the public path `crate::backend::wayland::state`.

#[path = "wayland_udev/state.rs"]
pub mod state;

#[path = "wayland_layer.rs"]
pub(crate) mod layer;

#[path = "wayland_ime.rs"]
pub(crate) mod ime;

#[path = "wayland_shape.rs"]
pub(crate) mod shape;

#[path = "wayland_stack.rs"]
mod stack;

#[path = "wayland_properties.rs"]
pub(crate) mod properties;

#[path = "wayland_input.rs"]
pub(crate) mod input;

#[path = "wayland_drag.rs"]
pub(crate) mod drag;

#[path = "wayland_cursor.rs"]
pub(crate) mod cursor;

#[cfg(feature = "backend-wayland-nested")]
#[path = "wayland_xwayland.rs"]
pub(crate) mod xwayland;

#[cfg(feature = "backend-wayland-nested")]
#[path = "wayland_capture.rs"]
pub(crate) mod capture;

#[cfg(feature = "backend-wayland-nested")]
#[path = "wayland_preview.rs"]
pub(crate) mod preview;

#[cfg(feature = "backend-wayland-nested")]
#[path = "wayland_eva.rs"]
pub(crate) mod eva;

#[cfg(feature = "backend-wayland-nested")]
#[path = "wayland_terminal_visual.rs"]
pub(crate) mod terminal_visual;

#[cfg(feature = "backend-wayland-nested")]
#[path = "wayland_nested/mod.rs"]
pub(crate) mod nested;
