use log::{info, warn};
use relm4::{
    ComponentParts, ComponentSender, Sender, SimpleComponent,
    gtk::{
        self,
        glib::{self, ControlFlow},
        prelude::*,
    },
};
use std::rc::Rc;
use std::time::Duration;

use xbar_core::config::BarConfig;
use xbar_core::controls::PresentationProjector;
use xbar_core::{
    BarEffect, BarRuntime, BarSnapshot, ModelConfig, PlatformEffectHandler, RuntimeUpdate,
    TransportRecoveryConfig, UserAction,
};
use xbar_gtk::{BarSurface, BarTheme, BarWindowPlacement, Dispatch, DispatchCompletion};
use xbar_linux_actions::ProcessActionHandler;

const BAR_NAME: &str = "relm_bar";
const TRANSPORT_RETRY_INTERVAL: Duration = Duration::from_secs(2);
/// How often the shared-memory transport is drained. The bar has no file
/// descriptor to wait on inside the GTK main loop, so it polls.
const TRANSPORT_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug)]
pub enum AppInput {
    /// One projected control was activated. The projection carries the action
    /// already, so this bar never has to name a control to know what a click
    /// on it means.
    Activate(UserAction, Option<DispatchCompletion>),
    PollTransport,
    Tick,
    RefreshSurfaceScale,
}

pub struct AppModel {
    runtime: BarRuntime,
    snapshot: BarSnapshot,
    process_actions: ProcessActionHandler,

    root_window: gtk::ApplicationWindow,
    config: BarConfig,
    translucent: bool,
    surface_scale: i32,
    dispatch: Dispatch,
    theme: BarTheme,
    surface: BarSurface,
    placement: BarWindowPlacement,
}

impl SimpleComponent for AppModel {
    type Init = String;
    type Input = AppInput;
    type Output = ();
    type Root = gtk::ApplicationWindow;
    /// The widget tree is `xbar_gtk`'s, rebuilt from each projection rather
    /// than declared here, so there is nothing for relm4 to track.
    type Widgets = ();

    fn init_root() -> Self::Root {
        gtk::ApplicationWindow::builder()
            .title(BAR_NAME)
            .decorated(false)
            .resizable(true)
            .build()
    }

    fn init(
        shared_path: Self::Init,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let config = BarConfig::load_default().unwrap_or_else(|error| {
            warn!("falling back to the default bar config: {error}");
            BarConfig::default()
        });
        // Sampled once, before the window realizes: whether a surface gets
        // per-pixel alpha is a creation-time decision, so a compositor that
        // arrives or leaves later is not seen until the bar restarts. GDK's
        // X11 backend watches the same _NET_WM_CM_S<n> selection every other
        // bar checks — and owning that selection only says compositing is on,
        // not that jwm will actually blur behind the bar.
        let translucent = gtk::gdk::Display::default()
            .map(|display| display.is_composited() && display.is_rgba())
            .unwrap_or(false);
        let theme = BarTheme::from_config(&config, translucent);
        theme.install();

        // relm4 delivers input through the main loop, so a control can hand
        // its action straight over without re-entering the runtime mid-click.
        let dispatch: Dispatch = {
            let sender = sender.clone();
            Rc::new(move |action, completion| {
                sender.input(AppInput::Activate(action, completion));
            })
        };
        let surface = BarSurface::new(&theme, dispatch.clone());
        root.set_child(Some(surface.widget()));

        root.connect_scale_factor_notify({
            let sender = sender.clone();
            move |_| sender.input(AppInput::RefreshSurfaceScale)
        });
        root.connect_realize({
            let sender = sender.clone();
            move |_| sender.input(AppInput::RefreshSurfaceScale)
        });

        let placement = BarWindowPlacement::new(
            &root,
            &theme.presentation,
            BAR_NAME,
            !shared_path.is_empty(),
        );

        if translucent {
            root.add_css_class("transparent-window");
            root.connect_realize(|window| {
                // Per-pixel alpha instead of an opaque strip: the compositor
                // then blends whatever is behind the bar through its
                // translucent tint. A solid bar keeps GTK's computed opaque
                // region, which is exactly what an opaque strip wants.
                if let Some(surface) = window.surface() {
                    surface.set_opaque_region(None);
                }
                window.queue_draw();
            });
        }

        let mut runtime = if shared_path.is_empty() {
            BarRuntime::new(config.model_config())
        } else {
            let recovery = TransportRecoveryConfig::new(shared_path, TRANSPORT_RETRY_INTERVAL)
                .expect("static transport recovery config is valid");
            BarRuntime::with_managed_transport(config.model_config(), recovery)
        }
        .unwrap_or_else(|error| {
            warn!("falling back to the default model config: {error}");
            BarRuntime::new(ModelConfig::default()).expect("the default model config is valid")
        });
        let mut initial_update = runtime.tick();
        initial_update.merge(runtime.poll_transport());
        let snapshot = runtime.snapshot();

        let mut model = AppModel {
            runtime,
            snapshot,
            process_actions: ProcessActionHandler::default(),
            root_window: root.clone(),
            config,
            translucent,
            surface_scale: xbar_gtk::primary_scale_factor(),
            dispatch,
            theme,
            surface,
            placement,
        };

        model.handle_runtime_update(initial_update);
        model.sync_views();
        spawn_runtime_timers(sender);
        root.present();
        model.refresh_surface_scale();
        model.placement.refresh();

        ComponentParts { model, widgets: () }
    }

