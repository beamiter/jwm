//! Report the actual landing slots after a successful keyboard reorder.
use super::Jwm;
use crate::backend::api::{Backend, CompositorRect, LayoutPreview, LayoutPreviewKind};
use crate::core::{models::ClientKey, types::Rect};

pub(super) fn outer_rect(r: Rect) -> CompositorRect {
    CompositorRect::new(r.x as f32, r.y as f32, r.w as f32, r.h as f32)
}

impl Jwm {
    pub(super) fn show_layout_exchange(
        &self,
        backend: &mut dyn Backend,
        selected: ClientKey,
        peer: ClientKey,
        kind: LayoutPreviewKind,
    ) {
        let config = crate::config::CONFIG.load();
        if !backend.has_compositor()
            || !config.motion_enabled()
            || !config.behavior().snap_preview
            || self.drag_ctl.is_some()
            || self.features.system_ui.is_active()
            || self.features.screenshot.active
            || self.features.expose_active
            || self.features.overview.active
        {
            return;
        }
        let slot = |key: ClientKey| {
            let client = self.state.clients.get(key)?;
            let monitor = client.mon?;
            if !self.state.monitors.get(monitor)?.lt.is_tile()
                || Some(monitor) != self.state.sel_mon
                || self.monitor_key_is_locked(monitor)
                || !self.is_tiled_and_visible(key)
                || client.state.is_fullscreen
                || client.state.is_hidden
            {
                return None;
            }
            let g = &client.geometry;
            outer_rect(Rect::new(g.x, g.y, g.w, g.h)).normalized()
        };
        if let (Some(target), Some(other)) = (slot(selected), slot(peer))
            && target != other
        {
            backend.compositor_set_layout_preview(LayoutPreview {
                target,
                peers: vec![other],
                kind,
            });
        }
    }
}
