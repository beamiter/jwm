//! The bar itself: shared runtime in, shared scene out.
//!
//! This file deliberately owns no widgets. Everything visible is built by
//! `xbar_core`'s layout engine and painted by [`crate::scene`], so this bar
//! shows the same cells, glyphs, and colours as `xcb_bar` and inherits any
//! change made to them.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use anyhow::Result;
use egui::{Color32, FontFamily, Pos2};
use log::{debug, warn};
use x11rb::protocol::xproto::Window;
use xbar_core::glass::fallback_rgb;
use xbar_core::presentation::{
    InteractionState, LayoutEngine, Point, PointerAction, PresentationConfig, Scene, Size,
};
use xbar_core::{
    BarEffect, BarPlacement, BarRuntime, ControlScroll, DockReporter, DockReporterInput,
    DockWindowSpec, ModelConfig, MonitorGeometry, PlatformEffectHandler, RuntimeSchedule,
    RuntimeUpdate, ScrollDelta, ScrollPhase, TransportRecoveryConfig, UserAction, dock_wake_delay,
};
use xbar_linux_actions::ProcessActionHandler;

use crate::platform::X11Session;
use crate::scene::{ClosureMeasurer, SceneStyle};

pub const BAR_NAME: &str = "egui_bar";

/// How often the bar wakes with no input. The runtime ticks its providers once
/// a second; this only has to be short enough that a transport message is not
/// left sitting until the next tick.
const HEARTBEAT: Duration = Duration::from_millis(100);

pub struct EguiBarApp {
    runtime: BarRuntime,
    schedule: RuntimeSchedule,
    presentation: PresentationConfig,
    /// Height asked for when the bar requests its own geometry. Kept apart
    /// from `presentation.bar_height`, which follows the window the manager
    /// actually gave us so the scene always fills it.
    configured_height: f32,
    managed: bool,
    default_monitor_geometry: MonitorGeometry,
    last_strut_placement: Option<BarPlacement>,
    interaction: InteractionState,
    pressed_pointer_button: Option<egui::PointerButton>,
    scroll: ControlScroll,
    scene: Scene,
    style: SceneStyle,
    background_opacity: Option<f64>,
    /// The window's clear colour when it is opaque: the solid background the
    /// scene is painted over.
    fallback: Color32,
    /// True when a compositor blends behind this window and the wgpu surface
    /// can deliver alpha, so the bar presents real per-pixel transparency.
    translucent: bool,
    process_actions: ProcessActionHandler,
    x11: Option<X11Session>,
    window: Option<Window>,
    active_monitor_geometry: Option<MonitorGeometry>,
    last_pixels_per_point: f32,
    dock_reporter: DockReporter,
    /// Projection that owns `interaction`'s pressed/hovered node ids. NodeId
    /// intentionally stays token-sized, so the generation lives beside it.
    dock_interaction_projection: Option<(u64, u64)>,
}

