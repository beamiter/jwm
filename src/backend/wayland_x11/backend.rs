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
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use smithay::backend::allocator::Modifier;
use smithay::backend::allocator::dmabuf::DmabufAllocator;
use smithay::backend::allocator::gbm::{GbmAllocator, GbmBufferFlags};
use smithay::backend::egl::{EGLContext, EGLDisplay};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::solid::SolidColorRenderElement;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::{AsRenderElements, Id, Kind};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::{Bind, Color32F, ImportAll, ImportEgl, ImportMem};
use smithay::backend::x11::{Window, WindowBuilder, X11Backend, X11Event, X11Surface};
use smithay::desktop::layer_map_for_output;
use smithay::desktop::space::SurfaceTree;
use smithay::output::Output;
use smithay::reexports::calloop::EventLoop;
use smithay::reexports::gbm;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{self, Display, DisplayHandle, Resource};
use smithay::utils::{DeviceFd, Logical, Physical, Point, Rectangle, Scale};
use smithay::wayland::compositor::{TraversalAction, with_surface_tree_downward};
use smithay::wayland::shell::wlr_layer::Layer as WlrLayer;

smithay::backend::renderer::element::render_elements! {
    pub X11RenderElement<R> where R: ImportAll + ImportMem;
    Surface=WaylandSurfaceRenderElement<R>,
    Solid=SolidColorRenderElement,
    Preview=crate::backend::wayland::preview::PreviewElement<R>,
    Eva=smithay::backend::renderer::element::memory::MemoryRenderBufferRenderElement<R>,
}

type SharedState = nested::SharedState<()>;

pub struct WaylandX11Backend {
    child_environment: crate::child_environment::ChildEnvironment,
    event_loop: EventLoop<'static, JwmWaylandState>,
    state: Box<NestedState>,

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

    surfaces_on_output: HashSet<wayland_server::Weak<WlSurface>>,

    cursor_id: Id,
    /// Stable id of the session-lock shield, so a static locked screen
    /// stays damage-free between frames.
    lock_shield_id: Id,
    cursor_size: i32,

    needs_render: bool,
    dock_preview: Option<crate::backend::wayland::preview::Preview>,
    eva_overlay: crate::backend::wayland::eva::EvaElement,
    companion_node: crate::backend::wayland::eva::CompanionElement,
    preview_edge: xbar_core::BarEdge,
    screenshot_requests: crate::backend::compositor_common::screenshot::ScreenshotQueue,
    background_id: Id,

    input_ops: wayland_dummy_ops::SharedInputOps,
    key_ops: wayland_key_ops::BindingAwareKeyOps,
    cursor_provider: Box<dyn CursorProvider>,
    color_allocator: Box<dyn ColorAllocator>,
}

unsafe impl Send for WaylandX11Backend {}

