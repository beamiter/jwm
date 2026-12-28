#![warn(dead_code, unused, unreachable_pub)]
// Keep the automatic gate focused on bug-prone diagnostics. Enabling every
// style and pedantic lint across the renderer/backends produced thousands of
// repeated warnings, which hid new correctness findings in CI. Individual
// modules can opt into stricter policy while the existing style debt is paid
// down (doctor.rs already does).
#![deny(clippy::correctness, clippy::suspicious, clippy::perf)]
#![allow(clippy::style, clippy::complexity, clippy::pedantic)]
#![recursion_limit = "512"]

pub mod alloc_counter;
pub mod application;
pub mod backend;
pub mod child_environment;
pub mod command_line;
pub mod config;
pub mod core;
pub mod doctor;
#[path = "jwm/features/external_command.rs"]
pub(crate) mod external_command;
pub mod ipc;
pub mod ipc_connection;
pub mod ipc_server;
pub mod jwm;
#[cfg(any(feature = "remote-wayland", feature = "wayland-backends"))]
pub mod readonly_popup_capture_protocol;
#[cfg(any(feature = "remote-wayland", feature = "wayland-backends"))]
pub mod readonly_resize_capture_protocol;
#[cfg(feature = "remote-x11")]
pub mod remote;
#[cfg(any(feature = "remote-wayland", feature = "wayland-backends"))]
pub mod remote_control_protocol;
#[cfg(any(feature = "remote-wayland", feature = "backend-wayland-udev"))]
pub mod remote_desktop_protocol;
#[cfg(any(feature = "remote-wayland", feature = "wayland-backends"))]
pub mod remote_keyboard_protocol;
#[cfg(any(feature = "remote-wayland", feature = "wayland-backends"))]
pub mod remote_pointer_protocol;
#[cfg(any(feature = "remote-wayland", feature = "wayland-backends"))]
pub mod remote_popup_protocol;
#[cfg(any(feature = "remote-wayland", feature = "wayland-backends"))]
pub mod remote_text_protocol;
pub mod renderer;
pub mod sync_ext;
pub mod terminal_prober;
#[cfg(any(feature = "remote-wayland", feature = "wayland-backends"))]
pub mod viewer_handoff_protocol;

pub use jwm::Jwm;

// Xnest and Xephyr is all you need!
// Xnest:
// Xnest :2 -geometry 1024x768 &
// export DISPLAY=:2
// exec jwm

// Xephyr:
// Xephyr :2 -screen 1024x768 &
// DISPLAY=:2 jwm

// For dual monitor:
// xrandr --output HDMI-1 --rotate normal --left-of eDP-1 --auto &
