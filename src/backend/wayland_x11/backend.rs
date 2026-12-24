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

use smithay::backend::allocator::Modifier;
use smithay::backend::allocator::dmabuf::DmabufAllocator;
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags};
use smithay::backend::egl::{EGLContext, EGLDisplay};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::Id;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::{Bind, Color32F, ImportEgl};
use smithay::backend::x11::{Window, WindowBuilder, X11Backend, X11Event, X11Surface};
use smithay::output::Output;
use smithay::reexports::calloop::EventLoop;
use smithay::reexports::gbm;
use smithay::reexports::wayland_server::{Display, DisplayHandle};
use smithay::utils::DeviceFd;

use nested::SharedState;

pub struct WaylandX11Backend {
    child_environment: crate::child_environment::ChildEnvironment,
    event_loop: EventLoop<'static, JwmWaylandState>,
    state: Box<NestedState>,
    flush_pending: Arc<AtomicBool>,

    shared: Arc<Mutex<SharedState>>,
    exit_requested: Arc<AtomicBool>,

    output: Output,
    window: Window,
    eva_output_probe: crate::backend::eva_x11_output::EvaX11OutputProbe,
    host_surface_presented: bool,
    x11_surface: X11Surface,
    renderer: GlesRenderer,
    damage_tracker: OutputDamageTracker,

    // NOTE: Field drop order matters.
    // On some EGL stacks (notably NVIDIA + egl-wayland), the EGL display drop path may call
    // `eglUnbindWaylandDisplayWL`, which expects the Wayland `wl_display` to still be alive.
    // Keep `display`/`display_handle` *after* the EGL/GLES renderer so they outlive it.
    _display: Rc<RefCell<Display<JwmWaylandState>>>,
    _display_handle: DisplayHandle,

    drag: Option<nested::Drag>,
    scene: nested::Scene,
    /// Stable identity keeps a static lock shield damage-free.
    lock_shield_id: Id,
    needs_render: bool,
    screenshot_requests: crate::backend::compositor_common::screenshot::ScreenshotQueue,

    input_ops: wayland_dummy_ops::SharedInputOps,
    key_ops: wayland_key_ops::BindingAwareKeyOps,
    cursor_provider: Box<dyn CursorProvider>,
}

unsafe impl Send for WaylandX11Backend {}

