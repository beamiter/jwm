// The shared GPUI renderers use the name `gpui`. Kit re-exports the same types.
extern crate gpui_kit as gpui;

#[path = "../../gpui_alpha.rs"]
mod gpui_alpha;
#[path = "../../gpui_header.rs"]
mod gpui_header;
#[path = "../../gpui_sidebar.rs"]
mod gpui_sidebar;

use std::convert::Infallible;
use std::time::{Duration, Instant};

use gpui_kit::component::{Theme, status_bar::StatusBar};
use gpui_kit::layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions};
use gpui_kit::{
    App, AppContext, Bounds, Context, IntoElement, ParentElement, Pixels, Render, Rgba, Size,
    Styled, Task, Window, WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions,
    point, px, size, transparent_black,
};
use xbar_core::config::BarConfig;
use xbar_core::presentation::PresentationConfig;
use xbar_core::{
    BarEdge, BarPlacement, BarRuntime, ControlScroll, DockBridge, DockItemBinding, MonitorGeometry,
    RuntimeSchedule, RuntimeUpdate, ThemeMode, TransportRecoveryConfig, UserAction,
};
use xbar_linux_actions::{EffectRouter, GeometryRequest};

const APP_ID: &str = env!("CARGO_PKG_NAME");
const POLL_INTERVAL: Duration = Duration::from_millis(100);

struct KitBar {
    runtime: BarRuntime,
    schedule: RuntimeSchedule,
    effects: EffectRouter,
    config: PresentationConfig,
    scroll: ControlScroll,
    dock: DockBridge,
    poller: Task<()>,
    geometry: Option<MonitorGeometry>,
    display: Bounds<Pixels>,
    requested_size: Option<Size<Pixels>>,
    scale: f32,
    translucent: bool,
    opacity: Option<f64>,
}

impl gpui_sidebar::ScrollOwner for KitBar {
    fn control_scroll(&mut self) -> &mut ControlScroll {
        &mut self.scroll
    }

    fn scroll_edge(&self) -> BarEdge {
        self.config.edge
    }
}

impl KitBar {
    fn new(
        runtime: BarRuntime,
        mut config: BarConfig,
        display: Bounds<Pixels>,
        translucent: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        if config.presentation.apply_desktop_header_profile() {
            config.background_opacity.get_or_insert(0.58);
        }
        let mut dock = DockBridge::new();
        dock.set_edge(config.presentation.edge);
        Self {
            runtime,
            schedule: RuntimeSchedule::default(),
            effects: EffectRouter::default(),
            scroll: ControlScroll::with_policy(config.presentation.scroll),
            config: config.presentation,
            dock,
            poller: Self::poll(cx),
            geometry: None,
            display,
            requested_size: None,
            scale: 1.0,
            translucent,
            opacity: config.background_opacity,
        }
    }

    fn poll(cx: &Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            while let Ok(wait) = this.update(cx, Self::service) {
                cx.background_executor().timer(wait).await;
            }
        })
    }

    fn service(&mut self, cx: &mut Context<Self>) -> Duration {
        let mut update = self.schedule.service(&mut self.runtime);
        if self.config.visibility.minimized_windows {
            self.dock.synchronize(
                &self.runtime.snapshot(),
                self.runtime.transport_generation(),
                self.scale.into(),
                self.config.logical_thickness(self.scale.into()) as f32,
                10.0,
            );
            let now = Instant::now();
            for action in self.dock.pending_actions(now) {
                let result = self.runtime.dispatch(action);
                let failed = result.has_issues();
                update.merge(result);
                if failed {
                    self.dock.record_failure(now);
                    break;
                }
                self.dock.acknowledge(action, now);
            }
        }
        if self.apply(update) {
            cx.notify();
        }
        let now = Instant::now();
        let wait = self
            .schedule
            .next_service_deadline(&self.runtime, now)
            .saturating_duration_since(now)
            .min(POLL_INTERVAL);
        self.dock.next_wake_delay(now, wait)
    }

    fn apply(&mut self, update: RuntimeUpdate) -> bool {
        let previous = self.geometry;
        let changed = self
            .effects
            .route(update, |request| {
                self.geometry = match request {
                    GeometryRequest::Apply(geometry) => Some(geometry),
                    GeometryRequest::Clear => None,
                };
                Ok::<_, Infallible>(())
            })
            .unwrap();
        if self.geometry != previous {
            self.scroll.reset();
            return true;
        }
        changed
    }

    fn dispatch(&mut self, action: UserAction) {
        let update = self.runtime.dispatch(action);
        self.apply(update);
    }

    fn dock_hover(&mut self, binding: DockItemBinding, hovered: bool, cx: &mut Context<Self>) {
        let changed = if hovered {
            self.dock.enter(binding)
        } else {
            self.dock.leave(binding)
        };
        if changed {
            // Cancel the old sleep so the preview's earlier deadline takes effect.
            self.poller = Self::poll(cx);
            cx.notify();
        }
    }

    fn dock_restore(&mut self, binding: DockItemBinding, cx: &mut Context<Self>) {
        if self.dock.request_restore(binding) {
            self.poller = Self::poll(cx);
            cx.notify();
        }
    }
}

