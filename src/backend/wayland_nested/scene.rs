//! One front-to-back scene for both nested hosts. Only submission, buffer
//! age and host input transport differ. A failed submit never activates a
//! new IME hit region or releases the pending frame callbacks.

use super::{NestedCursor, SharedState};
use crate::backend::common_define::{StdCursorKind, WindowId};
use crate::backend::wayland::ime::ImePointerRegion;
use crate::backend::wayland::shape::{
    Mask,
    nested::{WindowElement, WindowTree},
};
use crate::backend::wayland::state::{ImPopupAnchor, JwmWaylandState};
use crate::sync_ext::MutexExt;
use smithay::backend::renderer::Color32F;
use smithay::backend::renderer::element::solid::SolidColorRenderElement;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::{AsRenderElements, Id, Kind};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::utils::RendererSurfaceStateUserData;
use smithay::desktop::layer_map_for_output;
use smithay::output::Output;
use smithay::reexports::wayland_server::{Resource, Weak, protocol::wl_surface::WlSurface};
use smithay::utils::{Logical, Physical, Point, Rectangle, Scale};
use smithay::wayland::compositor::{TraversalAction, with_surface_tree_downward};
use smithay::wayland::shell::wlr_layer::Layer;
use std::collections::HashSet;
use std::sync::Mutex;

#[path = "panel_blur.rs"]
mod panel_blur;
#[path = "panel_render.rs"]
mod panel_render;
#[path = "panel_state.rs"]
pub(crate) mod panel_state;
use panel_state::PanelState;
#[path = "workspace_preview.rs"]
mod workspace_preview;

smithay::backend::renderer::element::render_elements! {
    pub NestedElement<=GlesRenderer>;
    Workspace=workspace_preview::Thumbnail,
    Glass=smithay::backend::renderer::gles::element::TextureShaderElement,
    Surface=WaylandSurfaceRenderElement<GlesRenderer>,
    Window=WindowElement,
    Solid=SolidColorRenderElement,
    Preview=crate::backend::wayland::preview::PreviewElement,
    Memory=smithay::backend::renderer::element::memory::MemoryRenderBufferRenderElement<GlesRenderer>,
}

pub(crate) struct Scene {
    pub(crate) expose: panel_render::overview::Overview,
    pub(crate) snap: panel_render::snap::Snap,
    pub(crate) pair_divider: panel_render::pair_divider::Divider,
    pub(crate) panel: PanelState,
    panel_renderer: panel_render::PanelRenderer,
    pub(crate) dock_preview: Option<crate::backend::wayland::preview::Preview>,
    pub(crate) dock_group: Option<crate::backend::api::DockGroupPreview>,
    group_background: Id,
    pub(crate) group_titles: crate::backend::wayland::preview::GroupTitles,
    group_selection: [Id; 4],
    pub(crate) preview_edge: xbar_core::BarEdge,
    pub(crate) eva_overlay: crate::backend::wayland::eva::EvaElement,
    pub(crate) companion_node: crate::backend::wayland::eva::CompanionElement,
    surfaces_on_output: HashSet<Weak<WlSurface>>,
    pub(crate) drag_cursor: Option<StdCursorKind>,
    cursor: NestedCursor,
    background_id: Id,
}

#[derive(Default)]
pub(crate) struct Frame {
    panel_hit: Option<panel_render::PanelHit>,
    pub(crate) elements: Vec<NestedElement>,
    visible: HashSet<Weak<WlSurface>>,
    roots: Vec<WlSurface>,
    ime_regions: Vec<ImePointerRegion>,
}

impl Frame {
    pub(crate) fn presented(
        self,
        output: &Output,
        state: &JwmWaylandState,
        panel: &mut PanelState,
    ) {
        panel.presented(self.panel_hit);
        *state.ime_pointer_regions.lock_safe() = self.ime_regions;
        super::send_frames(output, &self.roots, &self.visible);
    }
}

impl Scene {
    pub(crate) fn new() -> Self {
        Self {
            expose: Default::default(),
            snap: Default::default(),
            pair_divider: Default::default(),
            panel: PanelState::default(),
            panel_renderer: Default::default(),
            dock_preview: None,
            dock_group: None,
            group_background: Id::new(),
            group_titles: Default::default(),
            group_selection: std::array::from_fn(|_| Id::new()),
            preview_edge: xbar_core::BarEdge::Top,
            eva_overlay: Default::default(),
            companion_node: Default::default(),
            surfaces_on_output: HashSet::new(),
            drag_cursor: None,
            cursor: NestedCursor::new(),
            background_id: Id::new(),
        }
    }