    fn update(&mut self, message: Self::Input, _sender: ComponentSender<Self>) {
        match message {
            AppInput::Activate(action, completion) => {
                let accepted = self.dispatch(action);
                if let Some(completion) = completion {
                    let _ = completion.send(accepted);
                }
            }
            AppInput::PollTransport => {
                let update = self.runtime.poll_transport();
                self.handle_runtime_update(update);
            }
            AppInput::Tick => {
                let update = self.runtime.tick();
                self.handle_runtime_update(update);
            }
            AppInput::RefreshSurfaceScale => self.refresh_surface_scale(),
        }
        self.surface.maintain();
    }
}

impl AppModel {
    fn dispatch(&mut self, action: UserAction) -> bool {
        let update = self.runtime.dispatch(action);
        let accepted = !update.has_issues();
        self.handle_runtime_update(update);
        accepted
    }

    fn handle_runtime_update(&mut self, update: RuntimeUpdate) {
        for issue in &update.issues {
            warn!("xbar runtime issue: {issue:?}");
        }
        let needs_redraw = update.needs_redraw();
        for effect in update.platform_effects {
            self.handle_platform_effect(effect);
        }

        if needs_redraw {
            self.snapshot = self.runtime.snapshot();
            self.sync_views();
        }
    }

    fn handle_platform_effect(&mut self, effect: BarEffect) {
        match effect {
            BarEffect::ApplyMonitorGeometry(geometry) => {
                self.placement.apply_geometry(Some(geometry));
            }
            BarEffect::ClearMonitorGeometry => {
                self.placement.apply_geometry(None);
            }
            effect @ (BarEffect::Screenshot
            | BarEffect::OpenAudioControl
            | BarEffect::MediaPlayPause) => {
                if let Err(error) = self.process_actions.handle(effect) {
                    warn!("Failed to handle platform effect: {error}");
                }
            }
            BarEffect::WindowManager(command) => {
                warn!("No WM transport available for command: {command:?}");
            }
            BarEffect::ToggleMute
            | BarEffect::AdjustVolume(_)
            | BarEffect::AdjustBrightness(_)
            | BarEffect::RefreshBattery => {
                warn!("No enabled runtime adapter handled effect: {effect:?}");
            }
        }
    }

    fn sync_views(&self) {
        let presentation =
            PresentationProjector::project(self.snapshot.view(), &self.theme.presentation);
        xbar_gtk::apply_theme_class(&self.root_window, presentation.theme);
        self.surface
            .sync(&self.snapshot, presentation, self.runtime.transport());
    }

    fn refresh_surface_scale(&mut self) {
        let scale = self.root_window.scale_factor().max(1);
        if self.surface_scale == scale {
            return;
        }
        self.surface_scale = scale;
        let focused = self.surface.focused_control();
        self.surface.retire();
        let theme =
            BarTheme::from_config_at_scale(&self.config, self.translucent, f64::from(scale));
        theme.install();
        let surface = BarSurface::new(&theme, self.dispatch.clone());
        self.root_window.set_child(Some(surface.widget()));
        self.surface = surface;
        self.theme = theme;
        self.sync_views();
        self.surface.restore_focus(focused);
        log::debug!(
            "Applied native bar scale {scale}; focus {focused:?} -> {:?}",
            self.surface.focused_control()
        );
        self.placement.refresh();
    }
}

fn spawn_runtime_timers(sender: ComponentSender<AppModel>) {
    let transport_sender = sender.input_sender().clone();
    glib::timeout_add_local(TRANSPORT_POLL_INTERVAL, move || {
        send_timer_input(&transport_sender, AppInput::PollTransport)
    });

    let tick_sender = sender.input_sender().clone();
    glib::timeout_add_seconds_local(1, move || send_timer_input(&tick_sender, AppInput::Tick));
}

fn send_timer_input(sender: &Sender<AppInput>, input: AppInput) -> ControlFlow {
    match sender.send(input) {
        Ok(()) => ControlFlow::Continue,
        Err(_) => ControlFlow::Break,
    }
}

/// Kept as the crate's own entry-point log line, so a session log says which
/// bar came up before any window exists.
pub fn log_startup(app_id: &str) {
    info!("Starting {BAR_NAME} from the shared presentation projection");
    info!("Application ID: {app_id}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_source_stops_when_the_component_input_is_closed() {
        let (sender, receiver) = relm4::channel();
        assert!(matches!(
            send_timer_input(&sender, AppInput::Tick),
            ControlFlow::Continue
        ));
        assert!(matches!(receiver.recv_sync(), Some(AppInput::Tick)));

        drop(receiver);
        assert!(matches!(
            send_timer_input(&sender, AppInput::PollTransport),
            ControlFlow::Break
        ));
    }
}
