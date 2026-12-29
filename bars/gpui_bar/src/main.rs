#[path = "../../gpui_alpha.rs"]
mod gpui_alpha;
#[path = "../../gpui_header.rs"]
mod gpui_header;
#[path = "../../gpui_sidebar.rs"]
mod gpui_sidebar;

use xbar_core::presentation::VisualState;
use xbar_core::tag_contrast::{TagColors, TagContrastMode, TagPalette};
// gpui_bar — gpui port of iced_bar.
//
// Feature parity with iced_bar:
//   * 9 nerd-font workspace tag buttons with selected/filled/urgent/occupied visuals
//   * Layout toggle + 3-option selector
//   * Pills: CPU, memory, battery, brightness, volume, screenshot, time, monitor, scale
//   * Click semantics: tag → view-tag command; volume left-click mute + wheel adjust; brightness left/right click;
//     screenshot pill asks jwm for its own region capture over IPC; clock toggles seconds
//   * A nonblocking transport poller reconnects after WM restarts; a 1Hz timer
//     drives the core runtime
//
// gpui's render model: a `Render` impl returns an `Element` tree built from
// `div()` with tailwind-like styling. State mutation happens via
// `cx.listener(|this, ev, window, cx| { ... cx.notify(); })`.

use std::env;
use std::time::{Duration, Instant};

use log::{debug, warn};

use xbar_core::logging::init as initialize_logging;
use xbar_core::{
    BarEffect, BarRuntime, DockBridge, DockItemBinding, LayoutId, ModelConfig, MonitorGeometry,
    PlatformEffectHandler, RuntimeUpdate, ShellRoute, TagId, TransportRecoveryConfig, UserAction,
};
use xbar_linux_actions::ProcessActionHandler;

use gpui::{
    App, Bounds, Context, IntoElement, ParentElement, Pixels, Render, Rgba, ScrollEvent,
    SharedString, Styled, Task, Window, WindowBackgroundAppearance, WindowBounds, WindowKind,
    WindowOptions, div, point, prelude::*, px, size,
};
use gpui_platform::application;
use xbar_core::glass::fallback_rgb;

// -------- Constants (mirror iced_bar) ----------------------------------------

const NERD_FONT: &str = "JetBrainsMono Nerd Font";

const TAG_ICONS: [&str; 9] = [
    "\u{F0A1E}",
    "\u{F0239}",
    "\u{F0A1B}",
    "\u{F0B79}",
    "\u{F024B}",
    "\u{F0388}",
    "\u{F0567}",
    "\u{F01F0}",
    "\u{F0297}",
];

const ICON_CPU: &str = "\u{F4BC}";
const ICON_MEM: &str = "\u{F035B}";
const ICON_BAT_FULL: &str = "\u{F0079}";
const ICON_BAT_CHG: &str = "\u{F0084}";
const ICON_VOL_HIGH: &str = "\u{F057E}";
const ICON_VOL_MID: &str = "\u{F0580}";
const ICON_VOL_LOW: &str = "\u{F057F}";
const ICON_VOL_MUTE: &str = "\u{F075F}";
const ICON_BRIGHT: &str = "\u{F00DE}";
const ICON_SHELL: &str = "\u{F0F2A}";
const ICON_SHOT: &str = "\u{F0104}";
const ICON_TIME: &str = "\u{F0954}";
const ICON_MON: &str = "\u{F0379}";
const ICON_M0: &str = "\u{F02DA}";
const ICON_M1: &str = "\u{F02DB}";

const TRANSPORT_POLL_INTERVAL: Duration = Duration::from_millis(100);
const TRANSPORT_RETRY_INTERVAL: Duration = Duration::from_secs(2);

// -------- App state ----------------------------------------------------------

struct GpuiBar {
    runtime: BarRuntime,
    scroll: xbar_core::ControlScroll,
    presentation: xbar_core::presentation::PresentationConfig,
    tag_contrast: TagContrastMode,
    process_actions: ProcessActionHandler,
    active_geometry: Option<MonitorGeometry>,
    default_size: Option<gpui::Size<Pixels>>,
    last_scale_factor: Option<f32>,
    geometry_dirty: bool,
    dock: DockBridge,
    _timer_task: Option<Task<()>>,
    _transport_task: Option<Task<()>>,

