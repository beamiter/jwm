//! Deterministic nested-backend smoke matrix (roadmap Phase 1).
//!
//! Boots the nested Wayland development backends (`wayland-winit`,
//! `wayland-x11`) inside a private `XDG_RUNTIME_DIR`, drives them through
//! startup, IPC health, config reload, window lifecycle, screenshot
//! capture, a two-client policy scenario and clean shutdown, and emits one versioned, machine-readable
//! report. Every wait is bounded by an explicit per-step timeout; a failed
//! step preserves the run's log directory and points at it in the report.
//!
//! The matrix definition (steps, ordering, timeouts, required flags) and the
//! report schema are pure and unit-tested; only the executor touches
//! processes and sockets.

use serde::Serialize;
use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const NESTED_SMOKE_SCHEMA_VERSION: u32 = 1;

// ---------------------------------------------------------------------------
// Matrix definition (pure)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum NestedBackendKind {
    Winit,
    X11,
    X11rb,
    Xcb,
}

/// Which display protocol the nested jwm session serves to its clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NestedFamily {
    Wayland,
    X11,
}

impl NestedBackendKind {
    #[must_use]
    pub const fn jwm_backend_value(self) -> &'static str {
        match self {
            Self::Winit => "wayland-winit",
            Self::X11 => "wayland-x11",
            Self::X11rb => "x11rb",
            Self::Xcb => "xcb",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Winit => "winit",
            Self::X11 => "x11",
            Self::X11rb => "x11rb",
            Self::Xcb => "xcb",
        }
    }

    #[must_use]
    pub const fn family(self) -> NestedFamily {
        match self {
            Self::Winit | Self::X11 => NestedFamily::Wayland,
            Self::X11rb | Self::Xcb => NestedFamily::X11,
        }
    }
}

/// Which nested backends can run on this host session.
///
/// `wayland-winit` follows winit and accepts either host session type;
/// `wayland-x11` requires an X11 host; the `x11rb`/`xcb` transports run
/// inside a Xephyr server, which itself needs an X11-capable host display.
#[must_use]
pub fn eligible_backends(
    display: Option<&str>,
    wayland_display: Option<&str>,
    has_xephyr: bool,
) -> Vec<NestedBackendKind> {
    let has_x11 = display.is_some_and(|value| !value.is_empty());
    let has_wayland = wayland_display.is_some_and(|value| !value.is_empty());
    let mut backends = Vec::new();
    if has_x11 || has_wayland {
        backends.push(NestedBackendKind::Winit);
    }
    if has_x11 {
        backends.push(NestedBackendKind::X11);
    }
    if has_x11 && has_xephyr {
        backends.push(NestedBackendKind::X11rb);
        backends.push(NestedBackendKind::Xcb);
    }
    backends
}

/// Whether the Xephyr nested X server needed by the X11 transports exists.
#[must_use]
pub fn xephyr_available() -> bool {
    command_in_path("Xephyr")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepSpec {
    pub name: &'static str,
    /// A failure in a required step fails the run and skips later steps
    /// (shutdown always still runs).
    pub required: bool,
    pub timeout: Duration,
}

/// The fixed, ordered smoke matrix. Timeouts are generous enough for debug
/// builds; every executor wait derives its deadline from this table.
pub const MATRIX: &[StepSpec] = &[
    StepSpec {
        name: "startup",
        required: true,
        timeout: Duration::from_secs(20),
    },
    StepSpec {
        name: "ipc_health",
        required: true,
        timeout: Duration::from_secs(5),
    },
    StepSpec {
        name: "config_reload",
        required: true,
        timeout: Duration::from_secs(5),
    },
    StepSpec {
        name: "compositor_toggle_cycle",
        required: true,
        timeout: Duration::from_secs(30),
    },
    StepSpec {
        name: "window_lifecycle",
        required: false,
        timeout: Duration::from_secs(25),
    },
    StepSpec {
        name: "screenshot_capture",
        required: false,
        timeout: Duration::from_secs(10),
    },
    StepSpec {
        name: "policy_scenario",
        required: false,
        timeout: Duration::from_secs(30),
    },
    StepSpec {
        name: "clean_shutdown",
        required: true,
        timeout: Duration::from_secs(10),
    },
];

#[cfg(test)]
#[must_use]
pub fn step_spec(name: &str) -> Option<&'static StepSpec> {
    MATRIX.iter().find(|spec| spec.name == name)
}

/// Resolve the host `WAYLAND_DISPLAY` into an absolute socket path so the
/// nested child can still reach the host compositor after its
/// `XDG_RUNTIME_DIR` is redirected to the private smoke directory.
#[must_use]
pub fn absolute_wayland_display(host_runtime_dir: &str, wayland_display: &str) -> PathBuf {
    let display = Path::new(wayland_display);
    if display.is_absolute() {
        display.to_path_buf()
    } else {
        Path::new(host_runtime_dir).join(display)
    }
}

/// Private user-directory environment shared by jwm and every nested client.
///
/// Keeping this in one helper prevents a smoke fixture from accidentally
/// reading or writing the invoking user's configuration while the window
/// manager itself is already isolated.
#[must_use]
pub fn private_user_env_overrides(private_runtime_dir: &Path) -> Vec<(String, String)> {
    [
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_STATE_HOME", "state"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_DATA_HOME", "data"),
        ("HOME", "home"),
    ]
    .into_iter()
    .map(|(name, relative)| {
        (
            name.to_string(),
            private_runtime_dir.join(relative).display().to_string(),
        )
    })
    .collect()
}

/// Environment overrides for the nested jwm child process.
///
/// Returns `(set, remove)` pairs; pure so the isolation policy is testable.
/// `nested_x11_display` is the Xephyr display the X11 transports run inside.
/// Config, state, cache, data, and home paths are all scoped to this run. In
/// particular, layout persistence must never rewrite the invoking user's JWM
/// config or let the first X11 transport change the second one's baseline.
#[must_use]
pub fn child_env_overrides(
    kind: NestedBackendKind,
    private_runtime_dir: &Path,
    host_runtime_dir: Option<&str>,
    host_wayland_display: Option<&str>,
    nested_x11_display: Option<&str>,
) -> (Vec<(String, String)>, Vec<&'static str>) {
    let mut set = vec![
        (
            "XDG_RUNTIME_DIR".to_string(),
            private_runtime_dir.display().to_string(),
        ),
        (
            "JWM_BACKEND".to_string(),
            kind.jwm_backend_value().to_string(),
        ),
        // This XWayland client can otherwise appear halfway through a
        // minimize/restore observation and change the sibling set.
        ("JWM_DESKTOP_CLOCK".to_string(), "0".to_string()),
        // stderr already goes to this run's jwm.log. A second sink would
        // leave files in the invoking desktop's log directory.
        ("JWM_LOG_DIR".to_string(), String::new()),
    ];
    set.extend(private_user_env_overrides(private_runtime_dir));
    let mut remove = Vec::new();
    match kind {
        NestedBackendKind::Winit => {
            // winit may connect to the host through Wayland; the relative
            // socket name would resolve against the private runtime dir.
            if let (Some(runtime), Some(display)) = (host_runtime_dir, host_wayland_display)
                && !display.is_empty()
            {
                set.push((
                    "WAYLAND_DISPLAY".to_string(),
                    absolute_wayland_display(runtime, display)
                        .display()
                        .to_string(),
                ));
            }
        }
        NestedBackendKind::X11 => {
            // The smithay X11 backend uses DISPLAY only; a live host
            // WAYLAND_DISPLAY must not leak into the nested session.
            remove.extend(["WAYLAND_DISPLAY", "WAYLAND_SOCKET"]);
        }
        NestedBackendKind::X11rb | NestedBackendKind::Xcb => {
            // The X11 transports manage the private Xephyr display; the
            // host session must not leak in through either protocol.
            if let Some(display) = nested_x11_display {
                set.push(("DISPLAY".to_string(), display.to_string()));
            }
            // Xephyr reliably exposes the GLX pixmap path, while its EGL
            // extension string commonly lacks image-pixmap import. Pin the
            // nested fixture to GLX so an OFF -> ON transition exercises a
            // real compositor instead of host-dependent EGL probing.
            set.push(("JWM_COMPOSITOR_API".to_string(), "glx".to_string()));
            // A nested X server's missing touchpad must never trigger
            // discovery of the host seat's physical devices via logind.
            set.push(("JWM_X11_GESTURE_FALLBACK".to_string(), "0".to_string()));
            remove.extend(["WAYLAND_DISPLAY", "WAYLAND_SOCKET"]);
        }
    }
    (set, remove)
}

/// Find the nested compositor's own Wayland socket inside the private
/// runtime directory (the only `wayland-*` socket that can exist there).
#[must_use]
pub fn find_nested_wayland_socket(runtime_dir: &Path) -> Option<String> {
    let entries = fs::read_dir(runtime_dir).ok()?;
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_type()
                .map(|kind| kind.is_socket_like())
                .unwrap_or(false)
        })
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with("wayland-") && !name.ends_with(".lock"))
        .collect();
    names.sort();
    names.into_iter().next()
}

trait SocketLike {
    fn is_socket_like(&self) -> bool;
}

impl SocketLike for fs::FileType {
    fn is_socket_like(&self) -> bool {
        use std::os::unix::fs::FileTypeExt;
        self.is_socket()
    }
}

/// Default client candidates for the window-lifecycle step, tried in order.
/// All spawn with Wayland-first environment hints, so toolkit apps join the
/// nested session instead of the host.
pub const CLIENT_CANDIDATES: &[&str] = &[
    "foot",
    "weston-terminal",
    "alacritty",
    "kitty",
    "adwaita-1-demo",
    "gtk4-demo",
];

/// Client candidates for the nested X11 (Xephyr) sessions.
pub const X11_CLIENT_CANDIDATES: &[&str] = &["xterm", "xclock", "xeyes"];

#[must_use]
pub const fn client_candidates(family: NestedFamily) -> &'static [&'static str] {
    match family {
        NestedFamily::Wayland => CLIENT_CANDIDATES,
        NestedFamily::X11 => X11_CLIENT_CANDIDATES,
    }
}

#[must_use]
pub fn png_signature_valid(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
}

// Smoke artifacts live in a private run directory, but a broken capture tool
// must not turn validation into an unbounded read or image allocation.
const MAX_CAPTURE_FILE_BYTES: usize = 64 * 1024 * 1024;

fn png_capture_valid(bytes: &[u8]) -> bool {
    if !png_signature_valid(bytes) {
        return false;
    }
    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(256 * 1024 * 1024);
    reader.limits(limits);
    reader
        .decode()
        .is_ok_and(|image| image.width() > 0 && image.height() > 0)
}

/// Sanity-check an `xwd` dump: the header is at least 100 bytes and encodes
/// `header_size` then `file_version == 7`, both big-endian.
#[must_use]
pub fn xwd_signature_valid(bytes: &[u8]) -> bool {
    if bytes.len() < 100 {
        return false;
    }
    let header_size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let version = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    header_size >= 100 && version == 7
}

// ---------------------------------------------------------------------------
// Differential policy scenario (pure normalization + comparison)
// ---------------------------------------------------------------------------

/// One stage of the fixed differential scenario. A normalized snapshot is
/// captured after every executed stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScenarioStage {
    /// Map the next scenario client and wait for its window to appear.
    /// Stages beyond the available client list are skipped identically on
    /// every transport, so the snapshot sequences stay comparable.
    MapClient,
    /// Send one IPC command (name, JSON args).
    Command(&'static str, &'static str),
    /// Select the stable focused window from `get_windows`, minimize it, then
    /// restore that exact window through `focus_window(id)`. Both halves are
    /// independently converged and snapshotted.
    MinimizeRestoreFocus,
    /// Toggle a window mode on and off, checking both transitions on the
    /// same focused window before comparing snapshots across transports.
    WindowMode(WindowMode),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowMode {
    PipFromTile,
    StickyWhileFloating,
}

impl WindowMode {
    const fn command(self) -> &'static str {
        match self {
            Self::PipFromTile => "togglepip",
            Self::StickyWhileFloating => "togglesticky",
        }
    }
}

