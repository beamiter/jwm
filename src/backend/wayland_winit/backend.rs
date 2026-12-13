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

use smithay::backend::input::ButtonState;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::solid::SolidColorRenderElement;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::{AsRenderElements, Id, Kind};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::{Color32F, ImportAll, ImportEgl, ImportMem};
use smithay::backend::winit::{
    self as smithay_winit, WinitEvent, WinitEventLoop, WinitGraphicsBackend,
};
use smithay::desktop::space::SurfaceTree;
use smithay::desktop::utils::under_from_surface_tree;
use smithay::desktop::{WindowSurfaceType, layer_map_for_output};
use smithay::output::Output;
use smithay::reexports::calloop::EventLoop;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{self, Display, DisplayHandle, Resource};
use smithay::utils::{Logical, Physical, Point, Rectangle, Scale};
use smithay::wayland::compositor::{TraversalAction, with_surface_tree_downward};
use smithay::wayland::shell::wlr_layer::Layer as WlrLayer;

smithay::backend::renderer::element::render_elements! {
    pub WinitRenderElement<R> where R: ImportAll + ImportMem;
    Surface=WaylandSurfaceRenderElement<R>,
    Solid=SolidColorRenderElement,
    Preview=crate::backend::wayland::preview::PreviewElement<R>,
    Eva=smithay::backend::renderer::element::memory::MemoryRenderBufferRenderElement<R>,
}

#[derive(Default)]
struct WinitInput {
    focused: bool,
    ime_pointer_regions: Vec<NestedImePointerRegion>,
    ime_pressed_buttons: HashSet<u32>,
}

type SharedState = nested::SharedState<WinitInput>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NestedImeSlot {
    AboveParent,
    Legacy,
}

fn nested_ime_parent_slot(
    mapped: bool,
    on_output: bool,
    terminal_exit: bool,
    legacy: bool,
) -> Option<NestedImeSlot> {
    if !mapped || !on_output || terminal_exit {
        return None;
    }
    Some(if legacy {
        NestedImeSlot::Legacy
    } else {
        NestedImeSlot::AboveParent
    })
}

/// The managed toplevel and surface origin used by the last successful submit.
struct NestedImePointerRegion {
    parent: WindowId,
    surface: wayland_server::Weak<WlSurface>,
    origin: Point<i32, Logical>,
    output: Rectangle<i32, Logical>,
}

fn nested_ime_pointer_focus(
    state: &JwmWaylandState,
    shared: &Mutex<SharedState>,
    location: Point<f64, Logical>,
    ordinary_hit: Option<WindowId>,
) -> Option<(WlSurface, Point<f64, Logical>)> {
    let parent = ordinary_hit?;
    let pointer = state.seat.get_pointer()?;
    // Only promote the popup over its own focused managed client. Higher
    // surfaces, an XDG grab, a WM overlay and ordinary drags take precedence.
    if state.session_locked
        || state.point_in_monitor_shade(location)
        || state.active_toplevel != Some(parent)
        || state.popup_grab_toplevel.is_some()
        || state.terminal_exit_visual.is_some()
        || state.popup_surface_under(location).is_some()
        || pointer.is_grabbed()
    {
        return None;
    }
    let shared = shared.lock_safe();
    if shared.system_ui_grab_active {
        return None;
    }
    shared.host.ime_pointer_regions.iter().find_map(|region| {
        if region.parent != parent || !region.output.to_f64().contains(location) {
            return None;
        }
        let root = region.surface.upgrade().ok()?;
        let (surface, origin) =
            under_from_surface_tree(&root, location, region.origin, WindowSurfaceType::ALL)?;
        Some((surface, origin.to_f64()))
    })
}

fn update_ime_button_capture(
    buttons: &mut HashSet<u32>,
    button: u32,
    pressed: bool,
    start: bool,
    retain_grab: bool,
) -> bool {
    if !pressed {
        return buttons.remove(&button);
    }
    if start || (retain_grab && !buttons.is_empty()) {
        buttons.insert(button);
        true
    } else {
        false
    }
}

