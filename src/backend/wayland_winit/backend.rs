use crate::backend::api::{
    Backend, BackendDiagnostics, Capabilities, ColorAllocator, CompositorAnnotation,
    CompositorBenchmark, CompositorControl, CompositorMedia, CompositorWindowEffects,
    CompositorWorkspaceEffects, CursorProvider, DisplayControl, EventHandler, InputOps, KeyOps,
    OutputOps, PropertyOps, RenderScheduler, SystemUiOverlay, WindowOps,
};
use crate::backend::common_define::WindowId;
use crate::backend::error::BackendError;
use crate::backend::wayland::nested::{self, Host, NestedState, pop_pending_event};
use crate::backend::wayland::state::JwmWaylandState;
use crate::backend::{wayland_dummy_ops, wayland_key_ops};
use crate::sync_ext::MutexExt;

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::Id;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::{Color32F, ImportEgl};
use smithay::backend::winit::{
    self as smithay_winit, WinitEvent, WinitEventLoop, WinitGraphicsBackend,
};
use smithay::output::Output;
use smithay::reexports::calloop::EventLoop;
use smithay::reexports::wayland_server::{Display, DisplayHandle};
use smithay::utils::{Physical, Rectangle};

use nested::SharedState;

pub struct WaylandWinitBackend {
    child_environment: crate::child_environment::ChildEnvironment,
    event_loop: EventLoop<'static, JwmWaylandState>,
    state: Box<NestedState>,

    flush_pending: Arc<AtomicBool>,

    shared: Arc<Mutex<SharedState>>,
    exit_requested: Arc<AtomicBool>,

    output: Output,
    winit_backend: WinitGraphicsBackend<GlesRenderer>,
    eva_output_probe: crate::backend::eva_x11_output::EvaX11OutputProbe,
    host_surface_presented: bool,
    damage_tracker: OutputDamageTracker,

    drag: Option<nested::Drag>,
    scene: nested::Scene,
    /// Stable identity keeps a static lock shield damage-free.
    lock_shield_id: Id,
    needs_render: bool,
    screenshot_requests: crate::backend::compositor_common::screenshot::ScreenshotQueue,

    input_ops: wayland_dummy_ops::SharedInputOps,
    key_ops: wayland_key_ops::BindingAwareKeyOps,
    cursor_provider: Box<dyn CursorProvider>,

    // NOTE: Field drop order matters.
    // On some EGL stacks (notably NVIDIA + egl-wayland), the EGL display drop path may call
    // `eglUnbindWaylandDisplayWL`, which expects the Wayland `wl_display` to still be alive.
    // Keep `display`/`display_handle` *after* the EGL/GLES renderer (`winit_backend`) so they
    // outlive it; declaring them first previously segfaulted on clean shutdown.
    _display: Rc<RefCell<Display<JwmWaylandState>>>,
    _display_handle: DisplayHandle,
}

unsafe impl Send for WaylandWinitBackend {}

impl WaylandWinitBackend {
    fn render_if_needed(&mut self) -> Result<(), BackendError> {
        let state = self.state.get_mut();
        self.needs_render |= self.scene.needs_frame();
        if !self.needs_render && !state.needs_redraw {
            return Ok(());
        }
        let Some(mode) = self.output.current_mode() else {
            return Ok(());
        };
        let out_w = mode.size.w;
        let out_h = mode.size.h;
        let locked_epoch = state.session_locked.then_some(state.session_lock_epoch);
        let frame = self.scene.build(
            self.winit_backend.renderer(),
            state,
            &self.output,
            &self.shared,
            (out_w, out_h),
            locked_epoch.map(|_| self.lock_shield_id.clone()),
        );
        // NOTE: `WinitGraphicsBackend::buffer_age()` is only meaningful *after* binding.
        // Querying it before bind will call `eglQuerySurface` while no surface is current on
        // some drivers (notably NVIDIA), which can spam `EGL_BAD_SURFACE` and break damage logic.
        // Using `age = 0` forces a conservative full redraw.
        let age = 0;

        let submit_damage: Option<Vec<Rectangle<i32, Physical>>>;
        {
            let (renderer, mut fb) = self
                .winit_backend
                .bind()
                .map_err(|e| BackendError::Other(Box::new(e)))?;

            let res = self
                .damage_tracker
                .render_output(
                    renderer,
                    &mut fb,
                    age,
                    &frame.elements,
                    Color32F::new(0.0, 0.0, 0.0, 1.0),
                )
                .map_err(|e| BackendError::Other(Box::new(e)))?;

            submit_damage = res.damage.cloned();
            crate::backend::wayland::capture::drain(
                renderer,
                &fb,
                &mut self.screenshot_requests,
                out_w as u32,
                out_h as u32,
                Host::Winit,
            );
        }

        if let Err(err) = self.winit_backend.submit(submit_damage.as_deref()) {
            self.host_surface_presented = false;
            log::warn!("[wayland-winit] submit failed: {err:?}");
            self.needs_render = true;
            return Ok(());
        }

        self.host_surface_presented = true;
        // The host presents what was just submitted: a locked frame pays the
        // pending session lock its `locked` confirmation.
        if let Some(epoch) = locked_epoch {
            let output_name = self.output.name();
            state.note_locked_frame_presented(&output_name, epoch);
        }

        frame.presented(&self.output, state, &mut self.scene.panel);
        self.needs_render = false;
        state.needs_redraw = false;
        state.request_client_flush();
        Ok(())
    }

