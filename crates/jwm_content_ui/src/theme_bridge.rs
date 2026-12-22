//! Lightweight bridge from JWM's `get_ui_theme` semantic tokens into shared
//! GTK4 controls (Files, Knowledge, Music, Video).
//!
//! Stays within the existing GTK 4.0 minimum with zero extra crate
//! dependencies. Uses `STYLE_PROVIDER_PRIORITY_APPLICATION + 1` so explicit
//! user CSS (`STYLE_PROVIDER_PRIORITY_USER`) always retains precedence.

use gtk::{gdk, glib, prelude::*};
use std::cell::RefCell;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Toolkit-neutral subset of JWM `SemanticTokens` applied to GTK4 controls.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DesktopAppearance {
    /// Straight sRGB accent color in `0.0..=1.0`.
    pub accent_rgb: [f32; 3],
    /// Corner radius in logical pixels (clamped to `4.0..=18.0`).
    pub radius_px: f32,
    /// Layout density multiplier (`0.8..=1.25`).
    pub density: f32,
    /// Animation duration in milliseconds (`0` disables transitions).
    pub motion_ms: u32,
}

impl Default for DesktopAppearance {
    fn default() -> Self {
        Self {
            accent_rgb: [0.08, 0.43, 0.94],
            radius_px: 12.0,
            density: 1.0,
            motion_ms: 160,
        }
    }
}

impl DesktopAppearance {
    /// Sanitize all numeric fields to safe, finite GTK bounds.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let fallback = Self::default();
        let ch = |v: f32, def: f32| {
            if v.is_finite() {
                v.clamp(0.0, 1.0)
            } else {
                def
            }
        };
        Self {
            accent_rgb: [
                ch(self.accent_rgb[0], fallback.accent_rgb[0]),
                ch(self.accent_rgb[1], fallback.accent_rgb[1]),
                ch(self.accent_rgb[2], fallback.accent_rgb[2]),
            ],
            radius_px: if self.radius_px.is_finite() {
                self.radius_px.clamp(4.0, 18.0)
            } else {
                fallback.radius_px
            },
            density: if self.density.is_finite() {
                self.density.clamp(0.8, 1.25)
            } else {
                fallback.density
            },
            motion_ms: self.motion_ms.min(60_000),
        }
    }

    /// Parse JWM's `get_ui_theme` JSON payload without adding external parser
    /// dependencies to the GTK content-UI crate. Rejects oversized or malformed
    /// inputs cleanly.
    #[must_use]
    pub fn from_ui_theme_json(json: &str) -> Option<Self> {
        if json.is_empty() || json.len() > 64 * 1024 {
            return None;
        }
        let tokens_slice = find_object_field(json, "\"tokens\"")?;
        let accent = find_f32_array3(tokens_slice, "\"accent\"")?;
        let radius_px = find_f32_field(tokens_slice, "\"radius\"")?;
        let density = find_f32_field(tokens_slice, "\"density\"").unwrap_or(1.0);
        let motion_ms = find_u32_field(tokens_slice, "\"motion_ms\"").unwrap_or(160);
        if !accent
            .iter()
            .all(|v| v.is_finite() && (0.0..=1.0).contains(v))
            || !radius_px.is_finite()
            || !(0.0..=128.0).contains(&radius_px)
            || !density.is_finite()
            || !(0.8..=1.25).contains(&density)
            || motion_ms > 60_000
        {
            return None;
        }
        Some(
            Self {
                accent_rgb: accent,
                radius_px,
                density,
                motion_ms,
            }
            .sanitized(),
        )
    }

    /// Generate GTK 4.0 CSS harmonizing JWM's shared command palette, forms and
    /// menus with the desktop shell's accent, corner curvature and motion mode.
    #[must_use]
    pub fn to_css(&self) -> String {
        let s = self.sanitized();
        let r = (s.accent_rgb[0] * 255.0 + 0.5) as u8;
        let g = (s.accent_rgb[1] * 255.0 + 0.5) as u8;
        let b = (s.accent_rgb[2] * 255.0 + 0.5) as u8;
        let field_r = s.radius_px.clamp(4.0, 14.0).round() as u32;
        let row_r = (s.radius_px * 0.72).clamp(4.0, 11.0).round() as u32;
        let motion_css = if s.motion_ms == 0 {
            ".jwm-command-palette .jwm-palette-search,\n\
             .jwm-command-palette .jwm-palette-list > row,\n\
             .jwm-form .jwm-form-body entry,\n\
             .jwm-form button {\n\
                 transition-duration: 0ms;\n\
             }\n"
        } else {
            ""
        };

        format!(
            "@define-color jwm_accent rgb({r}, {g}, {b});\n\
             .jwm-command-palette .jwm-palette-search {{\n\
                 border-radius: {field_r}px;\n\
             }}\n\
             .jwm-command-palette .jwm-palette-search:focus-within {{\n\
                 border-color: @jwm_accent;\n\
                 box-shadow: 0 0 0 3px alpha(@jwm_accent, 0.16);\n\
             }}\n\
             .jwm-command-palette .jwm-palette-list > row {{\n\
                 border-radius: {row_r}px;\n\
             }}\n\
             .jwm-command-palette .jwm-palette-list > row:selected {{\n\
                 background-color: alpha(@jwm_accent, 0.16);\n\
                 box-shadow: inset 3px 0 0 @jwm_accent,\n\
                             inset 0 0 0 1px alpha(@jwm_accent, 0.24);\n\
             }}\n\
             .jwm-command-palette row:selected .jwm-palette-icon {{\n\
                 color: mix(@theme_fg_color, @jwm_accent, 0.62);\n\
             }}\n\
             .jwm-command-palette .jwm-palette-clear:focus {{\n\
                 outline-color: @jwm_accent;\n\
             }}\n\
             .jwm-form .jwm-form-body entry {{\n\
                 border-radius: {field_r}px;\n\
             }}\n\
             .jwm-form .jwm-form-body entry:focus-within {{\n\
                 border-color: @jwm_accent;\n\
                 box-shadow: 0 0 0 3px alpha(@jwm_accent, 0.16);\n\
             }}\n\
             .jwm-form button {{\n\
                 border-radius: {row_r}px;\n\
             }}\n\
             .jwm-form button:focus-visible {{\n\
                 outline-color: mix(@jwm_accent, @theme_fg_color, 0.24);\n\
             }}\n\
             {motion_css}"
        )
    }

    /// Map density to JWM's shared CSS density class (`None` for normal 1.0×).
    #[must_use]
    pub fn density_css_class(&self) -> Option<&'static str> {
        if self.density <= 0.92 {
            Some("jwm-density-compact")
        } else if self.density >= 1.12 {
            Some("jwm-density-spacious")
        } else {
            None
        }
    }
}