    // --- Compositor coupling ---
    /// The one background wash this bar paints: the shared fallback color at
    /// the configured opacity when a compositor blends the bar into the
    /// desktop, fully opaque when nothing would.
    background: Rgba,
    background_opacity: Option<f64>,
    translucent: bool,
}

impl gpui_sidebar::ScrollOwner for GpuiBar {
    fn control_scroll(&mut self) -> &mut xbar_core::ControlScroll {
        &mut self.scroll
    }
    fn scroll_edge(&self) -> xbar_core::BarEdge {
        self.presentation.edge
    }
}

impl GpuiBar {
    fn new(
        background: Rgba,
        background_opacity: Option<f64>,
        translucent: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let args: Vec<String> = env::args().collect();
        let shared_path = args.iter().skip(1).last().cloned().unwrap_or_default();
        let mut bar_config = xbar_core::config::BarConfig::load_default().unwrap_or_default();
        let header = bar_config.presentation.apply_desktop_header_profile();
        let background_opacity = if header {
            bar_config.background_opacity.or(Some(0.58))
        } else {
            background_opacity
        };
        let config = ModelConfig {
            initial_theme: bar_config.theme,
            ..ModelConfig::default()
        };
        let runtime = if shared_path.is_empty() {
            BarRuntime::new(config)
        } else {
            let recovery = TransportRecoveryConfig::new(shared_path, TRANSPORT_RETRY_INTERVAL)
                .expect("static transport recovery config is valid");
            BarRuntime::with_managed_transport(config, recovery)
        }
        .expect("gpui bar model configuration is valid");

        let mut dock = DockBridge::new();
        dock.set_edge(bar_config.presentation.edge);
        let mut this = Self {
            runtime,
            scroll: xbar_core::ControlScroll::with_policy(bar_config.presentation.scroll),
            tag_contrast: bar_config.presentation.tag_contrast,
            process_actions: ProcessActionHandler::default(),
            active_geometry: None,
            background,
            background_opacity,
            translucent,
            default_size: None,
            last_scale_factor: None,
            geometry_dirty: false,
            dock,
            presentation: bar_config.presentation,
            _timer_task: None,
            _transport_task: None,
        };
        this.spawn_clock(cx);
        this.spawn_transport_poller(cx);
        this
    }

