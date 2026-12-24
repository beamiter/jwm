//! XWayland exports a rectangular buffer for the reparenting frame, even
//! when the X11 client has holes. Use the original window's bounding region
//! for rendering and intersect it with the independent input shape for hits.
use super::state::JwmWaylandState;
use crate::backend::{api::BackendEvent, common_define::WindowId};
use smithay::{
    backend::renderer::{
        Renderer,
        element::{Element, Id, RenderElement},
        utils::{CommitCounter, DamageSet},
    },
    reexports::{wayland_server::protocol::wl_surface::WlSurface, x11rb::protocol::shape::SK},
    utils::{
        Buffer, Logical, Physical, Point, Rectangle, Scale, Transform, user_data::UserDataMap,
    },
    xwayland::X11Surface,
};
use std::sync::Arc;

type Rect = Rectangle<i32, Logical>;
type Pixels = Rectangle<i32, Physical>;

#[derive(Debug, Default)]
pub(crate) struct WindowShape {
    bounding: Option<Mask>,
    input: Option<Vec<Rect>>,
}

#[derive(Debug, Clone)]
pub(crate) struct Mask {
    // Changing the contour damages the old and new geometry even when
    // there is no accompanying buffer commit.
    id: Id,
    rects: Arc<[Rect]>,
}

impl Mask {
    fn contains(&self, local: Point<i32, Logical>) -> bool {
        self.rects.iter().any(|rect| rect.contains(local))
    }

    pub(crate) fn new(rects: Vec<Rect>) -> Self {
        Self {
            id: Id::new(),
            rects: rects.into(),
        }
    }

    #[cfg(feature = "backend-wayland-udev")]
    pub(crate) fn id(&self) -> &Id {
        &self.id
    }

    /// Project a backdrop into the same contour as the offscreen texture.
    #[cfg(feature = "backend-wayland-udev")]
    pub(crate) fn projected_rects(
        &self,
        (x, y, w, h): (f32, f32, f32, f32),
        (width, height): (u32, u32),
    ) -> impl Iterator<Item = crate::core::types::Rect> + '_ {
        let scale = [
            f64::from(w) / f64::from(width.max(1)),
            f64::from(h) / f64::from(height.max(1)),
        ];
        self.rects
            .iter()
            .map(move |&rect| project_rect(rect, [x.into(), y.into()], scale))
    }

    #[cfg(any(feature = "backend-wayland-udev", test))]
    pub(crate) fn is_empty(&self) -> bool {
        self.rects.is_empty()
    }
}

impl WindowShape {
    fn accepts(&self, local: Point<i32, Logical>) -> bool {
        self.bounding
            .as_ref()
            .is_none_or(|mask| mask.contains(local))
            && self
                .input
                .as_ref()
                .is_none_or(|region| region.iter().any(|rect| rect.contains(local)))
    }
}

impl JwmWaylandState {
    pub(super) fn watch_x11_shape(&mut self, window: WindowId, client: &X11Surface) {
        let Some(shaped) = client.watch_shape() else {
            return;
        };
        let bounding =
            shaped.then(|| Mask::new(client.shape_rectangles(SK::BOUNDING).unwrap_or_default()));
        // QueryExtents only reports bounding and clip shapes. An ordinary
        // full input rectangle must keep following future configure sizes.
        let full = Rect::from_size(client.last_configure().size);
        let input = client.shape_rectangles(SK::INPUT).filter(|r| r != &[full]);
        if bounding.is_some() || input.is_some() {
            let _ = client.sync_frame_input_shape(bounding.is_some(), input.is_some());
            self.x11_shapes
                .insert(window, WindowShape { bounding, input });
        }
    }