impl nested::PointerRouting for WinitInput {
    fn ime_target(
        state: &JwmWaylandState,
        shared: &Mutex<SharedState>,
        location: Point<f64, Logical>,
        hit: Option<WindowId>,
        button: Option<(u32, ButtonState)>,
    ) -> nested::ImeTarget {
        let focus = match button {
            Some((_, ButtonState::Released)) => None,
            _ => nested_ime_pointer_focus(state, shared, location, hit),
        };
        let Some((code, button_state)) = button else {
            let captured = focus.is_some()
                || (!state.session_locked
                    && !state.point_in_monitor_shade(location)
                    && state.seat.get_pointer().is_some_and(|p| p.is_grabbed())
                    && !shared.lock_safe().host.ime_pressed_buttons.is_empty());
            return nested::ImeTarget {
                focus,
                captured,
                locked_release: false,
            };
        };
        let pressed = button_state == ButtonState::Pressed;
        let retain_grab = state.seat.get_pointer().is_some_and(|p| p.is_grabbed())
            && !state.session_locked
            && !state.point_in_monitor_shade(location);
        let captured = update_ime_button_capture(
            &mut shared.lock_safe().host.ime_pressed_buttons,
            code,
            pressed,
            focus.is_some(),
            retain_grab,
        );
        let locked_release = captured
            && !pressed
            && (state.session_locked || state.point_in_monitor_shade(location));
        nested::ImeTarget {
            focus,
            captured,
            locked_release,
        }
    }
}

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

        let mut elements: Vec<WinitRenderElement<GlesRenderer>> = Vec::new();
        #[allow(
            clippy::mutable_key_type,
            reason = "Wayland Weak hashes by stable protocol-object identity; a set is required for frame visibility and output enter/leave differences"
        )]
        let mut visible_surfaces: HashSet<wayland_server::Weak<WlSurface>> = HashSet::new();
        let mut frame_roots: Vec<WlSurface> = Vec::new();

        // Cursor (top-most). Rendered by us.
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
            elements.push(WinitRenderElement::Solid(cursor));
        }

        // Session lock: the lock surface over an opaque shield, in front of
        // every client, exactly as the DRM path draws it. The shield alone
        // covers an output the locker has no surface on yet.
        let locked_epoch = state.session_locked.then_some(state.session_lock_epoch);
        if locked_epoch.is_none() {
            if let Some(element) = self.companion_node.render(self.winit_backend.renderer()) {
                elements.push(WinitRenderElement::Eva(element));
            }

            if let Some(element) = self
                .eva_overlay
                .render(self.winit_backend.renderer(), (out_w, out_h))
            {
                elements.push(WinitRenderElement::Eva(element));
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
                        self.winit_backend.renderer(),
                        Point::<i32, Physical>::from((0, 0)),
                        scale,
                        1.0,
                    );
                elements.extend(lock_elements.into_iter().map(WinitRenderElement::Surface));
            }
            elements.push(WinitRenderElement::Solid(SolidColorRenderElement::new(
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
                            self.winit_backend.renderer(),
                            location,
                            scale,
                            1.0,
                        );
                    elements.extend(layer_elements.into_iter().map(WinitRenderElement::Surface));
                }
            }
        }

        if let Some(preview) = self.dock_preview
            && let Some((preview_elements, surface)) = crate::backend::wayland::preview::render(
                self.winit_backend.renderer(),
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
            elements.extend(
                preview_elements
                    .into_iter()
                    .map(WinitRenderElement::Preview),
            );
        }

        let ime_anchors: Vec<_> = if locked_epoch.is_none() {
            state
                .im_popup_positions()
                .into_iter()
                .filter_map(|anchor| {
                    let parent = anchor.parent_window;
                    let legacy = state.layer_surfaces.contains_key(&parent)
                        || state.x11_surfaces.contains_key(&parent);
                    let bounds = state.nested_drawing_geometry(parent).map(|geo| {
                        Rectangle::<i32, Logical>::new(
                            (geo.x, geo.y).into(),
                            (geo.w as i32, geo.h as i32).into(),
                        )
                    });
                    let exit_visual = state
                        .terminal_exit_visual
                        .is_some_and(|(id, _)| id == parent);
                    let slot = nested_ime_parent_slot(
                        state.mapped_windows.contains(&parent),
                        bounds.is_some_and(|rect| rect.overlaps(output_rect_global)),
                        exit_visual,
                        legacy,
                    )?;
                    Some((anchor, slot))
                })
                .collect()
        } else {
            Vec::new()
        };
        let output = &self.output;
        let mut ime_pointer_regions = Vec::new();
        let render_ime =
            |anchor: &crate::backend::wayland::state::ImPopupAnchor,
             renderer: &mut GlesRenderer,
             frame_roots: &mut Vec<WlSurface>,
             visible_surfaces: &mut HashSet<wayland_server::Weak<WlSurface>>,
             elements: &mut Vec<WinitRenderElement<GlesRenderer>>| {
                let im_surface = anchor.surface.clone();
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
                            output.enter(child_surface);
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
                        &tree, renderer, location, scale, 1.0,
                    );
                let drawable = !im_elements.is_empty();
                elements.extend(im_elements.into_iter().map(WinitRenderElement::Surface));
                drawable.then(|| NestedImePointerRegion {
                    parent: anchor.parent_window,
                    surface: im_surface.downgrade(),
                    origin: (abs_x, abs_y).into(),
                    output: output_rect_global,
                })
            };
        let drawing_order = state.nested_drawing_order();
        for win in &drawing_order {
            // Layer surfaces are already composed in their dedicated passes;
            // policy raising a Dock must not paint translucent panels twice.
            if state.layer_surfaces.contains_key(win) {
                continue;
            }
            if !state.mapped_windows.contains(win) {
                continue;
            }
            let Some(geo) = state.nested_drawing_geometry(*win) else {
                continue;
            };
            let Some(surface) = state.surface_for_window(*win) else {
                continue;
            };

            // Render popups belonging to this toplevel above it.
            let popup_rects = if state.terminal_exit_visual.is_some_and(|(id, _)| id == *win) {
                Vec::new()
            } else {
                state.popup_rects_for_toplevel(*win)
            };
            for (popup_surface, popup_rect) in popup_rects {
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
                        self.winit_backend.renderer(),
                        location,
                        scale,
                        1.0,
                    );
                elements.extend(popup_elements.into_iter().map(WinitRenderElement::Surface));
            }

            let win_rect = Rectangle::<i32, Logical>::new(
                (geo.x, geo.y).into(),
                (geo.w as i32, geo.h as i32).into(),
            );
            if !win_rect.overlaps(output_rect_global) {
                continue;
            }

            // DamageTracker consumes front-to-back elements. Keep IM popups
            // above their own mapped client, below its xdg popups and higher
            // surfaces; don't promote stale anchors from hidden windows.
            for (anchor, _) in ime_anchors.iter().filter(|(anchor, slot)| {
                *slot == NestedImeSlot::AboveParent && anchor.parent_window == *win
            }) {
                if let Some(region) = render_ime(
                    anchor,
                    self.winit_backend.renderer(),
                    &mut frame_roots,
                    &mut visible_surfaces,
                    &mut elements,
                ) {
                    ime_pointer_regions.push(region);
                }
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
            let win_elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
                AsRenderElements::<GlesRenderer>::render_elements(
                    &tree,
                    self.winit_backend.renderer(),
                    location,
                    scale,
                    1.0,
                );
            elements.extend(win_elements.into_iter().map(WinitRenderElement::Surface));

            // Server-side borders for tiling WM.
            if geo.border > 0 {
                let bw = geo.border as i32;
                let [cr, cg, cb, ca] = state
                    .window_border_color
                    .get(win)
                    .copied()
                    .unwrap_or([0.3, 0.3, 0.35, 1.0]);
                let border_color = Color32F::new(cr, cg, cb, ca);
                let full_geo: Rectangle<i32, Physical> = Rectangle::new(
                    (geo.x - ox - bw, geo.y - oy - bw).into(),
                    (geo.w as i32 + 2 * bw, geo.h as i32 + 2 * bw).into(),
                );
                elements.push(WinitRenderElement::Solid(SolidColorRenderElement::new(
                    Id::new(),
                    full_geo,
                    0usize,
                    border_color,
                    Kind::Unspecified,
                )));
            }
        }

        // Keep known legacy layers/XWayland in their previous position, but
        // require that their real parent surface rendered on this output.
        // Native anchors which did not match a drawn parent never fall back.
        for (anchor, _) in ime_anchors
            .iter()
            .filter(|(_, slot)| *slot == NestedImeSlot::Legacy)
        {
            if !state
                .surface_for_window(anchor.parent_window)
                .is_some_and(|parent| visible_surfaces.contains(&parent.downgrade()))
            {
                continue;
            }
            let _ = render_ime(
                anchor,
                self.winit_backend.renderer(),
                &mut frame_roots,
                &mut visible_surfaces,
                &mut elements,
            );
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
        elements.push(WinitRenderElement::Solid(bg));

        // NOTE: `WinitGraphicsBackend::buffer_age()` is only meaningful *after* binding.
        // Querying it before bind will call `eglQuerySurface` while no surface is current on
        // some drivers (notably NVIDIA), which can spam `EGL_BAD_SURFACE` and break damage logic.
        // Using `age = 0` forces a conservative full redraw.
        let age = 0;

        self.shared.lock_safe().host.ime_pointer_regions.clear();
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
                    &elements,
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
            );
        }

        if let Err(err) = self.winit_backend.submit(submit_damage.as_deref()) {
            self.host_surface_presented = false;
            log::warn!("[wayland-winit] submit failed: {err:?}");
            self.needs_render = true;
            return Ok(());
        }

        self.host_surface_presented = true;
        self.shared.lock_safe().host.ime_pointer_regions = ime_pointer_regions;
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
        let host = Host::Winit;
        let mut server = nested::Server::new(host)?;
        let shared = Arc::new(Mutex::new(SharedState::new(WinitInput::default())));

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
                            shared.lock_safe().host.focused = focused;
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

        // We render our own cursor; hide host cursor.
        backend.winit_backend.window().set_cursor_visible(false);

        Ok(backend)
    }
}