impl WaylandX11Backend {
    /// Wake an idle desktop as soon as the host delivers input. Some X11
    /// servers keep the connection readable with unforwarded events. Limit
    /// those empty dispatches so a quiet window cannot spin a CPU core.
    fn dispatch_host(&mut self, budget: Duration) -> Result<(), BackendError> {
        let started = std::time::Instant::now();
        let mut remaining = budget;
        for _ in 0..4 {
            self.event_loop
                .dispatch(Some(remaining), self.state.get_mut())
                .map_err(|e| BackendError::Other(Box::new(e)))?;
            remaining = budget.saturating_sub(started.elapsed());
            let state = self.state.get_mut();
            if remaining.is_zero()
                || self.exit_requested.load(Ordering::SeqCst)
                || state.needs_redraw
                || !state.pending_events.lock_safe().is_empty()
            {
                return Ok(());
            }
        }
        std::thread::sleep(remaining);
        Ok(())
    }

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
            &mut self.renderer,
            state,
            &self.output,
            &self.shared,
            (out_w, out_h),
            locked_epoch.map(|_| self.lock_shield_id.clone()),
        );
        let buffer_res = self
            .x11_surface
            .buffer()
            .map_err(|e| BackendError::Other(Box::new(e)));
        let (mut buffer, age) = match buffer_res {
            Ok(v) => v,
            Err(e) => {
                log::warn!("[wayland-x11] failed to acquire X11 buffer: {e:?}");
                self.host_surface_presented = false;
                self.x11_surface.reset_buffers();
                self.needs_render = false;
                state.needs_redraw = false;
                return Ok(());
            }
        };
        let age = age as usize;

        let fb_res = self
            .renderer
            .bind(&mut buffer)
            .map_err(|e| BackendError::Other(Box::new(e)));
        let mut fb = match fb_res {
            Ok(v) => v,
            Err(e) => {
                log::warn!("[wayland-x11] framebuffer bind failed: {e:?}");
                self.host_surface_presented = false;
                self.x11_surface.reset_buffers();
                self.needs_render = false;
                state.needs_redraw = false;
                return Ok(());
            }
        };

        if let Err(e) = self.damage_tracker.render_output(
            &mut self.renderer,
            &mut fb,
            age,
            &frame.elements,
            Color32F::new(0.0, 0.0, 0.0, 1.0),
        ) {
            log::warn!("[wayland-x11] render_output failed: {e:?}");
            drop(fb);
            self.host_surface_presented = false;
            self.x11_surface.reset_buffers();
            self.needs_render = false;
            state.needs_redraw = false;
            return Ok(());
        }

        crate::backend::wayland::capture::drain(
            &mut self.renderer,
            &fb,
            &mut self.screenshot_requests,
            out_w as u32,
            out_h as u32,
            Host::X11,
        );

        drop(fb);

        if let Err(err) = self.x11_surface.submit() {
            log::warn!("[wayland-x11] submit failed: {err:?}");
            self.host_surface_presented = false;
            self.x11_surface.reset_buffers();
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
        let host = Host::X11;
        let mut server = nested::Server::new(host)?;
        let shared = Arc::new(Mutex::new(SharedState::new()));
        server.start_xwayland()?;

        // Pinned Smithay drops Present serial/mode from PresentCompleted, so
        // neither submit success nor that event proves this locked frame was
        // displayed. Refuse new ext-session-lock requests instead of promising
        // a lock before the host has hidden the old content.
        server.state.get_mut().session_lock_supported = false;

        let x11_backend = X11Backend::new().map_err(|e| BackendError::Other(Box::new(e)))?;
        let handle = x11_backend.handle();
        let (_node, fd) = handle
            .drm_node()
            .map_err(|e| BackendError::Message(format!("x11 drm_node failed: {e:?}")))?;
        let device =
            gbm::Device::new(DeviceFd::from(fd)).map_err(|e| BackendError::Other(Box::new(e)))?;
        let egl = unsafe {
            EGLDisplay::new(device.clone()).map_err(|e| BackendError::Other(Box::new(e)))?
        };
        let context = EGLContext::new(&egl).map_err(|e| BackendError::Other(Box::new(e)))?;
        let mut renderer =
            unsafe { GlesRenderer::new(context).map_err(|e| BackendError::Other(Box::new(e)))? };
        let _ = renderer.bind_wl_display(&server.display_handle);

        // Default the nested window to the host X screen's full resolution
        // instead of smithay's hardcoded 1280x800. (On a multi-monitor X server
        // this is the combined virtual screen size.)
        let (screen_w, screen_h) = {
            // The connection comes from smithay, so the trait must too: the
            // crate's direct x11rb dependency tracks a newer major whose
            // `Connection` is a different trait for these types.
            use smithay::reexports::x11rb::connection::Connection as _;
            let conn = handle.connection();
            let setup = conn.setup();
            let screen = &setup.roots[handle.screen()];
            (screen.width_in_pixels, screen.height_in_pixels)
        };
        let mut window_builder = WindowBuilder::new().title("JWM (wayland-x11)");
        if screen_w > 0 && screen_h > 0 {
            window_builder = window_builder.size((screen_w, screen_h).into());
        }
        let window = window_builder
            .build(&handle)
            .map_err(|e| BackendError::Other(Box::new(e)))?;

        // Prefer linear/invalid modifiers first for maximum EGLImage compatibility (notably on NVIDIA),
        // but still pass through the full modifier list so allocation doesn't fail on stacks where
        // linear isn't available for the chosen window format.
        //
        // You can override this for troubleshooting:
        // - `JWM_X11_DMABUF_MODIFIERS=invalid` => only implicit/invalid modifier
        // - `JWM_X11_DMABUF_MODIFIERS=linear`  => linear + invalid
        // - `JWM_X11_DMABUF_MODIFIERS=all`     => linear + invalid + all advertised modifiers (default)
        let modifier_policy = std::env::var("JWM_X11_DMABUF_MODIFIERS")
            .unwrap_or_else(|_| "all".to_string())
            .to_lowercase();

        let mut preferred_modifiers = Vec::new();
        match modifier_policy.as_str() {
            "invalid" => {
                preferred_modifiers.push(Modifier::Invalid);
            }
            "linear" => {
                preferred_modifiers.push(Modifier::Linear);
                preferred_modifiers.push(Modifier::Invalid);
            }
            _ => {
                preferred_modifiers.push(Modifier::Linear);
                preferred_modifiers.push(Modifier::Invalid);
                for m in renderer
                    .egl_context()
                    .dmabuf_render_formats()
                    .iter()
                    .map(|f| f.modifier)
                {
                    if m != Modifier::Linear && m != Modifier::Invalid {
                        preferred_modifiers.push(m);
                    }
                }
            }
        }

        let mut x11_surface = handle
            .create_surface(
                &window,
                DmabufAllocator(GbmAllocator::new(device, GbmBufferFlags::RENDERING)),
                preferred_modifiers.into_iter(),
            )
            .map_err(|e| BackendError::Other(Box::new(e)))?;

        // Preflight: the smithay X11 backend presents dmabufs; we must be able to bind a dmabuf
        // as a framebuffer via EGLImage. If the EGL/GL stack lacks EGLImage support, rendering
        // will fail every frame. Detect this early and provide a clear action.
        {
            let (mut test_buffer, _age) = x11_surface.buffer().map_err(|e| {
                BackendError::Message(format!(
                    "[wayland-x11] failed to acquire initial X11 buffer for preflight: {e:?}"
                ))
            })?;
            match renderer.bind(&mut test_buffer) {
                Ok(fb) => {
                    drop(fb);
                    x11_surface.reset_buffers();
                }
                Err(e) => {
                    let egl = renderer.egl_context().display();
                    let egl_ver = egl.get_egl_version();
                    return Err(BackendError::Message(format!(
                        "[wayland-x11] cannot bind dmabuf framebuffer ({e:?}). This typically means your EGL/GL stack cannot render *into* dmabuf via EGLImage on this path. EGL version: {egl_ver:?}.\n\
Troubleshooting (NVIDIA/GBM): try forcing simpler dmabuf modifiers: `JWM_X11_DMABUF_MODIFIERS=invalid` (or `linear`).\n\
Fallback: run the winit backend instead: `JWM_BACKEND=wayland-winit` (same binary)."
                    )));
                }
            }
        }

        let size = window.size();
        let output = host.create_output(
            server.state.get_mut(),
            &shared,
            (size.w as i32, size.h as i32),
        );

        let exit_requested = Arc::new(AtomicBool::new(false));
        {
            let exit_requested = exit_requested.clone();
            let shared = shared.clone();
            let output_clone = output.clone();
            server
                .event_loop
                .handle()
                .insert_source(x11_backend, move |event, _, state| {
                    match event {
                        X11Event::Focus { focused, .. } => {
                            host.focus(state, &shared, focused);
                        }
                        X11Event::CloseRequested { .. } => {
                            exit_requested.store(true, Ordering::SeqCst);
                        }
                        X11Event::Resized { new_size, .. } => {
                            host.resize_output(
                                state,
                                &shared,
                                &output_clone,
                                (new_size.w as i32, new_size.h as i32),
                            );
                        }
                        X11Event::Refresh { .. } => {
                            state.needs_redraw = true;
                        }
                        // Smithay has already updated the host's Present
                        // state. A completion is not damage. Turning it into
                        // a repaint would submit forever on an idle desktop.
                        X11Event::PresentCompleted { .. } => {}
                        X11Event::Input { event, .. } => {
                            nested::process_input(event, state, &shared);

                            // Input events can enqueue Wayland protocol messages; flush them promptly.
                            state.request_client_flush();
                        }
                    }
                })
                .map_err(|e| {
                    BackendError::Message(format!("calloop insert_source(x11) failed: {e}"))
                })?;
        }

        let (input_ops, key_ops) = nested::input_ops(&shared)?;
        let backend = Self {
            child_environment: server.child_environment,
            event_loop: server.event_loop,
            state: server.state,
            flush_pending: server.flush_pending,
            _display: server.display,
            _display_handle: server.display_handle,
            shared,
            exit_requested,
            output: output.clone(),
            window,
            eva_output_probe: crate::backend::eva_x11_output::EvaX11OutputProbe::new(),
            host_surface_presented: false,
            x11_surface,
            renderer,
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

        // The compositor draws the pointer in the submitted frame.
        backend.window.set_cursor_visible(false);
        Ok(backend)
    }
}