/// Apply the matching density and reduced-motion classes onto a GTK window or
/// container without touching unrelated application classes.
pub fn apply_widget_classes(widget: &impl IsA<gtk::Widget>, appearance: &DesktopAppearance) {
    let widget = widget.as_ref();
    widget.remove_css_class("jwm-density-compact");
    widget.remove_css_class("jwm-density-spacious");
    if let Some(class) = appearance.density_css_class() {
        widget.add_css_class(class);
    }
    if appearance.motion_ms == 0 {
        widget.add_css_class("jwm-reduced-motion");
    } else {
        widget.remove_css_class("jwm-reduced-motion");
    }
}

/// Install or live-update the JWM desktop appearance stylesheet on the widget's
/// display. Replaces any previous bridge provider cleanly so live theme changes
/// never accumulate duplicate CSS providers.
pub fn install_appearance(widget: &impl IsA<gtk::Widget>, appearance: &DesktopAppearance) {
    thread_local! {
        static BRIDGE: RefCell<Option<(glib::WeakRef<gdk::Display>, gtk::CssProvider)>> =
            const { RefCell::new(None) };
    }
    let display = widget.display();
    let css = appearance.to_css();
    BRIDGE.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let Some((weak, provider)) = slot.as_ref()
            && weak.upgrade().as_ref() == Some(&display)
        {
            provider.load_from_data(&css);
            return;
        }
        if let Some((weak, old_provider)) = slot.take()
            && let Some(old_display) = weak.upgrade()
        {
            gtk::style_context_remove_provider_for_display(&old_display, &old_provider);
        }
        let provider = gtk::CssProvider::new();
        provider.load_from_data(&css);
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
        );
        let weak = glib::WeakRef::new();
        weak.set(Some(&display));
        *slot = Some((weak, provider));
    });
    apply_widget_classes(widget, appearance);
}

const IPC_TIMEOUT: Duration = Duration::from_millis(150);
const MAX_IPC_RESPONSE_BYTES: usize = 32 * 1024;