    pub fn new() -> Result<Self, BackendError> {
        let host = Host::Winit;
        let mut server = nested::Server::new(host)?;
        let shared = Arc::new(Mutex::new(SharedState::new()));

        let (mut winit_backend, winit_event_loop): (
            WinitGraphicsBackend<GlesRenderer>,
            WinitEventLoop,
        ) = smithay_winit::init::<GlesRenderer>()
            .map_err(|e| BackendError::Message(format!("winit init failed: {e}")))?;
        winit_backend.window().set_title("JWM (wayland-winit)");

        // Default the nested window to the current monitor's full resolution
        // instead of smithay's hardcoded 1280x800. A plain inner-size request is
        // ignored by Wayland hosts (the compositor owns window sizing), so go
        // borderless-fullscreen on the current monitor; this works on both X11 and
        // Wayland hosts. The WinitEvent::Resized handler picks up the real size.
        winit_backend.window().set_fullscreen(Some(
            smithay::reexports::winit::monitor::Fullscreen::Borderless(None),
        ));

        log::info!(
            "[wayland-winit] host window created (initial size: {:?})",
            winit_backend.window_size()
        );

        server.start_xwayland()?;
        let _ = winit_backend
            .renderer()
            .bind_wl_display(&server.display_handle);

        let size = winit_backend.window_size();
        let output = host.create_output(server.state.get_mut(), &shared, (size.w, size.h));

        let exit_requested = Arc::new(AtomicBool::new(false));
        {
            let exit_requested = exit_requested.clone();
            let shared = shared.clone();
            let output_clone = output.clone();

            server
                .event_loop
                .handle()
                .insert_source(winit_event_loop, move |event, _, state| {
                    match event {
                        WinitEvent::Focus(focused) => {
                            host.focus(state, &shared, focused);
                        }
                        WinitEvent::CloseRequested => {
                            exit_requested.store(true, Ordering::SeqCst);
                        }
                        WinitEvent::Resized { size, .. } => {
                            host.resize_output(state, &shared, &output_clone, (size.w, size.h));
                        }
                        WinitEvent::Redraw => {
                            state.needs_redraw = true;
                        }
                        WinitEvent::Input { 0: event } => {
                            nested::process_input(event, state, &shared);

                            // Input events can enqueue Wayland protocol messages; flush them promptly.
                            state.request_client_flush();
                        }
                    }
                })
                .map_err(|e| {
                    BackendError::Message(format!("calloop insert_source(winit) failed: {e}"))
                })?;
        }

        let (input_ops, key_ops) = nested::input_ops(&shared)?;
        let backend = Self {
            child_environment: server.child_environment,
            event_loop: server.event_loop,
            state: server.state,
            _display: server.display,
            _display_handle: server.display_handle,
            flush_pending: server.flush_pending,
            shared,
            exit_requested,

            output: output.clone(),
            winit_backend,
            eva_output_probe: crate::backend::eva_x11_output::EvaX11OutputProbe::new(),
            host_surface_presented: false,
            damage_tracker: OutputDamageTracker::from_output(&output),

            drag: None,
            scene: nested::Scene::new(),
            lock_shield_id: Id::new(),
            needs_render: true,
            screenshot_requests: Default::default(),
            input_ops,
            key_ops,
            cursor_provider: Box::new(wayland_dummy_ops::DummyCursorProvider),
        };

        // We render our own cursor; hide host cursor.
        backend.winit_backend.window().set_cursor_visible(false);

        Ok(backend)
    }
}