impl CompositorBenchmark for WaylandWinitBackend {}
impl BackendDiagnostics for WaylandWinitBackend {}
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
                RawWindowHandle::Wayland(_) => self.shared.lock_safe().host.focused,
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
                self.shared.lock_safe().host.focused,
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
impl CompositorWindowEffects for WaylandWinitBackend {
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
impl CompositorAnnotation for WaylandWinitBackend {}
impl DisplayControl for WaylandWinitBackend {}
impl RenderScheduler for WaylandWinitBackend {
    fn request_render(&mut self) {
        self.needs_render = true;
        self.state.get_mut().request_client_flush();
    }
}

impl Backend for WaylandWinitBackend {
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
        &mut *self.color_allocator
    }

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
    #[test]
    fn nested_ime_paints_only_live_on_output_parents_in_their_policy_slot() {
        use super::{NestedImeSlot, nested_ime_parent_slot};
        assert_eq!(
            nested_ime_parent_slot(true, true, false, false),
            Some(NestedImeSlot::AboveParent)
        );
        assert_eq!(
            nested_ime_parent_slot(true, true, false, true),
            Some(NestedImeSlot::Legacy)
        );
        for legacy in [false, true] {
            assert_eq!(nested_ime_parent_slot(false, true, false, legacy), None);
            assert_eq!(nested_ime_parent_slot(true, false, false, legacy), None);
            assert_eq!(nested_ime_parent_slot(true, true, true, legacy), None);
        }
    }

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