impl EguiBarApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        shared_path: String,
        x11: Option<X11Session>,
        translucent: bool,
    ) -> Result<Self> {
        let config = xbar_core::config::BarConfig::load_default().unwrap_or_else(|error| {
            warn!("falling back to the default bar config: {error}");
            xbar_core::config::BarConfig::default()
        });

        crate::fonts::install(&cc.egui_ctx, &config.font);

        let mut presentation = config.presentation.clone();
        let capsule = presentation.apply_desktop_header_profile();
        let background_opacity = config.background_opacity.or(capsule.then_some(0.58));
        presentation.apply_nerd_font_icons_if_stock();
        let configured_height = presentation.bar_height;

        let managed = !shared_path.is_empty();
        let runtime = if shared_path.is_empty() {
            BarRuntime::new(model_config(&config))?
        } else {
            let recovery = TransportRecoveryConfig::new(shared_path, Duration::from_secs(2))?;
            BarRuntime::with_managed_transport(model_config(&config), recovery)?
        };

        let fallback = fallback_rgb(config.theme);

        let window = crate::platform::window_id(cc)
            .inspect_err(|error| debug!("no X11 window to mark as a dock: {error}"))
            .ok();
        let translucent = translucent
            && x11
                .as_ref()
                .zip(window)
                .is_some_and(|(session, window)| session.window_is_argb(window));
        let default_monitor_geometry = x11
            .as_ref()
            .and_then(|x11| x11.screen_geometry().ok())
            .unwrap_or(MonitorGeometry {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            });
        let scale = f64::from(cc.egui_ctx.pixels_per_point());
        let initial_placement = BarPlacement::at_edge(
            default_monitor_geometry,
            presentation.logical_thickness(scale),
            scale,
            presentation.edge,
        )?;
        send_placement(&cc.egui_ctx, initial_placement);
        if let (Some(x11), Some(window)) = (x11.as_ref(), window) {
            let spec = DockWindowSpec::for_edge(
                BAR_NAME,
                initial_placement,
                default_monitor_geometry,
                presentation.edge,
            );
            if let Err(error) = x11.apply_dock_spec(window, &spec, managed) {
                warn!("could not announce the bar as a dock: {error}");
            }
        }

        Ok(Self {
            runtime,
            schedule: RuntimeSchedule::default(),
            presentation,
            configured_height,
            managed,
            default_monitor_geometry,
            last_strut_placement: Some(initial_placement),
            interaction: InteractionState::default(),
            pressed_pointer_button: None,
            scroll: ControlScroll::with_policy(config.presentation.scroll),
            scene: Scene {
                viewport: Size::new(0.0, 0.0),
                clip: xbar_core::presentation::Rect::new(0.0, 0.0, 0.0, 0.0),
                nodes: Vec::new(),
                hits: Vec::new(),
            },
            style: SceneStyle {
                // An opaque window would expose the startup clear color at
                // the corners even after the bar switched themes.
                capsule: capsule && translucent,
                family: FontFamily::Proportional,
                background_opacity: xbar_core::background::bar_background_opacity(
                    None,
                    background_opacity,
                    translucent,
                ) as f32,
            },
            background_opacity,
            fallback: Color32::from_rgb(fallback[0], fallback[1], fallback[2]),
            translucent,
            process_actions: ProcessActionHandler::default(),
            x11,
            window,
            active_monitor_geometry: None,
            last_pixels_per_point: cc.egui_ctx.pixels_per_point(),
            dock_reporter: DockReporter::new(),
            dock_interaction_projection: None,
        })
    }

    fn synchronize_interaction_projection(&mut self) {
        let view = self.runtime.view();
        let next = view
            .wm_available
            .then_some((view.wm_session_id, view.wm_sequence.unwrap_or_default()));
        if self.dock_interaction_projection != next {
            // A press in generation N must not release against the same token
            // in generation N+1 and pick up the new scene's action.
            self.interaction.clear_hover();
            self.pressed_pointer_button = None;
            self.dock_interaction_projection = next;
        }
    }

    /// Build a complete scene with text measured by the font stack that will
    /// paint it.
    fn build_scene(&self, ctx: &egui::Context, viewport: Size) -> Scene {
        let family = self.style.family.clone();
        let presentation = self.presentation.clone();
        // egui only lends its fonts inside this callback. Nothing in here may
        // touch `ctx` again: the callback already holds the context lock.
        ctx.fonts_mut(|fonts| {
            let fonts = RefCell::new(fonts);
            let measurer = ClosureMeasurer(|text: &str, size: f32| {
                if text.is_empty() || !size.is_finite() || size <= 0.0 {
                    return Size::new(0.0, 0.0);
                }
                let galley = fonts.borrow_mut().layout(
                    text.to_owned(),
                    crate::scene::font_id(size, &family),
                    Color32::WHITE,
                    f32::INFINITY,
                );
                // The painted box, not the advance box — see `galley_extents`.
                // Reporting the advance here reserves too little room for an
                // icon that overhangs it, and the pill then clips its glyph.
                let extent = crate::scene::galley_extents(&galley).size();
                Size::new(extent.x, extent.y)
            });
            LayoutEngine::new(presentation, measurer).build(
                self.runtime.view(),
                viewport,
                &self.interaction,
            )
        })
    }

    /// Feed this frame's pointer state through the scene's hit map.
    ///
    /// Returns true when hover or press feedback changed, so the scene is
    /// rebuilt before this frame is painted, as in `CairoBar`.
    fn handle_pointer(&mut self, ctx: &egui::Context, origin: Pos2) -> bool {
        let pointer = ctx.input(|input| {
            input
                .pointer
                .has_pointer()
                .then(|| input.pointer.latest_pos())
                .flatten()
        });
        let logical = pointer.map(|pos| Point::new(pos.x - origin.x, pos.y - origin.y));

        let mut interaction = self.interaction;
        let mut changed = false;
        let mut actions = Vec::new();
        for event in ctx.input(|input| input.events.clone()) {
            match event {
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    ..
                } => {
                    if pressed {
                        self.scroll.reset();
                    }
                    let point = Point::new(pos.x - origin.x, pos.y - origin.y);
                    let (button_changed, action) = update_pointer_button(
                        &self.scene,
                        &mut interaction,
                        &mut self.pressed_pointer_button,
                        point,
                        button,
                        pressed,
                    );
                    changed |= button_changed;
                    actions.extend(action);
                }
                egui::Event::PointerMoved(pos) => {
                    let point = Point::new(pos.x - origin.x, pos.y - origin.y);
                    self.scroll.hover(
                        self.scene.hit_test(point).map(|hit| hit.id),
                        self.presentation.edge,
                        Instant::now(),
                    );
                }
                egui::Event::PointerGone | egui::Event::WindowFocused(false) => {
                    self.scroll.interrupt(Instant::now());
                }
                egui::Event::MouseWheel { unit, delta, .. } => {
                    if let Some(hit) = logical
                        .and_then(|point| self.scene.hit_test(point))
                        .filter(|hit| hit.scroll_up.is_some() || hit.scroll_down.is_some())
                    {
                        let delta = match unit {
                            egui::MouseWheelUnit::Point => ScrollDelta::Pixels {
                                x: f64::from(delta.x),
                                y: f64::from(delta.y),
                            },
                            egui::MouseWheelUnit::Line => ScrollDelta::Lines {
                                x: f64::from(delta.x),
                                y: f64::from(delta.y),
                            },
                            egui::MouseWheelUnit::Page => ScrollDelta::Pixels {
                                x: f64::from(delta.x * self.scene.viewport.width),
                                y: f64::from(delta.y * self.scene.viewport.height),
                            },
                        };
                        if let Some(input) = self.scroll.step(
                            hit.id,
                            self.presentation.edge,
                            delta,
                            ScrollPhase::Moved,
                            Instant::now(),
                        ) {
                            actions.extend(hit.action(input));
                        }
                    } else {
                        self.scroll.interrupt(Instant::now());
                    }
                }
                _ => {}
            }
        }

        changed |= match logical {
            Some(point) => interaction.update_hover(&self.scene, point),
            None => {
                self.pressed_pointer_button = None;
                interaction.clear_hover()
            }
        };
        self.interaction = interaction;
        for action in actions {
            self.dispatch(ctx, action);
        }
        changed
    }

    fn dispatch(&mut self, ctx: &egui::Context, action: UserAction) {
        let action = match action {
            UserAction::RestoreWindow {
                window,
                wm_session_id,
                minimized_generation,
                geometry,
            } if geometry.is_empty() => UserAction::RestoreWindow {
                window,
                wm_session_id,
                minimized_generation,
                geometry: self.dock_reporter.geometry_for(window),
            },
            action => action,
        };
        let update = self.runtime.dispatch(action);
        self.apply_runtime_update(ctx, update);
    }

    fn synchronize_dock(&mut self) {
        let view = self.runtime.view();
        self.dock_reporter.synchronize(DockReporterInput {
            wm_available: view.wm_available,
            wm_session_id: view.wm_session_id,
            minimized_generation: view.wm_sequence.unwrap_or_default(),
            transport_generation: self.runtime.transport_generation(),
            monitor_geometry: view.geometry,
            minimized_windows: view.minimized_windows,
            scene: &self.scene,
            presentation: &self.presentation,
            hovered: self.interaction.hovered(),
            scale_factor: f64::from(self.last_pixels_per_point),
        });
    }

    fn flush_dock_commands(&mut self, ctx: &egui::Context) {
        let now = std::time::Instant::now();
        for action in self.dock_reporter.pending_actions(now) {
            let update = self.runtime.dispatch(action);
            let accepted = !update.has_issues();
            self.apply_runtime_update(ctx, update);
            if accepted {
                let _ = self.dock_reporter.acknowledge(action, now);
            } else {
                if self.runtime.view().wm_available {
                    self.dock_reporter.record_failure(now);
                } else {
                    self.dock_reporter.reset();
                }
                break;
            }
        }
    }

    fn apply_runtime_update(&mut self, ctx: &egui::Context, update: RuntimeUpdate) {
        for issue in &update.issues {
            warn!("xbar runtime issue: {issue:?}");
        }
        for effect in update.platform_effects {
            match effect {
                BarEffect::ApplyMonitorGeometry(geometry) => {
                    self.active_monitor_geometry = Some(geometry);
                    self.apply_monitor_geometry(ctx, geometry);
                }
                BarEffect::ClearMonitorGeometry => {
                    self.active_monitor_geometry = None;
                    self.apply_output_geometry(ctx);
                }
                effect @ (BarEffect::Screenshot
                | BarEffect::OpenAudioControl
                | BarEffect::MediaPlayPause) => {
                    if let Err(error) = self.process_actions.handle(effect) {
                        warn!("could not run platform effect: {error}");
                    }
                }
                BarEffect::WindowManager(command) => {
                    debug!("no WM transport available for command: {command:?}");
                }
                effect => debug!("no enabled runtime adapter handled effect: {effect:?}"),
            }
        }
    }

    fn requested_thickness(&self, scale: f64) -> f64 {
        // Rendering follows the actual short axis; future geometry keeps the
        // configured logical size or JWM's explicit physical size.
        let mut config = self.presentation.clone();
        config.bar_height = self.configured_height;
        config.logical_thickness(scale)
    }

    fn apply_monitor_geometry(&self, ctx: &egui::Context, geometry: MonitorGeometry) {
        let scale = f64::from(ctx.pixels_per_point());
        match BarPlacement::from_bar_geometry(
            geometry,
            self.requested_thickness(scale),
            scale,
            self.presentation.edge,
        ) {
            Ok(placement) => send_placement(ctx, placement),
            Err(error) => warn!("ignoring invalid monitor placement: {error}"),
        }
    }

    fn apply_output_geometry(&mut self, ctx: &egui::Context) {
        if let Some(geometry) = self.x11.as_ref().and_then(|x11| x11.screen_geometry().ok()) {
            self.default_monitor_geometry = geometry;
        }
        let scale = f64::from(ctx.pixels_per_point());
        match BarPlacement::at_edge(
            self.default_monitor_geometry,
            self.requested_thickness(scale),
            scale,
            self.presentation.edge,
        ) {
            Ok(placement) => send_placement(ctx, placement),
            Err(error) => warn!("ignoring invalid output placement: {error}"),
        }
    }

    fn synchronize_struts(&mut self, ctx: &egui::Context, size: Size) {
        if self.managed {
            return;
        }
        let Some(outer) = ctx.input(|input| input.viewport().outer_rect) else {
            return;
        };
        let scale = ctx.pixels_per_point();
        let placement = BarPlacement {
            x: (outer.min.x * scale).round() as i32,
            y: (outer.min.y * scale).round() as i32,
            width: (size.width * scale).round().max(1.0) as u32,
            height: (size.height * scale).round().max(1.0) as u32,
        };
        if self.last_strut_placement == Some(placement) {
            return;
        }
        if let (Some(x11), Some(window)) = (self.x11.as_ref(), self.window) {
            match x11.screen_geometry().and_then(|root| {
                x11.apply_struts(
                    window,
                    &DockWindowSpec::for_edge(BAR_NAME, placement, root, self.presentation.edge),
                )
            }) {
                Ok(()) => self.last_strut_placement = Some(placement),
                Err(error) => warn!("could not update the bar's struts: {error}"),
            }
        }
    }
}