impl CompositorBenchmark for WaylandWinitBackend {}
impl BackendDiagnostics for WaylandWinitBackend {
    fn compositor_xwayland_status(&self) -> Option<crate::backend::api::XWaylandStatus> {
        Some(self.state.borrow().xwayland_status())
    }

    fn compositor_protocol_bind_counts(&self) -> Vec<crate::backend::api::ProtocolBindStatus> {
        self.state.borrow().protocol_bind_counts_snapshot()
    }
}
impl CompositorControl for WaylandWinitBackend {}
impl CompositorMedia for WaylandWinitBackend {
    fn take_screenshot_to_file(&mut self, path: &std::path::Path) -> Result<bool, BackendError> {
        self.screenshot_requests
            .request_full(path.to_path_buf().into())
            .map_err(|error| BackendError::Message(error.to_string()))?;
        self.needs_render = true;
        Ok(true)
    }
    fn take_screenshot_region_to_file(
        &mut self,
        path: &std::path::Path,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    ) -> Result<bool, BackendError> {
        self.screenshot_requests
            .request_region(path.to_path_buf().into(), x, y, width, height)
            .map_err(|error| BackendError::Message(error.to_string()))?;
        self.needs_render = true;
        Ok(true)
    }
    fn take_screenshot_to_memory(
        &mut self,
        target: crate::backend::compositor_common::screenshot::ScreenshotMemorySender,
    ) -> Result<bool, BackendError> {
        self.screenshot_requests
            .request_full(
                crate::backend::compositor_common::screenshot::ScreenshotDestination::Memory(
                    target,
                ),
            )
            .map_err(|error| BackendError::Message(error.to_string()))?;
        self.needs_render = true;
        Ok(true)
    }
}
impl CompositorWorkspaceEffects for WaylandWinitBackend {
    nested::expose_effects!();

    fn compositor_set_snap_preview(&mut self, target: Option<(f32, f32, f32, f32)>) {
        if self.scene.snap.set(target) {
            self.request_render();
        }
    }

    fn compositor_set_pair_palette(&mut self, palette: Option<crate::backend::api::PairPalette>) {
        nested::set_pair_menu(self.state.get_mut(), &self.shared, palette.is_some());
        if self.scene.pair_divider.set_palette(palette) {
            self.request_render();
        }
    }
    fn compositor_set_pair_divider(&mut self, state: Option<crate::backend::api::PairDivider>) {
        self.shared.lock_safe().pair_divider = state;
        if self.scene.pair_divider.set(state) {
            self.request_render();
        }
    }
    fn compositor_pair_divider(&self) -> Option<crate::backend::api::PairDivider> {
        self.scene.pair_divider.state()
    }

    fn compositor_set_snap_hint(&mut self, hint: Option<crate::backend::api::SnapHint>) {
        if self.scene.snap.hint(hint) {
            self.request_render();
        }
    }

    fn compositor_clear_snap_preview_immediate(&mut self) {
        if self.scene.snap.clear() {
            self.request_render();
        }
    }

    fn compositor_supports_eva_overlay(&self) -> bool {
        let state = self.state.borrow();
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let window = self.winit_backend.window();
        let size = self.winit_backend.window_size();
        let host = window
            .window_handle()
            .ok()
            .is_some_and(|handle| match handle.as_raw() {
                RawWindowHandle::Xlib(handle) => u32::try_from(handle.window)
                    .ok()
                    .is_some_and(|xid| self.eva_output_probe.visible(Some(xid))),
                RawWindowHandle::Xcb(handle) => {
                    self.eva_output_probe.visible(Some(handle.window.get()))
                }
                // Wayland deliberately does not expose global DPMS or minimized
                // state. A configured, submitted and keyboard-focused host is
                // locally presentable; loss of focus revokes this evidence.
                RawWindowHandle::Wayland(_) => self.shared.lock_safe().focused,
                _ => false,
            });
        !self.exit_requested.load(Ordering::SeqCst)
            && !state.session_locked
            && !state.soft_disabled_outputs.contains(&self.output.name())
            && host
            && crate::backend::compositor_common::eva_overlay::eva_nested_host_presentable(
                window.is_visible(),
                window.is_minimized(),
                self.host_surface_presented,
                self.shared.lock_safe().focused,
            )
            && crate::backend::compositor_common::eva_overlay::eva_output_presentable(
                true,
                true,
                [0.0, 0.0, size.w as f32, size.h as f32],
            )
            && self.output.current_mode().is_some()
    }
    fn compositor_eva_viewport_visible(&self, viewport: [f32; 4]) -> bool {
        let size = self.winit_backend.window_size();
        self.compositor_supports_eva_overlay()
            && crate::backend::compositor_common::eva_overlay::eva_viewport_on_output(
                viewport,
                [0.0, 0.0, size.w as f32, size.h as f32],
            )
    }

