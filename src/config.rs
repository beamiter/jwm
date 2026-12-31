use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};
use xbar_core::desktop_shell::{DesktopShellConfig, DesktopShellSource};
use xbar_core::placement::BarEdge;

use std::fmt;
use std::rc::Rc;

use crate::core::animation::{AnimationSpeed, Easing};
use crate::core::layout::LayoutEnum;
use crate::jwm::WMFuncType;
use crate::jwm::{self, Jwm, WMButton, WMClickType, WMKey, WMRule};
use crate::terminal_prober::{ADVANCED_TERMINAL_PROBER, TerminalPurpose};
use std::time::Duration;

use crate::backend::common_define::keys as k;
use crate::backend::common_define::{KeySym, Mods, MouseButton};

mod appearance;
pub(crate) mod astronomy;
mod bar;
pub(crate) mod input;
mod validation;

pub use astronomy::AstronomyOutputConfig;
pub use input::InputConfig;
pub use validation::{ConfigDiagnostic, ConfigDiagnosticLevel, ConfigDiagnostics};

pub const LOAD_LOCAL_CONFIG: bool = true;
pub(crate) const MAX_CURSOR_SIZE: u32 = 512;
/// Largest layout gap, in pixels: the ceiling for `setgaps`, saved per-tag
/// gaps and the configured `appearance.gap_px`.
pub const MAX_LAYOUT_GAP_PX: i32 = 100;
/// Interactive `incnmaster` / `set_config layout.n_master` cap. Persist restore
/// uses the same ceiling so a hand-edited file cannot outrun the keybindings.
pub(crate) const MAX_N_MASTER: u32 = 32;
const DEFAULT_CURSOR_SIZE: u32 = 24;

/// Resolve the effective scene-linear render-path gate.
///
/// `scene_linear_compositing` is a dependent feature: without the per-surface
/// color-management render path there is no reliable source transfer function
/// to decode into the linear intermediate.
#[cfg_attr(not(feature = "backend-wayland-udev"), allow(dead_code))]
pub(crate) const fn scene_linear_render_path_requested(
    color_management_render_path: bool,
    scene_linear_compositing: bool,
) -> bool {
    color_management_render_path && scene_linear_compositing
}

static CONFIG_WRITE_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_CONFIG_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Bound the explicitly configured daily wallpaper collection.
pub const MAX_WALLPAPER_ROTATION_PATHS: usize = 366;
/// Unix paths are bounded in bytes, including UTF-8 multibyte characters.
pub const MAX_WALLPAPER_ROTATION_PATH_BYTES: usize = 4096;

fn read_config_bytes(path: &Path) -> std::io::Result<(Vec<u8>, fs::Permissions)> {
    // A FIFO can block at open(), before any size check or reload debounce.
    // Open nonblocking and inspect the descriptor so symlinks to ordinary
    // dotfiles still work while special files cannot stall the WM thread.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("configuration must be a regular file: {}", path.display()),
        ));
    }
    let declared_len = metadata.len();
    if declared_len > MAX_CONFIG_FILE_BYTES {
        return Err(config_file_too_large(path));
    }

    // Do not rely on metadata alone: the file may grow after metadata() or be
    // a pseudo-file that reports a zero length. `take` keeps the allocation
    // bounded even in both cases, while the extra byte distinguishes an exact
    // limit-sized file from an oversized one.
    let mut bytes = Vec::with_capacity(declared_len as usize);
    file.take(MAX_CONFIG_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CONFIG_FILE_BYTES {
        return Err(config_file_too_large(path));
    }

    Ok((bytes, metadata.permissions()))
}

fn read_config_text(path: &Path) -> std::io::Result<String> {
    let (bytes, _) = read_config_bytes(path)?;
    String::from_utf8(bytes).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("configuration is not valid UTF-8: {error}"),
        )
    })
}

fn config_file_too_large(path: &Path) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!(
            "configuration file exceeds the {MAX_CONFIG_FILE_BYTES}-byte limit: {}",
            path.display()
        ),
    )
}

fn resolve_cursor_size(configured: u32, environment: Option<&OsStr>) -> u32 {
    if configured != 0 {
        return configured.min(MAX_CURSOR_SIZE);
    }
    environment
        .and_then(OsStr::to_str)
        .map(str::trim)
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|size| (1..=MAX_CURSOR_SIZE).contains(size))
        .unwrap_or(DEFAULT_CURSOR_SIZE)
}

pub(crate) fn parse_terminal_override(
    value: Option<&OsStr>,
) -> Result<Option<Vec<String>>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_empty() {
        return Ok(None);
    }
    let value = value
        .to_str()
        .ok_or_else(|| "value is not valid UTF-8".to_string())?;
    let argv = crate::command_line::split_command_line(value).map_err(|error| error.to_string())?;
    if argv.is_empty() {
        return Ok(None);
    }
    if argv.first().is_none_or(|program| program.trim().is_empty()) {
        return Err("command program is empty".into());
    }
    Ok(Some(argv))
}

fn terminal_override_from_env(name: &str) -> Option<Vec<String>> {
    match parse_terminal_override(std::env::var_os(name).as_deref()) {
        Ok(command) => command,
        Err(error) => {
            log::warn!("[config] ignoring invalid {name}: {error}");
            None
        }
    }
}

fn configured_terminal_execution_prefix(mut command: Vec<String>) -> Option<Vec<String>> {
    let program = command.first()?;
    if let Some(config) = ADVANCED_TERMINAL_PROBER.config_for_command(program) {
        command.push(config.execute_flag.clone()?);
        Some(command)
    } else {
        // Preserve the historical contract for explicitly configured,
        // third-party terminals. Known terminals use their declared flag.
        command.push("-e".to_string());
        Some(command)
    }
}

fn configured_scratchpad_terminal(command: Vec<String>) -> Option<Vec<String>> {
    let program = command.first()?;
    match ADVANCED_TERMINAL_PROBER.config_for_command(program) {
        Some(config) if !config.scratchpad_pid_stable => None,
        // Unknown explicit commands retain their historical behavior because
        // JWM cannot infer whether their child PID owns the resulting window.
        Some(_) | None => Some(command),
    }
}

fn renamed_legacy_terminal(program: &str) -> Option<&'static str> {
    match program {
        "jterm1" => Some("forge"),
        "jterm2" => Some("anvil"),
        "jterm3" => Some("ember"),
        "jterm4" => Some("frost"),
        _ => None,
    }
}

fn migrate_legacy_terminal_argument(function: &str, mut arg: jwm::WMArgEnum) -> jwm::WMArgEnum {
    let jwm::WMArgEnum::StringVec(argv) = &mut arg else {
        return arg;
    };
    let program_index = match function {
        "spawn" => 0,
        "togglescratchpad" if argv.len() > 1 => 1,
        _ => return arg,
    };
    let Some(program) = argv.get_mut(program_index) else {
        return arg;
    };
    if let Some(replacement) = renamed_legacy_terminal(program) {
        log::warn!(
            "[config] migrated legacy terminal command {program:?} to {replacement:?} in memory"
        );
        *program = replacement.to_string();
    }
    arg
}

fn resolve_write_destination(path: &Path) -> std::io::Result<std::path::PathBuf> {
    const MAX_SYMLINK_DEPTH: usize = 40;

    let mut destination = path.to_path_buf();
    for _ in 0..MAX_SYMLINK_DEPTH {
        match fs::symlink_metadata(&destination) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let target = fs::read_link(&destination)?;
                destination = if target.is_absolute() {
                    target
                } else {
                    destination
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .join(target)
                };
            }
            Ok(_) => return Ok(destination),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(destination);
            }
            Err(error) => return Err(error),
        }
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!(
            "configuration symlink chain exceeds {MAX_SYMLINK_DEPTH} entries: {}",
            path.display()
        ),
    ))
}

/// Quote a string as a TOML basic string.
///
/// Layout names are all lowercase ASCII today, so this is belt-and-braces —
/// but the value ends up in a file the parser has to read back, and a name
/// that ever grows a quote or a backslash would otherwise write a config that
/// no longer loads.
fn toml_string_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 || ch as u32 == 0x7f => {
                out.push_str(&format!("\\u{:04X}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// True when `line` is the TOML table header for the dotted table `name`:
/// `[a.b]`, or `[[a.b]]` when `array` is set.
///
/// The surgical config writers find their tables by header, and TOML spells
/// one header more ways than the literal `[appearance]`: a trailing comment
/// (`[appearance] # fonts`), whitespace inside the brackets or around the
/// dots (`[ layout . tags ]`), and quoted keys (`["appearance"]`). Comparing
/// the literal text missed all of them, and a missed `[appearance]` made the
/// theme writer append a second table, which TOML rejects. A line that is
/// not a well-formed header, such as `[1, 2],` inside a multi-line array,
/// matches nothing.
fn is_toml_table_header(line: &str, array: bool, name: &[&str]) -> bool {
    let trimmed = line.trim();
    let (is_array, body) = match trimmed.strip_prefix("[[") {
        Some(body) => (true, body),
        None => match trimmed.strip_prefix('[') {
            Some(body) => (false, body),
            None => return false,
        },
    };
    if is_array != array {
        return false;
    }

    let mut segments: Vec<String> = Vec::with_capacity(name.len());
    let mut segment = String::new();
    let mut chars = body.chars();
    loop {
        match chars.next() {
            None => return false,
            Some(']') => break,
            Some('.') => segments.push(std::mem::take(&mut segment)),
            Some(quote @ ('"' | '\'')) => loop {
                match chars.next() {
                    None => return false,
                    Some(ch) if ch == quote => break,
                    // An escaped character never closes a basic string. The
                    // escape is kept undecoded: the names matched here are
                    // plain identifiers, which nobody spells with escapes.
                    Some('\\') if quote == '"' => {
                        segment.push('\\');
                        match chars.next() {
                            Some(ch) => segment.push(ch),
                            None => return false,
                        }
                    }
                    Some(ch) => segment.push(ch),
                }
            },
            // Whitespace is only legal around the key parts, never in a bare
            // key, so dropping it outside quotes normalizes the spacing.
            Some(ch) if ch.is_whitespace() => {}
            Some(ch) => segment.push(ch),
        }
    }
    segments.push(segment);

    let mut rest = chars.as_str();
    if array {
        match rest.strip_prefix(']') {
            Some(after) => rest = after,
            None => return false,
        }
    }
    let rest = rest.trim_start();
    (rest.is_empty() || rest.starts_with('#'))
        && segments.iter().map(String::as_str).eq(name.iter().copied())
}

const MAX_CONFIG_WRITE_ATTEMPTS: usize = 128;

fn create_config_temporary(
    mut candidate: impl FnMut() -> std::path::PathBuf,
) -> std::io::Result<(std::path::PathBuf, fs::File)> {
    for _ in 0..MAX_CONFIG_WRITE_ATTEMPTS {
        let path = candidate();
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "configuration temporary candidates exhausted",
    ))
}

/// The revision belongs to the inode we wrote, even if another writer replaces
/// the final pathname before the caller acknowledges this save. Revision lookup
/// failure does not undo a successful publication; only acknowledgement needs it.
#[derive(Debug)]
struct ConfigWriteOutcome {
    revision: std::io::Result<std::time::SystemTime>,
}

fn atomic_write(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    atomic_write_with_outcome(path, contents).map(|_| ())
}

fn atomic_write_with_outcome(path: &Path, contents: &[u8]) -> std::io::Result<ConfigWriteOutcome> {
    atomic_write_with_sequence(path, contents, || {
        CONFIG_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed)
    })
}

/// A fixed-size basename keeps valid long destination names writable. Compare
/// filename bytes, not whole path spellings: `name` and `./name` may be aliases.
fn config_temporary_path(destination: &Path, process_id: u32, sequence: u64) -> std::path::PathBuf {
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let primary = format!(".jwm-config.tmp-{process_id}-{sequence}");
    let name = if destination.file_name() == Some(OsStr::new(&primary)) {
        format!(".jwm-config-save-{process_id}-{sequence}")
    } else {
        primary
    };
    parent.join(name)
}

fn atomic_write_with_sequence(
    path: &Path,
    contents: &[u8],
    next_sequence: impl FnMut() -> u64,
) -> std::io::Result<ConfigWriteOutcome> {
    atomic_write_with_sequence_and_guard(path, contents, next_sequence, || Ok(()), false)
}

fn atomic_write_with_sequence_and_guard(
    path: &Path,
    contents: &[u8],
    mut next_sequence: impl FnMut() -> u64,
    mut before_publish: impl FnMut() -> std::io::Result<()>,
    create_only: bool,
) -> std::io::Result<ConfigWriteOutcome> {
    // Never publish a config the bounded reader cannot load on the next
    // reload or startup. Check before resolving paths or creating directories.
    if contents.len() as u64 > MAX_CONFIG_FILE_BYTES {
        return Err(config_file_too_large(path));
    }
    before_publish()?;
    // Preserve symlink-based dotfile setups. Renaming over `path` itself would
    // replace the link; resolving the complete chain lets us atomically
    // replace its target while leaving every user-managed link intact. The
    // lexical walk also supports a final target that does not exist yet.
    let destination = resolve_write_destination(path)?;
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let (temporary, mut file) = create_config_temporary(|| {
        config_temporary_path(&destination, std::process::id(), next_sequence())
    })?;
    let result: std::io::Result<ConfigWriteOutcome> = (|| {
        if let Ok(metadata) = fs::metadata(&destination) {
            file.set_permissions(metadata.permissions())?;
        }
        file.write_all(contents)?;
        file.sync_all()?;
        // Capture from the owned descriptor before publishing. A pathname stat
        // after rename could instead acknowledge a subsequent external edit.
        let revision = file.metadata().and_then(|metadata| metadata.modified());
        before_publish()?;
        if create_only {
            // Claim a missing path without replacing a concurrently created config.
            fs::hard_link(&temporary, &destination)?;
            fs::remove_file(&temporary)?;
        } else {
            fs::rename(&temporary, &destination)?;
        }
        Ok(ConfigWriteOutcome { revision })
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    // Once rename publishes the inode, this invocation no longer owns the
    // temporary pathname. A later directory-sync error must not remove a
    // different writer's newly created file at the same pathname.
    let outcome = result?;
    fs::File::open(parent)?.sync_all()?;
    Ok(outcome)
}

// ---------------------------------------------------------------------------
// Backend family — set once by main() before CONFIG is first accessed.
// ---------------------------------------------------------------------------

/// Which backend family is running.  All wayland variants (udev, x11, winit)
/// map to `Wayland`; only the native X11 backend maps to `X11`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendFamily {
    X11,
    Wayland,
}

static ACTIVE_BACKEND: OnceLock<BackendFamily> = OnceLock::new();

/// Called from main.rs immediately after the backend is resolved, before any
/// CONFIG access.  Subsequent calls are silently ignored.
pub fn set_backend_family(family: BackendFamily) {
    let _ = ACTIVE_BACKEND.set(family);
}

/// Returns the active backend family, defaulting to X11 if not yet set.
pub fn get_backend_family() -> BackendFamily {
    *ACTIVE_BACKEND.get().unwrap_or(&BackendFamily::X11)
}

/// Matches the bar installed by `scripts/install-jwm.sh` when the user
/// does not select another implementation explicitly.
pub const STATUS_BAR_NAME: &str = "winit_softbuffer_bar";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TomlConfig {
    pub appearance: AppearanceConfig,
    pub behavior: BehaviorConfig,
    pub status_bar: StatusBarConfig,
    /// None preserves legacy compatibility; explicit false overrides it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_shell: Option<DesktopShellConfig>,
    pub colors: ColorsConfig,
    pub keybindings: KeyBindingsConfig,
    pub mouse_bindings: MouseBindingsConfig,
    pub rules: Vec<RuleConfig>,
    /// Named scenes only refer to stable outputs/apps/provider sessions, never process IDs.
    #[serde(default = "crate::jwm::features::workscenes::defaults")]
    pub workscenes: Vec<crate::jwm::features::workscenes::Workscene>,
    pub layout: LayoutConfig,
    #[serde(default = "AnimationConfig::legacy_value")]
    pub animation: AnimationConfig,
    /// Native Wayland input policy. Omitted options retain device defaults.
    #[serde(default)]
    pub input: InputConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppearanceConfig {
    pub border_px: u32,
    pub gap_px: u32,
    pub snap: u32,
    /// Fontconfig/Xft-style font used by JWM-owned overlays such as the lock
    /// screen, application launcher and keybinding viewer.
    #[serde(alias = "dmenu_font")]
    pub system_ui_font: String,
    /// Physical pixels between the bar and output/workspace edges.
    pub status_bar_padding: i32,
    /// Physical cross-axis thickness: height at top/bottom, width at left/right.
    /// The spawned frontend divides this by its scale factor for logical layout.
    pub status_bar_height: i32,
    /// Xcursor theme name that decides the pointer's *shape/look*, e.g.
    /// "Adwaita", "Bibata-Modern-Ice", "capitaine-cursors".
    /// Must match an *installed* theme directory name under one of the icon
    /// search paths (`~/.local/share/icons`, `~/.icons`, `/usr/share/icons`,
    /// or `$XCURSOR_PATH`); the value is a directory name, not a display name.
    /// A name with no matching theme resolves to no images, so every backend
    /// silently falls back to its built-in glyph pointer and `cursor_size` is
    /// ignored — see the `[cursor]` warning logged by `XcursorImages`.
    /// Empty string = defer to the `XCURSOR_THEME` environment variable and
    /// then to "default". Applied by the Wayland DRM/KMS backend and exported
    /// to launched clients so the whole session shares one cursor style.
    #[serde(default)]
    pub cursor_theme: String,
    /// Pointer size in logical pixels — the macOS-style "pointer size" slider.
    /// Typical values: 24 (normal), 32/48/64 (progressively larger).
    /// 0 = defer to the `XCURSOR_SIZE` environment variable and then to 24.
    #[serde(default)]
    pub cursor_size: u32,
    /// Design language for the surfaces JWM draws itself — the debug HUD, the
    /// modal system-UI card, toasts and the volume/brightness OSD.
    ///
    /// * `"glass"` (default) — Apple's light frosted glass: each card samples
    ///   a blurred copy of the desktop behind it through a squircle mask,
    ///   refracts it at the bevel, and lifts it under a white veil with a rim
    ///   hairline.
    /// * `"glass-dark"` — the same optics under a graphite veil, for a dark UI.
    /// * `"aurora"` — the same optics under a deep indigo veil with an
    ///   aurora-teal rim: tinted glass rather than neutral.
    /// * `"material"` — opaque elevated cards with a drop shadow.
    /// * `"nord"` — flat cards in the Nord palette.
    /// * `"tokyo-night"` — flat cards in the Tokyo Night palette.
    /// * `"paper"` — flat off-white cards with dark ink; light without blur.
    ///
    /// The compositor keeps its blur chain alive for the glass themes even
    /// when `blur_enabled` is off; without a usable chain the cards fall back
    /// to flat translucent fills.
    ///
    /// Only affects JWM's own overlays; client windows are unchanged.
    #[serde(default = "default_ui_theme")]
    pub ui_theme: String,
    /// Multiplier for JWM-owned surface alpha; text opacity remains independent.
    #[serde(default = "default_ui_surface_opacity")]
    pub ui_surface_opacity: f32,
    /// Use an opaque Control Center without changing the theme or status bar.
    #[serde(default)]
    pub control_center_solid: bool,
    /// Logical density shared by semantic UI adapters; 1 preserves existing spacing.
    #[serde(default = "default_ui_density")]
    pub ui_density: f32,
}

fn default_ui_surface_opacity() -> f32 {
    1.0
}
fn default_ui_density() -> f32 {
    1.0
}

/// Where a freshly managed window is inserted into its monitor's client list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewClientPosition {
    /// Head of the list: the new window becomes master (dwm's `attach`).
    Master,
    /// End of the list: the new window trails every existing one.
    Tail,
    /// Directly behind the focused window.
    AfterFocused,
}

impl NewClientPosition {
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "tail" => NewClientPosition::Tail,
            "after_focused" => NewClientPosition::AfterFocused,
            _ => NewClientPosition::Master,
        }
    }
}

/// Which windows may start an interactive move/resize through the client
/// protocol (`_NET_WM_MOVERESIZE`: CSD title bars, invisible resize borders).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientMoveResize {
    /// Every window: floating windows move/resize, tiled windows reorder
    /// within the layout on move; master resize stays tiled, other resize floats.
    Always,
    /// Only windows that already float (default). A tiled window's layout
    /// slot cannot be disturbed by a client-side drag region.
    FloatingOnly,
    /// Ignore client move/resize requests entirely.
    Never,
}

impl ClientMoveResize {
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "always" => ClientMoveResize::Always,
            "never" => ClientMoveResize::Never,
            _ => ClientMoveResize::FloatingOnly,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BehaviorConfig {
    /// Start/reuse the shared Eva coordinator with this graphical session.
    #[serde(default = "default_true")]
    pub eva_companion_enabled: bool,
    pub focus_follows_new_window: bool,
    /// Put a window back where its application was last closed. Disabled by
    /// default: new windows use the focused monitor's active tags, subject to
    /// explicit rules and transient-parent placement. When enabled, closing a
    /// regular window records its monitor and tags under its WM_CLASS; the
    /// next window with that identity that JWM did not launch itself (a
    /// keybinding `spawn`, the launcher, a scratchpad, a shell panel) is
    /// placed there. Windows opened from a terminal, by an agent inside
    /// one, or by a running application all qualify. One that lands on
    /// another monitor or tag than the focused window never takes focus or
    /// switches the view; its tag is marked urgent instead. `[[rules]]`
    /// entries that pin tags or a monitor still win. See
    /// docs/window-placement.md.
    #[serde(default)]
    pub remember_closed_placement: bool,
    /// Where a newly-managed window lands in its monitor's client list, which
    /// is what decides its slot in tiling layouts:
    /// - "master" (default): head of the list, i.e. the master area (dwm-like);
    /// - "tail": end of the list, behind every existing window;
    /// - "after_focused": right behind the currently focused window, falling
    ///   back to "master" when nothing comparable is focused.
    /// Floating windows keep their own group at the end of the list either way.
    #[serde(default = "default_new_client_position")]
    pub new_client_position: String,
    /// Drag dead zone in pixels: an interactive move/resize only engages once
    /// the pointer has travelled this far from the press. Below it the button
    /// release is a plain click and the window is left untouched, so a
    /// click-and-hold can no longer accidentally pop a window out of the
    /// tiling layout.
    #[serde(default = "default_drag_threshold_px")]
    pub drag_threshold_px: u32,
    /// Which windows may start an interactive move/resize through the client
    /// protocol (`_NET_WM_MOVERESIZE`: CSD title bars, invisible resize
    /// borders):
    /// - "floating-only" (default): only already-floating windows respond;
    /// - "always": floating windows move/resize; tiled windows reorder
    ///   within the layout on move; master resize stays tiled, other resize floats;
    /// - "never": client requests are ignored entirely.
    #[serde(default = "default_client_moveresize")]
    pub client_moveresize: String,
    pub resize_hints: bool,
    pub lock_fullscreen: bool,
    #[serde(default)]
    pub compositor: bool,
    /// X11 compositor graphics API: "egl" (GLES 3, default), "glx" (legacy),
    /// or "auto" (prefer EGL/GLES and fall back to GLX).
    #[serde(default = "default_compositor_api")]
    pub compositor_api: String,
    /// Corner radius in pixels for window rounding (0 = sharp corners).
    #[serde(default = "default_corner_radius")]
    pub corner_radius: f32,
    /// Enable drop shadows behind windows.
    #[serde(default = "default_true")]
    pub shadow_enabled: bool,
    /// Shadow blur radius in pixels.
    #[serde(default = "default_shadow_radius")]
    pub shadow_radius: f32,
    /// Shadow offset (x, y) in pixels.
    #[serde(default = "default_shadow_offset")]
    pub shadow_offset: [f32; 2],
    /// Shadow color as [r, g, b, a] in 0.0..1.0 range.
    #[serde(default = "default_shadow_color")]
    pub shadow_color: [f32; 4],

    /// Multiplier on the shadow alpha of unfocused windows (0.0..1.0).
    /// 1.0 keeps every shadow equally strong; lower values let the focused
    /// window cast a visibly deeper shadow, a subtle depth cue
    /// (default 0.65).
    #[serde(default = "default_shadow_inactive_opacity")]
    pub shadow_inactive_opacity: f32,
    /// Opacity for unfocused windows (0.0..1.0). 1.0 = fully opaque (no dim).
    #[serde(default = "default_inactive_opacity")]
    pub inactive_opacity: f32,
    /// Opacity for active/focused windows (0.0..1.0). 1.0 = fully opaque.
    #[serde(default = "default_active_opacity")]
    pub active_opacity: f32,
    /// Enable background blur behind translucent windows.
    #[serde(default = "default_true")]
    pub blur_enabled: bool,
    /// Blur strength / number of passes (1..5). Higher = more blur.
    #[serde(default = "default_blur_strength")]
    pub blur_strength: u32,
    /// Automatically reduce blur quality during animations/transitions for better performance.
    #[serde(default = "default_true")]
    pub blur_quality_auto: bool,
    /// Enable fade-in/fade-out when windows map/unmap.
    #[serde(default = "default_true")]
    pub fading: bool,
    /// Fade-in step per frame (0.0..1.0). Higher = faster fade-in.
    #[serde(default = "default_fade_step")]
    pub fade_in_step: f32,
    /// Fade-out step per frame (0.0..1.0). Higher = faster fade-out.
    #[serde(default = "default_fade_step")]
    pub fade_out_step: f32,
    /// Window classes to exclude from shadows, e.g. ["Alacritty", "kitty"].
    #[serde(default)]
    pub shadow_exclude: Vec<String>,
    /// Per-window opacity rules, e.g. ["90:Alacritty", "85:kitty"].
    /// Format: "opacity_percent:class_name".
    #[serde(default)]
    pub opacity_rules: Vec<String>,
    /// Window classes to exclude from blur.
    #[serde(default)]
    pub blur_exclude: Vec<String>,
    /// Window classes that never play open/close effects: no fade, no scale
    /// animation, no open ripple, no close particles. Input-method candidate
    /// windows are why this exists. fcitx and ibus unmap and remap their
    /// popup on every keystroke, so any per-map effect turns typing into a
    /// flicker. The default covers the common input methods; set it to `[]`
    /// to animate everything again. Matched case-insensitively against the
    /// WM_CLASS class or the native Wayland app ID. Input method popups
    /// without an app ID use the input method executable name.
    #[serde(default = "default_fade_exclude")]
    pub fade_exclude: Vec<String>,
    /// Bar background material: false = transparent (default), true = frosted.
    /// Bundled bars receive this setting through their shared status snapshot;
    /// text and icons keep their own opacity. Explicit bar opacity overrides
    /// remain supported. Reloading config updates running bars.
    #[serde(default)]
    pub blur_status_bar: bool,
    /// Enable temporal blur reuse: blend current frame blur with previous frame for stable content.
    #[serde(default = "default_true")]
    pub blur_temporal_enabled: bool,
    /// Temporal blur mix ratio: 0.0 = all new, 1.0 = all previous frame. Default 0.8 = 80% prev + 20% new.
    #[serde(default = "default_temporal_blur_ratio")]
    pub blur_temporal_mix_ratio: f32,
    /// Dynamic blur strength based on monitor refresh rate (Hz). Format: "60:2,75:2.5,144:3.5".
    /// If monitor Hz not listed, uses closest lower Hz value. If no lower value, uses closest higher.
    #[serde(default = "default_blur_strength_by_hz")]
    pub blur_strength_by_hz: String,
    /// Per-monitor blur quality. Format: "primary:Full,secondary:Reduced".
    /// Monitors: "primary" (0), "secondary" (1), "tertiary" (2), etc.
    /// Quality: "Full", "Reduced", "Minimal".
    #[serde(default = "default_blur_quality_by_monitor")]
    pub blur_quality_by_monitor: String,
    /// Window classes to exclude from rounded corners.
    #[serde(default)]
    pub rounded_corners_exclude: Vec<String>,
    /// Detect windows that manage their own opacity (skip forced opacity).
    #[serde(default = "default_true")]
    pub detect_client_opacity: bool,
    /// Unredirect fullscreen windows for direct scanout (better perf).
    #[serde(default = "default_true")]
    pub fullscreen_unredirect: bool,
    /// VSync method: "global" (default), "oml_sync_control", "present".
    /// "oml_sync_control" uses GLX_OML_sync_control for per-window MSC-based vblank timing.
    /// "present" uses X11 Present extension for per-window independent presentation.
    /// Falls back to "global" if the selected method is unavailable.
    #[serde(default = "default_vsync_method")]
    pub vsync_method: String,
    /// Enable audio-video synchronization: windows with audio streams will render
    /// at their audio's frame rate instead of the compositor's fixed rate.
    #[serde(default = "default_true")]
    pub enable_audio_sync: bool,
    /// Audio buffer latency in milliseconds (used for sync calculations).
    #[serde(default = "default_audio_buffer_latency")]
    pub audio_buffer_latency_ms: u32,
    /// Enable Present extension for per-window independent presentation.
    #[serde(default = "default_true")]
    pub present_enabled: bool,

    // --- VRR (Variable Refresh Rate) Support ---
    /// Enable Variable Refresh Rate (VRR/G-Sync/FreeSync) support for game windows.
    ///
    /// On the Wayland/KMS backend this permits the per-frame presentation
    /// policy to assert `VRR_ENABLED` while a mapped fullscreen window covers
    /// an output, on connectors where VRR can change without a modeset. It is
    /// not asserted on a desktop with no fullscreen window: VRR on a static
    /// screen makes some panels flicker. A cursor over the window does not
    /// change it — only the content does. The backend keeps a per-output
    /// override that would win over this flag in both directions, but no IPC
    /// command exposes it yet.
    ///
    /// On X11 the X server owns DRM master, so no per-output toggle is
    /// reachable: this flag only feeds the HUD/metrics "VRR active" state there,
    /// and actual VRR comes from `fullscreen_unredirect` plus driver-side
    /// configuration (e.g. amdgpu VariableRefresh).
    #[serde(default = "default_true")]
    pub vrr_enabled: bool,
    /// Minimum FPS for VRR range (Hz).
    #[serde(default = "default_vrr_min_fps")]
    pub vrr_min_fps: u32,
    /// Maximum FPS for VRR range (Hz).
    #[serde(default = "default_vrr_max_fps")]
    pub vrr_max_fps: u32,
    /// Window classes to treat as games (enable VRR when focused).
    /// Examples: ["steam", "lutris", "wine", "minecraft"].
    #[serde(default)]
    pub game_classes: Vec<String>,

    /// Allow wlr-output-management clients (kanshi, wlr-randr) to perform a
    /// real DRM modeset on Apply.
    /// Default false: jwm advertises mode information but rejects mode changes
    /// at the Apply step until explicitly enabled. Also permits staged GLES
    /// framebuffer resizing for supported layouts on the transactional path.
    #[serde(default)]
    pub wlr_output_mgmt_allow_modeset: bool,

    // --- Wayland optional protocol globals ---
    /// Publish zwlr_screencopy_manager_v1 for grim/slurp-style screenshots.
    #[serde(default = "default_true")]
    pub wayland_enable_screencopy: bool,
    /// Publish wp_tearing_control_manager_v1 for game/latency hints.
    #[serde(default = "default_true")]
    pub wayland_enable_tearing_control: bool,
    /// Honor committed async hints on eligible native KMS direct flips.
    /// Keep the experimental opt-in out of generated defaults so installing
    /// this version alone does not reset a customized configuration.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wayland_allow_async_flip: bool,
    /// Let a faster KMS display advance during a slower display's page
    /// flip. Shared color, lock, capture and recovery transactions stay
    /// serialized. Experimental until validated on physical mixed modes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wayland_mixed_refresh: bool,
    /// Publish wp_color_manager_v1. Default off until users opt into advanced
    /// client color protocol negotiation.
    #[serde(default)]
    pub wayland_enable_color_management: bool,
    /// Publish zwlr_output_manager_v1 for kanshi/wlr-randr.
    #[serde(default = "default_true")]
    pub wayland_enable_output_management: bool,
    /// Publish zwlr_output_power_manager_v1 for DPMS tools.
    #[serde(default = "default_true")]
    pub wayland_enable_output_power: bool,
    /// Publish ext_workspace_manager_v1 for bars/task switchers.
    #[serde(default = "default_true")]
    pub wayland_enable_workspace: bool,
    /// Publish ext-image-copy-capture protocol globals.
    #[serde(default = "default_true")]
    pub wayland_enable_image_copy_capture: bool,
    /// Publish zwlr_gamma_control_manager_v1 for wlsunset/gammastep.
    #[serde(default = "default_true")]
    pub wayland_enable_gamma_control: bool,
    /// Publish zwlr_foreign_toplevel_manager_v1 for taskbars/window tools.
    #[serde(default = "default_true")]
    pub wayland_enable_foreign_toplevel_management: bool,
    /// Publish zwlr_virtual_pointer_manager_v1 for remote-control tools.
    #[serde(default = "default_true")]
    pub wayland_enable_virtual_pointer: bool,

    // --- Feature 1: Window borders ---
    /// Enable window border/outline rendering.
    #[serde(default = "default_true")]
    pub border_enabled: bool,
    /// Border width in pixels.
    #[serde(default = "default_border_width")]
    pub border_width: f32,
    /// Border color for focused window [r, g, b, a].
    #[serde(default = "default_border_color_focused")]
    pub border_color_focused: [f32; 4],
    /// Border color for unfocused windows [r, g, b, a].
    #[serde(default = "default_border_color_unfocused")]
    pub border_color_unfocused: [f32; 4],

    // --- Client window border glow ---
    /// Enable the compositor-drawn directional outer glow around client windows.
    #[serde(default = "default_true")]
    pub border_glow_enabled: bool,
    /// Restrict the glow to the focused client window.
    #[serde(default = "default_true")]
    pub border_glow_focused_only: bool,
    /// Maximum glow reach outside the client rectangle, in pixels.
    #[serde(default = "default_border_glow_radius")]
    pub border_glow_radius: f32,
    /// Multiplier applied to the configured glow alpha.
    #[serde(default = "default_border_glow_intensity")]
    pub border_glow_intensity: f32,
    /// Glow color as [r, g, b, a] in the 0.0..1.0 range.
    #[serde(default = "default_border_glow_color")]
    pub border_glow_color: [f32; 4],
    /// Case-insensitive class/app-id substrings allowed to glow. Empty means all clients.
    #[serde(default)]
    pub border_glow_include: Vec<String>,
    /// Case-insensitive class/app-id substrings excluded from glow; takes precedence.
    #[serde(default)]
    pub border_glow_exclude: Vec<String>,

    // --- Gradient border (focused window) ---
    /// Draw the focused window's border as a two-color linear gradient
    /// instead of the flat `border_color_focused`. Enabled by default.
    #[serde(default = "default_true")]
    pub border_gradient_enabled: bool,
    /// Gradient start color as [r, g, b, a] in the 0.0..1.0 range.
    #[serde(default = "default_border_gradient_color_a")]
    pub border_gradient_color_a: [f32; 4],
    /// Gradient end color as [r, g, b, a] in the 0.0..1.0 range.
    #[serde(default = "default_border_gradient_color_b")]
    pub border_gradient_color_b: [f32; 4],
    /// Gradient direction in degrees. 0 = left→right, 90 = top→bottom.
    #[serde(default = "default_border_gradient_angle")]
    pub border_gradient_angle: f32,
    /// Gradient rotation speed in degrees per second. 0 keeps the gradient
    /// static; non-zero slowly rotates the direction (costs continuous
    /// redraws while a focused window is visible).
    #[serde(default)]
    pub border_gradient_speed: f32,

    // --- Feature 3: Per-window corner radius ---
    /// Per-window corner radius rules, e.g. ["0:Alacritty", "20:firefox"].
    /// Format: "radius:class_name".
    #[serde(default)]
    pub corner_radius_rules: Vec<String>,

    // --- Feature 4: Window scale (PiP/overview) ---
    /// Window classes that should render at a smaller scale (PiP mode).
    #[serde(default)]
    pub scale_rules: Vec<String>,

    // --- Feature 8: Color temperature / night mode ---
    /// Color temperature shift: 0.0 = neutral, >0 = warm (night mode), <0 = cool.
    #[serde(default)]
    pub color_temperature: f32,
    /// Saturation multiplier: 1.0 = normal, 0.0 = grayscale.
    #[serde(default = "default_one")]
    pub saturation: f32,
    /// Brightness multiplier.
    #[serde(default = "default_one")]
    pub brightness: f32,
    /// Contrast multiplier.
    #[serde(default = "default_one")]
    pub contrast: f32,

    // --- Feature 10: Invert / accessibility ---
    /// Invert all colors (accessibility).
    #[serde(default)]
    pub invert_colors: bool,
    /// Force grayscale (accessibility).
    #[serde(default)]
    pub grayscale: bool,

    // --- P3: HDR / 10-bit output ---
    /// Enable JWM's HDR post-processing policy. This does not currently enable
    /// DRM HDR signalling; the Udev backend keeps `HDR_OUTPUT_METADATA`
    /// fail-closed until KMS-external elements join the color pipeline.
    #[serde(default)]
    pub hdr_enabled: bool,
    /// Target display peak luminance in nits (400=HDR400, 600=HDR600, 1000=HDR1000).
    #[serde(default = "default_hdr_peak_nits")]
    pub hdr_peak_nits: f32,
    /// Tone mapping method: "none", "reinhard", "aces".
    #[serde(default = "default_tone_mapping_method")]
    pub tone_mapping_method: String,
    /// Apply per-surface wp-color-management transforms in the window shader.
    /// With `scene_linear_compositing`, described surfaces are decoded and
    /// mapped into the normalized linear-sRGB common workspace; the output
    /// gamut/transfer step is deferred. Without that workspace, the historical
    /// encoded path still targets the window's largest-overlap output. Default
    /// off — the math is pixel-tested but still awaits broad HW visual checks.
    /// When off, described and undescribed content retain the legacy sRGB
    /// assumption; renderer-wide alpha and safety fixes still apply.
    #[serde(default)]
    pub color_management_render_path: bool,

    /// SOTA #2: composite windows and scene-linear-aware overlays in an FP16,
    /// normalized linear-sRGB common workspace. On a safe frame tail, supported
    /// physical output regions receive their own gamut/transfer encode, or all
    /// participating CRTCs coherently own the matching CTM+LUT pair. Encoded
    /// late overlays, KMS-external elements/capture, unsupported topology or a
    /// missing FP16 target select the conservative global-sRGB route. Because
    /// the normal desktop cursor is currently KMS-external, that fallback is
    /// expected for most interactive frames. Wallpaper, shadows and blur are
    /// still assembled encoded then decoded once, so this does not claim a
    /// physically linear blur. Requires `color_management_render_path`; costs
    /// one FP16 target plus decode/finalization passes. Default off.
    #[serde(default)]
    pub scene_linear_compositing: bool,

    /// Offload final linear-sRGB→output gamut and transfer work as one CRTC
    /// `CTM` + `GAMMA_LUT` pair. It is active only when every participating,
    /// DPMS-on output supports and accepts both properties and the frame tail
    /// is linear-safe; a LUT without its CTM is rolled back. Delivery ownership
    /// is all-or-nothing across outputs. Otherwise the renderer uses eligible
    /// software output regions or the global-sRGB fallback. Default off pending
    /// HW visual A/B.
    #[serde(default)]
    pub kms_color_pipeline_offload: bool,

    // --- Feature 11: Performance debug HUD ---
    /// Show FPS / frame time debug overlay.
    #[serde(default)]
    pub debug_hud: bool,

    // --- Phase 2 Optimizations ---
    /// Enable frame profiling (logs zone timing every 5s).
    #[serde(default)]
    pub profiling_enabled: bool,
    /// Enable direct scanout for fullscreen windows (bypass compositor).
    #[serde(default = "default_true")]
    pub direct_scanout_enabled: bool,
    /// Enable GL state tracking to avoid redundant state changes.
    #[serde(default = "default_true")]
    pub gl_state_tracking_enabled: bool,

    // --- Feature 13: Blur mask / frame extents ---
    /// Exclude window frame/title area from blur (use _NET_FRAME_EXTENTS).
    #[serde(default)]
    pub blur_use_frame_extents: bool,

    // --- Feature 14: Shadow shape / non-uniform offset ---
    /// Extra shadow offset for bottom edge (heavier shadow below).
    #[serde(default = "default_shadow_bottom_extra")]
    pub shadow_bottom_extra: f32,

    // --- Tag-switch transition mode ---
    /// Workspace switch transition mode: "slide", "cube", "fade", "flip", "zoom", "stack", "blinds", "coverflow" (default), "helix", "portal", "book", "none".
    #[serde(default = "default_transition_mode")]
    pub transition_mode: String,

    // --- Window open/close animation ---
    /// Animate window open/close (default true). The style is picked by
    /// `window_animation_style`.
    #[serde(default = "default_true")]
    pub window_animation: bool,
    #[serde(default = "default_window_animation_scale")]
    pub window_animation_scale: f32,
    /// Open/close animation style: "scale" (default), "fade", "slide".
    #[serde(default = "default_window_animation_style")]
    pub window_animation_style: String,

    // --- Dim inactive windows ---
    #[serde(default = "default_one")]
    pub inactive_dim: f32,

    // --- Desaturate inactive windows ---
    /// How far unfocused windows shift toward grayscale: 0.0 keeps full
    /// color, 1.0 renders them fully desaturated (default 0.25). Combines
    /// with `inactive_dim` and `inactive_opacity` to make the focused
    /// window pop.
    #[serde(default = "default_inactive_desaturate")]
    pub inactive_desaturate: f32,

    // --- Screen edge glow ---
    #[serde(default)]
    pub edge_glow: bool,
    #[serde(default = "default_edge_glow_color")]
    pub edge_glow_color: [f32; 4],
    #[serde(default = "default_edge_glow_width")]
    pub edge_glow_width: f32,

    // --- Attention animation (urgent pulse) ---
    #[serde(default = "default_true")]
    pub attention_animation: bool,
    #[serde(default = "default_attention_color")]
    pub attention_color: [f32; 4],

    // --- PiP visual treatment ---
    #[serde(default = "default_pip_border_color")]
    pub pip_border_color: [f32; 4],
    #[serde(default = "default_pip_border_width")]
    pub pip_border_width: f32,

    // --- Night light ---
    #[serde(default)]
    pub night_light: bool,
    #[serde(default = "default_night_light_temp")]
    pub night_light_temp: f32,
    #[serde(default = "default_night_light_start")]
    pub night_light_start: String,
    #[serde(default = "default_night_light_end")]
    pub night_light_end: String,
    #[serde(default = "default_night_light_transition")]
    pub night_light_transition_mins: u32,

    // --- Session menu ---
    // Commands the session menu runs. Each is parsed into argv without a
    // shell; quotes preserve spaces, while operators remain literal. Logout
    // is handled inside JWM (it quits the window manager) and has no command.
    #[serde(default = "default_suspend_command")]
    pub suspend_command: String,
    #[serde(default = "default_hibernate_command")]
    pub hibernate_command: String,
    #[serde(default = "default_reboot_command")]
    pub reboot_command: String,
    #[serde(default = "default_shutdown_command")]
    pub shutdown_command: String,

    // --- Magnifier ---
    #[serde(default)]
    pub magnifier_enabled: bool,
    #[serde(default = "default_magnifier_radius")]
    pub magnifier_radius: f32,
    #[serde(default = "default_magnifier_zoom")]
    pub magnifier_zoom: f32,

    // --- Window 3D tilt ---
    #[serde(default)]
    pub window_tilt: bool,
    #[serde(default = "default_tilt_amount")]
    pub tilt_amount: f32,
    #[serde(default = "default_tilt_perspective")]
    pub tilt_perspective: f32,
    #[serde(default = "default_tilt_speed")]
    pub tilt_speed: f32,
    #[serde(default = "default_tilt_grid")]
    pub tilt_grid: u32,

    // --- Frosted glass ---
    #[serde(default)]
    pub frosted_glass_rules: Vec<String>,
    #[serde(default = "default_frosted_glass_strength")]
    pub frosted_glass_strength: u32,

    // --- Alt-Tab window overview ---
    #[serde(default = "default_true")]
    pub overview_enabled: bool,
    #[serde(default = "default_overview_gap")]
    pub overview_thumbnail_gap: f32,

    // --- Wobbly windows ---
    #[serde(default)]
    pub wobbly_windows: bool,
    #[serde(default = "default_wobbly_stiffness")]
    pub wobbly_stiffness: f32,
    #[serde(default = "default_wobbly_damping")]
    pub wobbly_damping: f32,
    #[serde(default = "default_wobbly_restore_stiffness")]
    pub wobbly_restore_stiffness: f32,
    #[serde(default = "default_wobbly_grid_size")]
    pub wobbly_grid_size: u32,

    // --- Particle effects ---
    #[serde(default)]
    pub particle_effects: bool,
    #[serde(default = "default_particle_count")]
    pub particle_count: u32,
    #[serde(default = "default_particle_lifetime")]
    pub particle_lifetime: f32,
    #[serde(default = "default_particle_gravity")]
    pub particle_gravity: f32,

    // --- Expose/Mission Control ---
    #[serde(default = "default_true")]
    pub expose_enabled: bool,
    #[serde(default = "default_expose_gap")]
    pub expose_gap: f32,

    // --- Tags overview (all-tags grid) ---
    #[serde(default = "default_true")]
    pub tags_overview_enabled: bool,

    // --- Smart Snap Preview ---
    #[serde(default = "default_true")]
    pub snap_preview: bool,
    /// Offer a second window after a floating split is dropped.
    #[serde(default = "default_true")]
    pub snap_assist: bool,
    #[serde(default = "default_snap_preview_color")]
    pub snap_preview_color: [f32; 4],
    #[serde(default = "default_snap_animation_duration_ms")]
    pub snap_animation_duration_ms: u64,

    // --- Window Peek (Boss Key) ---
    #[serde(default = "default_true")]
    pub peek_enabled: bool,
    #[serde(default)]
    pub peek_exclude: Vec<String>,

    // --- Window Tabs ---
    /// Strip across the top of a monitor's tiling area, one cell per tiled
    /// window. It is drawn in the `appearance.ui_theme` palette, like every
    /// other surface JWM paints itself, so it has no colors of its own.
    #[serde(default = "default_true")]
    pub window_tabs: bool,
    #[serde(default = "default_tab_bar_height")]
    pub tab_bar_height: f32,

    // --- Motion trail (drag ghosting) ---
    /// Enable motion trail ghost copies when dragging windows.
    #[serde(default = "default_true")]
    pub motion_trail: bool,
    /// Number of ghost frames in the motion trail.
    #[serde(default = "default_motion_trail_frames")]
    pub motion_trail_frames: u32,
    /// Base opacity for motion trail ghosts (0.0..1.0).
    #[serde(default = "default_motion_trail_opacity")]
    pub motion_trail_opacity: f32,

    // --- Genie minimize animation ---
    /// Enable genie/magic lamp minimize animation.
    #[serde(default = "default_true")]
    pub genie_minimize: bool,
    /// Duration of the genie animation in milliseconds.
    #[serde(default = "default_genie_duration")]
    pub genie_duration_ms: u64,

    // --- Window open ripple ---
    /// Enable ripple distortion effect when a window opens.
    #[serde(default)]
    pub ripple_on_open: bool,
    /// Duration of the ripple effect in seconds.
    #[serde(default = "default_ripple_duration")]
    pub ripple_duration: f32,
    /// Amplitude of the ripple distortion in UV space.
    #[serde(default = "default_ripple_amplitude")]
    pub ripple_amplitude: f32,

    // --- Focus switch highlight ---
    /// Enable a smooth border highlight on focus change.
    #[serde(default = "default_true")]
    pub focus_highlight: bool,
    /// Focus highlight border color [r, g, b, a].
    #[serde(default = "default_focus_highlight_color")]
    pub focus_highlight_color: [f32; 4],
    /// Duration of focus highlight in milliseconds.
    #[serde(default = "default_focus_highlight_duration")]
    pub focus_highlight_duration_ms: u64,

    // --- Wallpaper crossfade ---
    /// Enable smooth crossfade when wallpaper changes.
    #[serde(default = "default_true")]
    pub wallpaper_crossfade: bool,
    /// Duration of wallpaper crossfade in milliseconds.
    #[serde(default = "default_wallpaper_crossfade_duration")]
    pub wallpaper_crossfade_duration_ms: u64,

    // --- Phase 6: Accessibility & Utility ---
    /// Colorblind correction mode: "", "deuteranopia", "protanopia", "tritanopia".
    #[serde(default)]
    pub colorblind_mode: String,
    /// Annotation pen color [r, g, b, a].
    #[serde(default = "default_annotation_color")]
    pub annotation_color: [f32; 4],
    /// Annotation pen width in pixels.
    #[serde(default = "default_annotation_line_width")]
    pub annotation_line_width: f32,
    /// Freeze the fully composited desktop behind the interactive screenshot
    /// selector/editor. Disable this to keep client windows and animations
    /// live while a region is selected or annotated.
    #[serde(default = "default_true")]
    pub screenshot_freeze_enabled: bool,

    // --- Phase 7: Diagnostics ---
    /// Enable shader hot reload from files.
    #[serde(default)]
    pub shader_hot_reload: bool,
    /// Directory path to watch for shader files.
    #[serde(default)]
    pub shader_dir: String,
    /// Enable extended debug HUD (draw calls, texture memory, etc.).
    #[serde(default)]
    pub debug_hud_extended: bool,
    /// Recording FPS (frames per second) for screen recording.
    #[serde(default = "default_recording_fps")]
    pub recording_fps: u32,
    /// Recording bitrate (e.g. "20M", "10M", "5000k"). Used by NVENC and software encoders.
    #[serde(default = "default_recording_bitrate")]
    pub recording_bitrate: String,
    /// Recording quality (QP value 0-51, lower=better). Used by VAAPI (CQP mode).
    #[serde(default = "default_recording_quality")]
    pub recording_quality: u32,
    /// Recording encoder: "auto" (probe NVENC>VAAPI>SW), "nvenc", "vaapi", "software".
    #[serde(default = "default_recording_encoder")]
    pub recording_encoder: String,
    /// Cap the encoded height, scaling the capture down to fit and preserving
    /// aspect ratio. 0 records at the captured resolution.
    ///
    /// A cap too small to make a picture is ignored.
    ///
    /// Everything downstream scales with the pixel count, so capping a 4K
    /// display to 1080p cuts the readback, the pipe and the encoder to a
    /// quarter. The downscale itself is free: the capture blit already resamples
    /// the region into the output.
    #[serde(default)]
    pub recording_max_height: u32,
    /// Recording output directory (empty = $XDG_VIDEOS_DIR or ~/Videos).
    #[serde(default)]
    pub recording_output_dir: String,
    /// Capture microphone audio alongside screen recordings.
    #[serde(default = "default_true")]
    pub recording_audio_enabled: bool,
    /// ALSA capture device used for the screen recording audio track.
    #[serde(default = "default_audio_recording_device")]
    pub recording_audio_device: String,
    /// AAC bitrate for the screen recording audio track.
    #[serde(default = "default_recording_audio_bitrate")]
    pub recording_audio_bitrate: String,
    /// ALSA capture device used by the built-in audio recorder.
    #[serde(default = "default_audio_recording_device")]
    pub audio_recording_device: String,
    /// Standalone recorder backend: "auto", "direct", or "ffmpeg".
    #[serde(default = "default_audio_recording_backend")]
    pub audio_recording_backend: String,
    /// Default standalone recording format: "wav", "flac", "opus", or "mp3".
    #[serde(default = "default_audio_recording_format")]
    pub audio_recording_format: String,
    /// Bitrate used for standalone Opus and MP3 recording.
    #[serde(default = "default_recording_audio_bitrate")]
    pub audio_recording_bitrate: String,
    /// Audio recording output directory (empty = $XDG_MUSIC_DIR or ~/Music).
    #[serde(default)]
    pub audio_recording_output_dir: String,
    /// Requested WAV sample rate. ALSA may negotiate the nearest supported rate.
    #[serde(default = "default_audio_recording_sample_rate")]
    pub audio_recording_sample_rate: u32,
    /// Requested capture channels (1 or 2).
    #[serde(default = "default_audio_recording_channels")]
    pub audio_recording_channels: u16,

    // --- Idle ---
    /// Seconds of inactivity before the screen dims. 0 switches the stage off.
    #[serde(default = "default_idle_dim_secs")]
    pub idle_dim_secs: u64,
    /// Fraction of normal brightness while dimmed.
    #[serde(default = "default_idle_dim_level")]
    pub idle_dim_level: f32,
    /// Seconds of inactivity before the built-in lock screen appears. 0 (the
    /// default) switches it off: unlocking needs PAM, and a session that
    /// cannot reach PAM would be locked out of itself, so turning this on is
    /// a decision only the user can make.
    ///
    /// A non-zero value below
    /// [`MIN_LOCK_SECS`](crate::jwm::features::idle::MIN_LOCK_SECS) is raised
    /// to it: a one-second lock re-locks faster than a password can be typed.
    #[serde(default)]
    pub idle_lock_secs: u64,
    /// Seconds of inactivity before `idle_screen_off_command` runs. 0, or an
    /// empty command, switches the stage off.
    #[serde(default)]
    pub idle_screen_off_secs: u64,
    /// Command that powers the displays down, e.g. `xset dpms force off` or
    /// `wlopm --off '*'`. JWM does not do this itself: which knob is right
    /// depends on the session, and getting it wrong leaves a black screen.
    #[serde(default)]
    pub idle_screen_off_command: String,
    /// Command that powers the displays back up on the next input. Needed
    /// only for tools that do not restore themselves.
    #[serde(default)]
    pub idle_screen_on_command: String,

    /// Show CPU, memory and network rows in the control center. Switching it
    /// off also stops the sampling: without the rows there is nothing to read
    /// `/proc` for.
    #[serde(default = "default_true")]
    pub resource_rows: bool,

    // --- Wallpaper ---
    /// Path to wallpaper image file (empty = solid black background).
    /// Used as the default wallpaper for all monitors unless overridden by wallpaper_monitors.
    #[serde(default)]
    pub wallpaper: String,
    /// Real minutes per h24 HEIC/HEIF day. 1440 follows local civil time.
    #[serde(default = "default_wallpaper_heic_day_minutes")]
    pub wallpaper_heic_day_minutes: u32,
    /// Optional live wallpaper. Static paths and daily rotation remain fallbacks.
    #[serde(default = "default_wallpaper_rotation")]
    pub wallpaper_effect: String,
    /// Equirectangular Earth day texture; empty resolves the installed bundled asset.
    #[serde(default)]
    pub wallpaper_earth_texture: String,
    /// Equirectangular Moon texture; empty resolves the installed bundled asset.
    #[serde(default)]
    pub wallpaper_moon_texture: String,
    /// Stable connector-name assignments for earth-moon layout (earth or moon).
    #[serde(default)]
    pub wallpaper_astronomy_bodies: std::collections::BTreeMap<String, String>,
    /// Global celestial scene. Earth/Moon retain their UTC illumination.
    /// Per-output scene assignments take effect in independent layout.
    #[serde(default = "default_wallpaper_astronomy_scene")]
    pub wallpaper_astronomy_scene: String,
    /// Connector-stable scene assignments. Nonempty groups share one canvas;
    /// disconnected entries remain configured for their next hotplug.
    #[serde(default)]
    pub wallpaper_astronomy_outputs: std::collections::BTreeMap<String, AstronomyOutputConfig>,
    /// "scientific" lighting or an explicitly "illustrative" presentation.
    /// Solar-system distances are compressed and body sizes enlarged in both.
    #[serde(default = "default_wallpaper_astronomy_presentation")]
    pub wallpaper_astronomy_presentation: String,
    /// Milky Way only. "atlas" labels objects, "lines" hides names, "off" hides all guides.
    #[serde(default = "default_wallpaper_galaxy_guide")]
    pub wallpaper_galaxy_guide: String,
    /// "ephemeris" uses approximate JPL positions; "illustrative" is a tour.
    #[serde(default = "default_wallpaper_solar_orbit_mode")]
    pub wallpaper_solar_orbit_mode: String,
    /// Solar date-derived orbital-clock multiplier, 0..=1,000,000. Zero pauses
    /// ephemeris orbits; the separate illustrative tour does not use this clock.
    /// Never alters Earth/Moon astronomy's real UTC day/night illumination.
    #[serde(default = "default_wallpaper_solar_time_scale")]
    pub wallpaper_solar_time_scale: f64,
    /// Solar orbital-clock offset from current UTC, -19000..=8500 days.
    /// The renderer separately checks the JPL approximation's date validity.
    #[serde(default)]
    pub wallpaper_solar_time_offset_days: f64,
    /// Solar-system self-spin multiplier, finite 0..=10000.
    /// 0 pauses spin; 1 is real time; 718.035 gives Earth a 120-second sidereal day.
    /// Independent of orbital playback and the Earth/Moon astronomy settings.
    #[serde(default = "default_wallpaper_solar_spin_speed")]
    pub wallpaper_solar_spin_speed: f64,
    /// Decorative galaxy travel: minutes per revolution, 0 disables, 1..=525600.
    #[serde(default = "default_wallpaper_sky_rotation_minutes")]
    pub wallpaper_sky_rotation_minutes: u32,
    /// Earth camera: "fixed" (default) or "rotating" for an arbitrary-axis tour.
    #[serde(default = "default_wallpaper_earth_view")]
    pub wallpaper_earth_view: String,
    /// Earth camera latitude in degrees, -90..=90; positive is north.
    /// The default frames Guangzhou's city-level point, not a precise device location.
    #[serde(default = "default_wallpaper_earth_latitude")]
    pub wallpaper_earth_latitude: f64,
    /// Earth camera longitude in degrees, -180..=180; positive is east.
    /// This is the fixed view's center or the rotating view's starting meridian.
    #[serde(default = "default_wallpaper_earth_longitude")]
    pub wallpaper_earth_longitude: f64,
    /// Initial Earth camera roll in degrees, -180..=180; positive is clockwise on screen.
    #[serde(default)]
    pub wallpaper_earth_roll: f64,
    /// Earth tour axis [x, y, z] in body coordinates; normalized when used.
    /// Finite components in -1..=1, at least one nonzero; negate to reverse.
    #[serde(
        default = "default_wallpaper_rotation_axis",
        deserialize_with = "deserialize_wallpaper_rotation_axis"
    )]
    pub wallpaper_earth_rotation_axis: [f64; 3],
    /// Earth spin period in minutes, 1..=525600 (default: one day).
    /// Active only with wallpaper_earth_view = "rotating".
    #[serde(default = "default_wallpaper_earth_rotation_minutes")]
    pub wallpaper_earth_rotation_minutes: u32,
    /// Moon texture view: "fixed" or "rotating" (default, preserving legacy spin).
    #[serde(default = "default_wallpaper_moon_view")]
    pub wallpaper_moon_view: String,
    /// Moon texture latitude in degrees, -90..=90; positive is north.
    #[serde(default = "default_wallpaper_moon_latitude")]
    pub wallpaper_moon_latitude: f64,
    /// Moon texture longitude in degrees, -180..=180; positive is east.
    #[serde(default)]
    pub wallpaper_moon_longitude: f64,
    /// Initial Moon texture roll in degrees, -180..=180; positive is clockwise on screen.
    #[serde(default)]
    pub wallpaper_moon_roll: f64,
    /// Moon presentation axis [x, y, z] in body coordinates; normalized when used.
    /// Finite components in -1..=1, at least one nonzero; negate to reverse.
    #[serde(
        default = "default_wallpaper_rotation_axis",
        deserialize_with = "deserialize_wallpaper_rotation_axis"
    )]
    pub wallpaper_moon_rotation_axis: [f64; 3],
    /// Moon spin period in minutes, 1..=525600 (default: approximately 27.32 days).
    /// Active only with wallpaper_moon_view = "rotating"; lunar phase stays real time.
    #[serde(default = "default_wallpaper_moon_rotation_minutes")]
    pub wallpaper_moon_rotation_minutes: u32,
    /// Legacy astronomy presentation timezone source: system or configured.
    /// Does not change the Earth camera or physical sunlight direction.
    #[serde(default = "default_wallpaper_astronomy_timezone")]
    pub wallpaper_astronomy_timezone: String,
    /// Legacy astronomy presentation UTC offset; does not change Earth framing or sunlight.
    #[serde(default = "default_wallpaper_timezone_offset_hours")]
    pub wallpaper_timezone_offset_hours: i32,
    /// Celestial placement: span, mirror, or independent connector/group scenes.
    /// Legacy per-output Earth and earth-moon retain their original semantics.
    /// Independent of wallpaper_mode, which scales static image wallpapers.
    #[serde(default = "default_wallpaper_astronomy_layout")]
    pub wallpaper_astronomy_layout: String,
    /// Wallpaper display mode: "fill" (crop to fill), "fit" (letterbox), "stretch", "center".
    #[serde(default = "default_wallpaper_mode")]
    pub wallpaper_mode: String,
    /// "off" keeps static wallpapers; "daily" rotates the collection below
    /// by local calendar date, assigning different images to output slots.
    /// Daily rotation takes precedence over static monitor/tag overrides.
    #[serde(default = "default_wallpaper_rotation")]
    pub wallpaper_rotation: String,
    /// Ordered, unique wallpaper paths for daily rotation. Static wallpaper
    /// settings remain intact and take effect again when rotation is off.
    #[serde(default)]
    pub wallpaper_rotation_paths: Vec<String>,
    /// Session-only manual choice for one local civil day. Never serialized
    /// into TOML/IPC configuration; clones retain it, reloads discard it.
    #[serde(skip)]
    pub(crate) wallpaper_daily_pick: Option<(i32, String)>,
    /// Remember what was copied, so the clipboard picker has something to
    /// offer. Memory only: the history is never written to disk and does not
    /// survive a restart. Offers marked as secrets are never recorded.
    #[serde(default = "default_clipboard_history")]
    pub clipboard_history: bool,
    /// Show the film-strip layout picker when cycling layouts, instead of
    /// switching silently. The picker still cycles on every press of the same
    /// key, so turning this off only removes the panel. Needs the compositor;
    /// without one, cycling falls back to switching silently anyway.
    #[serde(default = "default_true")]
    pub layout_picker: bool,
    /// Directory the wallpaper picker lists. Empty means "beside the current
    /// wallpaper", then ~/Pictures/Wallpapers, then ~/Pictures.
    #[serde(default)]
    pub wallpaper_dir: String,
    /// Take the border, gradient and glow colours from the wallpaper whenever
    /// it changes. On by default: a shell that matches the picture behind it
    /// is what the wallpaper is for. The colours are only overwritten in
    /// memory — the config file is never rewritten, so setting this to false
    /// and reloading restores whatever is on disk.
    #[serde(default = "default_true")]
    pub wallpaper_colors: bool,
    /// Per-monitor wallpaper overrides. Each entry specifies a monitor index and its wallpaper.
    /// Monitor index 0 is the primary monitor, 1 is the second, etc.
    /// Monitors without an entry fall back to the global `wallpaper` setting.
    #[serde(default)]
    pub wallpaper_monitors: Vec<WallpaperMonitorConfig>,
    /// Per-tag wallpaper overrides. Each entry specifies a tag (and optionally monitor)
    /// with its own wallpaper. Resolution priority when the tag is active:
    /// tag-specific (monitor match) > tag-specific (any monitor) > monitor override > global.
    #[serde(default)]
    pub wallpaper_tags: Vec<WallpaperTagConfig>,

    // --- Window swallowing ---
    /// Hide a terminal window when a child process opens its own window
    /// using X11 _NET_WM_PID or the Wayland client PID and /proc ancestry.
    #[serde(default = "default_true")]
    pub swallow_enabled: bool,
    /// Class names of terminals that may be swallowed. Empty = no swallowing.
    /// Match is case-insensitive against both class and instance.
    #[serde(default)]
    pub swallow_terminals: Vec<String>,
    /// Class names that should NEVER swallow their parent (popups, menus, etc).
    #[serde(default)]
    pub swallow_exceptions: Vec<String>,

    // --- Scrolling layout identity ---
    /// Default scrolling column width rules. Format: "factor:pattern"; pattern
    /// is matched as a substring against window name, class, or instance when a
    /// new window creates a new scrolling column. Example: "1.35:Firefox".
    #[serde(default)]
    pub scrolling_column_width_rules: Vec<String>,

    // --- Native touchpad gestures (Wayland udev and X11 XI2.4) ---
    /// Touchpad swipe-gesture bindings. 3+ finger swipes are intercepted only
    /// when their finger count has at least one configured binding; 1- and
    /// 2-finger swipes continue to forward to clients. By default, three-finger
    /// left/right switches tags, up minimizes, and down opens restore preview.
    /// An explicit [] disables these defaults.
    #[serde(default = "default_gesture_swipe")]
    pub gesture_swipe: Vec<GestureSwipeConfig>,
    /// Minimum cumulative pixel delta along the dominant axis before a swipe
    /// triggers its action. Smaller = more sensitive. Default 80.
    #[serde(default = "default_gesture_swipe_threshold")]
    pub gesture_swipe_threshold: f64,

    // --- Do-not-disturb ---
    /// When true, suppress urgent-window focus-stealing and hide notification
    /// surfaces (X11 _NET_WM_WINDOW_TYPE_NOTIFICATION). Toggle live via the
    /// `toggle_dnd` IPC command.
    #[serde(default)]
    pub do_not_disturb: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GestureSwipeConfig {
    /// Number of fingers (3, 4, or 5).
    pub fingers: u32,
    /// Direction: "left", "right", "up", "down".
    pub direction: String,
    /// Command name (any IPC dispatch_command name, e.g. "loopview").
    pub function: String,
    /// Argument passed to the command. See ArgumentConfig.
    #[serde(default)]
    pub argument: ArgumentConfig,
}

fn default_gesture_swipe() -> Vec<GestureSwipeConfig> {
    [
        (3, "left", "loopview", -1),
        (3, "right", "loopview", 1),
        (3, "up", "minimize", 0),
        (3, "down", "restore_preview", 0),
        (4, "left", "window_switcher", -1),
        (4, "right", "window_switcher", 1),
        (4, "up", "toggle_expose", 0),
        (4, "down", "show_desktop", 0),
    ]
    .into_iter()
    .map(|(fingers, direction, function, step)| GestureSwipeConfig {
        fingers,
        direction: direction.into(),
        function: function.into(),
        argument: ArgumentConfig::Int(step),
    })
    .collect()
}

/// Valid native swipe admission, shared by backends and status reporting.
pub(crate) fn gesture_swipe_binding_is_valid(binding: &GestureSwipeConfig) -> bool {
    (3..=5).contains(&binding.fingers)
        && crate::ipc::is_known_command(&binding.function)
        && ["left", "right", "up", "down"]
            .iter()
            .any(|direction| binding.direction.eq_ignore_ascii_case(direction))
}

/// Identity of the gesture policy captured at Begin and checked at dispatch.
pub(crate) fn gesture_swipe_signature(bindings: &[GestureSwipeConfig], threshold: f64) -> String {
    format!("{bindings:?}|{threshold:?}")
}

fn default_gesture_swipe_threshold() -> f64 {
    80.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WallpaperMonitorConfig {
    /// Monitor index (0-based, matching monitor order).
    pub monitor: u32,
    /// Path to wallpaper image file for this monitor.
    #[serde(default)]
    pub path: String,
    /// Wallpaper display mode for this monitor (defaults to global wallpaper_mode).
    #[serde(default)]
    pub mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WallpaperTagConfig {
    /// Tag index (0-based). Matches when (active_tags & (1 << tag)) != 0.
    pub tag: u32,
    /// Monitor index (0-based). Use -1 to match any monitor.
    #[serde(default = "default_wallpaper_tag_monitor")]
    pub monitor: i32,
    /// Path to wallpaper image file for this tag.
    #[serde(default)]
    pub path: String,
    /// Wallpaper display mode for this tag (defaults to global wallpaper_mode).
    #[serde(default)]
    pub mode: String,
}

fn default_wallpaper_tag_monitor() -> i32 {
    -1
}

fn default_corner_radius() -> f32 {
    10.0
}
fn default_true() -> bool {
    true
}
fn default_shadow_radius() -> f32 {
    24.0
}
fn default_shadow_offset() -> [f32; 2] {
    [4.0, 4.0]
}
fn default_shadow_color() -> [f32; 4] {
    [0.0, 0.0, 0.0, 0.5]
}
fn default_inactive_opacity() -> f32 {
    0.98
}
fn default_active_opacity() -> f32 {
    1.0
}
fn default_blur_strength() -> u32 {
    3
}
/// Frosted glass is the default: an untouched config gets the flagship look,
/// and both compositors fall back to flat fills wherever a blur chain cannot
/// be built.
fn default_ui_theme() -> String {
    "glass".to_string()
}

/// Canonical `appearance.ui_theme` values accepted by [`Config::set_value`] and
/// shown in the Shell Hub Theme picker, in stable picker order.
pub const KNOWN_UI_THEMES: &[&str] = &[
    "material",
    "glass",
    "glass-dark",
    "aurora",
    "nord",
    "tokyo-night",
    "paper",
];

/// Normalize a candidate the way `set_value` does, then return the canonical
/// allowlist entry. Unknown names yield `None`.
#[must_use]
pub fn normalize_ui_theme(value: &str) -> Option<&'static str> {
    let normalized = value.trim().to_ascii_lowercase().replace('_', "-");
    KNOWN_UI_THEMES
        .iter()
        .copied()
        .find(|&theme| theme == normalized)
}
fn default_fade_step() -> f32 {
    0.03
}
fn default_border_width() -> f32 {
    2.0
}
fn default_border_color_focused() -> [f32; 4] {
    [0.4, 0.6, 0.9, 1.0]
}
fn default_border_color_unfocused() -> [f32; 4] {
    [0.3, 0.3, 0.3, 0.6]
}
fn default_border_glow_radius() -> f32 {
    28.0
}
fn default_border_glow_intensity() -> f32 {
    1.0
}
fn default_border_glow_color() -> [f32; 4] {
    [0.0, 0.55, 1.0, 0.38]
}
fn default_border_gradient_color_a() -> [f32; 4] {
    [0.24, 0.65, 1.0, 1.0]
}
fn default_border_gradient_color_b() -> [f32; 4] {
    [0.72, 0.35, 1.0, 1.0]
}
fn default_border_gradient_angle() -> f32 {
    45.0
}
fn default_inactive_desaturate() -> f32 {
    0.25
}
fn default_shadow_inactive_opacity() -> f32 {
    0.65
}
fn default_one() -> f32 {
    1.0
}
fn default_shadow_bottom_extra() -> f32 {
    4.0
}
fn default_transition_mode() -> String {
    "coverflow".to_string()
}
fn default_compositor_api() -> String {
    "egl".to_string()
}
fn default_vsync_method() -> String {
    "global".to_string()
}
/// Input-method popups: remapped per keystroke, so they must never animate.
fn default_fade_exclude() -> Vec<String> {
    [
        "fcitx",
        "fcitx5",
        "fcitx-qimpanel",
        "sogou-qimpanel",
        "ibus-ui-gtk3",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}
fn default_new_client_position() -> String {
    "master".to_string()
}
fn default_drag_threshold_px() -> u32 {
    12
}
fn default_client_moveresize() -> String {
    "floating-only".to_string()
}
fn default_audio_buffer_latency() -> u32 {
    50
}
fn default_vrr_min_fps() -> u32 {
    30
}
fn default_vrr_max_fps() -> u32 {
    240
}
fn default_hdr_peak_nits() -> f32 {
    400.0 // Conservative HDR400 baseline
}
fn default_tone_mapping_method() -> String {
    "aces".to_string() // ACES filmic tone mapping (best quality)
}
fn default_temporal_blur_ratio() -> f32 {
    0.8 // 80% previous frame + 20% new
}
fn default_blur_strength_by_hz() -> String {
    // Default: 60Hz→2, 75Hz→2.5, 90Hz→3, 120Hz→3.5, 144Hz→4
    "60:2,75:2.5,90:3,120:3.5,144:4".to_string()
}
fn default_blur_quality_by_monitor() -> String {
    // Default: primary=Full, others=Reduced (can be overridden per-monitor)
    "".to_string()
}
fn default_window_animation_scale() -> f32 {
    0.85
}
fn default_window_animation_style() -> String {
    "scale".to_string()
}
fn default_edge_glow_color() -> [f32; 4] {
    [0.3, 0.5, 1.0, 0.6]
}
fn default_edge_glow_width() -> f32 {
    50.0
}
fn default_attention_color() -> [f32; 4] {
    [1.0, 0.4, 0.1, 1.0]
}
fn default_pip_border_color() -> [f32; 4] {
    [0.0, 0.8, 1.0, 0.8]
}
fn default_pip_border_width() -> f32 {
    3.0
}
fn default_night_light_temp() -> f32 {
    0.4
}
fn default_night_light_start() -> String {
    "20:00".to_string()
}
fn default_night_light_end() -> String {
    "06:00".to_string()
}
fn default_night_light_transition() -> u32 {
    30
}
fn default_clipboard_history() -> bool {
    true
}
fn default_idle_dim_secs() -> u64 {
    120
}
fn default_idle_dim_level() -> f32 {
    crate::jwm::features::idle::DEFAULT_DIM_LEVEL
}
fn default_suspend_command() -> String {
    "systemctl suspend".to_string()
}
fn default_hibernate_command() -> String {
    "systemctl hibernate".to_string()
}
fn default_reboot_command() -> String {
    "systemctl reboot".to_string()
}
fn default_shutdown_command() -> String {
    "systemctl poweroff".to_string()
}
fn default_magnifier_radius() -> f32 {
    100.0
}
fn default_magnifier_zoom() -> f32 {
    2.0
}
fn default_tilt_amount() -> f32 {
    0.26
}
fn default_tilt_perspective() -> f32 {
    800.0
}
fn default_tilt_speed() -> f32 {
    12.0
}
fn default_tilt_grid() -> u32 {
    8
}
fn default_frosted_glass_strength() -> u32 {
    2
}
fn default_overview_gap() -> f32 {
    20.0
}
fn default_wobbly_stiffness() -> f32 {
    400.0
}
fn default_wobbly_damping() -> f32 {
    25.0
}
fn default_wobbly_restore_stiffness() -> f32 {
    200.0
}
fn default_wobbly_grid_size() -> u32 {
    8
}
fn default_particle_count() -> u32 {
    150
}
fn default_particle_lifetime() -> f32 {
    0.8
}
fn default_particle_gravity() -> f32 {
    800.0
}
fn default_wallpaper_astronomy_layout() -> String {
    "span".into()
}

fn default_wallpaper_astronomy_scene() -> String {
    "earth".into()
}

fn default_wallpaper_galaxy_guide() -> String {
    "atlas".into()
}

fn default_wallpaper_astronomy_presentation() -> String {
    "scientific".into()
}

fn default_wallpaper_solar_orbit_mode() -> String {
    "ephemeris".into()
}

fn default_wallpaper_solar_time_scale() -> f64 {
    1.0
}

fn default_wallpaper_astronomy_timezone() -> String {
    "system".into()
}

fn default_wallpaper_solar_spin_speed() -> f64 {
    718.035
}

fn default_wallpaper_heic_day_minutes() -> u32 {
    1440
}

fn default_wallpaper_sky_rotation_minutes() -> u32 {
    1440
}

fn default_wallpaper_earth_view() -> String {
    "fixed".into()
}

fn default_wallpaper_earth_latitude() -> f64 {
    23.13
}

fn default_wallpaper_earth_longitude() -> f64 {
    113.28
}

fn default_wallpaper_rotation_axis() -> [f64; 3] {
    [0.0, 1.0, 0.0]
}

fn deserialize_wallpaper_rotation_axis<'de, D>(deserializer: D) -> Result<[f64; 3], D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{self, SeqAccess, Visitor};

    struct AxisVisitor;
    impl<'de> Visitor<'de> for AxisVisitor {
        type Value = [f64; 3];

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an array of exactly 3 numbers")
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut axis = [0.0; 3];
            for (index, component) in axis.iter_mut().enumerate() {
                *component = sequence
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(index, &self))?;
            }
            // TOML's tuple deserializer can discard trailing array elements.
            // Explicitly reject the fourth element before semantic validation.
            if sequence.next_element::<de::IgnoredAny>()?.is_some() {
                return Err(de::Error::invalid_length(4, &self));
            }
            Ok(axis)
        }
    }

    deserializer.deserialize_seq(AxisVisitor)
}

fn default_wallpaper_earth_rotation_minutes() -> u32 {
    1440
}

fn default_wallpaper_moon_view() -> String {
    "rotating".into()
}

fn default_wallpaper_moon_latitude() -> f64 {
    // Preserve the original 0.18-radian presentation tilt.
    0.18_f64.to_degrees()
}

fn default_wallpaper_moon_rotation_minutes() -> u32 {
    39343
}

fn default_wallpaper_timezone_offset_hours() -> i32 {
    8
}

fn default_wallpaper_rotation() -> String {
    "off".to_string()
}

fn default_wallpaper_mode() -> String {
    "fill".to_string()
}
fn default_annotation_color() -> [f32; 4] {
    [1.0, 0.0, 0.0, 1.0]
}
fn default_annotation_line_width() -> f32 {
    3.0
}
fn default_recording_fps() -> u32 {
    30
}
fn default_recording_bitrate() -> String {
    "20M".to_string()
}
fn default_recording_encoder() -> String {
    "auto".to_string()
}
fn default_recording_quality() -> u32 {
    23
}
fn default_audio_recording_device() -> String {
    "default".to_string()
}
fn default_audio_recording_backend() -> String {
    "auto".to_string()
}
fn default_audio_recording_format() -> String {
    "wav".to_string()
}
fn default_audio_recording_sample_rate() -> u32 {
    48_000
}
fn default_audio_recording_channels() -> u16 {
    1
}
fn default_recording_audio_bitrate() -> String {
    "128k".to_string()
}
fn default_motion_trail_frames() -> u32 {
    5
}
fn default_motion_trail_opacity() -> f32 {
    0.3
}
fn default_genie_duration() -> u64 {
    300
}
fn default_ripple_duration() -> f32 {
    0.6
}
fn default_ripple_amplitude() -> f32 {
    0.015
}
fn default_focus_highlight_color() -> [f32; 4] {
    [0.4, 0.7, 1.0, 0.9]
}
fn default_focus_highlight_duration() -> u64 {
    300
}
fn default_wallpaper_crossfade_duration() -> u64 {
    500
}
fn default_expose_gap() -> f32 {
    20.0
}
fn default_snap_preview_color() -> [f32; 4] {
    [0.3, 0.5, 1.0, 0.3]
}
fn default_snap_animation_duration_ms() -> u64 {
    200
}
fn default_tab_bar_height() -> f32 {
    28.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusBarConfig {
    pub name: String,
    pub show_bar: bool,
    /// A single movable bar, or the native four-panel desktop shell.
    #[serde(default)]
    pub layout: StatusBarLayout,
    /// Physical output edge. Existing configurations retain the top bar.
    #[serde(default)]
    pub position: BarEdge,
    /// Optional per-output placements, using the IDs reported by get_monitors.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub monitors: Vec<StatusBarMonitorConfig>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StatusBarLayout {
    #[default]
    Single,
    FourEdge,
}

impl StatusBarLayout {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::FourEdge => "four-edge",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusBarMonitorConfig {
    pub monitor: i32,
    pub position: BarEdge,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColorsConfig {
    pub dark_sea_green1: String,
    pub dark_sea_green2: String,
    pub pale_turquoise1: String,
    pub light_sky_blue1: String,
    pub grey84: String,
    pub cyan: String,
    pub white: String,
    pub black: String,
    pub transparent: u8,
    pub opaque: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayoutConfig {
    pub m_fact: f32,
    pub n_master: u32,
    pub tags_length: usize,
    /// Carry each tag's layout across restarts.
    ///
    /// With this on, JWM writes the `[[layout.tags]]` block below back to this
    /// file whenever a tag's layout, master count, master fraction or gap
    /// changes, and reads it again on the next start, so a desktop comes back
    /// arranged the way it was left. Turn it off to keep the file entirely
    /// under your own hand: the entries are then only ever read.
    #[serde(default = "default_true")]
    pub persist_tags: bool,
    /// Per-tag, per-monitor layout state.
    ///
    /// Hand-written entries seed a fresh session; JWM replaces the whole block
    /// when it saves, so comments inside it do not survive — everything else in
    /// the file does.
    ///
    /// An empty list is left out of the file entirely rather than written as
    /// `tags = []`: the saved block is appended as `[[layout.tags]]` tables,
    /// and TOML rejects a document that defines the same key both ways.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<LayoutTagConfig>,
}

/// One tag's layout on one monitor.
///
/// The `layout`/`alt` pair mirrors what a monitor actually holds: the layout
/// in use and the one the tag was on before its last change, which is where
/// `lastlayout` goes back to. A restart lands on `layout`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutTagConfig {
    /// Tag number as the status bar shows it: 1 for the first tag. Index 0 is
    /// the "all tags" view every monitor keeps beside its numbered tags.
    pub tag: usize,
    /// Monitor index (0-based). `-1` matches any monitor, which is what a
    /// hand-written entry usually wants; JWM writes one entry per monitor.
    /// Prefer [`Self::connector`] when present: hotplug hole-fill can renumber
    /// monitors while the panel stays the same.
    #[serde(default = "default_layout_tag_monitor")]
    pub monitor: i32,
    /// Output identity (`OutputIdentity.stable_key`, else connector name)
    /// this entry belongs to. Absent on older files and on hand-written
    /// wildcards (`monitor = -1`); JWM writes it when known so a renumber
    /// still restores the same panel's layouts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connector: Option<String>,
    /// Layout in use, by name: `tile`, `fibonacci`, `monocle`, `scrolling`, …
    /// An unknown name leaves the tag on the built-in default.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub layout: String,
    /// The layout in use before the last change, reached with `lastlayout`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub alt: String,
    /// Windows in the master area. Absent means the global `n_master`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n_master: Option<u32>,
    /// Share of the screen the master area takes. Absent means the global
    /// `m_fact`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub m_fact: Option<f32>,
    /// Pixels between tiled windows. Absent means `appearance.gap_px`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<i32>,
    /// Whether the status bar is shown for this tag. Absent means the
    /// global `status_bar.show_bar` / seed default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_bar: Option<bool>,
}

fn default_layout_tag_monitor() -> i32 {
    -1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnimationConfig {
    pub enabled: bool,
    pub duration_ms: u64,
    pub easing: String,
    /// A tiling-only override. Missing in older configurations preserves easing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout_easing: Option<String>,
    /// Speed mode: "slow", "normal" (default), "fast", "instant".
    /// Multiplies all animation timings (duration, fade steps, transitions).
    #[serde(default = "default_animation_speed")]
    pub speed: String,
}

fn default_animation_speed() -> String {
    "normal".to_string()
}

impl AnimationConfig {
    // Deserializing an old document without an animation table preserves
    // the historical curve. Freshly generated documents opt into spring.
    fn legacy_value() -> Self {
        Self {
            layout_easing: None,
            ..Self::default_value()
        }
    }

    pub fn default_value() -> Self {
        Self {
            enabled: true,
            duration_ms: 250,
            easing: "ease-out".to_string(),
            layout_easing: Some("spring".to_string()),
            speed: "normal".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyBindingsConfig {
    pub modkey: String, // "Mod1", "Mod4", etc.
    pub keys: Vec<KeyConfig>,
    /// Optional two-step chord prefix (e.g. Mod+Space then 'b' for browser).
    /// When `leader_key` is empty, chord support is disabled.
    #[serde(default)]
    pub chord: ChordConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ChordConfig {
    /// Modifier(s) for the leader key (e.g. ["Mod4"]). Empty means no modifier.
    #[serde(default)]
    pub leader_modifier: Vec<String>,
    /// Leader key name (e.g. "space"). Empty disables chord mode.
    #[serde(default)]
    pub leader_key: String,
    /// Time in milliseconds the chord stays armed waiting for the second key.
    #[serde(default = "default_chord_timeout")]
    pub timeout_ms: u64,
    /// Sequence bindings: each entry's `key` is the second key after the leader.
    #[serde(default)]
    pub bindings: Vec<KeyConfig>,
}

pub(crate) const MIN_CHORD_TIMEOUT_MS: u64 = 100;
pub(crate) const MAX_CHORD_TIMEOUT_MS: u64 = 60_000;

fn default_chord_timeout() -> u64 {
    1500
}

/// Runtime-ready chord state compiled from `ChordConfig`.
#[derive(Debug, Clone)]
pub struct CompiledChord {
    pub leader: (Mods, KeySym),
    pub timeout: Duration,
    pub bindings: Vec<WMKey>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyConfig {
    pub modifier: Vec<String>, // ["Mod1", "Shift"]
    pub key: String,           // "Return", "j", "k", etc.
    pub function: String,      // "spawn", "focusstack", etc.
    #[serde(default)]
    pub argument: ArgumentConfig,
}

/// Repeat is policy attached to a binding, not inferred by platform backends
/// from window-manager function addresses.
fn key_function_is_repeatable(function: &str) -> bool {
    matches!(
        function,
        "focusstack"
            | "loopview"
            | "window_switcher"
            | "application_switcher"
            | "setmfact"
            | "setcfact"
            | "resize_horizontal"
            | "resize_vertical"
            | "incnmaster"
            | "movestack"
            | "volume_adjust"
            | "brightness_adjust"
            | "cyclelayout"
            | "layout_picker"
            | "scrolling_focus_column"
            | "scrolling_move_column"
            | "scrolling_consume"
            | "scrolling_expel"
            | "scrolling_focus_window"
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ArgumentConfig {
    Int(i32),
    UInt(u32),
    Float(f32),
    String(String),
    StringVec(Vec<String>),
}

impl Default for ArgumentConfig {
    fn default() -> Self {
        ArgumentConfig::Int(0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MouseBindingsConfig {
    pub buttons: Vec<ButtonConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ButtonConfig {
    pub click_type: String, //
    pub modifier: Vec<String>,
    pub button: u8, // 1, 2, 3
    pub function: String,
    #[serde(default)]
    pub argument: ArgumentConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleConfig {
    pub class: String,
    pub instance: String,
    pub name: String,
    pub tags: usize,
    pub is_floating: bool,
    pub monitor: i32,
}

#[derive(Clone)]
pub struct Config {
    inner: TomlConfig,
    // Only an explicitly present legacy xbar [edge_shell] table migrates.
    legacy_edge_shell: Option<xbar_core::edge_shell::EdgeShellConfig>,
    // Runtime-only ownership identity: cloning an active snapshot preserves it,
    // but loading/replacing the complete configuration cancels older gestures.
    gesture_policy_generation: u64,
}

fn next_gesture_policy_generation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut current = NEXT.load(Ordering::Relaxed);
    loop {
        let next = current
            .checked_add(1)
            .expect("gesture policy generation exhausted");
        match NEXT.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return current,
            Err(observed) => current = observed,
        }
    }
}

impl Config {
    pub(crate) fn value_at(&self, key: &str) -> Option<serde_json::Value> {
        let mut value = serde_json::to_value(&self.inner).ok()?;
        for part in key.split('.') {
            value = value.get(part)?.clone();
        }
        Some(value)
    }
    fn default_spawn_placement_key() -> KeyConfig {
        KeyConfig {
            modifier: vec!["Mod1".into(), "Control".into()],
            key: "p".into(),
            function: "toggle_spawn_placement".into(),
            argument: ArgumentConfig::Int(0),
        }
    }

    pub(crate) fn gesture_swipe_signature(&self) -> String {
        format!(
            "{}|{}",
            self.gesture_policy_generation,
            gesture_swipe_signature(
                &self.behavior().gesture_swipe,
                self.behavior().gesture_swipe_threshold,
            )
        )
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            gesture_policy_generation: next_gesture_policy_generation(),
            legacy_edge_shell: None,
            inner: TomlConfig {
                desktop_shell: None,
                workscenes: crate::jwm::features::workscenes::defaults(),
                input: InputConfig::default(),
                appearance: AppearanceConfig {
                    border_px: 3,
                    gap_px: 5,
                    snap: 32,
                    ui_surface_opacity: default_ui_surface_opacity(),
                    control_center_solid: false,
                    ui_density: 1.0,
                    system_ui_font: "SauceCodePro Nerd Font Regular 11".to_string(),
                    status_bar_padding: 5,
                    status_bar_height: 42,
                    cursor_theme: String::new(),
                    cursor_size: 0,
                    ui_theme: default_ui_theme(),
                },
                behavior: BehaviorConfig {
                    eva_companion_enabled: true,
                    focus_follows_new_window: false,
                    remember_closed_placement: false,
                    new_client_position: default_new_client_position(),
                    drag_threshold_px: default_drag_threshold_px(),
                    client_moveresize: default_client_moveresize(),
                    resize_hints: true,
                    lock_fullscreen: true,
                    compositor: true,
                    compositor_api: default_compositor_api(),
                    corner_radius: default_corner_radius(),
                    shadow_enabled: default_true(),
                    shadow_radius: default_shadow_radius(),
                    shadow_offset: default_shadow_offset(),
                    shadow_color: default_shadow_color(),
                    shadow_inactive_opacity: default_shadow_inactive_opacity(),
                    inactive_opacity: default_inactive_opacity(),
                    active_opacity: default_active_opacity(),
                    blur_enabled: true,
                    blur_strength: default_blur_strength(),
                    blur_quality_auto: true,
                    blur_temporal_enabled: default_true(),
                    blur_temporal_mix_ratio: default_temporal_blur_ratio(),
                    blur_strength_by_hz: default_blur_strength_by_hz(),
                    blur_quality_by_monitor: default_blur_quality_by_monitor(),
                    fading: true,
                    fade_in_step: default_fade_step(),
                    fade_out_step: default_fade_step(),
                    shadow_exclude: Vec::new(),
                    opacity_rules: Vec::new(),
                    blur_exclude: Vec::new(),
                    fade_exclude: default_fade_exclude(),
                    blur_status_bar: false,
                    rounded_corners_exclude: Vec::new(),
                    detect_client_opacity: true,
                    fullscreen_unredirect: true,
                    vsync_method: default_vsync_method(),
                    enable_audio_sync: true,
                    audio_buffer_latency_ms: default_audio_buffer_latency(),
                    present_enabled: true,
                    vrr_enabled: default_true(),
                    vrr_min_fps: default_vrr_min_fps(),
                    vrr_max_fps: default_vrr_max_fps(),
                    game_classes: Vec::new(),
                    wlr_output_mgmt_allow_modeset: false,
                    wayland_enable_screencopy: true,
                    wayland_enable_tearing_control: true,
                    wayland_allow_async_flip: false,
                    wayland_mixed_refresh: false,
                    wayland_enable_color_management: false,
                    wayland_enable_output_management: true,
                    wayland_enable_output_power: true,
                    wayland_enable_workspace: true,
                    wayland_enable_image_copy_capture: true,
                    wayland_enable_gamma_control: true,
                    wayland_enable_foreign_toplevel_management: true,
                    wayland_enable_virtual_pointer: true,
                    border_enabled: true,
                    border_width: default_border_width(),
                    border_color_focused: default_border_color_focused(),
                    border_color_unfocused: default_border_color_unfocused(),
                    border_glow_enabled: true,
                    border_glow_focused_only: true,
                    border_glow_radius: default_border_glow_radius(),
                    border_glow_intensity: default_border_glow_intensity(),
                    border_glow_color: default_border_glow_color(),
                    border_glow_include: Vec::new(),
                    border_glow_exclude: Vec::new(),
                    border_gradient_enabled: true,
                    border_gradient_color_a: default_border_gradient_color_a(),
                    border_gradient_color_b: default_border_gradient_color_b(),
                    border_gradient_angle: default_border_gradient_angle(),
                    border_gradient_speed: 0.0,
                    corner_radius_rules: Vec::new(),
                    scale_rules: Vec::new(),
                    color_temperature: 0.0,
                    saturation: default_one(),
                    brightness: default_one(),
                    contrast: default_one(),
                    invert_colors: false,
                    grayscale: false,
                    hdr_enabled: false, // Disabled by default (requires HDR display)
                    hdr_peak_nits: default_hdr_peak_nits(),
                    tone_mapping_method: default_tone_mapping_method(),
                    color_management_render_path: false,
                    scene_linear_compositing: false,
                    kms_color_pipeline_offload: false,
                    debug_hud: false,
                    profiling_enabled: false,
                    direct_scanout_enabled: default_true(),
                    gl_state_tracking_enabled: default_true(),
                    blur_use_frame_extents: false,
                    shadow_bottom_extra: default_shadow_bottom_extra(),
                    transition_mode: default_transition_mode(),
                    window_animation: default_true(),
                    window_animation_scale: default_window_animation_scale(),
                    window_animation_style: default_window_animation_style(),
                    inactive_dim: default_one(),
                    inactive_desaturate: default_inactive_desaturate(),
                    edge_glow: false,
                    edge_glow_color: default_edge_glow_color(),
                    edge_glow_width: default_edge_glow_width(),
                    attention_animation: true,
                    attention_color: default_attention_color(),
                    pip_border_color: default_pip_border_color(),
                    pip_border_width: default_pip_border_width(),
                    night_light: false,
                    night_light_temp: default_night_light_temp(),
                    night_light_start: default_night_light_start(),
                    night_light_end: default_night_light_end(),
                    night_light_transition_mins: default_night_light_transition(),
                    clipboard_history: default_clipboard_history(),
                    layout_picker: true,
                    idle_dim_secs: default_idle_dim_secs(),
                    idle_dim_level: default_idle_dim_level(),
                    idle_lock_secs: 0,
                    idle_screen_off_secs: 0,
                    idle_screen_off_command: String::new(),
                    idle_screen_on_command: String::new(),
                    resource_rows: true,
                    wallpaper_dir: String::new(),
                    wallpaper_colors: true,
                    suspend_command: default_suspend_command(),
                    hibernate_command: default_hibernate_command(),
                    reboot_command: default_reboot_command(),
                    shutdown_command: default_shutdown_command(),
                    magnifier_enabled: false,
                    magnifier_radius: default_magnifier_radius(),
                    magnifier_zoom: default_magnifier_zoom(),
                    window_tilt: false,
                    tilt_amount: default_tilt_amount(),
                    tilt_perspective: default_tilt_perspective(),
                    tilt_speed: default_tilt_speed(),
                    tilt_grid: default_tilt_grid(),
                    frosted_glass_rules: Vec::new(),
                    frosted_glass_strength: default_frosted_glass_strength(),
                    overview_enabled: default_true(),
                    overview_thumbnail_gap: default_overview_gap(),
                    wobbly_windows: false,
                    wobbly_stiffness: default_wobbly_stiffness(),
                    wobbly_damping: default_wobbly_damping(),
                    wobbly_restore_stiffness: default_wobbly_restore_stiffness(),
                    wobbly_grid_size: default_wobbly_grid_size(),
                    particle_effects: false,
                    particle_count: default_particle_count(),
                    particle_lifetime: default_particle_lifetime(),
                    particle_gravity: default_particle_gravity(),
                    expose_enabled: default_true(),
                    expose_gap: default_expose_gap(),
                    tags_overview_enabled: default_true(),
                    snap_preview: default_true(),
                    snap_assist: default_true(),
                    snap_preview_color: default_snap_preview_color(),
                    snap_animation_duration_ms: default_snap_animation_duration_ms(),
                    peek_enabled: default_true(),
                    peek_exclude: Vec::new(),
                    window_tabs: true,
                    tab_bar_height: default_tab_bar_height(),
                    // Phase 3: Visual effects
                    motion_trail: true,
                    motion_trail_frames: default_motion_trail_frames(),
                    motion_trail_opacity: default_motion_trail_opacity(),
                    genie_minimize: true,
                    genie_duration_ms: default_genie_duration(),
                    ripple_on_open: false,
                    ripple_duration: default_ripple_duration(),
                    ripple_amplitude: default_ripple_amplitude(),
                    focus_highlight: true,
                    focus_highlight_color: default_focus_highlight_color(),
                    focus_highlight_duration_ms: default_focus_highlight_duration(),
                    wallpaper_crossfade: default_true(),
                    wallpaper_crossfade_duration_ms: default_wallpaper_crossfade_duration(),
                    wallpaper: dirs::config_dir()
                        .unwrap_or_default()
                        .join("jwm")
                        .join("wallpaper.jpg")
                        .to_string_lossy()
                        .into_owned(),
                    wallpaper_heic_day_minutes: default_wallpaper_heic_day_minutes(),
                    wallpaper_effect: "off".into(),
                    wallpaper_earth_texture: String::new(),
                    wallpaper_moon_texture: String::new(),
                    wallpaper_astronomy_bodies: std::collections::BTreeMap::new(),
                    wallpaper_astronomy_scene: default_wallpaper_astronomy_scene(),
                    wallpaper_astronomy_outputs: std::collections::BTreeMap::new(),
                    wallpaper_astronomy_presentation: default_wallpaper_astronomy_presentation(),
                    wallpaper_galaxy_guide: default_wallpaper_galaxy_guide(),
                    wallpaper_solar_orbit_mode: default_wallpaper_solar_orbit_mode(),
                    wallpaper_solar_time_scale: default_wallpaper_solar_time_scale(),
                    wallpaper_solar_time_offset_days: 0.0,
                    wallpaper_solar_spin_speed: default_wallpaper_solar_spin_speed(),
                    wallpaper_sky_rotation_minutes: default_wallpaper_sky_rotation_minutes(),
                    wallpaper_earth_view: default_wallpaper_earth_view(),
                    wallpaper_earth_latitude: default_wallpaper_earth_latitude(),
                    wallpaper_earth_longitude: default_wallpaper_earth_longitude(),
                    wallpaper_earth_roll: 0.0,
                    wallpaper_earth_rotation_axis: default_wallpaper_rotation_axis(),
                    wallpaper_earth_rotation_minutes: default_wallpaper_earth_rotation_minutes(),
                    wallpaper_moon_view: default_wallpaper_moon_view(),
                    wallpaper_moon_latitude: default_wallpaper_moon_latitude(),
                    wallpaper_moon_longitude: 0.0,
                    wallpaper_moon_roll: 0.0,
                    wallpaper_moon_rotation_axis: default_wallpaper_rotation_axis(),
                    wallpaper_moon_rotation_minutes: default_wallpaper_moon_rotation_minutes(),
                    wallpaper_astronomy_timezone: default_wallpaper_astronomy_timezone(),
                    wallpaper_timezone_offset_hours: default_wallpaper_timezone_offset_hours(),
                    wallpaper_astronomy_layout: default_wallpaper_astronomy_layout(),
                    wallpaper_mode: default_wallpaper_mode(),
                    wallpaper_rotation: default_wallpaper_rotation(),
                    wallpaper_rotation_paths: Vec::new(),
                    wallpaper_daily_pick: None,
                    wallpaper_monitors: Vec::new(),
                    wallpaper_tags: Vec::new(),
                    swallow_enabled: true,
                    swallow_terminals: Vec::new(),
                    swallow_exceptions: Vec::new(),
                    scrolling_column_width_rules: Vec::new(),
                    gesture_swipe: default_gesture_swipe(),
                    gesture_swipe_threshold: default_gesture_swipe_threshold(),
                    do_not_disturb: false,
                    // Phase 6: Accessibility
                    colorblind_mode: String::new(),
                    annotation_color: default_annotation_color(),
                    annotation_line_width: default_annotation_line_width(),
                    screenshot_freeze_enabled: true,
                    // Phase 7: Diagnostics
                    shader_hot_reload: false,
                    shader_dir: String::new(),
                    debug_hud_extended: false,
                    recording_fps: default_recording_fps(),
                    recording_bitrate: default_recording_bitrate(),
                    recording_quality: default_recording_quality(),
                    recording_encoder: default_recording_encoder(),
                    recording_max_height: 0,
                    recording_output_dir: String::new(),
                    recording_audio_enabled: true,
                    recording_audio_device: default_audio_recording_device(),
                    recording_audio_bitrate: default_recording_audio_bitrate(),
                    audio_recording_device: default_audio_recording_device(),
                    audio_recording_backend: default_audio_recording_backend(),
                    audio_recording_format: default_audio_recording_format(),
                    audio_recording_bitrate: default_recording_audio_bitrate(),
                    audio_recording_output_dir: String::new(),
                    audio_recording_sample_rate: default_audio_recording_sample_rate(),
                    audio_recording_channels: default_audio_recording_channels(),
                },
                status_bar: StatusBarConfig {
                    name: STATUS_BAR_NAME.to_string(),
                    show_bar: true,
                    layout: StatusBarLayout::Single,
                    position: BarEdge::Top,
                    monitors: Vec::new(),
                },
                colors: ColorsConfig {
                    dark_sea_green1: "#afffd7".to_string(),
                    dark_sea_green2: "#afffaf".to_string(),
                    pale_turquoise1: "#afffff".to_string(),
                    light_sky_blue1: "#afd7ff".to_string(),
                    grey84: "#d7d7d7".to_string(),
                    cyan: "#00ffd7".to_string(),
                    black: "#000000".to_string(),
                    white: "#ffffff".to_string(),
                    transparent: 0,
                    opaque: 255,
                },
                layout: LayoutConfig {
                    m_fact: 0.55,
                    n_master: 1,
                    tags_length: 9,
                    persist_tags: true,
                    tags: Vec::new(),
                },
                animation: AnimationConfig::default_value(),
                keybindings: KeyBindingsConfig {
                    modkey: "Mod1".to_string(),
                    keys: Self::get_default_keys(),
                    chord: ChordConfig::default(),
                },
                mouse_bindings: MouseBindingsConfig {
                    buttons: Self::get_default_button_configs(),
                },
                rules: Self::get_default_rules(),
            },
        }
    }
}

#[allow(dead_code)]
impl Config {
    fn default_desktop_shell_mode_key() -> KeyConfig {
        KeyConfig {
            modifier: vec!["Mod4".into(), "Shift".into()],
            key: "b".into(),
            function: "toggle_desktop_shell_mode".into(),
            argument: ArgumentConfig::Int(0),
        }
    }

    fn default_eva_toggle_key() -> KeyConfig {
        KeyConfig {
            modifier: vec!["Mod1".into(), "Control".into()],
            key: "e".into(),
            function: "eva_toggle".into(),
            argument: ArgumentConfig::Int(0),
        }
    }

    fn default_eva_wake_toggle_key() -> KeyConfig {
        KeyConfig {
            modifier: vec!["Mod1".into(), "Control".into(), "Shift".into()],
            key: "e".into(),
            function: "eva_wake_toggle".into(),
            argument: ArgumentConfig::Int(0),
        }
    }

    fn default_restore_snap_key() -> KeyConfig {
        KeyConfig {
            modifier: vec!["Mod1".into(), "Shift".into()],
            key: "Down".into(),
            function: "restore_snap".into(),
            argument: ArgumentConfig::Int(0),
        }
    }

    fn default_restore_preview_key() -> KeyConfig {
        KeyConfig {
            modifier: vec!["Mod1".to_string(), "Control".to_string()],
            key: "n".to_string(),
            function: "restore_preview".to_string(),
            argument: ArgumentConfig::Int(0),
        }
    }

    fn default_shortcut_passthrough_key() -> KeyConfig {
        KeyConfig {
            // Ctrl+Alt+Fn belongs to X11 VT switching; use Super so the WM
            // actually receives its escape even when the X server owns VTs.
            modifier: vec!["Mod4".into(), "Control".into()],
            key: "F12".into(),
            function: "toggle_shortcut_passthrough".into(),
            argument: ArgumentConfig::Int(0),
        }
    }

    fn default_media_player_keys() -> [KeyConfig; 2] {
        [("m", "music_player"), ("v", "video_player")].map(|(key, function)| KeyConfig {
            modifier: vec!["Mod1".into(), "Control".into(), "Shift".into()],
            key: key.into(),
            function: function.into(),
            argument: ArgumentConfig::Int(0),
        })
    }

    fn directional_keys(function: &str, modifiers: &[&str]) -> [KeyConfig; 4] {
        ["Left", "Right", "Up", "Down"].map(|key| KeyConfig {
            modifier: modifiers.iter().map(|s| (*s).into()).collect(),
            key: key.into(),
            function: function.into(),
            argument: ArgumentConfig::String(key.to_ascii_lowercase()),
        })
    }

    fn default_directional_focus_keys() -> [KeyConfig; 4] {
        Self::directional_keys("focus_direction", &["Mod4"])
    }

    fn default_directional_swap_keys() -> [KeyConfig; 4] {
        Self::directional_keys("swap_direction", &["Mod4", "Shift"])
    }

    fn monitor_direction_keys() -> impl Iterator<Item = KeyConfig> {
        Self::directional_keys("focus_monitor_direction", &["Mod4", "Control"])
            .into_iter()
            .chain(Self::directional_keys(
                "send_monitor_direction",
                &["Mod4", "Control", "Shift"],
            ))
    }

    fn default_monitor_swap_keys() -> [KeyConfig; 2] {
        [("comma", -1), ("period", 1)].map(|(key, direction)| KeyConfig {
            modifier: vec!["Mod1".into(), "Control".into(), "Shift".into()],
            key: key.into(),
            function: "swapmon".into(),
            argument: ArgumentConfig::Int(direction),
        })
    }

    fn get_default_keys() -> Vec<KeyConfig> {
        let mut keys = vec![
            Self::default_eva_toggle_key(),
            Self::default_eva_wake_toggle_key(),
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "e".to_string(),
                function: "toggle_expose".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "o".to_string(),
                function: "toggle_tags_overview".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "p".to_string(),
                function: "toggle_peek".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "r".to_string(),
                function: "toggle_recording".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Control".to_string()],
                key: "Print".to_string(),
                function: "toggle_recording".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Control".to_string(), "Shift".to_string()],
                key: "Print".to_string(),
                function: "adjust_recording_region".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "m".to_string(),
                function: "toggle_audio_recording".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "o".to_string(),
                function: "monitor_layout".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "r".to_string(),
                function: "app_launcher".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "Escape".to_string(),
                function: "lock_screen".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            // The session lock's per-monitor sibling, one modifier along.
            // `-1` is "the monitor I am on"; the same key on a monitor that
            // is already locked asks for the password that lifts it.
            KeyConfig {
                modifier: vec![
                    "Mod1".to_string(),
                    "Control".to_string(),
                    "Shift".to_string(),
                ],
                key: "Escape".to_string(),
                function: "lock_monitor".to_string(),
                argument: ArgumentConfig::Int(-1),
            },
            // Volume / brightness OSD on the dedicated media keys, plus a
            // DMS/Noctalia-style control center.
            KeyConfig {
                modifier: vec![],
                key: "XF86AudioRaiseVolume".to_string(),
                function: "volume_adjust".to_string(),
                argument: ArgumentConfig::Int(5),
            },
            KeyConfig {
                modifier: vec![],
                key: "XF86AudioLowerVolume".to_string(),
                function: "volume_adjust".to_string(),
                argument: ArgumentConfig::Int(-5),
            },
            KeyConfig {
                modifier: vec![],
                key: "XF86AudioMute".to_string(),
                function: "volume_mute".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec![],
                key: "XF86AudioMicMute".to_string(),
                function: "toggle_mic_mute".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec![],
                key: "XF86MonBrightnessUp".to_string(),
                function: "brightness_adjust".to_string(),
                argument: ArgumentConfig::Int(5),
            },
            KeyConfig {
                modifier: vec![],
                key: "XF86MonBrightnessDown".to_string(),
                function: "brightness_adjust".to_string(),
                argument: ArgumentConfig::Int(-5),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "F10".to_string(),
                function: "control_center".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "F11".to_string(),
                function: "notification_center".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "F12".to_string(),
                function: "wifi_picker".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                // Shift extends the control-center key to its device picker.
                // Ctrl+Alt+Fn is reserved for VT switching on X11.
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "F10".to_string(),
                function: "bluetooth_picker".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "F9".to_string(),
                function: "calendar".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "w".to_string(),
                function: "wallpaper_picker".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "v".to_string(),
                function: "clipboard_picker".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "Escape".to_string(),
                function: "session_menu".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec![],
                key: "XF86AudioPlay".to_string(),
                function: "media_play_pause".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec![],
                key: "XF86AudioNext".to_string(),
                function: "media_next".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec![],
                key: "XF86AudioPrev".to_string(),
                function: "media_previous".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "Return".to_string(),
                function: "spawn".to_string(),
                argument: ArgumentConfig::StringVec(Self::get_termcmd()),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "b".to_string(),
                function: "togglebar".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            Self::default_desktop_shell_mode_key(),
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "b".to_string(),
                function: "setgaps".to_string(),
                argument: ArgumentConfig::Int(5),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "b".to_string(),
                function: "setgaps".to_string(),
                argument: ArgumentConfig::Int(-5),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "x".to_string(),
                function: "togglecompositor".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "d".to_string(),
                function: "togglepartialdamage".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "F12".to_string(),
                function: "toggle_debug_hud".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "a".to_string(),
                function: "toggle_annotation".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "j".to_string(),
                function: "focusstack".to_string(),
                argument: ArgumentConfig::Int(1),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "k".to_string(),
                function: "focusstack".to_string(),
                argument: ArgumentConfig::Int(-1),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "Left".to_string(),
                function: "scrolling_focus_column".to_string(),
                argument: ArgumentConfig::Int(-1),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "Right".to_string(),
                function: "scrolling_focus_column".to_string(),
                argument: ArgumentConfig::Int(1),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "i".to_string(),
                function: "incnmaster".to_string(),
                argument: ArgumentConfig::Int(1),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "d".to_string(),
                function: "incnmaster".to_string(),
                argument: ArgumentConfig::Int(-1),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "Left".to_string(),
                function: "resize_horizontal".to_string(),
                argument: ArgumentConfig::Float(-0.025),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "Right".to_string(),
                function: "resize_horizontal".to_string(),
                argument: ArgumentConfig::Float(0.025),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "Up".to_string(),
                function: "resize_vertical".to_string(),
                argument: ArgumentConfig::Float(-0.025),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "Down".to_string(),
                function: "resize_vertical".to_string(),
                argument: ArgumentConfig::Float(0.025),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "Home".to_string(),
                function: "reset_layout_size".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "h".to_string(),
                function: "setmfact".to_string(),
                argument: ArgumentConfig::Float(-0.025),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "l".to_string(),
                function: "setmfact".to_string(),
                argument: ArgumentConfig::Float(0.025),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "h".to_string(),
                function: "resize_vertical".to_string(),
                argument: ArgumentConfig::Float(0.025),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "l".to_string(),
                function: "resize_vertical".to_string(),
                argument: ArgumentConfig::Float(-0.025),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "o".to_string(),
                function: "setcfact".to_string(),
                argument: ArgumentConfig::Float(0.0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "j".to_string(),
                function: "movestack".to_string(),
                argument: ArgumentConfig::Int(1),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "k".to_string(),
                function: "movestack".to_string(),
                argument: ArgumentConfig::Int(-1),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "Return".to_string(),
                function: "zoom".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            // The unmodified family still promotes a tile / launches a
            // terminal. Control supplies the missing keyboard window states.
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "Return".to_string(),
                function: "togglemaximize".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "space".to_string(),
                function: "togglefloating".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "Tab".to_string(),
                function: "toggle_overview".to_string(),
                argument: ArgumentConfig::Int(1),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "Tab".to_string(),
                function: "window_switcher".to_string(),
                argument: ArgumentConfig::Int(1),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "Tab".to_string(),
                function: "window_switcher".to_string(),
                argument: ArgumentConfig::Int(-1),
            },
            KeyConfig {
                modifier: vec!["Mod4".to_string()],
                key: "grave".to_string(),
                function: "application_switcher".to_string(),
                argument: ArgumentConfig::Int(1),
            },
            KeyConfig {
                modifier: vec!["Mod4".to_string(), "Shift".to_string()],
                key: "grave".to_string(),
                function: "application_switcher".to_string(),
                argument: ArgumentConfig::Int(-1),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "Page_Up".to_string(),
                function: "loopview".to_string(),
                argument: ArgumentConfig::Int(-1),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "Page_Down".to_string(),
                function: "loopview".to_string(),
                argument: ArgumentConfig::Int(1),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "c".to_string(),
                function: "killclient".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "n".to_string(),
                function: "minimize".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            Self::default_restore_preview_key(),
            Self::default_shortcut_passthrough_key(),
            Self::default_spawn_placement_key(),
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "t".to_string(),
                function: "setlayout".to_string(),
                argument: ArgumentConfig::String("tile".to_string()),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "t".to_string(),
                function: "setlayout".to_string(),
                argument: ArgumentConfig::String("fibonacci".to_string()),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "f".to_string(),
                function: "setlayout".to_string(),
                argument: ArgumentConfig::String("float".to_string()),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "m".to_string(),
                function: "setlayout".to_string(),
                argument: ArgumentConfig::String("monocle".to_string()),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "u".to_string(),
                function: "setlayout".to_string(),
                argument: ArgumentConfig::String("centeredmaster".to_string()),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "u".to_string(),
                function: "setlayout".to_string(),
                argument: ArgumentConfig::String("bstack".to_string()),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "g".to_string(),
                function: "setlayout".to_string(),
                argument: ArgumentConfig::String("grid".to_string()),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "g".to_string(),
                function: "setlayout".to_string(),
                argument: ArgumentConfig::String("deck".to_string()),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "y".to_string(),
                function: "setlayout".to_string(),
                argument: ArgumentConfig::String("threecol".to_string()),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "y".to_string(),
                function: "setlayout".to_string(),
                argument: ArgumentConfig::String("tatami".to_string()),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "slash".to_string(),
                function: "show_keybindings".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "space".to_string(),
                function: "cyclelayout".to_string(),
                argument: ArgumentConfig::Int(1),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "space".to_string(),
                function: "cyclelayout".to_string(),
                argument: ArgumentConfig::Int(-1),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "grave".to_string(),
                function: "lastlayout".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "f".to_string(),
                function: "setlayout".to_string(),
                argument: ArgumentConfig::String("fullscreen".to_string()),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "0".to_string(),
                function: "view".to_string(),
                argument: ArgumentConfig::UInt(!0), // 所有标签
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "0".to_string(),
                function: "tag".to_string(),
                argument: ArgumentConfig::UInt(!0), // 所有标签
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "comma".to_string(),
                function: "focusmon".to_string(),
                argument: ArgumentConfig::Int(-1),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "period".to_string(),
                function: "focusmon".to_string(),
                argument: ArgumentConfig::Int(1),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "s".to_string(),
                function: "take_screenshot".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            // Dedicated capture keys group screenshots and recording on one
            // physical key. The letter aliases remain useful on laptops.
            KeyConfig {
                modifier: vec![],
                key: "Print".to_string(),
                function: "take_screenshot".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Shift".to_string()],
                key: "Print".to_string(),
                function: "take_screenshot_fullscreen".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "s".to_string(),
                function: "take_screenshot_fullscreen".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "comma".to_string(),
                function: "tagmon".to_string(),
                argument: ArgumentConfig::Int(-1),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "period".to_string(),
                function: "tagmon".to_string(),
                argument: ArgumentConfig::Int(1),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "n".to_string(),
                function: "togglescratchpad".to_string(),
                argument: ArgumentConfig::StringVec(vec!["term".to_string()]),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "m".to_string(),
                function: "togglescratchpad".to_string(),
                argument: ArgumentConfig::StringVec(vec![
                    "music".to_string(),
                    "spotify".to_string(),
                ]),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "c".to_string(),
                function: "togglescratchpad".to_string(),
                argument: ArgumentConfig::StringVec(vec![
                    "calc".to_string(),
                    "qalculate-gtk".to_string(),
                ]),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "s".to_string(),
                function: "togglesticky".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "p".to_string(),
                function: "togglepip".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "w".to_string(),
                function: "setlayout".to_string(),
                argument: ArgumentConfig::String("scrolling".to_string()),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "v".to_string(),
                function: "setlayout".to_string(),
                argument: ArgumentConfig::String("vstack".to_string()),
            },
            // Scrolling layout: consume/expel
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "a".to_string(),
                function: "scrolling_toggle_attach_mode".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "h".to_string(),
                function: "scrolling_consume".to_string(),
                argument: ArgumentConfig::Int(-1),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "l".to_string(),
                function: "scrolling_consume".to_string(),
                argument: ArgumentConfig::Int(1),
            },
            KeyConfig {
                modifier: vec![
                    "Mod1".to_string(),
                    "Control".to_string(),
                    "Shift".to_string(),
                ],
                key: "h".to_string(),
                function: "scrolling_expel".to_string(),
                argument: ArgumentConfig::Int(-1),
            },
            KeyConfig {
                modifier: vec![
                    "Mod1".to_string(),
                    "Control".to_string(),
                    "Shift".to_string(),
                ],
                key: "l".to_string(),
                function: "scrolling_expel".to_string(),
                argument: ArgumentConfig::Int(1),
            },
            // Floating-window edge snapping: the keyboard form of dropping a
            // dragged window on a monitor edge (left/right halves, maximize).
            // Up is a real maximize: it fills the work area, publishes the
            // maximized state, and pressing it again restores the previous
            // rect. Alt+Ctrl+Return also maximizes tiled windows.
            // The corner quarters (top-left, top-right, bottom-left,
            // bottom-right) are bindable but deliberately ship without
            // defaults: corners do not map honestly onto arrow keys.
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "Left".to_string(),
                function: "snap_window".to_string(),
                argument: ArgumentConfig::String("left".to_string()),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "Right".to_string(),
                function: "snap_window".to_string(),
                argument: ArgumentConfig::String("right".to_string()),
            },
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "Up".to_string(),
                function: "snap_window".to_string(),
                argument: ArgumentConfig::String("maximize".to_string()),
            },
            Self::default_restore_snap_key(),
            // End the session through Alt+Shift+Escape's confirmed menu;
            // direct `quit` remains an explicit user binding / IPC command.
            KeyConfig {
                modifier: vec!["Mod1".to_string(), "Shift".to_string()],
                key: "r".to_string(),
                function: "restart".to_string(),
                argument: ArgumentConfig::Int(0),
            },
        ];
        keys.extend(Self::default_media_player_keys());
        keys.extend(Self::default_monitor_swap_keys());
        keys.extend(Self::default_directional_focus_keys());
        keys.extend(Self::default_directional_swap_keys());
        keys.extend(Self::monitor_direction_keys());
        keys.extend((1..=9).map(|tag| KeyConfig {
            modifier: vec!["Mod1".into(), "Shift".into()],
            key: format!("F{tag}"),
            function: "tagmon_to_tag".into(),
            argument: ArgumentConfig::Int(tag),
        }));
        keys
    }

    fn get_default_button_configs() -> Vec<ButtonConfig> {
        vec![
            ButtonConfig {
                click_type: "ClkClientWin".to_string(),
                modifier: vec!["Mod1".to_string()],
                button: 1, // 左键
                function: "movemouse".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            ButtonConfig {
                click_type: "ClkClientWin".to_string(),
                modifier: vec!["Mod1".to_string()],
                button: 2, // 中键
                function: "togglefloating".to_string(),
                argument: ArgumentConfig::Int(0),
            },
            ButtonConfig {
                click_type: "ClkClientWin".to_string(),
                modifier: vec!["Mod1".to_string()],
                button: 3, // 右键
                function: "resizemouse".to_string(),
                argument: ArgumentConfig::Int(0),
            },
        ]
    }

    fn get_default_rules() -> Vec<RuleConfig> {
        vec![]
    }

    pub fn load_from_file<P: AsRef<Path>>(path: P) -> Result<Self, ConfigError> {
        let content = read_config_text(path.as_ref())?;
        let config: TomlConfig = toml::from_str(&content)?;
        let cfg = Self {
            inner: config,
            legacy_edge_shell: Self::load_legacy_edge_shell(),
            gesture_policy_generation: next_gesture_policy_generation(),
        };
        let diagnostics = cfg.diagnostics();
        if diagnostics.has_errors() {
            return Err(ConfigError::Validation(diagnostics));
        }
        if !diagnostics.is_empty() {
            log::warn!("[config] {diagnostics}");
        }
        Ok(cfg)
    }

    /// Load from [`Self::resolve_load_path`], falling back to the built-in
    /// defaults (with a stderr note) when the file is missing or invalid.
    ///
    /// This is the production load path behind [`CONFIG`]. Unit tests never
    /// reach it through the global (see the `CONFIG` docs), so the doctest
    /// below is what keeps the real resolve-and-read path exercised against
    /// the host's actual config location. It is read-only: the template
    /// generation on first launch lives in the `CONFIG` initializer, not
    /// here.
    ///
    /// ```
    /// let config = jwm::config::Config::load_default();
    /// assert!(config.tags_length() >= 1);
    /// ```
    pub fn load_default() -> Self {
        let path = Self::resolve_load_path();
        match Self::load_from_file(&path) {
            Ok(config) => {
                println!("Configuration loaded from: {}", path.display());
                config
            }
            Err(error) => {
                eprintln!(
                    "Failed to load configuration from {}: {error}; using built-in defaults",
                    path.display()
                );
                Self::default()
            }
        }
    }

    pub fn key_configs(&self) -> &[KeyConfig] {
        &self.inner.keybindings.keys
    }

    /// Configured primary modifier name (`Mod1`, `Mod4`, …) used for
    /// synthetic tag chords in the keybinding viewer and the tag table.
    pub fn modkey(&self) -> &str {
        &self.inner.keybindings.modkey
    }

    /// Optional two-step chord table (`leader` then second key).
    pub fn chord_config(&self) -> &ChordConfig {
        &self.inner.keybindings.chord
    }

    pub fn border_px(&self) -> u32 {
        self.inner.appearance.border_px
    }

    pub fn gap_px(&self) -> u32 {
        self.inner.appearance.gap_px
    }

    /// The gap layouts start from: `gap_px` within the same ceiling that
    /// `setgaps` and saved per-tag layouts use, so a larger configured value
    /// no longer drops to that ceiling on the first `setgaps +N` or restart.
    pub fn layout_gap(&self) -> i32 {
        self.gap_px().min(MAX_LAYOUT_GAP_PX.cast_unsigned()) as i32
    }

    pub fn snap(&self) -> u32 {
        self.inner.appearance.snap
    }

    pub fn status_bar_padding(&self) -> i32 {
        self.inner.appearance.status_bar_padding
    }

    pub fn status_bar_height(&self) -> i32 {
        self.inner.appearance.status_bar_height
    }

    pub fn system_ui_font(&self) -> &str {
        &self.inner.appearance.system_ui_font
    }

    /// Configured Xcursor theme name, or "" to defer to the environment.
    /// See [`Config::resolved_cursor`] for the value backends should use.
    pub fn cursor_theme(&self) -> &str {
        &self.inner.appearance.cursor_theme
    }

    /// Configured pointer size in pixels, or 0 to defer to the environment.
    /// See [`Config::resolved_cursor`] for the value backends should use.
    pub fn cursor_size(&self) -> u32 {
        self.inner.appearance.cursor_size
    }

    /// Design language for JWM's own overlays: `"material"` or `"glass"`.
    pub fn ui_density(&self) -> f32 {
        self.inner.appearance.ui_density
    }

    pub fn control_center_solid(&self) -> bool {
        self.inner.appearance.control_center_solid
    }

    pub fn ui_surface_opacity(&self) -> f32 {
        self.inner.appearance.ui_surface_opacity
    }

    pub fn ui_theme(&self) -> &str {
        &self.inner.appearance.ui_theme
    }

    /// Resolve the effective cursor theme/size a rendering backend should use.
    ///
    /// Precedence: the `[appearance]` config values win when set; otherwise the
    /// `XCURSOR_THEME` / `XCURSOR_SIZE` environment variables are honored (for
    /// compatibility with existing sessions); otherwise the built-in defaults
    /// ("default", 24px) apply. Sizes outside 1..=512 are rejected for the
    /// environment and clamped for already-loaded configuration so backends
    /// that use signed dimensions can never observe an overflowed value.
    pub fn resolved_cursor(&self) -> (String, u32) {
        let theme = {
            let configured = &self.inner.appearance.cursor_theme;
            if configured.trim().is_empty() {
                crate::child_environment::var("XCURSOR_THEME").unwrap_or_else(|_| "default".into())
            } else {
                configured.clone()
            }
        };
        let size = resolve_cursor_size(
            self.inner.appearance.cursor_size,
            crate::child_environment::var_os("XCURSOR_SIZE").as_deref(),
        );
        (theme, size)
    }

    pub fn show_bar(&self) -> bool {
        self.inner.status_bar.show_bar
    }

    pub fn status_bar_name(&self) -> &str {
        &self.inner.status_bar.name
    }

    pub fn status_bar_config(&self) -> &StatusBarConfig {
        &self.inner.status_bar
    }

    pub fn status_bar_layout(&self) -> StatusBarLayout {
        self.inner.status_bar.layout
    }

    /// The legacy coordinated layout is suppressed by an explicit new table.
    pub fn status_bar_four_edge(&self) -> bool {
        self.inner.desktop_shell.is_none() && self.status_bar_layout() == StatusBarLayout::FourEdge
    }

    fn effective_desktop_shell(&self) -> (DesktopShellConfig, DesktopShellSource) {
        // Once migrated, ownership belongs to the session: changing the top
        // frontend must not change a legacy companion configuration's owner.
        DesktopShellConfig::resolve(
            self.inner.desktop_shell.as_ref(),
            self.status_bar_layout() == StatusBarLayout::FourEdge,
            self.legacy_edge_shell.as_ref(),
        )
    }

    pub fn desktop_shell_config(&self) -> DesktopShellConfig {
        self.effective_desktop_shell().0
    }

    pub fn desktop_shell_source(&self) -> DesktopShellSource {
        self.effective_desktop_shell().1
    }

    pub fn desktop_shell_enabled(&self) -> bool {
        self.desktop_shell_config().enabled
    }

    fn load_legacy_edge_shell() -> Option<xbar_core::edge_shell::EdgeShellConfig> {
        let path = std::env::var_os("XBAR_CONFIG")
            .filter(|value| !value.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("XDG_CONFIG_HOME")
                    .filter(|value| !value.is_empty())
                    .map(std::path::PathBuf::from)
                    .or_else(|| {
                        std::env::var_os("HOME")
                            .map(|path| std::path::PathBuf::from(path).join(".config"))
                    })
                    .map(|path| path.join("xbar/config.toml"))
            })?;
        Self::legacy_edge_shell_from_file(&path)
    }

    fn legacy_edge_shell_from_file(path: &Path) -> Option<xbar_core::edge_shell::EdgeShellConfig> {
        let content = read_config_text(path).ok()?;
        let value: toml::Value = toml::from_str(&content).ok()?;
        let legacy: xbar_core::edge_shell::EdgeShellConfig =
            value.get("edge_shell")?.clone().try_into().ok()?;
        legacy.validate().ok()?;
        Some(legacy)
    }

    /// Called by the session supervisor's bounded health timer. Invalid legacy
    /// edits retain the last valid modes; explicit new ownership never polls it.
    pub(crate) fn refreshed_legacy_desktop_shell(&self) -> Option<Self> {
        if self.inner.desktop_shell.is_some()
            || self.status_bar_layout() == StatusBarLayout::FourEdge
        {
            return None;
        }
        self.with_refreshed_legacy_desktop_shell(Self::load_legacy_edge_shell())
    }

    fn with_refreshed_legacy_desktop_shell(
        &self,
        latest: Option<xbar_core::edge_shell::EdgeShellConfig>,
    ) -> Option<Self> {
        if self.inner.desktop_shell.is_some()
            || self.status_bar_layout() == StatusBarLayout::FourEdge
        {
            return None;
        }
        let latest = latest?;
        if self.legacy_edge_shell.as_ref() == Some(&latest) {
            return None;
        }
        let mut updated = self.clone();
        updated.legacy_edge_shell = Some(latest);
        Some(updated)
    }

    pub fn status_bar_position(&self) -> BarEdge {
        self.inner.status_bar.position
    }

    pub fn status_bar_position_for_monitor(&self, monitor: i32) -> BarEdge {
        // The top surface owns the WM transport and the native auxiliary
        // panels follow it. The single-bar edge preference is retained so
        // returning to the single layout restores the user's placement.
        if self.desktop_shell_enabled() {
            return BarEdge::Top;
        }
        self.inner
            .status_bar
            .monitors
            .iter()
            .find(|entry| entry.monitor == monitor)
            .map_or(self.inner.status_bar.position, |entry| entry.position)
    }

    pub fn colors(&self) -> &ColorsConfig {
        &self.inner.colors
    }

    pub fn workscenes(&self) -> &[crate::jwm::features::workscenes::Workscene] {
        &self.inner.workscenes
    }

    pub fn behavior(&self) -> &BehaviorConfig {
        &self.inner.behavior
    }

    pub fn input(&self) -> &InputConfig {
        &self.inner.input
    }

    pub fn drag_threshold_px(&self) -> u32 {
        self.inner.behavior.drag_threshold_px
    }

    pub fn client_moveresize(&self) -> ClientMoveResize {
        ClientMoveResize::from_str(&self.inner.behavior.client_moveresize)
    }

    pub fn new_client_position(&self) -> NewClientPosition {
        NewClientPosition::from_str(&self.inner.behavior.new_client_position)
    }

    pub fn compositor_enabled(&self) -> bool {
        self.inner.behavior.compositor
    }

    pub fn m_fact(&self) -> f32 {
        self.inner.layout.m_fact
    }

    pub fn n_master(&self) -> u32 {
        self.inner.layout.n_master
    }

    pub fn tags_length(&self) -> usize {
        // Tag masks are built with `1u32 << tag`, so a value >= 32 (or 0) from a
        // malformed config would shift-overflow / produce empty masks. Clamp to a
        // usable range so every downstream `1 << i` and `(1 << n) - 1` stays sound.
        self.inner.layout.tags_length.clamp(1, 31)
    }

    pub fn tagmask(&self) -> u32 {
        (1 << self.tags_length()) - 1
    }

    /// Whether a layout change is written back to the config file.
    pub fn layout_persist_tags(&self) -> bool {
        self.inner.layout.persist_tags
    }

    /// Every stored per-tag layout, in file order.
    pub fn layout_tags(&self) -> &[LayoutTagConfig] {
        &self.inner.layout.tags
    }

    /// The stored layout for `tag` on monitor `monitor`.
    ///
    /// A monitor-specific entry wins over an any-monitor one, so the usual
    /// hand-written `monitor = -1` line is a default the saved per-monitor
    /// entries then refine. Prefer [`Self::layout_for_tag_on_output`] when
    /// the output's connector / `stable_key` is known.
    pub fn layout_for_tag(&self, monitor: i32, tag: usize) -> Option<&LayoutTagConfig> {
        self.layout_for_tag_on_output(monitor, tag, None)
    }

    /// The stored layout for `tag` on the output currently numbered
    /// `monitor`, optionally identified by `connector`
    /// (`OutputIdentity.stable_key` / connector).
    ///
    /// Lookup order: an entry whose `connector` matches; then an entry whose
    /// `monitor` equals `monitor` (skipping entries that name a different
    /// connector); then a wildcard (`monitor < 0`). Wildcards ignore
    /// `connector`.
    pub fn layout_for_tag_on_output(
        &self,
        monitor: i32,
        tag: usize,
        connector: Option<&str>,
    ) -> Option<&LayoutTagConfig> {
        let matching = |entry: &&LayoutTagConfig| entry.tag == tag;
        let key = connector.filter(|value| !value.is_empty());
        if let Some(key) = key {
            if let Some(entry) = self
                .inner
                .layout
                .tags
                .iter()
                .filter(matching)
                .find(|entry| entry.connector.as_deref() == Some(key))
            {
                return Some(entry);
            }
        }
        self.inner
            .layout
            .tags
            .iter()
            .filter(matching)
            .find(|entry| {
                entry.monitor == monitor
                    && match (entry.connector.as_deref(), key) {
                        // An entry that names another output belongs there,
                        // even when its saved monitor number collides after
                        // hotplug renumbering.
                        (Some(saved), Some(live)) => saved == live,
                        (Some(_), None) => true,
                        (None, _) => true,
                    }
            })
            .or_else(|| {
                self.inner
                    .layout
                    .tags
                    .iter()
                    .filter(matching)
                    .find(|entry| entry.monitor < 0)
            })
    }

    /// Replace the stored per-tag layouts in memory. Writing them to disk is
    /// [`Self::persist_layout_tags`].
    pub fn set_layout_tags(&mut self, tags: Vec<LayoutTagConfig>) {
        self.inner.layout.tags = tags;
    }

    pub fn animation_enabled(&self) -> bool {
        self.inner.animation.enabled
    }

    /// Whether decorative geometry motion should run at all.
    ///
    /// `speed = "instant"` and a zero duration are both user-facing ways to
    /// request an immediate transition. Compositor-owned surfaces (the shell,
    /// OSD, toasts and debug HUD) use this alongside the ordinary window
    /// animation paths so the global switch has one consistent meaning.
    pub fn motion_enabled(&self) -> bool {
        self.animation_enabled() && !self.animation_duration().is_zero()
    }

    pub fn animation_speed(&self) -> AnimationSpeed {
        AnimationSpeed::from_str(&self.inner.animation.speed)
    }

    pub fn animation_duration(&self) -> Duration {
        let speed = self.animation_speed();
        let base_ms = self.inner.animation.duration_ms;
        Duration::from_millis(speed.apply_duration(base_ms))
    }

    pub fn animation_easing(&self) -> Easing {
        Easing::from_str(&self.inner.animation.easing)
    }

    pub fn layout_easing(&self) -> Easing {
        self.inner
            .animation
            .layout_easing
            .as_deref()
            .map(Easing::from_str)
            .unwrap_or_else(|| self.animation_easing())
    }

    /// Compile the chord configuration into a runtime-ready structure.
    /// Returns `None` when chord support is disabled or the leader is unparseable.
    pub fn compile_chord(&self) -> Option<CompiledChord> {
        let chord = &self.inner.keybindings.chord;
        if chord.leader_key.is_empty() {
            return None;
        }
        let leader_mods = self.parse_modifiers(&chord.leader_modifier);
        let leader_sym = self.parse_keysym(&chord.leader_key)?;
        let mut bindings = Vec::with_capacity(chord.bindings.len());
        for kc in &chord.bindings {
            if let Some(wmkey) = self.convert_key_config(kc) {
                bindings.push(wmkey);
            }
        }
        Some(CompiledChord {
            leader: (leader_mods, leader_sym),
            timeout: Duration::from_millis(
                chord
                    .timeout_ms
                    .clamp(MIN_CHORD_TIMEOUT_MS, MAX_CHORD_TIMEOUT_MS),
            ),
            bindings,
        })
    }

    /// Keep restore reachable in older key lists, using the same eligibility
    /// decision for runtime bindings and the shortcut viewer. An explicit
    /// restore binding, another action on this key, or a chord leader wins.
    pub fn restore_preview_fallback_key(&self) -> Option<KeyConfig> {
        let fallback = Self::default_restore_preview_key();
        let modifiers = self.parse_modifiers(&fallback.modifier);
        let key_sym = self.parse_keysym(&fallback.key)?;
        let occupied = self.key_configs().iter().any(|key| {
            self.convert_key_config(key).is_some()
                && (key.function == "restore_preview"
                    || ((self.parse_modifiers(&key.modifier) & !Mods::CAPS) == modifiers
                        && self.parse_keysym(&key.key) == Some(key_sym)))
        });
        let chord = self.chord_config();
        // Disabled/invalid leaders and invalid second keys are not reachable.
        // Keep the legacy fallback available when a stored chord is inactive.
        let chord_enabled = !chord.leader_key.is_empty()
            && self.parse_keysym(&chord.leader_key).is_some()
            && !self
                .parse_modifiers(&chord.leader_modifier)
                .contains(Mods::CAPS);
        let restore_in_chord = chord_enabled
            && chord.bindings.iter().any(|key| {
                key.function == "restore_preview" && self.convert_key_config(key).is_some()
            });
        let leader_occupied = self.parse_modifiers(&chord.leader_modifier) == modifiers
            && self.parse_keysym(&chord.leader_key) == Some(key_sym);
        (!occupied && !restore_in_chord && !leader_occupied).then_some(fallback)
    }

    /// A direct binding must remain reachable while the chord leader and all
    /// other WM shortcuts are released to the remote client.
    pub fn shortcut_passthrough_fallback_key(&self) -> Option<KeyConfig> {
        let fallback = Self::default_shortcut_passthrough_key();
        let modifiers = self.parse_modifiers(&fallback.modifier);
        let keysym = self.parse_keysym(&fallback.key)?;
        let occupied = self.key_configs().iter().any(|key| {
            self.convert_key_config(key).is_some()
                && (key.function == fallback.function
                    || ((self.parse_modifiers(&key.modifier) & !Mods::CAPS) == modifiers
                        && self.parse_keysym(&key.key) == Some(keysym)))
        });
        let chord = self.chord_config();
        let leader_occupied = self.parse_modifiers(&chord.leader_modifier) == modifiers
            && self.parse_keysym(&chord.leader_key) == Some(keysym);
        (!occupied && !leader_occupied).then_some(fallback)
    }

    /// Old key lists gain the pin toggle unless a user binding or leader owns
    /// its chord. Use the same decision in the runtime and shortcut viewer.
    pub fn spawn_placement_fallback_key(&self) -> Option<KeyConfig> {
        let fallback = Self::default_spawn_placement_key();
        let modifiers = self.parse_modifiers(&fallback.modifier);
        let keysym = self.parse_keysym(&fallback.key)?;
        let occupied = self.key_configs().iter().any(|key| {
            self.convert_key_config(key).is_some()
                && (key.function == fallback.function
                    || ((self.parse_modifiers(&key.modifier) & !(Mods::CAPS | Mods::NUMLOCK))
                        == modifiers
                        && self.parse_keysym(&key.key) == Some(keysym)))
        });
        let chord = self.chord_config();
        let leader_occupied = self.parse_modifiers(&chord.leader_modifier) == modifiers
            && self.parse_keysym(&chord.leader_key) == Some(keysym);
        let in_chord = self.compile_chord().is_some()
            && chord.bindings.iter().any(|key| {
                key.function == fallback.function && self.convert_key_config(key).is_some()
            });
        (!occupied && !leader_occupied && !in_chord).then_some(fallback)
    }

    /// Older key lists gain the media entry points without taking an existing
    /// binding or chord leader. Share this decision with the shortcut viewer.
    pub fn media_player_fallback_keys(&self) -> Vec<KeyConfig> {
        self.available_fallback_keys(Self::default_media_player_keys())
    }

    pub fn monitor_swap_fallback_keys(&self) -> Vec<KeyConfig> {
        self.available_fallback_keys(Self::default_monitor_swap_keys())
    }

    /// Install Eva only when neither an existing binding nor a chord owns its key.
    pub fn eva_toggle_fallback_keys(&self) -> Vec<KeyConfig> {
        self.available_fallback_keys([Self::default_eva_toggle_key()])
    }

    pub fn eva_wake_toggle_fallback_keys(&self) -> Vec<KeyConfig> {
        self.available_fallback_keys([Self::default_eva_wake_toggle_key()])
    }

    pub fn desktop_shell_mode_fallback_keys(&self) -> Vec<KeyConfig> {
        self.available_fallback_keys([Self::default_desktop_shell_mode_key()])
    }

    /// Leave existing direct viewers, user launchers and chord leaders in
    /// charge of their shortcuts, including on upgrade.
    pub fn remote_control_fallback_keys(&self) -> Vec<KeyConfig> {
        self.remote_control_fallback_keys_for(get_backend_family())
    }

    fn remote_control_fallback_keys_for(&self, family: BackendFamily) -> Vec<KeyConfig> {
        let native_hub = match family {
            BackendFamily::X11 => cfg!(feature = "remote-x11"),
            BackendFamily::Wayland => cfg!(feature = "remote-wayland"),
        };
        if !native_hub {
            return Vec::new();
        }
        let opens_hub = |key: &KeyConfig| {
            key.function == "spawn"
                && matches!(&key.argument, ArgumentConfig::StringVec(argv)
                if argv.first().and_then(|path| std::path::Path::new(path).file_name())
                    .is_some_and(|name| name == "jwm-remote") && argv.iter().any(|arg| arg == "pick"))
        };
        if self.key_configs().iter().any(opens_hub)
            || (self.compile_chord().is_some()
                && self.chord_config().bindings.iter().any(opens_hub))
        {
            return Vec::new();
        }
        self.available_fallback_keys([KeyConfig {
            modifier: vec!["Mod4".into()],
            key: "r".into(),
            function: "remote_control".into(),
            argument: ArgumentConfig::Int(0),
        }])
    }

    fn available_fallback_keys(
        &self,
        defaults: impl IntoIterator<Item = KeyConfig>,
    ) -> Vec<KeyConfig> {
        let chord = self.chord_config();
        let chord_enabled = self.compile_chord().is_some();
        defaults
            .into_iter()
            .filter(|fallback| {
                let modifiers = self.parse_modifiers(&fallback.modifier);
                let keysym = self.parse_keysym(&fallback.key);
                let same_action = |key: &KeyConfig| {
                    self.parse_function(&key.function)
                        .zip(self.parse_function(&fallback.function))
                        .is_some_and(|(a, b)| std::ptr::fn_addr_eq(a, b))
                };
                let occupied = self.key_configs().iter().any(|key| {
                    self.convert_key_config(key).is_some()
                        && (same_action(key)
                            || ((self.parse_modifiers(&key.modifier)
                                & !(Mods::CAPS | Mods::NUMLOCK))
                                == modifiers
                                && self.parse_keysym(&key.key) == keysym))
                });
                let leader_occupied = self.parse_modifiers(&chord.leader_modifier) == modifiers
                    && self.parse_keysym(&chord.leader_key) == keysym;
                let in_chord = chord_enabled
                    && chord
                        .bindings
                        .iter()
                        .any(|key| same_action(key) && self.convert_key_config(key).is_some());
                !occupied && !leader_occupied && !in_chord
            })
            .collect()
    }

    /// Policy-reserved lock shortcuts remain available during local viewer
    /// handoff. Platform routing receives only neutral chords, not WM actions.
    #[cfg(any(test, feature = "backend-wayland-udev"))]
    pub(crate) fn reserved_lock_shortcuts(&self) -> Vec<(Mods, KeySym)> {
        self.get_keys()
            .into_iter()
            .filter(|key| {
                key.func_opt.is_some_and(|function| {
                    std::ptr::fn_addr_eq(function, Jwm::lock_screen as WMFuncType)
                        || std::ptr::fn_addr_eq(function, Jwm::lock_monitor as WMFuncType)
                })
            })
            .map(|key| (key.mask, key.key_sym))
            .collect()
    }

    pub fn get_keys(&self) -> Vec<WMKey> {
        let mut keys = self.compile_keys(|_| {});
        keys.extend(self.tag_bindings());
        keys
    }

    /// Use the same accepted bindings as dispatch, including migrations and
    /// fallbacks. The guide summarizes generated workspace keys separately.
    pub(crate) fn effective_key_configs(&self) -> Vec<KeyConfig> {
        let mut configs = Vec::with_capacity(self.key_configs().len());
        self.compile_keys(|config| configs.push(config.clone()));
        configs
    }

    // Only the guide needs source labels. Runtime key grabs never clone them.
    fn compile_keys(&self, mut accepted: impl FnMut(&KeyConfig)) -> Vec<WMKey> {
        let mut keys = self.configured_keys(&mut accepted);
        self.append_fallback_keys(&mut keys, accepted);
        keys
    }

    fn tag_bindings(&self) -> impl Iterator<Item = WMKey> + '_ {
        (0..self.tags_length()).flat_map(|i| self.generate_tag_keys(i))
    }

    fn configured_keys(&self, mut accepted: impl FnMut(&KeyConfig)) -> Vec<WMKey> {
        let mut keys = Vec::new();

        let chord_is_occupied = |modifiers: Mods, key: &str| {
            self.inner.keybindings.keys.iter().any(|binding| {
                binding.key == key && self.parse_modifiers(&binding.modifier) == modifiers
            })
        };
        let calc_migration_available = !chord_is_occupied(Mods::ALT | Mods::CONTROL, "c");
        let sticky_migration_available = !chord_is_occupied(Mods::ALT | Mods::CONTROL, "s");

        for key_config in &self.inner.keybindings.keys {
            // Templates generated before the safe-control-plane upgrade used
            // Alt+Shift+C/S twice. Keep those existing files functional in
            // memory while `--check-config` points users at the explicit new
            // chords written by current templates.
            let migrated = if calc_migration_available
                && key_config.function == "togglescratchpad"
                && key_config.key == "c"
                && self.parse_modifiers(&key_config.modifier) == (Mods::ALT | Mods::SHIFT)
                && matches!(
                    &key_config.argument,
                    ArgumentConfig::StringVec(command)
                        if command.first().is_some_and(|name| name == "calc")
                ) {
                log::info!(
                    "[config] remapping legacy calculator shortcut from Alt+Shift+C to Alt+Ctrl+C"
                );
                Some(KeyConfig {
                    modifier: vec!["Mod1".into(), "Control".into()],
                    key: key_config.key.clone(),
                    function: key_config.function.clone(),
                    argument: key_config.argument.clone(),
                })
            } else if sticky_migration_available
                && key_config.function == "togglesticky"
                && key_config.key == "s"
                && self.parse_modifiers(&key_config.modifier) == (Mods::ALT | Mods::SHIFT)
            {
                log::info!(
                    "[config] remapping legacy sticky shortcut from Alt+Shift+S to Alt+Ctrl+S"
                );
                Some(KeyConfig {
                    modifier: vec!["Mod1".into(), "Control".into()],
                    key: key_config.key.clone(),
                    function: key_config.function.clone(),
                    argument: key_config.argument.clone(),
                })
            } else {
                None
            };
            let effective = migrated.as_ref().unwrap_or(key_config);
            if let Some(key) = self.convert_key_config(effective) {
                accepted(effective);
                keys.push(key);
            }
        }
        keys
    }

    fn append_fallback_keys(&self, keys: &mut Vec<WMKey>, mut accepted: impl FnMut(&KeyConfig)) {
        // Existing config files contain a full snapshot of the key list, so
        // newly introduced defaults are not picked up automatically. Add the
        // recorder binding only when the user has neither configured the
        // action nor occupied its fallback chord.
        if !self
            .inner
            .keybindings
            .keys
            .iter()
            .any(|key| key.function == "toggle_audio_recording")
        {
            let fallback = KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "m".to_string(),
                function: "toggle_audio_recording".to_string(),
                argument: ArgumentConfig::Int(0),
            };
            if let Some(binding) = self.convert_key_config(&fallback) {
                let occupied = keys
                    .iter()
                    .any(|key| key.mask == binding.mask && key.key_sym == binding.key_sym);
                if occupied {
                    log::warn!(
                        "[config] built-in audio recorder has no shortcut: Alt+Ctrl+M is already occupied"
                    );
                } else {
                    log::info!(
                        "[config] legacy key list detected; enabling audio recorder on Alt+Ctrl+M"
                    );
                    accepted(&fallback);
                    keys.push(binding);
                }
            }
        }
        // Keep the built-in display configurator reachable for configurations
        // generated before the action was introduced.
        if !self
            .inner
            .keybindings
            .keys
            .iter()
            .any(|key| key.function == "monitor_layout")
        {
            let fallback = KeyConfig {
                modifier: vec!["Mod1".to_string(), "Control".to_string()],
                key: "o".to_string(),
                function: "monitor_layout".to_string(),
                argument: ArgumentConfig::Int(0),
            };
            if let Some(binding) = self.convert_key_config(&fallback) {
                let occupied = keys
                    .iter()
                    .any(|key| key.mask == binding.mask && key.key_sym == binding.key_sym);
                if occupied {
                    log::warn!(
                        "[config] display layout has no shortcut: Alt+Ctrl+O is already occupied"
                    );
                } else {
                    log::info!(
                        "[config] legacy key list detected; enabling display layout on Alt+Ctrl+O"
                    );
                    accepted(&fallback);
                    keys.push(binding);
                }
            }
        }
        // Same story for the tags overview: configurations snapshotted before
        // it existed gain its default chord unless they already spend it.
        if !self
            .inner
            .keybindings
            .keys
            .iter()
            .any(|key| key.function == "toggle_tags_overview")
        {
            let fallback = KeyConfig {
                modifier: vec!["Mod1".to_string()],
                key: "o".to_string(),
                function: "toggle_tags_overview".to_string(),
                argument: ArgumentConfig::Int(0),
            };
            if let Some(binding) = self.convert_key_config(&fallback) {
                let occupied = keys
                    .iter()
                    .any(|key| key.mask == binding.mask && key.key_sym == binding.key_sym);
                if occupied {
                    log::warn!("[config] tags overview has no shortcut: Alt+O is already occupied");
                } else {
                    log::info!(
                        "[config] legacy key list detected; enabling tags overview on Alt+O"
                    );
                    accepted(&fallback);
                    keys.push(binding);
                }
            }
        }
        // And for the per-monitor lock. A snapshotted key list cannot contain
        // an action that did not exist when it was written, and this chord is
        // both directions of the feature: it locks the monitor in use, and
        // over a shade it asks for the password that lifts it. Without it a
        // session reaches the feature from the control center and nowhere
        // else.
        if !self
            .inner
            .keybindings
            .keys
            .iter()
            .any(|key| key.function == "lock_monitor")
        {
            let fallback = KeyConfig {
                modifier: vec![
                    "Mod1".to_string(),
                    "Control".to_string(),
                    "Shift".to_string(),
                ],
                key: "Escape".to_string(),
                function: "lock_monitor".to_string(),
                argument: ArgumentConfig::Int(-1),
            };
            if let Some(binding) = self.convert_key_config(&fallback) {
                let occupied = keys
                    .iter()
                    .any(|key| key.mask == binding.mask && key.key_sym == binding.key_sym);
                if occupied {
                    log::warn!(
                        "[config] monitor lock has no shortcut: Alt+Ctrl+Shift+Escape is already occupied"
                    );
                } else {
                    log::info!(
                        "[config] legacy key list detected; enabling monitor lock on Alt+Ctrl+Shift+Escape"
                    );
                    accepted(&fallback);
                    keys.push(binding);
                }
            }
        }
        if let Some(fallback) = self.restore_preview_fallback_key()
            && let Some(binding) = self.convert_key_config(&fallback)
        {
            log::info!("[config] legacy key list detected; enabling restore preview on Alt+Ctrl+N");
            accepted(&fallback);
            keys.push(binding);
        }
        for fallback in self
            .shortcut_passthrough_fallback_key()
            .into_iter()
            .chain(self.spawn_placement_fallback_key())
            .chain(self.media_player_fallback_keys())
            .chain(self.monitor_swap_fallback_keys())
            .chain(self.available_fallback_keys(Self::default_directional_focus_keys()))
            .chain(self.available_fallback_keys(Self::default_directional_swap_keys()))
            .chain(self.available_fallback_keys(Self::monitor_direction_keys()))
            .chain(self.available_fallback_keys([Self::default_restore_snap_key()]))
            .chain(self.eva_toggle_fallback_keys())
            .chain(self.eva_wake_toggle_fallback_keys())
            .chain(self.desktop_shell_mode_fallback_keys())
            .chain(self.remote_control_fallback_keys())
        {
            if let Some(binding) = self.convert_key_config(&fallback) {
                accepted(&fallback);
                keys.push(binding);
            }
        }
    }

    pub fn get_rules(&self) -> Vec<WMRule> {
        self.inner
            .rules
            .iter()
            .map(|rule| {
                WMRule::new(
                    rule.class.clone(),
                    rule.instance.clone(),
                    rule.name.clone(),
                    rule.tags,
                    rule.is_floating,
                    rule.monitor,
                )
            })
            .collect()
    }

    pub fn get_termcmd() -> Vec<String> {
        if let Some(command) = terminal_override_from_env("JWM_TERMINAL") {
            return command;
        }
        ADVANCED_TERMINAL_PROBER
            .get_available_terminal()
            .map_or_else(
                || {
                    log::warn!("no supported terminal found; falling back to frost");
                    vec!["frost".to_string()]
                },
                |config| vec![config.command.clone()],
            )
    }

    /// Terminal argv prefix for running a child command from a
    /// `Terminal=true` desktop entry.
    ///
    /// Unlike [`Self::get_termcmd`], this includes the selected terminal's
    /// execution delimiter and skips interactive-only terminals such as frost
    /// and ember.
    pub fn get_terminal_exec_prefix() -> Vec<String> {
        if let Some(command) = terminal_override_from_env("JWM_TERMINAL") {
            if let Some(prefix) = configured_terminal_execution_prefix(command) {
                return prefix;
            }
            log::warn!(
                "[config] JWM_TERMINAL names an interactive-only terminal; selecting an execution-capable fallback"
            );
        }
        ADVANCED_TERMINAL_PROBER
            .get_available_terminal_for(TerminalPurpose::Execute)
            .and_then(|config| {
                Some(vec![
                    config.command.clone(),
                    config.execute_flag.clone()?,
                ])
            })
            .unwrap_or_else(|| {
                log::warn!(
                    "no execution-capable terminal found; Terminal=true applications will run directly"
                );
                Vec::new()
            })
    }

    pub fn get_scratchpad_termcmd() -> Vec<String> {
        if let Some(command) = terminal_override_from_env("JWM_SCRATCHPAD_TERMINAL") {
            if let Some(command) = configured_scratchpad_terminal(command) {
                return command;
            }
            log::warn!(
                "[config] JWM_SCRATCHPAD_TERMINAL names a terminal without stable window PID ownership; selecting a compatible fallback"
            );
        }
        // Prefer frost for scratchpad
        ADVANCED_TERMINAL_PROBER
            .get_available_terminal_for_with_priority(TerminalPurpose::Scratchpad, Some("frost"))
            .map_or_else(
                || {
                    log::warn!("no supported scratchpad terminal found; falling back to frost");
                    vec!["frost".to_string()]
                },
                |config| vec![config.command.clone()],
            )
    }

    fn convert_button_config(&self, btn_config: &ButtonConfig) -> Option<WMButton> {
        // X11 button 0 is AnyButton: grabbing it would take every click.
        if btn_config.button == 0 {
            return None;
        }
        let click_type = self.parse_click_type(&btn_config.click_type)?;
        let modifiers = self.parse_modifiers(&btn_config.modifier);
        let button = MouseButton::from_u8(btn_config.button as u8);
        let function = self.parse_function(&btn_config.function)?;
        let arg = self.convert_binding_argument(&btn_config.function, &btn_config.argument)?;

        Some(WMButton::new(
            click_type,
            modifiers,
            button,
            Some(function),
            arg,
        ))
    }

    fn parse_click_type(&self, click_type: &str) -> Option<WMClickType> {
        match click_type {
            "ClkClientWin" => Some(WMClickType::ClickClientWin),
            "ClkRootWin" => Some(WMClickType::ClickRootWin),
            _ => {
                eprintln!("Unknown click type: {}", click_type);
                None
            }
        }
    }

    fn parse_function(&self, func_name: &str) -> Option<WMFuncType> {
        match func_name {
            "spawn" => Some(Jwm::spawn),
            "eva_toggle" => Some(Jwm::eva_toggle),
            "eva_wake_toggle" => Some(Jwm::eva_wake_toggle),
            "app_launcher" => Some(Jwm::app_launcher),
            "remote_control" => Some(Jwm::remote_control),
            "monitor_layout" => Some(Jwm::monitor_layout),
            "lock_screen" => Some(Jwm::lock_screen),
            "lock_monitor" => Some(Jwm::lock_monitor),
            "unlock_monitor" => Some(Jwm::unlock_monitor),
            "focusstack" => Some(Jwm::focusstack),
            "focus_direction" => Some(Jwm::focus_direction),
            "swap_direction" => Some(Jwm::swap_direction),
            "focus_monitor_direction" => Some(Jwm::focus_monitor_direction),
            "send_monitor_direction" => Some(Jwm::send_monitor_direction),
            "focusmon" => Some(Jwm::focusmon),
            "focusmon_tag" => Some(Jwm::focusmon_tag),
            "take_screenshot" => Some(Jwm::take_screenshot),
            "take_screenshot_fullscreen" => Some(Jwm::take_screenshot_fullscreen),
            "quit" => Some(Jwm::quit),
            "restart" => Some(Jwm::restart),
            "killclient" => Some(Jwm::killclient),
            "minimize" => Some(Jwm::minimize),
            "restore_preview" => Some(Jwm::restore_preview),
            "show_desktop" => Some(Jwm::show_desktop),
            "toggle_shortcut_passthrough" => Some(Jwm::toggle_shortcut_passthrough),
            "zoom" => Some(Jwm::zoom),
            "snap_pair_detach" => Some(Jwm::snap_pair_detach),
            "snap_pair_minimize" => Some(Jwm::snap_pair_minimize),
            "snap_pair_forget" => Some(Jwm::snap_pair_forget),
            "snap_pair_load" => Some(Jwm::snap_pair_load),
            "snap_pair_menu" => Some(Jwm::snap_pair_menu),
            "snap_pair_recall" => Some(Jwm::snap_pair_recall),
            "snap_pair_ratio" => Some(Jwm::snap_pair_ratio),
            "snap_pair_restore" => Some(Jwm::snap_pair_restore),
            "snap_pair_save" => Some(Jwm::snap_pair_save),
            "snap_pair_swap" => Some(Jwm::snap_pair_swap),
            "snap_window" => Some(Jwm::snap_window),
            "restore_snap" => Some(Jwm::restore_snap),

            "setlayout" => Some(Jwm::setlayout),
            "lastlayout" => Some(Jwm::lastlayout),
            "togglefloating" => Some(Jwm::togglefloating),
            "toggle_spawn_placement" => Some(Jwm::toggle_spawn_placement),
            "togglebar" => Some(Jwm::togglebar),
            "toggle_desktop_shell_mode" => Some(Jwm::toggle_desktop_shell_mode),
            "setmfact" => Some(Jwm::setmfact),
            "setgaps" => Some(Jwm::setgaps),
            "setcfact" => Some(Jwm::setcfact),
            "incnmaster" => Some(Jwm::incnmaster),
            "movestack" => Some(Jwm::movestack),

            "view" => Some(Jwm::view),
            "tag" => Some(Jwm::tag),
            "toggleview" => Some(Jwm::toggleview),
            "toggletag" => Some(Jwm::toggletag),
            "tagmon" => Some(Jwm::tagmon),
            "tagmon_to_tag" => Some(Jwm::tagmon_to_tag),
            "swapmon" | "swap_monitors" => Some(Jwm::swapmon),
            "loopview" => Some(Jwm::loopview),
            "window_switcher" => Some(Jwm::window_switcher),
            "application_switcher" => Some(Jwm::application_switcher),

            "movemouse" => Some(Jwm::movemouse),
            "resizemouse" => Some(Jwm::resizemouse),
            "resizemouse_float" => Some(Jwm::resizemouse_float),
            "resize_horizontal" => Some(Jwm::resize_horizontal),
            "resize_vertical" => Some(Jwm::resize_vertical),
            "reset_layout_size" => Some(Jwm::reset_layout_size),
            "show_keybindings" => Some(Jwm::show_keybindings),
            "cyclelayout" => Some(Jwm::cyclelayout),
            "layout_picker" => Some(Jwm::layout_picker),
            "togglesticky" => Some(Jwm::togglesticky),
            "togglescratchpad" => Some(Jwm::togglescratchpad),
            "togglepip" => Some(Jwm::togglepip),
            "togglemaximize" => Some(Jwm::togglemaximize),
            "togglecompositor" => Some(Jwm::togglecompositor),
            "togglepartialdamage" => Some(Jwm::togglepartialdamage),
            "toggle_debug_hud" => Some(Jwm::toggle_debug_hud),
            "toggle_waterlily" => Some(Jwm::toggle_waterlily),
            "waterlily_case" => Some(Jwm::waterlily_case),
            "waterlily_palette" => Some(Jwm::waterlily_palette),
            // Compatibility only: new/default configuration must use the canonical name.
            "toggle_slime" => {
                log::warn!(
                    "config action `toggle_slime` is deprecated; use `toggle_waterlily` instead"
                );
                Some(Jwm::toggle_waterlily)
            }
            "toggle_overview" => Some(Jwm::toggle_overview),
            "cycle_overview" => Some(Jwm::cycle_overview),
            "toggle_magnifier" => Some(Jwm::toggle_magnifier),
            "toggle_peek" => Some(Jwm::toggle_peek),
            "toggle_annotation" => Some(Jwm::toggle_annotation),
            "save_session" => Some(Jwm::save_session),
            "restore_session" => Some(Jwm::restore_session),
            "toggle_expose" => Some(Jwm::toggle_expose),
            "toggle_tags_overview" => Some(Jwm::toggle_tags_overview),
            "toggle_recording" => Some(Jwm::toggle_recording),
            "volume_adjust" => Some(Jwm::volume_adjust),
            "volume_mute" => Some(Jwm::volume_mute),
            "toggle_mic_mute" => Some(Jwm::toggle_mic_mute),
            "brightness_adjust" => Some(Jwm::brightness_adjust),
            "control_center" => Some(Jwm::control_center),
            "notification_center" => Some(Jwm::notification_center),
            "media_play_pause" => Some(Jwm::media_play_pause),
            "media_next" => Some(Jwm::media_next),
            "media_previous" => Some(Jwm::media_previous),
            "media_stop" => Some(Jwm::media_stop),
            "music_player" => Some(Jwm::music_player),
            "video_player" => Some(Jwm::video_player),
            "session_menu" => Some(Jwm::session_menu),
            "toggle_night_light" => Some(Jwm::toggle_night_light),
            "toggle_idle_inhibit" => Some(Jwm::toggle_idle_inhibit),
            "toggle_wifi" => Some(Jwm::toggle_wifi),
            "wifi_picker" => Some(Jwm::wifi_picker),
            "audio_output_picker" => Some(Jwm::audio_output_picker),
            "audio_input_picker" => Some(Jwm::audio_input_picker),
            "bluetooth_picker" => Some(Jwm::bluetooth_picker),
            "calendar" => Some(Jwm::calendar),
            "clipboard_picker" => Some(Jwm::clipboard_picker),
            "wallpaper_picker" => Some(Jwm::wallpaper_picker),
            "toggle_bluetooth" => Some(Jwm::toggle_bluetooth),
            "adjust_recording_region" => Some(Jwm::adjust_recording_region),
            "toggle_audio_recording" => Some(Jwm::toggle_audio_recording),

            "scrolling_focus_column" => Some(Jwm::scrolling_focus_column),
            "scrolling_move_column" => Some(Jwm::scrolling_move_column),
            "scrolling_consume" => Some(Jwm::scrolling_consume),
            "scrolling_expel" => Some(Jwm::scrolling_expel),
            "scrolling_focus_window" => Some(Jwm::scrolling_focus_window),
            "scrolling_toggle_attach_mode" => Some(Jwm::scrolling_toggle_attach_mode),

            _ => None,
        }
    }

    // XKB exposes both names for each keypad page key. Use one identity
    // for dispatch and diagnostics but keep the configured label intact.
    fn canonical_key_name(key: &str) -> &str {
        match key {
            "KP_Prior" => "KP_Page_Up",
            "KP_Next" => "KP_Page_Down",
            _ => key,
        }
    }

    fn parse_keysym(&self, key: &str) -> Option<KeySym> {
        let ks: KeySym = match Self::canonical_key_name(key) {
            "Return" => k::KEY_Return,
            "Tab" => k::KEY_Tab,
            "space" => k::KEY_space,
            "Page_Up" => k::KEY_Page_Up,
            "Page_Down" => k::KEY_Page_Down,
            "comma" => k::KEY_comma,
            "period" => k::KEY_period,

            "a" => k::KEY_a,
            "b" => k::KEY_b,
            "c" => k::KEY_c,
            "d" => k::KEY_d,
            "e" => k::KEY_e,
            "f" => k::KEY_f,
            "g" => k::KEY_g,
            "h" => k::KEY_h,
            "i" => k::KEY_i,
            "j" => k::KEY_j,
            "k" => k::KEY_k,
            "l" => k::KEY_l,
            "m" => k::KEY_m,
            "n" => k::KEY_n,
            "o" => k::KEY_o,
            "p" => k::KEY_p,
            "q" => k::KEY_q,
            "r" => k::KEY_r,
            "s" => k::KEY_s,
            "t" => k::KEY_t,
            "u" => k::KEY_u,
            "v" => k::KEY_v,
            "w" => k::KEY_w,
            "x" => k::KEY_x,
            "y" => k::KEY_y,
            "z" => k::KEY_z,

            "0" => k::KEY_0,
            "1" => k::KEY_1,
            "2" => k::KEY_2,
            "3" => k::KEY_3,
            "4" => k::KEY_4,
            "5" => k::KEY_5,
            "6" => k::KEY_6,
            "7" => k::KEY_7,
            "8" => k::KEY_8,
            "9" => k::KEY_9,

            "F1" => k::KEY_F1,
            "F2" => k::KEY_F2,
            "F3" => k::KEY_F3,
            "F4" => k::KEY_F4,
            "F5" => k::KEY_F5,
            "F6" => k::KEY_F6,
            "F7" => k::KEY_F7,
            "F8" => k::KEY_F8,
            "F9" => k::KEY_F9,
            "F10" => k::KEY_F10,
            "F11" => k::KEY_F11,
            "F12" => k::KEY_F12,

            "Left" => k::KEY_Left,
            "Right" => k::KEY_Right,
            "Up" => k::KEY_Up,
            "Down" => k::KEY_Down,

            "slash" => k::KEY_slash,
            "question" => k::KEY_question,
            "grave" => k::KEY_grave,

            "Escape" => k::KEY_Escape,
            "BackSpace" => k::KEY_BackSpace,
            "Delete" => k::KEY_Delete,
            "Home" => k::KEY_Home,
            "End" => k::KEY_End,
            "Print" => k::KEY_Print,

            // Bind the base key independently of Num Lock or search text.
            "KP_Enter" => k::KEY_KP_Enter,
            "KP_Home" => k::KEY_KP_Home,
            "KP_Left" => k::KEY_KP_Left,
            "KP_Up" => k::KEY_KP_Up,
            "KP_Right" => k::KEY_KP_Right,
            "KP_Down" => k::KEY_KP_Down,
            "KP_Page_Up" => k::KEY_KP_Page_Up,
            "KP_Page_Down" => k::KEY_KP_Page_Down,
            "KP_End" => k::KEY_KP_End,
            "KP_Begin" => k::KEY_KP_Begin,
            "KP_Insert" => k::KEY_KP_Insert,
            "KP_Delete" => k::KEY_KP_Delete,

            // Media keys (dedicated laptop/keyboard function row).
            "XF86AudioRaiseVolume" => k::KEY_XF86AudioRaiseVolume,
            "XF86AudioLowerVolume" => k::KEY_XF86AudioLowerVolume,
            "XF86AudioMute" => k::KEY_XF86AudioMute,
            "XF86AudioMicMute" => k::KEY_XF86AudioMicMute,
            "XF86AudioPlay" => k::KEY_XF86AudioPlay,
            "XF86AudioPause" => k::KEY_XF86AudioPause,
            "XF86AudioNext" => k::KEY_XF86AudioNext,
            "XF86AudioPrev" => k::KEY_XF86AudioPrev,
            "XF86AudioStop" => k::KEY_XF86AudioStop,
            "XF86MonBrightnessUp" => k::KEY_XF86MonBrightnessUp,
            "XF86MonBrightnessDown" => k::KEY_XF86MonBrightnessDown,
            _ => return None,
        };
        Some(ks)
    }

    fn parse_modifiers(&self, modifiers: &[String]) -> Mods {
        let mut mask = Mods::empty();
        for modifier in modifiers {
            match modifier.as_str() {
                "Mod1" | "Alt" => mask |= Mods::ALT,
                "Mod2" => mask |= Mods::MOD2,
                "Mod3" => mask |= Mods::MOD3,
                "Mod4" | "Super" | "Win" => mask |= Mods::SUPER,
                "Mod5" => mask |= Mods::MOD5,
                "Control" | "Ctrl" => mask |= Mods::CONTROL,
                "Shift" => mask |= Mods::SHIFT,
                "Lock" | "CapsLock" => mask |= Mods::CAPS,
                _ => {
                    eprintln!("Unknown modifier: {}", modifier);
                }
            };
        }
        mask
    }

    fn convert_argument(&self, arg: &ArgumentConfig) -> jwm::WMArgEnum {
        match arg {
            ArgumentConfig::Int(i) => jwm::WMArgEnum::Int(*i),
            ArgumentConfig::UInt(u) => jwm::WMArgEnum::UInt(*u),
            ArgumentConfig::Float(f) => jwm::WMArgEnum::Float(*f),
            ArgumentConfig::StringVec(v) => jwm::WMArgEnum::StringVec(v.clone()),
            // A string argument is a layout name when one goes by it, and a
            // one-element command line otherwise.
            ArgumentConfig::String(s) => match LayoutEnum::from_name(s) {
                Some(layout) => jwm::WMArgEnum::Layout(Rc::new(layout.clone())),
                None => jwm::WMArgEnum::StringVec(vec![s.clone()]),
            },
        }
    }

    /// Required argument shapes for actions that otherwise silently do nothing.
    fn binding_argument_type_is_valid(function: &str, argument: &ArgumentConfig) -> bool {
        match function {
            "incnmaster" | "focusstack" => matches!(argument, ArgumentConfig::Int(_)),
            "focus_direction"
            | "swap_direction"
            | "focus_monitor_direction"
            | "send_monitor_direction" => matches!(argument, ArgumentConfig::String(name)
                if crate::core::directional_focus::Direction::parse(name).is_some()),
            "setmfact" | "resize_horizontal" | "resize_vertical" => {
                matches!(argument, ArgumentConfig::Float(_))
            }
            "view" | "tag" | "toggleview" | "toggletag" => {
                matches!(argument, ArgumentConfig::Int(_) | ArgumentConfig::UInt(_))
            }
            "focusmon_tag" | "tagmon_to_tag" => matches!(argument, ArgumentConfig::Int(1..=31)),
            "setcfact" => matches!(argument, ArgumentConfig::Int(_) | ArgumentConfig::Float(_)),
            _ => true,
        }
    }

    /// What `binding_argument_type_is_valid` expects, for its diagnostic:
    /// the argument kind and an example value.
    pub(crate) fn binding_argument_expectation(function: &str) -> (&'static str, &'static str) {
        match function {
            "focus_direction"
            | "swap_direction"
            | "focus_monitor_direction"
            | "send_monitor_direction" => {
                ("direction string (left, right, up or down)", "\"right\"")
            }
            "setmfact" | "resize_horizontal" | "resize_vertical" => ("floating-point", "0.05"),
            "view" | "tag" | "toggleview" | "toggletag" => ("tag-mask integer", "1"),
            "focusmon_tag" | "tagmon_to_tag" => ("tag number from 1 to 31", "3"),
            "setcfact" => ("numeric", "0.25"),
            _ => ("signed integer", "1"),
        }
    }

    fn convert_binding_argument(
        &self,
        function_name: &str,
        argument: &ArgumentConfig,
    ) -> Option<jwm::WMArgEnum> {
        if !Self::binding_argument_type_is_valid(function_name, argument) {
            return None;
        }
        let argument = if function_name == "spawn" {
            let command = match argument {
                ArgumentConfig::String(command) => {
                    crate::command_line::split_command_line(command).ok()?
                }
                ArgumentConfig::StringVec(command) => command.clone(),
                _ => return None,
            };
            if !crate::command_line::valid_command_argv(&command) {
                return None;
            }
            jwm::WMArgEnum::StringVec(command)
        } else {
            match (function_name, argument) {
                // TOML integers decode as `Int` first, and every real tag mask
                // fits in an i32 (at most 31 tags), so `argument = 512` would
                // otherwise reach the mask handlers as a value they ignore. The
                // bit pattern is the mask: -1 selects every tag, like dwm's ~0.
                ("view" | "tag" | "toggleview" | "toggletag", ArgumentConfig::Int(mask)) => {
                    jwm::WMArgEnum::UInt(mask.cast_unsigned())
                }
                // `setcfact argument = 0` means the same as `0.0`.
                ("setcfact", ArgumentConfig::Int(delta)) => jwm::WMArgEnum::Float(*delta as f32),
                _ => self.convert_argument(argument),
            }
        };

        Some(migrate_legacy_terminal_argument(function_name, argument))
    }

    /// Whether a configured WM action owns a client button before the platform
    /// forwards its physical press. Use the same masks and converted functions
    /// as WM dispatch, including explicit replacement of the default bindings.
    pub fn claims_client_button(&self, detail: u8, raw_mods: u16) -> bool {
        let mask = Mods::SHIFT
            | Mods::CONTROL
            | Mods::ALT
            | Mods::SUPER
            | Mods::MOD2
            | Mods::MOD3
            | Mods::MOD5;
        let mods = Mods::from_bits_truncate(raw_mods) & mask;
        // This also runs on high-resolution wheel packets. Skip unrelated
        // buttons before resolving actions and cloning their arguments.
        let matches = |binding: &ButtonConfig| {
            binding.button == detail
                && self.convert_button_config(binding).is_some_and(|b| {
                    b.click_type == WMClickType::ClickClientWin
                        && b.mask & mask == mods
                        && b.func.is_some()
                })
        };
        let buttons = &self.inner.mouse_bindings.buttons;
        if buttons.is_empty() {
            Self::get_default_button_configs().iter().any(matches)
        } else {
            buttons.iter().any(matches)
        }
    }

    pub fn get_buttons(&self) -> Vec<WMButton> {
        let button_configs = if self.inner.mouse_bindings.buttons.is_empty() {
            Self::get_default_button_configs()
        } else {
            self.inner.mouse_bindings.buttons.clone()
        };

        button_configs
            .iter()
            .filter_map(|btn| self.convert_button_config(btn))
            .collect()
    }

    fn convert_key_config(&self, key_config: &KeyConfig) -> Option<WMKey> {
        let modifiers = self.parse_modifiers(&key_config.modifier);
        let keysym = self.parse_keysym(&key_config.key)?;
        let function = self.parse_function(&key_config.function)?;
        let arg = self.convert_binding_argument(&key_config.function, &key_config.argument)?;

        Some(
            WMKey::new(modifiers, keysym, Some(function), arg)
                .with_repeatable(key_function_is_repeatable(&key_config.function)),
        )
    }

    fn generate_tag_keys(&self, tag: usize) -> Vec<WMKey> {
        let key = match tag {
            0 => k::KEY_1,
            1 => k::KEY_2,
            2 => k::KEY_3,
            3 => k::KEY_4,
            4 => k::KEY_5,
            5 => k::KEY_6,
            6 => k::KEY_7,
            7 => k::KEY_8,
            8 => k::KEY_9,
            _ => return vec![],
        };

        let modkey = self.parse_modifiers(std::slice::from_ref(&self.inner.keybindings.modkey));
        vec![
            WMKey::new(modkey, key, Some(Jwm::view), jwm::WMArgEnum::UInt(1 << tag)),
            WMKey::new(
                modkey | Mods::CONTROL,
                key,
                Some(Jwm::toggleview),
                jwm::WMArgEnum::UInt(1 << tag),
            ),
            WMKey::new(
                modkey | Mods::SHIFT,
                key,
                Some(Jwm::tag),
                jwm::WMArgEnum::UInt(1 << tag),
            ),
            WMKey::new(
                modkey | Mods::CONTROL | Mods::SHIFT,
                key,
                Some(Jwm::toggletag),
                jwm::WMArgEnum::UInt(1 << tag),
            ),
        ]
    }

    pub fn save_to_file<P: AsRef<Path>>(&self, path: P) -> Result<(), ConfigError> {
        self.save_to_file_with_outcome(path).map(|_| ())
    }

    fn save_to_file_with_outcome<P: AsRef<Path>>(
        &self,
        path: P,
    ) -> Result<ConfigWriteOutcome, ConfigError> {
        let toml_string =
            toml::to_string_pretty(&self.inner).map_err(|e| ConfigError::Serialize(e))?;
        let toml_string = Self::add_option_comments(&toml_string);
        Ok(atomic_write_with_outcome(
            path.as_ref(),
            toml_string.as_bytes(),
        )?)
    }

    /// The comment header above the block JWM owns, so a reader can see which
    /// lines are written by the window manager rather than by hand. Written
    /// verbatim and recognized verbatim, so a save replaces its own header
    /// instead of stacking a new copy on every write.
    const LAYOUT_TAGS_HEADER: [&'static str; 4] = [
        "# --- per-tag layout, saved by jwm ---",
        "# Rewritten when a tag's layout changes; set layout.persist_tags",
        "# to false to keep this block under your own hand.",
        "# `connector` keys the output; `monitor` is the fallback index (-1 = any).",
    ];

    /// Write `entries` into the config file's `[[layout.tags]]` block, leaving
    /// every other byte of the file exactly as it was.
    ///
    /// A full `save_to_file` would be the obvious way to do this and is the
    /// wrong one: serializing the whole config back out normalizes the
    /// formatting and drops every comment the user wrote. The block JWM owns
    /// is small and always at the end, so it is cut out and re-appended as
    /// text instead — the rest of the file is never re-serialized.
    ///
    /// Returns the modification time captured from JWM's own file descriptor
    /// before publication, so a later replacement is not acknowledged as ours.
    /// This does not prevent pre-publication lost updates or equal-mtime edits.
    pub fn persist_layout_tags(
        &self,
        entries: &[LayoutTagConfig],
    ) -> Result<std::time::SystemTime, ConfigError> {
        self.persist_layout_tags_to(Self::resolve_load_path(), entries)
    }

    /// Write `theme` into the live config file's `appearance.ui_theme` key,
    /// leaving every other byte of the file exactly as it was.
    ///
    /// Same rationale as [`Self::persist_layout_tags`]: a full
    /// [`Self::save_to_file`] would re-serialize the document and drop the
    /// user's comments. Unknown theme names are rejected without touching
    /// the file. When no config file exists yet, the whole config is written
    /// once (as on first start) with the theme applied.
    ///
    /// Returns the modification time captured from JWM's own file descriptor
    /// before publication, so a later replacement is not acknowledged as ours.
    /// This does not prevent pre-publication lost updates or equal-mtime edits.
    pub fn persist_ui_theme(&self, theme: &str) -> Result<std::time::SystemTime, ConfigError> {
        self.persist_ui_theme_to(Self::resolve_load_path(), theme)
    }

    /// Save only the celestial picker settings involved in one action. Scene
    /// map edits merge changed connectors into the fresh disk snapshot, so an
    /// unrelated output edited between refresh and save is not overwritten.
    pub(crate) fn persist_wallpaper_changes(
        &self,
        changes: &[(String, serde_json::Value)],
        previous_outputs: &std::collections::BTreeMap<String, AstronomyOutputConfig>,
    ) -> Result<std::time::SystemTime, ConfigError> {
        self.persist_wallpaper_changes_to(Self::resolve_load_path(), changes, previous_outputs)
    }

    fn persist_wallpaper_changes_to<P: AsRef<Path>>(
        &self,
        path: P,
        changes: &[(String, serde_json::Value)],
        previous_outputs: &std::collections::BTreeMap<String, AstronomyOutputConfig>,
    ) -> Result<std::time::SystemTime, ConfigError> {
        let invalid = |message: String| {
            ConfigError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                message,
            ))
        };
        let mut verified = self.clone();
        verified.set_values(changes).map_err(invalid)?;
        let path = path.as_ref();
        let existing = match read_config_text(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(verified.save_to_file_with_outcome(path)?.revision?);
            }
            Err(error) => return Err(error.into()),
        };
        let mut owned = std::collections::BTreeMap::new();
        for (key, value) in changes {
            let field = key
                .strip_prefix("behavior.")
                .filter(|field| astronomy::PERSISTED_KEYS.contains(field))
                .ok_or_else(|| invalid(format!("the celestial picker cannot save {key}")))?;
            owned.insert(field.to_owned(), value.clone());
        }
        if owned.contains_key("wallpaper_astronomy_outputs") {
            let parsed: toml::Table = toml::from_str(&existing)?;
            let mut disk_outputs: std::collections::BTreeMap<String, AstronomyOutputConfig> =
                parsed
                    .get("behavior")
                    .and_then(|behavior| behavior.get("wallpaper_astronomy_outputs"))
                    .cloned()
                    .map(toml::Value::try_into)
                    .transpose()?
                    .unwrap_or_default();
            let next_outputs = &verified.behavior().wallpaper_astronomy_outputs;
            for (connector, output) in next_outputs {
                if previous_outputs.get(connector) != Some(output) {
                    disk_outputs.insert(connector.clone(), output.clone());
                }
            }
            for connector in previous_outputs.keys() {
                if !next_outputs.contains_key(connector) {
                    disk_outputs.remove(connector);
                }
            }
            if let Some(error) = astronomy::outputs_error(&disk_outputs) {
                return Err(invalid(format!(
                    "cannot merge celestial output assignments: {error}"
                )));
            }
            owned.insert(
                "wallpaper_astronomy_outputs".into(),
                serde_json::json!(disk_outputs),
            );
        }
        let text = astronomy::edit_values(&existing, &owned).map_err(|error| {
            invalid(format!("celestial settings could not be saved without changing other settings ({error}); {} was left unchanged", path.display()))
        })?;
        Ok(atomic_write_with_outcome(path, text.as_bytes())?.revision?)
    }

    /// [`Self::persist_ui_theme`] against an explicit path.
    pub fn persist_ui_theme_to<P: AsRef<Path>>(
        &self,
        path: P,
        theme: &str,
    ) -> Result<std::time::SystemTime, ConfigError> {
        let Some(normalized) = normalize_ui_theme(theme) else {
            return Err(ConfigError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "appearance.ui_theme={theme} is not one of: {}",
                    KNOWN_UI_THEMES.join(", ")
                ),
            )));
        };
        let path = path.as_ref();
        let existing = match read_config_text(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut whole = self.clone();
                whole.inner.appearance.ui_theme = normalized.to_string();
                return Ok(whole.save_to_file_with_outcome(path)?.revision?);
            }
            Err(error) => return Err(error.into()),
        };

        let text = Self::surgical_set_ui_theme(&existing, normalized);
        Self::verify_surgical_ui_theme_edit(path, &existing, &text, normalized)?;
        Ok(atomic_write_with_outcome(path, text.as_bytes())?.revision?)
    }

    /// Refuse a surgical theme edit that would break a file TOML accepts
    /// today, or that would not actually set the theme.
    ///
    /// The edit works on lines, so a shape it does not model (an inline
    /// `appearance = { ... }` table, dotted `appearance.*` keys at the top
    /// level) makes it add a second `appearance` table, which TOML rejects.
    /// Written out, that file would be marked as JWM's own write and go
    /// unnoticed until the next reload, restart or login failed to load it,
    /// so the file is left alone and the caller told instead. A file that is
    /// already invalid TOML is not made any worse and is written as before.
    fn verify_surgical_ui_theme_edit(
        path: &Path,
        existing: &str,
        edited: &str,
        theme: &str,
    ) -> Result<(), ConfigError> {
        let Ok(before) = toml::from_str::<toml::Table>(existing) else {
            return Ok(());
        };
        let problem = match toml::from_str::<toml::Table>(edited) {
            Err(error) => error.message().to_owned(),
            Ok(table) => {
                let written = table
                    .get("appearance")
                    .and_then(|appearance| appearance.get("ui_theme"))
                    .and_then(toml::Value::as_str);
                if written != Some(theme) {
                    "the key would not land under [appearance]".to_owned()
                } else if Self::without_owned_config_key(before, "appearance", "ui_theme")
                    != Self::without_owned_config_key(table, "appearance", "ui_theme")
                {
                    "the edit would change another configuration value".to_owned()
                } else {
                    return Ok(());
                }
            }
        };
        Err(ConfigError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "appearance.ui_theme cannot be edited into {} without breaking it \
                 ({problem}); the file was left unchanged, set the key by hand",
                path.display()
            ),
        )))
    }

    /// Replace or insert `ui_theme = "..."` under `[appearance]` in raw TOML
    /// text. Comments, ordering, and every other key stay put.
    fn surgical_set_ui_theme(existing: &str, theme: &str) -> String {
        let assignment = format!("ui_theme = {}", toml_string_literal(theme));
        let mut out = String::with_capacity(existing.len() + assignment.len() + 32);
        let mut in_appearance = false;
        let mut appearance_seen = false;
        let mut key_done = false;
        // Blank lines at the end of `[appearance]` are held so a missing key
        // lands with the other keys, not after the section's trailing spacer.
        let mut held_blanks = String::new();

        for line in existing.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') {
                if in_appearance && !key_done {
                    out.push_str(&assignment);
                    out.push('\n');
                    key_done = true;
                }
                out.push_str(&held_blanks);
                held_blanks.clear();
                in_appearance = is_toml_table_header(trimmed, false, &["appearance"]);
                if in_appearance {
                    appearance_seen = true;
                }
                out.push_str(line);
                out.push('\n');
                continue;
            }

            if in_appearance && !key_done {
                if trimmed.is_empty() {
                    held_blanks.push_str(line);
                    held_blanks.push('\n');
                    continue;
                }
                if Self::line_assigns_ui_theme(trimmed) {
                    out.push_str(&held_blanks);
                    held_blanks.clear();
                    let indent_len = line.len() - line.trim_start().len();
                    out.push_str(&line[..indent_len]);
                    out.push_str(&assignment);
                    out.push('\n');
                    key_done = true;
                    continue;
                }
                out.push_str(&held_blanks);
                held_blanks.clear();
            }

            out.push_str(line);
            out.push('\n');
        }

        if in_appearance && !key_done {
            out.push_str(&assignment);
            out.push('\n');
        }
        out.push_str(&held_blanks);

        if !appearance_seen {
            if !out.is_empty() && !out.ends_with("\n\n") {
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push('\n');
            }
            out.push_str("[appearance]\n");
            out.push_str(&assignment);
            out.push('\n');
        }

        // `str::lines` drops a final newline; keep files newline-terminated.
        if out.is_empty() {
            return out;
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out
    }

    /// True when `trimmed` is an assignment to `ui_theme` (not a comment).
    fn line_assigns_ui_theme(trimmed: &str) -> bool {
        let Some(after_key) = trimmed.strip_prefix("ui_theme") else {
            return false;
        };
        after_key.trim_start().starts_with('=')
    }

    /// [`Self::persist_layout_tags`] against an explicit path.
    pub fn persist_layout_tags_to<P: AsRef<Path>>(
        &self,
        path: P,
        entries: &[LayoutTagConfig],
    ) -> Result<std::time::SystemTime, ConfigError> {
        let path = path.as_ref();
        let existing = match read_config_text(path) {
            Ok(text) => text,
            // No file to preserve: fall back to writing the whole config,
            // which is also what the first start does.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut whole = self.clone();
                whole.set_layout_tags(entries.to_vec());
                return Ok(whole.save_to_file_with_outcome(path)?.revision?);
            }
            Err(error) => return Err(error.into()),
        };

        let mut text = Self::strip_layout_tag_blocks(&existing);
        let block = Self::render_layout_tag_blocks(entries);
        if !block.is_empty() {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push('\n');
            text.push_str(&block);
        }
        Self::verify_surgical_layout_tags_edit(path, &existing, &text)?;
        Ok(atomic_write_with_outcome(path, text.as_bytes())?.revision?)
    }

    /// Refuse a per-tag layout edit that would break a file TOML accepts
    /// today.
    ///
    /// The edit cuts and appends `[[layout.tags]]` tables as text, so a
    /// shape it does not model breaks the document: an inline
    /// `tags = [{ ... }]` array under `[layout]` plus an appended
    /// `[[layout.tags]]` table defines the same key twice. Written out, that
    /// file would be marked as JWM's own write and go unnoticed until the
    /// next reload, restart or login failed to load it, so the file is left
    /// alone and the caller told instead (`InvalidData`, which layout
    /// persistence treats as "do not retry until the layout changes again").
    /// A file that is already invalid TOML is not made any worse and is
    /// written as before.
    fn verify_surgical_layout_tags_edit(
        path: &Path,
        existing: &str,
        edited: &str,
    ) -> Result<(), ConfigError> {
        let Ok(before) = toml::from_str::<toml::Table>(existing) else {
            return Ok(());
        };
        let problem = match toml::from_str::<toml::Table>(edited) {
            Err(error) => error.message().to_owned(),
            Ok(after) => {
                if Self::without_owned_config_key(before, "layout", "tags")
                    == Self::without_owned_config_key(after, "layout", "tags")
                {
                    return Ok(());
                }
                "the edit would change another configuration value".to_owned()
            }
        };
        Err(ConfigError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "per-tag layouts cannot be saved into {} without breaking it ({}); \
                 the file was left unchanged, move [layout] tags into \
                 [[layout.tags]] tables to let JWM save them",
                path.display(),
                problem
            ),
        )))
    }

    /// Compare parsed values outside the one key a surgical edit owns.
    /// An absent section and an empty section are equivalent here: inserting
    /// the owned key may legitimately create its containing table.
    fn without_owned_config_key(mut table: toml::Table, section: &str, key: &str) -> toml::Table {
        if let Some(toml::Value::Table(values)) = table.get_mut(section) {
            values.remove(key);
            if values.is_empty() {
                table.remove(section);
            }
        }
        table
    }

    /// Remove every `[[layout.tags]]` table from a config file's text, along
    /// with the comment header JWM writes above them.
    ///
    /// A table runs until the next table header, which is the only structure
    /// TOML gives us to cut on; comments a user parked *inside* the block are
    /// part of it and go too. Everything outside is untouched, which is the
    /// whole reason this path exists.
    fn strip_layout_tag_blocks(text: &str) -> String {
        let mut kept: Vec<&str> = Vec::with_capacity(text.lines().count());
        let mut in_block = false;
        for line in text.lines() {
            let trimmed = line.trim();
            if Self::LAYOUT_TAGS_HEADER.contains(&trimmed) {
                continue;
            }
            if is_toml_table_header(trimmed, true, &["layout", "tags"]) {
                in_block = true;
                continue;
            }
            if in_block {
                if trimmed.starts_with('[') {
                    in_block = false;
                } else {
                    continue;
                }
            }
            kept.push(line);
        }
        // A block at the end of the file leaves the blank line that separated
        // it behind; the new block brings its own.
        while kept.last().is_some_and(|last| last.trim().is_empty()) {
            kept.pop();
        }
        let mut out = kept.join("\n");
        if !out.is_empty() {
            out.push('\n');
        }
        out
    }

    /// Render `entries` as TOML tables.
    ///
    /// Hand-written rather than serialized because the file is edited as text:
    /// `toml` would happily produce the same tables, but only as part of a
    /// document, and the point of this path is to leave the document alone.
    /// Every value here is a number or an identifier-shaped layout name, so
    /// the only quoting needed is on the two string fields.
    fn render_layout_tag_blocks(entries: &[LayoutTagConfig]) -> String {
        if entries.is_empty() {
            return String::new();
        }
        let mut out = String::with_capacity(entries.len() * 128);
        for line in Self::LAYOUT_TAGS_HEADER {
            out.push_str(line);
            out.push('\n');
        }
        for entry in entries {
            out.push_str("[[layout.tags]]\n");
            out.push_str(&format!("tag = {}\n", entry.tag));
            out.push_str(&format!("monitor = {}\n", entry.monitor));
            if let Some(connector) = entry.connector.as_deref().filter(|value| !value.is_empty()) {
                out.push_str(&format!("connector = {}\n", toml_string_literal(connector)));
            }
            if !entry.layout.is_empty() {
                out.push_str(&format!(
                    "layout = {}\n",
                    toml_string_literal(&entry.layout)
                ));
            }
            if !entry.alt.is_empty() {
                out.push_str(&format!("alt = {}\n", toml_string_literal(&entry.alt)));
            }
            if let Some(n_master) = entry.n_master {
                out.push_str(&format!("n_master = {n_master}\n"));
            }
            // TOML floats need a decimal point; `{:?}` on f32 keeps one and
            // round-trips the value exactly. A NaN would print as `nan` and
            // make the file unloadable, so it is simply not written.
            if let Some(m_fact) = entry.m_fact.filter(|value| value.is_finite()) {
                out.push_str(&format!("m_fact = {m_fact:?}\n"));
            }
            if let Some(gap) = entry.gap {
                out.push_str(&format!("gap = {gap}\n"));
            }
            if let Some(show_bar) = entry.show_bar {
                out.push_str(&format!("show_bar = {show_bar}\n"));
            }
        }
        out
    }

    /// Annotate generated TOML without changing settings. Exact keys and table
    /// scopes keep examples from leaking into unrelated or array tables.
    fn option_comment(section: &str, key: &str) -> Option<&'static str> {
        match (section, key) {
            ("behavior", "wallpaper") => Some(concat!(
                "# Static fallback image. Generated default: jwm/wallpaper.jpg in your config directory.\n",
                "# Set to \"\" for black when no static override/daily rotation applies.\n",
                "# Example: wallpaper = \"/home/alice/Pictures/Wallpapers/forest.jpg\"\n",
            )),
            ("behavior", "wallpaper_heic_day_minutes") => Some(concat!(
                "# Real minutes per dynamic HEIC day (1..525600). Default 1440 follows local time.\n",
                "# Set to 60 for a full day every hour (24x speed).\n",
            )),
            ("behavior", "wallpaper_effect") => Some(concat!(
                "# Live effect: \"off\" (default), \"astronomy\", or \"solar-system\" (X11 or native Wayland).\n",
                "# Astronomy draws above the static fallback; failures/disable restore it.\n",
                "# Example: wallpaper_effect = \"astronomy\"\n",
            )),
            ("behavior", "wallpaper_earth_texture") => Some(concat!(
                "# Astronomy Earth map: default \"\" uses the installed bundled NASA texture.\n",
                "# Custom maps must be decodable 2:1 equirectangular images.\n",
                "# Example: wallpaper_earth_texture = \"/home/alice/Pictures/earth.jpg\"\n",
            )),
            ("behavior", "wallpaper_moon_texture") => Some(concat!(
                "# Moon gallery scenes: default \"\" uses the bundled NASA Moon texture.\n",
                "# Example: wallpaper_moon_texture = \"/home/alice/Pictures/moon.jpg\"\n",
            )),
            ("behavior", "wallpaper_solar_spin_speed") => Some(concat!(
                "# Solar-system self-spin multiplier: finite number in 0..10000.\n",
                "# Examples: 0 = paused spin; 1 = real time; 718.035 = default (Earth turns in 120s).\n",
                "# Scales sidereal spin only; orbital playback and Earth/Moon settings are independent.\n",
                "# See docs/solar-system-wallpaper.md for the solar-system wallpaper settings.\n",
            )),
            ("behavior", "wallpaper_sky_rotation_minutes") => Some(concat!(
                "# Decorative galaxy travel: integer minutes per turn, 0..525600.\n",
                "# Default 1440 = slow 24-hour panorama; 0 restores the stationary backdrop.\n",
                "# UTC anchored, independent of Earth/Moon rotation and display timezone.\n",
            )),
            ("behavior", "wallpaper_earth_view") => Some(concat!(
                "# Earth camera: \"fixed\" (default) anchors the map while real UTC sunlight changes.\n",
                "# \"rotating\" tours around wallpaper_earth_rotation_axis at the configured period.\n",
                "# Latitude, longitude and roll set initial framing, independent of timezone.\n",
            )),
            ("behavior", "wallpaper_earth_latitude") => Some(concat!(
                "# Earth camera: finite latitude in -90..90 degrees; north is positive.\n",
                "# Default 23.13 with longitude 113.28 frames Guangzhou city, not your GPS.\n",
            )),
            ("behavior", "wallpaper_earth_longitude") => Some(concat!(
                "# Earth camera: finite longitude in -180..180 degrees; east is positive.\n",
                "# Fixed center or rotating starting meridian.\n",
                "# Default 113.28; no device location lookup or permission is used.\n",
            )),
            ("behavior", "wallpaper_earth_roll") => Some(concat!(
                "# Initial Earth camera roll: finite degrees in -180..180; default 0.\n",
                "# Sets image orientation around the viewing direction without changing the center.\n",
                "# Positive turns clockwise on screen; negative turns counterclockwise.\n",
            )),
            ("behavior", "wallpaper_earth_rotation_axis") => Some(concat!(
                "# Earth tour axis [x, y, z]: three finite numbers in -1..1, not all zero.\n",
                "# Body axes: +X = 90 degrees east, +Y = north, +Z = zero longitude.\n",
                "# Normalized automatically; [0, 1, 0] (default), [1, 0, 0] or [1, 1, 0].\n",
                "# Negate all components to reverse. Only active with Earth view = \"rotating\".\n",
            )),
            ("behavior", "wallpaper_earth_rotation_minutes") => Some(concat!(
                "# Active only with wallpaper_earth_view = \"rotating\": integer minutes per Earth turn, 1..525600.\n",
                "# Default 1440 = 24 hours; example: wallpaper_earth_rotation_minutes = 20\n",
            )),
            ("behavior", "wallpaper_moon_view") => Some(concat!(
                "# Moon gallery view: \"rotating\" (default) tours the Moon texture around its axis.\n",
                "# \"fixed\" freezes the texture framing; both modes keep the current real lunar phase.\n",
            )),
            ("behavior", "wallpaper_moon_latitude") => Some(concat!(
                "# Moon texture latitude: finite degrees in -90..90; north is positive.\n",
                "# Default about 10.31324 preserves the original 0.18-radian tilt.\n",
            )),
            ("behavior", "wallpaper_moon_longitude") => Some(concat!(
                "# Moon texture longitude: finite degrees in -180..180; east is positive.\n",
                "# Default 0; fixed center or rotating initial longitude.\n",
            )),
            ("behavior", "wallpaper_moon_roll") => Some(concat!(
                "# Initial Moon texture roll: finite degrees in -180..180; default 0.\n",
                "# Positive turns clockwise on screen; negative turns counterclockwise.\n",
                "# Artistic texture framing; the current phase remains in its stable presentation.\n",
            )),
            ("behavior", "wallpaper_moon_rotation_axis") => Some(concat!(
                "# Moon texture axis [x, y, z]: three finite numbers in -1..1, not all zero.\n",
                "# Same body coordinates as Earth; normalized automatically, default [0, 1, 0].\n",
                "# Negate all components to reverse. Only active with Moon view = \"rotating\".\n",
            )),
            ("behavior", "wallpaper_moon_rotation_minutes") => Some(concat!(
                "# Moon view = \"rotating\" only: integer minutes per Moon texture turn, 1..525600.\n",
                "# Default 39343 is about 27.3 days; example: wallpaper_moon_rotation_minutes = 30\n",
                "# Decorative speed never accelerates the physical lunar phase.\n",
            )),
            ("behavior", "wallpaper_astronomy_timezone") => Some(concat!(
                "# Legacy astronomy presentation: \"system\" (default) follows local timezone/DST;\n",
                "# \"configured\" uses wallpaper_timezone_offset_hours. No OS timezone changes.\n",
                "# Neither setting changes Earth framing or physical sunlight.\n",
                "# Example for UTC+8: wallpaper_astronomy_timezone = \"configured\"\n",
            )),
            ("behavior", "wallpaper_timezone_offset_hours") => Some(concat!(
                "# Integer UTC offset, -12..14; default 8 (UTC+8), e.g. 0 for UTC.\n",
                "# Retained for astronomy presentation compatibility, with \"configured\"\n",
                "# or if system timezone lookup fails. Does not change Earth framing or sunlight.\n",
            )),
            ("behavior", "wallpaper_astronomy_layout") => Some(concat!(
                "# Celestial placement: \"span\" (default) spans one scene across all screens.\n",
                "# \"mirror\" repeats a shared interactive scene; \"independent\" uses connector scene/group assignments.\n",
                "# Legacy \"per-output\" keeps Earth per screen; \"earth-moon\" keeps the original alternating bodies.\n",
                "# Configure these from the native Wallpaper picker, including joining selected screens into groups.\n",
            )),
            ("behavior", "wallpaper_astronomy_scene") => Some(concat!(
                "# Global celestial scene: earth (default), moon, sun, mercury, venus, mars, jupiter, saturn,\n",
                "# uranus, neptune, solar-system, or galaxy. Requires a live wallpaper effect.\n",
                "# Independent outputs without an assignment inherit this scene.\n",
            )),
            ("behavior", "wallpaper_galaxy_guide") => Some(concat!(
                "# Milky Way guide. \"atlas\" shows names, figures and locators (default).\n",
                "# \"lines\" omits names. \"off\" hides all guide graphics. Search still works.\n",
            )),
            ("behavior", "wallpaper_astronomy_presentation") => Some(concat!(
                "# \"scientific\" (default) or \"illustrative\" lighting/material presentation.\n",
                "# Both modes compress solar-system distances and enlarge visible bodies; the display is not to scale.\n",
                "# See docs/astronomy-science.md for material provenance and limitations.\n",
            )),
            ("behavior", "wallpaper_solar_orbit_mode") => Some(concat!(
                "# \"ephemeris\" (default) uses JPL approximate orbital positions; \"illustrative\" is a decorative tour.\n",
                "# The approximation is date-limited and is not a navigation-grade ephemeris.\n",
            )),
            ("behavior", "wallpaper_solar_time_scale") => Some(concat!(
                "# Ephemeris orbital-clock multiplier, finite 0..1000000. Default 1 = UTC + offset; 0 pauses; 86400 = 1 day/s.\n",
                "# Native date-derived clock actions also select ephemeris mode; the illustrative tour uses its own time.\n",
                "# Independent of decorative self-spin and of Earth/Moon astronomy's actual UTC illumination.\n",
            )),
            ("behavior", "wallpaper_solar_time_offset_days") => Some(concat!(
                "# Solar orbital-clock offset from current UTC, finite -19000..8500 days; default 0.\n",
                "# Runtime UTC playback clamps to 1972-01-01 through 2049-12-31 23:58; no extrapolation.\n",
                "# Native picker Now restores offset 0 and real-time speed. This never changes the OS clock.\n",
            )),
            ("behavior", "wallpaper_mode") => Some(concat!(
                "# Static image scaling only (default \"fill\"); does not resize Astronomy bodies.\n",
                "# fill: preserve aspect, crop to fill; fit: preserve aspect, show whole image with margins.\n",
                "# stretch: fill without preserving aspect; center: unscaled, centered (may crop).\n",
                "# Example: wallpaper_mode = \"fit\"\n",
            )),
            ("behavior", "wallpaper_rotation") => Some(concat!(
                "# \"off\" (default) or \"daily\": advance by local calendar date, not every 24h of uptime.\n",
                "# Automatic daily selection overrides static monitor/tag choices; Astronomy stays on top.\n",
                "# Picking a static image disables Astronomy; with a nonempty daily collection the pick replaces\n",
                "# only the global fallback, preserving monitor/tag choices. It lasts for today only\n",
                "# (session-only; reload discards the pick), then daily rotation resumes.\n",
                "# Example: wallpaper_rotation = \"daily\"\n",
            )),
            ("behavior", "wallpaper_rotation_paths") => Some(concat!(
                "# Ordered unique image paths for daily rotation; default [] leaves static choices active.\n",
                "# Example: wallpaper_rotation_paths = [\"/home/alice/Pictures/a.jpg\", \"/home/alice/Pictures/b.jpg\"]\n",
            )),
            ("behavior", "wallpaper_dir") => Some(concat!(
                "# Picker directory. Default \"\": current image's directory, then ~/Pictures/Wallpapers, then ~/Pictures.\n",
                "# Example: wallpaper_dir = \"/home/alice/Pictures/Wallpapers\"\n",
            )),
            ("behavior", "wallpaper_colors") => Some(concat!(
                "# Default true: derive accent colors from wallpaper in memory.\n",
                "# Example: wallpaper_colors = false  # reload to restore configured colors\n",
            )),
            ("behavior", "wallpaper_monitors") | ("behavior.wallpaper_monitors", "") => {
                Some(concat!(
                    "# Static overrides by zero-based monitor index; default []. Empty mode inherits wallpaper_mode.\n",
                    "# Inline example in [behavior] (instead of array tables):\n",
                    "# wallpaper_monitors = [{ monitor = 0, path = \"/home/alice/Pictures/a.jpg\", mode = \"fit\" }]\n",
                ))
            }
            ("behavior", "wallpaper_tags") | ("behavior.wallpaper_tags", "") => Some(concat!(
                "# Static overrides: zero-based tag/monitor; monitor = -1 matches any monitor. Default [].\n",
                "# Priority: matching tag+monitor > tag+any monitor > monitor > global (automatic daily selection takes precedence).\n",
                "# Inline example in [behavior] (instead of array tables):\n",
                "# wallpaper_tags = [{ tag = 0, monitor = -1, path = \"/home/alice/Pictures/work.jpg\", mode = \"\" }]\n",
            )),
            ("behavior", "wallpaper_astronomy_bodies")
            | ("behavior.wallpaper_astronomy_bodies", "") => Some(concat!(
                "# Earth-moon only. Default empty map: connectors sorted by name alternate Earth/Moon.\n",
                "# Explicit connector names keep assignments stable after hotplug/restart; replace these names.\n",
                "# Values: \"earth\" or \"moon\". Inline example in [behavior] (instead of this subtable):\n",
                "# wallpaper_astronomy_bodies = { \"DP-1\" = \"earth\", \"HDMI-1\" = \"moon\" }\n",
                "# Subtable example below its header: \"DP-1\" = \"earth\"\n",
            )),
            ("behavior", "wallpaper_astronomy_outputs")
            | ("behavior.wallpaper_astronomy_outputs", "") => Some(concat!(
                "# Independent layout: connector-stable scenes. Disconnected assignments are retained.\n",
                "# A nonempty group spans one shared canvas across its connected member outputs; group members must use one scene.\n",
                "# Inline example under [behavior] instead of this table:\n",
                "# wallpaper_astronomy_outputs = { \"DP-1\" = { scene = \"earth\", group = \"desk\" }, \"DP-2\" = { scene = \"earth\", group = \"desk\" }, \"HDMI-1\" = { scene = \"saturn\" } }\n",
            )),
            ("behavior", "transition_mode") => Some(
                "# available: slide, cube, fade, flip, zoom, stack, blinds, coverflow, helix, portal, book\n",
            ),
            ("behavior", "new_client_position") => {
                Some("# available: master, tail, after_focused\n")
            }
            ("behavior", "colorblind_mode") => {
                Some("# available: \"\" (disabled), deuteranopia, protanopia, tritanopia\n")
            }
            ("animation", "layout_easing") => Some(
                "# available: spring, linear, ease-out, ease-in, ease-in-out, bounce, elastic\n",
            ),
            ("animation", "easing") => Some(
                "# available: linear, ease-out, ease-in, ease-in-out, bounce, elastic, spring\n",
            ),
            ("animation", "speed") => Some("# available: slow, normal, fast, instant\n"),
            _ => None,
        }
    }

    /// Post-process serialized TOML. Reapplying this decoration is idempotent.
    fn add_option_comments(toml: &str) -> String {
        let mut result = String::with_capacity(toml.len() + 4096);
        let mut section = String::new();
        for line in toml.lines() {
            let trimmed = line.trim();
            let is_table = trimmed.starts_with('[');
            if is_table {
                section = trimmed.trim_matches(|c| c == '[' || c == ']').to_string();
            }
            let key = if is_table {
                ""
            } else {
                trimmed.split_once('=').map_or("", |(key, _)| key.trim())
            };
            if (is_table || !key.is_empty())
                && let Some(comment) = Self::option_comment(&section, key)
                && !result.ends_with(comment)
            {
                result.push_str(comment);
            }
            result.push_str(line);
            result.push('\n');
        }
        // A serialized string may span lines and contain table/key-looking
        // text. Keep the original whenever decoration would change its value.
        match (
            toml::from_str::<toml::Table>(toml),
            toml::from_str::<toml::Table>(&result),
        ) {
            (Ok(before), Ok(after)) if before == after => result,
            _ => toml.to_owned(),
        }
    }

    pub fn save_default(&self) -> Result<(), ConfigError> {
        let config_path = Self::get_default_config_path();
        self.save_to_file(config_path)
    }

    pub fn get_config_path_for(family: BackendFamily) -> std::path::PathBuf {
        let name = match family {
            BackendFamily::X11 => "config_x11.toml",
            BackendFamily::Wayland => "config_wayland.toml",
        };
        dirs::config_dir()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join("jwm")
            .join(name)
    }

    pub fn get_default_config_path() -> std::path::PathBuf {
        Self::get_config_path_for(get_backend_family())
    }

    pub fn resolve_load_path() -> std::path::PathBuf {
        Self::get_default_config_path()
    }

    pub fn generate_template<P: AsRef<Path>>(path: P) -> Result<(), ConfigError> {
        let default_config = Self::default();
        default_config.save_to_file(path)
    }

    /// First-launch initialization must never replace an existing configuration,
    /// including one published after the initial existence check.
    fn ensure_template(path: &Path) -> Result<bool, ConfigError> {
        match fs::symlink_metadata(path) {
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let template = Self::add_option_comments(&toml::to_string_pretty(&Self::default().inner)?);
        match atomic_write_with_sequence_and_guard(
            path,
            template.as_bytes(),
            || CONFIG_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed),
            || verify_optional_config_snapshot(path, None),
            true,
        ) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Install defaults only when fields changed since the last installed template.
    /// `None` means the existing bytes were kept; `Some` contains an optional backup.
    pub fn update_template<P: AsRef<Path>>(
        path: P,
    ) -> Result<Option<Option<std::path::PathBuf>>, ConfigError> {
        let default_config = Self::default();
        let template = Self::add_option_comments(&toml::to_string_pretty(&default_config.inner)?);
        update_config_template(path.as_ref(), &template)
    }

    pub fn backup_config<P: AsRef<Path>>(
        original_path: P,
    ) -> Result<std::path::PathBuf, ConfigError> {
        Self::backup_config_with_sequence(original_path.as_ref(), || {
            CONFIG_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed)
        })
    }

    fn backup_config_with_sequence(
        original: &Path,
        mut next_sequence: impl FnMut() -> u64,
    ) -> Result<std::path::PathBuf, ConfigError> {
        let first_backup = original.with_extension("toml.backup");

        // Keep the historical return value when there is nothing to back up.
        // Existing callers already guard this case, but changing it to an
        // error would be an unnecessary API incompatibility.
        if !original.exists() {
            return Ok(first_backup);
        }

        // Read the bounded payload before creating a recovery point. Keep
        // malformed TOML and non-UTF-8 bytes intact: template generation must
        // be able to back up a broken configuration before replacing it.
        let (contents, permissions) = read_config_bytes(original)?;

        let parent = first_backup
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let (temporary, mut backup) = create_config_temporary(|| {
            let sequence = next_sequence();
            parent.join(format!(
                ".config-backup.tmp-{}-{sequence}",
                std::process::id()
            ))
        })?;
        let result = (|| {
            backup.write_all(&contents)?;
            backup.set_permissions(permissions)?;
            backup.sync_all()?;
            drop(backup);

            // Publish only complete, synced backups. Creating a hard link
            // in the same directory atomically claims an unused name without
            // replacing another writer's recovery point. A crash before this
            // step can leave a temporary file, never a truncated .backup.
            for suffix in 0..MAX_CONFIG_WRITE_ATTEMPTS {
                let backup_path = if suffix == 0 {
                    first_backup.clone()
                } else {
                    let mut name = first_backup.as_os_str().to_os_string();
                    name.push(format!(".{suffix}"));
                    std::path::PathBuf::from(name)
                };
                match fs::hard_link(&temporary, &backup_path) {
                    Ok(()) => {
                        fs::remove_file(&temporary)?;
                        return Ok(backup_path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(error),
                }
            }
            Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "configuration backup candidates exhausted",
            ))
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        let backup_path = result?;
        // The temporary name has been released. Directory-sync failure must
        // not clean up a pathname another writer may now own.
        fs::File::open(parent)?.sync_all()?;
        Ok(backup_path)
    }

    /// Restore the exact backup bytes through the same atomic writer used for
    /// configuration saves. Existing target permissions and dotfile symlinks
    /// are preserved; unreadable, special or oversized sources leave it intact.
    pub fn restore_from_backup<P: AsRef<Path>>(
        backup_path: P,
        target_path: P,
    ) -> Result<(), ConfigError> {
        let backup = backup_path.as_ref();
        let target = target_path.as_ref();

        let (contents, _) = read_config_bytes(backup)?;
        atomic_write(target, &contents)?;
        Ok(())
    }

    pub fn validate_config_file<P: AsRef<Path>>(path: P) -> Result<ConfigDiagnostics, ConfigError> {
        let content = read_config_text(path.as_ref())?;
        let config: TomlConfig = toml::from_str(&content)?;
        Ok(Self {
            inner: config,
            legacy_edge_shell: Self::load_legacy_edge_shell(),
            gesture_policy_generation: next_gesture_policy_generation(),
        }
        .diagnostics())
    }

    pub fn merge_config(&mut self, other: TomlConfig) {
        self.inner = other;
        self.gesture_policy_generation = next_gesture_policy_generation();
    }

    /// Apply a single key/value override to the in-memory config without
    /// touching the on-disk file. Only a small set of hot-tunable scalar
    /// keys and the bounded wallpaper collection are accepted; unknown or
    /// unsupported keys return Err.
    pub fn set_value(&mut self, key: &str, value: &serde_json::Value) -> Result<(), String> {
        let as_u32 = || {
            value
                .as_u64()
                .filter(|v| *v <= u32::MAX as u64)
                .map(|v| v as u32)
                .ok_or_else(|| format!("expected u32 for '{key}'"))
        };
        let as_f32 = || {
            value
                .as_f64()
                .map(|v| v as f32)
                .ok_or_else(|| format!("expected number for '{key}'"))
        };
        let as_bool = || {
            value
                .as_bool()
                .ok_or_else(|| format!("expected bool for '{key}'"))
        };
        let as_string = || {
            value
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("expected string for '{key}'"))
        };
        let as_rgba = || {
            let items = value
                .as_array()
                .filter(|items| items.len() == 4)
                .ok_or_else(|| format!("expected [r, g, b, a] for '{key}'"))?;
            let mut rgba = [0.0f32; 4];
            for (slot, item) in rgba.iter_mut().zip(items) {
                let component = item
                    .as_f64()
                    .ok_or_else(|| format!("expected numbers in '{key}'"))?
                    as f32;
                if !(0.0..=1.0).contains(&component) {
                    return Err(format!("{key}={component} out of [0, 1]"));
                }
                *slot = component;
            }
            Ok(rgba)
        };
        let as_geometry_px = || {
            let v = as_u32()?;
            if v > i32::MAX as u32 {
                return Err(format!(
                    "{key}={v} cannot be represented by the signed geometry pipeline"
                ));
            }
            Ok(v)
        };
        match key {
            "appearance.border_px" => self.inner.appearance.border_px = as_geometry_px()?,
            "appearance.gap_px" => self.inner.appearance.gap_px = as_geometry_px()?,
            "appearance.snap" => self.inner.appearance.snap = as_geometry_px()?,
            "appearance.cursor_theme" => self.inner.appearance.cursor_theme = as_string()?,
            "appearance.cursor_size" => {
                let v = as_u32()?;
                if v > MAX_CURSOR_SIZE {
                    return Err(format!(
                        "appearance.cursor_size={v} out of [0, {MAX_CURSOR_SIZE}]"
                    ));
                }
                self.inner.appearance.cursor_size = v;
            }
            "appearance.system_ui_font" => {
                let font = as_string()?;
                if font.trim().is_empty() || font.len() > 1024 || font.chars().any(char::is_control)
                {
                    return Err("appearance.system_ui_font must contain 1..=1024 bytes without control characters".into());
                }
                self.inner.appearance.system_ui_font = font;
            }
            "appearance.ui_density" => {
                let density = as_f32()?;
                if !density.is_finite() || !(0.8..=1.25).contains(&density) {
                    return Err("appearance.ui_density must be in 0.8..=1.25".into());
                }
                self.inner.appearance.ui_density = density;
            }
            "appearance.control_center_solid" => {
                self.inner.appearance.control_center_solid = as_bool()?;
            }
            "appearance.ui_surface_opacity" => {
                let opacity = as_f32()?;
                if !opacity.is_finite() || !(0.85..=1.0).contains(&opacity) {
                    return Err("appearance.ui_surface_opacity must be in 0.85..=1.0".into());
                }
                self.inner.appearance.ui_surface_opacity = opacity;
            }
            "animation.enabled" => self.inner.animation.enabled = as_bool()?,
            "behavior.border_glow_enabled" => self.inner.behavior.border_glow_enabled = as_bool()?,
            "appearance.ui_theme" => {
                let v = as_string()?;
                let Some(normalized) = normalize_ui_theme(&v) else {
                    return Err(format!(
                        "appearance.ui_theme={v} is not one of: {}",
                        KNOWN_UI_THEMES.join(", ")
                    ));
                };
                self.inner.appearance.ui_theme = normalized.to_string();
            }
            "layout.m_fact" => {
                let v = as_f32()?;
                if !(0.05..=0.95).contains(&v) {
                    return Err(format!("layout.m_fact={v} out of [0.05, 0.95]"));
                }
                self.inner.layout.m_fact = v;
            }
            "layout.n_master" => {
                let v = as_u32()?;
                if v > MAX_N_MASTER {
                    return Err(format!("layout.n_master={v} out of [0, {MAX_N_MASTER}]"));
                }
                self.inner.layout.n_master = v;
            }
            "status_bar.name" => {
                let name = as_string()?;
                if name.trim().is_empty() || name.len() > 4096 || name.contains('\0') {
                    return Err("status_bar.name must name an executable".into());
                }
                self.inner.status_bar.name = name;
            }
            "desktop_shell" => {
                self.inner.desktop_shell = if value.is_null() {
                    None
                } else {
                    Some(
                        serde_json::from_value(value.clone())
                            .map_err(|error| format!("invalid desktop_shell: {error}"))?,
                    )
                };
            }
            key if key.starts_with("desktop_shell.") => {
                let mut config = self.desktop_shell_config();
                match key {
                    "desktop_shell.enabled" => config.enabled = as_bool()?,
                    "desktop_shell.left" | "desktop_shell.right" | "desktop_shell.bottom" => {
                        let mode = serde_json::from_value(value.clone()).map_err(|_| {
                            "shell edge mode must be always, hover, or disabled".to_string()
                        })?;
                        match key {
                            "desktop_shell.left" => config.left = mode,
                            "desktop_shell.right" => config.right = mode,
                            _ => config.bottom = mode,
                        }
                    }
                    "desktop_shell.reveal_delay_ms" => {
                        config.reveal_delay_ms = u64::from(as_u32()?)
                    }
                    "desktop_shell.hide_delay_ms" => config.hide_delay_ms = u64::from(as_u32()?),
                    "desktop_shell.trigger_pixels" => config.trigger_pixels = as_u32()?,
                    _ => return Err(format!("unknown configuration key: {key}")),
                }
                config.validate().map_err(str::to_owned)?;
                self.inner.desktop_shell = Some(config);
            }
            "status_bar.show_bar" => self.inner.status_bar.show_bar = as_bool()?,
            "status_bar.layout" => {
                self.inner.status_bar.layout = serde_json::from_value(value.clone())
                    .map_err(|_| "status_bar.layout must be single or four-edge".to_string())?;
            }
            "status_bar.position" => {
                let position = as_string()?.trim().to_ascii_lowercase();
                self.inner.status_bar.position =
                    serde_json::from_value(serde_json::json!(position)).map_err(|_| {
                        "status_bar.position must be top, bottom, left, or right".to_string()
                    })?;
            }
            "status_bar.monitors" => {
                self.inner.status_bar.monitors = serde_json::from_value(value.clone())
                    .map_err(|error| format!("invalid status_bar.monitors: {error}"))?;
            }
            "appearance.status_bar_height" => {
                let thickness = as_u32()?;
                if !(1..=512).contains(&thickness) {
                    return Err(
                        "appearance.status_bar_height must be in 1..=512 physical pixels".into(),
                    );
                }
                self.inner.appearance.status_bar_height = thickness as i32;
            }
            "appearance.status_bar_padding" => {
                let padding = as_u32()?;
                if padding > 256 {
                    return Err(
                        "appearance.status_bar_padding must be in 0..=256 physical pixels".into(),
                    );
                }
                self.inner.appearance.status_bar_padding = padding as i32;
            }
            "behavior.wayland_mixed_refresh" => {
                self.inner.behavior.wayland_mixed_refresh = as_bool()?;
            }
            "behavior.wayland_allow_async_flip" => {
                self.inner.behavior.wayland_allow_async_flip = as_bool()?;
            }
            "behavior.active_opacity" => {
                let v = as_f32()?;
                if !(0.0..=1.0).contains(&v) {
                    return Err(format!("behavior.active_opacity={v} out of [0, 1]"));
                }
                self.inner.behavior.active_opacity = v;
            }
            "behavior.inactive_opacity" => {
                let v = as_f32()?;
                if !(0.0..=1.0).contains(&v) {
                    return Err(format!("behavior.inactive_opacity={v} out of [0, 1]"));
                }
                self.inner.behavior.inactive_opacity = v;
            }
            "behavior.blur_strength" => {
                let v = as_u32()?;
                if v > 5 {
                    return Err(format!("behavior.blur_strength={v} out of [0, 5]"));
                }
                self.inner.behavior.blur_strength = v;
            }
            "behavior.new_client_position" => {
                let position = as_string()?;
                let normalized = position.trim().to_ascii_lowercase();
                if !["master", "tail", "after_focused"].contains(&normalized.as_str()) {
                    return Err(format!(
                        "behavior.new_client_position={position:?} (expected master, tail, or after_focused)"
                    ));
                }
                self.inner.behavior.new_client_position = normalized;
            }
            "behavior.drag_threshold_px" => {
                self.inner.behavior.drag_threshold_px = as_u32()?;
            }
            "behavior.client_moveresize" => {
                let policy = as_string()?;
                let normalized = policy.trim().to_ascii_lowercase();
                if !["always", "floating-only", "never"].contains(&normalized.as_str()) {
                    return Err(format!(
                        "behavior.client_moveresize={policy:?} (expected always, floating-only, or never)"
                    ));
                }
                self.inner.behavior.client_moveresize = normalized;
            }
            "behavior.wallpaper" => self.inner.behavior.wallpaper = as_string()?,
            "behavior.wallpaper_effect" => {
                let effect = as_string()?;
                if !["off", "astronomy", "solar-system"].contains(&effect.as_str()) {
                    return Err(
                        "behavior.wallpaper_effect must be off, astronomy or solar-system".into(),
                    );
                }
                self.inner.behavior.wallpaper_effect = effect;
            }
            "behavior.wallpaper_astronomy_layout" => {
                let layout = as_string()?;
                if !astronomy::ASTRONOMY_LAYOUTS.contains(&layout.as_str()) {
                    return Err(
                        "behavior.wallpaper_astronomy_layout must be span, mirror, independent, per-output, or earth-moon".into(),
                    );
                }
                self.inner.behavior.wallpaper_astronomy_layout = layout;
            }
            "behavior.wallpaper_astronomy_scene" => {
                let scene = as_string()?;
                if !astronomy::is_scene(&scene) {
                    return Err(format!("{key}: unknown celestial scene {scene:?}"));
                }
                self.inner.behavior.wallpaper_astronomy_scene = scene;
            }
            "behavior.wallpaper_astronomy_outputs" => {
                let outputs: std::collections::BTreeMap<String, AstronomyOutputConfig> =
                    serde_json::from_value(value.clone()).map_err(|error| {
                        format!("{key} must map connector names to scene/group objects: {error}")
                    })?;
                if let Some(error) = astronomy::outputs_error(&outputs) {
                    return Err(format!("{key}: {error}"));
                }
                self.inner.behavior.wallpaper_astronomy_outputs = outputs;
            }
            "behavior.wallpaper_galaxy_guide" => {
                let mode = as_string()?;
                if !astronomy::GALAXY_GUIDES.contains(&mode.as_str()) {
                    return Err(format!("{key} must be atlas, lines or off"));
                }
                self.inner.behavior.wallpaper_galaxy_guide = mode;
            }
            "behavior.wallpaper_astronomy_presentation" => {
                let mode = as_string()?;
                if !["scientific", "illustrative"].contains(&mode.as_str()) {
                    return Err(format!("{key} must be scientific or illustrative"));
                }
                self.inner.behavior.wallpaper_astronomy_presentation = mode;
            }
            "behavior.wallpaper_solar_orbit_mode" => {
                let mode = as_string()?;
                if !["ephemeris", "illustrative"].contains(&mode.as_str()) {
                    return Err(format!("{key} must be ephemeris or illustrative"));
                }
                self.inner.behavior.wallpaper_solar_orbit_mode = mode;
            }
            "behavior.wallpaper_solar_time_scale" | "behavior.wallpaper_solar_time_offset_days" => {
                let number = value
                    .as_f64()
                    .ok_or_else(|| format!("{key} must be a finite number"))?;
                let (minimum, maximum) = if key == "behavior.wallpaper_solar_time_scale" {
                    (0.0, 1_000_000.0)
                } else {
                    (-19000.0, 8500.0)
                };
                if !number.is_finite() || !(minimum..=maximum).contains(&number) {
                    return Err(format!("{key} must be finite in {minimum}..={maximum}"));
                }
                if key == "behavior.wallpaper_solar_time_scale" {
                    self.inner.behavior.wallpaper_solar_time_scale = number;
                } else {
                    self.inner.behavior.wallpaper_solar_time_offset_days = number;
                }
            }
            "behavior.wallpaper_astronomy_timezone" => {
                let timezone = as_string()?;
                if !["system", "configured"].contains(&timezone.as_str()) {
                    return Err(
                        "behavior.wallpaper_astronomy_timezone must be system or configured".into(),
                    );
                }
                self.inner.behavior.wallpaper_astronomy_timezone = timezone;
            }
            "behavior.wallpaper_timezone_offset_hours" => {
                let hours = value
                    .as_i64()
                    .filter(|hours| (-12..=14).contains(hours))
                    .ok_or_else(|| {
                        "behavior.wallpaper_timezone_offset_hours must be an integer in -12..14"
                            .to_string()
                    })?;
                self.inner.behavior.wallpaper_timezone_offset_hours = hours as i32;
            }
            "behavior.wallpaper_astronomy_bodies" => {
                let bodies: std::collections::BTreeMap<String, String> =
                    serde_json::from_value(value.clone())
                        .map_err(|_| format!("{key} must be a connector-to-body object"))?;
                if let Some(error) = validation::wallpaper_astronomy_bodies_error(&bodies) {
                    return Err(format!("{key}: {error}"));
                }
                self.inner.behavior.wallpaper_astronomy_bodies = bodies;
            }
            "behavior.wallpaper_earth_view" | "behavior.wallpaper_moon_view" => {
                let view = as_string()?;
                if !["fixed", "rotating"].contains(&view.as_str()) {
                    return Err(format!("{key} must be fixed or rotating"));
                }
                if key == "behavior.wallpaper_earth_view" {
                    self.inner.behavior.wallpaper_earth_view = view;
                } else {
                    self.inner.behavior.wallpaper_moon_view = view;
                }
            }
            "behavior.wallpaper_earth_latitude"
            | "behavior.wallpaper_earth_longitude"
            | "behavior.wallpaper_earth_roll"
            | "behavior.wallpaper_moon_latitude"
            | "behavior.wallpaper_moon_longitude"
            | "behavior.wallpaper_moon_roll" => {
                let limit = if matches!(
                    key,
                    "behavior.wallpaper_earth_latitude" | "behavior.wallpaper_moon_latitude"
                ) {
                    90.0
                } else {
                    180.0
                };
                let degrees = value
                    .as_f64()
                    .filter(|degrees| degrees.is_finite() && (-limit..=limit).contains(degrees))
                    .ok_or_else(|| {
                        format!("{key} must be a finite number in [{}, {limit}]", -limit)
                    })?;
                match key {
                    "behavior.wallpaper_earth_latitude" => {
                        self.inner.behavior.wallpaper_earth_latitude = degrees;
                    }
                    "behavior.wallpaper_earth_longitude" => {
                        self.inner.behavior.wallpaper_earth_longitude = degrees;
                    }
                    "behavior.wallpaper_earth_roll" => {
                        self.inner.behavior.wallpaper_earth_roll = degrees;
                    }
                    "behavior.wallpaper_moon_latitude" => {
                        self.inner.behavior.wallpaper_moon_latitude = degrees;
                    }
                    "behavior.wallpaper_moon_longitude" => {
                        self.inner.behavior.wallpaper_moon_longitude = degrees;
                    }
                    _ => self.inner.behavior.wallpaper_moon_roll = degrees,
                }
            }
            "behavior.wallpaper_earth_rotation_axis" | "behavior.wallpaper_moon_rotation_axis" => {
                let axis: [f64; 3] = serde_json::from_value(value.clone())
                    .map_err(|_| format!("{key} must be a three-number [x, y, z] array"))?;
                if let Some(error) = validation::wallpaper_rotation_axis_error(&axis) {
                    return Err(format!("{key}: {error}"));
                }
                if key == "behavior.wallpaper_earth_rotation_axis" {
                    self.inner.behavior.wallpaper_earth_rotation_axis = axis;
                } else {
                    self.inner.behavior.wallpaper_moon_rotation_axis = axis;
                }
            }
            "behavior.wallpaper_solar_spin_speed" => {
                let speed = value
                    .as_f64()
                    .filter(|speed| speed.is_finite() && (0.0..=10000.0).contains(speed))
                    .ok_or_else(|| format!("{key} must be a finite number in 0..=10000"))?;
                self.inner.behavior.wallpaper_solar_spin_speed = speed;
            }
            "behavior.wallpaper_sky_rotation_minutes" => {
                let minutes = as_u32()?;
                if minutes > 525600 {
                    return Err(format!("{key} must be an integer in 0..=525600"));
                }
                self.inner.behavior.wallpaper_sky_rotation_minutes = minutes;
            }
            "behavior.wallpaper_heic_day_minutes"
            | "behavior.wallpaper_earth_rotation_minutes"
            | "behavior.wallpaper_moon_rotation_minutes" => {
                let minutes = as_u32()?;
                if !(1..=525600).contains(&minutes) {
                    return Err(format!("{key} must be an integer in 1..=525600"));
                }
                if key == "behavior.wallpaper_heic_day_minutes" {
                    self.inner.behavior.wallpaper_heic_day_minutes = minutes;
                } else if key == "behavior.wallpaper_earth_rotation_minutes" {
                    self.inner.behavior.wallpaper_earth_rotation_minutes = minutes;
                } else {
                    self.inner.behavior.wallpaper_moon_rotation_minutes = minutes;
                }
            }
            "behavior.wallpaper_earth_texture" | "behavior.wallpaper_moon_texture" => {
                let path = as_string()?;
                if path.contains('\0') || path.len() > MAX_WALLPAPER_ROTATION_PATH_BYTES {
                    return Err(format!("{key} is not a valid bounded path"));
                }
                if key == "behavior.wallpaper_earth_texture" {
                    self.inner.behavior.wallpaper_earth_texture = path;
                } else {
                    self.inner.behavior.wallpaper_moon_texture = path;
                }
            }
            "behavior.wallpaper_crossfade" => self.inner.behavior.wallpaper_crossfade = as_bool()?,
            "behavior.wallpaper_crossfade_duration_ms" => {
                let duration = as_u32()?;
                if duration > 30_000 {
                    return Err(format!("{key} must be an integer in 0..=30000"));
                }
                self.inner.behavior.wallpaper_crossfade_duration_ms = u64::from(duration);
            }
            "behavior.wallpaper_mode" => {
                let mode = as_string()?;
                if !["fill", "fit", "stretch", "center"].contains(&mode.as_str()) {
                    return Err(format!(
                        "behavior.wallpaper_mode={mode:?} (expected fill, fit, stretch, or center)"
                    ));
                }
                self.inner.behavior.wallpaper_mode = mode;
            }
            "behavior.wallpaper_rotation" => {
                let rotation = as_string()?;
                if !["off", "daily"].contains(&rotation.as_str()) {
                    return Err(format!(
                        "behavior.wallpaper_rotation={rotation:?} (expected off or daily)"
                    ));
                }
                if rotation == "off" {
                    self.inner.behavior.wallpaper_daily_pick = None;
                }
                self.inner.behavior.wallpaper_rotation = rotation;
            }
            "behavior.wallpaper_rotation_paths" => {
                let values = value
                    .as_array()
                    .filter(|values| values.len() <= MAX_WALLPAPER_ROTATION_PATHS)
                    .ok_or_else(|| format!(
                        "expected string array with at most {MAX_WALLPAPER_ROTATION_PATHS} entries for '{key}'"
                    ))?;
                let paths = values.iter().enumerate().map(|(index, value)| {
                    value.as_str()
                        .filter(|path| path.len() <= MAX_WALLPAPER_ROTATION_PATH_BYTES)
                        .map(str::to_owned)
                        .ok_or_else(|| format!(
                            "expected string of at most {MAX_WALLPAPER_ROTATION_PATH_BYTES} bytes for '{key}[{index}]'"
                        ))
                }).collect::<Result<Vec<_>, _>>()?;
                if let Some((index, error)) =
                    validation::wallpaper_rotation_paths_error(&paths, false)
                {
                    return Err(format!(
                        "{key}{}: {error}",
                        index.map_or_else(String::new, |index| format!("[{index}]"))
                    ));
                }
                self.inner.behavior.wallpaper_rotation_paths = paths;
            }
            "behavior.wallpaper_dir" => self.inner.behavior.wallpaper_dir = as_string()?,
            "behavior.wallpaper_colors" => self.inner.behavior.wallpaper_colors = as_bool()?,
            "behavior.eva_companion_enabled" => {
                self.inner.behavior.eva_companion_enabled = as_bool()?
            }
            "behavior.remember_closed_placement" => {
                self.inner.behavior.remember_closed_placement = as_bool()?
            }
            "behavior.idle_dim_secs" => self.inner.behavior.idle_dim_secs = u64::from(as_u32()?),
            "behavior.idle_dim_level" => {
                let level = as_f32()?;
                if !(0.0..=1.0).contains(&level) {
                    return Err(format!("behavior.idle_dim_level={level} out of [0, 1]"));
                }
                self.inner.behavior.idle_dim_level = level;
            }
            "behavior.idle_lock_secs" => self.inner.behavior.idle_lock_secs = u64::from(as_u32()?),
            "behavior.idle_screen_off_secs" => {
                self.inner.behavior.idle_screen_off_secs = u64::from(as_u32()?)
            }
            "behavior.idle_screen_off_command" => {
                self.inner.behavior.idle_screen_off_command = as_string()?
            }
            "behavior.idle_screen_on_command" => {
                self.inner.behavior.idle_screen_on_command = as_string()?
            }
            "behavior.resource_rows" => self.inner.behavior.resource_rows = as_bool()?,
            "behavior.border_color_focused" => {
                self.inner.behavior.border_color_focused = as_rgba()?
            }
            "behavior.border_gradient_color_a" => {
                self.inner.behavior.border_gradient_color_a = as_rgba()?
            }
            "behavior.border_gradient_color_b" => {
                self.inner.behavior.border_gradient_color_b = as_rgba()?
            }
            "behavior.border_glow_color" => self.inner.behavior.border_glow_color = as_rgba()?,
            "behavior.clipboard_history" => self.inner.behavior.clipboard_history = as_bool()?,
            "behavior.blur_enabled" => self.inner.behavior.blur_enabled = as_bool()?,
            "behavior.blur_status_bar" => self.inner.behavior.blur_status_bar = as_bool()?,
            "behavior.shadow_enabled" => self.inner.behavior.shadow_enabled = as_bool()?,
            "behavior.compositor" => self.inner.behavior.compositor = as_bool()?,
            "behavior.corner_radius" => {
                let v = as_f32()?;
                if !(0.0..=64.0).contains(&v) {
                    return Err(format!("behavior.corner_radius={v} out of [0, 64]"));
                }
                self.inner.behavior.corner_radius = v;
            }
            "behavior.fading" => self.inner.behavior.fading = as_bool()?,
            "behavior.wobbly_windows" => self.inner.behavior.wobbly_windows = as_bool()?,
            "behavior.motion_trail" => self.inner.behavior.motion_trail = as_bool()?,
            "behavior.screenshot_freeze_enabled" => {
                self.inner.behavior.screenshot_freeze_enabled = as_bool()?
            }
            "behavior.recording_fps" => {
                let v = as_u32()?;
                if !(1..=240).contains(&v) {
                    return Err(format!("behavior.recording_fps={v} out of [1, 240]"));
                }
                self.inner.behavior.recording_fps = v;
            }
            "behavior.recording_audio_enabled" => {
                self.inner.behavior.recording_audio_enabled = as_bool()?
            }
            "behavior.recording_audio_device" => {
                let device = as_string()?;
                if device.trim().is_empty() {
                    return Err("behavior.recording_audio_device must not be empty".into());
                }
                self.inner.behavior.recording_audio_device = device;
            }
            "behavior.recording_audio_bitrate" => {
                let bitrate = as_string()?;
                if bitrate.trim().is_empty() {
                    return Err("behavior.recording_audio_bitrate must not be empty".into());
                }
                self.inner.behavior.recording_audio_bitrate = bitrate;
            }
            "behavior.audio_recording_backend" => {
                let backend = as_string()?;
                if !matches!(backend.as_str(), "auto" | "direct" | "ffmpeg") {
                    return Err(
                        "behavior.audio_recording_backend must be auto, direct, or ffmpeg".into(),
                    );
                }
                self.inner.behavior.audio_recording_backend = backend;
            }
            "behavior.audio_recording_format" => {
                let format = as_string()?;
                if !matches!(format.as_str(), "wav" | "flac" | "opus" | "mp3") {
                    return Err(
                        "behavior.audio_recording_format must be wav, flac, opus, or mp3".into(),
                    );
                }
                self.inner.behavior.audio_recording_format = format;
            }
            "behavior.audio_recording_bitrate" => {
                let bitrate = as_string()?;
                if bitrate.trim().is_empty() {
                    return Err("behavior.audio_recording_bitrate must not be empty".into());
                }
                self.inner.behavior.audio_recording_bitrate = bitrate;
            }
            _ => {
                return Err(format!(
                    "set_config: unknown or non-hot-tunable key '{key}'"
                ));
            }
        }
        Ok(())
    }

    /// Build a single hot override with the same whole-config validation as a
    /// one-entry batch. Existing unrelated errors also prevent publication.
    pub(crate) fn with_validated_value(
        &self,
        key: &str,
        value: &serde_json::Value,
    ) -> Result<Self, String> {
        let mut candidate = self.clone();
        candidate.set_values(&[(key.to_string(), value.clone())])?;
        Ok(candidate)
    }

    /// Build a session-only choice. Daily rotation keeps its catalog and
    /// static fallback intact; only this day's resolved fallback changes.
    pub(crate) fn with_picker_wallpaper(&self, path: &str, day: i32) -> Result<Self, String> {
        let mut candidate = self.clone();
        let behavior = &mut candidate.inner.behavior;
        behavior.wallpaper_effect = "off".into();
        if behavior.wallpaper_rotation == "daily" && !behavior.wallpaper_rotation_paths.is_empty() {
            behavior.wallpaper_daily_pick = Some((day, path.to_owned()));
        } else {
            behavior.wallpaper_daily_pick = None;
            candidate.set_value("behavior.wallpaper", &serde_json::json!(path))?;
        }
        Ok(candidate)
    }

    /// Forget a choice after leaving its day (or disabling rotation), so a
    /// later clock correction back to that date cannot revive an expired pick.
    pub(crate) fn expire_picker_wallpaper(&mut self, day: i32) -> bool {
        let behavior = &mut self.inner.behavior;
        let expired = behavior
            .wallpaper_daily_pick
            .as_ref()
            .is_some_and(|(picked_day, _)| {
                *picked_day != day
                    || behavior.wallpaper_rotation != "daily"
                    || behavior.wallpaper_rotation_paths.is_empty()
            });
        if expired {
            behavior.wallpaper_daily_pick = None;
        }
        expired
    }

    /// Atomically apply a batch of hot-tunable in-memory overrides. The
    /// current config is unchanged if any key/value pair is invalid.
    pub fn set_values(&mut self, changes: &[(String, serde_json::Value)]) -> Result<(), String> {
        let mut candidate = self.clone();
        for (key, value) in changes {
            candidate.set_value(key, value)?;
        }
        let diagnostics = candidate.diagnostics();
        if diagnostics.has_errors() {
            return Err(diagnostics.to_string());
        }
        *self = candidate;
        Ok(())
    }

    pub fn reload(&mut self) -> Result<(), ConfigError> {
        let config_path = Self::resolve_load_path();
        if config_path.exists() {
            let new_config = Self::load_from_file(&config_path)?;
            // load_from_file already ran semantic diagnostics.
            *self = new_config;
        }
        Ok(())
    }

    pub fn config_exists() -> bool {
        Self::resolve_load_path().exists()
    }

    pub fn get_config_modified_time() -> Result<std::time::SystemTime, ConfigError> {
        let config_path = Self::get_default_config_path();
        let metadata = fs::metadata(config_path)?;
        Ok(metadata.modified()?)
    }
}

/// Resolve the process-lifetime X11 compositor override.
///
/// Backends have historically treated any present value other than `1` as
/// disabled. Keep that contract, but centralize it so a later config reload
/// cannot silently undo the override that selected the startup mode.
pub(crate) fn x11_compositor_override(value: Option<&std::ffi::OsStr>) -> Option<bool> {
    value
        .and_then(std::ffi::OsStr::to_str)
        .map(|value| value == "1")
}

pub(crate) fn effective_x11_compositor_enabled(configured: bool) -> bool {
    x11_compositor_override(std::env::var_os("JWM_COMPOSITOR").as_deref()).unwrap_or(configured)
}

#[derive(Debug)]
pub enum ConfigError {
    Io(std::io::Error),
    Parse(toml::de::Error),
    Serialize(toml::ser::Error),
    Validation(ConfigDiagnostics),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Io(err) => write!(f, "IO error: {}", err),
            ConfigError::Parse(err) => write!(f, "Parse error: {}", err),
            ConfigError::Serialize(err) => write!(f, "Serialize error: {}", err),
            ConfigError::Validation(diagnostics) => write!(f, "{diagnostics}"),
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ConfigError::Io(err) => Some(err),
            ConfigError::Parse(err) => Some(err),
            ConfigError::Serialize(err) => Some(err),
            ConfigError::Validation(_) => None,
        }
    }
}

impl From<std::io::Error> for ConfigError {
    fn from(err: std::io::Error) -> Self {
        ConfigError::Io(err)
    }
}

impl From<toml::de::Error> for ConfigError {
    fn from(err: toml::de::Error) -> Self {
        ConfigError::Parse(err)
    }
}

impl From<toml::ser::Error> for ConfigError {
    fn from(err: toml::ser::Error) -> Self {
        ConfigError::Serialize(err)
    }
}

pub static CONFIG: LazyLock<ArcSwap<Config>> = LazyLock::new(|| {
    // Unit tests always start from the built-in defaults, never from the
    // developer's own ~/.config/jwm file. Host customizations (per-tag
    // layouts, focus rules, border widths, ...) would otherwise leak through
    // this global and make unrelated tests fail on some machines only —
    // e.g. a hand-written `monocle` entry for tag 1 lets arrange rewrite
    // `lt_symbol` to "[N]" and breaks monitor snapshot assertions in
    // empty_jwm-based tests (recorded in handoff.md, rounds 15-17). The file
    // loader itself stays covered by dedicated tests that call
    // `Config::load_from_file` / `save_to_file` / `persist_layout_tags_to` /
    // `persist_ui_theme_to` against fixture paths. Production and integration-test builds (the lib
    // compiled without cfg(test)) keep the real load path below, including
    // the template-generation side effect and the "Configuration loaded
    // from" log line.
    #[cfg(test)]
    let config = Config::default();
    #[cfg(not(test))]
    let config = if !LOAD_LOCAL_CONFIG {
        Config::default()
    } else {
        let path = Config::get_default_config_path();
        match Config::ensure_template(&path) {
            Ok(true) => println!("Generated default config file at: {}", path.display()),
            Ok(false) => {}
            Err(e) => eprintln!(
                "Failed to write default config at {}: {e}; using built-in defaults",
                path.display()
            ),
        }
        Config::load_default()
    };
    ArcSwap::from_pointee(config)
});

/// Reload the global CONFIG from disk. Returns Ok on success.
pub fn reload_global() -> Result<(), ConfigError> {
    let new_config = Config::load_from_file(Config::resolve_load_path())?;
    CONFIG.store(Arc::new(new_config));
    Ok(())
}

// Compare both inode revision and bytes: publication must use the exact snapshot
// used for the field comparison, rather than acknowledging a later user edit.
fn verify_config_snapshot(
    path: &Path,
    original: &fs::Metadata,
    bytes: &[u8],
) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let current = fs::symlink_metadata(path)?;
    let revision = |metadata: &fs::Metadata| {
        (
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        )
    };
    if !current.file_type().is_file()
        || revision(&current) != revision(original)
        || read_config_bytes(path)?.0 != bytes
    {
        return Err(std::io::Error::other(
            "config changed while preparing upgrade; backup retained",
        ));
    }
    Ok(())
}

fn installed_config_template_path(path: &Path) -> std::path::PathBuf {
    let mut name = std::ffi::OsString::from(".");
    name.push(
        path.file_name()
            .unwrap_or_else(|| OsStr::new("config.toml")),
    );
    name.push(".installed-defaults");
    path.with_file_name(name)
}

type ConfigSnapshot = (fs::Metadata, Vec<u8>);

fn read_optional_config_snapshot(path: &Path) -> Result<Option<ConfigSnapshot>, ConfigError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => metadata,
        Ok(_) => {
            return Err(std::io::Error::other("config template is not a regular file").into());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let (bytes, _) = read_config_bytes(path)?;
    verify_config_snapshot(path, &metadata, &bytes)?;
    Ok(Some((metadata, bytes)))
}

fn verify_optional_config_snapshot(
    path: &Path,
    snapshot: Option<&ConfigSnapshot>,
) -> std::io::Result<()> {
    if let Some((metadata, bytes)) = snapshot {
        return verify_config_snapshot(path, metadata, bytes);
    }
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "config template was concurrently created; keeping it",
        )),
    }
}

fn parse_config_snapshot(bytes: &[u8]) -> Result<toml::Value, ConfigError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    Ok(toml::from_str(text)?)
}

/// Carry user-added shortcuts through a template replacement. Reserve both the
/// old defaults (so retired bindings stay retired) and the new template's
/// explicit and generated shortcuts. Runtime fallbacks yield to user bindings
/// and must be resolved only after the user's shortcuts have been restored.
fn template_with_added_shortcuts(
    template: &str,
    previous: &toml::Value,
    current: &toml::Value,
) -> Result<String, ConfigError> {
    fn keys(config: &toml::Value) -> Option<&[toml::Value]> {
        Some(config.get("keybindings")?.get("keys")?.as_array()?)
    }
    let (Some(previous), Some(current)) = (keys(previous), keys(current)) else {
        return Ok(template.to_owned());
    };
    if previous == current {
        return Ok(template.to_owned());
    }
    let mut next = Config {
        inner: toml::from_str(template)?,
        ..Config::default()
    };
    let identity = |mask: Mods, sym| ((mask & !(Mods::CAPS | Mods::NUMLOCK)).bits(), sym);
    let mut occupied: std::collections::HashSet<_> = next
        .configured_keys(|_| {})
        .into_iter()
        .chain(next.tag_bindings())
        .map(|key| identity(key.mask, key.key_sym))
        .collect();
    if let Some(chord) = next.compile_chord() {
        occupied.insert(identity(chord.leader.0, chord.leader.1));
    }
    for entry in previous {
        if let Ok(key) = entry.clone().try_into::<KeyConfig>()
            && let Some(sym) = next.parse_keysym(&key.key)
        {
            occupied.insert(identity(next.parse_modifiers(&key.modifier), sym));
        }
    }
    let before = next.key_configs().len();
    for entry in current {
        let mut diagnostics = ConfigDiagnostics::default();
        if let Ok(key) = entry.clone().try_into::<KeyConfig>()
            && validation::validate_binding(&next, &mut diagnostics, "keybindings.keys", &key)
            && !diagnostics.has_errors()
            && let Some(binding) = next.convert_key_config(&key)
            && occupied.insert(identity(binding.mask, binding.key_sym))
        {
            next.inner.keybindings.keys.push(key);
        }
    }
    if next.key_configs().len() == before {
        return Ok(template.to_owned());
    }
    Ok(Config::add_option_comments(&toml::to_string_pretty(
        &next.inner,
    )?))
}

fn update_config_template(
    path: &Path,
    template: &str,
) -> Result<Option<Option<std::path::PathBuf>>, ConfigError> {
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Ok(None);
    }
    let current = read_optional_config_snapshot(path)?;
    let installed_path = installed_config_template_path(path);
    let installed = read_optional_config_snapshot(&installed_path)?;
    let defaults: toml::Value = toml::from_str(template)?;
    let previous_defaults = installed
        .as_ref()
        .map(|(_, bytes)| parse_config_snapshot(bytes))
        .transpose()?;
    let fields_changed = previous_defaults
        .as_ref()
        .is_some_and(|previous| config_fields_changed(previous, &defaults));
    let verify = || {
        verify_optional_config_snapshot(path, current.as_ref())?;
        verify_optional_config_snapshot(&installed_path, installed.as_ref())
    };
    let mut result = None;
    if let Some((_, bytes)) = &current {
        let value = parse_config_snapshot(bytes)?;
        // The first install adopts existing preferences. Later comparisons use
        // the installed template, never user-added optional tables or map keys.
        if let Some(previous) = &previous_defaults
            && fields_changed
            && config_fields_changed(&defaults, &value)
        {
            let upgraded = template_with_added_shortcuts(template, previous, &value)?;
            let backup = Config::backup_config(path)?;
            if read_config_bytes(&backup)?.0 != *bytes {
                return Err(std::io::Error::other(
                    "config changed while backing up; backup retained",
                )
                .into());
            }
            atomic_write_with_sequence_and_guard(
                path,
                upgraded.as_bytes(),
                || CONFIG_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed),
                verify,
                false,
            )?;
            result = Some(Some(backup));
        }
    } else {
        atomic_write_with_sequence_and_guard(
            path,
            template.as_bytes(),
            || CONFIG_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed),
            verify,
            true,
        )?;
        result = Some(None);
    }
    // Publish the baseline last. A failed comparison/publication must not hide
    // an outstanding schema upgrade from the next installer invocation.
    if installed.is_none() || fields_changed {
        let published = read_optional_config_snapshot(path)?;
        atomic_write_with_sequence_and_guard(
            &installed_path,
            template.as_bytes(),
            || CONFIG_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed),
            || {
                verify_optional_config_snapshot(path, published.as_ref())?;
                verify_optional_config_snapshot(&installed_path, installed.as_ref())
            },
            installed.is_none(),
        )?;
    }
    Ok(result)
}

// Scalars and scalar-list contents are settings, not field definitions. For
// arrays of tables compare the union of member fields, independent of item count.
fn config_fields_changed(left: &toml::Value, right: &toml::Value) -> bool {
    fn fields(
        value: &toml::Value,
        prefix: Vec<String>,
        result: &mut std::collections::BTreeSet<Vec<String>>,
    ) {
        match value {
            toml::Value::Table(table) => {
                for (key, value) in table {
                    let mut path = prefix.clone();
                    path.push(key.clone());
                    result.insert(path.clone());
                    fields(value, path, result);
                }
            }
            toml::Value::Array(items) => {
                for item in items {
                    fields(item, prefix.clone(), result);
                }
            }
            _ => {}
        }
    }
    match (left, right) {
        (toml::Value::Table(left), toml::Value::Table(right)) => {
            left.len() != right.len()
                || left.iter().any(|(key, value)| {
                    right
                        .get(key)
                        .is_none_or(|other| config_fields_changed(value, other))
                })
        }
        (toml::Value::Array(left), toml::Value::Array(right)) => {
            if left.is_empty() || right.is_empty() {
                return false;
            }
            let mut left_fields = std::collections::BTreeSet::new();
            let mut right_fields = std::collections::BTreeSet::new();
            for value in left {
                fields(value, Vec::new(), &mut left_fields);
            }
            for value in right {
                fields(value, Vec::new(), &mut right_fields);
            }
            left_fields != right_fields
        }
        (toml::Value::Table(_), _) | (_, toml::Value::Table(_)) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ArgumentConfig, BehaviorConfig, ButtonConfig, CONFIG_WRITE_COUNTER, ClientMoveResize,
        Config, ConfigDiagnosticLevel, ConfigError, GestureSwipeConfig, KeyConfig, LayoutTagConfig,
        MAX_CONFIG_FILE_BYTES, MAX_CURSOR_SIZE, MAX_N_MASTER, Mods, NewClientPosition, Ordering,
        STATUS_BAR_NAME, TomlConfig, WallpaperMonitorConfig, WallpaperTagConfig,
        configured_scratchpad_terminal, configured_terminal_execution_prefix, is_toml_table_header,
        key_function_is_repeatable, migrate_legacy_terminal_argument, parse_terminal_override,
        resolve_cursor_size, scene_linear_render_path_requested, x11_compositor_override,
    };

    #[test]
    fn reserved_lock_shortcuts_follow_action_policy_not_similar_chords() {
        let mut config = Config::default();
        assert_eq!(config.reserved_lock_shortcuts().len(), 2);
        // Remapping either lock action must preserve the security reservation;
        // assigning an unrelated action to the old chord must not reserve it.
        config.inner.keybindings.keys = vec![
            KeyConfig {
                modifier: vec!["Mod4".into()],
                key: "F1".into(),
                function: "lock_screen".into(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Mod4".into()],
                key: "F2".into(),
                function: "lock_monitor".into(),
                argument: ArgumentConfig::Int(0),
            },
            KeyConfig {
                modifier: vec!["Control".into(), "Mod1".into()],
                key: "Escape".into(),
                function: "spawn".into(),
                argument: ArgumentConfig::StringVec(vec!["true".into()]),
            },
        ];
        assert_eq!(
            config.reserved_lock_shortcuts(),
            vec![
                (Mods::SUPER, super::k::KEY_F1),
                (Mods::SUPER, super::k::KEY_F2)
            ]
        );
        for binding in &mut config.inner.keybindings.keys {
            binding.function = "spawn".into();
        }
        // Occupy the legacy lock-monitor fallback too; get_keys deliberately
        // inserts that action when an old configuration omits it.
        config.inner.keybindings.keys.push(KeyConfig {
            modifier: vec!["Control".into(), "Mod1".into(), "Shift".into()],
            key: "Escape".into(),
            function: "spawn".into(),
            argument: ArgumentConfig::StringVec(vec!["true".into()]),
        });
        assert!(config.reserved_lock_shortcuts().is_empty());
    }

    #[test]
    fn eva_coordinator_defaults_on_and_preserves_explicit_disable() {
        let cfg = Config::default();
        assert!(cfg.behavior().eva_companion_enabled);
        let serialized = toml::to_string(&cfg.inner).unwrap();
        let omitted = serialized
            .lines()
            .filter(|line| !line.trim_start().starts_with("eva_companion_enabled"))
            .collect::<Vec<_>>()
            .join("\n");
        let legacy: TomlConfig = toml::from_str(&omitted).unwrap();
        assert!(legacy.behavior.eva_companion_enabled);
        let mut disabled = cfg;
        disabled
            .set_value("behavior.eva_companion_enabled", &serde_json::json!(false))
            .unwrap();
        let restored: TomlConfig =
            toml::from_str(&toml::to_string(&disabled.inner).unwrap()).unwrap();
        assert!(!restored.behavior.eva_companion_enabled);
    }

    #[test]
    fn closed_placement_config_migration_preserves_only_explicit_opt_in() {
        let cfg = Config::default();
        assert!(!cfg.behavior().remember_closed_placement);
        let serialized = toml::to_string(&cfg.inner).unwrap();
        let omitted = serialized
            .lines()
            .filter(|line| !line.trim_start().starts_with("remember_closed_placement"))
            .collect::<Vec<_>>()
            .join("\n");
        let parsed: TomlConfig = toml::from_str(&omitted).unwrap();
        assert!(!parsed.behavior.remember_closed_placement);
        for enabled in [true, false] {
            let mut cfg = Config::default();
            cfg.set_value(
                "behavior.remember_closed_placement",
                &serde_json::json!(enabled),
            )
            .unwrap();
            let persisted = toml::to_string(&cfg.inner).unwrap();
            let restarted: TomlConfig = toml::from_str(&persisted).unwrap();
            assert_eq!(restarted.behavior.remember_closed_placement, enabled);
        }
    }

    #[test]
    fn closed_placement_set_value_supports_live_transitions_and_rejects_invalid_values() {
        let mut cfg = Config::default();
        for enabled in [true, false, true, false] {
            cfg.set_value(
                "behavior.remember_closed_placement",
                &serde_json::json!(enabled),
            )
            .unwrap();
            assert_eq!(cfg.behavior().remember_closed_placement, enabled);
        }
        assert!(
            cfg.set_value(
                "behavior.remember_closed_placement",
                &serde_json::json!("true")
            )
            .is_err()
        );
        assert!(!cfg.behavior().remember_closed_placement);
    }

    #[test]
    fn x11_compositor_environment_override_has_process_lifetime_precedence() {
        use std::ffi::OsStr;

        assert_eq!(x11_compositor_override(None), None);
        assert_eq!(x11_compositor_override(Some(OsStr::new("1"))), Some(true));
        assert_eq!(x11_compositor_override(Some(OsStr::new("0"))), Some(false));
        assert_eq!(
            x11_compositor_override(Some(OsStr::new("false"))),
            Some(false)
        );
    }

    fn temporary_config_path(label: &str) -> std::path::PathBuf {
        let sequence = CONFIG_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "jwm-{label}-{}-{sequence}.toml",
            std::process::id()
        ))
    }

    #[test]
    fn built_in_configuration_has_no_semantic_diagnostics() {
        let diagnostics = Config::default().diagnostics();
        assert!(diagnostics.is_empty(), "{diagnostics}");
    }

    #[test]
    fn solar_system_is_opt_in_and_preserves_astronomy_and_static_settings() {
        let config = Config::default();
        assert_eq!(config.behavior().wallpaper_effect, "off");
        let solar = config
            .with_validated_value(
                "behavior.wallpaper_effect",
                &serde_json::json!("solar-system"),
            )
            .unwrap();
        assert_eq!(solar.behavior().wallpaper_effect, "solar-system");
        assert_eq!(solar.behavior().wallpaper, config.behavior().wallpaper);
        assert_eq!(
            solar.behavior().wallpaper_earth_latitude,
            config.behavior().wallpaper_earth_latitude
        );
        assert_eq!(
            solar.behavior().wallpaper_earth_longitude,
            config.behavior().wallpaper_earth_longitude
        );
        assert_eq!(
            solar.behavior().wallpaper_sky_rotation_minutes,
            config.behavior().wallpaper_sky_rotation_minutes
        );
        let back = solar
            .with_validated_value("behavior.wallpaper_effect", &serde_json::json!("astronomy"))
            .unwrap();
        assert_eq!(back.behavior().wallpaper_effect, "astronomy");
    }

    #[test]
    fn astronomy_schema_defaults_roundtrip_and_hot_updates_preserve_fallbacks() {
        let mut table: toml::Table =
            toml::from_str(&toml::to_string(&Config::default().inner).unwrap()).unwrap();
        let behavior = table.get_mut("behavior").unwrap().as_table_mut().unwrap();
        behavior.remove("wallpaper_effect");
        behavior.remove("wallpaper_earth_texture");
        behavior.remove("wallpaper_timezone_offset_hours");
        behavior.remove("wallpaper_astronomy_layout");
        let legacy: TomlConfig = toml::from_str(&toml::to_string(&table).unwrap()).unwrap();
        assert_eq!(legacy.behavior.wallpaper_effect, "off");
        assert_eq!(legacy.behavior.wallpaper_timezone_offset_hours, 8);
        assert_eq!(legacy.behavior.wallpaper_astronomy_layout, "span");
        assert!(legacy.behavior.wallpaper_earth_texture.is_empty());
        let mut config = Config {
            inner: legacy,
            legacy_edge_shell: None,
            gesture_policy_generation: super::next_gesture_policy_generation(),
        };
        config.inner.behavior.wallpaper = "/walls/static.png".into();
        config.inner.behavior.wallpaper_rotation = "daily".into();
        config.inner.behavior.wallpaper_rotation_paths = vec!["/walls/day.png".into()];
        config
            .set_values(&[
                (
                    "behavior.wallpaper_effect".into(),
                    serde_json::json!("astronomy"),
                ),
                (
                    "behavior.wallpaper_earth_texture".into(),
                    serde_json::json!("/walls/earth.jpg"),
                ),
            ])
            .unwrap();
        let loaded: TomlConfig = toml::from_str(&toml::to_string(&config.inner).unwrap()).unwrap();
        assert_eq!(loaded.behavior.wallpaper_effect, "astronomy");
        assert_eq!(loaded.behavior.wallpaper_earth_texture, "/walls/earth.jpg");
        assert_eq!(loaded.behavior.wallpaper, "/walls/static.png");
        assert_eq!(loaded.behavior.wallpaper_rotation, "daily");
        assert_eq!(loaded.behavior.wallpaper_rotation_paths, ["/walls/day.png"]);
        let picked = config
            .with_picker_wallpaper("/walls/pick.png", 100)
            .unwrap();
        assert_eq!(picked.behavior().wallpaper_effect, "off");
        assert_eq!(picked.behavior().wallpaper_rotation, "daily");
        assert_eq!(picked.behavior().wallpaper, "/walls/static.png");
        assert_eq!(
            picked.behavior().wallpaper_daily_pick,
            Some((100, "/walls/pick.png".into()))
        );
        assert_eq!(
            picked.behavior().wallpaper_earth_texture,
            "/walls/earth.jpg"
        );
    }

    #[test]
    fn solar_spin_defaults_roundtrip_and_updates_are_isolated() {
        let mut config = Config::default();
        assert_eq!(config.behavior().wallpaper_solar_spin_speed, 718.035);
        let mut table: toml::Table =
            toml::from_str(&toml::to_string(&config.inner).unwrap()).unwrap();
        table["behavior"]
            .as_table_mut()
            .unwrap()
            .remove("wallpaper_solar_spin_speed");
        let legacy: TomlConfig = toml::from_str(&toml::to_string(&table).unwrap()).unwrap();
        assert_eq!(legacy.behavior.wallpaper_solar_spin_speed, 718.035);
        for value in [
            serde_json::json!(0),
            serde_json::json!(1),
            serde_json::json!(0.5),
            serde_json::json!(718.035),
            serde_json::json!(10000),
        ] {
            config
                .set_values(&[("behavior.wallpaper_solar_spin_speed".into(), value.clone())])
                .unwrap();
            let roundtrip: TomlConfig =
                toml::from_str(&toml::to_string(&config.inner).unwrap()).unwrap();
            assert_eq!(
                roundtrip.behavior.wallpaper_solar_spin_speed,
                value.as_f64().unwrap()
            );
            assert_eq!(roundtrip.behavior.wallpaper_sky_rotation_minutes, 1440);
            assert_eq!(roundtrip.behavior.wallpaper_earth_rotation_minutes, 1440);
            assert_eq!(roundtrip.behavior.wallpaper_moon_rotation_minutes, 39343);
            assert_eq!(roundtrip.behavior.wallpaper_earth_view, "fixed");
            assert!(!config.diagnostics().has_errors());
        }
    }

    #[test]
    fn solar_spin_invalid_live_updates_leave_batch_unchanged() {
        let mut config = Config::default();
        let before = toml::to_string(&config.inner).unwrap();
        for value in [
            serde_json::json!(-0.000001),
            serde_json::json!(10000.000001),
            serde_json::json!(f64::MAX),
            serde_json::json!(u64::MAX),
            serde_json::json!("1"),
            serde_json::json!("NaN"),
            serde_json::json!("inf"),
            serde_json::json!(true),
            serde_json::json!(null),
            serde_json::json!([]),
            serde_json::json!({}),
            // JSON represents non-finite floats as null; never accept those as zero.
            serde_json::json!(f64::NAN),
            serde_json::json!(f64::INFINITY),
            serde_json::json!(f64::NEG_INFINITY),
        ] {
            let error = config
                .set_values(&[
                    (
                        "behavior.wallpaper_sky_rotation_minutes".into(),
                        serde_json::json!(20),
                    ),
                    ("behavior.wallpaper_solar_spin_speed".into(), value),
                ])
                .unwrap_err();
            assert!(error.contains("behavior.wallpaper_solar_spin_speed"));
            assert_eq!(toml::to_string(&config.inner).unwrap(), before);
        }
    }

    #[test]
    fn solar_spin_invalid_files_are_rejected_with_diagnostics() {
        let path = temporary_config_path("solar-spin-invalid");
        let original: toml::Table =
            toml::from_str(&toml::to_string(&Config::default().inner).unwrap()).unwrap();
        for bad in [
            -0.000001,
            10000.000001,
            f64::MAX,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            let mut table = original.clone();
            table["behavior"]
                .as_table_mut()
                .unwrap()
                .insert("wallpaper_solar_spin_speed".into(), toml::Value::Float(bad));
            let text = toml::to_string(&table).unwrap();
            let parsed: TomlConfig = toml::from_str(&text).unwrap();
            let mut config = Config::default();
            config.inner = parsed;
            assert!(config.diagnostics().issues().iter().any(|issue| {
                issue.path == "behavior.wallpaper_solar_spin_speed"
                    && issue.level == ConfigDiagnosticLevel::Error
            }));
            std::fs::write(&path, text).unwrap();
            assert!(Config::load_from_file(&path).is_err());
            let diagnostics = Config::validate_config_file(&path).unwrap();
            assert!(diagnostics.issues().iter().any(|issue| {
                issue.path == "behavior.wallpaper_solar_spin_speed"
                    && issue.level == ConfigDiagnosticLevel::Error
            }));
        }
        for bad in [
            toml::Value::String("1".into()),
            toml::Value::Boolean(true),
            toml::Value::Array(vec![]),
        ] {
            let mut table = original.clone();
            table["behavior"]
                .as_table_mut()
                .unwrap()
                .insert("wallpaper_solar_spin_speed".into(), bad);
            let text = toml::to_string(&table).unwrap();
            assert!(toml::from_str::<TomlConfig>(&text).is_err());
            std::fs::write(&path, text).unwrap();
            assert!(Config::load_from_file(&path).is_err());
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn sky_rotation_defaults_hot_updates_and_validation() {
        let mut config = Config::default();
        assert_eq!(config.behavior().wallpaper_sky_rotation_minutes, 1440);
        let mut table: toml::Table =
            toml::from_str(&toml::to_string(&config.inner).unwrap()).unwrap();
        table["behavior"]
            .as_table_mut()
            .unwrap()
            .remove("wallpaper_sky_rotation_minutes");
        let legacy: TomlConfig = toml::from_str(&toml::to_string(&table).unwrap()).unwrap();
        assert_eq!(legacy.behavior.wallpaper_sky_rotation_minutes, 1440);
        for minutes in [0, 1, 1440, 525600] {
            config
                .set_values(&[(
                    "behavior.wallpaper_sky_rotation_minutes".into(),
                    serde_json::json!(minutes),
                )])
                .unwrap();
            assert_eq!(config.behavior().wallpaper_sky_rotation_minutes, minutes);
            let roundtrip: TomlConfig =
                toml::from_str(&toml::to_string(&config.inner).unwrap()).unwrap();
            assert_eq!(roundtrip.behavior.wallpaper_sky_rotation_minutes, minutes);
        }
        for value in [
            serde_json::json!(-1),
            serde_json::json!(525601),
            serde_json::json!(1.5),
            serde_json::json!("slow"),
        ] {
            assert!(
                config
                    .set_values(&[("behavior.wallpaper_sky_rotation_minutes".into(), value)])
                    .is_err()
            );
        }
    }

    #[test]
    fn earth_view_schema_defaults_and_hot_updates_roundtrip() {
        let mut table: toml::Table =
            toml::from_str(&toml::to_string(&Config::default().inner).unwrap()).unwrap();
        let behavior = table.get_mut("behavior").unwrap().as_table_mut().unwrap();
        for key in [
            "wallpaper_earth_view",
            "wallpaper_earth_latitude",
            "wallpaper_earth_longitude",
        ] {
            behavior.remove(key);
        }
        // An old artistic period does not opt into a moving camera implicitly.
        behavior.insert(
            "wallpaper_earth_rotation_minutes".into(),
            toml::Value::Integer(20),
        );
        let legacy: TomlConfig = toml::from_str(&toml::to_string(&table).unwrap()).unwrap();
        assert_eq!(legacy.behavior.wallpaper_earth_view, "fixed");
        assert_eq!(legacy.behavior.wallpaper_earth_latitude, 23.13);
        assert_eq!(legacy.behavior.wallpaper_earth_longitude, 113.28);
        assert_eq!(legacy.behavior.wallpaper_earth_rotation_minutes, 20);
        let mut config = Config {
            inner: legacy,
            legacy_edge_shell: None,
            gesture_policy_generation: super::next_gesture_policy_generation(),
        };
        for view in ["rotating", "fixed"] {
            for (latitude, longitude) in [
                (-90.0, -180.0),
                (90.0, 180.0),
                (0.0, 0.0),
                (25.123456789, 120.987654321),
            ] {
                config
                    .set_values(&[
                        (
                            "behavior.wallpaper_earth_view".into(),
                            serde_json::json!(view),
                        ),
                        (
                            "behavior.wallpaper_earth_latitude".into(),
                            serde_json::json!(latitude),
                        ),
                        (
                            "behavior.wallpaper_earth_longitude".into(),
                            serde_json::json!(longitude),
                        ),
                    ])
                    .unwrap();
                let loaded: TomlConfig =
                    toml::from_str(&toml::to_string(&config.inner).unwrap()).unwrap();
                assert_eq!(loaded.behavior.wallpaper_earth_view, view);
                assert_eq!(loaded.behavior.wallpaper_earth_latitude, latitude);
                assert_eq!(loaded.behavior.wallpaper_earth_longitude, longitude);
                assert_eq!(loaded.behavior.wallpaper_earth_rotation_minutes, 20);
                assert_eq!(loaded.behavior.wallpaper_moon_rotation_minutes, 39343);
                assert!(config.diagnostics().is_empty());
            }
        }
        // Integral JSON coordinates are also accepted without truncating floats.
        config
            .set_value("behavior.wallpaper_earth_latitude", &serde_json::json!(25))
            .unwrap();
        assert_eq!(config.behavior().wallpaper_earth_latitude, 25.0);
    }

    #[test]
    fn celestial_orientation_legacy_defaults_and_hot_updates_roundtrip() {
        let mut table: toml::Table =
            toml::from_str(&toml::to_string(&Config::default().inner).unwrap()).unwrap();
        let behavior = table.get_mut("behavior").unwrap().as_table_mut().unwrap();
        for key in [
            "wallpaper_earth_roll",
            "wallpaper_earth_rotation_axis",
            "wallpaper_moon_view",
            "wallpaper_moon_latitude",
            "wallpaper_moon_longitude",
            "wallpaper_moon_roll",
            "wallpaper_moon_rotation_axis",
        ] {
            behavior.remove(key);
        }
        let legacy: TomlConfig = toml::from_str(&toml::to_string(&table).unwrap()).unwrap();
        assert_eq!(legacy.behavior.wallpaper_earth_view, "fixed");
        assert_eq!(legacy.behavior.wallpaper_earth_roll, 0.0);
        assert_eq!(
            legacy.behavior.wallpaper_earth_rotation_axis,
            [0.0, 1.0, 0.0]
        );
        assert_eq!(legacy.behavior.wallpaper_moon_view, "rotating");
        assert_eq!(
            legacy.behavior.wallpaper_moon_latitude,
            0.18_f64.to_degrees()
        );
        assert_eq!(legacy.behavior.wallpaper_moon_longitude, 0.0);
        assert_eq!(legacy.behavior.wallpaper_moon_roll, 0.0);
        assert_eq!(
            legacy.behavior.wallpaper_moon_rotation_axis,
            [0.0, 1.0, 0.0]
        );
        let mut config = Config {
            inner: legacy,
            legacy_edge_shell: None,
            gesture_policy_generation: super::next_gesture_policy_generation(),
        };
        for view in ["fixed", "rotating"] {
            for (latitude, longitude, roll) in [
                (-90.0, -180.0, -180.0),
                (90.0, 180.0, 180.0),
                (0.0, 0.0, 0.0),
                (43.123456789, -72.987654321, 25.125),
            ] {
                config
                    .set_values(&[
                        (
                            "behavior.wallpaper_moon_view".into(),
                            serde_json::json!(view),
                        ),
                        (
                            "behavior.wallpaper_moon_latitude".into(),
                            serde_json::json!(latitude),
                        ),
                        (
                            "behavior.wallpaper_moon_longitude".into(),
                            serde_json::json!(longitude),
                        ),
                        (
                            "behavior.wallpaper_moon_roll".into(),
                            serde_json::json!(roll),
                        ),
                        (
                            "behavior.wallpaper_earth_roll".into(),
                            serde_json::json!(roll),
                        ),
                    ])
                    .unwrap();
                let loaded: TomlConfig =
                    toml::from_str(&toml::to_string(&config.inner).unwrap()).unwrap();
                assert_eq!(loaded.behavior.wallpaper_moon_view, view);
                assert_eq!(loaded.behavior.wallpaper_moon_latitude, latitude);
                assert_eq!(loaded.behavior.wallpaper_moon_longitude, longitude);
                assert_eq!(loaded.behavior.wallpaper_moon_roll, roll);
                assert_eq!(loaded.behavior.wallpaper_earth_roll, roll);
                assert_eq!(loaded.behavior.wallpaper_earth_view, "fixed");
                assert_eq!(loaded.behavior.wallpaper_moon_rotation_minutes, 39343);
                assert!(config.diagnostics().is_empty());
            }
        }
        for axis in [
            [0.0, 1.0, 0.0],
            [1.0, 0.0, 0.0],
            [0.0, 0.0, -1.0],
            [1.0, -1.0, 1.0],
            [0.25, 0.5, 0.75],
            [f64::from_bits(1), 0.0, 0.0],
        ] {
            for key in [
                "behavior.wallpaper_earth_rotation_axis",
                "behavior.wallpaper_moon_rotation_axis",
            ] {
                config.set_value(key, &serde_json::json!(axis)).unwrap();
            }
            let loaded: TomlConfig =
                toml::from_str(&toml::to_string(&config.inner).unwrap()).unwrap();
            // Keep the user's vector exactly; rendering normalizes it safely.
            assert_eq!(loaded.behavior.wallpaper_earth_rotation_axis, axis);
            assert_eq!(loaded.behavior.wallpaper_moon_rotation_axis, axis);
            assert!(config.diagnostics().is_empty());
        }
        // Integer JSON arrays are valid numeric vectors too.
        config
            .set_value(
                "behavior.wallpaper_moon_rotation_axis",
                &serde_json::json!([1, -1, 0]),
            )
            .unwrap();
        assert_eq!(
            config.behavior().wallpaper_moon_rotation_axis,
            [1.0, -1.0, 0.0]
        );
    }

    #[test]
    fn celestial_view_invalid_updates_are_atomic() {
        let mut config = Config::default();
        let before = toml::to_string(&config.inner).unwrap();
        let mut invalid = Vec::new();
        for bad in [
            serde_json::json!(""),
            serde_json::json!("FIXED"),
            serde_json::json!(" fixed "),
            serde_json::json!("spin"),
            serde_json::json!(false),
            serde_json::json!(0),
        ] {
            invalid.push(("wallpaper_earth_view", bad.clone()));
            invalid.push(("wallpaper_moon_view", bad));
        }
        for (key, limit) in [
            ("wallpaper_earth_latitude", 90.0),
            ("wallpaper_earth_longitude", 180.0),
            ("wallpaper_earth_roll", 180.0),
            ("wallpaper_moon_latitude", 90.0),
            ("wallpaper_moon_longitude", 180.0),
            ("wallpaper_moon_roll", 180.0),
        ] {
            for bad in [
                serde_json::json!(-limit - 0.000001),
                serde_json::json!(limit + 0.000001),
                serde_json::json!(1e100),
                serde_json::json!("25.0"),
                serde_json::json!(false),
                serde_json::json!(null),
                serde_json::json!([]),
                serde_json::json!({}),
            ] {
                invalid.push((key, bad));
            }
        }
        for key in [
            "wallpaper_earth_rotation_axis",
            "wallpaper_moon_rotation_axis",
        ] {
            for bad in [
                serde_json::json!([0, 0, 0]),
                serde_json::json!([-0.0, 0.0, -0.0]),
                serde_json::json!([1.000001, 0, 0]),
                serde_json::json!([0, -1.000001, 0]),
                serde_json::json!([0, 0, 1e100]),
                serde_json::json!([]),
                serde_json::json!([1]),
                serde_json::json!([1, 0]),
                serde_json::json!([1, 0, 0, 0]),
                serde_json::json!([1, "0", 0]),
                serde_json::json!([1, false, 0]),
                serde_json::json!([1, 0, null]),
                serde_json::json!("[0, 1, 0]"),
                serde_json::json!({"x":0, "y":1, "z":0}),
                serde_json::json!(1),
                serde_json::json!(null),
            ] {
                invalid.push((key, bad));
            }
        }
        for (key, bad) in invalid {
            let key = format!("behavior.{key}");
            assert!(
                config.set_value(&key, &bad).is_err(),
                "accepted {key}={bad}"
            );
            assert_eq!(toml::to_string(&config.inner).unwrap(), before);
            assert!(
                config
                    .set_values(&[
                        (
                            "behavior.wallpaper_effect".into(),
                            serde_json::json!("astronomy")
                        ),
                        (key.clone(), bad.clone()),
                    ])
                    .is_err(),
                "accepted {key}={bad}"
            );
            assert_eq!(toml::to_string(&config.inner).unwrap(), before);
        }
    }

    #[test]
    fn celestial_view_toml_rejects_invalid_and_nonfinite_coordinates() {
        let path = temporary_config_path("celestial-view-invalid");
        let original: toml::Table =
            toml::from_str(&toml::to_string(&Config::default().inner).unwrap()).unwrap();
        let mut invalid = vec![
            ("wallpaper_earth_view", toml::Value::String("spin".into())),
            ("wallpaper_earth_view", toml::Value::Integer(1)),
            ("wallpaper_moon_view", toml::Value::String("spin".into())),
            ("wallpaper_moon_view", toml::Value::Integer(1)),
        ];
        for (key, limit) in [
            ("wallpaper_earth_latitude", 90.0),
            ("wallpaper_earth_longitude", 180.0),
            ("wallpaper_earth_roll", 180.0),
            ("wallpaper_moon_latitude", 90.0),
            ("wallpaper_moon_longitude", 180.0),
            ("wallpaper_moon_roll", 180.0),
        ] {
            for bad in [
                -limit - 0.000001,
                limit + 0.000001,
                f64::NAN,
                f64::INFINITY,
                f64::NEG_INFINITY,
            ] {
                invalid.push((key, toml::Value::Float(bad)));
            }
            invalid.push((key, toml::Value::String("25.0".into())));
            invalid.push((key, toml::Value::Boolean(true)));
        }
        for key in [
            "wallpaper_earth_rotation_axis",
            "wallpaper_moon_rotation_axis",
        ] {
            for axis in [
                vec![],
                vec![1.0, 0.0],
                vec![1.0, 0.0, 0.0, 0.0],
                vec![1.0, 0.0, 0.0, f64::NAN],
                vec![0.0, 0.0, 0.0],
                vec![-0.0, 0.0, -0.0],
                vec![1.000001, 0.0, 0.0],
                vec![0.0, -1.000001, 0.0],
                vec![0.0, 0.0, f64::NAN],
                vec![f64::INFINITY, 0.0, 1.0],
                vec![0.0, f64::NEG_INFINITY, 1.0],
            ] {
                invalid.push((
                    key,
                    toml::Value::Array(axis.into_iter().map(toml::Value::Float).collect()),
                ));
            }
            invalid.push((key, toml::Value::String("[0, 1, 0]".into())));
            invalid.push((key, toml::Value::Integer(1)));
            invalid.push((
                key,
                toml::Value::Array(vec![
                    toml::Value::Integer(1),
                    toml::Value::Integer(0),
                    toml::Value::Integer(0),
                    toml::Value::String("must not be discarded".into()),
                ]),
            ));
            invalid.push((
                key,
                toml::Value::Array(vec![
                    toml::Value::Integer(1),
                    toml::Value::String("0".into()),
                    toml::Value::Integer(0),
                ]),
            ));
        }
        for (key, bad) in invalid {
            let mut table = original.clone();
            table
                .get_mut("behavior")
                .unwrap()
                .as_table_mut()
                .unwrap()
                .insert(key.into(), bad.clone());
            std::fs::write(&path, toml::to_string(&table).unwrap()).unwrap();
            assert!(
                Config::load_from_file(&path).is_err(),
                "accepted {key}={bad}"
            );
            if let Ok(diagnostics) = Config::validate_config_file(&path) {
                assert!(
                    diagnostics.issues().iter().any(|issue| {
                        issue.path == format!("behavior.{key}")
                            && issue.level == ConfigDiagnosticLevel::Error
                    }),
                    "{diagnostics}"
                );
            }
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn earth_moon_schema_defaults_and_hot_updates_roundtrip() {
        let mut table: toml::Table =
            toml::from_str(&toml::to_string(&Config::default().inner).unwrap()).unwrap();
        let behavior = table.get_mut("behavior").unwrap().as_table_mut().unwrap();
        for key in [
            "wallpaper_moon_texture",
            "wallpaper_astronomy_bodies",
            "wallpaper_earth_rotation_minutes",
            "wallpaper_moon_rotation_minutes",
            "wallpaper_astronomy_timezone",
        ] {
            behavior.remove(key);
        }
        let legacy: TomlConfig = toml::from_str(&toml::to_string(&table).unwrap()).unwrap();
        assert!(legacy.behavior.wallpaper_moon_texture.is_empty());
        assert!(legacy.behavior.wallpaper_astronomy_bodies.is_empty());
        assert_eq!(legacy.behavior.wallpaper_earth_rotation_minutes, 1440);
        assert_eq!(legacy.behavior.wallpaper_moon_rotation_minutes, 39343);
        assert_eq!(legacy.behavior.wallpaper_astronomy_timezone, "system");
        assert_eq!(legacy.behavior.wallpaper_astronomy_layout, "span");
        let mut config = Config {
            inner: legacy,
            legacy_edge_shell: None,
            gesture_policy_generation: super::next_gesture_policy_generation(),
        };
        config
            .set_values(&[
                (
                    "behavior.wallpaper_effect".into(),
                    serde_json::json!("astronomy"),
                ),
                (
                    "behavior.wallpaper_astronomy_layout".into(),
                    serde_json::json!("earth-moon"),
                ),
                (
                    "behavior.wallpaper_moon_texture".into(),
                    serde_json::json!("/walls/moon.jpg"),
                ),
                (
                    "behavior.wallpaper_astronomy_bodies".into(),
                    serde_json::json!({"DP-1":"earth", "HDMI-1":"moon"}),
                ),
                (
                    "behavior.wallpaper_earth_rotation_minutes".into(),
                    serde_json::json!(1),
                ),
                (
                    "behavior.wallpaper_moon_rotation_minutes".into(),
                    serde_json::json!(1440),
                ),
            ])
            .unwrap();
        let loaded: TomlConfig = toml::from_str(&toml::to_string(&config.inner).unwrap()).unwrap();
        assert_eq!(loaded.behavior.wallpaper_astronomy_layout, "earth-moon");
        assert_eq!(loaded.behavior.wallpaper_moon_texture, "/walls/moon.jpg");
        assert_eq!(loaded.behavior.wallpaper_astronomy_bodies["DP-1"], "earth");
        assert_eq!(loaded.behavior.wallpaper_astronomy_bodies["HDMI-1"], "moon");
        assert_eq!(loaded.behavior.wallpaper_earth_rotation_minutes, 1);
        assert_eq!(loaded.behavior.wallpaper_moon_rotation_minutes, 1440);
        assert!(config.diagnostics().is_empty());
    }

    #[test]
    fn earth_moon_period_boundaries_and_timezone_sources_roundtrip() {
        let mut config = Config::default();
        for minutes in [1, 20, 30, 1440, 1441, 39343, 525600] {
            for key in [
                "behavior.wallpaper_earth_rotation_minutes",
                "behavior.wallpaper_moon_rotation_minutes",
            ] {
                config.set_value(key, &serde_json::json!(minutes)).unwrap();
            }
            let loaded: TomlConfig =
                toml::from_str(&toml::to_string(&config.inner).unwrap()).unwrap();
            assert_eq!(loaded.behavior.wallpaper_earth_rotation_minutes, minutes);
            assert_eq!(loaded.behavior.wallpaper_moon_rotation_minutes, minutes);
            assert!(!config.diagnostics().has_errors());
        }
        for timezone in ["configured", "system"] {
            config
                .set_value(
                    "behavior.wallpaper_astronomy_timezone",
                    &serde_json::json!(timezone),
                )
                .unwrap();
            let loaded: TomlConfig =
                toml::from_str(&toml::to_string(&config.inner).unwrap()).unwrap();
            assert_eq!(loaded.behavior.wallpaper_astronomy_timezone, timezone);
            assert_eq!(loaded.behavior.wallpaper_timezone_offset_hours, 8);
            assert!(!config.diagnostics().has_errors());
        }
        // Explicit older artistic spin settings remain intact after loading.
        config
            .set_values(&[
                (
                    "behavior.wallpaper_earth_rotation_minutes".into(),
                    serde_json::json!(20),
                ),
                (
                    "behavior.wallpaper_moon_rotation_minutes".into(),
                    serde_json::json!(30),
                ),
            ])
            .unwrap();
        let loaded: TomlConfig = toml::from_str(&toml::to_string(&config.inner).unwrap()).unwrap();
        assert_eq!(loaded.behavior.wallpaper_earth_rotation_minutes, 20);
        assert_eq!(loaded.behavior.wallpaper_moon_rotation_minutes, 30);
    }

    #[test]
    fn earth_moon_invalid_updates_are_atomic_and_toml_is_validated() {
        let mut config = Config::default();
        let before = toml::to_string(&config.inner).unwrap();
        let oversized: std::collections::BTreeMap<String, String> = (0..129)
            .map(|i| (format!("DP-{i}"), "earth".into()))
            .collect();
        let mut invalid = vec![
            (
                "wallpaper_astronomy_bodies",
                serde_json::json!({"":"earth"}),
            ),
            (
                "wallpaper_astronomy_bodies",
                serde_json::json!({"DP-1":"mars"}),
            ),
            ("wallpaper_astronomy_bodies", serde_json::json!({"DP-1":1})),
            (
                "wallpaper_astronomy_bodies",
                serde_json::json!({"DP\u{0}-1":"earth"}),
            ),
            (
                "wallpaper_astronomy_bodies",
                serde_json::json!({"x".repeat(257):"earth"}),
            ),
            ("wallpaper_astronomy_bodies", serde_json::json!(oversized)),
            ("wallpaper_astronomy_bodies", serde_json::json!([])),
            ("wallpaper_moon_texture", serde_json::json!("bad\u{0}path")),
            (
                "wallpaper_moon_texture",
                serde_json::json!("x".repeat(super::MAX_WALLPAPER_ROTATION_PATH_BYTES + 1)),
            ),
        ];
        for key in [
            "wallpaper_earth_rotation_minutes",
            "wallpaper_moon_rotation_minutes",
        ] {
            for bad in [
                serde_json::json!(0),
                serde_json::json!(525601),
                serde_json::json!(-1),
                serde_json::json!(1.5),
                serde_json::json!(true),
                serde_json::json!("20"),
                serde_json::json!(u64::MAX),
            ] {
                invalid.push((key, bad));
            }
        }
        for bad in [
            serde_json::json!("local"),
            serde_json::json!(""),
            serde_json::json!("SYSTEM"),
            serde_json::json!(true),
            serde_json::json!(8),
            serde_json::json!([]),
        ] {
            invalid.push(("wallpaper_astronomy_timezone", bad));
        }
        for (key, bad) in invalid {
            let key = format!("behavior.{key}");
            assert!(
                config
                    .set_values(&[
                        (
                            "behavior.wallpaper_effect".into(),
                            serde_json::json!("astronomy")
                        ),
                        (key.clone(), bad.clone()),
                    ])
                    .is_err(),
                "accepted {key}={bad}"
            );
            assert_eq!(toml::to_string(&config.inner).unwrap(), before);
            // Exercise TOML type/semantic validation separately from hot updates.
            let mut raw = serde_json::to_value(&config.inner).unwrap();
            raw["behavior"][key.strip_prefix("behavior.").unwrap()] = bad;
            if let Ok(parsed) = serde_json::from_value::<TomlConfig>(raw) {
                let encoded = toml::to_string(&parsed).unwrap();
                let parsed: TomlConfig = toml::from_str(&encoded).unwrap();
                let invalid_config = Config {
                    inner: parsed,
                    legacy_edge_shell: None,
                    gesture_policy_generation: super::next_gesture_policy_generation(),
                };
                assert!(
                    invalid_config
                        .diagnostics()
                        .issues()
                        .iter()
                        .any(|issue| issue.path == key
                            && issue.level == ConfigDiagnosticLevel::Error),
                    "{key}"
                );
            }
        }
        // Both limits are inclusive and connector assignments can be cleared.
        let bounded: std::collections::BTreeMap<String, String> = (0..127)
            .map(|i| (format!("DP-{i}"), "moon".into()))
            .chain([("x".repeat(256), "earth".into())])
            .collect();
        config
            .set_value(
                "behavior.wallpaper_astronomy_bodies",
                &serde_json::json!(bounded),
            )
            .unwrap();
        config
            .set_value(
                "behavior.wallpaper_astronomy_bodies",
                &serde_json::json!({}),
            )
            .unwrap();
        assert!(config.behavior().wallpaper_astronomy_bodies.is_empty());
    }

    #[test]
    fn astronomy_layout_defaults_roundtrips_and_preserves_static_settings() {
        let mut config = Config::default();
        assert_eq!(config.behavior().wallpaper_astronomy_layout, "span");
        // Default-file generation serializes this same configuration.
        assert!(
            toml::to_string(&config.inner)
                .unwrap()
                .contains("wallpaper_astronomy_layout = \"span\"")
        );
        let static_mode = config.behavior().wallpaper_mode.clone();
        let static_path = config.behavior().wallpaper.clone();
        for layout in ["per-output", "span", "per-output"] {
            config
                .set_values(&[(
                    "behavior.wallpaper_astronomy_layout".into(),
                    serde_json::json!(layout),
                )])
                .unwrap();
            let loaded: TomlConfig =
                toml::from_str(&toml::to_string(&config.inner).unwrap()).unwrap();
            assert_eq!(loaded.behavior.wallpaper_astronomy_layout, layout);
            assert_eq!(loaded.behavior.wallpaper_mode, static_mode);
            assert_eq!(loaded.behavior.wallpaper, static_path);
        }
        let picked = config
            .with_picker_wallpaper("/walls/static.png", 100)
            .unwrap();
        assert_eq!(picked.behavior().wallpaper_astronomy_layout, "per-output");
        assert_eq!(picked.behavior().wallpaper_effect, "off");
        let enabled = picked
            .with_validated_value("behavior.wallpaper_effect", &serde_json::json!("astronomy"))
            .unwrap();
        assert_eq!(enabled.behavior().wallpaper_astronomy_layout, "per-output");
    }

    #[test]
    fn astronomy_layout_rejects_invalid_toml_and_hot_values_atomically() {
        let mut config = Config::default();
        for bad in [
            serde_json::json!("fill"),
            serde_json::json!("per_monitor"),
            serde_json::json!("SPAN"),
            serde_json::json!(""),
            serde_json::json!(false),
            serde_json::json!(1),
        ] {
            assert!(
                config
                    .set_values(&[
                        (
                            "behavior.wallpaper_effect".into(),
                            serde_json::json!("astronomy")
                        ),
                        ("behavior.wallpaper_astronomy_layout".into(), bad),
                    ])
                    .is_err()
            );
            assert_eq!(config.behavior().wallpaper_astronomy_layout, "span");
            assert_eq!(config.behavior().wallpaper_effect, "off");
        }
        config.inner.behavior.wallpaper_astronomy_layout = "fill".into();
        let loaded: TomlConfig = toml::from_str(&toml::to_string(&config.inner).unwrap()).unwrap();
        let loaded = Config {
            inner: loaded,
            legacy_edge_shell: None,
            gesture_policy_generation: super::next_gesture_policy_generation(),
        };
        assert!(
            loaded
                .diagnostics()
                .issues()
                .iter()
                .any(|issue| issue.path == "behavior.wallpaper_astronomy_layout"
                    && issue.level == ConfigDiagnosticLevel::Error)
        );
    }

    #[test]
    fn astronomy_timezone_is_bounded_hot_tunable_and_roundtrips() {
        let mut config = Config::default();
        for offset in [-12, 0, 8, 14] {
            config
                .set_value(
                    "behavior.wallpaper_timezone_offset_hours",
                    &serde_json::json!(offset),
                )
                .unwrap();
            assert_eq!(config.behavior().wallpaper_timezone_offset_hours, offset);
            let loaded: TomlConfig =
                toml::from_str(&toml::to_string(&config.inner).unwrap()).unwrap();
            assert_eq!(loaded.behavior.wallpaper_timezone_offset_hours, offset);
        }
        for bad in [
            serde_json::json!(-13),
            serde_json::json!(15),
            serde_json::json!(8.5),
            serde_json::json!("8"),
        ] {
            assert!(
                config
                    .set_value("behavior.wallpaper_timezone_offset_hours", &bad)
                    .is_err()
            );
            assert_eq!(config.behavior().wallpaper_timezone_offset_hours, 14);
        }
        config.inner.behavior.wallpaper_timezone_offset_hours = 15;
        assert!(config.diagnostics().issues().iter().any(|issue| issue.path
            == "behavior.wallpaper_timezone_offset_hours"
            && issue.level == ConfigDiagnosticLevel::Error));
    }

    #[test]
    fn astronomy_validation_rejects_bad_effect_and_texture_atomically() {
        let mut config = Config::default();
        for value in [serde_json::json!("earth"), serde_json::json!(true)] {
            assert!(
                config
                    .set_value("behavior.wallpaper_effect", &value)
                    .is_err()
            );
            assert_eq!(config.behavior().wallpaper_effect, "off");
        }
        for value in [
            serde_json::json!("bad\0.jpg"),
            serde_json::json!(true),
            serde_json::json!("x".repeat(super::MAX_WALLPAPER_ROTATION_PATH_BYTES + 1)),
        ] {
            assert!(
                config
                    .set_values(&[
                        (
                            "behavior.wallpaper_effect".into(),
                            serde_json::json!("astronomy")
                        ),
                        ("behavior.wallpaper_earth_texture".into(), value),
                    ])
                    .is_err()
            );
            assert_eq!(config.behavior().wallpaper_effect, "off");
        }
        config.inner.behavior.wallpaper_effect = "unknown".into();
        config.inner.behavior.wallpaper_earth_texture = "bad\0.jpg".into();
        let diagnostics = config.diagnostics();
        for path in [
            "behavior.wallpaper_effect",
            "behavior.wallpaper_earth_texture",
        ] {
            assert!(
                diagnostics
                    .issues()
                    .iter()
                    .any(|issue| issue.level == ConfigDiagnosticLevel::Error && issue.path == path)
            );
        }
    }

    #[test]
    fn wallpaper_rotation_schema_defaults_for_legacy_and_roundtrips_daily() {
        let mut table: toml::Table =
            toml::from_str(&toml::to_string(&Config::default().inner).unwrap()).unwrap();
        let behavior = table.get_mut("behavior").unwrap().as_table_mut().unwrap();
        behavior.remove("wallpaper_rotation");
        behavior.remove("wallpaper_rotation_paths");
        behavior.remove("wallpaper_heic_day_minutes");
        let legacy: TomlConfig = toml::from_str(&toml::to_string(&table).unwrap()).unwrap();
        assert_eq!(legacy.behavior.wallpaper_rotation, "off");
        assert_eq!(legacy.behavior.wallpaper_heic_day_minutes, 1440);
        assert!(legacy.behavior.wallpaper_rotation_paths.is_empty());

        let mut config = Config {
            inner: legacy,
            legacy_edge_shell: None,
            gesture_policy_generation: super::next_gesture_policy_generation(),
        };
        config.inner.behavior.wallpaper_rotation = "daily".into();
        config.inner.behavior.wallpaper_heic_day_minutes = 60;
        config.inner.behavior.wallpaper_rotation_paths =
            vec!["/walls/01.png".into(), "/walls/02.png".into()];
        let loaded: TomlConfig = toml::from_str(&toml::to_string(&config.inner).unwrap()).unwrap();
        assert_eq!(loaded.behavior.wallpaper_rotation, "daily");
        assert_eq!(loaded.behavior.wallpaper_heic_day_minutes, 60);
        assert_eq!(
            loaded.behavior.wallpaper_rotation_paths,
            config.behavior().wallpaper_rotation_paths
        );
        assert!(!config.diagnostics().has_errors());
    }

    #[test]
    fn wallpaper_rotation_diagnostics_reject_invalid_modes_and_collections() {
        let mut config = Config::default();
        config.inner.behavior.wallpaper_rotation = "weekly".into();
        assert!(
            config
                .diagnostics()
                .issues()
                .iter()
                .any(|issue| issue.level == ConfigDiagnosticLevel::Error
                    && issue.path == "behavior.wallpaper_rotation")
        );
        config.inner.behavior.wallpaper_rotation = "daily".into();
        for paths in [
            Vec::new(),
            vec!["".into()],
            vec![" \t".into()],
            vec!["/walls/bad\0.png".into()],
            vec!["/walls/a.png".into(), "/walls/a.png".into()],
            vec!["x".repeat(super::MAX_WALLPAPER_ROTATION_PATH_BYTES + 1)],
            (0..=super::MAX_WALLPAPER_ROTATION_PATHS)
                .map(|i| format!("/walls/{i}.png"))
                .collect(),
        ] {
            config.inner.behavior.wallpaper_rotation_paths = paths;
            assert!(
                config
                    .diagnostics()
                    .issues()
                    .iter()
                    .any(|issue| issue.level == ConfigDiagnosticLevel::Error
                        && issue.path.starts_with("behavior.wallpaper_rotation_paths"))
            );
        }
        config.inner.behavior.wallpaper_rotation_paths = (0..super::MAX_WALLPAPER_ROTATION_PATHS)
            .map(|i| format!("/walls/{i}.png"))
            .collect();
        assert!(!config.diagnostics().has_errors());
        config.inner.behavior.wallpaper_rotation_paths =
            vec!["x".repeat(super::MAX_WALLPAPER_ROTATION_PATH_BYTES)];
        assert!(!config.diagnostics().has_errors());
    }

    #[test]
    fn wallpaper_picker_replaces_today_without_disabling_tomorrows_rotation() {
        use crate::backend::compositor_common::wallpaper::resolve_wallpaper_for_tag_at;
        let mut config = Config::default();
        config.inner.behavior.wallpaper = "/walls/static.png".into();
        config.inner.behavior.wallpaper_rotation = "daily".into();
        config.inner.behavior.wallpaper_rotation_paths =
            vec!["/walls/a.png".into(), "/walls/b.png".into()];
        let picked = config
            .with_picker_wallpaper("/walls/picked.png", 100)
            .unwrap();
        assert_eq!(picked.behavior().wallpaper_rotation, "daily");
        for monitor in [0, 1] {
            assert_eq!(
                resolve_wallpaper_for_tag_at(picked.behavior(), monitor, 1, 100).0,
                "/walls/picked.png"
            );
            assert_eq!(
                resolve_wallpaper_for_tag_at(picked.behavior(), monitor, 1, 101),
                resolve_wallpaper_for_tag_at(config.behavior(), monitor, 1, 101)
            );
        }
        assert_eq!(picked.behavior().wallpaper, config.behavior().wallpaper);
        assert_eq!(
            picked.behavior().wallpaper_rotation_paths,
            config.behavior().wallpaper_rotation_paths
        );
    }

    #[test]
    fn wallpaper_picker_runtime_choice_is_not_persisted_and_latest_pick_wins() {
        use crate::backend::compositor_common::wallpaper::resolve_wallpaper_for_tag_at;
        let mut config = Config::default();
        config.inner.behavior.wallpaper_rotation = "daily".into();
        config.inner.behavior.wallpaper_rotation_paths = vec!["/walls/day.png".into()];
        let picked = config
            .with_picker_wallpaper("/walls/one.png", 100)
            .unwrap()
            .with_picker_wallpaper("/walls/two.png", 100)
            .unwrap();
        assert_eq!(
            resolve_wallpaper_for_tag_at(picked.behavior(), 0, 1, 100).0,
            "/walls/two.png"
        );
        assert_eq!(
            serde_json::to_value(&picked.inner).unwrap(),
            serde_json::to_value(&config.inner).unwrap()
        );
        let serialized = toml::to_string(&picked.inner).unwrap();
        assert!(!serialized.contains("wallpaper_daily_pick"));
        assert!(!serialized.contains("/walls/two.png"));
        let reloaded = Config {
            inner: toml::from_str(&serialized).unwrap(),
            legacy_edge_shell: None,
            gesture_policy_generation: super::next_gesture_policy_generation(),
        };
        assert!(reloaded.behavior().wallpaper_daily_pick.is_none());
        assert_eq!(
            resolve_wallpaper_for_tag_at(reloaded.behavior(), 0, 1, 100).0,
            "/walls/day.png"
        );
        let mut expired = picked.clone();
        assert!(!expired.expire_picker_wallpaper(100));
        assert!(expired.expire_picker_wallpaper(101));
        assert_eq!(
            resolve_wallpaper_for_tag_at(expired.behavior(), 0, 1, 100).0,
            "/walls/day.png"
        );
        assert!(!expired.expire_picker_wallpaper(100));
        let mut disabled = picked;
        disabled
            .set_value("behavior.wallpaper_rotation", &serde_json::json!("off"))
            .unwrap();
        disabled
            .set_value("behavior.wallpaper_rotation", &serde_json::json!("daily"))
            .unwrap();
        assert_eq!(
            resolve_wallpaper_for_tag_at(disabled.behavior(), 0, 1, 100).0,
            "/walls/day.png"
        );
    }

    #[test]
    fn wallpaper_picker_keeps_static_selection_and_empty_catalog_behavior() {
        for rotation in ["off", "daily"] {
            let mut config = Config::default();
            config.inner.behavior.wallpaper_rotation = rotation.into();
            config.inner.behavior.wallpaper_rotation_paths.clear();
            let picked = config
                .with_picker_wallpaper("/walls/static-pick.png", 100)
                .unwrap();
            assert_eq!(picked.behavior().wallpaper, "/walls/static-pick.png");
            assert_eq!(picked.behavior().wallpaper_rotation, rotation);
            assert!(picked.behavior().wallpaper_daily_pick.is_none());
        }
    }

    #[test]
    fn wallpaper_picker_daily_choice_preserves_explicit_static_overrides() {
        use crate::backend::compositor_common::wallpaper::resolve_wallpaper_for_tag_at;
        let mut config = Config::default();
        config.inner.behavior.wallpaper_rotation = "daily".into();
        config.inner.behavior.wallpaper_rotation_paths = vec!["/walls/day.png".into()];
        config.inner.behavior.wallpaper_mode = "fill".into();
        config.inner.behavior.wallpaper_monitors = vec![
            WallpaperMonitorConfig {
                monitor: 1,
                path: "/walls/monitor.png".into(),
                mode: "fit".into(),
            },
            WallpaperMonitorConfig {
                monitor: 2,
                path: String::new(),
                mode: "center".into(),
            },
        ];
        config.inner.behavior.wallpaper_tags = vec![WallpaperTagConfig {
            monitor: -1,
            tag: 2,
            path: "/walls/tag.png".into(),
            mode: String::new(),
        }];
        let picked = config
            .with_picker_wallpaper("/walls/picked.png", 100)
            .unwrap();
        assert_eq!(
            resolve_wallpaper_for_tag_at(picked.behavior(), 0, 1, 100),
            ("/walls/picked.png", "fill")
        );
        assert_eq!(
            resolve_wallpaper_for_tag_at(picked.behavior(), 1, 1, 100),
            ("/walls/monitor.png", "fit")
        );
        assert_eq!(
            resolve_wallpaper_for_tag_at(picked.behavior(), 2, 1, 100),
            ("/walls/picked.png", "center")
        );
        assert_eq!(
            resolve_wallpaper_for_tag_at(picked.behavior(), 1, 4, 100),
            ("/walls/tag.png", "fill")
        );
        assert_eq!(
            crate::jwm::features::wallpaper::picker_current_at(picked.behavior(), 4, 100),
            "/walls/picked.png",
            "the picker marks the manual choice even when tag rules override its first output"
        );
        for monitor in 0..3 {
            assert_eq!(
                resolve_wallpaper_for_tag_at(picked.behavior(), monitor, 4, 101),
                ("/walls/day.png", "fill")
            );
        }
        assert_eq!(
            serde_json::to_value(&picked.inner).unwrap(),
            serde_json::to_value(&config.inner).unwrap()
        );
    }

    #[test]
    fn wallpaper_rotation_hot_batch_is_atomic_and_preserves_static_settings() {
        let mut config = Config::default();
        config.inner.behavior.wallpaper = "/walls/static.png".into();
        config.inner.behavior.wallpaper_monitors = vec![WallpaperMonitorConfig {
            monitor: 0,
            path: "/walls/static-monitor.png".into(),
            mode: "fit".into(),
        }];
        config.inner.behavior.wallpaper_tags = vec![WallpaperTagConfig {
            tag: 1,
            monitor: -1,
            path: "/walls/static-tag.png".into(),
            mode: "fill".into(),
        }];
        config
            .set_values(&[
                (
                    "behavior.wallpaper_rotation".into(),
                    serde_json::json!("daily"),
                ),
                (
                    "behavior.wallpaper_rotation_paths".into(),
                    serde_json::json!(["/walls/01.png", "/walls/02.png"]),
                ),
            ])
            .unwrap();
        let before = toml::to_string(&config.inner).unwrap();
        for value in [
            serde_json::json!([]),
            serde_json::json!(["/walls/01.png", "/walls/01.png"]),
            serde_json::json!(["/walls/01.png", 7]),
            serde_json::json!(["x".repeat(super::MAX_WALLPAPER_ROTATION_PATH_BYTES + 1)]),
            serde_json::json!(
                (0..=super::MAX_WALLPAPER_ROTATION_PATHS)
                    .map(|i| format!("/walls/{i}.png"))
                    .collect::<Vec<_>>()
            ),
        ] {
            assert!(
                config
                    .set_values(&[("behavior.wallpaper_rotation_paths".into(), value)])
                    .is_err()
            );
            assert_eq!(toml::to_string(&config.inner).unwrap(), before);
        }
        assert!(
            config
                .set_values(&[(
                    "behavior.wallpaper_rotation".into(),
                    serde_json::json!("weekly")
                )])
                .is_err()
        );
        assert_eq!(toml::to_string(&config.inner).unwrap(), before);
        config
            .set_values(&[
                (
                    "behavior.wallpaper_rotation".into(),
                    serde_json::json!("off"),
                ),
                (
                    "behavior.wallpaper_rotation_paths".into(),
                    serde_json::json!([]),
                ),
            ])
            .unwrap();
        assert_eq!(config.behavior().wallpaper, "/walls/static.png");
        assert_eq!(
            config.behavior().wallpaper_monitors[0].path,
            "/walls/static-monitor.png"
        );
        assert_eq!(
            config.behavior().wallpaper_tags[0].path,
            "/walls/static-tag.png"
        );
    }

    #[test]
    fn compiled_chord_timeout_is_bounded_and_reports_excessive_values() {
        let mut config = Config::default();
        config.inner.keybindings.chord.leader_key = "space".into();

        for (configured, expected) in [
            (0, super::MIN_CHORD_TIMEOUT_MS),
            (1_500, 1_500),
            (u64::MAX, super::MAX_CHORD_TIMEOUT_MS),
        ] {
            config.inner.keybindings.chord.timeout_ms = configured;
            assert_eq!(
                config.compile_chord().unwrap().timeout,
                std::time::Duration::from_millis(expected)
            );
        }

        let diagnostics = config.diagnostics();
        assert!(diagnostics.issues().iter().any(|issue| {
            issue.path == "keybindings.chord.timeout_ms"
                && issue
                    .message
                    .contains("exceeds the runtime chord timeout limit")
        }));
    }

    #[test]
    fn scene_linear_render_path_requires_both_config_gates() {
        assert!(!scene_linear_render_path_requested(false, false));
        assert!(!scene_linear_render_path_requested(false, true));
        assert!(!scene_linear_render_path_requested(true, false));
        assert!(scene_linear_render_path_requested(true, true));
    }

    #[test]
    fn no_argument_bindings_may_omit_the_placeholder_argument() {
        let key: KeyConfig = toml::from_str(
            r#"
                modifier = ["Mod1"]
                key = "q"
                function = "quit"
            "#,
        )
        .unwrap();
        assert!(matches!(key.argument, ArgumentConfig::Int(0)));

        let button: ButtonConfig = toml::from_str(
            r#"
                click_type = "ClkClientWin"
                modifier = []
                button = 1
                function = "movemouse"
            "#,
        )
        .unwrap();
        assert!(matches!(button.argument, ArgumentConfig::Int(0)));
    }

    #[test]
    fn generated_legacy_terminal_commands_migrate_without_rewriting_other_arguments() {
        let migrated = migrate_legacy_terminal_argument(
            "spawn",
            crate::jwm::WMArgEnum::StringVec(vec!["jterm4".into(), "--profile".into()]),
        );
        assert_eq!(
            migrated,
            crate::jwm::WMArgEnum::StringVec(vec!["frost".into(), "--profile".into()])
        );

        let scratchpad = migrate_legacy_terminal_argument(
            "togglescratchpad",
            crate::jwm::WMArgEnum::StringVec(vec![
                "term".into(),
                "jterm1".into(),
                "--safe-mode".into(),
            ]),
        );
        assert_eq!(
            scratchpad,
            crate::jwm::WMArgEnum::StringVec(vec![
                "term".into(),
                "forge".into(),
                "--safe-mode".into(),
            ])
        );

        let explicit_path = crate::jwm::WMArgEnum::StringVec(vec!["/opt/jterm4".into()]);
        assert_eq!(
            migrate_legacy_terminal_argument("spawn", explicit_path.clone()),
            explicit_path
        );
    }

    #[test]
    fn terminal_override_parsing_preserves_safe_argv_boundaries() {
        use std::ffi::OsStr;

        assert_eq!(parse_terminal_override(None), Ok(None));
        assert_eq!(parse_terminal_override(Some(OsStr::new("   "))), Ok(None));
        assert_eq!(
            parse_terminal_override(Some(OsStr::new("\"\" --profile tools"))),
            Err("command program is empty".into())
        );
        assert!(parse_terminal_override(Some(OsStr::new("'   '"))).is_err());
        assert_eq!(
            parse_terminal_override(Some(OsStr::new("custom-terminal --profile 'Focused work'"))),
            Ok(Some(vec![
                "custom-terminal".into(),
                "--profile".into(),
                "Focused work".into(),
            ]))
        );
        assert!(parse_terminal_override(Some(OsStr::new("terminal 'unfinished"))).is_err());
    }

    #[test]
    fn terminal_execution_prefix_uses_declared_capabilities() {
        assert_eq!(
            configured_terminal_execution_prefix(vec!["gnome-terminal".into()]),
            Some(vec!["gnome-terminal".into(), "--".into()])
        );
        assert_eq!(
            configured_terminal_execution_prefix(vec!["terminator".into()]),
            Some(vec!["terminator".into(), "-x".into()])
        );
        assert_eq!(
            configured_terminal_execution_prefix(vec!["frost".into()]),
            None
        );
        assert_eq!(
            configured_terminal_execution_prefix(vec![
                "custom-terminal".into(),
                "--profile".into(),
                "work".into(),
            ]),
            Some(vec![
                "custom-terminal".into(),
                "--profile".into(),
                "work".into(),
                "-e".into(),
            ])
        );
    }

    #[test]
    fn scratchpad_override_rejects_known_pid_unstable_terminals() {
        assert_eq!(
            configured_scratchpad_terminal(vec!["gnome-terminal".into()]),
            None
        );
        assert_eq!(
            configured_scratchpad_terminal(vec!["frost".into(), "--profile".into()]),
            Some(vec!["frost".into(), "--profile".into()])
        );
        assert_eq!(
            configured_scratchpad_terminal(vec!["custom-terminal".into(), "--safe".into()]),
            Some(vec!["custom-terminal".into(), "--safe".into()])
        );
    }

    #[test]
    fn string_spawn_bindings_are_parsed_as_argv_instead_of_one_program_name() {
        let config = Config::default();
        let binding = KeyConfig {
            modifier: vec!["Mod1".into()],
            key: "F8".into(),
            function: "spawn".into(),
            argument: ArgumentConfig::String("custom-terminal --profile 'Focused work'".into()),
        };
        let runtime = config.convert_key_config(&binding).expect("valid binding");
        assert_eq!(
            runtime.arg,
            crate::jwm::WMArgEnum::StringVec(vec![
                "custom-terminal".into(),
                "--profile".into(),
                "Focused work".into(),
            ])
        );

        let button = ButtonConfig {
            click_type: "ClkRootWin".into(),
            modifier: vec![],
            button: 3,
            function: "spawn".into(),
            argument: ArgumentConfig::String("launcher --label 'Mouse menu'".into()),
        };
        let runtime = config
            .convert_button_config(&button)
            .expect("valid button binding");
        assert_eq!(
            runtime.arg,
            crate::jwm::WMArgEnum::StringVec(vec![
                "launcher".into(),
                "--label".into(),
                "Mouse menu".into(),
            ])
        );

        let mut malformed = binding;
        malformed.argument = ArgumentConfig::String("terminal 'unfinished".into());
        assert!(config.convert_key_config(&malformed).is_none());
        let mut malformed_config = Config::default();
        malformed_config.inner.keybindings.keys = vec![malformed];
        assert!(malformed_config.diagnostics().has_errors());
    }

    #[test]
    fn compositor_api_defaults_to_egl() {
        let config = Config::default();
        assert_eq!(config.behavior().compositor_api, "egl");

        // Existing configs created before compositor_api was introduced use
        // the same serde default when the field is absent.
        let serialized = toml::to_string(&config.inner).unwrap();
        let without_api = serialized
            .lines()
            .filter(|line| !line.starts_with("compositor_api ="))
            .collect::<Vec<_>>()
            .join("\n");
        let parsed: TomlConfig = toml::from_str(&without_api).unwrap();
        assert_eq!(parsed.behavior.compositor_api, "egl");
    }

    #[test]
    fn screenshot_freeze_defaults_on_and_old_configs_remain_compatible() {
        let config = Config::default();
        assert!(config.behavior().screenshot_freeze_enabled);

        let serialized = toml::to_string(&config.inner).unwrap();
        assert!(serialized.contains("screenshot_freeze_enabled = true"));
        let without_freeze_setting = serialized
            .lines()
            .filter(|line| !line.trim_start().starts_with("screenshot_freeze_enabled"))
            .collect::<Vec<_>>()
            .join("\n");
        let parsed: TomlConfig = toml::from_str(&without_freeze_setting).unwrap();
        assert!(parsed.behavior.screenshot_freeze_enabled);
    }

    #[test]
    fn waterlily_has_no_default_shortcuts_but_actions_remain_bindable() {
        let config = Config::default();
        for function in [
            "toggle_waterlily",
            "waterlily_case",
            "waterlily_palette",
            "toggle_slime",
        ] {
            assert!(config.parse_function(function).is_some(), "{function}");
            assert!(
                !config
                    .key_configs()
                    .iter()
                    .any(|key| key.function == function),
                "{function} should be an explicit opt-in binding"
            );
        }

        let canonical = config.parse_function("toggle_waterlily").unwrap();
        let deprecated = config.parse_function("toggle_slime").unwrap();
        assert!(std::ptr::fn_addr_eq(canonical, deprecated));
    }

    #[test]
    fn ergonomic_defaults_compile_capture_and_window_state_families() {
        use crate::jwm::{Jwm, WMFuncType};

        let config = Config::default();
        let bindings = config.get_keys();
        for (name, modifiers, function) in [
            ("Print", Mods::NONE, Jwm::take_screenshot as WMFuncType),
            ("Print", Mods::SHIFT, Jwm::take_screenshot_fullscreen),
            ("Print", Mods::CONTROL, Jwm::toggle_recording),
            (
                "Print",
                Mods::CONTROL | Mods::SHIFT,
                Jwm::adjust_recording_region,
            ),
            ("space", Mods::ALT | Mods::CONTROL, Jwm::togglefloating),
            ("p", Mods::ALT | Mods::CONTROL, Jwm::toggle_spawn_placement),
            ("Return", Mods::ALT | Mods::CONTROL, Jwm::togglemaximize),
            ("F10", Mods::ALT | Mods::SHIFT, Jwm::bluetooth_picker),
            (
                "comma",
                Mods::ALT | Mods::CONTROL | Mods::SHIFT,
                Jwm::swapmon,
            ),
            (
                "period",
                Mods::ALT | Mods::CONTROL | Mods::SHIFT,
                Jwm::swapmon,
            ),
            (
                "m",
                Mods::ALT | Mods::CONTROL | Mods::SHIFT,
                Jwm::music_player,
            ),
            (
                "v",
                Mods::ALT | Mods::CONTROL | Mods::SHIFT,
                Jwm::video_player,
            ),
        ] {
            let keysym = config.parse_keysym(name).expect("supported default keysym");
            let matches: Vec<_> = bindings
                .iter()
                .filter(|binding| binding.mask == modifiers && binding.key_sym == keysym)
                .collect();
            assert_eq!(matches.len(), 1, "{modifiers:?}+{name}");
            assert!(
                matches[0]
                    .func_opt
                    .is_some_and(|f| std::ptr::fn_addr_eq(f, function))
            );
            assert!(
                !matches[0].repeatable,
                "toggles must require physical presses"
            );
        }
    }

    #[test]
    fn ergonomic_defaults_are_unique_and_reserve_session_exit_for_the_menu() {
        let config = Config::default();
        let mut shortcuts = std::collections::HashSet::new();
        for binding in config.get_keys() {
            assert!(
                shortcuts.insert((binding.mask.bits(), binding.key_sym)),
                "duplicate runtime shortcut: {:?}+{}",
                binding.mask,
                binding.key_sym
            );
            assert!(
                !(binding.mask.contains(Mods::ALT | Mods::CONTROL)
                    && (super::k::KEY_F1..=super::k::KEY_F12).contains(&binding.key_sym)),
                "Ctrl+Alt+Fn belongs to X11 VT switching"
            );
        }
        assert!(
            !config
                .key_configs()
                .iter()
                .any(|key| key.function == "quit")
        );
        assert!(
            config
                .key_configs()
                .iter()
                .any(|key| key.function == "session_menu"
                    && key.key == "Escape"
                    && config.parse_modifiers(&key.modifier) == (Mods::ALT | Mods::SHIFT))
        );
        let diagnostics = config.diagnostics();
        assert!(!diagnostics.has_errors(), "{diagnostics}");
        assert!(
            !diagnostics
                .issues()
                .iter()
                .any(|issue| issue.message.contains("unreachable")),
            "{diagnostics}"
        );
    }

    #[cfg(feature = "remote-x11")]
    #[test]
    fn remote_control_fallback_keeps_explicit_bindings_and_leaders() {
        let mut config = Config::default();
        let wayland = |config: &Config| {
            config.remote_control_fallback_keys_for(super::BackendFamily::Wayland)
        };
        assert_eq!(
            wayland(&config).len(),
            usize::from(cfg!(feature = "remote-wayland"))
        );
        let fallback = config.remote_control_fallback_keys().pop().unwrap();
        assert_eq!(fallback.modifier, ["Mod4"]);
        assert_eq!(fallback.key, "r");
        let has_hub = |cfg: &Config| {
            cfg.get_keys()
                .iter()
                .filter(|key| {
                    key.func_opt.is_some_and(|action| {
                        std::ptr::fn_addr_eq(
                            action,
                            crate::jwm::Jwm::remote_control as crate::jwm::types::WMFuncType,
                        )
                    })
                })
                .count()
        };
        assert_eq!(has_hub(&config), 1);
        let mut custom = fallback.clone();
        custom.modifier = vec!["Super".into(), "CapsLock".into()];
        custom.function = "spawn".into();
        custom.argument = ArgumentConfig::StringVec(vec![
            "jwm-remote".into(),
            "connect".into(),
            "--toggle".into(),
        ]);
        config.inner.keybindings.keys.push(custom.clone());
        assert_eq!(has_hub(&config), 0);
        assert!(wayland(&config).is_empty());
        config.inner.keybindings.keys.pop();
        custom.key = "F9".into();
        custom.argument = ArgumentConfig::StringVec(vec![
            "/usr/local/bin/jwm-remote".into(),
            "--notify".into(),
            "pick".into(),
        ]);
        config.inner.keybindings.keys.push(custom);
        assert_eq!(has_hub(&config), 0);
        assert!(wayland(&config).is_empty());
        config.inner.keybindings.keys.pop();
        config.inner.keybindings.chord.leader_modifier = fallback.modifier.clone();
        config.inner.keybindings.chord.leader_key = fallback.key.clone();
        assert_eq!(has_hub(&config), 0);
        assert!(wayland(&config).is_empty());
        config.inner.keybindings.chord.leader_key = "F9".into();
        config.inner.keybindings.chord.bindings = vec![fallback];
        assert_eq!(has_hub(&config), 0);
    }

    #[test]
    fn legacy_sidebar_mode_fallback_respects_custom_actions_helper_and_chords() {
        let mut config = Config::default();
        config
            .inner
            .keybindings
            .keys
            .retain(|key| key.function != "toggle_desktop_shell_mode");
        let count_native = |config: &Config| {
            config
                .get_keys()
                .iter()
                .filter(|binding| {
                    binding.func_opt.is_some_and(|action| {
                        std::ptr::fn_addr_eq(
                            action,
                            crate::jwm::Jwm::toggle_desktop_shell_mode
                                as crate::jwm::types::WMFuncType,
                        )
                    })
                })
                .count()
        };
        assert_eq!(config.desktop_shell_mode_fallback_keys().len(), 1);
        assert_eq!(count_native(&config), 1);
        let fallback = Config::default_desktop_shell_mode_key();
        let mut helper = fallback.clone();
        helper.modifier = vec!["Shift".into(), "Mod4".into(), "CapsLock".into()];
        helper.function = "spawn".into();
        helper.argument = ArgumentConfig::StringVec(vec!["jwm-toggle-sidebar-mode".into()]);
        config.inner.keybindings.keys.push(helper);
        assert!(
            config.desktop_shell_mode_fallback_keys().is_empty(),
            "an explicit compatibility helper owns this chord"
        );
        assert_eq!(count_native(&config), 0);
        config.inner.keybindings.keys.pop();
        let mut custom = fallback.clone();
        custom.key = "F9".into();
        config.inner.keybindings.keys.push(custom);
        assert!(
            config.desktop_shell_mode_fallback_keys().is_empty(),
            "an explicit action on another key wins"
        );
        assert_eq!(count_native(&config), 1);
        config.inner.keybindings.keys.pop();
        config.inner.keybindings.chord.leader_modifier = fallback.modifier.clone();
        config.inner.keybindings.chord.leader_key = fallback.key.clone();
        assert!(config.desktop_shell_mode_fallback_keys().is_empty());
        config.inner.keybindings.chord.leader_key = "F8".into();
        config.inner.keybindings.chord.bindings = vec![fallback];
        assert!(
            config.desktop_shell_mode_fallback_keys().is_empty(),
            "a valid chord already binds the action"
        );
    }

    #[test]
    fn desktop_shell_toggle_has_an_unambiguous_default_binding() {
        let config = Config::default();
        let binding = config
            .inner
            .keybindings
            .keys
            .iter()
            .find(|key| key.function == "toggle_desktop_shell_mode")
            .expect("sidebar mode shortcut");
        assert_eq!(binding.key, "b");
        assert_eq!(binding.modifier, ["Mod4", "Shift"]);
        let converted = config.convert_key_config(binding).unwrap();
        assert!(std::ptr::fn_addr_eq(
            converted.func_opt.unwrap(),
            crate::jwm::Jwm::toggle_desktop_shell_mode as crate::jwm::types::WMFuncType
        ));
        assert_eq!(
            config
                .inner
                .keybindings
                .keys
                .iter()
                .filter(|key| key.key == binding.key && key.modifier == binding.modifier)
                .count(),
            1
        );
    }

    #[test]
    fn existing_explicit_shortcuts_survive_the_ergonomic_default_update() {
        let path = temporary_config_path("explicit-ergonomic-bindings");
        let mut config = Config::default();
        let legacy_keys: Vec<_> = [
            ("F11", vec!["Mod1", "Shift"], "toggle_waterlily"),
            ("F10", vec!["Mod1", "Shift"], "waterlily_case"),
            ("F9", vec!["Mod1", "Shift"], "waterlily_palette"),
            ("b", vec!["Mod1", "Control", "Shift"], "bluetooth_picker"),
            (
                "r",
                vec!["Mod1", "Control", "Shift"],
                "adjust_recording_region",
            ),
            ("q", vec!["Mod1", "Shift"], "quit"),
        ]
        .into_iter()
        .map(|(key, modifier, function)| KeyConfig {
            key: key.into(),
            modifier: modifier.into_iter().map(str::to_string).collect(),
            function: function.into(),
            argument: if matches!(function, "waterlily_case" | "waterlily_palette") {
                ArgumentConfig::StringVec(vec!["next".into()])
            } else {
                ArgumentConfig::Int(0)
            },
        })
        .collect();
        config.inner.keybindings.keys = legacy_keys.clone();
        config.save_to_file(&path).unwrap();
        let before = std::fs::read(&path).unwrap();
        let loaded = Config::load_from_file(&path).unwrap();
        let bindings = loaded.get_keys();
        for key in legacy_keys {
            let expected = config.convert_key_config(&key).unwrap();
            let actual = bindings
                .iter()
                .find(|binding| {
                    binding.mask == expected.mask && binding.key_sym == expected.key_sym
                })
                .expect("explicit shortcut retained");
            assert!(std::ptr::fn_addr_eq(
                actual.func_opt.unwrap(),
                expected.func_opt.unwrap()
            ));
            assert_eq!(actual.arg, expected.arg);
        }
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn snap_window_is_bindable_and_converts_a_direction_string() {
        let config = Config::default();
        assert!(config.parse_function("snap_window").is_some());

        let key = config
            .convert_key_config(&KeyConfig {
                modifier: vec!["Mod1".into(), "Shift".into()],
                key: "Left".into(),
                function: "snap_window".into(),
                argument: ArgumentConfig::String("left".into()),
            })
            .expect("snap_window binding should convert");
        assert_eq!(key.mask, Mods::ALT | Mods::SHIFT);
        assert_eq!(
            key.arg,
            crate::jwm::WMArgEnum::StringVec(vec!["left".to_string()])
        );

        // A corner quarter flows through the same parse_function arm and the
        // same string conversion — no snap_window-specific plumbing needed.
        let key = config
            .convert_key_config(&KeyConfig {
                modifier: vec!["Mod1".into(), "Shift".into()],
                key: "Home".into(),
                function: "snap_window".into(),
                argument: ArgumentConfig::String("top-left".into()),
            })
            .expect("snap_window quarter binding should convert");
        assert_eq!(
            key.arg,
            crate::jwm::WMArgEnum::StringVec(vec!["top-left".to_string()])
        );
    }

    #[test]
    fn togglemaximize_is_bindable() {
        let config = Config::default();
        assert!(config.parse_function("togglemaximize").is_some());

        let key = config
            .convert_key_config(&KeyConfig {
                modifier: vec!["Mod1".into()],
                key: "x".into(),
                function: "togglemaximize".into(),
                argument: ArgumentConfig::Int(0),
            })
            .expect("togglemaximize binding should convert");
        assert_eq!(key.mask, Mods::ALT);
        assert!(key.func_opt.is_some_and(|func| std::ptr::fn_addr_eq(
            func,
            super::Jwm::togglemaximize as super::WMFuncType
        )));
    }

    #[test]
    fn application_switcher_keeps_alt_grave_for_layouts() {
        use crate::backend::common_define::{Mods, keys};
        let bindings = Config::default().get_keys();
        let on_grave = |mods| {
            bindings
                .iter()
                .filter(move |binding| binding.key_sym == keys::KEY_grave && binding.mask == mods)
        };
        for (mods, step) in [(Mods::SUPER, 1), (Mods::SUPER | Mods::SHIFT, -1)] {
            let mut matches = on_grave(mods);
            let key = matches.next().unwrap();
            assert!(matches.next().is_none());
            assert!(key.repeatable);
            assert_eq!(key.arg, crate::jwm::WMArgEnum::Int(step));
            assert!(std::ptr::fn_addr_eq(
                key.func_opt.unwrap(),
                super::Jwm::application_switcher as super::WMFuncType
            ));
        }
        assert!(std::ptr::fn_addr_eq(
            on_grave(Mods::ALT).next().unwrap().func_opt.unwrap(),
            super::Jwm::lastlayout as super::WMFuncType
        ));
    }

    #[test]
    fn restore_snap_uses_free_alt_shift_down_and_respects_existing_bindings() {
        let mut cfg = Config::default();
        let binding = Config::default_restore_snap_key();
        let key = cfg.convert_key_config(&binding).unwrap();
        assert_eq!(key.mask, Mods::ALT | Mods::SHIFT);
        assert!(!key.repeatable);
        let count = |cfg: &Config| {
            cfg.effective_key_configs()
                .iter()
                .filter(|k| k.function == "restore_snap" && k.key == "Down")
                .count()
        };
        assert_eq!(count(&cfg), 1);
        cfg.inner
            .keybindings
            .keys
            .retain(|k| k.function != "restore_snap");
        assert_eq!(count(&cfg), 1);
        let mut custom = binding.clone();
        custom.key = "F9".into();
        cfg.inner.keybindings.keys.push(custom);
        assert_eq!(count(&cfg), 0);
        cfg.inner.keybindings.keys.pop();
        cfg.inner.keybindings.keys.push(KeyConfig {
            function: "minimize".into(),
            ..binding
        });
        assert_eq!(count(&cfg), 0);
    }

    #[test]
    fn default_keybindings_bind_snap_window_to_shifted_arrows() {
        // Alt+Shift+arrows were an uncontested family in the default table;
        // pin the wiring so a future default cannot silently take it over
        // (the duplicate-shortcut diagnostic only fires when two bindings
        // collide, not when one disappears). The exact-equality assertion
        // also pins that the corner quarters deliberately have no default
        // binding — corners do not map honestly onto arrow keys.
        let config = Config::default();
        let mut snaps: Vec<(Vec<String>, String, String)> = config
            .inner
            .keybindings
            .keys
            .iter()
            .filter(|key| key.function == "snap_window")
            .map(|key| {
                (
                    key.modifier.clone(),
                    key.key.clone(),
                    format!("{:?}", key.argument),
                )
            })
            .collect();
        snaps.sort_by(|a, b| a.1.cmp(&b.1));

        let modifier = || vec!["Mod1".to_string(), "Shift".to_string()];
        assert_eq!(
            snaps,
            vec![
                (
                    modifier(),
                    "Left".to_string(),
                    r#"String("left")"#.to_string()
                ),
                (
                    modifier(),
                    "Right".to_string(),
                    r#"String("right")"#.to_string()
                ),
                (
                    modifier(),
                    "Up".to_string(),
                    r#"String("maximize")"#.to_string()
                ),
            ]
        );
    }

    #[test]
    fn default_keybindings_bind_mic_mute_to_the_dedicated_keysym() {
        // The full default table was checked for XF86AudioMicMute before
        // taking it (same full-table check round 13 did for snap_window):
        // no existing chord uses that keysym. Pin the wiring so a future
        // default cannot silently take it over or double-bind it — the
        // duplicate-shortcut diagnostic only fires when two bindings
        // collide, not when one disappears.
        let config = Config::default();
        let mic: Vec<(Vec<String>, String)> = config
            .inner
            .keybindings
            .keys
            .iter()
            .filter(|key| key.key == "XF86AudioMicMute")
            .map(|key| (key.modifier.clone(), key.function.clone()))
            .collect();
        assert_eq!(
            mic,
            vec![(Vec::<String>::new(), "toggle_mic_mute".to_string())],
            "XF86AudioMicMute must be bound exactly once, unmodified, to toggle_mic_mute"
        );

        // …and the binding must resolve to the mic-mute action through the
        // same keysym table and function map every other binding uses.
        let key_sym = config.parse_keysym("XF86AudioMicMute").unwrap();
        let matches: Vec<_> = config
            .get_keys()
            .into_iter()
            .filter(|key| key.key_sym == key_sym && key.mask == Mods::NONE)
            .collect();
        assert_eq!(
            matches.len(),
            1,
            "the mic-mute keysym compiled {matches:?} times"
        );
        assert!(
            matches[0].func_opt.is_some_and(|func| std::ptr::fn_addr_eq(
                func,
                super::Jwm::toggle_mic_mute as super::WMFuncType
            )),
            "XF86AudioMicMute no longer resolves to toggle_mic_mute"
        );
    }

    #[test]
    fn bar_material_defaults_clear_and_preserves_explicit_legacy_frost() {
        let mut cfg = Config::default();
        assert!(!cfg.behavior().blur_status_bar);
        let mut value = serde_json::to_value(cfg.behavior()).unwrap();
        value.as_object_mut().unwrap().remove("blur_status_bar");
        let absent: BehaviorConfig = serde_json::from_value(value.clone()).unwrap();
        assert!(!absent.blur_status_bar);
        value["blur_status_bar"] = serde_json::json!(true);
        let explicit: BehaviorConfig = serde_json::from_value(value).unwrap();
        assert!(explicit.blur_status_bar);
        for enabled in [true, false] {
            cfg.set_value("behavior.blur_status_bar", &serde_json::json!(enabled))
                .unwrap();
            assert_eq!(cfg.behavior().blur_status_bar, enabled);
        }
        assert!(
            cfg.set_value("behavior.blur_status_bar", &serde_json::json!("frosted"))
                .is_err()
        );
    }

    #[test]
    fn built_in_and_installer_status_bars_share_the_default() {
        let installer = include_str!("../scripts/install-jwm.sh");
        let (_, bars) = installer
            .split_once("ALL_BARS=(")
            .expect("installer declares its supported bars");
        let (bars, _) = bars
            .split_once("\n)")
            .expect("installer uses a multiline supported-bar array");
        let supported: Vec<_> = bars
            .lines()
            .map(|line| line.split('#').next().unwrap_or_default().trim())
            .filter(|line| !line.is_empty())
            .collect();
        let selected = installer
            .lines()
            .find_map(|line| {
                line.strip_prefix("JWM_BAR_NAME=\"")
                    .and_then(|value| value.strip_suffix('"'))
            })
            .expect("installer declares its default bar selection");
        let selected = selected
            .strip_prefix("${JWM_BAR_NAME:-")
            .and_then(|value| value.strip_suffix('}'))
            .unwrap_or(selected);
        assert_eq!(Config::default().status_bar_name(), "winit_softbuffer_bar");
        assert_eq!(selected, STATUS_BAR_NAME);
        for bar in [STATUS_BAR_NAME, selected] {
            assert!(supported.contains(&bar), "unsupported default bar: {bar}");
        }
        // An explicit installer override must still be persisted after
        // configuration generation, rather than silently discarded.
        assert!(
            installer
                .lines()
                .any(|line| line.trim() == r#"sync_selected_bar_config "$JWM_BAR_NAME""#),
            "installer must save its independent bar selection"
        );
        let explicit = Config::default()
            .with_validated_value("status_bar.name", &serde_json::json!("relm_bar"))
            .unwrap();
        let path = temporary_config_path("explicit-legacy-bar");
        explicit.save_to_file(&path).unwrap();
        assert_eq!(
            Config::load_from_file(&path).unwrap().status_bar_name(),
            "relm_bar"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn duplicate_shortcut_is_reported_as_unreachable() {
        let mut config = Config::default();
        config
            .inner
            .keybindings
            .keys
            .push(config.inner.keybindings.keys[0].clone());

        let diagnostics = config.diagnostics();
        assert!(diagnostics.issues().iter().any(|issue| {
            issue.level == ConfigDiagnosticLevel::Warning
                && issue.path.contains("keybindings.keys")
                && issue.message.contains("unreachable")
        }));
    }

    #[test]
    fn semantic_validation_preserves_supported_compact_spawn_syntax() {
        let mut config = Config::default();
        let spawn = config
            .inner
            .keybindings
            .keys
            .iter_mut()
            .find(|binding| binding.function == "spawn")
            .unwrap();
        spawn.argument = ArgumentConfig::String("alacritty".into());
        config.inner.behavior.shadow_enabled = false;
        config.inner.behavior.shadow_radius = 0.0;
        config.inner.behavior.magnifier_enabled = false;
        config.inner.behavior.magnifier_radius = 0.0;
        config.inner.behavior.magnifier_zoom = 0.0;

        let diagnostics = config.diagnostics();
        assert!(!diagnostics.has_errors(), "{diagnostics}");
    }

    #[test]
    fn semantic_validation_keeps_degradable_features_non_blocking() {
        let mut config = Config::default();
        config.inner.status_bar.show_bar = false;
        config.inner.appearance.status_bar_height = 0;
        config.inner.behavior.vrr_enabled = false;
        config.inner.behavior.vrr_min_fps = 0;
        config.inner.behavior.vrr_max_fps = 0;
        config.inner.behavior.recording_fps = 0;
        config.inner.behavior.audio_recording_sample_rate = 0;
        config.inner.behavior.audio_recording_channels = 0;

        let diagnostics = config.diagnostics();
        assert!(!diagnostics.has_errors(), "{diagnostics}");
        assert!(diagnostics.warning_count() >= 3, "{diagnostics}");
    }

    #[test]
    fn semantic_validation_bounds_compositor_effect_work_and_durations() {
        let mut config = Config::default();
        config.inner.behavior.fading = true;
        config.inner.behavior.ripple_on_open = true;
        config.inner.behavior.particle_effects = true;
        config.inner.behavior.genie_minimize = true;
        config.inner.behavior.fade_in_step = 0.0;
        config.inner.behavior.fade_out_step = 0.0;
        config.inner.behavior.ripple_duration = 0.0;
        config.inner.behavior.particle_lifetime = f32::NAN;
        config.inner.behavior.genie_duration_ms = 0;
        config.inner.behavior.wobbly_grid_size = u32::MAX;
        config.inner.behavior.motion_trail_frames = u32::MAX;
        config.inner.behavior.particle_count = u32::MAX;

        let diagnostics = config.diagnostics();
        for path in [
            "behavior.fade_in_step",
            "behavior.fade_out_step",
            "behavior.ripple_duration",
            "behavior.particle_lifetime",
            "behavior.genie_duration_ms",
        ] {
            assert!(
                diagnostics.issues().iter().any(|issue| {
                    issue.level == ConfigDiagnosticLevel::Error && issue.path == path
                }),
                "missing error for {path}: {diagnostics}"
            );
        }
        for path in [
            "behavior.wobbly_grid_size",
            "behavior.motion_trail_frames",
            "behavior.particle_count",
        ] {
            assert!(
                diagnostics.issues().iter().any(|issue| {
                    issue.level == ConfigDiagnosticLevel::Warning && issue.path == path
                }),
                "missing clamp warning for {path}: {diagnostics}"
            );
        }
    }

    #[test]
    fn disabled_compositor_effects_accept_zero_durations() {
        let mut config = Config::default();
        config.inner.behavior.particle_effects = false;
        config.inner.behavior.particle_lifetime = 0.0;
        config.inner.behavior.ripple_on_open = false;
        config.inner.behavior.ripple_duration = 0.0;
        config.inner.behavior.genie_minimize = false;
        config.inner.behavior.genie_duration_ms = 0;
        config.inner.behavior.focus_highlight = false;
        config.inner.behavior.focus_highlight_duration_ms = 0;
        config.inner.behavior.wallpaper_crossfade = false;
        config.inner.behavior.wallpaper_crossfade_duration_ms = 0;

        let diagnostics = config.diagnostics();
        assert!(!diagnostics.has_errors(), "{diagnostics}");
    }

    #[test]
    fn semantic_validation_matches_case_insensitive_runtime_choices() {
        let mut config = Config::default();
        config.inner.behavior.wallpaper_mode = "Fill".into();
        config
            .inner
            .behavior
            .wallpaper_monitors
            .push(WallpaperMonitorConfig {
                monitor: 0,
                path: String::new(),
                mode: "FIT".into(),
            });
        config
            .inner
            .behavior
            .wallpaper_tags
            .push(WallpaperTagConfig {
                tag: 0,
                monitor: -1,
                path: String::new(),
                mode: "Center".into(),
            });
        // A custom swipe list replaces the default list. Appending here
        // would also test a collision with the default three-finger left.
        config.inner.behavior.gesture_swipe = vec![GestureSwipeConfig {
            fingers: 3,
            direction: "Left".into(),
            function: "loopview".into(),
            argument: ArgumentConfig::Int(1),
        }];

        let diagnostics = config.diagnostics();
        assert!(diagnostics.is_empty(), "{diagnostics}");
    }

    #[test]
    fn three_finger_swipes_default_to_tags_minimize_and_restore_preview() {
        let cfg = Config::default();
        let bindings = &cfg.behavior().gesture_swipe;
        assert_eq!(bindings.len(), 8);
        for (binding, (fingers, direction, function, step)) in bindings.iter().zip([
            (3, "left", "loopview", -1),
            (3, "right", "loopview", 1),
            (3, "up", "minimize", 0),
            (3, "down", "restore_preview", 0),
            (4, "left", "window_switcher", -1),
            (4, "right", "window_switcher", 1),
            (4, "up", "toggle_expose", 0),
            (4, "down", "show_desktop", 0),
        ]) {
            assert_eq!(binding.fingers, fingers);
            assert_eq!(binding.direction, direction);
            assert_eq!(binding.function, function);
            assert!(matches!(binding.argument, ArgumentConfig::Int(value) if value == step));
        }
    }

    #[test]
    fn absent_swipe_bindings_use_defaults_but_explicit_empty_is_opt_out() {
        let cfg = Config::default();
        let serialized = toml::to_string(cfg.behavior()).unwrap();
        let mut table: toml::Table = toml::from_str(&serialized).unwrap();
        table.remove("gesture_swipe");
        let missing: BehaviorConfig = toml::Value::Table(table.clone()).try_into().unwrap();
        assert_eq!(missing.gesture_swipe.len(), 8);
        table.insert("gesture_swipe".into(), toml::Value::Array(Vec::new()));
        let disabled: BehaviorConfig = toml::Value::Table(table).try_into().unwrap();
        assert!(disabled.gesture_swipe.is_empty());
    }

    #[test]
    fn custom_swipe_bindings_are_not_merged_with_defaults() {
        let mut cfg = Config::default();
        cfg.inner.behavior.gesture_swipe = vec![GestureSwipeConfig {
            fingers: 4,
            direction: "up".into(),
            function: "loopview".into(),
            argument: ArgumentConfig::Int(-1),
        }];
        let serialized = toml::to_string(cfg.behavior()).unwrap();
        let parsed: BehaviorConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(parsed.gesture_swipe.len(), 1);
        assert_eq!(parsed.gesture_swipe[0].fingers, 4);
        assert_eq!(parsed.gesture_swipe[0].direction, "up");
    }

    #[test]
    fn unknown_gesture_command_is_a_non_blocking_warning() {
        let mut config = Config::default();
        config
            .inner
            .behavior
            .gesture_swipe
            .push(GestureSwipeConfig {
                fingers: 3,
                direction: "left".into(),
                function: "typo_command".into(),
                argument: ArgumentConfig::Int(0),
            });

        let diagnostics = config.diagnostics();
        assert!(!diagnostics.has_errors(), "{diagnostics}");
        assert!(diagnostics.issues().iter().any(|issue| {
            issue.path.ends_with(".function") && issue.message.contains("unknown IPC command")
        }));
        assert!(!super::gesture_swipe_binding_is_valid(
            config.inner.behavior.gesture_swipe.last().unwrap()
        ));
    }

    #[test]
    fn gesture_policy_identity_survives_clones_but_not_reload_or_aba() {
        let path = temporary_config_path("gesture-policy-identity");
        let initial = Config::default();
        let original = initial.gesture_swipe_signature();
        let clone = initial.clone();
        assert_eq!(original, clone.gesture_swipe_signature());
        let mut neutral = initial.clone();
        neutral
            .set_value("appearance.border_px", &serde_json::json!(4))
            .unwrap();
        assert_eq!(original, neutral.gesture_swipe_signature());

        let bytes = toml::to_string(&initial.inner).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let mut active = Config::load_from_file(&path).unwrap();
        assert_ne!(original, active.gesture_swipe_signature());
        let loaded = active.gesture_swipe_signature();
        active = Config::load_from_file(&path).unwrap();
        assert_ne!(
            loaded,
            active.gesture_swipe_signature(),
            "identical reload cancels old ownership"
        );

        let mut disabled = initial.inner.clone();
        disabled.behavior.gesture_swipe.clear();
        std::fs::write(&path, toml::to_string(&disabled).unwrap()).unwrap();
        active = Config::load_from_file(&path).unwrap();
        assert!(active.behavior().gesture_swipe.is_empty());
        std::fs::write(&path, &bytes).unwrap();
        active = Config::load_from_file(&path).unwrap();
        assert_ne!(
            loaded,
            active.gesture_swipe_signature(),
            "restoring A cannot revive an A gesture"
        );
        let restored = active.gesture_swipe_signature();
        std::fs::write(&path, "[invalid").unwrap();
        assert!(Config::load_from_file(&path).is_err());
        assert_eq!(restored, active.gesture_swipe_signature());
        assert!(
            !toml::to_string(&active.inner)
                .unwrap()
                .contains("gesture_policy_generation")
        );
        std::fs::remove_file(&path).unwrap();

        let same_contents = active.inner.clone();
        active.merge_config(same_contents);
        assert_ne!(restored, active.gesture_swipe_signature());
    }

    #[test]
    fn unsafe_tag_count_is_a_validation_error() {
        let mut config = Config::default();
        config.inner.layout.tags_length = 32;

        let diagnostics = config.diagnostics();
        assert!(diagnostics.has_errors());
        assert!(
            diagnostics
                .issues()
                .iter()
                .any(|issue| issue.path == "layout.tags_length")
        );
    }

    fn layout_tag(tag: usize, monitor: i32, layout: &str) -> LayoutTagConfig {
        LayoutTagConfig {
            tag,
            monitor,
            connector: None,
            layout: layout.to_owned(),
            alt: "tile".to_owned(),
            n_master: Some(2),
            m_fact: Some(0.62),
            gap: Some(8),
            show_bar: None,
        }
    }

    /// The whole point of editing the file as text: a config full of the
    /// user's comments and ordering must come back byte for byte apart from
    /// the block JWM owns.
    #[test]
    fn saving_per_tag_layouts_leaves_the_rest_of_the_file_alone() {
        let path = temporary_config_path("layout-tags");
        let handwritten = "\
# my window manager
[layout]
m_fact = 0.55 # golden-ish
n_master = 1
tags_length = 9

[appearance]
border_px = 3
";
        std::fs::write(&path, handwritten).unwrap();

        let config = Config::default();
        config
            .persist_layout_tags_to(&path, &[layout_tag(1, 0, "monocle")])
            .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();

        assert!(written.starts_with(handwritten), "{written}");
        assert!(written.contains("m_fact = 0.55 # golden-ish"));
        assert!(written.contains("[[layout.tags]]"));
        assert!(written.contains("layout = \"monocle\""));
        std::fs::remove_file(path).unwrap();
    }

    /// Saving repeatedly must replace the block rather than stack copies of
    /// it, and what comes back has to parse into what went in.
    #[test]
    fn per_tag_layouts_are_replaced_not_appended_and_reload_intact() {
        let path = temporary_config_path("layout-tags-replace");
        Config::default().save_to_file(&path).unwrap();

        let config = Config::default();
        config
            .persist_layout_tags_to(
                &path,
                &[layout_tag(1, 0, "monocle"), layout_tag(2, 0, "grid")],
            )
            .unwrap();
        config
            .persist_layout_tags_to(&path, &[layout_tag(1, 0, "deck")])
            .unwrap();

        let written = std::fs::read_to_string(&path).unwrap();
        assert_eq!(written.matches("[[layout.tags]]").count(), 1, "{written}");
        // The default keybindings mention layouts by name too, so it is the
        // saved entry specifically that must be gone.
        assert!(!written.contains("layout = \"monocle\""), "{written}");

        let loaded = Config::load_from_file(&path).unwrap();
        assert_eq!(loaded.layout_tags(), [layout_tag(1, 0, "deck")]);
        // And the values survive the round trip untouched.
        let restored = loaded.layout_for_tag(0, 1).expect("entry for tag 1");
        assert_eq!(restored.m_fact, Some(0.62));
        assert_eq!(restored.n_master, Some(2));
        assert_eq!(restored.gap, Some(8));
        std::fs::remove_file(path).unwrap();
    }

    /// An empty entry list is how "stop persisting" ends up on disk; it must
    /// clear the block instead of leaving the last save behind.
    #[test]
    fn saving_no_per_tag_layouts_removes_the_block() {
        let path = temporary_config_path("layout-tags-empty");
        Config::default().save_to_file(&path).unwrap();
        let config = Config::default();
        config
            .persist_layout_tags_to(&path, &[layout_tag(1, 0, "deck")])
            .unwrap();
        config.persist_layout_tags_to(&path, &[]).unwrap();

        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains("[[layout.tags]]"), "{written}");
        // The comment header goes with it, or the file accumulates a heading
        // over nothing.
        assert!(
            !written.contains(Config::LAYOUT_TAGS_HEADER[0]),
            "{written}"
        );
        assert!(
            Config::load_from_file(&path)
                .unwrap()
                .layout_tags()
                .is_empty()
        );
        std::fs::remove_file(path).unwrap();
    }

    /// Saving the same layouts twice must produce the same file: this runs
    /// every couple of seconds of arranging windows, so any growth compounds.
    #[test]
    fn saving_the_same_per_tag_layouts_twice_is_a_no_op() {
        let path = temporary_config_path("layout-tags-stable");
        Config::default().save_to_file(&path).unwrap();
        let config = Config::default();
        let entries = [layout_tag(1, 0, "deck"), layout_tag(2, 0, "grid")];

        config.persist_layout_tags_to(&path, &entries).unwrap();
        let first = std::fs::read_to_string(&path).unwrap();
        config.persist_layout_tags_to(&path, &entries).unwrap();
        let second = std::fs::read_to_string(&path).unwrap();

        assert_eq!(first, second);
        assert_eq!(
            first.matches(Config::LAYOUT_TAGS_HEADER[0]).count(),
            1,
            "{first}"
        );
        std::fs::remove_file(path).unwrap();
    }

    /// A hand-written block sitting in the middle of the file — with tables
    /// after it — has to be cut out without taking its neighbours along.
    #[test]
    fn a_block_in_the_middle_of_the_file_is_cut_out_cleanly() {
        let path = temporary_config_path("layout-tags-middle");
        std::fs::write(
            &path,
            "\
[layout]
m_fact = 0.55
n_master = 1
tags_length = 9

[[layout.tags]]
tag = 4
monitor = -1
layout = \"grid\"

[appearance]
border_px = 3
",
        )
        .unwrap();

        Config::default()
            .persist_layout_tags_to(&path, &[layout_tag(1, 0, "deck")])
            .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();

        assert!(!written.contains("tag = 4"), "{written}");
        assert!(written.contains("[appearance]\nborder_px = 3"), "{written}");
        assert_eq!(written.matches("[[layout.tags]]").count(), 1);
        std::fs::remove_file(path).unwrap();
    }

    /// An inline `tags = [...]` array under `[layout]` is a shape the text
    /// edit does not model: appending `[[layout.tags]]` would define the key
    /// twice and leave a config that no longer loads. The file must be left
    /// byte for byte alone and the refusal reported as `InvalidData`.
    #[test]
    fn a_layout_edit_that_would_break_the_file_is_refused() {
        let path = temporary_config_path("layout-tags-inline");
        let handwritten = "\
[layout]
m_fact = 0.55
tags = [{ tag = 4, monitor = -1, layout = \"grid\" }]
";
        std::fs::write(&path, handwritten).unwrap();
        assert!(toml::from_str::<toml::Table>(handwritten).is_ok());

        let error = Config::default()
            .persist_layout_tags_to(&path, &[layout_tag(1, 0, "deck")])
            .expect_err("the edit would break a valid file");
        match &error {
            ConfigError::Io(io) => {
                assert_eq!(io.kind(), std::io::ErrorKind::InvalidData, "{error}");
            }
            other => panic!("expected an InvalidData refusal, got {other}"),
        }
        assert!(error.to_string().contains("left unchanged"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), handwritten);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn theme_edit_refuses_to_change_multiline_command_content() {
        let path = temporary_config_path("ui-theme-multiline-command");
        let original = "[behavior]\nsuspend_command = '''\n[appearance]\nui_theme = \"original-command-data\"\n'''\n[appearance]\nui_theme = \"glass\"\n";
        toml::from_str::<toml::Table>(original).unwrap();
        std::fs::write(&path, original).unwrap();
        let result = Config::default().persist_ui_theme_to(&path, "glass");
        assert!(
            result.is_err(),
            "a valid edit must not alter an unrelated command"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn layout_edit_refuses_to_strip_multiline_command_content() {
        let path = temporary_config_path("layout-tags-multiline-command");
        let original = "[behavior]\nsuspend_command = '''\n[[layout.tags]]\ndiscarded command text\n[not-a-real-section]\nstill command\n'''\n[layout]\nm_fact = 0.55\n";
        toml::from_str::<toml::Table>(original).unwrap();
        std::fs::write(&path, original).unwrap();
        let result = Config::default().persist_layout_tags_to(&path, &[layout_tag(1, 0, "deck")]);
        assert!(
            result.is_err(),
            "a valid edit must not alter an unrelated command"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        std::fs::remove_file(path).unwrap();
    }

    /// A file that is already broken is not made any worse by the edit, so
    /// the refusal does not apply: the save goes through as before.
    #[test]
    fn an_already_invalid_file_still_gets_its_layout_block() {
        let path = temporary_config_path("layout-tags-invalid");
        let broken = "[layout]\nm_fact = \n";
        std::fs::write(&path, broken).unwrap();
        assert!(toml::from_str::<toml::Table>(broken).is_err());

        Config::default()
            .persist_layout_tags_to(&path, &[layout_tag(1, 0, "deck")])
            .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.starts_with(broken), "{written}");
        assert!(written.contains("[[layout.tags]]"), "{written}");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_missing_config_file_is_written_whole() {
        let path = temporary_config_path("layout-tags-missing");
        let _ = std::fs::remove_file(&path);
        Config::default()
            .persist_layout_tags_to(&path, &[layout_tag(3, 1, "bstack")])
            .unwrap();

        let loaded = Config::load_from_file(&path).unwrap();
        assert_eq!(loaded.layout_tags(), [layout_tag(3, 1, "bstack")]);
        std::fs::remove_file(path).unwrap();
    }

    /// Theme persistence is the same kind of surgical edit as per-tag
    /// layouts: the user's comments and neighbouring keys must survive.
    #[test]
    fn persisting_ui_theme_leaves_the_rest_of_the_file_alone() {
        let path = temporary_config_path("ui-theme-comments");
        let handwritten = "\
# my window manager
[layout]
m_fact = 0.55 # golden-ish

[appearance]
border_px = 3 # keep me
ui_theme = \"material\"
# trailing note
";
        std::fs::write(&path, handwritten).unwrap();

        Config::default()
            .persist_ui_theme_to(&path, "glass")
            .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();

        assert!(written.contains("# my window manager"), "{written}");
        assert!(written.contains("m_fact = 0.55 # golden-ish"), "{written}");
        assert!(written.contains("border_px = 3 # keep me"), "{written}");
        assert!(written.contains("# trailing note"), "{written}");
        assert!(written.contains("ui_theme = \"glass\""), "{written}");
        assert!(!written.contains("ui_theme = \"material\""), "{written}");
        std::fs::remove_file(path).unwrap();
    }

    /// A config that never named a theme still gets the key under the
    /// existing `[appearance]` table — not a second section.
    #[test]
    fn persisting_ui_theme_inserts_a_missing_key() {
        let path = temporary_config_path("ui-theme-insert-key");
        std::fs::write(
            &path,
            "\
[appearance]
border_px = 3

[behavior]
wallpaper_mode = \"fill\"
",
        )
        .unwrap();

        Config::default()
            .persist_ui_theme_to(&path, "nord")
            .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();

        assert!(
            written.contains("[appearance]\nborder_px = 3\nui_theme = \"nord\"\n"),
            "{written}"
        );
        assert_eq!(written.matches("[appearance]").count(), 1, "{written}");
        assert!(written.contains("[behavior]\nwallpaper_mode"), "{written}");
        std::fs::remove_file(path).unwrap();
    }

    /// No `[appearance]` at all: append the section rather than rewriting
    /// the document.
    #[test]
    fn persisting_ui_theme_inserts_a_missing_section() {
        let path = temporary_config_path("ui-theme-insert-section");
        let handwritten = "\
# only layout today
[layout]
n_master = 1
";
        std::fs::write(&path, handwritten).unwrap();

        Config::default()
            .persist_ui_theme_to(&path, "tokyo-night")
            .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();

        assert!(written.starts_with(handwritten), "{written}");
        assert!(
            written.contains("[appearance]\nui_theme = \"tokyo-night\"\n"),
            "{written}"
        );
        std::fs::remove_file(path).unwrap();
    }

    /// Rejected names must not touch the file — even when the path exists.
    #[test]
    fn an_invalid_ui_theme_does_not_write() {
        let path = temporary_config_path("ui-theme-invalid");
        let handwritten = "\
[appearance]
ui_theme = \"glass\"
";
        std::fs::write(&path, handwritten).unwrap();
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();

        let error = Config::default()
            .persist_ui_theme_to(&path, "neumorphic")
            .expect_err("unknown theme");
        assert!(error.to_string().contains("neumorphic"), "{error}");

        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(after, handwritten);
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            before
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_missing_config_file_gets_a_whole_ui_theme_write() {
        let path = temporary_config_path("ui-theme-missing");
        let _ = std::fs::remove_file(&path);
        Config::default()
            .persist_ui_theme_to(&path, "paper")
            .unwrap();

        assert_eq!(Config::load_from_file(&path).unwrap().ui_theme(), "paper");
        std::fs::remove_file(path).unwrap();
    }

    /// A header is found by its table name, not by its exact spelling.
    #[test]
    fn toml_table_headers_match_by_name_not_spelling() {
        for header in [
            "[appearance]",
            "  [appearance]  ",
            "[appearance] # fonts and theme",
            "[appearance]#tight",
            "[ appearance ]",
            "[\"appearance\"]",
            "['appearance'] # literal key",
        ] {
            assert!(
                is_toml_table_header(header, false, &["appearance"]),
                "{header}"
            );
        }
        for not_it in [
            "[appearance.fonts]",
            "[[appearance]]",
            "[appearance] trailing",
            "[appearance",
            "[\"appearance]",
            "[1, 2],",
            "# [appearance]",
            "appearance = { border_px = 3 }",
        ] {
            assert!(
                !is_toml_table_header(not_it, false, &["appearance"]),
                "{not_it}"
            );
        }

        for header in [
            "[[layout.tags]]",
            "[[layout.tags]] # saved by hand",
            "[[ layout . tags ]]",
            "[[layout.\"tags\"]]",
        ] {
            assert!(
                is_toml_table_header(header, true, &["layout", "tags"]),
                "{header}"
            );
        }
        for not_it in ["[layout.tags]", "[[layout.tags]", "[[layout.tags.extra]]"] {
            assert!(
                !is_toml_table_header(not_it, true, &["layout", "tags"]),
                "{not_it}"
            );
        }
    }

    /// Regression: `[appearance] # comment` is a valid header the theme
    /// writer used to miss, appending a second `[appearance]` table that TOML
    /// rejects, so the next restart or login could not load the config.
    #[test]
    fn persisting_ui_theme_under_a_commented_appearance_header_keeps_the_config_loadable() {
        let path = temporary_config_path("ui-theme-commented-header");
        Config::default().save_to_file(&path).unwrap();
        let generated = std::fs::read_to_string(&path).unwrap();
        let mut replaced = 0;
        let mut commented = String::with_capacity(generated.len() + 32);
        for line in generated.lines() {
            if line == "[appearance]" {
                commented.push_str("[appearance] # fonts and theme");
                replaced += 1;
            } else {
                commented.push_str(line);
            }
            commented.push('\n');
        }
        assert_eq!(replaced, 1, "{generated}");
        std::fs::write(&path, &commented).unwrap();

        Config::default()
            .persist_ui_theme_to(&path, "nord")
            .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();

        assert!(
            written.contains("[appearance] # fonts and theme\n"),
            "{written}"
        );
        assert!(!written.contains("\n[appearance]\n"), "{written}");
        assert_eq!(written.matches("ui_theme = ").count(), 1, "{written}");
        let loaded = Config::load_from_file(&path).expect("config still loads");
        assert_eq!(loaded.ui_theme(), "nord");
        std::fs::remove_file(path).unwrap();
    }

    /// Spaced and quoted spellings of the header are the same table too.
    #[test]
    fn persisting_ui_theme_under_spaced_or_quoted_headers_edits_in_place() {
        for header in ["[ appearance ]", "[\"appearance\"]"] {
            let path = temporary_config_path("ui-theme-spelled-header");
            std::fs::write(
                &path,
                format!(
                    "{header}\nborder_px = 3\nui_theme = \"paper\"\n\n[behavior]\nwallpaper_mode = \"fill\"\n"
                ),
            )
            .unwrap();

            Config::default()
                .persist_ui_theme_to(&path, "nord")
                .unwrap();
            let written = std::fs::read_to_string(&path).unwrap();

            assert_eq!(
                written,
                format!(
                    "{header}\nborder_px = 3\nui_theme = \"nord\"\n\n[behavior]\nwallpaper_mode = \"fill\"\n"
                ),
                "{header}"
            );
            std::fs::remove_file(path).unwrap();
        }
    }

    /// An inline `appearance = { ... }` table is a shape the line editor
    /// cannot extend; adding a `[appearance]` table beside it would make the
    /// file unloadable, so the write is refused and the file left alone.
    #[test]
    fn a_theme_edit_that_would_break_the_file_is_refused() {
        let path = temporary_config_path("ui-theme-inline-table");
        let handwritten = "\
appearance = { border_px = 3 }

[behavior]
wallpaper_mode = \"fill\"
";
        std::fs::write(&path, handwritten).unwrap();

        let error = Config::default()
            .persist_ui_theme_to(&path, "nord")
            .expect_err("an edit that breaks the file must be refused");
        assert!(error.to_string().contains("left unchanged"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), handwritten);
        std::fs::remove_file(path).unwrap();
    }

    /// A file that is already invalid TOML is not made worse by the edit, so
    /// the refusal above must not stop it from being written.
    #[test]
    fn a_theme_edit_to_an_already_invalid_file_still_writes() {
        let path = temporary_config_path("ui-theme-already-invalid");
        std::fs::write(&path, "[appearance]\nborder_px = \n").unwrap();

        Config::default()
            .persist_ui_theme_to(&path, "nord")
            .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.contains("[appearance]\nborder_px = \nui_theme = \"nord\"\n"),
            "{written}"
        );
        std::fs::remove_file(path).unwrap();
    }

    /// Regression: a commented `[[layout.tags]]` header was not recognized,
    /// so the block it opened survived every save and its entries were
    /// duplicated by the freshly written block.
    #[test]
    fn a_commented_layout_tags_header_is_replaced_not_duplicated() {
        let path = temporary_config_path("layout-tags-commented-header");
        std::fs::write(
            &path,
            "\
[layout]
n_master = 1

[[layout.tags]] # tuned by hand
tag = 4
monitor = -1
layout = \"grid\"

[appearance]
border_px = 3
",
        )
        .unwrap();

        Config::default()
            .persist_layout_tags_to(&path, &[layout_tag(1, 0, "deck")])
            .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();

        assert!(!written.contains("tag = 4"), "{written}");
        assert!(!written.contains("# tuned by hand"), "{written}");
        assert!(written.contains("[appearance]\nborder_px = 3"), "{written}");
        assert_eq!(written.matches("[[layout.tags]]").count(), 1, "{written}");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_monitor_specific_entry_is_preferred_over_the_shared_one() {
        let mut config = Config::default();
        config.set_layout_tags(vec![layout_tag(1, -1, "grid"), layout_tag(1, 2, "deck")]);
        assert_eq!(config.layout_for_tag(2, 1).unwrap().layout, "deck");
        assert_eq!(config.layout_for_tag(0, 1).unwrap().layout, "grid");
        assert!(config.layout_for_tag(0, 7).is_none());
    }

    #[test]
    fn layout_tag_connector_round_trips_through_persist() {
        let path = temporary_config_path("layout-tags-connector");
        Config::default().save_to_file(&path).unwrap();

        let mut entry = layout_tag(1, 1, "deck");
        entry.connector = Some("HDMI-A-1".into());
        Config::default()
            .persist_layout_tags_to(&path, &[entry.clone()])
            .unwrap();

        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.contains("connector = \"HDMI-A-1\""),
            "connector must be written: {written}"
        );

        let loaded = Config::load_from_file(&path).unwrap();
        assert_eq!(loaded.layout_tags(), [entry]);
        assert_eq!(
            loaded
                .layout_for_tag_on_output(0, 1, Some("HDMI-A-1"))
                .map(|e| e.layout.as_str()),
            Some("deck"),
            "connector match survives renumber"
        );
        assert_eq!(
            loaded
                .layout_for_tag_on_output(0, 1, Some("eDP-1"))
                .map(|e| e.layout.as_str()),
            None,
            "a foreign connector must not inherit HDMI's layouts by stale monitor num alone"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn layout_tag_bar_visibility_round_trips_through_repeated_persist() {
        let path = temporary_config_path("layout-tags-bar-visibility");
        Config::default().save_to_file(&path).unwrap();
        for show_bar in [Some(false), Some(true), None] {
            let mut entry = layout_tag(1, 0, "tile");
            entry.show_bar = show_bar;
            Config::default()
                .persist_layout_tags_to(&path, &[entry.clone()])
                .unwrap();
            let loaded = Config::load_from_file(&path).unwrap();
            assert_eq!(loaded.layout_tags(), [entry]);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn layout_tags_without_connector_still_load() {
        let path = temporary_config_path("layout-tags-no-connector");
        Config::default().save_to_file(&path).unwrap();
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str(
            "\n[[layout.tags]]\n\
             tag = 1\n\
             monitor = 0\n\
             layout = \"monocle\"\n",
        );
        std::fs::write(&path, &text).unwrap();

        let loaded = Config::load_from_file(&path).unwrap();
        let entry = loaded.layout_for_tag(0, 1).expect("legacy entry");
        assert!(entry.connector.is_none());
        assert_eq!(entry.layout, "monocle");
        std::fs::remove_file(path).unwrap();
    }

    // Pure pathname tests: no filesystem calls, default Config or backend setup.
    #[test]
    fn config_temporary_names_are_bounded_for_long_destination_bytes() {
        use std::ffi::OsString;
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        use std::path::PathBuf;

        for name in [
            OsString::from("a".repeat(255)),
            OsString::from("界".repeat(85)),
            OsString::from_vec(vec![0xff; 255]),
        ] {
            let destination = PathBuf::from("subdir").join(name);
            let candidate = super::config_temporary_path(&destination, u32::MAX, u64::MAX);
            assert_eq!(candidate.parent(), destination.parent());
            assert_eq!(
                candidate.file_name().unwrap(),
                ".jwm-config.tmp-4294967295-18446744073709551615"
            );
            assert!(candidate.file_name().unwrap().as_bytes().len() < 255);
            assert_ne!(candidate.file_name(), destination.file_name());
        }
    }

    #[test]
    fn config_temporary_names_avoid_destination_aliases_and_preserve_nonce() {
        use std::path::Path;

        for parent in ["", "./", "subdir/"] {
            for (destination_name, temporary_name) in [
                ("config.toml", ".jwm-config.tmp-17-23"),
                (".jwm-config.tmp-17-23", ".jwm-config-save-17-23"),
                (".jwm-config-save-17-23", ".jwm-config.tmp-17-23"),
            ] {
                let destination = format!("{parent}{destination_name}");
                let candidate = super::config_temporary_path(Path::new(&destination), 17, 23);
                let expected_parent = if parent.is_empty() { "." } else { parent };
                assert_eq!(candidate, Path::new(expected_parent).join(temporary_name));
                assert_ne!(candidate.file_name(), Path::new(&destination).file_name());
                assert_ne!(
                    candidate,
                    super::config_temporary_path(Path::new(&destination), 17, 24)
                );
                assert_ne!(
                    candidate,
                    super::config_temporary_path(Path::new(&destination), 18, 23)
                );
            }
        }
    }

    #[test]
    fn failed_config_publish_preserves_destination_and_removes_owned_temporary() {
        let directory = temporary_config_path("failed-publish");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("config.toml");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("marker"), b"unchanged").unwrap();
        assert!(super::atomic_write_with_sequence(&path, b"replacement", || 0).is_err());
        assert_eq!(std::fs::read(path.join("marker")).unwrap(), b"unchanged");
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn atomic_config_write_retries_collisions_and_bounds_exhaustion() {
        let directory = temporary_config_path("write-collision");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("config.toml");
        std::fs::write(&path, b"old").unwrap();
        let occupied = super::config_temporary_path(&path, std::process::id(), 0);
        std::fs::write(&occupied, b"other writer").unwrap();
        let mut sequence = 0;
        super::atomic_write_with_sequence(&path, b"new", || {
            let value = sequence;
            sequence += 1;
            value
        })
        .unwrap();
        assert_eq!(sequence, 2);
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        let mut attempts = 0;
        let error = super::atomic_write_with_sequence(&path, b"lost", || {
            attempts += 1;
            0
        })
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(attempts, 128);
        assert_eq!(std::fs::read(&occupied).unwrap(), b"other writer");
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn config_write_limit_preserves_reloadable_files_during_persistence_growth() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let directory = temporary_config_path("write-size-limit");
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("config.toml");
        let mut config = Config::default();
        config.inner.appearance.ui_theme = "paper".into();
        let mut text = toml::to_string(&config.inner).unwrap();
        text.push_str("\n#");
        text.extend(std::iter::repeat_n(
            'x',
            MAX_CONFIG_FILE_BYTES as usize - text.len() - 1,
        ));
        text.push('\n');
        assert_eq!(text.len() as u64, MAX_CONFIG_FILE_BYTES);

        // The exact limit is a valid published config and can reload.
        super::atomic_write(&path, text.as_bytes()).unwrap();
        Config::load_from_file(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let original_mode = std::fs::metadata(&path).unwrap().mode();

        text.push('x');
        let error = super::atomic_write_with_sequence(&path, text.as_bytes(), || {
            panic!("an oversized write must not create a temporary")
        })
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        let absent_parent = directory.join("must-not-be-created");
        assert!(super::atomic_write(&absent_parent.join("config.toml"), text.as_bytes()).is_err());
        assert!(!absent_parent.exists());
        text.pop();

        // Both normal surgical writers can grow a valid near-limit config.
        // They must reject that growth before publishing the edited bytes.
        let errors = [
            config
                .persist_ui_theme_to(&path, "tokyo-night")
                .unwrap_err(),
            config
                .persist_layout_tags_to(&path, &[layout_tag(1, 0, "monocle")])
                .unwrap_err(),
        ];
        for error in errors {
            assert!(
                matches!(&error, ConfigError::Io(io) if io.kind() == std::io::ErrorKind::InvalidData)
            );
            assert!(error.to_string().contains("limit"), "{error}");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert_eq!(std::fs::metadata(&path).unwrap().mode(), original_mode);
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
        Config::load_from_file(&path).unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn backup_temporary_collisions_retry_and_exhaust_without_touching_existing_files() {
        let directory = temporary_config_path("backup-temp-collision");
        std::fs::create_dir_all(&directory).unwrap();
        let source = directory.join("config.toml");
        std::fs::write(&source, [0xff, 0x00]).unwrap();
        let occupied = directory.join(format!(".config-backup.tmp-{}-0", std::process::id()));
        std::fs::write(&occupied, b"other writer").unwrap();
        let mut sequence = 0;
        let backup = Config::backup_config_with_sequence(&source, || {
            let value = sequence;
            sequence += 1;
            value
        })
        .unwrap();
        assert_eq!(sequence, 2);
        assert_eq!(std::fs::read(&backup).unwrap(), [0xff, 0x00]);
        let mut attempts = 0;
        let error = Config::backup_config_with_sequence(&source, || {
            attempts += 1;
            0
        })
        .unwrap_err();
        assert!(
            matches!(error, ConfigError::Io(error) if error.kind() == std::io::ErrorKind::AlreadyExists)
        );
        assert_eq!(attempts, 128);
        assert_eq!(std::fs::read(&occupied).unwrap(), b"other writer");
        assert_eq!(std::fs::read(&backup).unwrap(), [0xff, 0x00]);
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 3);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn backup_suffix_exhaustion_preserves_existing_recovery_points_and_cleans_temporary() {
        let directory = temporary_config_path("backup-exhaustion");
        std::fs::create_dir_all(&directory).unwrap();
        let source = directory.join("config.toml");
        std::fs::write(&source, [0xff, 0x00]).unwrap();
        for suffix in 0..128 {
            let name = if suffix == 0 {
                "config.toml.backup".to_string()
            } else {
                format!("config.toml.backup.{suffix}")
            };
            std::fs::write(directory.join(name), b"recovery point").unwrap();
        }
        let error = Config::backup_config(&source).unwrap_err();
        assert!(
            matches!(error, ConfigError::Io(error) if error.kind() == std::io::ErrorKind::AlreadyExists)
        );
        assert_eq!(std::fs::read(&source).unwrap(), [0xff, 0x00]);
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 129);
        for entry in std::fs::read_dir(&directory).unwrap() {
            let entry = entry.unwrap();
            if entry.path() != source {
                assert_eq!(std::fs::read(entry.path()).unwrap(), b"recovery point");
            }
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn saved_configuration_roundtrips_through_atomic_writer() {
        let path = temporary_config_path("atomic-config");
        std::fs::write(&path, "incomplete = ").unwrap();

        let config = Config::default();
        config.save_to_file(&path).unwrap();
        let loaded = Config::load_from_file(&path).unwrap();

        assert_eq!(loaded.gap_px(), config.gap_px());
        assert!(loaded.diagnostics().is_empty());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn option_comments_never_change_serialized_multiline_values() {
        let path = temporary_config_path("comments-multiline");
        let mut config = Config::default();
        let command =
            "printf hello\n[behavior]\ntransition_mode = payload\nwallpaper_mode = data\n";
        config.inner.behavior.suspend_command = command.into();
        config.save_to_file(&path).unwrap();
        let loaded = Config::load_from_file(&path).unwrap();
        assert_eq!(loaded.behavior().suspend_command, command);
        assert_eq!(
            toml::to_string(&loaded.inner).unwrap(),
            toml::to_string(&config.inner).unwrap()
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn installer_config_publication_refuses_concurrent_edits_and_creation() {
        let path = temporary_config_path("installer-concurrent-update");
        std::fs::write(&path, "original").unwrap();
        let original = std::fs::metadata(&path).unwrap();
        let result = super::atomic_write_with_sequence_and_guard(
            &path,
            b"defaults",
            || {
                std::fs::write(&path, "concurrent user edit").unwrap();
                CONFIG_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed)
            },
            || super::verify_config_snapshot(&path, &original, b"original"),
            false,
        );
        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "concurrent user edit"
        );
        let result = super::atomic_write_with_sequence_and_guard(
            &path,
            b"defaults",
            || CONFIG_WRITE_COUNTER.fetch_add(1, Ordering::Relaxed),
            || Ok(()),
            true,
        );
        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "concurrent user edit"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn startup_config_initialization_preserves_existing_files_and_links() {
        use std::os::unix::fs::PermissionsExt;

        let path = temporary_config_path("startup-create-only");
        assert!(Config::ensure_template(&path).unwrap());
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(Config::load_from_file(&path).is_ok());

        // Even invalid user edits belong to the user; startup only creates.
        let personal = b"# unfinished edit\n[appearance\n";
        std::fs::write(&path, personal).unwrap();
        assert!(!Config::ensure_template(&path).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), personal);
        std::fs::remove_file(&path).unwrap();

        let external = path.with_extension("external");
        std::os::unix::fs::symlink(&external, &path).unwrap();
        assert!(!Config::ensure_template(&path).unwrap());
        assert!(
            !external.exists(),
            "startup must not create a dangling link's target"
        );
        std::fs::write(&external, personal).unwrap();
        assert!(!Config::ensure_template(&path).unwrap());
        assert_eq!(std::fs::read(&external).unwrap(), personal);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(external).unwrap();
    }

    #[test]
    fn installer_config_fields_ignore_values_order_and_array_count() {
        let parse = |text: &str| toml::from_str::<toml::Value>(text).unwrap();
        for (left, right, changed) in [
            ("x = 1\ny = true", "# custom\ny = false\nx = 2", false),
            ("x = 1", "x = 'custom'", false),
            ("x = [1, 2]", "x = []", false),
            (
                "[[keys]]\nname = 'a'",
                "[[keys]]\nname = 'b'\n[[keys]]\nname = 'c'",
                false,
            ),
            (
                "[[keys]]\nname = 'a'",
                "[[keys]]\nname = 'a'\nextra = true",
                true,
            ),
            ("[nested]\nx = 1", "[nested]\nx = 1\ny = 2", true),
            ("[nested]\nx = 1", "[nested]\ny = 1", true),
            ("x = 1\ny = 2", "x = 1", true),
        ] {
            assert_eq!(
                super::config_fields_changed(&parse(left), &parse(right)),
                changed
            );
        }
    }

    #[test]
    fn installer_config_update_preserves_values_and_backs_up_schema_changes() {
        let path = temporary_config_path("installer-field-update");
        let installed_path = super::installed_config_template_path(&path);
        assert_eq!(Config::update_template(&path).unwrap(), Some(None));
        let defaults = std::fs::read_to_string(&path).unwrap();
        let changed_values = defaults
            .replacen("border_px = 3", "border_px = 7", 1)
            .replacen(
                &format!("name = {:?}", STATUS_BAR_NAME),
                "name = \"custom_bar\"",
                1,
            );
        assert_ne!(changed_values, defaults);
        let mut parsed: toml::Value = toml::from_str(&changed_values).unwrap();
        assert_eq!(parsed["status_bar"]["name"].as_str(), Some("custom_bar"));
        parsed["behavior"]["wallpaper_astronomy_bodies"]
            .as_table_mut()
            .unwrap()
            .insert("DP-1".into(), toml::Value::String("earth".into()));
        let custom = format!(
            "# custom user configuration\n{}",
            toml::to_string_pretty(&parsed).unwrap()
        );
        std::fs::write(&path, &custom).unwrap();
        assert_eq!(Config::update_template(&path).unwrap(), None);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), custom);
        // An older installed template models an actual application schema upgrade.
        let mut old: toml::Value = toml::from_str(&custom).unwrap();
        old.as_table_mut().unwrap().remove("behavior");
        let old = toml::to_string(&old).unwrap();
        std::fs::write(&path, &old).unwrap();
        std::fs::write(&installed_path, &old).unwrap();
        let backup = Config::update_template(&path).unwrap().unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), old);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), defaults);
        std::fs::write(&path, "invalid TOML!").unwrap();
        assert!(Config::update_template(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "invalid TOML!");
        std::fs::remove_file(&backup).unwrap();
        std::fs::remove_file(&path).unwrap();
        // Managed external configuration links, including dangling ones, survive installs.
        let external = path.with_extension("external");
        std::os::unix::fs::symlink(&external, &path).unwrap();
        assert_eq!(Config::update_template(&path).unwrap(), None);
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!external.exists());
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_file(&installed_path).unwrap();
    }

    #[test]
    fn installer_schema_upgrade_keeps_added_shortcuts_without_copying_old_defaults() {
        let path = temporary_config_path("installer-custom-shortcuts");
        let installed = super::installed_config_template_path(&path);
        Config::update_template(&path).unwrap();
        let defaults = std::fs::read_to_string(&path).unwrap();
        let mut previous: toml::Value = toml::from_str(&defaults).unwrap();
        previous["appearance"]
            .as_table_mut()
            .unwrap()
            .remove("control_center_solid");
        let keys = previous["keybindings"]["keys"].as_array_mut().unwrap();
        // One retired default and a new default that now occupies a user shortcut.
        keys.retain(|key| key["function"].as_str() != Some("app_launcher"));
        let retired = "[[keybindings.keys]]\nmodifier = ['Mod4']\nkey = 'F11'\nfunction = 'spawn'\nargument = ['old']\n";
        let previous = format!("{}\n{retired}", toml::to_string(&previous).unwrap());
        std::fs::write(&installed, &previous).unwrap();
        let custom = format!(
            r#"{previous}
[[keybindings.keys]]
modifier = ["Alt"]
key = "r"
function = "spawn"
argument = ["conflict"]

[[keybindings.keys]]
modifier = ["Mod4"]
key = "r"
function = "spawn"
argument = ["jwm-remote", "connect", "--toggle"]

[[keybindings.keys]]
modifier = ["Mod4", "Shift"]
key = "r"
function = "spawn"
argument = ["jwm-remote", "connect", "--toggle", "--next-source"]

[[keybindings.keys]]
modifier = ["Shift", "Super"]
key = "r"
function = "spawn"
argument = ["duplicate"]
"#
        );
        std::fs::write(&path, &custom).unwrap();
        let backup = Config::update_template(&path).unwrap().unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), custom);
        assert_eq!(std::fs::read_to_string(&installed).unwrap(), defaults);
        let updated = Config::load_from_file(&path).unwrap();
        let keys = updated.key_configs();
        let default_count = Config::default().key_configs().len();
        assert_eq!(keys.len(), default_count + 2);
        assert!(updated.remote_control_fallback_keys().is_empty());
        assert!(
            matches!(&keys[default_count].argument, ArgumentConfig::StringVec(argv)
            if argv == &["jwm-remote", "connect", "--toggle"])
        );
        assert!(
            matches!(&keys.last().unwrap().argument, ArgumentConfig::StringVec(argv)
            if argv == &["jwm-remote", "connect", "--toggle", "--next-source"])
        );
        assert!(updated.diagnostics().is_empty());
        assert_eq!(Config::update_template(&path).unwrap(), None);
        for file in [path, installed, backup] {
            std::fs::remove_file(file).unwrap();
        }
    }

    #[test]
    fn installer_config_adopts_existing_files_and_tracks_template_fields() {
        let path = temporary_config_path("installer-template-baseline");
        let installed = super::installed_config_template_path(&path);
        let first = "font = 'default'\n[ui]\nsize = 14\n";
        let custom = "# user preferences\nfont = 'custom'\n[ui]\nsize = 20\n[colors]\nbackground = '#123456'\n";
        std::fs::write(&path, custom).unwrap();
        assert_eq!(super::update_config_template(&path, first).unwrap(), None);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), custom);
        assert_eq!(std::fs::read_to_string(&installed).unwrap(), first);
        // New default values and local extra/omitted fields never reset a file.
        let same_fields = "font = 'another default'\n[ui]\nsize = 16\n";
        assert_eq!(
            super::update_config_template(&path, same_fields).unwrap(),
            None
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), custom);

        for next in [
            "font = 'default'\n[ui]\nsize = 14\ncursor = true\n",
            first,
            "font = 'default'\n[ui]\nfont_size = 14\n",
        ] {
            let before = std::fs::read_to_string(&path).unwrap();
            let backup = super::update_config_template(&path, next)
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(std::fs::read_to_string(&backup).unwrap(), before);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), next);
            assert_eq!(std::fs::read_to_string(&installed).unwrap(), next);
            std::fs::remove_file(backup).unwrap();
        }
        let before = std::fs::read(&path).unwrap();
        std::fs::write(&installed, "[invalid").unwrap();
        assert!(super::update_config_template(&path, first).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_file(&installed).unwrap();
        std::os::unix::fs::symlink(&path, &installed).unwrap();
        assert!(super::update_config_template(&path, first).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_file(&installed).unwrap();
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn ordinary_option_comments_preserve_values_and_remain_present() {
        let serialized = toml::to_string_pretty(&Config::default().inner).unwrap();
        let annotated = Config::add_option_comments(&serialized);
        assert!(annotated.contains("# available: slide, cube"));
        assert!(annotated.contains("# available: linear, ease-out"));
        assert_eq!(
            toml::from_str::<toml::Table>(&serialized).unwrap(),
            toml::from_str::<toml::Table>(&annotated).unwrap()
        );
    }

    #[test]
    fn wallpaper_option_comments_cover_defaults_and_survive_reexport() {
        let path = temporary_config_path("wallpaper-comments");
        Config::generate_template(&path).unwrap();
        let first = std::fs::read_to_string(&path).unwrap();
        for key in [
            "wallpaper",
            "wallpaper_heic_day_minutes",
            "wallpaper_effect",
            "wallpaper_earth_texture",
            "wallpaper_moon_texture",
            "wallpaper_solar_spin_speed",
            "wallpaper_sky_rotation_minutes",
            "wallpaper_earth_view",
            "wallpaper_earth_latitude",
            "wallpaper_earth_longitude",
            "wallpaper_earth_roll",
            "wallpaper_earth_rotation_axis",
            "wallpaper_earth_rotation_minutes",
            "wallpaper_moon_view",
            "wallpaper_moon_latitude",
            "wallpaper_moon_longitude",
            "wallpaper_moon_roll",
            "wallpaper_moon_rotation_axis",
            "wallpaper_moon_rotation_minutes",
            "wallpaper_astronomy_timezone",
            "wallpaper_timezone_offset_hours",
            "wallpaper_astronomy_layout",
            "wallpaper_astronomy_scene",
            "wallpaper_astronomy_outputs",
            "wallpaper_astronomy_presentation",
            "wallpaper_galaxy_guide",
            "wallpaper_solar_orbit_mode",
            "wallpaper_solar_time_scale",
            "wallpaper_solar_time_offset_days",
            "wallpaper_mode",
            "wallpaper_rotation",
            "wallpaper_rotation_paths",
            "wallpaper_dir",
            "wallpaper_colors",
            "wallpaper_monitors",
            "wallpaper_tags",
        ] {
            let comment = Config::option_comment("behavior", key).unwrap();
            assert_eq!(first.matches(comment).count(), 1, "missing/duplicate {key}");
        }
        assert!(
            first.contains(
                Config::option_comment("behavior.wallpaper_astronomy_bodies", "").unwrap()
            )
        );
        assert!(first.contains("wallpaper_mode = \"fill\""));
        assert!(first.contains("wallpaper_astronomy_layout = \"span\""));
        assert!(first.contains("wallpaper_earth_view = \"fixed\""));
        assert!(first.contains("wallpaper_earth_latitude = 23.13"));
        assert!(first.contains("wallpaper_earth_longitude = 113.28"));
        assert!(first.contains("wallpaper_earth_roll = 0.0"));
        assert!(first.contains("wallpaper_moon_view = \"rotating\""));
        assert!(first.contains("wallpaper_moon_roll = 0.0"));
        assert_eq!(Config::add_option_comments(&first), first);
        let loaded = Config::load_from_file(&path).unwrap();
        assert_eq!(
            toml::to_string(&loaded.inner).unwrap(),
            toml::to_string(&Config::default().inner).unwrap()
        );
        loaded.save_to_file(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn wallpaper_option_comments_keep_exact_keys_and_array_table_scope() {
        let source = "[behavior]\nwallpaper_mode_extra = 'fill'\n[[other]]\nwallpaper_mode = 'fit'\n[behavior.wallpaper_astronomy_bodies]\n'DP-1' = 'earth'\n[[behavior.wallpaper_monitors]]\nmonitor = 0\npath = '/wall.jpg'\nmode = 'fit'\n";
        let annotated = Config::add_option_comments(source);
        assert!(!annotated.contains("# Static image scaling only"));
        assert!(annotated.contains("# Earth-moon only. Default empty map:"));
        assert!(annotated.contains("# Static overrides by zero-based monitor index"));
        assert_eq!(Config::add_option_comments(&annotated), annotated);
        assert_eq!(
            toml::from_str::<toml::Table>(source).unwrap(),
            toml::from_str::<toml::Table>(&annotated).unwrap()
        );
    }

    #[test]
    fn wallpaper_comment_example_is_valid_and_round_trips() {
        let example: toml::Table =
            toml::from_str(include_str!("../docs/examples/wallpaper.toml")).unwrap();
        let mut config = Config::default();
        let mut merged = toml::Value::try_from(&config.inner).unwrap();
        merged["behavior"]
            .as_table_mut()
            .unwrap()
            .extend(example["behavior"].as_table().unwrap().clone());
        config.inner = merged.try_into().unwrap();
        let path = temporary_config_path("wallpaper-comment-example");
        config.save_to_file(&path).unwrap();
        let first = std::fs::read_to_string(&path).unwrap();
        let loaded = Config::load_from_file(&path).unwrap();
        assert_eq!(
            toml::to_string(&loaded.inner).unwrap(),
            toml::to_string(&config.inner).unwrap()
        );
        assert_eq!(loaded.behavior().wallpaper_astronomy_layout, "independent");
        assert_eq!(
            loaded.behavior().wallpaper_astronomy_outputs["DP-1"].scene,
            "earth"
        );
        assert_eq!(
            loaded.behavior().wallpaper_astronomy_outputs["DP-1"].group,
            "earth-desk"
        );
        assert_eq!(
            loaded.behavior().wallpaper_astronomy_outputs["DP-2"],
            loaded.behavior().wallpaper_astronomy_outputs["DP-1"]
        );
        assert_eq!(
            loaded.behavior().wallpaper_astronomy_outputs["HDMI-1"].scene,
            "solar-system"
        );
        assert!(
            loaded.behavior().wallpaper_astronomy_outputs["HDMI-1"]
                .group
                .is_empty()
        );
        // The legacy mapping is retained for switching back to earth-moon.
        assert_eq!(
            loaded.behavior().wallpaper_astronomy_bodies["HDMI-1"],
            "moon"
        );
        assert_eq!(Config::add_option_comments(&first), first);
        loaded.save_to_file(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn atomic_writer_preserves_existing_configuration_symlink() {
        let directory = temporary_config_path("symlink-config");
        std::fs::create_dir(&directory).unwrap();
        let target = directory.join("real.toml");
        let link = directory.join("config.toml");
        Config::default().save_to_file(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let mut updated = Config::default();
        updated.inner.appearance.gap_px = 17;
        updated.save_to_file(&link).unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(Config::load_from_file(&target).unwrap().gap_px(), 17);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn atomic_writer_supports_dangling_relative_configuration_symlink() {
        let directory = temporary_config_path("dangling-symlink-config");
        let target_directory = directory.join("targets");
        std::fs::create_dir_all(&target_directory).unwrap();
        let target = target_directory.join("created.toml");
        let link = directory.join("config.toml");
        std::os::unix::fs::symlink("targets/created.toml", &link).unwrap();

        let mut config = Config::default();
        config.inner.appearance.gap_px = 23;
        config.save_to_file(&link).unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(Config::load_from_file(&target).unwrap().gap_px(), 23);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn atomic_writer_preserves_chained_dangling_configuration_symlinks() {
        let directory = temporary_config_path("chained-dangling-symlink-config");
        let target_directory = directory.join("targets");
        std::fs::create_dir_all(&target_directory).unwrap();
        let target = target_directory.join("created.toml");
        let intermediate = directory.join("intermediate.toml");
        let link = directory.join("config.toml");
        std::os::unix::fs::symlink("targets/created.toml", &intermediate).unwrap();
        std::os::unix::fs::symlink("intermediate.toml", &link).unwrap();

        let mut config = Config::default();
        config.inner.appearance.gap_px = 29;
        config.save_to_file(&link).unwrap();

        for symlink in [&link, &intermediate] {
            assert!(
                std::fs::symlink_metadata(symlink)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
        assert_eq!(Config::load_from_file(&target).unwrap().gap_px(), 29);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn repeated_backups_never_overwrite_an_earlier_recovery_point() {
        let directory = temporary_config_path("numbered-config-backups");
        std::fs::create_dir(&directory).unwrap();
        let original = directory.join("config.toml");
        std::fs::write(&original, "generation = 1\n").unwrap();

        let first = Config::backup_config(&original).unwrap();
        std::fs::write(&original, "generation = 2\n").unwrap();
        let second = Config::backup_config(&original).unwrap();
        std::fs::write(&original, "generation = 3\n").unwrap();
        let third = Config::backup_config(&original).unwrap();

        assert_eq!(first, original.with_extension("toml.backup"));
        assert_eq!(
            second,
            std::path::PathBuf::from(format!("{}.1", first.display()))
        );
        assert_eq!(
            third,
            std::path::PathBuf::from(format!("{}.2", first.display()))
        );
        assert_eq!(std::fs::read_to_string(first).unwrap(), "generation = 1\n");
        assert_eq!(std::fs::read_to_string(second).unwrap(), "generation = 2\n");
        assert_eq!(std::fs::read_to_string(third).unwrap(), "generation = 3\n");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn config_backup_and_restore_preserve_malformed_bytes() {
        let directory = temporary_config_path("raw-config-backup");
        std::fs::create_dir(&directory).unwrap();
        let original = directory.join("config.toml");
        let contents = b"# unfinished edit\nkey = \xff\xfe\n";
        std::fs::write(&original, contents).unwrap();

        let backup = Config::backup_config(&original).unwrap();
        std::fs::write(&original, "replacement\n").unwrap();
        Config::restore_from_backup(&backup, &original).unwrap();

        assert_eq!(std::fs::read(&original).unwrap(), contents);
        assert_eq!(std::fs::read(&backup).unwrap(), contents);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn config_restore_preserves_symlinks_permissions_and_other_hardlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let directory = temporary_config_path("atomic-config-restore");
        std::fs::create_dir(&directory).unwrap();
        let backup = directory.join("config.backup");
        let target = directory.join("real.toml");
        let link = directory.join("config.toml");
        let hardlink = directory.join("previous.toml");
        std::fs::write(&backup, "restored\n").unwrap();
        std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o666)).unwrap();
        std::fs::write(&target, "previous\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::fs::hard_link(&target, &hardlink).unwrap();
        symlink("real.toml", &link).unwrap();

        Config::restore_from_backup(&backup, &link).unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"restored\n");
        assert_eq!(std::fs::read(&hardlink).unwrap(), b"previous\n");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn config_restore_can_use_the_target_as_its_own_source() {
        let path = temporary_config_path("same-config-restore");
        std::fs::write(&path, "preserved\n").unwrap();

        Config::restore_from_backup(&path, &path).unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"preserved\n");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn config_restore_creates_private_targets_through_dangling_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let directory = temporary_config_path("new-config-restore");
        std::fs::create_dir(&directory).unwrap();
        let backup = directory.join("config.backup");
        let target = directory.join("new.toml");
        let link = directory.join("config.toml");
        std::fs::write(&backup, "restored\n").unwrap();
        std::fs::set_permissions(&backup, std::fs::Permissions::from_mode(0o666)).unwrap();
        symlink("new.toml", &link).unwrap();

        Config::restore_from_backup(&backup, &link).unwrap();

        assert_eq!(std::fs::read(&target).unwrap(), b"restored\n");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn concurrent_config_backups_publish_distinct_complete_recovery_points() {
        let directory = temporary_config_path("concurrent-config-backup");
        std::fs::create_dir(&directory).unwrap();
        let original = directory.join("config.toml");
        let contents = vec![b'x'; 64 * 1024];
        std::fs::write(&original, &contents).unwrap();

        let paths = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| Config::backup_config(&original).unwrap()))
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });

        let unique: std::collections::HashSet<_> = paths.iter().collect();
        assert_eq!(unique.len(), paths.len());
        for path in paths {
            assert_eq!(std::fs::read(path).unwrap(), contents);
        }
        // Source plus eight published backups; temporary files are removed.
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 9);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn config_operations_reject_fifos_without_consuming_or_replacing_them() {
        use nix::sys::stat::Mode;

        let directory = temporary_config_path("fifo-config");
        std::fs::create_dir(&directory).unwrap();
        let fifo = directory.join("config.toml");
        let target = directory.join("target.toml");
        nix::unistd::mkfifo(&fifo, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
        std::fs::write(&target, "preserved\n").unwrap();

        // No writer opens the FIFO: a blocking open would hang these calls.
        let load_error = Config::load_from_file(&fifo)
            .err()
            .expect("FIFO must not load");
        for error in [
            load_error,
            Config::validate_config_file(&fifo).unwrap_err(),
            Config::backup_config(&fifo).unwrap_err(),
            Config::restore_from_backup(&fifo, &target).unwrap_err(),
        ] {
            let ConfigError::Io(error) = error else {
                panic!("unexpected error: {error}");
            };
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
            assert!(error.to_string().contains("regular file"), "{error}");
        }
        assert_eq!(std::fs::read(&target).unwrap(), b"preserved\n");
        assert!(!fifo.with_extension("toml.backup").exists());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn oversized_config_backups_leave_the_existing_target_and_recovery_points_intact() {
        let directory = temporary_config_path("oversized-config-backup");
        std::fs::create_dir(&directory).unwrap();
        let source = directory.join("oversized.toml");
        let target = directory.join("config.toml");
        let file = std::fs::File::create(&source).unwrap();
        file.set_len(MAX_CONFIG_FILE_BYTES + 1).unwrap();
        std::fs::write(&target, "preserved\n").unwrap();

        for error in [
            Config::backup_config(&source).unwrap_err(),
            Config::restore_from_backup(&source, &target).unwrap_err(),
        ] {
            let ConfigError::Io(error) = error else {
                panic!("unexpected error: {error}");
            };
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        }
        assert_eq!(std::fs::read(&target).unwrap(), b"preserved\n");
        assert!(!source.with_extension("toml.backup").exists());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn loading_rejects_semantically_unsafe_configuration() {
        let path = temporary_config_path("invalid-config");
        let mut config = Config::default();
        config.inner.layout.tags_length = 32;
        config.save_to_file(&path).unwrap();

        let error = match Config::load_from_file(&path) {
            Ok(_) => panic!("unsafe configuration unexpectedly loaded"),
            Err(error) => error,
        };
        assert!(matches!(error, ConfigError::Validation(_)));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn config_readers_reject_files_over_the_size_limit() {
        let path = temporary_config_path("oversized-config");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_CONFIG_FILE_BYTES + 1).unwrap();

        let load_error = match Config::load_from_file(&path) {
            Ok(_) => panic!("oversized configuration unexpectedly loaded"),
            Err(error) => error,
        };
        for error in [
            load_error,
            Config::validate_config_file(&path).unwrap_err(),
            Config::default()
                .persist_layout_tags_to(&path, &[])
                .unwrap_err(),
        ] {
            let ConfigError::Io(error) = error else {
                panic!("oversized configuration returned the wrong error: {error}");
            };
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
            assert!(error.to_string().contains("4194304-byte limit"), "{error}");
        }

        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            MAX_CONFIG_FILE_BYTES + 1
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn eva_hotkey_is_native_non_repeating_and_respects_custom_keys() {
        let mut cfg = Config::default();
        let default = Config::default_eva_toggle_key();
        assert!(!key_function_is_repeatable("eva_toggle"));
        assert!(!cfg.convert_key_config(&default).unwrap().repeatable);
        assert_eq!(
            cfg.key_configs()
                .iter()
                .filter(|k| k.function == "eva_toggle")
                .count(),
            1
        );
        assert!(cfg.eva_toggle_fallback_keys().is_empty());
        cfg.inner
            .keybindings
            .keys
            .retain(|k| k.function != "eva_toggle");
        assert_eq!(cfg.eva_toggle_fallback_keys().len(), 1);
        let mut custom = default.clone();
        custom.function = "minimize".into();
        custom.modifier.reverse();
        cfg.inner.keybindings.keys.push(custom);
        assert!(cfg.eva_toggle_fallback_keys().is_empty());
        cfg.inner.keybindings.keys.pop();
        cfg.inner.keybindings.chord.leader_modifier = default.modifier;
        cfg.inner.keybindings.chord.leader_key = default.key;
        assert!(cfg.eva_toggle_fallback_keys().is_empty());
    }

    #[test]
    fn eva_wake_hotkey_is_native_and_preserves_user_bindings() {
        let mut cfg = Config::default();
        let default = Config::default_eva_wake_toggle_key();
        assert!(!key_function_is_repeatable("eva_wake_toggle"));
        assert!(cfg.convert_key_config(&default).is_some());
        assert!(cfg.eva_wake_toggle_fallback_keys().is_empty());
        cfg.inner
            .keybindings
            .keys
            .retain(|key| key.function != "eva_wake_toggle");
        assert_eq!(cfg.eva_wake_toggle_fallback_keys().len(), 1);
        let mut occupied = default.clone();
        occupied.function = "minimize".into();
        cfg.inner.keybindings.keys.push(occupied);
        assert!(cfg.eva_wake_toggle_fallback_keys().is_empty());
        cfg.inner.keybindings.keys.pop();
        cfg.inner.keybindings.chord.leader_modifier = default.modifier;
        cfg.inner.keybindings.chord.leader_key = default.key;
        assert!(cfg.eva_wake_toggle_fallback_keys().is_empty());
    }

    #[test]
    fn key_repeat_policy_only_allows_incremental_actions() {
        assert!(key_function_is_repeatable("focusstack"));
        assert!(key_function_is_repeatable("setmfact"));
        assert!(key_function_is_repeatable("scrolling_focus_column"));

        assert!(!key_function_is_repeatable("spawn"));
        assert!(!key_function_is_repeatable("killclient"));
        assert!(!key_function_is_repeatable("take_screenshot"));
    }

    #[test]
    fn shortcut_passthrough_fallback_preserves_custom_keys_and_chord_leaders() {
        let mut cfg = Config::default();
        let default = Config::default_shortcut_passthrough_key();
        assert!(cfg.shortcut_passthrough_fallback_key().is_none());
        let toggle_keys = |cfg: &Config| {
            cfg.get_keys()
                .into_iter()
                .filter(|key| {
                    key.func_opt
                        .is_some_and(crate::jwm::Jwm::is_shortcut_passthrough_control)
                })
                .count()
        };
        assert_eq!(toggle_keys(&cfg), 1);
        assert!(!cfg.convert_key_config(&default).unwrap().repeatable);
        cfg.inner
            .keybindings
            .keys
            .retain(|key| key.function != default.function);
        assert!(cfg.shortcut_passthrough_fallback_key().is_some());
        assert_eq!(toggle_keys(&cfg), 1);

        let mut custom = default.clone();
        custom.modifier.reverse();
        custom.function = "minimize".into();
        cfg.inner.keybindings.keys.push(custom);
        assert!(cfg.shortcut_passthrough_fallback_key().is_none());
        assert_eq!(toggle_keys(&cfg), 0);
        cfg.inner.keybindings.keys.pop();
        cfg.inner.keybindings.chord.leader_modifier = default.modifier.clone();
        cfg.inner.keybindings.chord.leader_key = default.key.clone();
        assert!(cfg.shortcut_passthrough_fallback_key().is_none());
        cfg.inner.keybindings.chord.leader_key = "F9".into();
        cfg.inner.keybindings.chord.bindings = vec![default.clone()];
        // A chord binding alone is not usable as the passthrough exit.
        assert!(cfg.shortcut_passthrough_fallback_key().is_some());
        let mut custom = default;
        custom.key = "F8".into();
        cfg.inner.keybindings.keys.push(custom);
        assert!(cfg.shortcut_passthrough_fallback_key().is_none());
        assert_eq!(toggle_keys(&cfg), 1);
    }

    #[test]
    fn spawn_placement_fallback_respects_custom_bindings_and_chords() {
        use crate::jwm::{Jwm, WMFuncType};

        let mut cfg = Config::default();
        assert!(cfg.spawn_placement_fallback_key().is_none());
        cfg.inner
            .keybindings
            .keys
            .retain(|key| key.function != "toggle_spawn_placement");
        assert!(cfg.spawn_placement_fallback_key().is_some());
        let count = |cfg: &Config| {
            cfg.get_keys()
                .iter()
                .filter(|key| {
                    key.func_opt.is_some_and(|function| {
                        std::ptr::fn_addr_eq(function, Jwm::toggle_spawn_placement as WMFuncType)
                    })
                })
                .count()
        };
        assert_eq!(count(&cfg), 1);
        let fallback = Config::default_spawn_placement_key();
        let mut custom = fallback.clone();
        custom.function = "minimize".into();
        cfg.inner.keybindings.keys.push(custom);
        assert!(cfg.spawn_placement_fallback_key().is_none());
        assert_eq!(count(&cfg), 0);
        cfg.inner.keybindings.keys.pop();
        let mut custom = fallback.clone();
        custom.key = "F9".into();
        cfg.inner.keybindings.keys.push(custom);
        assert!(cfg.spawn_placement_fallback_key().is_none());
        assert_eq!(count(&cfg), 1);
        cfg.inner.keybindings.keys.pop();
        cfg.inner.keybindings.chord.leader_modifier = fallback.modifier.clone();
        cfg.inner.keybindings.chord.leader_key = fallback.key.clone();
        assert!(cfg.spawn_placement_fallback_key().is_none());
        cfg.inner.keybindings.chord.leader_key = "F9".into();
        cfg.inner.keybindings.chord.bindings = vec![fallback];
        assert!(cfg.spawn_placement_fallback_key().is_none());
        cfg.inner.keybindings.chord.leader_key.clear();
        assert!(cfg.spawn_placement_fallback_key().is_some());
    }

    #[test]
    fn restore_preview_fallback_respects_reachable_bindings_and_leaders() {
        let mut cfg = Config::default();
        cfg.inner
            .keybindings
            .keys
            .retain(|key| key.function != "restore_preview");
        let fallback = Config::default_restore_preview_key();
        assert!(cfg.restore_preview_fallback_key().is_some());
        let count = |cfg: &Config| {
            cfg.get_keys()
                .iter()
                .filter(|key| {
                    key.key_sym == cfg.parse_keysym("n").unwrap()
                        && key.mask == (Mods::ALT | Mods::CONTROL)
                })
                .count()
        };
        assert_eq!(count(&cfg), 1);

        // Modifier order does not affect collision detection.
        let mut custom = fallback.clone();
        custom.modifier.reverse();
        custom.function = "minimize".into();
        cfg.inner.keybindings.keys.push(custom);
        assert!(cfg.restore_preview_fallback_key().is_none());
        assert_eq!(count(&cfg), 1);
        cfg.inner.keybindings.keys.pop();

        let mut custom = fallback.clone();
        custom.key = "F9".into();
        cfg.inner.keybindings.keys.push(custom);
        assert!(cfg.restore_preview_fallback_key().is_none());
        cfg.inner.keybindings.keys.pop();

        cfg.inner.keybindings.chord.leader_modifier = fallback.modifier.clone();
        cfg.inner.keybindings.chord.leader_key = fallback.key.clone();
        assert!(cfg.restore_preview_fallback_key().is_none());
        cfg.inner.keybindings.chord.leader_key = "F9".into();
        cfg.inner.keybindings.chord.bindings = vec![fallback];
        assert!(cfg.restore_preview_fallback_key().is_none());

        for leader in ["", "not-a-keysym"] {
            cfg.inner.keybindings.chord.leader_key = leader.into();
            assert!(cfg.restore_preview_fallback_key().is_some());
            assert_eq!(count(&cfg), 1);
        }
        cfg.inner.keybindings.chord.leader_key = "F9".into();
        cfg.inner.keybindings.chord.bindings[0].key = "not-a-keysym".into();
        assert!(cfg.restore_preview_fallback_key().is_some());
    }

    #[test]
    fn safety_fallbacks_ignore_invalid_bindings_but_preserve_lock_normalized_occupants() {
        for fallback in [
            Config::default_restore_preview_key(),
            Config::default_shortcut_passthrough_key(),
        ] {
            let mut cfg = Config::default();
            cfg.inner.keybindings.keys.clear();
            let available = |cfg: &Config| {
                if fallback.function == "restore_preview" {
                    cfg.restore_preview_fallback_key().is_some()
                } else {
                    cfg.shortcut_passthrough_fallback_key().is_some()
                }
            };
            for (function, argument) in [
                ("misspelled_function", ArgumentConfig::Int(0)),
                ("setmfact", ArgumentConfig::Int(1)),
                ("spawn", ArgumentConfig::StringVec(vec![])),
            ] {
                let mut invalid = fallback.clone();
                invalid.function = function.into();
                invalid.argument = argument;
                cfg.inner.keybindings.keys = vec![invalid];
                assert!(
                    available(&cfg),
                    "invalid {function} must not reserve the fallback"
                );
                assert!(cfg.get_keys().iter().any(|key| {
                    key.key_sym == cfg.parse_keysym(&fallback.key).unwrap()
                        && key.mask == cfg.parse_modifiers(&fallback.modifier)
                }));
            }

            let mut occupant = fallback.clone();
            occupant.function = "minimize".into();
            occupant.modifier.push("CapsLock".into());
            cfg.inner.keybindings.keys = vec![occupant];
            assert!(!available(&cfg), "lock state is ignored by normal dispatch");
        }
    }

    #[test]
    fn restore_preview_fallback_survives_unreachable_lock_modified_chord() {
        let mut cfg = Config::default();
        cfg.inner.keybindings.keys.clear();
        cfg.inner.keybindings.chord.leader_key = "F9".into();
        cfg.inner.keybindings.chord.leader_modifier = vec!["Alt".into(), "CapsLock".into()];
        cfg.inner.keybindings.chord.bindings = vec![Config::default_restore_preview_key()];
        assert!(cfg.compile_chord().is_some());
        // Leaders are matched directly against lock-free events, unlike normal keys.
        assert!(cfg.restore_preview_fallback_key().is_some());
        cfg.inner.keybindings.chord.leader_modifier.pop();
        assert!(cfg.restore_preview_fallback_key().is_none());
    }

    #[test]
    fn media_player_shortcuts_respect_custom_bindings_and_chords() {
        use crate::jwm::{Jwm, WMFuncType};

        for (fallback, function) in Config::default_media_player_keys()
            .into_iter()
            .zip([Jwm::music_player as WMFuncType, Jwm::video_player])
        {
            let mut cfg = Config::default();
            assert!(cfg.media_player_fallback_keys().is_empty());
            cfg.inner
                .keybindings
                .keys
                .retain(|key| key.function != fallback.function);
            assert_eq!(cfg.media_player_fallback_keys().len(), 1);
            let count = |cfg: &Config| {
                cfg.get_keys()
                    .iter()
                    .filter(|binding| {
                        binding
                            .func_opt
                            .is_some_and(|f| std::ptr::fn_addr_eq(f, function))
                    })
                    .count()
            };
            assert_eq!(count(&cfg), 1, "older key lists gain the action once");

            let mut occupied = fallback.clone();
            occupied.function = "minimize".into();
            cfg.inner.keybindings.keys.push(occupied);
            assert!(cfg.media_player_fallback_keys().is_empty());
            assert_eq!(count(&cfg), 0, "a custom action keeps its key");
            cfg.inner.keybindings.keys.pop();

            let mut custom = fallback.clone();
            custom.key = "F9".into();
            cfg.inner.keybindings.keys.push(custom);
            assert!(cfg.media_player_fallback_keys().is_empty());
            assert_eq!(
                count(&cfg),
                1,
                "an explicit player shortcut is not duplicated"
            );
            cfg.inner.keybindings.keys.pop();

            cfg.inner.keybindings.chord.leader_modifier = fallback.modifier.clone();
            cfg.inner.keybindings.chord.leader_key = fallback.key.clone();
            assert!(cfg.media_player_fallback_keys().is_empty());
            assert_eq!(count(&cfg), 0, "chord leaders are reserved");
            cfg.inner.keybindings.chord.leader_key = "F9".into();
            cfg.inner.keybindings.chord.bindings = vec![fallback];
            assert!(cfg.media_player_fallback_keys().is_empty());
            cfg.inner.keybindings.chord.leader_key.clear();
            assert_eq!(
                cfg.media_player_fallback_keys().len(),
                1,
                "disabled chords do not suppress defaults"
            );
        }
    }

    #[test]
    fn directional_focus_defaults_and_legacy_lists_respect_explicit_bindings() {
        use crate::jwm::{Jwm, WMArgEnum, WMFuncType};
        let mut cfg = Config::default();
        let defaults = Config::default_directional_focus_keys();
        let directions = |cfg: &Config| {
            cfg.effective_key_configs()
                .into_iter()
                .filter(|key| key.function == "focus_direction")
                .map(|key| key.key)
                .collect::<Vec<_>>()
        };
        for key in &defaults {
            let binding = cfg.convert_key_config(key).unwrap();
            assert!(
                !binding.repeatable,
                "focus-dependent layouts can move the previous window into the same direction"
            );
            assert_eq!(binding.mask, Mods::SUPER);
            assert!(std::ptr::fn_addr_eq(
                binding.func_opt.unwrap(),
                Jwm::focus_direction as WMFuncType
            ));
            assert_eq!(
                binding.arg,
                WMArgEnum::StringVec(vec![key.key.to_lowercase()])
            );
            assert_eq!(
                cfg.get_keys()
                    .iter()
                    .filter(|k| k.mask == binding.mask && k.key_sym == binding.key_sym)
                    .count(),
                1
            );
        }
        cfg.inner
            .keybindings
            .keys
            .retain(|k| k.function != "focus_direction");
        assert_eq!(directions(&cfg), ["Left", "Right", "Up", "Down"]);
        let mut custom = defaults[0].clone();
        custom.modifier = vec!["Super".into()];
        custom.function = "minimize".into();
        custom.argument = ArgumentConfig::Int(0);
        cfg.inner.keybindings.keys.push(custom);
        cfg.inner.keybindings.chord.leader_modifier = vec!["Mod4".into()];
        cfg.inner.keybindings.chord.leader_key = "Down".into();
        assert_eq!(directions(&cfg), ["Right", "Up"]);
        let mut explicit = defaults[1].clone();
        explicit.key = "F8".into();
        cfg.inner.keybindings.keys.push(explicit.clone());
        assert_eq!(directions(&cfg), ["F8"]);
        for invalid in [
            ArgumentConfig::String("diagonal".into()),
            ArgumentConfig::Int(1),
        ] {
            explicit.argument = invalid;
            assert!(cfg.convert_key_config(&explicit).is_none());
        }
    }

    #[test]
    fn directional_swap_defaults_are_independent_of_focus_and_preserve_overrides() {
        use crate::jwm::{Jwm, WMFuncType};
        let mut cfg = Config::default();
        let defaults = Config::default_directional_swap_keys();
        let keys = cfg.get_keys();
        for key in &defaults {
            let binding = cfg.convert_key_config(key).unwrap();
            assert_eq!(binding.mask, Mods::SUPER | Mods::SHIFT);
            assert!(!binding.repeatable);
            let mut matches = keys
                .iter()
                .filter(|k| k.mask == binding.mask && k.key_sym == binding.key_sym);
            assert!(std::ptr::fn_addr_eq(
                matches.next().unwrap().func_opt.unwrap(),
                Jwm::swap_direction as WMFuncType
            ));
            assert!(matches.next().is_none());
        }
        cfg.inner
            .keybindings
            .keys
            .retain(|k| k.function != "swap_direction");
        let available = |cfg: &Config| {
            cfg.effective_key_configs()
                .into_iter()
                .filter(|k| k.function == "swap_direction")
                .map(|k| k.key)
                .collect::<Vec<_>>()
        };
        assert_eq!(available(&cfg), ["Left", "Right", "Up", "Down"]);
        let mut occupied = defaults[0].clone();
        occupied.function = "minimize".into();
        occupied.argument = ArgumentConfig::Int(0);
        cfg.inner.keybindings.keys.push(occupied);
        cfg.inner.keybindings.chord.leader_modifier = vec!["Super".into(), "Shift".into()];
        cfg.inner.keybindings.chord.leader_key = "Right".into();
        assert_eq!(available(&cfg), ["Up", "Down"]);
        let mut custom = defaults[2].clone();
        custom.key = "F9".into();
        cfg.inner.keybindings.keys.push(custom);
        assert_eq!(available(&cfg), ["F9"]);
        assert!(
            cfg.convert_binding_argument(
                "swap_direction",
                &ArgumentConfig::String("diagonal".into())
            )
            .is_none()
        );
    }

    #[test]
    fn monitor_direction_keys_are_nonrepeating_and_preserve_overrides() {
        let mut cfg = Config::default();
        let keys = cfg.get_keys();
        for key in Config::monitor_direction_keys() {
            let binding = cfg.convert_key_config(&key).unwrap();
            let mask = if key.function == "send_monitor_direction" {
                Mods::SUPER | Mods::CONTROL | Mods::SHIFT
            } else {
                Mods::SUPER | Mods::CONTROL
            };
            assert_eq!(binding.mask, mask);
            let mut found = keys
                .iter()
                .filter(|k| k.mask == mask && k.key_sym == binding.key_sym);
            let actual = found.next().unwrap();
            assert!(!actual.repeatable);
            assert!(std::ptr::fn_addr_eq(
                actual.func_opt.unwrap(),
                binding.func_opt.unwrap()
            ));
            assert!(found.next().is_none());
        }
        let is_monitor = |k: &KeyConfig| k.function.ends_with("_monitor_direction");
        cfg.inner.keybindings.keys.retain(|k| !is_monitor(k));
        assert_eq!(
            cfg.effective_key_configs()
                .iter()
                .filter(|k| is_monitor(k))
                .count(),
            8
        );
        let mut defaults = Config::monitor_direction_keys();
        let mut occupied = defaults.next().unwrap();
        occupied.function = "minimize".into();
        occupied.argument = ArgumentConfig::Int(0);
        cfg.inner.keybindings.keys.push(occupied);
        let mut send = defaults.nth(3).unwrap();
        send.key = "F9".into();
        cfg.inner.keybindings.keys.push(send);
        let active: Vec<_> = cfg
            .effective_key_configs()
            .into_iter()
            .filter(is_monitor)
            .map(|k| k.key)
            .collect();
        assert_eq!(active, ["F9", "Right", "Up", "Down"]);
    }

    #[test]
    fn monitor_swap_defaults_and_legacy_fallbacks_preserve_custom_keys() {
        use crate::jwm::WMArgEnum;
        let mut cfg = Config::default();
        assert!(cfg.monitor_swap_fallback_keys().is_empty());
        for key in Config::default_monitor_swap_keys() {
            let binding = cfg.convert_key_config(&key).unwrap();
            assert!(!binding.repeatable);
            assert_eq!(
                cfg.get_keys()
                    .iter()
                    .filter(|k| k.mask == binding.mask && k.key_sym == binding.key_sym)
                    .count(),
                1
            );
            assert!(matches!(
                (&*key.key, binding.arg),
                ("comma", WMArgEnum::Int(-1)) | ("period", WMArgEnum::Int(1))
            ));
        }
        cfg.inner
            .keybindings
            .keys
            .retain(|key| key.function != "swapmon");
        assert_eq!(cfg.monitor_swap_fallback_keys().len(), 2);
        let mut occupied = Config::default_monitor_swap_keys()[0].clone();
        occupied.function = "minimize".into();
        cfg.inner.keybindings.keys.push(occupied);
        assert_eq!(cfg.monitor_swap_fallback_keys().len(), 1);
        assert_eq!(cfg.monitor_swap_fallback_keys()[0].key, "period");
        cfg.inner.keybindings.keys.pop();
        let mut explicit = Config::default_monitor_swap_keys()[0].clone();
        explicit.key = "F8".into();
        explicit.function = "swap_monitors".into();
        cfg.inner.keybindings.keys.push(explicit);
        assert!(
            cfg.monitor_swap_fallback_keys().is_empty(),
            "aliases count as an explicit action binding"
        );
        cfg.inner.keybindings.keys.pop();
        let fallback = Config::default_monitor_swap_keys()[1].clone();
        cfg.inner.keybindings.chord.leader_modifier = fallback.modifier;
        cfg.inner.keybindings.chord.leader_key = fallback.key;
        assert_eq!(cfg.monitor_swap_fallback_keys().len(), 1);
        assert_eq!(cfg.monitor_swap_fallback_keys()[0].key, "comma");
    }

    #[test]
    fn keypad_bindings_keep_their_own_symbols_and_configured_labels() {
        use super::k;

        let cases = [
            ("KP_Enter", k::KEY_KP_Enter),
            ("KP_Home", k::KEY_KP_Home),
            ("KP_Left", k::KEY_KP_Left),
            ("KP_Up", k::KEY_KP_Up),
            ("KP_Right", k::KEY_KP_Right),
            ("KP_Down", k::KEY_KP_Down),
            ("KP_Prior", k::KEY_KP_Page_Up),
            ("KP_Next", k::KEY_KP_Page_Down),
            ("KP_End", k::KEY_KP_End),
            ("KP_Begin", k::KEY_KP_Begin),
            ("KP_Insert", k::KEY_KP_Insert),
            ("KP_Delete", k::KEY_KP_Delete),
            ("Left", k::KEY_Left),
            ("Return", k::KEY_Return),
        ];
        let mut cfg = Config::default();
        cfg.inner.keybindings.keys = cases
            .iter()
            .map(|&(key, _)| KeyConfig {
                modifier: vec!["Control".into()],
                key: key.into(),
                function: "app_launcher".into(),
                argument: ArgumentConfig::Int(0),
            })
            .collect();
        let guide = cfg.effective_key_configs();
        let runtime = cfg.get_keys();
        for (index, (key, symbol)) in cases.into_iter().enumerate() {
            assert_eq!(guide[index].key, key);
            assert_eq!(runtime[index].key_sym, symbol);
            assert_eq!(runtime[index].mask, Mods::CONTROL);
        }
        assert!(cfg.parse_keysym("KP_Unknown").is_none());
        assert!(cfg.parse_keysym("kp_left").is_none());
    }

    #[test]
    fn effective_key_configs_follow_dispatch_order_except_for_generated_tag_keys() {
        let mut cfg = Config::default();
        cfg.inner.keybindings.keys.retain(|key| {
            !matches!(
                key.function.as_str(),
                "toggle_audio_recording"
                    | "monitor_layout"
                    | "toggle_tags_overview"
                    | "lock_monitor"
            )
        });
        cfg.inner.keybindings.keys.push(KeyConfig {
            modifier: vec!["Mod1".into()],
            key: "not_a_keysym".into(),
            function: "spawn".into(),
            argument: ArgumentConfig::StringVec(vec!["true".into()]),
        });

        let guide = cfg.effective_key_configs();
        assert!(!guide.iter().any(|key| key.key == "not_a_keysym"));
        let keys = cfg.get_keys();
        assert_eq!(guide.len() + cfg.tag_bindings().count(), keys.len());
        for (source, runtime) in guide.iter().zip(&keys) {
            let displayed = cfg.convert_key_config(source).expect("valid shortcut");
            assert_eq!(
                (displayed.mask, displayed.key_sym),
                (runtime.mask, runtime.key_sym)
            );
            assert!(std::ptr::fn_addr_eq(
                displayed.func_opt.unwrap(),
                runtime.func_opt.unwrap()
            ));
        }
    }

    #[test]
    fn legacy_key_list_gets_non_conflicting_audio_recording_fallback() {
        let mut cfg = Config::default();
        cfg.inner
            .keybindings
            .keys
            .retain(|key| key.function != "toggle_audio_recording");

        let guide = cfg.effective_key_configs();
        let audio = guide
            .iter()
            .find(|key| key.function == "toggle_audio_recording")
            .unwrap();
        assert_eq!(audio.key, "m");
        assert_eq!(
            cfg.parse_modifiers(&audio.modifier),
            Mods::ALT | Mods::CONTROL
        );
        let key_sym = cfg.parse_keysym("m").unwrap();
        let keys = cfg.get_keys();
        assert!(
            keys.iter()
                .any(|key| { key.key_sym == key_sym && key.mask == (Mods::ALT | Mods::CONTROL) })
        );
    }

    #[test]
    fn legacy_audio_fallback_does_not_override_occupied_chord() {
        let mut cfg = Config::default();
        cfg.inner
            .keybindings
            .keys
            .retain(|key| key.function != "toggle_audio_recording");
        cfg.inner.keybindings.keys.push(KeyConfig {
            modifier: vec!["Mod1".into(), "Control".into()],
            key: "m".into(),
            function: "spawn".into(),
            argument: ArgumentConfig::StringVec(vec!["true".into()]),
        });

        let guide = cfg.effective_key_configs();
        assert!(
            !guide
                .iter()
                .any(|key| key.function == "toggle_audio_recording")
        );
        assert!(guide.iter().any(|key| key.function == "spawn"
            && key.key == "m"
            && cfg.parse_modifiers(&key.modifier) == (Mods::ALT | Mods::CONTROL)));
        let key_sym = cfg.parse_keysym("m").unwrap();
        let matches = cfg
            .get_keys()
            .into_iter()
            .filter(|key| key.key_sym == key_sym && key.mask == (Mods::ALT | Mods::CONTROL))
            .count();
        assert_eq!(matches, 1);
    }

    #[test]
    fn legacy_key_list_gets_non_conflicting_monitor_layout_fallback() {
        let mut cfg = Config::default();
        cfg.inner
            .keybindings
            .keys
            .retain(|key| key.function != "monitor_layout");

        let key_sym = cfg.parse_keysym("o").unwrap();
        let keys = cfg.get_keys();
        assert!(
            keys.iter()
                .any(|key| { key.key_sym == key_sym && key.mask == (Mods::ALT | Mods::CONTROL) })
        );
    }

    #[test]
    fn legacy_monitor_layout_fallback_does_not_override_occupied_chord() {
        let mut cfg = Config::default();
        cfg.inner
            .keybindings
            .keys
            .retain(|key| key.function != "monitor_layout");
        cfg.inner.keybindings.keys.push(KeyConfig {
            modifier: vec!["Mod1".into(), "Control".into()],
            key: "o".into(),
            function: "spawn".into(),
            argument: ArgumentConfig::StringVec(vec!["true".into()]),
        });

        let key_sym = cfg.parse_keysym("o").unwrap();
        let matches = cfg
            .get_keys()
            .into_iter()
            .filter(|key| key.key_sym == key_sym && key.mask == (Mods::ALT | Mods::CONTROL))
            .count();
        assert_eq!(matches, 1);
    }

    #[test]
    fn legacy_key_list_gets_non_conflicting_tags_overview_fallback() {
        let mut cfg = Config::default();
        cfg.inner
            .keybindings
            .keys
            .retain(|key| key.function != "toggle_tags_overview");

        let key_sym = cfg.parse_keysym("o").unwrap();
        let keys = cfg.get_keys();
        assert!(
            keys.iter()
                .any(|key| { key.key_sym == key_sym && key.mask == Mods::ALT })
        );
    }

    #[test]
    fn legacy_tags_overview_fallback_does_not_override_occupied_chord() {
        let mut cfg = Config::default();
        cfg.inner
            .keybindings
            .keys
            .retain(|key| key.function != "toggle_tags_overview");
        cfg.inner.keybindings.keys.push(KeyConfig {
            modifier: vec!["Mod1".into()],
            key: "o".into(),
            function: "spawn".into(),
            argument: ArgumentConfig::StringVec(vec!["true".into()]),
        });

        let key_sym = cfg.parse_keysym("o").unwrap();
        let matches = cfg
            .get_keys()
            .into_iter()
            .filter(|key| key.key_sym == key_sym && key.mask == Mods::ALT)
            .count();
        assert_eq!(matches, 1);
    }

    /// A key list written before the per-monitor lock existed has no chord
    /// for it, and that chord is the whole feature from the keyboard: it
    /// locks the monitor in use, and over a shade it asks for the password
    /// that lifts it.
    #[test]
    fn legacy_key_list_gets_non_conflicting_monitor_lock_fallback() {
        let mut cfg = Config::default();
        cfg.inner
            .keybindings
            .keys
            .retain(|key| key.function != "lock_monitor");

        let key_sym = cfg.parse_keysym("Escape").unwrap();
        let chord = Mods::ALT | Mods::CONTROL | Mods::SHIFT;
        let keys = cfg.get_keys();
        assert!(
            keys.iter()
                .any(|key| { key.key_sym == key_sym && key.mask == chord })
        );
        // The session lock keeps its own chord either way.
        assert!(
            keys.iter()
                .any(|key| key.key_sym == key_sym && key.mask == (Mods::ALT | Mods::CONTROL))
        );
    }

    #[test]
    fn legacy_monitor_lock_fallback_does_not_override_occupied_chord() {
        let mut cfg = Config::default();
        cfg.inner
            .keybindings
            .keys
            .retain(|key| key.function != "lock_monitor");
        cfg.inner.keybindings.keys.push(KeyConfig {
            modifier: vec!["Mod1".into(), "Control".into(), "Shift".into()],
            key: "Escape".into(),
            function: "spawn".into(),
            argument: ArgumentConfig::StringVec(vec!["true".into()]),
        });

        let key_sym = cfg.parse_keysym("Escape").unwrap();
        let chord = Mods::ALT | Mods::CONTROL | Mods::SHIFT;
        let matches = cfg
            .get_keys()
            .into_iter()
            .filter(|key| key.key_sym == key_sym && key.mask == chord)
            .count();
        assert_eq!(matches, 1);
    }

    #[test]
    fn legacy_duplicate_shortcuts_are_migrated_in_memory_when_targets_are_free() {
        let mut config = Config::default();
        config
            .inner
            .keybindings
            .keys
            .iter_mut()
            .find(|binding| binding.function == "togglescratchpad" && binding.key == "c")
            .unwrap()
            .modifier = vec!["Mod1".into(), "Shift".into()];
        config
            .inner
            .keybindings
            .keys
            .iter_mut()
            .find(|binding| binding.function == "togglesticky" && binding.key == "s")
            .unwrap()
            .modifier = vec!["Mod1".into(), "Shift".into()];

        let guide = config.effective_key_configs();
        for (action, key) in [("togglescratchpad", "c"), ("togglesticky", "s")] {
            let binding = guide
                .iter()
                .find(|binding| binding.function == action && binding.key == key)
                .unwrap();
            assert_eq!(
                config.parse_modifiers(&binding.modifier),
                Mods::ALT | Mods::CONTROL
            );
        }
        let c = config.parse_keysym("c").unwrap();
        let s = config.parse_keysym("s").unwrap();
        let keys = config.get_keys();
        assert!(keys.iter().any(|binding| {
            binding.mask == (Mods::ALT | Mods::CONTROL)
                && binding.key_sym == c
                && matches!(
                    &binding.arg,
                    crate::jwm::WMArgEnum::StringVec(command)
                        if command.first().is_some_and(|name| name == "calc")
                )
        }));
        assert!(keys.iter().any(|binding| {
            binding.mask == (Mods::ALT | Mods::CONTROL) && binding.key_sym == s
        }));
    }

    #[test]
    fn batch_enable_rejects_invalid_dormant_fade_without_partial_apply() {
        let mut cfg = Config::default();
        cfg.inner.behavior.fading = false;
        cfg.inner.behavior.fade_in_step = 0.0;
        assert!(!cfg.diagnostics().has_errors());
        let gap = cfg.gap_px();
        let error = cfg
            .set_values(&[
                ("appearance.gap_px".into(), serde_json::json!(12)),
                ("behavior.fading".into(), serde_json::json!(true)),
            ])
            .unwrap_err();
        assert!(error.contains("behavior.fade_in_step"));
        assert_eq!(cfg.gap_px(), gap);
        assert!(!cfg.behavior().fading);
    }

    #[test]
    fn spawn_argv_nul_is_rejected_by_diagnostics_and_conversion() {
        let mut cfg = Config::default();
        for argument in [vec!["tr\0ue".into()], vec!["true".into(), "value\0".into()]] {
            let binding = KeyConfig {
                modifier: vec![],
                key: "a".into(),
                function: "spawn".into(),
                argument: ArgumentConfig::StringVec(argument),
            };
            assert!(cfg.convert_key_config(&binding).is_none());
            let button = ButtonConfig {
                click_type: "ClkRootWin".into(),
                modifier: vec![],
                button: 3,
                function: "spawn".into(),
                argument: binding.argument.clone(),
            };
            assert!(cfg.convert_button_config(&button).is_none());
            cfg.inner.keybindings.chord.leader_key = "F9".into();
            cfg.inner.keybindings.chord.bindings = vec![binding.clone()];
            assert!(cfg.compile_chord().unwrap().bindings.is_empty());
            cfg.inner.keybindings.keys = vec![binding];
            cfg.inner.mouse_bindings.buttons = vec![button];
            let diagnostics = cfg.diagnostics();
            assert!(!diagnostics.has_errors(), "{diagnostics}");
            assert!(
                diagnostics
                    .issues()
                    .iter()
                    .all(|issue| issue.level == ConfigDiagnosticLevel::Warning)
            );
            assert!(diagnostics.issues().iter().any(
                |issue| issue.path.starts_with("keybindings") && issue.message.contains("NUL")
            ));
            assert!(
                diagnostics
                    .issues()
                    .iter()
                    .any(|issue| issue.path.starts_with("mouse_bindings")
                        && issue.message.contains("NUL"))
            );
        }
        assert!(crate::command_line::valid_command_argv(&[
            "true".into(),
            String::new()
        ]));
    }

    #[test]
    fn client_button_ownership_follows_exact_custom_modifiers_and_replaces_defaults() {
        let mut config = Config::default();
        config.inner.mouse_bindings.buttons = vec![ButtonConfig {
            click_type: "ClkClientWin".into(),
            modifier: vec!["Mod4".into(), "Control".into()],
            button: 1,
            function: "movemouse".into(),
            argument: ArgumentConfig::Int(0),
        }];
        assert!(config.claims_client_button(1, (Mods::SUPER | Mods::CONTROL).bits()));
        for mods in [
            Mods::empty(),
            Mods::ALT,
            Mods::SUPER,
            Mods::CONTROL,
            Mods::SUPER | Mods::CONTROL | Mods::SHIFT,
        ] {
            assert!(!config.claims_client_button(1, mods.bits()));
        }
        assert!(!config.claims_client_button(3, (Mods::SUPER | Mods::CONTROL).bits()));
        config.inner.mouse_bindings.buttons[0].click_type = "ClkRootWin".into();
        assert!(!config.claims_client_button(1, (Mods::SUPER | Mods::CONTROL).bits()));
        config.inner.mouse_bindings.buttons[0].click_type = "ClkClientWin".into();
        config.inner.mouse_bindings.buttons[0].function = "invalid_action".into();
        assert!(!config.claims_client_button(1, (Mods::SUPER | Mods::CONTROL).bits()));
    }

    #[test]
    fn mouse_button_zero_never_reaches_grabs() {
        let cfg = Config::default();
        let mut button = ButtonConfig {
            click_type: "ClkClientWin".into(),
            modifier: vec!["Mod1".into()],
            button: 0,
            function: "killclient".into(),
            argument: ArgumentConfig::Int(0),
        };
        assert!(cfg.convert_button_config(&button).is_none());
        button.button = 8;
        assert!(
            cfg.convert_button_config(&button).is_some(),
            "side buttons work on x11rb and Wayland"
        );
    }

    #[test]
    fn tag_mask_and_factor_bindings_accept_toml_integers() {
        let cfg = Config::default();
        for function in ["view", "tag", "toggleview", "toggletag"] {
            let binding: KeyConfig = toml::from_str(&format!(
                "modifier = [\"Mod1\"]\nkey = \"F10\"\nfunction = \"{function}\"\nargument = 512"
            ))
            .unwrap();
            assert!(matches!(binding.argument, ArgumentConfig::Int(512)));
            let compiled = cfg.convert_key_config(&binding).expect(function);
            assert!(
                matches!(compiled.arg, crate::jwm::WMArgEnum::UInt(512)),
                "{function} must receive its mask"
            );
            let mut all = binding.clone();
            all.argument = ArgumentConfig::Int(-1);
            let compiled = cfg.convert_key_config(&all).expect(function);
            assert!(matches!(
                compiled.arg,
                crate::jwm::WMArgEnum::UInt(u32::MAX)
            ));
            let mut text = binding.clone();
            text.argument = ArgumentConfig::String("2".into());
            assert!(cfg.convert_key_config(&text).is_none());
        }
        let binding: KeyConfig = toml::from_str(
            "modifier = [\"Mod1\"]\nkey = \"o\"\nfunction = \"setcfact\"\nargument = 0",
        )
        .unwrap();
        let compiled = cfg.convert_key_config(&binding).expect("setcfact");
        assert!(matches!(compiled.arg, crate::jwm::WMArgEnum::Float(f) if f == 0.0));
        assert_eq!(
            Config::binding_argument_expectation("view"),
            ("tag-mask integer", "1")
        );
        assert_eq!(
            Config::binding_argument_expectation("resize_vertical").0,
            "floating-point"
        );
    }

    #[test]
    fn numeric_action_bindings_reject_silent_noop_argument_types() {
        let mut cfg = Config::default();
        for (function, valid, invalid) in [
            (
                "incnmaster",
                ArgumentConfig::Int(1),
                ArgumentConfig::Float(1.0),
            ),
            (
                "focusstack",
                ArgumentConfig::Int(-1),
                ArgumentConfig::String("next".into()),
            ),
            (
                "setmfact",
                ArgumentConfig::Float(0.05),
                ArgumentConfig::Int(1),
            ),
        ] {
            let mut binding = KeyConfig {
                modifier: vec![],
                key: "a".into(),
                function: function.into(),
                argument: valid,
            };
            assert!(cfg.convert_key_config(&binding).is_some());
            binding.argument = invalid;
            assert!(cfg.convert_key_config(&binding).is_none());
            cfg.inner.keybindings.keys = vec![binding.clone()];
            cfg.inner.keybindings.chord.leader_key = "F9".into();
            cfg.inner.keybindings.chord.bindings = vec![binding.clone()];
            assert!(cfg.compile_chord().unwrap().bindings.is_empty());
            let button = ButtonConfig {
                click_type: "ClkRootWin".into(),
                modifier: vec![],
                button: 3,
                function: function.into(),
                argument: binding.argument,
            };
            assert!(cfg.convert_button_config(&button).is_none());
            cfg.inner.mouse_bindings.buttons = vec![button];
            let diagnostics = cfg.diagnostics();
            assert!(!diagnostics.has_errors(), "{diagnostics}");
            assert!(
                diagnostics
                    .issues()
                    .iter()
                    .all(|issue| issue.level == ConfigDiagnosticLevel::Warning)
            );
            for path in [
                "keybindings.keys[0].argument",
                "keybindings.chord.bindings[0].argument",
                "mouse_bindings.buttons[0].argument",
            ] {
                assert!(
                    diagnostics
                        .issues()
                        .iter()
                        .any(|issue| issue.path == path && issue.message.contains("requires"))
                );
            }
        }
    }

    #[test]
    fn saved_legacy_invalid_bindings_load_with_warnings_and_preserve_valid_settings() {
        let path = temporary_config_path("legacy-invalid-bindings");
        let mut cfg = Config::default();
        cfg.inner.appearance.gap_px = 23;
        cfg.inner.keybindings.keys = vec![
            KeyConfig {
                modifier: vec![],
                key: "a".into(),
                function: "spawn".into(),
                argument: ArgumentConfig::StringVec(vec!["true".into(), "bad\0arg".into()]),
            },
            KeyConfig {
                modifier: vec![],
                key: "b".into(),
                function: "setmfact".into(),
                argument: ArgumentConfig::Int(1),
            },
        ];
        cfg.inner.keybindings.chord.leader_key = "F9".into();
        cfg.inner.keybindings.chord.timeout_ms = super::default_chord_timeout();
        cfg.inner.keybindings.chord.bindings = cfg.inner.keybindings.keys.clone();
        cfg.inner.mouse_bindings.buttons = cfg
            .inner
            .keybindings
            .keys
            .iter()
            .enumerate()
            .map(|(index, binding)| ButtonConfig {
                click_type: "ClkRootWin".into(),
                modifier: vec![],
                button: index as u8 + 1,
                function: binding.function.clone(),
                argument: binding.argument.clone(),
            })
            .collect();
        cfg.save_to_file(&path).unwrap();
        let loaded = Config::load_from_file(&path).unwrap();
        assert_eq!(loaded.gap_px(), 23);
        assert_eq!(loaded.inner.keybindings.keys.len(), 2);
        let diagnostics = loaded.diagnostics();
        assert!(!diagnostics.has_errors(), "{diagnostics}");
        for path in [
            "keybindings.keys[0].argument",
            "keybindings.keys[1].argument",
            "keybindings.chord.bindings[0].argument",
            "keybindings.chord.bindings[1].argument",
            "mouse_bindings.buttons[0].argument",
            "mouse_bindings.buttons[1].argument",
        ] {
            assert_eq!(
                diagnostics
                    .issues()
                    .iter()
                    .filter(
                        |issue| issue.path == path && issue.level == ConfigDiagnosticLevel::Warning
                    )
                    .count(),
                1,
                "{diagnostics}"
            );
        }
        assert!(diagnostics.issues().iter().all(|issue| {
            issue.message.contains("this binding will be ignored") && issue.hint.is_some()
        }));
        assert!(
            loaded
                .inner
                .keybindings
                .keys
                .iter()
                .all(|binding| loaded.convert_key_config(binding).is_none())
        );
        assert!(loaded.get_buttons().is_empty());
        assert!(loaded.compile_chord().unwrap().bindings.is_empty());
        std::fs::remove_file(path).unwrap();
    }

    // Explicit data-only adapter: avoid Config::default(), whose default keys
    // may probe the environment. This exercises real setters and diagnostics,
    // but not CONFIG publication, IPC, backend application, events or replies.
    fn validated_value_fixture(height: i32) -> Config {
        let inner: TomlConfig = serde_json::from_value(serde_json::json!({
            "appearance": {
                "border_px": 3, "gap_px": 5, "snap": 32,
                "system_ui_font": "sans 11", "status_bar_padding": 5,
                "status_bar_height": height
            },
            "behavior": {
                "focus_follows_new_window": false,
                "resize_hints": true, "lock_fullscreen": true
            },
            "status_bar": { "name": "fixture", "show_bar": false },
            "colors": {
                "dark_sea_green1": "#afffd7", "dark_sea_green2": "#afffaf",
                "pale_turquoise1": "#afffff", "light_sky_blue1": "#afd7ff",
                "grey84": "#d7d7d7", "cyan": "#00ffd7",
                "white": "#ffffff", "black": "#000000",
                "transparent": 0, "opaque": 255
            },
            "keybindings": { "modkey": "Mod1", "keys": [] },
            "mouse_bindings": { "buttons": [] },
            "rules": [],
            "layout": { "m_fact": 0.55, "n_master": 1, "tags_length": 9 }
        }))
        .unwrap();
        let config = Config {
            inner,
            legacy_edge_shell: None,
            gesture_policy_generation: super::next_gesture_policy_generation(),
        };
        let diagnostics = config.diagnostics();
        assert!(!diagnostics.has_errors(), "{diagnostics}");
        config
    }

    #[test]
    fn validated_value_rejects_enabling_bar_with_nonpositive_height() {
        for height in [0, -1] {
            let source = validated_value_fixture(height);
            let before = serde_json::to_value(&source.inner).unwrap();
            let error = source
                .with_validated_value("status_bar.show_bar", &serde_json::json!(true))
                .err()
                .expect("enabling a zero/negative-height bar must be rejected");
            assert!(error.contains("appearance.status_bar_height"));
            assert_eq!(serde_json::to_value(&source.inner).unwrap(), before);

            let mut batch = source.clone();
            let batch_error = batch
                .set_values(&[("status_bar.show_bar".into(), serde_json::json!(true))])
                .unwrap_err();
            assert_eq!(error, batch_error);
            assert_eq!(serde_json::to_value(&batch.inner).unwrap(), before);
            let disabled = source
                .with_validated_value("status_bar.show_bar", &serde_json::json!(false))
                .unwrap();
            assert_eq!(serde_json::to_value(&disabled.inner).unwrap(), before);
        }
    }

    #[test]
    fn bar_positions_are_backwards_compatible_and_monitor_overrides_are_explicit() {
        use xbar_core::placement::BarEdge;
        let mut config = validated_value_fixture(42);
        // Exercise the explicit single-bar compatibility mode. With no
        // ownership table the shared desktop shell is enabled by default and
        // intentionally places its primary bar at the top.
        config
            .set_values(&[("desktop_shell.enabled".into(), serde_json::json!(false))])
            .unwrap();
        assert_eq!(config.status_bar_position(), BarEdge::Top);
        assert!(config.status_bar_config().monitors.is_empty());
        for (name, edge) in [
            ("top", BarEdge::Top),
            ("bottom", BarEdge::Bottom),
            ("left", BarEdge::Left),
            ("right", BarEdge::Right),
        ] {
            config
                .set_values(&[("status_bar.position".into(), serde_json::json!(name))])
                .unwrap();
            assert_eq!(config.status_bar_position_for_monitor(8), edge);
        }
        config
            .set_values(&[(
                "status_bar.monitors".into(),
                serde_json::json!([
                    {"monitor": 0, "position": "bottom"}, {"monitor": 2, "position": "left"}
                ]),
            )])
            .unwrap();
        assert_eq!(config.status_bar_position_for_monitor(0), BarEdge::Bottom);
        assert_eq!(config.status_bar_position_for_monitor(2), BarEdge::Left);
        assert_eq!(config.status_bar_position_for_monitor(1), BarEdge::Right);
        let serialized = toml::to_string(&config.inner).unwrap();
        let loaded: TomlConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(loaded.status_bar.monitors, config.inner.status_bar.monitors);
    }

    #[test]
    fn four_edge_bar_layout_is_opt_in_and_keeps_the_single_edge_preference() {
        use super::StatusBarLayout;
        use xbar_core::placement::BarEdge;
        let mut config = validated_value_fixture(42);
        // Legacy four-edge owns the shell while selected, then returns to
        // the actual legacy single-bar preference. An absent legacy table
        // instead returns to the new default shared hover shell.
        config.legacy_edge_shell = Some(xbar_core::edge_shell::EdgeShellConfig {
            enabled: false,
            ..Default::default()
        });
        config.inner.status_bar.name = STATUS_BAR_NAME.into();
        assert_eq!(config.status_bar_layout(), StatusBarLayout::Single);
        config
            .set_values(&[("status_bar.position".into(), serde_json::json!("right"))])
            .unwrap();
        config
            .set_values(&[("status_bar.layout".into(), serde_json::json!("four-edge"))])
            .unwrap();
        assert!(config.status_bar_four_edge());
        assert_eq!(config.status_bar_position(), BarEdge::Right);
        assert_eq!(config.status_bar_position_for_monitor(0), BarEdge::Top);
        let serialized = toml::to_string(&config.inner).unwrap();
        let loaded: TomlConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(loaded.status_bar.layout, StatusBarLayout::FourEdge);
        config
            .set_values(&[("status_bar.layout".into(), serde_json::json!("single"))])
            .unwrap();
        assert_eq!(config.status_bar_position_for_monitor(0), BarEdge::Right);
        let before = serde_json::to_value(&config.inner).unwrap();
        assert!(
            config
                .set_values(&[("status_bar.layout".into(), serde_json::json!("four"))])
                .is_err()
        );
        assert_eq!(serde_json::to_value(&config.inner).unwrap(), before);
    }

    #[test]
    fn default_shared_shell_preserves_single_bar_and_monitor_preferences_for_disable() {
        use xbar_core::placement::BarEdge;
        let mut config = validated_value_fixture(42);
        config
            .set_values(&[
                ("status_bar.position".into(), serde_json::json!("right")),
                (
                    "status_bar.monitors".into(),
                    serde_json::json!([{"monitor": 2, "position": "bottom"}]),
                ),
            ])
            .unwrap();
        assert!(config.desktop_shell_enabled());
        assert_eq!(config.desktop_shell_source().as_str(), "default");
        assert_eq!(config.status_bar_position(), BarEdge::Right);
        assert_eq!(config.status_bar_position_for_monitor(0), BarEdge::Top);
        assert_eq!(config.status_bar_position_for_monitor(2), BarEdge::Top);
        let saved = config.status_bar_config().clone();

        config
            .set_values(&[("desktop_shell.enabled".into(), serde_json::json!(false))])
            .unwrap();
        assert_eq!(config.status_bar_position_for_monitor(0), BarEdge::Right);
        assert_eq!(config.status_bar_position_for_monitor(2), BarEdge::Bottom);
        assert_eq!(config.status_bar_config().position, saved.position);
        assert_eq!(config.status_bar_config().monitors, saved.monitors);

        config
            .set_values(&[("desktop_shell.enabled".into(), serde_json::json!(true))])
            .unwrap();
        assert_eq!(config.status_bar_position_for_monitor(2), BarEdge::Top);
        assert_eq!(config.status_bar_config().position, saved.position);
        assert_eq!(config.status_bar_config().monitors, saved.monitors);
    }

    #[test]
    fn legacy_status_bar_toml_defaults_to_a_single_panel() {
        use super::{StatusBarConfig, StatusBarLayout};
        use xbar_core::placement::BarEdge;
        let bar: StatusBarConfig =
            toml::from_str("name = 'tao_glow_bar'\nshow_bar = true\nposition = 'left'\n").unwrap();
        assert_eq!(bar.layout, StatusBarLayout::Single);
        assert_eq!(bar.position, BarEdge::Left);
    }

    #[test]
    fn legacy_four_edge_layout_uses_shared_host_for_every_frontend() {
        let mut config = validated_value_fixture(42);
        config.inner.status_bar.name = "tao_pixels_bar".into();
        let migrated = config
            .with_validated_value("status_bar.layout", &serde_json::json!("four-edge"))
            .unwrap();
        assert!(migrated.desktop_shell_enabled());
        assert_eq!(migrated.desktop_shell_source().as_str(), "legacy_four_edge");
    }

    #[test]
    fn legacy_shell_hot_reload_keeps_last_valid_modes_and_respects_new_owner() {
        let path = temporary_config_path("legacy-shell-reload");
        let mut config = validated_value_fixture(42);
        config.legacy_edge_shell = Some(xbar_core::edge_shell::EdgeShellConfig::default());
        std::fs::write(
            &path,
            "[edge_shell]\nenabled=true\nleft='always'\nright='disabled'\n",
        )
        .unwrap();
        let changed = Config::legacy_edge_shell_from_file(&path);
        let mut updated = config.with_refreshed_legacy_desktop_shell(changed).unwrap();
        assert_eq!(
            updated.desktop_shell_config().left,
            xbar_core::edge_shell::RevealMode::Always
        );
        assert_eq!(
            updated.desktop_shell_config().right,
            xbar_core::edge_shell::RevealMode::Disabled
        );
        std::fs::write(&path, "[edge_shell]\nleft='invalid'\n").unwrap();
        assert!(
            updated
                .with_refreshed_legacy_desktop_shell(Config::legacy_edge_shell_from_file(&path))
                .is_none()
        );
        assert_eq!(
            updated.desktop_shell_config().left,
            xbar_core::edge_shell::RevealMode::Always
        );
        updated
            .set_values(&[("desktop_shell.enabled".into(), serde_json::json!(false))])
            .unwrap();
        assert!(
            updated
                .with_refreshed_legacy_desktop_shell(config.legacy_edge_shell.clone())
                .is_none()
        );
        assert!(!updated.desktop_shell_enabled());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn migrated_hover_shell_survives_top_frontend_switches() {
        let mut config = validated_value_fixture(42);
        config.legacy_edge_shell = Some(xbar_core::edge_shell::EdgeShellConfig::default());
        let before = config.desktop_shell_config();
        assert!(before.enabled);
        assert_eq!(config.desktop_shell_source().as_str(), "legacy_edge_shell");
        for name in ["tao_glow_bar", "tao_pixels_bar", "tauri_leptos_bar"] {
            config
                .set_values(&[("status_bar.name".into(), serde_json::json!(name))])
                .unwrap();
            assert_eq!(config.desktop_shell_config(), before);
        }
        config
            .set_values(&[("desktop_shell.enabled".into(), serde_json::json!(false))])
            .unwrap();
        assert!(!config.desktop_shell_enabled());
    }

    #[test]
    fn explicit_shared_shell_overrides_legacy_and_restores_saved_edge_when_disabled() {
        let mut config = validated_value_fixture(42);
        assert!(config.desktop_shell_enabled());
        config
            .set_values(&[
                ("status_bar.position".into(), serde_json::json!("right")),
                ("status_bar.layout".into(), serde_json::json!("four-edge")),
                ("desktop_shell.enabled".into(), serde_json::json!(false)),
            ])
            .unwrap();
        assert!(!config.desktop_shell_enabled());
        assert!(!config.status_bar_four_edge());
        assert_eq!(
            config.status_bar_position_for_monitor(0),
            xbar_core::BarEdge::Right
        );
        assert_eq!(config.desktop_shell_source().as_str(), "desktop_shell");
        config
            .set_values(&[
                ("desktop_shell.enabled".into(), serde_json::json!(true)),
                ("desktop_shell.left".into(), serde_json::json!("hover")),
                ("desktop_shell.bottom".into(), serde_json::json!("disabled")),
            ])
            .unwrap();
        assert_eq!(
            config.status_bar_position_for_monitor(0),
            xbar_core::BarEdge::Top
        );
        let encoded = toml::to_string(&config.inner).unwrap();
        let loaded: TomlConfig = toml::from_str(&encoded).unwrap();
        assert_eq!(loaded.desktop_shell, config.inner.desktop_shell);
        let before = serde_json::to_value(&config.inner).unwrap();
        for (key, value) in [
            ("desktop_shell.hide_delay_ms", serde_json::json!(5001)),
            ("desktop_shell.trigger_pixels", serde_json::json!(0)),
            ("desktop_shell.left", serde_json::json!("sometimes")),
            ("desktop_shell", serde_json::json!({"unknown":true})),
        ] {
            assert!(config.set_values(&[(key.into(), value)]).is_err());
            assert_eq!(serde_json::to_value(&config.inner).unwrap(), before);
        }
    }

    #[test]
    fn invalid_bar_orientation_and_monitor_batches_leave_configuration_unchanged() {
        let mut config = validated_value_fixture(42);
        let before = serde_json::to_value(&config.inner).unwrap();
        for (key, value) in [
            ("status_bar.position", serde_json::json!("center")),
            ("status_bar.position", serde_json::json!(2)),
            (
                "status_bar.monitors",
                serde_json::json!([{"monitor":-1,"position":"left"}]),
            ),
            (
                "status_bar.monitors",
                serde_json::json!([{"monitor":0,"position":"left"},{"monitor":0,"position":"right"}]),
            ),
            ("appearance.status_bar_height", serde_json::json!(0)),
            ("appearance.status_bar_height", serde_json::json!(513)),
            ("appearance.status_bar_padding", serde_json::json!(-1)),
        ] {
            assert!(
                config
                    .set_values(&[
                        ("status_bar.position".into(), serde_json::json!("left")),
                        (key.into(), value)
                    ])
                    .is_err()
            );
            assert_eq!(serde_json::to_value(&config.inner).unwrap(), before);
        }
    }

    #[test]
    fn validated_value_accepts_enabling_bar_with_positive_height() {
        for height in [1, 42] {
            let source = validated_value_fixture(height);
            let before = serde_json::to_value(&source.inner).unwrap();
            let updated = source
                .with_validated_value("status_bar.show_bar", &serde_json::json!(true))
                .unwrap();
            assert!(updated.inner.status_bar.show_bar);
            assert_eq!(updated.inner.appearance.status_bar_height, height);
            assert_eq!(serde_json::to_value(&source.inner).unwrap(), before);
            let mut batch = source.clone();
            batch
                .set_values(&[("status_bar.show_bar".into(), serde_json::json!(true))])
                .unwrap();
            assert_eq!(
                serde_json::to_value(&updated.inner).unwrap(),
                serde_json::to_value(&batch.inner).unwrap()
            );
        }
    }

    #[test]
    fn validated_value_rejects_an_unrelated_existing_semantic_error() {
        let mut source = validated_value_fixture(42);
        source.inner.layout.m_fact = 9.0;
        let before = serde_json::to_value(&source.inner).unwrap();
        assert!(
            source
                .with_validated_value("appearance.gap_px", &serde_json::json!(12))
                .is_err()
        );
        assert_eq!(serde_json::to_value(&source.inner).unwrap(), before);
    }

    #[test]
    fn async_flip_is_explicit_hot_tunable_and_not_a_template_migration() {
        let mut cfg = Config::default();
        let key = "behavior.wayland_allow_async_flip";
        assert!(!cfg.behavior().wayland_allow_async_flip);
        let defaults = toml::to_string(&cfg.inner).unwrap();
        assert!(!defaults.contains("wayland_allow_async_flip"));
        assert!(!defaults.contains("wayland_mixed_refresh"));
        let mixed = "behavior.wayland_mixed_refresh";
        cfg.set_value(mixed, &serde_json::json!(true)).unwrap();
        assert!(cfg.behavior().wayland_mixed_refresh);
        assert!(cfg.set_value(mixed, &serde_json::json!(1)).is_err());
        assert!(!cfg.behavior().wayland_allow_async_flip);
        cfg.set_value(mixed, &serde_json::json!(false)).unwrap();
        cfg.set_value(key, &serde_json::json!(true)).unwrap();
        assert!(cfg.behavior().wayland_allow_async_flip);
        assert!(
            toml::to_string(&cfg.inner)
                .unwrap()
                .contains("wayland_allow_async_flip = true")
        );
        assert!(cfg.set_value(key, &serde_json::json!("false")).is_err());
        assert!(cfg.behavior().wayland_allow_async_flip);
        cfg.set_value(key, &serde_json::json!(false)).unwrap();
        assert_eq!(toml::to_string(&cfg.inner).unwrap(), defaults);
    }

    #[test]
    fn set_values_applies_valid_batch_atomically() {
        let mut cfg = Config::default();
        let changes = vec![
            ("appearance.gap_px".to_string(), serde_json::json!(12)),
            ("layout.m_fact".to_string(), serde_json::json!(0.6)),
        ];

        cfg.set_values(&changes).unwrap();

        assert_eq!(cfg.gap_px(), 12);
        assert_eq!(cfg.m_fact(), 0.6);
    }

    #[test]
    fn set_values_rejects_invalid_batch_without_partial_apply() {
        let mut cfg = Config::default();
        let original_gap = cfg.gap_px();
        let original_m_fact = cfg.m_fact();
        let changes = vec![
            ("appearance.gap_px".to_string(), serde_json::json!(12)),
            ("layout.m_fact".to_string(), serde_json::json!(9.0)),
        ];

        assert!(cfg.set_values(&changes).is_err());
        assert_eq!(cfg.gap_px(), original_gap);
        assert_eq!(cfg.m_fact(), original_m_fact);
    }

    #[test]
    fn recording_fps_hot_override_is_range_checked() {
        let mut cfg = Config::default();
        cfg.set_value("behavior.recording_fps", &serde_json::json!(30))
            .unwrap();
        assert_eq!(cfg.behavior().recording_fps, 30);
        assert!(
            cfg.set_value("behavior.recording_fps", &serde_json::json!(0))
                .is_err()
        );
        assert_eq!(cfg.behavior().recording_fps, 30);
    }

    #[test]
    fn screenshot_freeze_is_hot_tunable() {
        let mut cfg = Config::default();
        cfg.set_value(
            "behavior.screenshot_freeze_enabled",
            &serde_json::json!(false),
        )
        .unwrap();
        assert!(!cfg.behavior().screenshot_freeze_enabled);
        assert!(
            cfg.set_value(
                "behavior.screenshot_freeze_enabled",
                &serde_json::json!("false"),
            )
            .is_err()
        );
    }

    #[test]
    fn set_value_rejects_geometry_and_n_master_that_overflow_the_signed_pipeline() {
        let mut cfg = Config::default();
        let original_border = cfg.border_px();
        let original_gap = cfg.gap_px();
        let original_n_master = cfg.n_master();

        assert!(
            cfg.set_value("appearance.border_px", &serde_json::json!(u32::MAX))
                .is_err()
        );
        assert!(
            cfg.set_value("appearance.gap_px", &serde_json::json!(u32::MAX))
                .is_err()
        );
        assert!(
            cfg.set_value("appearance.snap", &serde_json::json!(u32::MAX))
                .is_err()
        );
        assert!(
            cfg.set_value("layout.n_master", &serde_json::json!(MAX_N_MASTER + 1))
                .is_err()
        );
        assert_eq!(cfg.border_px(), original_border);
        assert_eq!(cfg.gap_px(), original_gap);
        assert_eq!(cfg.n_master(), original_n_master);

        cfg.set_value("layout.n_master", &serde_json::json!(MAX_N_MASTER))
            .unwrap();
        assert_eq!(cfg.n_master(), MAX_N_MASTER);
        cfg.set_value("appearance.border_px", &serde_json::json!(8))
            .unwrap();
        assert_eq!(cfg.border_px(), 8);
    }

    #[test]
    fn recording_audio_hot_overrides_are_validated() {
        let mut cfg = Config::default();
        cfg.set_value(
            "behavior.recording_audio_enabled",
            &serde_json::json!(false),
        )
        .unwrap();
        cfg.set_value(
            "behavior.recording_audio_device",
            &serde_json::json!("hw:1,0"),
        )
        .unwrap();
        cfg.set_value(
            "behavior.recording_audio_bitrate",
            &serde_json::json!("160k"),
        )
        .unwrap();
        assert!(!cfg.behavior().recording_audio_enabled);
        assert_eq!(cfg.behavior().recording_audio_device, "hw:1,0");
        assert_eq!(cfg.behavior().recording_audio_bitrate, "160k");
        assert!(
            cfg.set_value("behavior.recording_audio_device", &serde_json::json!(""))
                .is_err()
        );
    }

    #[test]
    fn standalone_audio_backend_and_format_are_validated() {
        let mut cfg = Config::default();
        cfg.set_value(
            "behavior.audio_recording_backend",
            &serde_json::json!("ffmpeg"),
        )
        .unwrap();
        cfg.set_value(
            "behavior.audio_recording_format",
            &serde_json::json!("opus"),
        )
        .unwrap();
        assert_eq!(cfg.behavior().audio_recording_backend, "ffmpeg");
        assert_eq!(cfg.behavior().audio_recording_format, "opus");
        assert!(
            cfg.set_value(
                "behavior.audio_recording_backend",
                &serde_json::json!("unknown")
            )
            .is_err()
        );
        assert!(
            cfg.set_value("behavior.audio_recording_format", &serde_json::json!("aac"))
                .is_err()
        );
    }

    #[test]
    fn compositor_effect_hot_overrides_are_applied() {
        let mut cfg = Config::default();
        cfg.set_value("behavior.corner_radius", &serde_json::json!(18.0))
            .unwrap();
        cfg.set_value("behavior.fading", &serde_json::json!(true))
            .unwrap();
        cfg.set_value("behavior.wobbly_windows", &serde_json::json!(true))
            .unwrap();
        cfg.set_value("behavior.motion_trail", &serde_json::json!(true))
            .unwrap();
        assert_eq!(cfg.behavior().corner_radius, 18.0);
        assert!(
            cfg.behavior().fading && cfg.behavior().wobbly_windows && cfg.behavior().motion_trail
        );
        assert!(
            cfg.set_value("behavior.corner_radius", &serde_json::json!(65.0))
                .is_err()
        );
    }

    #[test]
    fn legacy_dmenu_font_deserializes_as_system_ui_font() {
        let cfg = Config::default();
        let modern = toml::to_string(&cfg.inner).unwrap();
        let legacy = modern.replacen("system_ui_font", "dmenu_font", 1);
        let parsed: TomlConfig = toml::from_str(&legacy).unwrap();
        assert_eq!(
            parsed.appearance.system_ui_font,
            "SauceCodePro Nerd Font Regular 11"
        );
    }

    #[test]
    fn cursor_settings_default_to_environment_sentinels() {
        let cfg = Config::default();
        // Out-of-the-box the config defers to the environment (empty/zero).
        assert_eq!(cfg.cursor_theme(), "");
        assert_eq!(cfg.cursor_size(), 0);
    }

    #[test]
    fn explicit_cursor_config_wins_over_environment() {
        let mut cfg = Config::default();
        cfg.inner.appearance.cursor_theme = "Bibata-Modern-Ice".into();
        cfg.inner.appearance.cursor_size = 48;
        // Configured values take precedence and never consult the environment.
        let (theme, size) = cfg.resolved_cursor();
        assert_eq!(theme, "Bibata-Modern-Ice");
        assert_eq!(size, 48);
    }

    #[test]
    fn cursor_size_resolution_never_overflows_signed_backend_dimensions() {
        use std::ffi::OsStr;

        assert_eq!(resolve_cursor_size(0, None), 24);
        assert_eq!(resolve_cursor_size(0, Some(OsStr::new(" 48 "))), 48);
        assert_eq!(resolve_cursor_size(0, Some(OsStr::new("0"))), 24);
        assert_eq!(resolve_cursor_size(0, Some(OsStr::new("4294967295"))), 24);
        assert_eq!(resolve_cursor_size(u32::MAX, None), MAX_CURSOR_SIZE);
    }

    #[test]
    fn ui_theme_defaults_to_glass_and_only_accepts_known_themes() {
        let mut cfg = Config::default();
        // An untouched config gets the flagship look.
        assert_eq!(cfg.ui_theme(), "glass");
        assert_eq!(
            super::KNOWN_UI_THEMES,
            &[
                "material",
                "glass",
                "glass-dark",
                "aurora",
                "nord",
                "tokyo-night",
                "paper",
            ]
        );
        assert_eq!(
            super::normalize_ui_theme("Tokyo_Night"),
            Some("tokyo-night")
        );
        assert_eq!(super::normalize_ui_theme("neumorphic"), None);

        cfg.set_value("appearance.ui_theme", &serde_json::json!("Material"))
            .expect("a known theme is accepted, case-insensitively");
        assert_eq!(cfg.ui_theme(), "material");

        // Underscores normalize to the canonical hyphenated name.
        cfg.set_value("appearance.ui_theme", &serde_json::json!("Tokyo_Night"))
            .expect("a known theme is accepted with underscores");
        assert_eq!(cfg.ui_theme(), "tokyo-night");

        cfg.set_value("appearance.ui_theme", &serde_json::json!("neumorphic"))
            .expect_err("an unknown theme is rejected instead of silently applied");
        // The rejected write leaves the previous theme in place.
        assert_eq!(cfg.ui_theme(), "tokyo-night");
    }

    #[test]
    fn config_files_without_a_ui_theme_key_still_parse() {
        // Configs written before the key existed must still load.
        let cfg = Config::default();
        let serialized = toml::to_string(&cfg.inner).unwrap();
        let stripped = serialized
            .lines()
            .filter(|l| !l.trim_start().starts_with("ui_theme"))
            .collect::<Vec<_>>()
            .join("\n");
        let parsed: TomlConfig = toml::from_str(&stripped).unwrap();
        assert_eq!(parsed.appearance.ui_theme, "glass");
    }

    #[test]
    fn new_clients_become_master_by_default() {
        let cfg = Config::default();
        assert_eq!(cfg.new_client_position(), NewClientPosition::Master);

        // Configs written before the key existed must still load as master.
        let serialized = toml::to_string(&cfg.inner).unwrap();
        let stripped = serialized
            .lines()
            .filter(|l| !l.trim_start().starts_with("new_client_position"))
            .collect::<Vec<_>>()
            .join("\n");
        let parsed: TomlConfig = toml::from_str(&stripped).unwrap();
        assert_eq!(parsed.behavior.new_client_position, "master");
    }

    #[test]
    fn client_moveresize_defaults_to_floating_only() {
        let cfg = Config::default();
        assert_eq!(cfg.client_moveresize(), ClientMoveResize::FloatingOnly);
        assert_eq!(cfg.drag_threshold_px(), 12);

        // Configs written before the keys existed must still load with the
        // safe defaults.
        let serialized = toml::to_string(&cfg.inner).unwrap();
        let stripped = serialized
            .lines()
            .filter(|l| {
                let l = l.trim_start();
                !l.starts_with("client_moveresize") && !l.starts_with("drag_threshold_px")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let parsed: TomlConfig = toml::from_str(&stripped).unwrap();
        assert_eq!(parsed.behavior.client_moveresize, "floating-only");
        assert_eq!(parsed.behavior.drag_threshold_px, 12);
    }

    #[test]
    fn client_moveresize_parses_its_choices() {
        assert_eq!(
            ClientMoveResize::from_str("always"),
            ClientMoveResize::Always
        );
        assert_eq!(ClientMoveResize::from_str("Never"), ClientMoveResize::Never);
        assert_eq!(
            ClientMoveResize::from_str(" floating-only "),
            ClientMoveResize::FloatingOnly
        );
        // Anything unknown falls back to the safe default instead of failing.
        assert_eq!(
            ClientMoveResize::from_str("nonsense"),
            ClientMoveResize::FloatingOnly
        );
    }

    #[test]
    fn client_moveresize_is_hot_tunable_via_set_value() {
        let mut cfg = Config::default();
        cfg.set_value("behavior.client_moveresize", &serde_json::json!("always"))
            .unwrap();
        assert_eq!(cfg.client_moveresize(), ClientMoveResize::Always);
        assert!(
            cfg.set_value("behavior.client_moveresize", &serde_json::json!("maybe"))
                .is_err()
        );
        cfg.set_value("behavior.drag_threshold_px", &serde_json::json!(24))
            .unwrap();
        assert_eq!(cfg.drag_threshold_px(), 24);
    }

    #[test]
    fn new_client_position_parses_its_choices() {
        assert_eq!(NewClientPosition::from_str("tail"), NewClientPosition::Tail);
        assert_eq!(NewClientPosition::from_str("Tail"), NewClientPosition::Tail);
        assert_eq!(
            NewClientPosition::from_str(" after_focused "),
            NewClientPosition::AfterFocused
        );
        // Anything unknown falls back to the default instead of failing.
        assert_eq!(
            NewClientPosition::from_str("nonsense"),
            NewClientPosition::Master
        );
    }

    #[test]
    fn new_client_position_is_hot_tunable_via_set_value() {
        let mut cfg = Config::default();
        cfg.set_value("behavior.new_client_position", &serde_json::json!("Tail"))
            .unwrap();
        assert_eq!(cfg.new_client_position(), NewClientPosition::Tail);
        assert!(
            cfg.set_value("behavior.new_client_position", &serde_json::json!("middle"))
                .is_err()
        );
    }

    #[test]
    fn config_files_without_cursor_keys_still_parse() {
        // Older configs predate the cursor keys; serde defaults must fill them.
        let cfg = Config::default();
        let mut serialized = toml::to_string(&cfg.inner).unwrap();
        serialized = serialized
            .lines()
            .filter(|l| !l.trim_start().starts_with("cursor_"))
            .collect::<Vec<_>>()
            .join("\n");
        let parsed: TomlConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(parsed.appearance.cursor_theme, "");
        assert_eq!(parsed.appearance.cursor_size, 0);
    }

    #[test]
    fn cursor_settings_are_hot_tunable_via_set_value() {
        let mut cfg = Config::default();
        cfg.set_value("appearance.cursor_theme", &serde_json::json!("macOS"))
            .unwrap();
        cfg.set_value("appearance.cursor_size", &serde_json::json!(32))
            .unwrap();
        assert_eq!(cfg.cursor_theme(), "macOS");
        assert_eq!(cfg.cursor_size(), 32);
        assert!(
            cfg.set_value("appearance.cursor_size", &serde_json::json!(9999))
                .is_err()
        );
    }

    #[test]
    fn decorative_motion_obeys_every_instant_animation_setting() {
        let mut cfg = Config::default();
        assert!(cfg.motion_enabled());

        cfg.inner.animation.enabled = false;
        assert!(!cfg.motion_enabled());
        cfg.inner.animation.enabled = true;

        cfg.inner.animation.speed = "instant".into();
        assert!(!cfg.motion_enabled());
        cfg.inner.animation.speed = "normal".into();

        cfg.inner.animation.duration_ms = 0;
        assert!(!cfg.motion_enabled());
    }
    #[test]
    fn resize_defaults_are_unique_and_bindable() {
        let config = Config::default();
        for (key, function) in [
            ("Left", "resize_horizontal"),
            ("Right", "resize_horizontal"),
            ("Up", "resize_vertical"),
            ("Down", "resize_vertical"),
            ("Home", "reset_layout_size"),
        ] {
            let bindings: Vec<_> = config
                .inner
                .keybindings
                .keys
                .iter()
                .filter(|b| {
                    b.key == key
                        && b.modifier.len() == 2
                        && b.modifier.iter().any(|m| m == "Mod1")
                        && b.modifier.iter().any(|m| m == "Control")
                })
                .collect();
            assert_eq!(bindings.len(), 1, "conflicting resize binding: {key}");
            assert_eq!(bindings[0].function, function);
            assert!(config.convert_key_config(bindings[0]).is_some());
        }
        assert!(config.parse_function("resizemouse_float").is_some());
        assert!(super::key_function_is_repeatable("resize_horizontal"));
        assert!(super::key_function_is_repeatable("resize_vertical"));
        assert!(config.parse_function("setmfact").is_some());
        assert!(config.parse_function("setcfact").is_some());
        for (key, function, shift) in [
            ("h", "setmfact", false),
            ("l", "setmfact", false),
            ("h", "resize_vertical", true),
            ("l", "resize_vertical", true),
        ] {
            assert!(config.inner.keybindings.keys.iter().any(|b| b.key == key
                && b.function == function
                && b.modifier.len() == (if shift { 2 } else { 1 })
                && b.modifier.iter().any(|m| m == "Mod1")
                && (!shift || b.modifier.iter().any(|m| m == "Shift"))));
        }
    }
    #[test]
    fn resize_bindings_compile_master_factor_and_height_steps_and_preserve_focus_keys() {
        use crate::backend::common_define::keys;
        use crate::jwm::{Jwm, WMArgEnum, WMFuncType};
        let config = Config::default();
        let bindings = config.get_keys();
        for (key, mods, function, arg) in [
            (
                keys::KEY_h,
                Mods::ALT,
                Jwm::setmfact as WMFuncType,
                WMArgEnum::Float(-0.025),
            ),
            (
                keys::KEY_l,
                Mods::ALT,
                Jwm::setmfact as WMFuncType,
                WMArgEnum::Float(0.025),
            ),
            (
                keys::KEY_h,
                Mods::ALT | Mods::SHIFT,
                Jwm::resize_vertical as WMFuncType,
                WMArgEnum::Float(0.025),
            ),
            (
                keys::KEY_l,
                Mods::ALT | Mods::SHIFT,
                Jwm::resize_vertical as WMFuncType,
                WMArgEnum::Float(-0.025),
            ),
            (
                keys::KEY_j,
                Mods::ALT,
                Jwm::focusstack as WMFuncType,
                WMArgEnum::Int(1),
            ),
            (
                keys::KEY_k,
                Mods::ALT,
                Jwm::focusstack as WMFuncType,
                WMArgEnum::Int(-1),
            ),
            (
                keys::KEY_Left,
                Mods::ALT,
                Jwm::scrolling_focus_column as WMFuncType,
                WMArgEnum::Int(-1),
            ),
            (
                keys::KEY_Right,
                Mods::ALT,
                Jwm::scrolling_focus_column as WMFuncType,
                WMArgEnum::Int(1),
            ),
        ] {
            let matches: Vec<_> = bindings
                .iter()
                .filter(|b| b.key_sym == key && b.mask == mods)
                .collect();
            assert_eq!(matches.len(), 1);
            let binding = matches[0];
            assert!(
                binding
                    .func_opt
                    .is_some_and(|f| std::ptr::fn_addr_eq(f, function))
            );
            assert_eq!(binding.arg, arg);
            assert!(binding.repeatable);
        }
    }

    #[test]
    fn existing_factor_key_file_loads_without_resize_alias_migration() {
        use crate::jwm::{Jwm, WMArgEnum, WMFuncType};
        let path = temporary_config_path("legacy-factor-bindings");
        let mut legacy = Config::default();
        // These are the exact previous shipped defaults, not only a custom
        // variant. Neither stock-looking nor personalized lists are rewritten.
        for (key, shift, action, value) in [
            ("h", false, "setmfact", -0.025),
            ("l", false, "setmfact", 0.025),
            ("h", true, "setcfact", 0.2),
            ("l", true, "setcfact", -0.2),
        ] {
            let binding = legacy
                .inner
                .keybindings
                .keys
                .iter_mut()
                .find(|b| b.key == key && b.modifier.len() == if shift { 2 } else { 1 })
                .unwrap();
            binding.function = action.into();
            binding.argument = ArgumentConfig::Float(value);
        }
        legacy
            .inner
            .keybindings
            .keys
            .retain(|b| !(b.modifier == ["Mod1"] && matches!(b.key.as_str(), "Left" | "Right")));
        for customized in [false, true] {
            if customized {
                let binding = legacy
                    .inner
                    .keybindings
                    .keys
                    .iter_mut()
                    .find(|b| b.key == "h" && b.modifier.len() == 1)
                    .unwrap();
                binding.argument = ArgumentConfig::Float(-0.071);
            }
            legacy.save_to_file(&path).unwrap();
            let before = std::fs::read(&path).unwrap();
            // load_from_file is the validated reader used by Config::reload.
            for _ in 0..2 {
                let loaded = Config::load_from_file(&path).unwrap();
                let bindings = loaded.get_keys();
                for (key, shift, function, value) in [
                    (
                        'h',
                        false,
                        Jwm::setmfact as WMFuncType,
                        if customized { -0.071 } else { -0.025 },
                    ),
                    ('l', false, Jwm::setmfact as WMFuncType, 0.025),
                    ('h', true, Jwm::setcfact as WMFuncType, 0.2),
                    ('l', true, Jwm::setcfact as WMFuncType, -0.2),
                ] {
                    let mods = if shift {
                        Mods::ALT | Mods::SHIFT
                    } else {
                        Mods::ALT
                    };
                    let binding = bindings
                        .iter()
                        .find(|b| b.key_sym == key as u32 && b.mask == mods)
                        .unwrap();
                    assert!(
                        binding
                            .func_opt
                            .is_some_and(|f| std::ptr::fn_addr_eq(f, function))
                    );
                    assert_eq!(binding.arg, WMArgEnum::Float(value));
                }
                assert!(!bindings.iter().any(|b| b.mask == Mods::ALT
                    && matches!(b.key_sym, super::k::KEY_Left | super::k::KEY_Right)));
            }
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
        std::fs::remove_file(path).unwrap();
    }
}

#[cfg(test)]
mod layout_easing_tests {
    use super::*;
    #[test]
    fn omitted_animation_section_preserves_legacy_curve_through_reload() {
        let fresh = Config::default();
        assert_eq!(fresh.layout_easing(), Easing::Spring);
        let mut table: toml::Value =
            toml::from_str(&toml::to_string(&fresh.inner).unwrap()).unwrap();
        table.as_table_mut().unwrap().remove("animation");
        let old: TomlConfig = toml::from_str(&toml::to_string(&table).unwrap()).unwrap();
        assert!(old.animation.layout_easing.is_none());
        let mut config = Config {
            inner: old,
            ..Config::default()
        };
        assert_eq!(config.layout_easing(), Easing::EaseOut);
        let reloaded = toml::from_str(&toml::to_string(&config.inner).unwrap()).unwrap();
        config.merge_config(reloaded);
        assert_eq!(config.layout_easing(), Easing::EaseOut);
        assert_eq!(config.inner.animation.layout_easing, None);
    }

    #[test]
    fn old_animation_tables_preserve_their_curve_and_new_defaults_choose_spring() {
        let old: AnimationConfig =
            toml::from_str("enabled=true\nduration_ms=400\neasing='linear'").unwrap();
        assert!(old.layout_easing.is_none());
        assert!(!toml::to_string(&old).unwrap().contains("layout_easing"));
        assert_eq!(
            AnimationConfig::default_value().layout_easing.as_deref(),
            Some("spring")
        );
        let explicit: AnimationConfig = toml::from_str(
            "enabled=true\nduration_ms=400\neasing='linear'\nlayout_easing='ease-in'",
        )
        .unwrap();
        assert_eq!(explicit.layout_easing.as_deref(), Some("ease-in"));
        let mut cfg = Config::default();
        cfg.inner.animation = old;
        assert_eq!(cfg.layout_easing(), Easing::Linear);
        cfg.inner.animation = explicit;
        assert_eq!(cfg.layout_easing(), Easing::EaseIn);
        assert_eq!(cfg.animation_easing(), Easing::Linear);
    }
}