/// Keep button-state invalidation independent of hover: a stationary press
/// still changes the material in the scene that will be painted this frame.
fn update_pointer_button(
    scene: &Scene,
    interaction: &mut InteractionState,
    pressed_button: &mut Option<egui::PointerButton>,
    point: Point,
    button: egui::PointerButton,
    pressed: bool,
) -> (bool, Option<UserAction>) {
    let input = match button {
        egui::PointerButton::Primary => PointerAction::Primary,
        egui::PointerButton::Secondary => PointerAction::Secondary,
        _ => return (false, None),
    };
    if pressed {
        let changed = if scene.action_at(point, input).is_some() {
            interaction.press(scene, point)
        } else {
            interaction.cancel_press()
        };
        *pressed_button = interaction.pressed().map(|_| button);
        (changed, None)
    } else {
        let changed = interaction.pressed().is_some();
        let action = if *pressed_button == Some(button) {
            interaction.release(scene, point, input)
        } else {
            interaction.cancel_press();
            None
        };
        *pressed_button = None;
        (changed, action)
    }
}

fn send_placement(ctx: &egui::Context, placement: BarPlacement) {
    let scale = ctx.pixels_per_point().max(f32::EPSILON);
    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
        placement.x as f32 / scale,
        placement.y as f32 / scale,
    )));
    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
        placement.width as f32 / scale,
        placement.height as f32 / scale,
    )));
}