impl Render for KitBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let scale = window.scale_factor();
        if self.scale != scale {
            self.scale = scale;
            self.scroll.reset();
            self.poller = Self::poll(cx);
        }
        // JWM positions the window. GPUI takes its size in logical pixels.
        let bounds = bar_bounds(self.display, &self.config, self.geometry, scale);
        // A tiling compositor may keep its own size. Only request a change once.
        if self.requested_size != Some(bounds.size) {
            self.requested_size = Some(bounds.size);
            if window.bounds().size != bounds.size {
                window.resize(bounds.size);
            }
        }

        let snapshot = self.runtime.snapshot();
        let alpha = xbar_core::background::bar_background_opacity(
            snapshot.blur_status_bar,
            self.opacity,
            self.translucent,
        ) as f32;
        if self.config.edge.is_vertical() {
            let dock = gpui_sidebar::render_dock(
                &self.dock,
                snapshot.theme,
                Self::dock_hover,
                Self::dock_restore,
                cx,
            );
            return gpui_sidebar::render(
                &snapshot,
                &self.config,
                background(snapshot.theme, alpha),
                dock,
                self.dock.shelf_bounds(),
                Self::dispatch,
                cx,
            )
            .into_any_element();
        }

        // Keep the Kit container flush with the shared header's hit rectangles.
        StatusBar::new()
            .size_full()
            .p_0()
            .border_0()
            .bg(transparent_black())
            .child(gpui_header::render(
                &self.runtime,
                &self.config,
                alpha,
                Self::dispatch,
                window,
                cx,
            ))
            .into_any_element()
    }
}

fn background(theme: ThemeMode, alpha: f32) -> Rgba {
    let [r, g, b] = xbar_core::glass::fallback_rgb(theme);
    Rgba {
        r: f32::from(r) / 255.,
        g: f32::from(g) / 255.,
        b: f32::from(b) / 255.,
        a: alpha,
    }
}

fn bar_bounds(
    mut display: Bounds<Pixels>,
    config: &PresentationConfig,
    geometry: Option<MonitorGeometry>,
    scale: f32,
) -> Bounds<Pixels> {
    let thickness = config.logical_thickness(scale.into());
    if let Some(geometry) = geometry
        && let Ok(placement) =
            BarPlacement::from_bar_geometry(geometry, thickness, scale.into(), config.edge)
    {
        let logical = |value: f32| px(value / scale);
        return Bounds::new(
            point(logical(placement.x as f32), logical(placement.y as f32)),
            size(
                logical(placement.width as f32),
                logical(placement.height as f32),
            ),
        );
    }
    let thickness = px(thickness as f32);
    if config.edge.is_vertical() {
        let width = thickness.min(display.size.width);
        if config.edge == BarEdge::Right {
            display.origin.x = display.right() - width;
        }
        display.size.width = width;
    } else {
        let height = thickness.min(display.size.height);
        if config.edge == BarEdge::Bottom {
            display.origin.y = display.bottom() - height;
        }
        display.size.height = height;
    }
    display
}

