// The session backend, its DRM/KMS compositor, and the KMS colour pipeline
// carry the direct-scanout dependencies (drm, gbm, libseat) and only build
// with the udev backend. Everything else in this tree is Smithay protocol
// state shared by all Wayland backends through `backend::wayland::state`.
#[cfg(feature = "backend-wayland-udev")]
pub mod backend;

#[cfg(feature = "backend-wayland-udev")]
pub(crate) mod input_config;

#[cfg(feature = "backend-wayland-udev")]
pub mod compositor;

#[cfg(feature = "backend-wayland-udev")]
pub(crate) mod xwayland_feedback;

pub mod output_management;

#[cfg(any(feature = "backend-wayland-udev", test))]
pub mod output_power;

pub mod screencopy;

pub mod tearing_control;

// Preserve the historical path without compiling the implementation as a
// second, type-incompatible module.
pub use crate::backend::wayland::state;

pub mod workspace_protocol;

pub mod image_copy_capture;
#[cfg(feature = "backend-wayland-udev")]
pub(crate) mod owner_location;
pub(crate) mod remote_control;
#[cfg(feature = "backend-wayland-udev")]
pub(crate) mod remote_desktop;
pub(crate) mod remote_keyboard;
pub(crate) mod remote_pointer;
pub(crate) mod remote_text;
pub(crate) mod viewer_handoff;

pub mod gamma_control;

pub mod foreign_toplevel_management;

pub mod virtual_pointer;

pub mod color_management;

pub mod icc;

pub mod color_pipeline;

pub(crate) mod capture_popup_authority;
#[path = "../capture_popup_snapshot.rs"]
pub(crate) mod capture_popup_snapshot;
pub(crate) mod remote_popup;