impl WaylandX11Backend {
    fn render_if_needed(&mut self) -> Result<(), BackendError> {
        let state = self.state.get_mut();
        if self
            .dock_preview
            .is_some_and(|preview| preview.deadline <= std::time::Instant::now())
        {
            self.dock_preview = None;
            self.needs_render = true;
        }
        if !self.needs_render && !state.needs_redraw && !self.eva_overlay.needs_frame() {
            return Ok(());
        }

        let Some(mode) = self.output.current_mode() else {
            return Ok(());
        };

        let out_w = mode.size.w;
        let out_h = mode.size.h;

        let scale = Scale::from(self.output.current_scale().fractional_scale());
        let ox = 0;
        let oy = 0;
        let output_rect_global =
            Rectangle::<i32, Logical>::new((ox, oy).into(), (out_w, out_h).into());

        let mut elements: Vec<X11RenderElement<GlesRenderer>> = Vec::new();
        #[allow(
            clippy::mutable_key_type,
            reason = "Wayland Weak hashes by stable protocol-object identity; a set is required for frame visibility and output enter/leave differences"
        )]
        let mut visible_surfaces: HashSet<wayland_server::Weak<WlSurface>> = HashSet::new();
        let mut frame_roots: Vec<WlSurface> = Vec::new();

        // Cursor (top-most). Rendered by us; hide X11 cursor.
        {
            let cursor_pos = state
                .pointer_location
                .to_physical(scale)
                .to_i32_round::<i32>();
            let cursor_geo: Rectangle<i32, Physical> = Rectangle::new(
                (cursor_pos.x - ox, cursor_pos.y - oy).into(),
                (self.cursor_size, self.cursor_size).into(),
            );
            let cursor = SolidColorRenderElement::new(
                self.cursor_id.clone(),
                cursor_geo,
                0usize,
                Color32F::new(0.95, 0.95, 0.95, 1.0),
                Kind::Cursor,
            );
            elements.push(X11RenderElement::Solid(cursor));
        }

        // Session lock: the lock surface over an opaque shield, in front of
        // every client, exactly as the DRM path draws it. The shield alone
        // covers an output the locker has no surface on yet.
        let locked_epoch = state.session_locked.then_some(state.session_lock_epoch);
        if locked_epoch.is_none() {
            if let Some(element) = self.companion_node.render(&mut self.renderer) {
                elements.push(X11RenderElement::Eva(element));
            }

            if let Some(element) = self.eva_overlay.render(&mut self.renderer, (out_w, out_h)) {
                elements.push(X11RenderElement::Eva(element));
            }
        }
        if locked_epoch.is_some() {
            let lock_root = state
                .lock_surfaces
                .get(&self.output.name())
                .filter(|lock_surface| lock_surface.alive())
                .map(|lock_surface| lock_surface.wl_surface().clone());
            if let Some(surface) = lock_root {
                frame_roots.push(surface.clone());
                with_surface_tree_downward(
                    &surface,
                    (),
                    |_, _, _| TraversalAction::DoChildren(()),
                    |child_surface, child_states, _| {
                        let data = child_states
                            .data_map
                            .get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>(
                        );
                        let Some(data) = data else {
                            return;
                        };
                        if data.lock_safe().view().is_some() {
                            self.output.enter(child_surface);
                            visible_surfaces.insert(child_surface.downgrade());
                        }
                    },
                    |_, _, _| true,
                );
                let tree = SurfaceTree::from_surface(&surface);
                let lock_elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
                    AsRenderElements::<GlesRenderer>::render_elements(
                        &tree,
                        &mut self.renderer,
                        Point::<i32, Physical>::from((0, 0)),
                        scale,
                        1.0,
                    );
                elements.extend(lock_elements.into_iter().map(X11RenderElement::Surface));
            }
            elements.push(X11RenderElement::Solid(SolidColorRenderElement::new(
                self.lock_shield_id.clone(),
                Rectangle::<i32, Physical>::from_size((out_w, out_h).into()),
                0usize,
                Color32F::new(0.0, 0.0, 0.0, 1.0),
                Kind::Unspecified,
            )));
        }

        // Layer surfaces above normal windows.
        {
            let map = layer_map_for_output(&self.output);
            for layer in [WlrLayer::Overlay, WlrLayer::Top] {
                for ls in map.layers_on(layer) {
                    let Some(geo) = map.layer_geometry(ls) else {
                        continue;
                    };
                    let rect_global = Rectangle::<i32, Logical>::new(
                        (ox + geo.loc.x, oy + geo.loc.y).into(),
                        geo.size,
                    );
                    if !rect_global.overlaps(output_rect_global) {
                        continue;
                    }

                    let surface = ls.wl_surface().clone();
                    frame_roots.push(surface.clone());

                    with_surface_tree_downward(
                        &surface,
                        (),
                        |_, _, _| TraversalAction::DoChildren(()),
                        |child_surface, child_states, _| {
                            let data = child_states
                                .data_map
                                .get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>();
                            let Some(data) = data else {
                                return;
                            };
                            if data.lock_safe().view().is_some() {
                                self.output.enter(child_surface);
                                visible_surfaces.insert(child_surface.downgrade());
                            }
                        },
                        |_, _, _| true,
                    );

                    let location: Point<i32, Physical> = (geo.loc.x, geo.loc.y).into();
                    let tree = SurfaceTree::from_surface(&surface);
                    let layer_elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
                        AsRenderElements::<GlesRenderer>::render_elements(
                            &tree,
                            &mut self.renderer,
                            location,
                            scale,
                            1.0,
                        );
                    elements.extend(layer_elements.into_iter().map(X11RenderElement::Surface));
                }
            }
        }

        if let Some(preview) = self.dock_preview
            && let Some((preview_elements, surface)) = crate::backend::wayland::preview::render(
                &mut self.renderer,
                state,
                preview,
                out_w,
                out_h,
                self.preview_edge,
            )
        {
            frame_roots.push(surface.clone());
            with_surface_tree_downward(
                &surface,
                (),
                |_, _, _| TraversalAction::DoChildren(()),
                |child, _, _| {
                    self.output.enter(child);
                    visible_surfaces.insert(child.downgrade());
                },
                |_, _, _| true,
            );
            elements.extend(preview_elements.into_iter().map(X11RenderElement::Preview));
        }

        for win in state.window_stack.iter().rev() {
            // Layer surfaces are already composed in their dedicated passes;
            // policy raising a Dock must not paint translucent panels twice.
            if state.layer_surfaces.contains_key(win) {
                continue;
            }
            if !state.mapped_windows.contains(win) {
                continue;
            }
            let Some(geo) = state.window_geometry.get(win) else {
                continue;
            };
            let Some(surface) = state.surface_for_window(*win) else {
                continue;
            };

            // Render popups belonging to this toplevel above it.
            for (popup_surface, popup_rect) in state.popup_rects_for_toplevel(*win) {
                if !popup_rect.overlaps(output_rect_global) {
                    continue;
                }

                frame_roots.push(popup_surface.clone());

                with_surface_tree_downward(
                    &popup_surface,
                    (),
                    |_, _, _| TraversalAction::DoChildren(()),
                    |child_surface, child_states, _| {
                        let data = child_states
                            .data_map
                            .get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>(
                        );
                        let Some(data) = data else {
                            return;
                        };
                        if data.lock_safe().view().is_some() {
                            self.output.enter(child_surface);
                            visible_surfaces.insert(child_surface.downgrade());
                        }
                    },
                    |_, _, _| true,
                );

                let location: Point<i32, Physical> =
                    (popup_rect.loc.x - ox, popup_rect.loc.y - oy).into();
                let tree = SurfaceTree::from_surface(&popup_surface);
                let popup_elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
                    AsRenderElements::<GlesRenderer>::render_elements(
                        &tree,
                        &mut self.renderer,
                        location,
                        scale,
                        1.0,
                    );
                elements.extend(popup_elements.into_iter().map(X11RenderElement::Surface));
            }

            let win_rect = Rectangle::<i32, Logical>::new(
                (geo.x, geo.y).into(),
                (geo.w as i32, geo.h as i32).into(),
            );
            if !win_rect.overlaps(output_rect_global) {
                continue;
            }

            frame_roots.push(surface.clone());

            with_surface_tree_downward(
                &surface,
                (),
                |_, _, _| TraversalAction::DoChildren(()),
                |child_surface, child_states, _| {
                    let data = child_states
                        .data_map
                        .get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>(
                    );
                    let Some(data) = data else {
                        return;
                    };
                    if data.lock_safe().view().is_some() {
                        self.output.enter(child_surface);
                        visible_surfaces.insert(child_surface.downgrade());
                    }
                },
                |_, _, _| true,
            );

            let location: Point<i32, Physical> = (geo.x - ox, geo.y - oy).into();
            let tree = SurfaceTree::from_surface(&surface);
            let window_elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
                AsRenderElements::<GlesRenderer>::render_elements(
                    &tree,
                    &mut self.renderer,
                    location,
                    scale,
                    1.0,
                );
            elements.extend(window_elements.into_iter().map(X11RenderElement::Surface));

            // Server-side borders for tiling WM.
            if geo.border > 0 {
                let bw = geo.border as i32;
                let [cr, cg, cb, ca] = state
                    .window_border_color
                    .get(&win)
                    .copied()
                    .unwrap_or([0.3, 0.3, 0.35, 1.0]);
                let border_color = Color32F::new(cr, cg, cb, ca);
                let full_geo: Rectangle<i32, Physical> = Rectangle::new(
                    (geo.x - ox - bw, geo.y - oy - bw).into(),
                    (geo.w as i32 + 2 * bw, geo.h as i32 + 2 * bw).into(),
                );
                elements.push(X11RenderElement::Solid(SolidColorRenderElement::new(
                    Id::new(),
                    full_geo,
                    0usize,
                    border_color,
                    Kind::Unspecified,
                )));
            }
        }

        // IME popup surfaces (candidate windows) above normal windows.
        for anchor in state.im_popup_positions() {
            let im_surface = anchor.surface;
            frame_roots.push(im_surface.clone());
            with_surface_tree_downward(
                &im_surface,
                (),
                |_, _, _| TraversalAction::DoChildren(()),
                |child_surface, child_states, _| {
                    let data = child_states
                        .data_map
                        .get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>(
                    );
                    let Some(data) = data else {
                        return;
                    };
                    if data.lock_safe().view().is_some() {
                        self.output.enter(child_surface);
                        visible_surfaces.insert(child_surface.downgrade());
                    }
                },
                |_, _, _| true,
            );
            // Flip the candidate box above the cursor on bottom overflow; clamp x.
            let bbox = smithay::desktop::utils::bbox_from_surface_tree(
                &im_surface,
                Point::<i32, Logical>::from((0, 0)),
            );
            let pw = bbox.size.w.max(1);
            let ph = bbox.size.h.max(1);
            let bx = (anchor.x + bbox.loc.x)
                .min(anchor.area_right - pw)
                .max(anchor.area_left);
            let below_top = anchor.cursor_bottom + bbox.loc.y;
            let by = if below_top + ph <= anchor.area_bottom {
                below_top
            } else {
                (anchor.cursor_top - ph).max(anchor.area_top)
            };
            let abs_x = bx - bbox.loc.x;
            let abs_y = by - bbox.loc.y;
            let location: Point<i32, Physical> = (abs_x - ox, abs_y - oy).into();
            let tree = SurfaceTree::from_surface(&im_surface);
            let im_elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
                AsRenderElements::<GlesRenderer>::render_elements(
                    &tree,
                    &mut self.renderer,
                    location,
                    scale,
                    1.0,
                );
            elements.extend(im_elements.into_iter().map(X11RenderElement::Surface));
        }

        // Layer surfaces below normal windows.
        {
            let map = layer_map_for_output(&self.output);
            for layer in [WlrLayer::Bottom, WlrLayer::Background] {
                for ls in map.layers_on(layer) {
                    let Some(geo) = map.layer_geometry(ls) else {
                        continue;
                    };
                    let rect_global = Rectangle::<i32, Logical>::new(
                        (ox + geo.loc.x, oy + geo.loc.y).into(),
                        geo.size,
                    );
                    if !rect_global.overlaps(output_rect_global) {
                        continue;
                    }

                    let surface = ls.wl_surface().clone();
                    frame_roots.push(surface.clone());

                    with_surface_tree_downward(
                        &surface,
                        (),
                        |_, _, _| TraversalAction::DoChildren(()),
                        |child_surface, child_states, _| {
                            let data = child_states
                                .data_map
                                .get::<smithay::backend::renderer::utils::RendererSurfaceStateUserData>();
                            let Some(data) = data else {
                                return;
                            };
                            if data.lock_safe().view().is_some() {
                                self.output.enter(child_surface);
                                visible_surfaces.insert(child_surface.downgrade());
                            }
                        },
                        |_, _, _| true,
                    );

                    let location: Point<i32, Physical> = (geo.loc.x, geo.loc.y).into();
                    let tree = SurfaceTree::from_surface(&surface);
                    let layer_elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
                        AsRenderElements::<GlesRenderer>::render_elements(
                            &tree,
                            &mut self.renderer,
                            location,
                            scale,
                            1.0,
                        );
                    elements.extend(layer_elements.into_iter().map(X11RenderElement::Surface));
                }
            }
        }

        for gone in self.surfaces_on_output.difference(&visible_surfaces) {
            if let Ok(surf) = gone.upgrade() {
                self.output.leave(&surf);
            }
        }
        self.surfaces_on_output.clone_from(&visible_surfaces);

        // No effects compositor owns a wallpaper on this path.
        let bg_geo = Rectangle::<i32, Physical>::from_size((out_w, out_h).into());
        let bg = SolidColorRenderElement::new(
            self.background_id.clone(),
            bg_geo,
            0usize,
            Color32F::new(0.0, 0.0, 0.0, 1.0),
            Kind::Unspecified,
        );
        elements.push(X11RenderElement::Solid(bg));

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
            &elements,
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

        nested::send_frames(&self.output, &frame_roots, &visible_surfaces);
        self.needs_render = false;
        state.needs_redraw = false;
        state.request_client_flush();
        Ok(())
    }

    pub fn new() -> Result<Self, BackendError> {
        let host = Host::X11;
        let mut server = nested::Server::new(host)?;
        let shared = Arc::new(Mutex::new(SharedState::new(())));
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
                        X11Event::Refresh { .. } | X11Event::PresentCompleted { .. } => {
                            state.needs_redraw = true;
                        }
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

            surfaces_on_output: HashSet::new(),

            cursor_id: Id::new(),
            lock_shield_id: Id::new(),
            // Nested backend draws a simple solid-square pointer; honor the
            // configured size so it tracks the [appearance] cursor_size setting.
            cursor_size: crate::config::CONFIG.load().resolved_cursor().1 as i32,
            needs_render: true,
            dock_preview: None,
            eva_overlay: Default::default(),
            companion_node: Default::default(),
            preview_edge: xbar_core::BarEdge::Top,
            screenshot_requests: Default::default(),
            background_id: Id::new(),
            input_ops,
            key_ops,
            cursor_provider: Box::new(wayland_dummy_ops::DummyCursorProvider),
            color_allocator: Box::new(wayland_dummy_ops::DummyColorAllocator),
        };

        // The compositor draws the pointer in the submitted frame.
        backend.window.set_cursor_visible(false);
        Ok(backend)
    }
}

