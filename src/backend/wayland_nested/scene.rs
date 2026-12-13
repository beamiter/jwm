//! One front-to-back scene for both nested hosts. Only submission, buffer
//! age and host input transport differ. A failed submit never activates a
//! new IME hit region or releases the pending frame callbacks.

use super::{NestedCursor, SharedState, input::ImePointerRegion};
use crate::backend::common_define::WindowId;
use crate::backend::wayland::state::{ImPopupAnchor, JwmWaylandState};
use crate::sync_ext::MutexExt;
use smithay::backend::renderer::element::solid::SolidColorRenderElement;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::{AsRenderElements, Id, Kind};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::utils::RendererSurfaceStateUserData;
use smithay::backend::renderer::{Color32F, ImportAll, ImportMem};
use smithay::desktop::layer_map_for_output;
use smithay::desktop::space::SurfaceTree;
use smithay::desktop::utils::bbox_from_surface_tree;
use smithay::output::Output;
use smithay::reexports::wayland_server::{Resource, Weak, protocol::wl_surface::WlSurface};
use smithay::utils::{Logical, Physical, Point, Rectangle, Scale};
use smithay::wayland::compositor::{TraversalAction, with_surface_tree_downward};
use smithay::wayland::shell::wlr_layer::Layer;
use std::collections::HashSet;
use std::sync::Mutex;

smithay::backend::renderer::element::render_elements! {
    pub NestedElement<R> where R: ImportAll + ImportMem;
    Surface=WaylandSurfaceRenderElement<R>,
    Solid=SolidColorRenderElement,
    Preview=crate::backend::wayland::preview::PreviewElement<R>,
    Memory=smithay::backend::renderer::element::memory::MemoryRenderBufferRenderElement<R>,
}

pub(crate) struct Scene {
    pub(crate) dock_preview: Option<crate::backend::wayland::preview::Preview>,
    pub(crate) preview_edge: xbar_core::BarEdge,
    pub(crate) eva_overlay: crate::backend::wayland::eva::EvaElement,
    pub(crate) companion_node: crate::backend::wayland::eva::CompanionElement,
    surfaces_on_output: HashSet<Weak<WlSurface>>,
    cursor: NestedCursor,
    background_id: Id,
}

#[derive(Default)]
pub(crate) struct Frame {
    pub(crate) elements: Vec<NestedElement<GlesRenderer>>,
    visible: HashSet<Weak<WlSurface>>,
    roots: Vec<WlSurface>,
    ime_regions: Vec<ImePointerRegion>,
}

impl Frame {
    pub(crate) fn presented(self, output: &Output, shared: &Mutex<SharedState>) {
        shared.lock_safe().ime_pointer_regions = self.ime_regions;
        super::send_frames(output, &self.roots, &self.visible);
    }
}

impl Scene {
    pub(crate) fn new() -> Self {
        Self {
            dock_preview: None,
            preview_edge: xbar_core::BarEdge::Top,
            eva_overlay: Default::default(),
            companion_node: Default::default(),
            surfaces_on_output: HashSet::new(),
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
        self.eva_overlay.needs_frame()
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
        let wm_grab = {
            let mut input = shared.lock_safe();
            input.ime_pointer_regions.clear();
            input.system_ui_grab_active
        };
        let mut frame = Frame::default();
        self.cursor.append(
            renderer,
            state,
            wm_grab,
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
        if let Some(shield) = lock_shield {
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
        } else {
            if let Some(element) = self.companion_node.render(builder.renderer) {
                builder.frame.elements.push(NestedElement::Memory(element));
            }
            if let Some(element) = self.eva_overlay.render(builder.renderer, size) {
                builder.frame.elements.push(NestedElement::Memory(element));
            }
            builder.layers([Layer::Overlay, Layer::Top]);
            if let Some(preview) = self.dock_preview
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
            builder.windows(state);
            builder.layers([Layer::Bottom, Layer::Background]);
            builder.backdrop(self.background_id.clone());
        }
        let frame = builder.frame;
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
        self.track(root);
        let tree = SurfaceTree::from_surface(root);
        let elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
            AsRenderElements::<GlesRenderer>::render_elements(
                &tree,
                self.renderer,
                (origin.x, origin.y).into(),
                self.scale,
                1.0,
            );
        let drawable = !elements.is_empty();
        self.frame
            .elements
            .extend(elements.into_iter().map(NestedElement::Surface));
        drawable
    }

    fn layers(&mut self, order: [Layer; 2]) {
        let map = layer_map_for_output(self.output);
        for layer in order {
            for surface in map.layers_on(layer) {
                if let Some(geo) = map.layer_geometry(surface)
                    && geo.overlaps(self.bounds)
                {
                    self.surface(surface.wl_surface(), geo.loc);
                }
            }
        }
    }

    fn ime(&mut self, anchor: &ImPopupAnchor, interactive: bool) {
        let surface = &anchor.surface;
        let bbox = bbox_from_surface_tree(surface, Point::<i32, Logical>::from((0, 0)));
        let width = bbox.size.w.max(1);
        let height = bbox.size.h.max(1);
        let x = (anchor.x + bbox.loc.x)
            .min(anchor.area_right - width)
            .max(anchor.area_left);
        let below = anchor.cursor_bottom + bbox.loc.y;
        let y = if below + height <= anchor.area_bottom {
            below
        } else {
            (anchor.cursor_top - height).max(anchor.area_top)
        };
        let origin = (x - bbox.loc.x, y - bbox.loc.y).into();
        if self.surface(surface, origin) && interactive {
            self.frame.ime_regions.push(ImePointerRegion {
                parent: anchor.parent_window,
                surface: surface.downgrade(),
                origin,
                output: self.bounds,
            });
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
                        self.surface(&popup, rect.loc);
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
            self.surface(&surface, rect.loc);
            if geo.border > 0 {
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
