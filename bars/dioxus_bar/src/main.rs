#[cfg(target_os = "linux")]
#[path = "../../../crates/xbar_core/crates/xbar_tauri/src/native_scroll.rs"]
mod native_scroll;

use dioxus::{
    desktop::{
        Config, DesktopContext, LogicalPosition, LogicalSize, WindowBuilder,
        tao::dpi::{PhysicalPosition, PhysicalSize},
        use_window,
    },
    prelude::*,
};
use log::{error, info, warn};
use std::{
    env, io,
    process::{Command, Output, Stdio},
    sync::{Arc, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};

use xbar_core::glass::fallback_rgb;
use xbar_core::logging::init as initialize_logging;
use xbar_core::presentation::{Palette, Rect, Rgba};
use xbar_core::{
    AudioDeviceInfo, BarEffect, BarRuntime, BarSnapshot, DockBridge, DockItemBinding, LayoutId,
    MinimizedWindow, ModelConfig, MonitorGeometry, Percent, PlatformEffectHandler, RuntimeUpdate,
    ShellRoute, SystemDetails, TagId, TagState, TransportRecoveryConfig, UserAction,
};
use xbar_linux_actions::ProcessActionHandler;

const STYLE_CSS: &str = include_str!("../assets/style.css");

fn bar_presentation() -> &'static xbar_core::presentation::PresentationConfig {
    static PRESENTATION: OnceLock<xbar_core::presentation::PresentationConfig> = OnceLock::new();
    PRESENTATION.get_or_init(|| {
        let mut presentation = xbar_core::config::BarConfig::load_default()
            .unwrap_or_else(|error| {
                warn!("falling back to the default bar config: {error}");
                xbar_core::config::BarConfig::default()
            })
            .presentation;
        presentation.apply_desktop_header_profile();
        presentation
    })
}

fn initial_bar_size() -> LogicalSize<f64> {
    let config = bar_presentation();
    let thickness = config.logical_thickness(1.0);
    if config.edge.is_vertical() {
        LogicalSize::new(thickness, 800.0)
    } else {
        LogicalSize::new(800.0, thickness)
    }
}
const TRANSPORT_POLL_INTERVAL: Duration = Duration::from_millis(100);
const TRANSPORT_RETRY_INTERVAL: Duration = Duration::from_secs(2);
/// Startup diagnostics must never delay creation of the actual bar for long.
const STARTUP_DIAGNOSTIC_TIMEOUT: Duration = Duration::from_millis(500);
const DIAGNOSTIC_CHILD_POLL_INTERVAL: Duration = Duration::from_millis(10);

// ===== Nerd Font 图标（与 tauri_react_bar 对齐） =====

const ICON_CPU: &str = "\u{F4BC}";
const ICON_MEM: &str = "\u{F035B}";
const ICON_BAT_FULL: &str = "\u{F0079}";
const ICON_BAT_CHG: &str = "\u{F0084}";
const ICON_VOL_HIGH: &str = "\u{F057E}";
const ICON_VOL_MID: &str = "\u{F0580}";
const ICON_VOL_LOW: &str = "\u{F057F}";
const ICON_VOL_MUTE: &str = "\u{F075F}";
const ICON_BRIGHT: &str = "\u{F00DE}";
const ICON_SHOT: &str = "\u{F0104}";
const ICON_TIME: &str = "\u{F0954}";
const ICON_MON: &str = "\u{F0379}";

fn monitor_icon_glyph(num: i32) -> &'static str {
    match num {
        0 => "\u{F02DA}",
        1 => "\u{F02DB}",
        _ => "?",
    }
}

fn volume_icon(snap: Option<&AudioDeviceInfo>) -> &'static str {
    match snap {
        None => ICON_VOL_MUTE,
        Some(s) if s.is_muted || s.volume <= 0 => ICON_VOL_MUTE,
        Some(s) if s.volume < 34 => ICON_VOL_LOW,
        Some(s) if s.volume < 67 => ICON_VOL_MID,
        Some(_) => ICON_VOL_HIGH,
    }
}

struct RuntimeOwner {
    runtime: BarRuntime,
    dock: DockBridge,
}

struct DockCardView {
    window: MinimizedWindow,
    binding: DockItemBinding,
    slot: Rect,
    visual: Rect,
}

#[derive(Default)]
struct DockView {
    cards: Vec<DockCardView>,
    shelf: Option<Rect>,
    overflow: Option<(Rect, Option<DockItemBinding>, usize)>,
}

impl RuntimeOwner {
    fn new(shared_path: String) -> Self {
        let config = ModelConfig {
            initial_theme: xbar_core::config::BarConfig::load_default()
                .unwrap_or_default()
                .theme,
            show_seconds: true,
            ..ModelConfig::default()
        };
        let runtime = if shared_path.is_empty() {
            BarRuntime::new(config)
        } else {
            let recovery = TransportRecoveryConfig::new(shared_path, TRANSPORT_RETRY_INTERVAL)
                .expect("static transport recovery config is valid");
            BarRuntime::with_managed_transport(config, recovery)
        }
        .expect("dioxus bar model configuration is valid");

        let mut dock = DockBridge::new();
        dock.set_edge(bar_presentation().edge);
        Self { runtime, dock }
    }

    fn snapshot(&self) -> BarSnapshot {
        self.runtime.snapshot()
    }

    fn tick(&mut self, scale_factor: f64) -> (RuntimeUpdate, BarSnapshot) {
        let mut update = self.runtime.tick();
        let dock_update = self.service_dock(scale_factor);
        update.merge(dock_update);
        (update, self.runtime.snapshot())
    }

    fn poll_transport(&mut self, scale_factor: f64) -> (RuntimeUpdate, BarSnapshot, Duration) {
        let mut update = self.runtime.poll_transport();
        let dock_update = self.service_dock(scale_factor);
        update.merge(dock_update);
        let wait = self
            .dock
            .next_wake_delay(Instant::now(), TRANSPORT_POLL_INTERVAL);
        (update, self.runtime.snapshot(), wait)
    }

    fn dispatch(&mut self, action: UserAction) -> (RuntimeUpdate, BarSnapshot) {
        let update = self.runtime.dispatch(action);
        (update, self.runtime.snapshot())
    }

    fn service_dock(&mut self, scale_factor: f64) -> RuntimeUpdate {
        if !bar_presentation().edge.is_vertical() {
            return RuntimeUpdate::default();
        }
        let snapshot = self.runtime.snapshot();
        self.dock.synchronize(
            &snapshot,
            self.runtime.transport_generation(),
            scale_factor,
            bar_presentation().logical_thickness(scale_factor) as f32,
            6.0,
        );
        let now = Instant::now();
        let mut combined = RuntimeUpdate::default();
        for action in self.dock.pending_actions(now) {
            let update = self.runtime.dispatch(action);
            let accepted = !update.has_issues();
            combined.merge(update);
            if accepted {
                self.dock.acknowledge(action, now);
            } else {
                self.dock.record_failure(now);
                break;
            }
        }
        combined
    }