impl CompositorBenchmark for WaylandX11Backend {}
impl BackendDiagnostics for WaylandX11Backend {}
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
        if self.companion_node.update(node) {
            self.needs_render = true;
            self.state.get_mut().needs_redraw = true;
        }
    }
    fn compositor_set_eva_overlay(&mut self, snapshot: serde_json::Value) {
        if self.eva_overlay.update(&snapshot) {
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
        nested::set_system_ui(self.state.get_mut(), &self.shared, overlay);
    }

    /// No compositor draws per-monitor effects here, but taskbars bound to
    /// ext-workspace still follow the monitors and their active tags.
    fn compositor_set_monitors(&mut self, monitors: &[(u32, i32, i32, u32, u32, u32)]) {
        self.state.get_mut().sync_workspace_monitors(monitors);
    }
}
impl CompositorWindowEffects for WaylandX11Backend {
    fn compositor_set_minimized_window_preview(
        &mut self,
        window: Option<WindowId>,
        anchor: Option<crate::backend::api::CompositorRect>,
    ) {
        self.dock_preview = window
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
        self.preview_edge = edge;
        self.needs_render = true;
    }
}
impl CompositorAnnotation for WaylandX11Backend {}
impl DisplayControl for WaylandX11Backend {}
impl RenderScheduler for WaylandX11Backend {
    fn request_render(&mut self) {
        self.needs_render = true;
        self.state.get_mut().request_client_flush();
    }
}