    fn compositor_set_companion_node(
        &mut self,
        node: Option<
            std::sync::Arc<crate::backend::compositor_common::companion_scene::RasterNode>,
        >,
    ) {
        if self.scene.companion_node.update(node) {
            self.needs_render = true;
            self.state.get_mut().needs_redraw = true;
        }
    }
    fn compositor_set_eva_overlay(&mut self, snapshot: serde_json::Value) {
        if self.scene.eva_overlay.update(&snapshot) {
            self.needs_render = true;
            self.state.get_mut().request_client_flush();
        }
    }

    fn compositor_scroll_epoch(&self) -> u64 {
        self.state.borrow().scroll_routes.epoch()
    }

    fn compositor_cancel_scroll(&mut self) {
        crate::backend::wayland_scroll::cancel(self.state.get_mut());
    }

    fn compositor_set_system_ui(&mut self, overlay: Option<SystemUiOverlay>) {
        nested::set_system_ui(self.state.get_mut(), &self.shared, overlay.as_ref());
        if self.scene.panel.set_overlay(overlay) {
            self.request_render();
        }
    }

    fn compositor_control_center_scale(
        &self,
        viewport: crate::backend::api::SystemUiViewport,
    ) -> Option<f32> {
        nested::panel_state::content_scale(
            viewport,
            self.output
                .current_mode()
                .map(|mode| (mode.size.w, mode.size.h)),
            self.output.current_scale().fractional_scale(),
        )
    }

    fn compositor_set_system_ui_hover(&mut self, row: Option<usize>) {
        if self.scene.panel.set_hover(row) {
            self.request_render();
        }
    }

    fn compositor_set_system_ui_buttons(
        &mut self,
        buttons: crate::backend::api::SystemUiButtonState,
    ) {
        if self.scene.panel.set_buttons(buttons) {
            self.request_render();
        }
    }

    fn compositor_system_ui_has_preview_buttons(&self) -> bool {
        self.scene.panel.has_preview_buttons()
    }

    fn compositor_system_ui_hit_test(
        &self,
        x: f64,
        y: f64,
    ) -> crate::backend::api::SystemUiHitTarget {
        self.scene.panel.hit_test(x, y)
    }

    fn compositor_system_ui_scroll_t(&self, y: f64) -> Option<f32> {
        self.scene.panel.scroll_t(y)
    }

    fn compositor_system_ui_row_height(&self) -> Option<f64> {
        self.scene.panel.row_height()
    }

    /// No compositor draws per-monitor effects here, but taskbars bound to
    /// ext-workspace still follow the monitors and their active tags.
    fn compositor_set_monitors(&mut self, monitors: &[(u32, i32, i32, u32, u32, u32)]) {
        self.state.get_mut().sync_workspace_monitors(monitors);
    }
}
impl CompositorWindowEffects for WaylandWinitBackend {
    fn compositor_window_covers_point(&self, window: WindowId, x: i32, y: i32) -> bool {
        self.state.borrow().window_covers_point(window, x, y)
    }

    fn compositor_set_mouse_position(&mut self, x: f32, y: f32) {
        if self.scene.expose.hover(x, y) {
            self.request_render();
        }
    }

    fn compositor_set_dock_group(&mut self, group: Option<crate::backend::api::DockGroupPreview>) {
        if group.is_none() {
            self.scene.group_titles.clear();
        }
        self.scene.dock_group = group;
        self.needs_render = true;
    }
    fn compositor_set_minimized_window_preview(
        &mut self,
        window: Option<WindowId>,
        anchor: Option<crate::backend::api::CompositorRect>,
    ) {
        self.scene.dock_preview = window
            .zip(anchor.and_then(|anchor| anchor.normalized()))
            .map(
                |(window, anchor)| crate::backend::wayland::preview::Preview {
                    window,
                    anchor,
                    deadline: std::time::Instant::now() + Duration::from_secs(4),
                },
            );
        self.needs_render = true;
    }
    fn compositor_set_minimized_preview_edge(&mut self, edge: xbar_core::BarEdge) {
        self.scene.preview_edge = edge;
        self.needs_render = true;
    }
}
impl CompositorAnnotation for WaylandWinitBackend {}
impl DisplayControl for WaylandWinitBackend {}
impl RenderScheduler for WaylandWinitBackend {
    fn has_snap_preview_renderer(&self) -> bool {
        true
    }

