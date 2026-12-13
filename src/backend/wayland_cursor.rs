//! Shared native and nested pointer image policy. Smithay validates the
//! requesting seat, focused client and enter serial before calling the seat
//! handler. Never take the seat's pointer lock from that callback: focus
//! changes can reset the image while the lock is held.

use super::state::JwmWaylandState;
use crate::backend::common_define::StdCursorKind;
use crate::backend::xcursor_theme::XcursorImages;
use crate::sync_ext::MutexExt;
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::memory::MemoryRenderBuffer;
use smithay::backend::renderer::element::surface::{
    WaylandSurfaceRenderElement, render_elements_from_surface_tree,
};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::utils::RendererSurfaceStateUserData;
use smithay::input::pointer::{CursorIcon, CursorImageStatus, CursorImageSurfaceData};
use smithay::output::Output;
use smithay::reexports::wayland_server::{Resource, Weak, protocol::wl_surface::WlSurface};
use smithay::utils::{Logical, Physical, Point, Scale, Transform};
use smithay::wayland::compositor::{TraversalAction, with_states, with_surface_tree_downward};
use std::collections::{HashMap, HashSet};

/// Resolve named cursors to the same configured theme entries X11 uses.
fn named_kind(icon: CursorIcon) -> StdCursorKind {
    use CursorIcon::*;
    match icon {
        Pointer | Grab | ContextMenu => StdCursorKind::Hand,
        Text | VerticalText => StdCursorKind::XTerm,
        Progress | Wait => StdCursorKind::Watch,
        Cell | Crosshair => StdCursorKind::Crosshair,
        Move | Grabbing | AllScroll => StdCursorKind::Fleur,
        EResize | WResize | EwResize | ColResize => StdCursorKind::HDoubleArrow,
        NResize | SResize | NsResize | RowResize => StdCursorKind::VDoubleArrow,
        NwResize | NwseResize => StdCursorKind::TopLeftCorner,
        NeResize | NeswResize => StdCursorKind::TopRightCorner,
        SwResize => StdCursorKind::BottomLeftCorner,
        SeResize => StdCursorKind::BottomRightCorner,
        _ => StdCursorKind::LeftPtr,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FrameCursor {
    Hidden,
    Named(StdCursorKind),
    Surface(ClientCursor),
}

impl Default for FrameCursor {
    fn default() -> Self {
        Self::Named(StdCursorKind::LeftPtr)
    }
}

impl JwmWaylandState {
    /// Resolve once per frame, outside the input callback. Grabs and lock
    /// shields must neither disappear nor show an application-owned surface.
    pub(crate) fn frame_cursor(&self, wm_override: Option<StdCursorKind>) -> FrameCursor {
        if self.session_locked || self.point_in_monitor_shade(self.pointer_location) {
            return FrameCursor::default();
        }
        if let Some(kind) = wm_override {
            return FrameCursor::Named(kind);
        }
        if self.pointer_image == CursorImageStatus::default_named() {
            return FrameCursor::default();
        }
        let Some(focus) = self
            .seat
            .get_pointer()
            .and_then(|p| p.current_focus())
            .filter(Resource::is_alive)
        else {
            return FrameCursor::default();
        };
        match &self.pointer_image {
            CursorImageStatus::Hidden => FrameCursor::Hidden,
            CursorImageStatus::Named(icon) => FrameCursor::Named(named_kind(*icon)),
            CursorImageStatus::Surface(surface) => {
                if !surface.is_alive() || !surface.id().same_client_as(&focus.id()) {
                    return FrameCursor::default();
                }
                let hotspot = with_states(surface, |states| {
                    states
                        .data_map
                        .get::<CursorImageSurfaceData>()
                        .map(|data| data.lock_safe().hotspot)
                })
                .unwrap_or_default();
                FrameCursor::Surface(ClientCursor {
                    surface: surface.clone(),
                    hotspot,
                })
            }
        }
    }

    pub(crate) fn set_pointer_image(&mut self, image: CursorImageStatus) {
        // A reissued set_cursor on the same surface can change just its hotspot.
        if self.pointer_image != image || matches!(image, CursorImageStatus::Surface(_)) {
            self.pointer_image = image;
            self.needs_redraw = true;
        }
    }
}

/// Apply a committed wl_surface.offset exactly once, in logical coordinates.
pub(crate) fn offset_hotspot(data: &CursorImageSurfaceData, delta: Point<i32, Logical>) {
    let mut image = data.lock_safe();
    image.hotspot.x = image.hotspot.x.saturating_sub(delta.x);
    image.hotspot.y = image.hotspot.y.saturating_sub(delta.y);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClientCursor {
    pub(crate) surface: WlSurface,
    hotspot: Point<i32, Logical>,
}

fn surface_location(
    position: (i32, i32),
    hotspot: Point<i32, Logical>,
    scale: Scale<f64>,
) -> Option<Point<i32, Physical>> {
    // Client-supplied hotspots are signed. Do the subtraction before
    // narrowing and leave room for the element's right/bottom coordinates.
    let axis = |position: i32, hotspot: i32, scale: f64| {
        let v = f64::from(position) - (f64::from(hotspot) * scale).round();
        (v.abs() <= f64::from(i32::MAX / 2)).then_some(v as i32)
    };
    Some(
        (
            axis(position.0, hotspot.x, scale.x)?,
            axis(position.1, hotspot.y, scale.y)?,
        )
            .into(),
    )
}

impl ClientCursor {
    pub(crate) fn location(
        &self,
        position: (i32, i32),
        scale: Scale<f64>,
    ) -> Option<Point<i32, Physical>> {
        surface_location(position, self.hotspot, scale)
    }

    /// Keep frame callbacks flowing for animated surface cursors, including
    /// when their pixels were staged into the scene-linear compositor.
    #[allow(
        clippy::mutable_key_type,
        reason = "Weak hashes the protocol object id"
    )]
    pub(crate) fn enter(
        &self,
        output: &Output,
        frame_roots: &mut Vec<WlSurface>,
        visible: &mut HashSet<Weak<WlSurface>>,
    ) {
        frame_roots.push(self.surface.clone());
        with_surface_tree_downward(
            &self.surface,
            (),
            |_, _, _| TraversalAction::DoChildren(()),
            |surface, states, _| {
                if states
                    .data_map
                    .get::<RendererSurfaceStateUserData>()
                    .is_some_and(|data| data.lock_safe().view().is_some())
                {
                    output.enter(surface);
                    visible.insert(surface.downgrade());
                }
            },
            |_, _, _| true,
        );
    }

    pub(crate) fn elements(
        &self,
        renderer: &mut GlesRenderer,
        position: (i32, i32),
        scale: Scale<f64>,
    ) -> Vec<WaylandSurfaceRenderElement<GlesRenderer>> {
        let Some(location) = self.location(position, scale) else {
            return Vec::new();
        };
        render_elements_from_surface_tree(
            renderer,
            &self.surface,
            location,
            scale,
            1.0,
            Kind::Cursor,
        )
    }
}

#[derive(Clone)]
pub(crate) struct CursorBitmap {
    pub(crate) buffer: MemoryRenderBuffer,
    pub(crate) width: i32,
    pub(crate) height: i32,
    pub(crate) xhot: i32,
    pub(crate) yhot: i32,
}

/// Cache renderer buffers as well as decoded images. Stable IDs allow a
/// stationary cursor to stay out of the damage set.
pub(crate) struct CursorBitmaps {
    images: XcursorImages,
    buffers: HashMap<(StdCursorKind, u32), Option<CursorBitmap>>,
    pub(crate) generation: u64,
}

impl CursorBitmaps {
    pub(crate) fn new() -> Self {
        Self {
            images: XcursorImages::from_config(),
            buffers: HashMap::new(),
            generation: 0,
        }
    }

    pub(crate) fn reload(&mut self) -> bool {
        if !self.images.reload_from_config() {
            return false;
        }
        self.buffers.clear();
        self.generation = self.generation.wrapping_add(1);
        true
    }

    pub(crate) fn bitmap(&mut self, kind: StdCursorKind, scale: u32) -> Option<CursorBitmap> {
        self.buffers
            .entry((kind, scale))
            .or_insert_with(|| {
                let image = self.images.resolve(kind, scale)?;
                let width = i32::try_from(image.width).ok()?;
                let height = i32::try_from(image.height).ok()?;
                let buffer = MemoryRenderBuffer::from_slice(
                    &image.pixels_argb_le,
                    Fourcc::Argb8888,
                    (width, height),
                    1,
                    Transform::Normal,
                    None,
                );
                Some(CursorBitmap {
                    buffer,
                    width,
                    height,
                    xhot: i32::try_from(image.xhot).ok()?,
                    yhot: i32::try_from(image.yhot).ok()?,
                })
            })
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::input::pointer::CursorImageAttributes;

    #[test]
    fn cursor_hotspot_tracks_committed_offsets_and_fractional_scale() {
        let data = std::sync::Mutex::new(CursorImageAttributes {
            hotspot: (12, 4).into(),
        });
        offset_hotspot(&data, (2, -3).into());
        let hotspot = data.lock_safe().hotspot;
        assert_eq!(hotspot, (10, 7).into());
        assert_eq!(
            surface_location((100, 10), hotspot, 1.5.into()),
            Some((85, -1).into())
        );
        offset_hotspot(&data, (i32::MIN, i32::MAX).into());
        assert_eq!(
            surface_location((0, 0), data.lock_safe().hotspot, 2.0.into()),
            None
        );
    }

    #[test]
    fn common_pointer_shapes_share_the_xcursor_theme() {
        use CursorIcon::*;
        assert_eq!(named_kind(Pointer), StdCursorKind::Hand);
        assert_eq!(named_kind(Text), StdCursorKind::XTerm);
        assert_eq!(named_kind(NsResize), StdCursorKind::VDoubleArrow);
        assert_eq!(named_kind(EwResize), StdCursorKind::HDoubleArrow);
        assert_eq!(named_kind(SeResize), StdCursorKind::BottomRightCorner);
        assert_eq!(named_kind(Wait), StdCursorKind::Watch);
    }
}