/// The fixed stage sequence driven by `policy_scenario`. It walks the
/// divergence-prone tiling policy surface: multi-client master/stack
/// arrangement, layout switches, master-area parameters, stack rotation and
/// focus movement, workarea changes, tag switches, and floating.
pub const SCENARIO_STAGES: &[ScenarioStage] = &[
    // One tiled window, then the two-client master/stack split.
    ScenarioStage::MapClient,
    ScenarioStage::MapClient,
    // Deterministic layout baseline, then master-area math.
    ScenarioStage::Command("setlayout", r#"{"layout":"tile"}"#),
    // Exercise the same minimize -> taskbar/launcher restore path used by the
    // native bars. The target id is selected dynamically per transport.
    ScenarioStage::MinimizeRestoreFocus,
    ScenarioStage::Command("setmfact", r#"{"value":0.05}"#),
    ScenarioStage::Command("incnmaster", r#"{"value":1}"#),
    ScenarioStage::Command("incnmaster", r#"{"value":-1}"#),
    // Stack manipulation: promote, move focus, rotate order.
    ScenarioStage::Command("zoom", "null"),
    ScenarioStage::Command("focusstack", r#"{"value":1}"#),
    ScenarioStage::Command("movestack", r#"{"value":1}"#),
    // Whole-area layout and workarea change.
    ScenarioStage::Command("setlayout", r#"{"layout":"monocle"}"#),
    ScenarioStage::Command("togglebar", "null"),
    // Tag round-trip and floating, back on the tiled layout.
    ScenarioStage::Command("setlayout", r#"{"layout":"tile"}"#),
    ScenarioStage::Command("view", r#"{"tag":2}"#),
    ScenarioStage::Command("view", r#"{"tag":1}"#),
    // Maximize round trip on the tiled layout: the first toggle promotes the
    // selected tile out of the layout and fills the work area (EWMH state and
    // geometry written through each transport), the second puts it back into
    // the slot it left.
    ScenarioStage::Command("togglemaximize", "null"),
    ScenarioStage::Command("togglemaximize", "null"),
    // Check that PiP promotes a tile and gives it back before switching
    // to floating for the sticky round trip.
    ScenarioStage::WindowMode(WindowMode::PipFromTile),
    ScenarioStage::Command("togglefloating", "null"),
    ScenarioStage::WindowMode(WindowMode::StickyWhileFloating),
];

impl ScenarioStage {
    #[must_use]
    pub const fn snapshot_count(self) -> usize {
        match self {
            Self::MinimizeRestoreFocus | Self::WindowMode(_) => 2,
            Self::MapClient | Self::Command(_, _) => 1,
        }
    }
}

#[must_use]
pub fn scenario_snapshot_count() -> usize {
    SCENARIO_STAGES
        .iter()
        .map(|stage| stage.snapshot_count())
        .sum()
}

/// Reduce `get_windows` + `get_workspaces` payloads to the transport-neutral
/// observable state the differential comparison is defined over.
///
/// Dropped on purpose: window ids (transport-relative) and titles (set
/// asynchronously by clients, so capture timing would make them flaky).
/// Geometry stays: the tiling layout fully determines it, so a divergence is
/// a real policy or pixel-math difference between the transports.
#[must_use]
pub fn normalize_observable_state(
    windows: &serde_json::Value,
    workspaces: &serde_json::Value,
) -> serde_json::Value {
    let mut normalized_windows: Vec<serde_json::Value> = windows
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .map(|window| {
                    serde_json::json!({
                        "class": window["class"],
                        "instance": window["instance"],
                        "tags": window["tags"],
                        "floating": window["is_floating"],
                        "fullscreen": window["is_fullscreen"],
                        "minimized": window["is_minimized"],
                        "maximized": window["is_maximized"],
                        "maximized_vert": window["is_maximized_vert"],
                        "maximized_horz": window["is_maximized_horz"],
                        "sticky": window["is_sticky"],
                        "pip": window["is_pip"],
                        "above": window["is_above"],
                        "below": window["is_below"],
                        "on_view": window["is_on_view"],
                        "focused": window["is_focused"],
                        "monitor": window["monitor"],
                        "x": window["x"],
                        "y": window["y"],
                        "w": window["w"],
                        "h": window["h"],
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    normalized_windows.sort_by_key(|window| {
        (
            window["class"].as_str().unwrap_or_default().to_string(),
            window["instance"].as_str().unwrap_or_default().to_string(),
            window["x"].as_i64().unwrap_or_default(),
            window["y"].as_i64().unwrap_or_default(),
        )
    });

    let mut normalized_workspaces: Vec<serde_json::Value> = workspaces
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .map(|workspace| {
                    serde_json::json!({
                        "monitor": workspace["monitor"],
                        "tag_index": workspace["tag_index"],
                        "layout": workspace["layout"],
                        "n_master": workspace["n_master"],
                        "num_clients": workspace["num_clients"],
                        "focused": workspace["focused"],
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    normalized_workspaces.sort_by_key(|workspace| {
        (
            workspace["monitor"].as_i64().unwrap_or_default(),
            workspace["tag_index"].as_i64().unwrap_or_default(),
        )
    });

    serde_json::json!({
        "windows": normalized_windows,
        "workspaces": normalized_workspaces,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WindowGeometry {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct X11ServerWindowObservation {
    geometry: WindowGeometry,
    viewable: bool,
    has_non_black_pixels: bool,
}

fn xwd_header_u32(bytes: &[u8], index: usize) -> Option<u32> {
    let offset = index.checked_mul(4)?;
    let field: [u8; 4] = bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_be_bytes(field))
}

fn xwd_pixel_value(pixel: &[u8], byte_order: u32) -> Result<u32, String> {
    match byte_order {
        // X11 LSBFirst / MSBFirst. XWD file headers are always big-endian,
        // but the captured ZPixmap rows retain the server image byte order.
        0 => Ok(pixel.iter().enumerate().fold(0u32, |value, (shift, byte)| {
            value | (u32::from(*byte) << (shift * 8))
        })),
        1 => Ok(pixel
            .iter()
            .fold(0u32, |value, byte| (value << 8) | u32::from(*byte))),
        other => Err(format!("unsupported XWD byte_order={other}")),
    }
}

/// Validate an XWD client capture and prove that its drawable contains at
/// least one non-black pixel. This catches the most damaging handoff failure:
/// a logically mapped client whose server-side drawable has gone black.
fn xwd_window_pixels(bytes: &[u8]) -> Result<(u32, u32, bool), String> {
    if !xwd_signature_valid(bytes) {
        return Err("invalid XWD header".to_string());
    }
    let header_size = usize::try_from(xwd_header_u32(bytes, 0).unwrap_or_default())
        .map_err(|_| "XWD header size overflowed usize")?;
    let pixmap_format = xwd_header_u32(bytes, 2).ok_or("XWD omitted pixmap format")?;
    let pixmap_width = xwd_header_u32(bytes, 4).ok_or("XWD omitted pixmap width")?;
    let pixmap_height = xwd_header_u32(bytes, 5).ok_or("XWD omitted pixmap height")?;
    let x_offset = xwd_header_u32(bytes, 6).ok_or("XWD omitted X offset")?;
    let byte_order = xwd_header_u32(bytes, 7).ok_or("XWD omitted byte order")?;
    let bits_per_pixel = xwd_header_u32(bytes, 11).ok_or("XWD omitted bits per pixel")?;
    let bytes_per_line =
        usize::try_from(xwd_header_u32(bytes, 12).ok_or("XWD omitted bytes per line")?)
            .map_err(|_| "XWD row stride overflowed usize")?;
    let color_count = usize::try_from(xwd_header_u32(bytes, 19).ok_or("XWD omitted colors")?)
        .map_err(|_| "XWD color count overflowed usize")?;
    let red_mask = xwd_header_u32(bytes, 14).ok_or("XWD omitted red mask")?;
    let green_mask = xwd_header_u32(bytes, 15).ok_or("XWD omitted green mask")?;
    let blue_mask = xwd_header_u32(bytes, 16).ok_or("XWD omitted blue mask")?;
    let window_width = xwd_header_u32(bytes, 20).ok_or("XWD omitted window width")?;
    let window_height = xwd_header_u32(bytes, 21).ok_or("XWD omitted window height")?;
    if pixmap_width == 0 || pixmap_height == 0 || window_width == 0 || window_height == 0 {
        return Err("XWD captured an empty drawable".to_string());
    }
    // The byte-wise decoder below is only valid for packed ZPixmap rows.
    // Xephyr's default TrueColor visual uses this representation; reject
    // planar/sub-byte captures instead of accidentally inspecting padding.
    if pixmap_format != 2 || x_offset != 0 {
        return Err(format!(
            "unsupported XWD pixel layout: format={pixmap_format}, xoffset={x_offset}"
        ));
    }
    if !(8..=32).contains(&bits_per_pixel) || bits_per_pixel % 8 != 0 {
        return Err(format!("unsupported XWD bits_per_pixel={bits_per_pixel}"));
    }
    let pixel_bytes =
        usize::try_from(bits_per_pixel / 8).map_err(|_| "XWD pixel width overflowed usize")?;
    let rgb_mask = red_mask | green_mask | blue_mask;
    if rgb_mask == 0 {
        return Err("XWD visual has no RGB masks".to_string());
    }
    if (red_mask & green_mask) != 0 || (red_mask & blue_mask) != 0 || (green_mask & blue_mask) != 0
    {
        return Err("XWD RGB masks overlap".to_string());
    }
    if bits_per_pixel < 32 && (rgb_mask >> bits_per_pixel) != 0 {
        return Err(format!(
            "XWD RGB masks exceed bits_per_pixel={bits_per_pixel}"
        ));
    }
    let visible_row_bytes = usize::try_from(pixmap_width)
        .ok()
        .and_then(|width| width.checked_mul(pixel_bytes))
        .ok_or("XWD visible row size overflowed")?;
    if visible_row_bytes > bytes_per_line {
        return Err(format!(
            "XWD visible row is wider than its stride ({visible_row_bytes}>{bytes_per_line})"
        ));
    }
    let pixel_offset = color_count
        .checked_mul(12)
        .and_then(|colors| header_size.checked_add(colors))
        .ok_or("XWD pixel offset overflowed")?;
    let payload_size = usize::try_from(pixmap_height)
        .ok()
        .and_then(|height| bytes_per_line.checked_mul(height))
        .ok_or("XWD payload size overflowed")?;
    let payload = bytes
        .get(
            pixel_offset
                ..pixel_offset
                    .checked_add(payload_size)
                    .ok_or("XWD end overflowed")?,
        )
        .ok_or("XWD pixel payload is truncated")?;
    let mut has_non_black_pixels = false;
    'rows: for row in payload.chunks_exact(bytes_per_line) {
        for pixel in row[..visible_row_bytes].chunks_exact(pixel_bytes) {
            if xwd_pixel_value(pixel, byte_order)? & rgb_mask != 0 {
                has_non_black_pixels = true;
                break 'rows;
            }
        }
    }
    Ok((window_width, window_height, has_non_black_pixels))
}

fn parse_xwininfo_observation(output: &str) -> Result<(WindowGeometry, bool), String> {
    let field = |name: &str| {
        output
            .lines()
            .find_map(|line| line.trim().strip_prefix(name))
            .and_then(|value| value.strip_prefix(':'))
            .map(str::trim)
            .ok_or_else(|| format!("xwininfo omitted {name}"))
    };
    let integer = |name: &str| -> Result<i32, String> {
        field(name)?
            .parse::<i32>()
            .map_err(|error| format!("xwininfo returned invalid {name}: {error}"))
    };
    if integer("Border width")? < 0 {
        return Err("xwininfo returned a negative border width".into());
    }
    // xwininfo -stats already reports the outer corner in root coordinates.
    // Subtracting the border again moves every decorated window up and left
    // and prevents the smoke test from identifying its native XID.
    let geometry = WindowGeometry {
        x: integer("Absolute upper-left X")?,
        y: integer("Absolute upper-left Y")?,
        w: integer("Width")?,
        h: integer("Height")?,
    };
    Ok((geometry, field("Map State")? == "IsViewable"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FocusedTarget {
    id: u64,
    geometry: WindowGeometry,
}

fn value_i32(value: &serde_json::Value) -> Option<i32> {
    i32::try_from(value.as_i64()?).ok()
}

fn window_geometry(window: &serde_json::Value) -> Option<WindowGeometry> {
    Some(WindowGeometry {
        x: value_i32(&window["x"])?,
        y: value_i32(&window["y"])?,
        w: value_i32(&window["w"])?,
        h: value_i32(&window["h"])?,
    })
}

fn monitor_geometries(monitors: &serde_json::Value) -> Vec<WindowGeometry> {
    monitors
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(window_geometry)
        .filter(|geometry| geometry.w > 0 && geometry.h > 0)
        .collect()
}

fn geometry_intersects_monitor(geometry: WindowGeometry, monitors: &serde_json::Value) -> bool {
    if geometry.w <= 0 || geometry.h <= 0 {
        return false;
    }
    let x = i64::from(geometry.x);
    let y = i64::from(geometry.y);
    let right = x + i64::from(geometry.w);
    let bottom = y + i64::from(geometry.h);
    monitor_geometries(monitors).into_iter().any(|monitor| {
        let monitor_x = i64::from(monitor.x);
        let monitor_y = i64::from(monitor.y);
        let monitor_right = monitor_x + i64::from(monitor.w);
        let monitor_bottom = monitor_y + i64::from(monitor.h);
        x < monitor_right && right > monitor_x && y < monitor_bottom && bottom > monitor_y
    })
}

fn geometry_is_parked_left(geometry: WindowGeometry, monitors: &serde_json::Value) -> bool {
    if geometry.w <= 0 || geometry.h <= 0 {
        return false;
    }
    let Some(desktop_left) = monitor_geometries(monitors)
        .into_iter()
        .map(|monitor| monitor.x)
        .min()
    else {
        return false;
    };
    i64::from(geometry.x) + i64::from(geometry.w) <= i64::from(desktop_left)
}

fn window_by_id(windows: &serde_json::Value, id: u64) -> Option<&serde_json::Value> {
    windows
        .as_array()?
        .iter()
        .find(|window| window["id"].as_u64() == Some(id))
}

/// Select the one semantically visible focused window. The transport-local id
/// is retained only for the subsequent command; it is still excluded from the
/// differential snapshots.
fn select_focused_target(
    windows: &serde_json::Value,
    monitors: &serde_json::Value,
) -> Result<FocusedTarget, String> {
    let entries = windows
        .as_array()
        .ok_or("get_windows returned a non-array payload")?;
    let mut candidates = entries.iter().filter(|window| {
        window["is_focused"].as_bool() == Some(true)
            && window["is_minimized"].as_bool() == Some(false)
    });
    let window = candidates
        .next()
        .ok_or("get_windows has no focused, non-minimized target")?;
    if candidates.next().is_some() {
        return Err("get_windows has multiple focused, non-minimized targets".to_string());
    }
    let id = window["id"]
        .as_u64()
        .ok_or("focused window has no u64 id")?;
    let geometry = window_geometry(window).ok_or("focused window has invalid geometry")?;
    if !geometry_intersects_monitor(geometry, monitors) {
        return Err(format!(
            "focused window {id} does not intersect a live monitor"
        ));
    }
    Ok(FocusedTarget { id, geometry })
}

fn window_mode_converged(
    windows: &serde_json::Value,
    monitors: &serde_json::Value,
    id: u64,
    mode: WindowMode,
    enabled: bool,
) -> bool {
    window_by_id(windows, id).is_some_and(|window| {
        let (pip, floating) = match mode {
            WindowMode::PipFromTile => (enabled, enabled),
            WindowMode::StickyWhileFloating => (false, true),
        };
        // Sticky itself makes is_on_view true, even for parked windows.
        window["is_focused"] == true
            && window["is_on_view"] == true
            && window["is_minimized"] == false
            && window["is_sticky"] == enabled
            && window["is_pip"] == pip
            && window["is_floating"] == floating
            && window_geometry(window).is_some_and(|g| geometry_intersects_monitor(g, monitors))
    })
}

fn minimized_target_converged(
    windows: &serde_json::Value,
    monitors: &serde_json::Value,
    target: FocusedTarget,
) -> bool {
    let Some(window) = window_by_id(windows, target.id) else {
        return false;
    };
    let Some(geometry) = window_geometry(window) else {
        return false;
    };
    window["is_minimized"].as_bool() == Some(true)
        && window["is_focused"].as_bool() == Some(false)
        && geometry.y == target.geometry.y
        && geometry.w == target.geometry.w
        && geometry.h == target.geometry.h
        && geometry_is_parked_left(geometry, monitors)
}

fn restored_target_converged(
    windows: &serde_json::Value,
    monitors: &serde_json::Value,
    target: FocusedTarget,
) -> bool {
    let Some(window) = window_by_id(windows, target.id) else {
        return false;
    };
    let Some(geometry) = window_geometry(window) else {
        return false;
    };
    window["is_minimized"].as_bool() == Some(false)
        && window["is_focused"].as_bool() == Some(true)
        && geometry == target.geometry
        && geometry_intersects_monitor(geometry, monitors)
}

/// Every visible (non-minimized) window other than the target, with its
/// geometry: the rest of the layout the restore must return to.
fn layout_siblings(windows: &serde_json::Value, target_id: u64) -> Vec<(u64, WindowGeometry)> {
    let mut siblings: Vec<_> = windows
        .as_array()
        .into_iter()
        .flatten()
        .filter(|window| window["is_minimized"].as_bool() == Some(false))
        .filter_map(|window| {
            let id = window["id"].as_u64()?;
            (id != target_id).then(|| Some((id, window_geometry(window)?)))?
        })
        .collect();
    siblings.sort_unstable_by_key(|&(id, _)| id);
    siblings
}

/// The restore has converged once the target is back *and* the tiling
/// layout has re-flowed around it: every sibling sits where it sat before
/// the minimize. Checking the target alone let a sibling still carrying the
/// minimized-state full-width geometry be snapshotted as settled.
fn restored_layout_converged(
    windows: &serde_json::Value,
    monitors: &serde_json::Value,
    target: FocusedTarget,
    siblings_before: &[(u64, WindowGeometry)],
) -> bool {
    restored_target_converged(windows, monitors, target)
        && layout_siblings(windows, target.id) == siblings_before
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DifferentialStatus {
    Pass,
    Fail,
    Skip,
}

/// Outcome of comparing the two X11 transports' scenario snapshots.
#[derive(Debug, Clone, Serialize)]
pub struct DifferentialReport {
    pub status: DifferentialStatus,
    /// Transports whose snapshots were compared (labels).
    pub compared: Vec<String>,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

/// Compare the x11rb and xcb scenario snapshots. Only produced when at least
/// one X11 transport was part of the matrix; skips (with the reason) when the
/// comparison has fewer than two complete snapshot sets.
#[must_use]
pub fn differential_outcome(runs: &[RunReport]) -> Option<DifferentialReport> {
    let x11_runs: Vec<&RunReport> = runs
        .iter()
        .filter(|run| run.backend.family() == NestedFamily::X11)
        .collect();
    if x11_runs.is_empty() {
        return None;
    }
    let complete: Vec<&RunReport> = x11_runs
        .iter()
        .copied()
        .filter(|run| run.scenario.is_some())
        .collect();
    if complete.len() < 2 {
        return Some(DifferentialReport {
            status: DifferentialStatus::Skip,
            compared: Vec::new(),
            detail: format!(
                "need scenario snapshots from both X11 transports, have {}",
                complete.len()
            ),
            action: None,
        });
    }
    let reference = complete[0];
    let reference_snapshots = reference.scenario.as_ref().expect("filtered above");
    for candidate in &complete[1..] {
        let candidate_snapshots = candidate.scenario.as_ref().expect("filtered above");
        if let Some(detail) = first_divergence(
            reference.backend,
            reference_snapshots,
            candidate.backend,
            candidate_snapshots,
        ) {
            return Some(divergence_report(reference, candidate, detail));
        }
    }
    Some(DifferentialReport {
        status: DifferentialStatus::Pass,
        compared: complete
            .iter()
            .map(|run| run.backend.label().to_string())
            .collect(),
        detail: format!(
            "{} scenario snapshots identical across {} transports",
            reference_snapshots.len(),
            complete.len()
        ),
        action: None,
    })
}

fn first_divergence(
    reference: NestedBackendKind,
    left: &[serde_json::Value],
    candidate: NestedBackendKind,
    right: &[serde_json::Value],
) -> Option<String> {
    let (a, b) = (reference.label(), candidate.label());
    if left.len() != right.len() {
        return Some(format!(
            "snapshot counts differ: {a} has {}, {b} has {}",
            left.len(),
            right.len()
        ));
    }
    left.iter()
        .zip(right)
        .enumerate()
        .find_map(|(index, (l, r))| {
            (l != r).then(|| {
                let section = if l["windows"] != r["windows"] {
                    "windows"
                } else {
                    "workspaces"
                };
                format!("snapshot {index} diverges in `{section}` between {a} and {b}")
            })
        })
}

/// Native Wayland and X11 smoke clients can have different size increments,
/// identities and host output sizes. Compare their layout slots, including
/// which slot has focus and which clients are parked offscreen. Preserve all
/// flags and workspace fields. The original snapshots and strict X11 check
/// still include exact pixel geometry.
fn shared_policy(snapshot: &serde_json::Value) -> serde_json::Value {
    let mut policy = snapshot.clone();
    if let (Some(source), Some(windows)) = (
        snapshot["windows"].as_array(),
        policy["windows"].as_array_mut(),
    ) {
        for window in windows.iter_mut() {
            let Some(fields) = window.as_object_mut() else {
                continue;
            };
            for key in ["class", "instance", "w", "h"] {
                fields.remove(key);
            }
            if fields
                .get("x")
                .and_then(serde_json::Value::as_i64)
                .is_some_and(|x| x < 0)
            {
                fields.insert("x".into(), (-1).into());
                fields.remove("y");
                continue;
            }
            for axis in ["x", "y"] {
                if let Some(value) = fields.get_mut(axis)
                    && let Some(position) = value.as_i64()
                {
                    let rank = source
                        .iter()
                        .filter(|w| {
                            w["x"].as_i64().is_some_and(|x| x >= 0)
                                && w[axis].as_i64().is_some_and(|p| p < position)
                        })
                        .count();
                    *value = rank.into();
                }
            }
        }
        // Monocle clients share a slot. Native resource order is immaterial.
        windows.sort_by_cached_key(serde_json::Value::to_string);
    }
    policy
}

/// Record a step on each Wayland run in a mixed matrix. This keeps the v1
/// report envelope and the independent x11rb-versus-xcb comparison intact.
fn compare_wayland_policy(runs: &mut [RunReport]) {
    let Some(reference) = runs
        .iter()
        .find(|run| run.backend.family() == NestedFamily::X11 && run.scenario.is_some())
    else {
        return;
    };
    let backend = reference.backend;
    let baseline: Vec<_> = reference
        .scenario
        .iter()
        .flatten()
        .map(shared_policy)
        .collect();
    for run in runs
        .iter_mut()
        .filter(|run| run.backend.family() == NestedFamily::Wayland)
    {
        let Some(scenario) = &run.scenario else {
            continue;
        };
        let started = Instant::now();
        let actual: Vec<_> = scenario.iter().map(shared_policy).collect();
        let divergence = first_divergence(backend, &baseline, run.backend, &actual);
        let failed = divergence.is_some();
        run.steps.push(StepReport {
            name: "cross_backend_policy",
            required: true,
            status: if failed {
                StepStatus::Fail
            } else {
                StepStatus::Pass
            },
            detail: divergence.unwrap_or_else(|| {
                format!(
                    "{} policy snapshots match {} including focus, layout slots and workspaces",
                    actual.len(),
                    backend.label()
                )
            }),
            action: failed
                .then(|| "compare the named scenario snapshots with `--json --save`".into()),
            duration_ms: elapsed_ms(started),
        });
        if failed {
            run.result = RunResult::Fail;
        }
    }
}

fn divergence_report(
    reference: &RunReport,
    candidate: &RunReport,
    detail: String,
) -> DifferentialReport {
    DifferentialReport {
        status: DifferentialStatus::Fail,
        compared: vec![
            reference.backend.label().to_string(),
            candidate.backend.label().to_string(),
        ],
        detail,
        action: Some(
            "re-run with `--json --save` and diff the two runs' `scenario` arrays".to_string(),
        ),
    }
}

// ---------------------------------------------------------------------------
// Report schema (pure)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pass,
    Fail,
    Skip,
    NotRun,
}

#[derive(Debug, Clone, Serialize)]
pub struct StepReport {
    pub name: &'static str,
    pub status: StepStatus,
    pub required: bool,
    pub duration_ms: u64,
    /// Human-readable observation for any status.
    pub detail: String,
    /// One actionable instruction; present exactly when `status` is `fail`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunReport {
    pub backend: NestedBackendKind,
    pub result: RunResult,
    /// Preserved on failure so the report points at exactly one log bundle.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifacts_dir: Option<String>,
    pub steps: Vec<StepReport>,
    /// Normalized observable-state snapshots captured by `policy_scenario`;
    /// present only when the scenario ran to completion.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scenario: Option<Vec<serde_json::Value>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunResult {
    Pass,
    Fail,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostInfo {
    pub session_type: Option<String>,
    pub display: Option<String>,
    pub wayland_display: Option<String>,
    pub jwm_binary: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MatrixReport {
    pub schema_version: u32,
    pub generated_unix_ms: u128,
    pub host: HostInfo,
    pub runs: Vec<RunReport>,
    /// x11rb-versus-xcb observable-state comparison; present whenever at
    /// least one X11 transport was part of the matrix.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub differential: Option<DifferentialReport>,
}

/// A run fails exactly when a step failed; skips (missing optional tooling,
/// unsupported capability) keep the matrix deterministic without hiding
/// executed failures.
#[must_use]
pub fn run_result(steps: &[StepReport]) -> RunResult {
    if steps
        .iter()
        .any(|step| matches!(step.status, StepStatus::Fail))
    {
        RunResult::Fail
    } else {
        RunResult::Pass
    }
}

#[must_use]
pub fn matrix_exit_code(report: &MatrixReport) -> i32 {
    if report.runs.is_empty() {
        return 2;
    }
    let differential_failed = report
        .differential
        .as_ref()
        .is_some_and(|differential| matches!(differential.status, DifferentialStatus::Fail));
    if differential_failed
        || report
            .runs
            .iter()
            .any(|run| matches!(run.result, RunResult::Fail))
    {
        1
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// Executor
// ---------------------------------------------------------------------------

pub struct NestedSmokeOptions {
    pub backends: Vec<NestedBackendKind>,
    pub jwm_binary: PathBuf,
    /// Explicit lifecycle client command; probes `CLIENT_CANDIDATES` if None.
    pub client: Option<Vec<String>>,
    /// Keep the private runtime/log directory even when the run passes.
    pub keep_artifacts: bool,
}

const POLL_INTERVAL: Duration = Duration::from_millis(150);
const IPC_IO_TIMEOUT: Duration = Duration::from_secs(5);
const SCENARIO_CONVERGENCE_TIMEOUT: Duration = Duration::from_secs(5);
/// Preserved log lines quoted into a failure detail; keeps the report bounded.
const LOG_TAIL_LINES: usize = 5;

pub fn run_nested_smoke(options: &NestedSmokeOptions) -> MatrixReport {
    let host = HostInfo {
        session_type: std::env::var("XDG_SESSION_TYPE").ok(),
        display: std::env::var("DISPLAY").ok(),
        wayland_display: std::env::var("WAYLAND_DISPLAY").ok(),
        jwm_binary: options.jwm_binary.display().to_string(),
    };
    let mut runs: Vec<RunReport> = options
        .backends
        .iter()
        .map(|kind| run_backend(*kind, options))
        .collect();
    compare_wayland_policy(&mut runs);
    let differential = differential_outcome(&runs);
    MatrixReport {
        schema_version: NESTED_SMOKE_SCHEMA_VERSION,
        generated_unix_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis())
            .unwrap_or_default(),
        host,
        runs,
        differential,
    }
}

struct RunContext {
    kind: NestedBackendKind,
    runtime_dir: PathBuf,
    child: Option<Child>,
    log_path: PathBuf,
    /// The private Xephyr server hosting an X11-transport run.
    xephyr: Option<Child>,
    /// `DISPLAY` value of that Xephyr server (e.g. `:91`).
    nested_x11_display: Option<String>,
    /// Advisory reservation preventing concurrent smoke runs from choosing the
    /// same explicitly empty X11 display slot.
    xephyr_display_guard: Option<fs::File>,
}

impl RunContext {
    fn socket_path(&self) -> PathBuf {
        self.runtime_dir.join("jwm-ipc.sock")
    }

    fn log_tail(&self) -> String {
        log_tail(&self.log_path, LOG_TAIL_LINES)
    }
}

fn run_backend(kind: NestedBackendKind, options: &NestedSmokeOptions) -> RunReport {
    let mut steps: Vec<StepReport> = Vec::with_capacity(MATRIX.len());
    let mut context = match prepare_run_context(kind, options) {
        Ok(context) => context,
        Err(error) => {
            steps.push(StepReport {
                name: "startup",
                status: StepStatus::Fail,
                required: true,
                duration_ms: 0,
                detail: error.to_string(),
                action: Some(
                    "verify the jwm binary path and that /tmp is writable, then re-run \
                     `jwm-tool nested-smoke`"
                        .to_string(),
                ),
            });
            fill_not_run(&mut steps);
            return finish_run(kind, steps, None, None, options.keep_artifacts);
        }
    };

    let mut aborted = false;
    let mut scenario: Option<Vec<serde_json::Value>> = None;
    for spec in MATRIX {
        if spec.name == "clean_shutdown" {
            // Shutdown always runs so a crashed step never leaks the child.
            steps.push(run_shutdown_step(spec, &mut context));
            continue;
        }
        if aborted {
            steps.push(StepReport {
                name: spec.name,
                status: StepStatus::NotRun,
                required: spec.required,
                duration_ms: 0,
                detail: "skipped after an earlier required step failed".to_string(),
                action: None,
            });
            continue;
        }
        let report = match spec.name {
            "startup" => run_startup_step(spec, &mut context),
            "ipc_health" => run_ipc_health_step(spec, &context),
            "config_reload" => run_config_reload_step(spec, &context),
            "compositor_toggle_cycle" => run_compositor_toggle_cycle_step(spec, &context, options),
            "window_lifecycle" => run_window_lifecycle_step(spec, &context, options),
            "screenshot_capture" => run_screenshot_step(spec, &context),
            "policy_scenario" => {
                let (report, snapshots) = run_policy_scenario_step(spec, &context, options);
                scenario = snapshots;
                report
            }
            other => StepReport {
                name: spec.name,
                status: StepStatus::Fail,
                required: spec.required,
                duration_ms: 0,
                detail: format!("unknown step '{other}' in matrix"),
                action: Some("update the executor to cover every MATRIX entry".to_string()),
            },
        };
        let failed_required = spec.required && matches!(report.status, StepStatus::Fail);
        steps.push(report);
        if failed_required {
            aborted = true;
        }
    }

    let artifacts = Some(context.runtime_dir.clone());
    // Belt and braces: never leave a child behind, whatever the steps did.
    kill_child(&mut context);
    finish_run(kind, steps, scenario, artifacts, options.keep_artifacts)
}

fn finish_run(
    kind: NestedBackendKind,
    steps: Vec<StepReport>,
    scenario: Option<Vec<serde_json::Value>>,
    artifacts: Option<PathBuf>,
    keep_artifacts: bool,
) -> RunReport {
    let result = run_result(&steps);
    let artifacts_dir = match (&artifacts, result, keep_artifacts) {
        (Some(dir), RunResult::Fail, _) | (Some(dir), _, true) => Some(dir.display().to_string()),
        (Some(dir), RunResult::Pass, false) => {
            let _ = fs::remove_dir_all(dir);
            None
        }
        (None, _, _) => None,
    };
    RunReport {
        backend: kind,
        result,
        artifacts_dir,
        steps,
        scenario,
    }
}

fn fill_not_run(steps: &mut Vec<StepReport>) {
    for spec in MATRIX.iter().skip(steps.len()) {
        steps.push(StepReport {
            name: spec.name,
            status: StepStatus::NotRun,
            required: spec.required,
            duration_ms: 0,
            detail: "not run".to_string(),
            action: None,
        });
    }
}

/// Use the same application-only desktop for each policy comparison.
/// Installed panels and their hover sensors are managed windows on some
/// backends. Starting those asynchronously races the measured client set.
/// Keep the normal commands and snapshot comparison intact, including the
/// togglebar stage, and write only inside this smoke run's private config.
fn write_scenario_config(runtime: &Path, family: NestedFamily) -> io::Result<()> {
    let name = match family {
        NestedFamily::Wayland => "config_wayland.toml",
        NestedFamily::X11 => "config_x11.toml",
    };
    let path = runtime.join("config/jwm").join(name);
    jwm::config::Config::generate_template(&path).map_err(io::Error::other)?;
    let mut config: jwm::config::TomlConfig =
        toml::from_str(&fs::read_to_string(&path)?).map_err(io::Error::other)?;
    config.desktop_shell.get_or_insert_default().enabled = false;
    config.status_bar.show_bar = false;
    config.status_bar.name.clear();
    fs::write(
        path,
        toml::to_string_pretty(&config).map_err(io::Error::other)?,
    )
}

fn prepare_run_context(
    kind: NestedBackendKind,
    options: &NestedSmokeOptions,
) -> io::Result<RunContext> {
    let runtime_dir = create_private_runtime_dir(kind)?;
    if let Err(error) = write_scenario_config(&runtime_dir, kind.family()) {
        let _ = fs::remove_dir_all(&runtime_dir);
        return Err(error);
    }
    let log_path = runtime_dir.join("jwm.log");
    let log_file = match fs::File::create(&log_path) {
        Ok(file) => file,
        Err(error) => {
            let _ = fs::remove_dir_all(&runtime_dir);
            return Err(error);
        }
    };
    let log_stdout = match log_file.try_clone() {
        Ok(file) => file,
        Err(error) => {
            let _ = fs::remove_dir_all(&runtime_dir);
            return Err(error);
        }
    };
    let (xephyr, nested_x11_display, xephyr_display_guard) = if kind.family() == NestedFamily::X11 {
        match spawn_xephyr(&runtime_dir) {
            Ok((child, display, guard)) => (Some(child), Some(display), Some(guard)),
            Err(error) => {
                let _ = fs::remove_dir_all(&runtime_dir);
                return Err(error);
            }
        }
    } else {
        (None, None, None)
    };
    let (set, remove) = child_env_overrides(
        kind,
        &runtime_dir,
        std::env::var("XDG_RUNTIME_DIR").ok().as_deref(),
        std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
        nested_x11_display.as_deref(),
    );
    let mut command = Command::new(&options.jwm_binary);
    command
        .stdin(Stdio::null())
        .stdout(log_stdout)
        .stderr(log_file)
        .env("RUST_LOG", "info");
    for (key, value) in set {
        command.env(key, value);
    }
    for key in remove {
        command.env_remove(key);
    }
    let child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            if let Some(mut xephyr) = xephyr {
                terminate_xephyr(&mut xephyr);
            }
            let _ = fs::remove_dir_all(&runtime_dir);
            return Err(io::Error::new(
                error.kind(),
                format!("could not launch {}: {error}", options.jwm_binary.display()),
            ));
        }
    };
    Ok(RunContext {
        kind,
        runtime_dir,
        child: Some(child),
        log_path,
        xephyr,
        nested_x11_display,
        xephyr_display_guard,
    })
}

const XEPHYR_SCREEN: &str = "1280x800";
const XEPHYR_START_TIMEOUT: Duration = Duration::from_secs(5);
const XEPHYR_TERM_TIMEOUT: Duration = Duration::from_secs(1);

/// Boot a private Xephyr server and wait (bounded) for it to report readiness
/// through our private pipe. We explicitly select a display whose lock and
/// socket are absent while holding a JWM advisory reservation: Xorg never sees
/// or attempts to reclaim a pre-existing cross-namespace lock.
fn spawn_xephyr(runtime_dir: &Path) -> io::Result<(Child, String, fs::File)> {
    let Some((number, guard)) = reserve_x11_display() else {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "no conservatively free X display number in :80..=:99 for Xephyr",
        ));
    };
    let display = format!(":{number}");
    let (display_read, display_write) =
        nix::unistd::pipe2(nix::fcntl::OFlag::O_NONBLOCK).map_err(io::Error::from)?;
    let display_fd = display_write.as_raw_fd().to_string();
    let log = fs::File::create(runtime_dir.join("xephyr.log"))?;
    let mut child = Command::new("Xephyr")
        .arg(&display)
        .args(["-displayfd", &display_fd])
        .args(["-screen", XEPHYR_SCREEN, "-nolisten", "tcp"])
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
        .map_err(|error| {
            io::Error::new(error.kind(), format!("could not launch Xephyr: {error}"))
        })?;
    // Only the exec'd Xephyr retains the write end. EOF therefore means that
    // exact child exited or closed its readiness channel without succeeding.
    drop(display_write);
    let mut display_read = fs::File::from(display_read);
    let mut output = Vec::with_capacity(16);
    let deadline = Instant::now() + XEPHYR_START_TIMEOUT;
    while Instant::now() < deadline {
        let mut chunk = [0u8; 16];
        let mut reached_eof = false;
        loop {
            match display_read.read(&mut chunk) {
                Ok(0) => {
                    reached_eof = true;
                    break;
                }
                Ok(count) => {
                    output.extend_from_slice(&chunk[..count]);
                    if output.len() > 32 {
                        terminate_xephyr(&mut child);
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Xephyr returned an oversized -displayfd response",
                        ));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => {
                    terminate_xephyr(&mut child);
                    return Err(io::Error::new(
                        error.kind(),
                        format!("could not read Xephyr -displayfd response: {error}"),
                    ));
                }
            }
        }
        match parse_displayfd_output(&output) {
            Ok(Some(reported)) if reported == number => return Ok((child, display, guard)),
            Ok(Some(reported)) => {
                terminate_xephyr(&mut child);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "Xephyr reported display :{reported}, expected reserved display :{number}"
                    ),
                ));
            }
            Ok(None) => {}
            Err(error) => {
                terminate_xephyr(&mut child);
                return Err(error);
            }
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(io::Error::other(format!(
                "Xephyr exited during startup ({status}); see xephyr.log"
            )));
        }
        if reached_eof {
            terminate_xephyr(&mut child);
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Xephyr closed -displayfd without reporting a display; see xephyr.log",
            ));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    terminate_xephyr(&mut child);
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("Xephyr did not report a display within {XEPHYR_START_TIMEOUT:?}"),
    ))
}

/// Reserve the first display whose standard X lock and socket are both absent.
/// A persistent, per-slot advisory guard serializes cooperating smoke runs;
/// the guard file itself is never unlinked, avoiding another shared-path race.
fn reserve_x11_display() -> Option<(u32, fs::File)> {
    for number in 80..=99 {
        let guard_path = PathBuf::from(format!("/tmp/.jwm-nested-smoke-X{number}.guard"));
        let Some(guard) = try_lock_display_guard(&guard_path) else {
            continue;
        };
        let lock = PathBuf::from(format!("/tmp/.X{number}-lock"));
        let socket = PathBuf::from(format!("/tmp/.X11-unix/X{number}"));
        if artifacts_are_absent(&lock, &socket) {
            return Some((number, guard));
        }
    }
    None
}

fn try_lock_display_guard(path: &Path) -> Option<fs::File> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return None;
    }
    let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    locked.then_some(file)
}

/// Treat every object and every inspection error as occupied. In particular,
/// a broken symlink must not look like a free X lock or socket.
fn artifacts_are_absent(lock: &Path, socket: &Path) -> bool {
    [lock, socket].into_iter().all(|path| {
        matches!(
            fs::symlink_metadata(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound
        )
    })
}

fn parse_displayfd_output(bytes: &[u8]) -> io::Result<Option<u32>> {
    let Some(line_end) = bytes.iter().position(|byte| *byte == b'\n') else {
        return Ok(None);
    };
    if bytes[line_end + 1..]
        .iter()
        .any(|byte| !byte.is_ascii_whitespace())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Xephyr returned trailing data after its -displayfd response",
        ));
    }
    let line = std::str::from_utf8(&bytes[..line_end]).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Xephyr returned non-UTF-8 -displayfd data: {error}"),
        )
    })?;
    let number = line.trim().parse::<u32>().map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Xephyr returned an invalid display number {line:?}: {error}"),
        )
    })?;
    Ok(Some(number))
}

/// Ask Xephyr to shut down cleanly so Xorg removes its own lock and socket.
/// If it ignores SIGTERM, fall back to `Child::kill`; never unlink shared X11
/// paths ourselves because pathname/PID checks cannot close namespace/TOCTOU
/// races against another server.
fn terminate_xephyr(child: &mut Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    if let Ok(raw_pid) = i32::try_from(child.id()) {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(raw_pid),
            nix::sys::signal::Signal::SIGTERM,
        );
        let deadline = Instant::now() + XEPHYR_TERM_TIMEOUT;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(POLL_INTERVAL),
                Err(_) => break,
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn create_private_runtime_dir(kind: NestedBackendKind) -> io::Result<PathBuf> {
    let base = std::env::temp_dir();
    for attempt in 0..64u32 {
        let candidate = base.join(format!(
            "jwm-nested-smoke-{}-{}-{attempt}",
            kind.label(),
            std::process::id()
        ));
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(&candidate) {
            Ok(()) => {
                // A pre-existing path was skipped; make sure ours is private.
                fs::set_permissions(&candidate, fs::Permissions::from_mode(0o700))?;
                // The config watcher needs its parent to exist at startup;
                // create every private XDG/home root before launching jwm.
                // Keeping all of them below the retained artifact directory
                // also makes any unexpected writes inspectable on failure.
                for relative in ["config/jwm", "state", "cache", "data", "home"] {
                    if let Err(error) = fs::create_dir_all(candidate.join(relative)) {
                        let _ = fs::remove_dir_all(&candidate);
                        return Err(error);
                    }
                }
                return Ok(candidate);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a fresh private runtime directory",
    ))
}

// --- IPC plumbing ----------------------------------------------------------

fn ipc_roundtrip(socket: &Path, request: &serde_json::Value) -> Result<serde_json::Value, String> {
    let stream = jwm::ipc_connection::connect(socket, IPC_IO_TIMEOUT)
        .map_err(|error| format!("connect {socket:?}: {error}"))?;
    ipc_exchange(stream, request, IPC_IO_TIMEOUT)
}

fn ipc_exchange(
    mut stream: UnixStream,
    request: &serde_json::Value,
    budget: Duration,
) -> Result<serde_json::Value, String> {
    // Connection and exchange each have a finite budget. Within the exchange,
    // partial writes and reads cannot renew the absolute frame deadline.
    let deadline = Instant::now() + budget;
    let mut line = request.to_string();
    line.push('\n');
    jwm::ipc_connection::write_all_with_timeout(&mut stream, line.as_bytes(), budget)
        .map_err(|error| format!("send request: {error}"))?;
    let mut reader = crate::IpcLineReader::new(stream);
    let response = reader
        .read_line_until(deadline)
        .map_err(|error| format!("read response: {error}"))?;
    serde_json::from_str(&response).map_err(|error| format!("parse response: {error}"))
}

#[cfg(test)]
mod ipc_deadline_tests {
    use super::*;
    use std::io::Write;
    use std::thread;

    fn response(bytes: &'static [u8]) -> Result<serde_json::Value, String> {
        let (client, mut server) = UnixStream::pair().unwrap();
        let peer = thread::spawn(move || {
            let mut request = [0; 1024];
            let _ = server.read(&mut request);
            server.write_all(bytes).unwrap();
        });
        let result = ipc_exchange(
            client,
            &serde_json::json!({"query":"get_status"}),
            Duration::from_secs(1),
        );
        peer.join().unwrap();
        result
    }

    #[test]
    fn nested_ipc_requires_complete_frame_even_when_eof_json_is_valid() {
        assert!(response(b"{\"success\":true}").is_err());
        assert_eq!(response(b"{\"success\":true}\n").unwrap()["success"], true);
    }

    #[test]
    fn nested_ipc_trickling_response_cannot_extend_frame_budget() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let peer = thread::spawn(move || {
            let mut request = [0; 1024];
            let _ = server.read(&mut request);
            for _ in 0..30 {
                if server.write_all(b" ").is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        });
        let started = Instant::now();
        let result = ipc_exchange(
            client,
            &serde_json::json!({"query":"get_status"}),
            Duration::from_millis(80),
        );
        let elapsed = started.elapsed();
        peer.join().unwrap();
        assert!(result.is_err());
        assert!(elapsed < Duration::from_millis(500), "elapsed: {elapsed:?}");
    }
}

fn ipc_command(socket: &Path, name: &str) -> Result<serde_json::Value, String> {
    let response = ipc_roundtrip(socket, &serde_json::json!({ "command": name }))?;
    expect_success(name, response)
}

fn ipc_query(socket: &Path, name: &str) -> Result<serde_json::Value, String> {
    let response = ipc_roundtrip(socket, &serde_json::json!({ "query": name }))?;
    expect_success(name, response)
}

fn expect_success(name: &str, response: serde_json::Value) -> Result<serde_json::Value, String> {
    if response["success"].as_bool() == Some(true) {
        Ok(response)
    } else {
        Err(format!("{name} rejected: {response}"))
    }
}

fn window_count(socket: &Path) -> Result<usize, String> {
    let response = ipc_query(socket, "get_windows")?;
    response["data"]
        .as_array()
        .map(Vec::len)
        .ok_or_else(|| format!("get_windows returned a non-array payload: {response}"))
}

fn blur_health_summary(response: &serde_json::Value) -> Result<String, String> {
    let data = response
        .get("data")
        .ok_or_else(|| format!("get_blur_status omitted data: {response}"))?;
    let strength = data
        .get("current_strength")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| format!("get_blur_status omitted current_strength: {response}"))?;
    let temporal = data
        .get("temporal_enabled")
        .and_then(serde_json::Value::as_bool)
        .ok_or_else(|| format!("get_blur_status omitted temporal_enabled: {response}"))?;
    Ok(format!(
        "blur strength: {strength}, temporal: {}",
        if temporal { "enabled" } else { "disabled" }
    ))
}

// --- Steps -----------------------------------------------------------------

fn run_startup_step(spec: &StepSpec, context: &mut RunContext) -> StepReport {
    let started = Instant::now();
    let deadline = started + spec.timeout;
    let socket = context.socket_path();
    loop {
        if socket.exists() && ipc_query(&socket, "get_version").is_ok() {
            return StepReport {
                name: spec.name,
                status: StepStatus::Pass,
                required: spec.required,
                duration_ms: elapsed_ms(started),
                detail: format!("IPC socket answered after {} ms", elapsed_ms(started)),
                action: None,
            };
        }
        if let Some(child) = context.child.as_mut()
            && let Ok(Some(status)) = child.try_wait()
        {
            context.child = None;
            return StepReport {
                name: spec.name,
                status: StepStatus::Fail,
                required: spec.required,
                duration_ms: elapsed_ms(started),
                detail: format!(
                    "jwm exited during startup ({status}); {}",
                    context.log_tail()
                ),
                action: Some(format!(
                    "inspect the preserved log at {}",
                    context.log_path.display()
                )),
            };
        }
        if Instant::now() >= deadline {
            return StepReport {
                name: spec.name,
                status: StepStatus::Fail,
                required: spec.required,
                duration_ms: elapsed_ms(started),
                detail: format!(
                    "IPC socket did not answer within {:?}; {}",
                    spec.timeout,
                    context.log_tail()
                ),
                action: Some(format!(
                    "inspect the preserved log at {}",
                    context.log_path.display()
                )),
            };
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn run_ipc_health_step(spec: &StepSpec, context: &RunContext) -> StepReport {
    let started = Instant::now();
    let socket = context.socket_path();
    match ipc_query(&socket, "get_status") {
        Ok(response) => {
            let health = response["data"]["health"]["status"]
                .as_str()
                .unwrap_or("missing")
                .to_string();
            let failed = health == "missing" || health == "error";
            // `get_metrics.renderer_api` exists only for a live X11
            // compositor; the WM-only fallback has just window/monitor/tag
            // counts. Require the adjacent blur diagnostic in the live case,
            // while preserving smoke coverage on hosts where no compositor
            // graphics API is available.
            let compositor_diagnostics_active =
                if context.kind.family() == NestedFamily::X11 && !failed {
                    match ipc_query(&socket, "get_metrics") {
                        Ok(metrics) => metrics["data"]["renderer_api"].is_string(),
                        Err(error) => {
                            return step_fail(
                                spec,
                                started,
                                format!("X11 compositor metrics diagnostic failed: {error}"),
                                context,
                            );
                        }
                    }
                } else {
                    false
                };
            let blur = if context.kind.family() == NestedFamily::X11
                && compositor_diagnostics_active
                && !failed
            {
                match ipc_query(&socket, "get_blur_status")
                    .and_then(|response| blur_health_summary(&response))
                {
                    Ok(summary) => Some(summary),
                    Err(error) => {
                        return step_fail(
                            spec,
                            started,
                            format!("X11 compositor blur diagnostic failed: {error}"),
                            context,
                        );
                    }
                }
            } else {
                None
            };
            StepReport {
                name: spec.name,
                status: if failed {
                    StepStatus::Fail
                } else {
                    StepStatus::Pass
                },
                required: spec.required,
                duration_ms: elapsed_ms(started),
                detail: blur.map_or_else(
                    || format!("health status: {health}"),
                    |blur| format!("health status: {health}; {blur}"),
                ),
                action: failed.then(|| {
                    format!(
                        "run `jwm-tool health --json` against {} for the failing reasons",
                        context.runtime_dir.display()
                    )
                }),
            }
        }
        Err(error) => step_fail(spec, started, error, context),
    }
}

fn run_config_reload_step(spec: &StepSpec, context: &RunContext) -> StepReport {
    let started = Instant::now();
    let socket = context.socket_path();
    match ipc_command(&socket, "reload_config") {
        Ok(_) => StepReport {
            name: spec.name,
            status: StepStatus::Pass,
            required: spec.required,
            duration_ms: elapsed_ms(started),
            detail: "reload_config acknowledged".to_string(),
            action: None,
        },
        Err(error) => step_fail(spec, started, error, context),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CompositorTransitionObservation {
    attempts: u64,
    last_requested_active: Option<bool>,
    last_attempt_unix_ms: Option<u64>,
    last_success: Option<bool>,
    last_error_present: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CompositorRuntimeStatus {
    active: bool,
    configured: bool,
    temporary: bool,
    transition: CompositorTransitionObservation,
}

fn parse_compositor_runtime_status(
    response: &serde_json::Value,
) -> Result<CompositorRuntimeStatus, String> {
    let data = response
        .get("data")
        .ok_or_else(|| format!("get_status omitted data: {response}"))?;
    let required_bool = |name: &str| {
        data.get(name)
            .and_then(serde_json::Value::as_bool)
            .ok_or_else(|| format!("get_status omitted boolean {name}: {response}"))
    };
    let transition = data
        .get("compositor_transition")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| format!("get_status omitted compositor_transition: {response}"))?;
    let optional_bool = |name: &str| {
        let value = transition
            .get(name)
            .ok_or_else(|| format!("compositor_transition omitted {name}: {response}"))?;
        if value.is_null() {
            Ok(None)
        } else {
            value.as_bool().map(Some).ok_or_else(|| {
                format!("compositor_transition {name} is neither boolean nor null: {response}")
            })
        }
    };
    let last_attempt = transition
        .get("last_attempt_unix_ms")
        .ok_or_else(|| format!("compositor_transition omitted last_attempt_unix_ms: {response}"))?;
    let last_attempt_unix_ms = if last_attempt.is_null() {
        None
    } else {
        Some(last_attempt.as_u64().ok_or_else(|| {
            format!("compositor_transition last_attempt_unix_ms is invalid: {response}")
        })?)
    };
    let last_error = transition
        .get("last_error")
        .ok_or_else(|| format!("compositor_transition omitted last_error: {response}"))?;
    if !last_error.is_null() && !last_error.is_string() {
        return Err(format!(
            "compositor_transition last_error is neither string nor null: {response}"
        ));
    }
    Ok(CompositorRuntimeStatus {
        active: required_bool("compositor_active")?,
        configured: required_bool("compositor_configured")?,
        temporary: required_bool("compositor_temporary")?,
        transition: CompositorTransitionObservation {
            attempts: transition
                .get("attempts")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| format!("compositor_transition omitted u64 attempts: {response}"))?,
            last_requested_active: optional_bool("last_requested_active")?,
            last_attempt_unix_ms,
            last_success: optional_bool("last_success")?,
            last_error_present: !last_error.is_null(),
        },
    })
}

fn query_compositor_runtime_status(socket: &Path) -> Result<CompositorRuntimeStatus, String> {
    ipc_query(socket, "get_status").and_then(|response| parse_compositor_runtime_status(&response))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ToggleWindow {
    /// Stable JWM-internal identifier used by IPC.
    id: u64,
    /// Raw X11 XID discovered independently from the Xephyr root tree.
    x11_id: Option<u64>,
    geometry: WindowGeometry,
}

fn managed_window_ids(windows: &serde_json::Value) -> Result<HashSet<u64>, String> {
    let entries = windows
        .as_array()
        .ok_or("get_windows returned a non-array payload")?;
    entries
        .iter()
        .map(|window| {
            window["id"]
                .as_u64()
                .ok_or_else(|| format!("managed window has no u64 id: {window}"))
        })
        .collect()
}

/// Pick one newly mapped, physically visible client. Prefer the focused
/// client when a toolkit maps more than one top-level window, otherwise use
/// the stable transport-local id ordering.
fn select_toggle_window(
    windows: &serde_json::Value,
    monitors: &serde_json::Value,
    baseline_ids: &HashSet<u64>,
) -> Result<ToggleWindow, String> {
    let entries = windows
        .as_array()
        .ok_or("get_windows returned a non-array payload")?;
    let mut candidates: Vec<(bool, ToggleWindow)> = entries
        .iter()
        .filter_map(|window| {
            let id = window["id"].as_u64()?;
            if baseline_ids.contains(&id) || window["is_minimized"].as_bool() != Some(false) {
                return None;
            }
            let geometry = window_geometry(window)?;
            geometry_intersects_monitor(geometry, monitors).then_some((
                window["is_focused"].as_bool() == Some(true),
                ToggleWindow {
                    id,
                    x11_id: None,
                    geometry,
                },
            ))
        })
        .collect();
    candidates.sort_by_key(|(focused, window)| (!*focused, window.id));
    candidates
        .first()
        .map(|(_, window)| *window)
        .ok_or("no newly mapped, non-minimized window intersects a live monitor".to_string())
}

fn wait_for_toggle_window(
    socket: &Path,
    deadline: Instant,
    baseline_ids: &HashSet<u64>,
) -> Result<ToggleWindow, String> {
    let mut previous = None;
    loop {
        let windows = ipc_query(socket, "get_windows")?;
        let monitors = ipc_query(socket, "get_monitors")?;
        let rejection =
            match select_toggle_window(&windows["data"], &monitors["data"], baseline_ids) {
                Ok(window) if previous == Some(window) => return Ok(window),
                Ok(window) => {
                    previous = Some(window);
                    format!(
                        "window 0x{:x} at {:?} was observed only once",
                        window.id, window.geometry
                    )
                }
                Err(error) => {
                    previous = None;
                    error
                }
            };
        if Instant::now() >= deadline {
            return Err(format!(
                "toggle-cycle client did not stabilize before the phase deadline: {rejection}"
            ));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn toggle_window_is_unchanged_and_visible(
    windows: &serde_json::Value,
    monitors: &serde_json::Value,
    target: ToggleWindow,
) -> bool {
    let Some(window) = window_by_id(windows, target.id) else {
        return false;
    };
    let Some(geometry) = window_geometry(window) else {
        return false;
    };
    window["is_minimized"].as_bool() == Some(false)
        && geometry == target.geometry
        && geometry_intersects_monitor(geometry, monitors)
}

fn wait_for_child_exit(
    child: &mut Child,
    deadline: Instant,
    command: &str,
) -> Result<std::process::ExitStatus, String> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL_INTERVAL),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{command} exceeded the compositor phase deadline"));
            }
            Err(error) => return Err(format!("wait for {command}: {error}")),
        }
    }
}

fn wait_for_capture_success(
    child: &mut Child,
    deadline: Instant,
    command: &str,
) -> Result<(), String> {
    let status = wait_for_child_exit(child, deadline, command)?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{command} failed: {status}"))
    }
}

fn run_xwininfo(
    context: &RunContext,
    arguments: &[&str],
    deadline: Instant,
    stem: &str,
) -> Result<String, String> {
    let display = context
        .nested_x11_display
        .as_deref()
        .ok_or("no nested Xephyr display recorded for physical window validation")?;
    let info_path = context.runtime_dir.join(format!("{stem}.xwininfo"));
    let error_path = context.runtime_dir.join(format!("{stem}.xwininfo.stderr"));
    let info_file = fs::File::create(&info_path)
        .map_err(|error| format!("create xwininfo observation: {error}"))?;
    let error_file = fs::File::create(&error_path)
        .map_err(|error| format!("create xwininfo error log: {error}"))?;
    let mut xwininfo = Command::new("xwininfo")
        .args(["-display", display])
        .args(arguments)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(info_file)
        .stderr(error_file)
        .spawn()
        .map_err(|error| format!("spawn xwininfo: {error}"))?;
    let status = wait_for_child_exit(&mut xwininfo, deadline, "xwininfo")?;
    if !status.success() {
        let detail = fs::read_to_string(&error_path)
            .unwrap_or_default()
            .trim()
            .to_string();
        return Err(if detail.is_empty() {
            format!("xwininfo exited with {status}")
        } else {
            format!("xwininfo exited with {status}: {detail}")
        });
    }
    fs::read_to_string(&info_path).map_err(|error| format!("read xwininfo observation: {error}"))
}

fn x11_tree_window_ids(context: &RunContext, deadline: Instant) -> Result<HashSet<u64>, String> {
    let tree = run_xwininfo(context, &["-root", "-tree"], deadline, "root-tree")?;
    Ok(tree
        .lines()
        .filter_map(|line| line.trim().split_whitespace().next())
        .filter_map(|token| token.strip_prefix("0x"))
        .filter_map(|hex| u64::from_str_radix(hex, 16).ok())
        .collect())
}

fn x11_window_geometry_and_map_state(
    context: &RunContext,
    x11_id: u64,
    deadline: Instant,
) -> Result<(WindowGeometry, bool), String> {
    let id = format!("0x{x11_id:x}");
    let info = run_xwininfo(context, &["-id", &id, "-stats"], deadline, "toggle-window")?;
    parse_xwininfo_observation(&info)
}

/// Resolve JWM's transport-independent ID to the raw XID without trusting
/// backend logs or implementation details: diff the Xephyr root tree and
/// require a stable, viewable window at the exact managed geometry.
fn resolve_toggle_window_x11_id(
    context: &RunContext,
    mut target: ToggleWindow,
    baseline_x11_ids: &HashSet<u64>,
    deadline: Instant,
) -> Result<ToggleWindow, String> {
    let mut previous = None;
    let mut rejection = "no new X11 window observed".to_string();
    while Instant::now() < deadline {
        let mut candidates = Vec::new();
        for x11_id in x11_tree_window_ids(context, deadline)? {
            if baseline_x11_ids.contains(&x11_id) {
                continue;
            }
            let probe_deadline = std::cmp::min(deadline, Instant::now() + Duration::from_secs(2));
            match x11_window_geometry_and_map_state(context, x11_id, probe_deadline) {
                Ok((geometry, true)) if geometry == target.geometry => candidates.push(x11_id),
                Ok((geometry, viewable)) => {
                    rejection = format!(
                        "new XID 0x{x11_id:x} had geometry {geometry:?}, viewable={viewable}"
                    );
                }
                Err(error) => rejection = format!("probe XID 0x{x11_id:x}: {error}"),
            }
        }
        candidates.sort_unstable();
        let candidate = candidates.first().copied();
        if candidate.is_some() && candidate == previous {
            target.x11_id = candidate;
            return Ok(target);
        }
        previous = candidate;
        if candidate.is_none() {
            previous = None;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    Err(format!(
        "could not resolve JWM window {} to a stable native XID: {rejection}",
        target.id
    ))
}

/// Observe the client independently through the X server. IPC state alone is
/// insufficient here: a broken Composite handoff can leave the model correct
/// while the real window is unmapped, moved, or backed by an all-black image.
fn observe_x11_server_window(
    context: &RunContext,
    target: ToggleWindow,
    deadline: Instant,
) -> Result<X11ServerWindowObservation, String> {
    let display = context
        .nested_x11_display
        .as_deref()
        .ok_or("no nested Xephyr display recorded for physical window validation")?;
    let x11_id = target
        .x11_id
        .ok_or("toggle-cycle target has no resolved native XID")?;
    let id = format!("0x{x11_id:x}");
    let (geometry, viewable) = x11_window_geometry_and_map_state(context, x11_id, deadline)?;

    let shot = context.runtime_dir.join("toggle-window.xwd");
    let _ = fs::remove_file(&shot);
    let mut xwd = Command::new("xwd")
        .args([
            "-display", display, "-id", &id, "-silent", "-nobdrs", "-out",
        ])
        .arg(&shot)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("spawn xwd: {error}"))?;
    let status = wait_for_child_exit(&mut xwd, deadline, "xwd")?;
    if !status.success() {
        return Err(format!("xwd exited with {status}"));
    }
    let bytes = fs::read(&shot).map_err(|error| format!("read xwd observation: {error}"))?;
    let (width, height, has_non_black_pixels) = xwd_window_pixels(&bytes)?;
    let captured_geometry = (
        i32::try_from(width).map_err(|_| "XWD width exceeded i32")?,
        i32::try_from(height).map_err(|_| "XWD height exceeded i32")?,
    );
    if captured_geometry != (geometry.w, geometry.h) {
        return Err(format!(
            "XWD geometry {captured_geometry:?} disagreed with xwininfo {}x{}",
            geometry.w, geometry.h
        ));
    }
    Ok(X11ServerWindowObservation {
        geometry,
        viewable,
        has_non_black_pixels,
    })
}

/// Wait for two consecutive observations of the requested compositor state.
/// When a client target is supplied, every observation also proves that the
/// same managed window remains non-minimized and unchanged in IPC, is
/// `IsViewable` at its exact server geometry, and still exposes non-black
/// pixels through XGetImage (`xwd`).
fn wait_for_compositor_phase(
    context: &RunContext,
    socket: &Path,
    deadline: Instant,
    expected_active: bool,
    expected_configured: bool,
    expected_attempts: u64,
    expect_completed_transition: bool,
    target: Option<ToggleWindow>,
) -> Result<(), String> {
    let mut consecutive = 0u8;
    loop {
        let status = query_compositor_runtime_status(socket)?;
        let (window_converged, physical_observation) = if let Some(target) = target {
            let windows = ipc_query(socket, "get_windows")?;
            let monitors = ipc_query(socket, "get_monitors")?;
            let logical =
                toggle_window_is_unchanged_and_visible(&windows["data"], &monitors["data"], target);
            match observe_x11_server_window(context, target, deadline) {
                Ok(physical) => (
                    logical
                        && physical.viewable
                        && physical.geometry == target.geometry
                        && physical.has_non_black_pixels,
                    format!("{physical:?}"),
                ),
                Err(error) => (false, format!("error={error}")),
            }
        } else {
            (true, "not-requested".to_string())
        };
        let converged = status.active == expected_active
            && status.configured == expected_configured
            && !status.temporary
            && status.transition.attempts == expected_attempts
            && (!expect_completed_transition
                || (status.transition.last_requested_active == Some(expected_active)
                    && status.transition.last_attempt_unix_ms.is_some()
                    && status.transition.last_success == Some(true)
                    && !status.transition.last_error_present))
            && window_converged;
        let observation = format!(
            "active={}, configured={}, temporary={}, transition={:?}, window_converged={window_converged}, physical={physical_observation}",
            status.active, status.configured, status.temporary, status.transition,
        );
        if converged {
            consecutive += 1;
            if consecutive >= 2 {
                return Ok(());
            }
        } else {
            consecutive = 0;
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "compositor did not converge to active={expected_active}, configured={expected_configured}, temporary=false, attempts={expected_attempts}: {observation}"
            ));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn restore_compositor_state(
    context: &RunContext,
    socket: &Path,
    configured: bool,
    desired_active: bool,
    deadline: Instant,
    target: Option<ToggleWindow>,
) -> Result<u64, String> {
    let status = query_compositor_runtime_status(socket)?;
    if status.active == desired_active && !status.temporary {
        return Ok(status.transition.attempts);
    }
    let expected_attempts = status
        .transition
        .attempts
        .checked_add(1)
        .ok_or("compositor transition attempt counter overflowed during state restoration")?;
    ipc_command(socket, "togglecompositor")?;
    wait_for_compositor_phase(
        context,
        socket,
        deadline,
        desired_active,
        configured,
        expected_attempts,
        true,
        target,
    )?;
    Ok(expected_attempts)
}

fn run_compositor_toggle_cycle_step(
    spec: &StepSpec,
    context: &RunContext,
    options: &NestedSmokeOptions,
) -> StepReport {
    let started = Instant::now();
    if context.kind.family() != NestedFamily::X11 {
        return StepReport {
            name: spec.name,
            status: StepStatus::Skip,
            required: spec.required,
            duration_ms: elapsed_ms(started),
            detail: "runtime compositor toggling applies to the X11 transports".to_string(),
            action: None,
        };
    }
    for command in ["xwininfo", "xwd"] {
        if !command_in_path(command) {
            return step_fail(
                spec,
                started,
                format!("{command} is required for physical X11 handoff validation"),
                context,
            );
        }
    }
    let Some(argv) = resolve_client_argv(context.kind, options) else {
        return StepReport {
            name: spec.name,
            status: StepStatus::Skip,
            required: spec.required,
            duration_ms: elapsed_ms(started),
            detail: format!(
                "no toggle-cycle client found (probed: {})",
                client_candidates(context.kind.family()).join(", ")
            ),
            action: None,
        };
    };
    let socket = context.socket_path();
    let deadline = started + spec.timeout;
    let initial = match query_compositor_runtime_status(&socket) {
        Ok(status) => status,
        Err(error) => return step_fail(spec, started, error, context),
    };
    if initial.temporary {
        return step_fail(
            spec,
            started,
            "get_status reported a temporary compositor lease without a system UI client"
                .to_string(),
            context,
        );
    }
    let configured = initial.configured;
    let baseline_attempts = initial.transition.attempts;
    let mut expected_attempts = baseline_attempts;
    let baseline_windows = match ipc_query(&socket, "get_windows")
        .and_then(|response| managed_window_ids(&response["data"]))
    {
        Ok(ids) => ids,
        Err(error) => return step_fail(spec, started, error, context),
    };
    let baseline_x11_ids = match x11_tree_window_ids(context, deadline) {
        Ok(ids) => ids,
        Err(error) => return step_fail(spec, started, error, context),
    };

    // The contract is explicitly OFF -> ON -> OFF. Normalize an initially
    // enabled session first while still retaining its configured target for
    // all subsequent assertions.
    if initial.active {
        let normalized = ipc_command(&socket, "togglecompositor").and_then(|_| {
            expected_attempts = expected_attempts
                .checked_add(1)
                .ok_or("compositor transition attempt counter overflowed")?;
            wait_for_compositor_phase(
                context,
                &socket,
                deadline,
                false,
                configured,
                expected_attempts,
                true,
                None,
            )
        });
        if let Err(error) = normalized {
            let restoration = restore_compositor_state(
                context,
                &socket,
                configured,
                initial.active,
                Instant::now() + Duration::from_secs(5),
                None,
            );
            return step_fail(
                spec,
                started,
                match restoration {
                    Ok(_) => format!("could not establish native OFF baseline: {error}"),
                    Err(restore_error) => format!(
                        "could not establish native OFF baseline: {error}; original compositor state restoration failed: {restore_error}"
                    ),
                },
                context,
            );
        }
    } else if let Err(error) = wait_for_compositor_phase(
        context,
        &socket,
        deadline,
        false,
        configured,
        expected_attempts,
        false,
        None,
    ) {
        return step_fail(spec, started, error, context);
    }

    let mut client = match spawn_nested_client(context.kind, &argv, context) {
        Ok(child) => child,
        Err(error) => {
            let restoration = restore_compositor_state(
                context,
                &socket,
                configured,
                initial.active,
                Instant::now() + Duration::from_secs(5),
                None,
            );
            let error = match restoration {
                Ok(_) => error,
                Err(restore_error) => {
                    format!(
                        "{error}; original compositor state restoration failed: {restore_error}"
                    )
                }
            };
            return step_fail(spec, started, error, context);
        }
    };
    let logical_target = match wait_for_toggle_window(&socket, deadline, &baseline_windows) {
        Ok(target) => target,
        Err(error) => {
            let _ = client.kill();
            let _ = client.wait();
            let restoration = restore_compositor_state(
                context,
                &socket,
                configured,
                initial.active,
                Instant::now() + Duration::from_secs(5),
                None,
            );
            let error = match restoration {
                Ok(_) => error,
                Err(restore_error) => {
                    format!(
                        "{error}; original compositor state restoration failed: {restore_error}"
                    )
                }
            };
            return step_fail(spec, started, error, context);
        }
    };
    let target =
        match resolve_toggle_window_x11_id(context, logical_target, &baseline_x11_ids, deadline) {
            Ok(target) => target,
            Err(error) => {
                let _ = client.kill();
                let _ = client.wait();
                let restoration = restore_compositor_state(
                    context,
                    &socket,
                    configured,
                    initial.active,
                    Instant::now() + Duration::from_secs(5),
                    None,
                );
                let error = match restoration {
                    Ok(_) => error,
                    Err(restore_error) => {
                        format!(
                            "{error}; original compositor state restoration failed: {restore_error}"
                        )
                    }
                };
                return step_fail(spec, started, error, context);
            }
        };

    let outcome = (|| {
        wait_for_compositor_phase(
            context,
            &socket,
            deadline,
            false,
            configured,
            expected_attempts,
            initial.active,
            Some(target),
        )?;
        for round in 1..=2 {
            for active in [true, false] {
                ipc_command(&socket, "togglecompositor").map_err(|error| {
                    format!(
                        "round {round} {} IPC failed: {error}",
                        if active { "OFF->ON" } else { "ON->OFF" }
                    )
                })?;
                expected_attempts = expected_attempts
                    .checked_add(1)
                    .ok_or("compositor transition attempt counter overflowed")?;
                wait_for_compositor_phase(
                    context,
                    &socket,
                    deadline,
                    active,
                    configured,
                    expected_attempts,
                    true,
                    Some(target),
                )
                .map_err(|error| {
                    format!(
                        "round {round} {} convergence failed: {error}",
                        if active { "OFF->ON" } else { "ON->OFF" }
                    )
                })?;
            }
        }
        Ok::<(), String>(())
    })();

    // Restore the exact pre-step runtime state on both success and failure so
    // later lifecycle/screenshot steps cannot inherit this diagnostic's
    // normalization choice. A successful restoration also advances the
    // expected telemetry count when the run originally started ON.
    let restoration_target = outcome.is_ok().then_some(target);
    let restoration = restore_compositor_state(
        context,
        &socket,
        configured,
        initial.active,
        Instant::now() + Duration::from_secs(5),
        restoration_target,
    );
    if let Ok(attempts) = &restoration {
        expected_attempts = *attempts;
    }
    let outcome = match (outcome, restoration) {
        (Ok(()), Ok(_)) => Ok(()),
        (Err(error), Ok(_)) | (Ok(()), Err(error)) => Err(error),
        (Err(error), Err(restore_error)) => Err(format!(
            "{error}; original compositor state restoration failed: {restore_error}"
        )),
    };

    // Close exactly the window we mapped before terminating the launcher
    // process. This also handles clients that fork away from their parent.
    let focused_target = ipc_roundtrip(
        &socket,
        &serde_json::json!({"command": "focus_window", "args": {"id": target.id}}),
    )
    .and_then(|response| expect_success("focus_window", response))
    .is_ok();
    // Never let a failed focus request turn the generic kill command into a
    // request against some unrelated fixture window.
    if focused_target {
        let _ = ipc_command(&socket, "killclient");
    }
    let _ = client.kill();
    let _ = client.wait();
    let cleanup_deadline = std::cmp::min(deadline, Instant::now() + Duration::from_secs(2));
    let cleanup = match poll_until(cleanup_deadline, || {
        let response = ipc_query(&socket, "get_windows")?;
        let windows = response["data"]
            .as_array()
            .ok_or_else(|| format!("get_windows returned a non-array payload: {response}"))?;
        Ok(!windows
            .iter()
            .any(|window| window["id"].as_u64() == Some(target.id)))
    }) {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!(
            "toggle-cycle window 0x{:x} survived cleanup",
            target.id
        )),
        Err(error) => Err(format!("toggle-cycle cleanup observation failed: {error}")),
    };
    let outcome = match (outcome, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(error), Err(cleanup_error)) => Err(format!("{error}; {cleanup_error}")),
    };

    match outcome {
        Ok(()) => StepReport {
            name: spec.name,
            status: StepStatus::Pass,
            required: spec.required,
            duration_ms: elapsed_ms(started),
            detail: format!(
                "2x OFF->ON->OFF converged and restored initial_active={} with configured={configured}, temporary=false, attempts={expected_attempts} (+{}), final transition successful/error-free; JWM window 0x{:x}/XID 0x{:x} stayed logically and physically visible at {:?}",
                initial.active,
                expected_attempts.saturating_sub(baseline_attempts),
                target.id,
                target.x11_id.unwrap_or_default(),
                target.geometry
            ),
            action: None,
        },
        Err(error) => step_fail(spec, started, error, context),
    }
}

/// Resolve the client command for a run: explicit override first, otherwise
/// the first present candidate for the session's display family.
fn resolve_client_argv(
    kind: NestedBackendKind,
    options: &NestedSmokeOptions,
) -> Option<Vec<String>> {
    match &options.client {
        Some(argv) if !argv.is_empty() => Some(argv.clone()),
        _ => client_candidates(kind.family())
            .iter()
            .find(|candidate| command_in_path(candidate))
            .map(|candidate| vec![(*candidate).to_string()]),
    }
}

/// Spawn a client into the nested session with the environment matching the
/// session's display family.
fn spawn_nested_client(
    kind: NestedBackendKind,
    argv: &[String],
    context: &RunContext,
) -> Result<Child, String> {
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("XDG_RUNTIME_DIR", &context.runtime_dir)
        // An inherited connection fd takes precedence over the private
        // WAYLAND_DISPLAY, even for a client with an explicit backend.
        .env_remove("WAYLAND_SOCKET");
    for (key, value) in private_user_env_overrides(&context.runtime_dir) {
        command.env(key, value);
    }
    match kind.family() {
        NestedFamily::Wayland => {
            let nested_socket = find_nested_wayland_socket(&context.runtime_dir)
                .ok_or("no nested wayland socket found in the private runtime directory")?;
            command
                .env("WAYLAND_DISPLAY", &nested_socket)
                .env("GDK_BACKEND", "wayland")
                .env("QT_QPA_PLATFORM", "wayland")
                .env("SDL_VIDEODRIVER", "wayland")
                .env_remove("DISPLAY");
        }
        NestedFamily::X11 => {
            let display = context
                .nested_x11_display
                .as_deref()
                .ok_or("no nested Xephyr display recorded for this run")?;
            command
                .env("DISPLAY", display)
                .env_remove("WAYLAND_DISPLAY");
        }
    }
    command
        .spawn()
        .map_err(|error| format!("spawn {argv:?}: {error}"))
}

/// A count decrease could mean a pre-existing window closed. Focus the new
/// identity, verify that focus was accepted, and wait for that identity to go.
fn close_lifecycle_window(socket: &Path, id: u64, deadline: Instant) -> Result<(), String> {
    let response = ipc_roundtrip(
        socket,
        &serde_json::json!({"command": "focus_window", "args": {"id": id}}),
    )?;
    expect_success("focus_window", response)?;
    if !poll_until(deadline, || {
        let response = ipc_query(socket, "get_windows")?;
        Ok(window_by_id(&response["data"], id)
            .is_some_and(|window| window["is_focused"].as_bool() == Some(true)))
    })? {
        return Err(format!(
            "lifecycle window {id} did not gain focus before the step deadline"
        ));
    }
    ipc_command(socket, "killclient")?;
    if poll_until(deadline, || {
        let response = ipc_query(socket, "get_windows")?;
        managed_window_ids(&response["data"]).map(|ids| !ids.contains(&id))
    })? {
        Ok(())
    } else {
        Err(format!(
            "lifecycle window {id} survived killclient until the step deadline"
        ))
    }
}

fn run_window_lifecycle_step(
    spec: &StepSpec,
    context: &RunContext,
    options: &NestedSmokeOptions,
) -> StepReport {
    let started = Instant::now();
    let deadline = started + spec.timeout;
    let socket = context.socket_path();
    let kind = context.kind;

    let Some(argv) = resolve_client_argv(kind, options) else {
        return StepReport {
            name: spec.name,
            status: StepStatus::Skip,
            required: spec.required,
            duration_ms: elapsed_ms(started),
            detail: format!(
                "no lifecycle client found (probed: {})",
                client_candidates(kind.family()).join(", ")
            ),
            action: None,
        };
    };

    let baseline = match ipc_query(&socket, "get_windows")
        .and_then(|response| managed_window_ids(&response["data"]))
    {
        Ok(ids) => ids,
        Err(error) => return step_fail(spec, started, error, context),
    };

    let mut client = match spawn_nested_client(kind, &argv, context) {
        Ok(child) => child,
        Err(error) => return step_fail(spec, started, error, context),
    };

    let outcome = wait_for_toggle_window(&socket, deadline, &baseline).and_then(|target| {
        close_lifecycle_window(&socket, target.id, deadline)?;
        Ok(format!(
            "{} mapped window {} and killclient removed that window",
            argv[0], target.id
        ))
    });
    // The client must never outlive the step, whatever happened above.
    let _ = client.kill();
    let _ = client.wait();

    match outcome {
        Ok(detail) => StepReport {
            name: spec.name,
            status: StepStatus::Pass,
            required: spec.required,
            duration_ms: elapsed_ms(started),
            detail,
            action: None,
        },
        Err(error) => step_fail(spec, started, error, context),
    }
}

fn run_screenshot_step(spec: &StepSpec, context: &RunContext) -> StepReport {
    if context.kind.family() == NestedFamily::X11 {
        return run_x11_screenshot_step(spec, context);
    }
    let started = Instant::now();
    let socket = context.socket_path();

    match ipc_query(&socket, "get_capture_status") {
        Ok(response) => {
            if response["data"]["screencopy"]["enabled"].as_bool() != Some(true) {
                return StepReport {
                    name: spec.name,
                    status: StepStatus::Skip,
                    required: spec.required,
                    duration_ms: elapsed_ms(started),
                    detail: "backend does not advertise wlr-screencopy; frame capture is \
                             only serviced on the DRM/KMS backend"
                        .to_string(),
                    action: None,
                };
            }
        }
        Err(error) => return step_fail(spec, started, error, context),
    }
    if !command_in_path("grim") {
        return StepReport {
            name: spec.name,
            status: StepStatus::Skip,
            required: spec.required,
            duration_ms: elapsed_ms(started),
            detail: "grim is not installed".to_string(),
            action: None,
        };
    }
    let Some(nested_socket) = find_nested_wayland_socket(&context.runtime_dir) else {
        return step_fail(
            spec,
            started,
            "no nested wayland socket found in the private runtime directory".to_string(),
            context,
        );
    };
    let shot = context.runtime_dir.join("smoke-shot.png");
    let mut command = Command::new("grim");
    command
        .arg(&shot)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("XDG_RUNTIME_DIR", &context.runtime_dir)
        .env("WAYLAND_DISPLAY", &nested_socket)
        .env_remove("WAYLAND_SOCKET")
        .env_remove("DISPLAY");
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return step_fail(spec, started, format!("spawn grim: {error}"), context),
    };
    if let Err(error) = wait_for_capture_success(&mut child, started + spec.timeout, "grim") {
        return step_fail(spec, started, error, context);
    }
    match super::read_bounded_regular_file(&shot, MAX_CAPTURE_FILE_BYTES) {
        Ok(bytes) if png_capture_valid(&bytes) => StepReport {
            name: spec.name,
            status: StepStatus::Pass,
            required: spec.required,
            duration_ms: elapsed_ms(started),
            detail: format!("grim wrote a valid PNG ({} bytes)", bytes.len()),
            action: None,
        },
        Ok(bytes) => step_fail(
            spec,
            started,
            format!("grim output is not a PNG ({} bytes)", bytes.len()),
            context,
        ),
        Err(error) => step_fail(
            spec,
            started,
            format!("grim wrote no file: {error}"),
            context,
        ),
    }
}

/// Capture the nested Xephyr root window with `xwd`; validates that the
/// nested X display is alive and produces readable pixels.
fn run_x11_screenshot_step(spec: &StepSpec, context: &RunContext) -> StepReport {
    let started = Instant::now();
    if !command_in_path("xwd") {
        return StepReport {
            name: spec.name,
            status: StepStatus::Skip,
            required: spec.required,
            duration_ms: elapsed_ms(started),
            detail: "xwd is not installed".to_string(),
            action: None,
        };
    }
    let Some(display) = context.nested_x11_display.as_deref() else {
        return step_fail(
            spec,
            started,
            "no nested Xephyr display recorded for this run".to_string(),
            context,
        );
    };
    let shot = context.runtime_dir.join("smoke-shot.xwd");
    let mut child = match Command::new("xwd")
        .args(["-root", "-silent", "-display", display, "-out"])
        .arg(&shot)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => return step_fail(spec, started, format!("spawn xwd: {error}"), context),
    };
    if let Err(error) = wait_for_capture_success(&mut child, started + spec.timeout, "xwd") {
        return step_fail(spec, started, error, context);
    }
    match super::read_bounded_regular_file(&shot, MAX_CAPTURE_FILE_BYTES) {
        Ok(bytes) if xwd_window_pixels(&bytes).is_ok() => StepReport {
            name: spec.name,
            status: StepStatus::Pass,
            required: spec.required,
            duration_ms: elapsed_ms(started),
            detail: format!(
                "xwd captured the nested root window ({} bytes)",
                bytes.len()
            ),
            action: None,
        },
        Ok(bytes) => step_fail(
            spec,
            started,
            format!("xwd output is not a valid dump ({} bytes)", bytes.len()),
            context,
        ),
        Err(error) => step_fail(
            spec,
            started,
            format!("xwd wrote no file: {error}"),
            context,
        ),
    }
}

/// Drive the fixed `SCENARIO_STAGES` sequence and capture a normalized
/// observable-state snapshot after each executed stage. All four backends
/// exercise the same convergence checks. Only the two Xephyr runs share the
/// client class and output size required for exact snapshot comparison.
///
/// Every `MapClient` stage spawns the *same* resolved client. A single
/// reliable client used N times keeps the managed set
/// deterministic: heterogeneous toolkit clients (xclock/xeyes via libXt)
/// race on transient startup windows, which leaks client-startup timing —
/// not a jwm policy difference — into the comparison.
fn run_policy_scenario_step(
    spec: &StepSpec,
    context: &RunContext,
    options: &NestedSmokeOptions,
) -> (StepReport, Option<Vec<serde_json::Value>>) {
    let started = Instant::now();
    let Some(argv) = resolve_client_argv(context.kind, options) else {
        return (
            StepReport {
                name: spec.name,
                status: StepStatus::Skip,
                required: spec.required,
                duration_ms: elapsed_ms(started),
                detail: format!(
                    "no scenario client found (probed: {})",
                    client_candidates(context.kind.family()).join(", ")
                ),
                action: None,
            },
            None,
        );
    };
    let deadline = started + spec.timeout;
    let socket = context.socket_path();

    let baseline = match window_count(&socket) {
        Ok(count) => count,
        Err(error) => return (step_fail(spec, started, error, context), None),
    };

    let mut clients: Vec<Child> = Vec::new();
    let outcome = drive_scenario(&socket, deadline, baseline, &argv, &mut clients, context);

    // No scenario client may outlive the step, whatever happened above.
    for client in &mut clients {
        let _ = client.kill();
        let _ = client.wait();
    }
    let _ = poll_until(deadline, || {
        window_count(&socket).map(|count| count <= baseline)
    });

    match outcome {
        Ok((snapshots, mapped)) => (
            StepReport {
                name: spec.name,
                status: StepStatus::Pass,
                required: spec.required,
                duration_ms: elapsed_ms(started),
                detail: format!(
                    "captured {} normalized snapshots across {} stages with {mapped}x {}",
                    snapshots.len(),
                    SCENARIO_STAGES.len(),
                    argv[0]
                ),
                action: None,
            },
            Some(snapshots),
        ),
        Err(error) => (step_fail(spec, started, error, context), None),
    }
}

/// Execute every stage, snapshotting after each one. `MapClient` stages all
/// spawn `argv`. Returns the snapshots and how many clients were mapped.
fn drive_scenario(
    socket: &Path,
    deadline: Instant,
    baseline: usize,
    argv: &[String],
    clients: &mut Vec<Child>,
    context: &RunContext,
) -> Result<(Vec<serde_json::Value>, usize), String> {
    let mut snapshots = Vec::with_capacity(scenario_snapshot_count());
    let mut mapped = 0usize;
    for (stage_index, stage) in SCENARIO_STAGES.iter().copied().enumerate() {
        match stage {
            ScenarioStage::MapClient => {
                let child = spawn_nested_client(context.kind, argv, context)?;
                clients.push(child);
                mapped += 1;
                let expected = baseline + mapped;
                match poll_until(convergence_deadline(deadline), || {
                    window_count(socket).map(|count| count >= expected)
                }) {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(format!(
                            "scenario client {} (#{mapped}) never mapped a window",
                            argv[0]
                        ));
                    }
                    Err(error) => return Err(error),
                }
                snapshots.push(settled_snapshot(
                    socket,
                    convergence_deadline(deadline),
                    &format!("stage {stage_index} map client #{mapped}"),
                )?);
            }
            ScenarioStage::Command(command, args) => {
                let args: serde_json::Value = serde_json::from_str(args)
                    .map_err(|error| format!("scenario args for {command}: {error}"))?;
                let request = serde_json::json!({ "command": command, "args": args });
                let response = ipc_roundtrip(socket, &request)?;
                expect_success(command, response)?;
                snapshots.push(settled_snapshot(
                    socket,
                    convergence_deadline(deadline),
                    &format!("stage {stage_index} command {command}"),
                )?);
            }
            ScenarioStage::WindowMode(mode) => {
                let before = read_scenario_observation(socket)?;
                let target = select_focused_target(&before.windows, &before.monitors)?;
                if !window_mode_converged(&before.windows, &before.monitors, target.id, mode, false)
                {
                    return Err(format!(
                        "window {} has an unexpected initial state for {mode:?}",
                        target.id
                    ));
                }
                for enabled in [true, false] {
                    ipc_command(socket, mode.command())?;
                    snapshots.push(settled_snapshot_where(
                        socket,
                        convergence_deadline(deadline),
                        &format!(
                            "stage {stage_index} window {} {mode:?}={enabled}",
                            target.id
                        ),
                        |state| {
                            window_mode_converged(
                                &state.windows,
                                &state.monitors,
                                target.id,
                                mode,
                                enabled,
                            )
                        },
                    )?);
                }
            }
            ScenarioStage::MinimizeRestoreFocus => {
                let (target, siblings_before) =
                    wait_for_stable_minimize_target(socket, convergence_deadline(deadline))?;

                ipc_command(socket, "minimize")?;
                snapshots.push(settled_snapshot_where(
                    socket,
                    convergence_deadline(deadline),
                    &format!("stage {stage_index} minimize window {}", target.id),
                    |state| minimized_target_converged(&state.windows, &state.monitors, target),
                )?);

                let request = serde_json::json!({
                    "command": "focus_window",
                    "args": {"id": target.id},
                });
                let response = ipc_roundtrip(socket, &request)?;
                expect_success("focus_window", response)?;
                snapshots.push(settled_snapshot_where(
                    socket,
                    convergence_deadline(deadline),
                    &format!("stage {stage_index} restore/focus window {}", target.id),
                    |state| {
                        restored_layout_converged(
                            &state.windows,
                            &state.monitors,
                            target,
                            &siblings_before,
                        )
                    },
                )?);
            }
        }
    }
    Ok((snapshots, mapped))
}

struct ScenarioObservation {
    windows: serde_json::Value,
    workspaces: serde_json::Value,
    monitors: serde_json::Value,
}

impl ScenarioObservation {
    fn normalized(&self) -> serde_json::Value {
        normalize_observable_state(&self.windows, &self.workspaces)
    }
}

fn convergence_deadline(overall_deadline: Instant) -> Instant {
    std::cmp::min(
        overall_deadline,
        Instant::now() + SCENARIO_CONVERGENCE_TIMEOUT,
    )
}

/// The minimize target plus the layout around it, both observed identically
/// twice in a row.
fn wait_for_stable_minimize_target(
    socket: &Path,
    deadline: Instant,
) -> Result<(FocusedTarget, Vec<(u64, WindowGeometry)>), String> {
    let mut previous = None;
    loop {
        let state = read_scenario_observation(socket)?;
        let rejection = match select_focused_target(&state.windows, &state.monitors) {
            Ok(target) => {
                let observed = (target, layout_siblings(&state.windows, target.id));
                if previous.as_ref() == Some(&observed) {
                    return Ok(observed);
                }
                previous = Some(observed);
                format!("window {} was observed only once", target.id)
            }
            Err(error) => {
                previous = None;
                error
            }
        };
        if Instant::now() >= deadline {
            return Err(format!(
                "minimize target did not stabilize before the phase deadline: {rejection}"
            ));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Consecutive identical converged reads a snapshot needs. Two let a re-flow
/// that straddled a single poll interval pass as settled.
const SETTLED_READS: usize = 3;

/// Require both a phase-specific semantic/physical predicate and
/// [`SETTLED_READS`] consecutive identical normalized reads. A deadline is an
/// error rather than permission to compare an unsettled last sample.
fn settled_snapshot_where(
    socket: &Path,
    deadline: Instant,
    phase: &str,
    mut converged: impl FnMut(&ScenarioObservation) -> bool,
) -> Result<serde_json::Value, String> {
    let mut previous = None;
    let mut identical = 0;
    loop {
        let state = read_scenario_observation(socket)?;
        let current = state.normalized();
        if converged(&state) {
            if previous.as_ref() == Some(&current) {
                identical += 1;
            } else {
                identical = 1;
                previous = Some(current);
            }
            if identical >= SETTLED_READS {
                return previous.ok_or_else(|| format!("{phase}: no observation"));
            }
        } else {
            previous = None;
            identical = 0;
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "{phase} did not reach {SETTLED_READS} consecutive converged observations"
            ));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn settled_snapshot(
    socket: &Path,
    deadline: Instant,
    phase: &str,
) -> Result<serde_json::Value, String> {
    settled_snapshot_where(socket, deadline, phase, |_| true)
}

fn read_scenario_observation(socket: &Path) -> Result<ScenarioObservation, String> {
    let windows = ipc_query(socket, "get_windows")?;
    let workspaces = ipc_query(socket, "get_workspaces")?;
    let monitors = ipc_query(socket, "get_monitors")?;
    Ok(ScenarioObservation {
        windows: windows["data"].clone(),
        workspaces: workspaces["data"].clone(),
        monitors: monitors["data"].clone(),
    })
}

fn run_shutdown_step(spec: &StepSpec, context: &mut RunContext) -> StepReport {
    let started = Instant::now();
    let deadline = started + spec.timeout;
    let socket = context.socket_path();

    let Some(child) = context.child.as_mut() else {
        return StepReport {
            name: spec.name,
            status: StepStatus::Fail,
            required: spec.required,
            duration_ms: 0,
            detail: "jwm was no longer running when shutdown was requested".to_string(),
            action: Some(format!(
                "inspect the preserved log at {}",
                context.log_path.display()
            )),
        };
    };

    let _ = ipc_command(&socket, "quit");
    let mut status = None;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(exit)) => {
                status = Some(exit);
                break;
            }
            Ok(None) => std::thread::sleep(POLL_INTERVAL),
            Err(_) => break,
        }
    }
    match status {
        Some(exit) if exit.success() => {
            context.child = None;
            let socket_removed = !socket.exists();
            StepReport {
                name: spec.name,
                status: if socket_removed {
                    StepStatus::Pass
                } else {
                    StepStatus::Fail
                },
                required: spec.required,
                duration_ms: elapsed_ms(started),
                detail: if socket_removed {
                    format!("exited cleanly in {} ms", elapsed_ms(started))
                } else {
                    "exited cleanly but left the IPC socket behind".to_string()
                },
                action: (!socket_removed)
                    .then(|| "check the IPC server shutdown path for socket cleanup".to_string()),
            }
        }
        Some(exit) => {
            context.child = None;
            StepReport {
                name: spec.name,
                status: StepStatus::Fail,
                required: spec.required,
                duration_ms: elapsed_ms(started),
                detail: format!("jwm exited abnormally ({exit}); {}", context.log_tail()),
                action: Some(format!(
                    "inspect the preserved log at {}",
                    context.log_path.display()
                )),
            }
        }
        None => {
            kill_child(context);
            StepReport {
                name: spec.name,
                status: StepStatus::Fail,
                required: spec.required,
                duration_ms: elapsed_ms(started),
                detail: format!(
                    "quit did not terminate jwm within {:?}; the process was killed",
                    spec.timeout
                ),
                action: Some(format!(
                    "inspect the preserved log at {}",
                    context.log_path.display()
                )),
            }
        }
    }
}

// --- Small helpers ---------------------------------------------------------

fn step_fail(spec: &StepSpec, started: Instant, error: String, context: &RunContext) -> StepReport {
    StepReport {
        name: spec.name,
        status: StepStatus::Fail,
        required: spec.required,
        duration_ms: elapsed_ms(started),
        detail: error,
        action: Some(format!(
            "inspect the preserved log at {}",
            context.log_path.display()
        )),
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Poll `probe` until it returns true, errors, or the deadline passes.
fn poll_until(
    deadline: Instant,
    mut probe: impl FnMut() -> Result<bool, String>,
) -> Result<bool, String> {
    loop {
        match probe() {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(error) => return Err(error),
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn kill_child(context: &mut RunContext) {
    if let Some(mut child) = context.child.take() {
        if matches!(child.try_wait(), Ok(None)) {
            let _ = child.kill();
        }
        let _ = child.wait();
    }
    // The private Xephyr server has no purpose once jwm is gone.
    if let Some(mut xephyr) = context.xephyr.take() {
        terminate_xephyr(&mut xephyr);
    }
    context.nested_x11_display.take();
    context.xephyr_display_guard.take();
}

fn command_in_path(command: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|directory| {
        let candidate = directory.join(command);
        candidate
            .metadata()
            .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    })
}

const MAX_LOG_TAIL_BYTES: u64 = 64 * 1024;

fn read_log_tail(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "log is not a regular file",
        ));
    }
    file.seek(SeekFrom::Start(
        metadata.len().saturating_sub(MAX_LOG_TAIL_BYTES),
    ))?;
    let mut bytes = Vec::new();
    file.take(MAX_LOG_TAIL_BYTES).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn log_tail(path: &Path, lines: usize) -> String {
    match read_log_tail(path) {
        Ok(bytes) => {
            let content = String::from_utf8_lossy(&bytes);
            let tail: Vec<&str> = content
                .lines()
                .rev()
                .take(lines)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            if tail.is_empty() {
                "log is empty".to_string()
            } else {
                format!("last log lines: {}", tail.join(" | "))
            }
        }
        Err(error) => format!("log unavailable: {error}"),
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_tail_bounds_large_files_and_preserves_non_utf8_diagnostics() {
        use std::io::Write;
        let directory = create_private_runtime_dir(NestedBackendKind::Winit).unwrap();
        let path = directory.join("large.log");
        let mut file = fs::File::create(&path).unwrap();
        let block = vec![b'x'; MAX_LOG_TAIL_BYTES as usize];
        for _ in 0..48 {
            file.write_all(&block).unwrap();
        }
        file.write_all(b"\nfirst\ninvalid: \xff\nlast\n").unwrap();
        drop(file);
        assert_eq!(
            read_log_tail(&path).unwrap().len(),
            MAX_LOG_TAIL_BYTES as usize
        );
        assert_eq!(
            log_tail(&path, 2),
            "last log lines: invalid: \u{fffd} | last"
        );
        assert_eq!(log_tail(&path, 0), "log is empty");
        // A single enormous line must stay bounded too.
        fs::write(&path, vec![0xff; 3 * MAX_LOG_TAIL_BYTES as usize]).unwrap();
        let tail = log_tail(&path, 10);
        assert!(tail.len() <= 3 * MAX_LOG_TAIL_BYTES as usize + "last log lines: ".len());
        assert!(!tail.contains("unavailable"));
        fs::remove_dir_all(directory).unwrap();
    }

    fn lifecycle_with_stub(
        focused: bool,
        remaining_id: u64,
    ) -> (Result<(), String>, Vec<serde_json::Value>) {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let directory = create_private_runtime_dir(NestedBackendKind::X11).unwrap();
        let socket = directory.join("test.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let peer = std::thread::spawn(move || {
            let mut responses = vec![
                serde_json::json!({"success": true}),
                serde_json::json!({"success": true, "data": [
                    {"id": 1, "is_focused": !focused},
                    {"id": 2, "is_focused": focused}
                ]}),
            ];
            if focused {
                responses.extend([
                    serde_json::json!({"success": true}),
                    serde_json::json!({"success": true, "data": [{"id": remaining_id}]}),
                ]);
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut requests = Vec::new();
            for response in responses {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "missing lifecycle IPC request");
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Err(error) => panic!("accept lifecycle request: {error}"),
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                requests.push(serde_json::from_str(&line).unwrap());
                writeln!(stream, "{response}").unwrap();
            }
            requests
        });
        // Polls always make one observation, so an expired deadline makes
        // nonconvergence deterministic without sleeping through a timeout.
        let result = close_lifecycle_window(&socket, 2, Instant::now());
        let requests = peer.join().unwrap();
        fs::remove_dir_all(directory).unwrap();
        (result, requests)
    }

    #[test]
    fn lifecycle_focuses_and_removes_the_new_identity() {
        let (result, requests) = lifecycle_with_stub(true, 1);
        result.unwrap();
        assert_eq!(
            requests[0],
            serde_json::json!({"command": "focus_window", "args": {"id": 2}})
        );
        assert_eq!(requests[2]["command"], "killclient");
    }

    #[test]
    fn lifecycle_refuses_to_kill_when_the_old_window_remains_selected() {
        let (result, requests) = lifecycle_with_stub(false, 1);
        assert!(result.unwrap_err().contains("did not gain focus"));
        assert!(
            !requests
                .iter()
                .any(|request| request["command"] == "killclient")
        );
    }

    #[test]
    fn lifecycle_rejects_count_decrease_that_removed_the_old_window() {
        let (result, _) = lifecycle_with_stub(true, 2);
        assert!(result.unwrap_err().contains("window 2 survived"));
    }

    #[test]
    fn winit_runs_on_either_host_session_and_x11_kinds_need_display() {
        assert_eq!(
            eligible_backends(Some(":0"), None, false),
            vec![NestedBackendKind::Winit, NestedBackendKind::X11]
        );
        assert_eq!(
            eligible_backends(Some(":0"), None, true),
            vec![
                NestedBackendKind::Winit,
                NestedBackendKind::X11,
                NestedBackendKind::X11rb,
                NestedBackendKind::Xcb
            ]
        );
        // The X11 transports need both an X-capable host and Xephyr.
        assert_eq!(
            eligible_backends(None, Some("wayland-1"), true),
            vec![NestedBackendKind::Winit]
        );
        assert_eq!(eligible_backends(None, None, true), Vec::new());
        assert_eq!(eligible_backends(Some(""), Some(""), true), Vec::new());
    }

    #[test]
    fn matrix_covers_the_roadmap_steps_in_order_with_bounded_timeouts() {
        let names: Vec<&str> = MATRIX.iter().map(|spec| spec.name).collect();
        assert_eq!(
            names,
            vec![
                "startup",
                "ipc_health",
                "config_reload",
                "compositor_toggle_cycle",
                "window_lifecycle",
                "screenshot_capture",
                "policy_scenario",
                "clean_shutdown",
            ]
        );
        for spec in MATRIX {
            assert!(
                spec.timeout <= Duration::from_secs(30),
                "{} must stay bounded",
                spec.name
            );
        }
        // Startup, health, reload and shutdown gate the run; the
        // tooling-dependent steps may skip without failing the matrix.
        assert!(step_spec("startup").unwrap().required);
        assert!(step_spec("ipc_health").unwrap().required);
        assert!(step_spec("config_reload").unwrap().required);
        assert!(step_spec("compositor_toggle_cycle").unwrap().required);
        assert!(step_spec("clean_shutdown").unwrap().required);
        assert!(!step_spec("window_lifecycle").unwrap().required);
        assert!(!step_spec("screenshot_capture").unwrap().required);
        assert!(!step_spec("policy_scenario").unwrap().required);
    }

    #[test]
    fn host_wayland_display_is_resolved_to_an_absolute_socket_path() {
        assert_eq!(
            absolute_wayland_display("/run/user/1000", "wayland-1"),
            PathBuf::from("/run/user/1000/wayland-1")
        );
        assert_eq!(
            absolute_wayland_display("/run/user/1000", "/custom/socket"),
            PathBuf::from("/custom/socket")
        );
    }

    #[test]
    fn child_environment_isolates_the_runtime_dir_per_backend() {
        let private = PathBuf::from("/tmp/private");
        let private_user_env = private_user_env_overrides(&private);
        let assert_private_user_dirs = |set: &[(String, String)]| {
            assert!(set.contains(&("JWM_DESKTOP_CLOCK".to_string(), "0".to_string())));
            assert!(set.contains(&("JWM_LOG_DIR".to_string(), String::new())));
            for (name, value) in &private_user_env {
                assert!(
                    set.contains(&(name.clone(), value.clone())),
                    "{name} must be private"
                );
            }
        };
        let (set, remove) = child_env_overrides(
            NestedBackendKind::Winit,
            &private,
            Some("/run/user/1000"),
            Some("wayland-1"),
            None,
        );
        assert!(set.contains(&("XDG_RUNTIME_DIR".to_string(), "/tmp/private".to_string())));
        assert!(set.contains(&("JWM_BACKEND".to_string(), "wayland-winit".to_string())));
        assert_private_user_dirs(&set);
        // The host compositor stays reachable through an absolute path.
        assert!(set.contains(&(
            "WAYLAND_DISPLAY".to_string(),
            "/run/user/1000/wayland-1".to_string()
        )));
        assert!(remove.is_empty());

        let (set, remove) = child_env_overrides(
            NestedBackendKind::X11,
            &private,
            Some("/run/user/1000"),
            Some("wayland-1"),
            None,
        );
        assert!(set.contains(&("JWM_BACKEND".to_string(), "wayland-x11".to_string())));
        assert_private_user_dirs(&set);
        assert!(remove.contains(&"WAYLAND_DISPLAY"));
        assert!(remove.contains(&"WAYLAND_SOCKET"));

        // Each X11 transport gets its own Xephyr session and private config,
        // so the x11rb scenario cannot persist a new baseline for xcb.
        for (kind, backend) in [
            (NestedBackendKind::X11rb, "x11rb"),
            (NestedBackendKind::Xcb, "xcb"),
        ] {
            let (set, remove) = child_env_overrides(
                kind,
                &private,
                Some("/run/user/1000"),
                Some("wayland-1"),
                Some(":91"),
            );
            assert!(set.contains(&("JWM_BACKEND".to_string(), backend.to_string())));
            assert!(set.contains(&("DISPLAY".to_string(), ":91".to_string())));
            assert!(set.contains(&("JWM_COMPOSITOR_API".to_string(), "glx".to_string())));
            assert!(set.contains(&("JWM_X11_GESTURE_FALLBACK".to_string(), "0".to_string())));
            assert_private_user_dirs(&set);
            assert!(remove.contains(&"WAYLAND_DISPLAY"));
            assert!(remove.contains(&"WAYLAND_SOCKET"));
        }
    }

    #[test]
    fn scenario_compares_only_test_clients_with_the_same_backend_defaults() {
        let runtime = tempfile::tempdir().unwrap();
        let dir = runtime.path().join("config/jwm");
        fs::create_dir_all(&dir).unwrap();
        for (family, name) in [
            (NestedFamily::Wayland, "config_wayland.toml"),
            (NestedFamily::X11, "config_x11.toml"),
        ] {
            write_scenario_config(runtime.path(), family).unwrap();
            let path = dir.join(name);
            let config: jwm::config::TomlConfig =
                toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            assert!(!config.desktop_shell.unwrap().enabled);
            assert!(!config.status_bar.show_bar && config.status_bar.name.is_empty());
            assert!(!config.mouse_bindings.buttons.is_empty());
            jwm::config::Config::validate_config_file(&path).unwrap();
        }
    }

    #[test]
    fn private_runtime_precreates_all_isolated_user_roots() {
        let runtime =
            create_private_runtime_dir(NestedBackendKind::X11rb).expect("private runtime");
        for relative in ["config/jwm", "state", "cache", "data", "home"] {
            assert!(
                runtime.join(relative).is_dir(),
                "missing isolated {relative} directory"
            );
        }
        fs::remove_dir_all(runtime).expect("remove private runtime");
    }

    #[test]
    fn blur_health_summary_requires_a_live_diagnostic_payload() {
        assert_eq!(
            blur_health_summary(&serde_json::json!({
                "success": true,
                "data": {"current_strength": 3, "temporal_enabled": true}
            }))
            .unwrap(),
            "blur strength: 3, temporal: enabled"
        );
        assert!(
            blur_health_summary(&serde_json::json!({"success": true, "data": {}}))
                .unwrap_err()
                .contains("current_strength")
        );
    }

    #[test]
    fn compositor_status_parser_requires_all_three_boolean_states() {
        let response = serde_json::json!({
            "success": true,
            "data": {
                "compositor_active": true,
                "compositor_configured": false,
                "compositor_temporary": false,
                "compositor_transition": {
                    "attempts": 7,
                    "last_requested_active": true,
                    "last_attempt_unix_ms": 1234,
                    "last_success": true,
                    "last_error": null,
                },
            }
        });
        assert_eq!(
            parse_compositor_runtime_status(&response).unwrap(),
            CompositorRuntimeStatus {
                active: true,
                configured: false,
                temporary: false,
                transition: CompositorTransitionObservation {
                    attempts: 7,
                    last_requested_active: Some(true),
                    last_attempt_unix_ms: Some(1234),
                    last_success: Some(true),
                    last_error_present: false,
                },
            }
        );
        for missing in [
            "compositor_active",
            "compositor_configured",
            "compositor_temporary",
        ] {
            let mut malformed = response.clone();
            malformed["data"].as_object_mut().unwrap().remove(missing);
            assert!(
                parse_compositor_runtime_status(&malformed)
                    .unwrap_err()
                    .contains(missing)
            );
        }
        for missing in [
            "attempts",
            "last_requested_active",
            "last_attempt_unix_ms",
            "last_success",
            "last_error",
        ] {
            let mut malformed = response.clone();
            malformed["data"]["compositor_transition"]
                .as_object_mut()
                .unwrap()
                .remove(missing);
            assert!(
                parse_compositor_runtime_status(&malformed)
                    .unwrap_err()
                    .contains(missing)
            );
        }
    }

    #[test]
    fn toggle_window_selection_and_convergence_require_real_visibility() {
        let baseline = HashSet::from([10]);
        let monitors = serde_json::json!([
            {"x": 0, "y": 0, "w": 1920, "h": 1080},
        ]);
        let windows = serde_json::json!([
            {"id": 10, "is_focused": false, "is_minimized": false,
             "x": 0, "y": 0, "w": 100, "h": 100},
            {"id": 20, "is_focused": true, "is_minimized": false,
             "x": 100, "y": 50, "w": 900, "h": 700},
            {"id": 30, "is_focused": false, "is_minimized": false,
             "x": 200, "y": 100, "w": 500, "h": 400},
        ]);
        let target = select_toggle_window(&windows, &monitors, &baseline).unwrap();
        assert_eq!(
            target,
            ToggleWindow {
                id: 20,
                x11_id: None,
                geometry: WindowGeometry {
                    x: 100,
                    y: 50,
                    w: 900,
                    h: 700,
                },
            }
        );
        assert!(toggle_window_is_unchanged_and_visible(
            &windows, &monitors, target
        ));

        let moved = serde_json::json!([
            {"id": 20, "is_focused": true, "is_minimized": false,
             "x": 101, "y": 50, "w": 900, "h": 700},
        ]);
        assert!(!toggle_window_is_unchanged_and_visible(
            &moved, &monitors, target
        ));
        let minimized = serde_json::json!([
            {"id": 20, "is_focused": false, "is_minimized": true,
             "x": -2000, "y": 50, "w": 900, "h": 700},
        ]);
        assert!(!toggle_window_is_unchanged_and_visible(
            &minimized, &monitors, target
        ));
    }

    #[test]
    fn run_result_fails_on_any_failed_step_but_tolerates_skips() {
        let pass = StepReport {
            name: "startup",
            status: StepStatus::Pass,
            required: true,
            duration_ms: 1,
            detail: String::new(),
            action: None,
        };
        let skip = StepReport {
            name: "screenshot_capture",
            status: StepStatus::Skip,
            required: false,
            duration_ms: 1,
            detail: String::new(),
            action: None,
        };
        let fail = StepReport {
            name: "clean_shutdown",
            status: StepStatus::Fail,
            required: true,
            duration_ms: 1,
            detail: String::new(),
            action: Some("action".to_string()),
        };
        assert_eq!(run_result(&[pass.clone(), skip.clone()]), RunResult::Pass);
        assert_eq!(run_result(&[pass, skip, fail]), RunResult::Fail);
    }

    #[test]
    fn exit_code_reflects_matrix_outcome_and_empty_matrices_are_errors() {
        let mut report = MatrixReport {
            schema_version: NESTED_SMOKE_SCHEMA_VERSION,
            generated_unix_ms: 0,
            host: HostInfo {
                session_type: None,
                display: None,
                wayland_display: None,
                jwm_binary: "jwm".to_string(),
            },
            runs: Vec::new(),
            differential: None,
        };
        assert_eq!(matrix_exit_code(&report), 2);
        report.runs.push(RunReport {
            backend: NestedBackendKind::Winit,
            result: RunResult::Pass,
            artifacts_dir: None,
            steps: Vec::new(),
            scenario: None,
        });
        assert_eq!(matrix_exit_code(&report), 0);
        // A transport divergence fails the matrix even with all runs green.
        report.differential = Some(DifferentialReport {
            status: DifferentialStatus::Fail,
            compared: vec!["x11rb".to_string(), "xcb".to_string()],
            detail: "diverged".to_string(),
            action: None,
        });
        assert_eq!(matrix_exit_code(&report), 1);
        report.differential = None;
        report.runs.push(RunReport {
            backend: NestedBackendKind::X11,
            result: RunResult::Fail,
            artifacts_dir: None,
            steps: Vec::new(),
            scenario: None,
        });
        assert_eq!(matrix_exit_code(&report), 1);
    }

    #[test]
    fn report_serializes_with_the_version_1_envelope_field_names() {
        // V1 freezes this report envelope. Scenario snapshots intentionally
        // evolve additively within V1, so their fields/count are covered by
        // scenario-specific tests rather than frozen here.
        let report = MatrixReport {
            schema_version: NESTED_SMOKE_SCHEMA_VERSION,
            generated_unix_ms: 42,
            host: HostInfo {
                session_type: Some("x11".to_string()),
                display: Some(":0".to_string()),
                wayland_display: None,
                jwm_binary: "/usr/bin/jwm".to_string(),
            },
            runs: vec![RunReport {
                backend: NestedBackendKind::Winit,
                result: RunResult::Fail,
                artifacts_dir: Some("/tmp/keep".to_string()),
                steps: vec![StepReport {
                    name: "startup",
                    status: StepStatus::Fail,
                    required: true,
                    duration_ms: 7,
                    detail: "boom".to_string(),
                    action: Some("look at the log".to_string()),
                }],
                scenario: None,
            }],
            differential: Some(DifferentialReport {
                status: DifferentialStatus::Pass,
                compared: vec!["x11rb".to_string(), "xcb".to_string()],
                detail: "identical".to_string(),
                action: None,
            }),
        };
        let value = serde_json::to_value(&report).expect("serialize");
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["runs"][0]["backend"], "winit");
        assert_eq!(value["runs"][0]["result"], "fail");
        assert_eq!(value["runs"][0]["steps"][0]["status"], "fail");
        assert_eq!(value["runs"][0]["steps"][0]["action"], "look at the log");
        assert_eq!(value["differential"]["status"], "pass");
        assert_eq!(value["differential"]["compared"][0], "x11rb");
        // Runs without a scenario omit the field entirely.
        assert!(value["runs"][0].get("scenario").is_none());
        // Passing steps omit `action` entirely instead of writing null.
        let pass = serde_json::to_value(StepReport {
            name: "ipc_health",
            status: StepStatus::Pass,
            required: true,
            duration_ms: 1,
            detail: String::new(),
            action: None,
        })
        .expect("serialize step");
        assert!(pass.get("action").is_none());
    }

    #[test]
    fn nested_socket_discovery_ignores_lock_files_and_missing_dirs() {
        assert_eq!(
            find_nested_wayland_socket(Path::new("/nonexistent/jwm-smoke")),
            None
        );
        let dir = std::env::temp_dir().join(format!("jwm-smoke-sock-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create test dir");
        fs::write(dir.join("wayland-1.lock"), b"").expect("write lock");
        fs::write(dir.join("jwm.log"), b"").expect("write log");
        // Plain files are not sockets, so nothing qualifies yet.
        assert_eq!(find_nested_wayland_socket(&dir), None);
        let listener =
            std::os::unix::net::UnixListener::bind(dir.join("wayland-1")).expect("bind socket");
        assert_eq!(
            find_nested_wayland_socket(&dir),
            Some("wayland-1".to_string())
        );
        drop(listener);
        let _ = fs::remove_dir_all(&dir);
    }

    fn run_with_scenario(
        backend: NestedBackendKind,
        scenario: Option<Vec<serde_json::Value>>,
    ) -> RunReport {
        RunReport {
            backend,
            result: RunResult::Pass,
            artifacts_dir: None,
            steps: Vec::new(),
            scenario,
        }
    }

    #[test]
    fn normalizer_drops_transport_ids_and_titles_and_sorts_deterministically() {
        let windows = serde_json::json!([
            {"id": 99, "name": "async title", "class": "xterm", "instance": "xterm",
             "tags": 1, "is_floating": false, "is_fullscreen": false, "is_focused": true,
             "is_minimized": false,
             "monitor": 0, "x": 640, "y": 52, "w": 636, "h": 745},
            {"id": 3, "name": "other", "class": "xclock", "instance": "xclock",
             "tags": 1, "is_floating": true, "is_fullscreen": false, "is_focused": false,
             "is_minimized": true, "is_maximized": true,
             "monitor": 0, "x": 0, "y": 52, "w": 640, "h": 745},
        ]);
        let workspaces = serde_json::json!([
            {"tag_mask": 2, "tag_index": 1, "monitor": 0, "layout": "L", "m_fact": 0.55,
             "n_master": 1, "num_clients": 0, "focused": false},
            {"tag_mask": 1, "tag_index": 0, "monitor": 0, "layout": "L", "m_fact": 0.55,
             "n_master": 1, "num_clients": 2, "focused": true},
        ]);
        let normalized = normalize_observable_state(&windows, &workspaces);
        // Sorted by class: xclock before xterm; ids and titles gone.
        assert_eq!(normalized["windows"][0]["class"], "xclock");
        assert_eq!(normalized["windows"][1]["class"], "xterm");
        assert!(normalized["windows"][0].get("id").is_none());
        assert!(normalized["windows"][0].get("name").is_none());
        assert_eq!(normalized["windows"][0]["minimized"], true);
        assert_eq!(normalized["windows"][1]["minimized"], false);
        // Maximize is projected as reported; a server that predates the
        // field (no `is_maximized` key) projects null rather than a guess.
        assert_eq!(normalized["windows"][0]["maximized"], true);
        assert!(normalized["windows"][1]["maximized"].is_null());
        // Workspaces sorted by (monitor, tag_index).
        assert_eq!(normalized["workspaces"][0]["tag_index"], 0);
        assert_eq!(normalized["workspaces"][0]["num_clients"], 2);
        // Identical inputs in a different order normalize identically.
        let reordered_windows = serde_json::json!([windows[1].clone(), windows[0].clone(),]);
        assert_eq!(
            normalize_observable_state(&reordered_windows, &workspaces),
            normalized
        );
    }

    #[test]
    fn differential_needs_both_transports_and_detects_divergence() {
        // No X11 transports in the matrix: no differential section at all.
        assert!(
            differential_outcome(&[run_with_scenario(NestedBackendKind::Winit, None)]).is_none()
        );

        // Only one complete scenario: skip with the reason.
        let one = [
            run_with_scenario(
                NestedBackendKind::X11rb,
                Some(vec![serde_json::json!({"a": 1})]),
            ),
            run_with_scenario(NestedBackendKind::Xcb, None),
        ];
        let outcome = differential_outcome(&one).expect("x11 transports present");
        assert_eq!(outcome.status, DifferentialStatus::Skip);

        // Identical snapshots: pass, naming both transports.
        let snapshot = serde_json::json!({"windows": [], "workspaces": [{"tag_index": 0}]});
        let same = [
            run_with_scenario(NestedBackendKind::X11rb, Some(vec![snapshot.clone()])),
            run_with_scenario(NestedBackendKind::Xcb, Some(vec![snapshot.clone()])),
        ];
        let outcome = differential_outcome(&same).expect("comparison ran");
        assert_eq!(outcome.status, DifferentialStatus::Pass);
        assert_eq!(outcome.compared, vec!["x11rb", "xcb"]);

        // A divergence names the snapshot index and the differing section.
        let diverged =
            serde_json::json!({"windows": [{"class": "xterm"}], "workspaces": [{"tag_index": 0}]});
        let differ = [
            run_with_scenario(NestedBackendKind::X11rb, Some(vec![snapshot.clone()])),
            run_with_scenario(NestedBackendKind::Xcb, Some(vec![diverged])),
        ];
        let outcome = differential_outcome(&differ).expect("comparison ran");
        assert_eq!(outcome.status, DifferentialStatus::Fail);
        assert!(outcome.detail.contains("snapshot 0"));
        assert!(outcome.detail.contains("windows"));
        assert!(outcome.action.is_some());
    }

    #[test]
    fn mixed_policy_checks_slots_focus_and_workspaces_without_changing_the_x11_diff() {
        use serde_json::json;
        let native = json!({
            "windows": [
                {"class":"xterm", "x":5, "y":85, "w":688, "h":693, "focused":true, "tags":1},
                {"class":"xterm", "x":705, "y":85, "w":562, "h":693, "focused":false, "tags":1}
            ],
            "workspaces":[{"tag_index":0, "layout":"tile"}]
        });
        let nested = json!({
            "windows":[
                {"class":"foot", "x":5, "y":85, "w":689, "h":704, "focused":true, "tags":1},
                {"class":"foot", "x":705, "y":85, "w":564, "h":704, "focused":false, "tags":1}
            ],
            "workspaces":native["workspaces"]
        });
        let compare = |snapshot| {
            let mut runs = [
                run_with_scenario(NestedBackendKind::Winit, Some(vec![snapshot])),
                run_with_scenario(NestedBackendKind::X11rb, None),
                run_with_scenario(NestedBackendKind::Xcb, Some(vec![native.clone()])),
            ];
            compare_wayland_policy(&mut runs);
            assert_eq!(runs[0].steps[0].name, "cross_backend_policy");
            assert_eq!(runs[0].result, run_result(&runs[0].steps));
            assert_eq!(
                differential_outcome(&runs).unwrap().status,
                DifferentialStatus::Skip
            );
            runs.into_iter().next().unwrap()
        };
        let accepted = compare(nested.clone());
        assert_eq!(accepted.result, RunResult::Pass);
        assert_eq!(accepted.scenario.unwrap()[0], nested);
        for (key, value) in [
            ("tags", json!(2)),
            ("x", json!(705)),
            ("y", json!(12)),
            ("x", json!(-10)),
        ] {
            let mut changed = nested.clone();
            changed["windows"][0][key] = value;
            assert_eq!(compare(changed).result, RunResult::Fail);
        }
        let mut focus = nested.clone();
        focus["windows"][0]["focused"] = false.into();
        focus["windows"][1]["focused"] = true.into();
        assert_eq!(compare(focus).result, RunResult::Fail);
        let mut workspace = nested.clone();
        workspace["workspaces"][0]["layout"] = "monocle".into();
        let failed = compare(workspace);
        assert!(failed.steps[0].detail.contains("workspaces"));
        assert_eq!(failed.result, RunResult::Fail);
        let strict = [
            run_with_scenario(NestedBackendKind::X11rb, Some(vec![native])),
            run_with_scenario(NestedBackendKind::Xcb, Some(vec![nested])),
        ];
        assert_eq!(
            differential_outcome(&strict).unwrap().status,
            DifferentialStatus::Fail
        );
    }

    #[test]
    fn capture_checks_reject_failed_commands_and_signature_only_images() {
        let mut child = Command::new("sh").args(["-c", "exit 19"]).spawn().unwrap();
        assert!(
            wait_for_capture_success(
                &mut child,
                Instant::now() + Duration::from_secs(2),
                "fixture"
            )
            .unwrap_err()
            .contains("failed")
        );
        let mut child = Command::new("sh").args(["-c", "exit 0"]).spawn().unwrap();
        assert!(
            wait_for_capture_success(
                &mut child,
                Instant::now() + Duration::from_secs(2),
                "fixture"
            )
            .is_ok()
        );
        let signature = b"\x89PNG\r\n\x1a\n";
        assert!(png_signature_valid(signature));
        assert!(!png_capture_valid(signature));
        let image = image::RgbaImage::from_pixel(2, 1, image::Rgba([1, 2, 3, 255]));
        let mut encoded = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        assert!(png_capture_valid(encoded.get_ref()));
        assert!(!png_capture_valid(&encoded.get_ref()[..24]));
        let xwd = truecolor_xwd(0, [0; 12]);
        assert!(xwd_window_pixels(&xwd).is_ok());
        assert!(xwd_signature_valid(&xwd[..100]));
        assert!(xwd_window_pixels(&xwd[..100]).is_err());
    }

    #[test]
    fn xwd_signature_check_validates_header_size_and_version() {
        let mut header = vec![0u8; 100];
        header[..4].copy_from_slice(&100u32.to_be_bytes());
        header[4..8].copy_from_slice(&7u32.to_be_bytes());
        assert!(xwd_signature_valid(&header));
        // Wrong version.
        header[4..8].copy_from_slice(&6u32.to_be_bytes());
        assert!(!xwd_signature_valid(&header));
        // Too short.
        assert!(!xwd_signature_valid(&[0u8; 50]));
    }

    #[test]
    fn physical_x11_observation_preserves_the_outer_corner_and_inner_extent() {
        // xmessage -bw 3 -geometry 400x220+25+75 on an isolated Xvfb.
        let info = r#"
xwininfo: Window id: 0x200020 "xmessage"

  Absolute upper-left X:  25
  Absolute upper-left Y:  75
  Relative upper-left X:  25
  Relative upper-left Y:  75
  Width: 400
  Height: 220
  Border width: 3
  Map State: IsViewable
"#;
        let expected = WindowGeometry {
            x: 25,
            y: 75,
            w: 400,
            h: 220,
        };
        assert_eq!(parse_xwininfo_observation(info).unwrap(), (expected, true));
        let offscreen = info
            .replace("Absolute upper-left X:  25", "Absolute upper-left X:  -640")
            .replace("Border width: 3", "Border width: 0")
            .replace("IsViewable", "IsUnmapped");
        assert_eq!(
            parse_xwininfo_observation(&offscreen).unwrap(),
            (
                WindowGeometry {
                    x: -640,
                    ..expected
                },
                false
            )
        );
        assert!(parse_xwininfo_observation(&info.replace("width: 3", "width: -1")).is_err());
    }

    fn truecolor_xwd(byte_order: u32, row: [u8; 12]) -> Vec<u8> {
        let mut xwd = vec![0u8; 112];
        for (index, value) in [
            (0usize, 100u32),
            (1, 7),
            (2, 2),
            (4, 2),
            (5, 1),
            (6, 0),
            (7, byte_order),
            (11, 32),
            (12, 12),
            (14, 0x00ff_0000),
            (15, 0x0000_ff00),
            (16, 0x0000_00ff),
            (19, 0),
            (20, 2),
            (21, 1),
        ] {
            xwd[index * 4..index * 4 + 4].copy_from_slice(&value.to_be_bytes());
        }
        xwd[100..].copy_from_slice(&row);
        xwd
    }

    #[test]
    fn xwd_truecolor_detection_ignores_unused_alpha_and_row_padding() {
        // Little-endian ZPixmap: the fourth byte is outside all RGB masks.
        // The last four bytes are row padding and must also be ignored.
        let mut little = truecolor_xwd(0, [0, 0, 0, 0xff, 0, 0, 0, 0x80, 0xff, 0xff, 0xff, 0xff]);
        assert_eq!(xwd_window_pixels(&little).unwrap(), (2, 1, false));
        little[102] = 0x7f;
        assert_eq!(xwd_window_pixels(&little).unwrap(), (2, 1, true));

        // Big-endian ZPixmap places the unused high byte first. Confirm that
        // only the masked red/green/blue bytes can make the image non-black.
        let mut big = truecolor_xwd(1, [0xff, 0, 0, 0, 0x80, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]);
        assert_eq!(xwd_window_pixels(&big).unwrap(), (2, 1, false));
        big[101] = 0x7f;
        assert_eq!(xwd_window_pixels(&big).unwrap(), (2, 1, true));
    }

    #[test]
    fn xwd_truecolor_detection_rejects_ambiguous_or_truncated_layouts() {
        let mut xwd = truecolor_xwd(0, [0; 12]);
        assert!(xwd_window_pixels(&xwd[..104]).is_err());

        // Without masks there is no sound way to distinguish RGB from an
        // alpha/unused byte, so fail the observation instead of guessing.
        for index in [14usize, 15, 16] {
            xwd[index * 4..index * 4 + 4].copy_from_slice(&0u32.to_be_bytes());
        }
        assert!(
            xwd_window_pixels(&xwd)
                .unwrap_err()
                .contains("no RGB masks")
        );
    }

    #[test]
    fn displayfd_output_requires_one_complete_numeric_line() {
        assert_eq!(parse_displayfd_output(b"").unwrap(), None);
        assert_eq!(parse_displayfd_output(b"81").unwrap(), None);
        assert_eq!(parse_displayfd_output(b" 81 \n").unwrap(), Some(81));
        assert_eq!(
            parse_displayfd_output(b"4294967295\n").unwrap(),
            Some(u32::MAX)
        );
        assert!(parse_displayfd_output(b"not-a-display\n").is_err());
        assert!(parse_displayfd_output(b"81\n82\n").is_err());
    }

    #[test]
    fn display_reservation_is_exclusive_and_artifact_checks_are_conservative() {
        let dir = std::env::temp_dir().join(format!("jwm-display-guard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create display guard test dir");
        let guard_path = dir.join("guard");
        let lock = dir.join("lock");
        let socket = dir.join("socket");

        let guard = try_lock_display_guard(&guard_path).expect("acquire first reservation");
        assert!(try_lock_display_guard(&guard_path).is_none());
        drop(guard);
        // Parallel process-spawning tests can briefly inherit the descriptor
        // between fork and exec, even with O_CLOEXEC. Keep the exclusivity
        // assertion above immediate, but allow that inherited copy to close.
        let deadline = Instant::now() + Duration::from_secs(1);
        while try_lock_display_guard(&guard_path).is_none() {
            assert!(Instant::now() < deadline, "reservation was not released");
            std::thread::sleep(Duration::from_millis(1));
        }

        assert!(artifacts_are_absent(&lock, &socket));
        std::os::unix::fs::symlink(dir.join("missing"), &lock).unwrap();
        assert!(!artifacts_are_absent(&lock, &socket));
        fs::remove_file(&lock).unwrap();
        fs::write(&socket, b"foreign socket placeholder").unwrap();
        assert!(!artifacts_are_absent(&lock, &socket));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scenario_stages_parse_and_target_registered_ipc_commands() {
        let mut map_clients = 0usize;
        let mut minimize_restore_loops = 0usize;
        let mut mode_loops = 0usize;
        for stage in SCENARIO_STAGES {
            match stage {
                ScenarioStage::MapClient => map_clients += 1,
                ScenarioStage::Command(command, args) => {
                    let parsed: serde_json::Value =
                        serde_json::from_str(args).expect("scenario args must be valid JSON");
                    assert!(parsed.is_object() || parsed.is_null());
                    // Every scenario command must exist in the live IPC
                    // registry, so the matrix can never drift from jwm.
                    assert!(
                        jwm::ipc::is_known_command(command),
                        "{command} is not a registered IPC command"
                    );
                }
                ScenarioStage::WindowMode(mode) => {
                    mode_loops += 1;
                    assert!(jwm::ipc::is_known_command(mode.command()));
                }
                ScenarioStage::MinimizeRestoreFocus => {
                    minimize_restore_loops += 1;
                    assert!(jwm::ipc::is_known_command("minimize"));
                    assert!(jwm::ipc::is_known_command("focus_window"));
                }
            }
        }
        // Snapshot 0 needs a mapped window, and the master/stack math the
        // differential exists for needs at least two clients.
        assert!(matches!(SCENARIO_STAGES[0], ScenarioStage::MapClient));
        assert!(map_clients >= 2);
        assert_eq!(minimize_restore_loops, 1);
        assert_eq!(mode_loops, 2);
        assert_eq!(
            scenario_snapshot_count(),
            SCENARIO_STAGES.len() + minimize_restore_loops + mode_loops
        );
    }

    #[test]
    fn window_mode_checks_the_same_window_and_rejects_incomplete_pip_transitions() {
        use WindowMode::{PipFromTile, StickyWhileFloating};
        let monitors = serde_json::json!([{"x": 0, "y": 0, "w": 1280, "h": 720}]);
        let mut windows = serde_json::json!([{
            "id": 7, "is_focused": true, "is_on_view": true, "is_pip": true,
            "is_sticky": true, "is_floating": true, "is_minimized": false,
            "x": 100, "y": 100, "w": 400, "h": 220,
        }]);
        let converged = |windows: &serde_json::Value, id, mode, enabled| {
            window_mode_converged(windows, &monitors, id, mode, enabled)
        };
        assert!(converged(&windows, 7, PipFromTile, true));
        assert!(!converged(&windows, 8, PipFromTile, true));
        let normalized = normalize_observable_state(&windows, &serde_json::json!([]));
        let policy = shared_policy(&normalized);
        for field in ["pip", "sticky", "floating", "on_view"] {
            assert_eq!(policy["windows"][0][field], true);
        }
        for field in [
            "is_focused",
            "is_on_view",
            "is_sticky",
            "is_floating",
            "is_pip",
        ] {
            windows[0][field] = false.into();
            assert!(!converged(&windows, 7, PipFromTile, true));
            windows[0][field] = true.into();
        }
        windows[0]["is_minimized"] = true.into();
        assert!(!converged(&windows, 7, PipFromTile, true));
        windows[0]["is_minimized"] = false.into();
        windows[0]["x"] = (-400).into();
        assert!(!converged(&windows, 7, PipFromTile, true));
        windows[0]["x"] = 100.into();
        windows[0]["is_pip"] = false.into();
        assert!(converged(&windows, 7, StickyWhileFloating, true));
        windows[0]["is_sticky"] = false.into();
        assert!(!converged(&windows, 7, PipFromTile, false));
        assert!(converged(&windows, 7, StickyWhileFloating, false));
        windows[0]["is_floating"] = false.into();
        assert!(converged(&windows, 7, PipFromTile, false));
        assert!(!converged(&windows, 7, StickyWhileFloating, false));
    }

    #[test]
    fn minimize_target_selection_requires_explicit_semantics_and_visible_geometry() {
        let monitors = serde_json::json!([
            {"x": -1920, "y": 0, "w": 1920, "h": 1080},
            {"x": 0, "y": 0, "w": 1920, "h": 1080},
        ]);
        let windows = serde_json::json!([
            {"id": 10, "is_focused": false, "is_minimized": false,
             "x": 0, "y": 0, "w": 960, "h": 1080},
            {"id": 20, "is_focused": true, "is_minimized": false,
             "x": -1800, "y": 40, "w": 900, "h": 900},
        ]);

        assert_eq!(
            select_focused_target(&windows, &monitors).unwrap(),
            FocusedTarget {
                id: 20,
                geometry: WindowGeometry {
                    x: -1800,
                    y: 40,
                    w: 900,
                    h: 900,
                },
            }
        );

        let missing_semantics = serde_json::json!([
            {"id": 20, "is_focused": true, "x": 0, "y": 0, "w": 900, "h": 900},
        ]);
        assert!(select_focused_target(&missing_semantics, &monitors).is_err());
    }

    #[test]
    fn minimize_restore_convergence_checks_semantics_geometry_and_focus_independently() {
        let monitors = serde_json::json!([
            {"x": -1920, "y": 0, "w": 1920, "h": 1080},
            {"x": 0, "y": 0, "w": 1920, "h": 1080},
        ]);
        let target = FocusedTarget {
            id: 20,
            geometry: WindowGeometry {
                x: -1800,
                y: 40,
                w: 900,
                h: 900,
            },
        };

        let minimized = serde_json::json!([
            {"id": 20, "is_focused": false, "is_minimized": true,
             "x": -4000, "y": 40, "w": 900, "h": 900},
            {"id": 10, "is_focused": true, "is_minimized": false,
             "x": -1920, "y": 0, "w": 1920, "h": 1080},
        ]);
        assert!(minimized_target_converged(&minimized, &monitors, target));

        let merely_offscreen = serde_json::json!([
            {"id": 20, "is_focused": false, "is_minimized": false,
             "x": -4000, "y": 40, "w": 900, "h": 900},
        ]);
        assert!(!minimized_target_converged(
            &merely_offscreen,
            &monitors,
            target
        ));

        let semantic_only = serde_json::json!([
            {"id": 20, "is_focused": false, "is_minimized": true,
             "x": -1800, "y": 40, "w": 900, "h": 900},
        ]);
        assert!(!minimized_target_converged(
            &semantic_only,
            &monitors,
            target
        ));

        let restored = serde_json::json!([
            {"id": 20, "is_focused": true, "is_minimized": false,
             "x": -1800, "y": 40, "w": 900, "h": 900},
        ]);
        assert!(restored_target_converged(&restored, &monitors, target));

        let wrong_geometry = serde_json::json!([
            {"id": 20, "is_focused": true, "is_minimized": false,
             "x": -1700, "y": 40, "w": 900, "h": 900},
        ]);
        assert!(!restored_target_converged(
            &wrong_geometry,
            &monitors,
            target
        ));

        // The layout must re-flow too: a sibling still holding the
        // minimized-state full-width geometry is not a settled restore.
        let before = serde_json::json!([
            {"id": 20, "is_focused": true, "is_minimized": false,
             "x": -1800, "y": 40, "w": 900, "h": 900},
            {"id": 10, "is_focused": false, "is_minimized": false,
             "x": -900, "y": 40, "w": 900, "h": 900},
        ]);
        let siblings_before = layout_siblings(&before, target.id);
        assert_eq!(
            siblings_before,
            [(
                10,
                WindowGeometry {
                    x: -900,
                    y: 40,
                    w: 900,
                    h: 900
                }
            )]
        );
        assert!(restored_layout_converged(
            &before,
            &monitors,
            target,
            &siblings_before
        ));
        let sibling_stale = serde_json::json!([
            {"id": 20, "is_focused": true, "is_minimized": false,
             "x": -1800, "y": 40, "w": 900, "h": 900},
            {"id": 10, "is_focused": false, "is_minimized": false,
             "x": -1920, "y": 0, "w": 1920, "h": 1080},
        ]);
        assert!(restored_target_converged(&sibling_stale, &monitors, target));
        assert!(!restored_layout_converged(
            &sibling_stale,
            &monitors,
            target,
            &siblings_before
        ));
    }

    #[test]
    fn png_signature_check_accepts_real_headers_only() {
        assert!(png_signature_valid(&[
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00
        ]));
        assert!(!png_signature_valid(b"JFIF"));
        assert!(!png_signature_valid(&[]));
    }
}