    pub(crate) fn needs_frame(&mut self) -> bool {
        if self
            .dock_preview
            .is_some_and(|preview| preview.deadline <= std::time::Instant::now())
        {
            self.dock_preview = None;
            return true;
        }
        self.snap.animating()
            || self.expose.animating()
            || self.panel_renderer.needs_frame()
            || self.eva_overlay.needs_frame()
    }

    /// Continue checking the host's live presentation state for Eva
    /// and the companion even after their appearance animations settle.
    pub(crate) fn needs_policy_updates(&self) -> bool {
        self.panel.overlay.is_some()
            || self.eva_overlay.visible()
            || crate::backend::compositor_common::companion_scene::enabled()
    }

    pub(crate) fn has_locked_panel(&self) -> bool {
        self.panel
            .overlay
            .as_ref()
            .is_some_and(|overlay| overlay.locked)
    }

    pub(crate) fn build(
        &mut self,
        renderer: &mut GlesRenderer,
        state: &JwmWaylandState,
        output: &Output,
        shared: &Mutex<SharedState>,
        size: (i32, i32),
        lock_shield: Option<Id>,
    ) -> Frame {
        if lock_shield.is_some() || self.panel.overlay.is_some() || self.expose.active() {
            self.snap.clear();
            self.pair_divider.set(None);
        }
        if lock_shield.is_some() || self.dock_group.is_none() {
            self.group_titles.clear();
        }
        state.ime_pointer_regions.lock_safe().clear();
        let wm_grab = shared.lock_safe().system_ui_grab_active;
        let mut frame = Frame::default();
        self.cursor.append(
            renderer,
            state,
            wm_grab
                .then_some(StdCursorKind::LeftPtr)
                .or(self.drag_cursor),
            output,
            &mut frame.roots,
            &mut frame.visible,
            &mut frame.elements,
        );
        let mut builder = Builder {
            output,
            renderer,
            frame,
            scale: Scale::from(output.current_scale().fractional_scale()),
            bounds: Rectangle::from_size(size.into()),
        };
        let desktop_start = builder.frame.elements.len();
        if let Some(shield) = lock_shield {
            self.panel_renderer.clear();
            if let Some(surface) = state
                .lock_surfaces
                .get(&output.name())
                .filter(|lock| lock.alive())
            {
                builder.surface(surface.wl_surface(), (0, 0).into());
            }
            // Never collect client callbacks, previews or input targets from
            // behind the opaque shield, even before the lock surface maps.
            builder.backdrop(shield);
        } else if self.has_locked_panel() {
            // The WM unlock prompt owns an opaque scene even if its texture
            // cannot be imported. Never draw a client behind the card.
            self.panel_renderer
                .append(&mut builder, &self.panel, state, size, desktop_start);
            builder.backdrop(self.background_id.clone());
        } else if self.expose.active() && self.panel.overlay.is_none() {
            self.panel_renderer.clear();
            // Collect the normal visible roots and their frame callbacks
            // once. Replace the desktop copies with the live grid, leaving
            // the cursor above and the user's wallpaper below it.
            builder.windows(state);
            builder.frame.elements.truncate(desktop_start);
            self.expose.append(&mut builder, state, size);
            builder.layers([Layer::Bottom, Layer::Background]);
            builder.backdrop(self.background_id.clone());
        } else {
            if let Some(element) = self.companion_node.render(builder.renderer) {
                builder.frame.elements.push(NestedElement::Memory(element));
            }
            if let Some(element) = self.eva_overlay.render(builder.renderer, size) {
                builder.frame.elements.push(NestedElement::Memory(element));
            }
            builder.layers([Layer::Overlay, Layer::Top]);
            if !wm_grab
                && let Some(preview) = self.dock_preview
                && let Some((elements, surface)) = crate::backend::wayland::preview::render(
                    builder.renderer,
                    state,
                    preview,
                    size.0,
                    size.1,
                    self.preview_edge,
                )
            {
                builder.track(&surface);
                builder
                    .frame
                    .elements
                    .extend(elements.into_iter().map(NestedElement::Preview));
            }
            if !wm_grab
                && let Some(group) = &self.dock_group
                && let Some((frame, cards)) =
                    crate::backend::compositor_common::dock_group::frames(group)
            {
                // Nested outputs use local scene coordinates. Reject a
                // foreign viewport rather than painting it over this output.
                if crate::backend::wayland::preview::group_fits_output(group.output, size) {
                    let label_height = crate::backend::wayland::preview::group_label_height();
                    for title in self.group_titles.render(builder.renderer, group, &cards) {
                        builder.frame.elements.push(NestedElement::Memory(title));
                    }
                    for (item, card) in group.windows.iter().zip(&cards) {
                        if let Some((elements, surface)) =
                            crate::backend::wayland::preview::render_at(
                                builder.renderer,
                                state,
                                item.window,
                                crate::backend::api::CompositorRect::new(
                                    card[0] + 6.,
                                    card[1] + 6.,
                                    card[2] - 12.,
                                    (card[3] - label_height - 12.).max(1.),
                                ),
                            )
                        {
                            builder.track(&surface);
                            builder
                                .frame
                                .elements
                                .extend(elements.into_iter().map(NestedElement::Preview));
                        }
                    }
                    let palette = crate::backend::compositor_common::ui_theme::palette();
                    if let Some(card) = cards.get(group.selected) {
                        let config = crate::config::CONFIG.load();
                        let color = palette.panel_accent(crate::backend::compositor_common::ui_theme::UiPalette::configured_accent(&config));
                        let [x, y, w, h] = *card;
                        let h = (h - label_height - 6.).max(1.);
                        for (id, rect) in self.group_selection.iter().zip([
                            [x, y, w, 2.],
                            [x, y + h - 2., w, 2.],
                            [x, y, 2., h],
                            [x + w - 2., y, 2., h],
                        ]) {
                            builder.frame.elements.push(NestedElement::Solid(
                                SolidColorRenderElement::new(
                                    id.clone(),
                                    Rectangle::<i32, Physical>::new(
                                        (rect[0].round() as i32, rect[1].round() as i32).into(),
                                        (rect[2].ceil() as i32, rect[3].ceil() as i32).into(),
                                    ),
                                    0usize,
                                    Color32F::new(color[0], color[1], color[2], 1.),
                                    Kind::Unspecified,
                                ),
                            ));
                        }
                    }
                    builder.frame.elements.push(NestedElement::Solid(
                        SolidColorRenderElement::new(
                            self.group_background.clone(),
                            Rectangle::<i32, Physical>::new(
                                (frame[0].round() as i32, frame[1].round() as i32).into(),
                                (frame[2].ceil() as i32, frame[3].ceil() as i32).into(),
                            ),
                            0usize,
                            Color32F::new(palette.panel[0], palette.panel[1], palette.panel[2], 1.),
                            Kind::Unspecified,
                        ),
                    ));
                }
            }
            // Place drag feedback below shell layers, above the window
            // being moved, without creating another input surface.
            self.pair_divider.append(&mut builder);
            self.snap.append(&mut builder, size);
            builder.windows(state);
            builder.layers([Layer::Bottom, Layer::Background]);
            builder.backdrop(self.background_id.clone());
            // Only desktop layers participate in backdrop sampling. Restore
            // front-to-back order with the cursor above all panel elements.
            let panel_start = builder.frame.elements.len();
            self.panel_renderer
                .append(&mut builder, &self.panel, state, size, desktop_start);
            let count = builder.frame.elements.len() - panel_start;
            builder.frame.elements[desktop_start..].rotate_right(count);
        }
        let mut frame = builder.frame;
        if wm_grab {
            frame.ime_regions.clear();
        }
        for gone in self.surfaces_on_output.difference(&frame.visible) {
            if let Ok(surface) = gone.upgrade() {
                output.leave(&surface);
            }
        }
        self.surfaces_on_output.clone_from(&frame.visible);
        frame
    }
}