impl CompositorBenchmark for WaylandX11Backend {}
impl BackendDiagnostics for WaylandX11Backend {
    fn compositor_xwayland_status(&self) -> Option<crate::backend::api::XWaylandStatus> {
        Some(self.state.borrow().xwayland_status())
    }

    fn compositor_protocol_bind_counts(&self) -> Vec<crate::backend::api::ProtocolBindStatus> {
        self.state.borrow().protocol_bind_counts_snapshot()
    }
}
impl CompositorControl for WaylandX11Backend {}
impl CompositorMedia for WaylandX11Backend {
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
impl CompositorWorkspaceEffects for WaylandX11Backend {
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
        let size = self.window.size();
        !self.exit_requested.load(Ordering::SeqCst)
            && !state.session_locked
            && !state.soft_disabled_outputs.contains(&self.output.name())
            && self.host_surface_presented
            && crate::backend::compositor_common::eva_overlay::eva_output_presentable(
                true,
                self.eva_output_probe.visible(Some(self.window.id())),
                [0.0, 0.0, size.w as f32, size.h as f32],
            )
            && self.output.current_mode().is_some()
    }
    fn compositor_eva_viewport_visible(&self, viewport: [f32; 4]) -> bool {
        let size = self.window.size();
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
impl CompositorWindowEffects for WaylandX11Backend {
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
impl CompositorAnnotation for WaylandX11Backend {}
impl DisplayControl for WaylandX11Backend {}
impl RenderScheduler for WaylandX11Backend {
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

impl Backend for WaylandX11Backend {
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
        let frame_budget =
            nested::frame_interval(&self.output).unwrap_or(Duration::from_millis(16));
        let mut idle_wait = Duration::ZERO;

        loop {
            self.dispatch_host(idle_wait)?;
            let frame_start = std::time::Instant::now();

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
            let active = self.needs_render
                || self.state.get_mut().needs_redraw
                || self.scene.eva_overlay.needs_frame()
                || handler.needs_tick();
            self.render_if_needed()?;

            if handler.should_exit() || self.exit_requested.load(Ordering::SeqCst) {
                break;
            }

            // Deliver focus and frame callbacks before sleeping. Keep the
            // coalesced wakeup for the event source to retire next tick.
            if self.flush_pending.load(Ordering::SeqCst)
                && let Err(err) = self._display.borrow_mut().flush_clients()
            {
                log::debug!("wayland flush_clients failed: {err:?}");
            }
            idle_wait = frame_budget.saturating_sub(frame_start.elapsed());
            // Throttle actual animation and rendering. At rest leave the
            // deadline interruptible by the next input or client commit.
            if active && !idle_wait.is_zero() {
                std::thread::sleep(idle_wait);
                idle_wait = Duration::ZERO;
            }
        }
        Ok(())
    }
}
