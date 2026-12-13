//! Both windowed hosts hide the outer pointer. Render the same theme and
//! Wayland cursor surfaces as the native session inside their single output.

use super::{HashSet, Output, Weak, WlSurface};
use crate::backend::common_define::StdCursorKind;
use crate::backend::wayland::cursor::{CursorBitmaps, FrameCursor};
use crate::backend::wayland::state::JwmWaylandState;
use crate::config::{CONFIG, Config};
use smithay::backend::renderer::Color32F;
use smithay::backend::renderer::element::memory::MemoryRenderBufferRenderElement;
use smithay::backend::renderer::element::solid::SolidColorRenderElement;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::{Id, Kind};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::utils::{Physical, Point, Rectangle, Scale};
use std::sync::Arc;

pub(crate) struct NestedCursor {
    fallback_id: Id,
    bitmaps: CursorBitmaps,
    config: Arc<Config>,
}

impl NestedCursor {
    pub(crate) fn new() -> Self {
        Self {
            fallback_id: Id::new(),
            bitmaps: CursorBitmaps::new(),
            config: CONFIG.load_full(),
        }
    }

    #[allow(
        clippy::too_many_arguments,
        clippy::mutable_key_type,
        reason = "The host owns the frame and Weak hashes the protocol object id"
    )]
    pub(crate) fn append<E>(
        &mut self,
        renderer: &mut GlesRenderer,
        state: &JwmWaylandState,
        wm_grab: bool,
        output: &Output,
        frame_roots: &mut Vec<WlSurface>,
        visible: &mut HashSet<Weak<WlSurface>>,
        elements: &mut Vec<E>,
    ) where
        E: From<WaylandSurfaceRenderElement<GlesRenderer>>
            + From<MemoryRenderBufferRenderElement<GlesRenderer>>
            + From<SolidColorRenderElement>,
    {
        let scale = Scale::from(output.current_scale().fractional_scale());
        let pos = state
            .pointer_location
            .to_physical(scale)
            .to_i32_round::<i32>();
        let kind = match state.frame_cursor(wm_grab.then_some(StdCursorKind::LeftPtr)) {
            FrameCursor::Hidden => return,
            FrameCursor::Named(kind) => kind,
            FrameCursor::Surface(client) => {
                client.enter(output, frame_roots, visible);
                elements.extend(
                    client
                        .elements(renderer, (pos.x, pos.y), scale)
                        .into_iter()
                        .map(E::from),
                );
                return;
            }
        };
        let config = CONFIG.load();
        if !Arc::ptr_eq(&self.config, &config) {
            self.bitmaps.reload();
            self.config = Arc::clone(&config);
        }
        let density = scale.x.max(1.0).ceil() as u32;
        if let Some(bitmap) = self.bitmaps.bitmap(kind, density) {
            let at = Point::<f64, Physical>::from((
                f64::from(pos.x) - f64::from(bitmap.xhot),
                f64::from(pos.y) - f64::from(bitmap.yhot),
            ));
            let size = (
                (f64::from(bitmap.width) / scale.x).round().max(1.0) as i32,
                (f64::from(bitmap.height) / scale.y).round().max(1.0) as i32,
            );
            if let Ok(cursor) = MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                at,
                &bitmap.buffer,
                None,
                None,
                Some(size.into()),
                Kind::Cursor,
            ) {
                elements.push(cursor.into());
                return;
            }
        }
        // Missing theme or failed import: keep the original visible fallback.
        let size = self.config.resolved_cursor().1 as i32;
        elements.push(
            SolidColorRenderElement::new(
                self.fallback_id.clone(),
                Rectangle::new(pos, (size, size).into()),
                0usize,
                Color32F::new(0.95, 0.95, 0.95, 1.0),
                Kind::Cursor,
            )
            .into(),
        );
    }
}
