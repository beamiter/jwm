//! JWM-to-JWM remote viewing and input control over direct, SSH and relayed connections.
//!
//! The first implementation deliberately runs out of process.  It reads the
//! shared X Composite overlay used by both JWM X11 backends and injects input
//! through an independent XTEST connection, keeping all socket and JPEG work
//! outside the window manager's latency-sensitive event loop.

// Remote diagnostics use a shared, nonblocking sink while an SSH session is
// active. Otherwise retain std stderr behavior. Keep this scoped to the remote
// module; command-line parsing/final error reporting is not redirected.
macro_rules! eprintln {
    ($($argument:tt)*) => { $crate::remote::ssh_diagnostics::emit(format_args!($($argument)*)) };
}

use std::error::Error;
use std::time::Duration;

/// One absolute budget for the viewer and for a paired relay host.
/// Receiving HelloAck takes about 3.5 round trips, over five seconds on
/// a 1.5 s path. A direct listener only waits through the earlier Hello
/// and keeps its shorter admission timeout.
pub(super) const DESKTOP_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);

/// Maximum gap between authenticated video frames once streaming has begun.
/// The host's unchanged-frame keepalive cadence is tested against this shared
/// value so the two sides cannot silently drift apart.
pub(super) const VIDEO_FRAME_IDLE_TIMEOUT: Duration = Duration::from_secs(8);

pub type RemoteError = Box<dyn Error + Send + Sync>;
pub type RemoteResult<T> = Result<T, RemoteError>;

#[cfg(feature = "remote-h264")]
mod adaptive_video;
pub mod audio;
pub mod canvas;
pub mod capabilities;
pub mod child;
pub mod client;
mod client_decode_queue;
pub mod clipboard_files;
pub mod clipboard_policy;
pub mod clipboard_staging_budget;
pub mod clipboard_sync;
pub mod clipboard_wire;
pub mod close_wire;
mod connect_toggle;
mod control_repair_wire;
pub mod cursor;
mod deadline;
mod display_menu;
mod downscale;
pub mod engine;
pub mod frame;
#[cfg(feature = "remote-h264")]
mod gpu_encode;
#[cfg(feature = "remote-h264")]
use gpu_encode::gpu_host_video;
#[cfg(feature = "remote-h264")]
mod gpu_import;
#[cfg(feature = "remote-h264")]
mod gpu_present;
#[cfg(feature = "remote-h264")]
mod h264;
#[cfg(feature = "remote-h264")]
mod h264_wire;
pub mod host;
mod host_capture;
pub mod key;
#[cfg(feature = "remote-wayland")]
mod keyboard_keymap;
pub mod lan;
pub mod messages;
mod pacing;
pub mod peer_history;
pub mod peer_probe;
pub mod phone_desktop;
mod pointer_repair_phase;
mod pointer_repair_wire;
mod presentation_wait;
pub mod profiles;
pub mod protocol;
pub mod quality;
pub mod relay;
pub mod relay_backup;
pub mod relay_setup;
pub mod replay_benchmark;
pub mod scaling;
mod sender;
pub use scaling::ScalingPolicy;
pub mod session_env;
pub mod source_session;
pub mod source_wire;
pub mod ssh;
mod ssh_diagnostics;
mod ssh_session_file;
mod telemetry;
mod tile;
mod triangle_patch;
pub mod usability;
#[cfg(feature = "remote-wayland")]
mod wayland_capture;
#[cfg(all(test, feature = "remote-wayland", feature = "backend-wayland-udev"))]
mod wayland_capture_integration;
pub mod wayland_control_wire;
#[cfg(feature = "remote-wayland")]
pub mod wayland_desktop;
#[cfg(all(feature = "remote-wayland", feature = "remote-h264"))]
mod wayland_dma_capture;
#[cfg(feature = "remote-wayland")]
pub(crate) mod wayland_io;
#[cfg(all(test, feature = "remote-wayland", feature = "backend-wayland-udev"))]
mod wayland_keyboard_integration;
pub mod wayland_keyboard_wire;
#[cfg(all(test, feature = "remote-wayland", feature = "backend-wayland-udev"))]
mod wayland_pointer_integration;
pub mod wayland_pointer_wire;
#[cfg(all(test, feature = "remote-wayland", feature = "backend-wayland-udev"))]
mod wayland_popup_capture_integration;
pub mod wayland_text_wire;
mod window_capture;
#[cfg(test)]
mod window_capture_integration;
pub mod window_position;
pub mod window_resize;
mod window_resize_native;
pub mod window_size;
pub mod x11_canvas;
pub mod x11_capture;
mod x11_drag;
mod x11_drop_catcher;
mod x11_drop_source;
mod x11_drop_target;
pub mod x11_input;
pub mod x11_keymap;
pub mod x11_viewer;

#[cfg(all(test, feature = "remote-wayland", feature = "backend-wayland-udev"))]
mod viewer_test_driver;

mod wayland_popup_wire;

pub mod viewer_backend;
#[cfg(feature = "remote-wayland")]
mod wayland_canvas;
#[cfg(feature = "remote-wayland")]
mod wayland_scroll;
#[cfg(feature = "remote-wayland")]
mod wayland_viewer;

mod follow_source_size;

mod png_atlas;

pub mod resumable_control;