    fn dock_enter(
        &mut self,
        binding: DockItemBinding,
        scale_factor: f64,
    ) -> (RuntimeUpdate, BarSnapshot) {
        let _ = self.dock.enter(binding);
        let update = self.service_dock(scale_factor);
        (update, self.runtime.snapshot())
    }

    fn dock_leave(
        &mut self,
        binding: DockItemBinding,
        scale_factor: f64,
    ) -> (RuntimeUpdate, BarSnapshot) {
        let _ = self.dock.leave(binding);
        let update = self.service_dock(scale_factor);
        (update, self.runtime.snapshot())
    }

    fn dock_restore(
        &mut self,
        binding: DockItemBinding,
        scale_factor: f64,
    ) -> (RuntimeUpdate, BarSnapshot) {
        let _ = self.dock.request_restore(binding);
        let update = self.service_dock(scale_factor);
        (update, self.runtime.snapshot())
    }

    fn dock_ui(&self) -> DockView {
        if !bar_presentation().edge.is_vertical() {
            return DockView::default();
        }
        DockView::from_bridge(&self.dock)
    }
}

impl DockView {
    fn from_bridge(dock: &DockBridge) -> Self {
        Self {
            cards: dock
                .visible_windows()
                .cloned()
                .filter_map(|window| {
                    let binding = dock.item_binding(window.token)?;
                    let slot = dock.slot_bounds(window.token)?;
                    let visual = dock.item_bounds(window.token)?;
                    Some(DockCardView {
                        window,
                        binding,
                        slot,
                        visual,
                    })
                })
                .collect(),
            shelf: dock.shelf_bounds(),
            overflow: dock
                .overflow_bounds()
                .map(|bounds| (bounds, dock.overflow_binding(), dock.overflow_count())),
        }
    }
}

/// The bar's side X11 connection, shared by compositor detection and the
/// window depth probe.
///
/// dioxus pins GDK to X11 before its event loop starts, so this connection
/// reaches the same server the bar window lives on; the webview stack never
/// exposes its own connection, hence the dedicated one. A session where it
/// cannot open — say native Wayland with no Xwayland — simply reads as "no
/// compositor" and lands on the safe opaque bar.
static X11_SIDE: OnceLock<Option<(x11rb::rust_connection::RustConnection, usize)>> =
    OnceLock::new();

fn x11_side() -> Option<&'static (x11rb::rust_connection::RustConnection, usize)> {
    X11_SIDE
        .get_or_init(|| xbar_core::x11_connection::connect(None).ok())
        .as_ref()
}

/// The launch decision, carried from `main` into the component tree; it is
/// made before the window exists because transparency is a creation-time
/// property dioxus offers no later way to change.
static TRANSLUCENT_AT_LAUNCH: OnceLock<bool> = OnceLock::new();

/// Whether a compositor owns `_NET_WM_CM_S{screen}` on the default screen.
///
/// Sampled once, at startup: a compositor started or stopped after launch is
/// not followed until the bar restarts. Ownership also only proves
/// compositing is on — jwm claims the selection even with blur disabled, so a
/// translucent bar can sit over a perfectly sharp desktop. Any failure along
/// the way reads as "no compositor", the conservative solid mode.
fn compositor_active() -> bool {
    use x11rb::protocol::xproto::ConnectionExt as _;
    let Some((conn, screen_num)) = x11_side() else {
        return false;
    };
    let name = format!("_NET_WM_CM_S{screen_num}");
    let Ok(cookie) = conn.intern_atom(false, name.as_bytes()) else {
        return false;
    };
    let Ok(atom) = cookie.reply() else {
        return false;
    };
    conn.get_selection_owner(atom.atom)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| reply.owner != x11rb::NONE)
        .unwrap_or(false)
}

/// Whether the window tao actually created carries an alpha channel.
///
/// `with_transparent` is a request, not a guarantee: without an RGBA visual
/// GTK silently falls back to an opaque window, and translucent CSS over that
/// window would land on undefined bytes. Depth 32 is the proof the request
/// was honored.
fn window_is_argb(window: &DesktopContext) -> bool {
    use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
    use x11rb::protocol::xproto::ConnectionExt as _;
    let Some((conn, _)) = x11_side() else {
        return false;
    };
    let Ok(handle) = window.window_handle() else {
        return false;
    };
    let xid = match handle.as_raw() {
        RawWindowHandle::Xlib(xlib) => match u32::try_from(xlib.window) {
            Ok(xid) => xid,
            Err(_) => return false,
        },
        RawWindowHandle::Xcb(xcb) => xcb.window.get(),
        _ => return false,
    };
    conn.get_geometry(xid)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|geometry| geometry.depth == 32)
        .unwrap_or(false)
}

fn css_rgba(color: Rgba) -> String {
    let channel = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!(
        "rgba({}, {}, {}, {:.3})",
        channel(color.red),
        channel(color.green),
        channel(color.blue),
        color.alpha.clamp(0.0, 1.0)
    )
}

/// Horizontal headers use the same tint as the native scene. The neutral
/// glass fallback remains the material for legacy and vertical layouts.
fn material_background(theme: xbar_core::ThemeMode, alpha: f64, desktop_header: bool) -> String {
    let [red, green, blue] = if desktop_header {
        let color = Palette::for_theme(theme).background;
        [color.red, color.green, color.blue].map(|channel| (channel * 255.0).round() as u8)
    } else {
        fallback_rgb(theme)
    };
    format!("rgba({red}, {green}, {blue}, {alpha})")
}