/// Resolve JWM's private IPC socket path from `JWM_SOCKET` or an absolute
/// `XDG_RUNTIME_DIR`. Never falls back to a shared world-writable directory.
fn resolve_jwm_socket_path() -> Option<PathBuf> {
    if let Some(socket) = std::env::var_os("JWM_SOCKET") {
        let path = PathBuf::from(socket);
        if path.is_absolute() {
            return Some(path);
        }
        return None;
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    let path = PathBuf::from(runtime);
    path.is_absolute().then(|| path.join("jwm-ipc.sock"))
}

/// Query a JWM IPC socket at `path` for `get_ui_theme` with strict timeout and
/// byte bounds. Returns `None` cleanly when JWM is absent or unresponsive.
#[must_use]
pub fn fetch_appearance_from_path(
    path: &Path,
    theme_override: Option<&str>,
) -> Option<DesktopAppearance> {
    if theme_override == Some("standalone") {
        return None;
    }
    let mut stream = UnixStream::connect(path).ok()?;
    let _ = stream.set_read_timeout(Some(IPC_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IPC_TIMEOUT));

    let request = match theme_override.filter(|name| {
        !name.is_empty()
            && *name != "inherit"
            && name.len() <= 64
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    }) {
        Some(name) => format!("{{\"query\":\"get_ui_theme\",\"args\":{{\"theme\":\"{name}\"}}}}\n"),
        None => "{\"query\":\"get_ui_theme\",\"args\":null}\n".to_owned(),
    };
    stream.write_all(request.as_bytes()).ok()?;

    let mut line = Vec::new();
    let mut limited = BufReader::new(stream.take(MAX_IPC_RESPONSE_BYTES as u64));
    let read = limited.read_until(b'\n', &mut line).ok()?;
    if read == 0 || line.len() > MAX_IPC_RESPONSE_BYTES {
        return None;
    }
    let text = std::str::from_utf8(&line).ok()?;
    if !text.contains("\"success\":true") && !text.contains("\"success\": true") {
        return None;
    }
    DesktopAppearance::from_ui_theme_json(text)
}

/// Fetch live JWM appearance from the current session socket, honoring
/// `JWM_APP_THEME` (`"standalone"` opts out cleanly).
#[must_use]
pub fn fetch_jwm_appearance() -> Option<DesktopAppearance> {
    let theme_override = std::env::var("JWM_APP_THEME").ok();
    if theme_override.as_deref() == Some("standalone") {
        return None;
    }
    let path = resolve_jwm_socket_path()?;
    fetch_appearance_from_path(&path, theme_override.as_deref())
}

/// Non-blocking, once-per-display sync from JWM's live `get_ui_theme` IPC into
/// shared GTK4 controls. Runs socket I/O on a short-lived worker thread and
/// delivers only the pure `Send` [`DesktopAppearance`] value back to GTK's main
/// thread.
pub fn sync_display_from_jwm(widget: &impl IsA<gtk::Widget>) {
    thread_local! {
        static SYNCED: glib::WeakRef<gdk::Display> = glib::WeakRef::new();
        static TARGET_WIDGET: glib::WeakRef<gtk::Widget> = glib::WeakRef::new();
    }
    if std::env::var("JWM_APP_THEME").ok().as_deref() == Some("standalone") {
        return;
    }
    let display = widget.display();
    let already_synced = SYNCED.with(|weak| {
        if weak.upgrade().as_ref() == Some(&display) {
            true
        } else {
            weak.set(Some(&display));
            false
        }
    });
    if already_synced {
        return;
    }
    TARGET_WIDGET.with(|slot| slot.set(Some(widget.as_ref())));
    let _ = std::thread::Builder::new()
        .name("jwm-gtk-theme".into())
        .spawn(move || {
            if let Some(appearance) = fetch_jwm_appearance() {
                glib::idle_add_once(move || {
                    TARGET_WIDGET.with(|slot| {
                        if let Some(widget) = slot.upgrade() {
                            install_appearance(&widget, &appearance);
                        }
                    });
                });
            }
        });
}

fn find_object_field<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let pos = json.find(key)? + key.len();
    let rest = json[pos..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    if !rest.starts_with('{') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escape = false;
    for (idx, ch) in rest.char_indices() {
        if in_string {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&rest[..=idx]);
                }
            }
            _ => {}
        }
    }
    None
}