    fn spawn_clock(&mut self, cx: &mut Context<Self>) {
        let task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let _ = this.update(cx, |this, cx| {
                    let mut update = this.runtime.tick();
                    let dock_update = this.service_dock();
                    update.merge(dock_update);
                    this.handle_runtime_update(update);
                    cx.notify();
                });
            }
        });
        self._timer_task = Some(task);
    }

    fn spawn_transport_poller(&mut self, cx: &mut Context<Self>) {
        let task = cx.spawn(async move |this, cx| {
            loop {
                let mut wait = TRANSPORT_POLL_INTERVAL;
                if this
                    .update(cx, |this, _| {
                        wait = this
                            .dock
                            .next_wake_delay(Instant::now(), TRANSPORT_POLL_INTERVAL);
                    })
                    .is_err()
                {
                    break;
                }
                cx.background_executor().timer(wait).await;
                let _ = this.update(cx, |this, cx| {
                    let mut update = this.runtime.poll_transport();
                    let dock_update = this.service_dock();
                    update.merge(dock_update);
                    this.handle_runtime_update(update);
                    cx.notify();
                });
            }
        });
        self._transport_task = Some(task);
    }

    fn dispatch(&mut self, action: UserAction) {
        let update = self.runtime.dispatch(action);
        self.handle_runtime_update(update);
    }

    fn dispatch_wm(&mut self, action: UserAction) {
        if !self.runtime.view().wm_available {
            debug!("ignoring WM action while the WM projection is unavailable");
            return;
        }
        self.dispatch(action);
    }

    fn service_dock(&mut self) -> RuntimeUpdate {
        let scale_factor = f64::from(self.last_scale_factor.unwrap_or(1.0));
        let snapshot = self.runtime.snapshot();
        self.dock.synchronize(
            &snapshot,
            self.runtime.transport_generation(),
            scale_factor,
            self.presentation.logical_thickness(scale_factor) as f32,
            2.0,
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

    fn dock_hover(&mut self, binding: DockItemBinding, hovered: bool, cx: &mut Context<Self>) {
        if hovered {
            let _ = self.dock.enter(binding);
        } else {
            let _ = self.dock.leave(binding);
        }
        let update = self.service_dock();
        self.handle_runtime_update(update);
        // Replacing the owned task cancels its old 100ms fallback sleep so a
        // newly-created 50ms anchor deadline takes effect immediately.
        self.spawn_transport_poller(cx);
    }

    fn dock_restore(&mut self, binding: DockItemBinding, cx: &mut Context<Self>) {
        let _ = self.dock.request_restore(binding);
        let update = self.service_dock();
        self.handle_runtime_update(update);
        self.spawn_transport_poller(cx);
    }

    fn handle_runtime_update(&mut self, update: RuntimeUpdate) {
        for issue in update.issues {
            warn!("xbar runtime issue: {issue:?}");
        }
        for effect in update.platform_effects {
            match effect {
                BarEffect::ApplyMonitorGeometry(geometry) => {
                    self.active_geometry = Some(geometry);
                    self.geometry_dirty = true;
                }
                BarEffect::ClearMonitorGeometry => {
                    self.active_geometry = None;
                    self.geometry_dirty = true;
                }
                effect @ (BarEffect::Screenshot
                | BarEffect::OpenAudioControl
                | BarEffect::MediaPlayPause) => {
                    if let Err(error) = self.process_actions.handle(effect) {
                        warn!("failed to handle platform effect: {error}");
                    }
                }
                unhandled => warn!("unhandled xbar platform effect: {unhandled:?}"),
            }
        }
    }
}

// -------- Color helpers ------------------------------------------------------

fn rgba_alpha(hex: u32, alpha: f32) -> Rgba {
    let r = ((hex >> 16) & 0xFF) as f32 / 255.0;
    let g = ((hex >> 8) & 0xFF) as f32 / 255.0;
    let b = (hex & 0xFF) as f32 / 255.0;
    Rgba { r, g, b, a: alpha }
}

fn usage_colors(u: f32) -> (Rgba, Rgba) {
    if u <= 30.0 {
        (rgba_alpha(0x1FBF51, 0.9), rgba_alpha(0xFFFFFF, 1.0))
    } else if u <= 60.0 {
        (rgba_alpha(0xF4C20D, 0.9), rgba_alpha(0x000000, 1.0))
    } else if u <= 80.0 {
        (rgba_alpha(0xFF8C1A, 0.9), rgba_alpha(0xFFFFFF, 1.0))
    } else {
        (rgba_alpha(0xE53935, 0.9), rgba_alpha(0xFFFFFF, 1.0))
    }
}

fn battery_colors(pct: f32) -> (Rgba, Rgba) {
    if pct > 50.0 {
        (rgba_alpha(0x1FBF51, 0.9), rgba_alpha(0xFFFFFF, 1.0))
    } else if pct > 20.0 {
        (rgba_alpha(0xF4C20D, 0.9), rgba_alpha(0x000000, 1.0))
    } else {
        (rgba_alpha(0xE53935, 0.9), rgba_alpha(0xFFFFFF, 1.0))
    }
}

fn volume_icon(volume: i32, muted: bool, has_device: bool) -> &'static str {
    if !has_device || muted || volume <= 0 {
        ICON_VOL_MUTE
    } else if volume < 34 {
        ICON_VOL_LOW
    } else if volume < 67 {
        ICON_VOL_MID
    } else {
        ICON_VOL_HIGH
    }
}

