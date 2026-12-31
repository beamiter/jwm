// Input event handling: keyboard, mouse, and configure request processing

use crate::Jwm;
use crate::backend::api::{
    Backend, ClipboardScope, ExposeNavDirection, HitTarget, LayoutFilmCell, LayoutFilmstrip,
    PreviewAction, SearchScope, SystemUiOverlay, SystemUiPicker, SystemUiViewport, TagsGrid,
    WindowChanges, WindowType,
};
use crate::backend::common_define::{ConfigWindowBits, Mods, MouseButton, WindowId, keys};
use crate::backend::compositor_common::annotation_overlay::{AnnotationLabel, AnnotationQuad};
use crate::backend::compositor_common::eva_overlay::{EvaLocalAction, EvaOverlayState};
use crate::backend::compositor_common::screenshot_toolbar::{
    self, ScreenshotToolbar, ToolbarButton,
};
use crate::config::CONFIG;
use crate::core::controller::PointerPressDisposition;
use crate::core::maximize::{
    has_configure_geometry_bits, mirror_free_axes, strip_maximized_configure_bits,
};
use crate::core::models::ClientKey;
use crate::core::types::Rect;
use crate::jwm::features::clipboard::ClipboardClearScope;
use crate::jwm::features::expose_plan;
use crate::jwm::features::screenshot::{
    ScreenshotAnnotation, ScreenshotTool, ToolbarCommand, marker_ink,
};
use crate::jwm::features::tags_overview::live_cell;
use crate::jwm::features::{CaptureTarget, MonitorDirection};
use crate::jwm::rules::RuleMatcher;
use crate::jwm::types::{WMArgEnum, WMClickType, WMFuncType};
use crate::jwm::visibility::{
    HiddenRestore, hidden_x_left_of_desktop, plan_hidden_restore, restore_hidden_geometry,
};
use log::{error, info};

/// An X11 toolkit may answer an unmaximize state change with its previous
/// normal size after the WM has already placed the window in a new partition.
/// Only that old size is guarded, on this managed instance, for two seconds.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SnapRestoreGuard {
    restore: Rect,
    target: Rect,
    expires: std::time::Instant,
}

const MAX_X11_CONFIGURE_VALUE: u32 = u16::MAX as u32;

fn bounded_configure_dimension(value: u32) -> i32 {
    value.clamp(1, MAX_X11_CONFIGURE_VALUE) as i32
}

fn bounded_configure_border(value: u32) -> i32 {
    value.min(MAX_X11_CONFIGURE_VALUE) as i32
}

fn clamp_configure_axis(position: i32, total: i32, origin: i32, span: i32) -> i32 {
    let minimum = i64::from(origin);
    let maximum = minimum + i64::from(span.max(0)) - i64::from(total.max(0));
    let clamped = if minimum <= maximum {
        i64::from(position).clamp(minimum, maximum)
    } else {
        minimum
    };
    clamped.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// An in-flight pointer drag on a control-center slider (Volume/Brightness):
/// armed by an in-bar press (click-to-position), driven by motion, disarmed
/// by the button release. Lives on [`Jwm`] rather than in the panel state
/// because it is a gesture, not panel content.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ControlSliderDrag {
    /// The slider being dragged.
    pub(crate) kind: crate::jwm::features::ControlKind,
    /// The last value queued on the controls worker. Motion pays the
    /// submission only when the rounded percent changes, and the worker folds
    /// a drag's worth of queued levels into the newest one.
    pub(crate) last_percent: u8,
    /// Root-x of the list texture's left edge: `root_x − text_x` at the last
    /// hit that carried an x. Cached because a drag can run off the card,
    /// where no hit arrives; refreshed from every motion over a row, so a
    /// card that widens mid-drag (a muted row's "mute" suffix becoming a
    /// percentage) cannot shift the bar out from under the pointer.
    pub(crate) text_origin_x: f64,
}

/// What a button press over a toast card does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToastPress {
    /// The card does not answer this button; the press goes on to whatever
    /// is below it.
    Ignored,
    /// Dismiss the card the press lands on, invoking nothing.
    Dismiss,
    /// Dismiss, and on an action chip invoke the action.
    Activate,
}

/// A card is opaque to every click, not only the left one: it docks right
/// under the status bar, exactly where a monitor's tab strip lies, so a
/// middle or right press that fell past it would close or focus the
/// strip's cell hidden under the card. Only the left button invokes an
/// action chip; every other button merely dismisses. The wheel (X11
/// buttons 4-7) is not a click and never dismisses a notification.
pub(crate) fn toast_press(button: MouseButton) -> ToastPress {
    match button {
        MouseButton::Left => ToastPress::Activate,
        MouseButton::Other(4..=7) => ToastPress::Ignored,
        MouseButton::Middle | MouseButton::Right | MouseButton::Other(_) => ToastPress::Dismiss,
    }
}

/// The first nine displayed rows use the same keycaps in the switcher
/// and launcher. Only numeric keysyms count on the keypad.
fn numbered_row_shortcut(keysym: u32) -> Option<usize> {
    match keysym {
        keys::KEY_1..=keys::KEY_9 => Some((keysym - keys::KEY_1) as usize),
        keys::KEY_KP_1..=keys::KEY_KP_9 => Some((keysym - keys::KEY_KP_1) as usize),
        _ => None,
    }
}

/// The slash shown in Hub and notification hints can require Shift (e.g.
/// Shift+7 on a German keyboard). Other modified keys retain their actions.
fn starts_panel_search(key: u32, mods: Mods, text: Option<char>) -> bool {
    (key == keys::KEY_f && mods == Mods::CONTROL)
        || ((mods.is_empty() || mods == Mods::SHIFT) && text == Some('/'))
}

/// Resolve (panel key, editor key) after checking the user's bindings.
/// A declined edit at the end of a query must never turn KP_Delete into
/// a request to delete a clipboard row or a notification.
fn search_keypad_keys(
    ops: &dyn crate::backend::api::KeyOps,
    keycode: u8,
    base: u32,
    state: u16,
    mods: Mods,
) -> (u32, u32) {
    if !ops.clean_mods(state).contains(Mods::NUMLOCK) {
        let edit = match base {
            keys::KEY_KP_Left => keys::KEY_Left,
            keys::KEY_KP_Right => keys::KEY_Right,
            keys::KEY_KP_Home => keys::KEY_Home,
            keys::KEY_KP_End => keys::KEY_End,
            keys::KEY_KP_Delete => keys::KEY_Delete,
            _ => base,
        };
        return (base, edit);
    }
    // Shift temporarily cancels Num Lock. Keep modified chords intact.
    if mods.is_empty()
        && let Some(level) = ops.second_level_keysym(keycode)
    {
        // Four-level XKB layouts can put a literal decimal separator on
        // KP_Delete instead of KP_Decimal or KP_Separator.
        let decimal = base == keys::KEY_KP_Delete
            && matches!(Jwm::printable_keysym(level), Some('.' | ',' | '\u{066b}'));
        if decimal
            || matches!(
                level,
                keys::KEY_KP_Decimal | keys::KEY_KP_Separator | keys::KEY_KP_0..=keys::KEY_KP_9
            )
        {
            return (level, level);
        }
    }
    (base, base)
}

fn binding_modifiers() -> Mods {
    Mods::SHIFT | Mods::CONTROL | Mods::ALT | Mods::SUPER | Mods::MOD2 | Mods::MOD3 | Mods::MOD5
}

fn is_switcher_binding(func: WMFuncType) -> bool {
    std::ptr::fn_addr_eq(func, Jwm::window_switcher as WMFuncType)
        || std::ptr::fn_addr_eq(func, Jwm::application_switcher as WMFuncType)
}

/// The argument of the `window_switcher` binding a chord stands for, if it
/// is one. While the switcher is up every key is routed to the panel, so
/// the "re-trigger steps the list" branch in `Jwm::window_switcher` is only
/// reachable from the keyboard through here: the panel's own key handler
/// asks whether the swallowed chord is the user's switcher binding and, if
/// so, re-triggers it. Lock modifiers are already stripped from `mods`;
/// the binding's mask is narrowed the same way the ordinary dispatch does.
pub(crate) fn switcher_binding_step(
    bindings: &[crate::jwm::types::WMKey],
    keysym: u32,
    mods: Mods,
) -> Option<WMArgEnum> {
    let key_mods = binding_modifiers();
    bindings
        .iter()
        .find(|binding| {
            keysym == binding.key_sym
                && (binding.mask & key_mods) == (mods & key_mods)
                && binding.func_opt.is_some_and(is_switcher_binding)
        })
        .map(|binding| binding.arg.clone())
}

/// A rectangle from two corners in any order, as `[x, y, w, h]`.
fn normalized_rect(from: (f32, f32), to: (f32, f32)) -> [f32; 4] {
    let x = from.0.min(to.0);
    let y = from.1.min(to.1);
    [x, y, (from.0 - to.0).abs(), (from.1 - to.1).abs()]
}

/// 0-255 ink as the 0-1 floats the compositor draws with.
fn linear_rgba(color: [u8; 4]) -> [f32; 4] {
    [
        f32::from(color[0]) / 255.0,
        f32::from(color[1]) / 255.0,
        f32::from(color[2]) / 255.0,
        f32::from(color[3]) / 255.0,
    ]
}

/// Black or white, whichever reads against a counter bubble of this color.
/// Rec. 601 luma, matching what the baked PNG uses so the preview and the file
/// never disagree about a numeral's color.
fn counter_ink(color: [u8; 4]) -> [f32; 4] {
    let luma =
        0.299 * f32::from(color[0]) + 0.587 * f32::from(color[1]) + 0.114 * f32::from(color[2]);
    if luma > 140.0 {
        [0.08, 0.08, 0.08, 1.0]
    } else {
        [1.0, 1.0, 1.0, 1.0]
    }
}

/// What Escape does on the lock card that is on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LockEscape {
    /// Wipe the password field and any error; the card stays. What the
    /// footer advertises, and all the session lock ever does.
    Clear,
    /// Hand the keyboard back to the rest of the desktop, leaving the shade
    /// up. Nothing is unlocked by it.
    Close,
}

/// Escape closes only a monitor's unlock prompt, and only an idle one.
///
/// The session lock has nowhere to hand the keyboard back to, so it always
/// clears. A monitor's prompt does — the other outputs are in use — but not
/// while something is typed (backing out then would say how much was typed)
/// or while a PAM worker holds a password (backing out would drop the answer
/// it is about to bring back). Those both clear first; the next Escape backs
/// out.
fn lock_escape(monitor_scoped: bool, idle: bool) -> LockEscape {
    if monitor_scoped && idle {
        LockEscape::Close
    } else {
        LockEscape::Clear
    }
}

/// `panel_monitor` is the output the panel belongs to: the selected monitor
/// for an ordinary panel, the locked one for a monitor's unlock prompt. Only
/// the session lock ignores it — it owns every output, and that boundary is
/// decided here rather than anywhere a rectangle could be wrong.
fn choose_system_ui_viewport(
    session_lock: bool,
    panel_monitor: Option<(i32, i32, i32, i32)>,
    screen: (i32, i32),
) -> SystemUiViewport {
    let fullscreen = SystemUiViewport::fullscreen(screen.0, screen.1);
    if session_lock {
        return fullscreen;
    }
    panel_monitor
        .and_then(|(x, y, width, height)| SystemUiViewport::new(x, y, width, height))
        .unwrap_or(fullscreen)
}

/// An unavailable icon must not become a question mark in front of every
/// result. Only inspect the shell's decoration, never replace glyphs inside
/// copied text, command arguments or client titles.
fn use_picker_icon_fallback(
    title: &mut String,
    items: &mut [String],
    clipboard: bool,
    mut has_glyph: impl FnMut(char) -> bool,
) {
    if let Some(icon @ '\u{e000}'..='\u{f8ff}') = title.chars().next()
        && title[icon.len_utf8()..].starts_with("  ")
        && !has_glyph(icon)
    {
        title.drain(..icon.len_utf8() + 2);
    }
    for row in items {
        let Some(icon) = row.chars().next() else {
            continue;
        };
        let fallback = match icon {
            '\u{f08d}' if clipboard => "*  ",
            '★' if !clipboard => "*  ",
            '\u{f0ea}' | '\u{f1c5}' | '\u{f0c1}' | '\u{f071}' if clipboard => "",
            '\u{f2d0}' if !clipboard => "",
            '\u{f120}' if !clipboard && row.starts_with("\u{f120}  Run command  ") => "",
            '\u{e000}'..='\u{f8ff}'
                if !clipboard && row[icon.len_utf8()..].starts_with("  [Setting] ") =>
            {
                ""
            }
            _ => continue,
        };
        let end = icon.len_utf8() + 2;
        if row[icon.len_utf8()..].starts_with("  ") {
            if icon == '\u{f1c5}'
                && row[end..].starts_with("\u{f08d}  PNG")
                && !has_glyph('\u{f08d}')
            {
                row.replace_range(end..end + '\u{f08d}'.len_utf8(), "*");
            }
            if !has_glyph(icon) {
                row.replace_range(..end, fallback);
            }
        }
    }
}

#[test]
fn picker_fallback_keeps_content_and_pins_without_icon_fonts() {
    let mut title = "\u{f0ec}  Switch windows".to_owned();
    let mut windows = ["\u{f2d0}  Draft \u{f2d0}".into()];
    use_picker_icon_fallback(&mut title, &mut windows, false, |_| true);
    assert!(windows[0].starts_with('\u{f2d0}'));
    use_picker_icon_fallback(&mut title, &mut windows, false, |_| false);
    assert_eq!(title, "Switch windows");
    assert_eq!(windows[0], "Draft \u{f2d0}");
    let mut apps = ["★  Editor".to_owned(), "Studio ★".to_owned()];
    use_picker_icon_fallback(&mut title, &mut apps, false, |_| false);
    assert_eq!(apps, ["*  Editor", "Studio ★"]);
    let mut copies = [
        "\u{f1c5}  \u{f08d}  PNG 32×32".into(),
        "\u{f08d}  pinned".into(),
        "\u{f0ea}  \u{f08d}  copied".into(),
        "\u{f0c1}  https://example.test".into(),
        "\u{f071}  Clear all 3 history entries?".into(),
    ];
    use_picker_icon_fallback(&mut title, &mut copies, true, |_| false);
    assert_eq!(
        copies,
        [
            "*  PNG 32×32",
            "*  pinned",
            "\u{f08d}  copied",
            "https://example.test",
            "Clear all 3 history entries?"
        ]
    );
}

fn use_control_center_title_fallback(title: &mut String, has_glyph: impl FnOnce(char) -> bool) {
    const DECORATION: char = '\u{f1de}';
    if matches!(
        title.as_str(),
        "\u{f1de}  JWM SHELL" | "\u{f1de}  CONTROL CENTER"
    ) && !has_glyph(DECORATION)
    {
        title.replace_range(..DECORATION.len_utf8(), "=");
    }
}

fn use_control_center_setting_icon_fallback(
    row: &mut String,
    has_glyph: impl FnOnce(char) -> bool,
) {
    let (decoration, fallback) = if row.starts_with("\u{f186}  Night Light") {
        ('\u{f186}', "*")
    } else if row.starts_with("\u{f1f6}  Do Not Disturb") {
        ('\u{f1f6}', "-")
    } else if row.starts_with("\u{f0f4}  Caffeine") {
        ('\u{f0f4}', "+")
    } else if row.starts_with("\u{f108}  Bar edge · screen ") {
        ('\u{f108}', "=")
    } else if row.starts_with("\u{f07d}  Bar size · all screens ") {
        ('\u{f07d}', "|")
    } else if row.starts_with("\u{f065}  Bar margin · all screens ") {
        ('\u{f065}', "#")
    } else {
        return;
    };
    if !has_glyph(decoration) {
        row.replace_range(..decoration.len_utf8(), fallback);
    }
}

/// Replace only decorations of shell-owned status/session rows. The read-only
/// measurements and the accessibility labels keep their original strings.
fn use_control_center_system_icon_fallback(
    row: &mut String,
    mut has_glyph: impl FnMut(char) -> bool,
) {
    let (prefix, fallback) = if row.starts_with("\u{f2db}  CPU ") {
        ('\u{f2db}', "#")
    } else if row.starts_with("\u{f1c0}  Memory ") {
        ('\u{f1c0}', "=")
    } else if row.starts_with("\u{f0ec}  Network I/O ") {
        for (arrow, fallback) in [('\u{f063}', "v"), ('\u{f062}', "^")] {
            if let Some(offset) = row.find(arrow)
                && !has_glyph(arrow)
            {
                row.replace_range(offset..offset + arrow.len_utf8(), fallback);
            }
        }
        ('\u{f0ec}', "~")
    } else if row == "\u{f023}  Lock Screen" {
        ('\u{f023}', "*")
    } else if row == "\u{f011}  Session\u{2026}" {
        ('\u{f011}', ">")
    } else {
        return;
    };
    if !has_glyph(prefix) {
        row.replace_range(..prefix.len_utf8(), fallback);
    }
}

#[test]
fn system_icon_fallback_keeps_measurements_session_labels_and_unknown_values() {
    for (given, expected) in [
        ("\u{f2db}  CPU  73%", "#  CPU  73%"),
        ("\u{f1c0}  Memory  4 GiB", "=  Memory  4 GiB"),
        ("\u{f0ec}  Network I/O  unknown", "~  Network I/O  unknown"),
        ("\u{f023}  Lock Screen", "*  Lock Screen"),
        ("\u{f011}  Session\u{2026}", ">  Session\u{2026}"),
    ] {
        let mut row = given.to_owned();
        use_control_center_system_icon_fallback(&mut row, |_| true);
        assert_eq!(row, given);
        use_control_center_system_icon_fallback(&mut row, |_| false);
        assert_eq!(row, expected);
    }

    let mut row = "\u{f0ec}  Network I/O  \u{f063} 8 KiB/s  \u{f062} 2 KiB/s".to_owned();
    use_control_center_system_icon_fallback(&mut row, |ch| ch == '\u{f062}');
    assert_eq!(row, "~  Network I/O  v 8 KiB/s  \u{f062} 2 KiB/s");

    let mut row = "\u{f023}  User note?".to_owned();
    use_control_center_system_icon_fallback(&mut row, |_| panic!("not a system row"));
    assert_eq!(row, "\u{f023}  User note?");
}

#[test]
fn quick_setting_icon_fallback_preserves_the_state_and_unrelated_rows() {
    let mut dnd = "\u{f1f6}  Do Not Disturb  [ off ]".to_owned();
    use_control_center_setting_icon_fallback(&mut dnd, |ch| ch == '\u{f1f6}');
    assert_eq!(dnd, "\u{f1f6}  Do Not Disturb  [ off ]");
    use_control_center_setting_icon_fallback(&mut dnd, |_| false);
    assert_eq!(dnd, "-  Do Not Disturb  [ off ]");
    let mut user = "\u{f1f6}  脚本 ?".to_owned();
    use_control_center_setting_icon_fallback(&mut user, |_| panic!("unexpected lookup"));
    assert_eq!(user, "\u{f1f6}  脚本 ?");
}

#[test]
fn setting_icon_fallback_preserves_bar_geometry_labels_and_values() {
    for (row, expected) in [
        (
            "\u{f108}  Bar edge · screen 1     [ left ]",
            "=  Bar edge · screen 1     [ left ]",
        ),
        (
            "\u{f07d}  Bar size · all screens    42 px",
            "|  Bar size · all screens    42 px",
        ),
        (
            "\u{f065}  Bar margin · all screens  5 px",
            "#  Bar margin · all screens  5 px",
        ),
    ] {
        let mut rendered = row.to_owned();
        use_control_center_setting_icon_fallback(&mut rendered, |_| true);
        assert_eq!(rendered, row);
        use_control_center_setting_icon_fallback(&mut rendered, |_| false);
        assert_eq!(rendered, expected);
    }
    let remote = "\u{f108}  Remote Control  choose a computer  [R]  \u{f054}";
    let mut rendered = remote.to_owned();
    use_control_center_setting_icon_fallback(&mut rendered, |_| panic!("not a bar control"));
    assert_eq!(rendered, remote);
}

#[test]
fn control_center_title_fallback_preserves_supported_and_user_text() {
    let mut shell = "\u{f1de}  JWM SHELL".to_owned();
    use_control_center_title_fallback(&mut shell, |_| true);
    assert_eq!(shell, "\u{f1de}  JWM SHELL");
    use_control_center_title_fallback(&mut shell, |_| false);
    assert_eq!(shell, "=  JWM SHELL");
    let mut center = "\u{f1de}  CONTROL CENTER".to_owned();
    use_control_center_title_fallback(&mut center, |_| false);
    assert_eq!(center, "=  CONTROL CENTER");
    let mut unrelated = "\u{f1de}  项目?".to_owned();
    use_control_center_title_fallback(&mut unrelated, |_| panic!("unexpected lookup"));
    assert_eq!(unrelated, "\u{f1de}  项目?");
}

fn eva_action_binding(action: EvaLocalAction) -> (Mods, u32) {
    (
        Mods::ALT | Mods::CONTROL,
        match action {
            EvaLocalAction::Retry => keys::KEY_r,
            EvaLocalAction::Diagnostics => keys::KEY_i,
            EvaLocalAction::Undo => keys::KEY_z,
        },
    )
}
fn eva_doctor_argv(mut terminal: Vec<String>) -> Option<Vec<String>> {
    if terminal.is_empty() {
        return None;
    }
    terminal.extend(["jwm-eva".into(), "doctor".into(), "--hold".into()]);
    Some(terminal)
}

impl Jwm {
    fn eva_action_grabs(&self, snapshot: &serde_json::Value) -> Vec<(Mods, u32)> {
        if self.features.system_ui.is_locked() || !self.features.monitor_lock.is_empty() {
            return Vec::new();
        }
        EvaOverlayState::local_actions(snapshot)
            .into_iter()
            .map(eva_action_binding)
            .collect()
    }
    fn eva_open_diagnostics(&mut self, backend: &mut dyn Backend) {
        let launched = eva_doctor_argv(crate::config::Config::get_terminal_exec_prefix())
            .is_some_and(|argv| self.spawn(backend, &WMArgEnum::StringVec(argv)).is_ok());
        if !launched {
            backend.compositor_push_toast(crate::backend::api::ToastNotification {
                app: "Eva".into(),
                title: "无法打开诊断终端".into(),
                body: "请在终端运行 jwm-eva doctor；诊断不会打开麦克风或云端。".into(),
                ..Default::default()
            });
        }
    }
    /// The only temporary passive grabs Eva requests: never the whole keyboard.
    pub(crate) fn eva_extend_key_grabs(&self, bindings: &mut Vec<(Mods, u32)>) {
        if self.eva.idle_overlay() {
            return;
        }
        let snapshot = self.eva_overlay_snapshot();
        if self.eva_active() {
            let mut requested = vec![
                (Mods::empty(), keys::KEY_Escape),
                (Mods::ALT | Mods::CONTROL, keys::KEY_Return),
            ];
            if snapshot["confirmation"].is_object()
                && snapshot["confirmation"]["approved"].as_bool() != Some(true)
            {
                requested.extend([
                    (Mods::ALT | Mods::CONTROL, keys::KEY_d),
                    (Mods::empty(), keys::KEY_Page_Up),
                    (Mods::empty(), keys::KEY_Page_Down),
                ]);
            }
            for binding in requested {
                if !bindings.contains(&binding) {
                    bindings.push(binding);
                }
            }
        }
        for binding in self.eva_action_grabs(&snapshot) {
            if !bindings.contains(&binding) {
                bindings.push(binding);
            }
        }
    }

    pub(crate) fn eva_sync_ui(&mut self, backend: &mut dyn Backend) {
        let locked = self.features.system_ui.is_locked()
            || !self.features.monitor_lock.is_empty()
            || backend.compositor_session_locked();
        crate::backend::compositor_common::companion_desktop::publish_locked(locked);
        let suppress_animation = locked || !self.running.load(std::sync::atomic::Ordering::SeqCst);
        if self.eva.already_hidden(suppress_animation) {
            return;
        }
        let mut snapshot = self.eva_refresh_confirmation_layout();
        let active = self.eva_active();
        if suppress_animation {
            snapshot["suppress_animation"] = serde_json::json!(true);
        }
        let confirming = active
            && snapshot["confirmation"].is_object()
            && snapshot["confirmation"]["approved"].as_bool() != Some(true);
        let action_grabs = self.eva_action_grabs(&snapshot);
        if active != self.eva.ui_grab_active
            || confirming != self.eva.ui_confirmation_grab_active
            || action_grabs != self.eva.ui_action_grabs
        {
            self.eva.ui_action_grabs = action_grabs;
            self.eva.ui_grab_active = active;
            self.eva.ui_confirmation_grab_active = confirming;
            if backend.root_window().is_some() {
                if let Err(error) = self.grabkeys(backend) {
                    log::warn!("Eva temporary key grab failed: {error}");
                    self.eva.ui_grab_active = false;
                    snapshot["text"] = serde_json::json!("Esc 不可用；再次按激活键退出");
                }
            }
        }
        if snapshot.get("monitor_rect").is_none() {
            if let Some(monitor) = self
                .state
                .sel_mon
                .and_then(|key| self.state.monitors.get(key))
            {
                let g = &monitor.geometry;
                // Work area excludes status bars and dock reservations.
                snapshot["monitor_rect"] = serde_json::json!([g.w_x, g.w_y, g.w_w, g.w_h]);
            }
        }
        backend.compositor_set_eva_overlay(snapshot);
    }

    /// Note that a panel changed in memory. The frame tick pushes it.
    ///
    /// Callers that already have a backend may sync directly instead; this
    /// exists for the ones that do not, and for the ones several layers below
    /// the event loop where threading a backend through would be worse than
    /// the one-tick delay.
    pub(crate) fn mark_system_ui_dirty(&mut self) {
        self.system_ui_dirty = true;
    }

    /// Push a panel that was rebuilt since the last frame. Costs a boolean
    /// test when nothing changed.
    pub(crate) fn flush_system_ui(&mut self, backend: &mut dyn Backend) {
        // Emergency feature cancellation can retire the panel without going
        // through its ordinary close path. Do not leave its temporary theme.
        if self.features.theme_preview.is_some() && !self.features.system_ui.is_theme_picker() {
            self.cancel_theme_preview(backend);
        }
        // A control read-back that contradicts the OSD card on screen — or
        // the first card for a press that had nothing to estimate from — is
        // queued by the frame tick's control-feedback poll, which has no
        // backend; this flush is its backend-carrying counterpart. Runs ahead
        // of the dirty test: the OSD is not the panel.
        if let Some(correction) = self.features.control_feedback.take_pending_osd() {
            use crate::jwm::features::system_controls::ControlDomain;
            let kind = match correction.domain {
                ControlDomain::Volume if correction.muted => {
                    Some(crate::backend::api::OsdKind::VolumeMuted)
                }
                ControlDomain::Volume => Some(crate::backend::api::OsdKind::Volume),
                ControlDomain::Brightness => Some(crate::backend::api::OsdKind::Brightness),
                ControlDomain::MicMute => {
                    Some(crate::backend::api::OsdKind::MicMute(correction.muted))
                }
                // A confirmed device switch queues a named card (description
                // + direction glyph) from `adopt_audio_switch` when the
                // re-read says it took — never on queue / "Switching…".
                ControlDomain::AudioDevice => {
                    correction
                        .name
                        .map(|name| crate::backend::api::OsdKind::AudioDevice {
                            input: correction.input,
                            name,
                        })
                }
                // A profile switch whose re-read contradicted the live card:
                // the card is refreshed with the profile really in effect.
                ControlDomain::PowerProfile => correction
                    .name
                    .map(crate::backend::api::OsdKind::PowerProfile),
            };
            if let Some(kind) = kind {
                backend.compositor_show_osd(kind, correction.percent);
            }
        }
        // The tags grid describes one monitor. When the selection moved to
        // another one underneath it — IPC `focus_monitor`, an activation on
        // the other screen; neither arranges — the cells, the pushed
        // viewport and the hit-test have to move together, so the rebuild
        // is queued here, ahead of the dirty test that then pushes it.
        if self.tags_overview_follows_another_monitor() {
            self.refresh_tags_overview();
        }
        if !self.system_ui_dirty {
            return;
        }
        if self.features.system_ui.is_active() {
            self.sync_system_ui(backend);
            return;
        }
        // Dirty with nothing to draw is one thing: a hand-over whose incoming
        // panel never arrived (see `Jwm::hand_over_system_ui`). The outgoing
        // panel is gone but its grabs are not, and the compositor is still
        // drawing it — so finish the close rather than leaving the session
        // unable to type. Every other `mark_system_ui_dirty` caller rebuilds a
        // panel that is still on screen.
        self.system_ui_dirty = false;
        self.close_system_ui(backend);
    }

    /// The footer keeps keyboard focus separate from list selection. Consume
    /// activation even if its button vanished during a repaint.
    fn handle_preview_focus_key(
        &mut self,
        backend: &mut dyn Backend,
        key: u32,
        mods: Mods,
        repeat: bool,
    ) -> bool {
        let focus = self.features.system_ui.preview_focus();
        let toggle = key == keys::KEY_F6 && (mods - Mods::SHIFT).is_empty();
        if focus.is_none() && !toggle {
            return false;
        }
        if (keys::KEY_Shift_L..=keys::KEY_Hyper_R).contains(&key) {
            return true;
        }
        let active = self
            .features
            .theme_preview
            .as_ref()
            .is_some_and(|p| p.owns(&CONFIG.load()));
        let visible = active && backend.compositor_system_ui_has_preview_buttons();
        let mut handled = true;
        let next = if toggle {
            if repeat {
                return true;
            }
            match (focus, visible, mods.contains(Mods::SHIFT)) {
                (None, true, false) => Some(PreviewAction::Revert),
                (None, true, true) => Some(PreviewAction::Save),
                _ => None,
            }
        } else if let Some(action) = focus {
            match key {
                keys::KEY_Return | keys::KEY_space => {
                    if visible && !repeat {
                        if mods.is_empty() {
                            self.finish_appearance_preview(backend, action);
                        } else if key == keys::KEY_Return && mods == Mods::CONTROL {
                            self.finish_appearance_preview(backend, PreviewAction::Keep);
                        }
                    }
                    if visible {
                        return true;
                    }
                    None
                }
                keys::KEY_Tab | keys::KEY_ISO_Left_Tab | keys::KEY_Left | keys::KEY_Right
                    if visible && (mods - Mods::SHIFT).is_empty() =>
                {
                    let backward = key == keys::KEY_Left
                        || key == keys::KEY_ISO_Left_Tab
                        || (key == keys::KEY_Tab && mods.contains(Mods::SHIFT));
                    Some(action.adjacent(backward))
                }
                keys::KEY_Home if visible => Some(PreviewAction::Revert),
                keys::KEY_End if visible => Some(PreviewAction::Save),
                keys::KEY_Up | keys::KEY_Down => None,
                _ => {
                    // Let typing, paging and shortcuts resume in the list.
                    handled = false;
                    None
                }
            }
        } else {
            return false;
        };
        if self.features.system_ui.set_preview_focus(next) {
            self.system_ui_query_replace = false;
            if focus.is_none() && next.is_some() {
                self.cancel_pointer_scroll(backend);
            }
            self.sync_system_ui(backend);
        }
        handled
    }

    pub(crate) fn reset_system_ui_buttons(&mut self, backend: &mut dyn Backend) {
        self.features.system_ui_button_down = None;
        self.features.system_ui_escape = None;
        backend.compositor_set_system_ui_buttons(Default::default());
    }

    pub(crate) fn arm_system_ui_query_replace(&mut self) {
        self.features.system_ui.reset_search_cursor();
        self.system_ui_query_replace = self.features.system_ui.has_search_query();
    }

    /// Keep a selected-field replacement atomic. In particular, do not
    /// briefly rebuild and select a row from the unfiltered catalog.
    fn type_system_ui_character(&mut self, ch: char) {
        use crate::jwm::features::system_ui::{NotificationEdit, QueryRevision};
        let panel = &mut self.features.system_ui;
        if std::mem::take(&mut self.system_ui_query_replace)
            && panel.revise_search_query(
                QueryRevision::Replace(ch),
                &self.features.clipboard,
                &self.features.notifications,
            )
        {
            return;
        }
        if panel.searching_hub() {
            panel.edit_hub_search(Some(ch));
        } else if panel.searching_notifications() {
            panel.edit_notification_query(&self.features.notifications, NotificationEdit::Type(ch));
        } else if panel.is_clipboard_picker() {
            panel.push_clipboard_query(ch, &self.features.clipboard);
        } else {
            panel.push_char(ch);
        }
    }

    fn panel_copy_unlocked(&self, backend: &dyn Backend) -> bool {
        !backend.compositor_session_locked()
            && !self
                .state
                .sel_mon
                .is_some_and(|key| self.monitor_key_is_locked(key))
    }

    /// The launcher and notifications already handle selected text before
    /// falling back to copying the title or message. Other searches only
    /// own Ctrl+C when there is an explicit selection.
    fn copy_query_selection(&mut self, backend: &mut dyn Backend, repeat: bool) -> bool {
        let Some(text) = self
            .features
            .system_ui
            .copyable_search_text(self.system_ui_query_replace)
        else {
            return false;
        };
        if repeat || !self.panel_copy_unlocked(backend) {
            return true;
        }
        if self.system_ui_dirty {
            self.sync_system_ui(backend);
            return true;
        }
        let text = text.to_owned();
        if backend.set_clipboard_text(&text) {
            self.record_clipboard(&text);
        } else {
            self.push_system_toast(
                backend,
                crate::backend::api::ToastNotification {
                    title: "Could not copy text".into(),
                    timeout_ms: 1800,
                    ..Default::default()
                },
            );
        }
        true
    }

    /// Panel toggles and confirmation prompts own their keys first.
    fn search_edit_shortcut(
        &mut self,
        backend: &mut dyn Backend,
        key: u32,
        mods: Mods,
        repeat: bool,
    ) -> bool {
        use crate::jwm::features::system_ui::{QueryMove, QueryRevision};

        let panel = &mut self.features.system_ui;
        if panel.search_query().is_none() || !(mods - Mods::CONTROL - Mods::SHIFT).is_empty() {
            return false;
        }
        let ctrl = mods.contains(Mods::CONTROL);
        let extend = mods.contains(Mods::SHIFT);
        let horizontal = matches!(key, keys::KEY_Left | keys::KEY_Right);
        let edge = matches!(key, keys::KEY_Home | keys::KEY_End) && (ctrl || extend);
        let changed = if horizontal || edge {
            // Plain Home/End still browse rows. Keep the existing horizontal
            // actions on controls, notification chips and timed wallpapers.
            let reserved = match mods {
                m if m.is_empty() => {
                    panel.searching_hub()
                        || panel.searching_notifications()
                        || (panel.is_wallpaper_picker()
                            && self.features.dynamic_wallpaper.preview_second().is_some())
                }
                Mods::CONTROL => panel.searching_hub() && panel.hub_grid().is_some(),
                _ => false,
            };
            if panel.preview_focus().is_some() || (horizontal && reserved) {
                return false;
            }
            let movement = if edge {
                QueryMove::Edge
            } else if ctrl {
                QueryMove::Word
            } else {
                QueryMove::Character
            };
            let right = matches!(key, keys::KEY_Right | keys::KEY_End);
            panel.move_search_cursor(
                movement,
                right,
                extend,
                std::mem::take(&mut self.system_ui_query_replace),
            )
        } else if key == keys::KEY_Delete && !extend {
            // Keep the clipboard's explicit clear command. At the end of
            // its field the Delete key still owns one copy per fresh press.
            if ctrl && panel.is_clipboard_picker() {
                return false;
            }
            if self.system_ui_query_replace {
                if repeat {
                    return true;
                }
                self.clear_system_ui_query();
                true
            } else if !ctrl
                && panel.search_cursor().is_none()
                && (panel.is_clipboard_picker() || panel.searching_notifications())
            {
                return false;
            } else {
                panel.revise_search_query(
                    QueryRevision::Delete { word: ctrl },
                    &self.features.clipboard,
                    &self.features.notifications,
                )
            }
        } else if mods == Mods::CONTROL && key == keys::KEY_a {
            // Clipboard's Ctrl+A marks the filtered copies.
            if self.features.system_ui.is_clipboard_picker() {
                return false;
            }
            if repeat || self.system_ui_query_replace {
                return true;
            }
            self.arm_system_ui_query_replace();
            self.system_ui_query_replace
        } else {
            let revision = if key == keys::KEY_z && mods == Mods::CONTROL {
                QueryRevision::Undo
            } else if (key == keys::KEY_y && mods == Mods::CONTROL)
                || (key == keys::KEY_z && mods == (Mods::CONTROL | Mods::SHIFT))
            {
                QueryRevision::Redo
            } else {
                return false;
            };
            let changed = !repeat
                && self.features.system_ui.revise_search_query(
                    revision,
                    &self.features.clipboard,
                    &self.features.notifications,
                );
            if changed {
                self.system_ui_query_replace = false;
            }
            changed
        };
        if changed {
            self.features.system_ui.set_preview_focus(None);
            self.control_slider_drag = None;
            self.cancel_pointer_scroll(backend);
            self.sync_system_ui(backend);
        }
        true
    }

    fn consume_system_ui_query_replace(&mut self) {
        if self.system_ui_query_replace {
            self.clear_system_ui_query();
        }
    }

    pub(crate) fn toggle_launcher_pin(&mut self, backend: &mut dyn Backend, row: Option<usize>) {
        if self.system_ui_dirty {
            self.sync_system_ui(backend);
            return;
        }
        self.reset_system_ui_buttons(backend);
        let result = self
            .features
            .system_ui
            .toggle_launcher_pin(row, crate::jwm::features::launcher::AppPins::save);
        self.finish_launcher_pin_edit(backend, result);
    }

    pub(crate) fn move_launcher_pin(
        &mut self,
        backend: &mut dyn Backend,
        action: crate::backend::api::PinMove,
    ) {
        if self.system_ui_dirty {
            self.sync_system_ui(backend);
            return;
        }
        let result = self
            .features
            .system_ui
            .move_launcher_pin(action, crate::jwm::features::launcher::AppPins::save);
        self.finish_launcher_pin_edit(backend, result);
    }

    fn finish_launcher_pin_edit(
        &mut self,
        backend: &mut dyn Backend,
        result: Result<bool, &'static str>,
    ) {
        match result {
            Ok(true) => {
                self.system_ui_query_replace = false;
                self.cancel_pointer_scroll(backend);
                self.sync_system_ui(backend);
            }
            Ok(false) => {}
            Err(message) => {
                self.push_system_toast(
                    backend,
                    crate::backend::api::ToastNotification {
                        title: message.into(),
                        timeout_ms: 1800,
                        ..Default::default()
                    },
                );
            }
        }
    }

    pub(crate) fn select_launcher_scope(
        &mut self,
        backend: &mut dyn Backend,
        scope: crate::backend::api::LauncherScope,
    ) {
        if self.features.system_ui.set_launcher_scope(scope) {
            self.system_ui_query_replace = false;
            self.sync_system_ui(backend);
        }
    }

    fn wallpaper_timeline_available(&self) -> bool {
        self.features.system_ui.is_wallpaper_picker()
            && matches!(
                self.features.system_ui.wallpaper_target(),
                crate::jwm::features::wallpaper::WallpaperTarget::All
            )
    }

    pub(crate) fn activate_wallpaper_timeline(
        &mut self,
        backend: &mut dyn Backend,
        revision: u64,
        action: crate::backend::api::TimelineAction,
    ) {
        use crate::backend::api::TimelineAction;
        if !self.wallpaper_timeline_available()
            || self.features.wallpaper_listing_dirty
            || !self
                .features
                .dynamic_wallpaper
                .timeline_time()
                .is_some_and(|(id, ..)| id == revision)
        {
            return;
        }
        match action {
            TimelineAction::Speed => {
                return self.apply_wallpaper_image_control(
                    backend,
                    crate::jwm::features::wallpaper_controls::HEIC_DAY,
                );
            }
            TimelineAction::Hour(hour) => self.features.dynamic_wallpaper.seek_preview(hour),
            TimelineAction::Live => self
                .features
                .dynamic_wallpaper
                .set_preview(None, std::time::Instant::now()),
        }
        self.sync_system_ui(backend);
    }

    pub(crate) fn select_shortcut_scope(
        &mut self,
        backend: &mut dyn Backend,
        scope: crate::backend::api::ShortcutScope,
    ) {
        if self.features.system_ui.set_shortcut_scope(scope) {
            self.system_ui_query_replace = false;
            self.cancel_pointer_scroll(backend);
            self.sync_system_ui(backend);
        }
    }

    pub(crate) fn select_wallpaper_scope(
        &mut self,
        backend: &mut dyn Backend,
        scope: crate::backend::api::WallpaperScope,
    ) {
        if self.features.system_ui.set_wallpaper_scope(scope) {
            self.system_ui_query_replace = false;
            self.sync_system_ui(backend);
        }
    }

    pub(crate) fn select_appearance_scope(
        &mut self,
        backend: &mut dyn Backend,
        scope: crate::backend::api::AppearanceScope,
    ) {
        if self.features.system_ui.set_appearance_scope(scope) {
            self.system_ui_query_replace = false;
            self.sync_system_ui(backend);
        }
    }

    pub(crate) fn select_clipboard_filter(
        &mut self,
        backend: &mut dyn Backend,
        select: impl FnOnce(ClipboardScope) -> ClipboardScope,
    ) {
        if self
            .features
            .system_ui
            .set_clipboard_filter(&self.features.clipboard, select)
        {
            self.system_ui_query_replace = false;
        }
        // Rejected edits can also update the explanatory message.
        self.sync_system_ui(backend);
    }

    pub(crate) fn clear_system_ui_query(&mut self) {
        if std::mem::take(&mut self.system_ui_query_replace) {
            self.features.system_ui.select_search_query();
        }
        if self.features.system_ui.searching_notifications() {
            self.features.system_ui.edit_notification_query(
                &self.features.notifications,
                crate::jwm::features::system_ui::NotificationEdit::Clear,
            );
        } else if self.features.system_ui.is_clipboard_picker() {
            self.features
                .system_ui
                .clear_clipboard_query(&self.features.clipboard);
        } else {
            self.features.system_ui.clear_search_query();
        }
    }

    /// A custom binding can own a displayed digit before row selection
    /// runs. Match the exact chord advertised by the picker, ignoring locks.
    /// Keypad-only bindings leave the number row available.
    pub(crate) fn reserved_picker_digits(&self) -> u16 {
        if self.features.system_ui.switcher_search_total().is_some() {
            return 0x1ff;
        }
        let launcher = self.features.system_ui.launcher_shortcuts_enabled();
        let mods = if launcher {
            Mods::CONTROL
        } else if self.features.system_ui.is_window_switcher() && !self.touchpad_switcher_active() {
            self.features.window_switcher_mods
        } else {
            return 0;
        };
        let mask = binding_modifiers();
        let mut reserved = 0;
        for binding in &self.key_bindings {
            if !(keys::KEY_1..=keys::KEY_9).contains(&binding.key_sym)
                || (binding.mask & mask) != mods
            {
                continue;
            }
            if binding.func_opt.is_some_and(|func| {
                if launcher {
                    Self::is_native_screenshot(func) || Self::opens_system_ui_panel(func)
                } else {
                    is_switcher_binding(func)
                }
            }) {
                reserved |= 1 << (binding.key_sym - keys::KEY_1);
            }
        }
        reserved
    }

    /// Only the current generation on an unlocked, active workspace may
    /// supply pixels. Other results keep their metadata and normal Enter route.
    fn launcher_preview_window(&self) -> Option<WindowId> {
        let ui = &self.features.system_ui;
        if !ui.launcher_shortcuts_enabled() {
            return None;
        }
        let entry = ui.selected_window_entry()?;
        let key = self.live_switcher_client(entry.id, entry.client_key?)?;
        Some(self.state.clients.get(key)?.win)
    }

    pub(crate) fn sync_system_ui(&mut self, backend: &mut dyn Backend) {
        if self.reconcile_snap_assist(backend) || self.dismiss_stale_layout_picker(backend) {
            return;
        }
        self.refresh_layout_picker_context();
        // The control catalog is only needed once the user enters Settings.
        if let crate::jwm::features::SystemUiState::Launcher { controls, .. } =
            &self.features.system_ui
            && controls.is_empty()
            && self.features.system_ui.launcher_scope()
                == Some(crate::backend::api::LauncherScope::Settings)
        {
            self.refresh_open_control_center();
        }
        self.system_ui_dirty = false;
        self.features.wallpaper_listing_dirty = false;
        let active = self.features.system_ui.is_active();
        self.features.dynamic_wallpaper.set_preview(
            self.features.system_ui.selected_wallpaper(),
            std::time::Instant::now(),
        );
        let viewport = self.system_ui_viewport();
        let content_scale = if self.features.system_ui.uses_output_scale() {
            backend.compositor_control_center_scale(viewport)
        } else {
            None
        };
        let scale = content_scale.unwrap_or(1.);
        self.features.system_ui.fit_search_lists([
            viewport.width as f32 / scale,
            viewport.height as f32 / scale,
        ]);
        let mut wallpaper_timeline = None;
        let show_time = self.wallpaper_timeline_available();
        if self.features.system_ui.is_wallpaper_picker() {
            let font_px =
                crate::backend::compositor_font::ui_font_pixel_size(CONFIG.load().system_ui_font());
            let scale = content_scale.unwrap_or(1.);
            let height = viewport.height as f32 / scale;
            if show_time
                && let Some((revision, minute, pinned)) =
                    self.features.dynamic_wallpaper.timeline_time()
            {
                wallpaper_timeline = crate::backend::api::WallpaperTimeline::new(
                    [viewport.width as f32 / scale, height],
                    font_px,
                    revision,
                    minute,
                    pinned,
                    CONFIG.load().behavior().wallpaper_heic_day_minutes,
                );
            }
            let extra = wallpaper_timeline.map_or(0., |strip| strip.extra_height(font_px));
            self.features
                .system_ui
                .fit_wallpapers(height - extra, font_px);
        }
        if self.features.system_ui.is_keybindings() {
            let font_px =
                crate::backend::compositor_font::ui_font_pixel_size(CONFIG.load().system_ui_font());
            let scale = content_scale.unwrap_or(1.);
            self.features.system_ui.fit_shortcuts(
                [
                    viewport.width as f32 / scale,
                    viewport.height as f32 / scale,
                ],
                font_px,
            );
        }
        if self.features.system_ui.is_window_switcher() {
            use crate::backend::compositor_common::switcher_cards;
            let scale = content_scale.unwrap_or(1.);
            let width = viewport.width as f32 / scale;
            let capacity = if let Some(plan) = self.features.snap_assist {
                switcher_cards::assist_capacity(width, plan.partner_rect.w as f32 / scale)
            } else {
                switcher_cards::capacity(width)
            };
            self.features.system_ui.set_switcher_card_capacity(capacity);
            self.refresh_switcher_metadata();
        }
        if self.features.system_ui.shell_hub_uses_output_scale()
            || self.features.system_ui.is_appearance_picker()
        {
            let font_px =
                crate::backend::compositor_font::ui_font_pixel_size(CONFIG.load().system_ui_font());
            let logical_height = viewport.height as f32 / content_scale.unwrap_or(1.0);
            self.features
                .system_ui
                .set_shell_hub_height_budget(Some(logical_height), font_px);
            let scale = content_scale.unwrap_or(1.);
            self.features.system_ui.prepare_hub_grid(
                [viewport.width as f32 / scale, logical_height],
                scale,
                CONFIG.load().system_ui_font(),
                font_px,
                self.features.media.get(),
            );
            self.features
                .system_ui
                .set_appearance_height_budget(logical_height, font_px);
        }
        let window_preview = self
            .features
            .system_ui
            .restore_preview_target()
            .flatten()
            .and_then(|key| self.state.clients.get(key))
            .filter(|client| client.state.is_hidden)
            .map(|client| client.win)
            .or_else(|| self.launcher_preview_window())
            .or_else(|| {
                if !self.touchpad_switcher_active() {
                    return None;
                }
                self.features
                    .system_ui
                    .selected_switcher_target()
                    .and_then(|(window, key)| self.live_switcher_client(window, key))
                    .and_then(|key| self.state.clients.get(key))
                    .map(|client| client.win)
            });
        if let Some(window) = window_preview
            && self
                .wintoclient(window)
                .and_then(|key| self.state.clients.get(key))
                .is_some_and(|client| client.state.is_hidden)
        {
            backend.compositor_ensure_minimized_window_visual(window);
        }
        if !active {
            crate::backend::compositor_common::row_icons::publish(&[], None);
        }
        backend.compositor_set_system_ui(active.then(|| {
            let notice_board = if self.features.system_ui.is_notification_center() {
                let scale = content_scale.unwrap_or(1.);
                let px = crate::backend::compositor_font::ui_font_pixel_size(
                    CONFIG.load().system_ui_font(),
                );
                self.features
                    .system_ui
                    .prepare_notices(
                        &self.features.notifications,
                        [
                            viewport.width as f32 / scale,
                            viewport.height as f32 / scale,
                        ],
                        px,
                    )
                    .map(Box::new)
            } else {
                None
            };
            let mut parts = self
                .features
                .system_ui
                .overlay_parts_with_compact_shell_hub(
                    self.features.system_ui.shell_hub_uses_output_scale(),
                );
            if self.features.system_ui.is_control_center() {
                let config = CONFIG.load();
                let mut has_glyph =
                    crate::backend::compositor_font::ui_glyph_coverage(config.system_ui_font());
                use_control_center_title_fallback(&mut parts.title, &mut has_glyph);
                for item in &mut parts.items {
                    use_control_center_setting_icon_fallback(item, &mut has_glyph);
                    use_control_center_system_icon_fallback(item, &mut has_glyph);
                    crate::jwm::features::system_ui::use_control_center_audio_fallback(
                        item,
                        config.system_ui_font(),
                    );
                    crate::jwm::features::system_ui::use_brightness_icon_fallback(
                        item,
                        config.system_ui_font(),
                    );
                    crate::jwm::features::shell_hub::use_shell_hub_route_icon_fallback(
                        item,
                        &mut has_glyph,
                    );
                }
            }
            if self.features.system_ui.is_launcher()
                || self.features.system_ui.is_window_switcher()
                || self.features.system_ui.is_clipboard_picker()
            {
                let config = CONFIG.load();
                use_picker_icon_fallback(
                    &mut parts.title,
                    &mut parts.items,
                    self.features.system_ui.is_clipboard_picker(),
                    crate::backend::compositor_font::ui_glyph_coverage(config.system_ui_font()),
                );
            }
            self.features.system_ui.number_clipboard_marks(&mut parts.items);
            if let Some(board) = &notice_board {
                // The card pane owns the action buttons and any live status.
                parts.items.truncate(board.rows.len());
                if let Some(icons) = &mut parts.icons {
                    icons.truncate(board.rows.len());
                }
                let count = parts.scroll.map_or(board.rows.len(), |s| s.total);
                parts.title = if board.grouped {
                    format!(
                        "By app  ·  {} notifications",
                        self.features.notifications.len()
                    )
                } else if board.searching {
                    format!("Results  ·  {count}")
                } else {
                    format!("Notifications  ·  {count}")
                };
                parts.hint = board.hint();
            } else if self.features.system_ui.is_notification_center() && parts.scroll.is_none() {
                parts.title = if self.features.system_ui.searching_notifications() {
                    "Search notifications".into()
                } else {
                    "Notifications".into()
                };
            }
            let hub_grid = self.features.system_ui.hub_grid().cloned();
            if hub_grid.is_some() || self.features.system_ui.searching_hub() {
                parts.hint = self.features.system_ui.hub_hint().into();
                if self.features.system_ui.has_launcher_return() {
                    parts.hint = parts.hint.replace("Esc  close", "Esc  back");
                }
            }
            if let Some(grid) = &hub_grid {
                if let Some((row, _)) = grid.media()
                    && let Some(media) = self.features.media.get()
                    && let Some(path) = &media.art_path
                {
                    use crate::backend::compositor_common::row_icons::cover_key;
                    let mut icons = vec![None; parts.items.len()];
                    icons[row] = Some(cover_key(path, &media.player, &media.title, &media.artist));
                    parts.icons = Some(icons);
                }
            }
            if let crate::jwm::features::SystemUiState::ControlCenter {
                shell_hub: true,
                entries,
                search,
                ..
            } = &self.features.system_ui
            {
                parts.title = if search.is_some() {
                    let count = entries.len();
                    format!(
                        "Control Center  ·  {count} {}",
                        if count == 1 { "match" } else { "matches" }
                    )
                } else {
                    "Control Center".into()
                };
            }
            let workspace_cards = self.workspace_cards(
                &mut parts,
                viewport.width as f32 / content_scale.unwrap_or(1.),
            );
            let browsing_windows = workspace_cards.is_some();
            // The side band is keyed by the exact rendered rows, including
            // replacements for unavailable icon glyphs.
            if let Some(icons) = &parts.icons {
                self.features
                    .system_ui
                    .register_clipboard_icons(&self.features.clipboard, icons);
            }
            crate::backend::compositor_common::row_icons::publish(
                &parts.items,
                parts.icons.as_deref(),
            );
            if show_time && let Some(hint) = self.features.dynamic_wallpaper.preview_hint() {
                parts.hint = hint;
            }
            let switcher = workspace_cards.or_else(|| self.switcher_cards());
            if self.touchpad_switcher_active() {
                parts.hint = "Slide to choose    Lift to switch    Pull back / Esc  cancel".into();
            } else if let Some(cards) = &switcher
                && cards.search_total.is_some()
            {
                if !cards.clear_shortcut {
                    parts.hint = parts.hint.replace("Ctrl+U  clear", "Backspace  edit");
                }
                if let Some(history) = self.switcher_search_history_hint() {
                    parts.hint = format!("{history} · {}", parts.hint);
                }
            } else if self.features.system_ui.is_window_switcher() {
                parts.hint = crate::jwm::features::switcher::keyboard_hint(
                    self.features.window_switcher_mods,
                    self.switcher_grouped(),
                );
            }
            let config = CONFIG.load();
            let font = config.system_ui_font();
            let pixels = crate::backend::compositor_font::ui_font_pixel_size(font);
            let [brightness_rail, volume_rail] = if self.features.system_ui.is_control_center() {
                use crate::jwm::features::ControlKind;
                [ControlKind::Brightness, ControlKind::Volume].map(|kind| {
                    self.features.system_ui.control_rail(
                        kind,
                        parts.items.len(),
                        font,
                        pixels,
                        self.control_slider_drag
                            .is_some_and(|drag| drag.kind == kind),
                    )
                })
            } else {
                [None; 2]
            };
            let switches = if self.features.system_ui.is_control_center() {
                self.features
                    .system_ui
                    .toggle_switches(&parts.items, font, pixels)
            } else {
                Vec::new()
            };
            let theme_swatches = if self.features.system_ui.is_theme_picker() {
                self.features.system_ui.theme_swatches(
                    &parts.items,
                    config.ui_theme(),
                    crate::backend::compositor_common::ui_theme::UiPalette::configured_accent(
                        &config,
                    ),
                    font,
                    pixels,
                )
            } else if self.features.system_ui.is_clipboard_picker() {
                self.features.system_ui.clipboard_color_swatches(
                    &self.features.clipboard,
                    &parts.items,
                    font,
                    pixels,
                )
            } else {
                Vec::new()
            };
            let section_rules = if self.features.system_ui.is_control_center() && hub_grid.is_none()
            {
                self.features
                    .system_ui
                    .section_rules(&parts.items, font, pixels)
            } else {
                Vec::new()
            };
            let preview_actions = self.features.system_ui.is_appearance_picker()
                && self
                    .features
                    .theme_preview
                    .as_ref()
                    .is_some_and(|preview| preview.owns(&config));
            if !preview_actions {
                self.features.system_ui.set_preview_focus(None);
            }
            let reserved_digits = self.reserved_picker_digits();
            if reserved_digits != 0 {
                // The remaining badges show the exact bindings still available.
                if self.features.system_ui.launcher_shortcuts_enabled() {
                    parts.hint = parts.hint.replace(" or Ctrl+1–9", "");
                } else if self.features.system_ui.is_window_switcher() {
                    parts.hint = parts.hint.replace("1–9  select", "↑/↓  select");
                }
            }
            let scope = self
                .features
                .system_ui
                .launcher_scope()
                .map(SearchScope::Launcher)
                .or_else(|| {
                    self.features
                        .system_ui
                        .clipboard_scope()
                        .map(SearchScope::Clipboard)
                })
                .or_else(|| {
                    self.features
                        .system_ui
                        .appearance_scope()
                        .map(SearchScope::Appearance)
                })
                .or_else(|| {
                    self.features
                        .system_ui
                        .wallpaper_scope()
                        .map(SearchScope::Wallpaper)
                })
                .or_else(|| {
                    self.features
                        .system_ui
                        .shortcut_scope()
                        .map(SearchScope::Shortcuts)
                });
            let bound = |key, mods| {
                self.key_bindings.iter().any(|binding| {
                    binding.key_sym == key
                        && (binding.mask & binding_modifiers()) == mods
                        && binding.func_opt.is_some_and(|func| {
                            Self::opens_system_ui_panel(func) || Self::is_native_screenshot(func)
                        })
                })
            };
            if let Some(at) = parts.hint.find("   Tab complete first")
                && (self.system_ui_query_replace || bound(keys::KEY_Tab, Mods::empty()))
            {
                parts.hint.replace_range(at..at + "   Tab complete first".len(), "");
            }
            if let Some(at) = parts.hint.find("   Shift+Tab complete last")
                && (self.system_ui_query_replace
                    || bound(keys::KEY_Tab, Mods::SHIFT)
                    || bound(keys::KEY_ISO_Left_Tab, Mods::SHIFT)
                    || bound(keys::KEY_ISO_Left_Tab, Mods::empty()))
            {
                parts.hint.replace_range(at..at + "   Shift+Tab complete last".len(), "");
            }
            let pin_controls = self.features.system_ui.launcher_pin_moves().map(|moves| {
                let shortcuts = [keys::KEY_Up, keys::KEY_Down].map(|key| !bound(key, Mods::CONTROL));
                parts.hint.insert_str(0, crate::backend::api::MoveDirection::hint(shortcuts));
                crate::backend::api::PinControls { moves, shortcuts }
            });
            let panel = &self.features.system_ui;
            let copy_selection = panel.copyable_search_text(self.system_ui_query_replace).is_some();
            if (copy_selection || panel.is_launcher() || panel.is_notification_center())
                && panel.notice_clear_pending().is_none()
                && !bound(keys::KEY_c, Mods::CONTROL)
                && self.panel_copy_unlocked(backend)
            {
                if copy_selection {
                    parts.hint.insert_str(0, "Ctrl+C copy selection    ");
                } else if panel.launcher_copy_title_target().is_some_and(|(id, key)| {
                    self.wintoclient(WindowId::from_raw(id)) == Some(key)
                        && !self.client_is_on_locked_monitor(key)
                }) {
                    parts.hint.insert_str(0, "Ctrl+C copy title    ");
                } else if panel.selected_notification_cursor().is_some() {
                    parts.hint.insert_str(0, "Ctrl+C copy message    ");
                }
            }
            if self.features.system_ui.has_meeting() {
                let arrows = |mods| !bound(keys::KEY_Left, mods) && !bound(keys::KEY_Right, mods);
                let pages = |mods| !bound(keys::KEY_Page_Up, mods) && !bound(keys::KEY_Page_Down, mods);
                if arrows(Mods::empty()) {
                    parts.hint.push_str("    ←/→  15 min");
                }
                if arrows(Mods::SHIFT) {
                    parts.hint.push_str("    Shift+←/→  1 h");
                }
                if pages(Mods::empty()) {
                    parts.hint.push_str("    PgUp/PgDn  day");
                }
                if pages(Mods::SHIFT) {
                    parts.hint.push_str("    Shift+PgUp/PgDn  week");
                }
                if !bound(keys::KEY_Home, Mods::empty()) {
                    parts.hint.push_str("    Home  Reset");
                }
            }
            if let Some(title) = self.features.system_ui.notice_scope_title() {
                parts.title = title;
                if notice_board.is_none() {
                    parts.hint = "Esc back   Ctrl+U clear filter".into();
                }
            } else if self.features.system_ui.notice_sender_target().is_some()
                && !bound(keys::KEY_F4, Mods::empty())
            {
                parts.hint = format!("F4  only this app    {}", parts.hint);
            }
            if self.features.system_ui.is_tags_overview() && !browsing_windows {
                if self.features.system_ui.tags_overview().is_some_and(|grid| {
                    grid.pending.is_none() && grid.cells.get(grid.selected).is_some_and(|cell| {
                        cell.summary.matches.unwrap_or(cell.summary.count) > 0
                    })
                }) && !bound(keys::KEY_F2, Mods::empty()) {
                    parts.hint.insert_str(0, "F2  windows    ");
                }
                if bound(keys::KEY_Return, Mods::CONTROL) {
                    parts.hint = parts.hint.replace("Ctrl+Enter  focus window    ", "");
                }
                if bound(keys::KEY_Tab, Mods::CONTROL) {
                    parts.hint = parts.hint.replace("Ctrl+Tab  window    ", "");
                }
                if let Some(caption) = self.workspace_window_caption() {
                    parts.items = vec![caption];
                }
            }
            let mut clipboard_detail = self
                .features
                .system_ui
                .clipboard_detail(&self.features.clipboard);
            let mark_key = if bound(keys::KEY_space, Mods::CONTROL) {
                "Shift+click mark"
            } else {
                "Ctrl+Space mark"
            };
            let mark_all = if self.features.system_ui.has_filtered_clipboard_text(&self.features.clipboard)
                && !bound(keys::KEY_a, Mods::CONTROL)
            {
                "Ctrl+A mark all text   "
            } else {
                ""
            };
            if let Some(selection) = self.features.system_ui.clipboard_marks() {
                let shortcuts = std::array::from_fn(|i| !bound(keys::KEY_F1 + i as u32, Mods::empty()));
                if let Some(preview) = clipboard_detail.as_mut().and_then(|detail| detail.clipboard.as_mut()) {
                    preview.shortcuts = shortcuts;
                }
                let label = selection.separator().label();
                let keys = if shortcuts[..3] == [true; 3] {
                    "F1–3".to_string()
                } else {
                    shortcuts[..3].iter().enumerate().filter(|(_, enabled)| **enabled)
                        .map(|(i, _)| format!("F{}", i + 1)).collect::<Vec<_>>().join("/")
                };
                let (move_hint, edge_hint) = if let Some(order) = clipboard_detail.as_ref()
                    .and_then(|d| d.clipboard.as_ref()?.order)
                {
                    let arrows = [keys::KEY_Up, keys::KEY_Down];
                    let adjacent = arrows.map(|key| !bound(key, Mods::CONTROL));
                    let [up, down] = arrows.map(|key| !bound(key, Mods::CONTROL | Mods::SHIFT));
                    let edges = match (up && order.index > 0, down && order.index + 1 < order.count) {
                        (true, true) if adjacent == [true; 2] => "+Shift first/last   ",
                        (true, true) => "Ctrl+Shift+↑/↓ first/last   ",
                        (true, false) => "Ctrl+Shift+↑ first   ",
                        (false, true) => "Ctrl+Shift+↓ last   ",
                        _ => "",
                    };
                    (crate::backend::api::MoveDirection::hint(adjacent), edges)
                } else {
                    ("", "")
                };
                // On compact panes keep the count, separator and move gesture
                // together, ahead of optional shortcut reminders.
                let mode = if keys.is_empty() {
                    format!("{label}   {move_hint}{edge_hint}")
                } else {
                    format!("{label}   {move_hint}{edge_hint}{keys}   ")
                };
                let tab = if shortcuts[3] { "F4 Tab   " } else { "" };
                let csv = if shortcuts[4] { "F5 CSV   " } else { "" };
                let json = if shortcuts[5] { "F6 JSON   " } else { "" };
                let reverse = if selection.len() > 1 && !bound(keys::KEY_r, Mods::CONTROL) {
                    "Ctrl+R reverse   "
                } else {
                    ""
                };
                parts.hint = format!("Enter copy {}   {mode}{tab}{csv}{json}{reverse}Esc reset   {mark_key}   {mark_all}Click to mark   Ctrl+Tab filter", selection.len());
            } else if let Some(preview) = clipboard_detail
                .as_mut()
                .and_then(|detail| detail.clipboard.as_mut())
            {
                use crate::backend::api::ClipboardAction;
                // Leave room for both JSON keys when the compact picker
                // also offers several line actions and has no detail pane.
                let crowded = preview.json.contains(&true)
                    && preview.actions[1..].iter().any(Option::is_some);
                parts.hint.clear();
                for i in 0..5 {
                    let Some(action) = preview.action(i) else { continue };
                    preview.shortcuts[i] = !bound(keys::KEY_F1 + i as u32, Mods::empty());
                    if preview.shortcuts[i] {
                        let label = match action {
                            ClipboardAction::JoinLines if crowded => "Join",
                            ClipboardAction::UniqueLines if crowded => "Unique",
                            _ => action.name(),
                        };
                        parts.hint.push_str(&format!("F{} {label}   ", i + 1));
                    }
                }
                parts.hint.push_str(&format!(
                    "Enter original   {mark_key}   {mark_all}Ctrl+P pin   Ctrl+Tab filter"
                ));
            } else if let Some(i) = self.features.system_ui.selected_clipboard()
                && !self.features.system_ui.clipboard_clear_pending()
                && matches!(self.features.clipboard.get(i), Some(crate::jwm::features::ClipboardEntry::Text { .. }))
            {
                parts.hint.insert_str(0, &format!("{mark_key}   {mark_all}"));
            } else if !mark_all.is_empty() {
                parts.hint.insert_str(0, mark_all);
            }
            if self
                .features
                .system_ui
                .clipboard_target()
                .is_some_and(|(id, _)| self.features.clipboard.pinned_by_id(id))
            {
                parts.hint = parts.hint.replace("Ctrl+P pin", "Ctrl+P unpin");
            }
            if (self.features.system_ui.is_launcher()
                || self.features.system_ui.is_clipboard_picker())
                && bound(keys::KEY_p, Mods::CONTROL)
            {
                parts.hint = parts.hint.replace("Ctrl+P ", "Right-click to ");
            }
            // Custom searches cannot cycle. A panel toggle or screenshot
            // binding can also own Ctrl+Tab without disabling the buttons.
            if self.features.system_ui.is_keybindings() && bound(keys::KEY_u, Mods::CONTROL) {
                parts.hint = parts.hint.replace("Ctrl+U clear   ", "");
            }
            if !self.features.system_ui.is_tags_overview()
                && parts.hint.contains("Ctrl+Tab ")
                && (scope.is_none() || bound(keys::KEY_Tab, Mods::CONTROL))
            {
                parts.hint = parts
                    .hint
                    .split("   ")
                    .filter(|command| !command.starts_with("Ctrl+Tab "))
                    .collect::<Vec<_>>()
                    .join("   ");
            }
            if let Some(picker) = self.features.system_ui.layout_picker() {
                let shortcut = if picker.comparison().is_none() {
                    ""
                } else if !bound(keys::KEY_c, Mods::empty()) {
                    "C  compare    "
                } else if !bound(keys::KEY_Tab, Mods::CONTROL) {
                    "Ctrl+Tab  compare    "
                } else {
                    ""
                };
                parts.hint = parts.hint.replace("C  compare    ", shortcut);
                // P keeps its existing modal priority over panel openers.
                if self.key_bindings.iter().any(|binding| {
                    binding.key_sym == keys::KEY_p
                        && (binding.mask & binding_modifiers()).is_empty()
                        && binding.func_opt.is_some_and(Self::is_native_screenshot)
                }) {
                    parts.hint = parts
                        .hint
                        .replace("P  pause    ", "")
                        .replace("P  resume    ", "");
                }
            }
            if let Some(strip) = &mut wallpaper_timeline {
                strip.speed_shortcut = !bound(keys::KEY_F6, Mods::empty());
            }
            let wallpaper_rows = self
                .features
                .system_ui
                .style_wallpapers(&mut parts, |key| bound(key, Mods::empty()));
            let search_tabs = scope.and_then(|scope| {
                crate::backend::api::SearchTabs::new(
                    scope,
                    viewport.width as f32 / content_scale.unwrap_or(1.),
                    font,
                    pixels,
                )
            });
            if search_tabs.is_none()
                && let Some(SearchScope::Appearance(category)) = scope
            {
                // Extremely narrow cards still identify the keyboard filter.
                parts.title = format!("{} · Appearance", category.label());
            }
            let scale = content_scale.unwrap_or(1.);
            let calendar = self.features.system_ui.calendar_grid(
                [viewport.width as f32 / scale, viewport.height as f32 / scale],pixels);
            if let Some(selected)=self.features.system_ui.selected_date()
                && let crate::jwm::features::SystemUiState::Calendar {copied,anchor,..}=&self.features.system_ui
            {
                    if let Some(grid) = calendar {
                        // The card centres individual glyphs. The compact text fallback
                        // below keeps the original row indices and edge gestures.
                        parts.title.clear();
                        parts.items.truncate(1);
                        let range = if bound(keys::KEY_space, Mods::empty()) {
                            ""
                        } else if anchor.is_some() {
                            "Space  clear range   "
                        } else {
                            "Space  range   "
                        };
                        let overview = if bound(keys::KEY_y, Mods::empty()) {""} else {"Y  year   "};
                        let week = if bound(keys::KEY_w, Mods::empty()) {""} else {"W  week   "};
                        use crate::jwm::features::calendar::CalendarPeriod;
                        let month = if bound(keys::KEY_m, Mods::empty()) {""} else {"M  month   "};
                        let quarter = if bound(keys::KEY_q, Mods::empty()) {""} else {"Q  quarter   "};
                        let whole = |period: CalendarPeriod| {
                            anchor.is_some_and(|start| period.bounds(selected, 0) == Some((start, selected)))
                        };
                        let step = if whole(CalendarPeriod::Month)
                            && !bound(keys::KEY_Left, Mods::CONTROL)
                            && !bound(keys::KEY_Right, Mods::CONTROL)
                        {
                            "Ctrl+←/→  move month   "
                        } else if whole(CalendarPeriod::Quarter)
                            && !bound(keys::KEY_Page_Up, Mods::CONTROL)
                            && !bound(keys::KEY_Page_Down, Mods::CONTROL)
                        {
                            "Ctrl+PgUp/PgDn  move quarter   "
                        } else if anchor.is_some()
                            && !bound(keys::KEY_Up, Mods::CONTROL)
                            && !bound(keys::KEY_Down, Mods::CONTROL)
                        {
                            "Ctrl+↑/↓  move week   "
                        } else {
                            ""
                        };
                        parts.hint=if grid.year.is_some(){
                            if grid.width < 440. {
                                "Enter  open   Esc  back".into()
                            }else{
                                "← ↑ ↓ →  month    PgUp / PgDn  year    Enter  open    Esc  back".into()
                            }
                        } else if anchor.is_some() {
                            format!("{step}{range}Enter  copy   Shift+←/→  day   Shift+↑/↓  week   Esc  close")
                        } else {
                            format!("{overview}{week}{month}{quarter}{range}Shift+←/→  day   Shift+↑/↓  week   Enter  copy   Esc  close")
                        };
                    } else {
                        parts.title = selected.to_string();
                        if let Some(start) = anchor {
                            parts.items[0] = format!("Anchor  {start}");
                        }
                        parts.hint = match copied {
                            Some(true) => "Copied",
                            Some(false) => "Copy unavailable",
                            None => "Shift+←/→  day   Enter  copy   Esc  close",
                        }
                        .into();
                    }
            }
            let quiet_bar = if self.features.system_ui.is_notification_center() {
                let width = notice_board.as_ref().map_or_else(
                    || {
                        crate::backend::compositor_common::system_ui_panel::max_content_width(
                            viewport.width as f32 / content_scale.unwrap_or(1.),
                        )
                    },
                    |board| board.metrics.title_width(),
                );
                self.features.system_ui.prepare_quiet_bar(
                    &mut parts,
                    width as f32,
                    pixels,
                    self.do_not_disturb,
                    self.features.notifications.quiet_until(),
                )
            } else {
                None
            };
            SystemUiOverlay {
                calculator_visual: self.features.system_ui.calculator_visual(),
                pin_controls,
                wallpaper_timeline,
                wallpaper_rows,
                shortcuts: self.features.system_ui.shortcut_rows(),
                calendar,
                search_tabs,
                snap_assist: self.snap_assist_overlay(),
                switcher_can_restore_pair: self.selected_pair_member(backend),
                switcher,
                title: parts.title,
                reserved_digits,
                notice_board,
                quiet_bar,
                activity_rows: self.features.system_ui.activity_rows(),
                row_details: self.features.system_ui.clipboard_details(),
                picker_detail: self
                    .features
                    .system_ui
                    .launcher_detail()
                    .map(|mut detail| {
                        if let Some(action) = self.features.system_ui.selected_split_layout() {
                            self.describe_split_action(backend, action, &mut detail);
                        }
                        detail
                    })
                    .or(clipboard_detail),
                query: parts.query,
                query_prompt: self.features.system_ui.search_prompt(),
                password_prompt: self
                    .features
                    .system_ui
                    .is_prompting_wifi_passphrase()
                    .then_some(crate::backend::api::PasswordPrompt {
                        placeholder: "Enter Wi-Fi password",
                        submit: "Connect",
                    }),
                preview_actions,
                preview_focus: self.features.system_ui.preview_focus(),
                items: parts.items,
                selected: parts.selected,
                hint: parts.hint,
                scroll: parts.scroll,
                picker: if self.features.system_ui.launcher_shortcuts_enabled() {
                    Some(SystemUiPicker::Launcher)
                } else if self.features.system_ui.computed_result().is_some() {
                    Some(SystemUiPicker::Calculator)
                } else if browsing_windows
                    || (self.features.system_ui.is_window_switcher() && !self.touchpad_switcher_active())
                {
                    Some(SystemUiPicker::Switcher)
                } else if self.features.system_ui.is_clipboard_picker() {
                    Some(SystemUiPicker::Clipboard)
                } else {
                    None
                },
                control_center: self.features.system_ui.is_control_center(),
                hub_search_active: self.features.system_ui.searching_hub(),
                hub_grid,
                locked: self.features.system_ui.is_locked(),
                monitor_lock: self.features.system_ui.monitor_lock_target().is_some(),
                viewport,
                content_scale,
                filmstrip: self.features.system_ui.layout_picker().map(|picker| {
                    let now = std::time::Instant::now();
                    LayoutFilmstrip {
                        cells: picker
                            .layouts
                            .iter()
                            .zip(&picker.previews)
                            .map(|(layout, windows)| LayoutFilmCell {
                                label: layout.label(),
                                windows: windows.clone(),
                                // The fullscreen layout is the one that takes
                                // the bar down with it.
                                shows_bar: !layout.is_fullscreen_layout(),
                            })
                            .collect(),
                        selected: picker.selected,
                        comparison: picker.comparison(),
                        button_press: picker.button_press,
                        examples: picker.uses_examples(),
                        paused: picker.paused(),
                        countdown: picker.countdown(now),
                    }
                }),
                tags_grid: self
                    .features
                    .system_ui
                    .tags_overview()
                    .filter(|_| !browsing_windows)
                    .map(|overview| TagsGrid {
                        cells: overview.cells.clone(),
                        cols: overview.cols,
                        selected: overview.selected,
                        drag: overview.drag_feedback(),
                        // The on-screen tag's cell draws live window textures;
                        // the compositor falls back to the wireframe for any
                        // window whose texture it cannot find.
                        live: live_cell(overview),
                        live_outputs: crate::jwm::features::tags_overview::live_cells(overview),
                    }),
                // The wallpaper picker's side preview tracks the highlight:
                // the row key is the path the picker would apply, so the
                // compositor decodes exactly what an Enter would load. Any
                // other panel — or none — carries no path and retires it.
                side_preview: self
                    .features
                    .system_ui
                    .selected_wallpaper()
                    .map(str::to_string),
                side_preview_second: self.features.dynamic_wallpaper.preview_second(),
                window_preview,
                touchpad_swipe_id: self.touchpad_switcher_id(),
                query_selected: self.system_ui_query_replace,
                query_cursor: self.features.system_ui.search_cursor(),
                scroll_drag_t: self.system_ui_scroll_drag_t,
                switches,
                brightness_rail,
                volume_rail,
                theme_swatches,
                section_rules,
                list_viewport: parts
                    .scroll
                    .and_then(|_| self.features.system_ui.list_viewport()),
            }
        }));
        backend.compositor_force_full_redraw();
    }

    /// Global output rectangle for ordinary system UI. The session lock is a
    /// separate security surface and always returns the full virtual desktop;
    /// missing or invalid selected-monitor state safely falls back there too.
    ///
    /// A monitor's unlock prompt is the one lock card with a rectangle of its
    /// own: it belongs to the output whose shade it would lift, which is
    /// never the selected one — the selection was moved off that monitor when
    /// it was locked.
    pub(crate) fn system_ui_viewport(&self) -> SystemUiViewport {
        let monitor = match self.features.system_ui.monitor_lock_target() {
            Some(num) => self.locked_monitor_rect(num),
            None => self.state.sel_mon.and_then(|key| {
                self.state.monitors.get(key).map(|monitor| {
                    let geometry = &monitor.geometry;
                    (geometry.m_x, geometry.m_y, geometry.m_w, geometry.m_h)
                })
            }),
        };
        choose_system_ui_viewport(
            self.features.system_ui.is_session_lock(),
            monitor,
            (self.s_w, self.s_h),
        )
    }

    /// The live caps-lock state, read back from the backend's current
    /// modifier mask; `None` when the backend cannot report it right now.
    fn current_caps_lock(backend: &dyn Backend) -> Option<bool> {
        let (_, _, mask, _) = backend.input_ops().query_pointer_root().ok()?;
        Some(backend.key_ops().clean_mods(mask).contains(Mods::CAPS))
    }

    fn printable_keysym(keysym: u32) -> Option<char> {
        char::from_u32(xkbcommon::xkb::keysym_to_utf32(
            xkbcommon::xkb::Keysym::new(keysym),
        ))
        .filter(|ch| !ch.is_control())
    }

    /// Resolve only text keys after explicit bindings. A dead accent in
    /// the binding layout may be ordinary punctuation in the active one.
    fn search_text_keysym(
        ops: &mut dyn crate::backend::api::KeyOps,
        keycode: u8,
        base: u32,
        state: u16,
        mods: Mods,
    ) -> Option<u32> {
        let text_key = |key| {
            matches!(
                key,
                keys::KEY_dead_grave..=keys::KEY_dead_currency
                    | keys::KEY_dead_a..=keys::KEY_dead_greek
                    | keys::KEY_dead_lowline..=keys::KEY_dead_longsolidusoverlay
            ) || Self::printable_keysym(key).is_some()
        };
        let mapped = ops.mapped_text_keysym(keycode, state);
        if (mapped.is_none() && !mods.contains(Mods::SHIFT)) || !text_key(base) {
            return None;
        }
        mapped.or_else(|| {
            ops.second_level_keysym(keycode)
                .filter(|&sym| text_key(sym))
        })
    }

    pub(crate) fn system_ui_char(keysym: u32, mods: Mods) -> Option<char> {
        let mut ch = Self::printable_keysym(keysym)?;
        let shifted = mods.contains(Mods::SHIFT);
        let caps = mods.contains(Mods::CAPS);
        if ch.is_ascii_alphabetic() {
            ch = if shifted ^ caps {
                ch.to_ascii_uppercase()
            } else {
                ch.to_ascii_lowercase()
            };
            return Some(ch);
        }
        if shifted {
            ch = match ch {
                '1' => '!',
                '2' => '@',
                '3' => '#',
                '4' => '$',
                '5' => '%',
                '6' => '^',
                '7' => '&',
                '8' => '*',
                '9' => '(',
                '0' => ')',
                '-' => '_',
                '=' => '+',
                '[' => '{',
                ']' => '}',
                '\\' => '|',
                ';' => ':',
                '\'' => '"',
                ',' => '<',
                '.' => '>',
                '/' => '?',
                '`' => '~',
                other => other,
            };
        }
        // XKB Unicode keysyms already identify the character selected by an
        // international layout. Restricting this to ASCII made launcher
        // searches and Wi-Fi passphrases reject accented and CJK input even
        // though the font/raster path is UTF-8 throughout.
        Some(ch)
    }

    /// Enter on the lock screen: hand the password field to the PAM worker.
    /// A wrong password costs ~2s inside `pam_authenticate` on stock
    /// pam_unix — and pam_sss, fingerprint or faillock modules wait
    /// arbitrarily long — so running it here would freeze the whole
    /// compositor; the frame tick's [`Self::poll_lock_auth_job`] adopts the
    /// outcome instead. One attempt at a time: while the worker holds a
    /// password, Enter is dead and the field keeps collecting the next try.
    /// Esc is untouched — it still only clears the field, never the worker.
    fn submit_lock_password(&mut self) {
        let Some(password) = self.features.system_ui.begin_authentication() else {
            return;
        };
        let job = crate::jwm::features::system_ui::start_authentication(password);
        let job = self.track_background_job(job);
        self.features.system_ui.track_authentication(job);
    }

    /// Adopt the lock screen's finished PAM authentication. Called from the
    /// frame tick beside the other worker polls; does nothing while the
    /// worker is still running, and nothing at all once the lock is gone —
    /// the attempt lives in the lock state, so a dismissed lock took its
    /// worker handle with it. Success runs exactly the path the inline
    /// authentication took (`close_system_ui`), failure shows the same row
    /// it did; the worker has already wiped the password on either outcome.
    pub(crate) fn poll_lock_auth_job(&mut self, backend: &mut dyn Backend) {
        use crate::jwm::features::system_ui::AuthPoll;
        match self.features.system_ui.poll_authentication() {
            AuthPoll::Pending => {}
            AuthPoll::Completed(true) => {
                // Read before the close: the scope lives inside the lock
                // state, so closing the card forgets which monitor the
                // password was for.
                let monitor = self.features.system_ui.monitor_lock_target();
                self.close_system_ui(backend);
                if let Some(num) = monitor {
                    self.lift_monitor_lock(backend, num);
                }
            }
            AuthPoll::Completed(false) => {
                self.features.system_ui.authentication_failed();
                self.sync_system_ui(backend);
            }
            AuthPoll::Refused => {
                // The OS refused the worker a thread: no authentication
                // ran, so the progress row comes down and Enter may retry.
                self.features.system_ui.authentication_aborted();
                self.sync_system_ui(backend);
            }
        }
    }

    pub(crate) fn sync_screenshot_annotation_style(&self, backend: &mut dyn Backend) {
        let color = self.features.screenshot.color;
        backend.compositor_set_annotation_color([
            color[0] as f32 / 255.0,
            color[1] as f32 / 255.0,
            color[2] as f32 / 255.0,
            color[3] as f32 / 255.0,
        ]);
        backend.compositor_set_annotation_line_width(self.features.screenshot.line_width as f32);
    }

    fn emit_screenshot_polyline(
        backend: &mut dyn Backend,
        color: [u8; 4],
        width: u32,
        points: &[(f32, f32)],
    ) {
        if points.len() < 2 {
            return;
        }
        backend.compositor_set_annotation_color([
            color[0] as f32 / 255.0,
            color[1] as f32 / 255.0,
            color[2] as f32 / 255.0,
            color[3] as f32 / 255.0,
        ]);
        backend.compositor_set_annotation_line_width(width as f32);
        backend.compositor_annotation_begin_stroke();
        for &(x, y) in points {
            backend.compositor_annotation_add_point(x, y);
        }
    }

    fn emit_screenshot_annotation(backend: &mut dyn Backend, annotation: &ScreenshotAnnotation) {
        match annotation {
            ScreenshotAnnotation::Freehand {
                points,
                color,
                width,
            } => Self::emit_screenshot_polyline(backend, *color, *width, points),
            ScreenshotAnnotation::Line {
                from,
                to,
                color,
                width,
            } => Self::emit_screenshot_polyline(backend, *color, *width, &[*from, *to]),
            ScreenshotAnnotation::Arrow {
                from,
                to,
                color,
                width,
            } => {
                Self::emit_screenshot_polyline(backend, *color, *width, &[*from, *to]);
                let angle = (from.1 - to.1).atan2(from.0 - to.0);
                let head = (*width as f32 * 4.0).max(14.0);
                for offset in [0.55_f32, -0.55_f32] {
                    let p = (
                        to.0 + (angle + offset).cos() * head,
                        to.1 + (angle + offset).sin() * head,
                    );
                    Self::emit_screenshot_polyline(backend, *color, *width, &[*to, p]);
                }
            }
            ScreenshotAnnotation::Rectangle {
                from,
                to,
                color,
                width,
            } => {
                let x0 = from.0.min(to.0);
                let y0 = from.1.min(to.1);
                let x1 = from.0.max(to.0);
                let y1 = from.1.max(to.1);
                let points = [(x0, y0), (x1, y0), (x1, y1), (x0, y1), (x0, y0)];
                Self::emit_screenshot_polyline(backend, *color, *width, &points);
            }
            ScreenshotAnnotation::Ellipse {
                from,
                to,
                color,
                width,
            } => {
                let cx = (from.0 + to.0) * 0.5;
                let cy = (from.1 + to.1) * 0.5;
                let rx = (from.0 - to.0).abs() * 0.5;
                let ry = (from.1 - to.1).abs() * 0.5;
                if rx < 1.0 || ry < 1.0 {
                    return;
                }
                let mut points = Vec::with_capacity(65);
                for i in 0..=64 {
                    let t = i as f32 / 64.0 * std::f32::consts::TAU;
                    points.push((cx + rx * t.cos(), cy + ry * t.sin()));
                }
                Self::emit_screenshot_polyline(backend, *color, *width, &points);
            }
            ScreenshotAnnotation::Marker {
                points,
                color,
                width,
            } => Self::emit_screenshot_polyline(backend, *color, *width, points),
            ScreenshotAnnotation::FilledRectangle { from, to, color } => {
                let [x, y, w, h] = normalized_rect(*from, *to);
                backend.compositor_annotation_add_quad(AnnotationQuad {
                    x,
                    y,
                    w,
                    h,
                    radius: 0.0,
                    color: linear_rgba(*color),
                });
            }
            ScreenshotAnnotation::Pixelate { from, to, block } => {
                // Blocks are baked into the PNG, not previewed one by one — a
                // large region would be thousands of quads redrawn on every
                // pointer motion. A scrim plus a sampled grid says "this will
                // become blocks this big" for two draw calls.
                let rect = normalized_rect(*from, *to);
                backend.compositor_annotation_add_quad(AnnotationQuad {
                    x: rect[0],
                    y: rect[1],
                    w: rect[2],
                    h: rect[3],
                    radius: 0.0,
                    color: [0.05, 0.05, 0.07, 0.55],
                });
                Self::emit_region_grid(backend, rect, *block as f32);
            }
            ScreenshotAnnotation::Invert { from, to } => {
                let [x, y, w, h] = normalized_rect(*from, *to);
                backend.compositor_annotation_add_quad(AnnotationQuad {
                    x,
                    y,
                    w,
                    h,
                    radius: 0.0,
                    color: [0.85, 0.85, 0.9, 0.45],
                });
                Self::emit_screenshot_polyline(
                    backend,
                    [255, 255, 255, 255],
                    1,
                    &[(x, y), (x + w, y), (x + w, y + h), (x, y + h), (x, y)],
                );
            }
            ScreenshotAnnotation::Counter {
                at,
                number,
                color,
                radius,
            } => {
                backend.compositor_annotation_add_quad(AnnotationQuad::disc(
                    at.0,
                    at.1,
                    *radius,
                    linear_rgba(*color),
                ));
                backend.compositor_annotation_add_text(AnnotationLabel {
                    x: at.0,
                    y: at.1,
                    size: (*radius * 1.15).max(8.0),
                    color: counter_ink(*color),
                    text: number.to_string(),
                    anchor_center: true,
                });
            }
            ScreenshotAnnotation::Text {
                at,
                text,
                color,
                size,
            } => backend.compositor_annotation_add_text(AnnotationLabel {
                x: at.0,
                y: at.1,
                size: *size,
                color: linear_rgba(*color),
                text: text.clone(),
                anchor_center: false,
            }),
        }
    }

    /// Draw a grid over `rect` with roughly `stride`-pixel cells, sampled down
    /// so a large region never turns into hundreds of strokes.
    fn emit_region_grid(backend: &mut dyn Backend, rect: [f32; 4], stride: f32) {
        const MAX_LINES: f32 = 24.0;
        let [x, y, w, h] = rect;
        let stride_x = stride.max(w / MAX_LINES).max(2.0);
        let stride_y = stride.max(h / MAX_LINES).max(2.0);
        let ink = [255, 255, 255, 150];
        let mut gx = x + stride_x;
        while gx < x + w {
            Self::emit_screenshot_polyline(backend, ink, 1, &[(gx, y), (gx, y + h)]);
            gx += stride_x;
        }
        let mut gy = y + stride_y;
        while gy < y + h {
            Self::emit_screenshot_polyline(backend, ink, 1, &[(x, gy), (x + w, gy)]);
            gy += stride_y;
        }
    }

    pub(crate) fn sync_screenshot_annotation_overlay(
        &self,
        backend: &mut dyn Backend,
        include_current: bool,
    ) {
        if !backend.has_compositor()
            || !self.features.screenshot.active
            || !self.features.screenshot.committed
        {
            return;
        }
        backend.compositor_set_annotation_mode(false);
        backend.compositor_set_annotation_mode(true);
        for annotation in &self.features.screenshot.annotations {
            Self::emit_screenshot_annotation(backend, annotation);
        }
        if include_current {
            if let Some(annotation) = self.features.screenshot.current_annotation_preview() {
                Self::emit_screenshot_annotation(backend, &annotation);
            }
        }
        // The label being typed is always shown, drag or no drag: you cannot
        // type blind.
        if let Some(annotation) = self.features.screenshot.text_draft_preview() {
            Self::emit_screenshot_annotation(backend, &annotation);
        }
        self.sync_screenshot_annotation_style(backend);
        backend.compositor_force_full_redraw();
    }

    /// Publish an adjusted crop and the toolbar that belongs to it. Moving
    /// alters the geometry of the marks. Resizing changes only their clip.
    pub(crate) fn sync_screenshot_crop(&mut self, backend: &mut dyn Backend, moved_marks: bool) {
        if backend.has_compositor() {
            backend.compositor_set_snap_preview(
                self.features
                    .screenshot
                    .get_selection_rect()
                    .map(|r| (r.x as f32, r.y as f32, r.w as f32, r.h as f32)),
            );
            if moved_marks {
                self.sync_screenshot_annotation_overlay(backend, true);
            } else {
                backend.compositor_force_full_redraw();
            }
        }
        self.features.screenshot.hovered_button = None;
        self.sync_screenshot_toolbar(backend);
        self.sync_screenshot_editor_cursor(backend, self.last_mouse_root);
    }

    /// Rebuild the toolbar from the current editor state and publish it.
    ///
    /// The model is stored back into `ScreenshotState` because the hit test
    /// has to run against exactly the rectangles that were painted — deriving
    /// them a second time at click time is how a button ends up doing its
    /// neighbour's job.
    pub(crate) fn sync_screenshot_toolbar(&mut self, backend: &mut dyn Backend) {
        if !self.features.screenshot.active
            || !self.features.screenshot.committed
            || self.features.screenshot.scrolling
        {
            if self.features.screenshot.toolbar.take().is_some() {
                backend.compositor_set_screenshot_toolbar(None);
            }
            return;
        }
        let Some(selection) = self.features.screenshot.get_selection_rect() else {
            if self.features.screenshot.toolbar.take().is_some() {
                backend.compositor_set_screenshot_toolbar(None);
            }
            return;
        };

        // Entering or leaving a text draft can keep the same toolbar model.
        // Publish the keyboard context before the unchanged-toolbar fast path.
        self.sync_capture_hint(backend);
        let entries = self.features.screenshot.toolbar_entries();
        let hovered = self.features.screenshot.hovered_button;
        let mut buttons: Vec<ToolbarButton> = entries.into_iter().map(|e| e.button).collect();
        if let Some(index) = hovered {
            if let Some(button) = buttons.get_mut(index) {
                button.hovered = true;
            }
        }

        let screen = [0.0, 0.0, self.s_w as f32, self.s_h as f32];
        let max_width = screen[2] - 2.0 * screenshot_toolbar::SCREEN_MARGIN;
        let button_size = screenshot_toolbar::fit_button_size(&buttons, max_width);
        let extent = screenshot_toolbar::track_extent_for(&buttons, button_size, max_width);
        let hint = crate::backend::compositor_common::capture_hint::capture_hint_layout(
            screen[2],
            screen[3],
            (screen[2] * 0.55).min(720.0),
            16.0,
            0.0,
        )
        .chip;
        let bar = screenshot_toolbar::place_avoiding(
            [
                selection.x as f32,
                selection.y as f32,
                selection.w as f32,
                selection.h as f32,
            ],
            screen,
            extent,
            Some(hint),
        );

        let toolbar = ScreenshotToolbar {
            crop: Some(screenshot_toolbar::EditorCrop {
                rect: selection,
                adjustable: self.features.screenshot.tool == ScreenshotTool::Select,
            }),
            bar,
            button_size,
            buttons,
            // The compositor owns the hover envelope: every published strip
            // starts it fresh.
            hover_ease: Default::default(),
        };
        if self.features.screenshot.toolbar.as_ref() == Some(&toolbar) {
            return;
        }
        self.features.screenshot.toolbar = Some(toolbar.clone());
        backend.compositor_set_screenshot_toolbar(Some(toolbar));
        backend.compositor_force_full_redraw();
    }

    /// Run one toolbar command and republish everything it changed.
    ///
    /// The three commands that end the capture return early: `finish` and
    /// `cancel` already tear the editor down, and re-syncing an overlay that
    /// no longer exists would put the strip back on screen for a frame — the
    /// frame the compositor captures.
    pub(crate) fn apply_screenshot_toolbar_command(
        &mut self,
        backend: &mut dyn Backend,
        command: ToolbarCommand,
    ) {
        match command {
            ToolbarCommand::SelectTool(tool) => {
                // Leaving the text tool finishes whatever was being typed
                // rather than dropping it on the floor.
                if self.features.screenshot.tool == ScreenshotTool::Text
                    && tool != ScreenshotTool::Text
                {
                    self.features.screenshot.commit_text_draft();
                }
                self.features.screenshot.set_tool(tool);
            }
            ToolbarCommand::Thinner => self.features.screenshot.decrease_line_width(),
            ToolbarCommand::Thicker => self.features.screenshot.increase_line_width(),
            ToolbarCommand::NextColor => self.features.screenshot.next_palette_color(),
            ToolbarCommand::Undo => self.features.screenshot.undo_annotation(),
            ToolbarCommand::Redo => self.features.screenshot.redo_annotation(),
            ToolbarCommand::Scroll => return self.start_scroll_screenshot(backend),
            ToolbarCommand::RecordGif => return self.record_gif_from_screenshot(backend),
            ToolbarCommand::Copy => return self.finish_screenshot_select(backend, true),
            ToolbarCommand::Save => return self.finish_screenshot_select(backend, false),
            ToolbarCommand::Cancel => return self.cancel_screenshot_select(backend),
        }
        self.sync_screenshot_annotation_style(backend);
        self.sync_screenshot_annotation_overlay(backend, true);
        self.sync_screenshot_editor_cursor(backend, self.last_mouse_root);
        self.sync_screenshot_toolbar(backend);
    }

    /// Which toolbar button, if any, is under `(x, y)`.
    pub(crate) fn screenshot_toolbar_hit(&self, x: f64, y: f64) -> Option<usize> {
        let toolbar = self.features.screenshot.toolbar.as_ref()?;
        screenshot_toolbar::button_at(
            toolbar.bar,
            &toolbar.buttons,
            toolbar.button_size,
            x as f32,
            y as f32,
        )
    }

    /// Whether `(x, y)` is anywhere on the toolbar, button or padding. A press
    /// in the gap between two buttons still belongs to the strip and must not
    /// start drawing on the canvas underneath it.
    pub(crate) fn screenshot_toolbar_contains(&self, x: f64, y: f64) -> bool {
        self.features
            .screenshot
            .toolbar
            .as_ref()
            .is_some_and(|toolbar| {
                screenshot_toolbar::hits_toolbar(toolbar.bar, x as f32, y as f32)
            })
    }

    fn select_calendar_range(&mut self, start: chrono::NaiveDate, end: chrono::NaiveDate) {
        if let crate::jwm::features::SystemUiState::Calendar { anchor, .. } =
            &mut self.features.system_ui
        {
            *anchor = Some(start);
            self.features.system_ui.select_date(end);
        }
    }

    pub(crate) fn activate_calendar(
        &mut self,
        backend: &mut dyn Backend,
        action: crate::backend::api::CalendarAction,
    ) {
        use crate::backend::api::CalendarAction::*;
        let Some(selected) = self.features.system_ui.selected_date() else {
            return;
        };
        use crate::jwm::features::SystemUiState;
        use chrono::Datelike;
        if let SystemUiState::Calendar {
            overview: Some(draft),
            ..
        } = &mut self.features.system_ui
        {
            match action {
                Year(delta) => draft.cursor.shift_year(delta),
                Today => draft.reset(),
                Back => {
                    self.features.system_ui.close_calendar_overview(false);
                }
                VisitMonth(first) if first.year() == draft.cursor.year => {
                    draft.cursor.month = first.month();
                    self.features.system_ui.close_calendar_overview(true);
                }
                PickDay(day) if day.year() == draft.cursor.year => {
                    self.features.system_ui.close_calendar_overview(false);
                    self.features.system_ui.select_date(day);
                }
                _ => return,
            }
            self.sync_system_ui(backend);
            return;
        }
        match action {
            ShowYear(date) => {
                if date == selected
                    && let SystemUiState::Calendar {
                        view,
                        preferred_day,
                        overview,
                        ..
                    } = &mut self.features.system_ui
                {
                    *overview = Some(crate::jwm::features::calendar::YearOverview {
                        cursor: *view,
                        preferred_day: *preferred_day,
                        columns: 4,
                    });
                }
            }
            Back | VisitMonth(_) | PickDay(_) => return,
            Month(delta) => self.features.system_ui.shift_calendar(delta, 0, false),
            Year(delta) => self.features.system_ui.shift_calendar(0, delta, false),
            Clock | Today => self.features.system_ui.shift_calendar(0, 0, true),
            Select(date) => self.features.system_ui.select_date(date),
            SelectWeek { monday, sunday } => {
                // Keep the month on screen when its last week ends in the
                // next month. Range copy orders the endpoints either way.
                let (start, end) =
                    if monday.month() == selected.month() && sunday.month() != selected.month() {
                        (sunday, monday)
                    } else {
                        (monday, sunday)
                    };
                self.select_calendar_range(start, end);
            }
            ToggleRange {
                selected: day,
                anchor: start,
            } => {
                if let crate::jwm::features::SystemUiState::Calendar { anchor, copied, .. } =
                    &mut self.features.system_ui
                    && day == selected
                    && start == *anchor
                {
                    *anchor = start.is_none().then_some(day);
                    *copied = None;
                }
            }
            Copy(_) | CopyRange { .. } => {
                // A held pointer must not write dates from an obsolete frame.
                let anchor = self.features.system_ui.calendar_anchor();
                let expected =
                    crate::backend::api::CalendarAction::copy_selection(selected, anchor);
                if action != expected || self.system_ui_dirty {
                    return;
                }
                let text = if let Some(start) = anchor {
                    format!("{}/{}", start.min(selected), start.max(selected))
                } else {
                    selected.to_string()
                };
                let success = backend.set_clipboard_text(&text);
                if success {
                    self.record_clipboard(&text);
                }
                if let crate::jwm::features::SystemUiState::Calendar { copied, .. } =
                    &mut self.features.system_ui
                {
                    *copied = Some(success);
                }
            }
        }
        self.sync_system_ui(backend);
    }

    /// Key handling while the control center is open: Up/Down move between
    /// rows, Left/Right drive sliders, Return/space activates toggles.
    /// Pointer middle-click on Volume calls this with `m` (mute, not seek).
    pub(crate) fn handle_control_center_key(
        &mut self,
        backend: &mut dyn Backend,
        control: crate::jwm::features::ControlKind,
        keysym: u32,
        mods: Mods,
    ) {
        use crate::jwm::features::{ControlKind, SLIDER_STEP, ShellHubRoute, system_controls};

        let command_mods = Mods::CONTROL | Mods::ALT | Mods::SUPER;
        let route = (!mods.intersects(command_mods))
            .then(|| Self::system_ui_char(keysym, mods))
            .flatten()
            .and_then(ShellHubRoute::from_shortcut);
        if let Some(route) = route {
            if let Err(error) = self.open_shell_hub_route(backend, route, true) {
                log::debug!("shell hub route {}: {error}", route.label());
            }
            return;
        }

        let horizontal_adjustment = matches!(
            control,
            ControlKind::Volume
                | ControlKind::Brightness
                | ControlKind::BarPosition
                | ControlKind::BarThickness
                | ControlKind::BarPadding
                | ControlKind::PowerProfile
                | ControlKind::Media
                | ControlKind::Network
                | ControlKind::Bluetooth
        );
        // With Ctrl held, horizontal arrows only move focus. Even at
        // an edge they must not adjust a volume, skip a track or power a radio.
        if mods == Mods::CONTROL
            && self.features.system_ui.hub_grid().is_some()
            && matches!(keysym, keys::KEY_Left | keys::KEY_Right)
        {
            let dx = if keysym == keys::KEY_Left { -1 } else { 1 };
            if self.features.system_ui.navigate_hub_grid(dx, 0) {
                self.sync_system_ui(backend);
            }
            return;
        }
        let direction = match keysym {
            keys::KEY_Up => Some((0, -1)),
            keys::KEY_Down => Some((0, 1)),
            keys::KEY_Left if !horizontal_adjustment => Some((-1, 0)),
            keys::KEY_Right if !horizontal_adjustment => Some((1, 0)),
            _ => None,
        };
        if let Some((dx, dy)) = direction
            && self.features.system_ui.navigate_hub_grid(dx, dy)
        {
            self.sync_system_ui(backend);
            return;
        }
        let slider_delta = match keysym {
            keys::KEY_Left => Some(-SLIDER_STEP),
            keys::KEY_Right => Some(SLIDER_STEP),
            _ => None,
        };
        let activate = keysym == keys::KEY_Return || keysym == keys::KEY_space;

        if keysym == keys::KEY_Up {
            self.features.system_ui.move_selection(-1);
        } else if keysym == keys::KEY_Down || keysym == keys::KEY_Tab {
            self.features.system_ui.move_selection(1);
        } else {
            match control {
                ControlKind::Shell(route) => {
                    if activate {
                        if let Err(error) = self.open_shell_hub_route(backend, route, true) {
                            log::debug!("shell hub route {}: {error}", route.label());
                        }
                        return;
                    }
                }
                ControlKind::Media => {
                    // Left/Right skip tracks rather than adjusting a value;
                    // the bridge pushes the new state back, which refreshes
                    // this row.
                    let command = if keysym == keys::KEY_Left {
                        Some(crate::jwm::features::MediaCommand::Previous)
                    } else if keysym == keys::KEY_Right {
                        Some(crate::jwm::features::MediaCommand::Next)
                    } else if activate {
                        Some(crate::jwm::features::MediaCommand::PlayPause)
                    } else {
                        None
                    };
                    if let Some(command) = command
                        && let Err(error) = self.send_media_command(command)
                    {
                        log::debug!("control center media: {error}");
                    }
                    // `p` hands the row — and the transport keys with it — to
                    // the next player the bridge reported; the re-published
                    // state rebuilds this row and raises the media OSD. With
                    // one player (or none) there is nothing to switch to.
                    if keysym == keys::KEY_p
                        && let Err(error) = self.cycle_media_player()
                    {
                        log::debug!("control center media: {error}");
                    }
                    // `o` opens the Players picker when there is somewhere to
                    // choose from; a single-player row has nothing to list.
                    if keysym == keys::KEY_o
                        && let Some(state) = self.features.media.get()
                        && state.players.len() >= 2
                    {
                        self.features.system_ui_return_to_hub = true;
                        self.features.system_ui =
                            crate::jwm::features::SystemUiState::media_players_picker(state);
                        self.sync_system_ui(backend);
                        return;
                    }
                }
                ControlKind::Volume => {
                    if let Some(delta) = slider_delta {
                        self.adjust_control_slider(ControlKind::Volume, delta);
                    } else if (activate || keysym == keys::KEY_m)
                        && let Some((_, Some(state))) = self
                            .queue_volume_request(system_controls::ControlRequest::VolumeToggleMute)
                    {
                        self.features.system_ui.update_control(
                            ControlKind::Volume,
                            state.percent,
                            state.muted,
                        );
                    }
                }
                ControlKind::Brightness => {
                    if let Some(delta) = slider_delta {
                        self.adjust_control_slider(ControlKind::Brightness, delta);
                    }
                }
                ControlKind::Network => {
                    use crate::jwm::features::connectivity::{self, NetworkRowAction};

                    let radio_on = self
                        .features
                        .connectivity
                        .network
                        .as_ref()
                        .is_some_and(|state| state.wifi_enabled);
                    match connectivity::plan_network_row(radio_on, activate, slider_delta.is_some())
                    {
                        NetworkRowAction::OpenPicker => {
                            if let Some(scan) = connectivity::start_scan() {
                                self.show_wifi_picker(backend, scan, true);
                                return;
                            }
                        }
                        NetworkRowAction::EnableRadio => {
                            // Off the event thread: the worker flips the
                            // radio and re-reads, and the row lands on the
                            // truth — the radio may be hard-blocked and
                            // refuse to come back on. The OSD mirrors the
                            // key-bound toggle so Hub Left/Right is not silent.
                            backend
                                .compositor_show_osd(crate::backend::api::OsdKind::Wifi(true), 0);
                            self.request_radio_set(connectivity::RadioKind::Wifi, true);
                        }
                        NetworkRowAction::SetRadio(enabled) => {
                            backend.compositor_show_osd(
                                crate::backend::api::OsdKind::Wifi(enabled),
                                0,
                            );
                            self.request_radio_set(connectivity::RadioKind::Wifi, enabled);
                        }
                        NetworkRowAction::Nothing => {}
                    }
                }
                ControlKind::Bluetooth => {
                    use crate::jwm::features::connectivity::{self, BluetoothRowAction};

                    let powered = self.features.connectivity.bluetooth.powered;
                    match connectivity::plan_bluetooth_row(
                        powered,
                        activate,
                        slider_delta.is_some(),
                    ) {
                        BluetoothRowAction::OpenPicker => {
                            if let Some(scan) = connectivity::start_device_scan() {
                                self.features.bluetooth_scan =
                                    Some(self.track_background_job(scan));
                                self.features.system_ui_return_to_hub = true;
                                self.features.system_ui =
                                    crate::jwm::features::SystemUiState::bluetooth_picker(
                                        "Reading devices\u{2026}",
                                    );
                                self.sync_system_ui(backend);
                                return;
                            }
                        }
                        BluetoothRowAction::PowerOn => {
                            backend.compositor_show_osd(
                                crate::backend::api::OsdKind::Bluetooth(true),
                                0,
                            );
                            self.request_radio_set(connectivity::RadioKind::Bluetooth, true);
                        }
                        // Powering down can take a Bluetooth keyboard with it,
                        // so `activate_control` withholds it until a second
                        // press confirms. The OSD fires only on that confirm —
                        // the armed first press stays quiet.
                        BluetoothRowAction::SetPower(false) => {
                            if self.features.system_ui.activate_control().is_some() {
                                backend.compositor_show_osd(
                                    crate::backend::api::OsdKind::Bluetooth(false),
                                    0,
                                );
                                self.request_radio_set(connectivity::RadioKind::Bluetooth, false);
                            }
                        }
                        BluetoothRowAction::SetPower(true) => {
                            backend.compositor_show_osd(
                                crate::backend::api::OsdKind::Bluetooth(true),
                                0,
                            );
                            self.request_radio_set(connectivity::RadioKind::Bluetooth, true);
                        }
                        BluetoothRowAction::Nothing => {}
                    }
                }
                ControlKind::AudioOutput | ControlKind::AudioInput => {
                    // Input's `m` mirrors Volume's sink mute: only while this
                    // row is selected, so Volume keeps its own `m`.
                    if control == ControlKind::AudioInput && keysym == keys::KEY_m {
                        if let Err(error) = self.toggle_mic_mute(backend, &WMArgEnum::Int(0)) {
                            log::debug!("control center mic mute: {error}");
                        }
                    } else if activate {
                        let direction = if control == ControlKind::AudioOutput {
                            system_controls::AudioDirection::Output
                        } else {
                            system_controls::AudioDirection::Input
                        };
                        let devices = system_controls::audio_devices(direction);
                        if !devices.is_empty() {
                            // Swap the panel for the picker; the grabs stay.
                            self.features.system_ui_return_to_hub = true;
                            self.features.system_ui =
                                crate::jwm::features::SystemUiState::audio_picker(
                                    direction, &devices,
                                );
                            self.sync_system_ui(backend);
                            return;
                        }
                    }
                }
                ControlKind::Battery
                | ControlKind::Cpu
                | ControlKind::Memory
                | ControlKind::NetworkThroughput => {
                    // Read-only: the row is information, not a control.
                }
                ControlKind::PowerProfile => {
                    // Enter / left-click advances one notch (Right's delta);
                    // Left/Right keep their signed cycle. Pointer wheel
                    // synthesizes those keys from `wheel_slider_step`.
                    let delta = slider_delta.or(activate.then_some(SLIDER_STEP));
                    let profiles = self
                        .features
                        .control_snapshot
                        .as_ref()
                        .and_then(|snapshot| snapshot.power_profiles.clone());
                    // The switch runs on the controls worker: powerprofilesctl
                    // is a Python D-Bus client, and one run per keypress or
                    // wheel notch used to stall the event thread for hundreds
                    // of milliseconds (up to the helper timeout behind a
                    // wedged daemon). The next pick is cycled from the row's
                    // drawn profile, so a quick run of presses follows its own
                    // display and the worker folds it into one switch.
                    if let Some(delta) = delta
                        && let Some((available, active)) = profiles
                        && let Some(next) = crate::jwm::features::power::cycle_profile(
                            &available,
                            &active,
                            delta.signum() as isize,
                        )
                        && self
                            .queue_power_profile_request(available, next.clone())
                            .is_some()
                    {
                        self.refresh_open_control_center();
                        // Same labeled acknowledgement the other Hub toggles
                        // raise — volume/brightness already had a bar card;
                        // Night Light / radios joined in round 21. The
                        // worker's re-read corrects a live card whose profile
                        // did not take.
                        self.show_power_profile_osd(backend, next);
                    }
                }
                ControlKind::BarPosition | ControlKind::BarThickness | ControlKind::BarPadding => {
                    if let Some(delta) = slider_delta.or(activate.then_some(SLIDER_STEP)) {
                        self.adjust_bar_control(backend, control, delta.signum());
                    }
                }
                ControlKind::NightLight => {
                    if activate {
                        // Through the toggle so the Night Light OSD and the
                        // `night_light/toggle` broadcast happen here exactly
                        // as they do from a keybinding — DND and Caffeine
                        // already took this shape.
                        let _ = self.toggle_night_light(backend, &WMArgEnum::Int(0));
                        let enabled = self.night_light_active();
                        self.features
                            .system_ui
                            .update_control(ControlKind::NightLight, 0, enabled);
                    }
                }
                ControlKind::DoNotDisturb => {
                    if activate {
                        // Through the toggle so the `dnd/toggle` broadcast
                        // happens here exactly as it does from a keybinding;
                        // a bar subscribed to it would otherwise keep drawing
                        // the state this row just left.
                        let _ = self.toggle_dnd(backend, &WMArgEnum::Int(0));
                    }
                }
                ControlKind::Caffeine => {
                    if activate {
                        // Through the toggle so the wake-up and the broadcast
                        // happen here exactly as they do from a keybinding.
                        let _ = self.toggle_idle_inhibit(backend, &WMArgEnum::Int(0));
                        let enabled = self.idle_inhibited;
                        self.features
                            .system_ui
                            .update_control(ControlKind::Caffeine, 0, enabled);
                    }
                }
                ControlKind::Session => {
                    if activate {
                        // Swap the panel for the session menu; the grabs stay.
                        self.features.system_ui_return_to_hub = true;
                        self.features.system_ui =
                            crate::jwm::features::SystemUiState::session_menu();
                        self.sync_system_ui(backend);
                        return;
                    }
                }
                ControlKind::LockMonitor => {
                    if activate {
                        self.features.system_ui_return_to_hub = false;
                        // No hand-over here: this panel is drawn on the
                        // monitor going dark, so it would end up under the
                        // shade. `lock_monitor` takes it down itself, and
                        // every way it can refuse happens before that — a
                        // refusal leaves the panel exactly as it was.
                        if let Err(error) =
                            self.lock_monitor(backend, &crate::jwm::types::WMArgEnum::Int(-1))
                        {
                            log::warn!("control center: could not lock this monitor: {error}");
                        }
                        return;
                    }
                }
                ControlKind::UnlockMonitor => {
                    if activate {
                        // A prompt is terminal rather than a child page, like
                        // the lock row. Swapped in place so the keyboard and
                        // pointer grabs stay put; the shade it asks about may
                        // have been lifted since the row was built, in which
                        // case there is nothing to ask.
                        if let Some(monitor) = self.features.monitor_lock.latest() {
                            self.features.system_ui_return_to_hub = false;
                            self.features.system_ui =
                                crate::jwm::features::SystemUiState::monitor_lock(monitor);
                            self.sync_system_ui(backend);
                            return;
                        }
                    }
                }
                ControlKind::LockScreen => {
                    if activate {
                        // A lock is terminal rather than a child page.
                        self.features.system_ui_return_to_hub = false;
                        // Swap the panel for the lock overlay; the keyboard and
                        // pointer grabs stay in place for the lock screen.
                        self.remote_resize_grants.retain_live(|_| false);
                        self.features.system_ui = crate::jwm::features::SystemUiState::lock();
                        self.features
                            .system_ui
                            .set_lock_now_playing(self.features.media.get());
                        self.sync_system_ui(backend);
                        return;
                    }
                }
            }
        }
        self.sync_system_ui(backend);
    }

    /// While the switcher is up, Tab and the arrows walk the list (wrapping),
    /// Home/End jump to the ends, Page Up/Down step by one visible page
    /// without wrapping, 1–9 select a visible row, Return commits,
    /// typing a letter or / filters the list and Escape cancels. Delete and
    /// BackSpace edit a search, otherwise they close the highlighted window.
    /// Swallow all other keys while the gesture modifier is still down.
    fn handle_window_switcher_key(
        &mut self,
        backend: &mut dyn Backend,
        keysym: u32,
        mods: Mods,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // The keyboard owns the selection cue now: a stationary pointer's
        // hover must not keep a stale row pinned.
        backend.compositor_set_system_ui_hover(None);
        if self.edit_switcher_search(keysym, mods) {
            self.sync_system_ui(backend);
            return Ok(());
        }
        match keysym {
            keys::KEY_Escape => self.cancel_window_switcher(backend),
            keys::KEY_Return | keys::KEY_KP_Enter if mods.contains(Mods::SHIFT) => {
                self.commit_window_switcher_pair(backend)?
            }
            keys::KEY_Return | keys::KEY_KP_Enter => self.commit_window_switcher(backend)?,
            keys::KEY_Delete | keys::KEY_BackSpace => self.close_window_switcher_row(backend)?,
            keys::KEY_Home => {
                if self.features.system_ui.jump_selection(false) {
                    self.sync_system_ui(backend);
                }
            }
            keys::KEY_End => {
                if self.features.system_ui.jump_selection(true) {
                    self.sync_system_ui(backend);
                }
            }
            keys::KEY_Page_Up => {
                if self.features.system_ui.page_selection(-1) {
                    self.sync_system_ui(backend);
                }
            }
            keys::KEY_Page_Down => {
                if self.features.system_ui.page_selection(1) {
                    self.sync_system_ui(backend);
                }
            }
            keys::KEY_Tab | keys::KEY_ISO_Left_Tab => {
                let backwards = mods.contains(Mods::SHIFT) || keysym == keys::KEY_ISO_Left_Tab;
                self.features
                    .system_ui
                    .move_selection(if backwards { -1 } else { 1 });
                self.sync_system_ui(backend);
            }
            keys::KEY_Up | keys::KEY_Left => {
                self.features.system_ui.move_selection(-1);
                self.sync_system_ui(backend);
            }
            keys::KEY_Down | keys::KEY_Right => {
                self.features.system_ui.move_selection(1);
                self.sync_system_ui(backend);
            }
            _ => {
                // The binding that opened the panel, pressed again, steps the
                // list — for a custom key (Mod4+j, Mod1+grave, ...) just as
                // for the Tab default above. Custom bindings take precedence
                // over both same-application and numbered shortcuts.
                if let Some(arg) = switcher_binding_step(&self.key_bindings, keysym, mods) {
                    self.window_switcher(backend, &arg)?;
                } else {
                    let changed = match keysym {
                        keys::KEY_grave | keys::KEY_asciitilde => {
                            self.cycle_switcher_application(mods.contains(Mods::SHIFT))
                        }
                        _ => numbered_row_shortcut(keysym)
                            .is_some_and(|row| self.features.system_ui.select_switcher_row(row)),
                    };
                    if changed {
                        self.sync_system_ui(backend);
                    }
                }
            }
        }
        Ok(())
    }

    /// Delete or BackSpace with the switcher up: close the highlighted window
    /// without leaving the gesture. The close is the one `killclient` sends —
    /// the graceful WM_DELETE request, falling back to killing the client —
    /// then the row leaves the snapshot and the next-oldest window slides
    /// under the highlight, so a commit never lands on the window just
    /// closed. Closing the last row ends the gesture outright: the opener
    /// refuses an empty list, so the panel never sits open over one either.
    /// The grabs stay until then — the close is a request to the client, not
    /// a panel hand-over, and the gesture's modifier is still down.
    ///
    /// Middle-click on a row takes the same path after selecting that row,
    /// so the pointed window closes even when the keyboard highlight sits
    /// elsewhere (expose / browser-tab shape).
    pub(crate) fn close_window_switcher_row(
        &mut self,
        backend: &mut dyn Backend,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if self.switcher_grouped() {
            return Ok(());
        }
        let Some((window, key)) = self.features.system_ui.selected_switcher_target() else {
            return Ok(());
        };
        // Only the original instance can take the close; a stale row still leaves.
        if let Some(client_key) = self.switcher_action_target(window, key)
            && let Some(client) = self.state.clients.get(client_key)
        {
            backend.window_ops().close_window(client.win)?;
        }
        if let Some((_, true)) = self.features.system_ui.remove_selected_switcher_row() {
            self.cancel_window_switcher(backend);
        } else {
            self.sync_system_ui(backend);
        }
        Ok(())
    }

    /// An explicitly bound Ctrl+Tab still reaches ordinary key dispatch,
    /// including when it is the user's Exposé toggle.
    pub(crate) fn expose_application_shortcut(&self) -> bool {
        self.expose_shortcut_available(Mods::CONTROL, keys::KEY_Tab)
    }

    pub(crate) fn expose_compare_shortcut(&self) -> bool {
        self.expose_shortcut_available(Mods::empty(), keys::KEY_F2)
    }

    fn expose_shortcut_available(&self, mods: Mods, key: u32) -> bool {
        !self
            .key_bindings
            .iter()
            .any(|binding| binding.key_sym == key && (binding.mask & binding_modifiers()) == mods)
            && !self
                .chord_compiled
                .as_ref()
                .is_some_and(|chord| chord.leader == (mods, key))
    }

    /// Walk the published cells from either end, skipping stale targets.
    fn jump_expose_selection_edge(&mut self, backend: &mut dyn Backend, to_end: bool) {
        let windows = self
            .features
            .expose_client_keys
            .order
            .iter()
            .copied()
            .filter(|&window| self.live_expose_client(window).is_some());
        if let Some(window) = expose_plan::grid_edge(windows, to_end) {
            backend.compositor_expose_select(Some(window));
        }
    }

    /// Both compositors lay out the grid across the entire desktop. Keep
    /// stale slots in the stride until a close actually rebuilds the grid.
    fn page_expose_selection(&mut self, backend: &mut dyn Backend, direction: isize) {
        let selected = backend.compositor_expose_selected();
        if selected.is_none() && direction != 0 {
            self.jump_expose_selection_edge(backend, false);
            return;
        }
        // A resize does not relayout existing thumbnail rectangles.
        let grid = &self.features.expose_client_keys;
        if let Some(window) = expose_plan::grid_page(&grid.order, selected, grid.cols, direction)
            && self.live_expose_client(window).is_some()
        {
            backend.compositor_expose_select(Some(window));
        }
    }

    fn expose_close_candidates(&self) -> Vec<expose_plan::ExposeCandidate> {
        self.features
            .expose_client_keys
            .order
            .iter()
            .filter_map(|&window| self.live_expose_client(window))
            .map(|key| self.expose_candidate(key))
            .collect()
    }

    /// Delete or BackSpace with expose up: close the highlighted thumbnail's
    /// window without leaving the gesture — the highlighted cell, not the
    /// focused window (the two usually differ mid-gesture; the switcher
    /// resolves its row the same way). The close itself, the in-place grid
    /// rebuild and the close-to-empty exit live in [`Self::apply_expose_close`],
    /// shared with the middle-click path.
    fn close_expose_highlighted(
        &mut self,
        backend: &mut dyn Backend,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let highlighted = backend.compositor_expose_selected();
        let action = expose_plan::plan_close(self.expose_close_candidates(), highlighted);
        self.apply_expose_close(backend, action)
    }

    /// Middle-click with expose up: close the clicked cell's window —
    /// browser-tab semantics: the clicked cell, not the highlighted one
    /// (the two may differ). A middle click never commits the gesture, so a
    /// click on empty space is a plain no-op and expose stays up; so is a
    /// click whose cell lost its target. As with Delete, only live clients
    /// from the published grid can receive the request.
    fn close_expose_clicked(
        &mut self,
        backend: &mut dyn Backend,
        hit: Option<WindowId>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some(hit) = hit else {
            return Ok(());
        };
        let candidates = self.expose_close_candidates();
        // Resolve the clicked identity in survivor order, since stale cells
        // will be dropped when the grid is rebuilt.
        let Some(index) = expose_plan::grid_index(&candidates, hit) else {
            return Ok(());
        };
        let action = expose_plan::plan_close_at(candidates, index);
        self.apply_expose_close(backend, action)
    }

    /// Execute a planned expose close, keeping the gesture alive. The close
    /// is the one `killclient` sends — `window_ops().close_window`, the
    /// graceful WM_DELETE request with its forced fallback — then the grid
    /// rebuilds in place from the survivors: the entry after the closed one
    /// slides under the highlight, the tail clamps, and no survivor changes
    /// its order. Closing the last entry ends the gesture through the same
    /// exit sequence Escape uses, focusing nothing: the opener refuses an
    /// empty grid, so the overlay never sits open over one either — and with
    /// the gesture over, no later key, click or release can commit the window
    /// just closed (expose has no modifier-release commit to guard; the
    /// switcher needs one because its commit *is* the release). The grabs
    /// stay until then — the close is a request to the client, not an expose
    /// hand-over.
    fn apply_expose_close(
        &mut self,
        backend: &mut dyn Backend,
        action: expose_plan::ExposeCloseAction,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use expose_plan::ExposeCloseAction;
        let (window, remaining) = match action {
            ExposeCloseAction::Keep => return Ok(()),
            ExposeCloseAction::Close {
                window,
                survivors,
                select,
            } => (window, Some((survivors, select))),
            ExposeCloseAction::CloseLast { window } => (window, None),
        };
        let Some(key) = self.live_expose_client(window) else {
            return Ok(());
        };
        if !self.expose_search_accepts_action(backend, key) {
            return Ok(());
        }
        let client = &self.state.clients[key];
        backend.window_ops().close_window(client.win)?;
        self.retire_expose_search_window(window);
        if let Some((survivors, select)) = remaining {
            // Both compositors rebuild labels and clear hover when the grid
            // changes. Restore the highlight on the planned survivor so X11
            // also follows the cell that slid into the clicked slot.
            let select_id = survivors.get(select).map(|&(win, ..)| win);
            self.remember_expose_grid(backend, survivors.iter().map(|&(win, ..)| win));
            backend.compositor_set_expose_mode(true, survivors);
            backend.compositor_expose_select(select_id);
        } else {
            if self.expose_search_has_windows() {
                self.refresh_expose_search(backend);
                if self.expose_search_has_windows() {
                    return Ok(());
                }
            }
            return self.apply_expose_action(backend, expose_plan::plan_escape());
        }
        Ok(())
    }

    /// Editing claims letters, Space and digits before the Hub can interpret
    /// them as a route, mute or playback command. Keep arrows and Enter on the
    /// ordinary control paths, including their confirmation rules.
    fn edit_hub_search(&mut self, key: u32, mods: Mods, repeat: bool, text: Option<char>) -> bool {
        if !self.features.system_ui.searching_hub() {
            if starts_panel_search(key, mods, text) {
                self.features.system_ui.begin_hub_search();
                self.system_ui_query_replace = false;
                return true;
            }
            return false;
        }
        if key == keys::KEY_Escape {
            self.features.system_ui.cancel_hub_search();
            self.system_ui_query_replace = false;
        } else if key == keys::KEY_Return {
            return repeat
                || !mods.is_empty()
                || self.features.system_ui.selected_control().is_none()
                || self.system_ui_dirty;
        } else if mods == Mods::CONTROL
            && matches!(key, keys::KEY_BackSpace | keys::KEY_w | keys::KEY_u)
        {
            // The shared word and field editing branch handles these.
            return false;
        } else if key == keys::KEY_BackSpace {
            if self.system_ui_query_replace {
                self.clear_system_ui_query();
            } else if mods.is_empty() {
                self.features.system_ui.edit_hub_search(None);
            }
        } else if let Some(ch) = text {
            if !mods.intersects(Mods::CONTROL | Mods::ALT | Mods::SUPER) {
                self.type_system_ui_character(ch);
            }
        } else {
            return false;
        }
        true
    }

    /// Search owns printable characters (including c, d, Space and digits).
    /// Navigation and action buttons still use the normal list paths.
    fn edit_notification_search(
        &mut self,
        keysym: u32,
        mods: Mods,
        repeat: bool,
        text: Option<char>,
    ) -> bool {
        use crate::jwm::features::system_ui::NotificationEdit;

        let edit = if !self.features.system_ui.searching_notifications() {
            if !starts_panel_search(keysym, mods, text) {
                return false;
            }
            NotificationEdit::Search("")
        } else if keysym == keys::KEY_Escape {
            NotificationEdit::Cancel
        } else if mods == Mods::CONTROL
            && matches!(keysym, keys::KEY_BackSpace | keys::KEY_w | keys::KEY_u)
        {
            if self.system_ui_query_replace || keysym == keys::KEY_u {
                NotificationEdit::Clear
            } else {
                NotificationEdit::DeleteWord
            }
        } else if keysym == keys::KEY_BackSpace {
            if !mods.is_empty() {
                return true;
            }
            if self.system_ui_query_replace {
                NotificationEdit::Clear
            } else {
                NotificationEdit::Backspace
            }
        } else if matches!(keysym, keys::KEY_Return | keys::KEY_Delete) {
            return repeat || !mods.is_empty();
        } else if let Some(ch) = text {
            if mods.intersects(Mods::CONTROL | Mods::ALT | Mods::SUPER) {
                return true;
            }
            self.type_system_ui_character(ch);
            return true;
        } else {
            return false;
        };
        if matches!(edit, NotificationEdit::Clear) {
            self.clear_system_ui_query();
            return true;
        }
        self.system_ui_query_replace = false;
        self.features
            .system_ui
            .edit_notification_query(&self.features.notifications, edit);
        true
    }

    /// Both pointer release and keyboard commands use the identity that
    /// was presented. Never hand a delayed action to a replacement.
    pub(crate) fn activate_notice_button(
        &mut self,
        backend: &mut dyn Backend,
        button: crate::backend::api::NoticeButton,
    ) {
        use crate::backend::api::NoticeButton::*;
        use crate::jwm::features::{notifications::CloseReason, system_ui::NotificationEdit};
        if !self.features.system_ui.is_notification_center() || self.system_ui_dirty {
            return;
        }
        let current = self
            .features
            .system_ui
            .selected_notification_cursor()
            .map(|(id, _)| id);
        let pending = self.features.system_ui.notice_clear_pending();
        if pending.is_some() && !matches!(button, Cancel(_) | Confirm(_)) {
            return;
        }
        match button {
            QuietFor(minutes) if !self.features.system_ui.searching_notifications() => {
                self.start_notification_quiet(backend, minutes);
            }
            EndQuiet(until) if !self.features.system_ui.searching_notifications() => {
                self.end_notification_quiet(backend, until);
            }
            OnlySender(id) if current == Some(id) => {
                if std::mem::take(&mut self.system_ui_query_replace) {
                    self.features.system_ui.select_search_query();
                }
                self.features
                    .system_ui
                    .enter_notice_scope(&self.features.notifications, id);
            }
            LeaveSender if self.features.system_ui.notice_scope_app().is_some() => {
                self.features.system_ui.edit_notification_query(
                    &self.features.notifications,
                    NotificationEdit::Cancel,
                );
                self.system_ui_query_replace = false;
            }
            Search | Urgent | Actionable
                if self.features.system_ui.notice_scope_app().is_none() =>
            {
                let edit = match button {
                    Urgent => NotificationEdit::Search("is:critical "),
                    Actionable => NotificationEdit::Search("has:actions "),
                    _ if self.features.system_ui.searching_notifications() => {
                        NotificationEdit::Cancel
                    }
                    _ => NotificationEdit::Search(""),
                };
                self.features
                    .system_ui
                    .edit_notification_query(&self.features.notifications, edit);
                self.system_ui_query_replace = false;
            }
            Group => self
                .features
                .system_ui
                .toggle_notice_groups(&self.features.notifications, None),
            Read(id) => self.features.system_ui.read_notice(id),
            Expand(id) if current == Some(id) => self
                .features
                .system_ui
                .toggle_notice_groups(&self.features.notifications, Some(id)),
            Clear(id) if current == Some(id) => self
                .features
                .system_ui
                .request_notice_clear(&self.features.notifications, id),
            Dismiss(id) if current == Some(id) => {
                self.close_notification(id, CloseReason::Dismissed);
            }
            Confirm(id) if pending == Some(id) && current == Some(id) => {
                self.features.system_ui.cancel_notice_clear();
                self.dismiss_notification_group(id);
            }
            Cancel(id) if pending == Some(id) => {
                self.features.system_ui.cancel_notice_clear();
            }
            Action(id, index) if current == Some(id) => {
                if let Some((chosen, key)) = self.features.system_ui.notification_action_at(index)
                    && chosen == id
                {
                    self.dispatch_notification_action(backend, id, &key);
                }
            }
            _ => return,
        }
        self.sync_system_ui(backend);
    }

    fn handle_notification_center_key(&mut self, backend: &mut dyn Backend, keysym: u32) {
        use crate::jwm::features::notifications::CloseReason;

        use crate::jwm::features::notifications::MAX_ACTIONS;

        // Up/Down move between rows, Left/Right within one — the same rule the
        // control center and the calendar already follow.
        if keysym == keys::KEY_Up {
            self.features.system_ui.move_selection(-1);
        } else if keysym == keys::KEY_Down || keysym == keys::KEY_Tab {
            self.features.system_ui.move_selection(1);
        } else if keysym == keys::KEY_Left {
            self.features.system_ui.move_notification_action(-1);
        } else if keysym == keys::KEY_Right {
            self.features.system_ui.move_notification_action(1);
        } else if keysym == keys::KEY_c {
            self.clear_notifications();
        } else if (keys::KEY_1..keys::KEY_1 + MAX_ACTIONS as u32).contains(&keysym) {
            // The chips carry their numbers, so the mapping is on screen. A
            // digit past what the row offers names nothing and does nothing.
            let index = (keysym - keys::KEY_1) as usize;
            if let Some((id, action)) = self.features.system_ui.notification_action_at(index) {
                self.dispatch_notification_action(backend, id, &action);
            }
        } else if let Some((id, action)) = self.features.system_ui.selected_notification() {
            if keysym == keys::KEY_Return || keysym == keys::KEY_space {
                match action {
                    // Without an action there is nothing to hand back to the
                    // sender, so Return just dismisses like `d`.
                    Some(action) => {
                        self.dispatch_notification_action(backend, id, &action);
                    }
                    None => {
                        self.close_notification(id, CloseReason::Dismissed);
                    }
                }
            } else if keysym == keys::KEY_d
                || keysym == keys::KEY_Delete
                || keysym == keys::KEY_BackSpace
            {
                self.close_notification(id, CloseReason::Dismissed);
            }
        }
        self.sync_system_ui(backend);
    }

    /// Key handling while the session menu is open: Up/Down move, Return
    /// arms a destructive row and then runs it.
    pub(crate) fn handle_session_menu_key(&mut self, backend: &mut dyn Backend, keysym: u32) {
        if keysym == keys::KEY_Up {
            self.features.system_ui.move_selection(-1);
        } else if keysym == keys::KEY_Down || keysym == keys::KEY_Tab {
            self.features.system_ui.move_selection(1);
        } else if keysym == keys::KEY_Return || keysym == keys::KEY_space {
            if let Some(action) = self.features.system_ui.activate_session_entry() {
                if let Err(error) = self.run_session_action(backend, action) {
                    error!("Session action {} failed: {error}", action.as_str());
                    // Leave the menu open so the failure is visible rather
                    // than dropping the user back to a bare desktop.
                    self.sync_system_ui(backend);
                }
                return;
            }
        }
        self.sync_system_ui(backend);
    }

    /// Key handling while the Wi-Fi picker is open: Up/Down select, Return
    /// joins (prompting for a passphrase first when one is needed), `r`
    /// rescans, `d` forgets the highlighted network's saved profile (arming
    /// on the first press, deleting on the second), and typing feeds the
    /// prompt.
    fn handle_wifi_picker_key(&mut self, backend: &mut dyn Backend, keysym: u32, mods: Mods) {
        let prompting = self.features.system_ui.is_prompting_wifi_passphrase();

        if matches!(keysym, keys::KEY_Return | keys::KEY_KP_Enter) {
            self.join_selected_wifi(backend);
            return;
        }
        if keysym == keys::KEY_BackSpace || keysym == keys::KEY_Delete {
            self.features.system_ui.backspace();
        } else if !prompting && (keysym == keys::KEY_Up) {
            self.features.system_ui.move_selection(-1);
        } else if !prompting && (keysym == keys::KEY_Down || keysym == keys::KEY_Tab) {
            self.features.system_ui.move_selection(1);
        } else if !prompting && keysym == keys::KEY_r {
            self.request_wifi_rescan_with(crate::jwm::features::connectivity::start_scan);
        } else if !prompting && keysym == keys::KEY_d {
            self.forget_selected_wifi();
        } else if prompting && keysym == keys::KEY_u && (mods - Mods::CAPS) == Mods::CONTROL {
            self.features.system_ui.clear_wifi_passphrase();
        } else if prompting
            && !mods.intersects(Mods::CONTROL | Mods::ALT | Mods::SUPER)
            && let Some(ch) = Self::system_ui_char(keysym, mods)
        {
            self.features.system_ui.push_char(ch);
        }
        self.sync_system_ui(backend);
    }

    /// Rescans keep the current worker until its result is adopted. Dropping
    /// a handle does not cancel nmcli, so repeated R must not detach workers.
    /// The factory also lets tests prove admission without scanning the host.
    fn request_wifi_rescan_with(
        &mut self,
        start: impl FnOnce() -> Option<
            crate::jwm::features::connectivity::BackgroundJob<
                Vec<crate::jwm::features::connectivity::WifiNetwork>,
            >,
        >,
    ) {
        use crate::jwm::features::connectivity::job_in_flight;
        if job_in_flight(self.features.wifi_scan.as_ref()) {
            self.features.system_ui.set_wifi_message("Scanning\u{2026}");
            return;
        }
        match start() {
            Some(scan) => {
                self.features.wifi_scan = Some(self.track_background_job(scan));
                self.features.system_ui.set_wifi_message("Scanning\u{2026}");
            }
            None => self
                .features
                .system_ui
                .set_wifi_message("nmcli is not available"),
        }
    }

    /// `d` / middle-click in the Wi-Fi picker: arm the highlighted row on the
    /// first press, delete its saved profile on the second. The delete — and
    /// the lookup that decides whether a profile even backs the row — runs on
    /// a worker; the frame tick's connectivity poll adopts the outcome, so
    /// the status line and the control-center row land on the truth.
    pub(crate) fn forget_selected_wifi(&mut self) {
        use crate::jwm::features::connectivity;
        use crate::jwm::features::system_ui::ForgetPlan;

        // Coalesce the way leaning on `r` does: while a delete — or a join —
        // is still being applied, another press is a no-op rather than a
        // second racing nmcli write.
        if connectivity::job_in_flight(self.features.wifi_forget.as_ref())
            || connectivity::job_in_flight(self.features.wifi_connect.as_ref())
        {
            return;
        }
        match self.features.system_ui.plan_wifi_forget() {
            // Wi-Fi rows arm unconditionally; `Unavailable` is the Bluetooth
            // gate's answer and cannot come back from `plan_wifi_forget`.
            ForgetPlan::Armed | ForgetPlan::Unavailable => {}
            ForgetPlan::Execute(ssid) => {
                // The SSID is the access point's chosen bytes; the status
                // line gets the display form, the worker gets the join key.
                self.features.system_ui.set_wifi_message(format!(
                    "Forgetting {}\u{2026}",
                    connectivity::display_ssid(&ssid)
                ));
                let job = connectivity::start_forget_profile(&ssid);
                self.features.wifi_forget = Some(self.track_background_job(job));
            }
        }
    }

    /// Key handling while the Bluetooth picker is open: Up/Down select,
    /// Return connects/disconnects (or starts pairing on a device never
    /// bonded), `s` runs a bounded discovery scan, `r` re-reads the list,
    /// `a` arms a bounded window in which an incoming request may be
    /// accepted, and `d` removes a bonded device (arming on the first press,
    /// removing on the second). While a pairing prompt is up, the prompt
    /// owns the keys.
    fn handle_bluetooth_picker_key(&mut self, backend: &mut dyn Backend, keysym: u32, mods: Mods) {
        use crate::jwm::features::system_ui::PromptKind;

        let prompt = self.features.system_ui.pairing_prompt();
        if matches!(prompt, Some(PromptKind::Pin { .. })) {
            if keysym == keys::KEY_Return {
                self.submit_bluetooth_pin(backend);
                return;
            }
            if keysym == keys::KEY_BackSpace || keysym == keys::KEY_Delete {
                self.features.system_ui.backspace();
            } else if let Some(ch) = Self::system_ui_char(keysym, mods) {
                self.features.system_ui.push_char(ch);
            }
            self.sync_system_ui(backend);
            return;
        }
        // The numeric comparison and an inbound authorization are the same
        // gesture — y/Enter accepts, n rejects, Esc cancels through the
        // global prompt path — so they share one branch.
        if prompt.is_some_and(PromptKind::is_yes_no) {
            if keysym == keys::KEY_y || keysym == keys::KEY_Return {
                self.answer_bluetooth_confirm(backend, true);
            } else if keysym == keys::KEY_n {
                self.answer_bluetooth_confirm(backend, false);
            }
            return;
        }
        if matches!(prompt, Some(PromptKind::Display { .. })) {
            // Nothing to type here: Esc (handled with the global prompt
            // cancels above) is the way out.
            return;
        }

        if keysym == keys::KEY_Return || keysym == keys::KEY_space {
            self.activate_selected_bluetooth(backend);
            return;
        }
        if keysym == keys::KEY_Up {
            self.features.system_ui.move_selection(-1);
        } else if keysym == keys::KEY_Down || keysym == keys::KEY_Tab {
            self.features.system_ui.move_selection(1);
        } else if keysym == keys::KEY_s {
            // Coalesce, the way `ensure_connectivity_refresh` does: leaning
            // on `s` used to detach a trail of still-running scans, and a
            // real `Adapter1.StartDiscovery` session is refcounted per
            // connection, so overlapping ones are worse than wasteful.
            if self.features.bluetooth_scan.is_some() {
                self.features
                    .system_ui
                    .set_bluetooth_message("Scanning\u{2026}");
                self.sync_system_ui(backend);
                return;
            }
            match crate::jwm::features::connectivity::start_discovery_scan() {
                Some(scan) => {
                    self.features.bluetooth_scan = Some(self.track_background_job(scan));
                    self.features
                        .system_ui
                        .set_bluetooth_message("Scanning\u{2026}");
                }
                None => self
                    .features
                    .system_ui
                    .set_bluetooth_message("bluetoothctl is not available"),
            }
        } else if keysym == keys::KEY_a {
            self.arm_bluetooth_inbound_authorization(backend);
            return;
        } else if keysym == keys::KEY_r {
            if self.features.bluetooth_scan.is_some() {
                self.sync_system_ui(backend);
                return;
            }
            match crate::jwm::features::connectivity::start_device_scan() {
                Some(scan) => {
                    self.features.bluetooth_scan = Some(self.track_background_job(scan));
                    self.features
                        .system_ui
                        .set_bluetooth_message("Reading devices\u{2026}");
                }
                None => self
                    .features
                    .system_ui
                    .set_bluetooth_message("bluetoothctl is not available"),
            }
        } else if keysym == keys::KEY_d {
            self.forget_selected_bluetooth();
        }
        self.sync_system_ui(backend);
    }

    /// `d` / middle-click in the Bluetooth picker: arm the highlighted device
    /// on the first press, remove its bond on the second. The removal rides
    /// the same worker slot and completion as connect/disconnect — the
    /// device-list re-read that completion kicks off is what makes the row
    /// disappear — so a press while one of them runs coalesces to a no-op.
    /// Forgetting the connected device drops the connection with the bond;
    /// the re-read shows both gone.
    pub(crate) fn forget_selected_bluetooth(&mut self) {
        use crate::jwm::features::connectivity;
        use crate::jwm::features::system_ui::ForgetPlan;

        if connectivity::job_in_flight(self.features.bluetooth_action.as_ref()) {
            return;
        }
        match self.features.system_ui.plan_bluetooth_forget() {
            ForgetPlan::Armed => {}
            ForgetPlan::Unavailable => {
                self.features
                    .system_ui
                    .set_bluetooth_message("Not paired \u{2014} nothing to forget");
            }
            ForgetPlan::Execute(address) => {
                let name = self
                    .features
                    .system_ui
                    .selected_bluetooth()
                    .map(|(_, name, _)| name)
                    .unwrap_or_else(|| address.clone());
                self.features
                    .system_ui
                    .set_bluetooth_message(format!("Forgetting {name}\u{2026}"));
                let job = connectivity::start_device_action(&address, "remove");
                self.features.bluetooth_action = Some(self.track_background_job(job));
            }
        }
    }

    /// Activate the launcher's current result. Returns `true` when the panel
    /// was consumed (copied, focused, or launched).
    pub(crate) fn activate_launcher_selection(
        &mut self,
        backend: &mut dyn Backend,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        if let Some(result) = self
            .features
            .system_ui
            .computed_result()
            .map(str::to_string)
        {
            if backend.set_clipboard_text(&result) {
                self.record_clipboard(&result);
                log::info!("Launcher: copied calculation result");
            } else {
                log::warn!("Launcher: this backend cannot set the clipboard");
            }
            self.close_system_ui(backend);
            return Ok(true);
        }
        if let Some(action) = self.features.system_ui.selected_split_layout() {
            use crate::jwm::features::launcher::SplitLayoutAction;
            self.close_system_ui(backend);
            let arg = &WMArgEnum::Int(0);
            // A rejected placement already has actionable toast feedback.
            // Consume the launcher confirmation even when no windows moved.
            let _ = match action {
                SplitLayoutAction::Restore => self.snap_pair_load(backend, arg),
                SplitLayoutAction::Save => self.snap_pair_save(backend, arg),
                SplitLayoutAction::Forget => self.snap_pair_forget(backend, arg),
            };
            return Ok(true);
        }
        if let Some(scene) = self.features.system_ui.selected_scene().cloned() {
            if let Err(reason) = self.open_workscene_preview(backend, scene) {
                backend.compositor_push_toast(crate::backend::api::ToastNotification {
                    title: "Scene unavailable".into(),
                    body: reason,
                    app: "JWM".into(),
                    ..Default::default()
                });
            }
            return Ok(true);
        }
        if let Some(session) = self.features.system_ui.selected_agent_session().cloned() {
            match self.activate_agent_session(backend, &session.session_id, session.revision) {
                Ok(_) => self.close_system_ui(backend),
                Err(reason) => {
                    log::warn!("Launcher: session unavailable: {reason}");
                    backend.compositor_push_toast(crate::backend::api::ToastNotification {
                        title: "Agent session unavailable".into(),
                        body: reason,
                        app: "JWM".into(),
                        ..Default::default()
                    });
                }
            }
            return Ok(true);
        }
        if let Some(kind) = self.features.system_ui.selected_launcher_control() {
            self.open_launcher_control(backend, kind);
            return Ok(true);
        }
        if let Some(route) = self.features.system_ui.selected_setting() {
            self.open_shell_hub_route(backend, route, true)?;
            return Ok(true);
        }
        if let Some(entry) = self.features.system_ui.selected_window_entry() {
            let window = WindowId::from_raw(entry.id);
            // The minimized picker additionally rejects a client restored while
            // the picker was open. Neither picker may activate a replacement.
            let valid = if let Some(target) = self.features.system_ui.restore_preview_target() {
                target.is_some_and(|key| {
                    self.state
                        .clients
                        .get(key)
                        .is_some_and(|client| client.win == window && client.state.is_hidden)
                })
            } else if let Some(key) = entry.client_key {
                let current = self.wintoclient(window) == Some(key)
                    && self.refresh_launcher_window_location(key);
                // A flag, title or tag can change after painting the result.
                // Re-ranking must not transfer this gesture to another row.
                if current && self.features.system_ui.selected_window() != Some(window.raw()) {
                    self.sync_system_ui(backend);
                    return Ok(true);
                }
                current
            } else {
                false
            };
            self.close_system_ui(backend);
            if !valid {
                return Ok(true);
            }
            if let Err(error) = self.reveal_and_focus(backend, window) {
                log::warn!("Launcher: could not focus window: {error}");
            }
            // reveal_and_focus may restore + retarget selected_id; occupancy needs bar.
            if let Some(mk) = self.state.sel_mon {
                self.broadcast_monitor_bar_ipc(backend, mk);
            }
            return Ok(true);
        }
        if self.features.system_ui.invalidate_missing_launcher_path() {
            self.sync_system_ui(backend);
            return Ok(true);
        }
        if let Some(command) = self
            .features
            .system_ui
            .launcher_command()
            .map(<[String]>::to_vec)
        {
            let id = command[0].clone();
            self.features.system_ui.note_launch(&id);
            log::info!("Launcher: running {id}");
            self.close_system_ui(backend);
            self.spawn(backend, &WMArgEnum::StringVec(command))?;
            return Ok(true);
        }
        if let Some(choice) = self.features.system_ui.selected_launch() {
            self.features.system_ui.note_launch(&choice.id);
            let command = crate::jwm::features::launcher::launch_command(
                &crate::config::Config::get_terminal_exec_prefix(),
                &choice.command,
                choice.terminal,
            );
            self.close_system_ui(backend);
            self.spawn(backend, &WMArgEnum::StringVec(command))?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Pointer counterpart of Return: select the visible row under the mouse,
    /// then run the same action path used by the keyboard. The one exception
    /// is the action strip under the selected notification: a press there
    /// fires the chip under the pointer directly — never the row's Return
    /// replay, which would invoke whatever the cursor happens to sit on —
    /// and a press on the gutter or between chips fires nothing.
    pub(crate) fn activate_system_ui_pointer_row(
        &mut self,
        backend: &mut dyn Backend,
        row: usize,
        text_x: f32,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if self.features.system_ui.notification_strip_visible_row() == Some(row) {
            if let Some((id, action, _)) = self.notification_strip_chip_at(row, text_x) {
                self.dispatch_notification_action(backend, id, &action);
                self.sync_system_ui(backend);
            }
            return Ok(());
        }
        // The calendar card's rows have no selection to activate; a click
        // maps onto the grid instead — the pointer counterpart of the
        // ←/→/↑/↓/t keys. Edge month cells and weekday-header year halves
        // flip the view; today's cell returns to it; anything else stays
        // the no-op a click on the card always was.
        if let Some(view) = self.features.system_ui.calendar_view() {
            use crate::jwm::features::calendar::CalendarClick;
            let config = CONFIG.load();
            let description = config.system_ui_font();
            let pixel_size = crate::backend::compositor_font::ui_font_pixel_size(description);
            // One glyph's advance: the texture margins cancel between the
            // two probes, on the real font and the bitmap fallback alike.
            let measure = |text: &str| {
                crate::backend::compositor_font::measure_ui_text_width(
                    text,
                    description,
                    pixel_size,
                )
            };
            let char_width = measure("0000000000000000000000000000")
                .saturating_sub(measure("000000000000000000000000000"))
                as f32;
            let (months, years, today) = match crate::jwm::features::calendar::click_action(
                row, text_x, char_width, &view,
            ) {
                CalendarClick::PrevMonth => (-1, 0, false),
                CalendarClick::NextMonth => (1, 0, false),
                CalendarClick::PrevYear => (0, -1, false),
                CalendarClick::NextYear => (0, 1, false),
                CalendarClick::Today => (0, 0, true),
                CalendarClick::None => return Ok(()),
            };
            self.features.system_ui.shift_calendar(months, years, today);
            self.sync_system_ui(backend);
            return Ok(());
        }
        let Some(changed) = self.features.system_ui.select_visible_row(row) else {
            return Ok(());
        };
        if changed {
            self.sync_system_ui(backend);
        }

        if let Some(control) = self.features.system_ui.selected_control() {
            // Media row: each transport glyph is the pointer twin of its key
            // (← / Return / → / `p` / `o`); the title and status icon keep the
            // Return → PlayPause path a whole-row click always took.
            if control == crate::jwm::features::system_ui::ControlKind::Media
                && let Some(state) = self.features.media.get().cloned()
            {
                use crate::jwm::features::media::MediaRowClick;
                let config = CONFIG.load();
                let description = config.system_ui_font();
                let pixel_size = crate::backend::compositor_font::ui_font_pixel_size(description);
                let measure = |text: &str| {
                    crate::backend::compositor_font::measure_ui_text_width(
                        text,
                        description,
                        pixel_size,
                    ) as f32
                };
                let action = self
                    .features
                    .system_ui
                    .hub_media_click(text_x, &state)
                    .unwrap_or_else(|| {
                        crate::jwm::features::media::click_action(text_x, measure, &state)
                    });
                match action {
                    MediaRowClick::Cycle => {
                        let _ = self.cycle_media_player();
                        return Ok(());
                    }
                    MediaRowClick::OpenPicker => {
                        // Same path as KEY_o: open Players and return to Hub.
                        self.features.system_ui_return_to_hub = true;
                        self.features.system_ui =
                            crate::jwm::features::SystemUiState::media_players_picker(&state);
                        self.sync_system_ui(backend);
                        return Ok(());
                    }
                    MediaRowClick::Previous => {
                        let _ =
                            self.send_media_command(crate::jwm::features::MediaCommand::Previous);
                        return Ok(());
                    }
                    MediaRowClick::Next => {
                        let _ = self.send_media_command(crate::jwm::features::MediaCommand::Next);
                        return Ok(());
                    }
                    MediaRowClick::Seek(position_us) => {
                        let _ = self.send_media_command(crate::jwm::features::MediaCommand::Seek(
                            position_us,
                        ));
                        return Ok(());
                    }
                    MediaRowClick::PlayPause => {}
                }
            }
            // Input row: the microphone glyph toggles mute (same path as
            // `m` / XF86AudioMicMute); the label and device name keep opening
            // the input picker via Return.
            if control == crate::jwm::features::system_ui::ControlKind::AudioInput {
                use crate::jwm::features::system_ui::AudioInputClick;
                let mic_muted = self
                    .features
                    .control_snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.mic_muted);
                let config = CONFIG.load();
                let description = config.system_ui_font();
                let pixel_size = crate::backend::compositor_font::ui_font_pixel_size(description);
                let measure = |text: &str| {
                    crate::backend::compositor_font::measure_ui_text_width(
                        text,
                        description,
                        pixel_size,
                    ) as f32
                };
                let icon = crate::jwm::features::system_ui::control_center_mic_icon(
                    mic_muted,
                    description,
                );
                let mute = if self.features.system_ui.hub_grid().is_some() {
                    (0. ..=20.).contains(&text_x)
                } else {
                    crate::jwm::features::system_ui::audio_input_click_action(text_x, measure, icon)
                        == AudioInputClick::ToggleMute
                };
                if mute {
                    if let Err(error) = self.toggle_mic_mute(backend, &WMArgEnum::Int(0)) {
                        log::debug!("control center mic mute: {error}");
                    }
                    return Ok(());
                }
            }
            self.handle_control_center_key(backend, control, keys::KEY_Return, Mods::empty());
        } else if self.features.system_ui.is_notification_center() {
            self.handle_notification_center_key(backend, keys::KEY_Return);
        } else if self.features.system_ui.is_session_menu() {
            self.handle_session_menu_key(backend, keys::KEY_Return);
        } else if self.features.system_ui.is_wifi_picker() {
            self.handle_wifi_picker_key(backend, keys::KEY_Return, Mods::empty());
        } else if self.features.system_ui.is_bluetooth_picker() {
            self.handle_bluetooth_picker_key(backend, keys::KEY_Return, Mods::empty());
        } else if self.features.system_ui.audio_picker_direction().is_some() {
            self.use_selected_audio_device(backend);
        } else if self.features.system_ui.is_live_activities() {
            self.activate_activity(backend, 0);
        } else if self.features.system_ui.is_media_players_picker() {
            self.apply_selected_media_player(backend);
        } else if self.features.system_ui.is_clipboard_picker() {
            self.copy_selected_clipboard(backend);
        } else if self.features.system_ui.is_wallpaper_picker() {
            self.apply_selected_wallpaper(backend);
        } else if self.features.system_ui.is_workscene_preview() {
            self.perform_workscene_selection(backend);
        } else if self.features.system_ui.is_theme_picker() {
            self.apply_selected_theme(backend);
        } else if self.features.system_ui.media_library_kind().is_some() {
            self.play_selected_media(backend, false, false);
        } else {
            let _ = self.activate_launcher_selection(backend)?;
        }
        Ok(())
    }

    /// The chip under a pointer at `text_x` on the selected notification's
    /// action strip: the notification's identifier, the action's key and the
    /// chip's index, measured with the panel's configured font — the numbers
    /// the rasterizer drew. `None` when `row` is not the strip's row, or the
    /// pointer rests on the gutter or a gap between chips.
    fn notification_strip_chip_at(&self, row: usize, text_x: f32) -> Option<(u32, String, usize)> {
        let config = CONFIG.load();
        let description = config.system_ui_font();
        let pixel_size = crate::backend::compositor_font::ui_font_pixel_size(description);
        self.features
            .system_ui
            .notification_strip_chip_at_visible_row(row, text_x, description, pixel_size)
    }

    pub(crate) fn hover_system_ui_pointer_row(
        &mut self,
        backend: &mut dyn Backend,
        hit: Option<(usize, f32)>,
    ) {
        // Keep ordinary row motion allocation- and I/O-free. Direct command validation can
        // stat an explicit path, so that exceptional synthetic row is checked
        // only on click; ordinary and calculator rows resolve from memory.
        //
        // Over the selected notification's action strip the row's action
        // cursor follows the chip under the pointer, so a Return or a digit
        // right after acts on what the pointer is over — the within-row
        // counterpart of the switcher's pill following the pointer row. The
        // restore picker also selects on hover to update its retained image.
        // A cursor that really moved repaints, and only the strip's row ever
        // measures text: ordinary rows keep hover free of both.
        if let Some((row, text_x)) = hit
            && self.features.system_ui.notification_strip_visible_row() == Some(row)
            && let Some((_, _, chip)) = self.notification_strip_chip_at(row, text_x)
            && self.features.system_ui.hover_notification_action(chip)
        {
            self.sync_system_ui(backend);
        }
        let row = hit
            .map(|(row, _)| row)
            .filter(|row| self.features.system_ui.visible_row_target(*row).is_some());
        if self.features.system_ui.is_restore_preview()
            && let Some(row) = row
        {
            let previous = self.features.system_ui.selected_window();
            let _ = self.features.system_ui.select_visible_row(row);
            if self.features.system_ui.selected_window() != previous {
                self.sync_system_ui(backend);
            }
        }
        backend.compositor_set_system_ui_hover(row);
    }

    pub(crate) fn scroll_system_ui_from_pointer(
        &mut self,
        backend: &mut dyn Backend,
        direction: isize,
        hit_row: Option<usize>,
        shift: bool,
    ) {
        backend.compositor_set_system_ui_hover(None);
        self.reset_system_ui_buttons(backend);
        // A prompt owns the list until it is answered. Pointer scrolling
        // must preserve its subject just as keyboard navigation does.
        if self.features.system_ui.is_prompting() {
            return;
        }
        // Scroll-on-slider: a wheel click over a Volume/Brightness row
        // adjusts the value under the pointer instead of browsing the list;
        // over Power Profile it cycles like Left/Right (with OSD). The
        // selection pill follows, so a subsequent keypress acts on the row
        // the pointer is on.
        if let Some(row) = hit_row
            && let Some((kind, delta)) = self.features.system_ui.wheel_slider_step(row, direction)
        {
            use crate::jwm::features::ControlKind;
            let _ = self.features.system_ui.select_visible_row(row);
            if matches!(
                kind,
                ControlKind::PowerProfile
                    | ControlKind::BarPosition
                    | ControlKind::BarThickness
                    | ControlKind::BarPadding
            ) {
                // Same arm as keyboard Left/Right — keeps the OSD and
                // cache write in one place.
                let keysym = if delta > 0 {
                    keys::KEY_Right
                } else {
                    keys::KEY_Left
                };
                self.handle_control_center_key(backend, kind, keysym, Mods::empty());
            } else {
                self.adjust_control_slider(kind, delta);
            }
            self.sync_system_ui(backend);
            return;
        }
        if self.features.system_ui.is_calendar() {
            // Plain wheel steps months (Left/Right twin); Shift+wheel steps
            // years (Up/Down / Page twin).
            let step = direction.signum() as i32;
            if self.features.system_ui.calendar_overview().is_some() {
                self.activate_calendar(backend, crate::backend::api::CalendarAction::Year(step));
                return;
            }
            if shift {
                self.features.system_ui.shift_calendar(0, step, false);
            } else {
                self.features.system_ui.shift_calendar(step, 0, false);
            }
        } else if self.features.system_ui.is_keybindings() {
            // Info offset pages like PgUp/PgDn; a one-row wheel crawl is too
            // slow for a long binding list.
            let _ = self.features.system_ui.page_selection(direction.signum());
        } else {
            self.features.system_ui.move_selection(direction.signum());
        }
        self.sync_system_ui(backend);
    }

    /// The slider side effect shared by Left/Right and scroll-on-slider:
    /// draw the estimate into the row at once and queue the real change on
    /// the controls worker; its read-back corrects the row if the estimate
    /// drifted.
    fn adjust_control_slider(&mut self, kind: crate::jwm::features::ControlKind, delta: i32) {
        use crate::jwm::features::{ControlKind, system_controls};
        match kind {
            ControlKind::Volume => {
                if let Some((_, Some(state))) =
                    self.queue_volume_request(system_controls::ControlRequest::VolumeAdjust(delta))
                {
                    self.features.system_ui.update_control(
                        ControlKind::Volume,
                        state.percent,
                        state.muted,
                    );
                }
            }
            ControlKind::Brightness => {
                if let Some((_, Some(percent))) = self.queue_brightness_request(
                    system_controls::ControlRequest::BrightnessAdjust(delta),
                ) {
                    self.features
                        .system_ui
                        .update_control(ControlKind::Brightness, percent, false);
                }
            }
            _ => {}
        }
    }

    /// The absolute-set counterpart of [`Self::adjust_control_slider`], for
    /// click-to-position and slider drags. A level set on a muted sink
    /// unmutes it — pointing at a level is an explicit ask for that much
    /// sound, and both wpctl and pactl keep the mute flag on a plain
    /// set-volume — so the estimate is unmuted and the worker runs the
    /// unmute chain before its read-back.
    fn set_control_slider_from_pointer(
        &mut self,
        kind: crate::jwm::features::ControlKind,
        percent: u8,
    ) {
        use crate::jwm::features::{ControlKind, system_controls};
        match kind {
            ControlKind::Volume => {
                if let Some((_, Some(state))) =
                    self.queue_volume_request(system_controls::ControlRequest::VolumeSet(percent))
                {
                    self.features.system_ui.update_control(
                        ControlKind::Volume,
                        state.percent,
                        state.muted,
                    );
                }
            }
            ControlKind::Brightness => {
                if let Some((_, Some(percent))) = self.queue_brightness_request(
                    system_controls::ControlRequest::BrightnessSet(percent),
                ) {
                    self.features
                        .system_ui
                        .update_control(ControlKind::Brightness, percent, false);
                }
            }
            _ => {}
        }
    }

    /// A left press on a control-center row. When the press lands on the
    /// row's slider bar it positions the slider (click-to-position) and arms
    /// a drag; it returns `false` for everything else — non-slider rows and
    /// the icon/label/value parts of a slider row — so the caller runs the
    /// row's ordinary click, Volume's mute toggle included.
    pub(crate) fn press_control_center_slider(
        &mut self,
        backend: &mut dyn Backend,
        row: usize,
        text_x: f32,
        root_x: f64,
    ) -> bool {
        let config = CONFIG.load();
        let description = config.system_ui_font();
        let pixel_size = crate::backend::compositor_font::ui_font_pixel_size(description);
        let Some((kind, percent)) = self.features.system_ui.slider_press_at_visible_row(
            row,
            text_x,
            description,
            pixel_size,
        ) else {
            return false;
        };
        // The selection pill follows the pointer, so a Left/Right right after
        // acts on the row being dragged — scroll-on-slider selects the same
        // way.
        let _ = self.features.system_ui.select_visible_row(row);
        self.control_slider_drag = Some(ControlSliderDrag {
            kind,
            last_percent: percent,
            text_origin_x: root_x
                - f64::from(text_x)
                    * self
                        .features
                        .system_ui
                        .hub_grid()
                        .map_or(1., |g| f64::from(g.scale)),
        });
        self.set_control_slider_from_pointer(kind, percent);
        self.sync_system_ui(backend);
        true
    }

    /// Motion with a slider drag armed: recompute the value from the
    /// pointer's x and queue it on the controls worker, but only when the
    /// rounded percent actually changed — the worker folds the queued storm
    /// into the newest level, and its read-back corrects the row if the
    /// estimate drifted. `hit_text_x` is the x the compositor's hit-test
    /// carried, `None` when the pointer left the list: a drag that runs off
    /// the card keeps tracking from the cached origin. Returns `false` when
    /// no drag is armed — or the panel stopped being a control center — so
    /// the caller falls back to ordinary hover.
    pub(crate) fn drag_control_center_slider(
        &mut self,
        backend: &mut dyn Backend,
        root_x: f64,
        hit_text_x: Option<f32>,
    ) -> bool {
        let Some(mut drag) = self.control_slider_drag else {
            return false;
        };
        if !self.features.system_ui.is_control_center() {
            self.control_slider_drag = None;
            return false;
        }
        // In a grid the pointer can cross a tile with another local origin.
        // Retain the pressed rail's physical origin, even off the card.
        let scale = self.features.system_ui.hub_grid().map_or(1., |g| g.scale);
        if self.features.system_ui.hub_grid().is_none()
            && let Some(text_x) = hit_text_x
        {
            drag.text_origin_x = root_x - f64::from(text_x);
        }
        let text_x = (root_x - drag.text_origin_x) as f32 / scale;
        let config = CONFIG.load();
        let description = config.system_ui_font();
        let pixel_size = crate::backend::compositor_font::ui_font_pixel_size(description);
        let percent =
            self.features
                .system_ui
                .slider_drag_value(drag.kind, text_x, description, pixel_size);
        if let Some(percent) = percent
            && percent != drag.last_percent
        {
            drag.last_percent = percent;
            self.set_control_slider_from_pointer(drag.kind, percent);
            self.sync_system_ui(backend);
        }
        self.control_slider_drag = Some(drag);
        true
    }

    pub(crate) fn dismiss_system_ui_from_pointer(&mut self, backend: &mut dyn Backend) {
        if self.features.system_ui.is_locked() {
            return;
        }
        backend.compositor_set_system_ui_hover(None);
        if self.features.system_ui.cancel_hub_search() {
            self.system_ui_query_replace = false;
            self.sync_system_ui(backend);
        } else if self.features.system_ui.has_launcher_return() {
            self.return_to_settings_launcher(backend);
        } else if self.features.system_ui.cancel_notice_clear()
            || self.features.system_ui.cancel_clipboard_clear()
            || self
                .features
                .system_ui
                .cancel_clipboard_marks(&self.features.clipboard)
            || self.features.system_ui.cancel_wifi_passphrase()
        {
            self.sync_system_ui(backend);
        } else if self.features.system_ui.pairing_prompt().is_some() {
            // Clicking the scrim out of a pairing prompt cancels the pairing.
            self.cancel_bluetooth_pairing();
            self.sync_system_ui(backend);
        } else if self.features.system_ui_return_to_hub {
            self.return_to_shell_hub(backend);
        } else {
            self.close_system_ui(backend);
        }
    }

    /// Retire a chord's grab ownership. Modal surfaces may have replaced
    /// that grab since the leader was pressed; their grabs are not ours to
    /// release, even on a config reload or an expired chord deadline.
    pub(crate) fn cancel_chord(&mut self, backend: &mut dyn Backend) {
        if self.chord_armed_until.take().is_none() {
            return;
        }
        let modal_owns_keyboard = self.features.system_ui.is_active()
            || self.features.screenshot.active
            || self.features.recording.selecting_region
            || self.features.overview.active
            || self.features.expose_active
            || self.features.annotation_active;
        if !modal_owns_keyboard {
            let _ = backend.key_ops().ungrab_keyboard();
        }
    }

    pub(crate) fn expire_chord(&mut self, backend: &mut dyn Backend, now: std::time::Instant) {
        if self
            .chord_armed_until
            .is_some_and(|deadline| now >= deadline)
        {
            self.cancel_chord(backend);
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn on_key_press_internal(
        &mut self,
        backend: &mut dyn Backend,
        keycode: u8,
        state_bits: u16,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.on_key_press_internal_with_repeat(backend, keycode, state_bits, false)
    }

    /// Dispatch a backend key press while preserving its repeat classification.
    /// Modal text/navigation keeps repeating; shortcut actions opt in through
    /// `WMKey::repeatable` instead of inheriting the keyboard's repeat rate.
    pub(crate) fn on_key_press_internal_with_repeat(
        &mut self,
        backend: &mut dyn Backend,
        keycode: u8,
        state_bits: u16,
        repeat: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if let Some((held, owner)) = self.features.system_ui_escape {
            if repeat
                && held == keycode
                && self.features.system_ui.escape_release_owner() == Some(owner)
            {
                return Ok(());
            }
            // Resume ordinary input even if a focus change lost the key-up.
            self.features.system_ui_escape = None;
        }
        if let Some(overview) = self.features.system_ui.tags_overview_mut() {
            overview.cancel_dismiss_for_press(keycode);
        }
        let debug_keys = std::env::var("JWM_DEBUG_KEYS")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);

        let keysym = backend.key_ops_mut().keysym_from_keycode(keycode)?;
        let clean_state = self.clean_mask(backend, state_bits);
        if keysym == keys::KEY_Escape
            && self.layout_cancel_key(clean_state)
            && !self.features.system_ui.is_active()
            && !backend.compositor_session_locked()
        {
            if !repeat {
                self.cancel_pointer_drag(backend);
            }
            return Ok(());
        }
        let trace_terminal_chord = self.terminal_focus_trace.enabled()
            && matches!(keysym, 0x006e | 0x004e)
            && clean_state.contains(Mods::ALT | Mods::SHIFT);
        if trace_terminal_chord {
            self.trace_terminal_focus(
                "terminal-key-decoded",
                None,
                (u64::from(clean_state.bits()) << 32) | u64::from(keysym),
            );
        }
        let key_mods = binding_modifiers();

        // Auxiliary commands carry local intent. Undo includes the exact
        // current permit; retry creates a fresh one, and diagnostics only
        // opens the read-only doctor command in an explicit user terminal.
        if !self.features.system_ui.is_active()
            && self.grab_holding_mode_on_screen().is_none()
            && !self.features.system_ui.is_locked()
            && self.features.monitor_lock.is_empty()
            && !backend.compositor_session_locked()
        {
            let snapshot = self.eva_overlay_snapshot();
            if let Some(action) = EvaOverlayState::local_actions(&snapshot)
                .into_iter()
                .find(|action| eva_action_binding(*action) == (clean_state, keysym))
            {
                if !repeat {
                    match action {
                        EvaLocalAction::Retry=>{
                            if snapshot["active"]==false && snapshot["wake_requested"]==true {
                                let response=self.eva_control(backend,&serde_json::json!({"action":"wake_enable"}));
                                if !response.success {return Err(response.error.unwrap_or_else(||"语音唤醒暂不可重试".into()).into());}
                            } else {self.eva_cancel("local_retry");self.eva_toggle(backend,&WMArgEnum::Int(0))?;}
                        },
                        EvaLocalAction::Diagnostics=>self.eva_open_diagnostics(backend),
                        EvaLocalAction::Undo=>self.broadcast_ipc_event("assistant/local_action",serde_json::json!({"action":"undo","assistant_permit":snapshot["assistant_permit"]})),
                    }
                    self.eva_sync_ui(backend);
                }
                return Ok(());
            }
        }
        // Session controls are local and non-repeatable. Existing lock and
        // higher-priority modal surfaces retain their input boundary.
        if self.eva_active()
            && !self.features.system_ui.is_active()
            && self.grab_holding_mode_on_screen().is_none()
        {
            if keysym == keys::KEY_Escape && clean_state.is_empty() {
                if !repeat {
                    self.eva_cancel("escape");
                    self.eva_sync_ui(backend);
                }
                return Ok(());
            }
            let confirmation = self.eva_refresh_confirmation_layout();
            if confirmation["confirmation"].is_object()
                && confirmation["confirmation"]["approved"].as_bool() != Some(true)
                && ((keysym == keys::KEY_d && clean_state == (Mods::ALT | Mods::CONTROL))
                    || (matches!(keysym, keys::KEY_Page_Up | keys::KEY_Page_Down)
                        && clean_state.is_empty()))
            {
                if !repeat {
                    self.eva
                        .confirmation_ui
                        .update(&confirmation, std::time::Instant::now());
                    let pages = self.eva.confirmation_ui.confirmation_page_count_cached();
                    let current = self.eva.confirmation_detail_page;
                    let next = if keysym == keys::KEY_d && current.is_some() {
                        None
                    } else if keysym == keys::KEY_Page_Up {
                        Some(current.unwrap_or(0).saturating_sub(1))
                    } else if keysym == keys::KEY_Page_Down {
                        Some(
                            current
                                .map_or(0, |p| p.saturating_add(1))
                                .min(pages.saturating_sub(1)),
                        )
                    } else {
                        Some(0)
                    };
                    self.eva.confirmation_detail_page = next;
                    if let Some(page) = next
                        && !self.eva.confirmation_seen_pages.contains(&page)
                    {
                        self.eva.confirmation_seen_pages.push(page);
                    }
                    self.eva_sync_ui(backend);
                }
                return Ok(());
            }
            if keysym == keys::KEY_Return && clean_state == (Mods::ALT | Mods::CONTROL) {
                if !repeat {
                    self.eva_confirm();
                    self.eva_sync_ui(backend);
                }
                return Ok(());
            }
        }

        // Wayland also reports forwarded presses to policy. Dropping a WM
        // action here alone would lose the key on X11, so grabkeys() releases
        // the actual grabs too. Modal shell input (especially the lock) keeps
        // its own routing and must never be bypassed by this mode.
        if self.shortcut_passthrough_owner.is_some() && self.grab_holding_mode_on_screen().is_none()
        {
            if !repeat
                && self
                    .shortcut_passthrough_controls()
                    .contains(&(clean_state, keysym))
            {
                self.toggle_shortcut_passthrough(backend, &WMArgEnum::Int(0))?;
            }
            return Ok(());
        }

        // The Alt+Tab switcher is the most modal surface of all: its modifier
        // is still held, and any binding that shares it (Alt+C would kill the
        // focused window) must not fire underneath the panel. Every key is
        // consumed until the gesture commits or cancels — even the screenshot
        // exception below has to wait.
        if self.features.system_ui.is_window_switcher() {
            if self.switcher_key_decision(
                backend,
                keycode,
                keysym,
                repeat,
                clean_state.contains(Mods::SHIFT),
            ) {
                return Ok(());
            }
            if self.snap_assist_key(backend, keysym) {
                return Ok(());
            }
            if keysym == keys::KEY_F2 && self.switcher_app_shortcut(clean_state) {
                if !repeat && self.toggle_switcher_app() {
                    self.sync_system_ui(backend);
                }
                return Ok(());
            }
            if keysym == keys::KEY_F3 && self.switcher_group_shortcut(clean_state) {
                if !repeat && self.toggle_switcher_groups() {
                    self.sync_system_ui(backend);
                }
                return Ok(());
            }
            // Undo/redo is one edit per physical press. Repeating it must
            // not cross several past queries while the opener stays held.
            if repeat && self.switcher_search_revision(keysym, clean_state).is_some() {
                return Ok(());
            }
            // Closing advances the highlight to another application. A held
            // Delete/BackSpace must not turn one close into a cascade through
            // the MRU list; navigation keys still repeat normally.
            if repeat
                && matches!(keysym, keys::KEY_Delete | keys::KEY_BackSpace)
                && self.features.system_ui.switcher_search_total().is_none()
            {
                return Ok(());
            }
            self.handle_window_switcher_key(backend, keysym, clean_state)?;
            return Ok(());
        }

        // Screenshot bindings are compositor-global actions, not panel input.
        // Keep them reachable while a shell surface owns the keyboard grab;
        // otherwise Alt+S is consumed by the modal UI and native capture is
        // impossible until the panel is dismissed. Never bypass the lock
        // screen, which must not expose its contents to a screenshot.
        if self.features.system_ui.is_active() && !self.features.system_ui.is_locked() {
            if let Some((func, arg, repeatable)) = self
                .key_bindings
                .iter()
                .find(|kc| {
                    keysym == kc.key_sym
                        && (kc.mask & key_mods) == clean_state
                        && kc.func_opt.is_some_and(Self::is_native_screenshot)
                })
                .and_then(|kc| {
                    kc.func_opt
                        .map(|func| (func, kc.arg.clone(), kc.repeatable))
                })
            {
                // Consume a held shortcut before it can dismiss the panel or
                // fall through into the panel's text field.
                if repeat && !repeatable {
                    return Ok(());
                }
                // The panel's overlay and grabs would otherwise intercept the
                // selection pointer events (and make the panel appear in a
                // fullscreen capture). Close it before entering capture mode.
                self.close_system_ui(backend);
                if let Err(error) = func(self, backend, &arg) {
                    error!("Error executing screenshot shortcut from system UI: {error}");
                }
                return Ok(());
            }
        }

        // Built-in system UI is modal and consumes every key. This branch is
        // shared by X11rb, XCB and Wayland-udev, keeping behavior identical.
        if self.features.system_ui.is_active() {
            // The most recent input modality owns the selection cue. Once the
            // keyboard moves again, a stationary pointer must not keep the
            // pill pinned to its old row.
            backend.compositor_set_system_ui_hover(None);
            self.reset_system_ui_buttons(backend);
            self.features.system_ui.end_query_drag();
            let locked = self.features.system_ui.is_locked();
            // `clean_mask` strips Mods::CAPS from `clean_state`, which keeps
            // Caps Lock out of bindings and type-to-filter. Password fields
            // restore it for text input only.
            let mut char_mods = clean_state;
            if locked {
                // The lock holds the keyboard grab, so every key event doubles
                // as a modifier-state reading for the caps-lock row. Read the
                // mask back from the backend instead of trusting this event's
                // state field: on X11 that field is the mask *before* the
                // event, so the very press that turns caps on would show the
                // row one keystroke late (the window switcher reads the live
                // mask back on modifier release for the same reason). The
                // Wayland backends answer with the state this key just left
                // behind. A failed query keeps the previous reading. The flag
                // rides the per-keystroke re-sync the password row already
                // triggers below; no extra sync is added for it.
                if let Some(caps_lock) = Self::current_caps_lock(backend) {
                    self.features.system_ui.set_lock_caps_lock(caps_lock);
                    if caps_lock {
                        char_mods |= Mods::CAPS;
                    }
                }
                // Volume, brightness and media transport keys stay live
                // behind the lock screen, as they do on GNOME, KDE, macOS
                // and Windows. The match runs through the ordinary binding
                // table — same modifier rule, same function pointer, same
                // argument — so the action is byte-for-byte the one the
                // unlocked session would run, controls worker and optimistic
                // OSD state included; the opaque backdrop simply hides the
                // OSD, and the lock card grows no rows for it. The key must
                // be one of the dedicated XF86 keysyms *and* bound to one of
                // the media actions, or it falls through to the swallow like
                // every other key.
                if Self::lock_media_keysym(keysym) {
                    let passthrough = self
                        .key_bindings
                        .iter()
                        .find(|kc| {
                            keysym == kc.key_sym
                                && (kc.mask & key_mods) == clean_state
                                && kc.func_opt.is_some_and(Self::lock_media_func)
                        })
                        .and_then(|kc| {
                            kc.func_opt
                                .map(|func| (func, kc.arg.clone(), kc.repeatable))
                        });
                    if let Some((func, arg, repeatable)) = passthrough {
                        if repeat && !repeatable {
                            return Ok(());
                        }
                        if let Err(error) = func(self, backend, &arg) {
                            error!("Error executing lock-screen media key: {error}");
                        }
                        return Ok(());
                    }
                }
            }
            // Escape backs out of the passphrase prompt before it closes the
            // picker, so a typo does not cost the whole scan.
            if keysym == keys::KEY_Escape && self.features.system_ui.cancel_wifi_passphrase() {
                self.sync_system_ui(backend);
                return Ok(());
            }
            // Escape also abandons a Bluetooth pairing prompt — and with it
            // the pairing session, which must never outlive its panel.
            if keysym == keys::KEY_Escape && self.features.system_ui.pairing_prompt().is_some() {
                self.cancel_bluetooth_pairing();
                self.sync_system_ui(backend);
                return Ok(());
            }
            // The layout picker binds the same keys the cycle action does, so
            // holding the modifier and tapping space keeps stepping the strip
            // exactly as it did before the panel existed.
            let layout_picker = self.features.system_ui.is_layout_picker();
            // Only the new comparison shortcuts defer to configured panel
            // toggles. In particular Alt+Space still belongs to the picker.
            let layout_comparison_key = layout_picker
                && ((keysym == keys::KEY_c && clean_state.is_empty())
                    || (keysym == keys::KEY_Tab && clean_state == Mods::CONTROL));
            if layout_picker && !layout_comparison_key {
                match keysym {
                    keys::KEY_p if clean_state.is_empty() && !repeat => {
                        self.toggle_layout_picker_pause(backend);
                    }
                    keys::KEY_1..=keys::KEY_9 if clean_state.is_empty() && !repeat => {
                        self.preview_layout_picker_cell(backend, (keysym - keys::KEY_1) as usize);
                    }
                    keys::KEY_Escape => self.cancel_layout_picker(backend),
                    keys::KEY_Return | keys::KEY_KP_Enter => self.confirm_layout_picker(backend),
                    keys::KEY_Left | keys::KEY_Up | keys::KEY_ISO_Left_Tab => {
                        self.layout_picker(backend, &WMArgEnum::Int(-1))?
                    }
                    keys::KEY_Tab if clean_state.contains(Mods::SHIFT) => {
                        self.layout_picker(backend, &WMArgEnum::Int(-1))?
                    }
                    keys::KEY_Right | keys::KEY_Down | keys::KEY_Tab => {
                        self.layout_picker(backend, &WMArgEnum::Int(1))?
                    }
                    keys::KEY_Home => {
                        self.jump_layout_picker_edge(backend, false);
                    }
                    keys::KEY_End => {
                        self.jump_layout_picker_edge(backend, true);
                    }
                    keys::KEY_Page_Up => {
                        self.page_layout_picker(backend, -1);
                    }
                    keys::KEY_Page_Down => {
                        self.page_layout_picker(backend, 1);
                    }
                    keys::KEY_space => {
                        let delta = if clean_state.contains(Mods::SHIFT) {
                            -1
                        } else {
                            1
                        };
                        self.layout_picker(backend, &WMArgEnum::Int(delta))?
                    }
                    _ => {}
                }
                return Ok(());
            }
            // The tags overview answers its own keys here; the pointer paths
            // live in the dispatcher's motion and button branches. Unhandled
            // keys fall through so the panel's own toggle binding can still
            // close it.
            if self.features.system_ui.is_tags_overview() && !self.browsing_workspace_windows() {
                let handled = match keysym {
                    keys::KEY_Escape => {
                        if !repeat {
                            self.escape_tags_overview(backend, keycode);
                        }
                        true
                    }
                    // Ctrl+Enter goes through configured panel toggles first.
                    keys::KEY_Return | keys::KEY_KP_Enter if clean_state != Mods::CONTROL => {
                        // A held move must not confirm if Shift comes up first.
                        if !repeat {
                            if (clean_state - Mods::ALT) == Mods::SHIFT {
                                self.move_focused_overview_window(backend)?;
                            } else {
                                self.confirm_tags_overview(backend)?;
                            }
                        }
                        true
                    }
                    keys::KEY_Left => {
                        self.move_tags_overview_selection(backend, ExposeNavDirection::Left);
                        true
                    }
                    keys::KEY_Right => {
                        self.move_tags_overview_selection(backend, ExposeNavDirection::Right);
                        true
                    }
                    keys::KEY_Up => {
                        self.move_tags_overview_selection(backend, ExposeNavDirection::Up);
                        true
                    }
                    keys::KEY_Down => {
                        self.move_tags_overview_selection(backend, ExposeNavDirection::Down);
                        true
                    }
                    keys::KEY_Home => {
                        self.jump_tags_overview_edge(backend, false);
                        true
                    }
                    keys::KEY_End => {
                        self.jump_tags_overview_edge(backend, true);
                        true
                    }
                    keys::KEY_Page_Up => {
                        self.page_tags_overview(backend, -1);
                        true
                    }
                    keys::KEY_Page_Down => {
                        self.page_tags_overview(backend, 1);
                        true
                    }
                    // A digit jumps straight to its tag and commits, with or
                    // without modifiers: the panel holds the keyboard grab,
                    // so the global Mod1+N bindings never see the key.
                    k if (keys::KEY_1..=keys::KEY_9).contains(&k)
                        && (!(clean_state - Mods::SHIFT).is_empty()
                            || self
                                .features
                                .system_ui
                                .tags_overview()
                                .is_none_or(|grid| grid.workspace_query().is_none())) =>
                    {
                        self.digit_tags_overview(backend, (k - keys::KEY_1) as usize)?;
                        true
                    }
                    _ => false,
                };
                if handled {
                    return Ok(());
                }
            }
            // Every UI key binding is a toggle. The panel is modal and would
            // otherwise swallow the very key that opened it, so the binding
            // table is consulted here first: the opener sees its own panel on
            // screen and closes it (see `Jwm::toggle_off_system_ui`).
            //
            // A bare printable key belongs to the panel's input field.
            // Picker function keys are nonprinting. Both pickers hide
            // actions reserved for a configured panel toggle.
            let clipboard_action_key = self.features.system_ui.is_clipboard_picker()
                && ((keys::KEY_F1..=keys::KEY_F5).contains(&keysym)
                    || (keysym == keys::KEY_F6
                        && self.features.system_ui.clipboard_marks().is_some()));
            let wallpaper_action_key = self.features.system_ui.is_wallpaper_picker()
                && matches!(keysym, keys::KEY_F5 | keys::KEY_F6);
            let calendar_action_key = matches!(
                keysym,
                keys::KEY_space | keys::KEY_y | keys::KEY_w | keys::KEY_m | keys::KEY_q
            ) && self.features.system_ui.selected_date().is_some();
            let notice_action_key =
                keysym == keys::KEY_F4 && self.features.system_ui.is_notification_center();
            let meeting_action_key = matches!(
                keysym,
                keys::KEY_Left
                    | keys::KEY_Right
                    | keys::KEY_Home
                    | keys::KEY_Page_Up
                    | keys::KEY_Page_Down
            ) && (clean_state - Mods::SHIFT).is_empty()
                && self.features.system_ui.has_meeting();
            let workspace_action_key =
                keysym == keys::KEY_F2 && self.features.system_ui.is_tags_overview();
            let completion = if !self.system_ui_query_replace
                && (clean_state - Mods::SHIFT).is_empty()
                && matches!(keysym, keys::KEY_Tab | keys::KEY_ISO_Left_Tab)
            {
                self.features
                    .system_ui
                    .launcher_filter_completion(
                        clean_state.contains(Mods::SHIFT) || keysym == keys::KEY_ISO_Left_Tab,
                    )
                    .map(|next| {
                        (
                            self.features.system_ui.search_query().unwrap().to_owned(),
                            next,
                        )
                    })
            } else {
                None
            };
            if !locked
                && (workspace_action_key
                    || completion.is_some()
                    || clipboard_action_key
                    || notice_action_key
                    || meeting_action_key
                    || wallpaper_action_key
                    || calendar_action_key
                    || layout_comparison_key
                    || !(clean_state & key_mods).is_empty())
            {
                let toggle = self
                    .key_bindings
                    .iter()
                    .find(|kc| {
                        keysym == kc.key_sym
                            && (kc.mask & key_mods) == clean_state
                            && kc.func_opt.is_some_and(Self::opens_system_ui_panel)
                    })
                    .and_then(|kc| {
                        kc.func_opt
                            .map(|func| (func, kc.arg.clone(), kc.repeatable))
                    });
                if let Some((func, arg, repeatable)) = toggle {
                    // A suppressed opener still owns this key: letting it fall
                    // through would type its letter into the modal query.
                    if repeat && !repeatable {
                        return Ok(());
                    }
                    if let Err(e) = func(self, backend, &arg) {
                        error!("Error toggling system UI panel: {:?}", e);
                    }
                    return Ok(());
                }
            }
            if self.browsing_workspace_windows() {
                self.workspace_cards_key(
                    backend,
                    keysym,
                    clean_state,
                    repeat,
                    numbered_row_shortcut(keysym),
                )?;
                return Ok(());
            }
            if meeting_action_key {
                use crate::backend::api::MeetingAction;
                let ui = &mut self.features.system_ui;
                let shift = clean_state.contains(Mods::SHIFT);
                let changed = match keysym {
                    keys::KEY_Left => ui.adjust_meeting(MeetingAction::Earlier, shift),
                    keys::KEY_Right => ui.adjust_meeting(MeetingAction::Later, shift),
                    keys::KEY_Page_Up => ui.adjust_meeting_days(if shift { -7 } else { -1 }),
                    keys::KEY_Page_Down => ui.adjust_meeting_days(if shift { 7 } else { 1 }),
                    _ => ui.adjust_meeting(MeetingAction::Reset, false),
                };
                if changed {
                    self.sync_system_ui(backend);
                }
                return Ok(());
            }
            if workspace_action_key && clean_state.is_empty() {
                if !repeat {
                    self.inspect_workspace(backend, None);
                }
                return Ok(());
            }
            if layout_comparison_key {
                if !repeat {
                    self.compare_layout_picker(backend, None);
                }
                return Ok(());
            }
            if clean_state == Mods::CONTROL
                && matches!(keysym, keys::KEY_Return | keys::KEY_KP_Enter)
                && let Some(grid) = self.features.system_ui.tags_overview()
            {
                if !repeat {
                    if grid.workspace_query().is_some() {
                        self.focus_workspace_match(backend)?;
                    } else {
                        self.confirm_tags_overview(backend)?;
                    }
                }
                return Ok(());
            }
            // Configured panel toggles take priority over both cycles.
            if (clean_state - Mods::SHIFT) == Mods::CONTROL
                && matches!(keysym, keys::KEY_Tab | keys::KEY_ISO_Left_Tab)
                && self.features.system_ui.is_tags_overview()
            {
                self.cycle_workspace_window(
                    backend,
                    clean_state.contains(Mods::SHIFT) || keysym == keys::KEY_ISO_Left_Tab,
                );
                return Ok(());
            }
            if (clean_state - Mods::SHIFT).is_empty()
                && matches!(keysym, keys::KEY_Tab | keys::KEY_ISO_Left_Tab)
                && let Some(grid) = self.features.system_ui.tags_overview_mut()
            {
                let backwards =
                    clean_state.contains(Mods::SHIFT) || keysym == keys::KEY_ISO_Left_Tab;
                if grid.cycle_occupied(backwards) {
                    self.sync_system_ui(backend);
                }
                return Ok(());
            }
            if self.features.system_ui.is_tags_overview()
                && self.edit_workspace_search(backend, keysym, clean_state)
            {
                return Ok(());
            }
            // Control and its digit can arrive in one batch. A modifier-only
            // press must not clear a pending launcher refresh before the digit.
            if self.features.system_ui.is_launcher()
                && matches!(keysym, keys::KEY_Control_L | keys::KEY_Control_R)
            {
                return Ok(());
            }
            // Bindings above have priority. Never type a reserved chord into
            // the query or commit a result the user hasn't seen yet.
            if clean_state == Mods::CONTROL && self.features.system_ui.is_launcher() {
                if matches!(keysym, keys::KEY_Up | keys::KEY_Down)
                    && self.features.system_ui.launcher_scope()
                        == Some(crate::backend::api::LauncherScope::Pinned)
                {
                    let direction = usize::from(keysym == keys::KEY_Down);
                    if !repeat
                        && let Some(action) = self
                            .features
                            .system_ui
                            .launcher_pin_moves()
                            .and_then(|moves| moves[direction])
                    {
                        self.move_launcher_pin(backend, action);
                    }
                    return Ok(());
                }
                if keysym == keys::KEY_p {
                    if !repeat {
                        self.toggle_launcher_pin(backend, None);
                    }
                    return Ok(());
                }
                if matches!(keysym, keys::KEY_0 | keys::KEY_KP_0) {
                    return Ok(());
                }
                if let Some(ordinal) = numbered_row_shortcut(keysym) {
                    if repeat {
                        return Ok(());
                    }
                    if self.system_ui_dirty {
                        self.sync_system_ui(backend);
                        return Ok(());
                    }
                    if let Some(changed) = self.features.system_ui.select_launcher_shortcut(ordinal)
                    {
                        if changed {
                            self.sync_system_ui(backend);
                        }
                        self.activate_launcher_selection(backend)?;
                    }
                    return Ok(());
                }
            }
            let (keysym, edit_key) = match keysym {
                keys::KEY_KP_Enter => (keys::KEY_Return, keys::KEY_Return),
                keys::KEY_KP_Home..=keys::KEY_KP_Delete
                    if self.features.system_ui.search_query().is_some() =>
                {
                    search_keypad_keys(backend.key_ops(), keycode, keysym, state_bits, clean_state)
                }
                _ => (keysym, keysym),
            };
            // Holding Enter through the panel transition must never invoke the tile.
            if repeat
                && keysym == keys::KEY_Return
                && (self.features.system_ui.has_launcher_return()
                    || self
                        .features
                        .system_ui
                        .selected_launcher_control()
                        .is_some())
            {
                return Ok(());
            }
            // One Escape moves back one level, including leaving the year
            // view, cancelling a clear and returning to a sender search.
            if repeat
                && keysym == keys::KEY_Escape
                && (self.features.system_ui.shell_hub_uses_output_scale()
                    || self.features.system_ui.is_calendar()
                    || self.features.system_ui.is_notification_center()
                    || self.features.system_ui.is_clipboard_picker())
            {
                return Ok(());
            }
            if let Some(id) = self.features.system_ui.notice_clear_pending() {
                use crate::backend::api::NoticeButton;
                if keysym == keys::KEY_Escape {
                    self.activate_notice_button(backend, NoticeButton::Cancel(id));
                } else if keysym == keys::KEY_Return && !repeat && clean_state.is_empty() {
                    self.activate_notice_button(backend, NoticeButton::Confirm(id));
                }
                return Ok(());
            }
            if keysym == keys::KEY_c && clean_state == Mods::CONTROL {
                if self.features.system_ui.is_notification_center() {
                    if !repeat {
                        self.copy_selected_notification(backend);
                    }
                    return Ok(());
                }
                if self.features.system_ui.is_launcher() {
                    if !repeat {
                        self.copy_launcher_window_title(backend);
                    }
                    return Ok(());
                }
                if self.copy_query_selection(backend, repeat) {
                    return Ok(());
                }
            }
            if self.search_edit_shortcut(backend, edit_key, clean_state, repeat) {
                return Ok(());
            }
            // Use the mapped symbol for text and the '/' search shortcut.
            // Panel commands such as Shift+Space still see the base key.
            let hub = self.features.system_ui.shell_hub_uses_output_scale();
            let notices = self.features.system_ui.is_notification_center();
            let mapped = if !clean_state.intersects(Mods::CONTROL | Mods::ALT | Mods::SUPER)
                && (hub || notices || self.features.system_ui.search_query().is_some())
                && !matches!(keysym, keys::KEY_KP_Space..=keys::KEY_KP_Equal)
            {
                Self::search_text_keysym(
                    backend.key_ops_mut(),
                    keycode,
                    keysym,
                    state_bits,
                    clean_state,
                )
            } else {
                None
            };
            // An explicit dead key or NoSymbol must not insert a guessed
            // US glyph. Composition remains with the existing input method.
            let text = move || match mapped {
                Some(symbol) => Self::printable_keysym(symbol),
                None => Self::system_ui_char(keysym, char_mods),
            };

            if hub && self.edit_hub_search(keysym, clean_state, repeat, text()) {
                self.control_slider_drag = None;
                self.cancel_pointer_scroll(backend);
                self.sync_system_ui(backend);
                return Ok(());
            }
            if notices && keysym == keys::KEY_F4 && clean_state.is_empty() {
                use crate::backend::api::NoticeButton;
                let ui = &self.features.system_ui;
                let button = if ui.notice_scope_app().is_some() {
                    Some(NoticeButton::LeaveSender)
                } else {
                    ui.notice_sender_target().map(NoticeButton::OnlySender)
                };
                if !repeat && let Some(button) = button {
                    self.activate_notice_button(backend, button);
                }
                return Ok(());
            }
            if notices && self.edit_notification_search(keysym, clean_state, repeat, text()) {
                self.sync_system_ui(backend);
                return Ok(());
            }
            if let Some(scope) = self.features.system_ui.clipboard_clear_scope() {
                // This question owns input until answered; an auto-repeat or
                // a second Ctrl+Delete cannot confirm a destructive action.
                if keysym == keys::KEY_Escape {
                    self.features.system_ui.cancel_clipboard_clear();
                    self.sync_system_ui(backend);
                } else if keysym == keys::KEY_Return && clean_state.is_empty() && !repeat {
                    self.features.system_ui.cancel_clipboard_clear();
                    self.clear_clipboard_with_scope(scope);
                    self.sync_system_ui(backend);
                }
                return Ok(());
            }
            if keysym == keys::KEY_Escape && locked {
                // A monitor's unlock prompt is not the session lock: the
                // desktop around it is live, so Escape on an idle card hands
                // the keyboard back and leaves the shade exactly where it
                // was. With something typed — or a PAM worker holding it —
                // Escape still only clears, so backing out can never say how
                // much was typed or drop an answer in flight.
                match lock_escape(
                    self.features.system_ui.monitor_lock_target().is_some(),
                    self.features.system_ui.lock_is_idle(),
                ) {
                    LockEscape::Close => self.close_system_ui(backend),
                    LockEscape::Clear => {
                        self.features.system_ui.clear_lock_password();
                        self.sync_system_ui(backend);
                    }
                }
                return Ok(());
            }
            if keysym == keys::KEY_Escape && !locked {
                if self.features.system_ui.close_calendar_overview(false)
                    || self.features.system_ui.cancel_activity_confirmation()
                    || self
                        .features
                        .system_ui
                        .cancel_clipboard_marks(&self.features.clipboard)
                {
                    self.sync_system_ui(backend);
                } else if self.features.system_ui.has_launcher_return() {
                    self.return_to_settings_launcher(backend);
                } else if self.features.system_ui_return_to_hub {
                    self.return_to_shell_hub(backend);
                } else if let Some(owner) = self.features.system_ui.escape_release_owner()
                    && backend.key_ops().modal_key_release_needs_grab()
                {
                    // Keep the same grab through key-up. Otherwise holding
                    // Escape also cancels work in the application underneath.
                    if !repeat {
                        self.features.system_ui_escape = Some((keycode, owner));
                    }
                } else {
                    self.close_system_ui(backend);
                }
                return Ok(());
            }
            if self.features.system_ui.is_monitor_layout() {
                let adjustment_step = if clean_state.contains(Mods::CONTROL) {
                    Some(1)
                } else if clean_state.contains(Mods::SHIFT) {
                    Some(10)
                } else {
                    None
                };
                let arrow_direction = match keysym {
                    keys::KEY_Left => Some(MonitorDirection::Left),
                    keys::KEY_Right => Some(MonitorDirection::Right),
                    keys::KEY_Up => Some(MonitorDirection::Above),
                    keys::KEY_Down => Some(MonitorDirection::Below),
                    _ => None,
                };
                if keysym == keys::KEY_Tab || keysym == keys::KEY_ISO_Left_Tab {
                    let backwards =
                        clean_state.contains(Mods::SHIFT) || keysym == keys::KEY_ISO_Left_Tab;
                    self.features
                        .system_ui
                        .cycle_monitor(if backwards { -1 } else { 1 });
                } else if keysym == keys::KEY_bracketleft {
                    self.features.system_ui.cycle_monitor_reference(-1);
                } else if keysym == keys::KEY_bracketright {
                    self.features.system_ui.cycle_monitor_reference(1);
                } else if keysym == keys::KEY_Home {
                    let _ = self.features.system_ui.jump_selection(false);
                } else if keysym == keys::KEY_End {
                    let _ = self.features.system_ui.jump_selection(true);
                } else if keysym == keys::KEY_Page_Up {
                    let _ = self.features.system_ui.page_selection(-1);
                } else if keysym == keys::KEY_Page_Down {
                    let _ = self.features.system_ui.page_selection(1);
                } else if let (Some(step), Some(direction)) = (adjustment_step, arrow_direction) {
                    self.features.system_ui.fine_tune_monitor(direction, step);
                } else if let Some(direction) = arrow_direction {
                    self.features.system_ui.place_monitor(direction);
                } else if keysym == keys::KEY_s {
                    self.features.system_ui.align_monitor_start();
                } else if keysym == keys::KEY_c {
                    self.features.system_ui.align_monitor_center();
                } else if keysym == keys::KEY_e {
                    self.features.system_ui.align_monitor_end();
                } else if keysym == keys::KEY_Return {
                    self.apply_monitor_layout(backend);
                    return Ok(());
                }
                self.sync_system_ui(backend);
                return Ok(());
            }
            if let Some(scope) = self.features.system_ui.shortcut_scope()
                && (clean_state - Mods::SHIFT) == Mods::CONTROL
                && matches!(keysym, keys::KEY_Tab | keys::KEY_ISO_Left_Tab)
            {
                if !repeat {
                    let backward =
                        clean_state.contains(Mods::SHIFT) || keysym == keys::KEY_ISO_Left_Tab;
                    self.select_shortcut_scope(backend, scope.adjacent(backward));
                }
                return Ok(());
            }
            if let Some(scope) = self.features.system_ui.wallpaper_scope()
                && (clean_state - Mods::SHIFT) == Mods::CONTROL
                && matches!(keysym, keys::KEY_Tab | keys::KEY_ISO_Left_Tab)
            {
                if !repeat {
                    let backward =
                        clean_state.contains(Mods::SHIFT) || keysym == keys::KEY_ISO_Left_Tab;
                    self.select_wallpaper_scope(backend, scope.adjacent(backward));
                }
                return Ok(());
            }
            if let Some(scope) = self.features.system_ui.appearance_scope() {
                // Leave the preview footer and refilter in one repaint. A
                // held shortcut must not move either the category or focus.
                if (clean_state - Mods::SHIFT) == Mods::CONTROL
                    && matches!(keysym, keys::KEY_Tab | keys::KEY_ISO_Left_Tab)
                {
                    if !repeat {
                        let backward =
                            clean_state.contains(Mods::SHIFT) || keysym == keys::KEY_ISO_Left_Tab;
                        self.select_appearance_scope(backend, scope.adjacent(backward));
                    }
                    return Ok(());
                }
                if self.handle_preview_focus_key(backend, keysym, clean_state, repeat) {
                    return Ok(());
                }
            }
            // Configured panel toggles have priority. A word edit repeats
            // like BackSpace, but an empty field consumes the shortcut
            // without typing a letter or rebuilding the results.
            if clean_state == Mods::CONTROL
                && matches!(keysym, keys::KEY_BackSpace | keys::KEY_w | keys::KEY_u)
                && let Some(query) = self.features.system_ui.search_query()
            {
                if !query.is_empty() {
                    // A new result grid can change the slider's origin and width.
                    if self.features.system_ui.searching_hub() {
                        self.control_slider_drag = None;
                        self.cancel_pointer_scroll(backend);
                    }
                    if self.system_ui_query_replace || keysym == keys::KEY_u {
                        self.clear_system_ui_query();
                    } else {
                        self.features
                            .system_ui
                            .delete_search_word(&self.features.clipboard);
                    }
                    self.sync_system_ui(backend);
                }
                return Ok(());
            }
            if (clean_state - Mods::SHIFT) == Mods::CONTROL
                && matches!(keysym, keys::KEY_Tab | keys::KEY_ISO_Left_Tab)
                && let Some(scope) = self.features.system_ui.launcher_scope()
            {
                if !repeat {
                    let backward =
                        clean_state.contains(Mods::SHIFT) || keysym == keys::KEY_ISO_Left_Tab;
                    self.select_launcher_scope(backend, scope.adjacent(backward));
                }
                return Ok(());
            }
            if let Some((expected, next)) = completion {
                if !repeat
                    && self
                        .features
                        .system_ui
                        .complete_launcher_filter(&expected, next)
                {
                    self.system_ui_query_replace = false;
                    self.cancel_pointer_scroll(backend);
                    self.sync_system_ui(backend);
                }
                return Ok(());
            }
            // Keep ordinary Tab and Shift+Tab for row navigation. Configured
            // panel toggles and the clear-history prompt have priority above.
            if self.features.system_ui.is_clipboard_picker()
                && (clean_state - Mods::SHIFT) == Mods::CONTROL
                && matches!(keysym, keys::KEY_Tab | keys::KEY_ISO_Left_Tab)
            {
                if !repeat {
                    let backwards =
                        clean_state.contains(Mods::SHIFT) || keysym == keys::KEY_ISO_Left_Tab;
                    self.select_clipboard_filter(backend, |scope| scope.adjacent(backwards));
                }
                return Ok(());
            }
            // Common list navigation works the same in the launcher, Shell
            // Hub, notification history and every picker. Handle it once
            // before their action-specific keys so long lists remain fast to
            // traverse and Shift+Tab never accidentally moves forward.
            if !self.features.system_ui.is_prompting() {
                let navigated = match keysym {
                    keys::KEY_Home => self.features.system_ui.jump_selection(false),
                    keys::KEY_End => self.features.system_ui.jump_selection(true),
                    keys::KEY_Page_Up => self.features.system_ui.page_selection(-1),
                    keys::KEY_Page_Down => self.features.system_ui.page_selection(1),
                    keys::KEY_ISO_Left_Tab => {
                        self.features.system_ui.move_selection(-1);
                        true
                    }
                    keys::KEY_Tab if clean_state.contains(Mods::SHIFT) => {
                        self.features.system_ui.move_selection(-1);
                        true
                    }
                    _ => false,
                };
                if navigated {
                    self.sync_system_ui(backend);
                    return Ok(());
                }
            }
            if let Some(control) = self.features.system_ui.selected_control() {
                use crate::jwm::features::ControlKind;
                // Holding an arrow must never confirm Bluetooth power-off
                // or repeatedly toggle a radio. Ctrl+arrows only move focus.
                if repeat
                    && matches!(control, ControlKind::Bluetooth | ControlKind::Network)
                    && matches!(keysym, keys::KEY_Left | keys::KEY_Right)
                    && !(clean_state == Mods::CONTROL
                        && self.features.system_ui.hub_grid().is_some())
                {
                    return Ok(());
                }
                self.handle_control_center_key(backend, control, keysym, clean_state);
                return Ok(());
            }
            if self.features.system_ui.is_notification_center() {
                use crate::backend::api::NoticeButton;
                // Only the documented plain c clears history. A modified
                // copy or application chord must never fall into that action.
                if keysym == keys::KEY_c && !clean_state.is_empty() {
                    return Ok(());
                }
                if !self.features.system_ui.searching_notifications() {
                    let selected = self
                        .features
                        .system_ui
                        .selected_notification_cursor()
                        .map(|(id, _)| id);
                    let button = match keysym {
                        keys::KEY_F1 if clean_state.is_empty() => Some(NoticeButton::QuietFor(15)),
                        keys::KEY_F2 if clean_state.is_empty() => Some(NoticeButton::QuietFor(30)),
                        keys::KEY_F3 if clean_state.is_empty() => Some(NoticeButton::QuietFor(60)),
                        keys::KEY_q if clean_state.is_empty() => self
                            .features
                            .notifications
                            .quiet_until()
                            .map(NoticeButton::EndQuiet),
                        keys::KEY_u if clean_state.is_empty() => Some(NoticeButton::Urgent),
                        keys::KEY_a if clean_state.is_empty() => Some(NoticeButton::Actionable),
                        keys::KEY_g if clean_state.is_empty() => Some(NoticeButton::Group),
                        keys::KEY_e if clean_state.is_empty() => selected.map(NoticeButton::Expand),
                        keys::KEY_Delete if clean_state == Mods::CONTROL => {
                            selected.map(NoticeButton::Clear)
                        }
                        _ => None,
                    };
                    if let Some(button) = button {
                        if !repeat {
                            self.activate_notice_button(backend, button);
                        }
                        return Ok(());
                    }
                }
                // A held confirmation must never also invoke or dismiss the
                // next message. Arrow navigation still repeats normally.
                if (repeat || self.system_ui_dirty)
                    && matches!(
                        keysym,
                        keys::KEY_Return
                            | keys::KEY_space
                            | keys::KEY_Delete
                            | keys::KEY_BackSpace
                            | keys::KEY_d
                            | keys::KEY_c
                            | keys::KEY_1..=keys::KEY_6
                    )
                {
                    if self.system_ui_dirty {
                        self.sync_system_ui(backend);
                    }
                    return Ok(());
                }
                if keysym == keys::KEY_m {
                    // Search already consumed printable input. A replacement
                    // may have changed the sender since the last panel sync.
                    if !repeat && clean_state.is_empty() && !self.system_ui_dirty {
                        self.features.system_ui.toggle_notification_sender(
                            &mut self.features.notifications,
                            crate::jwm::features::notifications::now_unix_ms(),
                        );
                    }
                    self.sync_system_ui(backend);
                    return Ok(());
                }
                self.handle_notification_center_key(backend, keysym);
                return Ok(());
            }
            if self.features.system_ui.is_session_menu() {
                self.handle_session_menu_key(backend, keysym);
                return Ok(());
            }
            if self.features.system_ui.is_wifi_picker() {
                if repeat && matches!(keysym, keys::KEY_Return | keys::KEY_KP_Enter) {
                    return Ok(());
                }
                if self.features.system_ui.is_prompting_wifi_passphrase() {
                    char_mods |= backend.key_ops().clean_mods(state_bits) & Mods::CAPS;
                }
                self.handle_wifi_picker_key(backend, keysym, char_mods);
                return Ok(());
            }
            if self.features.system_ui.is_bluetooth_picker() {
                self.handle_bluetooth_picker_key(backend, keysym, clean_state);
                return Ok(());
            }
            if self.features.system_ui.audio_picker_direction().is_some() {
                if keysym == keys::KEY_Return || keysym == keys::KEY_space {
                    self.use_selected_audio_device(backend);
                } else {
                    if keysym == keys::KEY_Up {
                        self.features.system_ui.move_selection(-1);
                    } else if keysym == keys::KEY_Down || keysym == keys::KEY_Tab {
                        self.features.system_ui.move_selection(1);
                    }
                    self.sync_system_ui(backend);
                }
                return Ok(());
            }
            if self.features.system_ui.is_live_activities() {
                match keysym {
                    keys::KEY_Up => self.features.system_ui.move_selection(-1),
                    keys::KEY_Down | keys::KEY_Tab => self.features.system_ui.move_selection(1),
                    keys::KEY_Left | keys::KEY_Right | keys::KEY_Return | keys::KEY_space
                        if clean_state.is_empty() && !repeat =>
                    {
                        let skip = match keysym {
                            keys::KEY_Left => -1,
                            keys::KEY_Right => 1,
                            _ => 0,
                        };
                        self.activate_activity(backend, skip);
                        return Ok(());
                    }
                    _ => return Ok(()),
                }
                self.sync_system_ui(backend);
                return Ok(());
            }
            // Before the clipboard's type-to-filter arm so printable keys
            // never land in a query that does not exist on this picker.
            if self.features.system_ui.is_media_players_picker() {
                if keysym == keys::KEY_Return || keysym == keys::KEY_space {
                    self.apply_selected_media_player(backend);
                } else {
                    if keysym == keys::KEY_Up {
                        self.features.system_ui.move_selection(-1);
                    } else if keysym == keys::KEY_Down || keysym == keys::KEY_Tab {
                        self.features.system_ui.move_selection(1);
                    }
                    self.sync_system_ui(backend);
                }
                return Ok(());
            }
            if self.features.system_ui.is_clipboard_picker() {
                // All printable characters belong to search. In particular,
                // c/d/Space must never erase history or copy the current row
                // when the user is simply typing a word or phrase.
                let plain = clean_state.is_empty();
                if keysym == keys::KEY_space && clean_state == Mods::CONTROL {
                    if !repeat {
                        self.toggle_clipboard_mark(backend);
                    }
                } else if clean_state == Mods::CONTROL
                    && matches!(keysym, keys::KEY_a | keys::KEY_r)
                {
                    if !repeat {
                        if !self.system_ui_dirty {
                            let panel = &mut self.features.system_ui;
                            if keysym == keys::KEY_a {
                                panel.mark_filtered_clipboard_text(&self.features.clipboard);
                            } else {
                                panel.reverse_clipboard_marks();
                            }
                        }
                        self.sync_system_ui(backend);
                    }
                } else if keysym == keys::KEY_Return && plain {
                    if !repeat {
                        self.copy_selected_clipboard(backend);
                    }
                } else if clean_state - Mods::SHIFT == Mods::CONTROL
                    && matches!(keysym, keys::KEY_Up | keys::KEY_Down)
                    && let Some(selection) = self.features.system_ui.clipboard_marks()
                {
                    use crate::backend::api::MoveDirection;
                    let direction = if keysym == keys::KEY_Up {
                        MoveDirection::Up
                    } else {
                        MoveDirection::Down
                    };
                    if !repeat && let Some((id, _)) = self.features.system_ui.clipboard_target() {
                        let revision = selection.revision();
                        if self.system_ui_dirty
                            || self.features.system_ui.move_clipboard_mark(
                                revision,
                                id,
                                direction,
                                clean_state.contains(Mods::SHIFT),
                            )
                        {
                            self.sync_system_ui(backend);
                        }
                    }
                } else if plain && !repeat && clipboard_action_key {
                    let slot = (keysym - keys::KEY_F1) as usize;
                    if let Some(selection) = self.features.system_ui.clipboard_marks() {
                        use crate::backend::api::{ClipboardAction, ClipboardSeparator};
                        self.apply_clipboard_action(
                            backend,
                            selection.revision(),
                            ClipboardAction::SetSeparator(ClipboardSeparator::ALL[slot]),
                        );
                    } else if let Some(preview) = self
                        .features
                        .system_ui
                        .clipboard_detail(&self.features.clipboard)
                        .and_then(|detail| detail.clipboard)
                        && let Some(action) = preview.action(slot)
                    {
                        self.apply_clipboard_action(backend, preview.id, action);
                    }
                } else if keysym == keys::KEY_p && clean_state == Mods::CONTROL {
                    if !repeat {
                        self.toggle_clipboard_pin(backend);
                    }
                } else if keysym == keys::KEY_Delete
                    && (clean_state == Mods::CONTROL
                        || clean_state == (Mods::CONTROL | Mods::SHIFT))
                {
                    if !repeat {
                        let scope = if clean_state.contains(Mods::SHIFT) {
                            ClipboardClearScope::Unpinned
                        } else {
                            ClipboardClearScope::All
                        };
                        self.features
                            .system_ui
                            .request_clipboard_clear(&self.features.clipboard, scope);
                    }
                    self.sync_system_ui(backend);
                } else if keysym == keys::KEY_Delete && plain {
                    if !repeat {
                        self.forget_selected_clipboard(backend);
                    }
                } else if keysym == keys::KEY_BackSpace && plain {
                    self.consume_system_ui_query_replace();
                    self.features
                        .system_ui
                        .pop_clipboard_query(&self.features.clipboard);
                    self.sync_system_ui(backend);
                } else if keysym == keys::KEY_Up {
                    self.features.system_ui.move_selection(-1);
                    self.sync_system_ui(backend);
                } else if keysym == keys::KEY_Down || keysym == keys::KEY_Tab {
                    self.features.system_ui.move_selection(1);
                    self.sync_system_ui(backend);
                } else if !clean_state.intersects(Mods::CONTROL | Mods::ALT | Mods::SUPER)
                    && let Some(ch) = text()
                {
                    self.type_system_ui_character(ch);
                    self.sync_system_ui(backend);
                } else {
                    self.sync_system_ui(backend);
                }
                return Ok(());
            }
            if self.features.system_ui.media_library_kind().is_some() {
                if keysym == keys::KEY_Return {
                    if !repeat && !clean_state.intersects(Mods::ALT | Mods::SUPER) {
                        self.play_selected_media(
                            backend,
                            clean_state.contains(Mods::SHIFT),
                            clean_state.contains(Mods::CONTROL),
                        );
                    }
                } else if keysym == keys::KEY_F5 {
                    if !repeat {
                        self.refresh_media_library(backend);
                    }
                } else {
                    if keysym == keys::KEY_BackSpace {
                        self.consume_system_ui_query_replace();
                        self.features.system_ui.backspace();
                    } else if keysym == keys::KEY_Up {
                        self.features.system_ui.move_selection(-1);
                    } else if keysym == keys::KEY_Down || keysym == keys::KEY_Tab {
                        self.features.system_ui.move_selection(1);
                    } else if !clean_state.intersects(Mods::CONTROL | Mods::ALT | Mods::SUPER)
                        && let Some(ch) = text()
                    {
                        self.type_system_ui_character(ch);
                    }
                    self.sync_system_ui(backend);
                }
                return Ok(());
            }
            if self.features.system_ui.is_wallpaper_picker() {
                use crate::jwm::features::wallpaper_controls::HEIC_DAY;
                if wallpaper_action_key && !clean_state.is_empty() {
                    return Ok(());
                }
                // Only a newly adopted scan can retarget activation. Clock
                // ticks, navigation and search continue between repaints.
                if self.features.wallpaper_listing_dirty
                    && matches!(keysym, keys::KEY_Return | keys::KEY_F6)
                {
                    self.sync_system_ui(backend);
                    return Ok(());
                }
                // Space belongs to the search, so filenames with several
                // words are searchable. Only Enter or a click commits.
                if keysym == keys::KEY_Return {
                    if !repeat {
                        self.apply_selected_wallpaper(backend);
                    }
                } else if keysym == keys::KEY_F5 {
                    if !repeat {
                        self.features
                            .dynamic_wallpaper
                            .set_preview(None, std::time::Instant::now());
                        self.refresh_wallpaper_library(backend);
                    }
                } else if keysym == keys::KEY_F6 {
                    if !repeat
                        && (self.features.dynamic_wallpaper.has_timed_preview()
                            || self.features.system_ui.selected_wallpaper_choice()
                                == Some(HEIC_DAY))
                    {
                        self.apply_wallpaper_image_control(backend, HEIC_DAY);
                    }
                } else {
                    if keysym == keys::KEY_Left || keysym == keys::KEY_Right {
                        self.features
                            .dynamic_wallpaper
                            .step_preview(if keysym == keys::KEY_Left { -1 } else { 1 });
                    } else if keysym == keys::KEY_BackSpace {
                        self.consume_system_ui_query_replace();
                        self.features.system_ui.backspace();
                    } else if keysym == keys::KEY_Up {
                        self.features.system_ui.move_selection(-1);
                    } else if keysym == keys::KEY_Down || keysym == keys::KEY_Tab {
                        self.features.system_ui.move_selection(1);
                    } else if !clean_state.intersects(Mods::CONTROL | Mods::ALT | Mods::SUPER)
                        && let Some(ch) = text()
                    {
                        self.type_system_ui_character(ch);
                    }
                    self.sync_system_ui(backend);
                }
                return Ok(());
            }
            if self.features.system_ui.is_workscene_preview() {
                match keysym {
                    keys::KEY_Return if !repeat => self.perform_workscene_selection(backend),
                    keys::KEY_Up => self.features.system_ui.move_selection(-1),
                    keys::KEY_Down | keys::KEY_Tab => self.features.system_ui.move_selection(1),
                    _ => {}
                }
                self.sync_system_ui(backend);
                return Ok(());
            }
            if self.features.system_ui.is_theme_picker() {
                let search = self.features.system_ui.has_search_query();
                match keysym {
                    keys::KEY_s if clean_state == Mods::CONTROL && !repeat => {
                        self.finish_appearance_preview(
                            backend,
                            crate::backend::api::PreviewAction::Save,
                        );
                    }
                    keys::KEY_Return if !repeat && clean_state == Mods::CONTROL => {
                        self.keep_selected_theme_for_session(backend);
                    }
                    keys::KEY_Return if !repeat && clean_state.is_empty() => {
                        self.apply_selected_theme(backend);
                    }
                    keys::KEY_space if !search || clean_state == Mods::SHIFT => {
                        if !repeat && (clean_state - Mods::SHIFT).is_empty() {
                            self.preview_selected_theme(backend);
                        }
                    }
                    _ => {
                        // Shared list handling above already consumed Home/End,
                        // page keys, Shift+Tab and the query editing shortcuts.
                        match keysym {
                            keys::KEY_Up => self.features.system_ui.move_selection(-1),
                            keys::KEY_Down | keys::KEY_Tab => {
                                self.features.system_ui.move_selection(1)
                            }
                            keys::KEY_BackSpace if clean_state.is_empty() => {
                                self.consume_system_ui_query_replace();
                                self.features.system_ui.backspace();
                            }
                            _ if (clean_state - Mods::SHIFT).is_empty() => {
                                if let Some(ch) = text()
                                    && !ch.is_control()
                                {
                                    self.type_system_ui_character(ch);
                                }
                            }
                            _ => {}
                        }
                        self.sync_system_ui(backend);
                    }
                }
                return Ok(());
            }
            if let Some(selected) = self.features.system_ui.selected_date() {
                use crate::backend::api::CalendarAction;
                if let crate::jwm::features::SystemUiState::Calendar {
                    overview: Some(draft),
                    ..
                } = &mut self.features.system_ui
                {
                    if !clean_state.is_empty() {
                        return Ok(());
                    }
                    match keysym {
                        keys::KEY_Left => draft.cursor.shift_month(-1),
                        keys::KEY_Right => draft.cursor.shift_month(1),
                        keys::KEY_Up => draft.cursor.shift_month(-draft.columns),
                        keys::KEY_Down => draft.cursor.shift_month(draft.columns),
                        keys::KEY_Page_Up => draft.cursor.shift_year(-1),
                        keys::KEY_Page_Down => draft.cursor.shift_year(1),
                        keys::KEY_t | keys::KEY_Home | keys::KEY_End => draft.reset(),
                        keys::KEY_y | keys::KEY_Return if !repeat => {
                            self.features
                                .system_ui
                                .close_calendar_overview(keysym == keys::KEY_Return);
                        }
                        _ => return Ok(()),
                    }
                    self.sync_system_ui(backend);
                    return Ok(());
                }
                if keysym == keys::KEY_y && clean_state.is_empty() {
                    if !repeat {
                        self.activate_calendar(backend, CalendarAction::ShowYear(selected));
                    }
                    return Ok(());
                }
                use crate::jwm::features::calendar::CalendarPeriod::{Month, Quarter};
                let period_step = match keysym {
                    keys::KEY_m if clean_state.is_empty() && !repeat => Some((Month, 0)),
                    keys::KEY_q if clean_state.is_empty() && !repeat => Some((Quarter, 0)),
                    keys::KEY_Left if clean_state == Mods::CONTROL => Some((Month, -1)),
                    keys::KEY_Right if clean_state == Mods::CONTROL => Some((Month, 1)),
                    keys::KEY_Page_Up if clean_state == Mods::CONTROL => Some((Quarter, -1)),
                    keys::KEY_Page_Down if clean_state == Mods::CONTROL => Some((Quarter, 1)),
                    _ => None,
                };
                if let Some((period, step)) = period_step {
                    if let Some((start, end)) = period.bounds(selected, step) {
                        self.select_calendar_range(start, end);
                        self.sync_system_ui(backend);
                    }
                    return Ok(());
                }
                let week_step = match keysym {
                    keys::KEY_w if clean_state.is_empty() && !repeat => Some(0),
                    keys::KEY_Up if clean_state == Mods::CONTROL => Some(-1),
                    keys::KEY_Down if clean_state == Mods::CONTROL => Some(1),
                    _ => None,
                };
                if let Some(step) = week_step {
                    if let Some(date) = selected.checked_add_signed(chrono::TimeDelta::weeks(step))
                        && let Some(week) = CalendarAction::week_of(date)
                    {
                        self.activate_calendar(backend, week);
                    }
                    return Ok(());
                }
                let anchor = self.features.system_ui.calendar_anchor();
                if keysym == keys::KEY_space && clean_state.is_empty() {
                    if !repeat {
                        self.activate_calendar(
                            backend,
                            CalendarAction::ToggleRange { selected, anchor },
                        );
                    }
                    return Ok(());
                }
                if (keysym == keys::KEY_Return && clean_state.is_empty())
                    || (keysym == keys::KEY_c && clean_state == Mods::CONTROL)
                {
                    if !repeat {
                        self.activate_calendar(
                            backend,
                            CalendarAction::copy_selection(selected, anchor),
                        );
                    }
                    return Ok(());
                }
                if clean_state == Mods::SHIFT {
                    let days = match keysym {
                        keys::KEY_Left => -1,
                        keys::KEY_Right => 1,
                        keys::KEY_Up => -7,
                        keys::KEY_Down => 7,
                        _ => 0,
                    };
                    if days != 0 {
                        if let Some(date) =
                            selected.checked_add_signed(chrono::TimeDelta::days(days))
                        {
                            self.activate_calendar(backend, CalendarAction::Select(date));
                        }
                        return Ok(());
                    }
                }
                // Left/Right step months, Up/Down (and Page Up/Down) step
                // years, t / Home / End returns to today; nothing here can leave
                // the card in a bad state.
                let (months, years, today) = match keysym {
                    keys::KEY_Left => (-1, 0, false),
                    keys::KEY_Right => (1, 0, false),
                    keys::KEY_Up | keys::KEY_Page_Up => (0, -1, false),
                    keys::KEY_Down | keys::KEY_Page_Down => (0, 1, false),
                    keys::KEY_t | keys::KEY_Home | keys::KEY_End => (0, 0, true),
                    _ => return Ok(()),
                };
                self.features.system_ui.shift_calendar(months, years, today);
                self.sync_system_ui(backend);
                return Ok(());
            }
            if keysym == keys::KEY_BackSpace || keysym == keys::KEY_Delete {
                self.consume_system_ui_query_replace();
                self.features.system_ui.backspace();
            } else if keysym == keys::KEY_Up {
                self.features.system_ui.move_selection(-1);
            } else if keysym == keys::KEY_Down || keysym == keys::KEY_Tab {
                self.features.system_ui.move_selection(1);
            } else if keysym == keys::KEY_Return {
                if locked {
                    self.submit_lock_password();
                } else if self.activate_launcher_selection(backend)? {
                    return Ok(());
                } else if clean_state.is_empty()
                    && !repeat
                    && self.features.system_ui.is_launcher()
                    && let Some(selected) = self
                        .features
                        .system_ui
                        .selected_search_text(self.system_ui_query_replace)
                    && self.features.system_ui.search_query() == Some(selected)
                {
                    // An incomplete query has no result to accept. Leave a
                    // whole-field selection ready to continue at the end.
                    self.system_ui_query_replace = false;
                    self.features.system_ui.reset_search_cursor();
                }
            } else if (self.features.system_ui.search_query().is_none()
                || !char_mods.intersects(Mods::CONTROL | Mods::ALT | Mods::SUPER))
                && let Some(ch) = text()
            {
                self.type_system_ui_character(ch);
            }
            self.sync_system_ui(backend);
            return Ok(());
        }

        // Recording region selection/adjustment mode.
        if self.features.recording.selecting_region {
            let ctrl = clean_state.contains(Mods::CONTROL);
            let shift = clean_state.contains(Mods::SHIFT);
            if !ctrl && !self.features.recording.adjusting_region {
                let format = match keysym {
                    keys::KEY_v => Some(crate::jwm::features::gif_recording::RecordingFormat::Mp4),
                    keys::KEY_f => Some(crate::jwm::features::gif_recording::RecordingFormat::Gif),
                    _ => None,
                };
                if let Some(format) = format {
                    self.select_recording_format(backend, format);
                    return Ok(());
                }
            }
            let capture_target = if !ctrl && keysym == keys::KEY_Tab {
                self.cycle_recording_capture_target(backend, shift);
                None
            } else if !ctrl && keysym == keys::KEY_g {
                Some(CaptureTarget::Region)
            } else if !ctrl && keysym == keys::KEY_w {
                Some(CaptureTarget::Window)
            } else if !ctrl && keysym == keys::KEY_m {
                Some(CaptureTarget::Monitor)
            } else if !ctrl && keysym == keys::KEY_d {
                Some(CaptureTarget::Desktop)
            } else {
                None
            };
            if let Some(target) = capture_target {
                self.set_recording_capture_target(backend, target);
                return Ok(());
            }
            if !ctrl && keysym == keys::KEY_Tab {
                return Ok(());
            }

            if keysym == keys::KEY_Escape {
                self.cancel_recording_region_interaction(backend);
            } else if keysym == keys::KEY_Return
                || keysym == keys::KEY_KP_Enter
                || keysym == keys::KEY_space
            {
                self.finish_recording_region_interaction(backend)?;
            } else if matches!(
                keysym,
                keys::KEY_Left | keys::KEY_Right | keys::KEY_Up | keys::KEY_Down
            ) {
                let distance = if shift { 10 } else { 1 };
                let (dx, dy) = match keysym {
                    keys::KEY_Left => (-distance, 0),
                    keys::KEY_Right => (distance, 0),
                    keys::KEY_Up => (0, -distance),
                    keys::KEY_Down => (0, distance),
                    _ => (0, 0),
                };
                self.nudge_recording_capture_region(backend, dx, dy);
            }
            return Ok(());
        }

        // Screenshot region selection mode
        if self.features.screenshot.active {
            self.features.capture.clear_confirm_double_click();
            if self.features.screenshot.scrolling {
                let ctrl = clean_state.contains(Mods::CONTROL);
                let shift = clean_state.contains(Mods::SHIFT);
                match keysym {
                    keys::KEY_Escape => self.cancel_screenshot_select(backend),
                    keys::KEY_Return | keys::KEY_KP_Enter if shift => {
                        self.finish_partial_scroll_screenshot(backend, false);
                    }
                    keys::KEY_c if ctrl && shift => {
                        self.finish_partial_scroll_screenshot(backend, true);
                    }
                    keys::KEY_Return | keys::KEY_KP_Enter | keys::KEY_space => {
                        self.finish_scroll_screenshot(backend, false);
                    }
                    keys::KEY_c if ctrl => self.finish_scroll_screenshot(backend, true),
                    keys::KEY_s if ctrl => self.finish_scroll_screenshot(backend, false),
                    _ => {}
                }
                return Ok(());
            }
            if self.features.screenshot.dragging_crop().is_some() {
                if keysym == keys::KEY_Escape {
                    self.features
                        .screenshot
                        .end_crop_edit(true, self.s_w, self.s_h);
                    self.sync_screenshot_crop(backend, true);
                }
                return Ok(());
            }
            // A label under construction owns the keyboard: every printable
            // key is text, so no tool shortcut may fire while one is open.
            if self.features.screenshot.is_typing() {
                match keysym {
                    keys::KEY_Escape => {
                        self.features.screenshot.cancel_text_draft();
                    }
                    keys::KEY_Return | keys::KEY_KP_Enter => {
                        self.features.screenshot.commit_text_draft();
                    }
                    keys::KEY_BackSpace => self.features.screenshot.text_backspace(),
                    _ => {
                        // ASCII only: composing CJK needs an input method, and
                        // the window manager does not host one. The baked PNG
                        // renders whatever does arrive in the full UI font.
                        if let Some(ch) = Self::system_ui_char(keysym, clean_state) {
                            self.features.screenshot.text_input(ch);
                        }
                    }
                }
                self.sync_screenshot_annotation_overlay(backend, true);
                self.sync_screenshot_toolbar(backend);
                return Ok(());
            }

            if keysym == keys::KEY_Escape {
                self.cancel_screenshot_select(backend);
                return Ok(());
            }

            let ctrl = clean_state.contains(Mods::CONTROL);
            let shift = clean_state.contains(Mods::SHIFT);

            if ctrl && keysym == keys::KEY_g && self.features.screenshot.committed {
                self.record_gif_from_screenshot(backend);
                return Ok(());
            }
            if !ctrl && keysym == keys::KEY_s && self.features.screenshot.committed {
                self.start_scroll_screenshot(backend);
                return Ok(());
            }

            let capture_target = if !ctrl && keysym == keys::KEY_Tab {
                self.cycle_screenshot_capture_target(backend, shift);
                None
            } else if !ctrl && keysym == keys::KEY_g {
                Some(CaptureTarget::Region)
            } else if !ctrl && keysym == keys::KEY_w {
                Some(CaptureTarget::Window)
            } else if !ctrl && keysym == keys::KEY_m {
                Some(CaptureTarget::Monitor)
            } else if !ctrl && keysym == keys::KEY_d {
                Some(CaptureTarget::Desktop)
            } else {
                None
            };
            if let Some(target) = capture_target {
                self.set_screenshot_capture_target(backend, target);
                return Ok(());
            }
            if !ctrl && keysym == keys::KEY_Tab {
                return Ok(());
            }

            // Every tool has a letter, and the letters are the toolbar read
            // left to right wherever one was free.
            let requested_tool = if ctrl {
                None
            } else {
                match keysym {
                    keys::KEY_v
                        if self.features.screenshot.committed
                            && !self.features.screenshot.drawing_annotation =>
                    {
                        Some(ScreenshotTool::Select)
                    }
                    keys::KEY_p | keys::KEY_f => Some(ScreenshotTool::Pencil),
                    keys::KEY_l => Some(ScreenshotTool::Line),
                    keys::KEY_a => Some(ScreenshotTool::Arrow),
                    keys::KEY_r => Some(ScreenshotTool::Rectangle),
                    keys::KEY_b => Some(ScreenshotTool::FilledRectangle),
                    keys::KEY_c | keys::KEY_o => Some(ScreenshotTool::Ellipse),
                    keys::KEY_h => Some(ScreenshotTool::Marker),
                    keys::KEY_t => Some(ScreenshotTool::Text),
                    keys::KEY_n => Some(ScreenshotTool::Counter),
                    keys::KEY_x => Some(ScreenshotTool::Pixelate),
                    keys::KEY_i => Some(ScreenshotTool::Invert),
                    _ => None,
                }
            };
            if let Some(tool) = requested_tool {
                self.features.screenshot.set_tool(tool);
                if backend.has_compositor() {
                    self.sync_screenshot_annotation_style(backend);
                    self.sync_screenshot_annotation_overlay(backend, true);
                }
                self.sync_screenshot_toolbar(backend);
                self.sync_screenshot_editor_cursor(backend, self.last_mouse_root);
                return Ok(());
            }

            if !ctrl && (keys::KEY_1..=keys::KEY_8).contains(&keysym) {
                self.features
                    .screenshot
                    .set_palette_color((keysym - keys::KEY_1) as usize);
                if backend.has_compositor() {
                    self.sync_screenshot_annotation_style(backend);
                    self.sync_screenshot_annotation_overlay(backend, true);
                }
                self.sync_screenshot_toolbar(backend);
                return Ok(());
            }

            if self.features.screenshot.committed {
                let nudge = if shift { 10 } else { 1 };
                let alt = clean_state.contains(Mods::ALT);

                if keysym == keys::KEY_Return
                    || keysym == keys::KEY_KP_Enter
                    || keysym == keys::KEY_space
                    || (ctrl && keysym == keys::KEY_s)
                {
                    self.finish_screenshot_select(backend, false);
                } else if ctrl && keysym == keys::KEY_c {
                    self.finish_screenshot_select(backend, true);
                } else if ctrl && (keysym == keys::KEY_y || (shift && keysym == keys::KEY_z)) {
                    self.features.screenshot.redo_annotation();
                    self.sync_screenshot_annotation_overlay(backend, false);
                    self.sync_screenshot_toolbar(backend);
                } else if ctrl && keysym == keys::KEY_z {
                    self.features.screenshot.undo_annotation();
                    self.sync_screenshot_annotation_overlay(backend, false);
                    self.sync_screenshot_toolbar(backend);
                } else if keysym == keys::KEY_BackSpace || keysym == keys::KEY_Delete {
                    self.features.screenshot.undo_annotation();
                    self.sync_screenshot_annotation_overlay(backend, false);
                    self.sync_screenshot_toolbar(backend);
                } else if (ctrl && !alt && keysym == keys::KEY_Up)
                    || keysym == keys::KEY_plus
                    || keysym == keys::KEY_equal
                {
                    self.features.screenshot.increase_line_width();
                    self.sync_screenshot_annotation_style(backend);
                    self.sync_screenshot_annotation_overlay(backend, true);
                    self.sync_screenshot_toolbar(backend);
                } else if (ctrl && !alt && keysym == keys::KEY_Down) || keysym == keys::KEY_minus {
                    self.features.screenshot.decrease_line_width();
                    self.sync_screenshot_annotation_style(backend);
                    self.sync_screenshot_annotation_overlay(backend, true);
                    self.sync_screenshot_toolbar(backend);
                } else if keysym == keys::KEY_Left
                    || keysym == keys::KEY_Right
                    || keysym == keys::KEY_Up
                    || keysym == keys::KEY_Down
                {
                    let (dx, dy) = match keysym {
                        keys::KEY_Left => (-nudge, 0),
                        keys::KEY_Right => (nudge, 0),
                        keys::KEY_Up => (0, -nudge),
                        keys::KEY_Down => (0, nudge),
                        _ => (0, 0),
                    };
                    if alt {
                        if self
                            .features
                            .screenshot
                            .resize_crop_by(dx, dy, ctrl, self.s_w, self.s_h)
                        {
                            self.sync_screenshot_crop(backend, false);
                        }
                    } else {
                        self.features.screenshot.move_selection_within(
                            f64::from(dx),
                            f64::from(dy),
                            Rect::new(0, 0, self.s_w, self.s_h),
                        );
                        self.sync_screenshot_crop(backend, true);
                    }
                }
                // Other keys are consumed silently
            } else if keysym == keys::KEY_Return
                || keysym == keys::KEY_KP_Enter
                || keysym == keys::KEY_space
            {
                self.push_system_toast(
                    backend,
                    crate::backend::api::ToastNotification {
                        title: "\u{f030}  Pick a screenshot source".into(),
                        body:
                            "Hover a window and click, or drag a region, then Enter/Space to save"
                                .into(),
                        urgency: 1,
                        timeout_ms: 4000,
                        ..Default::default()
                    },
                );
            }
            return Ok(());
        }

        if self.features.expose_active {
            if self.features.expose_client_keys.decision.is_some() {
                return Ok(());
            }
            if self.expose_comparison_key(backend, keysym, clean_state, repeat) {
                return Ok(());
            }
            if keysym == keys::KEY_Tab
                && clean_state == Mods::CONTROL
                && self.expose_application_shortcut()
            {
                if !repeat {
                    let window = backend.compositor_expose_selected();
                    self.toggle_expose_application(backend, window);
                }
                return Ok(());
            }
            if repeat && keysym == keys::KEY_Escape {
                return Ok(());
            }
            if self.edit_expose_search(backend, keysym, clean_state) {
                return Ok(());
            }
            if self.expose_transfer_key(backend, keysym, clean_state, repeat)? {
                return Ok(());
            }
            if self.defer_expose_key(backend, keycode, keysym, repeat) {
                return Ok(());
            }
            if keysym == keys::KEY_Escape {
                return self.apply_expose_action(backend, expose_plan::plan_escape());
            }
            if keysym == keys::KEY_Left
                || keysym == keys::KEY_Right
                || keysym == keys::KEY_Up
                || keysym == keys::KEY_Down
            {
                let dir = match keysym {
                    keys::KEY_Left => ExposeNavDirection::Left,
                    keys::KEY_Right => ExposeNavDirection::Right,
                    keys::KEY_Up => ExposeNavDirection::Up,
                    _ => ExposeNavDirection::Down,
                };
                backend.compositor_expose_move(dir);
                return Ok(());
            }
            if keysym == keys::KEY_Home || keysym == keys::KEY_End {
                self.jump_expose_selection_edge(backend, keysym == keys::KEY_End);
                return Ok(());
            }
            if keysym == keys::KEY_Page_Up || keysym == keys::KEY_Page_Down {
                let direction = if keysym == keys::KEY_Page_Up { -1 } else { 1 };
                self.page_expose_selection(backend, direction);
                return Ok(());
            }
            if keysym == keys::KEY_Return || keysym == keys::KEY_KP_Enter {
                let hit = backend.compositor_expose_selected();
                if hit.is_none() && self.features.expose_client_keys.order.is_empty() {
                    return Ok(());
                }
                return self.apply_expose_action(backend, expose_plan::plan_click(hit));
            }
            // Key repeat can browse, but must not close newly highlighted cells.
            if repeat && matches!(keysym, keys::KEY_Delete | keys::KEY_BackSpace) {
                return Ok(());
            }
            if keysym == keys::KEY_Delete || keysym == keys::KEY_BackSpace {
                return self.close_expose_highlighted(backend);
            }
            // Fall through to normal keybinding dispatch so Alt+E can toggle off
        }

        if self.features.annotation_active {
            if keysym == keys::KEY_Escape {
                self.features.annotation_active = false;
                self.features.annotation_drawing = false;
                backend.compositor_set_annotation_mode(false);
                let _ = backend.key_ops().ungrab_keyboard();
                let _ = backend.input_ops().ungrab_pointer();
                return Ok(());
            }
            // Fall through to normal keybinding dispatch so Alt+Shift+A can toggle off
        }

        if self.features.overview.active {
            let overview_mods = clean_state
                & (Mods::SHIFT
                    | Mods::CONTROL
                    | Mods::ALT
                    | Mods::SUPER
                    | Mods::MOD2
                    | Mods::MOD3
                    | Mods::MOD5);

            // Tab / Shift+Tab / Alt+Tab / Alt+Shift+Tab → cycle forward / backward
            if keysym == keys::KEY_Tab && !overview_mods.contains(Mods::CONTROL) {
                let direction = if overview_mods.contains(Mods::SHIFT) {
                    -1
                } else {
                    1
                };
                if debug_keys {
                    info!(
                        "[overview] cycle via Tab keysym=0x{:x} mods=0x{:x} direction={}",
                        keysym,
                        overview_mods.bits(),
                        direction,
                    );
                }
                return self.cycle_overview(backend, &WMArgEnum::Int(direction));
            }
            // Arrows work while the opening modifiers are still held.
            if matches!(keysym, keys::KEY_Right | keys::KEY_Down)
                || (keysym == keys::KEY_j && overview_mods == Mods::ALT)
            {
                return self.cycle_overview(backend, &WMArgEnum::Int(1));
            }
            if matches!(keysym, keys::KEY_Left | keys::KEY_Up)
                || (keysym == keys::KEY_k && overview_mods == Mods::ALT)
            {
                return self.cycle_overview(backend, &WMArgEnum::Int(-1));
            }
            // Home / End jump to the first / last face (tags/expose twin).
            if keysym == keys::KEY_Home {
                return self.jump_overview_edge(backend, false);
            }
            if keysym == keys::KEY_End {
                return self.jump_overview_edge(backend, true);
            }
            // Page Up / Down step by the visible prism window (≤6 faces).
            if keysym == keys::KEY_Page_Up {
                return self.page_overview(backend, -1);
            }
            if keysym == keys::KEY_Page_Down {
                return self.page_overview(backend, 1);
            }
            // Alt+Ctrl+Tab / Enter / Space → confirm the selected window.
            // Holding the opener must not immediately confirm the mode it just
            // opened. Navigation above repeats; confirmation is a physical press.
            if matches!(keysym, keys::KEY_Return | keys::KEY_space)
                || (keysym == keys::KEY_Tab
                    && overview_mods.contains(Mods::ALT)
                    && overview_mods.contains(Mods::CONTROL))
            {
                if !repeat {
                    return self.toggle_overview(backend, &WMArgEnum::Int(0));
                }
                return Ok(());
            }
            // Escape → cancel (close overview, no focus change)
            if keysym == keys::KEY_Escape {
                self.close_overview(backend);
                return Ok(());
            }
            // Consume all other keys while overview is active
            return Ok(());
        }

        // Chord state machine. The leader sets `chord_armed_until` and grabs
        // the keyboard so the WM gets the next keypress regardless of focus.
        // The next key either matches a chord binding (dispatch + ungrab) or
        // falls through to normal handling (also ungrab).
        if let Some(chord) = self.chord_compiled.clone() {
            // A chord consists of deliberate physical presses, even when its
            // second-key action is repeatable. Holding the leader or another
            // key must neither extend the deadline nor consume the armed chord.
            // Leave expiry to maintenance/the next physical press as usual.
            if repeat && (self.chord_armed_until.is_some() || chord.leader == (clean_state, keysym))
            {
                return Ok(());
            }
            // Normally the maintenance deadline expires this first; retain
            // the check for an event delivered on the deadline itself.
            self.expire_chord(backend, std::time::Instant::now());

            if self.chord_armed_until.is_some() {
                // Let the user prepare the second key's modifiers without
                // consuming the sequence. The original deadline still applies;
                // neither modifier presses nor releases extend it.
                if (keys::KEY_Shift_L..=keys::KEY_Hyper_R).contains(&keysym)
                    || matches!(
                        keysym,
                        keys::KEY_Mode_switch
                            | keys::KEY_Num_Lock
                            | keys::KEY_ISO_Lock
                            | keys::KEY_ISO_Group_Latch
                            | keys::KEY_ISO_Group_Lock
                            | keys::KEY_ISO_Level2_Latch
                            | keys::KEY_ISO_Level3_Shift
                            | keys::KEY_ISO_Level3_Latch
                            | keys::KEY_ISO_Level3_Lock
                            | keys::KEY_ISO_Level5_Shift
                            | keys::KEY_ISO_Level5_Latch
                            | keys::KEY_ISO_Level5_Lock
                    )
                {
                    return Ok(());
                }
                // Find a matching second-key binding.
                let mut hit = None;
                for b in &chord.bindings {
                    if b.key_sym == keysym && (b.mask & key_mods) == clean_state {
                        hit = b.func_opt.map(|f| (f, b.arg.clone()));
                        break;
                    }
                }
                self.cancel_chord(backend);
                if let Some((func, arg)) = hit {
                    if let Err(e) = func(self, backend, &arg) {
                        error!("Error executing chord shortcut: {:?}", e);
                    }
                    return Ok(());
                }
                // Allow the leader itself to re-arm (Mod+Space then Mod+Space).
                if chord.leader == (clean_state, keysym) {
                    self.chord_armed_until = Some(std::time::Instant::now() + chord.timeout);
                    if let Some(root) = backend.root_window() {
                        let _ = backend.key_ops().grab_keyboard(root);
                    }
                    return Ok(());
                }
                // Otherwise fall through so the second key gets normal dispatch.
            } else if chord.leader == (clean_state, keysym) {
                // Arm the chord and capture next key.
                self.chord_armed_until = Some(std::time::Instant::now() + chord.timeout);
                if let Some(root) = backend.root_window() {
                    let _ = backend.key_ops().grab_keyboard(root);
                }
                if debug_keys {
                    info!("[chord] leader fired, armed for {:?}", chord.timeout);
                }
                return Ok(());
            }
        }

        // Find the first matching binding by immutable borrow; extract the
        // (Copy) fn pointer and clone only the matched arg instead of cloning
        // the whole key_bindings Vec on every keystroke.
        let found = self
            .key_bindings
            .iter()
            .find(|kc| keysym == kc.key_sym && (kc.mask & key_mods) == clean_state);
        let matched = found.is_some();
        let call = found.and_then(|kc| {
            if repeat && !kc.repeatable {
                return None;
            }
            if debug_keys {
                let func_name = kc.func_opt.map(Self::func_name).unwrap_or("<none>");
                info!(
                    "[key] matched keysym=0x{:x} mods=0x{:x} func={} arg={:?}",
                    keysym,
                    clean_state.bits(),
                    func_name,
                    kc.arg
                );
            }
            kc.func_opt.map(|func| (func, kc.arg.clone()))
        });
        if let Some((func, arg)) = call {
            let trace_binding = self.terminal_focus_trace.enabled()
                && std::ptr::fn_addr_eq(func, Self::togglescratchpad as WMFuncType);
            if trace_binding {
                self.trace_terminal_focus("scratchpad-binding", None, 0);
            }
            if let Err(e) = func(self, backend, &arg) {
                if trace_binding {
                    self.trace_terminal_focus("scratchpad-binding-error", None, 0);
                }
                error!("Error executing keyboard shortcut: {:?}", e);
            }
        } else if trace_terminal_chord {
            self.trace_terminal_focus("terminal-key-not-dispatched", None, u64::from(repeat));
        }

        if debug_keys && !matched {
            info!(
                "[key] no match keysym=0x{:x} mods=0x{:x}",
                keysym,
                clean_state.bits()
            );
        }
        Ok(())
    }

    pub(crate) fn is_native_screenshot(func: WMFuncType) -> bool {
        std::ptr::fn_addr_eq(func, Jwm::take_screenshot as WMFuncType)
            || std::ptr::fn_addr_eq(func, Jwm::take_screenshot_fullscreen as WMFuncType)
    }

    /// The dedicated volume/brightness/media keysyms that stay live on the
    /// lock screen. Exactly the set the default keybinding table maps to the
    /// media actions; every other key remains swallowed by the modal lock.
    pub(crate) fn lock_media_keysym(keysym: u32) -> bool {
        matches!(
            keysym,
            keys::KEY_XF86AudioRaiseVolume
                | keys::KEY_XF86AudioLowerVolume
                | keys::KEY_XF86AudioMute
                | keys::KEY_XF86AudioPlay
                | keys::KEY_XF86AudioPause
                | keys::KEY_XF86AudioNext
                | keys::KEY_XF86AudioPrev
                | keys::KEY_XF86AudioStop
                | keys::KEY_XF86MonBrightnessUp
                | keys::KEY_XF86MonBrightnessDown
        )
    }

    /// The actions a lock-screen media key may invoke: exactly the volume,
    /// brightness and media transport functions — never a spawn, a panel
    /// opener, or anything else a user happened to bind to those keysyms.
    pub(crate) fn lock_media_func(func: WMFuncType) -> bool {
        std::ptr::fn_addr_eq(func, Jwm::volume_adjust as WMFuncType)
            || std::ptr::fn_addr_eq(func, Jwm::volume_mute as WMFuncType)
            || std::ptr::fn_addr_eq(func, Jwm::brightness_adjust as WMFuncType)
            || std::ptr::fn_addr_eq(func, Jwm::media_play_pause as WMFuncType)
            || std::ptr::fn_addr_eq(func, Jwm::media_next as WMFuncType)
            || std::ptr::fn_addr_eq(func, Jwm::media_previous as WMFuncType)
            || std::ptr::fn_addr_eq(func, Jwm::media_stop as WMFuncType)
    }

    pub(crate) fn on_button_press_internal(
        &mut self,
        backend: &mut dyn Backend,
        target: crate::backend::api::HitTarget,
        state_bits: u16,
        detail_btn: u8,
        time: u32,
    ) -> Result<PointerPressDisposition, Box<dyn std::error::Error>> {
        // Nothing on a locked monitor is clickable. The shade is drawn by the
        // compositor and carries no input region of its own, so without this
        // a press over it would be delivered to whichever window happens to
        // be underneath — invisible, unfocusable, and about to receive a
        // click the user aimed at a blank screen. Ahead of every other
        // intercept: a capture or a region drag must not reach behind a shade
        // either.
        if !self.features.monitor_lock.is_empty() {
            let (x, y) = self.last_mouse_root;
            if self.point_is_locked(x, y) {
                return Ok(PointerPressDisposition::Consumed);
            }
        }

        // Recording source selection/adjustment intercept.
        if self.features.recording.selecting_region {
            if detail_btn == 1
                && self.recording_toolbar_press(
                    backend,
                    self.last_mouse_root.0,
                    self.last_mouse_root.1,
                )?
            {
                return Ok(PointerPressDisposition::Consumed);
            }
            let button = MouseButton::from_u8(detail_btn);
            if button == MouseButton::Left {
                let (x, y) = self.last_mouse_root;
                let xi = x.round() as i32;
                let yi = y.round() as i32;
                let double_click = self
                    .features
                    .capture
                    .note_recording_double_click(time, xi, yi);
                // Double-click inside an armed region starts recording (same
                // as Enter), so a picked window does not need a keyboard.
                if double_click
                    && self.features.recording.region.is_some()
                    && matches!(
                        self.features.recording.pointer_intent(xi, yi),
                        crate::jwm::features::recording::RecordingPointerIntent::Move
                    )
                {
                    self.features.capture.swallow_next_button_release();
                    self.finish_recording_region_interaction(backend)?;
                    return Ok(PointerPressDisposition::Consumed);
                }
                if self.features.capture.recording == CaptureTarget::Region {
                    self.features.recording.begin_region_drag(xi, yi);
                } else {
                    self.commit_recording_capture_target(backend, target);
                }
            } else if button == MouseButton::Middle {
                // Twin of Tab: cycle the capture target. Right-click still
                // cancels (below).
                self.features.capture.swallow_next_button_release();
                self.cycle_recording_capture_target(backend, false);
            } else {
                self.features.capture.swallow_next_button_release();
                self.cancel_recording_region_interaction(backend);
            }
            return Ok(PointerPressDisposition::Consumed);
        }

        // Screenshot region selection intercept
        if self.features.screenshot.active {
            let btn = MouseButton::from_u8(detail_btn);
            let (px, py) = self.last_mouse_root;

            // While a long screenshot samples, the pointer belongs to the
            // page being scrolled. On X11 an unfocused window's passive grab
            // hands its wheel and clicks to JWM first; consuming them meant
            // the page never scrolled. Replay them to the window instead.
            if self.features.screenshot.scrolling {
                return Ok(PointerPressDisposition::Replay);
            }

            // The left press owns a crop drag until its matching release.
            if self.features.screenshot.dragging_crop().is_some() && btn != MouseButton::Right {
                return Ok(PointerPressDisposition::Consumed);
            }

            // The wheel adjusts the stroke instead of cancelling the capture,
            // which is what every other annotation tool does with it — and
            // losing a half-annotated selection to a stray scroll was a nasty
            // way to find out otherwise.
            if self.features.screenshot.committed && matches!(btn, MouseButton::Other(4 | 5)) {
                self.features.capture.clear_confirm_double_click();
                self.features.capture.swallow_next_button_release();
                if btn == MouseButton::Other(4) {
                    self.features.screenshot.increase_line_width();
                } else {
                    self.features.screenshot.decrease_line_width();
                }
                self.sync_screenshot_annotation_style(backend);
                self.sync_screenshot_annotation_overlay(backend, true);
                self.sync_screenshot_toolbar(backend);
                return Ok(PointerPressDisposition::Consumed);
            }

            // The toolbar floats over the canvas, so a left press inside it is
            // the toolbar's — including a press in the padding between two
            // buttons, which must not start a stroke through the strip. Other
            // buttons deliberately fall through, so right-click still cancels
            // the capture wherever the pointer happens to be.
            if btn == MouseButton::Left
                && self.features.screenshot.committed
                && self.screenshot_toolbar_contains(px, py)
            {
                self.features.capture.clear_confirm_double_click();
                self.features.capture.swallow_next_button_release();
                if let Some(command) = self
                    .screenshot_toolbar_hit(px, py)
                    .and_then(|index| self.features.screenshot.toolbar_command(index))
                {
                    self.apply_screenshot_toolbar_command(backend, command);
                }
                return Ok(PointerPressDisposition::Consumed);
            }

            if btn == MouseButton::Left && self.features.screenshot.committed {
                let xi = px.round() as i32;
                let yi = py.round() as i32;
                let outside = self
                    .features
                    .screenshot
                    .get_selection_rect()
                    .is_none_or(|rect| !rect.contains_point(xi, yi));
                // The default selection mode supports double-clicking the crop.
                // Explicit annotation tools keep their canvas gestures; the veil
                // remains a confirmation surface regardless of the active tool.
                if outside || self.features.screenshot.tool == ScreenshotTool::Select {
                    self.features.screenshot.begin_crop_edit(xi, yi);
                    self.sync_screenshot_editor_cursor(backend, (px, py));
                    self.features
                        .capture
                        .screenshot_confirm_press(time, xi, yi, outside);
                    self.features.capture.swallow_next_button_release();
                    return Ok(PointerPressDisposition::Consumed);
                }
                // Ink clicks and veil clicks are distinct gestures, even
                // when both land within the double-click slop at a crop edge.
                self.features.capture.clear_confirm_double_click();
                let (x, y) = (px, py);
                self.features
                    .screenshot
                    .begin_annotation(x as f32, y as f32);
                if matches!(
                    self.features.screenshot.tool,
                    ScreenshotTool::Pencil | ScreenshotTool::Marker
                ) && backend.has_compositor()
                {
                    let ink = if self.features.screenshot.tool == ScreenshotTool::Marker {
                        marker_ink(self.features.screenshot.color)
                    } else {
                        self.features.screenshot.color
                    };
                    Self::emit_screenshot_polyline(
                        backend,
                        ink,
                        self.features.screenshot.stroke_width(),
                        &[(x as f32, y as f32), (x as f32, y as f32)],
                    );
                    backend.compositor_force_full_redraw();
                } else if self.features.screenshot.tool.is_click_placed() {
                    // A click-placed mark is finished the moment it lands, so
                    // the overlay and the toolbar have to catch up now rather
                    // than on a motion that may never come.
                    self.sync_screenshot_annotation_overlay(backend, true);
                    self.sync_screenshot_toolbar(backend);
                }
            } else if btn == MouseButton::Left
                && self.features.capture.screenshot != CaptureTarget::Region
            {
                self.commit_screenshot_capture_target(backend, target);
            } else if btn == MouseButton::Left {
                self.features
                    .screenshot
                    .begin_drag(self.last_mouse_root.0, self.last_mouse_root.1);
                // Immediately show a 1x1 preview to avoid animation delay
                if backend.has_compositor() {
                    let (x, y) = self.last_mouse_root;
                    backend.compositor_set_snap_preview(Some((x as f32, y as f32, 1.0, 1.0)));
                    backend.compositor_force_full_redraw();
                }
            } else if btn == MouseButton::Middle {
                // Twin of Tab: cycle region/window/monitor/desktop. Right-
                // click (and any other non-left) still cancels without
                // leaking the release.
                self.features.capture.swallow_next_button_release();
                self.cycle_screenshot_capture_target(backend, false);
            } else {
                // Right-click or other button → cancel without leaking the release.
                self.features.capture.swallow_next_button_release();
                self.cancel_screenshot_select(backend);
            }
            return Ok(PointerPressDisposition::Consumed);
        }

        // Only a left press on a cell can start a transfer. Keep the
        // existing middle-click close, wheel navigation and scrim dismissal.
        if self.features.expose_active {
            let (x, y) = self.last_mouse_root;
            let point = [x as f32, y as f32];
            if self.intercept_expose_press(backend, detail_btn, point) {
                return Ok(PointerPressDisposition::Consumed);
            }
            if detail_btn == 1
                && self.clean_mask(backend, state_bits) == Mods::SHIFT
                && let Some(hit) = backend.compositor_expose_click(point[0], point[1])
            {
                self.start_expose_compare_press(hit);
                return Ok(PointerPressDisposition::Consumed);
            }
            match expose_plan::expose_press(detail_btn) {
                expose_plan::ExposePress::Close => {
                    let (rx, ry) = self.last_mouse_root;
                    let hit = backend.compositor_expose_click(rx as f32, ry as f32);
                    return self
                        .close_expose_clicked(backend, hit)
                        .map(|()| PointerPressDisposition::Consumed);
                }
                expose_plan::ExposePress::Browse(dir) => {
                    backend.compositor_expose_move(dir);
                    return Ok(PointerPressDisposition::Consumed);
                }
                expose_plan::ExposePress::Inert => return Ok(PointerPressDisposition::Consumed),
                expose_plan::ExposePress::Commit => {
                    let (rx, ry) = self.last_mouse_root;
                    let hit = backend.compositor_expose_click(rx as f32, ry as f32);
                    if detail_btn == 1
                        && hit.is_some()
                        && self.clean_mask(backend, state_bits) == Mods::CONTROL
                    {
                        self.toggle_expose_application(backend, hit);
                        return Ok(PointerPressDisposition::Consumed);
                    }
                    if detail_btn == 1
                        && let Some(window) = hit
                        && self.start_expose_press(backend, window, point)
                    {
                        return Ok(PointerPressDisposition::Consumed);
                    }
                    return self
                        .apply_expose_action(backend, expose_plan::plan_click(hit))
                        .map(|()| PointerPressDisposition::Consumed);
                }
            }
        }

        // Overview cube: vertical / horizontal wheel cycles faces like
        // Tab / Shift+Tab (and Left/Right).
        if self.features.overview.active {
            let button = MouseButton::from_u8(detail_btn);
            match button {
                MouseButton::Other(4) | MouseButton::Other(6) => {
                    self.features.capture.swallow_next_button_release();
                    return self
                        .cycle_overview(backend, &WMArgEnum::Int(-1))
                        .map(|()| PointerPressDisposition::Consumed);
                }
                MouseButton::Other(5) | MouseButton::Other(7) => {
                    self.features.capture.swallow_next_button_release();
                    return self
                        .cycle_overview(backend, &WMArgEnum::Int(1))
                        .map(|()| PointerPressDisposition::Consumed);
                }
                _ => {}
            }
        }

        // A click on a toast card dismisses it; a left click on an action
        // button additionally invokes the action against the notification
        // record. The click is swallowed here — before any window dispatch —
        // so it is never replayed to the client underneath the card, nor
        // resolved against the tab-strip cell the card is docked over.
        let press = toast_press(MouseButton::from_u8(detail_btn));
        if press != ToastPress::Ignored {
            let (rx, ry) = self.last_mouse_root;
            match backend.compositor_click_toast(rx as f32, ry as f32) {
                crate::backend::api::ToastClick::Miss => {}
                crate::backend::api::ToastClick::Dismissed => {
                    // Pair the press with its release so X11 clients under the
                    // card never see a stuck button (Wayland latches at the
                    // compositor; screenshot wheel uses the same one-shot).
                    self.features.capture.swallow_next_button_release();
                    return Ok(PointerPressDisposition::Consumed);
                }
                crate::backend::api::ToastClick::Action {
                    notification_id,
                    action_key,
                } => {
                    // A muted replacement updates the history while the old
                    // card can still be on screen. Even a reused action key
                    // cannot authorize that unseen update from the old card.
                    if press == ToastPress::Activate
                        && self
                            .features
                            .notifications
                            .get(notification_id)
                            .is_some_and(|record| !record.suppressed)
                    {
                        self.dispatch_notification_action(backend, notification_id, &action_key);
                    }
                    self.features.capture.swallow_next_button_release();
                    return Ok(PointerPressDisposition::Consumed);
                }
            }
        }

        let mut click_type = WMClickType::ClickRootWin;
        let clicked_win: Option<crate::backend::common_define::WindowId> = match target {
            HitTarget::Surface(wid) => Some(wid),
            HitTarget::Background { .. } => None,
        };
        let clicked_a_managed_window = clicked_win
            .filter(|&wid| Some(wid) != backend.root_window())
            .and_then(|wid| self.wintoclient(wid))
            .is_some();
        // X11 wheel events arrive as buttons 4–7. Scrolling over the
        // reserved tab strip is not a tab click or a request to move focus
        // to that output. A client covering the strip keeps its scroll.
        if !clicked_a_managed_window
            && matches!(detail_btn, 4..=7)
            && self
                .window_tab_at(self.last_mouse_root.0, self.last_mouse_root.1)
                .is_some()
        {
            return Ok(PointerPressDisposition::Consumed);
        }

        let target_mon_key = self.target_to_monitor(
            backend,
            target,
            (self.last_mouse_root.0 as i32, self.last_mouse_root.1 as i32),
        );
        if target_mon_key != self.state.sel_mon {
            if let Some(cur) = self.get_selected_client_key() {
                self.unfocus_client(backend, cur, true)?;
            }
            self.state.sel_mon = target_mon_key;
            self.focus(backend, None)?;
        }
        // A click on a monitor's tab bar picks that window. The strip is space
        // the layout reserved, so nothing tiled can be under it; a floating
        // window that happens to cover it still keeps its own clicks.
        if !clicked_a_managed_window {
            // Like globe admission and capture selection, tab hit-testing
            // belongs to this press, even if QueryPointer has advanced.
            let (x, y) = self.last_mouse_root;
            if MouseButton::from_u8(detail_btn) == MouseButton::Middle {
                // Middle-click closes the window the cell stands for.
                if self.close_window_tab(backend, x, y)? {
                    return Ok(PointerPressDisposition::Consumed);
                }
            } else if self.click_window_tab(backend, x, y)? {
                // A left press also arms a reorder drag, committed by the
                // release if the pointer crosses the drag threshold; any
                // other button stays a plain focus click.
                if MouseButton::from_u8(detail_btn) == MouseButton::Left {
                    self.arm_window_tab_drag(x, y);
                }
                return Ok(PointerPressDisposition::Consumed);
            }
        }

        let mut is_client_click = false;
        let mut clicked_client_key: Option<ClientKey> = None;
        if let Some(wid) = clicked_win {
            if Some(wid) != backend.root_window() {
                if let Some(client_key) = self.wintoclient(wid) {
                    is_client_click = true;
                    clicked_client_key = Some(client_key);
                    self.focus(backend, Some(client_key))?;
                    // Invalidate stacking cache so restack always applies the
                    // new z-order when clicking a partially-obscured window.
                    if let Some(mon_key) = self.state.sel_mon {
                        self.last_stacking.remove(mon_key);
                    }
                    let _ = self.restack(backend, self.state.sel_mon);
                    click_type = WMClickType::ClickClientWin;
                }
            }
        }

        let event_mask = self.clean_mask(backend, state_bits);
        let mouse_button = MouseButton::from_u8(detail_btn);

        let mut handled_by_wm = false;
        for config in CONFIG.load().get_buttons().iter() {
            let kc_mask = config.mask
                & (Mods::SHIFT
                    | Mods::CONTROL
                    | Mods::ALT
                    | Mods::SUPER
                    | Mods::MOD2
                    | Mods::MOD3
                    | Mods::MOD5);
            if config.click_type == click_type
                && config.func.is_some()
                && config.button == mouse_button
                && kc_mask == event_mask
            {
                handled_by_wm = true;
                if let Some(ref func) = config.func {
                    if Self::debug_drag_enabled()
                        && event_mask.contains(Mods::CONTROL)
                        && mouse_button == MouseButton::Left
                        && is_client_click
                    {
                        let (px, py) = backend
                            .input_ops()
                            .get_pointer_position()
                            .unwrap_or((self.last_mouse_root.0, self.last_mouse_root.1));

                        let (win, geom) = clicked_client_key
                            .and_then(|ck| {
                                self.state
                                    .clients
                                    .get(ck)
                                    .map(|c| (c.win, c.geometry.clone()))
                            })
                            .map(|(w, g)| (Some(w), Some(g)))
                            .unwrap_or((clicked_win, None));

                        let func_name = Self::func_name(*func);
                        info!(
                            "[drag] Ctrl+Left ButtonPress: click_type={:?} win={:?} client={:?} func={} mods=0x{:x} pointer=({:.1},{:.1}) geom={:?}",
                            click_type,
                            win,
                            clicked_client_key,
                            func_name,
                            event_mask.bits(),
                            px,
                            py,
                            geom
                        );
                    }
                    let _ = func(self, backend, &config.arg);
                }
                break;
            }
        }

        if !handled_by_wm && matches!(target, HitTarget::Background { .. }) && event_mask.is_empty()
        {
            self.try_wallpaper_press(backend, detail_btn);
        }

        Ok(if is_client_click && !handled_by_wm {
            PointerPressDisposition::Replay
        } else {
            PointerPressDisposition::Consumed
        })
    }

    pub(crate) fn on_motion_notify_internal(
        &mut self,
        backend: &mut dyn Backend,
        window: Option<WindowId>,
        root_x: i32,
        root_y: i32,
        _time: u32,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // A left press on a tab cell turns into a reorder drag once the
        // pointer crosses the drag threshold; the release commits the new
        // slot. No live preview — the commit is a single arrange. Ahead of
        // the focus guard below: the guard exists to keep pointer motion
        // from moving focus for a moment after a keyboard focus change or a
        // new map, and a drag started inside that moment is not a focus
        // change — held behind it, a quick flick would silently stay a click.
        if let Some(drag) = self.tab_drag.as_mut() {
            if !drag.activated {
                let thr = CONFIG.load().drag_threshold_px() as f64;
                let (dx, dy) = (
                    root_x as f64 - drag.start_root.0,
                    root_y as f64 - drag.start_root.1,
                );
                if dx * dx + dy * dy >= thr * thr {
                    drag.activated = true;
                }
            }
        }

        // 1. 如果因为键盘操作等原因暂时阻塞了鼠标聚焦，直接返回
        if self.mouse_focus_blocked() {
            return Ok(());
        }

        // 3. 更新当前鼠标所在的显示器状态
        let new_monitor_key = self.recttomon(backend, root_x as i32, root_y as i32);
        if new_monitor_key != self.state.motion_mon {
            // Motion that crosses onto a window of the new monitor focuses
            // that window as part of the switch, as its enter would. Going
            // through the monitor's last window first handed it the keyboard
            // for an instant and cleared its urgent flag.
            let target = window
                .and_then(|window| self.wintoclient(window))
                .filter(|&key| {
                    self.state.clients.get(key).and_then(|client| client.mon) == new_monitor_key
                });
            // The first motion (also after a layout reset) can already be
            // on the selected monitor. A redundant root focus in the middle
            // of a text-input session cancels the current composition.
            if new_monitor_key != self.state.sel_mon {
                self.switch_monitor_focusing(backend, new_monitor_key, target)?;
            } else if target.is_some() && target != self.get_selected_client_key() {
                self.focus(backend, target)?;
            }
        }
        self.state.motion_mon = new_monitor_key;

        Ok(())
    }

    pub(crate) fn on_configure_request_internal(
        &mut self,
        backend: &mut dyn Backend,
        window: WindowId,
        mask_bits: u16,
        changes: WindowChanges,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if let Some(client_key) = self.wintoclient(window) {
            return self
                .handle_regular_configure_request_params(backend, client_key, mask_bits, changes);
        }

        self.handle_unmanaged_configure_request_params(backend, window, mask_bits, changes)
    }

    pub(crate) fn guard_snap_restore(&mut self, key: ClientKey, restore: Rect) {
        let now = std::time::Instant::now();
        self.snap_restore_guards
            .retain(|key, guard| guard.expires > now && self.state.clients.contains_key(*key));
        if let Some(client) = self.state.clients.get(key) {
            let g = &client.geometry;
            self.snap_restore_guards.insert(
                key,
                SnapRestoreGuard {
                    restore,
                    target: Rect::new(g.x, g.y, g.w, g.h),
                    expires: now + std::time::Duration::from_secs(2),
                },
            );
        }
    }

    fn stale_snap_restore(&mut self, key: ClientKey, mask: u16, req: &WindowChanges) -> bool {
        let Some(guard) = self.snap_restore_guards.get(&key).copied() else {
            return false;
        };
        let current = self.state.clients.get(key).map(|c| {
            let g = &c.geometry;
            (
                Rect::new(g.x, g.y, g.w, g.h),
                c.state.is_floating
                    && !c.state.is_maximize_realized()
                    && !c.state.is_fullscreen
                    && !c.state.is_pip
                    && !c.state.is_hidden,
            )
        });
        if guard.expires <= std::time::Instant::now()
            || !current.is_some_and(|(r, eligible)| eligible && r == guard.target)
            || self.drag_ctl.is_some_and(|ctl| ctl.client == key)
        {
            self.snap_restore_guards.remove(&key);
            return false;
        }
        let mask = ConfigWindowBits::from_bits_truncate(mask);
        let mut old_size = false;
        for (bit, value, restore, target) in [
            (
                ConfigWindowBits::WIDTH,
                req.width,
                guard.restore.w,
                guard.target.w,
            ),
            (
                ConfigWindowBits::HEIGHT,
                req.height,
                guard.restore.h,
                guard.target.h,
            ),
        ] {
            if mask.contains(bit)
                && let Some(value) = value
            {
                let value = bounded_configure_dimension(value);
                if value != restore && value != target {
                    self.snap_restore_guards.remove(&key);
                    return false;
                }
                old_size |= value == restore && restore != target;
            }
        }
        old_size
    }

    pub(crate) fn handle_regular_configure_request_params(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
        mask_bits: u16,
        req: WindowChanges,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if self.stale_snap_restore(client_key, mask_bits, &req) {
            return self.configure_client(backend, client_key);
        }
        // A managed fullscreen rectangle and its pre-fullscreen `old_*`
        // return slot are WM-owned.  Fullscreen temporarily forces the client
        // into the floating group, so letting the ordinary floating branch
        // below consume a ConfigureRequest would both move/resize the live
        // fullscreen window and overwrite that return slot.  This is even
        // more dangerous while minimized: the live x is JWM's off-screen
        // parking coordinate, which could then become the fullscreen exit
        // target.
        //
        // ICCCM requires a WM that rejects requested geometry to report the
        // authoritative geometry back to the client.  `configure_client`
        // performs that response for both X11 transports.  Do it before the
        // border request or any current/old geometry field can be mutated.
        if self
            .state
            .clients
            .get(client_key)
            .is_some_and(|client| client.state.is_fullscreen)
        {
            return self.configure_client(backend, client_key);
        }

        // A realized maximize owns the maximized axes the same way: the
        // client may still move or resize along a free axis, but the bits of
        // the maximized axes are dropped. A request left with no geometry at
        // all (including a border-only one, which would change the maximized
        // outer size) is refused with the authoritative reply before any
        // border, live or old_* field changes.
        let realized_axes = self
            .state
            .clients
            .get(client_key)
            .filter(|client| client.state.is_maximize_realized())
            .map(|client| client.state.maximized_axes());
        let mask_bits = match realized_axes {
            Some(axes) => {
                let mask_bits = strip_maximized_configure_bits(mask_bits, axes);
                if !has_configure_geometry_bits(mask_bits) {
                    return self.configure_client(backend, client_key);
                }
                mask_bits
            }
            None => mask_bits,
        };
        // The work-area clamps below leave these coordinates alone.
        let (keep_x, keep_y) = realized_axes.map_or((false, false), |axes| (axes.horz, axes.vert));

        let mask = ConfigWindowBits::from_bits_truncate(mask_bits);

        let (win, is_dock, no_decorations) = self
            .state
            .clients
            .get(client_key)
            .map(|client| {
                (
                    client.win,
                    client.state.is_dock,
                    client.state.no_decorations,
                )
            })
            .ok_or("Client not found")?;
        let window_types = backend.property_ops().get_window_types(win);
        let is_popup = RuleMatcher::types_are_popup_like(&window_types);
        let wm_owns_border =
            no_decorations || is_popup || RuleMatcher::is_structurally_borderless(&window_types);

        if is_dock {
            if let Some(client) = self.state.clients.get(client_key) {
                info!(
                    "[dock_configure_request] win={:?} mask=0x{:x} req={:?} current={}x{}+{}+{}",
                    client.win,
                    mask_bits,
                    req,
                    client.geometry.w,
                    client.geometry.h,
                    client.geometry.x,
                    client.geometry.y
                );
                // Dock geometry is WM-owned. Reapply the authoritative rectangle
                // and acknowledge even a rejected/no-op request: the X server
                // emits no real ConfigureNotify when geometry stays unchanged,
                // leaving GTK's outstanding resize and frame clock frozen.
                // `configure` sends one synthetic reply on both X11 backends.
                backend.window_ops().configure(
                    client.win,
                    client.geometry.x,
                    client.geometry.y,
                    client.geometry.w as u32,
                    client.geometry.h as u32,
                    client.geometry.border_w.max(0) as u32,
                )?;
            }
            return Ok(());
        }

        if mask.contains(ConfigWindowBits::BORDER_WIDTH) {
            if let Some(border) = req.border_width {
                if !wm_owns_border {
                    if let Some(client) = self.state.clients.get_mut(client_key) {
                        client.geometry.border_w = bounded_configure_border(border);
                    }
                }
            }
        }

        let (is_floating, mon_key_opt) = if let Some(client) = self.state.clients.get(client_key) {
            (client.state.is_floating, client.mon)
        } else {
            return Err("Client not found".into());
        };

        if is_floating {
            let (mx, my, mw, mh) = if let Some(mon_key) = mon_key_opt {
                let monitor = self
                    .state
                    .monitors
                    .get(mon_key)
                    .ok_or("Monitor not found")?;
                (
                    monitor.geometry.m_x,
                    monitor.geometry.m_y,
                    monitor.geometry.m_w,
                    monitor.geometry.m_h,
                )
            } else {
                return Err("Client has no monitor assigned".into());
            };

            // A toolkit can acknowledge an unmaximize with its existing size.
            // A composited border is painted outside the client, so repeating
            // that size must not re-clamp the content origin as an outer one.
            // Only an unchanged, already visible ordinary frame qualifies.
            let size_bits = ConfigWindowBits::WIDTH | ConfigWindowBits::HEIGHT;
            let geometry_bits = size_bits | ConfigWindowBits::X | ConfigWindowBits::Y;
            let unchanged_visible = backend.has_compositor()
                && !is_popup
                && realized_axes.is_none()
                && mask.intersects(size_bits)
                && (mask & !geometry_bits).is_empty()
                && self.is_client_visible_by_key(client_key)
                && self.state.clients.get(client_key).is_some_and(|client| {
                    let g = &client.geometry;
                    let same = (!mask.contains(ConfigWindowBits::X) || req.x == Some(g.x))
                        && (!mask.contains(ConfigWindowBits::Y) || req.y == Some(g.y))
                        && (!mask.contains(ConfigWindowBits::WIDTH)
                            || req.width == u32::try_from(g.w).ok())
                        && (!mask.contains(ConfigWindowBits::HEIGHT)
                            || req.height == u32::try_from(g.h).ok());
                    let Some(work) = mon_key_opt.and_then(|mon| self.monitor_work_area(mon)) else {
                        return false;
                    };
                    let border = i64::from(g.border_w.max(0));
                    same && !client.state.is_pip
                        && !client.state.is_hidden
                        && g.hidden_x.is_none()
                        && i64::from(g.x) - border >= i64::from(work.x)
                        && i64::from(g.y) - border >= i64::from(work.y)
                        && i64::from(g.x) + i64::from(g.w) + border
                            <= i64::from(work.x) + i64::from(work.w)
                        && i64::from(g.y) + i64::from(g.h) + border
                            <= i64::from(work.y) + i64::from(work.h)
                });
            if unchanged_visible {
                return self.configure_client(backend, client_key);
            }

            // A floating client on an unviewed tag or in the Dock is parked
            // off-screen but stays mapped. Apply the request to the rectangle
            // it will be restored to instead of its parking coordinate, then
            // park it again at both exits below: neither the clamp nor a real
            // configure may bring a window the policy calls hidden back on
            // screen, where it would cover the viewed tag and take input.
            // Nothing between here and those exits returns early.
            let parked_old = self.unpark_for_configure(client_key);

            let mut popup_apply: Option<WindowId> = None;
            let mut popup_clamp_request: Option<(i32, i32, i32, i32)> = None;
            let mut popup_is_dialog = false;

            let mut clamp_request: Option<(i32, i32, i32, i32)> = None;

            if let Some(client) = self.state.clients.get_mut(client_key) {
                if mask.contains(ConfigWindowBits::X) {
                    if let Some(x) = req.x {
                        client.geometry.old_x = client.geometry.x;
                        // ConfigureRequest coordinates for a managed top-level
                        // X11 window are relative to its parent (the root), so
                        // they are already in global desktop coordinates.
                        client.geometry.x = x;
                    }
                }
                if mask.contains(ConfigWindowBits::Y) {
                    if let Some(y) = req.y {
                        client.geometry.old_y = client.geometry.y;
                        client.geometry.y = y;
                    }
                }
                if mask.contains(ConfigWindowBits::WIDTH) {
                    if let Some(w) = req.width {
                        client.geometry.old_w = client.geometry.w;
                        client.geometry.w = bounded_configure_dimension(w);
                    }
                }
                if mask.contains(ConfigWindowBits::HEIGHT) {
                    if let Some(h) = req.height {
                        client.geometry.old_h = client.geometry.h;
                        client.geometry.h = bounded_configure_dimension(h);
                    }
                }

                // Defer workarea clamping until after we release the mutable borrow.
                // Skip clamping for windows that cover the full monitor (e.g.
                // screenshot overlays that intentionally span strut areas).
                let covers_monitor = crate::jwm::geometry::GeometryConstraints::covers_full_monitor(
                    &Rect::new(
                        client.geometry.x,
                        client.geometry.y,
                        client.total_width(),
                        client.total_height(),
                    ),
                    &Rect::new(mx, my, mw, mh),
                );
                if client.state.is_floating && !client.state.is_fullscreen && !covers_monitor {
                    clamp_request = Some((
                        client.geometry.x,
                        client.geometry.y,
                        client.total_width(),
                        client.total_height(),
                    ));
                }

                if is_popup {
                    let types = backend.property_ops().get_window_types(client.win);
                    let should_clamp = types.contains(&WindowType::Notification)
                        || types.contains(&WindowType::Dialog);
                    popup_is_dialog = types.contains(&WindowType::Dialog);

                    if should_clamp {
                        popup_clamp_request = Some((
                            client.geometry.x,
                            client.geometry.y,
                            client.total_width(),
                            client.total_height(),
                        ));
                    }
                    popup_apply = Some(client.win);
                }
            }

            // Popup-like windows: apply workarea clamp for Dialog/Notification, then commit.
            if let Some(win) = popup_apply {
                if let (Some(mon_key), Some((x, y, total_w, total_h))) =
                    (mon_key_opt, popup_clamp_request)
                {
                    let mut clamp = self
                        .monitor_work_area(mon_key)
                        .unwrap_or(Rect::new(mx, my, mw, mh));

                    // For transient dialogs, intersect with parent bounds to avoid jumping
                    // across tiled columns.
                    if popup_is_dialog {
                        if let Some(parent_key) = self.parent_client_of(backend, client_key) {
                            if let Some(parent) = self.state.clients.get(parent_key) {
                                let parent_rect = Rect::new(
                                    parent.geometry.x,
                                    parent.geometry.y,
                                    parent.total_width(),
                                    parent.total_height(),
                                );

                                let left = i64::from(clamp.x.max(parent_rect.x));
                                let top = i64::from(clamp.y.max(parent_rect.y));
                                let right = (i64::from(clamp.x) + i64::from(clamp.w))
                                    .min(i64::from(parent_rect.x) + i64::from(parent_rect.w));
                                let bottom = (i64::from(clamp.y) + i64::from(clamp.h))
                                    .min(i64::from(parent_rect.y) + i64::from(parent_rect.h));
                                let w = (right - left).clamp(0, i64::from(i32::MAX)) as i32;
                                let h = (bottom - top).clamp(0, i64::from(i32::MAX)) as i32;
                                if w > 0 && h > 0 {
                                    clamp = Rect::new(left as i32, top as i32, w, h);
                                }
                            }
                        }
                    }

                    let clamped_x = clamp_configure_axis(x, total_w, clamp.x, clamp.w);
                    let clamped_y = clamp_configure_axis(y, total_h, clamp.y, clamp.h);

                    if let Some(client) = self.state.clients.get_mut(client_key) {
                        // A maximized axis already fills the work area, and
                        // its request bits were dropped above. A transient
                        // parent shorter (or narrower) than that is a clamp
                        // it cannot fit, which answers with the parent's
                        // origin — moving the filled axis off the work area
                        // while its extent stays full.
                        if !keep_x {
                            client.geometry.x = clamped_x;
                        }
                        if !keep_y {
                            client.geometry.y = clamped_y;
                        }
                    }
                }
                self.sync_maximize_restore_after_configure(client_key);
                if let Some(old) = parked_old {
                    return self.repark_after_configure(backend, client_key, old);
                }

                if let Some(client) = self.state.clients.get(client_key) {
                    let border_width = if backend.has_compositor() {
                        0
                    } else {
                        client.geometry.border_w.max(0) as u32
                    };
                    let changes = WindowChanges {
                        x: Some(client.geometry.x),
                        y: Some(client.geometry.y),
                        width: Some(client.geometry.w as u32),
                        height: Some(client.geometry.h as u32),
                        border_width: Some(border_width),
                        ..Default::default()
                    };
                    backend.window_ops().apply_window_changes(win, changes)?;
                }

                return Ok(());
            }

            // Clamp floating (non-fullscreen) windows to the monitor workarea so they don't end
            // up under dock/statusbar reserved space.
            if let (Some(mon_key), Some((x, y, total_w, total_h))) = (mon_key_opt, clamp_request) {
                let clamp = self
                    .monitor_work_area(mon_key)
                    .unwrap_or(Rect::new(mx, my, mw, mh));

                let clamped_x = clamp_configure_axis(x, total_w, clamp.x, clamp.w);
                let clamped_y = clamp_configure_axis(y, total_h, clamp.y, clamp.h);

                if let Some(client) = self.state.clients.get_mut(client_key) {
                    if client.state.is_floating && !client.state.is_fullscreen {
                        // As in the popup clamp: a maximized axis is
                        // WM-owned. Here it already spans exactly the work
                        // area, so this only keeps the two clamps alike.
                        if !keep_x {
                            client.geometry.x = clamped_x;
                        }
                        if !keep_y {
                            client.geometry.y = clamped_y;
                        }
                    }
                }
            }
            self.sync_maximize_restore_after_configure(client_key);
            if let Some(old) = parked_old {
                return self.repark_after_configure(backend, client_key, old);
            }

            if mask.contains(ConfigWindowBits::X | ConfigWindowBits::Y)
                && !mask.contains(ConfigWindowBits::WIDTH | ConfigWindowBits::HEIGHT)
            {
                self.configure_client(backend, client_key)?;
            }

            if self.is_client_visible_by_key(client_key) {
                if let Some(client) = self.state.clients.get(client_key) {
                    let border_width = if backend.has_compositor() {
                        0
                    } else {
                        client.geometry.border_w.max(0) as u32
                    };
                    let changes = WindowChanges {
                        x: Some(client.geometry.x),
                        y: Some(client.geometry.y),
                        width: Some(client.geometry.w as u32),
                        height: Some(client.geometry.h as u32),
                        border_width: Some(border_width),
                        ..Default::default()
                    };
                    backend
                        .window_ops()
                        .apply_window_changes(client.win, changes)?;
                }
            }
        } else {
            self.configure_client(backend, client_key)?;
        }

        Ok(())
    }

    /// Swap a parked floating client's live geometry for the visible
    /// rectangle `show_client` would restore, so a ConfigureRequest is
    /// applied to and clamped as that rectangle rather than the off-screen
    /// parking coordinate. Returns the `old_*` rectangle to hand back to
    /// [`Self::repark_after_configure`], which must follow before the
    /// request is answered.
    ///
    /// `None` when the client is visible or was never parked. An unmapped
    /// swallowed parent keeps its visible geometry, so configuring it as
    /// before cannot expose anything.
    fn unpark_for_configure(&mut self, client_key: ClientKey) -> Option<Rect> {
        if self.is_client_visible_by_key(client_key) {
            return None;
        }
        let desktop_left = self.desktop_left_edge();
        let (monitor, plan) = self.state.clients.get(client_key).map(|client| {
            (
                client.mon,
                plan_hidden_restore(&client.geometry, desktop_left),
            )
        })?;
        // Same fallback as `show_client`, so the rectangle the request edits
        // is exactly the one a later reveal would have used.
        let legacy_fallback_x = match plan? {
            HiddenRestore::LegacyFallback => monitor
                .and_then(|monitor| self.monitor_work_area(monitor))
                .map_or(desktop_left, |area| area.x),
            HiddenRestore::Slot(_) | HiddenRestore::OldX => desktop_left,
        };
        let client = self.state.clients.get_mut(client_key)?;
        let old = Rect::new(
            client.geometry.old_x,
            client.geometry.old_y,
            client.geometry.old_w,
            client.geometry.old_h,
        );
        restore_hidden_geometry(&mut client.geometry, desktop_left, legacy_fallback_x)?;
        Some(old)
    }

    /// Park a client again after [`Self::unpark_for_configure`]. The
    /// configured rectangle becomes the restore slot, the live x goes back
    /// off-screen (recomputed, since the request may have widened the
    /// window), `old_*` gets its previous value back rather than the parking
    /// coordinate, and the client is answered with its parked geometry.
    fn repark_after_configure(
        &mut self,
        backend: &mut dyn Backend,
        client_key: ClientKey,
        old: Rect,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let desktop_left = self.desktop_left_edge();
        if let Some(client) = self.state.clients.get_mut(client_key) {
            let restore = Rect::new(
                client.geometry.x,
                client.geometry.y,
                client.geometry.w,
                client.geometry.h,
            );
            let hidden_x = hidden_x_left_of_desktop(desktop_left, client.total_width());
            client.geometry.hidden_restore_rect = Some(restore);
            client.geometry.hidden_x = Some(hidden_x);
            client.geometry.x = hidden_x;
            client.geometry.old_x = old.x;
            client.geometry.old_y = old.y;
            client.geometry.old_w = old.w;
            client.geometry.old_h = old.h;
        }
        self.configure_client(backend, client_key)
    }

    /// After a ConfigureRequest moved or resized a realized maximized client
    /// along its free axes (the maximized axes were stripped from the mask),
    /// carry the accepted free-axis position and size into the restore rect,
    /// and into the resting `floating_*` slot unless maximize promoted the
    /// client out of the layout. Unmaximizing later then keeps what the
    /// client asked for on those axes.
    fn sync_maximize_restore_after_configure(&mut self, client_key: ClientKey) {
        let Some(client) = self.state.clients.get_mut(client_key) else {
            return;
        };
        if !client.state.is_maximize_realized() {
            return;
        }
        let axes = client.state.maximized_axes();
        let live = Rect::new(
            client.geometry.x,
            client.geometry.y,
            client.geometry.w,
            client.geometry.h,
        );
        let restore = mirror_free_axes(
            client.geometry.maximize_restore_rect.unwrap_or(live),
            live,
            axes,
        );
        client.geometry.maximize_restore_rect = Some(restore);
        if !client.state.maximize_restore_tiled {
            client.geometry.floating_x = restore.x;
            client.geometry.floating_y = restore.y;
            client.geometry.floating_w = restore.w;
            client.geometry.floating_h = restore.h;
        }
    }

    pub(crate) fn handle_unmanaged_configure_request_params(
        &mut self,
        backend: &mut dyn Backend,
        window: WindowId,
        mask_bits: u16,
        req: WindowChanges,
    ) -> Result<(), Box<dyn std::error::Error>> {
        info!(
            "[handle_unmanaged_configure_request] unmanaged window={:?}",
            window
        );

        let mask = ConfigWindowBits::from_bits_truncate(mask_bits);
        let mut changes = WindowChanges::default();

        if mask.contains(ConfigWindowBits::X) {
            changes.x = req.x;
        }
        if mask.contains(ConfigWindowBits::Y) {
            changes.y = req.y;
        }
        if mask.contains(ConfigWindowBits::WIDTH) {
            changes.width = req.width;
        }
        if mask.contains(ConfigWindowBits::HEIGHT) {
            changes.height = req.height;
        }
        if mask.contains(ConfigWindowBits::BORDER_WIDTH) {
            changes.border_width = req.border_width;
        }
        if mask.contains(ConfigWindowBits::SIBLING) {
            changes.sibling = req.sibling;
        }
        if mask.contains(ConfigWindowBits::STACK_MODE) {
            changes.stack_mode = req.stack_mode;
        }

        backend.window_ops().apply_window_changes(window, changes)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    mod search;

    use super::eva_doctor_argv;
    use super::{ClipboardClearScope, LockEscape, choose_system_ui_viewport, lock_escape};
    use crate::Jwm;
    use crate::backend::api::{
        Backend, BackendDiagnostics, Capabilities, CloseResult, ColorAllocator,
        CompositorAnnotation, CompositorBenchmark, CompositorControl, CompositorMedia,
        CompositorWindowEffects, CompositorWorkspaceEffects, DisplayControl, EventHandler,
        Geometry, HitTarget, RenderScheduler, WindowAttributes, WindowChanges, WindowOps,
    };
    use crate::backend::common_define::{
        ConfigWindowBits, Mods, MouseButton, Pixel, WindowId, keys,
    };
    use crate::backend::error::BackendError;
    use crate::backend::wayland_dummy_ops::{
        DummyColorAllocator, DummyCursorProvider, DummyInputOps, DummyKeyOps, DummyOutputOps,
        DummyPropertyOps,
    };
    use crate::core::controller::WMController;
    use crate::core::models::WMClient;
    use crate::core::types::Rect;
    use crate::jwm::WMArgEnum;
    use std::any::Any;
    use std::sync::Mutex;

    #[test]
    fn presses_during_a_long_screenshot_are_replayed_to_the_page() {
        use crate::core::controller::PointerPressDisposition;
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").expect("test jwm");
        jwm.features.screenshot.active = true;
        jwm.features.screenshot.scrolling = true;
        // X11 hands an unfocused window's wheel steps (buttons 4/5) and clicks
        // to JWM through its passive grab. Consuming them meant the page under
        // the pointer never scrolled.
        for button in [4, 5, 1] {
            let disposition = jwm
                .on_button_press_internal(
                    &mut backend,
                    HitTarget::Surface(WindowId::from_raw(0x5c1)),
                    0,
                    button,
                    0,
                )
                .unwrap();
            assert!(
                matches!(disposition, PointerPressDisposition::Replay),
                "button {button}"
            );
        }
    }

    #[test]
    fn ordinary_system_ui_targets_the_selected_monitor_in_global_coordinates() {
        let viewport =
            choose_system_ui_viewport(false, Some((-1920, 160, 1920, 1080)), (3840, 1440));
        assert_eq!(viewport.rect(), [-1920.0, 160.0, 1920.0, 1080.0]);
    }

    #[test]
    fn lock_and_missing_selection_keep_the_full_virtual_desktop() {
        let selected = Some((1920, 0, 1920, 1080));
        assert_eq!(
            choose_system_ui_viewport(true, selected, (3840, 1440)).rect(),
            [0.0, 0.0, 3840.0, 1440.0]
        );
        assert_eq!(
            choose_system_ui_viewport(false, None, (3840, 1440)).rect(),
            [0.0, 0.0, 3840.0, 1440.0]
        );
    }

    /// The session lock has nowhere to hand the keyboard back to: whatever
    /// its state, Escape clears the field and the card stays. Only a
    /// monitor's prompt can be backed out of, and only once it is idle.
    #[test]
    fn escape_closes_an_idle_monitor_prompt_and_nothing_else() {
        assert_eq!(lock_escape(true, true), LockEscape::Close);
        assert_eq!(lock_escape(true, false), LockEscape::Clear);
        assert_eq!(lock_escape(false, true), LockEscape::Clear);
        assert_eq!(lock_escape(false, false), LockEscape::Clear);
    }

    /// Every writer of `do_not_disturb` broadcasts `dnd/toggle`, because a
    /// bar subscribed to it has no other way to learn the new state: the
    /// keybinding and the IPC command through `toggle_dnd`, a reload through
    /// `apply_config_changes`. The control-center row is the third writer and
    /// goes through the toggle rather than repeating the broadcast — exactly
    /// as its Caffeine neighbour does. The needles are built at runtime and
    /// the haystack is one arm of one function, well above this module, so
    /// this cannot match its own source.
    #[test]
    fn the_do_not_disturb_row_toggles_through_the_broadcasting_path() {
        const SOURCE: &str = include_str!("input_handler.rs");
        let arm = SOURCE
            .split_once(&format!("fn {}(", "handle_control_center_key"))
            .expect("handle_control_center_key")
            .1
            .split_once(&format!("{}::{} =>", "ControlKind", "DoNotDisturb"))
            .expect("the do-not-disturb arm")
            .1
            .split_once(&format!("{}::{} =>", "ControlKind", "Caffeine"))
            .expect("the arm that follows it")
            .0;
        assert!(
            arm.contains(&format!("{}(", "toggle_dnd")),
            "the row flips do-not-disturb without the `dnd/toggle` broadcast"
        );
        assert!(
            !arm.contains(&format!("{}.{} = ", "self", "do_not_disturb")),
            "the row still assigns the field itself instead of using the toggle"
        );
        assert!(
            !arm.contains(&format!("{}(", "update_control")),
            "panel activation must not duplicate the shared row refresh"
        );
        let shared_toggle = include_str!("features/toggles.rs")
            .split_once("pub fn toggle_dnd(")
            .expect("shared DND toggle")
            .1
            .split_once("pub fn toggle_debug_hud(")
            .expect("end of shared DND toggle")
            .0;
        assert!(shared_toggle.contains("ControlKind::DoNotDisturb"));
        assert!(
            shared_toggle.contains(".update_control(")
                && shared_toggle.contains(".mark_system_ui_dirty()")
                && shared_toggle.contains("\"dnd/toggle\""),
            "every toggle entry point must update, repaint, and broadcast"
        );
    }

    /// Night Light used to call `set_night_light_override` directly and skip
    /// the OSD the keybinding raises. Route through `toggle_night_light` so
    /// Hub Enter matches DND/Caffeine and the labeled card appears.
    #[test]
    fn the_night_light_row_toggles_through_the_osd_path() {
        const SOURCE: &str = include_str!("input_handler.rs");
        let arm = SOURCE
            .split_once(&format!("fn {}(", "handle_control_center_key"))
            .expect("handle_control_center_key")
            .1
            .split_once(&format!("{}::{} =>", "ControlKind", "NightLight"))
            .expect("the night-light arm")
            .1
            .split_once(&format!("{}::{} =>", "ControlKind", "DoNotDisturb"))
            .expect("the arm that follows it")
            .0;
        assert!(
            arm.contains(&format!("{}(", "toggle_night_light")),
            "the row flips night light without the OSD / broadcast path"
        );
        assert!(
            !arm.contains(&format!("{}(", "set_night_light_override")),
            "the row still bypasses the toggle"
        );
    }

    /// Wi-Fi and Bluetooth Hub rows used to flip silently while the key
    /// bindings raised an OSD. Both paths must acknowledge the target state.
    #[test]
    fn the_radio_rows_raise_the_osd_before_queuing_the_flip() {
        const SOURCE: &str = include_str!("input_handler.rs");
        let region = SOURCE
            .split_once("fn handle_control_center_key")
            .expect("handle_control_center_key")
            .1
            .split_once("fn dismiss_system_ui_from_pointer")
            .expect("the end of the control-center input region")
            .0;
        assert!(
            region.contains("OsdKind::Wifi"),
            "the Network row no longer raises a Wi-Fi OSD"
        );
        assert!(
            region.contains("OsdKind::Bluetooth"),
            "the Bluetooth row no longer raises a Bluetooth OSD"
        );
    }

    /// Power Profile Left/Right used to mutate silently while every other
    /// Hub toggle raised a labeled card. The cycle must show the same
    /// acknowledgement — and Enter / left-click must share that path (one
    /// notch forward) rather than staying a dead row. The switch itself is
    /// queued on the controls worker: `powerprofilesctl` must never run on
    /// the event thread a keypress or wheel notch arrives on.
    #[test]
    fn the_power_profile_row_raises_the_osd_after_a_successful_cycle() {
        const SOURCE: &str = include_str!("input_handler.rs");
        let arm = SOURCE
            .split_once(&format!("fn {}(", "handle_control_center_key"))
            .expect("handle_control_center_key")
            .1
            .split_once(&format!("{}::{} =>", "ControlKind", "PowerProfile"))
            .expect("the power-profile arm")
            .1
            .split_once(&format!("{}::{} =>", "ControlKind", "NightLight"))
            .expect("the arm that follows it")
            .0;
        assert!(
            arm.contains(&format!("self.{}(", "show_power_profile_osd")),
            "the Power Profile row no longer raises an OSD"
        );
        let queue = format!("{}(", "queue_power_profile_request");
        assert!(
            arm.contains(&queue),
            "the Power Profile row no longer queues the switch ({queue})"
        );
        for blocking in ["set_profile", "profiles"] {
            let needle = format!("power::{blocking}(");
            assert!(
                !arm.contains(&needle),
                "the Power Profile row regained a blocking tool call: {needle}"
            );
        }
        // The card helper raises the same labeled OSD the row used to raise
        // inline.
        const TOGGLES: &str = include_str!("features/toggles.rs");
        let helper = TOGGLES
            .split_once(&format!("pub(crate) fn {}(", "show_power_profile_osd"))
            .expect("show_power_profile_osd")
            .1
            .split_once("\n    }\n")
            .expect("the end of show_power_profile_osd")
            .0;
        assert!(
            helper.contains("OsdKind::PowerProfile")
                && helper.contains(&format!("{}(", "compositor_show_osd")),
            "show_power_profile_osd no longer raises the Power Profile card"
        );
        // Enter / space (and therefore left-click) must feed the same cycle
        // as Right — assembled so this pin cannot match its own prose.
        let activate_delta = format!("{}.{}", "activate", "then_some");
        assert!(
            arm.contains(&activate_delta),
            "Enter / left-click on Power Profile no longer cycles (+1)"
        );
    }

    /// Wheel over Power Profile must cycle through the Left/Right arm (OSD
    /// included), not fall into `adjust_control_slider`'s empty match arm.
    /// Selection-follow stays on the shared `wheel_slider_step` path.
    #[test]
    fn wheel_over_power_profile_routes_through_the_cycle_arm() {
        const SOURCE: &str = include_str!("input_handler.rs");
        let body = SOURCE
            .split_once(&format!("fn {}(", "scroll_system_ui_from_pointer"))
            .expect("scroll_system_ui_from_pointer")
            .1
            .split_once(&format!("fn {}(", "adjust_control_slider"))
            .expect("the function after it")
            .0;
        assert!(
            body.contains(&format!("{}::{}", "ControlKind", "PowerProfile")),
            "wheel over Power Profile no longer branches to the cycle path"
        );
        assert!(
            body.contains(&format!("{}(", "handle_control_center_key")),
            "wheel over Power Profile no longer reuses the Left/Right arm"
        );
        assert!(
            body.contains(&format!("{}(", "wheel_slider_step")),
            "wheel over Power Profile left the shared step helper"
        );
        assert!(
            body.contains(&format!("{}(", "select_visible_row")),
            "wheel over Power Profile no longer follows selection"
        );
    }

    /// The pending audio-device OSD from a confirmed picker switch must ride
    /// `flush_system_ui` — poll has no backend — and be consumed exactly once.
    #[test]
    fn flush_system_ui_raises_the_named_audio_device_osd() {
        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        backend.osd_log.lock().expect("osd log lock").clear();

        // `adopt_audio_switch` fills this slot only after the worker's re-read
        // confirms that the requested default device actually took.
        jwm.features
            .control_feedback
            .queue_audio_device_osd(true, "Headset Microphone".into());

        jwm.flush_system_ui(&mut backend);
        assert_eq!(
            *backend.osd_log.lock().expect("osd log lock"),
            [(
                crate::backend::api::OsdKind::AudioDevice {
                    input: true,
                    name: "Headset Microphone".into(),
                },
                0,
            )]
        );

        jwm.flush_system_ui(&mut backend);
        assert_eq!(
            backend.osd_log.lock().expect("osd log lock").len(),
            1,
            "a confirmed switch must be drained after one flush"
        );
    }

    /// The Input row's microphone glyph and `m` must ride `toggle_mic_mute`
    /// (OSD + worker), while the rest of the row — and Return — still open
    /// the device picker. Volume keeps its own `m`; the Media transport
    /// match stays byte-stable. Needles are built at runtime so this cannot
    /// match its own source.
    #[test]
    fn the_input_row_routes_mic_mute_through_the_key_path() {
        const SOURCE: &str = include_str!("input_handler.rs");
        let audio_arm = SOURCE
            .split_once(&format!("fn {}(", "handle_control_center_key"))
            .expect("handle_control_center_key")
            .1
            .split_once("ControlKind::AudioOutput | ControlKind::AudioInput =>")
            .expect("the audio Output/Input arm")
            .1
            .split_once("ControlKind::Battery")
            .expect("the arm that follows it")
            .0;
        assert!(
            audio_arm.contains("keys::KEY_m"),
            "the Input row no longer accepts m for mic mute"
        );
        assert!(
            audio_arm.contains(&format!("{}(", "toggle_mic_mute")),
            "Input's m must call toggle_mic_mute (OSD path), not invent a mute"
        );
        assert!(
            audio_arm.contains("AudioDirection::Input"),
            "Return on the Input row must still open the input picker"
        );

        let volume_arm = SOURCE
            .split_once(&format!("fn {}(", "handle_control_center_key"))
            .expect("handle_control_center_key")
            .1
            .split_once(&format!("{}::{} =>", "ControlKind", "Volume"))
            .expect("the Volume arm")
            .1
            .split_once(&format!("{}::{} =>", "ControlKind", "Brightness"))
            .expect("the arm that follows Volume")
            .0;
        assert!(
            volume_arm.contains("keys::KEY_m"),
            "Volume must keep m for sink mute — Input must not steal it"
        );

        let pointer = SOURCE
            .split_once(&format!("fn {}(", "activate_system_ui_pointer_row"))
            .expect("activate_system_ui_pointer_row")
            .1
            .split_once(&format!("fn {}(", "notification_strip_chip_at"))
            .expect("the end of activate_system_ui_pointer_row")
            .0;
        assert!(
            pointer.contains(&format!("{}(", "audio_input_click_action")),
            "the Input row pointer path no longer hit-tests the mic glyph"
        );
        assert!(
            pointer.contains("AudioInputClick::ToggleMute"),
            "an icon-zone press must take the mute arm"
        );
        assert!(
            pointer.contains(&format!("{}(", "toggle_mic_mute")),
            "an icon-zone press must call toggle_mic_mute"
        );
        // OpenPicker falls through to Return — the picker path.
        assert!(
            pointer.contains("keys::KEY_Return"),
            "the rest of the Input row must still activate via Return"
        );
        // Media pointer zones stay on their own match; OpenPicker mirrors KEY_o
        // without touching the AudioInput mic arm that follows.
        assert!(
            pointer.contains("MediaRowClick::Cycle"),
            "media pointer routing drifted"
        );
        assert!(
            pointer.contains("MediaRowClick::PlayPause"),
            "media pointer routing drifted"
        );
        assert!(
            pointer.contains("MediaRowClick::OpenPicker"),
            "media pointer must route · o to OpenPicker"
        );
        assert!(
            pointer.contains("MediaRowClick::Seek"),
            "media pointer must route the position suffix to Seek"
        );
        let media = pointer
            .split_once("ControlKind::Media")
            .expect("the Media pointer arm")
            .1
            .split_once("ControlKind::AudioInput")
            .expect("the AudioInput pointer arm follows Media")
            .0;
        assert!(
            media.contains("media_players_picker"),
            "OpenPicker must open the Players picker like KEY_o"
        );
        assert!(
            media.contains("system_ui_return_to_hub"),
            "OpenPicker must set return-to-hub like KEY_o"
        );
        assert!(
            !media.contains("toggle_mic_mute"),
            "the Media pointer arm must not call toggle_mic_mute"
        );
        let audio_input = pointer
            .split_once("ControlKind::AudioInput")
            .expect("the AudioInput pointer arm")
            .1;
        assert!(
            audio_input.contains(&format!("{}(", "audio_input_click_action")),
            "AudioInput mic hit-test must stay intact"
        );
        assert!(
            audio_input.contains("AudioInputClick::ToggleMute"),
            "AudioInput mute arm must stay intact"
        );
    }

    #[test]
    fn system_ui_text_accepts_unicode_keysyms() {
        use crate::backend::common_define::Mods;

        // XKB's encoded-Unicode keysym for U+4E2D and the legacy Latin-1
        // keysym for e-acute both resolve through keysym_to_utf32.
        assert_eq!(Jwm::system_ui_char(0x0100_4e2d, Mods::empty()), Some('中'));
        assert_eq!(Jwm::system_ui_char(0x00e9, Mods::empty()), Some('é'));
        assert_eq!(
            Jwm::system_ui_char(crate::backend::common_define::keys::KEY_1, Mods::SHIFT,),
            Some('!')
        );
    }

    #[test]
    fn system_ui_char_applies_caps_lock_to_letters_only() {
        use crate::backend::common_define::{Mods, keys};

        // Caps XORs with shift on ASCII letters: alone it capitalizes, with
        // shift it lowers — the lock screen's password field behaves like
        // every real lock screen once `char_mods` carries the live reading.
        assert_eq!(Jwm::system_ui_char(keys::KEY_a, Mods::CAPS), Some('A'));
        assert_eq!(
            Jwm::system_ui_char(keys::KEY_a, Mods::CAPS | Mods::SHIFT),
            Some('a')
        );
        // Digits and punctuation follow the shift table only; caps alone is
        // not shift.
        assert_eq!(Jwm::system_ui_char(keys::KEY_1, Mods::CAPS), Some('1'));
        // The Caps Lock press itself is not a printable character: no
        // password character appears for the keystroke that toggles it.
        assert_eq!(Jwm::system_ui_char(keys::KEY_Caps_Lock, Mods::CAPS), None);
        // A non-ASCII keysym already names the layout's character; caps does
        // not reach it.
        assert_eq!(Jwm::system_ui_char(0x00e9, Mods::CAPS), Some('é'));
    }

    #[test]
    fn the_lock_screen_media_passthrough_covers_exactly_the_xf86_set() {
        use crate::backend::common_define::keys;

        for keysym in [
            keys::KEY_XF86AudioRaiseVolume,
            keys::KEY_XF86AudioLowerVolume,
            keys::KEY_XF86AudioMute,
            keys::KEY_XF86AudioPlay,
            keys::KEY_XF86AudioPause,
            keys::KEY_XF86AudioNext,
            keys::KEY_XF86AudioPrev,
            keys::KEY_XF86AudioStop,
            keys::KEY_XF86MonBrightnessUp,
            keys::KEY_XF86MonBrightnessDown,
        ] {
            assert!(
                Jwm::lock_media_keysym(keysym),
                "keysym 0x{keysym:x} fell out of the lock-screen set"
            );
        }
        // Password keys, navigation and ordinary function keys stay
        // swallowed.
        assert!(!Jwm::lock_media_keysym(keys::KEY_a));
        assert!(!Jwm::lock_media_keysym(keys::KEY_1));
        assert!(!Jwm::lock_media_keysym(keys::KEY_Return));
        assert!(!Jwm::lock_media_keysym(keys::KEY_Escape));
        assert!(!Jwm::lock_media_keysym(keys::KEY_F5));
    }

    #[test]
    fn the_lock_screen_media_passthrough_only_runs_media_actions() {
        use crate::jwm::types::WMFuncType;

        for func in [
            Jwm::volume_adjust as WMFuncType,
            Jwm::volume_mute as WMFuncType,
            Jwm::brightness_adjust as WMFuncType,
            Jwm::media_play_pause as WMFuncType,
            Jwm::media_next as WMFuncType,
            Jwm::media_previous as WMFuncType,
            Jwm::media_stop as WMFuncType,
        ] {
            assert!(Jwm::lock_media_func(func));
        }
        // A user binding one of those keysyms to anything else — a panel
        // opener, a lock action, a spawn — stays swallowed behind the lock.
        assert!(!Jwm::lock_media_func(Jwm::app_launcher as WMFuncType));
        assert!(!Jwm::lock_media_func(Jwm::lock_screen as WMFuncType));
        assert!(!Jwm::lock_media_func(Jwm::spawn as WMFuncType));
    }

    /// Check the real modal dispatch in both directions. A dedicated media
    /// key still needs a media action, and a printable key bound to one must
    /// continue to feed the field without changing system controls.
    #[test]
    fn the_locked_arm_passes_media_keys_through_before_swallowing() {
        use crate::backend::common_define::{Mods, keys};
        use crate::jwm::features::SystemUiState;
        use crate::jwm::features::system_controls::{ControlRequest, TestControlQueueGuard};
        use crate::jwm::types::{WMArgEnum, WMKey};

        let queue = TestControlQueueGuard::install();
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = SystemUiState::lock();
        jwm.key_bindings = vec![
            WMKey::new(
                Mods::empty(),
                keys::KEY_XF86AudioMute,
                Some(Jwm::volume_mute),
                WMArgEnum::Int(0),
            ),
            WMKey::new(
                Mods::empty(),
                keys::KEY_XF86AudioRaiseVolume,
                Some(|_, _, _| panic!("unrelated binding dispatched while locked")),
                WMArgEnum::Int(0),
            ),
            WMKey::new(
                Mods::empty(),
                keys::KEY_a,
                Some(Jwm::volume_mute),
                WMArgEnum::Int(0),
            ),
        ];
        for (key, idle) in [
            (keys::KEY_XF86AudioMute, true),
            (keys::KEY_XF86AudioRaiseVolume, true),
            (keys::KEY_a, false),
            (keys::KEY_BackSpace, true),
        ] {
            input.select(key);
            jwm.on_key_press_internal(&mut backend, 1, 0).unwrap();
            assert!(jwm.features.system_ui.is_locked());
            assert_eq!(jwm.features.system_ui.lock_is_idle(), idle);
            assert_eq!(queue.requests(), [ControlRequest::VolumeToggleMute]);
        }
    }

    /// The round-13 freeze shape on the auth path: a wrong password blocks
    /// `pam_authenticate` for ~2s on stock pam_unix, and pam_sss,
    /// fingerprint or faillock wait arbitrarily long. The pin is textual,
    /// needles assembled at runtime: this file must not name the blocking
    /// call at all — its only caller is the worker in system_ui.rs — and
    /// the locked Enter path must go through the worker submit.
    #[test]
    fn pam_never_runs_on_the_compositor_thread_from_the_key_handler() {
        const SOURCE: &str = include_str!("input_handler.rs");
        let inline_call = format!("{}(", "authenticate_current_user");
        assert!(
            !SOURCE.contains(&inline_call),
            "Enter called PAM inline again; only the worker may"
        );
        let body = SOURCE
            .split_once(&format!("fn {}(", "on_key_press_internal"))
            .expect("the key handler")
            .1
            .split_once(&format!("fn {}(", "is_native_screenshot"))
            .expect("the function after the key handler")
            .0;
        assert!(
            body.contains(&format!("self.{}()", "submit_lock_password")),
            "the locked Enter path no longer submits the authentication worker"
        );
        const SYSTEM_UI: &str = include_str!("features/system_ui.rs");
        let worker = SYSTEM_UI
            .split_once(&format!("struct {}", "ZeroizingPassword"))
            .expect("the wiping password buffer")
            .1
            .split_once(&format!("fn {}(", "authenticate_pam"))
            .expect("the PAM client after it")
            .0;
        assert!(
            worker.contains(&inline_call),
            "the worker no longer performs the authentication"
        );
        assert!(
            worker.contains("BackgroundJob::spawn"),
            "the authentication is back on the calling thread"
        );
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct ConfigureReply {
        window: WindowId,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        border: u32,
    }

    #[derive(Default)]
    struct ConfigureReplyWindowOps {
        resize_geometry: Mutex<Option<Geometry>>,
        resize_unmapped: bool,
        resize_fail_configure: bool,
        configure_attempts: std::sync::atomic::AtomicUsize,
        resize_race_position: bool,
        replies: Mutex<Vec<ConfigureReply>>,
        applied: Mutex<Vec<(WindowId, WindowChanges)>>,
        closed: Mutex<Vec<WindowId>>,
    }

    impl WindowOps for ConfigureReplyWindowOps {
        fn configure_remote_resize(
            &self,
            win: WindowId,
            challenge: [u8; 32],
            expected: Geometry,
            target: Geometry,
        ) -> Result<(), BackendError> {
            let mut actual = self.resize_geometry.lock().unwrap().unwrap();
            if self.resize_race_position {
                actual.x += 1;
            }
            if challenge != [7; 32]
                || self.resize_unmapped
                || (actual.x, actual.y, actual.w, actual.h, actual.border)
                    != (
                        expected.x,
                        expected.y,
                        expected.w,
                        expected.h,
                        expected.border,
                    )
            {
                return Err(BackendError::Message("test native fence failed".into()));
            }
            self.configure(win, target.x, target.y, target.w, target.h, target.border)
        }

        fn set_position(&self, _win: WindowId, _x: i32, _y: i32) -> Result<(), BackendError> {
            Ok(())
        }

        fn configure(
            &self,
            window: WindowId,
            x: i32,
            y: i32,
            width: u32,
            height: u32,
            border: u32,
        ) -> Result<(), BackendError> {
            self.configure_attempts
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if self.resize_fail_configure {
                return Err(BackendError::Message("test configure failure".into()));
            }
            if let Some(geometry) = self.resize_geometry.lock().unwrap().as_mut() {
                *geometry = Geometry {
                    x,
                    y,
                    w: width,
                    h: height,
                    border,
                };
            }
            self.replies
                .lock()
                .expect("configure reply lock")
                .push(ConfigureReply {
                    window,
                    x,
                    y,
                    width,
                    height,
                    border,
                });
            Ok(())
        }

        fn set_decoration_style(
            &self,
            _win: WindowId,
            _border_width: u32,
            _border_color: Pixel,
        ) -> Result<(), BackendError> {
            Ok(())
        }

        fn raise_window(&self, _win: WindowId) -> Result<(), BackendError> {
            Ok(())
        }

        fn map_window(&self, _win: WindowId) -> Result<(), BackendError> {
            Ok(())
        }

        fn unmap_window(&self, _win: WindowId) -> Result<(), BackendError> {
            Ok(())
        }

        fn close_window(&self, win: WindowId) -> Result<CloseResult, BackendError> {
            self.closed.lock().expect("closed windows lock").push(win);
            Ok(CloseResult::Graceful)
        }

        fn set_input_focus(&self, _win: WindowId) -> Result<(), BackendError> {
            Ok(())
        }

        fn set_input_focus_root(&self) -> Result<(), BackendError> {
            Ok(())
        }

        fn get_window_attributes(&self, _win: WindowId) -> Result<WindowAttributes, BackendError> {
            Ok(WindowAttributes {
                override_redirect: false,
                map_state_viewable: !self.resize_unmapped,
            })
        }

        fn get_geometry(&self, _win: WindowId) -> Result<Geometry, BackendError> {
            Ok(self.resize_geometry.lock().unwrap().unwrap_or_default())
        }

        fn scan_windows(&self) -> Result<Vec<WindowId>, BackendError> {
            Ok(Vec::new())
        }

        fn flush(&self) -> Result<(), BackendError> {
            Ok(())
        }

        fn kill_client(&self, _win: WindowId) -> Result<(), BackendError> {
            Ok(())
        }

        fn apply_window_changes(
            &self,
            win: WindowId,
            changes: WindowChanges,
        ) -> Result<(), BackendError> {
            self.applied
                .lock()
                .expect("applied changes lock")
                .push((win, changes));
            Ok(())
        }
    }

    /// [`DummyPropertyOps`], except that it can report the window as an
    /// EWMH dialog so tests reach the popup branch of the ConfigureRequest
    /// handler, and one window as transient for another (child, parent).
    #[derive(Default)]
    struct ConfigureReplyPropertyOps {
        resize_challenge: Option<[u8; 32]>,
        dialog: bool,
        transient: Option<(WindowId, WindowId)>,
    }

    impl crate::backend::api::PropertyOps for ConfigureReplyPropertyOps {
        fn remote_resize_challenge(
            &self,
            _win: WindowId,
        ) -> Result<Option<[u8; 32]>, BackendError> {
            Ok(self.resize_challenge)
        }

        fn get_title(&self, win: WindowId) -> String {
            DummyPropertyOps.get_title(win)
        }

        fn get_class(&self, win: WindowId) -> (String, String) {
            DummyPropertyOps.get_class(win)
        }

        fn get_window_types(&self, win: WindowId) -> Vec<crate::backend::api::WindowType> {
            if self.dialog {
                vec![crate::backend::api::WindowType::Dialog]
            } else {
                DummyPropertyOps.get_window_types(win)
            }
        }

        fn is_fullscreen(&self, win: WindowId) -> bool {
            DummyPropertyOps.is_fullscreen(win)
        }

        fn set_fullscreen_state(&self, win: WindowId, on: bool) -> Result<(), BackendError> {
            DummyPropertyOps.set_fullscreen_state(win, on)
        }

        fn transient_for(&self, win: WindowId) -> Option<WindowId> {
            match self.transient {
                Some((child, parent)) if child == win => Some(parent),
                _ => DummyPropertyOps.transient_for(win),
            }
        }

        fn get_wm_hints(&self, win: WindowId) -> Option<crate::backend::api::WmHints> {
            DummyPropertyOps.get_wm_hints(win)
        }

        fn set_urgent_hint(&self, win: WindowId, urgent: bool) -> Result<(), BackendError> {
            DummyPropertyOps.set_urgent_hint(win, urgent)
        }

        fn fetch_normal_hints(
            &self,
            win: WindowId,
        ) -> Result<Option<crate::backend::api::NormalHints>, BackendError> {
            DummyPropertyOps.fetch_normal_hints(win)
        }

        fn set_window_strut_top(
            &self,
            win: WindowId,
            top: u32,
            start_x: u32,
            end_x: u32,
        ) -> Result<(), BackendError> {
            DummyPropertyOps.set_window_strut_top(win, top, start_x, end_x)
        }

        fn set_window_type_dock(&self, win: WindowId) -> Result<(), BackendError> {
            DummyPropertyOps.set_window_type_dock(win)
        }

        fn clear_window_strut(&self, win: WindowId) -> Result<(), BackendError> {
            DummyPropertyOps.clear_window_strut(win)
        }

        fn get_wm_state(&self, win: WindowId) -> Result<i64, BackendError> {
            DummyPropertyOps.get_wm_state(win)
        }

        fn set_wm_state(&self, win: WindowId, state: i64) -> Result<(), BackendError> {
            DummyPropertyOps.set_wm_state(win, state)
        }

        fn set_client_info_props(
            &self,
            win: WindowId,
            tags: u32,
            monitor_num: u32,
        ) -> Result<(), BackendError> {
            DummyPropertyOps.set_client_info_props(win, tags, monitor_num)
        }
    }

    struct ConfigureReplyBackend {
        window_ops: ConfigureReplyWindowOps,
        input_ops: DummyInputOps,
        property_ops: ConfigureReplyPropertyOps,
        output_ops: DummyOutputOps,
        key_ops: Box<dyn crate::backend::api::KeyOps>,
        cursor_provider: DummyCursorProvider,
        color_allocator: DummyColorAllocator,
        /// Every OSD card the session asked for, in order.
        osd_log: std::sync::Arc<Mutex<Vec<(crate::backend::api::OsdKind, u8)>>>,
        /// Every toast pushed past the DND gate, in order (titles only).
        toast_log: std::sync::Arc<Mutex<Vec<String>>>,
        toast_click: Option<crate::backend::api::ToastClick>,
        system_ui_hint: Option<String>,
        clipboard_text_attempts: Vec<String>,
        accept_clipboard_text: bool,
        eva_frames: Vec<(bool, bool)>,
        /// The expose grid the session last published, entry ids in order
        /// (empty while expose is off), and the highlighted entry.
        expose_windows: Vec<WindowId>,
        expose_search: Option<crate::backend::api::ExposeSearch>,
        expose_size: Option<(u32, u32)>,
        expose_selected: Option<WindowId>,
        /// What the next expose click hit-test answers.
        expose_click_hit: Option<WindowId>,
        /// The screenshot editor's current rendered stroke points.
        annotation_points: Vec<(f32, f32)>,
        capture_hint: Option<String>,
        preview_buttons_visible: bool,
        compositor_enabled: bool,
        session_locked: bool,
        fail_focus_change: bool,
    }

    impl ConfigureReplyBackend {
        fn new() -> Self {
            Self {
                window_ops: ConfigureReplyWindowOps::default(),
                input_ops: DummyInputOps,
                property_ops: ConfigureReplyPropertyOps::default(),
                output_ops: DummyOutputOps,
                key_ops: Box::new(DummyKeyOps),
                cursor_provider: DummyCursorProvider,
                color_allocator: DummyColorAllocator,
                osd_log: std::sync::Arc::new(Mutex::new(Vec::new())),
                toast_log: std::sync::Arc::new(Mutex::new(Vec::new())),
                toast_click: None,
                system_ui_hint: None,
                clipboard_text_attempts: Vec::new(),
                accept_clipboard_text: false,
                eva_frames: Vec::new(),
                expose_windows: Vec::new(),
                expose_search: None,
                expose_size: None,
                expose_selected: None,
                expose_click_hit: None,
                annotation_points: Vec::new(),
                capture_hint: None,
                preview_buttons_visible: false,
                compositor_enabled: false,
                session_locked: false,
                fail_focus_change: false,
            }
        }
    }

    impl CompositorBenchmark for ConfigureReplyBackend {}
    impl BackendDiagnostics for ConfigureReplyBackend {
        fn compositor_session_locked(&self) -> bool {
            self.session_locked
        }
    }
    impl CompositorControl for ConfigureReplyBackend {}
    impl CompositorMedia for ConfigureReplyBackend {
        fn compositor_set_capture_hint(&mut self, hint: Option<String>) {
            self.capture_hint = hint;
        }
    }
    impl CompositorWorkspaceEffects for ConfigureReplyBackend {
        fn compositor_set_system_ui(
            &mut self,
            overlay: Option<crate::backend::api::SystemUiOverlay>,
        ) {
            self.system_ui_hint = overlay.map(|overlay| overlay.hint);
        }

        fn compositor_set_eva_overlay(&mut self, snapshot: serde_json::Value) {
            self.eva_frames.push((
                snapshot["visible"] == true,
                snapshot["suppress_animation"] == true,
            ));
        }

        fn compositor_system_ui_has_preview_buttons(&self) -> bool {
            self.preview_buttons_visible
        }

        fn compositor_supports_eva_overlay(&self) -> bool {
            true
        }

        fn compositor_show_osd(&mut self, kind: crate::backend::api::OsdKind, percent: u8) {
            self.osd_log
                .lock()
                .expect("osd log lock")
                .push((kind, percent));
        }

        fn compositor_push_toast(&mut self, toast: crate::backend::api::ToastNotification) {
            self.toast_log
                .lock()
                .expect("toast log lock")
                .push(toast.title);
        }

        fn compositor_click_toast(&mut self, _x: f32, _y: f32) -> crate::backend::api::ToastClick {
            self.toast_click
                .take()
                .unwrap_or(crate::backend::api::ToastClick::Miss)
        }

        fn compositor_set_expose_mode(
            &mut self,
            active: bool,
            windows: Vec<(WindowId, i32, i32, u32, u32, String)>,
        ) {
            self.expose_windows = if active {
                windows.iter().map(|&(win, ..)| win).collect()
            } else {
                Vec::new()
            };
            if !active {
                self.expose_selected = None;
            }
        }

        fn compositor_set_expose_search(
            &mut self,
            search: Option<crate::backend::api::ExposeSearch>,
        ) {
            self.expose_search = search;
        }

        fn compositor_expose_size(&self) -> Option<(u32, u32)> {
            self.expose_size
        }

        fn compositor_expose_click(&mut self, _x: f32, _y: f32) -> Option<WindowId> {
            self.expose_click_hit
        }

        fn compositor_expose_selected(&mut self) -> Option<WindowId> {
            self.expose_selected
                .filter(|win| self.expose_windows.contains(win))
        }

        fn compositor_expose_select(&mut self, win: Option<WindowId>) {
            self.expose_selected = win;
        }
    }
    impl CompositorWindowEffects for ConfigureReplyBackend {}
    impl CompositorAnnotation for ConfigureReplyBackend {
        fn compositor_set_annotation_mode(&mut self, active: bool) {
            if !active {
                self.annotation_points.clear();
            }
        }

        fn compositor_annotation_add_point(&mut self, x: f32, y: f32) {
            self.annotation_points.push((x, y));
        }
    }
    impl DisplayControl for ConfigureReplyBackend {}
    impl RenderScheduler for ConfigureReplyBackend {
        fn has_compositor(&self) -> bool {
            self.compositor_enabled
        }
    }

    impl Backend for ConfigureReplyBackend {
        fn set_clipboard_text(&mut self, text: &str) -> bool {
            self.clipboard_text_attempts.push(text.to_owned());
            self.accept_clipboard_text
        }

        fn resolve_window_handoff_identity(
            &self,
            identity: crate::backend::api::WindowHandoffIdentity,
        ) -> Option<WindowId> {
            match identity {
                crate::backend::api::WindowHandoffIdentity::X11(id) => {
                    Some(WindowId::from_raw(u64::from(id)))
                }
            }
        }

        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }

        fn root_window(&self) -> Option<WindowId> {
            Some(WindowId::from_raw(0))
        }

        fn on_focused_client_changed(
            &mut self,
            _win: Option<WindowId>,
        ) -> Result<(), BackendError> {
            if self.fail_focus_change {
                return Err(
                    std::io::Error::other("simulated focus failure after client exit").into(),
                );
            }
            Ok(())
        }

        fn as_any(&self) -> &dyn Any {
            self
        }

        fn check_existing_wm(&self) -> Result<(), BackendError> {
            Ok(())
        }

        fn window_ops(&self) -> &dyn WindowOps {
            &self.window_ops
        }

        fn input_ops(&self) -> &dyn crate::backend::api::InputOps {
            &self.input_ops
        }

        fn property_ops(&self) -> &dyn crate::backend::api::PropertyOps {
            &self.property_ops
        }

        fn output_ops(&self) -> &dyn crate::backend::api::OutputOps {
            &self.output_ops
        }

        fn key_ops(&self) -> &dyn crate::backend::api::KeyOps {
            self.key_ops.as_ref()
        }

        fn key_ops_mut(&mut self) -> &mut dyn crate::backend::api::KeyOps {
            self.key_ops.as_mut()
        }

        fn cursor_provider(&mut self) -> &mut dyn crate::backend::api::CursorProvider {
            &mut self.cursor_provider
        }

        fn color_allocator(&mut self) -> &mut dyn ColorAllocator {
            &mut self.color_allocator
        }

        fn run(&mut self, _handler: &mut dyn EventHandler) -> Result<(), BackendError> {
            Ok(())
        }
    }

    /// A controllable keysym and an in-memory keyboard-grab log. No X server,
    /// input device or real system-control worker is involved in these tests.
    #[derive(Clone, Default)]
    struct RepeatDispatchKeys {
        keysym: std::sync::Arc<std::sync::atomic::AtomicU32>,
        second_level: std::sync::Arc<std::sync::atomic::AtomicU32>,
        alternate_levels: std::sync::Arc<Mutex<Option<[u32; 2]>>>,
        grabs: std::sync::Arc<Mutex<Vec<bool>>>,
        key_grabs: std::sync::Arc<Mutex<Vec<Vec<(Mods, u32)>>>>,
        release_needs_grab: std::sync::Arc<std::sync::atomic::AtomicBool>,
        key_still_down: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl RepeatDispatchKeys {
        fn select(&self, keysym: u32) {
            self.keysym
                .store(keysym, std::sync::atomic::Ordering::Relaxed);
        }
    }

    impl crate::backend::api::KeyOps for RepeatDispatchKeys {
        fn modal_key_still_down(&self, _code: u8) -> bool {
            self.key_still_down
                .load(std::sync::atomic::Ordering::Relaxed)
        }

        fn modal_key_release_needs_grab(&self) -> bool {
            self.release_needs_grab
                .load(std::sync::atomic::Ordering::Relaxed)
        }

        fn grab_keys(
            &self,
            _root: WindowId,
            bindings: &[(crate::backend::common_define::Mods, u32)],
        ) -> Result<(), BackendError> {
            self.key_grabs.lock().unwrap().push(bindings.to_vec());
            Ok(())
        }

        fn clear_key_grabs(&self, _root: WindowId) -> Result<(), BackendError> {
            Ok(())
        }

        fn grab_keyboard(&self, _root: WindowId) -> Result<(), BackendError> {
            self.grabs.lock().unwrap().push(true);
            Ok(())
        }

        fn ungrab_keyboard(&self) -> Result<(), BackendError> {
            self.grabs.lock().unwrap().push(false);
            Ok(())
        }

        fn clean_mods(&self, raw: u16) -> crate::backend::common_define::Mods {
            crate::backend::common_define::Mods::from_bits_truncate(raw)
        }

        fn keysym_from_keycode(&mut self, _keycode: u8) -> Result<u32, BackendError> {
            Ok(self.keysym.load(std::sync::atomic::Ordering::Relaxed))
        }

        fn second_level_keysym(&self, _keycode: u8) -> Option<u32> {
            let sym = self.second_level.load(std::sync::atomic::Ordering::Relaxed);
            (sym != 0).then_some(sym)
        }

        fn mapped_text_keysym(&mut self, _keycode: u8, state: u16) -> Option<u32> {
            let levels = (*self.alternate_levels.lock().unwrap())?;
            Some(levels[usize::from(Mods::from_bits_truncate(state).contains(Mods::SHIFT))])
        }

        fn clear_cache(&mut self) {}
    }

    fn repeat_dispatch_fixture() -> (Jwm, ConfigureReplyBackend, RepeatDispatchKeys) {
        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.key_bindings.clear();
        jwm.chord_compiled = None;
        jwm.chord_armed_until = None;
        let input = RepeatDispatchKeys::default();
        backend.key_ops = Box::new(input.clone());
        backend.toast_log.lock().unwrap().clear();
        (jwm, backend, input)
    }

    #[test]
    fn eva_idle_polls_still_publish_lock_changes_and_dismiss_the_last_active_frame() {
        let (mut jwm, mut backend, _) = repeat_dispatch_fixture();
        jwm.eva_sync_ui(&mut backend);
        backend.eva_frames.clear();
        for _ in 0..50 {
            jwm.eva_sync_ui(&mut backend);
        }
        assert!(backend.eva_frames.is_empty());
        backend.session_locked = true;
        jwm.eva_sync_ui(&mut backend);
        jwm.eva_sync_ui(&mut backend);
        backend.session_locked = false;
        jwm.eva_sync_ui(&mut backend);
        assert_eq!(backend.eva_frames, [(false, true), (false, false)]);
        jwm.eva_toggle(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert_eq!(backend.eva_frames.last(), Some(&(true, false)));
        assert!(jwm.eva.ui_grab_active);
        jwm.eva_cancel("test");
        jwm.eva_sync_ui(&mut backend);
        assert!(!jwm.eva.ui_grab_active);
        assert_eq!(backend.eva_frames.last(), Some(&(false, false)));
        // Teardown removes the temporary grabs on the first hidden frame.
        // Steady idle thereafter must not serialize another snapshot per tick.
        jwm.eva_sync_ui(&mut backend);
        let count = backend.eva_frames.len();
        jwm.eva_sync_ui(&mut backend);
        assert_eq!(backend.eva_frames.len(), count);
    }

    #[test]
    fn eva_cancel_grabs_exist_only_while_active_and_escape_revokes_first() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        assert!(
            !jwm.effective_key_grabs()
                .contains(&(Mods::empty(), keys::KEY_Escape))
        );
        jwm.eva_toggle(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(jwm.eva_active());
        assert!(
            jwm.effective_key_grabs()
                .contains(&(Mods::empty(), keys::KEY_Escape))
        );
        assert!(
            jwm.effective_key_grabs()
                .contains(&(Mods::ALT | Mods::CONTROL, keys::KEY_Return))
        );
        assert!(
            input.grabs.lock().unwrap().is_empty(),
            "Eva must not own the whole keyboard"
        );
        input.select(keys::KEY_Escape);
        jwm.on_key_press_internal_with_repeat(&mut backend, 1, 0, true)
            .unwrap();
        assert!(jwm.eva_active(), "autorepeat cannot cancel a fresh session");
        jwm.on_key_press_internal(&mut backend, 1, 0).unwrap();
        assert!(!jwm.eva_active());
        assert!(
            !jwm.effective_key_grabs()
                .contains(&(Mods::empty(), keys::KEY_Escape))
        );
        assert!(input.grabs.lock().unwrap().is_empty());
    }

    #[test]
    fn eva_confirmation_details_keys_are_local_and_scoped_to_pending_confirmation() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.eva_toggle(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(
            !jwm.effective_key_grabs()
                .contains(&(Mods::ALT | Mods::CONTROL, keys::KEY_d))
        );
        let permit = jwm.eva_overlay_snapshot()["assistant_permit"].clone();
        let status = serde_json::json!({"assistant_permit":permit,"state":"confirming","confirmation":{"plan_hash":"ui-local-list","targets":[{"name":"clear_clipboard","arguments":{}}]}});
        assert!(jwm.eva_set_status(&mut backend, &status).success);
        assert!(
            jwm.effective_key_grabs()
                .contains(&(Mods::ALT | Mods::CONTROL, keys::KEY_d))
        );
        assert!(
            jwm.effective_key_grabs()
                .contains(&(Mods::empty(), keys::KEY_Page_Down))
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_d,
            Mods::ALT | Mods::CONTROL,
            true,
        );
        assert!(jwm.eva.confirmation_detail_page.is_none());
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_d,
            Mods::ALT | Mods::CONTROL,
            false,
        );
        assert_eq!(jwm.eva.confirmation_detail_page, Some(0));
        assert_eq!(jwm.eva.confirmation_seen_pages, vec![0]);
        assert!(
            input.grabs.lock().unwrap().is_empty(),
            "detail view cannot take keyboard ownership"
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Escape,
            Mods::empty(),
            false,
        );
        assert!(!jwm.eva_active());
        assert!(
            !jwm.effective_key_grabs()
                .contains(&(Mods::ALT | Mods::CONTROL, keys::KEY_d))
        );
        assert!(
            !jwm.effective_key_grabs()
                .contains(&(Mods::empty(), keys::KEY_Page_Down))
        );
    }

    #[test]
    fn eva_retry_respects_standby_context_and_does_not_retry_permanent_errors() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        assert!(
            jwm.eva_control(&mut backend, &serde_json::json!({"action":"wake_enable"}))
                .success
        );
        let before = jwm.eva_overlay_snapshot();
        let error = serde_json::json!({"wm_instance_id":before["wm_instance_id"],"wake_generation":before["wake_generation"],"enabled":true,"state":"error","error_code":"connect_timeout","retryable":true,"microphone_active":false,"text":"连接暂时不可用"});
        assert!(jwm.eva_set_wake_status(&mut backend, &error).success);
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_r,
            Mods::ALT | Mods::CONTROL,
            false,
        );
        let retry = jwm.eva_overlay_snapshot();
        assert_eq!(
            retry["active"], false,
            "retrying standby must not activate standard conversation"
        );
        assert_eq!(retry["wake_requested"], true);
        assert_ne!(retry["wake_generation"], before["wake_generation"]);
        let permanent = serde_json::json!({"wm_instance_id":retry["wm_instance_id"],"wake_generation":retry["wake_generation"],"enabled":true,"state":"error","error_code":"auth_failed","retryable":false,"microphone_active":false,"text":"请检查凭据"});
        assert!(jwm.eva_set_wake_status(&mut backend, &permanent).success);
        assert!(
            !jwm.effective_key_grabs()
                .contains(&(Mods::ALT | Mods::CONTROL, keys::KEY_r))
        );
        assert!(
            jwm.effective_key_grabs()
                .contains(&(Mods::ALT | Mods::CONTROL, keys::KEY_i))
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_r,
            Mods::ALT | Mods::CONTROL,
            false,
        );
        assert_eq!(
            jwm.eva_overlay_snapshot()["wake_generation"],
            retry["wake_generation"]
        );
        assert_eq!(jwm.eva_overlay_snapshot()["active"], false);
    }
    #[test]
    fn eva_retry_undo_and_diagnostics_are_real_local_scoped_commands() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        assert!(jwm.eva_action_grabs(&jwm.eva_overlay_snapshot()).is_empty());
        jwm.eva_toggle(&mut backend, &WMArgEnum::Int(0)).unwrap();
        let permit = jwm.eva_overlay_snapshot()["assistant_permit"].clone();
        assert!(jwm.eva_set_status(&mut backend,&serde_json::json!({"assistant_permit":permit,"state":"responding","undo_available":true})).success);
        assert!(
            jwm.effective_key_grabs()
                .contains(&(Mods::ALT | Mods::CONTROL, keys::KEY_z))
        );
        assert!(jwm.eva_set_status(&mut backend,&serde_json::json!({"assistant_permit":permit,"state":"confirming","undo_available":true})).success);
        assert!(
            !jwm.effective_key_grabs()
                .contains(&(Mods::ALT | Mods::CONTROL, keys::KEY_z))
        );
        assert!(
            jwm.eva_set_status(
                &mut backend,
                &serde_json::json!({"assistant_permit":permit,"state":"error","text":"认证失败"})
            )
            .success
        );
        assert!(
            jwm.effective_key_grabs()
                .contains(&(Mods::ALT | Mods::CONTROL, keys::KEY_i))
        );
        assert!(
            jwm.effective_key_grabs()
                .contains(&(Mods::ALT | Mods::CONTROL, keys::KEY_r))
        );
        backend.session_locked = true;
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_r,
            Mods::ALT | Mods::CONTROL,
            false,
        );
        assert_eq!(
            jwm.eva_overlay_snapshot()["assistant_permit"],
            permit,
            "backend session lock must prevent retry creating any new authority"
        );
        backend.session_locked = false;
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_r,
            Mods::ALT | Mods::CONTROL,
            true,
        );
        assert_eq!(jwm.eva_overlay_snapshot()["assistant_permit"], permit);
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_r,
            Mods::ALT | Mods::CONTROL,
            false,
        );
        assert!(jwm.eva_active());
        assert_ne!(
            jwm.eva_overlay_snapshot()["assistant_permit"],
            permit,
            "retry must revoke the old authority before creating a new permit"
        );
        assert!(input.grabs.lock().unwrap().is_empty());
        assert_eq!(
            eva_doctor_argv(vec!["terminal".into(), "--execute".into()]).unwrap(),
            vec!["terminal", "--execute", "jwm-eva", "doctor", "--hold"]
        );
        assert!(eva_doctor_argv(Vec::new()).is_none());
    }

    fn clipboard_dispatch_fixture() -> (Jwm, ConfigureReplyBackend, RepeatDispatchKeys) {
        let (mut jwm, backend, input) = repeat_dispatch_fixture();
        for (index, text) in ["cd documents", "cd drafts", "other text"]
            .iter()
            .enumerate()
        {
            jwm.features.clipboard.record(text, index as u64);
        }
        jwm.features.system_ui =
            crate::jwm::features::SystemUiState::clipboard_picker(&jwm.features.clipboard);
        (jwm, backend, input)
    }

    fn notification_copy_fixture() -> (Jwm, ConfigureReplyBackend, RepeatDispatchKeys, u32) {
        use crate::jwm::features::notifications::{NotificationAction, NotificationRequest};
        use crate::jwm::features::{ClipboardHistory, NotificationCenter, SystemUiState};

        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.notifications = NotificationCenter::new();
        jwm.features.clipboard = ClipboardHistory::new();
        backend.accept_clipboard_text = true;
        let id = jwm.features.notifications.push(
            &NotificationRequest {
                app: "Builder".into(),
                summary: "Build completed".into(),
                body: "Saved output 42".into(),
                actions: vec![
                    NotificationAction {
                        key: "default".into(),
                        label: "Open".into(),
                    },
                    NotificationAction {
                        key: "retry-private".into(),
                        label: "Retry".into(),
                    },
                ],
                ..Default::default()
            },
            1_000,
            false,
        );
        jwm.features.system_ui =
            SystemUiState::notification_center(&jwm.features.notifications, 1_000);
        jwm.sync_system_ui(&mut backend);
        (jwm, backend, input, id)
    }

    fn dispatch_shell_test_key(
        jwm: &mut Jwm,
        backend: &mut ConfigureReplyBackend,
        input: &RepeatDispatchKeys,
        keysym: u32,
        mods: Mods,
        repeat: bool,
    ) {
        input.select(keysym);
        jwm.on_key_press_internal_with_repeat(backend, 1, mods.bits(), repeat)
            .unwrap();
    }

    #[test]
    fn layout_picker_comparison_works_with_locks_and_ignores_repeats() {
        use crate::core::layout::LayoutEnum;
        use crate::jwm::features::{LayoutPickerState, SystemUiState};
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui =
            SystemUiState::LayoutPicker(LayoutPickerState::new(&LayoutEnum::TILE));
        let locks = Mods::CAPS | Mods::NUMLOCK;
        for (key, mods, repeat, layout, paused) in [
            (keys::KEY_c, locks, false, LayoutEnum::TILE, false),
            (keys::KEY_5, locks, false, LayoutEnum::GRID, false),
            (keys::KEY_c, locks, false, LayoutEnum::TILE, true),
            (keys::KEY_c, locks, true, LayoutEnum::TILE, true),
            (keys::KEY_c, Mods::ALT, false, LayoutEnum::TILE, true),
            (keys::KEY_Tab, Mods::CONTROL, false, LayoutEnum::GRID, true),
            (keys::KEY_Tab, Mods::CONTROL, true, LayoutEnum::GRID, true),
            (keys::KEY_p, locks, false, LayoutEnum::GRID, false),
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, mods, repeat);
            let picker = jwm.features.system_ui.layout_picker().unwrap();
            assert_eq!(picker.selected_layout(), &layout);
            assert_eq!(picker.paused(), paused);
        }
    }

    #[test]
    fn layout_picker_digits_preview_without_commit_and_pause_ignores_key_repeat() {
        use crate::core::layout::LayoutEnum;
        use crate::jwm::features::{SystemUiState, layout_picker::LayoutPickerState};

        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui =
            SystemUiState::LayoutPicker(LayoutPickerState::new(&LayoutEnum::TILE));
        for (key, repeat) in [
            (keys::KEY_p, false),
            (keys::KEY_p, true),
            (keys::KEY_5, false),
            (keys::KEY_9, true),
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::empty(), repeat);
        }
        let picker = jwm.features.system_ui.layout_picker().unwrap();
        assert!(picker.paused());
        assert_eq!(picker.selected, 4);
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_p,
            Mods::empty(),
            false,
        );
        assert!(!jwm.features.system_ui.layout_picker().unwrap().paused());
    }

    #[test]
    fn appearance_scope_cycle_preserves_preview_and_respects_custom_toggles() {
        use crate::backend::api::{
            AppearanceScope::{All, Effects, Motion, Themes},
            PreviewAction,
        };
        use crate::jwm::features::{SystemUiState, theme_preview::ThemePreview};
        use crate::jwm::types::WMKey;
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        let current = crate::config::CONFIG.load_full();
        jwm.features.system_ui = SystemUiState::appearance_picker(&current);
        jwm.features.system_ui.prefill_appearance_query("motion");
        jwm.features.theme_preview = Some(ThemePreview::new(current.ui_theme().into(), current));
        backend.preview_buttons_visible = true;
        jwm.features
            .system_ui
            .set_preview_focus(Some(PreviewAction::Save));
        jwm.arm_system_ui_query_replace();
        let ctrl = Mods::CONTROL | Mods::CAPS | Mods::NUMLOCK;
        for (key, mods, repeat, scope) in [
            (keys::KEY_Tab, ctrl, false, Themes),
            (keys::KEY_Tab, ctrl, true, Themes),
            (keys::KEY_ISO_Left_Tab, ctrl, false, All),
            (keys::KEY_Tab, ctrl | Mods::SHIFT, false, Effects),
            (keys::KEY_Tab, ctrl | Mods::SHIFT, false, Motion),
            (keys::KEY_Tab, Mods::empty(), false, Motion),
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, mods, repeat);
            assert_eq!(jwm.features.system_ui.appearance_scope(), Some(scope));
            assert_eq!(jwm.features.system_ui.search_query(), Some("motion"));
            assert_eq!(jwm.features.system_ui.preview_focus(), None);
            assert!(jwm.features.theme_preview.is_some());
            assert!(!jwm.system_ui_query_replace);
        }
        assert_eq!(
            jwm.features.system_ui.selected_appearance_choice(),
            Some("@motion:normal")
        );
        jwm.features.theme_preview = None;
        jwm.features.system_ui_return_to_hub = true;
        jwm.key_bindings.push(WMKey::new(
            Mods::CONTROL,
            keys::KEY_Tab,
            Some(Jwm::control_center),
            WMArgEnum::Int(0),
        ));
        dispatch_shell_test_key(&mut jwm, &mut backend, &input, keys::KEY_Tab, ctrl, false);
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn appearance_keyboard_focus_uses_painted_actions_without_moving_the_filtered_cursor() {
        use crate::backend::api::PreviewAction::{Keep, Revert, Save};
        use crate::jwm::features::{SystemUiState, theme_preview::ThemePreview};
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        let current = crate::config::CONFIG.load_full();
        jwm.features.system_ui = SystemUiState::appearance_picker(&current);
        jwm.features.system_ui.prefill_appearance_query("motion");
        jwm.features.system_ui.move_selection(1);
        let key = |jwm: &mut Jwm, backend: &mut ConfigureReplyBackend, symbol, mods, repeat| {
            dispatch_shell_test_key(jwm, backend, &input, symbol, mods, repeat);
            jwm.features.system_ui.preview_focus()
        };
        let none = Mods::empty();
        backend.preview_buttons_visible = true;
        assert_eq!(key(&mut jwm, &mut backend, keys::KEY_F6, none, false), None);
        jwm.features.theme_preview = Some(ThemePreview::new(current.ui_theme().into(), current));
        backend.preview_buttons_visible = false;
        assert_eq!(key(&mut jwm, &mut backend, keys::KEY_F6, none, false), None);
        backend.preview_buttons_visible = true;
        for (symbol, mods, repeat, expected) in [
            (keys::KEY_F6, none, false, Some(Revert)),
            (keys::KEY_F6, none, true, Some(Revert)),
            (keys::KEY_Left, none, false, Some(Save)),
            (keys::KEY_KP_Enter, none, true, Some(Save)),
            (keys::KEY_Right, none, false, Some(Revert)),
            (keys::KEY_Tab, none, false, Some(Keep)),
            (keys::KEY_Shift_L, none, false, Some(Keep)),
            (keys::KEY_Tab, Mods::SHIFT, false, Some(Revert)),
            (keys::KEY_ISO_Left_Tab, Mods::SHIFT, false, Some(Save)),
            (keys::KEY_Home, none, false, Some(Revert)),
            (keys::KEY_End, none, false, Some(Save)),
            (keys::KEY_F6, none, false, None),
            (keys::KEY_F6, Mods::SHIFT, false, Some(Save)),
            (keys::KEY_Up, none, false, None),
            (keys::KEY_F6, none, false, Some(Revert)),
            (keys::KEY_space, none, true, Some(Revert)),
        ] {
            assert_eq!(
                key(&mut jwm, &mut backend, symbol, mods, repeat),
                expected,
                "key {symbol}"
            );
            assert_eq!(
                jwm.features.system_ui.selected_appearance_choice(),
                Some("@motion:normal")
            );
            assert_eq!(jwm.features.system_ui.search_query(), Some("motion"));
        }
        assert_eq!(key(&mut jwm, &mut backend, keys::KEY_n, none, false), None);
        assert_eq!(jwm.features.system_ui.search_query(), Some("motionn"));
        assert_eq!(
            key(&mut jwm, &mut backend, keys::KEY_F6, none, false),
            Some(Revert)
        );
        // The previously focused button vanished during a repaint. Its
        // activation cannot trigger a hidden decision or the row beneath it.
        backend.preview_buttons_visible = false;
        assert_eq!(
            key(&mut jwm, &mut backend, keys::KEY_Return, none, false),
            None
        );
        assert!(jwm.features.system_ui.is_appearance_picker());
        assert!(jwm.features.theme_preview.is_some());
    }

    #[test]
    fn status_bar_shell_routes_close_without_returning_to_hub() {
        use crate::jwm::features::ShellHubRoute;

        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        backend.compositor_enabled = true;
        let press_key = |jwm: &mut Jwm, backend: &mut ConfigureReplyBackend, keysym| {
            dispatch_shell_test_key(jwm, backend, &input, keysym, Mods::empty(), false);
        };

        jwm.open_shell_from_status_bar(&mut backend, Some(ShellHubRoute::Theme))
            .unwrap();
        assert!(jwm.features.system_ui.is_theme_picker());
        press_key(&mut jwm, &mut backend, keys::KEY_Escape);
        assert!(!jwm.features.system_ui.is_active());

        jwm.open_shell_from_status_bar(&mut backend, None).unwrap();
        press_key(&mut jwm, &mut backend, keys::KEY_t);
        assert!(jwm.features.system_ui.is_theme_picker());
        press_key(&mut jwm, &mut backend, keys::KEY_Escape);
        assert!(jwm.features.system_ui.is_control_center());

        press_key(&mut jwm, &mut backend, keys::KEY_t);
        jwm.open_shell_from_status_bar(&mut backend, Some(ShellHubRoute::Calendar))
            .unwrap();
        assert!(jwm.features.system_ui.is_calendar());
        press_key(&mut jwm, &mut backend, keys::KEY_Escape);
        assert!(!jwm.features.system_ui.is_active());

        jwm.open_shell_from_status_bar(&mut backend, Some(ShellHubRoute::Notifications))
            .unwrap();
        assert!(jwm.features.system_ui.is_notification_center());
        jwm.dismiss_system_ui_from_pointer(&mut backend);
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn notification_quiet_keys_work_on_an_empty_inbox_and_respect_search() {
        use crate::jwm::features::SystemUiState;
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui =
            SystemUiState::notification_center(&jwm.features.notifications, 1_000);
        jwm.do_not_disturb = false;
        let mut key = |jwm: &mut Jwm, sym, repeat| {
            dispatch_shell_test_key(jwm, &mut backend, &input, sym, Mods::empty(), repeat);
        };
        for (sym, minutes) in [(keys::KEY_F1, 15), (keys::KEY_F2, 30), (keys::KEY_F3, 60)] {
            key(&mut jwm, sym, true);
            assert!(!jwm.do_not_disturb);
            key(&mut jwm, sym, false);
            let delay = jwm
                .features
                .notifications
                .quiet_wakeup(std::time::Instant::now())
                .unwrap()
                .as_secs();
            assert!((minutes * 60 - 5..=minutes * 60).contains(&delay));
            key(&mut jwm, keys::KEY_slash, false);
            key(&mut jwm, keys::KEY_q, false);
            assert_eq!(jwm.features.system_ui.search_query(), Some("q"));
            key(&mut jwm, keys::KEY_Escape, false);
            key(&mut jwm, keys::KEY_q, true);
            assert!(jwm.do_not_disturb);
            key(&mut jwm, keys::KEY_q, false);
            assert!(!jwm.do_not_disturb);
        }
        assert!(jwm.features.system_ui.is_notification_center());
    }

    #[test]
    fn notification_copy_keeps_history_and_actions_and_modified_c_never_clears() {
        let (mut jwm, mut backend, input, id) = notification_copy_fixture();
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Right,
            Mods::empty(),
            false,
        );
        let selected = jwm.features.system_ui.selected_notification();
        let record = jwm.features.notifications.get(id).unwrap().clone();
        assert!(
            backend
                .system_ui_hint
                .as_ref()
                .unwrap()
                .contains("Ctrl+C copy message")
        );
        let ctrl = Mods::CONTROL | Mods::CAPS | Mods::NUMLOCK;
        dispatch_shell_test_key(&mut jwm, &mut backend, &input, keys::KEY_c, ctrl, false);
        assert_eq!(
            backend.clipboard_text_attempts,
            ["Builder\nBuild completed\nSaved output 42"]
        );
        assert_eq!(jwm.features.notifications.get(id), Some(&record));
        assert_eq!(jwm.features.system_ui.selected_notification(), selected);
        assert!(jwm.features.system_ui.is_notification_center());
        assert!(
            matches!(jwm.features.clipboard.get(0), Some(crate::jwm::features::ClipboardEntry::Text { text, .. }) if text == "Builder\nBuild completed\nSaved output 42")
        );
        dispatch_shell_test_key(&mut jwm, &mut backend, &input, keys::KEY_c, ctrl, true);
        for mods in [
            Mods::CONTROL | Mods::SHIFT,
            Mods::ALT,
            Mods::SUPER,
            Mods::SHIFT,
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, keys::KEY_c, mods, false);
        }
        assert_eq!(backend.clipboard_text_attempts.len(), 1);
        assert_eq!(jwm.features.notifications.get(id), Some(&record));
        assert!(backend.window_ops.closed.lock().unwrap().is_empty());
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::empty(),
            false,
        );
        assert!(jwm.features.notifications.is_empty());
    }

    #[test]
    fn notification_copy_preserves_original_query_selection_and_shifted_input() {
        use crate::jwm::features::system_ui::NotificationEdit;

        let (mut jwm, mut backend, input, id) = notification_copy_fixture();
        jwm.features.system_ui.edit_notification_query(
            &jwm.features.notifications,
            NotificationEdit::Search("Build"),
        );
        jwm.sync_system_ui(&mut backend);
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::CONTROL,
            false,
        );
        assert_eq!(
            backend.clipboard_text_attempts.last().unwrap(),
            "Builder\nBuild completed\nSaved output 42"
        );
        assert_eq!(jwm.features.system_ui.search_query(), Some("Build"));
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_u,
            Mods::CONTROL,
            false,
        );
        let original = "Cafe\u{301}👩🏽‍💻";
        for ch in original.chars() {
            let key = if ch.is_ascii() {
                ch.to_ascii_lowercase() as u32
            } else {
                0x0100_0000 | ch as u32
            };
            let mods = if ch.is_ascii_uppercase() {
                Mods::SHIFT
            } else {
                Mods::empty()
            };
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, mods, false);
        }
        assert_eq!(jwm.features.system_ui.search_query(), Some(original));
        assert_eq!(jwm.features.system_ui.selected_notification(), None);
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_a,
            Mods::CONTROL,
            false,
        );
        assert!(
            backend
                .system_ui_hint
                .as_ref()
                .unwrap()
                .contains("Ctrl+C copy selection")
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::CONTROL,
            false,
        );
        assert_eq!(backend.clipboard_text_attempts.last().unwrap(), original);
        assert_eq!(jwm.features.system_ui.search_query(), Some(original));
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_End,
            Mods::CONTROL,
            false,
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Left,
            Mods::SHIFT,
            false,
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::CONTROL,
            false,
        );
        assert_eq!(backend.clipboard_text_attempts.last().unwrap(), "👩🏽‍💻");
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_u,
            Mods::CONTROL,
            false,
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::SHIFT,
            false,
        );
        assert_eq!(jwm.features.system_ui.search_query(), Some("C"));
        for mods in [Mods::CONTROL | Mods::SHIFT, Mods::ALT, Mods::SUPER] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, keys::KEY_c, mods, false);
            assert_eq!(jwm.features.system_ui.search_query(), Some("C"));
        }
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::empty(),
            false,
        );
        assert_eq!(jwm.features.system_ui.search_query(), Some("Cc"));
        assert!(jwm.features.notifications.get(id).is_some());
        assert_eq!(backend.clipboard_text_attempts.len(), 3);
    }

    #[test]
    fn notification_copy_rejects_unseen_replacements_and_respects_bindings() {
        use crate::jwm::features::notifications::NotificationRequest;
        use crate::jwm::features::system_ui::NotificationEdit;
        use crate::jwm::types::WMKey;

        let (mut jwm, mut backend, input, id) = notification_copy_fixture();
        jwm.features.system_ui.edit_notification_query(
            &jwm.features.notifications,
            NotificationEdit::Search("title:Build"),
        );
        jwm.sync_system_ui(&mut backend);
        jwm.post_notification(
            &mut backend,
            &NotificationRequest {
                replaces_id: id,
                app: "Other".into(),
                summary: "Changed".into(),
                body: "New message".into(),
                ..Default::default()
            },
            1_000,
        );
        assert!(jwm.system_ui_dirty);
        for _ in 0..2 {
            dispatch_shell_test_key(
                &mut jwm,
                &mut backend,
                &input,
                keys::KEY_c,
                Mods::CONTROL,
                false,
            );
        }
        assert!(backend.clipboard_text_attempts.is_empty());
        assert_eq!(jwm.features.system_ui.selected_notification(), None);
        assert!(jwm.features.notifications.get(id).is_some());
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_u,
            Mods::CONTROL,
            false,
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::CONTROL,
            false,
        );
        assert_eq!(
            backend.clipboard_text_attempts,
            ["Other\nChanged\nNew message"]
        );
        jwm.key_bindings.push(WMKey::new(
            Mods::CONTROL,
            keys::KEY_c,
            Some(Jwm::notification_center),
            WMArgEnum::Int(0),
        ));
        jwm.sync_system_ui(&mut backend);
        assert!(
            !backend
                .system_ui_hint
                .as_ref()
                .unwrap()
                .contains("Ctrl+C copy")
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::CONTROL,
            false,
        );
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(backend.clipboard_text_attempts.len(), 1);
        assert!(jwm.features.notifications.get(id).is_some());
    }

    #[test]
    fn notification_copy_handles_backend_failure_and_locked_outputs() {
        use crate::jwm::features::SystemUiState;

        let (mut jwm, mut backend, input, id) = notification_copy_fixture();
        backend.accept_clipboard_text = false;
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::CONTROL,
            false,
        );
        assert_eq!(backend.clipboard_text_attempts.len(), 1);
        assert!(jwm.features.clipboard.is_empty());
        assert!(
            matches!(&jwm.features.system_ui, SystemUiState::ListPanel { message, .. } if message == "Could not copy text")
        );
        assert!(jwm.features.notifications.get(id).is_some());
        backend.session_locked = true;
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::CONTROL,
            false,
        );
        backend.session_locked = false;
        let number = jwm.state.monitors[jwm.state.sel_mon.unwrap()].num;
        jwm.features.monitor_lock.lock(number, (0, 0, 800, 600));
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::CONTROL,
            false,
        );
        jwm.features.monitor_lock.unlock(number);
        jwm.features.system_ui = SystemUiState::lock();
        jwm.copy_selected_notification(&mut backend);
        assert_eq!(backend.clipboard_text_attempts.len(), 1);
        assert!(jwm.features.notifications.get(id).is_some());
    }

    #[test]
    fn notification_copy_in_grouped_view_keeps_the_group_and_its_confirmation() {
        use crate::jwm::features::notifications::NotificationRequest;

        let (mut jwm, mut backend, input, id) = notification_copy_fixture();
        let monitor = jwm.state.sel_mon.unwrap();
        let geometry = &mut jwm.state.monitors[monitor].geometry;
        geometry.m_w = 1280;
        geometry.m_h = 800;
        geometry.w_w = 1280;
        geometry.w_h = 800;
        jwm.s_w = 1280;
        jwm.s_h = 800;
        jwm.features.notifications.push(
            &NotificationRequest {
                app: "Builder".into(),
                summary: "Another message".into(),
                ..Default::default()
            },
            2_000,
            false,
        );
        jwm.features
            .system_ui
            .refresh_notification_center(&jwm.features.notifications, 2_000);
        jwm.sync_system_ui(&mut backend);
        jwm.features
            .system_ui
            .toggle_notice_groups(&jwm.features.notifications, None);
        jwm.sync_system_ui(&mut backend);
        assert!(jwm.features.system_ui.notifications_grouped());
        assert_eq!(
            jwm.features
                .system_ui
                .selected_notification_cursor()
                .map(|(id, _)| id),
            Some(id)
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::CONTROL,
            false,
        );
        assert_eq!(
            backend.clipboard_text_attempts,
            ["Builder\nBuild completed\nSaved output 42"]
        );
        assert_eq!(jwm.features.notifications.len(), 2);
        assert!(jwm.features.system_ui.notifications_grouped());
        jwm.features
            .system_ui
            .request_notice_clear(&jwm.features.notifications, id);
        jwm.sync_system_ui(&mut backend);
        assert_eq!(jwm.features.system_ui.notice_clear_pending(), Some(id));
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::CONTROL,
            false,
        );
        assert_eq!(backend.clipboard_text_attempts.len(), 1);
        assert_eq!(jwm.features.notifications.len(), 2);
        assert_eq!(jwm.features.system_ui.notice_clear_pending(), Some(id));
    }

    #[test]
    fn notification_sender_mute_respects_search_selection_repeats_and_unseen_updates() {
        use crate::jwm::features::{SystemUiState, notifications::NotificationRequest};
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        let id = jwm.features.notifications.push(
            &NotificationRequest {
                app: "Mail".into(),
                summary: "New message".into(),
                ..Default::default()
            },
            1_000,
            false,
        );
        jwm.features.system_ui =
            SystemUiState::notification_center(&jwm.features.notifications, 1_000);
        let mut press = |jwm: &mut Jwm, key, mods, repeat| {
            dispatch_shell_test_key(jwm, &mut backend, &input, key, mods, repeat);
        };
        let none = Mods::empty();
        jwm.mark_system_ui_dirty();
        press(&mut jwm, keys::KEY_m, none, false);
        press(&mut jwm, keys::KEY_m, Mods::CONTROL, false);
        assert!(
            jwm.features
                .system_ui
                .overlay_parts()
                .hint
                .contains("m mute 1h")
        );
        press(&mut jwm, keys::KEY_m, none, false);
        press(&mut jwm, keys::KEY_m, none, true);
        let muted = jwm.features.system_ui.overlay_parts();
        assert!(muted.items[0].contains("[quiet until "));
        assert!(muted.hint.contains("m unmute"));
        press(&mut jwm, keys::KEY_slash, none, false);
        press(&mut jwm, keys::KEY_m, none, false);
        assert_eq!(jwm.features.system_ui.search_query(), Some("m"));
        assert!(
            !jwm.features
                .system_ui
                .overlay_parts()
                .hint
                .contains("unmute")
        );
        press(&mut jwm, keys::KEY_Escape, none, false);
        assert!(
            jwm.features
                .system_ui
                .overlay_parts()
                .hint
                .contains("m unmute")
        );
        press(&mut jwm, keys::KEY_m, none, false);
        let restored = jwm.features.system_ui.overlay_parts();
        assert!(restored.hint.contains("m mute 1h"));
        assert!(!restored.items[0].contains("[quiet until "));
        assert_eq!(
            jwm.features.system_ui.selected_notification(),
            Some((id, None))
        );
        assert!(!jwm.features.notifications.get(id).unwrap().suppressed);
    }

    #[test]
    fn launcher_control_opens_without_toggling_and_returns_to_the_same_result() {
        use crate::jwm::features::ControlKind::DoNotDisturb;
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = repeat_test_launcher();
        for ch in "settings: dnd".chars() {
            jwm.features.system_ui.push_char(ch);
        }
        jwm.sync_system_ui(&mut backend);
        assert_eq!(
            jwm.features.system_ui.selected_launcher_control(),
            Some(DoNotDisturb)
        );
        let initial = jwm.do_not_disturb;
        jwm.apply_do_not_disturb(&mut backend, !initial, false);
        assert_eq!(
            jwm.features
                .system_ui
                .launcher_detail()
                .unwrap()
                .body
                .lines()
                .next(),
            Some(if initial { "Off" } else { "On" })
        );
        let none = Mods::empty();
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Return,
            none,
            false,
        );
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(DoNotDisturb)
        );
        jwm.refresh_open_control_center();
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_KP_Enter,
            none,
            true,
        );
        assert_ne!(jwm.do_not_disturb, initial);
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Escape,
            none,
            false,
        );
        assert_eq!(jwm.features.system_ui.search_query(), Some("settings: dnd"));
        assert_eq!(
            jwm.features.system_ui.selected_launcher_control(),
            Some(DoNotDisturb)
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_1,
            Mods::CONTROL,
            false,
        );
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(DoNotDisturb)
        );
        assert_ne!(jwm.do_not_disturb, initial);
        jwm.dismiss_system_ui_from_pointer(&mut backend);
        assert_eq!(jwm.features.system_ui.search_query(), Some("settings: dnd"));
        assert_eq!(
            jwm.features.system_ui.selected_launcher_control(),
            Some(DoNotDisturb)
        );
    }

    #[test]
    fn hub_search_owns_shortcuts_and_requires_explicit_activation() {
        use crate::jwm::features::{ControlKind, SystemUiState, system_ui::ControlCenterInputs};
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = SystemUiState::control_center(&ControlCenterInputs {
            shell_hub: true,
            ..Default::default()
        });
        let mut key = |jwm: &mut Jwm, k, mods, repeat| {
            dispatch_shell_test_key(jwm, &mut backend, &input, k, mods, repeat);
        };
        let none = Mods::empty();
        let original = jwm.features.system_ui.selected_control();
        key(&mut jwm, keys::KEY_slash, none, false);
        for k in [keys::KEY_d, keys::KEY_n, keys::KEY_d, keys::KEY_space] {
            key(&mut jwm, k, none, false);
        }
        assert_eq!(jwm.features.system_ui.search_query(), Some("dnd "));
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::DoNotDisturb)
        );
        let dnd = jwm.do_not_disturb;
        key(&mut jwm, keys::KEY_Return, none, true);
        assert_eq!(jwm.do_not_disturb, dnd);
        key(&mut jwm, keys::KEY_Return, none, false);
        assert_ne!(jwm.do_not_disturb, dnd);
        key(&mut jwm, keys::KEY_x, none, false);
        assert_eq!(jwm.features.system_ui.selected_control(), None);
        key(&mut jwm, keys::KEY_Return, none, false);
        assert_ne!(jwm.do_not_disturb, dnd);
        key(&mut jwm, keys::KEY_w, Mods::CONTROL, false);
        assert_eq!(jwm.features.system_ui.search_query(), Some("dnd "));
        key(&mut jwm, keys::KEY_Escape, none, false);
        assert_eq!(jwm.features.system_ui.selected_control(), original);
        key(&mut jwm, keys::KEY_f, Mods::CONTROL, false);
        key(&mut jwm, keys::KEY_t, none, false);
        key(&mut jwm, keys::KEY_u, Mods::CONTROL, false);
        assert_eq!(jwm.features.system_ui.search_query(), Some(""));
    }

    #[test]
    fn hub_search_requires_a_fresh_radio_press_and_ends_drags_before_refiltering() {
        use crate::jwm::features::{
            BluetoothState, ControlKind, SystemUiState, system_ui::ControlCenterInputs,
        };
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.connectivity.bluetooth = BluetoothState {
            present: true,
            powered: true,
        };
        jwm.features.system_ui = SystemUiState::control_center(&ControlCenterInputs {
            shell_hub: true,
            bluetooth: Some(&jwm.features.connectivity.bluetooth),
            volume: Some((42, false)),
            ..Default::default()
        });
        let mut key = |jwm: &mut Jwm, k, mods, repeat| {
            dispatch_shell_test_key(jwm, &mut backend, &input, k, mods, repeat);
        };
        let none = Mods::empty();
        key(&mut jwm, keys::KEY_slash, none, false);
        for k in [
            keys::KEY_b,
            keys::KEY_l,
            keys::KEY_u,
            keys::KEY_e,
            keys::KEY_t,
        ] {
            key(&mut jwm, k, none, false);
        }
        assert_eq!(
            jwm.features.system_ui.selected_control(),
            Some(ControlKind::Bluetooth)
        );
        key(&mut jwm, keys::KEY_Right, none, false);
        assert!(jwm.features.system_ui.control_is_armed());
        key(&mut jwm, keys::KEY_Right, none, true);
        assert!(jwm.features.system_ui.control_is_armed());
        key(&mut jwm, keys::KEY_u, Mods::CONTROL, false);
        assert!(!jwm.features.system_ui.control_is_armed());
        for edit in [keys::KEY_u, keys::KEY_w, keys::KEY_BackSpace] {
            for k in [keys::KEY_v, keys::KEY_o, keys::KEY_l] {
                key(&mut jwm, k, none, false);
            }
            assert_eq!(
                jwm.features.system_ui.selected_control(),
                Some(ControlKind::Volume)
            );
            jwm.control_slider_drag = Some(super::ControlSliderDrag {
                kind: ControlKind::Volume,
                last_percent: 42,
                text_origin_x: 100.,
            });
            key(&mut jwm, edit, Mods::CONTROL, false);
            assert_eq!(jwm.features.system_ui.search_query(), Some(""));
            assert!(jwm.control_slider_drag.is_none());
        }
    }

    #[test]
    fn notification_sender_scope_respects_shortcuts_and_repeat_in_search() {
        use crate::jwm::features::{SystemUiState, notifications::NotificationRequest};
        use crate::jwm::types::WMKey;
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.notifications.push(
            &NotificationRequest {
                app: "Updates".into(),
                summary: "Ready".into(),
                ..Default::default()
            },
            1000,
            false,
        );
        jwm.features.system_ui =
            SystemUiState::notification_center(&jwm.features.notifications, 1000);
        let mut press = |jwm: &mut Jwm, key, repeat| {
            dispatch_shell_test_key(jwm, &mut backend, &input, key, Mods::empty(), repeat);
        };
        press(&mut jwm, keys::KEY_slash, false);
        press(&mut jwm, keys::KEY_r, false);
        press(&mut jwm, keys::KEY_F4, false);
        press(&mut jwm, keys::KEY_F4, true);
        assert_eq!(jwm.features.system_ui.notice_scope_app(), Some("Updates"));
        press(&mut jwm, keys::KEY_c, false);
        assert_eq!(jwm.features.system_ui.search_query(), Some("c"));
        press(&mut jwm, keys::KEY_Escape, false);
        assert_eq!(jwm.features.system_ui.search_query(), Some("r"));
        assert_eq!(jwm.features.notifications.len(), 1);
        jwm.key_bindings.push(WMKey::new(
            Mods::empty(),
            keys::KEY_F4,
            Some(Jwm::notification_center),
            WMArgEnum::Int(0),
        ));
        press(&mut jwm, keys::KEY_F4, false);
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn notification_shortcuts_filter_before_typing_and_never_run_an_action() {
        use crate::jwm::features::{
            SystemUiState,
            notifications::{NotificationAction, NotificationRequest},
        };
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        let mut post = |urgent| {
            jwm.features.notifications.push(
                &NotificationRequest {
                    app: "Updates".into(),
                    summary: "Update available".into(),
                    urgency: if urgent { 2 } else { 1 },
                    actions: if urgent {
                        Vec::new()
                    } else {
                        vec![NotificationAction {
                            key: "default".into(),
                            label: "Restart".into(),
                        }]
                    },
                    ..Default::default()
                },
                1_000,
                false,
            )
        };
        let alert = post(true);
        let action = post(false);
        jwm.features.system_ui =
            SystemUiState::notification_center(&jwm.features.notifications, 1_000);
        let mut press = |jwm: &mut Jwm, key| {
            dispatch_shell_test_key(jwm, &mut backend, &input, key, Mods::empty(), false);
        };
        for (symbol, query, selected) in [
            (keys::KEY_u, "is:critical ", alert),
            (keys::KEY_a, "has:actions ", action),
        ] {
            press(&mut jwm, symbol);
            assert_eq!(jwm.features.system_ui.search_query(), Some(query));
            assert_eq!(
                jwm.features.system_ui.selected_notification_cursor(),
                Some((selected, 0))
            );
            press(&mut jwm, keys::KEY_u);
            press(&mut jwm, keys::KEY_a);
            assert_eq!(
                jwm.features.system_ui.search_query().unwrap(),
                format!("{query}ua")
            );
            assert_eq!(jwm.features.system_ui.selected_notification(), None);
            press(&mut jwm, keys::KEY_Return);
            press(&mut jwm, keys::KEY_Escape);
            assert_eq!(jwm.features.system_ui.search_query(), None);
            assert!(jwm.features.notifications.get(alert).is_some());
            assert!(jwm.features.notifications.get(action).is_some());
        }
    }

    #[test]
    fn notification_search_treats_shortcut_characters_as_text_until_escape() {
        use crate::jwm::features::{SystemUiState, notifications::NotificationRequest};
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        let id = jwm.features.notifications.push(
            &NotificationRequest {
                summary: "CD 1".into(),
                ..Default::default()
            },
            1_000,
            false,
        );
        jwm.features.system_ui =
            SystemUiState::notification_center(&jwm.features.notifications, 1_000);
        let mut press = |jwm: &mut Jwm, key, mods| {
            dispatch_shell_test_key(jwm, &mut backend, &input, key, mods, false);
        };
        for key in [
            keys::KEY_slash,
            keys::KEY_c,
            keys::KEY_d,
            keys::KEY_space,
            keys::KEY_1,
        ] {
            press(&mut jwm, key, Mods::empty());
        }
        assert_eq!(jwm.features.system_ui.search_query(), Some("cd 1"));
        assert_eq!(
            jwm.features.system_ui.selected_notification(),
            Some((id, None))
        );
        press(&mut jwm, keys::KEY_w, Mods::CONTROL);
        assert_eq!(jwm.features.system_ui.search_query(), Some("cd "));
        jwm.arm_system_ui_query_replace();
        press(&mut jwm, keys::KEY_d, Mods::empty());
        assert_eq!(jwm.features.system_ui.search_query(), Some("d"));
        press(&mut jwm, keys::KEY_u, Mods::CONTROL);
        press(&mut jwm, keys::KEY_BackSpace, Mods::empty());
        assert_eq!(jwm.features.system_ui.search_query(), Some(""));
        press(&mut jwm, keys::KEY_Escape, Mods::empty());
        assert!(jwm.features.system_ui.is_notification_center());
        assert_eq!(jwm.features.system_ui.search_query(), None);
        press(&mut jwm, keys::KEY_f, Mods::CONTROL);
        assert_eq!(jwm.features.system_ui.search_query(), Some(""));
        press(&mut jwm, keys::KEY_Escape, Mods::empty());
        assert!(jwm.features.notifications.get(id).is_some());
        press(&mut jwm, keys::KEY_d, Mods::empty());
        assert!(jwm.features.notifications.get(id).is_none());
    }

    #[test]
    fn shared_search_keys_erase_emoji_without_leaving_a_modifier_or_joiner() {
        use crate::jwm::features::SystemUiState;
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        let originals = jwm.clipboard_json();
        for panel in [
            SystemUiState::clipboard_picker(&jwm.features.clipboard),
            repeat_test_launcher(),
            SystemUiState::notification_center(&jwm.features.notifications, 1_000),
        ] {
            jwm.features.system_ui = panel;
            let mut press = |jwm: &mut Jwm, key, repeat| {
                dispatch_shell_test_key(jwm, &mut backend, &input, key, Mods::empty(), repeat);
            };
            if jwm.features.system_ui.is_notification_center() {
                press(&mut jwm, keys::KEY_slash, false);
            }
            for ch in "字e\u{301}👩🏽‍💻".chars() {
                press(&mut jwm, 0x0100_0000 | ch as u32, false);
            }
            assert_eq!(jwm.features.system_ui.search_query(), Some("字e\u{301}👩🏽‍💻"));
            for (repeat, expected) in [(false, "字e\u{301}"), (true, "字"), (true, ""), (true, "")]
            {
                press(&mut jwm, keys::KEY_BackSpace, repeat);
                assert_eq!(jwm.features.system_ui.search_query(), Some(expected));
            }
        }
        assert_eq!(jwm.clipboard_json(), originals);
    }

    #[test]
    fn shell_query_editing_keeps_home_for_results_and_rechecks_clipboard_actions() {
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        let originals = jwm.clipboard_json();
        for panel in [
            repeat_test_launcher(),
            crate::jwm::features::SystemUiState::clipboard_picker(&jwm.features.clipboard),
        ] {
            jwm.features.system_ui = panel;
            let mut press = |jwm: &mut Jwm, key, mods, repeat| {
                dispatch_shell_test_key(jwm, &mut backend, &input, key, mods, repeat);
            };
            for ch in "drxfts".chars() {
                press(&mut jwm, ch as u32, Mods::empty(), false);
            }
            press(&mut jwm, keys::KEY_Home, Mods::empty(), false);
            assert_eq!(jwm.features.system_ui.search_cursor(), None);
            press(&mut jwm, keys::KEY_Home, Mods::CONTROL, false);
            for _ in 0..2 {
                press(&mut jwm, keys::KEY_Right, Mods::empty(), false);
            }
            press(&mut jwm, keys::KEY_Right, Mods::SHIFT, false);
            press(&mut jwm, keys::KEY_a, Mods::empty(), false);
            assert_eq!(jwm.features.system_ui.search_query(), Some("drafts"));
            assert_eq!(jwm.features.system_ui.search_cursor().unwrap().caret, 3);
            if jwm.features.system_ui.is_clipboard_picker() {
                assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(1));
            }
            press(&mut jwm, keys::KEY_z, Mods::CONTROL, false);
            let restored = jwm.features.system_ui.search_cursor().unwrap();
            assert_eq!((restored.anchor, restored.caret), (2, 3));
            press(&mut jwm, keys::KEY_y, Mods::CONTROL, false);
            press(&mut jwm, keys::KEY_End, Mods::SHIFT, false);
            press(&mut jwm, keys::KEY_Delete, Mods::empty(), false);
            assert_eq!(jwm.features.system_ui.search_query(), Some("dra"));
            press(&mut jwm, keys::KEY_Delete, Mods::empty(), true);
            assert_eq!(jwm.features.system_ui.search_query(), Some("dra"));
            assert_eq!(jwm.clipboard_json(), originals);
        }
    }

    #[test]
    fn word_navigation_and_replacement_do_not_leak_into_launcher_actions() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = repeat_test_launcher();
        for ch in "one two three".chars() {
            jwm.features.system_ui.push_char(ch);
        }
        let mut press = |jwm: &mut Jwm, key, mods| {
            dispatch_shell_test_key(jwm, &mut backend, &input, key, mods, false);
        };
        let ctrl = Mods::CONTROL;
        press(&mut jwm, keys::KEY_Left, ctrl);
        press(&mut jwm, keys::KEY_Left, ctrl | Mods::SHIFT);
        press(&mut jwm, keys::KEY_w, ctrl);
        assert_eq!(jwm.features.system_ui.search_query(), Some("one three"));
        press(&mut jwm, keys::KEY_Delete, ctrl);
        assert_eq!(jwm.features.system_ui.search_query(), Some("one "));
        press(&mut jwm, keys::KEY_a, ctrl);
        press(&mut jwm, keys::KEY_Left, Mods::empty());
        assert!(!jwm.system_ui_query_replace);
        press(&mut jwm, keys::KEY_BackSpace, Mods::empty());
        assert_eq!(jwm.features.system_ui.search_query(), Some("one "));
        press(&mut jwm, keys::KEY_a, Mods::empty());
        assert_eq!(jwm.features.system_ui.search_query(), Some("aone "));
        press(&mut jwm, keys::KEY_End, ctrl);
        assert_eq!(jwm.features.system_ui.search_cursor(), None);
    }

    #[test]
    fn query_undo_respects_panel_bindings_selection_and_repeats() {
        use crate::jwm::types::WMKey;
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = repeat_test_launcher();
        for ch in "first".chars() {
            jwm.features.system_ui.push_char(ch);
        }
        let mut press = |jwm: &mut Jwm, key, mods, repeat| {
            dispatch_shell_test_key(jwm, &mut backend, &input, key, mods, repeat);
        };
        let ctrl = Mods::CONTROL;
        press(&mut jwm, keys::KEY_a, ctrl, false);
        assert!(jwm.system_ui_query_replace);
        for mods in [Mods::CONTROL, Mods::ALT, Mods::SUPER] {
            press(&mut jwm, keys::KEY_x, mods, false);
            assert!(jwm.system_ui_query_replace);
            assert_eq!(jwm.features.system_ui.search_query(), Some("first"));
        }
        for key in [keys::KEY_n, keys::KEY_e, keys::KEY_w] {
            press(&mut jwm, key, Mods::empty(), false);
        }
        assert!(!jwm.system_ui_query_replace);
        assert_eq!(jwm.features.system_ui.search_query(), Some("new"));
        for (key, mods, repeat, expected) in [
            (keys::KEY_z, ctrl, false, "first"),
            (keys::KEY_z, ctrl, true, "first"),
            (keys::KEY_z, ctrl | Mods::SHIFT, false, "new"),
            (keys::KEY_u, ctrl, false, ""),
            (keys::KEY_z, ctrl, false, "new"),
            (keys::KEY_y, ctrl, false, ""),
            (keys::KEY_z, ctrl, false, "new"),
            (keys::KEY_Tab, ctrl, false, "apps:new"),
            (keys::KEY_z, ctrl, false, "new"),
            (keys::KEY_y, ctrl, false, "apps:new"),
        ] {
            press(&mut jwm, key, mods, repeat);
            assert_eq!(jwm.features.system_ui.search_query(), Some(expected));
        }
        jwm.key_bindings = vec![
            WMKey::new(
                ctrl,
                keys::KEY_z,
                Some(Jwm::app_launcher),
                WMArgEnum::Int(0),
            )
            .with_repeatable(false),
        ];
        press(&mut jwm, keys::KEY_z, ctrl, false);
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn query_undo_refilters_live_clipboard_entries_without_replaying_actions() {
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        let mut press = |jwm: &mut Jwm, key| {
            dispatch_shell_test_key(jwm, &mut backend, &input, key, Mods::CONTROL, false);
        };
        for ch in "drafts".chars() {
            jwm.features
                .system_ui
                .push_clipboard_query(ch, &jwm.features.clipboard);
        }
        assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(1));
        press(&mut jwm, keys::KEY_Tab);
        let filter = jwm.features.system_ui.clipboard_query().unwrap().to_owned();
        assert_ne!(filter, "drafts");
        press(&mut jwm, keys::KEY_z);
        assert_eq!(jwm.features.system_ui.clipboard_query(), Some("drafts"));
        press(&mut jwm, keys::KEY_y);
        assert_eq!(
            jwm.features.system_ui.clipboard_query(),
            Some(filter.as_str())
        );
        press(&mut jwm, keys::KEY_z);
        jwm.arm_system_ui_query_replace();
        jwm.type_system_ui_character('x');
        assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(0));
        assert!(jwm.features.clipboard.remove(1));
        jwm.features
            .system_ui
            .refresh_clipboard(&jwm.features.clipboard);
        let originals = jwm.clipboard_json();
        press(&mut jwm, keys::KEY_z);
        assert_eq!(jwm.features.system_ui.clipboard_query(), Some("drafts"));
        assert_eq!(jwm.features.system_ui.selected_clipboard(), None);
        press(&mut jwm, keys::KEY_Delete);
        assert!(jwm.features.system_ui.clipboard_clear_pending());
        for key in [keys::KEY_z, keys::KEY_y] {
            press(&mut jwm, key);
            assert!(jwm.features.system_ui.clipboard_clear_pending());
            assert_eq!(jwm.features.system_ui.clipboard_query(), Some("drafts"));
        }
        assert!(jwm.features.system_ui.cancel_clipboard_clear());
        press(&mut jwm, keys::KEY_y);
        assert_eq!(jwm.features.system_ui.clipboard_query(), Some("x"));
        assert_eq!(jwm.clipboard_json(), originals);
    }

    #[test]
    fn query_undo_survives_notice_refresh_and_ends_with_the_search() {
        use crate::jwm::features::{SystemUiState, notifications::NotificationRequest};
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        let id = jwm.features.notifications.push(
            &NotificationRequest {
                summary: "work".into(),
                ..Default::default()
            },
            1_000,
            false,
        );
        jwm.features.system_ui =
            SystemUiState::notification_center(&jwm.features.notifications, 1_000);
        let mut press = |jwm: &mut Jwm, key, mods| {
            dispatch_shell_test_key(jwm, &mut backend, &input, key, mods, false);
        };
        press(&mut jwm, keys::KEY_f, Mods::CONTROL);
        for ch in "work".chars() {
            press(&mut jwm, ch as u32, Mods::empty());
        }
        assert_eq!(
            jwm.features.system_ui.selected_notification(),
            Some((id, None))
        );
        press(&mut jwm, keys::KEY_a, Mods::CONTROL);
        press(&mut jwm, keys::KEY_Delete, Mods::empty());
        assert_eq!(jwm.features.system_ui.search_query(), Some(""));
        assert!(jwm.features.notifications.close(id));
        jwm.features
            .system_ui
            .refresh_notification_center(&jwm.features.notifications, 2_000);
        press(&mut jwm, keys::KEY_z, Mods::CONTROL);
        assert_eq!(jwm.features.system_ui.search_query(), Some("work"));
        assert_eq!(jwm.features.system_ui.selected_notification(), None);
        for (key, mods) in [
            (keys::KEY_BackSpace, Mods::empty()),
            (keys::KEY_w, Mods::CONTROL),
        ] {
            press(&mut jwm, keys::KEY_a, Mods::CONTROL);
            press(&mut jwm, key, mods);
            assert_eq!(jwm.features.system_ui.search_query(), Some(""));
            press(&mut jwm, keys::KEY_z, Mods::CONTROL);
            assert_eq!(
                jwm.features.system_ui.selected_search_text(false),
                Some("work")
            );
            assert_eq!(jwm.features.system_ui.selected_notification(), None);
        }
        press(&mut jwm, keys::KEY_Escape, Mods::empty());
        press(&mut jwm, keys::KEY_f, Mods::CONTROL);
        press(&mut jwm, keys::KEY_z, Mods::CONTROL);
        assert_eq!(jwm.features.system_ui.search_query(), Some(""));
    }

    #[test]
    fn search_shortcuts_repeat_by_word_and_respect_query_selection() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = repeat_test_launcher();
        for ch in "first\u{3000}第二  third  ".chars() {
            jwm.features.system_ui.push_char(ch);
        }
        for (key, repeat, expected) in [
            (keys::KEY_BackSpace, false, "first\u{3000}第二  "),
            (keys::KEY_BackSpace, true, "first\u{3000}"),
            (keys::KEY_w, false, ""),
            (keys::KEY_w, true, ""),
            (keys::KEY_u, false, ""),
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::CONTROL, repeat);
            assert_eq!(jwm.features.system_ui.search_query(), Some(expected));
        }
        for (key, select) in [(keys::KEY_u, false), (keys::KEY_w, true)] {
            for ch in "clear both".chars() {
                jwm.features.system_ui.push_char(ch);
            }
            if select {
                jwm.arm_system_ui_query_replace();
            }
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::CONTROL, false);
            assert_eq!(jwm.features.system_ui.search_query(), Some(""));
            assert!(!jwm.system_ui_query_replace);
        }
    }

    #[test]
    fn configured_panel_toggle_precedes_word_deletion_even_on_repeat() {
        use crate::jwm::types::WMKey;

        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = repeat_test_launcher();
        jwm.features.system_ui.push_char('a');
        jwm.key_bindings = vec![
            WMKey::new(
                Mods::CONTROL,
                keys::KEY_w,
                Some(Jwm::app_launcher),
                WMArgEnum::Int(0),
            )
            .with_repeatable(false),
        ];
        input.select(keys::KEY_w);
        jwm.on_key_press_internal_with_repeat(&mut backend, 1, Mods::CONTROL.bits(), true)
            .unwrap();
        assert_eq!(jwm.features.system_ui.search_query(), Some("a"));
        jwm.on_key_press_internal(&mut backend, 1, Mods::CONTROL.bits())
            .unwrap();
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn clipboard_reset_from_an_empty_unmarked_filter_restores_rows_without_arming_one() {
        for scrim in [false, true] {
            let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
            let before = jwm.clipboard_json();
            let mut press = |jwm: &mut Jwm, key, mods| {
                dispatch_shell_test_key(jwm, &mut backend, &input, key, mods, false);
            };
            if scrim {
                press(&mut jwm, keys::KEY_a, Mods::CONTROL);
            }
            for ch in "is:unmarked".chars() {
                press(&mut jwm, ch as u32, Mods::empty());
            }
            if !scrim {
                press(&mut jwm, keys::KEY_a, Mods::CONTROL);
            }
            assert!(jwm.features.system_ui.clipboard_details().is_empty());
            assert_eq!(jwm.features.system_ui.clipboard_marks().unwrap().len(), 3);
            if scrim {
                jwm.dismiss_system_ui_from_pointer(&mut backend);
            } else {
                press(&mut jwm, keys::KEY_Escape, Mods::empty());
            }
            let panel = &jwm.features.system_ui;
            assert_eq!(panel.clipboard_query(), Some("is:unmarked"));
            assert!(panel.clipboard_marks().is_none());
            assert_eq!(panel.clipboard_details().len(), 3);
            assert_eq!(panel.selected_clipboard(), None);
            dispatch_shell_test_key(
                &mut jwm,
                &mut backend,
                &input,
                keys::KEY_Delete,
                Mods::empty(),
                false,
            );
            assert_eq!(jwm.clipboard_json(), before);
        }
    }

    #[test]
    fn clipboard_marks_follow_filters_ignore_repeats_and_cancel_before_closing() {
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        let before = jwm.clipboard_json();
        let mut press = |jwm: &mut Jwm, key, mods, repeat| {
            dispatch_shell_test_key(jwm, &mut backend, &input, key, mods, repeat);
        };
        for repeat in [false, true] {
            press(
                &mut jwm,
                keys::KEY_space,
                Mods::CONTROL | Mods::CAPS,
                repeat,
            );
        }
        press(&mut jwm, keys::KEY_c, Mods::empty(), false);
        press(&mut jwm, keys::KEY_d, Mods::empty(), false);
        press(&mut jwm, keys::KEY_space, Mods::CONTROL, false);
        press(&mut jwm, keys::KEY_Tab, Mods::CONTROL, false);
        let selection = jwm.features.system_ui.clipboard_marks().unwrap();
        assert_eq!(
            selection.joined(&jwm.features.clipboard).unwrap(),
            "other text\ncd drafts"
        );
        assert_eq!(jwm.clipboard_json(), before);
        press(&mut jwm, keys::KEY_Escape, Mods::empty(), false);
        assert!(jwm.features.system_ui.clipboard_marks().is_none());
        assert!(jwm.features.system_ui.is_clipboard_picker());
        assert_eq!(jwm.clipboard_json(), before);
        press(&mut jwm, keys::KEY_Escape, Mods::empty(), false);
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn clipboard_select_all_appends_matches_once_without_copying_or_replacing_the_query() {
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        let before = jwm.clipboard_json();
        let mut press = |jwm: &mut Jwm, key, mods, repeat| {
            dispatch_shell_test_key(jwm, &mut backend, &input, key, mods, repeat);
        };
        press(&mut jwm, keys::KEY_space, Mods::CONTROL, false);
        press(&mut jwm, keys::KEY_c, Mods::empty(), false);
        press(&mut jwm, keys::KEY_d, Mods::empty(), false);
        press(&mut jwm, keys::KEY_a, Mods::CONTROL, true);
        assert_eq!(jwm.features.system_ui.clipboard_marks().unwrap().len(), 1);
        jwm.mark_system_ui_dirty();
        press(&mut jwm, keys::KEY_a, Mods::CONTROL, false);
        assert_eq!(jwm.features.system_ui.clipboard_marks().unwrap().len(), 1);
        for mods in [Mods::CONTROL | Mods::CAPS, Mods::CONTROL] {
            press(&mut jwm, keys::KEY_a, mods, false);
            let selection = jwm.features.system_ui.clipboard_marks().unwrap();
            assert_eq!(
                selection.joined(&jwm.features.clipboard).unwrap(),
                "other text\ncd drafts\ncd documents"
            );
            assert_eq!(jwm.features.system_ui.clipboard_query(), Some("cd"));
            assert_eq!(jwm.clipboard_json(), before);
        }
        press(&mut jwm, keys::KEY_Escape, Mods::empty(), false);
        assert!(jwm.features.system_ui.clipboard_marks().is_none());
        assert_eq!(jwm.features.system_ui.clipboard_query(), Some("cd"));
    }

    #[test]
    fn clipboard_separator_shortcuts_keep_the_filter_and_defer_to_custom_bindings() {
        use crate::jwm::types::WMKey;
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        let before = jwm.clipboard_json();
        let press = |jwm: &mut Jwm, backend: &mut _, key, mods, repeat| {
            dispatch_shell_test_key(jwm, backend, &input, key, mods, repeat);
        };
        for (key, mods) in [
            (keys::KEY_space, Mods::CONTROL),
            (keys::KEY_c, Mods::empty()),
            (keys::KEY_space, Mods::CONTROL),
            (keys::KEY_x, Mods::empty()),
        ] {
            press(&mut jwm, &mut backend, key, mods, false);
        }
        for (key, mods, repeat, expected) in [
            (keys::KEY_F3, Mods::empty(), false, "other text, cd drafts"),
            (keys::KEY_F2, Mods::empty(), true, "other text, cd drafts"),
            (keys::KEY_F1, Mods::SHIFT, false, "other text, cd drafts"),
            (keys::KEY_F4, Mods::CAPS, false, "other text\tcd drafts"),
            (keys::KEY_F5, Mods::empty(), true, "other text\tcd drafts"),
            (keys::KEY_F5, Mods::SHIFT, false, "other text\tcd drafts"),
            (
                keys::KEY_F5,
                Mods::empty(),
                false,
                "\"other text\",\"cd drafts\"",
            ),
            (
                keys::KEY_F6,
                Mods::empty(),
                true,
                r#""other text","cd drafts""#,
            ),
            (
                keys::KEY_F6,
                Mods::SHIFT,
                false,
                r#""other text","cd drafts""#,
            ),
            (
                keys::KEY_F6,
                Mods::empty(),
                false,
                r#"["other text","cd drafts"]"#,
            ),
            (keys::KEY_F2, Mods::empty(), false, "other text cd drafts"),
            (keys::KEY_F1, Mods::empty(), false, "other text\ncd drafts"),
        ] {
            press(&mut jwm, &mut backend, key, mods, repeat);
            assert_eq!(
                jwm.features
                    .system_ui
                    .clipboard_marks()
                    .unwrap()
                    .joined(&jwm.features.clipboard)
                    .unwrap(),
                expected
            );
            assert_eq!(jwm.features.system_ui.clipboard_query(), Some("cx"));
            assert_eq!(before, jwm.clipboard_json());
        }
        jwm.key_bindings.push(WMKey::new(
            Mods::empty(),
            keys::KEY_F2,
            Some(Jwm::clipboard_picker),
            WMArgEnum::Int(0),
        ));
        press(&mut jwm, &mut backend, keys::KEY_F2, Mods::empty(), false);
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(before, jwm.clipboard_json());
    }

    #[test]
    fn clipboard_formats_require_marks_and_respect_reserved_function_keys() {
        use crate::jwm::types::WMKey;
        for key in [keys::KEY_F4, keys::KEY_F5, keys::KEY_F6] {
            let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
            let before = jwm.clipboard_json();
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::empty(), false);
            assert!(jwm.features.system_ui.is_clipboard_picker());
            assert!(jwm.features.system_ui.clipboard_marks().is_none());
            jwm.key_bindings.push(WMKey::new(
                Mods::empty(),
                key,
                Some(Jwm::clipboard_picker),
                WMArgEnum::Int(0),
            ));
            dispatch_shell_test_key(
                &mut jwm,
                &mut backend,
                &input,
                keys::KEY_a,
                Mods::CONTROL,
                false,
            );
            assert!(jwm.features.system_ui.clipboard_marks().is_some());
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::empty(), false);
            assert!(!jwm.features.system_ui.is_active());
            assert_eq!(before, jwm.clipboard_json());
        }
    }

    #[test]
    fn clipboard_order_keys_move_one_mark_across_a_filter_and_respect_panel_bindings() {
        use crate::jwm::types::WMKey;
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        let before = jwm.clipboard_json();
        let press = |jwm: &mut Jwm, backend: &mut _, key, mods, repeat| {
            dispatch_shell_test_key(jwm, backend, &input, key, mods, repeat);
        };
        for (key, mods) in [
            (keys::KEY_space, Mods::CONTROL),
            (keys::KEY_c, Mods::empty()),
            (keys::KEY_space, Mods::CONTROL),
            (keys::KEY_Down, Mods::empty()),
            (keys::KEY_space, Mods::CONTROL),
            (keys::KEY_F3, Mods::empty()),
        ] {
            press(&mut jwm, &mut backend, key, mods, false);
        }
        let row = jwm.features.system_ui.clipboard_target().unwrap();
        let joined = |jwm: &Jwm| {
            jwm.features
                .system_ui
                .clipboard_marks()
                .unwrap()
                .joined(&jwm.features.clipboard)
                .unwrap()
        };
        assert_eq!(joined(&jwm), "other text, cd drafts, cd documents");
        for repeat in [false, true] {
            press(
                &mut jwm,
                &mut backend,
                keys::KEY_Up,
                Mods::CONTROL | Mods::CAPS,
                repeat,
            );
        }
        assert_eq!(joined(&jwm), "other text, cd documents, cd drafts");
        press(&mut jwm, &mut backend, keys::KEY_Up, Mods::CONTROL, false);
        assert_eq!(joined(&jwm), "cd documents, other text, cd drafts");
        assert_eq!(jwm.features.system_ui.clipboard_target(), Some(row));
        assert_eq!(jwm.features.system_ui.clipboard_query(), Some("c"));
        press(&mut jwm, &mut backend, keys::KEY_Down, Mods::CONTROL, false);
        assert_eq!(joined(&jwm), "other text, cd documents, cd drafts");
        jwm.key_bindings.push(WMKey::new(
            Mods::CONTROL,
            keys::KEY_Up,
            Some(Jwm::clipboard_picker),
            WMArgEnum::Int(0),
        ));
        press(&mut jwm, &mut backend, keys::KEY_Up, Mods::CONTROL, false);
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(jwm.clipboard_json(), before);
    }

    #[test]
    fn clipboard_edge_keys_cross_hidden_marks_and_reject_stale_or_reserved_moves() {
        use crate::backend::api::{ClipboardAction, MoveDirection};
        use crate::jwm::types::WMKey;
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        let before = jwm.clipboard_json();
        let edge = Mods::CONTROL | Mods::SHIFT;
        let press = |jwm: &mut Jwm, backend: &mut _, key, mods, repeat| {
            dispatch_shell_test_key(jwm, backend, &input, key, mods, repeat);
        };
        let marked = |jwm: &Jwm| {
            let marks = jwm.features.system_ui.clipboard_marks().unwrap();
            (
                marks.revision(),
                marks.joined(&jwm.features.clipboard).unwrap(),
            )
        };
        for (key, mods) in [
            (keys::KEY_a, Mods::CONTROL),
            (keys::KEY_F4, Mods::empty()),
            (keys::KEY_c, Mods::empty()),
            (keys::KEY_Down, Mods::empty()),
        ] {
            press(&mut jwm, &mut backend, key, mods, false);
        }
        let row = jwm.features.system_ui.clipboard_target().unwrap();
        let original = marked(&jwm);
        assert_eq!(original.1, "other text\tcd drafts\tcd documents");
        jwm.mark_system_ui_dirty();
        press(&mut jwm, &mut backend, keys::KEY_Up, edge, false);
        press(&mut jwm, &mut backend, keys::KEY_Up, edge, true);
        assert_eq!(marked(&jwm), original);
        press(
            &mut jwm,
            &mut backend,
            keys::KEY_Up,
            edge | Mods::CAPS,
            false,
        );
        jwm.apply_clipboard_action(
            &mut backend,
            original.0,
            ClipboardAction::MoveMarked(row.0, MoveDirection::Down),
        );
        assert_eq!(
            marked(&jwm),
            (original.0 + 1, "cd documents\tother text\tcd drafts".into())
        );
        press(&mut jwm, &mut backend, keys::KEY_Down, edge, false);
        assert_eq!(marked(&jwm), (original.0 + 2, original.1));
        assert_eq!(jwm.features.system_ui.clipboard_target(), Some(row));
        assert_eq!(jwm.features.system_ui.clipboard_query(), Some("c"));
        jwm.key_bindings.push(WMKey::new(
            edge,
            keys::KEY_Up,
            Some(Jwm::clipboard_picker),
            WMArgEnum::Int(0),
        ));
        press(&mut jwm, &mut backend, keys::KEY_Up, edge, false);
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(jwm.clipboard_json(), before);
    }

    #[test]
    fn clipboard_reverse_includes_hidden_marks_but_preserves_query_separator_and_history() {
        use crate::backend::api::{ClipboardAction, ClipboardSeparator};
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        let before = jwm.clipboard_json();
        let press = |jwm: &mut Jwm, backend: &mut _, key, mods, repeat| {
            dispatch_shell_test_key(jwm, backend, &input, key, mods, repeat);
        };
        let marked = |jwm: &Jwm| {
            let selection = jwm.features.system_ui.clipboard_marks().unwrap();
            (
                selection.revision(),
                selection.joined(&jwm.features.clipboard).unwrap(),
            )
        };
        press(
            &mut jwm,
            &mut backend,
            keys::KEY_space,
            Mods::CONTROL,
            false,
        );
        let single = marked(&jwm);
        press(&mut jwm, &mut backend, keys::KEY_r, Mods::CONTROL, false);
        assert_eq!(marked(&jwm), single);
        press(&mut jwm, &mut backend, keys::KEY_a, Mods::CONTROL, false);
        press(&mut jwm, &mut backend, keys::KEY_F3, Mods::empty(), false);
        press(&mut jwm, &mut backend, keys::KEY_c, Mods::empty(), false);
        let original = marked(&jwm);
        let row = jwm.features.system_ui.clipboard_target().unwrap();
        assert_eq!(original.1, "other text, cd drafts, cd documents");
        jwm.mark_system_ui_dirty();
        press(&mut jwm, &mut backend, keys::KEY_r, Mods::CONTROL, false);
        press(
            &mut jwm,
            &mut backend,
            keys::KEY_r,
            Mods::CONTROL | Mods::SHIFT,
            false,
        );
        assert_eq!(marked(&jwm), original);
        for repeat in [false, true] {
            press(
                &mut jwm,
                &mut backend,
                keys::KEY_r,
                Mods::CONTROL | Mods::CAPS,
                repeat,
            );
        }
        assert_eq!(
            marked(&jwm),
            (original.0 + 1, "cd documents, cd drafts, other text".into())
        );
        jwm.apply_clipboard_action(
            &mut backend,
            original.0,
            ClipboardAction::CopyMarked(ClipboardSeparator::Comma),
        );
        assert_eq!(jwm.features.system_ui.clipboard_target(), Some(row));
        assert_eq!(jwm.features.system_ui.clipboard_query(), Some("c"));
        press(
            &mut jwm,
            &mut backend,
            keys::KEY_Delete,
            Mods::CONTROL,
            false,
        );
        press(&mut jwm, &mut backend, keys::KEY_r, Mods::CONTROL, false);
        assert!(jwm.features.system_ui.clipboard_clear_pending());
        press(
            &mut jwm,
            &mut backend,
            keys::KEY_Escape,
            Mods::empty(),
            false,
        );
        assert_eq!(marked(&jwm).0, original.0 + 1);
        press(&mut jwm, &mut backend, keys::KEY_r, Mods::CONTROL, false);
        assert_eq!(marked(&jwm).1, original.1);
        assert_eq!(jwm.clipboard_json(), before);
    }

    #[test]
    fn clipboard_marks_defer_to_custom_panel_toggle() {
        use crate::jwm::types::WMKey;
        for key in [keys::KEY_space, keys::KEY_a, keys::KEY_r] {
            let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
            backend.compositor_enabled = true;
            jwm.key_bindings.push(
                WMKey::new(
                    Mods::CONTROL,
                    key,
                    Some(Jwm::session_menu),
                    WMArgEnum::Int(0),
                )
                .with_repeatable(false),
            );
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::CONTROL, true);
            assert!(jwm.features.system_ui.clipboard_marks().is_none());
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::CONTROL, false);
            assert!(jwm.features.system_ui.is_session_menu());
        }
    }

    #[test]
    fn typing_cancels_a_pressed_clipboard_filter() {
        use crate::backend::api::{ClipboardScope, SearchScope, SystemUiButton};
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        jwm.features.system_ui_button_down = Some(SystemUiButton::SearchScope(
            SearchScope::Clipboard(ClipboardScope::Pinned),
        ));
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::empty(),
            false,
        );
        assert_eq!(jwm.features.system_ui.clipboard_query(), Some("c"));
        assert_eq!(jwm.features.system_ui_button_down, None);
    }

    #[test]
    fn clipboard_filter_cycle_preserves_text_and_copy_identity_and_never_publishes() {
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        jwm.features.clipboard.record("https://example.test/cd", 6);
        jwm.features.clipboard.record("cd plan", 7);
        jwm.features.clipboard.toggle_pin(3).unwrap();
        let before = jwm.clipboard_json();
        let panel = &mut jwm.features.system_ui;
        panel.refresh_clipboard(&jwm.features.clipboard);
        panel.push_clipboard_query('C', &jwm.features.clipboard);
        jwm.arm_system_ui_query_replace();
        let ctrl = Mods::CONTROL | Mods::CAPS | Mods::NUMLOCK;
        for (key, mods, repeat, query, selected) in [
            (keys::KEY_Tab, ctrl, false, "is:pinned C", Some(3)),
            (keys::KEY_Tab, ctrl, true, "is:pinned C", Some(3)),
            (keys::KEY_d, Mods::empty(), false, "is:pinned Cd", Some(3)),
            (keys::KEY_Tab, ctrl, false, "type:link Cd", Some(1)),
            (keys::KEY_Tab, ctrl, false, "type:image Cd", None),
            (keys::KEY_Tab, ctrl, false, "is:multiline Cd", None),
            (keys::KEY_Tab, ctrl, false, "type:color Cd", None),
            (keys::KEY_ISO_Left_Tab, ctrl, false, "is:multiline Cd", None),
            (keys::KEY_ISO_Left_Tab, ctrl, false, "type:image Cd", None),
            (keys::KEY_ISO_Left_Tab, ctrl, false, "type:link Cd", Some(1)),
            (
                keys::KEY_Tab,
                ctrl | Mods::SHIFT,
                false,
                "is:pinned Cd",
                Some(3),
            ),
            (keys::KEY_Tab, ctrl | Mods::SHIFT, false, "Cd", Some(3)),
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, mods, repeat);
            assert_eq!(jwm.features.system_ui.clipboard_query(), Some(query));
            assert_eq!(jwm.features.system_ui.selected_clipboard(), selected);
            assert!(!jwm.system_ui_query_replace);
            assert!(jwm.features.system_ui.is_clipboard_picker());
            assert_eq!(jwm.clipboard_json(), before);
        }
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Delete,
            ctrl,
            false,
        );
        dispatch_shell_test_key(&mut jwm, &mut backend, &input, keys::KEY_Tab, ctrl, false);
        assert!(jwm.features.system_ui.clipboard_clear_pending());
        assert_eq!(jwm.features.system_ui.clipboard_query(), Some("Cd"));
        assert_eq!(jwm.clipboard_json(), before);
    }

    #[test]
    fn clipboard_pin_follows_the_copy_across_filtering_recopies_and_new_arrivals() {
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        for key in [keys::KEY_c, keys::KEY_d, keys::KEY_Down] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::empty(), false);
        }
        for repeat in [false, true] {
            dispatch_shell_test_key(
                &mut jwm,
                &mut backend,
                &input,
                keys::KEY_p,
                Mods::CONTROL,
                repeat,
            );
        }
        let snapshot = jwm.clipboard_json();
        assert_eq!(snapshot["entries"][2]["pinned"], true);
        let (pinned, _) = jwm.features.system_ui.clipboard_target().unwrap();
        assert!(jwm.features.clipboard.pinned_by_id(pinned));
        assert_eq!(snapshot["entries"][0]["preview"], "other text");
        assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(2));
        assert_eq!(jwm.features.system_ui.clipboard_query(), Some("cd"));
        jwm.features.clipboard.record("cd today", 1);
        jwm.features
            .system_ui
            .refresh_clipboard(&jwm.features.clipboard);
        assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(3));
        jwm.features.clipboard.record("cd documents", 1);
        jwm.features
            .system_ui
            .refresh_clipboard(&jwm.features.clipboard);
        assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(0));
        assert_eq!(jwm.clipboard_json()["entries"][0]["pinned"], true);
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_p,
            Mods::CONTROL,
            false,
        );
        assert_eq!(jwm.clipboard_json()["entries"][0]["pinned"], false);
        assert!(!jwm.features.clipboard.pinned_by_id(pinned));
    }

    #[test]
    fn clipboard_word_edit_rebuilds_results_and_preserves_clear_confirmation() {
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        for ch in "cd nothing".chars() {
            jwm.features
                .system_ui
                .push_clipboard_query(ch, &jwm.features.clipboard);
        }
        assert_eq!(jwm.features.system_ui.selected_clipboard(), None);
        input.select(keys::KEY_w);
        jwm.on_key_press_internal(&mut backend, 1, Mods::CONTROL.bits())
            .unwrap();
        assert_eq!(jwm.features.system_ui.clipboard_query(), Some("cd "));
        assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(1));
        assert!(
            jwm.features
                .system_ui
                .request_clipboard_clear(&jwm.features.clipboard, ClipboardClearScope::All)
        );
        input.select(keys::KEY_u);
        jwm.on_key_press_internal(&mut backend, 1, Mods::CONTROL.bits())
            .unwrap();
        assert!(jwm.features.system_ui.clipboard_clear_pending());
        assert_eq!(jwm.features.system_ui.clipboard_query(), Some("cd "));
        jwm.features.system_ui.cancel_clipboard_clear();
        jwm.on_key_press_internal(&mut backend, 1, Mods::CONTROL.bits())
            .unwrap();
        assert_eq!(jwm.features.system_ui.clipboard_query(), Some(""));
        assert_eq!(jwm.features.clipboard.len(), 3);
    }

    #[test]
    fn clipboard_typing_letters_spaces_and_modified_letters_never_deletes_history() {
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        for ch in "cd documents".chars() {
            dispatch_shell_test_key(
                &mut jwm,
                &mut backend,
                &input,
                ch as u32,
                Mods::empty(),
                false,
            );
        }
        assert_eq!(
            jwm.features.system_ui.clipboard_query(),
            Some("cd documents")
        );
        assert_eq!(jwm.features.clipboard.len(), 3);
        assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(2));
        for mods in [Mods::CONTROL, Mods::ALT, Mods::SUPER] {
            for keysym in [keys::KEY_c, keys::KEY_d, keys::KEY_space, keys::KEY_Return] {
                dispatch_shell_test_key(&mut jwm, &mut backend, &input, keysym, mods, false);
            }
        }
        assert_eq!(
            jwm.features.system_ui.clipboard_query(),
            Some("cd documents")
        );
        assert_eq!(jwm.features.clipboard.len(), 3);
        assert!(jwm.features.system_ui.is_clipboard_picker());
        assert!(!jwm.features.system_ui.clipboard_clear_pending());
    }

    #[test]
    fn clipboard_delete_targets_the_filtered_selection_once_per_physical_press() {
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        for ch in "cd ".chars() {
            dispatch_shell_test_key(
                &mut jwm,
                &mut backend,
                &input,
                ch as u32,
                Mods::empty(),
                false,
            );
        }
        assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(1));
        for mods in [
            Mods::SHIFT,
            Mods::ALT,
            Mods::SUPER,
            Mods::CONTROL | Mods::SHIFT,
        ] {
            dispatch_shell_test_key(
                &mut jwm,
                &mut backend,
                &input,
                keys::KEY_Delete,
                mods,
                false,
            );
            assert_eq!(jwm.features.clipboard.len(), 3);
            assert!(!jwm.features.system_ui.clipboard_clear_pending());
        }
        for repeat in [false, true, true] {
            dispatch_shell_test_key(
                &mut jwm,
                &mut backend,
                &input,
                keys::KEY_Delete,
                Mods::empty(),
                repeat,
            );
        }
        assert_eq!(jwm.features.clipboard.len(), 2);
        assert!(matches!(
            jwm.features.clipboard.get(0),
            Some(crate::jwm::features::ClipboardEntry::Text { text, .. }) if text == "other text"
        ));
        assert!(matches!(
            jwm.features.clipboard.get(1),
            Some(crate::jwm::features::ClipboardEntry::Text { text, .. }) if text == "cd documents"
        ));
        assert_eq!(jwm.features.system_ui.clipboard_query(), Some("cd "));
    }

    #[test]
    fn clipboard_keep_pins_confirms_the_full_scope_and_preserves_the_filter() {
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        let mut press = |jwm: &mut Jwm, key, mods, repeat| {
            dispatch_shell_test_key(jwm, &mut backend, &input, key, mods, repeat);
        };
        let keep = Mods::CONTROL | Mods::SHIFT;
        press(&mut jwm, keys::KEY_c, Mods::empty(), false);
        press(&mut jwm, keys::KEY_p, Mods::CONTROL, false);
        let selected = jwm.features.system_ui.selected_clipboard().unwrap();
        let pinned = jwm.features.clipboard.get(selected).unwrap().clone();
        press(&mut jwm, keys::KEY_Delete, keep, true);
        assert!(!jwm.features.system_ui.clipboard_clear_pending());
        press(&mut jwm, keys::KEY_Delete, keep, false);
        let parts = jwm.features.system_ui.overlay_parts();
        assert!(
            parts
                .items
                .iter()
                .any(|s| s.contains("2 unpinned") && s.contains("Keep 1 pinned"))
        );
        assert!(parts.hint.contains("clear unpinned only"));
        assert!(parts.selected.is_none());
        // The second shortcut cannot change the armed scope.
        press(&mut jwm, keys::KEY_Delete, Mods::CONTROL, false);
        press(&mut jwm, keys::KEY_Return, Mods::SHIFT, false);
        press(&mut jwm, keys::KEY_Return, Mods::empty(), true);
        assert_eq!(jwm.features.clipboard.len(), 3);
        press(&mut jwm, keys::KEY_Return, Mods::empty(), false);
        assert_eq!(jwm.features.clipboard.len(), 1);
        assert_eq!(jwm.features.clipboard.get(0), Some(&pinned));
        assert!(
            jwm.features
                .system_ui
                .overlay_parts()
                .items
                .iter()
                .any(|s| s.contains("Cleared 2 unpinned · Kept 1 pinned"))
        );
        assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(0));
        assert_eq!(jwm.features.system_ui.clipboard_query(), Some("c"));
        assert!(jwm.features.system_ui.is_clipboard_picker());
        press(&mut jwm, keys::KEY_Delete, keep, false);
        assert!(!jwm.features.system_ui.clipboard_clear_pending());
        assert_eq!(jwm.features.clipboard.len(), 1);
        press(&mut jwm, keys::KEY_Delete, Mods::CONTROL, false);
        assert!(
            jwm.features
                .system_ui
                .overlay_parts()
                .items
                .iter()
                .any(|s| s.contains("including 1 pinned"))
        );
        press(&mut jwm, keys::KEY_Return, Mods::empty(), false);
        assert!(jwm.features.clipboard.is_empty());
    }

    #[test]
    fn clipboard_keep_pins_cancels_after_a_hidden_copy_arrives() {
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_p,
            Mods::CONTROL,
            false,
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_z,
            Mods::empty(),
            false,
        );
        assert_eq!(jwm.features.system_ui.selected_clipboard(), None);
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Delete,
            Mods::CONTROL | Mods::SHIFT,
            false,
        );
        assert!(jwm.features.system_ui.clipboard_clear_pending());
        assert!(jwm.features.clipboard.record("incoming", 4));
        jwm.on_clipboard_history_changed();
        assert!(!jwm.features.system_ui.clipboard_clear_pending());
        assert_eq!(jwm.features.clipboard.len(), 4);
    }

    #[test]
    fn clipboard_clear_requires_a_visible_question_and_nonrepeated_unmodified_enter() {
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::empty(),
            false,
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Delete,
            Mods::CONTROL,
            false,
        );
        let parts = jwm.features.system_ui.overlay_parts();
        assert!(
            parts
                .items
                .iter()
                .any(|row| row.contains("Clear all 3 history entries"))
        );
        assert!(parts.hint.contains("Enter  clear all history"));
        assert!(parts.selected.is_none());
        assert_eq!(jwm.features.system_ui.visible_row_target(0), None);
        assert!(jwm.features.system_ui.pairing_prompt().is_none());
        let selected = jwm.features.system_ui.selected_clipboard();
        jwm.scroll_system_ui_from_pointer(&mut backend, 1, Some(0), false);
        assert_eq!(jwm.features.system_ui.selected_clipboard(), selected);
        for (keysym, mods, repeat) in [
            (keys::KEY_Delete, Mods::CONTROL, true),
            (keys::KEY_Delete, Mods::CONTROL, false),
            (keys::KEY_Return, Mods::empty(), true),
            (keys::KEY_Return, Mods::CONTROL, false),
            (keys::KEY_c, Mods::empty(), false),
            (keys::KEY_Down, Mods::empty(), false),
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, keysym, mods, repeat);
            assert!(jwm.features.system_ui.clipboard_clear_pending());
            assert_eq!(jwm.features.clipboard.len(), 3);
        }
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_KP_Enter,
            Mods::empty(),
            false,
        );
        assert!(jwm.features.clipboard.is_empty());
        assert!(!jwm.features.system_ui.clipboard_clear_pending());
        assert!(jwm.features.system_ui.is_clipboard_picker());
        assert_eq!(jwm.features.system_ui.clipboard_query(), Some("c"));
    }

    #[test]
    fn clipboard_clear_escape_and_scrim_cancel_before_returning_to_hub() {
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        jwm.features.system_ui_return_to_hub = true;
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::empty(),
            false,
        );
        let selected = jwm.features.system_ui.selected_clipboard();
        for pointer in [false, true] {
            dispatch_shell_test_key(
                &mut jwm,
                &mut backend,
                &input,
                keys::KEY_Delete,
                Mods::CONTROL,
                false,
            );
            if pointer {
                jwm.dismiss_system_ui_from_pointer(&mut backend);
            } else {
                dispatch_shell_test_key(
                    &mut jwm,
                    &mut backend,
                    &input,
                    keys::KEY_Escape,
                    Mods::empty(),
                    false,
                );
            }
            assert!(!jwm.features.system_ui.clipboard_clear_pending());
            assert!(jwm.features.system_ui.is_clipboard_picker());
            assert_eq!(jwm.features.system_ui.selected_clipboard(), selected);
            assert_eq!(jwm.features.system_ui.clipboard_query(), Some("c"));
            assert_eq!(jwm.features.clipboard.len(), 3);
        }
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Escape,
            Mods::empty(),
            false,
        );
        assert!(matches!(
            jwm.features.system_ui,
            crate::jwm::features::SystemUiState::ControlCenter {
                shell_hub: true,
                ..
            }
        ));
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Escape,
            Mods::empty(),
            false,
        );
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn clipboard_history_refresh_invalidates_a_pending_clear_confirmation() {
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Delete,
            Mods::CONTROL,
            false,
        );
        assert!(jwm.features.system_ui.clipboard_clear_pending());
        jwm.features.clipboard.record("newly copied", 4);
        jwm.features
            .system_ui
            .refresh_clipboard(&jwm.features.clipboard);
        assert!(!jwm.features.system_ui.clipboard_clear_pending());
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Return,
            Mods::empty(),
            false,
        );
        assert_eq!(jwm.features.clipboard.len(), 4);
    }

    #[test]
    fn clipboard_color_shortcuts_reject_repeat_modifiers_stale_and_non_color_rows() {
        use crate::jwm::features::SystemUiState;
        for key in [keys::KEY_F1, keys::KEY_F2, keys::KEY_F3] {
            let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
            let attempted = |jwm: &Jwm| matches!(&jwm.features.system_ui, SystemUiState::ListPanel {message, ..} if message == "Could not copy color");
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::empty(), false);
            assert!(!attempted(&jwm));
            jwm.features.clipboard.record("#abc", 4);
            jwm.features.system_ui = SystemUiState::clipboard_picker(&jwm.features.clipboard);
            let before = jwm.clipboard_json();
            jwm.mark_system_ui_dirty();
            for (mods, repeat) in [
                (Mods::empty(), false),
                (Mods::SHIFT, false),
                (Mods::empty(), true),
            ] {
                dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, mods, repeat);
                assert!(!attempted(&jwm));
            }
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::empty(), false);
            assert!(attempted(&jwm));
            assert_eq!(before, jwm.clipboard_json());
        }
    }

    #[test]
    fn clipboard_multiline_respects_panel_function_keys_and_unicode_input() {
        use crate::jwm::{features::SystemUiState, types::WMKey};
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        jwm.features.clipboard.record("  中文\n  段落", 4);
        jwm.features.system_ui = SystemUiState::clipboard_picker(&jwm.features.clipboard);
        let before = jwm.clipboard_json();
        for key in [0x0100_4e2d, keys::KEY_F2] {
            jwm.key_bindings.push(WMKey::new(
                Mods::empty(),
                key,
                Some(Jwm::clipboard_picker),
                WMArgEnum::Int(0),
            ));
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::empty(), false);
            if key == 0x0100_4e2d {
                assert_eq!(jwm.features.system_ui.clipboard_query(), Some("中"));
                assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(0));
            }
        }
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(before, jwm.clipboard_json());
    }

    #[test]
    fn clipboard_multiline_keys_only_dispatch_available_actions() {
        use crate::jwm::features::SystemUiState;
        for (text, key, expected) in [
            ("one\ntwo", keys::KEY_F1, true),
            ("one\ntwo", keys::KEY_F2, false),
            ("  one\n  two", keys::KEY_F2, true),
            ("  one\n  two", keys::KEY_F3, false),
            ("one\ntwo\none", keys::KEY_F3, true),
            ("  one\n  one", keys::KEY_F3, true),
        ] {
            let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
            jwm.features.clipboard.record(text, 4);
            jwm.features.system_ui = SystemUiState::clipboard_picker(&jwm.features.clipboard);
            jwm.sync_system_ui(&mut backend);
            let before = jwm.clipboard_json();
            // This backend refuses offers. Only an available shortcut should
            // reach it and display a retryable error.
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::empty(), false);
            assert_eq!(
                matches!(&jwm.features.system_ui, SystemUiState::ListPanel { message, .. }
                    if message == "Could not copy text"),
                expected
            );
            assert_eq!(before, jwm.clipboard_json());
        }
    }

    #[test]
    fn clipboard_signed_link_rejects_clean_and_reserved_color_keys() {
        use crate::jwm::features::SystemUiState;
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        jwm.features
            .clipboard
            .record("https://example.org/?sig=x&utm_id=1", 4);
        jwm.features.system_ui = SystemUiState::clipboard_picker(&jwm.features.clipboard);
        jwm.sync_system_ui(&mut backend);
        let before = jwm.clipboard_json();
        let attempted = |jwm: &Jwm| matches!(&jwm.features.system_ui, SystemUiState::ListPanel {message, ..} if message == "Could not copy link");
        for key in [keys::KEY_F1, keys::KEY_F3] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::empty(), false);
            assert!(!attempted(&jwm));
        }
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_F2,
            Mods::empty(),
            false,
        );
        assert!(attempted(&jwm));
        assert_eq!(before, jwm.clipboard_json());
    }

    #[test]
    fn clipboard_keypad_enter_uses_the_same_activation_path_as_return() {
        for keysym in [keys::KEY_Return, keys::KEY_KP_Enter] {
            let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, keysym, Mods::empty(), false);
            // This backend deliberately cannot publish a clipboard. The
            // visible error proves both keys reached the real copy action.
            assert!(
                jwm.features
                    .system_ui
                    .overlay_parts()
                    .items
                    .iter()
                    .any(|row| { row.contains("this backend cannot set the clipboard") })
            );
        }
    }

    #[test]
    fn clipboard_navigation_and_actions_work_with_caps_and_num_lock() {
        let (mut jwm, mut backend, input) = clipboard_dispatch_fixture();
        let locks = Mods::CAPS | Mods::NUMLOCK;
        for (keysym, mods, selected) in [
            (keys::KEY_Tab, locks, 1),
            (keys::KEY_Tab, locks | Mods::SHIFT, 0),
            (keys::KEY_ISO_Left_Tab, locks, 2),
            (keys::KEY_Home, locks, 0),
            (keys::KEY_End, locks, 2),
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, keysym, mods, false);
            assert_eq!(jwm.features.system_ui.selected_clipboard(), Some(selected));
        }
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Delete,
            locks,
            false,
        );
        assert_eq!(jwm.features.clipboard.len(), 2);
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Delete,
            locks | Mods::CONTROL,
            false,
        );
        assert!(jwm.features.system_ui.clipboard_clear_pending());
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Return,
            locks,
            false,
        );
        assert!(jwm.features.clipboard.is_empty());
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Delete,
            locks | Mods::CONTROL,
            false,
        );
        assert!(!jwm.features.system_ui.clipboard_clear_pending());
    }

    fn shortcut_passthrough_fixture() -> (
        Jwm,
        ConfigureReplyBackend,
        RepeatDispatchKeys,
        crate::core::models::ClientKey,
    ) {
        let (mut jwm, backend, input) = repeat_dispatch_fixture();
        let monitor = jwm.state.monitor_order[0];
        let mut client = crate::core::models::WMClient::new(WindowId::from_raw(0x999));
        client.mon = Some(monitor);
        client.state.tags = 1;
        let key = jwm.insert_client(client);
        jwm.attach_to_monitor(key, monitor);
        jwm.update_monitor_selection_by_key(Some(key));
        jwm.key_bindings = vec![
            crate::jwm::WMKey::new(
                Mods::SUPER | Mods::CONTROL,
                keys::KEY_F12,
                Some(Jwm::toggle_shortcut_passthrough),
                WMArgEnum::Int(0),
            ),
            crate::jwm::WMKey::new(
                Mods::ALT,
                keys::KEY_r,
                Some(count_repeat_dispatch),
                WMArgEnum::Int(0),
            )
            .with_repeatable(true),
        ];
        jwm.chord_compiled = Some(crate::config::CompiledChord {
            leader: (Mods::ALT, keys::KEY_space),
            timeout: std::time::Duration::from_secs(1),
            bindings: vec![],
        });
        (jwm, backend, input, key)
    }

    #[test]
    fn shortcut_passthrough_releases_grabs_and_blocks_local_actions_and_chords() {
        let (mut jwm, mut backend, input, key) = shortcut_passthrough_fixture();
        input.select(keys::KEY_F12);
        let control = Mods::SUPER | Mods::CONTROL;
        jwm.on_key_press_internal(&mut backend, 1, control.bits())
            .unwrap();
        assert_eq!(jwm.shortcut_passthrough_owner, Some(key));
        assert_eq!(
            input.key_grabs.lock().unwrap().last().unwrap(),
            &vec![(control, keys::KEY_F12)]
        );
        backend.toast_log.lock().unwrap().clear();
        for sym in [keys::KEY_r, keys::KEY_space] {
            input.select(sym);
            for repeat in [false, true] {
                jwm.on_key_press_internal_with_repeat(&mut backend, 1, Mods::ALT.bits(), repeat)
                    .unwrap();
            }
        }
        assert!(jwm.chord_armed_until.is_none());
        assert!(backend.toast_log.lock().unwrap().is_empty());
        input.select(keys::KEY_F12);
        jwm.on_key_press_internal_with_repeat(&mut backend, 1, control.bits(), true)
            .unwrap();
        assert_eq!(jwm.shortcut_passthrough_owner, Some(key));
        jwm.on_key_press_internal(&mut backend, 1, control.bits())
            .unwrap();
        assert_eq!(jwm.shortcut_passthrough_owner, None);
        let log = input.key_grabs.lock().unwrap();
        let restored = log.last().unwrap();
        assert!(restored.contains(&(Mods::ALT, keys::KEY_r)));
        assert!(restored.contains(&(Mods::ALT, keys::KEY_space)));
    }

    #[test]
    fn shortcut_passthrough_lock_modified_control_can_enter_and_exit() {
        let (mut jwm, mut backend, input, key) = shortcut_passthrough_fixture();
        let control = Mods::SUPER | Mods::CONTROL;
        jwm.key_bindings[0].mask |= Mods::CAPS | Mods::NUMLOCK;
        // Check the normal-mode grab before injecting input: a direct spy
        // dispatch alone cannot prove X11 will deliver the unlocked press.
        jwm.grabkeys(&mut backend).unwrap();
        assert!(
            input
                .key_grabs
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .contains(&(control, keys::KEY_F12))
        );
        input.select(keys::KEY_F12);
        jwm.on_key_press_internal(&mut backend, 1, control.bits())
            .unwrap();
        assert_eq!(jwm.shortcut_passthrough_owner, Some(key));
        assert_eq!(
            input.key_grabs.lock().unwrap().last().unwrap(),
            &vec![(control, keys::KEY_F12)]
        );
        jwm.on_key_press_internal(&mut backend, 1, control.bits())
            .unwrap();
        assert_eq!(jwm.shortcut_passthrough_owner, None);
    }

    #[test]
    fn normal_key_grabs_ignore_binding_locks_but_preserve_raw_chord_leader() {
        for lock in [Mods::CAPS, Mods::NUMLOCK, Mods::CAPS | Mods::NUMLOCK] {
            let (mut jwm, mut backend, input, _) = shortcut_passthrough_fixture();
            for binding in &mut jwm.key_bindings {
                binding.mask |= lock;
            }
            let leader = (Mods::ALT | lock, keys::KEY_space);
            jwm.chord_compiled.as_mut().unwrap().leader = leader;
            jwm.grabkeys(&mut backend).unwrap();
            assert_eq!(
                input.key_grabs.lock().unwrap().last().unwrap(),
                &vec![
                    (Mods::SUPER | Mods::CONTROL, keys::KEY_F12),
                    (Mods::ALT, keys::KEY_r),
                    leader,
                ]
            );
        }
    }

    #[test]
    fn mapping_refresh_key_grabs_replace_without_clearing_existing_shortcuts() {
        use crate::backend::api::KeyOps;
        use crate::core::controller::WMController;

        struct ReplacementOnlyKeys(RepeatDispatchKeys);

        impl KeyOps for ReplacementOnlyKeys {
            fn grab_keys(
                &self,
                _root: WindowId,
                _bindings: &[(Mods, u32)],
            ) -> Result<(), BackendError> {
                Err(BackendError::Message("policy must call replacement".into()))
            }
            fn clear_key_grabs(&self, _root: WindowId) -> Result<(), BackendError> {
                Err(BackendError::Message(
                    "refresh must retain unchanged native grabs".into(),
                ))
            }
            fn replace_key_grabs(
                &self,
                root: WindowId,
                bindings: &[(Mods, u32)],
            ) -> Result<(), BackendError> {
                self.0.grab_keys(root, bindings)
            }
            fn clean_mods(&self, raw: u16) -> Mods {
                self.0.clean_mods(raw)
            }
            fn keysym_from_keycode(&mut self, keycode: u8) -> Result<u32, BackendError> {
                self.0.keysym_from_keycode(keycode)
            }
            fn clear_cache(&mut self) {
                self.0.clear_cache();
            }
        }

        let (mut jwm, mut backend, input, _) = shortcut_passthrough_fixture();
        backend.key_ops = Box::new(ReplacementOnlyKeys(input.clone()));
        let expected = jwm.effective_key_grabs();
        jwm.grabkeys(&mut backend).unwrap();
        jwm.on_mapping_notify(&mut backend);
        assert_eq!(
            *input.key_grabs.lock().unwrap(),
            [expected.clone(), expected]
        );
    }

    #[test]
    fn shortcut_passthrough_first_match_and_leader_use_lock_free_control_identity() {
        let (mut jwm, mut backend, _, _) = shortcut_passthrough_fixture();
        let control = jwm.key_bindings[0].clone();
        let mut occupied = control.clone();
        occupied.mask |= Mods::CAPS;
        occupied.func_opt = Some(count_repeat_dispatch);
        jwm.key_bindings.insert(0, occupied);
        assert!(jwm.shortcut_passthrough_controls().is_empty());
        assert!(
            jwm.toggle_shortcut_passthrough(&mut backend, &WMArgEnum::Int(0))
                .is_err()
        );
        jwm.key_bindings.remove(0);
        jwm.key_bindings[0].mask |= Mods::CAPS;
        jwm.chord_compiled.as_mut().unwrap().leader = (control.mask, control.key_sym);
        assert!(jwm.shortcut_passthrough_controls().is_empty());
        // A lock-modified leader itself is unreachable: it is compared directly
        // with cleaned input, so it must not hide an otherwise usable control.
        jwm.chord_compiled.as_mut().unwrap().leader.0 |= Mods::CAPS;
        assert_eq!(
            jwm.shortcut_passthrough_controls(),
            vec![(control.mask, control.key_sym)]
        );
    }

    #[test]
    fn shortcut_passthrough_ends_on_client_or_root_focus_and_does_not_reenable() {
        for root in [false, true] {
            let (mut jwm, mut backend, input, key) = shortcut_passthrough_fixture();
            jwm.toggle_shortcut_passthrough(&mut backend, &WMArgEnum::Int(0))
                .unwrap();
            // A redundant focus update must not end remote control.
            jwm.setfocus(&mut backend, key).unwrap();
            assert_eq!(jwm.shortcut_passthrough_owner, Some(key));
            if root {
                jwm.set_root_focus(&mut backend).unwrap();
            } else {
                let other = jwm.insert_client(crate::core::models::WMClient::new(
                    WindowId::from_raw(0x998),
                ));
                jwm.setfocus(&mut backend, other).unwrap();
            }
            assert_eq!(jwm.shortcut_passthrough_owner, None);
            assert!(
                input
                    .key_grabs
                    .lock()
                    .unwrap()
                    .last()
                    .unwrap()
                    .contains(&(Mods::ALT, keys::KEY_r))
            );
            jwm.setfocus(&mut backend, key).unwrap();
            assert_eq!(jwm.shortcut_passthrough_owner, None);
        }
    }

    #[test]
    fn shortcut_passthrough_owner_exit_restores_grabs_even_when_refocus_fails() {
        for destroyed in [false, true] {
            let (mut jwm, mut backend, input, key) = shortcut_passthrough_fixture();
            jwm.toggle_shortcut_passthrough(&mut backend, &WMArgEnum::Int(0))
                .unwrap();
            backend.fail_focus_change = true;
            assert!(jwm.unmanage(&mut backend, Some(key), destroyed).is_err());
            assert!(!jwm.state.clients.contains_key(key));
            assert_eq!(jwm.shortcut_passthrough_owner, None);
            let grabs = input.key_grabs.lock().unwrap();
            let restored = grabs.last().unwrap();
            assert!(restored.contains(&(Mods::ALT, keys::KEY_r)));
            assert!(restored.contains(&(Mods::ALT, keys::KEY_space)));
            drop(grabs);
            // Recovery must also restore policy dispatch, including repeats.
            backend.fail_focus_change = false;
            backend.toast_log.lock().unwrap().clear();
            input.select(keys::KEY_r);
            jwm.on_key_press_internal_with_repeat(&mut backend, 1, Mods::ALT.bits(), true)
                .unwrap();
            assert_eq!(backend.toast_log.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn shortcut_passthrough_focus_failure_still_restores_local_grabs() {
        for root in [false, true] {
            let (mut jwm, mut backend, input, _) = shortcut_passthrough_fixture();
            jwm.toggle_shortcut_passthrough(&mut backend, &WMArgEnum::Int(0))
                .unwrap();
            backend.fail_focus_change = true;
            let result = if root {
                jwm.set_root_focus(&mut backend)
            } else {
                let other = jwm.insert_client(crate::core::models::WMClient::new(
                    WindowId::from_raw(0x998),
                ));
                jwm.setfocus(&mut backend, other)
            };
            assert!(result.is_err());
            assert_eq!(jwm.shortcut_passthrough_owner, None);
            assert!(
                input
                    .key_grabs
                    .lock()
                    .unwrap()
                    .last()
                    .unwrap()
                    .contains(&(Mods::ALT, keys::KEY_r))
            );
        }
    }

    #[test]
    fn shortcut_passthrough_requires_reachable_exit_and_never_bypasses_lock() {
        let (mut jwm, mut backend, input, key) = shortcut_passthrough_fixture();
        jwm.key_bindings.remove(0);
        assert!(
            jwm.toggle_shortcut_passthrough(&mut backend, &WMArgEnum::Int(0))
                .is_err()
        );
        assert_eq!(jwm.shortcut_passthrough_owner, None);

        let control = crate::jwm::WMKey::new(
            Mods::SUPER | Mods::CONTROL,
            keys::KEY_F12,
            Some(Jwm::toggle_shortcut_passthrough),
            WMArgEnum::Int(0),
        );
        jwm.key_bindings.insert(0, control.clone());
        // A preceding binding on the same key makes the exit unreachable.
        let mut occupied = control.clone();
        occupied.func_opt = Some(count_repeat_dispatch);
        jwm.key_bindings.insert(0, occupied);
        assert!(
            jwm.toggle_shortcut_passthrough(&mut backend, &WMArgEnum::Int(0))
                .is_err()
        );
        jwm.key_bindings.remove(0);
        jwm.chord_compiled.as_mut().unwrap().leader = (control.mask, control.key_sym);
        assert!(
            jwm.toggle_shortcut_passthrough(&mut backend, &WMArgEnum::Int(0))
                .is_err()
        );
        jwm.chord_compiled = None;
        jwm.toggle_shortcut_passthrough(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        jwm.features.system_ui = crate::jwm::features::SystemUiState::lock();
        input.select(keys::KEY_F12);
        jwm.on_key_press_internal(&mut backend, 1, control.mask.bits())
            .unwrap();
        assert!(jwm.features.system_ui.is_locked());
        assert_eq!(jwm.shortcut_passthrough_owner, Some(key));
        assert!(
            jwm.toggle_shortcut_passthrough(&mut backend, &WMArgEnum::Int(0))
                .is_err()
        );
    }

    #[test]
    fn wallpaper_control_key_repeats_do_not_toggle_or_start_scan_workers() {
        use crate::backend::common_define::keys;
        use crate::jwm::features::{SystemUiState, wallpaper::WallpaperTarget};
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = SystemUiState::wallpaper_picker(&[], "", "/walls");
        jwm.features.system_ui.set_wallpaper_astronomy_controls(
            crate::config::CONFIG.load().behavior(),
            &[],
            &WallpaperTarget::All,
        );
        for ch in "accent colors".chars() {
            jwm.features.system_ui.push_char(ch);
        }
        assert_eq!(
            jwm.features.system_ui.selected_wallpaper_choice(),
            Some("jwm-wallpaper:image:colors")
        );
        let before = crate::config::CONFIG.load_full();
        for key in [keys::KEY_Return, keys::KEY_F5] {
            input.select(key);
            jwm.on_key_press_internal_with_repeat(&mut backend, 1, 0, true)
                .unwrap();
            assert!(std::sync::Arc::ptr_eq(
                &before,
                &crate::config::CONFIG.load_full()
            ));
            assert!(jwm.features.wallpaper_listing.is_none());
        }
        let (job, finish) =
            crate::jwm::features::connectivity::BackgroundJob::controlled_for_test();
        jwm.features.wallpaper_listing = Some(job);
        input.select(keys::KEY_F5);
        jwm.on_key_press_internal_with_repeat(&mut backend, 1, 0, false)
            .unwrap();
        assert_eq!(
            jwm.features.system_ui.overlay_parts().query.as_deref(),
            Some("accent colors")
        );
        finish(
            (
                std::path::PathBuf::from("/walls"),
                vec![std::path::PathBuf::from("/walls/new.png")],
            )
                .into(),
        );
        jwm.poll_wallpaper_listing_job();
        assert_eq!(
            jwm.features.system_ui.wallpaper_image_paths(),
            ["/walls/new.png"]
        );
    }

    #[test]
    fn wallpaper_preview_keys_scrub_without_changing_the_selected_file_or_desktop() {
        use crate::backend::common_define::keys;
        use crate::jwm::features::SystemUiState;
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        let file = "/walls/day.heic";
        jwm.features.system_ui = SystemUiState::wallpaper_picker(
            &[file.into(), "/walls/flat.png".into()],
            file,
            "/walls",
        );
        jwm.sync_system_ui(&mut backend);
        let hour = jwm.features.dynamic_wallpaper.preview_second().unwrap() / 3600;
        let original = crate::config::CONFIG.load_full();
        for (key, expected) in [(keys::KEY_Right, (hour + 1) % 24), (keys::KEY_Left, hour)] {
            input.select(key);
            jwm.on_key_press_internal(&mut backend, 1, 0).unwrap();
            assert_eq!(
                jwm.features.dynamic_wallpaper.preview_second(),
                Some(expected * 3600)
            );
            assert_eq!(jwm.features.system_ui.selected_wallpaper(), Some(file));
            assert!(std::sync::Arc::ptr_eq(
                &original,
                &crate::config::CONFIG.load_full()
            ));
        }
        input.select(keys::KEY_Down);
        jwm.on_key_press_internal(&mut backend, 1, 0).unwrap();
        assert!(jwm.features.dynamic_wallpaper.preview_second().is_none());
        assert_eq!(
            jwm.features.system_ui.selected_wallpaper(),
            Some("/walls/flat.png")
        );
    }

    #[test]
    fn wallpaper_function_keys_defer_to_custom_panels_without_starting_an_action() {
        use crate::jwm::features::SystemUiState;
        use crate::jwm::types::WMKey;
        for key in [keys::KEY_F5, keys::KEY_F6] {
            let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
            backend.compositor_enabled = true;
            jwm.features.system_ui =
                SystemUiState::wallpaper_picker(&["/day.heic".into()], "/day.heic", "/");
            jwm.key_bindings.push(
                WMKey::new(
                    Mods::empty(),
                    key,
                    Some(Jwm::session_menu),
                    WMArgEnum::Int(0),
                )
                .with_repeatable(false),
            );
            for (mods, repeat) in [(Mods::SHIFT, false), (Mods::NUMLOCK, true)] {
                dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, mods, repeat);
                assert!(jwm.features.system_ui.is_wallpaper_picker());
                assert!(jwm.features.wallpaper_listing.is_none());
            }
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::CAPS, false);
            assert!(jwm.features.system_ui.is_session_menu());
            assert!(jwm.features.wallpaper_listing.is_none());
        }
    }

    #[test]
    fn shortcut_guide_cycles_groups_without_repeats_or_overriding_panel_bindings() {
        use crate::backend::api::{
            ShortcutRow,
            ShortcutScope::{All, Apps, Gestures, Windows, Workspaces},
        };
        use crate::jwm::features::SystemUiState;
        use crate::jwm::types::WMKey;
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = SystemUiState::shortcut_guide(
            "Keyboard shortcuts",
            vec![ShortcutRow {
                keys: "Control+Mod1+v".into(),
                action: "clipboard_picker".into(),
                scope: Apps,
            }],
        );
        for c in "ctrl+alt+v".chars() {
            jwm.features.system_ui.push_char(c);
        }
        let ctrl = Mods::CONTROL | Mods::CAPS | Mods::NUMLOCK;
        jwm.arm_system_ui_query_replace();
        for (key, mods, repeat, expected) in [
            (keys::KEY_Tab, ctrl, false, Windows),
            (keys::KEY_Tab, ctrl, true, Windows),
            (keys::KEY_Return, Mods::empty(), false, Windows),
            (keys::KEY_Tab, ctrl, false, Workspaces),
            (keys::KEY_ISO_Left_Tab, ctrl, false, Windows),
            (keys::KEY_Tab, ctrl | Mods::SHIFT, false, All),
            (keys::KEY_Tab, ctrl | Mods::SHIFT, false, Gestures),
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, mods, repeat);
            assert_eq!(jwm.features.system_ui.shortcut_scope(), Some(expected));
            assert_eq!(jwm.features.system_ui.search_query(), Some("ctrl+alt+v"));
            assert!(!jwm.system_ui_query_replace);
        }
        jwm.features.system_ui_return_to_hub = true;
        jwm.key_bindings.push(WMKey::new(
            Mods::CONTROL,
            keys::KEY_Tab,
            Some(Jwm::control_center),
            WMArgEnum::Int(0),
        ));
        dispatch_shell_test_key(&mut jwm, &mut backend, &input, keys::KEY_Tab, ctrl, false);
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn wallpaper_scope_cycle_preserves_query_and_respects_bindings() {
        use crate::backend::api::WallpaperScope::{All, Images, Scenes};
        use crate::jwm::features::SystemUiState;
        use crate::jwm::types::WMKey;
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = SystemUiState::wallpaper_picker(&["/a/sky.jpg".into()], "", "/a");
        for ch in "sky".chars() {
            jwm.features.system_ui.push_char(ch);
        }
        let ctrl = Mods::CONTROL | Mods::CAPS | Mods::NUMLOCK;
        jwm.arm_system_ui_query_replace();
        for (key, mods, repeat, scope) in [
            (keys::KEY_Tab, ctrl, false, Images),
            (keys::KEY_Tab, ctrl, true, Images),
            (keys::KEY_Tab, ctrl, false, Scenes),
            (keys::KEY_Return, Mods::empty(), false, Scenes),
            (keys::KEY_ISO_Left_Tab, ctrl, false, Images),
            (keys::KEY_Tab, ctrl | Mods::SHIFT, false, All),
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, mods, repeat);
            assert_eq!(jwm.features.system_ui.wallpaper_scope(), Some(scope));
            assert_eq!(jwm.features.system_ui.search_query(), Some("sky"));
            assert!(!jwm.system_ui_query_replace);
        }
        jwm.features.system_ui_return_to_hub = true;
        jwm.key_bindings.push(WMKey::new(
            Mods::CONTROL,
            keys::KEY_Tab,
            Some(Jwm::control_center),
            WMArgEnum::Int(0),
        ));
        dispatch_shell_test_key(&mut jwm, &mut backend, &input, keys::KEY_Tab, ctrl, false);
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn wallpaper_scan_repaints_before_confirm_but_does_not_consume_navigation() {
        use crate::backend::api::WallpaperScope;
        use crate::jwm::features::{SystemUiState, connectivity::BackgroundJob};
        for key in [keys::KEY_Return, keys::KEY_F6, keys::KEY_Down] {
            let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
            jwm.features.system_ui =
                SystemUiState::wallpaper_picker(&["/walls/old.png".into()], "", "/walls");
            jwm.select_wallpaper_scope(&mut backend, WallpaperScope::Images);
            let (job, finish) = BackgroundJob::controlled_for_test();
            jwm.features.wallpaper_listing = Some(job);
            finish(
                (
                    std::path::PathBuf::from("/walls"),
                    vec!["/walls/new.png".into(), "/walls/other.png".into()],
                )
                    .into(),
            );
            jwm.poll_wallpaper_listing_job();
            assert!(jwm.features.wallpaper_listing_dirty);
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::empty(), false);
            assert!(!jwm.system_ui_dirty);
            assert!(!jwm.features.wallpaper_listing_dirty);
            let expected = if key == keys::KEY_Down {
                "/walls/other.png"
            } else {
                "/walls/new.png"
            };
            assert_eq!(jwm.features.system_ui.selected_wallpaper(), Some(expected));
        }
    }

    #[test]
    fn wallpaper_modifier_chords_leave_the_search_and_replacement_intact() {
        use crate::backend::api::WallpaperScope;
        use crate::jwm::features::SystemUiState;
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = SystemUiState::wallpaper_picker(&[], "", "/walls");
        jwm.features.system_ui.push_char('a');
        jwm.arm_system_ui_query_replace();
        for mods in [Mods::CONTROL, Mods::SUPER, Mods::ALT] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, keys::KEY_p, mods, false);
            assert_eq!(jwm.features.system_ui.search_query(), Some("a"));
            assert!(jwm.system_ui_query_replace);
        }
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_p,
            Mods::SHIFT,
            false,
        );
        assert_eq!(jwm.features.system_ui.search_query(), Some("P"));
        assert!(!jwm.system_ui_query_replace);
        for (key, repeat, scope) in [
            (keys::KEY_Tab, false, WallpaperScope::Images),
            (keys::KEY_Tab, true, WallpaperScope::Images),
            (keys::KEY_ISO_Left_Tab, false, WallpaperScope::All),
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::CONTROL, repeat);
            assert_eq!(jwm.features.system_ui.search_query(), Some("P"));
            assert_eq!(jwm.features.system_ui.wallpaper_scope(), Some(scope));
        }
    }

    #[test]
    fn wallpaper_keyboard_search_includes_spaces_and_query_replace() {
        use crate::backend::common_define::keys;
        use crate::jwm::features::SystemUiState;
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        let paths = [
            std::path::PathBuf::from("/walls/blue night.png"),
            std::path::PathBuf::from("/walls/red day.png"),
        ];
        jwm.features.system_ui = SystemUiState::wallpaper_picker(&paths, "", "/walls");
        for ch in "blue night".chars() {
            input.select(ch as u32);
            jwm.on_key_press_internal(&mut backend, 1, 0).unwrap();
        }
        assert!(jwm.features.system_ui.is_wallpaper_picker());
        assert_eq!(
            jwm.features.system_ui.overlay_parts().query.as_deref(),
            Some("blue night")
        );
        assert_eq!(
            jwm.features.system_ui.selected_wallpaper(),
            Some("/walls/blue night.png")
        );
        jwm.arm_system_ui_query_replace();
        for ch in "red".chars() {
            input.select(ch as u32);
            jwm.on_key_press_internal(&mut backend, 1, 0).unwrap();
        }
        assert_eq!(
            jwm.features.system_ui.overlay_parts().query.as_deref(),
            Some("red")
        );
        assert_eq!(
            jwm.features.system_ui.selected_wallpaper(),
            Some("/walls/red day.png")
        );
        input.select(keys::KEY_BackSpace);
        jwm.on_key_press_internal(&mut backend, 1, 0).unwrap();
        assert_eq!(
            jwm.features.system_ui.overlay_parts().query.as_deref(),
            Some("re")
        );
        input.select(keys::KEY_x);
        jwm.on_key_press_internal(&mut backend, 1, 0).unwrap();
        assert!(jwm.features.system_ui.selected_wallpaper_choice().is_none());
        input.select(keys::KEY_Return);
        jwm.on_key_press_internal(&mut backend, 1, 0).unwrap();
        assert!(jwm.features.system_ui.is_wallpaper_picker());
    }

    fn count_repeat_dispatch(
        _jwm: &mut Jwm,
        backend: &mut dyn Backend,
        _arg: &crate::jwm::types::WMArgEnum,
    ) -> Result<(), Box<dyn std::error::Error>> {
        backend
            .as_any()
            .downcast_ref::<ConfigureReplyBackend>()
            .unwrap()
            .toast_log
            .lock()
            .unwrap()
            .push("shortcut callback".into());
        Ok(())
    }

    fn repeat_test_launcher() -> crate::jwm::features::SystemUiState {
        crate::jwm::features::SystemUiState::Launcher {
            list_scroll: None,
            row_limit: None,
            query: String::new(),
            query_history: Default::default(),
            entries: std::sync::Arc::from([]),
            windows: Vec::new(),
            sessions: Vec::new(),
            scenes: Vec::new(),
            controls: Vec::new(),
            matches: Vec::new(),
            selected: 0,
            usage: Default::default(),
            inline: None,
            indexing: false,
            restore_targets: None,
        }
    }

    fn launcher_copy_fixture() -> (
        Jwm,
        ConfigureReplyBackend,
        RepeatDispatchKeys,
        [crate::core::models::ClientKey; 2],
        String,
    ) {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        backend.accept_clipboard_text = true;
        let mon = jwm.state.sel_mon.unwrap();
        let browser =
            add_floating_configure_client(&mut jwm, WindowId::from_raw(100), mon, 0, false);
        let target =
            add_floating_configure_client(&mut jwm, WindowId::from_raw(101), mon, 0, false);
        let title = format!("/home/me/{}/Report Cafe\u{301}.txt", "项目资料/".repeat(15));
        jwm.state.clients[browser].name = "Browser".into();
        jwm.state.clients[target].name = title.clone();
        jwm.state.clients[target].state.is_hidden = true;
        jwm.focus(&mut backend, Some(browser)).unwrap();
        let snapshot = jwm.launcher_window_snapshot();
        jwm.features.system_ui = repeat_test_launcher();
        if let crate::jwm::features::SystemUiState::Launcher { windows, .. } =
            &mut jwm.features.system_ui
        {
            *windows = snapshot;
        }
        for ch in "/title:report".chars() {
            jwm.features.system_ui.push_char(ch);
        }
        jwm.sync_system_ui(&mut backend);
        (jwm, backend, input, [browser, target], title)
    }

    #[test]
    fn launcher_copy_title_copies_full_original_without_restoring_or_focusing() {
        let (mut jwm, mut backend, input, [browser, target], title) = launcher_copy_fixture();
        assert!(!jwm.features.system_ui.overlay_parts().items[0].contains(&title));
        assert!(
            backend
                .system_ui_hint
                .as_ref()
                .unwrap()
                .contains("Ctrl+C copy title")
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::CONTROL,
            true,
        );
        assert!(backend.clipboard_text_attempts.is_empty());
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::CONTROL | Mods::CAPS | Mods::NUMLOCK,
            false,
        );
        assert_eq!(backend.clipboard_text_attempts, [title.as_str()]);
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(jwm.get_selected_client_key(), Some(browser));
        assert!(jwm.state.clients[target].state.is_hidden);
        assert!(
            matches!(jwm.features.clipboard.get(0), Some(crate::jwm::features::ClipboardEntry::Text { text, .. }) if text == &title)
        );
    }

    #[test]
    fn launcher_copy_title_rejects_reused_ids_unseen_titles_and_locked_views() {
        let (mut jwm, mut backend, input, [browser, target], _) = launcher_copy_fixture();
        backend.session_locked = true;
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::CONTROL,
            false,
        );
        backend.session_locked = false;
        let mon = jwm.state.sel_mon.unwrap();
        let number = jwm.state.monitors[mon].num;
        jwm.features.monitor_lock.lock(number, (0, 0, 800, 600));
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::CONTROL,
            false,
        );
        jwm.features.monitor_lock.unlock(number);
        jwm.state.clients[target].name = "Different private document".into();
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::CONTROL,
            false,
        );
        assert!(jwm.features.system_ui.selected_window().is_none());
        assert!(backend.clipboard_text_attempts.is_empty());
        assert_eq!(jwm.get_selected_client_key(), Some(browser));

        let (mut jwm, mut backend, input, [browser, target], _) = launcher_copy_fixture();
        let mon = jwm.state.sel_mon.unwrap();
        jwm.state.clients.remove(target);
        let replacement =
            add_floating_configure_client(&mut jwm, WindowId::from_raw(101), mon, 0, false);
        jwm.state.clients[replacement].name = "Report replacement".into();
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::CONTROL,
            false,
        );
        assert!(backend.clipboard_text_attempts.is_empty());
        assert!(jwm.features.system_ui.is_launcher());
        assert_eq!(jwm.get_selected_client_key(), Some(browser));
    }

    #[test]
    fn launcher_copy_title_keeps_selected_query_failure_and_user_binding_semantics() {
        use crate::jwm::types::WMKey;
        let (mut jwm, mut backend, input, [browser, target], _) = launcher_copy_fixture();
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_a,
            Mods::CONTROL,
            false,
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::CONTROL,
            false,
        );
        assert_eq!(backend.clipboard_text_attempts, ["/title:report"]);
        assert!(jwm.features.system_ui.is_launcher());
        assert_eq!(jwm.features.system_ui.search_query(), Some("/title:report"));
        assert_eq!(jwm.get_selected_client_key(), Some(browser));
        assert!(jwm.state.clients[target].state.is_hidden);

        let (mut jwm, mut backend, input, _, _) = launcher_copy_fixture();
        backend.accept_clipboard_text = false;
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::CONTROL,
            false,
        );
        assert!(jwm.features.system_ui.is_launcher());
        assert!(jwm.features.clipboard.is_empty());
        jwm.key_bindings.push(WMKey::new(
            Mods::CONTROL,
            keys::KEY_c,
            Some(Jwm::app_launcher),
            WMArgEnum::Int(0),
        ));
        jwm.sync_system_ui(&mut backend);
        assert!(
            !backend
                .system_ui_hint
                .as_ref()
                .unwrap()
                .contains("Ctrl+C copy")
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_c,
            Mods::CONTROL,
            false,
        );
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(backend.clipboard_text_attempts.len(), 1);
    }

    #[test]
    fn launcher_pin_key_respects_pending_refresh_repeats_and_panel_bindings() {
        use crate::jwm::types::WMKey;
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = repeat_test_launcher();
        jwm.features.system_ui.push_char('a');
        let ctrl = Mods::CONTROL | Mods::CAPS | Mods::NUMLOCK;
        jwm.system_ui_dirty = true;
        dispatch_shell_test_key(&mut jwm, &mut backend, &input, keys::KEY_p, ctrl, true);
        assert!(jwm.system_ui_dirty);
        dispatch_shell_test_key(&mut jwm, &mut backend, &input, keys::KEY_p, ctrl, false);
        assert!(!jwm.system_ui_dirty);
        dispatch_shell_test_key(&mut jwm, &mut backend, &input, keys::KEY_p, ctrl, false);
        assert_eq!(jwm.features.system_ui.search_query(), Some("a"));
        jwm.key_bindings.push(WMKey::new(
            Mods::CONTROL,
            keys::KEY_p,
            Some(Jwm::app_launcher),
            WMArgEnum::Int(0),
        ));
        dispatch_shell_test_key(&mut jwm, &mut backend, &input, keys::KEY_p, ctrl, false);
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn launcher_scope_cycle_works_on_empty_results_and_respects_toggles() {
        use crate::jwm::types::WMKey;
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = repeat_test_launcher();
        jwm.features.system_ui.push_char('字');
        jwm.arm_system_ui_query_replace();
        let ctrl = Mods::CONTROL | Mods::CAPS | Mods::NUMLOCK;
        for (key, mods, repeat, query) in [
            (keys::KEY_Tab, ctrl, false, "apps:字"),
            (keys::KEY_Tab, ctrl, true, "apps:字"),
            (keys::KEY_Tab, Mods::empty(), false, "apps:字"),
            (keys::KEY_Tab, ctrl, false, "/字"),
            (keys::KEY_a, Mods::empty(), false, "/字a"),
            (keys::KEY_ISO_Left_Tab, ctrl, false, "apps:字a"),
            (keys::KEY_Tab, ctrl | Mods::SHIFT, false, "字a"),
            (keys::KEY_Tab, ctrl | Mods::SHIFT, false, "pinned:字a"),
            (keys::KEY_Tab, ctrl | Mods::SHIFT, false, "sessions:字a"),
            (keys::KEY_Tab, ctrl, false, "pinned:字a"),
            (keys::KEY_Tab, ctrl, false, "字a"),
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, mods, repeat);
            assert_eq!(jwm.features.system_ui.search_query(), Some(query));
            assert!(!jwm.system_ui_query_replace);
        }
        jwm.key_bindings.push(WMKey::new(
            Mods::CONTROL,
            keys::KEY_Tab,
            Some(Jwm::app_launcher),
            WMArgEnum::Int(0),
        ));
        dispatch_shell_test_key(&mut jwm, &mut backend, &input, keys::KEY_Tab, ctrl, false);
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn launcher_filter_completion_keys_accept_visible_suggestions_without_activation() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = repeat_test_launcher();
        for ch in "/is:m".chars() {
            jwm.features.system_ui.push_char(ch);
        }
        let focus = jwm.get_selected_client_key();
        jwm.sync_system_ui(&mut backend);
        let hint = backend.system_ui_hint.as_ref().unwrap();
        assert!(hint.contains("is:minimized   or is:multitag   or is:maximized"));
        assert!(hint.contains("Tab complete first"));
        assert!(hint.contains("Shift+Tab complete last"));
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Tab,
            Mods::empty(),
            true,
        );
        assert_eq!(jwm.features.system_ui.search_query(), Some("/is:m"));
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Tab,
            Mods::empty(),
            false,
        );
        assert_eq!(jwm.features.system_ui.search_query(), Some("/is:minimized"));
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_z,
            Mods::CONTROL,
            false,
        );
        assert_eq!(jwm.features.system_ui.search_query(), Some("/is:m"));
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_ISO_Left_Tab,
            Mods::SHIFT,
            false,
        );
        assert_eq!(jwm.features.system_ui.search_query(), Some("/is:maximized"));
        assert_eq!(jwm.get_selected_client_key(), focus);
        assert!(jwm.features.system_ui.is_launcher());
        assert!(backend.window_ops.closed.lock().unwrap().is_empty());

        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_z,
            Mods::CONTROL,
            false,
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Left,
            Mods::empty(),
            false,
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Tab,
            Mods::empty(),
            false,
        );
        assert_eq!(jwm.features.system_ui.search_query(), Some("/is:m"));
        assert!(
            !backend
                .system_ui_hint
                .as_ref()
                .unwrap()
                .contains("Tab complete first")
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_End,
            Mods::CONTROL,
            false,
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_a,
            Mods::CONTROL,
            false,
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Tab,
            Mods::empty(),
            false,
        );
        assert_eq!(jwm.features.system_ui.search_query(), Some("/is:m"));
        assert!(
            !backend
                .system_ui_hint
                .as_ref()
                .unwrap()
                .contains("Tab complete first")
        );
    }

    #[test]
    fn launcher_filter_completion_defers_to_configured_tabs_and_keeps_result_navigation() {
        use crate::jwm::types::WMKey;

        for (key, mods, omitted) in [
            (keys::KEY_Tab, Mods::empty(), "Tab complete first"),
            (keys::KEY_Tab, Mods::SHIFT, "Shift+Tab complete last"),
            (
                keys::KEY_ISO_Left_Tab,
                Mods::SHIFT,
                "Shift+Tab complete last",
            ),
            (
                keys::KEY_ISO_Left_Tab,
                Mods::empty(),
                "Shift+Tab complete last",
            ),
        ] {
            let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
            jwm.features.system_ui = repeat_test_launcher();
            for ch in "/is:m".chars() {
                jwm.features.system_ui.push_char(ch);
            }
            jwm.key_bindings.push(WMKey::new(
                mods,
                key,
                Some(Jwm::app_launcher),
                WMArgEnum::Int(0),
            ));
            jwm.sync_system_ui(&mut backend);
            assert!(!backend.system_ui_hint.as_ref().unwrap().contains(omitted));
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, mods, false);
            assert!(!jwm.features.system_ui.is_active());
        }

        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        let monitor = jwm.state.monitor_order[0];
        for id in [41, 42] {
            let key =
                add_floating_configure_client(&mut jwm, WindowId::from_raw(id), monitor, 0, false);
            jwm.state.clients[key].state.is_hidden = true;
        }
        let snapshot = jwm.launcher_window_snapshot();
        jwm.features.system_ui = repeat_test_launcher();
        if let crate::jwm::features::SystemUiState::Launcher { windows, .. } =
            &mut jwm.features.system_ui
        {
            *windows = snapshot;
        }
        for ch in "/is:minimized".chars() {
            jwm.features.system_ui.push_char(ch);
        }
        let first = jwm.features.system_ui.selected_window().unwrap();
        let focus = jwm.get_selected_client_key();
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Tab,
            Mods::empty(),
            false,
        );
        let second = jwm.features.system_ui.selected_window().unwrap();
        assert_ne!(first, second);
        assert_eq!(jwm.features.system_ui.search_query(), Some("/is:minimized"));
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Tab,
            Mods::SHIFT,
            false,
        );
        assert_eq!(jwm.features.system_ui.selected_window(), Some(first));
        assert_eq!(jwm.get_selected_client_key(), focus);
    }

    #[test]
    fn meeting_keys_preserve_query_and_snapshot_and_defer_to_panel_bindings() {
        use crate::jwm::types::WMKey;
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = repeat_test_launcher();
        let query = "time: 2026-12-31 23:45 UTC to Tokyo, Paris";
        for c in query.chars() {
            jwm.features.system_ui.push_char(c);
        }
        let locks = Mods::CAPS | Mods::NUMLOCK;
        for (key, mods, repeat, start) in [
            (keys::KEY_Right, locks, false, "UTC 2027-01-01 00:00"),
            (keys::KEY_Right, locks, true, "UTC 2027-01-01 00:15"),
            (keys::KEY_Left, Mods::SHIFT, false, "UTC 2026-12-31 23:15"),
            (keys::KEY_Home, locks, false, "UTC 2026-12-31 23:45"),
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, mods, repeat);
            assert_eq!(jwm.features.system_ui.search_query(), Some(query));
            assert!(
                jwm.features
                    .system_ui
                    .computed_result()
                    .unwrap()
                    .starts_with(start)
            );
        }
        jwm.key_bindings.push(WMKey::new(
            Mods::empty(),
            keys::KEY_Right,
            Some(Jwm::app_launcher),
            WMArgEnum::Int(0),
        ));
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Right,
            locks,
            false,
        );
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn meeting_page_keys_step_local_dates_and_home_undoes_mixed_moves() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = repeat_test_launcher();
        let query = "time: 2026-03-07 09:00 New York to London, Tokyo";
        for ch in query.chars() {
            jwm.features.system_ui.push_char(ch);
        }
        let initial = jwm.features.system_ui.computed_result().unwrap().to_owned();
        let locks = Mods::CAPS | Mods::NUMLOCK;
        for (key, mods, expected, heading) in [
            (keys::KEY_Page_Down, locks, "03-08 09:00 -04:00", "+23 h"),
            (
                keys::KEY_Page_Up,
                locks,
                "03-07 09:00 -05:00",
                "Meeting planner",
            ),
            (
                keys::KEY_Page_Down,
                locks | Mods::SHIFT,
                "03-14 09:00 -04:00",
                "+167 h",
            ),
            (
                keys::KEY_Right,
                locks,
                "03-14 09:15 -04:00",
                "+167 h 15 min",
            ),
            (
                keys::KEY_Page_Up,
                Mods::SHIFT,
                "03-07 09:15 -05:00",
                "+15 min",
            ),
            (
                keys::KEY_Page_Down,
                locks,
                "03-08 09:15 -04:00",
                "+23 h 15 min",
            ),
            (
                keys::KEY_Home,
                locks,
                "03-07 09:00 -05:00",
                "Meeting planner",
            ),
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, mods, false);
            let ui = &jwm.features.system_ui;
            assert_eq!(ui.search_query(), Some(query));
            assert!(ui.computed_result().unwrap().contains(expected));
            assert!(ui.overlay_parts().title.starts_with(heading));
        }
        assert_eq!(
            jwm.features.system_ui.computed_result(),
            Some(initial.as_str())
        );
    }

    #[test]
    fn meeting_page_keys_leave_an_unavailable_plan_intact_and_yield_to_bindings() {
        use crate::jwm::types::WMKey;
        for (start, key, mods) in [
            (
                "2026-03-07 02:30 New York",
                keys::KEY_Page_Down,
                Mods::empty(),
            ),
            ("2026-11-08 01:30 New York", keys::KEY_Page_Up, Mods::SHIFT),
            ("2099-12-30 21:00 UTC", keys::KEY_Page_Down, Mods::empty()),
        ] {
            let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
            jwm.features.system_ui = repeat_test_launcher();
            let query = format!("time: {start} to London, Tokyo");
            for ch in query.chars() {
                jwm.features.system_ui.push_char(ch);
            }
            let original = jwm.features.system_ui.computed_result().unwrap().to_owned();
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, mods, false);
            let ui = &jwm.features.system_ui;
            assert!(ui.overlay_parts().title.starts_with("Plan unchanged"));
            assert_eq!(ui.computed_result(), Some(original.as_str()));
            dispatch_shell_test_key(
                &mut jwm,
                &mut backend,
                &input,
                keys::KEY_Home,
                Mods::empty(),
                false,
            );
            assert_eq!(
                jwm.features.system_ui.overlay_parts().title,
                "Meeting planner"
            );
            jwm.key_bindings.push(WMKey::new(
                mods,
                key,
                Some(Jwm::app_launcher),
                WMArgEnum::Int(0),
            ));
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, mods, false);
            assert!(!jwm.features.system_ui.is_active());
        }
    }

    #[test]
    fn launcher_digits_type_normally_and_never_commit_inline_actions() {
        use crate::jwm::features::SystemUiState;
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = repeat_test_launcher();
        for ch in "2+".chars() {
            jwm.features.system_ui.push_char(ch);
        }
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_3,
            Mods::empty(),
            false,
        );
        assert_eq!(jwm.features.system_ui.computed_result(), Some("5"));
        for key in [keys::KEY_0, keys::KEY_1, keys::KEY_KP_1] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::CONTROL, false);
            assert!(matches!(
                &jwm.features.system_ui,
                SystemUiState::Launcher { query, .. } if query == "2+3"
            ));
        }
    }

    #[test]
    fn launcher_shortcuts_focus_the_numbered_window_only_on_fresh_presses() {
        use crate::core::models::WMClient;
        use crate::jwm::features::SystemUiState;

        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        let monitor = jwm.state.monitor_order[0];
        for index in 0..2 {
            let mut client = WMClient::new(WindowId::from_raw(0x991 + index));
            client.mon = Some(monitor);
            client.state.tags = 1;
            client.name = format!("Document {index}");
            client.geometry.w = 400;
            client.geometry.h = 300;
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
        }
        jwm.features.system_ui =
            SystemUiState::open_launcher(Default::default(), jwm.launcher_window_snapshot(), false);
        jwm.features.system_ui.push_char('/');
        assert_eq!(jwm.features.system_ui.select_visible_row(1), Some(true));
        let target = jwm.features.system_ui.selected_window().unwrap();
        let expected = jwm.wintoclient(WindowId::from_raw(target)).unwrap();
        assert_eq!(jwm.features.system_ui.select_visible_row(0), Some(true));
        let first = jwm.features.system_ui.selected_window().unwrap();
        jwm.sync_system_ui(&mut backend);

        for (key, repeat) in [(keys::KEY_2, true), (keys::KEY_9, false)] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::CONTROL, repeat);
            assert_eq!(jwm.features.system_ui.selected_window(), Some(first));
        }
        // X11 reports the mask before the modifier goes down. Other
        // backends can already include Control on the modifier press.
        for (key, mods) in [
            (keys::KEY_Control_L, Mods::empty()),
            (keys::KEY_Control_R, Mods::CONTROL),
        ] {
            jwm.mark_system_ui_dirty();
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, mods, false);
            assert!(jwm.system_ui_dirty);
            dispatch_shell_test_key(
                &mut jwm,
                &mut backend,
                &input,
                keys::KEY_2,
                Mods::CONTROL,
                false,
            );
            assert!(!jwm.system_ui_dirty);
            assert_eq!(jwm.features.system_ui.selected_window(), Some(first));
        }
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_KP_2,
            Mods::CONTROL,
            false,
        );
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(jwm.get_selected_client_key(), Some(expected));
    }

    #[test]
    fn launcher_rechecks_a_deleted_command_path_before_activation() {
        use std::os::unix::fs::PermissionsExt;
        let (mut jwm, mut backend, _) = repeat_dispatch_fixture();
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("temporary-tool");
        std::fs::write(&program, b"").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        jwm.features.system_ui = repeat_test_launcher();
        for ch in format!(r#"> "{}""#, program.display()).chars() {
            jwm.features.system_ui.push_char(ch);
        }
        assert!(jwm.features.system_ui.launcher_command().is_some());
        std::fs::remove_file(program).unwrap();
        assert!(jwm.activate_launcher_selection(&mut backend).unwrap());
        let parts = jwm.features.system_ui.overlay_parts();
        assert_eq!(parts.selected, None);
        assert!(parts.items[0].contains("no longer available"));
        assert!(jwm.features.system_ui.launcher_command().is_none());
    }

    #[test]
    fn restore_preview_never_executes_typed_commands() {
        let mut state =
            crate::jwm::features::SystemUiState::open_restore_preview(Vec::new(), Vec::new());
        for ch in "> sh -c true".chars() {
            state.push_char(ch);
        }
        assert!(state.launcher_command().is_none());
    }

    #[test]
    fn restore_preview_escape_keeps_focus_geometry_and_tags() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        let monitor = jwm.state.monitor_order[0];
        let mut client = crate::core::models::WMClient::new(WindowId::from_raw(0x999));
        client.mon = Some(monitor);
        client.state.tags = 2;
        client.state.is_hidden = true;
        client.geometry.w = 400;
        client.geometry.h = 300;
        let key = jwm.insert_client(client);
        jwm.attach_to_monitor(key, monitor);
        let monitor_before = jwm.state.monitors[monitor].clone();
        let client_before = jwm.state.clients[key].clone();
        jwm.features.system_ui = crate::jwm::features::SystemUiState::open_restore_preview(
            jwm.launcher_window_snapshot(),
            vec![(0x999, key)],
        );
        input.select(crate::backend::common_define::keys::KEY_Escape);
        jwm.on_key_press_internal(&mut backend, 1, 0).unwrap();
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(jwm.state.monitors[monitor], monitor_before);
        assert_eq!(jwm.state.clients[key].state, client_before.state);
        assert_eq!(jwm.state.clients[key].geometry, client_before.geometry);
        assert_eq!(input.grabs.lock().unwrap().last(), Some(&false));
    }

    #[test]
    fn restore_preview_restores_only_the_selected_window() {
        let (mut jwm, mut backend, _) = repeat_dispatch_fixture();
        let monitor = jwm.state.monitor_order[0];
        let mut targets = Vec::new();
        for raw in [0x997, 0x998] {
            let win = WindowId::from_raw(raw);
            let mut client = crate::core::models::WMClient::new(win);
            client.mon = Some(monitor);
            client.state.tags = 1;
            client.state.is_hidden = true;
            client.geometry.w = 400;
            client.geometry.h = 300;
            let key = jwm.insert_client(client);
            jwm.attach_to_monitor(key, monitor);
            targets.push((raw, key));
        }
        jwm.features.system_ui = crate::jwm::features::SystemUiState::open_restore_preview(
            jwm.launcher_window_snapshot(),
            targets.clone(),
        );
        let chosen = jwm.features.system_ui.selected_window().unwrap();
        assert!(jwm.activate_launcher_selection(&mut backend).unwrap());
        for (raw, key) in targets {
            assert_eq!(jwm.state.clients[key].state.is_hidden, raw != chosen);
        }
    }

    #[test]
    fn launcher_does_not_activate_a_replacement_for_a_closed_window() {
        use crate::core::models::WMClient;
        use crate::jwm::features::SystemUiState;

        let (mut jwm, mut backend, _) = repeat_dispatch_fixture();
        let monitor = jwm.state.monitor_order[0];
        let win = WindowId::from_raw(0x991);
        let mut original = WMClient::new(win);
        original.mon = Some(monitor);
        original.state.tags = 1;
        original.name = "Original document".into();
        let original = jwm.insert_client(original);
        jwm.attach_to_monitor(original, monitor);

        jwm.features.system_ui =
            SystemUiState::open_launcher(Default::default(), jwm.launcher_window_snapshot(), false);
        jwm.features.system_ui.push_char('/');
        assert_eq!(jwm.features.system_ui.selected_window(), Some(win.raw()));

        assert_eq!(jwm.launcher_preview_window(), Some(win));
        jwm.state.clients[original].state.tags = 2;
        assert_eq!(jwm.launcher_preview_window(), None);
        jwm.state.clients[original].state.tags = 1;
        let number = jwm.state.monitors[monitor].num;
        jwm.features.monitor_lock.lock(number, (0, 0, 800, 600));
        assert_eq!(jwm.launcher_preview_window(), None);
        jwm.features.monitor_lock.unlock(number);
        assert_eq!(jwm.launcher_preview_window(), Some(win));
        jwm.unmanage(&mut backend, Some(original), true).unwrap();
        assert!(jwm.wintoclient(win).is_none());
        let mut replacement = WMClient::new(win);
        replacement.mon = Some(monitor);
        replacement.state.tags = 2;
        replacement.name = "Replacement document".into();
        replacement.geometry.w = 400;
        replacement.geometry.h = 300;
        let replacement = jwm.insert_client(replacement);
        jwm.attach_to_monitor(replacement, monitor);
        assert_ne!(replacement, original);
        assert_eq!(jwm.wintoclient(win), Some(replacement));
        jwm.state.clients[replacement].state.tags = 1;
        assert_eq!(jwm.launcher_preview_window(), None);
        jwm.state.clients[replacement].state.tags = 2;

        let active = jwm.state.monitors[monitor].get_active_tags();
        let focused = jwm.get_selected_client_key();
        assert_eq!(jwm.features.system_ui.selected_window(), Some(win.raw()));
        assert!(jwm.activate_launcher_selection(&mut backend).unwrap());
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), active);
        assert_eq!(jwm.get_selected_client_key(), focused);

        // A new snapshot can select this live window normally.
        jwm.features.system_ui =
            SystemUiState::open_launcher(Default::default(), jwm.launcher_window_snapshot(), false);
        jwm.features.system_ui.push_char('/');
        assert!(jwm.activate_launcher_selection(&mut backend).unwrap());
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), 2);
        assert_eq!(jwm.get_selected_client_key(), Some(replacement));
    }

    #[test]
    fn restore_preview_rejects_removed_or_already_restored_clients() {
        for removed in [false, true] {
            let (mut jwm, mut backend, _) = repeat_dispatch_fixture();
            let win = WindowId::from_raw(0x991);
            let mut client = crate::core::models::WMClient::new(win);
            client.state.is_hidden = true;
            let key = jwm.insert_client(client);
            let entry = crate::jwm::features::launcher::WindowEntry {
                id: win.raw(),
                client_key: Some(key),
                title: "old".into(),
                class: "app".into(),
                instance: "app".into(),
                tag: Some(0),
                tag_mask: 1,
                flags: Default::default(),
                monitor: 0,
                visible: false,
                on_selected_monitor: true,
                minimized: true,
            };
            jwm.features.system_ui = crate::jwm::features::SystemUiState::open_restore_preview(
                vec![entry],
                vec![(win.raw(), key)],
            );
            if removed {
                jwm.state.clients.remove(key);
                let replacement = crate::core::models::WMClient::new(win);
                let replacement_key = jwm.insert_client(replacement);
                assert_ne!(key, replacement_key);
            } else {
                jwm.state.clients[key].state.is_hidden = false;
            }
            let monitor = jwm.state.sel_mon;
            assert!(jwm.activate_launcher_selection(&mut backend).unwrap());
            assert_eq!(jwm.state.sel_mon, monitor);
            assert!(!jwm.features.system_ui.is_active());
        }
    }

    #[test]
    fn directional_focus_held_key_does_not_bounce_between_reordered_vstack_windows() {
        use crate::core::layout::LayoutEnum;

        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.key_bindings = crate::config::Config::default().get_keys();
        let mon = jwm.state.monitor_order[0];
        jwm.state.sel_mon = Some(mon);
        jwm.state.monitors[mon].lt = std::rc::Rc::new(LayoutEnum::VSTACK);
        let [first, second, _] = [0x6201, 0x6202, 0x6203].map(|id| {
            let key =
                add_floating_configure_client(&mut jwm, WindowId::from_raw(id), mon, 0, false);
            jwm.state.clients[key].state.is_floating = false;
            key
        });
        jwm.focus(&mut backend, Some(first)).unwrap();
        jwm.arrangemon(&mut backend, mon);
        assert!(jwm.state.clients[first].geometry.x < jwm.state.clients[second].geometry.x);
        for repeat in [false, true, true, true] {
            dispatch_shell_test_key(
                &mut jwm,
                &mut backend,
                &input,
                keys::KEY_Right,
                Mods::SUPER,
                repeat,
            );
            assert_eq!(jwm.get_selected_client_key(), Some(second));
        }
        // V-stack puts the former main client to the right. A distinct
        // physical press can move there, a held key must not.
        assert!(jwm.state.clients[second].geometry.x < jwm.state.clients[first].geometry.x);
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Right,
            Mods::SUPER,
            false,
        );
        assert_eq!(jwm.get_selected_client_key(), Some(first));
    }

    #[test]
    fn repeat_dispatch_uses_the_first_bindings_repeat_policy() {
        use crate::backend::common_define::{Mods, keys};
        use crate::jwm::types::{WMArgEnum, WMKey};

        for repeatable in [false, true] {
            let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
            input.select(keys::KEY_r);
            jwm.key_bindings = vec![
                WMKey::new(
                    Mods::ALT,
                    keys::KEY_r,
                    Some(count_repeat_dispatch),
                    WMArgEnum::Int(0),
                )
                .with_repeatable(repeatable),
                // Skipping a suppressed match must not find a later repeatable
                // binding for the same key and dispatch it instead.
                WMKey::new(
                    Mods::ALT,
                    keys::KEY_r,
                    Some(count_repeat_dispatch),
                    WMArgEnum::Int(0),
                )
                .with_repeatable(true),
            ];
            jwm.on_key_press_internal(&mut backend, 1, Mods::ALT.bits())
                .unwrap();
            for _ in 0..20 {
                jwm.on_key_press_internal_with_repeat(&mut backend, 1, Mods::ALT.bits(), true)
                    .unwrap();
            }
            assert_eq!(
                backend.toast_log.lock().unwrap().len(),
                if repeatable { 21 } else { 1 }
            );
            jwm.on_key_press_internal(&mut backend, 1, Mods::ALT.bits())
                .unwrap();
            assert_eq!(
                backend.toast_log.lock().unwrap().len(),
                if repeatable { 22 } else { 2 }
            );
        }
    }

    #[test]
    fn repeat_dispatch_screenshot_passthrough_preserves_the_open_panel() {
        use crate::backend::common_define::{Mods, keys};
        use crate::jwm::types::{WMArgEnum, WMKey};

        for repeatable in [false, true] {
            let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
            input.select(keys::KEY_s);
            jwm.features.system_ui = repeat_test_launcher();
            // Exercise the real screenshot callback's cancellation path only:
            // it returns before choosing a path or reading any display pixels.
            jwm.features.screenshot.start();
            jwm.key_bindings = vec![
                WMKey::new(
                    Mods::ALT,
                    keys::KEY_s,
                    Some(Jwm::take_screenshot),
                    WMArgEnum::Int(0),
                )
                .with_repeatable(repeatable),
            ];
            jwm.on_key_press_internal_with_repeat(&mut backend, 1, Mods::ALT.bits(), true)
                .unwrap();
            assert_eq!(jwm.features.system_ui.is_active(), !repeatable);
            assert_eq!(jwm.features.screenshot.active, !repeatable);
            if !repeatable {
                assert!(!jwm.features.system_ui.has_search_query());
                assert!(input.grabs.lock().unwrap().is_empty());
                jwm.on_key_press_internal_with_repeat(&mut backend, 1, Mods::ALT.bits(), false)
                    .unwrap();
                assert!(!jwm.features.system_ui.is_active());
                assert!(!jwm.features.screenshot.active);
            }
        }
    }

    #[test]
    fn repeat_dispatch_locked_media_uses_the_safe_control_queue() {
        use crate::backend::common_define::{Mods, keys};
        use crate::jwm::features::SystemUiState;
        use crate::jwm::features::system_controls::{ControlRequest, TestControlQueueGuard};
        use crate::jwm::types::{WMArgEnum, WMKey};

        let queue = TestControlQueueGuard::install();
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = SystemUiState::lock();
        jwm.key_bindings = vec![
            WMKey::new(
                Mods::empty(),
                keys::KEY_XF86AudioMute,
                Some(Jwm::volume_mute),
                WMArgEnum::Int(0),
            ),
            WMKey::new(
                Mods::empty(),
                keys::KEY_XF86AudioRaiseVolume,
                Some(Jwm::volume_adjust),
                WMArgEnum::Int(5),
            )
            .with_repeatable(true),
        ];
        input.select(keys::KEY_XF86AudioMute);
        for _ in 0..20 {
            jwm.on_key_press_internal_with_repeat(&mut backend, 1, 0, true)
                .unwrap();
        }
        assert!(queue.requests().is_empty());
        assert!(jwm.features.system_ui.lock_is_idle());
        jwm.on_key_press_internal_with_repeat(&mut backend, 1, 0, false)
            .unwrap();
        input.select(keys::KEY_XF86AudioRaiseVolume);
        for repeat in [false, true, true] {
            jwm.on_key_press_internal_with_repeat(&mut backend, 1, 0, repeat)
                .unwrap();
        }
        assert_eq!(
            queue.requests(),
            vec![
                ControlRequest::VolumeToggleMute,
                ControlRequest::VolumeAdjust(5),
                ControlRequest::VolumeAdjust(5),
                ControlRequest::VolumeAdjust(5),
            ]
        );
        assert!(jwm.features.system_ui.is_locked());
    }

    #[test]
    fn repeat_dispatch_panel_toggle_is_consumed_without_query_text() {
        use crate::backend::common_define::{Mods, keys};
        use crate::jwm::types::{WMArgEnum, WMKey};

        for repeatable in [false, true] {
            let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
            input.select(keys::KEY_a);
            jwm.features.system_ui = repeat_test_launcher();
            jwm.key_bindings = vec![
                WMKey::new(
                    Mods::ALT,
                    keys::KEY_a,
                    Some(Jwm::app_launcher),
                    WMArgEnum::Int(0),
                )
                .with_repeatable(repeatable),
            ];
            jwm.on_key_press_internal_with_repeat(&mut backend, 1, Mods::ALT.bits(), true)
                .unwrap();
            assert_eq!(jwm.features.system_ui.is_active(), !repeatable);
            if !repeatable {
                assert!(!jwm.features.system_ui.has_search_query());
                assert!(input.grabs.lock().unwrap().is_empty());
                jwm.on_key_press_internal_with_repeat(&mut backend, 1, Mods::ALT.bits(), false)
                    .unwrap();
                assert!(!jwm.features.system_ui.is_active());
            }
        }
    }

    #[test]
    fn repeat_dispatch_keeps_modal_typing_backspace_and_navigation() {
        use crate::backend::common_define::{Mods, keys};
        use crate::jwm::features::SystemUiState;
        use crate::jwm::types::{WMArgEnum, WMKey};

        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = repeat_test_launcher();
        // A bare launcher shortcut outside the panel must not steal a
        // repeated letter from the panel's query field.
        jwm.key_bindings = vec![WMKey::new(
            Mods::empty(),
            keys::KEY_a,
            Some(Jwm::app_launcher),
            WMArgEnum::Int(0),
        )];
        input.select(keys::KEY_a);
        for _ in 0..2 {
            jwm.on_key_press_internal_with_repeat(&mut backend, 1, 0, true)
                .unwrap();
        }
        assert_eq!(
            jwm.features.system_ui.overlay_parts().query.as_deref(),
            Some("aa")
        );
        input.select(keys::KEY_BackSpace);
        jwm.on_key_press_internal_with_repeat(&mut backend, 1, 0, true)
            .unwrap();
        assert_eq!(
            jwm.features.system_ui.overlay_parts().query.as_deref(),
            Some("a")
        );

        jwm.features.system_ui = SystemUiState::info(
            "Repeat navigation",
            (0..40).map(|index| format!("Row {index}")).collect(),
        );
        input.select(keys::KEY_Down);
        for _ in 0..2 {
            jwm.on_key_press_internal_with_repeat(&mut backend, 1, 0, true)
                .unwrap();
        }
        assert!(matches!(
            jwm.features.system_ui,
            SystemUiState::Info { offset: 2, .. }
        ));
    }

    #[test]
    fn chord_modifiers_preserve_deadline_and_require_exact_second_key_state() {
        use crate::backend::common_define::{Mods, keys};
        use crate::config::CompiledChord;
        use crate::jwm::types::{WMArgEnum, WMKey};
        use std::time::Duration;

        // Releasing the leader modifier is allowed, but it is not implicitly
        // removed from the second key's required modifier mask.
        for held in [Mods::CONTROL, Mods::ALT | Mods::CONTROL] {
            let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
            jwm.chord_compiled = Some(CompiledChord {
                leader: (Mods::ALT, keys::KEY_space),
                timeout: Duration::from_secs(60),
                bindings: vec![WMKey::new(
                    Mods::CONTROL,
                    keys::KEY_r,
                    Some(count_repeat_dispatch),
                    WMArgEnum::Int(0),
                )],
            });
            input.select(keys::KEY_space);
            jwm.on_key_press_internal(&mut backend, 1, Mods::ALT.bits())
                .unwrap();
            let deadline = jwm.chord_armed_until;
            assert!(deadline.is_some());
            for keysym in (keys::KEY_Shift_L..=keys::KEY_Hyper_R).chain([
                keys::KEY_Mode_switch,
                keys::KEY_Num_Lock,
                keys::KEY_ISO_Lock,
                keys::KEY_ISO_Group_Latch,
                keys::KEY_ISO_Group_Lock,
                keys::KEY_ISO_Level2_Latch,
                keys::KEY_ISO_Level3_Shift,
                keys::KEY_ISO_Level3_Latch,
                keys::KEY_ISO_Level3_Lock,
                keys::KEY_ISO_Level5_Shift,
                keys::KEY_ISO_Level5_Latch,
                keys::KEY_ISO_Level5_Lock,
            ]) {
                input.select(keysym);
                jwm.on_key_press_internal(&mut backend, 1, held.bits())
                    .unwrap();
                assert_eq!(jwm.chord_armed_until, deadline);
                assert_eq!(*input.grabs.lock().unwrap(), vec![true]);
            }
            input.select(keys::KEY_r);
            jwm.on_key_press_internal(&mut backend, 1, held.bits())
                .unwrap();
            assert!(jwm.chord_armed_until.is_none());
            assert_eq!(*input.grabs.lock().unwrap(), vec![true, false]);
            assert_eq!(
                backend.toast_log.lock().unwrap().len(),
                usize::from(held == Mods::CONTROL)
            );

            for second in [keys::KEY_Escape, keys::KEY_z, keys::KEY_Shift_L] {
                input.select(keys::KEY_space);
                jwm.on_key_press_internal(&mut backend, 1, Mods::ALT.bits())
                    .unwrap();
                if second == keys::KEY_Shift_L {
                    // Even a modifier press cannot keep an expired sequence
                    // alive; expiry runs before the modifier exception.
                    jwm.chord_armed_until =
                        Some(std::time::Instant::now() - Duration::from_millis(1));
                }
                input.select(second);
                jwm.on_key_press_internal(&mut backend, 1, 0).unwrap();
                assert!(jwm.chord_armed_until.is_none());
            }
        }
    }

    #[test]
    fn repeat_dispatch_chords_require_physical_presses_without_rearming() {
        use crate::backend::common_define::{Mods, keys};
        use crate::config::CompiledChord;
        use crate::jwm::types::{WMArgEnum, WMKey};
        use std::time::Duration;

        for repeatable in [false, true] {
            let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
            jwm.chord_compiled = Some(CompiledChord {
                leader: (Mods::ALT, keys::KEY_space),
                timeout: Duration::from_secs(60),
                bindings: vec![
                    WMKey::new(
                        Mods::empty(),
                        keys::KEY_r,
                        Some(count_repeat_dispatch),
                        WMArgEnum::Int(0),
                    )
                    .with_repeatable(repeatable),
                ],
            });
            input.select(keys::KEY_space);
            jwm.on_key_press_internal_with_repeat(&mut backend, 1, Mods::ALT.bits(), true)
                .unwrap();
            assert!(jwm.chord_armed_until.is_none());
            assert!(input.grabs.lock().unwrap().is_empty());
            jwm.on_key_press_internal_with_repeat(&mut backend, 1, Mods::ALT.bits(), false)
                .unwrap();
            let deadline = jwm.chord_armed_until;
            assert!(deadline.is_some());
            for (keysym, mods) in [
                (keys::KEY_space, Mods::ALT),
                (keys::KEY_r, Mods::empty()),
                (keys::KEY_z, Mods::empty()),
            ] {
                input.select(keysym);
                jwm.on_key_press_internal_with_repeat(&mut backend, 1, mods.bits(), true)
                    .unwrap();
                assert_eq!(jwm.chord_armed_until, deadline);
                assert_eq!(*input.grabs.lock().unwrap(), vec![true]);
                assert!(backend.toast_log.lock().unwrap().is_empty());
            }
            input.select(keys::KEY_r);
            jwm.on_key_press_internal_with_repeat(&mut backend, 1, 0, false)
                .unwrap();
            assert!(jwm.chord_armed_until.is_none());
            assert_eq!(*input.grabs.lock().unwrap(), vec![true, false]);
            assert_eq!(backend.toast_log.lock().unwrap().len(), 1);
            jwm.on_key_press_internal_with_repeat(&mut backend, 1, 0, true)
                .unwrap();
            assert_eq!(backend.toast_log.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn tags_overview_escape_cancels_a_press_before_closing_and_ignores_key_repeat() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        backend.compositor_enabled = true;
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        jwm.features.system_ui.tags_overview_mut().unwrap().pending =
            Some(crate::jwm::features::tags_overview::PendingCellPress {
                cell: 0,
                window: None,
                dragging: false,
            });
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Escape,
            Mods::empty(),
            false,
        );
        assert!(jwm.features.system_ui.is_tags_overview());
        assert!(
            jwm.features
                .system_ui
                .tags_overview()
                .unwrap()
                .pending
                .is_none()
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Escape,
            Mods::empty(),
            true,
        );
        assert!(jwm.features.system_ui.is_tags_overview());
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Escape,
            Mods::empty(),
            false,
        );
        assert!(!jwm.features.system_ui.is_tags_overview());
    }

    #[test]
    fn tags_overview_x11_escape_holds_the_grab_until_its_matching_release() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        backend.compositor_enabled = true;
        input
            .release_needs_grab
            .store(true, std::sync::atomic::Ordering::Relaxed);
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Escape,
            Mods::empty(),
            false,
        );
        assert!(jwm.features.system_ui.is_tags_overview());
        assert_ne!(input.grabs.lock().unwrap().last(), Some(&false));
        // Rebuilds and repeated Escape presses cannot lose the paired code.
        jwm.refresh_tags_overview();
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Escape,
            Mods::empty(),
            true,
        );
        assert!(!jwm.release_tags_overview_escape(&mut backend, 2));
        assert!(jwm.features.system_ui.is_tags_overview());
        assert!(jwm.release_tags_overview_escape(&mut backend, 1));
        assert!(!jwm.features.system_ui.is_tags_overview());
        assert_eq!(input.grabs.lock().unwrap().last(), Some(&false));
        assert!(!jwm.release_tags_overview_escape(&mut backend, 1));
    }

    #[test]
    fn tags_overview_x11_drag_escape_release_cannot_close_and_new_keys_cancel_pending_dismissal() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        backend.compositor_enabled = true;
        input
            .release_needs_grab
            .store(true, std::sync::atomic::Ordering::Relaxed);
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        jwm.features.system_ui.tags_overview_mut().unwrap().pending =
            Some(crate::jwm::features::tags_overview::PendingCellPress {
                cell: 0,
                window: None,
                dragging: false,
            });
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Escape,
            Mods::empty(),
            false,
        );
        assert!(!jwm.release_tags_overview_escape(&mut backend, 1));
        assert!(jwm.features.system_ui.is_tags_overview());
        // A genuine subsequent operation resumes ordinary overview policy.
        input.select(keys::KEY_Escape);
        jwm.on_key_press_internal_with_repeat(&mut backend, 1, 0, false)
            .unwrap();
        input.select(keys::KEY_Right);
        jwm.on_key_press_internal_with_repeat(&mut backend, 2, 0, false)
            .unwrap();
        assert!(!jwm.release_tags_overview_escape(&mut backend, 1));
        assert!(jwm.features.system_ui.is_tags_overview());
        jwm.cancel_tags_overview(&mut backend);
        assert_eq!(input.grabs.lock().unwrap().last(), Some(&false));
    }

    #[test]
    fn tags_overview_custom_toggle_precedes_reverse_cycling() {
        use crate::jwm::types::WMKey;
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        backend.compositor_enabled = true;
        jwm.key_bindings.push(WMKey::new(
            Mods::SHIFT,
            keys::KEY_Tab,
            Some(Jwm::toggle_tags_overview),
            WMArgEnum::Int(0),
        ));
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        assert!(jwm.features.system_ui.is_tags_overview());
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Tab,
            Mods::SHIFT,
            false,
        );
        assert!(!jwm.features.system_ui.is_tags_overview());
    }

    #[test]
    fn tags_overview_search_defers_to_a_custom_control_f_toggle() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        backend.compositor_enabled = true;
        jwm.key_bindings.push(crate::jwm::types::WMKey::new(
            Mods::CONTROL,
            keys::KEY_f,
            Some(Jwm::toggle_tags_overview),
            WMArgEnum::Int(0),
        ));
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_f,
            Mods::CONTROL,
            false,
        );
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn tags_overview_search_removes_the_entire_last_character() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        backend.compositor_enabled = true;
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        for key in [keys::KEY_r, keys::KEY_e, 0x0100_0301, keys::KEY_BackSpace] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::empty(), false);
        }
        assert_eq!(
            jwm.features.system_ui.overlay_parts().query.as_deref(),
            Some("r")
        );
    }

    #[test]
    fn tags_overview_query_cycles_matching_cells_and_restores_selection() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        backend.compositor_enabled = true;
        let mon = jwm.state.monitor_order[0];
        jwm.state.sel_mon = Some(mon);
        for (id, tags, title) in [(51, 2, "Report 3"), (52, 4, "Agenda"), (53, 8, "REPORT 3")] {
            let key =
                add_floating_configure_client(&mut jwm, WindowId::from_raw(id), mon, 0, false);
            jwm.state.clients[key].state.tags = tags;
            jwm.state.clients[key].name = title.into();
        }
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        let plain = Mods::empty();
        let press = |jwm: &mut Jwm, backend: &mut ConfigureReplyBackend, key, mods| {
            dispatch_shell_test_key(jwm, backend, &input, key, mods, false);
        };
        for (key, mods, expected) in [
            (keys::KEY_Tab, plain, 1),
            (keys::KEY_Tab, plain, 2),
            (keys::KEY_r, plain, 1),
            (keys::KEY_e, plain, 1),
            (keys::KEY_space, plain, 1),
            (keys::KEY_3, plain, 1),
            (keys::KEY_Tab, plain, 3),
            (keys::KEY_Tab, plain, 1),
            (keys::KEY_Tab, Mods::SHIFT, 3),
            (keys::KEY_w, Mods::CONTROL, 3),
            (keys::KEY_u, Mods::CONTROL, 2),
            (keys::KEY_Return, plain, 2),
            (keys::KEY_3, plain, 1),
            (keys::KEY_Escape, plain, 2),
        ] {
            press(&mut jwm, &mut backend, key, mods);
            assert_eq!(
                jwm.features.system_ui.tags_overview().unwrap().selected,
                expected
            );
            assert_eq!(jwm.state.monitors[mon].get_active_tags(), 1);
        }
        assert!(
            jwm.features
                .system_ui
                .tags_overview()
                .unwrap()
                .workspace_query()
                .is_none()
        );
        press(&mut jwm, &mut backend, keys::KEY_4, plain);
        assert!(!jwm.features.system_ui.is_active());
        assert_eq!(jwm.state.monitors[mon].get_active_tags(), 8);
    }

    #[test]
    fn tags_overview_search_does_not_commit_a_replacement_match_before_repainting() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        backend.compositor_enabled = true;
        let mon = jwm.state.monitor_order[0];
        jwm.state.sel_mon = Some(mon);
        let earlier =
            add_floating_configure_client(&mut jwm, WindowId::from_raw(51), mon, 0, false);
        let later = add_floating_configure_client(&mut jwm, WindowId::from_raw(52), mon, 0, false);
        for (key, tags) in [(earlier, 2), (later, 4)] {
            jwm.state.clients[key].state.tags = tags;
            jwm.state.clients[key].name = "XYZ".into();
        }
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_z,
            Mods::empty(),
            false,
        );
        assert_eq!(jwm.features.system_ui.tags_overview().unwrap().selected, 1);
        jwm.state.clients[earlier].state.is_swallowed = true;
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Return,
            Mods::empty(),
            false,
        );
        assert_eq!(jwm.features.system_ui.tags_overview().unwrap().selected, 2);
        assert_eq!(jwm.state.monitors[mon].get_active_tags(), 1);
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Return,
            Mods::empty(),
            false,
        );
        assert_eq!(jwm.state.monitors[mon].get_active_tags(), 4);
    }

    #[test]
    fn tags_overview_window_cycle_honours_reverse_tab_and_custom_toggle() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        backend.compositor_enabled = true;
        let mon = jwm.state.monitor_order[0];
        jwm.state.sel_mon = Some(mon);
        for id in [51, 52, 53] {
            let key =
                add_floating_configure_client(&mut jwm, WindowId::from_raw(id), mon, 0, false);
            jwm.state.clients[key].name = format!("Q{id}");
        }
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        assert!(jwm.edit_workspace_search(&mut backend, keys::KEY_q, Mods::empty()));
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_ISO_Left_Tab,
            Mods::CONTROL | Mods::SHIFT,
            false,
        );
        assert!(
            jwm.workspace_window_caption()
                .unwrap()
                .starts_with("Window 3 of 3")
        );
        jwm.key_bindings.push(crate::jwm::types::WMKey::new(
            Mods::CONTROL,
            keys::KEY_Tab,
            Some(Jwm::toggle_tags_overview),
            WMArgEnum::Int(0),
        ));
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Tab,
            Mods::CONTROL,
            false,
        );
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn tags_overview_ctrl_enter_defers_to_a_custom_panel_toggle() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        backend.compositor_enabled = true;
        jwm.key_bindings.push(crate::jwm::types::WMKey::new(
            Mods::CONTROL,
            keys::KEY_Return,
            Some(Jwm::toggle_tags_overview),
            WMArgEnum::Int(0),
        ));
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        assert!(jwm.edit_workspace_search(&mut backend, keys::KEY_q, Mods::empty()));
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Return,
            Mods::CONTROL,
            false,
        );
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn tags_overview_ctrl_enter_rechecks_the_first_match_even_on_the_same_workspace() {
        for enter in [keys::KEY_Return, keys::KEY_KP_Enter] {
            let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
            backend.compositor_enabled = true;
            let mon = jwm.state.monitor_order[0];
            jwm.state.sel_mon = Some(mon);
            let older =
                add_floating_configure_client(&mut jwm, WindowId::from_raw(51), mon, 0, false);
            let newer =
                add_floating_configure_client(&mut jwm, WindowId::from_raw(52), mon, 0, false);
            for key in [older, newer] {
                jwm.state.clients[key].name = "Q4 notes".into();
            }
            jwm.focus(&mut backend, Some(newer)).unwrap();
            jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
                .unwrap();
            dispatch_shell_test_key(
                &mut jwm,
                &mut backend,
                &input,
                keys::KEY_q,
                Mods::empty(),
                false,
            );
            assert!(
                jwm.features
                    .system_ui
                    .overlay_parts()
                    .hint
                    .contains("Ctrl+Enter")
            );
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, enter, Mods::CONTROL, true);
            assert!(jwm.features.system_ui.is_tags_overview());
            jwm.state.clients[newer].name = "Unrelated".into();
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, enter, Mods::CONTROL, false);
            assert!(jwm.features.system_ui.is_tags_overview());
            assert_eq!(jwm.get_selected_client_key(), Some(newer));
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, enter, Mods::CONTROL, false);
            assert!(!jwm.features.system_ui.is_active());
            assert_eq!(jwm.get_selected_client_key(), Some(older));
        }
    }

    #[test]
    fn tags_overview_no_match_blocks_confirmation_and_window_transfer() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        backend.compositor_enabled = true;
        let mon = jwm.state.monitor_order[0];
        jwm.state.sel_mon = Some(mon);
        let focused =
            add_floating_configure_client(&mut jwm, WindowId::from_raw(41), mon, 0, false);
        let other = add_floating_configure_client(&mut jwm, WindowId::from_raw(42), mon, 0, false);
        jwm.state.clients[other].state.tags = 8;
        jwm.state.clients[other].class = "Browser".into();
        jwm.focus(&mut backend, Some(focused)).unwrap();
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        let plain = Mods::empty();
        for (key, mods) in [
            (keys::KEY_f, Mods::CONTROL),
            (keys::KEY_Return, Mods::CONTROL),
            (keys::KEY_b, plain),
            (keys::KEY_r, plain),
            (keys::KEY_q, plain),
            (keys::KEY_Tab, plain),
            (keys::KEY_Return, plain),
            (keys::KEY_Return, Mods::CONTROL),
            (keys::KEY_Return, Mods::SHIFT),
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, mods, false);
        }
        assert_eq!(jwm.state.clients[focused].state.tags, 1);
        assert_eq!(jwm.state.monitors[mon].get_active_tags(), 1);
        let overlay = jwm.features.system_ui.overlay_parts();
        assert_eq!(overlay.title, "0 workspaces");
        assert_eq!(overlay.query.as_deref(), Some("brq"));
        assert_eq!(overlay.items, ["No matching workspaces"]);
        for key in [keys::KEY_BackSpace, keys::KEY_Return] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, plain, false);
        }
        assert_eq!(jwm.state.monitors[mon].get_active_tags(), 8);
        assert!(!jwm.features.system_ui.is_active());
    }

    #[test]
    fn tags_overview_tab_skips_empty_cells_and_waits_for_enter() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        backend.compositor_enabled = true;
        let mon = jwm.state.monitor_order[0];
        jwm.state.sel_mon = Some(mon);
        for (id, mask) in [(51, 1), (52, 8)] {
            let key =
                add_floating_configure_client(&mut jwm, WindowId::from_raw(id), mon, 0, false);
            jwm.state.clients[key].state.tags = mask;
        }
        jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        for (symbol, mods, expected) in [
            (keys::KEY_Tab, Mods::empty(), 3),
            (keys::KEY_Tab, Mods::SHIFT, 0),
            (keys::KEY_ISO_Left_Tab, Mods::SHIFT, 3),
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, symbol, mods, false);
            assert_eq!(
                jwm.features.system_ui.tags_overview().unwrap().selected,
                expected
            );
            assert_eq!(jwm.state.monitors[mon].get_active_tags(), 1);
        }
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Return,
            Mods::empty(),
            false,
        );
        assert!(!jwm.features.system_ui.is_tags_overview());
        assert_eq!(jwm.state.monitors[mon].get_active_tags(), 8);
    }

    #[test]
    fn tags_overview_shift_enter_moves_once_and_waits_for_an_explicit_follow() {
        for enter in [keys::KEY_Return, keys::KEY_KP_Enter] {
            let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
            backend.compositor_enabled = true;
            let mon = jwm.state.monitor_order[0];
            jwm.state.sel_mon = Some(mon);
            let key =
                add_floating_configure_client(&mut jwm, WindowId::from_raw(31), mon, 0, false);
            jwm.focus(&mut backend, Some(key)).unwrap();
            jwm.toggle_tags_overview(&mut backend, &WMArgEnum::Int(0))
                .unwrap();
            assert!(
                jwm.features
                    .system_ui
                    .overlay_parts()
                    .hint
                    .contains("Shift+Enter")
            );
            let mut press = |symbol, mods, repeat| {
                dispatch_shell_test_key(&mut jwm, &mut backend, &input, symbol, mods, repeat);
                (
                    jwm.state.clients[key].state.tags,
                    jwm.state.monitors[mon].get_active_tags(),
                    jwm.features.system_ui.is_tags_overview(),
                )
            };
            assert_eq!(press(keys::KEY_Right, Mods::empty(), false), (1, 1, true));
            assert_eq!(press(enter, Mods::SHIFT, true), (1, 1, true));
            assert_eq!(press(enter, Mods::SHIFT, false), (2, 1, true));
            assert_eq!(press(enter, Mods::empty(), true), (2, 1, true));
            assert_eq!(press(enter, Mods::empty(), false), (2, 2, false));
        }
    }

    #[test]
    fn overview_arrows_browse_with_opening_modifiers_and_space_confirms_once() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        backend.compositor_enabled = true;
        let mon = jwm.state.monitor_order[0];
        jwm.state.sel_mon = Some(mon);
        for id in 51..=53 {
            add_floating_configure_client(&mut jwm, WindowId::from_raw(id), mon, 0, false);
        }
        jwm.toggle_overview(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        jwm.jump_overview_edge(&mut backend, false).unwrap();
        for (key, index) in [
            (keys::KEY_Right, 1),
            (keys::KEY_Down, 2),
            (keys::KEY_Left, 1),
            (keys::KEY_Up, 0),
            (keys::KEY_Left, 2),
        ] {
            dispatch_shell_test_key(
                &mut jwm,
                &mut backend,
                &input,
                key,
                Mods::ALT | Mods::CONTROL,
                true,
            );
            assert!(jwm.features.overview.active);
            assert_eq!(jwm.features.overview.index, index);
        }
        let selected = jwm.features.overview.get_selected_client();
        for repeat in [true, false] {
            dispatch_shell_test_key(
                &mut jwm,
                &mut backend,
                &input,
                keys::KEY_space,
                Mods::empty(),
                repeat,
            );
            assert_eq!(jwm.features.overview.active, repeat);
        }
        assert!(jwm.mouse_focus_blocked());
        assert_eq!(jwm.get_selected_client_key(), selected);
    }

    #[test]
    fn repeat_dispatch_overview_opener_does_not_immediately_confirm() {
        use crate::backend::common_define::{Mods, keys};

        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        for (keysym, mods) in [
            (keys::KEY_Tab, Mods::ALT | Mods::CONTROL),
            (keys::KEY_Return, Mods::empty()),
        ] {
            jwm.features.overview.active = true;
            input.select(keysym);
            jwm.on_key_press_internal_with_repeat(&mut backend, 1, mods.bits(), true)
                .unwrap();
            assert!(jwm.features.overview.active);
            jwm.on_key_press_internal_with_repeat(&mut backend, 1, mods.bits(), false)
                .unwrap();
            assert!(!jwm.features.overview.active);
        }
    }

    #[test]
    fn screenshot_toolbar_tool_hints_match_keyboard_actions() {
        use crate::backend::api::KeyOps;
        use crate::backend::common_define::{KeySym, Mods};
        use crate::jwm::features::screenshot::{ScreenshotTool, ToolbarCommand};

        struct ToolKeys;
        impl KeyOps for ToolKeys {
            fn grab_keys(
                &self,
                root: WindowId,
                bindings: &[(Mods, KeySym)],
            ) -> Result<(), BackendError> {
                DummyKeyOps.grab_keys(root, bindings)
            }

            fn clear_key_grabs(&self, root: WindowId) -> Result<(), BackendError> {
                DummyKeyOps.clear_key_grabs(root)
            }

            fn clean_mods(&self, raw: u16) -> Mods {
                Mods::from_bits_truncate(raw)
            }

            fn keysym_from_keycode(&mut self, keycode: u8) -> Result<KeySym, BackendError> {
                Ok(u32::from(keycode))
            }

            fn clear_cache(&mut self) {}
        }

        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        backend.key_ops = Box::new(ToolKeys);
        jwm.s_w = 800;
        jwm.s_h = 600;
        jwm.features.screenshot.start();
        jwm.features
            .screenshot
            .select_rect(Rect::new(100, 100, 200, 100));
        for (key, tool) in [
            (b'p', ScreenshotTool::Pencil),
            (b'v', ScreenshotTool::Select),
            (b'f', ScreenshotTool::Pencil),
            (b'l', ScreenshotTool::Line),
            (b'a', ScreenshotTool::Arrow),
            (b'r', ScreenshotTool::Rectangle),
            (b'b', ScreenshotTool::FilledRectangle),
            (b'c', ScreenshotTool::Ellipse),
            (b'o', ScreenshotTool::Ellipse),
            (b'h', ScreenshotTool::Marker),
            (b't', ScreenshotTool::Text),
            (b'n', ScreenshotTool::Counter),
            (b'x', ScreenshotTool::Pixelate),
            (b'i', ScreenshotTool::Invert),
        ] {
            jwm.features.screenshot.set_tool(ScreenshotTool::Select);
            jwm.on_key_press_internal(&mut backend, key, 0).unwrap();
            assert_eq!(jwm.features.screenshot.tool, tool);
            let command = ToolbarCommand::SelectTool(tool);
            let hint = command.hint();
            let shortcuts = hint.split(" · ").nth(1).unwrap();
            let key_label = char::from(key).to_ascii_uppercase().to_string();
            assert!(
                shortcuts
                    .split(" / ")
                    .any(|part| part == key_label.as_str())
            );
            let index = jwm
                .features
                .screenshot
                .toolbar_entries()
                .iter()
                .position(|entry| entry.command == Some(command))
                .unwrap();
            jwm.features.screenshot.hovered_button = Some(index);
            jwm.sync_screenshot_toolbar(&mut backend);
            assert_eq!(backend.capture_hint.as_deref(), Some(hint));
        }
        jwm.features.screenshot.hovered_button = None;
        jwm.sync_screenshot_toolbar(&mut backend);
        assert!(
            backend
                .capture_hint
                .as_deref()
                .unwrap()
                .contains("Enter / Space save")
        );

        // Long capture has the same entry through its advertised key and
        // toolbar command; drawing keys must stop changing the editor in it.
        jwm.on_key_press_internal(&mut backend, b's', 0).unwrap();
        assert!(jwm.features.screenshot.scrolling);
        let tool = jwm.features.screenshot.tool;
        jwm.on_key_press_internal(&mut backend, b'p', 0).unwrap();
        assert_eq!(jwm.features.screenshot.tool, tool);
        jwm.on_key_press_internal(&mut backend, b'c', Mods::CONTROL.bits())
            .unwrap();
        assert!(
            backend
                .capture_hint
                .as_deref()
                .unwrap()
                .contains("finishing")
        );
        jwm.cancel_screenshot_select(&mut backend);
        jwm.features.screenshot.start();
        jwm.features
            .screenshot
            .select_rect(Rect::new(100, 100, 200, 100));
        jwm.apply_screenshot_toolbar_command(&mut backend, ToolbarCommand::Scroll);
        assert!(jwm.features.screenshot.scrolling);
        assert!(jwm.features.screenshot.toolbar.is_none());
        jwm.cancel_screenshot_select(&mut backend);
    }

    #[test]
    fn screenshot_text_hints_follow_keyboard_and_toolbar_context() {
        use crate::backend::api::KeyOps;
        use crate::backend::common_define::{KeySym, Mods, keys};
        use crate::backend::compositor_common::capture_hint::screenshot_editor_hint_label;
        use crate::jwm::features::screenshot::{ScreenshotTool, ToolbarCommand};

        struct TextKeys;
        impl KeyOps for TextKeys {
            fn grab_keys(
                &self,
                root: WindowId,
                bindings: &[(Mods, KeySym)],
            ) -> Result<(), BackendError> {
                DummyKeyOps.grab_keys(root, bindings)
            }

            fn clear_key_grabs(&self, root: WindowId) -> Result<(), BackendError> {
                DummyKeyOps.clear_key_grabs(root)
            }

            fn clean_mods(&self, raw: u16) -> Mods {
                Mods::from_bits_truncate(raw)
            }

            fn keysym_from_keycode(&mut self, keycode: u8) -> Result<KeySym, BackendError> {
                Ok(match keycode {
                    1 => keys::KEY_Return,
                    2 => keys::KEY_Escape,
                    _ => keys::KEY_space,
                })
            }

            fn clear_cache(&mut self) {}
        }

        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        backend.key_ops = Box::new(TextKeys);
        jwm.s_w = 800;
        jwm.s_h = 600;
        jwm.features.screenshot.start();
        jwm.features
            .screenshot
            .select_rect(Rect::new(100, 100, 200, 100));
        jwm.features.screenshot.set_tool(ScreenshotTool::Text);
        jwm.sync_screenshot_toolbar(&mut backend);
        assert_eq!(
            backend.capture_hint.as_deref(),
            Some(screenshot_editor_hint_label(false))
        );

        jwm.features.screenshot.begin_annotation(120.0, 120.0);
        jwm.sync_screenshot_toolbar(&mut backend);
        assert_eq!(
            backend.capture_hint.as_deref(),
            Some(screenshot_editor_hint_label(true))
        );
        // Space remains text, even though the editor outside a label uses it
        // to save. The hint never embeds the draft's potentially private text.
        jwm.features.screenshot.text_input('x');
        jwm.on_key_press_internal(&mut backend, 3, 0).unwrap();
        assert!(jwm.features.screenshot.is_typing());
        assert_eq!(
            backend.capture_hint.as_deref(),
            Some(screenshot_editor_hint_label(true))
        );
        jwm.on_key_press_internal(&mut backend, 1, 0).unwrap();
        assert!(jwm.features.screenshot.active);
        assert!(!jwm.features.screenshot.is_typing());
        assert_eq!(
            backend.capture_hint.as_deref(),
            Some(screenshot_editor_hint_label(false))
        );

        jwm.features.screenshot.begin_annotation(120.0, 120.0);
        jwm.sync_screenshot_toolbar(&mut backend);
        jwm.on_key_press_internal(&mut backend, 2, 0).unwrap();
        assert!(jwm.features.screenshot.active);
        assert_eq!(
            backend.capture_hint.as_deref(),
            Some(screenshot_editor_hint_label(false))
        );

        jwm.features.screenshot.begin_annotation(120.0, 120.0);
        jwm.sync_screenshot_toolbar(&mut backend);
        jwm.apply_screenshot_toolbar_command(
            &mut backend,
            ToolbarCommand::SelectTool(ScreenshotTool::Pencil),
        );
        assert!(!jwm.features.screenshot.is_typing());
        assert_eq!(
            backend.capture_hint.as_deref(),
            Some(screenshot_editor_hint_label(false))
        );
        jwm.on_key_press_internal(&mut backend, 2, 0).unwrap();
        assert!(!jwm.features.screenshot.active);
        assert_eq!(backend.capture_hint, None);
        jwm.sync_screenshot_toolbar(&mut backend);
        assert_eq!(backend.capture_hint, None);
    }

    #[test]
    fn screenshot_nudges_republish_annotation_points_without_pointer_motion() {
        use crate::backend::api::KeyOps;
        use crate::backend::common_define::{KeySym, Mods, keys};
        use crate::jwm::features::screenshot::ScreenshotTool;

        struct NudgeKeys;
        impl KeyOps for NudgeKeys {
            fn grab_keys(
                &self,
                root: WindowId,
                bindings: &[(Mods, KeySym)],
            ) -> Result<(), BackendError> {
                DummyKeyOps.grab_keys(root, bindings)
            }

            fn clear_key_grabs(&self, root: WindowId) -> Result<(), BackendError> {
                DummyKeyOps.clear_key_grabs(root)
            }

            fn clean_mods(&self, raw: u16) -> Mods {
                Mods::from_bits_truncate(raw)
            }

            fn keysym_from_keycode(&mut self, keycode: u8) -> Result<KeySym, BackendError> {
                Ok(match keycode {
                    1 => keys::KEY_Right,
                    2 => keys::KEY_Up,
                    3 => keys::KEY_v,
                    _ => keys::KEY_Escape,
                })
            }

            fn clear_cache(&mut self) {}
        }

        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        backend.compositor_enabled = true;
        backend.key_ops = Box::new(NudgeKeys);
        jwm.s_w = 200;
        jwm.s_h = 200;
        jwm.features.screenshot.start();
        jwm.features
            .screenshot
            .select_rect(Rect::new(115, 100, 80, 80));
        jwm.features.screenshot.set_tool(ScreenshotTool::Line);
        jwm.features.screenshot.begin_annotation(125.0, 120.0);
        jwm.features.screenshot.update_annotation(165.0, 150.0);
        jwm.features.screenshot.commit_annotation();
        jwm.sync_screenshot_annotation_overlay(&mut backend, false);
        assert_eq!(backend.annotation_points, [(125.0, 120.0), (165.0, 150.0)]);

        for _ in 0..2 {
            // Shift+Right requests ten pixels: five fit on the first press,
            // then none. The scene must follow the crop on each key alone.
            jwm.on_key_press_internal(&mut backend, 1, Mods::SHIFT.bits())
                .unwrap();
            assert_eq!(
                jwm.features.screenshot.get_selection_rect(),
                Some(Rect::new(120, 100, 80, 80))
            );
            assert_eq!(backend.annotation_points, [(130.0, 120.0), (170.0, 150.0)]);
        }

        jwm.on_key_press_internal(&mut backend, 2, 0).unwrap();
        assert_eq!(
            jwm.features.screenshot.get_selection_rect(),
            Some(Rect::new(120, 99, 80, 80))
        );
        assert_eq!(backend.annotation_points, [(130.0, 119.0), (170.0, 149.0)]);

        jwm.on_key_press_internal(&mut backend, 3, 0).unwrap();
        assert_eq!(jwm.features.screenshot.tool, ScreenshotTool::Select);
        let width = jwm.features.screenshot.line_width;
        for (code, mods, expected) in [
            (2, Mods::ALT, Rect::new(120, 99, 80, 79)),
            (1, Mods::ALT | Mods::CONTROL, Rect::new(121, 99, 79, 79)),
            (
                2,
                Mods::ALT | Mods::CONTROL | Mods::SHIFT,
                Rect::new(121, 89, 79, 89),
            ),
        ] {
            jwm.on_key_press_internal(&mut backend, code, mods.bits())
                .unwrap();
            assert_eq!(jwm.features.screenshot.get_selection_rect(), Some(expected));
            assert_eq!(jwm.features.screenshot.line_width, width);
            assert_eq!(backend.annotation_points, [(130.0, 119.0), (170.0, 149.0)]);
        }
        jwm.features.screenshot.begin_crop_edit(150, 121);
        jwm.update_screenshot_crop_drag(&mut backend, 80, 100, false);
        assert_eq!(backend.annotation_points, [(60.0, 98.0), (100.0, 128.0)]);
        jwm.on_key_press_internal(&mut backend, 4, 0).unwrap();
        assert!(jwm.features.screenshot.committed);
        assert_eq!(
            jwm.features.screenshot.get_selection_rect(),
            Some(Rect::new(121, 89, 79, 89))
        );
        assert_eq!(backend.annotation_points, [(130.0, 119.0), (170.0, 149.0)]);
        jwm.on_key_press_internal(&mut backend, 2, Mods::CONTROL.bits())
            .unwrap();
        assert_eq!(jwm.features.screenshot.line_width, width + 1);
    }

    include!("remote_resize_tests.rs");

    fn add_floating_configure_client(
        jwm: &mut Jwm,
        window: WindowId,
        monitor: crate::core::models::MonitorKey,
        border_w: i32,
        no_decorations: bool,
    ) -> crate::core::models::ClientKey {
        let mut client = WMClient::new(window);
        client.mon = Some(monitor);
        client.state.tags = jwm.state.monitors[monitor].get_active_tags();
        client.state.is_floating = true;
        client.state.no_decorations = no_decorations;
        client.geometry.x = jwm.state.monitors[monitor].geometry.m_x + 80;
        client.geometry.y = jwm.state.monitors[monitor].geometry.m_y + 120;
        client.geometry.w = 640;
        client.geometry.h = 480;
        client.geometry.border_w = border_w;
        let client_key = jwm.insert_client(client);
        jwm.attach_to_monitor(client_key, monitor);
        client_key
    }

    #[test]
    fn dock_configure_requests_acknowledge_authoritative_geometry_once() {
        // Include border/stack-only and no-op requests, not just resize: none
        // may silently leave a dock client waiting for its configure reply.
        let masks = [
            ConfigWindowBits::WIDTH | ConfigWindowBits::HEIGHT,
            ConfigWindowBits::X | ConfigWindowBits::Y,
            ConfigWindowBits::BORDER_WIDTH,
            ConfigWindowBits::SIBLING | ConfigWindowBits::STACK_MODE,
            ConfigWindowBits::all(),
            ConfigWindowBits::empty(),
        ];
        for compositor in [false, true] {
            for border in [-1, 0, 3] {
                for mask in masks {
                    for same in [false, true] {
                        for fail in [false, true] {
                            let mut backend = ConfigureReplyBackend::new();
                            let mut jwm =
                                Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
                            backend.compositor_enabled = compositor;
                            let monitor = jwm.state.monitor_order[0];
                            let window = WindowId::from_raw(0x7fd0);
                            let key = add_floating_configure_client(
                                &mut jwm, window, monitor, border, false,
                            );
                            let client = &mut jwm.state.clients[key];
                            client.state.is_dock = true;
                            client.geometry.x = 5;
                            client.geometry.y = 5;
                            client.geometry.w = 1270;
                            client.geometry.h = 42;
                            client.geometry.old_x = 11;
                            client.geometry.old_y = 22;
                            client.geometry.old_w = 33;
                            client.geometry.old_h = 44;
                            client.geometry.old_border_w = 7;
                            let before = client.geometry.clone();
                            backend.window_ops.replies.lock().unwrap().clear();
                            backend.window_ops.applied.lock().unwrap().clear();
                            backend
                                .window_ops
                                .configure_attempts
                                .store(0, std::sync::atomic::Ordering::Relaxed);
                            backend.window_ops.resize_fail_configure = fail;
                            let request =
                                WindowChanges {
                                    x: mask.contains(ConfigWindowBits::X).then_some(if same {
                                        5
                                    } else {
                                        0
                                    }),
                                    y: mask.contains(ConfigWindowBits::Y).then_some(if same {
                                        5
                                    } else {
                                        0
                                    }),
                                    width: mask
                                        .contains(ConfigWindowBits::WIDTH)
                                        .then_some(if same { 1270 } else { 1280 }),
                                    height: mask
                                        .contains(ConfigWindowBits::HEIGHT)
                                        .then_some(if same { 42 } else { 60 }),
                                    border_width: mask
                                        .contains(ConfigWindowBits::BORDER_WIDTH)
                                        .then_some(if same { border.max(0) as u32 } else { 9 }),
                                    sibling: mask
                                        .contains(ConfigWindowBits::SIBLING)
                                        .then_some(WindowId::from_raw(0x7fd1)),
                                    stack_mode: mask
                                        .contains(ConfigWindowBits::STACK_MODE)
                                        .then_some(crate::backend::api::StackMode::Above),
                                };
                            let outcome = jwm.handle_regular_configure_request_params(
                                &mut backend,
                                key,
                                mask.bits(),
                                request,
                            );
                            if fail {
                                assert!(
                                    outcome
                                        .unwrap_err()
                                        .to_string()
                                        .contains("test configure failure")
                                );
                            } else {
                                outcome.unwrap();
                            }
                            assert_eq!(jwm.state.clients[key].geometry, before);
                            assert_eq!(
                                backend
                                    .window_ops
                                    .configure_attempts
                                    .load(std::sync::atomic::Ordering::Relaxed),
                                1
                            );
                            assert!(
                                backend.window_ops.applied.lock().unwrap().is_empty(),
                                "must not apply separately before configure"
                            );
                            let replies = backend.window_ops.replies.lock().unwrap();
                            if fail {
                                assert!(replies.is_empty());
                            } else {
                                assert_eq!(
                                    *replies,
                                    vec![ConfigureReply {
                                        window,
                                        x: 5,
                                        y: 5,
                                        width: 1270,
                                        height: 42,
                                        border: border.max(0) as u32,
                                    }]
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    fn assert_fullscreen_configure_request_is_rejected(hidden: bool) {
        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let fullscreen = Rect::new(0, 0, 1920, 1080);
        let parked = Rect::new(-4096, fullscreen.y, fullscreen.w, fullscreen.h);
        let current = if hidden { parked } else { fullscreen };
        let pre_fullscreen = Rect::new(240, 130, 960, 700);
        let window = WindowId::from_raw(if hidden { 0x7f02 } else { 0x7f01 });

        let mut client = WMClient::new(window);
        client.mon = Some(monitor);
        client.state.tags = jwm.state.monitors[monitor].get_active_tags();
        client.state.is_floating = true;
        client.state.is_fullscreen = true;
        client.state.is_hidden = hidden;
        client.geometry.x = current.x;
        client.geometry.y = current.y;
        client.geometry.w = current.w;
        client.geometry.h = current.h;
        client.geometry.old_x = pre_fullscreen.x;
        client.geometry.old_y = pre_fullscreen.y;
        client.geometry.old_w = pre_fullscreen.w;
        client.geometry.old_h = pre_fullscreen.h;
        client.geometry.border_w = 0;
        client.geometry.old_border_w = 7;
        if hidden {
            client.geometry.hidden_x = Some(parked.x);
            client.geometry.hidden_restore_rect = Some(fullscreen);
        }
        let client_key = jwm.insert_client(client);
        jwm.attach_to_monitor(client_key, monitor);
        let before = jwm.state.clients[client_key].geometry.clone();

        let mask = (ConfigWindowBits::X
            | ConfigWindowBits::Y
            | ConfigWindowBits::WIDTH
            | ConfigWindowBits::HEIGHT
            | ConfigWindowBits::BORDER_WIDTH)
            .bits();
        jwm.handle_regular_configure_request_params(
            &mut backend,
            client_key,
            mask,
            WindowChanges {
                x: Some(333),
                y: Some(222),
                width: Some(640),
                height: Some(480),
                border_width: Some(19),
                ..Default::default()
            },
        )
        .unwrap();

        let after = &jwm.state.clients[client_key];
        assert_eq!(after.geometry, before);
        assert!(after.state.is_fullscreen);
        assert_eq!(
            backend
                .window_ops
                .replies
                .lock()
                .expect("configure reply lock")
                .as_slice(),
            &[ConfigureReply {
                window,
                x: current.x,
                y: current.y,
                width: current.w as u32,
                height: current.h as u32,
                border: 0,
            }]
        );
    }

    #[test]
    fn fullscreen_rejects_complete_client_configure_without_losing_return_slot() {
        assert_fullscreen_configure_request_is_rejected(false);
    }

    #[test]
    fn hidden_fullscreen_rejects_configure_without_losing_parked_geometry() {
        assert_fullscreen_configure_request_is_rejected(true);
    }

    /// A floating client resting at `restore` on a tag the monitor is not
    /// viewing, parked off-screen by the real `hide_client` path. The
    /// configure replies recorded while parking it are dropped.
    fn add_unviewed_tag_configure_client(
        jwm: &mut Jwm,
        backend: &mut ConfigureReplyBackend,
        window: WindowId,
        restore: Rect,
    ) -> crate::core::models::ClientKey {
        let monitor = jwm.state.monitor_order[0];
        let unviewed =
            crate::config::CONFIG.load().tagmask() & !jwm.state.monitors[monitor].get_active_tags();
        let client_key = add_floating_configure_client(jwm, window, monitor, 2, false);
        {
            let client = &mut jwm.state.clients[client_key];
            client.state.tags = unviewed & unviewed.wrapping_neg();
            client.geometry.x = restore.x;
            client.geometry.y = restore.y;
            client.geometry.w = restore.w;
            client.geometry.h = restore.h;
            client.geometry.old_x = 11;
            client.geometry.old_y = 22;
            client.geometry.old_w = 33;
            client.geometry.old_h = 44;
        }
        assert_ne!(jwm.state.clients[client_key].state.tags, 0);
        assert!(!jwm.is_client_visible_by_key(client_key));
        jwm.hide_client(backend, client_key);
        assert_eq!(
            jwm.state.clients[client_key].geometry.hidden_restore_rect,
            Some(restore)
        );
        backend
            .window_ops
            .replies
            .lock()
            .expect("configure reply lock")
            .clear();
        client_key
    }

    /// The configure traffic `window` received stayed off-screen: every
    /// reply is at `parked_x`, and nothing was committed through
    /// `apply_window_changes`.
    fn assert_configure_stayed_parked(
        backend: &ConfigureReplyBackend,
        window: WindowId,
        parked_x: i32,
    ) {
        let replies = backend
            .window_ops
            .replies
            .lock()
            .expect("configure reply lock");
        assert!(
            replies.iter().any(|reply| reply.window == window),
            "the client must still be answered"
        );
        assert!(
            replies
                .iter()
                .filter(|reply| reply.window == window)
                .all(|reply| reply.x == parked_x),
            "a parked client was configured on screen: {replies:?}"
        );
        assert!(
            backend
                .window_ops
                .applied
                .lock()
                .expect("applied changes lock")
                .iter()
                .all(|(candidate, _)| *candidate != window),
            "a parked client was committed on screen"
        );
    }

    #[test]
    fn move_only_configure_on_an_unviewed_tag_moves_the_restore_slot_not_the_window() {
        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let work = jwm.monitor_work_area(monitor).unwrap();
        let window = WindowId::from_raw(0x7f50);
        let restore = Rect::new(work.x + 200, work.y + 100, 640, 480);
        let client_key = add_unviewed_tag_configure_client(&mut jwm, &mut backend, window, restore);
        let parked_x = jwm.state.clients[client_key].geometry.x;
        assert!(parked_x + jwm.state.clients[client_key].total_width() <= work.x);

        jwm.handle_regular_configure_request_params(
            &mut backend,
            client_key,
            (ConfigWindowBits::X | ConfigWindowBits::Y).bits(),
            WindowChanges {
                x: Some(work.x + 300),
                y: Some(work.y + 200),
                ..Default::default()
            },
        )
        .unwrap();

        let requested = Rect::new(work.x + 300, work.y + 200, 640, 480);
        let client = &jwm.state.clients[client_key];
        assert_eq!(client.geometry.x, parked_x);
        assert_eq!(client.geometry.hidden_x, Some(parked_x));
        assert_eq!(client.geometry.hidden_restore_rect, Some(requested));
        assert_eq!(
            (
                client.geometry.old_x,
                client.geometry.old_y,
                client.geometry.old_w,
                client.geometry.old_h
            ),
            (11, 22, 33, 44),
            "the parking coordinate must not leak into old_*"
        );
        assert_configure_stayed_parked(&backend, window, parked_x);

        // Viewing its tag restores the position the client asked for.
        let active = jwm.state.monitors[monitor].get_active_tags();
        jwm.state.clients[client_key].state.tags = active;
        jwm.show_client(&mut backend, client_key);
        let client = &jwm.state.clients[client_key];
        assert_eq!(
            (client.geometry.x, client.geometry.y),
            (requested.x, requested.y)
        );
    }

    #[test]
    fn configure_of_a_minimized_client_resizes_its_restore_slot_and_stays_parked() {
        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let work = jwm.monitor_work_area(monitor).unwrap();
        let window = WindowId::from_raw(0x7f51);
        let border_w = 2;
        let restore = Rect::new(work.x + 200, work.y + 100, 640, 480);
        let client_key = add_floating_configure_client(&mut jwm, window, monitor, border_w, false);
        let desktop_left = jwm.desktop_left_edge();
        let parked_x = crate::jwm::visibility::hidden_x_left_of_desktop(
            desktop_left,
            restore.w + 2 * border_w,
        );
        {
            let client = &mut jwm.state.clients[client_key];
            client.state.is_hidden = true;
            client.state.minimized_order = 7;
            client.geometry.x = parked_x;
            client.geometry.y = restore.y;
            client.geometry.w = restore.w;
            client.geometry.h = restore.h;
            client.geometry.hidden_x = Some(parked_x);
            client.geometry.hidden_restore_rect = Some(restore);
            client.geometry.old_x = 11;
            client.geometry.old_y = 22;
            client.geometry.old_w = 33;
            client.geometry.old_h = 44;
        }

        jwm.handle_regular_configure_request_params(
            &mut backend,
            client_key,
            (ConfigWindowBits::X
                | ConfigWindowBits::Y
                | ConfigWindowBits::WIDTH
                | ConfigWindowBits::HEIGHT)
                .bits(),
            WindowChanges {
                x: Some(work.x + 50),
                y: Some(work.y + 60),
                width: Some(900),
                height: Some(500),
                ..Default::default()
            },
        )
        .unwrap();

        let requested = Rect::new(work.x + 50, work.y + 60, 900, 500);
        // The wider window needs a parking x further left to stay off-screen.
        let reparked_x = crate::jwm::visibility::hidden_x_left_of_desktop(
            desktop_left,
            requested.w + 2 * border_w,
        );
        let client = &jwm.state.clients[client_key];
        assert!(client.state.is_hidden);
        assert_eq!(client.state.minimized_order, 7);
        assert_eq!(client.geometry.hidden_restore_rect, Some(requested));
        assert_eq!(
            (
                client.geometry.x,
                client.geometry.y,
                client.geometry.w,
                client.geometry.h
            ),
            (reparked_x, requested.y, requested.w, requested.h)
        );
        assert_eq!(client.geometry.hidden_x, Some(reparked_x));
        assert_eq!(
            (
                client.geometry.old_x,
                client.geometry.old_y,
                client.geometry.old_w,
                client.geometry.old_h
            ),
            (11, 22, 33, 44)
        );
        assert_configure_stayed_parked(&backend, window, reparked_x);
    }

    #[test]
    fn move_of_a_dialog_on_an_unviewed_tag_is_clamped_into_its_restore_slot() {
        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        backend.property_ops.dialog = true;
        let monitor = jwm.state.monitor_order[0];
        let work = jwm.monitor_work_area(monitor).unwrap();
        let window = WindowId::from_raw(0x7f52);
        let restore = Rect::new(work.x + 200, work.y + 100, 400, 300);
        let client_key = add_unviewed_tag_configure_client(&mut jwm, &mut backend, window, restore);
        let parked_x = jwm.state.clients[client_key].geometry.x;

        // Past the right edge of the work area: the dialog clamp still
        // applies, to the restore slot.
        jwm.handle_regular_configure_request_params(
            &mut backend,
            client_key,
            (ConfigWindowBits::X | ConfigWindowBits::Y).bits(),
            WindowChanges {
                x: Some(work.x + work.w),
                y: Some(work.y + 40),
                ..Default::default()
            },
        )
        .unwrap();

        let total_w = jwm.state.clients[client_key].total_width();
        let client = &jwm.state.clients[client_key];
        assert_eq!(client.geometry.x, parked_x);
        assert_eq!(
            client.geometry.hidden_restore_rect,
            Some(Rect::new(work.x + work.w - total_w, work.y + 40, 400, 300))
        );
        assert_configure_stayed_parked(&backend, window, parked_x);
    }

    #[test]
    fn floating_configure_coordinates_stay_root_relative_on_a_secondary_monitor() {
        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        {
            let geometry = &mut jwm.state.monitors[monitor].geometry;
            geometry.m_x = 1920;
            geometry.m_y = 0;
            geometry.m_w = 1920;
            geometry.m_h = 1080;
            geometry.w_x = 1920;
            geometry.w_y = 0;
            geometry.w_w = 1920;
            geometry.w_h = 1080;
        }
        let window = WindowId::from_raw(0x7f03);
        let client_key = add_floating_configure_client(&mut jwm, window, monitor, 3, false);

        jwm.handle_regular_configure_request_params(
            &mut backend,
            client_key,
            (ConfigWindowBits::X | ConfigWindowBits::Y).bits(),
            WindowChanges {
                x: Some(2240),
                y: Some(180),
                ..Default::default()
            },
        )
        .unwrap();

        let client = &jwm.state.clients[client_key];
        assert_eq!((client.geometry.x, client.geometry.y), (2240, 180));
        let applied = backend
            .window_ops
            .applied
            .lock()
            .expect("applied changes lock");
        let (_, changes) = applied.last().expect("floating configure commit");
        assert_eq!((changes.x, changes.y), (Some(2240), Some(180)));
    }

    #[test]
    fn repeated_floating_size_preserves_a_visible_border_inset_restore() {
        let mut backend = ConfigureReplyBackend::new();
        backend.compositor_enabled = true;
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let work = jwm.monitor_work_area(monitor).unwrap();
        let key =
            add_floating_configure_client(&mut jwm, WindowId::from_raw(0x7f65), monitor, 3, false);
        let g = &mut jwm.state.clients[key].geometry;
        g.x = work.x + work.w / 3 + 3;
        g.y = work.y + 3;
        g.w = work.w / 3 - 6;
        g.h = work.h - 6;
        let before = g.clone();
        let mask = (ConfigWindowBits::WIDTH | ConfigWindowBits::HEIGHT).bits();
        for _ in 0..2 {
            jwm.handle_regular_configure_request_params(
                &mut backend,
                key,
                mask,
                WindowChanges {
                    width: Some(before.w as u32),
                    height: Some(before.h as u32),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(jwm.state.clients[key].geometry, before);
        }
        assert_eq!(backend.window_ops.replies.lock().unwrap().len(), 2);
        // A real size change still takes the original work-area clamp.
        jwm.handle_regular_configure_request_params(
            &mut backend,
            key,
            mask,
            WindowChanges {
                width: Some(before.w as u32 - 20),
                height: Some(before.h as u32),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(jwm.state.clients[key].geometry.w, before.w - 20);
        assert_eq!(jwm.state.clients[key].geometry.y, work.y);
        // Repeating a size while off-screen is not an acknowledgement exemption.
        jwm.state.clients[key].geometry.x = work.x + work.w + 100;
        let current = jwm.state.clients[key].geometry.clone();
        jwm.handle_regular_configure_request_params(
            &mut backend,
            key,
            mask,
            WindowChanges {
                width: Some(current.w as u32),
                height: Some(current.h as u32),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(jwm.state.clients[key].geometry.x + current.w + 6 <= work.x + work.w);
    }

    #[test]
    fn floating_border_request_commits_natively_but_csd_keeps_border_ownership() {
        for (no_decorations, initial, expected) in [(false, 3, 11), (true, 0, 0)] {
            let mut backend = ConfigureReplyBackend::new();
            let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
            let monitor = jwm.state.monitor_order[0];
            let window = WindowId::from_raw(if no_decorations { 0x7f05 } else { 0x7f04 });
            let client_key =
                add_floating_configure_client(&mut jwm, window, monitor, initial, no_decorations);

            jwm.handle_regular_configure_request_params(
                &mut backend,
                client_key,
                ConfigWindowBits::BORDER_WIDTH.bits(),
                WindowChanges {
                    border_width: Some(11),
                    ..Default::default()
                },
            )
            .unwrap();

            assert_eq!(jwm.state.clients[client_key].geometry.border_w, expected);
            let applied = backend
                .window_ops
                .applied
                .lock()
                .expect("applied changes lock");
            let (_, changes) = applied.last().expect("floating configure commit");
            assert_eq!(changes.border_width, Some(expected as u32));
        }
    }

    #[test]
    fn hostile_configure_values_are_bounded_and_clamped_without_overflow() {
        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let work_area = jwm.monitor_work_area(monitor).unwrap();
        let window = WindowId::from_raw(0x7f06);
        let client_key = add_floating_configure_client(&mut jwm, window, monitor, 3, false);

        jwm.handle_regular_configure_request_params(
            &mut backend,
            client_key,
            (ConfigWindowBits::X
                | ConfigWindowBits::Y
                | ConfigWindowBits::WIDTH
                | ConfigWindowBits::HEIGHT
                | ConfigWindowBits::BORDER_WIDTH)
                .bits(),
            WindowChanges {
                x: Some(i32::MAX),
                y: Some(i32::MIN),
                width: Some(u32::MAX),
                height: Some(u32::MAX),
                border_width: Some(u32::MAX),
                ..Default::default()
            },
        )
        .unwrap();

        let client = &jwm.state.clients[client_key];
        assert_eq!(
            (client.geometry.x, client.geometry.y),
            (work_area.x, work_area.y)
        );
        assert_eq!(
            (
                client.geometry.w,
                client.geometry.h,
                client.geometry.border_w
            ),
            (u16::MAX as i32, u16::MAX as i32, u16::MAX as i32)
        );
        let applied = backend
            .window_ops
            .applied
            .lock()
            .expect("applied changes lock");
        let (_, changes) = applied.last().expect("bounded configure commit");
        assert_eq!(changes.width, Some(u16::MAX as u32));
        assert_eq!(changes.height, Some(u16::MAX as u32));
        assert_eq!(changes.border_width, Some(u16::MAX as u32));
    }

    /// A floating client realized maximized on `axes` inside the monitor's
    /// work area, resting at `restore` (restore rect and `floating_*`).
    fn add_realized_maximized_configure_client(
        jwm: &mut Jwm,
        window: WindowId,
        axes: crate::backend::api::MaximizeAxes,
        restore: Rect,
        border_w: i32,
    ) -> crate::core::models::ClientKey {
        let monitor = jwm.state.monitor_order[0];
        let work = jwm.monitor_work_area(monitor).unwrap();
        let live = crate::core::maximize::maximize_target(restore, work, axes, border_w);
        let mut client = WMClient::new(window);
        client.mon = Some(monitor);
        client.state.tags = jwm.state.monitors[monitor].get_active_tags();
        client.state.is_floating = true;
        client.state.set_maximized_axes(axes);
        client.geometry.x = live.x;
        client.geometry.y = live.y;
        client.geometry.w = live.w;
        client.geometry.h = live.h;
        client.geometry.old_x = 11;
        client.geometry.old_y = 22;
        client.geometry.old_w = 33;
        client.geometry.old_h = 44;
        client.geometry.border_w = border_w;
        client.geometry.maximize_restore_rect = Some(restore);
        client.geometry.floating_x = restore.x;
        client.geometry.floating_y = restore.y;
        client.geometry.floating_w = restore.w;
        client.geometry.floating_h = restore.h;
        assert!(client.state.is_maximize_realized());
        let client_key = jwm.insert_client(client);
        jwm.attach_to_monitor(client_key, monitor);
        client_key
    }

    #[test]
    fn snap_after_maximize_replies_to_late_restore_and_accepts_other_client_sizes() {
        use crate::backend::api::MaximizeAxes;
        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let work = jwm.monitor_work_area(monitor).unwrap();
        let restore = Rect::new(
            work.x + work.w / 2 + 3,
            work.y + work.h / 2 + 3,
            work.w / 2 - 6,
            work.h / 2 - 6,
        );
        let key = add_realized_maximized_configure_client(
            &mut jwm,
            WindowId::from_raw(0x7f60),
            MaximizeAxes::BOTH,
            restore,
            3,
        );
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(key));
        jwm.snap_window(&mut backend, &WMArgEnum::StringVec(vec!["right".into()]))
            .unwrap();
        let target = jwm.state.clients[key].geometry.clone();
        assert!(jwm.snap_restore_guards.contains_key(&key));
        let replies = backend.window_ops.replies.lock().unwrap().len();
        // GTK can report the old outer x along with the prior normal height.
        for _ in 0..2 {
            jwm.handle_regular_configure_request_params(
                &mut backend,
                key,
                (ConfigWindowBits::X | ConfigWindowBits::WIDTH | ConfigWindowBits::HEIGHT).bits(),
                WindowChanges {
                    x: Some(restore.x - 3),
                    width: Some(restore.w as u32),
                    height: Some(restore.h as u32),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(jwm.state.clients[key].geometry, target);
        }
        assert_eq!(
            backend.window_ops.replies.lock().unwrap().len(),
            replies + 2
        );
        // An unrelated requested size retires the handshake protection.
        jwm.handle_regular_configure_request_params(
            &mut backend,
            key,
            (ConfigWindowBits::WIDTH | ConfigWindowBits::HEIGHT).bits(),
            WindowChanges {
                width: Some(restore.w as u32 - 20),
                height: Some(restore.h as u32 - 20),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(jwm.state.clients[key].geometry.h, restore.h - 20);
        assert!(!jwm.snap_restore_guards.contains_key(&key));
    }

    #[test]
    fn snap_restore_handshake_expires_and_never_protects_another_window() {
        use crate::backend::api::MaximizeAxes;
        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let restore = Rect::new(100, 100, 300, 200);
        let key = add_realized_maximized_configure_client(
            &mut jwm,
            WindowId::from_raw(0x7f61),
            MaximizeAxes::BOTH,
            restore,
            0,
        );
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(key));
        jwm.snap_window(&mut backend, &WMArgEnum::StringVec(vec!["right".into()]))
            .unwrap();
        let mut other = WMClient::new(WindowId::from_raw(0x7f62));
        other.mon = Some(monitor);
        other.state.is_floating = true;
        other.state.tags = 1;
        let second = jwm.insert_client(other);
        jwm.attach_to_monitor(second, monitor);
        let mask = (ConfigWindowBits::WIDTH | ConfigWindowBits::HEIGHT).bits();
        jwm.handle_regular_configure_request_params(
            &mut backend,
            second,
            mask,
            WindowChanges {
                width: Some(300),
                height: Some(200),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(jwm.state.clients[second].geometry.h, 200);
        jwm.snap_restore_guards.get_mut(&key).unwrap().expires =
            std::time::Instant::now() - std::time::Duration::from_millis(1);
        jwm.handle_regular_configure_request_params(
            &mut backend,
            key,
            mask,
            WindowChanges {
                width: Some(300),
                height: Some(200),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(jwm.state.clients[key].geometry.h, 200);
        assert!(!jwm.snap_restore_guards.contains_key(&key));
    }

    #[test]
    fn maximized_client_rejects_configure_request_on_its_axes_with_authoritative_geometry() {
        use crate::backend::api::MaximizeAxes;

        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let work = jwm.monitor_work_area(monitor).unwrap();
        let restore = Rect::new(work.x + 200, work.y + 150, 640, 480);
        let window = WindowId::from_raw(0x7f40);
        let client_key = add_realized_maximized_configure_client(
            &mut jwm,
            window,
            MaximizeAxes::BOTH,
            restore,
            0,
        );
        let before = jwm.state.clients[client_key].geometry.clone();
        let full_request = (ConfigWindowBits::X
            | ConfigWindowBits::Y
            | ConfigWindowBits::WIDTH
            | ConfigWindowBits::HEIGHT
            | ConfigWindowBits::BORDER_WIDTH)
            .bits();
        let changes = WindowChanges {
            x: Some(work.x + 333),
            y: Some(work.y + 222),
            width: Some(500),
            height: Some(400),
            border_width: Some(19),
            ..Default::default()
        };

        jwm.handle_regular_configure_request_params(
            &mut backend,
            client_key,
            full_request,
            changes.clone(),
        )
        .unwrap();

        let after = &jwm.state.clients[client_key];
        assert_eq!(
            after.geometry, before,
            "live, old_*, border, restore rect and floating_* must all survive"
        );
        assert_eq!(after.state.maximized_axes(), MaximizeAxes::BOTH);
        assert_eq!(
            backend
                .window_ops
                .replies
                .lock()
                .expect("configure reply lock")
                .as_slice(),
            &[ConfigureReply {
                window,
                x: before.x,
                y: before.y,
                width: before.w as u32,
                height: before.h as u32,
                border: 0,
            }]
        );
        assert!(
            backend
                .window_ops
                .applied
                .lock()
                .expect("applied changes lock")
                .is_empty()
        );

        // Control: the same request on an ordinary floating client applies.
        let control_window = WindowId::from_raw(0x7f41);
        let control = add_floating_configure_client(&mut jwm, control_window, monitor, 0, false);
        jwm.handle_regular_configure_request_params(&mut backend, control, full_request, changes)
            .unwrap();
        let control = &jwm.state.clients[control];
        assert_eq!(
            (
                control.geometry.x,
                control.geometry.y,
                control.geometry.w,
                control.geometry.h,
                control.geometry.border_w
            ),
            (work.x + 333, work.y + 222, 500, 400, 19)
        );
    }

    #[test]
    fn configure_request_on_the_free_axis_updates_live_and_restore_rect() {
        use crate::backend::api::MaximizeAxes;

        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let work = jwm.monitor_work_area(monitor).unwrap();
        let border_w = 2;
        let restore = Rect::new(work.x + 200, work.y + 150, 640, 480);
        let window = WindowId::from_raw(0x7f42);
        let client_key = add_realized_maximized_configure_client(
            &mut jwm,
            window,
            MaximizeAxes::VERT,
            restore,
            border_w,
        );
        let filled_y = jwm.state.clients[client_key].geometry.y;
        let filled_h = jwm.state.clients[client_key].geometry.h;
        assert_eq!((filled_y, filled_h), (work.y, work.h - 2 * border_w));

        jwm.handle_regular_configure_request_params(
            &mut backend,
            client_key,
            (ConfigWindowBits::X | ConfigWindowBits::WIDTH).bits(),
            WindowChanges {
                x: Some(work.x + 100),
                width: Some(800),
                ..Default::default()
            },
        )
        .unwrap();

        let client = &jwm.state.clients[client_key];
        assert_eq!(client.state.maximized_axes(), MaximizeAxes::VERT);
        assert_eq!(
            (
                client.geometry.x,
                client.geometry.y,
                client.geometry.w,
                client.geometry.h
            ),
            (work.x + 100, filled_y, 800, filled_h),
            "the free axis moves, the maximized axis stays filled"
        );
        let expected_restore = Rect::new(work.x + 100, restore.y, 800, restore.h);
        assert_eq!(
            client.geometry.maximize_restore_rect,
            Some(expected_restore)
        );
        assert_eq!(
            (
                client.geometry.floating_x,
                client.geometry.floating_y,
                client.geometry.floating_w,
                client.geometry.floating_h
            ),
            (
                expected_restore.x,
                expected_restore.y,
                expected_restore.w,
                expected_restore.h
            )
        );
    }

    /// A transient dialog maximized on one axis whose parent is shorter than
    /// the work area: the parent clamp cannot fit the filled height inside
    /// the parent and answered with the parent's top, so a move along the
    /// free axis pushed the dialog half off the screen.
    #[test]
    fn a_dialog_clamped_to_a_short_parent_keeps_its_maximized_axis() {
        use crate::backend::api::MaximizeAxes;

        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        backend.property_ops.dialog = true;
        let monitor = jwm.state.monitor_order[0];
        let work = jwm.monitor_work_area(monitor).unwrap();
        let border_w = 2;

        // The parent sits in the lower half of the work area, as a bstack
        // cell would.
        let parent_window = WindowId::from_raw(0x7f60);
        let parent = add_floating_configure_client(&mut jwm, parent_window, monitor, 0, false);
        {
            let geometry = &mut jwm.state.clients[parent].geometry;
            geometry.x = work.x;
            geometry.y = work.y + work.h / 2;
            geometry.w = work.w / 2;
            geometry.h = work.h / 2;
        }
        let window = WindowId::from_raw(0x7f61);
        backend.property_ops.transient = Some((window, parent_window));
        let restore = Rect::new(work.x + 40, work.y + work.h / 2 + 40, 400, 200);
        let client_key = add_realized_maximized_configure_client(
            &mut jwm,
            window,
            MaximizeAxes::VERT,
            restore,
            border_w,
        );
        let (filled_y, filled_h) = (
            jwm.state.clients[client_key].geometry.y,
            jwm.state.clients[client_key].geometry.h,
        );
        assert_eq!((filled_y, filled_h), (work.y, work.h - 2 * border_w));

        jwm.handle_regular_configure_request_params(
            &mut backend,
            client_key,
            ConfigWindowBits::X.bits(),
            WindowChanges {
                x: Some(work.x + 100),
                ..Default::default()
            },
        )
        .unwrap();

        let client = &jwm.state.clients[client_key];
        assert_eq!(client.state.maximized_axes(), MaximizeAxes::VERT);
        assert_eq!(
            (client.geometry.x, client.geometry.y, client.geometry.h),
            (work.x + 100, filled_y, filled_h),
            "the free axis moves inside the parent, the filled one stays put"
        );
        let applied = backend
            .window_ops
            .applied
            .lock()
            .expect("applied changes lock");
        let (_, changes) = applied
            .iter()
            .rev()
            .find(|(win, _)| *win == window)
            .expect("the dialog is configured");
        assert_eq!(
            (changes.x, changes.y, changes.height),
            (Some(work.x + 100), Some(filled_y), Some(filled_h as u32))
        );
    }

    #[test]
    fn launcher_does_not_interpret_shell_operators() {
        assert_eq!(
            crate::command_line::split_command_line("flameshot gui | sh -c 'echo unsafe'"),
            Ok(vec![
                "flameshot".into(),
                "gui".into(),
                "|".into(),
                "sh".into(),
                "-c".into(),
                "echo unsafe".into(),
            ])
        );
    }

    #[test]
    fn a_stale_toast_cannot_invoke_a_muted_replacement_even_with_the_same_action_key() {
        use crate::backend::api::{HitTarget, NotificationAction, ToastClick};
        use crate::core::controller::PointerPressDisposition;
        use crate::jwm::features::notifications::{NotificationRequest, now_unix_ms};

        for (sender_mute, dnd) in [(true, false), (false, true), (false, false)] {
            let (mut jwm, mut backend, _) = repeat_dispatch_fixture();
            jwm.do_not_disturb = false;
            let mut request = NotificationRequest {
                app: "Messenger".into(),
                summary: "First".into(),
                actions: vec![NotificationAction {
                    key: "open".into(),
                    label: "Open".into(),
                }],
                ..Default::default()
            };
            let id = jwm.post_notification(&mut backend, &request, 0);
            if sender_mute {
                let center = &mut jwm.features.notifications;
                let now = now_unix_ms();
                let shown = center.sender_mute(center.get(id).unwrap(), now).unwrap();
                center.toggle_sender_mute(id, &shown, now).unwrap();
            }
            jwm.do_not_disturb = dnd;
            request.replaces_id = id;
            request.summary = "Second".into();
            assert_eq!(jwm.post_notification(&mut backend, &request, 0), id);
            jwm.do_not_disturb = false;
            backend.toast_click = Some(ToastClick::Action {
                notification_id: id,
                action_key: "open".into(),
            });
            let press = jwm
                .on_button_press_internal(
                    &mut backend,
                    HitTarget::Background { output: None },
                    0,
                    1,
                    0,
                )
                .unwrap();
            assert!(matches!(press, PointerPressDisposition::Consumed));
            assert!(jwm.features.capture.take_swallowed_button_release());
            if sender_mute || dnd {
                assert!(jwm.features.notifications.get(id).unwrap().suppressed);
                assert!(jwm.dispatch_notification_action(&mut backend, id, "open"));
            }
            assert!(jwm.features.notifications.get(id).is_none());
        }
    }

    #[test]
    fn every_button_but_the_wheel_is_stopped_by_a_toast_card() {
        use super::{ToastPress, toast_press};
        use crate::backend::common_define::MouseButton;

        assert_eq!(toast_press(MouseButton::Left), ToastPress::Activate);
        // Middle and right dismiss without falling through to the tab-strip
        // cell (or window) under the card — and without invoking a chip.
        assert_eq!(toast_press(MouseButton::Middle), ToastPress::Dismiss);
        assert_eq!(toast_press(MouseButton::Right), ToastPress::Dismiss);
        // So do the side buttons: any real click on a card is the card's.
        assert_eq!(toast_press(MouseButton::from_u8(8)), ToastPress::Dismiss);
        assert_eq!(toast_press(MouseButton::from_u8(9)), ToastPress::Dismiss);
        // The wheel is not a click and never dismisses a card.
        for wheel in 4..=7 {
            assert_eq!(
                toast_press(MouseButton::from_u8(wheel)),
                ToastPress::Ignored
            );
        }
    }

    /// X11 toast dismiss / action must arm the one-shot release swallow so the
    /// paired release never reaches the client under the card (Wayland latches
    /// at the compositor; screenshot wheel uses the same capture latch).
    #[test]
    fn toast_click_swallows_the_paired_button_release() {
        const SOURCE: &str = include_str!("input_handler.rs");
        let compact: String = SOURCE.chars().filter(|c| !c.is_whitespace()).collect();
        let toast = compact
            .split_once("ToastClick::Dismissed=>")
            .expect("Dismissed toast arm")
            .1
            .split_once("letmutclick_type")
            .expect("end of toast match")
            .0;
        assert!(
            toast.matches("swallow_next_button_release()").count() >= 2,
            "Dismissed and Action must each arm swallow_next_button_release before return"
        );
    }

    #[test]
    fn the_switcher_binding_steps_the_open_panel_whatever_its_key() {
        use super::switcher_binding_step;
        use crate::backend::common_define::{Mods, keys};
        use crate::jwm::types::{WMArgEnum, WMFuncType, WMKey};

        let bindings = vec![
            WMKey::new(
                Mods::SUPER,
                keys::KEY_j,
                Some(Jwm::window_switcher as WMFuncType),
                WMArgEnum::Int(1),
            ),
            WMKey::new(
                Mods::SUPER | Mods::SHIFT,
                keys::KEY_j,
                Some(Jwm::window_switcher as WMFuncType),
                WMArgEnum::Int(-1),
            ),
            WMKey::new(
                Mods::SUPER,
                keys::KEY_grave,
                Some(Jwm::application_switcher as WMFuncType),
                WMArgEnum::Int(1),
            ),
            // The same chord bound to something else is not a step.
            WMKey::new(
                Mods::ALT,
                keys::KEY_j,
                Some(Jwm::view as WMFuncType),
                WMArgEnum::UInt(1),
            ),
        ];
        assert_eq!(
            switcher_binding_step(&bindings, keys::KEY_j, Mods::SUPER),
            Some(WMArgEnum::Int(1))
        );
        assert_eq!(
            switcher_binding_step(&bindings, keys::KEY_j, Mods::SUPER | Mods::SHIFT),
            Some(WMArgEnum::Int(-1))
        );
        // Lock modifiers are not part of the chord.
        assert_eq!(
            switcher_binding_step(&bindings, keys::KEY_j, Mods::SUPER | Mods::CAPS),
            Some(WMArgEnum::Int(1))
        );
        assert_eq!(
            switcher_binding_step(&bindings, keys::KEY_j, Mods::ALT),
            None
        );
        assert_eq!(
            switcher_binding_step(&bindings, keys::KEY_k, Mods::SUPER),
            None
        );
        assert_eq!(
            switcher_binding_step(&bindings, keys::KEY_grave, Mods::SUPER),
            Some(WMArgEnum::Int(1))
        );
        assert_eq!(switcher_binding_step(&[], keys::KEY_j, Mods::SUPER), None);
    }

    /// A switcher panel over `windows`, highlighting `selected`.
    fn open_switcher(jwm: &mut Jwm, windows: &[u64], selected: usize) {
        use crate::jwm::features::system_ui::{ListRow, RowData, SystemUiState};
        let rows = windows
            .iter()
            .map(|&window| ListRow {
                key: window.to_string(),
                text: format!("window {window:#x}"),
                data: RowData::WindowSwitcher {
                    window,
                    client_key: jwm
                        .wintoclient(WindowId::from_raw(window))
                        .unwrap_or_default(),
                },
            })
            .collect();
        jwm.features.system_ui = SystemUiState::window_switcher(rows, selected);
    }

    #[test]
    fn picker_digit_labels_yield_only_to_bindings_that_own_the_displayed_chord() {
        use crate::jwm::features::SystemUiState;
        use crate::jwm::types::{WMFuncType, WMKey};

        let (mut jwm, _, _) = repeat_dispatch_fixture();
        let bind =
            |mods, key, func: WMFuncType| WMKey::new(mods, key, Some(func), WMArgEnum::Int(1));
        jwm.key_bindings = vec![
            bind(Mods::CONTROL, keys::KEY_1, Jwm::app_launcher),
            bind(
                Mods::CONTROL | Mods::CAPS,
                keys::KEY_9,
                Jwm::take_screenshot,
            ),
            bind(Mods::CONTROL | Mods::SHIFT, keys::KEY_2, Jwm::app_launcher),
            bind(Mods::CONTROL, keys::KEY_3, Jwm::view),
            bind(Mods::CONTROL, keys::KEY_KP_4, Jwm::app_launcher),
            bind(Mods::CONTROL, keys::KEY_5, Jwm::window_switcher),
            bind(Mods::ALT, keys::KEY_6, Jwm::application_switcher),
            bind(Mods::ALT, keys::KEY_7, Jwm::take_screenshot_fullscreen),
            bind(Mods::ALT, keys::KEY_8, Jwm::window_switcher),
        ];
        assert_eq!(jwm.reserved_picker_digits(), 0);
        jwm.features.system_ui = SystemUiState::clipboard_picker(&jwm.features.clipboard);
        assert_eq!(jwm.reserved_picker_digits(), 0);
        jwm.features.system_ui = repeat_test_launcher();
        for ch in "settings: theme".chars() {
            jwm.features.system_ui.push_char(ch);
        }
        assert_eq!(jwm.reserved_picker_digits(), 1 | (1 << 8));
        open_switcher(&mut jwm, &[11, 12, 13], 0);
        jwm.features.window_switcher_mods = Mods::ALT;
        assert_eq!(jwm.reserved_picker_digits(), (1 << 5) | (1 << 7));
        jwm.features.window_switcher_mods = Mods::CONTROL;
        assert_eq!(jwm.reserved_picker_digits(), 1 << 4);
    }

    #[test]
    fn switcher_digits_preview_without_committing_and_respect_custom_bindings() {
        use crate::jwm::types::{WMFuncType, WMKey};

        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.key_bindings = vec![WMKey::new(
            Mods::ALT,
            keys::KEY_1,
            Some(Jwm::window_switcher as WMFuncType),
            WMArgEnum::Int(-1),
        )];
        let previous_focus = jwm.get_selected_client_key();
        open_switcher(&mut jwm, &[11, 12, 13], 0);
        for (key, expected) in [
            (keys::KEY_KP_2, 12),
            (keys::KEY_3, 13),
            (keys::KEY_0, 13),
            (keys::KEY_9, 13),
            (keys::KEY_1, 12), // The custom chord steps backwards.
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::ALT, false);
            assert_eq!(
                jwm.features.system_ui.selected_switcher_window(),
                Some(expected)
            );
            assert_eq!(jwm.get_selected_client_key(), previous_focus);
        }
    }

    #[test]
    fn switcher_backtick_follows_highlighted_app_across_pages_and_yields_to_bindings() {
        use crate::jwm::types::{WMFuncType, WMKey};

        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        let monitor = jwm.state.monitor_order[0];
        let clients = [
            "Mail", "Editor", "Editor", "Web", "Chat", "Mail", "editor", "EDITOR",
        ]
        .into_iter()
        .enumerate()
        .map(|(index, name)| {
            let window = WindowId::from_raw(100 + index as u64);
            let key = add_floating_configure_client(&mut jwm, window, monitor, 0, false);
            jwm.state.clients[key].class = name.into();
            key
        })
        .collect::<Vec<_>>();
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(clients[0]));
        let mut entries = jwm.window_switcher_snapshot();
        entries.sort_by_key(|entry| entry.window);
        jwm.features.window_switcher_mods = Mods::ALT;
        jwm.install_window_cards(&mut backend, &entries, false, 1);
        // One peer becomes unavailable after the snapshot, another is minimized.
        jwm.state.clients[clients[2]].state.tags = 0;
        jwm.state.clients[clients[6]].state.is_hidden = true;
        for (key, mods, expected) in [
            (keys::KEY_grave, Mods::ALT, 106),
            (keys::KEY_grave, Mods::ALT, 107),
            (keys::KEY_grave, Mods::ALT, 101),
            (keys::KEY_grave, Mods::ALT | Mods::SHIFT, 107),
            (keys::KEY_Tab, Mods::ALT, 100),
            (keys::KEY_grave, Mods::ALT, 105),
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, mods, false);
            assert_eq!(
                jwm.features.system_ui.selected_switcher_window(),
                Some(expected)
            );
            let page = jwm.switcher_cards().unwrap();
            assert!(page.cards.iter().any(|card| {
                card.window == Some(WindowId::from_raw(expected)) && card.cycle_group.is_some()
            }));
            assert_eq!(jwm.get_selected_client_key(), Some(clients[0]));
            assert!(jwm.state.clients[clients[6]].state.is_hidden);
        }

        jwm.key_bindings.push(WMKey::new(
            Mods::ALT,
            keys::KEY_grave,
            Some(Jwm::window_switcher as WMFuncType),
            WMArgEnum::Int(-1),
        ));
        assert!(
            jwm.switcher_cards()
                .unwrap()
                .cards
                .iter()
                .all(|c| c.cycle_group.is_none())
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_grave,
            Mods::ALT,
            false,
        );
        assert_eq!(jwm.features.system_ui.selected_switcher_window(), Some(104));
    }

    #[test]
    fn switcher_groups_preserve_the_representative_when_searching_and_expanding() {
        use crate::jwm::types::{WMFuncType, WMKey};
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        let monitor = jwm.state.monitor_order[0];
        let clients = ["Browser", "Editor", "EditorPlus", "EDITOR"]
            .into_iter()
            .enumerate()
            .map(|(i, class)| {
                let window = WindowId::from_raw(100 + i as u64);
                let key = add_floating_configure_client(&mut jwm, window, monitor, 0, false);
                jwm.state.clients[key].class = class.into();
                jwm.state.clients[key].name = format!("Plan P{i}");
                key
            })
            .collect::<Vec<_>>();
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(clients[0]));
        let mut entries = jwm.window_switcher_snapshot();
        entries.sort_by_key(|entry| entry.window);
        jwm.features.window_switcher_mods = Mods::ALT;
        jwm.install_window_cards(&mut backend, &entries, false, 3);
        let selected = |j: &Jwm| j.features.system_ui.selected_switcher_window();
        let count = |j: &Jwm| j.features.system_ui.switcher_card_rows().unwrap().1.len();
        let mut key = |j: &mut Jwm, k, repeat| {
            dispatch_shell_test_key(j, &mut backend, &input, k, Mods::ALT | Mods::CAPS, repeat);
        };
        key(&mut jwm, keys::KEY_F3, false);
        key(&mut jwm, keys::KEY_F3, true);
        let page = jwm.switcher_cards().unwrap();
        assert!(page.grouped && page.group_shortcut);
        assert_eq!(count(&jwm), 3);
        assert_eq!(selected(&jwm), Some(103));
        let representative = page
            .cards
            .iter()
            .find(|card| card.window == Some(WindowId::from_raw(103)))
            .unwrap();
        assert_eq!((representative.ordinal, representative.count), (2, 2));
        key(&mut jwm, keys::KEY_Delete, false);
        assert_eq!(count(&jwm), 3);
        key(&mut jwm, keys::KEY_Tab, false);
        assert_eq!(selected(&jwm), Some(102));
        key(&mut jwm, keys::KEY_Left, false);
        assert_eq!(selected(&jwm), Some(103));
        key(&mut jwm, keys::KEY_grave, false);
        assert_eq!(selected(&jwm), Some(101));
        key(&mut jwm, keys::KEY_F2, false);
        assert_eq!(count(&jwm), 2);
        assert!(!jwm.switcher_grouped());
        key(&mut jwm, keys::KEY_Tab, false);
        key(&mut jwm, keys::KEY_F2, false);
        assert!(jwm.switcher_grouped());
        assert_eq!(selected(&jwm), Some(103));
        key(&mut jwm, keys::KEY_p, false);
        key(&mut jwm, keys::KEY_1, false);
        assert_eq!(count(&jwm), 1);
        assert_eq!(selected(&jwm), Some(101));
        assert_eq!(jwm.switcher_cards().unwrap().cards[0].count, 1);
        key(&mut jwm, keys::KEY_z, false);
        assert_eq!(selected(&jwm), None);
        key(&mut jwm, keys::KEY_F3, false);
        assert_eq!(count(&jwm), 0);
        key(&mut jwm, keys::KEY_BackSpace, false);
        assert_eq!(selected(&jwm), Some(101));
        key(&mut jwm, keys::KEY_BackSpace, false);
        assert_eq!(count(&jwm), 4);
        jwm.key_bindings.push(WMKey::new(
            Mods::ALT,
            keys::KEY_F3,
            Some(Jwm::window_switcher as WMFuncType),
            WMArgEnum::Int(1),
        ));
        assert!(!jwm.switcher_cards().unwrap().group_shortcut);
        key(&mut jwm, keys::KEY_F3, false);
        assert_eq!(selected(&jwm), Some(102));
        assert_eq!(count(&jwm), 4);
        assert_eq!(jwm.get_selected_client_key(), Some(clients[0]));
    }

    #[test]
    fn switcher_groups_revalidate_identity_and_keep_unknown_apps_separate() {
        let (mut jwm, mut backend, _) = repeat_dispatch_fixture();
        let monitor = jwm.state.monitor_order[0];
        for (i, class) in ["unknown", "", "Editor", "Editor"].into_iter().enumerate() {
            let window = WindowId::from_raw(100 + i as u64);
            let key = add_floating_configure_client(&mut jwm, window, monitor, 0, false);
            jwm.state.clients[key].class = class.into();
            jwm.state.clients[key].instance.clear();
        }
        let mut entries = jwm.window_switcher_snapshot();
        entries.sort_by_key(|entry| entry.window);
        jwm.install_window_cards(&mut backend, &entries, false, 2);
        assert!(jwm.toggle_switcher_groups());
        assert_eq!(
            jwm.features.system_ui.switcher_card_rows().unwrap().1.len(),
            3
        );
        let key = entries[2].client_key;
        jwm.state.clients[key].class = "Changed".into();
        assert!(jwm.switcher_action_target(102, key).is_none());
        assert!(!jwm.cycle_switcher_application(false));
        jwm.install_window_cards(&mut backend, &entries[2..], true, 0);
        assert!(!jwm.toggle_switcher_groups());
        assert!(jwm.features.switcher_groups.is_none());
    }

    #[test]
    fn switcher_app_filter_keeps_opening_order_digits_and_search_terms() {
        use crate::jwm::types::{WMFuncType, WMKey};
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        let monitor = jwm.state.monitor_order[0];
        let clients = ["Browser", "Editor", "EditorPlus", "EDITOR"]
            .into_iter()
            .enumerate()
            .map(|(i, class)| {
                let window = WindowId::from_raw(100 + i as u64);
                let key = add_floating_configure_client(&mut jwm, window, monitor, 0, false);
                jwm.state.clients[key].class = class.into();
                jwm.state.clients[key].name = format!("Plan {i}");
                key
            })
            .collect::<Vec<_>>();
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(clients[0]));
        let mut entries = jwm.window_switcher_snapshot();
        entries.sort_by_key(|entry| entry.window);
        jwm.features.window_switcher_mods = Mods::ALT;
        jwm.install_window_cards(&mut backend, &entries, false, 1);
        let selected = |j: &Jwm| j.features.system_ui.selected_switcher_window();
        let count = |j: &Jwm| j.features.system_ui.switcher_card_rows().unwrap().1.len();
        let mut key = |j: &mut Jwm, k, repeat| {
            dispatch_shell_test_key(j, &mut backend, &input, k, Mods::ALT | Mods::CAPS, repeat);
        };
        key(&mut jwm, keys::KEY_F2, false);
        key(&mut jwm, keys::KEY_F2, true);
        assert_eq!(count(&jwm), 2);
        assert_eq!(selected(&jwm), Some(101));
        let page = jwm.switcher_cards().unwrap();
        assert_eq!(page.isolated_app.as_deref(), Some("Editor"));
        assert_eq!(page.search_total, None);
        assert_eq!(jwm.reserved_picker_digits(), 0);
        key(&mut jwm, keys::KEY_2, false);
        assert_eq!(selected(&jwm), Some(103));
        key(&mut jwm, keys::KEY_F2, false);
        assert_eq!(selected(&jwm), Some(103));
        assert_eq!(count(&jwm), 4);
        key(&mut jwm, keys::KEY_p, false);
        key(&mut jwm, keys::KEY_F2, false);
        key(&mut jwm, keys::KEY_l, false);
        assert_eq!(count(&jwm), 2);
        assert_eq!(
            jwm.features.system_ui.overlay_parts().query.as_deref(),
            Some("pl")
        );
        key(&mut jwm, keys::KEY_z, false);
        assert_eq!(selected(&jwm), None);
        key(&mut jwm, keys::KEY_F2, false);
        assert_eq!(count(&jwm), 0);
        key(&mut jwm, keys::KEY_BackSpace, false);
        assert_eq!(count(&jwm), 4);
        assert_eq!(selected(&jwm), Some(100));
        jwm.key_bindings.push(WMKey::new(
            Mods::ALT,
            keys::KEY_F2,
            Some(Jwm::window_switcher as WMFuncType),
            WMArgEnum::Int(1),
        ));
        assert!(!jwm.switcher_cards().unwrap().app_shortcut);
        key(&mut jwm, keys::KEY_F2, false);
        assert_eq!(count(&jwm), 4);
        assert_eq!(selected(&jwm), Some(101));
        assert_eq!(jwm.get_selected_client_key(), Some(clients[0]));
    }

    #[test]
    fn switcher_app_filter_rechecks_identity_and_never_broadens_app_windows() {
        let (mut jwm, mut backend, _) = repeat_dispatch_fixture();
        let monitor = jwm.state.monitor_order[0];
        for window in 100..103 {
            let key = add_floating_configure_client(
                &mut jwm,
                WindowId::from_raw(window),
                monitor,
                0,
                false,
            );
            jwm.state.clients[key].class = if window == 102 { "Browser" } else { "Editor" }.into();
        }
        let mut entries = jwm.window_switcher_snapshot();
        entries.sort_by_key(|entry| entry.window);
        jwm.install_window_cards(&mut backend, &entries, false, 0);
        assert!(jwm.toggle_switcher_app());
        let key = entries[0].client_key;
        jwm.state.clients[key].class = "Browser".into();
        assert!(jwm.switcher_action_target(100, key).is_none());
        assert!(jwm.switcher_cards().unwrap().cards[0].window.is_none());
        assert_eq!(
            jwm.features.system_ui.remove_selected_switcher_row(),
            Some((100, false))
        );
        assert!(jwm.toggle_switcher_app());
        assert_eq!(
            jwm.features.system_ui.switcher_card_rows().unwrap().1.len(),
            2
        );
        assert!(jwm.toggle_switcher_app());
        assert_eq!(
            jwm.features.system_ui.remove_selected_switcher_row(),
            Some((101, true))
        );
        jwm.install_window_cards(&mut backend, &entries[1..2], true, 0);
        assert!(!jwm.toggle_switcher_app());
        assert!(!jwm.switcher_cards().unwrap().app_filter);
        assert!(jwm.features.switcher_app.is_none());
    }

    fn switcher_search_history_fixture(
        held: Mods,
    ) -> (
        Jwm,
        ConfigureReplyBackend,
        RepeatDispatchKeys,
        Vec<crate::core::models::ClientKey>,
    ) {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        let monitor = jwm.state.monitor_order[0];
        let clients = [
            ("Browser", "Browser tab"),
            ("Editor", "Report one"),
            ("Editor", "Report two"),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (class, title))| {
            let key = add_floating_configure_client(
                &mut jwm,
                WindowId::from_raw(100 + index as u64),
                monitor,
                0,
                false,
            );
            jwm.state.clients[key].class = class.into();
            jwm.state.clients[key].name = title.into();
            key
        })
        .collect::<Vec<_>>();
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(clients[0]));
        let mut entries = jwm.window_switcher_snapshot();
        entries.sort_by_key(|entry| entry.window);
        jwm.features.window_switcher_mods = held;
        jwm.install_window_cards(&mut backend, &entries, false, 1);
        (jwm, backend, input, clients)
    }

    #[test]
    fn switcher_search_history_undo_redo_uses_extra_modifiers_and_one_physical_press() {
        let (mut jwm, mut backend, input, clients) = switcher_search_history_fixture(Mods::ALT);
        let held = Mods::ALT | Mods::CAPS | Mods::NUMLOCK;
        let mut press = |jwm: &mut Jwm, key, extra, repeat| {
            dispatch_shell_test_key(jwm, &mut backend, &input, key, held | extra, repeat);
        };
        for ch in "report two".chars() {
            press(&mut jwm, ch as u32, Mods::empty(), false);
        }
        assert_eq!(jwm.features.system_ui.selected_switcher_window(), Some(102));
        assert_eq!(jwm.get_selected_client_key(), Some(clients[0]));
        for (key, extra, repeat, expected) in [
            (keys::KEY_z, Mods::CONTROL, false, "report "),
            (keys::KEY_z, Mods::CONTROL, true, "report "),
            (keys::KEY_z, Mods::CONTROL, false, ""),
            (keys::KEY_y, Mods::CONTROL, false, "report "),
            (keys::KEY_y, Mods::CONTROL, true, "report "),
            (
                keys::KEY_z,
                Mods::CONTROL | Mods::SHIFT,
                false,
                "report two",
            ),
            (keys::KEY_u, Mods::CONTROL, false, ""),
            (keys::KEY_z, Mods::CONTROL, false, "report two"),
        ] {
            press(&mut jwm, key, extra, repeat);
            assert_eq!(
                jwm.features.system_ui.overlay_parts().query.as_deref(),
                Some(expected)
            );
            assert_eq!(jwm.get_selected_client_key(), Some(clients[0]));
        }
        assert!(
            backend
                .system_ui_hint
                .as_ref()
                .unwrap()
                .contains("Ctrl+Z undo")
        );
        assert!(backend.window_ops.closed.lock().unwrap().is_empty());
        input.select(keys::KEY_Control_L);
        jwm.on_key_release(&mut backend, 1, Some(Mods::ALT.bits()), 0);
        assert!(jwm.features.system_ui.is_window_switcher());
        input.select(keys::KEY_Alt_L);
        jwm.on_key_release(&mut backend, 1, Some(0), 0);
        assert!(!jwm.features.system_ui.is_window_switcher());
        assert_eq!(jwm.get_selected_client_key(), Some(clients[2]));
    }

    #[test]
    fn switcher_search_history_preserves_scopes_and_respects_custom_bindings() {
        use crate::jwm::types::WMKey;

        let (mut jwm, mut backend, input, clients) = switcher_search_history_fixture(Mods::ALT);
        for ch in "report".chars() {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, ch as u32, Mods::ALT, false);
        }
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_F3,
            Mods::ALT,
            false,
        );
        assert!(jwm.switcher_grouped());
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_u,
            Mods::ALT | Mods::CONTROL,
            false,
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_z,
            Mods::ALT | Mods::CONTROL,
            false,
        );
        assert!(jwm.switcher_grouped());
        assert_eq!(
            jwm.features.system_ui.overlay_parts().query.as_deref(),
            Some("report")
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_F2,
            Mods::ALT,
            false,
        );
        assert!(jwm.features.switcher_app.is_some());
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_u,
            Mods::ALT | Mods::CONTROL,
            false,
        );
        jwm.key_bindings.push(WMKey::new(
            Mods::ALT | Mods::CONTROL,
            keys::KEY_z,
            Some(Jwm::window_switcher),
            WMArgEnum::Int(1),
        ));
        jwm.sync_system_ui(&mut backend);
        assert!(
            !backend
                .system_ui_hint
                .as_ref()
                .unwrap()
                .contains("Ctrl+Z undo")
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_z,
            Mods::ALT | Mods::CONTROL,
            false,
        );
        assert_eq!(
            jwm.features.system_ui.overlay_parts().query.as_deref(),
            Some("")
        );
        jwm.key_bindings.pop();
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_z,
            Mods::ALT | Mods::CONTROL,
            false,
        );
        assert!(jwm.features.switcher_app.is_some());
        assert_eq!(
            jwm.features.system_ui.overlay_parts().query.as_deref(),
            Some("report")
        );
        jwm.key_bindings.push(WMKey::new(
            Mods::ALT | Mods::CONTROL,
            keys::KEY_y,
            Some(Jwm::window_switcher),
            WMArgEnum::Int(1),
        ));
        jwm.sync_system_ui(&mut backend);
        assert!(
            backend
                .system_ui_hint
                .as_ref()
                .unwrap()
                .contains("Ctrl+Shift+Z redo")
        );
        assert!(
            !backend
                .system_ui_hint
                .as_ref()
                .unwrap()
                .contains("Ctrl+Y redo")
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_z,
            Mods::ALT | Mods::CONTROL | Mods::SHIFT,
            false,
        );
        assert_eq!(
            jwm.features.system_ui.overlay_parts().query.as_deref(),
            Some("")
        );
        assert_eq!(jwm.get_selected_client_key(), Some(clients[0]));

        let (mut jwm, mut backend, input, _) = switcher_search_history_fixture(Mods::CONTROL);
        for ch in "zy".chars() {
            dispatch_shell_test_key(
                &mut jwm,
                &mut backend,
                &input,
                ch as u32,
                Mods::CONTROL,
                false,
            );
        }
        assert_eq!(
            jwm.features.system_ui.overlay_parts().query.as_deref(),
            Some("zy")
        );
        assert!(jwm.switcher_search_history_hint().is_none());
    }

    #[test]
    fn switcher_search_history_rechecks_reused_ids_and_new_clients_before_commit() {
        let (mut jwm, mut backend, input, clients) = switcher_search_history_fixture(Mods::ALT);
        for ch in "class:editor".chars() {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, ch as u32, Mods::ALT, false);
        }
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_z,
            Mods::ALT | Mods::CONTROL,
            false,
        );
        let monitor = jwm.state.sel_mon.unwrap();
        jwm.state.clients.remove(clients[1]);
        let replacement =
            add_floating_configure_client(&mut jwm, WindowId::from_raw(101), monitor, 0, false);
        jwm.state.clients[replacement].class = "Editor".into();
        let newcomer =
            add_floating_configure_client(&mut jwm, WindowId::from_raw(103), monitor, 0, false);
        jwm.state.clients[newcomer].class = "Editor".into();
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_y,
            Mods::ALT | Mods::CONTROL,
            false,
        );
        assert_eq!(jwm.features.system_ui.selected_switcher_window(), Some(102));
        assert_eq!(
            jwm.features.system_ui.switcher_card_rows().unwrap().1.len(),
            1
        );
        jwm.state.clients[clients[2]].state.tags = 0;
        input.select(keys::KEY_Alt_L);
        jwm.on_key_release(&mut backend, 1, Some(0), 0);
        assert!(!jwm.features.system_ui.is_window_switcher());
        assert_eq!(jwm.get_selected_client_key(), Some(clients[0]));
        assert!(backend.window_ops.closed.lock().unwrap().is_empty());
    }

    #[test]
    fn switcher_search_history_restores_whole_graphemes_and_discards_redo_after_typing() {
        let (mut jwm, mut backend, input, _) = switcher_search_history_fixture(Mods::ALT);
        for ch in "report 👩🏽‍💻".chars() {
            let key = if ch.is_ascii() {
                ch as u32
            } else {
                0x0100_0000 | ch as u32
            };
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::ALT, false);
        }
        for (key, extra, expected) in [
            (keys::KEY_BackSpace, Mods::empty(), "report "),
            (keys::KEY_z, Mods::CONTROL, "report 👩🏽‍💻"),
            (keys::KEY_y, Mods::CONTROL, "report "),
            (keys::KEY_z, Mods::CONTROL, "report 👩🏽‍💻"),
        ] {
            dispatch_shell_test_key(
                &mut jwm,
                &mut backend,
                &input,
                key,
                Mods::ALT | extra,
                false,
            );
            assert_eq!(
                jwm.features.system_ui.overlay_parts().query.as_deref(),
                Some(expected)
            );
        }
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_z,
            Mods::ALT | Mods::CONTROL,
            false,
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_x,
            Mods::ALT,
            false,
        );
        assert_eq!(
            jwm.features.system_ui.overlay_parts().query.as_deref(),
            Some("report x")
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_y,
            Mods::ALT | Mods::CONTROL,
            false,
        );
        assert_eq!(
            jwm.features.system_ui.overlay_parts().query.as_deref(),
            Some("report x")
        );
    }

    #[test]
    fn switcher_search_preserves_highlight_and_filters_live_mru_across_pages() {
        use crate::jwm::types::{WMFuncType, WMKey};
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        let monitor = jwm.state.monitor_order[0];
        let clients = (0..8)
            .map(|i| {
                let window = WindowId::from_raw(100 + i);
                let key = add_floating_configure_client(&mut jwm, window, monitor, 0, false);
                jwm.state.clients[key].class = if i == 0 { "Browser" } else { "Editor" }.into();
                jwm.state.clients[key].instance = if i == 7 { "office" } else { "home" }.into();
                jwm.state.clients[key].name = format!("Notes {i}");
                key
            })
            .collect::<Vec<_>>();
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(clients[0]));
        let mut entries = jwm.window_switcher_snapshot();
        entries.sort_by_key(|entry| entry.window);
        jwm.features.window_switcher_mods = Mods::ALT;
        jwm.install_window_cards(&mut backend, &entries, false, 1);
        jwm.key_bindings.push(WMKey::new(
            Mods::ALT,
            keys::KEY_j,
            Some(Jwm::window_switcher as WMFuncType),
            WMArgEnum::Int(-1),
        ));
        for (key, expected) in [
            (keys::KEY_End, 107),
            (keys::KEY_e, 107),
            (keys::KEY_d, 107),
            (keys::KEY_grave, 101),
            (keys::KEY_j, 107),
            (keys::KEY_space, 107),
            (keys::KEY_o, 107),
            (keys::KEY_f, 107),
            (keys::KEY_space, 107),
            (keys::KEY_7, 107),
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::ALT, false);
            assert_eq!(
                jwm.features.system_ui.selected_switcher_window(),
                Some(expected)
            );
            assert_eq!(jwm.get_selected_client_key(), Some(clients[0]));
        }
        let parts = jwm.features.system_ui.overlay_parts();
        assert_eq!(parts.query.as_deref(), Some("ed of 7"));
        assert_eq!(parts.scroll.unwrap().total, 1);
        assert_eq!(jwm.switcher_cards().unwrap().search_total, Some(8));
        assert!(jwm.switcher_cards().unwrap().clear_shortcut);
        jwm.key_bindings.push(WMKey::new(
            Mods::ALT | Mods::CONTROL,
            keys::KEY_u,
            Some(Jwm::window_switcher as WMFuncType),
            WMArgEnum::Int(1),
        ));
        assert!(!jwm.switcher_cards().unwrap().clear_shortcut);
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_u,
            Mods::ALT | Mods::CONTROL,
            false,
        );
        let parts = jwm.features.system_ui.overlay_parts();
        assert_eq!(parts.query.as_deref(), Some("ed of 7"));
        jwm.key_bindings.pop();
        assert_eq!(jwm.reserved_picker_digits(), 0x1ff);

        // Middle-click retires a match immediately. A stale tag and a new
        // client must also stay out when Ctrl+U brings back the rest.
        jwm.close_window_switcher_row(&mut backend).unwrap();
        assert!(jwm.features.system_ui.is_window_switcher());
        assert_eq!(jwm.features.system_ui.selected_switcher_window(), None);
        jwm.state.clients[clients[1]].state.tags = 0;
        add_floating_configure_client(&mut jwm, WindowId::from_raw(108), monitor, 0, false);
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_u,
            Mods::ALT | Mods::CONTROL,
            false,
        );
        assert_eq!(
            jwm.features.system_ui.overlay_parts().scroll.unwrap().total,
            6
        );
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_End,
            Mods::ALT,
            false,
        );
        assert_eq!(jwm.features.system_ui.selected_switcher_window(), Some(106));
    }

    #[test]
    fn switcher_location_and_state_search_rechecks_before_alt_release() {
        for query in [
            "tag:1 screen:current is:minimized",
            "is:urgent",
            "-is:bogus",
            "-tag:０",
        ] {
            let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
            let monitor = jwm.state.monitor_order[0];
            jwm.state.sel_mon = Some(monitor);
            let [focus, target] = [101, 102].map(|id| {
                add_floating_configure_client(&mut jwm, WindowId::from_raw(id), monitor, 0, false)
            });
            jwm.state.clients[target].state.is_hidden = true;
            jwm.state.clients[target].state.demands_attention = true;
            jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(focus));
            let entries = jwm.window_switcher_snapshot();
            jwm.features.window_switcher_mods = Mods::ALT;
            jwm.install_window_cards(&mut backend, &entries, false, 1);
            for ch in query.chars() {
                let key = if ch.is_ascii() {
                    ch as u32
                } else {
                    0x0100_0000 | ch as u32
                };
                dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::ALT, false);
            }
            assert_eq!(
                jwm.features.system_ui.selected_switcher_window(),
                (!query.starts_with('-')).then_some(102),
                "{query}"
            );
            jwm.state.clients[target].state.is_hidden = false;
            jwm.state.clients[target].state.demands_attention = false;
            jwm.commit_window_switcher(&mut backend).unwrap();
            assert_eq!(jwm.get_selected_client_key(), Some(focus));
            assert!(!jwm.features.system_ui.is_active());
        }
    }

    #[test]
    fn launcher_rechecks_window_flags_before_focus_without_redirecting_enter() {
        let (mut jwm, mut backend, _) = repeat_dispatch_fixture();
        let mon = jwm.state.monitor_order[0];
        let [focus, first, second] = [701, 702, 703].map(|id| {
            add_floating_configure_client(&mut jwm, WindowId::from_raw(id), mon, 0, false)
        });
        jwm.state.monitors[mon].set_selected_client_for_current_tag(Some(focus));
        for key in [first, second] {
            jwm.state.clients[key].state.is_urgent = true;
        }
        jwm.features.system_ui = crate::jwm::features::SystemUiState::open_launcher(
            Default::default(),
            jwm.launcher_window_snapshot(),
            false,
        );
        for ch in "/is:urgent".chars() {
            jwm.features.system_ui.push_char(ch);
        }
        let target = jwm
            .features
            .system_ui
            .selected_window_entry()
            .unwrap()
            .client_key
            .unwrap();
        jwm.state.clients[target].state.is_urgent = false;
        assert!(jwm.activate_launcher_selection(&mut backend).unwrap());
        assert_eq!(jwm.get_selected_client_key(), Some(focus));
        assert!(jwm.features.system_ui.is_launcher());
        assert_eq!(jwm.features.system_ui.selected_window(), None);
        assert_eq!(jwm.features.system_ui.overlay_parts().items.len(), 1);
    }

    #[test]
    fn switcher_search_rechecks_renamed_windows_before_close_or_commit() {
        for close in [false, true] {
            let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
            let monitor = jwm.state.monitor_order[0];
            let focus =
                add_floating_configure_client(&mut jwm, WindowId::from_raw(101), monitor, 0, false);
            let target =
                add_floating_configure_client(&mut jwm, WindowId::from_raw(102), monitor, 0, false);
            jwm.state.clients[focus].name = "Draft".into();
            jwm.state.clients[target].name = "Sales report".into();
            jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(focus));
            let entries = jwm.window_switcher_snapshot();
            jwm.features.window_switcher_mods = Mods::ALT;
            jwm.install_window_cards(&mut backend, &entries, false, 1);
            let query = if close {
                r#""sales report" -draft"#
            } else {
                r#"-title:draft "sales report""#
            };
            for ch in query.chars() {
                dispatch_shell_test_key(
                    &mut jwm,
                    &mut backend,
                    &input,
                    ch as u32,
                    Mods::ALT,
                    false,
                );
            }
            assert_eq!(jwm.features.system_ui.selected_switcher_window(), Some(102));
            assert_eq!(
                jwm.features.system_ui.overlay_parts().query.as_deref(),
                Some(query)
            );
            jwm.state.clients[target].name.push_str(" (Draft)");
            if close {
                jwm.close_window_switcher_row(&mut backend).unwrap();
                assert!(backend.window_ops.closed.lock().unwrap().is_empty());
            } else {
                jwm.commit_window_switcher(&mut backend).unwrap();
                assert!(!jwm.features.system_ui.is_active());
            }
            assert_eq!(jwm.get_selected_client_key(), Some(focus));
        }
    }

    #[test]
    fn switcher_search_edits_never_close_and_an_empty_release_cancels() {
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        let monitor = jwm.state.monitor_order[0];
        let focus =
            add_floating_configure_client(&mut jwm, WindowId::from_raw(101), monitor, 0, false);
        add_floating_configure_client(&mut jwm, WindowId::from_raw(102), monitor, 0, false);
        jwm.state.monitors[monitor].set_selected_client_for_current_tag(Some(focus));
        let entries = jwm.window_switcher_snapshot();
        jwm.features.window_switcher_mods = Mods::SUPER;
        jwm.install_window_cards(&mut backend, &entries, true, 1);

        for key in [
            keys::KEY_slash,
            keys::KEY_2,
            0x0100_0301,
            keys::KEY_BackSpace,
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::SUPER, false);
        }
        assert_eq!(
            jwm.features.system_ui.overlay_parts().query.as_deref(),
            Some("")
        );
        for (key, repeat) in [
            (keys::KEY_BackSpace, true),
            (keys::KEY_Delete, false),
            (keys::KEY_Delete, true),
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::SUPER, repeat);
        }
        assert!(backend.window_ops.closed.lock().unwrap().is_empty());
        assert_eq!(
            jwm.features.system_ui.overlay_parts().query.as_deref(),
            Some("")
        );
        assert!(jwm.switcher_cards().unwrap().application_only);
        for key in [keys::KEY_z, keys::KEY_z, keys::KEY_Tab, keys::KEY_Return] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::SUPER, false);
        }
        let parts = jwm.features.system_ui.overlay_parts();
        assert_eq!(parts.query.as_deref(), Some("zz"));
        assert_eq!(parts.selected, None);
        assert_eq!(parts.items[0].trim(), "No matching windows");
        assert!(jwm.features.system_ui.switcher_decision().is_none());
        jwm.commit_window_switcher(&mut backend).unwrap();
        assert!(!jwm.features.system_ui.is_window_switcher());
        assert_eq!(jwm.get_selected_client_key(), Some(focus));
    }

    #[test]
    fn switcher_does_not_act_on_a_replacement_for_a_closed_window() {
        for close in [false, true] {
            let (mut jwm, mut backend, _) = repeat_dispatch_fixture();
            let monitor = jwm.state.monitor_order[0];
            let target = WindowId::from_raw(0x7f18);
            let survivor = WindowId::from_raw(0x7f19);
            let original = add_floating_configure_client(&mut jwm, target, monitor, 0, false);
            add_floating_configure_client(&mut jwm, survivor, monitor, 0, false);
            open_switcher(&mut jwm, &[target.raw(), survivor.raw()], 0);
            assert_eq!(
                jwm.features.system_ui.selected_switcher_target(),
                Some((target.raw(), original))
            );

            jwm.unmanage(&mut backend, Some(original), true).unwrap();
            let replacement = add_floating_configure_client(&mut jwm, target, monitor, 0, false);
            assert_ne!(replacement, original);
            assert_eq!(jwm.wintoclient(target), Some(replacement));
            let previous_focus = jwm.get_selected_client_key();
            assert_ne!(previous_focus, Some(replacement));

            if close {
                jwm.close_window_switcher_row(&mut backend).unwrap();
                assert_eq!(
                    jwm.features.system_ui.selected_switcher_window(),
                    Some(survivor.raw())
                );
                assert!(backend.window_ops.closed.lock().unwrap().is_empty());
            } else {
                jwm.commit_window_switcher(&mut backend).unwrap();
                assert!(!jwm.features.system_ui.is_window_switcher());
                assert_eq!(jwm.get_selected_client_key(), previous_focus);

                // A fresh snapshot may still focus the new live window.
                open_switcher(&mut jwm, &[target.raw()], 0);
                jwm.commit_window_switcher(&mut backend).unwrap();
                assert_eq!(jwm.get_selected_client_key(), Some(replacement));
            }
        }
    }

    #[test]
    fn switcher_close_keys_ignore_repeat_but_navigation_keeps_repeating() {
        for close_key in [keys::KEY_Delete, keys::KEY_BackSpace] {
            let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
            let monitor = jwm.state.monitor_order[0];
            let windows = [0x7f20, 0x7f21, 0x7f22];
            for window in windows {
                add_floating_configure_client(
                    &mut jwm,
                    WindowId::from_raw(window),
                    monitor,
                    0,
                    false,
                );
            }
            open_switcher(&mut jwm, &windows, 0);
            for repeat in [false, true, true] {
                dispatch_shell_test_key(
                    &mut jwm,
                    &mut backend,
                    &input,
                    close_key,
                    Mods::ALT,
                    repeat,
                );
            }
            assert_eq!(
                backend.window_ops.closed.lock().unwrap().as_slice(),
                &[WindowId::from_raw(windows[0])]
            );
            assert_eq!(
                jwm.features.system_ui.selected_switcher_window(),
                Some(windows[1])
            );
            // Suppressing destructive repeat must not suppress browsing.
            dispatch_shell_test_key(
                &mut jwm,
                &mut backend,
                &input,
                keys::KEY_Tab,
                Mods::ALT,
                true,
            );
            assert_eq!(
                jwm.features.system_ui.selected_switcher_window(),
                Some(windows[2])
            );
            // A fresh physical close press still targets the current highlight.
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, close_key, Mods::ALT, false);
            assert_eq!(
                backend.window_ops.closed.lock().unwrap().as_slice(),
                &[
                    WindowId::from_raw(windows[0]),
                    WindowId::from_raw(windows[2]),
                ]
            );
            assert_eq!(
                jwm.features.system_ui.selected_switcher_window(),
                Some(windows[1])
            );
            // A repeat first delivered after reopening is not a new close.
            open_switcher(&mut jwm, &[windows[1]], 0);
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, close_key, Mods::ALT, true);
            assert!(jwm.features.system_ui.is_window_switcher());
            assert_eq!(backend.window_ops.closed.lock().unwrap().len(), 2);
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, close_key, Mods::ALT, false);
            assert!(!jwm.features.system_ui.is_window_switcher());
            assert_eq!(backend.window_ops.closed.lock().unwrap().len(), 3);
        }
    }

    #[test]
    fn delete_with_the_switcher_up_closes_the_highlighted_window_mid_gesture() {
        use crate::backend::common_define::{Mods, keys};

        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let closing = WindowId::from_raw(0x7f10);
        let survivor = WindowId::from_raw(0x7f11);
        add_floating_configure_client(&mut jwm, closing, monitor, 0, false);
        add_floating_configure_client(&mut jwm, survivor, monitor, 0, false);
        open_switcher(&mut jwm, &[closing.raw(), survivor.raw()], 0);

        jwm.handle_window_switcher_key(&mut backend, keys::KEY_Delete, Mods::empty())
            .unwrap();

        // The close is the one killclient sends: window_ops().close_window on
        // the row's live window.
        assert_eq!(
            backend
                .window_ops
                .closed
                .lock()
                .expect("closed windows lock")
                .as_slice(),
            &[closing]
        );
        // The highlight keeps its index over the shortened list — the
        // next-oldest window slides under it — and the gesture, grabs and
        // all, is still up.
        assert!(jwm.features.system_ui.is_window_switcher());
        assert_eq!(
            jwm.features.system_ui.selected_switcher_window(),
            Some(survivor.raw())
        );
    }

    #[test]
    fn backspace_drops_a_dead_row_without_a_close_request() {
        use crate::backend::common_define::{Mods, keys};

        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let survivor = WindowId::from_raw(0x7f12);
        add_floating_configure_client(&mut jwm, survivor, monitor, 0, false);
        // The tail row names no live client: the snapshot can outlive a
        // window, and the gesture must survive that.
        open_switcher(&mut jwm, &[survivor.raw(), 0x7f13], 1);

        jwm.handle_window_switcher_key(&mut backend, keys::KEY_BackSpace, Mods::empty())
            .unwrap();

        assert!(
            backend
                .window_ops
                .closed
                .lock()
                .expect("closed windows lock")
                .is_empty(),
            "no live client, no close request"
        );
        // The tail's highlight clamped onto the new tail, and the gesture
        // goes on.
        assert!(jwm.features.system_ui.is_window_switcher());
        assert_eq!(
            jwm.features.system_ui.selected_switcher_window(),
            Some(survivor.raw())
        );
    }

    #[test]
    fn year_overview_only_commits_on_open_and_keeps_the_preferred_day() {
        use crate::backend::api::CalendarAction;
        use crate::jwm::features::SystemUiState;
        use chrono::Datelike;
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.s_w = 1280;
        jwm.s_h = 800;
        let date = |month, day| chrono::NaiveDate::from_ymd_opt(2024, month, day).unwrap();
        let start = date(1, 31);
        jwm.features.system_ui = SystemUiState::calendar(start.and_hms_opt(12, 0, 0).unwrap());
        let mut key = |jwm: &mut Jwm, key, repeat| {
            dispatch_shell_test_key(jwm, &mut backend, &input, key, Mods::NUMLOCK, repeat)
        };
        key(&mut jwm, keys::KEY_space, false);
        key(&mut jwm, keys::KEY_y, false);
        key(&mut jwm, keys::KEY_y, true);
        key(&mut jwm, keys::KEY_Right, false);
        let draft = jwm.features.system_ui.calendar_overview().unwrap();
        assert_eq!(draft.cursor.month, 2);
        assert_eq!(jwm.features.system_ui.selected_date(), Some(start));
        key(&mut jwm, keys::KEY_Down, false);
        assert_eq!(
            jwm.features
                .system_ui
                .calendar_overview()
                .unwrap()
                .cursor
                .month,
            2 + draft.columns as u32
        );
        key(&mut jwm, keys::KEY_Escape, false);
        assert!(jwm.features.system_ui.calendar_overview().is_none());
        assert_eq!(jwm.features.system_ui.selected_date(), Some(start));
        key(&mut jwm, keys::KEY_y, false);
        key(&mut jwm, keys::KEY_Right, false);
        key(&mut jwm, keys::KEY_Return, false);
        assert_eq!(jwm.features.system_ui.selected_date(), Some(date(2, 29)));
        assert!(matches!(
            jwm.features.system_ui,
            SystemUiState::Calendar { copied: None, .. }
        ));
        key(&mut jwm, keys::KEY_Right, false);
        assert_eq!(jwm.features.system_ui.selected_date(), Some(date(3, 31)));
        jwm.activate_calendar(&mut backend, CalendarAction::ShowYear(date(3, 31)));
        jwm.activate_calendar(
            &mut backend,
            CalendarAction::PickDay(start.with_year(2023).unwrap()),
        );
        assert!(jwm.features.system_ui.calendar_overview().is_some());
        jwm.activate_calendar(&mut backend, CalendarAction::PickDay(date(6, 4)));
        assert_eq!(jwm.features.system_ui.selected_date(), Some(date(6, 4)));
        jwm.activate_calendar(&mut backend, CalendarAction::ShowYear(date(6, 4)));
        jwm.activate_calendar(&mut backend, CalendarAction::Today);
        assert_eq!(jwm.features.system_ui.selected_date(), Some(date(6, 4)));
        assert!(jwm.features.system_ui.close_calendar_overview(true));
        assert_eq!(jwm.features.system_ui.selected_date(), Some(start));
        assert_eq!(jwm.features.system_ui.calendar_anchor(), Some(start));
        assert!(jwm.features.system_ui.calendar_overview().is_none());
    }

    #[test]
    fn calendar_week_shortcuts_keep_both_ends_together_through_new_year() {
        use crate::jwm::features::SystemUiState;
        use crate::jwm::types::WMKey;
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        let date = |year, month, day| chrono::NaiveDate::from_ymd_opt(year, month, day).unwrap();
        let first = date(2026, 12, 31);
        jwm.features.system_ui = SystemUiState::calendar(first.and_hms_opt(12, 0, 0).unwrap());
        let mut key = |jwm: &mut Jwm, sym, mods, repeat| {
            dispatch_shell_test_key(jwm, &mut backend, &input, sym, mods, repeat);
        };
        key(&mut jwm, keys::KEY_w, Mods::empty(), true);
        key(&mut jwm, keys::KEY_w, Mods::SHIFT, false);
        assert_eq!(jwm.features.system_ui.calendar_anchor(), None);
        key(&mut jwm, keys::KEY_w, Mods::CAPS, false);
        let monday = date(2026, 12, 28);
        let sunday = date(2027, 1, 3);
        assert_eq!(jwm.features.system_ui.selected_date(), Some(monday));
        assert_eq!(jwm.features.system_ui.calendar_anchor(), Some(sunday));
        key(&mut jwm, keys::KEY_Down, Mods::CONTROL, false);
        assert_eq!(
            jwm.features.system_ui.calendar_anchor(),
            Some(date(2027, 1, 4))
        );
        assert_eq!(
            jwm.features.system_ui.selected_date(),
            Some(date(2027, 1, 10))
        );
        key(&mut jwm, keys::KEY_Up, Mods::CONTROL, false);
        assert_eq!(jwm.features.system_ui.calendar_anchor(), Some(monday));
        assert_eq!(jwm.features.system_ui.selected_date(), Some(sunday));
        assert!(matches!(
            jwm.features.system_ui,
            SystemUiState::Calendar { copied: None, .. }
        ));
        key(&mut jwm, keys::KEY_space, Mods::empty(), false);
        assert_eq!(jwm.features.system_ui.calendar_anchor(), None);
        backend.compositor_enabled = true;
        jwm.key_bindings.push(WMKey::new(
            Mods::empty(),
            keys::KEY_w,
            Some(Jwm::session_menu),
            WMArgEnum::Int(0),
        ));
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_w,
            Mods::empty(),
            false,
        );
        assert!(jwm.features.system_ui.is_session_menu());
    }

    #[test]
    fn calendar_month_and_quarter_keys_replace_ranges_without_copying() {
        use crate::jwm::features::SystemUiState;
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.s_w = 1280;
        jwm.s_h = 800;
        let date = |year, month, day| chrono::NaiveDate::from_ymd_opt(year, month, day).unwrap();
        let first = date(2024, 1, 31);
        jwm.features.system_ui = SystemUiState::calendar(first.and_hms_opt(12, 0, 0).unwrap());
        let mut key = |jwm: &mut Jwm, sym, mods, repeat| {
            dispatch_shell_test_key(jwm, &mut backend, &input, sym, mods, repeat);
        };
        let plain = Mods::empty();
        let ctrl = Mods::CONTROL;
        key(&mut jwm, keys::KEY_m, plain, true);
        key(&mut jwm, keys::KEY_q, Mods::SHIFT, false);
        assert_eq!(jwm.features.system_ui.calendar_anchor(), None);
        key(&mut jwm, keys::KEY_space, plain, false);
        let jan = date(2024, 1, 1);
        let feb = date(2024, 2, 1);
        let leap = date(2024, 2, 29);
        let mar = date(2024, 3, 31);
        for (sym, mods, start, end) in [
            (keys::KEY_m, Mods::CAPS, jan, first),
            (keys::KEY_Right, ctrl, feb, leap),
            (keys::KEY_q, Mods::NUMLOCK, jan, mar),
            (
                keys::KEY_Page_Up,
                ctrl,
                date(2023, 10, 1),
                date(2023, 12, 31),
            ),
            (keys::KEY_Page_Down, ctrl, jan, mar),
            (keys::KEY_Left, ctrl, feb, leap),
        ] {
            key(&mut jwm, sym, mods, false);
            assert_eq!(jwm.features.system_ui.calendar_anchor(), Some(start));
            assert_eq!(jwm.features.system_ui.selected_date(), Some(end));
            assert!(matches!(
                jwm.features.system_ui,
                SystemUiState::Calendar { copied: None, .. }
            ));
        }
        key(&mut jwm, keys::KEY_y, plain, false);
        key(&mut jwm, keys::KEY_q, plain, false);
        key(&mut jwm, keys::KEY_Right, ctrl, false);
        assert!(jwm.features.system_ui.calendar_overview().is_some());
        key(&mut jwm, keys::KEY_y, plain, false);
        assert_eq!(jwm.features.system_ui.calendar_anchor(), Some(feb));
        assert_eq!(jwm.features.system_ui.selected_date(), Some(leap));
        key(&mut jwm, keys::KEY_Left, Mods::SHIFT, false);
        assert_eq!(jwm.features.system_ui.calendar_anchor(), Some(feb));
        key(&mut jwm, keys::KEY_space, plain, false);
        assert_eq!(jwm.features.system_ui.calendar_anchor(), None);
        assert_eq!(
            jwm.features.system_ui.selected_date(),
            Some(date(2024, 2, 28))
        );
    }

    #[test]
    fn calendar_period_keys_defer_to_configured_panel_toggles() {
        use crate::jwm::types::WMKey;
        for (sym, mods) in [
            (keys::KEY_m, Mods::empty()),
            (keys::KEY_q, Mods::empty()),
            (keys::KEY_Left, Mods::CONTROL),
            (keys::KEY_Page_Down, Mods::CONTROL),
        ] {
            let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
            backend.compositor_enabled = true;
            jwm.key_bindings.push(WMKey::new(
                mods,
                sym,
                Some(Jwm::session_menu),
                WMArgEnum::Int(0),
            ));
            jwm.calendar(&mut backend, &WMArgEnum::Int(0)).unwrap();
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, sym, mods, false);
            assert!(jwm.features.system_ui.is_session_menu());
        }
    }

    #[test]
    fn calendar_space_defers_to_a_custom_panel_toggle() {
        use crate::jwm::types::WMKey;

        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        backend.compositor_enabled = true;
        jwm.key_bindings.push(
            WMKey::new(
                Mods::empty(),
                keys::KEY_space,
                Some(Jwm::session_menu),
                WMArgEnum::Int(0),
            )
            .with_repeatable(false),
        );
        jwm.calendar(&mut backend, &WMArgEnum::Int(0)).unwrap();
        let mut space = |jwm: &mut Jwm, repeat| {
            dispatch_shell_test_key(
                jwm,
                &mut backend,
                &input,
                keys::KEY_space,
                Mods::CAPS,
                repeat,
            );
        };
        space(&mut jwm, true);
        assert!(jwm.features.system_ui.is_calendar());
        assert_eq!(jwm.features.system_ui.calendar_anchor(), None);
        space(&mut jwm, false);
        assert!(jwm.features.system_ui.is_session_menu());
    }

    #[test]
    fn calendar_range_anchor_survives_month_changes_and_space_does_not_repeat() {
        use crate::jwm::features::SystemUiState;
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        let first = chrono::NaiveDate::from_ymd_opt(2024, 1, 31).unwrap();
        jwm.features.system_ui = SystemUiState::calendar(first.and_hms_opt(12, 0, 0).unwrap());
        for (mods, repeat, anchor) in [
            (Mods::SHIFT, false, None),
            (Mods::NUMLOCK | Mods::CAPS, false, Some(first)),
            (Mods::empty(), true, Some(first)),
        ] {
            dispatch_shell_test_key(
                &mut jwm,
                &mut backend,
                &input,
                keys::KEY_space,
                mods,
                repeat,
            );
            assert_eq!(jwm.features.system_ui.calendar_anchor(), anchor);
        }
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Right,
            Mods::empty(),
            false,
        );
        let end = chrono::NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
        assert_eq!(jwm.features.system_ui.selected_date(), Some(end));
        assert_eq!(jwm.features.system_ui.calendar_anchor(), Some(first));
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Return,
            Mods::empty(),
            true,
        );
        assert!(matches!(
            jwm.features.system_ui,
            SystemUiState::Calendar { copied: None, .. }
        ));
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_space,
            Mods::empty(),
            false,
        );
        assert_eq!(jwm.features.system_ui.calendar_anchor(), None);
        assert_eq!(jwm.features.system_ui.selected_date(), Some(end));
    }

    #[test]
    fn calendar_keyboard_browsing_preserves_preferred_day_until_an_explicit_selection() {
        use crate::jwm::features::SystemUiState;
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        let date = |month, day| chrono::NaiveDate::from_ymd_opt(2024, month, day).unwrap();
        let start = date(1, 31);
        jwm.features.system_ui = SystemUiState::calendar(start.and_hms_opt(12, 0, 0).unwrap());
        for (key, mods, next) in [
            (keys::KEY_Right, Mods::empty(), date(2, 29)),
            (keys::KEY_Right, Mods::empty(), date(3, 31)),
            (keys::KEY_Right, Mods::SHIFT, date(4, 1)),
            (keys::KEY_Up, Mods::SHIFT, date(3, 25)),
            (keys::KEY_Left, Mods::empty(), date(2, 25)),
            (keys::KEY_Down, Mods::SHIFT, date(3, 3)),
            (keys::KEY_Home, Mods::empty(), start),
        ] {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, mods, false);
            assert_eq!(jwm.features.system_ui.selected_date(), Some(next));
        }
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Return,
            Mods::empty(),
            true,
        );
        assert!(matches!(
            jwm.features.system_ui,
            SystemUiState::Calendar { copied: None, .. }
        ));
        jwm.activate_calendar(
            &mut backend,
            crate::backend::api::CalendarAction::Copy(date(2, 1)),
        );
        assert!(matches!(
            jwm.features.system_ui,
            SystemUiState::Calendar { copied: None, .. }
        ));
    }

    #[test]
    fn a_click_on_a_leading_edge_cell_flips_the_calendar_a_month_back() {
        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.features.system_ui = crate::jwm::features::SystemUiState::calendar(
            chrono::NaiveDate::from_ymd_opt(2026, 7, 27)
                .and_then(|date| date.and_hms_opt(15, 42, 0))
                .expect("valid test time"),
        );

        // July 2026 opens on a Wednesday: the first week row (overlay row 3)
        // leads with two blank cells where June's tail days would sit. A
        // press 20 px into the row lands on one of them for any glyph
        // advance the font can plausibly have (both cells flip back, so the
        // exact one does not matter).
        jwm.activate_system_ui_pointer_row(&mut backend, 3, 20.0)
            .unwrap();
        let view = jwm
            .features
            .system_ui
            .calendar_view()
            .expect("still the calendar");
        assert_eq!((view.year, view.month), (2026, 6));
        assert_eq!(
            jwm.features.system_ui.overlay_parts().title,
            "\u{f073}  June 2026"
        );

        // June 2026 opens on a Monday: the same press now lands on the 1st,
        // a real day — the click goes back to being the card's no-op.
        jwm.activate_system_ui_pointer_row(&mut backend, 3, 20.0)
            .unwrap();
        let view = jwm
            .features
            .system_ui
            .calendar_view()
            .expect("still the calendar");
        assert_eq!((view.year, view.month), (2026, 6));
    }

    #[test]
    fn closing_the_last_switcher_row_ends_the_gesture() {
        use crate::backend::common_define::{Mods, keys};

        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let window = WindowId::from_raw(0x7f14);
        add_floating_configure_client(&mut jwm, window, monitor, 0, false);
        open_switcher(&mut jwm, &[window.raw()], 0);

        jwm.handle_window_switcher_key(&mut backend, keys::KEY_Delete, Mods::empty())
            .unwrap();

        assert_eq!(
            backend
                .window_ops
                .closed
                .lock()
                .expect("closed windows lock")
                .as_slice(),
            &[window]
        );
        // The opener refuses an empty list, so the panel never shows one
        // either: the gesture is over, and a later modifier release finds no
        // switcher to commit.
        assert!(!jwm.features.system_ui.is_window_switcher());
        assert!(!jwm.features.system_ui.is_active());
    }

    /// An expose grid over `windows` (ids in entry order), highlighting
    /// `selected`, published to the recording backend.
    fn open_expose(
        jwm: &mut Jwm,
        backend: &mut ConfigureReplyBackend,
        windows: &[WindowId],
        selected: WindowId,
    ) {
        jwm.features.expose_active = true;
        let windows: Vec<_> = windows
            .iter()
            .map(|&win| (win, 0, 0, 640, 480, format!("{win:?}")))
            .collect();
        jwm.remember_expose_grid(backend, windows.iter().map(|&(win, ..)| win));
        backend.compositor_set_expose_mode(true, windows);
        backend.compositor_expose_select(Some(selected));
    }

    fn expose_drag_fixture(
        count: usize,
    ) -> (
        Jwm,
        ConfigureReplyBackend,
        Vec<crate::core::models::ClientKey>,
    ) {
        let (mut jwm, mut backend, _) = repeat_dispatch_fixture();
        let monitor = jwm.state.monitor_order[0];
        let m = &mut jwm.state.monitors[monitor];
        m.geometry.m_x = 0;
        m.geometry.m_y = 0;
        m.geometry.m_w = 1280;
        m.geometry.m_h = 800;
        m.geometry.w_x = 0;
        m.geometry.w_y = 0;
        m.geometry.w_w = 1280;
        m.geometry.w_h = 800;
        m.view_tag(1, false);
        jwm.s_w = 1280;
        jwm.s_h = 800;
        backend.expose_size = Some((1280, 800));
        let windows: Vec<_> = (0..count)
            .map(|i| WindowId::from_raw(0x8e00 + i as u64))
            .collect();
        let clients = windows
            .iter()
            .map(|&win| add_floating_configure_client(&mut jwm, win, monitor, 0, false))
            .collect();
        open_expose(&mut jwm, &mut backend, &windows, windows[0]);
        (jwm, backend, clients)
    }

    fn expose_drop_point(jwm: &Jwm, tag: usize) -> [f32; 2] {
        let rect = jwm
            .features
            .expose_client_keys
            .shelf
            .as_ref()
            .unwrap()
            .geometry
            .cells[tag]
            .cell;
        [rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5]
    }

    fn enter_expose_query(jwm: &mut Jwm, backend: &mut ConfigureReplyBackend, query: &str) {
        assert!(jwm.edit_expose_search(backend, keys::KEY_slash, Mods::empty()));
        for ch in query.chars() {
            assert!(jwm.edit_expose_search(backend, ch as u32, Mods::empty()));
        }
    }

    #[test]
    fn expose_search_edits_a_whole_emoji_and_reuses_shell_word_deletion() {
        let (mut jwm, mut backend, _) = expose_drag_fixture(2);
        let original = backend.expose_windows.clone();
        enter_expose_query(&mut jwm, &mut backend, "");
        for ch in "👩🏽‍💻　查找".chars() {
            assert!(jwm.edit_expose_search(&mut backend, 0x0100_0000 | ch as u32, Mods::empty()));
        }
        for mods in [Mods::CONTROL, Mods::empty(), Mods::empty()] {
            assert!(jwm.edit_expose_search(&mut backend, keys::KEY_BackSpace, mods));
        }
        assert_eq!(backend.expose_windows, original);
        assert!(backend.window_ops.closed.lock().unwrap().is_empty());
    }

    #[test]
    fn expose_backspace_cannot_close_windows_while_editing_an_empty_field() {
        let (mut jwm, mut backend, _) = expose_drag_fixture(2);
        let original = backend.expose_windows.clone();
        assert!(!jwm.edit_expose_search(&mut backend, keys::KEY_BackSpace, Mods::empty()));
        enter_expose_query(&mut jwm, &mut backend, "x");
        for mods in [Mods::empty(), Mods::empty(), Mods::CONTROL] {
            assert!(jwm.edit_expose_search(&mut backend, keys::KEY_BackSpace, mods));
            assert_eq!(backend.expose_windows, original);
            assert!(!jwm.expose_search_filtered());
        }
    }

    #[test]
    fn application_filter_is_shared_by_switcher_and_expose_with_live_action_guards() {
        let query = "app:editor -instance:personal";
        let (mut jwm, mut backend, input, clients) = switcher_search_history_fixture(Mods::ALT);
        jwm.state.clients[clients[0]].name = "Editor manual".into();
        jwm.state.clients[clients[1]].class = "Other".into();
        jwm.state.clients[clients[1]].instance = "Editor Work".into();
        jwm.state.clients[clients[2]].instance = "Personal".into();
        for ch in query.chars() {
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, ch as u32, Mods::ALT, false);
        }
        assert_eq!(jwm.features.system_ui.selected_switcher_window(), Some(101));
        assert_eq!(
            jwm.features.system_ui.switcher_card_rows().unwrap().1.len(),
            1
        );
        jwm.state.clients[clients[1]].instance = "Viewer".into();
        jwm.commit_window_switcher(&mut backend).unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(clients[0]));

        let (mut jwm, mut backend, clients) = expose_drag_fixture(3);
        let windows = backend.expose_windows.clone();
        for (index, &key) in clients.iter().enumerate() {
            jwm.state.clients[key].class = if index == 2 { "Editor" } else { "Other" }.into();
            jwm.state.clients[key].instance = if index == 1 {
                "Editor Work"
            } else {
                "Personal"
            }
            .into();
        }
        jwm.state.clients[clients[0]].name = "Editor manual".into();
        let focus = jwm.get_selected_client_key();
        enter_expose_query(&mut jwm, &mut backend, query);
        assert_eq!(backend.expose_windows, [windows[1]]);
        jwm.state.clients[clients[1]].instance = "Viewer".into();
        jwm.close_expose_highlighted(&mut backend).unwrap();
        assert!(backend.expose_windows.is_empty());
        assert!(backend.window_ops.closed.lock().unwrap().is_empty());
        assert_eq!(jwm.get_selected_client_key(), focus);
    }

    #[test]
    fn expose_state_filters_only_narrow_the_open_grid_and_recheck_close() {
        let (mut jwm, mut backend, clients) = expose_drag_fixture(3);
        let windows = backend.expose_windows.clone();
        jwm.state.clients[clients[1]].state.demands_attention = true;
        jwm.state.clients[clients[2]].state.is_urgent = true;
        enter_expose_query(&mut jwm, &mut backend, "is:urgent -is:fullscreen");
        assert_eq!(backend.expose_windows, windows[1..]);
        jwm.state.clients[clients[1]].state.demands_attention = false;
        jwm.close_expose_highlighted(&mut backend).unwrap();
        assert_eq!(backend.expose_windows, [windows[2]]);
        assert!(backend.window_ops.closed.lock().unwrap().is_empty());
    }

    #[test]
    fn expose_fixed_size_changes_restore_filtered_opening_windows_in_order() {
        let (mut jwm, mut backend, clients) = expose_drag_fixture(3);
        let windows = backend.expose_windows.clone();
        jwm.state.clients[clients[0]].state.is_fixed = true;
        enter_expose_query(&mut jwm, &mut backend, "is:resizable");
        assert_eq!(backend.expose_windows, windows[1..]);
        assert_eq!(backend.compositor_expose_selected(), Some(windows[1]));

        // Missing WM_NORMAL_HINTS clears the fixed-size state through the
        // property handler and the same updatesizehints callback as runtime.
        jwm.handle_normal_hints_change(&mut backend, clients[0])
            .unwrap();
        assert!(!jwm.state.clients[clients[0]].state.is_fixed);
        assert_eq!(backend.expose_windows, windows[1..]);
        jwm.flush_expose_application(&mut backend);
        assert_eq!(backend.expose_windows, windows);
        assert_eq!(backend.compositor_expose_selected(), Some(windows[1]));

        jwm.state.clients[clients[1]].state.is_fixed = true;
        jwm.expose_window_size_hints_changed(clients[1]);
        jwm.flush_expose_application(&mut backend);
        assert_eq!(backend.expose_windows, [windows[0], windows[2]]);
        assert!(jwm.features.expose_active);
    }

    #[test]
    fn expose_fixed_size_changes_leave_unrelated_search_geometry_intact() {
        for query in [
            "",
            "title:fixed",
            r#"title:"is:fixed""#,
            "is:floating",
            "is:resiz",
            "-is:resizable,",
        ] {
            let (mut jwm, mut backend, clients) = expose_drag_fixture(2);
            for &key in &clients {
                jwm.state.clients[key].name = "fixed is:fixed".into();
            }
            enter_expose_query(&mut jwm, &mut backend, query);
            let windows = backend.expose_windows.clone();
            let shelf = jwm.features.expose_client_keys.shelf.clone().unwrap();
            jwm.state.clients[clients[0]].state.is_fixed = true;
            jwm.expose_window_size_hints_changed(clients[0]);
            jwm.flush_expose_application(&mut backend);
            assert_eq!(backend.expose_windows, windows, "{query}");
            assert!(
                std::sync::Arc::ptr_eq(
                    &shelf,
                    jwm.features.expose_client_keys.shelf.as_ref().unwrap(),
                ),
                "unrelated query rebuilt the hit targets: {query}"
            );
        }
    }

    #[test]
    fn expose_fixed_size_refresh_waits_for_held_key_click_and_drag() {
        for gesture in ["key", "click", "drag"] {
            let (mut jwm, mut backend, clients) = expose_drag_fixture(2);
            let windows = backend.expose_windows.clone();
            let focus = jwm.get_selected_client_key();
            enter_expose_query(&mut jwm, &mut backend, "-is:fixed");
            if gesture == "key" {
                let input = RepeatDispatchKeys::default();
                input
                    .release_needs_grab
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                backend.key_ops = Box::new(input);
                assert!(jwm.defer_expose_key(&mut backend, 36, keys::KEY_Return, false));
            } else {
                assert!(jwm.start_expose_press(&mut backend, windows[0], [300., 250.]));
                if gesture == "drag" {
                    jwm.move_expose_pointer(&mut backend, [600., 400.]);
                }
            }
            let shelf = jwm.features.expose_client_keys.shelf.clone().unwrap();
            jwm.state.clients[clients[0]].state.is_fixed = true;
            jwm.expose_window_size_hints_changed(clients[0]);
            jwm.flush_expose_application(&mut backend);
            assert_eq!(backend.expose_windows, windows, "{gesture}");
            assert!(std::sync::Arc::ptr_eq(
                &shelf,
                jwm.features.expose_client_keys.shelf.as_ref().unwrap(),
            ));
            if gesture == "key" {
                assert!(jwm.release_expose_key(&mut backend, 36));
            } else if gesture == "click" {
                backend.expose_click_hit = Some(windows[0]);
                jwm.release_expose_press(&mut backend, [300., 250.])
                    .unwrap();
            } else {
                backend.expose_click_hit = None;
                jwm.release_expose_press(&mut backend, [600., 400.])
                    .unwrap();
            }
            jwm.flush_expose_application(&mut backend);
            assert_eq!(backend.expose_windows, [windows[1]], "{gesture}");
            assert_eq!(jwm.get_selected_client_key(), focus, "{gesture}");
            assert!(jwm.features.expose_active, "{gesture}");
            assert!(backend.window_ops.closed.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn expose_actions_recheck_a_search_before_acting_on_a_renamed_window() {
        use crate::jwm::features::expose_plan;

        for action in ["confirm", "keyboard close", "pointer close", "drop"] {
            let (mut jwm, mut backend, clients) = expose_drag_fixture(2);
            let windows = backend.expose_windows.clone();
            for &key in &clients {
                jwm.state.clients[key].name = "Release Notes".into();
            }
            enter_expose_query(&mut jwm, &mut backend, r#"title:"release notes" -draft"#);
            assert_eq!(backend.compositor_expose_selected(), Some(windows[0]));
            let previous_focus = jwm.get_selected_client_key();
            let drop = expose_drop_point(&jwm, 1);
            if action == "drop" {
                assert!(jwm.start_expose_press(&mut backend, windows[0], [400., 350.]));
                jwm.move_expose_pointer(&mut backend, drop);
            }
            jwm.state.clients[clients[0]].name.push_str(" — Draft");
            match action {
                "confirm" => {
                    jwm.apply_expose_action(&mut backend, expose_plan::plan_click(Some(windows[0])))
                }
                "keyboard close" => jwm.close_expose_highlighted(&mut backend),
                "pointer close" => jwm.close_expose_clicked(&mut backend, Some(windows[0])),
                "drop" => jwm.release_expose_press(&mut backend, drop),
                _ => unreachable!(),
            }
            .unwrap();

            assert!(jwm.features.expose_active, "{action}");
            assert_eq!(backend.expose_windows, [windows[1]], "{action}");
            assert_eq!(jwm.get_selected_client_key(), previous_focus);
            assert!(backend.window_ops.closed.lock().unwrap().is_empty());
            assert!(
                clients
                    .iter()
                    .all(|&k| jwm.state.clients[k].state.tags == 1)
            );
        }
    }

    #[test]
    fn expose_application_close_rechecks_membership_even_with_an_empty_query() {
        let (mut jwm, mut backend, clients) = expose_drag_fixture(2);
        let windows = backend.expose_windows.clone();
        for &key in &clients {
            jwm.state.clients[key].class = "Editor".into();
        }
        jwm.toggle_expose_application(&mut backend, Some(windows[0]));
        jwm.state.clients[clients[0]].class = "Browser".into();
        jwm.close_expose_highlighted(&mut backend).unwrap();
        assert!(backend.window_ops.closed.lock().unwrap().is_empty());
        assert_eq!(backend.expose_windows, [windows[1]]);
    }

    #[test]
    fn expose_search_restores_opening_order_and_presearch_selection() {
        let (mut jwm, mut backend, clients) = expose_drag_fixture(3);
        let windows = backend.expose_windows.clone();
        jwm.state.clients[clients[0]].class = "Notebook".into();
        jwm.state.clients[clients[1]].class = "Browser".into();
        jwm.state.clients[clients[2]].instance = "Notebook".into();
        backend.compositor_expose_select(Some(windows[2]));
        enter_expose_query(&mut jwm, &mut backend, "notebook");
        assert_eq!(backend.expose_windows, [windows[0], windows[2]]);
        assert_eq!(backend.compositor_expose_selected(), Some(windows[2]));
        backend.compositor_expose_select(Some(windows[0]));
        assert!(jwm.edit_expose_search(&mut backend, keys::KEY_Escape, Mods::empty()));
        assert_eq!(backend.expose_windows, windows);
        assert_eq!(backend.compositor_expose_selected(), Some(windows[2]));
        assert!(jwm.features.expose_active);
        assert!(!jwm.edit_expose_search(&mut backend, keys::KEY_Escape, Mods::empty()));
    }

    #[test]
    fn expose_application_restores_query_highlight_and_presearch_origin() {
        let (mut jwm, mut backend, clients) = expose_drag_fixture(3);
        let windows = backend.expose_windows.clone();
        jwm.state.clients[clients[0]].class = "notes".into();
        jwm.state.clients[clients[1]].class = "Calendar".into();
        jwm.state.clients[clients[2]].class = " Notes ".into();
        for key in &clients[1..] {
            jwm.state.clients[*key].name = "Schedule".into();
        }
        backend.compositor_expose_select(Some(windows[1]));
        enter_expose_query(&mut jwm, &mut backend, "schedule");
        backend.compositor_expose_select(Some(windows[2]));
        let input = RepeatDispatchKeys::default();
        backend.key_ops = Box::new(input.clone());
        for repeat in [false, true] {
            dispatch_shell_test_key(
                &mut jwm,
                &mut backend,
                &input,
                keys::KEY_Tab,
                Mods::CONTROL,
                repeat,
            );
            assert_eq!(backend.expose_windows, [windows[0], windows[2]]);
            assert_eq!(backend.compositor_expose_selected(), Some(windows[2]));
        }
        let field = backend.expose_search.as_ref().unwrap();
        assert_eq!(field.application.as_deref(), Some("Notes"));
        assert_eq!(
            (field.query.as_str(), field.matches, field.total),
            ("", 2, 2)
        );
        assert!(jwm.edit_expose_search(&mut backend, keys::KEY_BackSpace, Mods::empty()));
        assert!(jwm.edit_expose_search(&mut backend, 'z' as u32, Mods::empty()));
        assert!(backend.expose_windows.is_empty());
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Tab,
            Mods::CONTROL,
            false,
        );
        assert_eq!(backend.expose_windows, windows[1..]);
        assert_eq!(backend.compositor_expose_selected(), Some(windows[2]));
        let field = backend.expose_search.as_ref().unwrap();
        assert_eq!(
            (field.query.as_str(), field.matches, field.total),
            ("schedule", 2, 3)
        );
        assert!(field.application.is_none());
        assert!(jwm.edit_expose_search(&mut backend, keys::KEY_Escape, Mods::empty()));
        assert_eq!(backend.expose_windows, windows);
        assert_eq!(backend.compositor_expose_selected(), Some(windows[1]));
    }

    #[test]
    fn expose_compare_keeps_the_anchor_across_wrap_and_restores_the_filtered_grid() {
        let (mut jwm, mut backend, clients) = expose_drag_fixture(5);
        let input = RepeatDispatchKeys::default();
        backend.key_ops = Box::new(input.clone());
        let windows = backend.expose_windows.clone();
        for &key in &clients[..4] {
            jwm.state.clients[key].name = "Observing notes".into();
        }
        enter_expose_query(&mut jwm, &mut backend, "notes");
        backend.compositor_expose_select(Some(windows[2]));
        let original = jwm.get_selected_client_key();
        let key = |jwm: &mut Jwm, backend: &mut ConfigureReplyBackend, k| {
            dispatch_shell_test_key(jwm, backend, &input, k, Mods::empty(), false);
        };
        key(&mut jwm, &mut backend, keys::KEY_F2);
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_F2,
            Mods::empty(),
            true,
        );
        assert_eq!(backend.expose_windows, [windows[2], windows[3]]);
        assert_eq!(
            backend.expose_search.as_ref().unwrap().comparison,
            Some((1, 3))
        );
        assert!(jwm.features.expose_client_keys.shelf.is_none());
        for (k, expected) in [
            (keys::KEY_Left, 1),
            (keys::KEY_Right, 3),
            (keys::KEY_Down, 0),
            (keys::KEY_End, 1),
            (keys::KEY_Home, 3),
        ] {
            key(&mut jwm, &mut backend, k);
            assert_eq!(backend.expose_windows, [windows[2], windows[expected]]);
            assert_eq!(
                backend.compositor_expose_selected(),
                Some(windows[expected])
            );
        }
        key(&mut jwm, &mut backend, keys::KEY_Tab);
        assert_eq!(backend.compositor_expose_selected(), Some(windows[2]));
        for k in [
            keys::KEY_Delete,
            keys::KEY_BackSpace,
            keys::KEY_m,
            keys::KEY_Escape,
        ] {
            key(&mut jwm, &mut backend, k);
        }
        assert_eq!(backend.expose_windows, windows[..4]);
        assert_eq!(backend.compositor_expose_selected(), Some(windows[2]));
        assert_eq!(backend.expose_search.as_ref().unwrap().query, "notes");
        assert!(jwm.features.expose_client_keys.shelf.is_some());
        assert_eq!(jwm.get_selected_client_key(), original);
        assert!(backend.window_ops.closed.lock().unwrap().is_empty());
    }

    #[test]
    fn expose_compare_cancels_pointer_misses_and_rejects_a_reused_window_id() {
        use crate::backend::api::{BackendEvent, EventHandler};

        let (mut jwm, mut backend, clients) = expose_drag_fixture(4);
        let windows = backend.expose_windows.clone();
        let click = |jwm: &mut Jwm, backend: &mut ConfigureReplyBackend, press, release| {
            backend.expose_click_hit = Some(press);
            jwm.last_mouse_root = (300., 250.);
            jwm.on_button_press_internal(
                backend,
                HitTarget::Background { output: None },
                Mods::SHIFT.bits(),
                1,
                0,
            )
            .unwrap();
            backend.expose_click_hit = release;
            jwm.release_expose_press(backend, [300., 250.]).unwrap();
        };
        click(&mut jwm, &mut backend, windows[1], Some(windows[0]));
        assert_eq!(backend.expose_windows, windows);
        click(&mut jwm, &mut backend, windows[1], Some(windows[1]));
        assert_eq!(backend.expose_windows, windows[1..3]);
        assert!(jwm.intercept_expose_press(&mut backend, 2, [300., 250.]));
        assert!(backend.window_ops.closed.lock().unwrap().is_empty());
        let monitor = jwm.state.monitor_order[0];
        // A client disappears between press and release. The event loop
        // defers the reflow, so the replacement can reuse its native ID.
        backend.expose_click_hit = Some(windows[2]);
        assert!(jwm.intercept_expose_press(&mut backend, 1, [900., 400.]));
        jwm.handle_event(&mut backend, BackendEvent::WindowDestroyed(windows[2]))
            .unwrap();
        assert!(jwm.comparing_expose_windows());
        let replacement = add_floating_configure_client(&mut jwm, windows[2], monitor, 0, false);
        assert_ne!(replacement, clients[2]);
        jwm.release_expose_press(&mut backend, [900., 400.])
            .unwrap();
        jwm.flush_expose_application(&mut backend);
        assert!(jwm.features.expose_active);
        assert_ne!(jwm.get_selected_client_key(), Some(replacement));
        assert!(!jwm.comparing_expose_windows());
        assert_eq!(backend.expose_windows, [windows[0], windows[1], windows[3]]);
        assert_eq!(backend.compositor_expose_selected(), Some(windows[1]));
    }

    #[test]
    fn expose_compare_respects_an_explicit_f2_binding() {
        let (mut jwm, mut backend, _) = expose_drag_fixture(3);
        let input = RepeatDispatchKeys::default();
        backend.key_ops = Box::new(input.clone());
        jwm.key_bindings.push(crate::jwm::types::WMKey::new(
            Mods::empty(),
            keys::KEY_F2,
            Some(Jwm::toggle_expose),
            crate::jwm::types::WMArgEnum::Int(0),
        ));
        jwm.publish_expose_search(&mut backend);
        assert!(!backend.expose_search.as_ref().unwrap().compare_shortcut);
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_F2,
            Mods::empty(),
            false,
        );
        assert!(!jwm.features.expose_active);
    }

    #[test]
    fn expose_application_shortcut_defers_to_a_configured_toggle() {
        let (mut jwm, mut backend, _) = expose_drag_fixture(2);
        let input = RepeatDispatchKeys::default();
        backend.key_ops = Box::new(input.clone());
        jwm.key_bindings.push(crate::jwm::types::WMKey::new(
            Mods::CONTROL,
            keys::KEY_Tab,
            Some(Jwm::toggle_expose),
            crate::jwm::types::WMArgEnum::Int(0),
        ));
        jwm.publish_expose_search(&mut backend);
        assert!(!backend.expose_search.as_ref().unwrap().application_shortcut);
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Tab,
            Mods::CONTROL,
            false,
        );
        assert!(!jwm.features.expose_active);
    }

    #[test]
    fn expose_control_click_scopes_the_hit_and_the_application_button_returns() {
        let (mut jwm, mut backend, clients) = expose_drag_fixture(3);
        let windows = backend.expose_windows.clone();
        jwm.state.clients[clients[0]].class = "Editor".into();
        for key in &clients[1..] {
            jwm.state.clients[*key].class = "unknown".into();
            jwm.state.clients[*key].instance = "Editor".into();
        }
        backend.expose_click_hit = Some(windows[1]);
        jwm.last_mouse_root = (300., 250.);
        jwm.on_button_press_internal(
            &mut backend,
            HitTarget::Background { output: None },
            Mods::CONTROL.bits(),
            1,
            0,
        )
        .unwrap();
        jwm.release_expose_press(&mut backend, [300., 250.])
            .unwrap();
        assert_eq!(backend.expose_windows, windows[1..]);
        let font = crate::backend::compositor_font::ui_font_pixel_size(
            crate::config::CONFIG.load().system_ui_font(),
        );
        let [x, y, w, h] = crate::backend::compositor_common::expose::search::SearchBar::new(
            [0., 0., 1280., 800.],
            font,
        )
        .unwrap()
        .application_rect()
        .unwrap();
        let point = [x + w * 0.5, y + h * 0.5];
        assert!(jwm.intercept_expose_press(&mut backend, 1, point));
        jwm.release_expose_press(&mut backend, point).unwrap();
        assert_eq!(backend.expose_windows, windows);
        assert_eq!(backend.compositor_expose_selected(), Some(windows[1]));
        assert!(!backend.expose_search.as_ref().unwrap().editing);
    }

    #[test]
    fn expose_application_external_exit_restores_the_search_even_without_visible_matches() {
        use crate::backend::api::{BackendEvent, EventHandler};

        let (mut jwm, mut backend, clients) = expose_drag_fixture(2);
        let windows = backend.expose_windows.clone();
        for (key, class) in clients.iter().zip(["Editor", "Calendar"]) {
            jwm.state.clients[*key].class = class.into();
            jwm.state.clients[*key].name = "Schedule".into();
        }
        enter_expose_query(&mut jwm, &mut backend, "schedule");
        jwm.toggle_expose_application(&mut backend, Some(windows[0]));
        assert!(jwm.edit_expose_search(&mut backend, 'z' as u32, Mods::empty()));
        assert!(backend.expose_windows.is_empty());
        jwm.handle_event(&mut backend, BackendEvent::WindowDestroyed(windows[0]))
            .unwrap();
        assert_eq!(backend.expose_windows, [windows[1]]);
        assert_eq!(backend.compositor_expose_selected(), Some(windows[1]));
        let search = backend.expose_search.as_ref().unwrap();
        assert!(search.application.is_none());
        assert_eq!(
            (search.query.as_str(), search.matches, search.total),
            ("schedule", 1, 1)
        );

        jwm.toggle_expose_application(&mut backend, Some(windows[1]));
        jwm.handle_event(&mut backend, BackendEvent::WindowDestroyed(windows[1]))
            .unwrap();
        assert!(!jwm.features.expose_active);
    }

    #[test]
    fn expose_application_retires_closes_and_returns_when_last_member_moves() {
        let (mut jwm, mut backend, clients) = expose_drag_fixture(3);
        let windows = backend.expose_windows.clone();
        for key in &clients[..2] {
            jwm.state.clients[*key].class = "Editor".into();
        }
        jwm.toggle_expose_application(&mut backend, Some(windows[0]));
        jwm.close_expose_highlighted(&mut backend).unwrap();
        assert_eq!(backend.expose_windows, [windows[1]]);
        assert_eq!(backend.expose_search.as_ref().unwrap().total, 1);
        let drop = expose_drop_point(&jwm, 1);
        assert!(jwm.start_expose_press(&mut backend, windows[1], [400., 350.]));
        jwm.toggle_expose_application(&mut backend, Some(windows[1]));
        assert_eq!(backend.expose_windows, [windows[1]]);
        jwm.move_expose_pointer(&mut backend, drop);
        jwm.release_expose_press(&mut backend, drop).unwrap();
        assert_eq!(backend.expose_windows, [windows[2]]);
        assert_eq!(backend.compositor_expose_selected(), Some(windows[2]));
        assert!(
            backend
                .expose_search
                .as_ref()
                .unwrap()
                .application
                .is_none()
        );
        assert!(jwm.features.expose_active);
    }

    #[test]
    fn expose_search_keeps_empty_results_and_does_not_admit_late_or_reused_clients() {
        let (mut jwm, mut backend, clients) = expose_drag_fixture(2);
        let windows = backend.expose_windows.clone();
        jwm.state.clients[clients[0]].name = "Alpha".into();
        jwm.state.clients[clients[1]].name = "Beta".into();
        enter_expose_query(&mut jwm, &mut backend, "missing");
        assert!(backend.expose_windows.is_empty());
        assert!(jwm.features.expose_active);
        assert_eq!(backend.compositor_expose_selected(), None);
        let input = RepeatDispatchKeys::default();
        backend.key_ops = Box::new(input.clone());
        dispatch_shell_test_key(
            &mut jwm,
            &mut backend,
            &input,
            keys::KEY_Return,
            Mods::empty(),
            false,
        );
        assert!(jwm.features.expose_active);
        jwm.state.clients.remove(clients[0]);
        let monitor = jwm.state.monitor_order[0];
        let replacement = add_floating_configure_client(&mut jwm, windows[0], monitor, 0, false);
        jwm.state.clients[replacement].name = "Replacement".into();
        add_floating_configure_client(&mut jwm, WindowId::from_raw(0x8fff), monitor, 0, false);
        assert!(jwm.edit_expose_search(&mut backend, keys::KEY_Escape, Mods::empty()));
        assert_eq!(backend.expose_windows, [windows[1]]);
    }

    #[test]
    fn closing_the_only_search_match_cannot_resurrect_a_delayed_close() {
        let (mut jwm, mut backend, clients) = expose_drag_fixture(2);
        let windows = backend.expose_windows.clone();
        jwm.state.clients[clients[0]].name = "Alpha".into();
        jwm.state.clients[clients[1]].name = "Beta".into();
        enter_expose_query(&mut jwm, &mut backend, "alpha");
        assert_eq!(backend.expose_windows, [windows[0]]);
        jwm.close_expose_highlighted(&mut backend).unwrap();
        assert!(jwm.features.expose_active);
        assert!(backend.expose_windows.is_empty());
        assert!(jwm.state.clients.contains_key(clients[0]));
        assert!(jwm.edit_expose_search(&mut backend, keys::KEY_Escape, Mods::empty()));
        assert_eq!(backend.expose_windows, [windows[1]]);
    }

    #[test]
    fn moving_the_only_search_match_keeps_zero_results_and_retires_the_source() {
        let (mut jwm, mut backend, clients) = expose_drag_fixture(2);
        let windows = backend.expose_windows.clone();
        jwm.state.clients[clients[0]].name = "Alpha".into();
        jwm.state.clients[clients[1]].name = "Beta".into();
        enter_expose_query(&mut jwm, &mut backend, "alpha");
        let drop = expose_drop_point(&jwm, 1);
        assert!(jwm.start_expose_press(&mut backend, windows[0], [400., 350.]));
        jwm.move_expose_pointer(&mut backend, drop);
        jwm.release_expose_press(&mut backend, drop).unwrap();
        assert!(jwm.features.expose_active);
        assert!(backend.expose_windows.is_empty());
        assert_eq!(jwm.state.clients[clients[0]].state.tags, 2);
        assert_eq!(jwm.expose_search_total(), 1);
        // A later return to the active tag cannot admit a retired identity.
        jwm.state.clients[clients[0]].state.tags = 1;
        assert!(jwm.edit_expose_search(&mut backend, keys::KEY_Escape, Mods::empty()));
        assert_eq!(backend.expose_windows, [windows[1]]);
    }

    #[test]
    fn clicking_the_search_field_keeps_the_grid_open_and_lets_m_enter_text() {
        let (mut jwm, mut backend, clients) = expose_drag_fixture(2);
        let windows = backend.expose_windows.clone();
        jwm.state.clients[clients[0]].name = "Mercury".into();
        jwm.state.clients[clients[1]].name = "Venus".into();
        let font = crate::backend::compositor_font::ui_font_pixel_size(
            crate::config::CONFIG.load().system_ui_font(),
        );
        let bar = crate::backend::compositor_common::expose::search::SearchBar::new(
            [0., 0., 1280., 800.],
            font,
        )
        .unwrap();
        let [x, y, w, h] = bar.rect;
        let point = [x + w * 0.5, y + h * 0.5];
        assert!(jwm.intercept_expose_press(&mut backend, 1, point));
        jwm.release_expose_press(&mut backend, point).unwrap();
        assert!(jwm.features.expose_active);
        assert_eq!(backend.expose_windows, windows);
        assert!(jwm.edit_expose_search(&mut backend, keys::KEY_m, Mods::empty()));
        assert_eq!(backend.expose_windows, [windows[0]]);
    }

    #[test]
    fn escape_cancels_the_search_drag_before_clearing_its_query() {
        let (mut jwm, mut backend, clients) = expose_drag_fixture(2);
        let window = backend.expose_windows[0];
        jwm.state.clients[clients[0]].name = "Alpha".into();
        jwm.state.clients[clients[1]].name = "Beta".into();
        enter_expose_query(&mut jwm, &mut backend, "alpha");
        let drop = expose_drop_point(&jwm, 1);
        assert!(jwm.start_expose_press(&mut backend, window, [400., 350.]));
        jwm.move_expose_pointer(&mut backend, drop);
        assert!(!jwm.edit_expose_search(&mut backend, keys::KEY_Escape, Mods::empty()));
        assert!(
            jwm.expose_transfer_key(&mut backend, keys::KEY_Escape, Mods::empty(), false)
                .unwrap()
        );
        assert!(jwm.expose_search_filtered());
        assert!(jwm.features.expose_active);
        jwm.release_expose_press(&mut backend, drop).unwrap();
        assert_eq!(jwm.state.clients[clients[0]].state.tags, 1);
        assert!(jwm.edit_expose_search(&mut backend, keys::KEY_Escape, Mods::empty()));
        assert!(!jwm.expose_search_filtered());
        assert!(jwm.features.expose_active);
        assert_eq!(backend.expose_windows.len(), 2);
    }

    #[test]
    fn expose_drag_retags_without_following_and_keeps_survivors() {
        let (mut jwm, mut backend, clients) = expose_drag_fixture(2);
        let monitor = jwm.state.monitor_order[0];
        let window = jwm.state.clients[clients[0]].win;
        let other = jwm.state.clients[clients[1]].win;
        let drop = expose_drop_point(&jwm, 1);
        assert!(jwm.start_expose_press(&mut backend, window, [400., 350.]));
        jwm.move_expose_pointer(&mut backend, drop);
        jwm.release_expose_press(&mut backend, drop).unwrap();
        assert_eq!(jwm.state.clients[clients[0]].state.tags, 2);
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), 1);
        assert!(jwm.features.expose_active);
        assert_eq!(backend.expose_windows, vec![other]);
    }

    #[test]
    fn expose_drag_last_window_finishes_overview_without_following() {
        let (mut jwm, mut backend, clients) = expose_drag_fixture(1);
        let monitor = jwm.state.monitor_order[0];
        let window = jwm.state.clients[clients[0]].win;
        let drop = expose_drop_point(&jwm, 1);
        assert!(jwm.start_expose_press(&mut backend, window, [400., 350.]));
        jwm.move_expose_pointer(&mut backend, drop);
        jwm.release_expose_press(&mut backend, drop).unwrap();
        assert_eq!(jwm.state.clients[clients[0]].state.tags, 2);
        assert_eq!(jwm.state.monitors[monitor].get_active_tags(), 1);
        assert!(!jwm.features.expose_active);
        assert!(backend.expose_windows.is_empty());
    }

    #[test]
    fn expose_drag_outside_and_owned_tag_preserve_membership() {
        let (mut jwm, mut backend, clients) = expose_drag_fixture(2);
        let key = clients[0];
        let window = jwm.state.clients[key].win;
        jwm.state.clients[key].state.tags = 3;
        for drop in [[-20., -20.], expose_drop_point(&jwm, 1)] {
            assert!(jwm.start_expose_press(&mut backend, window, [400., 350.]));
            jwm.move_expose_pointer(&mut backend, drop);
            jwm.release_expose_press(&mut backend, drop).unwrap();
            assert_eq!(jwm.state.clients[key].state.tags, 3);
            assert!(jwm.features.expose_active);
        }
    }

    #[test]
    fn expose_drag_rejects_sticky_and_replaced_sources() {
        let (mut jwm, mut backend, clients) = expose_drag_fixture(2);
        let key = clients[0];
        let window = jwm.state.clients[key].win;
        jwm.state.clients[key].state.is_sticky = true;
        let drop = expose_drop_point(&jwm, 1);
        // A sticky thumbnail may still be selected, but cannot be retagged.
        jwm.start_expose_press(&mut backend, window, [400., 350.]);
        jwm.move_expose_pointer(&mut backend, drop);
        jwm.release_expose_press(&mut backend, drop).unwrap();
        assert_eq!(jwm.state.clients[key].state.tags, 1);
        jwm.state.clients[key].state.is_sticky = false;
        assert!(jwm.start_expose_press(&mut backend, window, [400., 350.]));
        jwm.move_expose_pointer(&mut backend, drop);
        let monitor = jwm.state.monitor_order[0];
        jwm.unmanage(&mut backend, Some(key), true).unwrap();
        let replacement = add_floating_configure_client(&mut jwm, window, monitor, 0, false);
        assert_ne!(replacement, key);
        jwm.release_expose_press(&mut backend, drop).unwrap();
        assert_eq!(jwm.state.clients[replacement].state.tags, 1);
    }

    #[test]
    fn expose_pages_by_the_published_desktop_grid_without_compacting_stale_slots() {
        let (mut jwm, mut backend, _) = repeat_dispatch_fixture();
        let monitor = jwm.state.monitor_order[0];
        // Nine entries on the full 32:9 desktop form six columns, while
        // computing the stride on the selected 16:9 output would give four.
        jwm.s_w = 3840;
        jwm.s_h = 1080;
        let windows = [
            0x1121, 0x1122, 0x1123, 0x1124, 0x1125, 0x1126, 0x1127, 0x1128, 0x1129,
        ]
        .map(WindowId::from_raw);
        let clients =
            windows.map(|win| add_floating_configure_client(&mut jwm, win, monitor, 0, false));
        open_expose(&mut jwm, &mut backend, &windows, windows[0]);
        jwm.state.clients[clients[2]].state.is_hidden = true;
        // A root resize alone does not change the existing six-column grid.
        jwm.s_w = 1920;
        jwm.page_expose_selection(&mut backend, 1);
        assert_eq!(backend.expose_selected, Some(windows[6]));
        jwm.page_expose_selection(&mut backend, -1);
        assert_eq!(backend.expose_selected, Some(windows[0]));

        jwm.state.clients[clients[6]].state.tags = 0;
        jwm.page_expose_selection(&mut backend, 1);
        assert_eq!(
            backend.expose_selected,
            Some(windows[0]),
            "the target is stale"
        );
        jwm.state.clients[clients[0]].state.is_dock = true;
        backend.compositor_expose_select(None);
        jwm.page_expose_selection(&mut backend, -1);
        assert_eq!(backend.expose_selected, Some(windows[1]));
    }

    #[test]
    fn expose_page_stride_uses_the_framebuffer_at_each_grid_build() {
        let (mut jwm, mut backend, _) = repeat_dispatch_fixture();
        let monitor = jwm.state.monitor_order[0];
        let windows = [0x1151, 0x1152, 0x1153, 0x1154, 0x1155, 0x1156].map(WindowId::from_raw);
        for window in windows {
            add_floating_configure_client(&mut jwm, window, monitor, 0, false);
        }
        jwm.s_w = 1920;
        jwm.s_h = 1080;
        // Six cells on a square framebuffer form three columns, even with
        // the old 16:9 startup geometry still recorded by policy.
        backend.expose_size = Some((1080, 1080));
        open_expose(&mut jwm, &mut backend, &windows, windows[0]);
        backend.expose_size = Some((720, 1440));
        jwm.page_expose_selection(&mut backend, 1);
        assert_eq!(backend.expose_selected, Some(windows[3]));

        // A close publishes five cells on the new portrait framebuffer.
        jwm.close_expose_highlighted(&mut backend).unwrap();
        jwm.jump_expose_selection_edge(&mut backend, false);
        jwm.page_expose_selection(&mut backend, 1);
        assert_eq!(backend.expose_selected, Some(windows[2]));
    }

    #[test]
    fn expose_edges_and_close_keep_published_order_through_restack_and_delayed_close() {
        let (mut jwm, mut backend, _) = repeat_dispatch_fixture();
        let monitor = jwm.state.monitor_order[0];
        let [first, middle, last, late] = [0x1131, 0x1132, 0x1133, 0x1134].map(WindowId::from_raw);
        let windows = [first, middle, last];
        for window in windows {
            add_floating_configure_client(&mut jwm, window, monitor, 0, false);
        }
        open_expose(&mut jwm, &mut backend, &windows, middle);
        add_floating_configure_client(&mut jwm, late, monitor, 0, false);
        jwm.state.monitor_clients[monitor].reverse();
        jwm.jump_expose_selection_edge(&mut backend, true);
        assert_eq!(backend.expose_selected, Some(last));
        jwm.close_expose_highlighted(&mut backend).unwrap();
        assert_eq!(backend.expose_windows, [first, middle]);
        assert_eq!(backend.expose_selected, Some(middle));
        assert!(
            jwm.wintoclient(last).is_some(),
            "the close is still pending"
        );
        jwm.jump_expose_selection_edge(&mut backend, false);
        assert_eq!(backend.expose_selected, Some(first));
        jwm.jump_expose_selection_edge(&mut backend, true);
        assert_eq!(backend.expose_selected, Some(middle));
    }

    #[test]
    fn expose_confirmation_and_close_ignore_windows_retagged_during_the_gesture() {
        use crate::jwm::features::expose_plan;
        let (mut jwm, mut backend, _) = repeat_dispatch_fixture();
        let monitor = jwm.state.monitor_order[0];
        let windows = [0x1141, 0x1142].map(WindowId::from_raw);
        let [focused, stale] =
            windows.map(|win| add_floating_configure_client(&mut jwm, win, monitor, 0, false));
        jwm.focus(&mut backend, Some(focused)).unwrap();
        open_expose(&mut jwm, &mut backend, &windows, windows[1]);
        jwm.state.clients[stale].state.tags = 0;
        assert_eq!(jwm.live_expose_client(windows[1]), None);
        jwm.close_expose_highlighted(&mut backend).unwrap();
        assert!(backend.window_ops.closed.lock().unwrap().is_empty());
        jwm.apply_expose_action(&mut backend, expose_plan::plan_click(Some(windows[1])))
            .unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(focused));
        assert!(!jwm.features.expose_active);
    }

    #[test]
    fn expose_does_not_close_or_focus_a_replacement_from_a_stale_cell() {
        use crate::jwm::features::expose_plan;

        let (mut jwm, mut backend, _) = repeat_dispatch_fixture();
        let monitor = jwm.state.monitor_order[0];
        let target = WindowId::from_raw(0x7f27);
        let survivor = WindowId::from_raw(0x7f28);
        let original = add_floating_configure_client(&mut jwm, target, monitor, 0, false);
        add_floating_configure_client(&mut jwm, survivor, monitor, 0, false);
        open_expose(&mut jwm, &mut backend, &[target, survivor], target);

        jwm.unmanage(&mut backend, Some(original), true).unwrap();
        let replacement = add_floating_configure_client(&mut jwm, target, monitor, 0, false);
        assert_ne!(replacement, original);
        assert_eq!(jwm.wintoclient(target), Some(replacement));
        let previous_focus = jwm.get_selected_client_key();
        assert_ne!(previous_focus, Some(replacement));

        jwm.close_expose_highlighted(&mut backend).unwrap();
        jwm.close_expose_clicked(&mut backend, Some(target))
            .unwrap();
        assert!(backend.window_ops.closed.lock().unwrap().is_empty());
        assert!(jwm.features.expose_active);

        jwm.apply_expose_action(&mut backend, expose_plan::plan_click(Some(target)))
            .unwrap();
        assert!(!jwm.features.expose_active);
        assert!(jwm.features.expose_client_keys.clients.is_empty());
        assert!(jwm.features.expose_client_keys.order.is_empty());
        assert_eq!(jwm.get_selected_client_key(), previous_focus);

        open_expose(&mut jwm, &mut backend, &[target, survivor], target);
        jwm.apply_expose_action(&mut backend, expose_plan::plan_click(Some(target)))
            .unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(replacement));
    }

    #[test]
    fn delete_with_expose_up_closes_the_highlighted_cell_and_rebuilds_the_grid() {
        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let closing = WindowId::from_raw(0x7f20);
        let survivor = WindowId::from_raw(0x7f21);
        add_floating_configure_client(&mut jwm, closing, monitor, 0, false);
        add_floating_configure_client(&mut jwm, survivor, monitor, 0, false);
        open_expose(&mut jwm, &mut backend, &[closing, survivor], closing);

        jwm.close_expose_highlighted(&mut backend).unwrap();

        // The close is the one killclient sends: window_ops().close_window
        // on the highlighted cell's live window.
        assert_eq!(
            backend
                .window_ops
                .closed
                .lock()
                .expect("closed windows lock")
                .as_slice(),
            &[closing]
        );
        // The grid rebuilt in place from the survivors in their old order,
        // the next entry slid under the highlight, and the gesture, grabs
        // and all, is still up.
        assert!(jwm.features.expose_active);
        assert_eq!(backend.expose_windows, &[survivor]);
        assert_eq!(backend.expose_selected, Some(survivor));
    }

    #[test]
    fn holding_expose_delete_or_backspace_closes_only_one_window() {
        for key in [keys::KEY_Delete, keys::KEY_BackSpace] {
            let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
            let monitor = jwm.state.monitor_order[0];
            let first = WindowId::from_raw(0x7f29);
            let second = WindowId::from_raw(0x7f2a);
            add_floating_configure_client(&mut jwm, first, monitor, 0, false);
            add_floating_configure_client(&mut jwm, second, monitor, 0, false);
            open_expose(&mut jwm, &mut backend, &[first, second], first);

            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::empty(), false);
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::empty(), true);
            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::empty(), true);

            assert_eq!(
                backend.window_ops.closed.lock().unwrap().as_slice(),
                &[first]
            );
            assert!(jwm.features.expose_active);
            assert_eq!(backend.expose_selected, Some(second));

            dispatch_shell_test_key(&mut jwm, &mut backend, &input, key, Mods::empty(), false);
            assert_eq!(
                backend.window_ops.closed.lock().unwrap().as_slice(),
                &[first, second]
            );
            assert!(!jwm.features.expose_active);
        }
    }

    #[test]
    fn closing_the_expose_tail_clamps_the_highlight_onto_the_new_tail() {
        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let survivor = WindowId::from_raw(0x7f22);
        let closing = WindowId::from_raw(0x7f23);
        add_floating_configure_client(&mut jwm, survivor, monitor, 0, false);
        add_floating_configure_client(&mut jwm, closing, monitor, 0, false);
        open_expose(&mut jwm, &mut backend, &[survivor, closing], closing);

        jwm.close_expose_highlighted(&mut backend).unwrap();

        assert_eq!(
            backend
                .window_ops
                .closed
                .lock()
                .expect("closed windows lock")
                .as_slice(),
            &[closing]
        );
        assert!(jwm.features.expose_active);
        assert_eq!(backend.expose_windows, &[survivor]);
        assert_eq!(backend.expose_selected, Some(survivor));
    }

    #[test]
    fn closing_the_last_expose_cell_ends_the_gesture() {
        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let window = WindowId::from_raw(0x7f24);
        add_floating_configure_client(&mut jwm, window, monitor, 0, false);
        open_expose(&mut jwm, &mut backend, &[window], window);

        jwm.close_expose_highlighted(&mut backend).unwrap();

        assert_eq!(
            backend
                .window_ops
                .closed
                .lock()
                .expect("closed windows lock")
                .as_slice(),
            &[window]
        );
        // The enter path refuses an empty grid, so the overlay never sits
        // open over one either: the gesture is over, and with
        // `expose_active` cleared no later key can commit the window just
        // closed (expose has no modifier-release commit to guard — its
        // commit is Return, and the branch is gated on the flag).
        assert!(!jwm.features.expose_active);
        assert!(backend.expose_windows.is_empty());
        assert_eq!(backend.expose_selected, None);
    }

    #[test]
    fn a_highlight_that_names_no_live_window_closes_nothing_in_expose() {
        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let live = WindowId::from_raw(0x7f25);
        add_floating_configure_client(&mut jwm, live, monitor, 0, false);
        // The compositor's grid can still show a cell for a window that died
        // mid-expose; a Delete on it has nothing honest to close or re-clamp,
        // so the gesture and the grid stay exactly as they were.
        let dead = WindowId::from_raw(0x7f26);
        open_expose(&mut jwm, &mut backend, &[live, dead], dead);

        jwm.close_expose_highlighted(&mut backend).unwrap();

        assert!(
            backend
                .window_ops
                .closed
                .lock()
                .expect("closed windows lock")
                .is_empty(),
            "no live client, no close request"
        );
        assert!(jwm.features.expose_active);
        assert_eq!(backend.expose_windows, &[live, dead]);
    }

    #[test]
    fn a_wheel_over_an_inactive_tiled_tab_does_not_move_focus() {
        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.sel_mon.unwrap();
        let first =
            add_floating_configure_client(&mut jwm, WindowId::from_raw(0x7f34), monitor, 0, false);
        let second =
            add_floating_configure_client(&mut jwm, WindowId::from_raw(0x7f35), monitor, 0, false);
        for client in [first, second] {
            jwm.state.clients[client].state.is_floating = false;
        }
        jwm.focus(&mut backend, Some(first)).unwrap();
        let group = jwm.tab_group_clients(monitor);
        let slot = group.iter().position(|key| *key == second).unwrap();
        let [x, y, w, h] = jwm.monitor_tab_bar(monitor, group.len()).unwrap();
        jwm.last_mouse_root = (
            f64::from(x + w * (slot as f32 + 0.5) / group.len() as f32),
            f64::from(y + h * 0.5),
        );
        assert_eq!(
            jwm.window_tab_at(jwm.last_mouse_root.0, jwm.last_mouse_root.1),
            Some(second)
        );
        let background = HitTarget::Background { output: None };
        for button in 4..=7 {
            jwm.on_button_press_internal(&mut backend, background, 0, button, 0)
                .unwrap();
            assert_eq!(jwm.get_selected_client_key(), Some(first));
            assert!(jwm.tab_drag.is_none());
        }
        jwm.on_button_press_internal(&mut backend, background, 0, 1, 0)
            .unwrap();
        assert_eq!(jwm.get_selected_client_key(), Some(second));
        assert!(jwm.tab_drag.is_some());
    }

    #[test]
    fn middle_click_closes_the_clicked_expose_cell_and_rebuilds_the_grid() {
        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let before = WindowId::from_raw(0x7f30);
        let clicked = WindowId::from_raw(0x7f31);
        let highlighted = WindowId::from_raw(0x7f32);
        add_floating_configure_client(&mut jwm, before, monitor, 0, false);
        add_floating_configure_client(&mut jwm, clicked, monitor, 0, false);
        add_floating_configure_client(&mut jwm, highlighted, monitor, 0, false);
        // The highlight sits on a different cell than the click: browser-tab
        // semantics close the clicked one, not the highlighted one.
        open_expose(
            &mut jwm,
            &mut backend,
            &[before, clicked, highlighted],
            highlighted,
        );
        backend.expose_click_hit = Some(clicked);

        jwm.on_button_press_internal(
            &mut backend,
            HitTarget::Background { output: None },
            0,
            MouseButton::Middle.to_u8(),
            0,
        )
        .unwrap();

        // The close is the one killclient sends, on the clicked cell's
        // window — the highlighted one stays open.
        assert_eq!(
            backend
                .window_ops
                .closed
                .lock()
                .expect("closed windows lock")
                .as_slice(),
            &[clicked]
        );
        // The grid rebuilt in place from the survivors in their old order
        // and the gesture, grabs and all, is still up; the highlight landed
        // on the survivor that slid into the clicked slot (index 1).
        assert!(jwm.features.expose_active);
        assert_eq!(backend.expose_windows, &[before, highlighted]);
        assert_eq!(backend.expose_selected, Some(highlighted));
    }

    #[test]
    fn middle_click_on_expose_empty_space_closes_nothing_and_stays_up() {
        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let monitor = jwm.state.monitor_order[0];
        let window = WindowId::from_raw(0x7f33);
        add_floating_configure_client(&mut jwm, window, monitor, 0, false);
        open_expose(&mut jwm, &mut backend, &[window], window);
        // A middle click never commits the gesture, so missing every cell is
        // a plain no-op — unlike the other buttons, whose miss exits.
        backend.expose_click_hit = None;

        jwm.on_button_press_internal(
            &mut backend,
            HitTarget::Background { output: None },
            0,
            MouseButton::Middle.to_u8(),
            0,
        )
        .unwrap();

        assert!(
            backend
                .window_ops
                .closed
                .lock()
                .expect("closed windows lock")
                .is_empty(),
            "a middle click on empty space has nothing to close"
        );
        assert!(jwm.features.expose_active);
        assert_eq!(backend.expose_windows, &[window]);
        assert_eq!(backend.expose_selected, Some(window));
    }

    /// The expose pointer branch classifies buttons through
    /// [`expose_plan::expose_press`]: middle closes the pointed cell, the
    /// vertical wheel browses Up/Down, the horizontal wheel browses
    /// Left/Right (tags-overview twin), and every other button still commits
    /// through `plan_click`. The haystack is the shipped source; needles are
    /// built at runtime so this test cannot match its own.
    #[test]
    fn expose_pointer_routes_close_browse_and_commit() {
        const SOURCE: &str = include_str!("input_handler.rs");
        let compact: String = SOURCE.chars().filter(|c| !c.is_whitespace()).collect();

        let press = compact
            .split_once(concat!("fnon_button_press", "_internal("))
            .expect("the button-press handler")
            .1;
        let branch = press
            .split_once(concat!("ifself.features.expose", "_active{"))
            .expect("the expose pointer branch")
            .1
            .split_once(concat!("letpress=toast", "_press("))
            .expect("the end of the expose pointer branch")
            .0;
        assert!(
            branch.contains(concat!("expose_plan::expose", "_press(detail_btn)")),
            "the expose pointer branch must classify buttons through expose_press"
        );
        assert!(
            branch.contains(concat!("expose_plan::ExposePress::Close=>{")),
            "middle must still close the pointed cell"
        );
        assert!(
            branch.contains(concat!(
                "returnself.close_expose",
                "_clicked(backend,hit).map(|()|PointerPressDisposition::Consumed);"
            )),
            "Close must call the click-close helper"
        );
        assert!(
            branch.contains(concat!("expose_plan::ExposePress::Browse(dir)=>{")),
            "the vertical wheel must browse"
        );
        assert!(
            branch.contains("compositor_expose_move(dir)"),
            "Browse must move the expose highlight"
        );
        assert!(
            branch.contains(concat!(
                "expose_plan::ExposePress::Inert=>returnOk(PointerPressDisposition::Consumed),"
            )),
            "Inert presses must still short-circuit"
        );
        assert!(
            branch.contains(concat!(
                "apply_expose_action(backend,expose_plan::plan",
                "_click(hit))"
            )),
            "Commit must still fall through to plan_click"
        );

        // The click-close helper resolves the clicked window to its grid
        // index, a miss is a no-op, and the close itself rides the shared
        // execution with the keyboard path.
        let helper = compact
            .split_once(concat!("fnclose_expose", "_clicked("))
            .expect("the expose click-close helper")
            .1
            .split_once(concat!("fnapply_expose", "_close("))
            .expect("the end of the expose click-close helper")
            .0;
        assert!(helper.contains(concat!("letSome(hit)=hitelse{returnOk(());}")));
        assert!(helper.contains(concat!("expose_plan::grid", "_index(&candidates,hit)")));
        assert!(helper.contains(concat!("expose_plan::plan", "_close_at(candidates,index)")));
        assert!(helper.contains(concat!("self.apply_expose", "_close(backend,action)")));
    }

    /// Screenshot / recording middle-click must cycle the capture target
    /// (twin of Tab); right-click keeps cancel. Needles are built at
    /// runtime so this cannot match its own source.
    #[test]
    fn middle_click_cycles_capture_target_instead_of_cancelling() {
        const SOURCE: &str = include_str!("input_handler.rs");
        let compact: String = SOURCE.chars().filter(|c| !c.is_whitespace()).collect();

        let press = compact
            .split_once(concat!("fnon_button_press", "_internal("))
            .expect("the button-press handler")
            .1;

        let recording = press
            .split_once("ifself.features.recording.selecting_region{")
            .expect("the recording select branch")
            .1
            .split_once("ifself.features.screenshot.active{")
            .expect("the end of the recording select branch")
            .0;
        assert!(
            recording.contains("MouseButton::Middle")
                && recording.contains(&format!("{}(", "cycle_recording_capture_target")),
            "recording middle-click must cycle like Tab"
        );
        assert!(
            recording.contains(&format!("{}(", "cancel_recording_region_interaction")),
            "recording non-middle still cancels"
        );

        let screenshot = press
            .split_once("ifself.features.screenshot.active{")
            .expect("the screenshot select branch")
            .1
            .split_once("ifself.features.expose_active{")
            .expect("the end of the screenshot select branch")
            .0;
        assert!(
            screenshot.contains("MouseButton::Middle")
                && screenshot.contains(&format!("{}(", "cycle_screenshot_capture_target")),
            "screenshot middle-click must cycle like Tab"
        );
        assert!(
            screenshot.contains(&format!("{}(", "cancel_screenshot_select")),
            "screenshot right-click still cancels"
        );
        // Middle must not share the cancel call in its arm body.
        let mid = screenshot
            .find("MouseButton::Middle")
            .expect("screenshot Middle arm");
        let mid_arm = &screenshot[mid..];
        let mid_end = mid_arm
            .find("}else{")
            .expect("screenshot Middle arm ends before the cancel else");
        assert!(
            !mid_arm[..mid_end].contains("cancel_screenshot_select"),
            "screenshot middle-click must not cancel"
        );
    }

    /// The expose Delete/BackSpace branch must close through the same call
    /// killclient uses — `window_ops().close_window`, graceful with its
    /// forced fallback — never a window-killing call of its own; the grid
    /// rebuild must ride the same entry-set rebuild that entering expose
    /// uses (the compositors rebuild the thumbnails' label textures with
    /// it); and closing down to an empty grid must end the gesture through
    /// the shared exit sequence. The haystack is the shipped source, and the
    /// needles are built at runtime so this test cannot match its own.
    #[test]
    fn expose_delete_routes_through_the_same_close_path_as_killclient() {
        const SOURCE: &str = include_str!("input_handler.rs");
        let compact: String = SOURCE.chars().filter(|c| !c.is_whitespace()).collect();

        let branch = compact
            .split_once(concat!("ifself.features.expose", "_active{"))
            .expect("the expose key branch")
            .1
            .split_once(concat!("ifself.features.annotation", "_active{"))
            .expect("the end of the expose key branch")
            .0;
        let routing = concat!(
            "keysym==keys::KEY_Delete||keysym==keys::KEY_BackSpace{returnself.close_expose",
            "_highlighted(backend);}"
        );
        assert!(
            branch.contains(routing),
            "the expose key branch must route Delete/BackSpace to the close helper"
        );

        let helper = compact
            .split_once(concat!("fnclose_expose", "_highlighted("))
            .expect("the expose close helper")
            .1
            .split_once("fnhandle_notification_center_key")
            .expect("the end of the expose close helper")
            .0;
        // The highlighted cell — not the focused window — decides what closes.
        assert!(helper.contains(concat!("compositor_expose", "_selected()")));
        // The close is the one killclient sends…
        assert!(helper.contains(concat!("window_ops().close", "_window(client.win)")));
        // …and no new window-killing call appeared for it.
        assert!(
            !helper.contains("kill_client("),
            "expose grew its own window-killing call"
        );
        // The grid rebuilds in place through the same entry-set rebuild that
        // entered expose, and the highlight slides onto the planned survivor.
        assert!(helper.contains(concat!("compositor_set_expose_mode(true,", "survivors)")));
        assert!(helper.contains(concat!("compositor_expose_select(select", "_id)")));
        // Close-to-empty ends the gesture through the shared exit sequence.
        assert!(helper.contains(concat!(
            "apply_expose_action(backend,expose_plan::plan",
            "_escape())"
        )));
    }

    /// Switcher Page Up/Down must page through `page_selection` (Home/End twin).
    #[test]
    fn switcher_page_keys_route_through_page_selection() {
        const SOURCE: &str = include_str!("input_handler.rs");
        let compact: String = SOURCE.chars().filter(|c| !c.is_whitespace()).collect();
        let branch = compact
            .split_once("fnhandle_window_switcher_key(")
            .expect("switcher key helper")
            .1
            .split_once("fnclose_window_switcher_row(")
            .expect("end of switcher key helper")
            .0;
        assert!(
            branch.contains("keys::KEY_Page_Up=>{ifself.features.system_ui.page_selection(-1)"),
            "Page Up must call page_selection(-1)"
        );
        assert!(
            branch.contains("keys::KEY_Page_Down=>{ifself.features.system_ui.page_selection(1)"),
            "Page Down must call page_selection(1)"
        );
    }

    /// Expose Home/End must jump via `jump_expose_selection_edge` / `grid_edge`.
    #[test]
    fn expose_home_end_route_through_edge_jump() {
        const SOURCE: &str = include_str!("input_handler.rs");
        let compact: String = SOURCE.chars().filter(|c| !c.is_whitespace()).collect();
        let branch = compact
            .split_once(concat!("ifself.features.expose", "_active{"))
            .expect("the expose key branch")
            .1
            .split_once(concat!("ifself.features.annotation", "_active{"))
            .expect("the end of the expose key branch")
            .0;
        assert!(
            branch.contains(concat!(
                "keysym==keys::KEY_Home||keysym==keys::KEY_End{",
                "self.jump_expose_selection_edge(backend,keysym==keys::KEY_End);"
            )),
            "expose Home/End must call jump_expose_selection_edge"
        );
    }

    /// Overview cube Home/End/Page/wheel must jump or page the prism selection.
    #[test]
    fn overview_home_end_page_and_wheel_route_through_helpers() {
        const SOURCE: &str = include_str!("input_handler.rs");
        let compact: String = SOURCE.chars().filter(|c| !c.is_whitespace()).collect();
        let branch = compact
            .split_once("ifself.features.overview.active{")
            .expect("the overview key branch")
            .1
            .split_once("//Chordstatemachine")
            .expect("the end of the overview key branch")
            .0;
        assert!(
            branch.contains("jump_overview_edge(backend,false)")
                && branch.contains("jump_overview_edge(backend,true)"),
            "overview Home/End must call jump_overview_edge"
        );
        assert!(
            branch.contains("page_overview(backend,-1)")
                && branch.contains("page_overview(backend,1)"),
            "overview Page Up/Down must call page_overview"
        );
        let press = compact
            .split_once("fnon_button_press(")
            .expect("on_button_press")
            .1;
        assert!(
            press.contains("ifself.features.overview.active{")
                && press.contains("cycle_overview(backend,&WMArgEnum::Int(-1))")
                && press.contains("cycle_overview(backend,&WMArgEnum::Int(1))"),
            "overview wheel must cycle faces"
        );
    }

    /// The slider paths used to shell out to the session's tools — plus a
    /// read-back — for every motion event of a drag. They queue the level on
    /// the controls worker now, and the worker folds the storm. The haystack
    /// is the control-center input region alone, and the needles are built
    /// at runtime so this test cannot match its own source.
    #[test]
    fn control_center_input_queues_instead_of_shelling_out() {
        const SOURCE: &str = include_str!("input_handler.rs");
        let region = SOURCE
            .split_once("fn handle_control_center_key")
            .expect("handle_control_center_key")
            .1
            .split_once("fn dismiss_system_ui_from_pointer")
            .expect("the end of the control-center input region")
            .0;
        for primitive in [
            "volume_adjust",
            "volume_set",
            "volume_toggle_mute",
            "volume_state",
            "brightness_adjust",
            "brightness_set",
            "brightness_percent",
        ] {
            let needle = format!("system_controls::{primitive}(");
            assert!(
                !region.contains(&needle),
                "control-center input regained a blocking tool call: {needle}"
            );
        }
        for helper in ["queue_volume_request", "queue_brightness_request"] {
            let needle = format!("self.{helper}(");
            assert!(
                region.contains(&needle),
                "a slider path no longer queues on the controls worker ({needle})"
            );
        }
    }

    /// The radio rows used to run `nmcli`/`bluetoothctl` — up to the 10 s
    /// query timeout behind a wedged bus — on the event thread, freezing the
    /// whole session. They queue a `start_radio_set` worker now, like every
    /// other connectivity action. The haystack is the shipped source alone
    /// (the test modules are cut away), and the needles are built at runtime
    /// so this test cannot match its own source.
    #[test]
    fn radio_rows_never_set_the_radio_on_the_event_thread() {
        const SOURCE: &str = include_str!("input_handler.rs");
        let shipped = SOURCE
            .split_once("#[cfg(test)]")
            .expect("the first test module")
            .0;
        for primitive in ["set_wifi", "set_bluetooth"] {
            let needle = format!("{primitive}(");
            assert!(
                !shipped.contains(&needle),
                "input handling regained a synchronous radio set: {needle}"
            );
        }
        let region = SOURCE
            .split_once("fn handle_control_center_key")
            .expect("handle_control_center_key")
            .1
            .split_once("fn dismiss_system_ui_from_pointer")
            .expect("the end of the control-center input region")
            .0;
        let helper = format!("self.{}(", "request_radio_set");
        assert!(
            region.contains(&helper),
            "the radio rows no longer queue the flip on the connectivity worker ({helper})"
        );
    }

    /// Every key-bound toggle confirms the flip on screen. The OSD is the
    /// right surface — never a toast: toasts are DND-gated, so a "Do Not
    /// Disturb On" toast would be swallowed by the very state it announces.
    #[test]
    fn toggle_confirmations_raise_the_osd_and_never_a_toast() {
        use crate::backend::api::OsdKind;
        use crate::jwm::types::WMArgEnum;

        let mut backend = ConfigureReplyBackend::new();
        let osd_log = std::sync::Arc::clone(&backend.osd_log);
        let toast_log = std::sync::Arc::clone(&backend.toast_log);
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();

        jwm.toggle_dnd(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(jwm.do_not_disturb);
        jwm.toggle_dnd(&mut backend, &WMArgEnum::Int(0)).unwrap();
        assert!(!jwm.do_not_disturb);
        jwm.toggle_night_light(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        let night_light = jwm.night_light_active();
        jwm.toggle_idle_inhibit(&mut backend, &WMArgEnum::Int(0))
            .unwrap();
        assert!(jwm.idle_inhibited);

        assert_eq!(
            osd_log.lock().expect("osd log lock").as_slice(),
            &[
                (OsdKind::DoNotDisturb(true), 0),
                (OsdKind::DoNotDisturb(false), 0),
                (OsdKind::NightLight(night_light), 0),
                (OsdKind::Caffeine(true), 0),
            ]
        );
        assert!(
            toast_log.lock().expect("toast log lock").is_empty(),
            "a toggle confirmation must not be a DND-gated toast"
        );
    }

    /// The pickers' `d` removes a bond or a saved profile — seconds behind a
    /// possibly wedged bus — so like every other connectivity action it goes
    /// through the workers, never a child process on the event thread. The
    /// haystack is the shipped source alone (the test modules are cut away)
    /// and the needles are built at runtime, so this test cannot match its
    /// own source.
    #[test]
    fn picker_forget_keys_submit_workers_and_never_spawn() {
        const SOURCE: &str = include_str!("input_handler.rs");
        let shipped = SOURCE
            .split_once("#[cfg(test)]")
            .expect("the first test module")
            .0;
        for needle in [
            format!("{}{}", "Command", "::new"),
            format!("{}{}", "std::process", "::Command"),
            format!("{}{}", "connectivity", "_output("),
        ] {
            assert!(
                !shipped.contains(&needle),
                "input handling regained an event-thread spawn: {needle}"
            );
        }
        // Each handler's `d` branch routes to its forget helper...
        let wifi = SOURCE
            .split_once("fn handle_wifi_picker_key")
            .expect("handle_wifi_picker_key")
            .1
            .split_once("fn forget_selected_wifi")
            .expect("handle_wifi_picker_key is no longer followed by forget_selected_wifi")
            .0;
        let key = format!("keys::KEY_{}", "d");
        assert!(
            wifi.contains(&key),
            "the Wi-Fi picker no longer routes {key} to the forget"
        );
        // ...and each helper starts its worker: the profile delete for
        // Wi-Fi, the device-action slot carrying `remove` for Bluetooth.
        let wifi_forget = SOURCE
            .split_once("fn forget_selected_wifi")
            .expect("forget_selected_wifi")
            .1
            .split_once("fn handle_bluetooth_picker_key")
            .expect("forget_selected_wifi is no longer followed by handle_bluetooth_picker_key")
            .0;
        for needle in [
            format!("connectivity::{}(", "start_forget_profile"),
            format!(
                "self.features.{} = Some(self.track_background_job(job))",
                "wifi_forget"
            ),
        ] {
            assert!(
                wifi_forget.contains(&needle),
                "the Wi-Fi forget no longer queues the worker ({needle})"
            );
        }
        let bluetooth_forget = SOURCE
            .split_once("fn forget_selected_bluetooth")
            .expect("forget_selected_bluetooth")
            .1
            .split_once("fn activate_launcher_selection")
            .expect(
                "forget_selected_bluetooth is no longer followed by activate_launcher_selection",
            )
            .0;
        let action = format!("connectivity::{}(", "start_device_action");
        assert!(
            bluetooth_forget.contains(&action),
            "the Bluetooth forget no longer rides the device-action worker ({action})"
        );
        let remove = format!("{:?}", "remove");
        assert!(
            bluetooth_forget.contains(&remove),
            "the Bluetooth forget no longer asks bluetoothctl for {remove}"
        );
    }

    /// A finished profile delete is adopted by the connectivity poll: the
    /// picker's status line says so, success and failure alike. The fake
    /// jobs' closures are pure — no nmcli — so only the adoption path is
    /// under test; the delete itself is pinned by source scan above.
    #[test]
    fn wifi_rescan_coalesces_a_running_job_and_retries_a_refused_worker() {
        use crate::jwm::features::connectivity::{BackgroundJob, job_in_flight};
        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.features.system_ui = crate::jwm::features::SystemUiState::wifi_picker("");
        let (release, wait) = std::sync::mpsc::channel::<()>();
        jwm.features.wifi_scan = Some(BackgroundJob::spawn(move || {
            // No nmcli, no external command: just a bounded in-memory job.
            let _ = wait.recv_timeout(std::time::Duration::from_secs(5));
            Vec::new()
        }));
        for _ in 0..20 {
            jwm.request_wifi_rescan_with(|| panic!("an active scan must suppress another start"));
        }
        assert!(job_in_flight(jwm.features.wifi_scan.as_ref()));
        release.send(()).unwrap();
        jwm.features.wifi_scan = Some(BackgroundJob::refused());
        let mut attempts = 0;
        jwm.request_wifi_rescan_with(|| {
            attempts += 1;
            Some(BackgroundJob::refused())
        });
        assert_eq!(
            attempts, 1,
            "a refused worker cannot hold the rescan gate shut"
        );
        jwm.features.wifi_scan = None;
        jwm.request_wifi_rescan_with(|| None);
        assert!(
            jwm.features
                .system_ui
                .overlay_parts()
                .items
                .iter()
                .any(|row| row.contains("nmcli is not available"))
        );
    }

    #[test]
    fn wifi_password_keyboard_owns_shortcuts_and_cancels_back_to_the_selection() {
        use crate::jwm::features::{SystemUiState, connectivity};
        let (mut jwm, mut backend, input) = repeat_dispatch_fixture();
        jwm.features.system_ui = SystemUiState::wifi_picker("");
        jwm.features
            .system_ui
            .set_wifi_networks(&connectivity::parse_networks(
                ":Guest:95:\n:Studio:90:WPA2\n",
            ));
        jwm.features.system_ui_return_to_hub = true;
        let mut press = |jwm: &mut Jwm, key, mods, repeat| {
            dispatch_shell_test_key(jwm, &mut backend, &input, key, mods, repeat);
        };
        let none = Mods::empty();
        press(&mut jwm, keys::KEY_Down, none, false);
        press(&mut jwm, keys::KEY_KP_Enter, none, false);
        assert!(jwm.features.system_ui.is_prompting_wifi_passphrase());
        press(&mut jwm, keys::KEY_KP_Enter, none, true);
        assert!(jwm.features.system_ui.overlay_parts().items.is_empty());
        press(&mut jwm, keys::KEY_Return, none, false);
        assert!(jwm.features.system_ui.is_prompting_wifi_passphrase());
        assert!(!jwm.features.system_ui.overlay_parts().items.is_empty());
        assert!(jwm.features.wifi_connect.is_none());
        press(&mut jwm, keys::KEY_x, none, false);
        press(&mut jwm, keys::KEY_u, Mods::CONTROL, false);
        assert_eq!(
            jwm.features.system_ui.overlay_parts().query.as_deref(),
            Some("")
        );
        for (key, mods) in [
            (keys::KEY_r, none),
            (keys::KEY_d, Mods::CAPS),
            (keys::KEY_2, Mods::SHIFT),
            (keys::KEY_space, none),
            (keys::KEY_v, Mods::CONTROL),
            (keys::KEY_x, none),
            (keys::KEY_BackSpace, none),
            (keys::KEY_Home, none),
            (keys::KEY_Up, none),
        ] {
            press(&mut jwm, key, mods, false);
        }
        assert!(jwm.features.wifi_scan.is_none() && jwm.features.wifi_forget.is_none());
        let parts = jwm.features.system_ui.overlay_parts();
        assert_eq!(parts.query.as_deref(), Some("••••"));
        assert!(parts.items.is_empty());
        assert_eq!(
            jwm.features.system_ui.take_wifi_passphrase().as_deref(),
            Some("rD@ ")
        );
        press(&mut jwm, keys::KEY_Return, none, false);
        press(&mut jwm, keys::KEY_x, none, false);
        press(&mut jwm, keys::KEY_Escape, none, false);
        assert_eq!(
            jwm.features.system_ui.selected_wifi(),
            Some(("Studio".into(), true))
        );
        assert!(!jwm.features.system_ui.is_prompting());
        assert_eq!(jwm.features.system_ui.overlay_parts().query, None);
        assert!(jwm.features.system_ui_return_to_hub);
    }

    #[test]
    fn wifi_poll_consumes_a_finished_scan_without_retargeting_the_prompt() {
        use crate::jwm::features::connectivity::{BackgroundJob, WifiNetwork};
        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        let network = |ssid: &str| WifiNetwork {
            ssid: ssid.into(),
            signal: 80,
            security: "WPA2".into(),
            in_use: false,
        };
        jwm.features.system_ui = crate::jwm::features::SystemUiState::wifi_picker("");
        jwm.features
            .system_ui
            .set_wifi_networks(&[network("Alpha")]);
        jwm.features.system_ui.prompt_wifi_passphrase();
        for ch in "dummy-secret".chars() {
            jwm.features.system_ui.push_char(ch);
        }
        let beta = network("Beta");
        let notifier = crate::backend::update_notifier::AsyncUpdateNotifier::new().unwrap();
        jwm.features.wifi_scan =
            Some(BackgroundJob::spawn(move || vec![beta]).with_notifier(Some(notifier.clone())));
        let mut ready = false;
        for _ in 0..200 {
            if notifier.drain().unwrap() > 0 {
                ready = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(ready, "the pure scan stub must publish its value");
        jwm.poll_wifi_jobs(&mut backend);
        assert!(
            jwm.features.wifi_scan.is_none(),
            "the completed result must not be requeued"
        );
        assert_eq!(
            jwm.features.system_ui.selected_wifi(),
            Some(("Alpha".into(), true))
        );
        assert_eq!(
            jwm.features.system_ui.take_wifi_passphrase().as_deref(),
            Some("dummy-secret")
        );
    }

    #[test]
    fn a_finished_wifi_forget_lands_on_the_picker_status_line() {
        use crate::jwm::features::connectivity;

        let mut backend = ConfigureReplyBackend::new();
        let mut jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        jwm.features.system_ui = crate::jwm::features::SystemUiState::wifi_picker("");

        // Park the fake delete in this handler's own slot and adopt it with
        // one poll. The notifier's wake never precedes publication, so once
        // it fires the outcome is there for the poll to take.
        let adopt = |jwm: &mut Jwm, outcome: Result<String, String>| {
            let notifier = crate::backend::update_notifier::AsyncUpdateNotifier::new().unwrap();
            let job = connectivity::BackgroundJob::spawn(move || outcome)
                .with_notifier(Some(notifier.clone()));
            jwm.features.wifi_forget = Some(job);
            for _ in 0..200 {
                if notifier.drain().expect("notifier drain") > 0 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            jwm.poll_connectivity_job();
        };

        adopt(&mut jwm, Ok("TestNet".to_string()));
        let parts = jwm.features.system_ui.overlay_parts();
        assert!(
            parts.items.iter().any(|row| row.contains("Forgot TestNet")),
            "the finished forget never reached the picker's status line"
        );
        // The honest error surface is the same line: a delete that found no
        // profile says so rather than vanishing.
        adopt(&mut jwm, Err("no saved profile for Ghost".to_string()));
        let parts = jwm.features.system_ui.overlay_parts();
        assert!(
            parts
                .items
                .iter()
                .any(|row| row.contains("no saved profile for Ghost")),
            "the failed forget never reached the status line"
        );
    }

    /// Calendar `End` is the twin of `Home` / `t` (jump to today); Shift+wheel
    /// steps years. Needles are assembled at runtime so this cannot match its
    /// own prose.
    #[test]
    fn calendar_end_and_shift_wheel_year_are_wired() {
        const SOURCE: &str = include_str!("input_handler.rs");
        let shipped = SOURCE
            .split_once("#[cfg(test)]")
            .expect("the first test module")
            .0;
        let compact: String = shipped.chars().filter(|c| !c.is_whitespace()).collect();
        let today = format!(
            "keys::KEY_t|keys::KEY_Home|keys::KEY_End=>({},{},{})",
            0, 0, true
        );
        assert!(
            compact.contains(&today),
            "End must jump to today with Home/t"
        );
        assert!(
            compact.contains("shift_calendar(0,step,false)"),
            "Shift+wheel must step calendar years"
        );
        assert!(
            compact.contains("shift_calendar(step,0,false)"),
            "plain wheel must still step calendar months"
        );
    }
}