    fn has_expose_renderer(&self) -> bool {
        true
    }

    fn has_system_ui_renderer(&self) -> bool {
        true
    }

    fn request_render(&mut self) {
        self.needs_render = true;
        self.state.get_mut().request_client_flush();
    }
}

impl Backend for WaylandWinitBackend {
    nested::drag_methods!();

    fn set_terminal_exit_visual(
        &mut self,
        visual: Option<(WindowId, crate::backend::api::Geometry)>,
    ) -> bool {
        let state = self.state.get_mut();
        if state.set_nested_terminal_exit(visual) {
            state.request_client_flush();
        }
        true
    }

    fn present_terminal_exit_visual(&mut self) -> Result<(), BackendError> {
        if self.state.get_mut().terminal_exit_visual.is_some() {
            self.render_if_needed()?;
        }
        Ok(())
    }

    fn child_environment(&self) -> crate::child_environment::ChildEnvironment {
        self.child_environment.clone()
    }

    fn set_clipboard_text(&mut self, text: &str) -> bool {
        self.state.get_mut().offer_clipboard_text(text)
    }

    fn offer_clipboard_with_receipt(
        &mut self,
        offer: crate::backend::clipboard_offer::CapturedClipboard,
    ) -> Option<crate::backend::clipboard_offer::ClipboardReceipt> {
        Some(self.state.get_mut().offer_clipboard_with_receipt(offer))
    }

    fn set_clipboard_png(&mut self, png: &[u8]) -> bool {
        self.state.get_mut().offer_clipboard_png(png.to_vec())
    }