impl eframe::App for EguiBarApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        let pixels_per_point = ctx.pixels_per_point();
        if pixels_per_point.to_bits() != self.last_pixels_per_point.to_bits() {
            self.scroll.reset();
            self.last_pixels_per_point = pixels_per_point;
            if let Some(geometry) = self.active_monitor_geometry {
                self.apply_monitor_geometry(&ctx, geometry);
            } else {
                self.apply_output_geometry(&ctx);
            }
            self.interaction.clear_hover();
            self.pressed_pointer_button = None;
        }

        let update = self.schedule.service(&mut self.runtime);
        self.apply_runtime_update(&ctx, update);
        self.synchronize_interaction_projection();

        let viewport = ctx.viewport_rect();
        let size = Size::new(viewport.width(), viewport.height());
        // A window manager may hand the bar a different height than it asked
        // for. Laying the scene out against the window it actually has is what
        // keeps the background filling it edge to edge.
        self.presentation.bar_height = if self.presentation.edge.is_vertical() {
            size.width
        } else {
            size.height
        };
        self.synchronize_struts(&ctx, size);

        self.scene = self.build_scene(&ctx, size);
        self.synchronize_dock();
        if self.handle_pointer(&ctx, viewport.min) {
            self.scene = self.build_scene(&ctx, size);
            self.synchronize_dock();
        }
        self.flush_dock_commands(&ctx);

        // Paint straight onto the background layer: the scene owns every pixel
        // of the bar, so a panel frame would only add margins the layout
        // engine has already accounted for.
        self.style.background_opacity = xbar_core::background::bar_background_opacity(
            self.runtime.view().blur_status_bar,
            self.background_opacity,
            self.translucent,
        ) as f32;
        self.scene.adapt_text_to_background(
            self.runtime.view().theme,
            self.runtime.view().wallpaper_luminance,
            f64::from(self.style.background_opacity),
        );
        let painter = ctx.layer_painter(egui::LayerId::background());
        crate::scene::paint(&painter, viewport.min, &self.scene, &self.style);
        if self.presentation.desktop_header
            && let Some(transport) = self.runtime.transport()
        {
            transport.report_header(self.runtime.view(), &self.scene);
        }

        let now = Instant::now();
        let runtime_wait = self
            .schedule
            .next_service_deadline(&self.runtime, now)
            .saturating_duration_since(now);
        let fallback = HEARTBEAT.min(runtime_wait);
        let wait = dock_wake_delay(now, fallback, self.dock_reporter.next_retry_deadline(now));
        ctx.request_repaint_after(wait);
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        if self.translucent {
            // The compositor blends and blurs behind the bar, so every pixel
            // the scene does not cover must leave the framebuffer clear.
            Color32::TRANSPARENT.to_normalized_gamma_f32()
        } else {
            self.fallback.to_normalized_gamma_f32()
        }
    }
}