fn monitor_num_to_icon(n: i32) -> String {
    match n {
        0 => ICON_M0.to_string(),
        1 => ICON_M1.to_string(),
        n => format!("M{}", n),
    }
}

// -------- Render -------------------------------------------------------------

impl GpuiBar {
    fn tag_colors(&self, index: usize, hovered: bool) -> TagColors {
        let view = self.runtime.view();
        let state = view
            .tags
            .get(index)
            .filter(|_| view.wm_available)
            .map(|tag| VisualState {
                selected: tag.selected || tag.filled,
                urgent: tag.urgent,
                occupied: tag.occupied,
                hovered,
            })
            .unwrap_or_default();
        TagPalette::for_wallpaper(view.theme, view.wallpaper_luminance, self.tag_contrast)
            .colors(state)
    }

    fn render_tag(&self, index: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let icon = TAG_ICONS[index];
        let colors = self.tag_colors(index, false);
        let view = self.runtime.view();
        let occupied = view.wm_available && view.tags.get(index).is_some_and(|tag| tag.occupied);
        let convert = |c: xbar_core::presentation::Rgba| Rgba {
            r: c.red,
            g: c.green,
            b: c.blue,
            a: c.alpha,
        };
        let hovered = self.tag_colors(index, true);
        let hover_bg = convert(hovered.fill);
        let hover_border = convert(hovered.stroke.map_or(hovered.fill, |s| s.color));
        let hover_width = hovered.stroke.map_or(0.0, |s| s.width);
        let hover_foreground = convert(hovered.foreground);
        let border_width = colors.stroke.map_or(0.0, |s| s.width);
        let bg = convert(colors.fill);
        let border_c = convert(colors.stroke.map_or(colors.fill, |s| s.color));
        let text_color = convert(colors.foreground);

        div()
            .id(SharedString::from(format!("tag-{}", index)))
            .relative()
            .w(px(30.))
            .h(px(26.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(6.))
            .bg(bg)
            .border_color(border_c)
            .border(px(border_width))
            .text_color(text_color)
            .text_size(px(11.))
            .child(icon)
            // A shape cue survives selected/urgent/hover colors. Absolute
            // positioning keeps both the icon and the click target unchanged.
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom(px(3.))
                    .flex()
                    .justify_center()
                    .child(div().w(px(6.)).h(px(2.)).rounded(px(1.)).bg(Rgba {
                        a: if occupied { 1.0 } else { 0.0 },
                        ..text_color
                    })),
            )
            .hover(move |s| {
                s.bg(hover_bg)
                    .border_color(hover_border)
                    .border(px(hover_width))
                    .text_color(hover_foreground)
            })
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                if let Some(tag) = TagId::new(index) {
                    this.dispatch_wm(UserAction::ViewTag(tag));
                }
                cx.notify();
            }))
    }

    fn render_pill(
        &self,
        id: &'static str,
        bg: Rgba,
        border_c: Rgba,
        fg: Rgba,
        content: impl Into<SharedString>,
    ) -> impl IntoElement {
        div()
            .id(id)
            .h(px(22.))
            .px(px(7.))
            .py(px(2.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(10.))
            .bg(bg)
            .border_1()
            .border_color(border_c)
            .text_color(fg)
            .text_size(px(11.))
            .child(content.into())
    }

    fn render_usage_pill(&self, id: &'static str, icon: &str, value: f32) -> impl IntoElement {
        let (bg, fg) = usage_colors(value);
        self.render_pill(id, bg, bg, fg, format!("{}  {:.0}%", icon, value))
    }

    fn render_battery_pill(&self) -> impl IntoElement {
        let battery = self.runtime.view().battery;
        let pct = battery
            .percent
            .filter(|_| battery.present)
            .map(|value| value.as_f32());
        let charging = battery.charging;
        let icon = if charging {
            ICON_BAT_CHG
        } else {
            ICON_BAT_FULL
        };
        let (bg, fg) = pct.map_or(
            (rgba_alpha(0x787878, 0.85), rgba_alpha(0xEEEEEE, 1.0)),
            battery_colors,
        );
        let label = pct.map_or_else(|| "--".to_owned(), |value| format!("{value:.0}%"));
        self.render_pill("battery", bg, bg, fg, format!("{icon}  {label}"))
    }

    fn render_brightness_pill(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let label = match self.runtime.view().brightness.percent {
            Some(percent) => format!("{}  {}%", ICON_BRIGHT, percent.rounded()),
            None => format!("{}  --", ICON_BRIGHT),
        };
        let bg = rgba_alpha(0xFDE047, 0.92);
        let border = rgba_alpha(0xFACC15, 1.0);
        let fg = rgba_alpha(0x1F2937, 1.0);

        div()
            .id("brightness")
            .on_hover(cx.listener(|this, hovered: &bool, _, _| {
                gpui_sidebar::hover_control(
                    this,
                    xbar_core::presentation::NodeId::Brightness,
                    *hovered,
                )
            }))
            .h(px(22.))
            .px(px(7.))
            .py(px(2.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(10.))
            .bg(bg)
            .border_1()
            .border_color(border)
            .text_color(fg)
            .text_size(px(11.))
            .child(label)
            .on_click(cx.listener(|this, _ev, _w, cx| {
                this.scroll.reset();
                this.dispatch(UserAction::BrightnessUp);
                cx.notify();
            }))
            .on_aux_click(cx.listener(|this, event: &gpui::ClickEvent, _w, cx| {
                if event.is_right_click() {
                    this.scroll.reset();
                    this.dispatch(UserAction::BrightnessDown);
                    cx.notify();
                }
            }))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                cx.stop_propagation();
                if let Some(input) = gpui_sidebar::scroll_action(
                    this,
                    xbar_core::presentation::NodeId::Brightness,
                    event,
                ) {
                    this.dispatch(
                        if input == xbar_core::presentation::PointerAction::ScrollUp {
                            UserAction::BrightnessUp
                        } else {
                            UserAction::BrightnessDown
                        },
                    );
                    cx.notify();
                }
            }))
    }

    fn render_volume_pill(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let audio = self.runtime.view().audio;
        let (vol, has_dev) = audio
            .volume_percent
            .map_or((0, false), |percent| (i32::from(percent.rounded()), true));
        let muted = audio.muted;
        let icon = volume_icon(vol, muted, has_dev);
        let label = if has_dev {
            format!("{}  {}%", icon, vol)
        } else {
            format!("{}  --", icon)
        };
        let (bg, border, fg) = if muted || !has_dev {
            (
                rgba_alpha(0x787878, 0.85),
                rgba_alpha(0x888888, 1.0),
                rgba_alpha(0xEEEEEE, 1.0),
            )
        } else {
            (
                rgba_alpha(0x14B8A6, 0.9),
                rgba_alpha(0x14B8A6, 1.0),
                rgba_alpha(0xFFFFFF, 1.0),
            )
        };

        div()
            .id("volume")
            .on_hover(cx.listener(|this, hovered: &bool, _, _| {
                gpui_sidebar::hover_control(this, xbar_core::presentation::NodeId::Audio, *hovered)
            }))
            .h(px(22.))
            .px(px(7.))
            .py(px(2.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(10.))
            .bg(bg)
            .border_1()
            .border_color(border)
            .text_color(fg)
            .text_size(px(11.))
            .child(label)
            .on_click(cx.listener(|this, _ev, _w, cx| {
                this.scroll.reset();
                this.dispatch(UserAction::ToggleMute);
                cx.notify();
            }))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _w, cx| {
                cx.stop_propagation();
                if let Some(input) =
                    gpui_sidebar::scroll_action(this, xbar_core::presentation::NodeId::Audio, event)
                {
                    this.dispatch(
                        if input == xbar_core::presentation::PointerAction::ScrollUp {
                            UserAction::VolumeUp
                        } else {
                            UserAction::VolumeDown
                        },
                    );
                    cx.notify();
                }
            }))
    }

    /// Entry point into JWM's own shell surface.
    ///
    /// One pill: it opens the hub, and the hub is itself the page that routes
    /// to applications, notifications, clipboard, calendar and wallpaper. The
    /// bar renders none of that content and keeps no shell state.
    fn render_shell_pill(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        // Grayed rather than hidden: the shell lives in the window manager, so
        // an unreachable one has to look unreachable.
        let available = self.runtime.view().wm_available;
        let bg = if available {
            rgba_alpha(0x7C6CFF, 0.90)
        } else {
            rgba_alpha(0x555B66, 0.70)
        };
        let hover_bg = if available {
            rgba_alpha(0x9688FF, 0.95)
        } else {
            bg
        };
        div()
            .id("shell")
            .h(px(22.))
            .px(px(7.))
            .py(px(2.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(10.))
            .bg(bg)
            .border_1()
            .border_color(bg)
            .text_color(rgba_alpha(0xFFFFFF, if available { 1.0 } else { 0.55 }))
            .text_size(px(12.))
            .child(ICON_SHELL)
            .hover(move |s| s.bg(hover_bg).border_color(hover_bg))
            .on_click(cx.listener(|this, _ev, _w, cx| {
                if this.runtime.view().wm_available {
                    this.dispatch(UserAction::OpenShellHub(ShellRoute::Hub));
                    cx.notify();
                }
            }))
    }

    fn render_screenshot_pill(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let bg = rgba_alpha(0x00CCCC, 0.90);
        let hover_bg = rgba_alpha(0xFF8800, 0.95);
        div()
            .id("screenshot")
            .h(px(22.))
            .px(px(7.))
            .py(px(2.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(10.))
            .bg(bg)
            .border_1()
            .border_color(bg)
            .text_color(rgba_alpha(0xFFFFFF, 1.0))
            .text_size(px(12.))
            .child(ICON_SHOT)
            .hover(move |s| s.bg(hover_bg).border_color(hover_bg))
            .on_click(cx.listener(|this, _ev, _w, cx| {
                this.dispatch(UserAction::Screenshot);
                cx.notify();
            }))
    }

    fn render_time_pill(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let bg = rgba_alpha(0x4DA3FF, 0.9);
        let label = format!("{}  {}", ICON_TIME, self.runtime.view().time);
        div()
            .id("time")
            .h(px(22.))
            .px(px(7.))
            .py(px(2.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(10.))
            .bg(bg)
            .border_1()
            .border_color(bg)
            .text_color(rgba_alpha(0xFFFFFF, 1.0))
            .text_size(px(11.))
            .child(label)
            .on_click(cx.listener(|this, _ev, _w, cx| {
                this.dispatch(UserAction::ToggleSeconds);
                cx.notify();
            }))
    }

    fn render_layout_button(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let open = self.runtime.view().layout_selector_open;
        let pill_color = if open { 0x3CB371 } else { 0xD35400 };
        let bg = rgba_alpha(pill_color, 0.85);
        let border = rgba_alpha(pill_color, 1.0);
        div()
            .id("layout-toggle")
            .h(px(22.))
            .px(px(7.))
            .py(px(2.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(10.))
            .bg(bg)
            .border_1()
            .border_color(border)
            .text_color(rgba_alpha(0xFFFFFF, 1.0))
            .text_size(px(11.))
            .child(self.runtime.view().layout_symbol.to_owned())
            .on_click(cx.listener(|this, _ev, _w, cx| {
                this.dispatch(UserAction::ToggleLayoutSelector);
                cx.notify();
            }))
    }

    fn render_layout_options(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let opts: [(&str, u32); 3] = [("[]=", 0), ("><>", 1), ("[M]", 2)];
        let current = self.runtime.view().layout_symbol.to_owned();

        let mut row = div().flex().flex_row().gap(px(3.));
        for (sym, idx) in opts {
            let is_current = sym == current.as_str();
            let base = if is_current { 0x3CB371 } else { 0x4169E1 };
            let bg = rgba_alpha(base, 0.85);
            let border = rgba_alpha(base, 1.0);
            let item = div()
                .id(SharedString::from(format!("layout-opt-{}", idx)))
                .h(px(26.))
                .px(px(10.))
                .py(px(3.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(10.))
                .bg(bg)
                .border_1()
                .border_color(border)
                .text_color(rgba_alpha(0xFFFFFF, 1.0))
                .text_size(px(11.))
                .child(sym)
                .on_click(cx.listener(move |this, _ev, _w, cx| {
                    this.dispatch_wm(UserAction::SetLayout(LayoutId(idx)));
                    cx.notify();
                }));
            row = row.child(item);
        }
        row
    }

    fn render_monitor_pill(&self) -> impl IntoElement {
        let bg = rgba_alpha(0x9B59B6, 0.9);
        self.render_pill(
            "monitor",
            bg,
            bg,
            rgba_alpha(0xFFFFFF, 1.0),
            format!(
                "{}  {}",
                ICON_MON,
                monitor_num_to_icon(self.runtime.view().monitor.0)
            ),
        )
    }

    fn render_scale_pill(&self) -> impl IntoElement {
        let bg = rgba_alpha(0x787878, 0.88);
        self.render_pill(
            "scale",
            bg,
            bg,
            rgba_alpha(0xFFFFFF, 1.0),
            "s: 1.00".to_string(),
        )
    }

    fn render_minimized_dock(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        gpui_sidebar::render_dock(
            &self.dock,
            self.runtime.view().theme,
            Self::dock_hover,
            Self::dock_restore,
            cx,
        )
    }
}

impl Render for GpuiBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.background.a = xbar_core::background::bar_background_opacity(
            self.runtime.view().blur_status_bar,
            self.background_opacity,
            self.translucent,
        ) as f32;
        let scale_factor = window.scale_factor().max(f32::EPSILON);
        self.default_size
            .get_or_insert_with(|| window.bounds().size);
        let scale_changed = self
            .last_scale_factor
            .is_none_or(|previous| previous.to_bits() != scale_factor.to_bits());
        if self.geometry_dirty || scale_changed {
            self.scroll.reset();
            let default_size = self.default_size.expect("default size is initialized");
            let target_size = self.active_geometry.map_or(default_size, |geometry| {
                xbar_core::BarPlacement::from_bar_geometry(
                    geometry,
                    self.presentation.logical_thickness(f64::from(scale_factor)),
                    f64::from(scale_factor),
                    self.presentation.edge,
                )
                .map_or(default_size, |placement| {
                    size(
                        px(placement.width as f32 / scale_factor),
                        px(placement.height as f32 / scale_factor),
                    )
                })
            });
            // GPUI has no public window-position API. JWM remains responsible
            // for applying geometry.x/y; this frontend applies the logical size.
            window.resize(target_size);
            self.geometry_dirty = false;
            self.last_scale_factor = Some(scale_factor);
        }
        let dock_update = self.service_dock();
        self.handle_runtime_update(dock_update);
        if self.presentation.edge.is_vertical() {
            let dock = self.render_minimized_dock(cx);
            return gpui_sidebar::render(
                &self.runtime.snapshot(),
                &self.presentation,
                self.background,
                dock,
                self.dock.shelf_bounds(),
                Self::dispatch,
                cx,
            )
            .into_any_element();
        }
        if self.presentation.desktop_header {
            return gpui_header::render(
                &self.runtime,
                &self.presentation,
                self.background.a,
                self.translucent,
                Self::dispatch,
                window,
                cx,
            );
        }
        let system = self.runtime.view().system;
        let cpu = system.cpu_percent.map_or(0.0, |value| value.as_f32());
        let mem = system.memory_percent.map_or(0.0, |value| value.as_f32());

        // Workspace row
        let mut tags = div().flex().flex_row().gap(px(2.));
        for i in 0..9 {
            tags = tags.child(self.render_tag(i, cx));
        }

        // Layout selector area
        let layout_btn = self.render_layout_button(cx);
        let layout_options_el = if self.runtime.view().layout_selector_open {
            Some(self.render_layout_options(cx))
        } else {
            None
        };

        // Right side pills
        let right_pills = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.))
            .child(self.render_usage_pill("cpu", ICON_CPU, cpu))
            .child(self.render_usage_pill("mem", ICON_MEM, mem))
            .child(self.render_battery_pill())
            .child(self.render_brightness_pill(cx))
            .child(self.render_volume_pill(cx))
            .child(self.render_shell_pill(cx))
            .child(self.render_screenshot_pill(cx))
            .child(self.render_time_pill(cx))
            .child(self.render_monitor_pill())
            .child(self.render_scale_pill());

        // Left cluster: tags + spacing + layout toggle (+ optional options)
        let mut left = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.))
            .child(tags)
            .child(layout_btn);
        if let Some(opts) = layout_options_el {
            left = left.child(opts);
        }

        let root = div()
            .relative()
            .w_full()
            .h_full()
            .overflow_hidden()
            .font_family(NERD_FONT)
            .text_color(rgba_alpha(0xFFFFFF, 1.0));
        root.child(
            div()
                .relative()
                .w_full()
                .h_full()
                .p(px(2.))
                .pr(px(self
                    .dock
                    .shelf_bounds()
                    .map_or(2.0, |bounds| bounds.width + 8.0)))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .bg(self.background)
                .child(left)
                .child(right_pills),
        )
        .child(self.render_minimized_dock(cx))
        .into_any_element()
    }
}