    pub(super) fn update_x11_shape(&mut self, client: &X11Surface, kind: SK, shaped: bool) {
        let Some(&window) = self.x11_surface_to_window.get(&client.window_id()) else {
            return;
        };
        let shape = self.x11_shapes.entry(window).or_default();
        let rects = shaped.then(|| client.shape_rectangles(kind).unwrap_or_default());
        if kind == SK::BOUNDING {
            shape.bounding = rects.map(Mask::new);
        } else if kind == SK::INPUT {
            shape.input = rects;
        }
        let _ = client.sync_frame_input_shape(shape.bounding.is_some(), shape.input.is_some());
        if shape.bounding.is_none() && shape.input.is_none() {
            self.x11_shapes.remove(&window);
        }
        if kind == SK::BOUNDING {
            self.invalidate_presentation_generation();
            self.needs_redraw = true;
            self.push_event(BackendEvent::ShapeChanged { window, shaped });
        }
    }

    pub(crate) fn window_covers_point(&self, window: WindowId, x: i32, y: i32) -> bool {
        self.bounding_shape(window)
            .is_none_or(|mask| mask.contains((x, y).into()))
    }

    pub(crate) fn bounding_shape(&self, window: WindowId) -> Option<&Mask> {
        self.x11_shapes.get(&window)?.bounding.as_ref()
    }

    #[cfg(all(test, feature = "backend-wayland-udev"))]
    pub(crate) fn set_test_bounding_shape(&mut self, window: WindowId, rects: Option<Vec<Rect>>) {
        self.x11_shapes.entry(window).or_default().bounding = rects.map(Mask::new);
    }

    pub(super) fn shape_accepts_input(&self, window: WindowId, local: Point<f64, Logical>) -> bool {
        self.x11_shapes
            .get(&window)
            .is_none_or(|shape| shape.accepts(local.to_i32_floor()))
    }
}

/// A shaped surface has no rectangular opaque guarantee and cannot be
/// promoted to a hardware plane. Keep the original storage private and clip
/// only the damaged pixels. The same wrapper also clips scaled previews.
#[derive(Debug)]
pub(crate) struct Shaped<E> {
    element: E,
    id: Id,
    rects: Arc<[Rect]>,
    offset: Point<f64, Logical>,
    extent: smithay::utils::Size<f64, Logical>,
}

impl<E: Element> Shaped<E> {
    pub(crate) fn new(
        element: E,
        mask: &Mask,
        root: &WlSurface,
        origin: Point<i32, Physical>,
        scale: Scale<f64>,
    ) -> Self {
        let root_element = element.id() == &Id::from_wayland_resource(root);
        let geometry = element.geometry(scale);
        Self {
            element,
            id: if root_element {
                mask.id.clone()
            } else {
                Id::new()
            },
            rects: mask.rects.clone(),
            offset: (origin - geometry.loc).to_f64().to_logical(scale),
            extent: geometry.size.to_f64().to_logical(scale),
        }
    }
}

impl<E: Element> Element for Shaped<E> {
    fn id(&self) -> &Id {
        &self.id
    }
    fn current_commit(&self) -> CommitCounter {
        self.element.current_commit()
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        self.element.src()
    }
    fn transform(&self) -> Transform {
        self.element.transform()
    }
    fn geometry(&self, scale: Scale<f64>) -> Pixels {
        self.element.geometry(scale)
    }
    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.element.damage_since(scale, commit)
    }
    fn alpha(&self) -> f32 {
        self.element.alpha()
    }
}

impl<R: Renderer, E: RenderElement<R>> RenderElement<R> for Shaped<E> {
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Pixels,
        damage: &[Pixels],
        _opaque: &[Pixels],
        cache: Option<&UserDataMap>,
    ) -> Result<(), R::Error> {
        if self.extent.is_empty() || src.is_empty() || dst.is_empty() || damage.is_empty() {
            return Ok(());
        }
        let projection = Projection::new(
            self.extent,
            self.offset,
            self.src(),
            src,
            self.transform(),
            dst,
        );
        let mut clipped = Vec::new();
        for rect in self.rects.iter() {
            let area = projection.project(*rect);
            for damage in damage {
                if let Some(part) = area.intersection(*damage).filter(|r| !r.is_empty()) {
                    clipped.push(part);
                    // X shapes can be complex. Bound scratch space even on a
                    // heavily damaged screen.
                    if clipped.len() == 256 {
                        self.element.draw(frame, src, dst, &clipped, &[], cache)?;
                        clipped.clear();
                    }
                }
            }
        }
        if !clipped.is_empty() {
            self.element.draw(frame, src, dst, &clipped, &[], cache)?;
        }
        Ok(())
    }
}