// JWM classifies the surface as soon as its role is created. An xdg_toplevel
// may still have an empty app ID while GPUI initializes its GPU renderer.
fn wayland_panel(edge: BarEdge, padding: Pixels) -> WindowKind {
    let anchor = match edge {
        BarEdge::Top => Anchor::TOP | Anchor::LEFT | Anchor::RIGHT,
        BarEdge::Bottom => Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT,
        BarEdge::Left => Anchor::LEFT | Anchor::TOP | Anchor::BOTTOM,
        BarEdge::Right => Anchor::RIGHT | Anchor::TOP | Anchor::BOTTOM,
    };
    WindowKind::LayerShell(LayerShellOptions {
        namespace: APP_ID.into(),
        layer: Layer::Top,
        anchor,
        margin: Some((padding, padding, padding, padding)),
        // JWM owns the workspace reservation and the shared shell panels.
        exclusive_zone: Some(px(-1.)),
        keyboard_interactivity: KeyboardInteractivity::None,
        ..Default::default()
    })
}

// Wayland gives GPUI display-local logical bounds using the integer wl_output
// scale. JWM's launch rectangle is in physical pixels. Compare the complete
// rectangle in a single scale, and do not guess between multiple matches.
fn unique_requested_display<T>(
    displays: impl IntoIterator<Item = T>,
    request: MonitorGeometry,
    bounds: impl Fn(&T) -> Bounds<Pixels>,
) -> Option<T> {
    if request.width == 0 || request.height == 0 {
        return None;
    }
    let mut matches = displays.into_iter().filter(|display| {
        let actual = bounds(display);
        (1..=8).any(|scale| {
            let scale = scale as f32;
            actual.origin == point(px(request.x as f32 / scale), px(request.y as f32 / scale))
                && actual.size
                    == size(
                        px(request.width as f32 / scale),
                        px(request.height as f32 / scale),
                    )
        })
    });
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args().skip(1).next_back().unwrap_or_default();
    let _ = xbar_core::logging::init(APP_ID, &path);
    let config = BarConfig::load_default()?;
    let runtime = if path.is_empty() {
        BarRuntime::new(config.model_config())?
    } else {
        BarRuntime::with_managed_transport(
            config.model_config(),
            TransportRecoveryConfig::with_default_retry(path)?,
        )?
    };
    let managed = std::env::var_os("JWM_MONITOR_ID").is_some();
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            let wayland = cx.compositor_name() == "Wayland";
            let translucent = wayland || gpui_alpha::detect_translucency();
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            Theme::update(cx, |theme| {
                theme.background = if translucent {
                    transparent_black()
                } else {
                    background(config.theme, 1.).into()
                };
            });
            let env_number = |name| std::env::var(name).ok()?.parse::<i32>().ok();
            let env_pixels = |name| env_number(name).map(|value| px(value as f32));
            let explicit_output = if managed && wayland {
                match (
                    env_number("JWM_BAR_OUTPUT_X"),
                    env_number("JWM_BAR_OUTPUT_Y"),
                    env_number("JWM_BAR_OUTPUT_WIDTH"),
                    env_number("JWM_BAR_OUTPUT_HEIGHT"),
                ) {
                    (Some(x), Some(y), Some(width), Some(height)) => {
                        MonitorGeometry::from_raw(x, y, width, height).and_then(|rect| {
                            unique_requested_display(cx.displays(), rect, |display| {
                                display.bounds()
                            })
                        })
                    }
                    _ => None,
                }
            } else {
                None
            };
            let output = explicit_output
                .or_else(|| {
                    env_pixels("JWM_BAR_OUTPUT_X")
                        .zip(env_pixels("JWM_BAR_OUTPUT_Y"))
                        .and_then(|(x, y)| {
                            cx.displays()
                                .into_iter()
                                .find(|d| d.bounds().origin == point(x, y))
                        })
                })
                .or_else(|| cx.primary_display());
            let mut display = output
                .as_ref()
                .map(|d| d.bounds())
                .unwrap_or_else(|| Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1080.))));
            let kind = if managed && wayland {
                let max_padding =
                    ((display.size.width.min(display.size.height) - px(1.)) / 2.).max(px(0.));
                let padding = env_pixels("JWM_BAR_PADDING")
                    .unwrap_or_default()
                    .clamp(px(0.), max_padding);
                display = display.inset(padding);
                wayland_panel(config.presentation.edge, padding)
            } else {
                WindowKind::Normal
            };
            let bounds = bar_bounds(display, &config.presentation, None, 1.);
            let options = WindowOptions {
                app_id: Some(APP_ID.into()),
                kind,
                display_id: output.map(|d| d.id()),
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: None,
                focus: false,
                is_resizable: false,
                is_minimizable: false,
                window_background: if translucent {
                    WindowBackgroundAppearance::Transparent
                } else {
                    WindowBackgroundAppearance::Opaque
                },
                ..Default::default()
            };
            let opened = gpui_kit::open_window(options, cx, move |_, cx| {
                cx.new(move |cx| KitBar::new(runtime, config, display, translucent, cx))
            });
            cx.spawn(async move |cx| {
                if let Err(error) = opened.await {
                    log::error!("Failed to open {APP_ID}: {error}");
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
        });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requested_wayland_output_matches_scaled_odd_and_negative_origins() {
        let first = Bounds::new(point(px(0.), px(0.)), size(px(1024.), px(768.)));
        let second = Bounds::new(point(px(-512.5), px(1.5)), size(px(512.), px(384.)));
        let request = MonitorGeometry {
            x: -1025,
            y: 3,
            width: 1024,
            height: 768,
        };
        assert_eq!(
            unique_requested_display([first, second], request, |bounds| *bounds),
            Some(second)
        );
    }

    #[test]
    fn requested_wayland_output_does_not_guess_between_matching_rectangles() {
        let first = Bounds::new(point(px(1024.), px(0.)), size(px(1024.), px(768.)));
        let second = Bounds::new(point(px(512.), px(0.)), size(px(512.), px(384.)));
        let request = MonitorGeometry {
            x: 1024,
            y: 0,
            width: 1024,
            height: 768,
        };
        assert!(unique_requested_display([first, second], request, |bounds| *bounds).is_none());
        let wrong_size = Bounds::new(point(px(512.), px(0.)), size(px(500.), px(384.)));
        assert!(unique_requested_display([wrong_size], request, |bounds| *bounds).is_none());
    }

    #[test]
    fn wayland_layer_identifies_the_bar_without_reserving_space_twice() {
        for (edge, opposite) in [
            (BarEdge::Top, Anchor::BOTTOM),
            (BarEdge::Bottom, Anchor::TOP),
            (BarEdge::Left, Anchor::RIGHT),
            (BarEdge::Right, Anchor::LEFT),
        ] {
            let WindowKind::LayerShell(options) = wayland_panel(edge, px(5.)) else {
                panic!("managed Wayland bars must advertise a layer role");
            };
            assert_eq!(options.namespace, "gpui_kit_bar");
            assert_eq!(options.anchor, Anchor::all() - opposite);
            assert_eq!(options.exclusive_zone, Some(px(-1.)));
            assert_eq!(options.margin, Some((px(5.), px(5.), px(5.), px(5.))));
        }
    }

    #[test]
    fn standalone_bounds_follow_all_four_display_edges() {
        let display = Bounds::new(point(px(-800.), px(20.)), size(px(800.), px(600.)));
        for (edge, x, y, width, height) in [
            (BarEdge::Top, -800., 20., 800., 30.),
            (BarEdge::Bottom, -800., 590., 800., 30.),
            (BarEdge::Left, -800., 20., 30., 600.),
            (BarEdge::Right, -30., 20., 30., 600.),
        ] {
            let config = PresentationConfig {
                edge,
                physical_thickness: Some(60),
                ..Default::default()
            };
            assert_eq!(
                bar_bounds(display, &config, None, 2.),
                Bounds::new(point(px(x), px(y)), size(px(width), px(height)))
            );
        }
    }

    #[test]
    fn managed_bounds_use_jwm_padding_and_convert_physical_pixels_once() {
        let geometry = MonitorGeometry {
            x: 12,
            y: 540,
            width: 1176,
            height: 600,
        };
        let mut config = PresentationConfig {
            edge: BarEdge::Bottom,
            physical_thickness: Some(48),
            ..Default::default()
        };
        assert_eq!(
            bar_bounds(Bounds::default(), &config, Some(geometry), 1.5),
            Bounds::new(point(px(8.), px(360.)), size(px(784.), px(32.)))
        );

        config.edge = BarEdge::Right;
        let side = MonitorGeometry {
            x: 1140,
            y: 12,
            width: 48,
            height: 576,
        };
        assert_eq!(
            bar_bounds(Bounds::default(), &config, Some(side), 1.5),
            Bounds::new(point(px(760.), px(8.)), size(px(32.), px(384.)))
        );
    }
}