// -------- main ---------------------------------------------------------------

fn main() {
    let args: Vec<String> = env::args().collect();
    let shared_path = args.iter().skip(1).last().cloned().unwrap_or_default();
    let _ = initialize_logging("gpui_bar", &shared_path);

    // Only `theme` and `background_opacity` of the shared bar config apply
    // here; the rest of this bar's appearance is its own theme.
    let config = xbar_core::config::BarConfig::load_default().unwrap_or_else(|error| {
        warn!("falling back to the default bar config: {error}");
        xbar_core::config::BarConfig::default()
    });

    let translucent = gpui_alpha::detect_translucency();
    let [red, green, blue] = fallback_rgb(config.theme);
    let opacity =
        xbar_core::background::bar_background_opacity(None, config.background_opacity, translucent);
    let background = Rgba {
        r: f32::from(red) / 255.0,
        g: f32::from(green) / 255.0,
        b: f32::from(blue) / 255.0,
        a: opacity as f32,
    };

    application().run(move |cx: &mut App| {
        // Match JWM's configured status_bar_height; width spans the primary
        // display so the bar covers the screen until JWM repositions it.
        let mut height: Pixels = px(config.presentation.logical_thickness(1.0) as f32);
        let mut width: Pixels = cx
            .primary_display()
            .map(|d| d.bounds().size.width)
            .unwrap_or(px(1920.));
        if config.presentation.edge.is_vertical() {
            height = cx
                .primary_display()
                .map(|display| display.bounds().size.height)
                .unwrap_or(px(1080.));
            width = px(config.presentation.logical_thickness(1.0) as f32);
        }

        let bounds = Bounds {
            origin: point(px(0.), px(0.)),
            size: size(width, height),
        };

        let opts = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: None,
            window_background: if translucent {
                WindowBackgroundAppearance::Transparent
            } else {
                WindowBackgroundAppearance::Opaque
            },
            kind: WindowKind::Normal,
            is_resizable: false,
            is_minimizable: false,
            // WM_CLASS = "gpui_bar" — JWM detects this as its status bar
            // (see config_x11.toml: [status_bar] name = "gpui_bar").
            app_id: Some("gpui_bar".into()),
            ..Default::default()
        };

        let window = cx.open_window(opts, move |_w, cx| {
            cx.new(move |cx| GpuiBar::new(background, config.background_opacity, translucent, cx))
        });
        cx.spawn(async move |cx: &mut gpui::AsyncApp| {
            window.await.expect("failed to open window");
            cx.update(|cx| cx.activate(true));
        })
        .detach();
    });
}