impl Backend for WaylandX11Backend {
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
        &mut *self.color_allocator
    }

    fn on_focused_client_changed(&mut self, win: Option<WindowId>) -> Result<(), BackendError> {
        self.state.focused_client_changed(win);
        self.needs_render = true;
        Ok(())
    }

    fn run(&mut self, handler: &mut dyn EventHandler) -> Result<(), BackendError> {
        // The smithay X11 backend registers the host X11 connection as a calloop
        // source whose fd can stay readable with host traffic we don't forward, so
        // EventLoop::dispatch won't reliably block and a plain `dispatch(Some(16ms))`
        // busy-spins a CPU core. Drain ready events non-blocking each tick and sleep
        // out the rest of the frame budget to cap the loop at the output refresh.
        let frame_budget =
            nested::frame_interval(&self.output).unwrap_or(Duration::from_millis(16));

        loop {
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
            self.render_if_needed()?;

            if handler.should_exit() || self.exit_requested.load(Ordering::SeqCst) {
                break;
            }

            self.event_loop
                .dispatch(Some(Duration::ZERO), self.state.get_mut())
                .map_err(|e| BackendError::Other(Box::new(e)))?;

            let elapsed = frame_start.elapsed();
            if elapsed < frame_budget {
                std::thread::sleep(frame_budget - elapsed);
            }
        }
        Ok(())
    }
}