    fn drain_clipboard(&mut self) -> Vec<crate::backend::clipboard_offer::CapturedClipboard> {
        self.state.get_mut().drain_clipboard_captured()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            can_warp_pointer: false,
            supports_client_list: false,
        }
    }

    fn root_window(&self) -> Option<WindowId> {
        Some(WindowId::from_raw(0))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn check_existing_wm(&self) -> Result<(), BackendError> {
        Ok(())
    }

    fn window_ops(&self) -> &dyn WindowOps {
        self.state.ops()
    }

    fn input_ops(&self) -> &dyn InputOps {
        &self.input_ops
    }

    fn property_ops(&self) -> &dyn PropertyOps {
        self.state.ops()
    }

    fn output_ops(&self) -> &dyn OutputOps {
        &*self.shared
    }

    fn key_ops(&self) -> &dyn KeyOps {
        &self.key_ops
    }

    fn key_ops_mut(&mut self) -> &mut dyn KeyOps {
        &mut self.key_ops
    }

    fn cursor_provider(&mut self) -> &mut dyn CursorProvider {
        &mut *self.cursor_provider
    }

    fn color_allocator(&mut self) -> &mut dyn ColorAllocator {
        &mut self.state.get_mut().native_colors
    }

    crate::backend::wayland::properties::delegate_desktop_properties!(get_mut);

    fn on_focused_client_changed(&mut self, win: Option<WindowId>) -> Result<(), BackendError> {
        self.state.focused_client_changed(win);
        self.needs_render = true;
        Ok(())
    }

    fn run(&mut self, handler: &mut dyn EventHandler) -> Result<(), BackendError> {
        // The winit host connection is registered as a calloop source, and its fd
        // can stay perpetually readable with host protocol traffic we don't forward
        // (frame/sync events on queues winit drains but surfaces nothing for). That
        // means EventLoop::dispatch never actually blocks, so a plain
        // `dispatch(Some(16ms))` here busy-spins a CPU core at tens of thousands of
        // iterations per second. Instead we drain ready events non-blocking each
        // tick and sleep out the rest of the frame budget to cap the loop at the
        // output refresh rate.
        let frame_budget =
            nested::frame_interval(&self.output).unwrap_or(Duration::from_millis(16));

        loop {
            let frame_start = std::time::Instant::now();

            // Ready input reaches policy before this tick's render and sleep,
            // rather than waiting through the remaining frame budget.
            self.event_loop
                .dispatch(Some(Duration::ZERO), self.state.get_mut())
                .map_err(|e| BackendError::Other(Box::new(e)))?;

            while let Some(ev) = pop_pending_event(&self.state.get_mut().pending_events) {
                handler.handle_event(self, ev)?;
            }
            // Policy has now seen every queued set/unset_maximized; answer the
            // ones it dropped so no xdg client waits on a missing configure.
            if self.state.get_mut().flush_owed_xdg_state_replies() {
                self.state.get_mut().request_client_flush();
            }
            // Taskbar handles follow each window to the output it is on.
            if self.state.get_mut().sync_foreign_toplevel_outputs() {
                self.state.get_mut().request_client_flush();
            }

            handler.update(self)?;
            self.render_if_needed()?;

            if handler.should_exit() || self.exit_requested.load(Ordering::SeqCst) {
                break;
            }

            // Policy/render can produce focus/configure/frame output after
            // dispatch. Flush it before sleep, without collecting more input.
            if self.flush_pending.load(Ordering::SeqCst)
                && let Err(err) = self._display.borrow_mut().flush_clients()
            {
                log::debug!("wayland flush_clients failed: {err:?}");
            }
            // Keep the original flag/token: next dispatch consumes it normally.
            // Coalesced requests retain a wakeup; at most one extra flush occurs.
            let elapsed = frame_start.elapsed();
            if elapsed < frame_budget {
                std::thread::sleep(frame_budget - elapsed);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod nested_input_tests {
    use super::*;

    // Control-flow contracts are not live Winit timing measurements.
    fn run_source() -> &'static str {
        include_str!("backend.rs")
            .split_once("    fn run(&mut self, handler: &mut dyn EventHandler)")
            .unwrap()
            .1
            .split_once("\n#[cfg(test)]")
            .unwrap()
            .0
    }

    #[test]
    fn scoped_fifo_pop_releases_lock_before_reentrant_enqueue() {
        let queue = Mutex::new(std::collections::VecDeque::from([1, 2]));
        let mut handled = Vec::new();
        loop {
            let next = pop_pending_event(&queue);
            let Some(event) = next else { break };
            handled.push(event);
            if event == 1 {
                queue
                    .try_lock()
                    .expect("policy callback must not inherit queue guard")
                    .push_back(3);
            }
        }
        assert_eq!(handled, [1, 2, 3]);
    }

    #[test]
    fn ready_input_policy_output_and_sleep_keep_single_tick_order() {
        let source = run_source();
        let stages = [
            "let frame_start = std::time::Instant::now()",
            ".dispatch(Some(Duration::ZERO)",
            "pop_pending_event(&self.state.get_mut().pending_events)",
            "handler.handle_event(self, ev)?",
            "self.state.get_mut().flush_owed_xdg_state_replies()",
            "self.state.get_mut().sync_foreign_toplevel_outputs()",
            "handler.update(self)?",
            "self.render_if_needed()?",
            "handler.should_exit() || self.exit_requested.load(Ordering::SeqCst)",
            "if self.flush_pending.load(Ordering::SeqCst)",
            "self._display.borrow_mut().flush_clients()",
            "let elapsed = frame_start.elapsed()",
            "std::thread::sleep(frame_budget - elapsed)",
        ];
        let positions: Vec<_> = stages
            .iter()
            .map(|stage| source.find(stage).unwrap())
            .collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(source.matches(".dispatch(Some(Duration::ZERO)").count(), 1);
        assert_eq!(source.matches("handler.update(self)?").count(), 1);
        assert_eq!(source.matches("self.render_if_needed()?").count(), 1);
        assert_eq!(source.matches("std::thread::sleep(").count(), 1);
    }

    #[test]
    fn host_close_errors_and_protocol_flush_preserve_bounded_exit() {
        let source = run_source();
        assert!(source.contains(".map_err(|e| BackendError::Other(Box::new(e)))?"));
        assert!(source.contains("nested::frame_interval(&self.output)"));
        assert!(source.contains("if elapsed < frame_budget"));
        let exit = source.find("handler.should_exit()").unwrap();
        let flush = source
            .find("if self.flush_pending.load(Ordering::SeqCst)")
            .unwrap();
        assert!(source[exit..flush].contains("break;"));
        assert!(!source[flush..].contains("flush_pending.store("));
        assert!(!source[flush..].contains("flush_pending.swap("));
        assert!(source[flush..].contains("log::debug!"));
        // Callback must still set the flag that the same tick observes.
        let callbacks = include_str!("backend.rs")
            .split_once("    fn run(&mut self, handler:")
            .unwrap()
            .0;
        assert!(callbacks.contains("WinitEvent::CloseRequested => {\n                            exit_requested.store(true, Ordering::SeqCst);"));
    }
}