fn model_config(config: &xbar_core::config::BarConfig) -> ModelConfig {
    config.model_config()
}

#[cfg(test)]
mod config_tests {
    use super::*;
    use xbar_core::presentation::{HitRegion, NodeId, Rect};

    #[test]
    fn configured_light_theme_seeds_the_egui_model() {
        let config = xbar_core::config::BarConfig::from_toml("theme = 'light'").unwrap();
        let model = xbar_core::BarModel::new(model_config(&config)).unwrap();
        assert_eq!(model.view().theme, xbar_core::ThemeMode::Light);
    }

    #[test]
    fn stationary_button_edges_rebuild_immediately_and_unbound_buttons_stay_unarmed() {
        let scene = Scene {
            viewport: Size::new(80.0, 40.0),
            clip: Rect::new(0.0, 0.0, 80.0, 40.0),
            nodes: Vec::new(),
            hits: vec![HitRegion {
                id: NodeId::Theme,
                bounds: Rect::new(0.0, 0.0, 80.0, 40.0),
                primary: Some(UserAction::ToggleTheme),
                secondary: None,
                scroll_up: None,
                scroll_down: None,
            }],
        };
        let point = Point::new(40.0, 20.0);
        let mut interaction = InteractionState::default();
        let mut held = None;
        interaction.update_hover(&scene, point);
        for (button, pressed, expected) in [
            (egui::PointerButton::Primary, true, (true, None)),
            // A mismatched release cancels and must erase the pressed ring.
            (egui::PointerButton::Secondary, false, (true, None)),
            // Primary-only controls must not look armed by a right press.
            (egui::PointerButton::Secondary, true, (false, None)),
            (egui::PointerButton::Secondary, false, (false, None)),
            (egui::PointerButton::Primary, true, (true, None)),
            (
                egui::PointerButton::Primary,
                false,
                (true, Some(UserAction::ToggleTheme)),
            ),
        ] {
            assert_eq!(
                update_pointer_button(&scene, &mut interaction, &mut held, point, button, pressed),
                expected
            );
            assert!(!interaction.update_hover(&scene, point));
        }
        assert_eq!(interaction.pressed(), None);
        assert_eq!(held, None);
    }
}