    #[test]
    fn locked_ime_release_retires_the_capture_without_retargeting_it() {
        use crate::backend::wayland::nested::PointerRouting;
        use crate::backend::wayland_udev::image_copy_capture::wire_test_client::Server;

        let mut server = Server::new();
        server.state.session_locked = true;
        let shared = Mutex::new(SharedState::new(WinitInput::default()));
        shared.lock_safe().host.ime_pressed_buttons.insert(272);
        let release = || {
            WinitInput::ime_target(
                &server.state,
                &shared,
                (10.0, 10.0).into(),
                None,
                Some((272, ButtonState::Released)),
            )
        };
        let captured = release();
        assert!(captured.captured && captured.locked_release);
        assert!(captured.focus.is_none());
        assert!(!release().captured);
        assert!(shared.lock_safe().host.ime_pressed_buttons.is_empty());
    }

    #[test]
    fn winit_ime_consumes_only_buttons_covered_by_its_own_grab() {
        let mut buttons = HashSet::new();
        assert!(!update_ime_button_capture(
            &mut buttons,
            272,
            true,
            false,
            true
        ));
        assert!(update_ime_button_capture(
            &mut buttons,
            272,
            true,
            true,
            false
        ));
        assert!(!update_ime_button_capture(
            &mut buttons,
            273,
            true,
            false,
            false
        ));
        assert!(update_ime_button_capture(
            &mut buttons,
            273,
            true,
            false,
            true
        ));
        assert!(!update_ime_button_capture(
            &mut buttons,
            274,
            false,
            false,
            true
        ));
        assert!(update_ime_button_capture(
            &mut buttons,
            272,
            false,
            false,
            true
        ));
        assert!(update_ime_button_capture(
            &mut buttons,
            273,
            false,
            false,
            false
        ));
        assert!(!update_ime_button_capture(
            &mut buttons,
            273,
            false,
            false,
            false
        ));
        assert!(buttons.is_empty());
    }
}