struct Builder<'a> {
    output: &'a Output,
    renderer: &'a mut GlesRenderer,
    scale: Scale<f64>,
    bounds: Rectangle<i32, Logical>,
    frame: Frame,
}

impl Builder<'_> {
    fn backdrop(&mut self, id: Id) {
        self.frame
            .elements
            .push(NestedElement::Solid(SolidColorRenderElement::new(
                id,
                Rectangle::<i32, Physical>::from_size(self.bounds.size.to_physical(1)),
                0usize,
                Color32F::new(0.0, 0.0, 0.0, 1.0),
                Kind::Unspecified,
            )));
    }

    fn track(&mut self, root: &WlSurface) {
        self.frame.roots.push(root.clone());
        with_surface_tree_downward(
            root,
            (),
            |_, _, _| TraversalAction::DoChildren(()),
            |surface, states, _| {
                if let Some(data) = states.data_map.get::<RendererSurfaceStateUserData>()
                    && data.lock_safe().view().is_some()
                {
                    self.output.enter(surface);
                    self.frame.visible.insert(surface.downgrade());
                }
            },
            |_, _, _| true,
        );
    }

    fn surface(&mut self, root: &WlSurface, origin: Point<i32, Logical>) -> bool {
        self.window_surface(root, origin, None)
    }

    fn window_surface(
        &mut self,
        root: &WlSurface,
        origin: Point<i32, Logical>,
        mask: Option<&Mask>,
    ) -> bool {
        self.track(root);
        let tree = WindowTree { root, mask };
        let elements: Vec<WindowElement> =
            tree.render_elements(self.renderer, (origin.x, origin.y).into(), self.scale, 1.0);
        let drawable = !elements.is_empty();
        self.frame
            .elements
            .extend(elements.into_iter().map(NestedElement::Window));
        drawable
    }

    fn layers(&mut self, order: [Layer; 2]) {
        let map = layer_map_for_output(self.output);
        for layer in order {
            for surface in map.layers_on(layer) {
                if let Some(placement) =
                    crate::backend::wayland::layer::placement(&map, surface, self.scale.x)
                    && placement.visible((self.bounds.size.w, self.bounds.size.h))
                {
                    let root = placement.root;
                    self.surface(surface.wl_surface(), (root.x, root.y).into());
                }
            }
        }
    }

    fn ime(&mut self, anchor: &ImPopupAnchor, interactive: bool) {
        if self.surface(&anchor.surface, anchor.origin) && interactive {
            self.frame.ime_regions.push(anchor.region(self.bounds));
        }
    }

    fn windows(&mut self, state: &JwmWaylandState) {
        let anchors: Vec<_> = state
            .im_popup_positions()
            .into_iter()
            .filter_map(|anchor| {
                let parent = anchor.parent_window;
                let bounds = state.nested_drawing_geometry(parent).map(|geo| {
                    Rectangle::<i32, Logical>::new(
                        (geo.x, geo.y).into(),
                        (geo.w as i32, geo.h as i32).into(),
                    )
                });
                let slot = nested_ime_parent_slot(
                    state.mapped_windows.contains(&parent),
                    bounds.is_some_and(|rect| rect.overlaps(self.bounds)),
                    exiting(state, parent),
                    state.layer_surfaces.contains_key(&parent)
                        || state.x11_surfaces.contains_key(&parent),
                )?;
                Some((anchor, slot))
            })
            .collect();

        for win in state.nested_drawing_order() {
            if state.layer_surfaces.contains_key(&win) || !state.mapped_windows.contains(&win) {
                continue;
            }
            let (Some(geo), Some(surface)) = (
                state.nested_drawing_geometry(win),
                state.surface_for_window(win),
            ) else {
                continue;
            };
            // A dismissing terminal is a visual only. It cannot raise its
            // xdg or IME popups above the newly focused application.
            if !exiting(state, win) {
                for (popup, rect) in state.popup_rects_for_toplevel(win) {
                    if rect.overlaps(self.bounds) {
                        self.surface(&popup, state.popup_buffer_origin(&popup, rect));
                    }
                }
            }
            let rect = Rectangle::new((geo.x, geo.y).into(), (geo.w as i32, geo.h as i32).into());
            if !rect.overlaps(self.bounds) {
                continue;
            }
            for (anchor, _) in anchors.iter().filter(|(anchor, slot)| {
                *slot == NestedImeSlot::AboveParent && anchor.parent_window == win
            }) {
                self.ime(anchor, true);
            }
            let mask = state.bounding_shape(win);
            self.window_surface(
                &surface,
                rect.loc - state.surface_window_geometry_loc(&surface),
                mask,
            );
            if geo.border > 0 && mask.is_none() {
                let w = geo.border as i32;
                let [r, g, b, a] = state
                    .window_border_color
                    .get(&win)
                    .copied()
                    .unwrap_or([0.3, 0.3, 0.35, 1.0]);
                self.frame
                    .elements
                    .push(NestedElement::Solid(SolidColorRenderElement::new(
                        Id::new(),
                        Rectangle::<i32, Physical>::new(
                            (geo.x - w, geo.y - w).into(),
                            (rect.size.w + 2 * w, rect.size.h + 2 * w).into(),
                        ),
                        0usize,
                        Color32F::new(r, g, b, a),
                        Kind::Unspecified,
                    )));
            }
        }
        // Preserve the legacy layer/XWayland slot only for a parent that was drawn.
        for (anchor, _) in anchors
            .iter()
            .filter(|(_, slot)| *slot == NestedImeSlot::Legacy)
        {
            if state
                .surface_for_window(anchor.parent_window)
                .is_some_and(|parent| self.frame.visible.contains(&parent.downgrade()))
            {
                self.ime(anchor, false);
            }
        }
    }
}

fn exiting(state: &JwmWaylandState, window: WindowId) -> bool {
    state
        .terminal_exit_visual
        .is_some_and(|(id, _)| id == window)
}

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

#[cfg(test)]
mod tests {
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
}