/// The part of the bar's appearance that the stylesheet cannot know: the
/// compositor mode and the configured theme.
///
/// The stylesheet was written for the near-white row this bar used to paint
/// unconditionally, so the theme's background alone would leave dark glyphs on
/// a dark bar. Everything here that is not the row background therefore
/// re-states the light-authored rules in terms of the shared palette — the same
/// one every other bar renders from, which is what keeps the family looking
/// like one family. The saturated pills (usage, layout, clock) already carry
/// their own contrast and are left alone.
///
/// Injected after the stylesheet, so equal specificity is enough to win; the
/// per-tag rules use higher-specificity shared colors to override legacy
/// per-index and interaction colors without changing other controls.
fn mode_style(
    config: &xbar_core::config::BarConfig,
    translucent: bool,
    blur_status_bar: Option<bool>,
    wallpaper_luminance: Option<u8>,
    theme: xbar_core::ThemeMode,
) -> String {
    let alpha = xbar_core::background::bar_background_opacity(
        blur_status_bar,
        config
            .background_opacity
            .or((!config.presentation.edge.is_vertical()).then_some(0.58)),
        translucent,
    );
    let palette = Palette::for_background(theme, wallpaper_luminance, alpha);
    let background = material_background(theme, alpha, bar_presentation().desktop_header);
    let text = css_rgba(palette.text);
    let muted = css_rgba(palette.muted_text);
    let idle = css_rgba(palette.occupied);
    let hovered = css_rgba(palette.hovered);

    let mut css = format!(
        ".button-row {{ background: {background}; }}
body {{ color: {text}; }}
.emoji-button.state-default {{ background: {idle}; border-color: {hovered}; color: {muted}; text-shadow: none; }}
.emoji-button.state-default:hover:not(:disabled):not(.pressed):not(:active) {{ background: {hovered}; border-color: {hovered}; }}
.emoji-button.state-default.pressed, .emoji-button.state-default:active {{ background: {hovered} !important; border-color: {hovered} !important; }}
.button-row .emoji-button.state-occupied {{ color: {text} !important; }}
.button-row .emoji-button.state-occupied::after {{ color: {muted}; }}"
    );
    xbar_core::web_layout::apply_header_corners(&mut css, translucent);
    let tags = xbar_core::tag_contrast::TagPalette::for_wallpaper(
        theme,
        wallpaper_luminance,
        bar_presentation().tag_contrast,
    );
    let tags = if bar_presentation().desktop_header {
        tags.for_header()
    } else {
        tags
    };
    for (class, colors) in [
        ("default", tags.empty),
        ("occupied", tags.occupied),
        ("default:hover:not(:disabled)", tags.hovered),
        ("occupied:hover:not(:disabled)", tags.hovered),
        ("selected", tags.selected),
        ("filtered", tags.selected),
        ("urgent", tags.urgent),
    ] {
        let fill = css_rgba(colors.fill);
        let foreground = css_rgba(colors.foreground);
        let border = css_rgba(colors.stroke.map_or(colors.fill, |s| s.color));
        let inset = colors.stroke.map_or(0.0, |s| (s.width - 1.0).max(0.0));
        css.push_str(&format!(
            "\n:is(#xbar-tag-contrast, .button-row) .buttons-container .emoji-button.state-{class} {{ background: {fill} !important; color: {foreground} !important; border: 1px solid {border} !important; text-shadow: none !important; opacity: 1 !important; box-shadow: inset 0 0 0 {inset}px {border} !important; }}"));
    }
    css.push_str(r#"
/* A 1px border plus the 2px inner offset puts the marker 3px above the outer edge.
 * Absolute positioning and equal icon offsets preserve every tag's geometry. */
:is(#xbar-tag-contrast, .button-row) .buttons-container .emoji-button { transform: none !important; }
:is(#xbar-tag-contrast, .button-row) .buttons-container .emoji-button .nf-icon { transform: translateY(-1px); }
:is(#xbar-tag-contrast, .button-row) .buttons-container .emoji-button::before { display: none !important; }
:is(#xbar-tag-contrast, .button-row) .buttons-container .emoji-button::after { content: "" !important; position: absolute !important; top: auto !important; right: auto !important; bottom: 2px !important; left: 50% !important; transform: translateX(-50%) !important; width: 6px !important; height: 2px !important; border: 0 !important; border-radius: 1px !important; padding: 0 !important; margin: 0 !important; background: currentColor !important; color: inherit !important; box-shadow: none !important; text-shadow: none !important; opacity: 1 !important; visibility: hidden !important; pointer-events: none !important; }
:is(#xbar-tag-contrast, .button-row) .buttons-container .emoji-button.has-clients::after { visibility: visible !important; }
"#);
    css
}

fn apply_monitor_geometry(geometry: MonitorGeometry, window: &DesktopContext) {
    let config = bar_presentation();
    match xbar_core::BarPlacement::from_bar_geometry(
        geometry,
        config.logical_thickness(window.scale_factor()),
        window.scale_factor(),
        config.edge,
    ) {
        Ok(placement) => {
            window.set_outer_position(PhysicalPosition::new(placement.x, placement.y));
            window.set_inner_size(PhysicalSize::new(placement.width, placement.height));
        }
        Err(error) => warn!("ignoring invalid bar geometry: {error}"),
    }
}

#[derive(Clone, Copy)]
struct WindowBaseline {
    position: Option<PhysicalPosition<i32>>,
    logical_size: LogicalSize<f64>,
}

fn window_output_geometry(window: &DesktopContext) -> Option<MonitorGeometry> {
    window
        .current_monitor()
        .or_else(|| window.primary_monitor())
        .map(|monitor| MonitorGeometry {
            x: monitor.position().x,
            y: monitor.position().y,
            width: monitor.size().width,
            height: monitor.size().height,
        })
}

fn current_output_baseline(
    fallback: WindowBaseline,
    output: Option<MonitorGeometry>,
    config: &xbar_core::presentation::PresentationConfig,
    scale: f64,
) -> WindowBaseline {
    output
        .and_then(|output| {
            xbar_core::BarPlacement::at_edge(
                output,
                config.logical_thickness(scale),
                scale,
                config.edge,
            )
            .ok()
        })
        .map_or(fallback, |placement| WindowBaseline {
            position: Some(PhysicalPosition::new(placement.x, placement.y)),
            logical_size: LogicalSize::new(
                f64::from(placement.width) / scale,
                f64::from(placement.height) / scale,
            ),
        })
}

fn initial_window_baseline(window: &DesktopContext) -> WindowBaseline {
    let scale = window.scale_factor();
    current_output_baseline(
        WindowBaseline {
            position: window.outer_position().ok(),
            logical_size: window.inner_size().to_logical::<f64>(scale),
        },
        window_output_geometry(window),
        bar_presentation(),
        scale,
    )
}

fn restore_window_baseline(fallback: WindowBaseline, window: &DesktopContext) {
    let scale = window.scale_factor();
    // Scale changes and WM disconnects both need a fresh output placement;
    // multiplying the startup logical extent would scale the whole monitor.
    let baseline = current_output_baseline(
        fallback,
        window_output_geometry(window),
        bar_presentation(),
        scale,
    );
    if let Some(position) = baseline.position {
        window.set_outer_position(position);
    }
    let physical_size = baseline.logical_size.to_physical::<u32>(scale);
    window.set_inner_size(PhysicalSize::new(
        physical_size.width.max(1),
        physical_size.height.max(1),
    ));
}

fn handle_runtime_update(update: RuntimeUpdate, window: &DesktopContext, baseline: WindowBaseline) {
    for issue in update.issues {
        warn!("xbar runtime issue: {issue:?}");
    }
    for effect in update.platform_effects {
        match effect {
            BarEffect::ApplyMonitorGeometry(geometry) => {
                apply_monitor_geometry(geometry, window);
            }
            BarEffect::ClearMonitorGeometry => restore_window_baseline(baseline, window),
            effect @ (BarEffect::Screenshot
            | BarEffect::OpenAudioControl
            | BarEffect::MediaPlayPause) => {
                static ACTIONS: OnceLock<Mutex<ProcessActionHandler>> = OnceLock::new();
                let actions = ACTIONS.get_or_init(|| Mutex::new(ProcessActionHandler::default()));
                match actions.lock() {
                    Ok(mut actions) => {
                        if let Err(error) = actions.handle(effect) {
                            warn!("failed to handle platform effect: {error}");
                        }
                    }
                    Err(error) => warn!("platform action handler mutex was poisoned: {error}"),
                }
            }
            unhandled => warn!("unhandled xbar platform effect: {unhandled:?}"),
        }
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit_index = 0;
    while size >= 1024.0 && unit_index < UNITS.len() - 1 {
        size /= 1024.0;
        unit_index += 1;
    }
    if unit_index == 0 {
        format!("{:.0}{}", size, UNITS[unit_index])
    } else {
        format!("{:.1}{}", size, UNITS[unit_index])
    }
}

/// JWM 自带 shell 的入口。
///
/// 每一行只是向窗口管理器请求打开对应页面：应用、通知、剪贴板、日历、壁纸、
/// 主题都由窗口管理器绘制，状态栏不持有任何 shell 状态。
#[component]
fn ShellButton(wm_available: bool, on_action: EventHandler<UserAction>) -> Element {
    const ROUTES: [(ShellRoute, &str, &str); 7] = [
        (ShellRoute::Hub, "\u{F0F2A}", "Shell Hub"),
        (ShellRoute::Applications, "\u{F0D22}", "Applications"),
        (ShellRoute::Notifications, "\u{F009A}", "Notifications"),
        (ShellRoute::Clipboard, "\u{F0192}", "Clipboard"),
        (ShellRoute::Calendar, "\u{F00ED}", "Calendar"),
        (ShellRoute::Wallpaper, "\u{F02E9}", "Wallpaper"),
        (ShellRoute::Theme, "\u{F1FC}", "Theme"),
    ];

    let class = if wm_available {
        "pill shell-pill"
    } else {
        "pill shell-pill shell-pill-offline"
    };

    rsx! {
        div { class: "shell-menu",
            div {
                class: "{class}",
                // 主键直接打开 Hub；Hub 本身就是通往其它页面的目录。
                onclick: move |_| {
                    if wm_available {
                        on_action.call(UserAction::OpenShellHub(ShellRoute::Hub));
                    }
                },
                title: "JWM shell",
                span { class: "header-launcher-glyph", "▦" }
            }
            if wm_available {
                div { class: "shell-dropdown",
                    for (route, icon, label) in ROUTES {
                        div {
                            key: "{label}",
                            class: "shell-route",
                            onclick: move |_| on_action.call(UserAction::OpenShellHub(route)),
                            span { class: "nf-icon", "{icon}" }
                            span { "{label}" }
                        }
                    }
                }
            }
        }
    }
}

// 截图按钮
#[component]
fn ScreenshotButton(on_action: EventHandler<UserAction>) -> Element {
    rsx! {
        div {
            class: "pill screenshot-pill",
            onclick: move |_| on_action.call(UserAction::Screenshot),
            title: "截图 (jwm)",
            span { class: "nf-icon", "{ICON_SHOT}" }
        }
    }
}

// 系统信息（CPU/MEM/电池）
#[component]
fn SystemInfoDisplay(
    snapshot: Option<SystemDetails>,
    battery_percent: Option<u8>,
    is_charging: bool,
    header_cpu: String,
    header_memory: String,
) -> Element {
    let sev = |p: f32| {
        if p <= 30.0 {
            "usage-good"
        } else if p <= 60.0 {
            "usage-warn"
        } else if p <= 80.0 {
            "usage-caution"
        } else {
            "usage-danger"
        }
    };

    {
        let s = snapshot.unwrap_or_default();
        let battery_percent = battery_percent.map(f32::from);
        let cpu_class = sev(s.cpu_average);
        let mem_class = sev(s.memory_usage_percent);
        let batt_class = match battery_percent {
            None => "usage-warn",
            Some(percent) if percent > 50.0 => "usage-good",
            Some(percent) if percent > 20.0 => "usage-warn",
            Some(_) => "usage-danger",
        };

        let cpu_cls = format!("pill usage-pill {}", cpu_class);
        let mem_cls = format!("pill usage-pill {}", mem_class);
        let batt_cls = format!("pill usage-pill {}", batt_class);

        let mem_title = format!(
            "内存使用: {} / {}",
            format_bytes(s.memory_used),
            format_bytes(s.memory_total)
        );
        let batt_title = match battery_percent {
            None => "电池电量不可用".to_owned(),
            Some(percent) if is_charging => format!("电池充电中: {percent:.1}%"),
            Some(percent) => format!("电池电量: {percent:.1}%"),
        };
        let batt_icon = if is_charging {
            ICON_BAT_CHG
        } else {
            ICON_BAT_FULL
        };
        let cpu_text = header_cpu;
        let mem_text = header_memory;
        let batt_text =
            battery_percent.map_or_else(|| "--".to_owned(), |percent| format!("{percent:.0}%"));

        rsx! {
            div { class: "system-info-container",
                div { class: "{cpu_cls}", title: "CPU 平均使用率",
                    span { class: "nf-icon", "{ICON_CPU}" }
                    "{cpu_text}"
                }
                div { class: "{mem_cls}", title: "{mem_title}",
                    span { class: "nf-icon", "{ICON_MEM}" }
                    "{mem_text}"
                }
                div { class: "{batt_cls}", title: "{batt_title}",
                    span { class: "nf-icon", "{batt_icon}" }
                    "{batt_text}"
                }
            }
        }
    }
}

// 音量控制
#[component]
fn VolumeControl(
    snapshot: Option<AudioDeviceInfo>,
    on_action: EventHandler<UserAction>,
) -> Element {
    let snap = snapshot.clone();
    let muted = snap.as_ref().is_some_and(|s| s.is_muted);
    let has_device = snap.is_some();
    let vol = snap.as_ref().map(|s| s.volume).unwrap_or(0);
    let icon = volume_icon(snap.as_ref());
    let label = if has_device {
        format!("{}%", vol)
    } else {
        "--".to_string()
    };
    let cls = if muted {
        "pill volume-pill muted"
    } else {
        "pill volume-pill"
    };

    let on_click = move |_| {
        on_action.call(UserAction::ToggleMute);
    };
    let on_wheel = move |evt: Event<WheelData>| {
        evt.prevent_default();
        let dy = evt.data().delta().strip_units().y;
        let action = if dy < 0.0 {
            UserAction::VolumeUp
        } else {
            UserAction::VolumeDown
        };
        on_action.call(action);
    };

    rsx! {
        div {
            class: "{cls}",
            onclick: on_click,
            onwheel: on_wheel,
            title: "左键静音 / 滚轮调节",
            span { class: "nf-icon", "{icon}" }
            "{label}"
        }
    }
}

// 亮度控制
#[component]
fn BrightnessControl(percent: Option<Percent>, on_action: EventHandler<UserAction>) -> Element {
    let label = match percent {
        Some(value) => format!("{}%", value.rounded()),
        None => "--".to_string(),
    };

    let on_click = move |_| {
        on_action.call(UserAction::BrightnessUp);
    };
    let on_context = move |evt: Event<MouseData>| {
        evt.prevent_default();
        on_action.call(UserAction::BrightnessDown);
    };
    let on_wheel = move |evt: Event<WheelData>| {
        evt.prevent_default();
        let dy = evt.data().delta().strip_units().y;
        let action = if dy < 0.0 {
            UserAction::BrightnessUp
        } else {
            UserAction::BrightnessDown
        };
        on_action.call(action);
    };

    rsx! {
        div {
            class: "pill brightness-pill",
            onclick: on_click,
            oncontextmenu: on_context,
            onwheel: on_wheel,
            title: "左键加亮 / 右键减暗 / 滚轮调节",
            span { class: "nf-icon", "{ICON_BRIGHT}" }
            "{label}"
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum ButtonState {
    Selected,
    Urgent,
    Occupied,
    Default,
}

impl ButtonState {
    fn from_flags(_is_filtered: bool, is_selected: bool, is_urg: bool, is_occ: bool) -> Self {
        if is_urg {
            ButtonState::Urgent
        } else if is_selected {
            ButtonState::Selected
        } else if is_occ {
            ButtonState::Occupied
        } else {
            ButtonState::Default
        }
    }

    fn to_css_class(&self) -> &'static str {
        match self {
            ButtonState::Selected => "emoji-button state-selected",
            ButtonState::Urgent => "emoji-button state-urgent",
            ButtonState::Occupied => "emoji-button state-occupied",
            ButtonState::Default => "emoji-button state-default",
        }
    }
}

fn get_button_class(index: usize, tags: &[TagState]) -> String {
    let Some(tag) = tags.get(index) else {
        return "emoji-button state-default".to_owned();
    };
    let state =
        ButtonState::from_flags(tag.filled, tag.selected, tag.urgent, tag.occupied).to_css_class();
    let occupancy = if tag.occupied { " has-clients" } else { "" };
    format!(
        "{state}{occupancy}{}",
        if tag.filled { " has-focus" } else { "" }
    )
}

fn shared_path_from_environment() -> String {
    env::args()
        .nth(1)
        .or_else(|| env::var("SHARED_MEMORY_PATH").ok())
        .unwrap_or_default()
}

fn command_output_with_timeout(
    command: &mut Command,
    timeout: Duration,
) -> io::Result<Option<Output>> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let started = Instant::now();

    loop {
        if child.try_wait()?.is_some() {
            return child.wait_with_output().map(Some);
        }

        let elapsed = started.elapsed();
        if elapsed >= timeout {
            if let Err(kill_error) = child.kill()
                && child.try_wait()?.is_none()
            {
                return Err(kill_error);
            }
            child.wait()?;
            return Ok(None);
        }

        thread::sleep((timeout - elapsed).min(DIAGNOSTIC_CHILD_POLL_INTERVAL));
    }
}

fn main() {
    let shared_path = shared_path_from_environment();
    if let Err(e) = initialize_logging("dioxus_bar", &shared_path) {
        error!("Failed to initialize logging: {}", e);
        std::process::exit(1);
    }
    info!("=== Environment Debug Info ===");
    info!("DISPLAY: {:?}", env::var("DISPLAY"));
    info!("WAYLAND_DISPLAY: {:?}", env::var("WAYLAND_DISPLAY"));
    info!("XDG_SESSION_TYPE: {:?}", env::var("XDG_SESSION_TYPE"));
    info!("DESKTOP_SESSION: {:?}", env::var("DESKTOP_SESSION"));
    info!("XDG_CURRENT_DESKTOP: {:?}", env::var("XDG_CURRENT_DESKTOP"));
    let mut xrandr = Command::new("xrandr");
    xrandr.arg("--current");
    match command_output_with_timeout(&mut xrandr, STARTUP_DIAGNOSTIC_TIMEOUT) {
        Ok(Some(output)) if output.status.success() => {
            let output_str = String::from_utf8_lossy(&output.stdout);
            for line in output_str.lines() {
                if line.contains("primary") || line.contains("*") {
                    info!("Screen info: {}", line.trim());
                }
            }
        }
        Ok(Some(output)) => {
            log::debug!("xrandr diagnostics exited with {}", output.status);
        }
        Ok(None) => {
            log::debug!("xrandr diagnostics timed out");
        }
        Err(error) => log::debug!("xrandr diagnostics unavailable: {error}"),
    }
    info!("Starting dioxus_bar v{}", 1.0);

    // Transparency has to be decided before the window exists, so the
    // compositor check happens here rather than anywhere reactive.
    let compositor_active = compositor_active();
    let _ = TRANSLUCENT_AT_LAUNCH.set(compositor_active);
    info!("Compositor active at launch: {compositor_active}");

    dioxus::LaunchBuilder::desktop()
        .with_cfg(
            Config::new().with_window(
                WindowBuilder::new()
                    .with_title("dioxus_bar")
                    .with_visible(!cfg!(target_os = "linux"))
                    .with_position(LogicalPosition::new(0, 0))
                    .with_inner_size(initial_bar_size())
                    .with_maximizable(false)
                    .with_minimizable(false)
                    .with_resizable(true)
                    .with_always_on_top(true)
                    .with_visible_on_all_workspaces(true)
                    .with_decorations(false)
                    .with_transparent(compositor_active),
            ),
        )
        .launch(App);
}

#[cfg(test)]
mod tests {
    #[test]
    fn occupancy_class_survives_every_selection_and_urgency_combination() {
        for flags in 0..16 {
            let tag = TagState {
                urgent: flags & 1 != 0,
                filled: flags & 2 != 0,
                selected: flags & 4 != 0,
                occupied: flags & 8 != 0,
            };
            let classes = get_button_class(0, &[tag]);
            assert_eq!(classes.contains("has-clients"), tag.occupied);
            if tag.urgent {
                assert!(classes.contains("state-urgent"));
            }
        }
        assert_eq!(get_button_class(0, &[]), "emoji-button state-default");
    }

    #[test]
    fn desktop_material_uses_native_tint_and_preserves_opaque_fallback() {
        let config = xbar_core::config::BarConfig {
            background_opacity: Some(1.0),
            ..Default::default()
        };
        for native_alpha in [true, false] {
            let css = mode_style(
                &config,
                native_alpha,
                None,
                None,
                xbar_core::ThemeMode::Light,
            );
            assert_eq!(css.contains("--xbar-header-radius: 0px"), !native_alpha);
        }
        let alpha = xbar_core::background::bar_background_opacity(None, Some(0.58), true);
        assert_eq!(
            super::material_background(xbar_core::ThemeMode::Light, alpha, true),
            "rgba(204, 231, 255, 0.58)"
        );
        let opaque = xbar_core::background::bar_background_opacity(None, Some(0.58), false);
        assert_eq!(
            super::material_background(xbar_core::ThemeMode::Light, opaque, true),
            "rgba(204, 231, 255, 1)"
        );
        assert_eq!(
            super::material_background(xbar_core::ThemeMode::Light, alpha, false),
            "rgba(246, 246, 248, 0.58)"
        );
    }

    #[test]
    fn tag_css_reserves_a_fixed_marker_for_every_state() {
        let config = xbar_core::config::BarConfig::default();
        for theme in [xbar_core::ThemeMode::Dark, xbar_core::ThemeMode::Light] {
            let css = mode_style(&config, true, None, None, theme);
            assert_eq!(css.matches("border: 1px solid").count(), 7);
            assert!(css.contains("width: 6px !important; height: 2px !important"));
            assert!(css.contains("visibility: hidden !important"));
            assert!(
                css.contains(
                    ".emoji-button.has-clients::after { visibility: visible !important; }"
                )
            );
            assert!(css.contains("background: currentColor !important; color: inherit !important"));
            assert!(css.contains("transform: none !important"));
        }
    }

    #[test]
    fn filled_focus_never_selects_an_inactive_workspace() {
        let tag = TagState {
            filled: true,
            occupied: true,
            ..TagState::default()
        };
        let classes = get_button_class(0, &[tag]);
        assert!(classes.contains("state-occupied"));
        assert!(classes.contains("has-focus"));
        assert!(!classes.contains("state-selected"));
    }

    #[test]
    fn urgent_wins_over_filled_and_selected() {
        assert_eq!(
            super::ButtonState::from_flags(true, true, true, true).to_css_class(),
            "emoji-button state-urgent"
        );
    }

    use super::*;

    #[test]
    fn restored_baseline_uses_current_output_and_physical_thickness_after_scale_change() {
        use xbar_core::{BarEdge, presentation::PresentationConfig};

        let startup_output = MonitorGeometry {
            x: -1280,
            y: 80,
            width: 1280,
            height: 720,
        };
        let current_output = MonitorGeometry {
            x: 1920,
            y: -200,
            width: 1600,
            height: 900,
        };
        let fallback = WindowBaseline {
            position: None,
            logical_size: LogicalSize::new(800.0, 48.0),
        };
        for (edge, position, size) in [
            (BarEdge::Top, (1920, -200), (1600, 48)),
            (BarEdge::Bottom, (1920, 652), (1600, 48)),
            (BarEdge::Left, (1920, -200), (48, 900)),
            (BarEdge::Right, (3472, -200), (48, 900)),
        ] {
            let config = PresentationConfig {
                edge,
                physical_thickness: Some(48),
                ..PresentationConfig::default()
            };
            let startup = current_output_baseline(fallback, Some(startup_output), &config, 1.0);
            for current_scale in [1.25, 2.0] {
                let restored =
                    current_output_baseline(startup, Some(current_output), &config, current_scale);
                assert_eq!(
                    restored.position,
                    Some(PhysicalPosition::new(position.0, position.1))
                );
                assert_eq!(
                    restored.logical_size.to_physical::<u32>(current_scale),
                    PhysicalSize::new(size.0, size.1)
                );
            }
        }
    }

    #[test]
    fn protocol_only_overflow_remains_visible_without_inventing_a_restore_binding() {
        let mut snapshot = xbar_core::BarModel::new(ModelConfig::default())
            .unwrap()
            .snapshot();
        snapshot.wm_available = true;
        snapshot.wm_session_id = 7;
        snapshot.wm_sequence = Some(11);
        snapshot.geometry = Some(MonitorGeometry {
            x: 0,
            y: 0,
            width: 800,
            height: 42,
        });
        snapshot.minimized_overflow = true;
        let mut bridge = DockBridge::new();
        bridge.synchronize(&snapshot, 1, 1.0, 42.0, 6.0);

        let view = DockView::from_bridge(&bridge);
        let (bounds, binding, count) = view.overflow.expect("unknown overflow stays visible");
        assert!(!bounds.is_empty());
        assert!(view.cards.is_empty());
        assert!(binding.is_none());
        assert_eq!(count, 0);
    }

    #[test]
    fn startup_diagnostic_timeout_kills_and_reaps_the_child() {
        let mut command = Command::new("sleep");
        command.arg("30");

        let started = Instant::now();
        let output = command_output_with_timeout(&mut command, Duration::from_millis(50))
            .expect("test child can be spawned and reaped");
        assert!(output.is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}

#[component]
fn App() -> Element {
    let shared_path = shared_path_from_environment();

    let window = use_window();
    #[cfg(target_os = "linux")]
    {
        let window = window.clone();
        use_hook(move || {
            use dioxus_desktop::wry::WebViewExtUnix;
            native_scroll::install(&window.webview.webview());
        });
    }
    #[cfg(target_os = "linux")]
    {
        let window = window.clone();
        // Showing the GTK toplevel before the WebView's initial component
        // setup can leave its first frame blank until the window is remapped.
        // Publish it once setup is complete, without a hide/show recovery.
        use_effect(move || window.set_visible(true));
    }
    let window_baseline = {
        let window = window.clone();
        use_hook(move || {
            let baseline = initial_window_baseline(&window);
            restore_window_baseline(baseline, &window);
            baseline
        })
    };
    let mut scale_factor = use_signal(|| window.scale_factor());
    // The launch decision is provisional until the depth probe below has seen
    // the window the toolkit actually produced.
    let translucent_at_launch = TRANSLUCENT_AT_LAUNCH.get().copied().unwrap_or(false);
    let mut translucent = use_signal(|| translucent_at_launch);
    let background_config = use_hook(|| {
        xbar_core::config::BarConfig::load_default().unwrap_or_else(|error| {
            warn!("falling back to the default bar config: {error}");
            xbar_core::config::BarConfig::default()
        })
    });
    let runtime = use_signal(move || Arc::new(Mutex::new(RuntimeOwner::new(shared_path))));
    use_effect(move || {
        let script = xbar_core::web_layout::install_script(bar_presentation(), scale_factor());
        let owner = runtime.peek().clone();
        // Keep the eval channel alive for resize/scroll reports. Reinstalling
        // the adapter on a scale change disposes the old channel.
        let mut eval = document::eval(&format!(
            r#"
            const reportHeaderTargets = targets => dioxus.send(targets);
            {script};
            await new Promise(resolve => {{
                const layout = window.__xbarLayout, dispose = layout.dispose;
                layout.dispose = () => {{ dispose(); resolve(); }};
            }});
        "#
        ));
        spawn(async move {
            while let Ok(targets) = eval.recv::<xbar_core::transport::HeaderTargets>().await {
                if let Ok(owner) = owner.lock()
                    && let Some(transport) = owner.runtime.transport()
                {
                    transport.report_header_targets(owner.runtime.view(), &targets);
                }
            }
        });
    });
    let mut pressed_button = use_signal(|| None::<usize>);
    let dock_wake = use_hook(|| Arc::new(tokio::sync::Notify::new()));
    let initial_runtime = runtime.read().clone();
    let mut bar_snapshot = use_signal(move || {
        initial_runtime
            .lock()
            .expect("new dioxus bar runtime mutex is healthy")
            .snapshot()
    });

    // GTK only honors `with_transparent` when it finds an RGBA visual, and it
    // falls back silently. By the time effects run the window is realized, so
    // its actual depth settles the mode: no alpha channel means solid paint.
    use_effect({
        let window = window.clone();
        move || {
            if translucent_at_launch && !window_is_argb(&window) {
                translucent.set(false);
            }
        }
    });

    // Core owns every provider and the clock. Only its owned projection
    // crosses into Dioxus reactive state.
    use_effect({
        let runtime = runtime.read().clone();
        let dock_wake = Arc::clone(&dock_wake);
        let window = window.clone();
        move || {
            let runtime = Arc::clone(&runtime);
            let dock_wake = Arc::clone(&dock_wake);
            let window = window.clone();
            let mut observed_scale_factor = window.scale_factor();
            spawn(async move {
                loop {
                    let result = runtime
                        .lock()
                        .ok()
                        .map(|mut runtime| runtime.tick(window.scale_factor()));
                    if let Some((update, snapshot)) = result {
                        handle_runtime_update(update, &window, window_baseline);

                        let current_scale_factor = window.scale_factor();
                        if current_scale_factor.to_bits() != observed_scale_factor.to_bits() {
                            observed_scale_factor = current_scale_factor;
                            scale_factor.set(current_scale_factor);
                            snapshot.geometry.map_or_else(
                                || restore_window_baseline(window_baseline, &window),
                                |geometry| apply_monitor_geometry(geometry, &window),
                            );
                        }

                        bar_snapshot.set(snapshot);
                        dock_wake.notify_one();
                    } else {
                        error!("xbar runtime mutex was poisoned");
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            });
        }
    });

    // Polling is nonblocking. It also keeps the transport lifecycle in this
    // owner, so a replaced shared-memory endpoint is rediscovered promptly.
    use_effect({
        let runtime = runtime.read().clone();
        let dock_wake = Arc::clone(&dock_wake);
        let window = window.clone();
        move || {
            let runtime = Arc::clone(&runtime);
            let dock_wake = Arc::clone(&dock_wake);
            let window = window.clone();
            spawn(async move {
                loop {
                    let result = runtime
                        .lock()
                        .ok()
                        .map(|mut runtime| runtime.poll_transport(window.scale_factor()));
                    let wait = if let Some((update, snapshot, wait)) = result {
                        let needs_redraw = update.needs_redraw();
                        handle_runtime_update(update, &window, window_baseline);
                        if needs_redraw {
                            bar_snapshot.set(snapshot);
                        }
                        wait
                    } else {
                        error!("xbar runtime mutex was poisoned");
                        TRANSPORT_POLL_INTERVAL
                    };
                    tokio::select! {
                        () = tokio::time::sleep(wait) => {}
                        () = dock_wake.notified() => {}
                    }
                }
            });
        }
    });

    let dispatch_action = {
        let runtime = runtime.read().clone();
        let window = window.clone();
        use_callback(move |action: UserAction| {
            let result = runtime
                .lock()
                .ok()
                .map(|mut runtime| runtime.dispatch(action));
            if let Some((update, snapshot)) = result {
                handle_runtime_update(update, &window, window_baseline);
                bar_snapshot.set(snapshot);
            } else {
                error!("xbar runtime mutex was poisoned");
            }
        })
    };

    let dispatch_dock_enter = {
        let runtime = runtime.read().clone();
        let dock_wake = Arc::clone(&dock_wake);
        let window = window.clone();
        use_callback(move |binding: DockItemBinding| {
            let result = runtime
                .lock()
                .ok()
                .map(|mut runtime| runtime.dock_enter(binding, window.scale_factor()));
            if let Some((update, snapshot)) = result {
                handle_runtime_update(update, &window, window_baseline);
                bar_snapshot.set(snapshot);
                dock_wake.notify_one();
            }
        })
    };
    let dispatch_dock_leave = {
        let runtime = runtime.read().clone();
        let dock_wake = Arc::clone(&dock_wake);
        let window = window.clone();
        use_callback(move |binding: DockItemBinding| {
            let result = runtime
                .lock()
                .ok()
                .map(|mut runtime| runtime.dock_leave(binding, window.scale_factor()));
            if let Some((update, snapshot)) = result {
                handle_runtime_update(update, &window, window_baseline);
                bar_snapshot.set(snapshot);
                dock_wake.notify_one();
            }
        })
    };
    let dispatch_dock_restore = {
        let runtime = runtime.read().clone();
        let dock_wake = Arc::clone(&dock_wake);
        let window = window.clone();
        use_callback(move |binding: DockItemBinding| {
            let result = runtime
                .lock()
                .ok()
                .map(|mut runtime| runtime.dock_restore(binding, window.scale_factor()));
            if let Some((update, snapshot)) = result {
                handle_runtime_update(update, &window, window_baseline);
                bar_snapshot.set(snapshot);
                dock_wake.notify_one();
            }
        })
    };

    let state = bar_snapshot();
    let wm_available = state.wm_available;
    let monitor = state.monitor;
    let workspace_tags = if bar_presentation().desktop_header {
        state.view().header_tags()
    } else {
        state.workspace_tags()
    };
    let header_network = xbar_core::controls::network_value(&state.network);
    let header_clock_compact = xbar_core::controls::compact_clock_value(&state.time);
    let client_title = if state.client_name.trim().is_empty() {
        "JWM Desktop"
    } else {
        state.client_name.as_str()
    };
    let layout_symbol = if state.wm_available {
        state.layout_symbol.as_str()
    } else {
        "[]="
    };
    let dock = runtime
        .read()
        .lock()
        .ok()
        .map(|runtime| runtime.dock_ui())
        .unwrap_or_default();
    let dock_extent = dock.shelf.map_or(0.0, |shelf| {
        if bar_presentation().edge.is_vertical() {
            shelf.height
        } else {
            shelf.width
        }
    });

    let mut handle_button_press = move |index: usize| {
        info!("Button {} pressed", index);
        pressed_button.set(Some(index));
    };

    let mut handle_button_release = move |index: usize| {
        info!("Button {} released", index);
        pressed_button.set(None);
        if wm_available && let Some(tag) = TagId::new(index) {
            dispatch_action.call(UserAction::ViewTagOn { tag, monitor });
        }
    };

    let mut handle_button_leave = move |_index: usize| {
        pressed_button.set(None);
    };

    let toggle_layout_panel = move |_| {
        dispatch_action.call(UserAction::ToggleLayoutSelector);
    };

    let select_layout = move |index: u32| {
        if wm_available {
            dispatch_action.call(UserAction::SetLayout(LayoutId(index)));
        }
    };

    let mode_css = mode_style(
        &background_config,
        translucent(),
        bar_snapshot.read().blur_status_bar,
        bar_snapshot.read().wallpaper_luminance,
        bar_snapshot.read().theme,
    );
    rsx! {
        document::Style { "{STYLE_CSS}" }
        document::Style { "{mode_css}" }
        document::Style { "{xbar_core::web_layout::STYLESHEET}" }

        div { class: "button-row", "data-desktop-header": "true", "data-active-tag": state.active_tag.map(|tag| tag.index().to_string()).unwrap_or_default(), "data-battery-charging": state.battery.charging.to_string(), "data-theme": if state.theme == xbar_core::ThemeMode::Dark { "dark" } else { "light" }, style: "--xbar-fixed-dock: {dock_extent}px",
            div { class: "buttons-container",
                ShellButton {
                    wm_available,
                    on_action: move |action| dispatch_action.call(action),
                }
                for workspace in workspace_tags {
                    {
                        let i = workspace.id.index();
                        let base_class = get_button_class(0, std::slice::from_ref(&workspace.state));
                        let is_selected = workspace.state.selected;
                        let is_current = is_selected;
                        let is_pressed = pressed_button() == Some(i);
                        let button_class = if is_pressed {
                            format!("{} pressed", base_class)
                        } else {
                            base_class.to_string()
                        };
                        rsx! {
                            button {
                                key: "{i}",
                                class: "{button_class}",
                                "aria-pressed": "{is_selected}",
                                "aria-current": "{is_current}",
                                title: "Tag {workspace.number}",
                                "data-tag-index": "{i}",
                                disabled: !wm_available,
                                oncontextmenu: move |event| { event.prevent_default(); event.stop_propagation(); if wm_available { dispatch_action.call(UserAction::ToggleTagOn { tag: workspace.id, monitor }); } },
                                onmousedown: move |_| handle_button_press(i),
                                onmouseleave: move |_| handle_button_leave(i),
                                onclick: move |_| handle_button_release(i),
                                span { class: "workspace-number", "{workspace.number}" }
                            }
                        }
                    }
                }

                div { class: "layout-controls",
                    {
                        let toggle_class = format!(
                            "pill layout-toggle {}",
                            if state.layout_selector_open { "open" } else { "closed" },
                        );
                        rsx! {
                            div { class: "{toggle_class}", onclick: toggle_layout_panel, "{layout_symbol}" }
                        }
                    }

                    if state.layout_selector_open {
                        {
                            let lo0 = format!(
                                "pill layout-option {}",
                                if layout_symbol.contains("[]=") { "current" } else { "" },
                            );
                            let lo1 = format!(
                                "pill layout-option {}",
                                if layout_symbol.contains("><>") { "current" } else { "" },
                            );
                            let lo2 = format!(
                                "pill layout-option {}",
                                if layout_symbol.contains("[M]") { "current" } else { "" },
                            );
                            rsx! {
                                div { class: "layout-selector",
                                    div { class: "{lo0}", onclick: move |_| select_layout(0), "[]=" }
                                    div { class: "{lo1}", onclick: move |_| select_layout(1), "><>" }
                                    div { class: "{lo2}", onclick: move |_| select_layout(2), "[M]" }
                                }
                            }
                        }
                    }
                }
            }

            div { class: "client-title", title: "{client_title}", "{client_title}" }

            div { class: "right-info-container",
                div { class: "pill network-pill", title: "Network", span { class: "metric-label", "NET" } "{header_network}" }
                SystemInfoDisplay {
                    snapshot: state.system.cpu_percent.is_some().then(|| state.system_details.clone()),
                    battery_percent: state.battery.percent.filter(|_| state.battery.present).map(|value| value.rounded()),
                    is_charging: state.battery.charging,
                    header_cpu: xbar_core::controls::percent_value(state.system.cpu_percent),
                    header_memory: xbar_core::controls::percent_value(state.system.memory_percent),
                }
                BrightnessControl {
                    percent: state.brightness.percent,
                    on_action: move |action| dispatch_action.call(action),
                }
                VolumeControl {
                    snapshot: state.audio_device.clone(),
                    on_action: move |action| dispatch_action.call(action),
                }

                ScreenshotButton { on_action: move |action| dispatch_action.call(action) }

                div {
                    class: "pill time-pill",
                    "data-header-clock": "{header_clock_compact}",
                    onclick: move |_| dispatch_action.call(UserAction::ToggleSeconds),
                    span { class: "nf-icon", "{ICON_TIME}" }
                    span { "{state.time}" }
                }

                div { class: "pill monitor-pill",
                    span { class: "nf-icon", "{ICON_MON}" }
                    {monitor_icon_glyph(state.monitor.0).to_string()}
                }

                div { class: "pill scale-pill", {format!("s: {:.2}", scale_factor())} }

            }
            if let Some(shelf) = dock.shelf {
                div {
                    class: "minimized-dock core-dock",
                    "data-core-dock": "true",
                    style: "--dock-left: {shelf.x}px; --dock-top: {shelf.y}px; --dock-width: {shelf.width}px; --dock-height: {shelf.height}px",
                    title: "Minimized windows",
                    for card in dock.cards {
                        {
                            let window = card.window;
                            let binding = card.binding;
                            let title = if window.title.trim().is_empty() { window.app_id.clone() } else { window.title.clone() };
                            let class = if window.urgent() { "minimized-dock-card urgent" } else { "minimized-dock-card" };
                            let slot_left = card.slot.x - shelf.x;
                            let slot_top = card.slot.y - shelf.y;
                            let visual_left = card.visual.x - card.slot.x;
                            let visual_top = card.visual.y - card.slot.y;
                            rsx! {
                                button {
                                    key: "{binding.wm_session_id}-{binding.minimized_generation}-{binding.token.get()}",
                                    class: "minimized-dock-slot",
                                    "data-window-id": "{binding.token.get()}",
                                    "aria-label": "Restore {title}",
                                    title: "{title}",
                                    style: "--slot-left: {slot_left}px; --slot-top: {slot_top}px; --slot-width: {card.slot.width}px; --slot-height: {card.slot.height}px",
                                    onmouseenter: move |_| dispatch_dock_enter.call(binding),
                                    onmouseleave: move |_| dispatch_dock_leave.call(binding),
                                    onclick: move |_| dispatch_dock_restore.call(binding),
                                    div {
                                        class: "{class}",
                                        style: "--card-left: {visual_left}px; --card-top: {visual_top}px; --card-width: {card.visual.width}px; --card-height: {card.visual.height}px",
                                        span { "{window.initial()}" }
                                    }
                                }
                            }
                        }
                    }
                    if let Some((bounds, binding, count)) = dock.overflow {
                        {
                            let left = bounds.x - shelf.x;
                            let top = bounds.y - shelf.y;
                            let title = if binding.is_some() {
                                format!("{count} more minimized windows — restore the most recent")
                            } else {
                                "Additional minimized windows".into()
                            };
                            let label = if count > 0 { format!("+{count}") } else { "…".into() };
                            rsx! {
                                button {
                                    class: "minimized-dock-slot minimized-dock-overflow",
                                    style: "--slot-left: {left}px; --slot-top: {top}px; --slot-width: {bounds.width}px; --slot-height: {bounds.height}px",
                                    title: "{title}",
                                    "aria-label": "{title}",
                                    disabled: binding.is_none(),
                                    onclick: move |_| {
                                        if let Some(binding) = binding {
                                            dispatch_dock_restore.call(binding);
                                        }
                                    },
                                    "{label}"
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