fn project_rect(rect: Rect, offset: [f64; 2], scale: [f64; 2]) -> crate::core::types::Rect {
    crate::backend::compositor_common::math::project_shape_rect(
        crate::core::types::Rect::new(rect.loc.x, rect.loc.y, rect.size.w, rect.size.h),
        offset,
        scale,
    )
}

// Constrained workspace previews can crop the buffer before scaling it.
// Convert the crop back into the region's logical coordinates.
struct Projection {
    offset: Point<f64, Logical>,
    scale: Scale<f64>,
}

impl Projection {
    fn new(
        extent: smithay::utils::Size<f64, Logical>,
        mut offset: Point<f64, Logical>,
        source: Rectangle<f64, Buffer>,
        mut crop: Rectangle<f64, Buffer>,
        transform: Transform,
        dst: Pixels,
    ) -> Self {
        crop.loc -= source.loc;
        let logical = source.size.to_logical(1., transform);
        let crop = crop.to_logical(logical / extent, transform, &source.size);
        offset -= crop.loc;
        let scale = Scale::from((
            dst.size.w as f64 / crop.size.w,
            dst.size.h as f64 / crop.size.h,
        ));
        Self { offset, scale }
    }

    fn project(&self, rect: Rect) -> Pixels {
        let rect = project_rect(
            rect,
            [self.offset.x * self.scale.x, self.offset.y * self.scale.y],
            [self.scale.x, self.scale.y],
        );
        Pixels::new((rect.x, rect.y).into(), (rect.w, rect.h).into())
    }
}

#[cfg(feature = "backend-wayland-nested")]
pub(crate) mod nested {
    use super::*;
    use smithay::backend::renderer::{
        element::{
            AsRenderElements, Kind,
            surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
        },
        gles::GlesRenderer,
    };

    smithay::backend::renderer::element::render_elements! {
        pub(crate) WindowElement<=GlesRenderer>;
        Rectangular=WaylandSurfaceRenderElement<GlesRenderer>,
        Shaped=Shaped<WaylandSurfaceRenderElement<GlesRenderer>>,
    }

    pub(crate) struct WindowTree<'a> {
        pub(crate) root: &'a WlSurface,
        pub(crate) mask: Option<&'a Mask>,
    }

    impl AsRenderElements<GlesRenderer> for WindowTree<'_> {
        type RenderElement = WindowElement;

        fn render_elements<C: From<WindowElement>>(
            &self,
            renderer: &mut GlesRenderer,
            location: Point<i32, Physical>,
            scale: Scale<f64>,
            alpha: f32,
        ) -> Vec<C> {
            let elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
                render_elements_from_surface_tree(
                    renderer,
                    self.root,
                    location,
                    scale,
                    alpha,
                    Kind::Unspecified,
                );
            elements
                .into_iter()
                .map(|element| {
                    C::from(match self.mask {
                        Some(mask) => WindowElement::Shaped(Shaped::new(
                            element, mask, self.root, location, scale,
                        )),
                        None => WindowElement::Rectangular(element),
                    })
                })
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjacent_shape_spans_share_a_pixel_edge_after_scaling_and_cropping() {
        let proj = Projection::new(
            (80., 40.).into(),
            (0., 0.).into(),
            Rectangle::new((20., 10.).into(), (160., 80.).into()),
            Rectangle::new((40., 10.).into(), (80., 80.).into()),
            Transform::Normal,
            Pixels::from_size((50, 50).into()),
        );
        let first = proj.project(Rect::new((10, 0).into(), (2, 40).into()));
        let second = proj.project(Rect::new((12, 0).into(), (2, 40).into()));
        let third = proj.project(Rect::new((14, 0).into(), (36, 40).into()));
        assert_eq!(first, Pixels::from_size((3, 50).into()));
        assert_eq!(second, Pixels::new((3, 0).into(), (2, 50).into()));
        assert_eq!(third, Pixels::new((5, 0).into(), (45, 50).into()));
    }
}