fn find_field_value<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let pos = json.find(key)? + key.len();
    let rest = json[pos..].trim_start();
    Some(rest.strip_prefix(':')?.trim_start())
}

fn find_f32_field(json: &str, key: &str) -> Option<f32> {
    let rest = find_field_value(json, key)?;
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E')))
        .unwrap_or(rest.len());
    rest[..end].parse::<f32>().ok()
}

fn find_u32_field(json: &str, key: &str) -> Option<u32> {
    let rest = find_field_value(json, key)?;
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse::<u32>().ok()
}

fn find_f32_array3(json: &str, key: &str) -> Option<[f32; 3]> {
    let rest = find_field_value(json, key)?.strip_prefix('[')?;
    let end = rest.find(']')?;
    let mut parts = rest[..end].split(',').map(|s| s.trim().parse::<f32>().ok());
    Some([parts.next()??, parts.next()??, parts.next()??])
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn parses_live_jwm_theme_json_and_emits_harmonized_css() {
        let payload = r#"{
            "protocol_version": 1,
            "theme": "aurora",
            "tokens": {
                "surface": [0.06, 0.13, 0.23, 0.8],
                "text": [0.95, 0.96, 1.0, 1.0],
                "muted": [0.78, 0.82, 0.9, 1.0],
                "accent": [0.92, 0.34, 0.18, 1.0],
                "focus": [0.92, 0.34, 0.18, 1.0],
                "warning": [0.98, 0.75, 0.29, 1.0],
                "radius": 14.0,
                "spacing": 14.0,
                "density": 0.88,
                "motion_ms": 0,
                "glass_quality": 2
            }
        }"#;
        let parsed = DesktopAppearance::from_ui_theme_json(payload).unwrap();
        assert_eq!(parsed.density_css_class(), Some("jwm-density-compact"));
        assert_eq!(parsed.motion_ms, 0);
        let css = parsed.to_css();
        assert!(css.contains("@define-color jwm_accent rgb(235, 87, 46);"));
        assert!(css.contains("border-radius: 14px;"));
        assert!(css.contains("transition-duration: 0ms;"));
    }

    #[test]
    fn rejects_invalid_accent_or_density_bounds() {
        let bad_accent = r#"{"tokens":{"accent":[1.5,0.2,0.1,1.0],"radius":12.0,"density":1.0,"motion_ms":160}}"#;
        assert!(DesktopAppearance::from_ui_theme_json(bad_accent).is_none());

        let bad_density = r#"{"tokens":{"accent":[0.2,0.2,0.8,1.0],"radius":12.0,"density":2.5,"motion_ms":160}}"#;
        assert!(DesktopAppearance::from_ui_theme_json(bad_density).is_none());
    }

    #[test]
    fn fetches_live_appearance_from_unix_socket_and_honors_standalone_opt_out() {
        use std::os::unix::net::UnixListener;

        let dir =
            std::env::temp_dir().join(format!("jwm-content-ui-theme-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let sock_path = dir.join("jwm-ipc.sock");
        let _ = std::fs::remove_file(&sock_path);

        let listener = UnixListener::bind(&sock_path).expect("bind test unix socket");
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().expect("accept client");
            let mut req = String::new();
            let mut reader = BufReader::new(conn.try_clone().unwrap());
            reader.read_line(&mut req).unwrap();
            assert!(req.contains("get_ui_theme"));
            let reply = "{\"success\":true,\"data\":{\"protocol_version\":1,\"theme\":\"nord\",\"tokens\":{\"accent\":[0.53,0.75,0.82,1.0],\"radius\":10.0,\"density\":1.15,\"motion_ms\":180}}}\n";
            conn.write_all(reply.as_bytes()).unwrap();
        });

        assert!(fetch_appearance_from_path(&sock_path, Some("standalone")).is_none());
        let appearance = fetch_appearance_from_path(&sock_path, None).expect("parsed appearance");
        server.join().unwrap();
        let _ = std::fs::remove_file(&sock_path);
        let _ = std::fs::remove_dir(&dir);

        assert_eq!(appearance.density_css_class(), Some("jwm-density-spacious"));
        assert!((appearance.accent_rgb[0] - 0.53).abs() < 1e-4);
        assert_eq!(appearance.radius_px, 10.0);
        assert_eq!(appearance.motion_ms, 180);
    }
}
