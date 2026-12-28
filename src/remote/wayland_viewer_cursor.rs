//! Independent cursor for a presented desktop. This is an input-transparent,
//! non-grabbing overlay, never a pointer warp or a commit to the video role.
//! Keep at most one reposition in flight. The newest sample replaces older
//! motion while the compositor is configuring it or holding both SHM buffers.
use super::{RemoteResult, State, WaylandViewer, pointer::Mapping};
use crate::remote::{
    cursor::{CursorPosition, CursorShape, Letterbox, XFIXED_ONE, cursor_placement},
    wayland_canvas::CanvasBuffers,
};
use std::sync::Arc;
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    protocol::{wl_buffer::WlBuffer, wl_shm, wl_surface::WlSurface},
};
use wayland_protocols::xdg::shell::client::{
    xdg_popup::{self, XdgPopup},
    xdg_positioner::{Anchor, Gravity, XdgPositioner},
    xdg_surface::{self, XdgSurface},
    xdg_wm_base::XdgWmBase,
};

// Scaling a tiny video to a desktop must not turn a 256px cursor into
// another full-screen allocation. Two slots use at most 8 MiB in total.
const MAX_SIDE: u16 = 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Rect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl Rect {
    // The menu is anchored at y=0. Both rectangles are logical, including
    // the outward rounding of a fractional cursor edge at high DPI.
    fn overlaps_menu(self, (left, width, height): (i32, i32, i32)) -> bool {
        self.x < left + width && self.x + self.width > left && self.y < height
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Pixels {
    // The outer rectangle is aligned to logical pixels. Any partial
    // physical pixels at an image edge stay transparent.
    size: (u16, u16),
    scale: u16,
    offset: (u16, u16),
    clip: (u16, u16),
    start: (i64, i64),
    step: (i64, i64),
}

impl Pixels {
    fn layout(
        map: Mapping,
        shape: &CursorShape,
        position: &CursorPosition,
    ) -> Option<(Rect, Self)> {
        let layout = map.layout()?;
        let placement = cursor_placement(
            position,
            shape,
            map.geometry_epoch,
            map.source,
            Letterbox {
                x: layout.offset.0,
                y: layout.offset.1,
                width: layout.content.0,
                height: layout.content.1,
            },
        )?;
        let rect = placement.clip;
        let scale = map.buffer_scale;
        let offset = (rect.x % scale, rect.y % scale);
        let align =
            |extra: u16, value: u16| extra.checked_add(value)?.div_ceil(scale).checked_mul(scale);
        let size = (align(offset.0, rect.width)?, align(offset.1, rect.height)?);
        if size.0 > MAX_SIDE || size.1 > MAX_SIDE {
            return None;
        }
        let bounds = Rect {
            x: i32::from(rect.x / scale),
            y: i32::from(rect.y / scale),
            width: i32::from(size.0 / scale),
            height: i32::from(size.1 / scale),
        };
        Some((
            bounds,
            Self {
                size,
                scale,
                offset,
                clip: (rect.width, rect.height),
                start: (placement.offset_x, placement.offset_y),
                step: (placement.scale_x, placement.scale_y),
            },
        ))
    }

    // Match the XRender inverse transform at destination pixel centers.
    // Wire RGBA is already premultiplied. wl_shm takes native-endian ARGB.
    fn raster(self, shape: &CursorShape) -> Vec<u8> {
        let width = usize::from(self.size.0);
        let mut out = vec![0; width * usize::from(self.size.1) * 4];
        let sample = |start: i64, step: i64, index: u16, limit: u16| {
            let i = (start + i64::from(index) * step + step / 2).div_euclid(i64::from(XFIXED_ONE));
            (0..i64::from(limit)).contains(&i).then_some(i as usize)
        };
        for y in 0..self.clip.1 {
            let Some(sy) = sample(self.start.1, self.step.1, y, shape.height) else {
                continue;
            };
            let row = usize::from(self.offset.1 + y) * width + usize::from(self.offset.0);
            for x in 0..self.clip.0 {
                let Some(sx) = sample(self.start.0, self.step.0, x, shape.width) else {
                    continue;
                };
                let from = (sy * usize::from(shape.width) + sx) * 4;
                let to = (row + usize::from(x)) * 4;
                let [r, g, b, a] = shape.rgba[from..from + 4].try_into().unwrap();
                out[to..to + 4].copy_from_slice(&u32::from_be_bytes([a, r, g, b]).to_ne_bytes());
            }
        }
        out
    }
}

#[derive(Clone)]
struct Picture {
    rect: Rect,
    pixels: Pixels,
    shape: Arc<CursorShape>,
}

impl Picture {
    fn same_pixels(&self, other: &Self) -> bool {
        self.pixels == other.pixels && Arc::ptr_eq(&self.shape, &other.shape)
    }
}

struct CursorRole;

struct Layer {
    surface: WlSurface,
    xdg: XdgSurface,
    popup: XdgPopup,
    target: Picture,
    configured: bool,
    drawn: Option<Picture>,
}

impl Layer {
    fn positioner(wm: &XdgWmBase, qh: &QueueHandle<State>, rect: Rect) -> XdgPositioner {
        let pos = wm.create_positioner(qh, ());
        pos.set_anchor_rect(rect.x, rect.y, rect.width, rect.height);
        pos.set_anchor(Anchor::TopLeft);
        pos.set_gravity(Gravity::BottomRight);
        pos.set_size(rect.width, rect.height);
        pos
    }

    fn new(
        compositor: &wayland_client::protocol::wl_compositor::WlCompositor,
        wm: &XdgWmBase,
        parent: &XdgSurface,
        qh: &QueueHandle<State>,
        target: Picture,
    ) -> Self {
        let surface = compositor.create_surface(qh, ());
        let empty = compositor.create_region(qh, ());
        surface.set_input_region(Some(&empty));
        empty.destroy();
        let xdg = wm.get_xdg_surface(&surface, qh, CursorRole);
        let pos = Self::positioner(wm, qh, target.rect);
        let popup = xdg.get_popup(Some(parent), &pos, qh, CursorRole);
        pos.destroy();
        surface.commit();
        Self {
            surface,
            xdg,
            popup,
            target,
            configured: false,
            drawn: None,
        }
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        self.popup.destroy();
        self.xdg.destroy();
        self.surface.destroy();
    }
}

#[derive(Default)]
pub(super) struct Plane {
    latest: Option<(Arc<CursorShape>, CursorPosition)>,
    layer: Option<Layer>,
    buffers: CanvasBuffers,
    token: u32,
    dismissed: bool,
}

impl Plane {
    pub(super) fn hide(&mut self) {
        self.layer = None;
    }

    pub(super) fn clear_source(&mut self) {
        self.hide();
        self.latest = None;
        self.dismissed = false;
    }

    pub(super) fn release(&mut self, buffer: &WlBuffer) {
        self.buffers.release(buffer);
    }

    pub(super) fn ready(&self) -> bool {
        self.layer.as_ref().is_some_and(|p| p.drawn.is_some())
            || self.latest.as_ref().is_some_and(|(_, p)| !p.visible)
    }

    fn picture(&self, map: Mapping) -> Option<Picture> {
        let (shape, pos) = self.latest.as_ref()?;
        let (rect, pixels) = Pixels::layout(map, shape, pos)?;
        Some(Picture {
            shape: shape.clone(),
            rect,
            pixels,
        })
    }
}

impl WaylandViewer {
    pub(in crate::remote) fn supports_desktop_cursor(&self) -> bool {
        self.state.desktop.is_some()
            && self.state.argb
            && self.state.wm.as_ref().is_some_and(|wm| wm.version() >= 3)
    }

    pub(in crate::remote) fn enable_cursor_plane(&mut self) -> RemoteResult<()> {
        if !self.supports_desktop_cursor() {
            return Err(
                "independent cursors require an ARGB Wayland desktop viewer with xdg-shell v3"
                    .into(),
            );
        }
        self.state.desktop.as_mut().unwrap().remote_cursor = Some(Plane::default());
        Ok(())
    }

    pub(in crate::remote) fn set_cursor_update(
        &mut self,
        shape: Arc<CursorShape>,
        position: CursorPosition,
    ) -> RemoteResult<()> {
        let plane = self
            .state
            .desktop
            .as_mut()
            .and_then(|d| d.remote_cursor.as_mut())
            .ok_or("Wayland cursor was not negotiated")?;
        if plane
            .latest
            .as_ref()
            .is_some_and(|(_, p)| p.sequence >= position.sequence)
        {
            return Ok(());
        }
        plane.latest = Some((shape, position));
        self.paint_cursor_plane()
    }

    pub(super) fn paint_cursor_plane(&mut self) -> RemoteResult<()> {
        let Some(d) = self.state.desktop.as_mut() else {
            return Ok(());
        };
        let Some(plane) = d.remote_cursor.as_mut() else {
            return Ok(());
        };
        if self.state.closed || plane.dismissed {
            plane.hide();
            return Ok(());
        }
        let Some(next) = d.presented.and_then(|map| plane.picture(map)) else {
            plane.hide();
            return Ok(());
        };
        // Map sibling popups in order. Never let even a corner of a remote
        // sprite cover local controls. Non-overlapping motion remains live.
        if d.overlay
            .as_ref()
            .is_some_and(|menu| !menu.mapped || next.rect.overlaps_menu(menu.rect))
        {
            plane.hide();
            return Ok(());
        }
        let qh = self.queue.handle();
        let wm = self.state.wm.as_ref().unwrap();
        let Some(layer) = &mut plane.layer else {
            plane.layer = Some(Layer::new(
                self.state.compositor.as_ref().unwrap(),
                wm,
                &self.role.xdg_surface,
                &qh,
                next,
            ));
            return Ok(());
        };
        if !layer.configured {
            return Ok(());
        }
        if layer.target.rect == next.rect {
            layer.target = next.clone();
        }
        // Commit the configured geometry before issuing another reposition.
        // A fast stream of motion must not starve visible cursor updates.
        let upload = layer
            .drawn
            .as_ref()
            .is_none_or(|p| !p.same_pixels(&layer.target));
        if upload {
            if !plane.buffers.available() {
                return Ok(());
            }
            let pixels = layer.target.pixels;
            layer.surface.set_buffer_scale(i32::from(pixels.scale));
            plane.buffers.present_pixels(
                pixels.size,
                wl_shm::Format::Argb8888,
                &pixels.raster(&layer.target.shape),
                &layer.surface,
                self.state.shm.as_ref().unwrap(),
                &qh,
            )?;
        } else if layer
            .drawn
            .as_ref()
            .is_some_and(|p| p.rect != layer.target.rect)
        {
            // A geometry-only commit can leave the old position on screen
            // until unrelated damage. Invalidate just the moved sprite,
            // reusing its pixels without committing to the video surface.
            let (width, height) = layer.target.pixels.size;
            layer
                .surface
                .damage_buffer(0, 0, width.into(), height.into());
            layer.surface.commit();
        }
        layer.drawn = Some(layer.target.clone());
        if next.rect != layer.target.rect {
            plane.token = plane.token.wrapping_add(1);
            let pos = Layer::positioner(wm, &qh, next.rect);
            layer.popup.reposition(&pos, plane.token);
            pos.destroy();
            layer.target = next;
            layer.configured = false;
        }
        Ok(())
    }
}

impl Dispatch<XdgSurface, CursorRole> for State {
    fn event(
        s: &mut Self,
        xdg: &XdgSurface,
        event: xdg_surface::Event,
        _: &CursorRole,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event
            && let Some(plane) = s.desktop.as_mut().and_then(|d| d.remote_cursor.as_mut())
            && let Some(layer) = plane.layer.as_mut().filter(|l| l.xdg == *xdg)
        {
            xdg.ack_configure(serial);
            layer.configured = true;
        }
    }
}

impl Dispatch<XdgPopup, CursorRole> for State {
    fn event(
        s: &mut Self,
        popup: &XdgPopup,
        event: xdg_popup::Event,
        _: &CursorRole,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(plane) = s.desktop.as_mut().and_then(|d| d.remote_cursor.as_mut()) else {
            return;
        };
        let Some(layer) = plane.layer.as_ref().filter(|l| l.popup == *popup) else {
            return;
        };
        let dismiss = match event {
            xdg_popup::Event::PopupDone => true,
            xdg_popup::Event::Configure {
                x,
                y,
                width,
                height,
            } => {
                layer.target.rect
                    != Rect {
                        x,
                        y,
                        width,
                        height,
                    }
            }
            _ => false,
        };
        // Never paint a peer-provided image at a constrained location
        // outside the approved picture. Do not repeatedly reopen a popup
        // the compositor has dismissed.
        if dismiss {
            plane.hide();
            plane.dismissed = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_chooser_only_occludes_overlapping_logical_cursor_rectangles() {
        let sprite = Rect {
            x: 308,
            y: 85,
            width: 24,
            height: 18,
        };
        let open = (332, 360, 186);
        assert!(!sprite.overlaps_menu(open));
        assert!(Rect { x: 309, ..sprite }.overlaps_menu(open));
        assert!(!Rect { x: 692, ..sprite }.overlaps_menu(open));
        let corner = Rect {
            x: 691,
            y: 185,
            ..sprite
        };
        assert!(corner.overlaps_menu(open));
        assert!(!corner.overlaps_menu((332, 360, 38)));
        assert!(!Rect { y: 186, ..corner }.overlaps_menu(open));
    }

    fn mapping() -> Mapping {
        Mapping {
            sequence: 5,
            source_epoch: 1,
            geometry_epoch: 7,
            generation: 2,
            viewport: (200, 120),
            buffer_scale: 1,
            encoded: (100, 100),
            source: (100, 100),
        }
    }
    fn sample() -> (Arc<CursorShape>, CursorPosition) {
        (
            Arc::new(CursorShape {
                id: 2,
                width: 3,
                height: 3,
                hotspot_x: 1,
                hotspot_y: 1,
                rgba: [90, 55, 20, 120].repeat(9),
            }),
            CursorPosition {
                sequence: 10,
                geometry_epoch: 7,
                shape_id: 2,
                source_width: 100,
                source_height: 100,
                x: 0,
                y: 0,
                visible: true,
            },
        )
    }

    #[test]
    fn letterbox_clip_excludes_black_bars_and_keeps_premultiplied_argb() {
        let (shape, mut pos) = sample();
        let (rect, pixels) = Pixels::layout(mapping(), &shape, &pos).unwrap();
        assert_eq!((rect.x, rect.y), (40, 0));
        assert_eq!((rect.width, rect.height), (3, 3));
        let bytes = pixels.raster(&shape);
        assert_eq!(
            &bytes[..4],
            &u32::from_be_bytes([120, 90, 55, 20]).to_ne_bytes()
        );
        pos.x = 99;
        pos.y = 99;
        let (r, _) = Pixels::layout(mapping(), &shape, &pos).unwrap();
        assert_eq!((r.x + r.width, r.y + r.height), (160, 120));
    }

    #[test]
    fn hidpi_aligns_the_overlay_to_logical_pixels_without_moving_the_hotspot() {
        let (shape, mut pos) = sample();
        pos.x = 2;
        pos.y = 2;
        let map = Mapping {
            buffer_scale: 2,
            viewport: (50, 50),
            ..mapping()
        };
        let (rect, pixels) = Pixels::layout(map, &shape, &pos).unwrap();
        assert_eq!(
            rect,
            Rect {
                x: 0,
                y: 0,
                width: 2,
                height: 2
            }
        );
        assert_eq!(pixels.size, (4, 4));
        assert_eq!(pixels.offset, (1, 1));
        let data = pixels.raster(&shape);
        assert_eq!(&data[..20], &[0; 20]);
        assert_eq!(
            &data[20..24],
            &u32::from_be_bytes([120, 90, 55, 20]).to_ne_bytes()
        );
    }

    #[test]
    fn stale_hidden_and_oversized_cursor_updates_never_cover_new_content() {
        let mut plane = Plane::default();
        let (shape, pos) = sample();
        for bad in [
            CursorPosition {
                visible: false,
                ..pos
            },
            CursorPosition { shape_id: 3, ..pos },
            CursorPosition {
                geometry_epoch: 8,
                ..pos
            },
            CursorPosition {
                source_width: 99,
                ..pos
            },
        ] {
            plane.latest = Some((shape.clone(), bad));
            assert!(plane.picture(mapping()).is_none());
        }
        plane.latest = Some((shape.clone(), pos));
        assert!(plane.picture(mapping()).is_some());
        plane.clear_source();
        assert!(plane.picture(mapping()).is_none());
        let enlarged = Mapping {
            viewport: (2048, 2048),
            source: (1, 1),
            encoded: (1, 1),
            ..mapping()
        };
        assert!(
            Pixels::layout(
                enlarged,
                &shape,
                &CursorPosition {
                    source_width: 1,
                    source_height: 1,
                    ..pos
                }
            )
            .is_none()
        );
    }

    #[test]
    fn integer_motion_reuses_an_unclipped_shape() {
        let shape_map = Mapping {
            viewport: (100, 100),
            ..mapping()
        };
        let (shape, pos) = sample();
        let mut plane = Plane::default();
        plane.latest = Some((shape.clone(), CursorPosition { x: 4, y: 5, ..pos }));
        let before = plane.picture(shape_map).unwrap();
        plane.latest = Some((
            shape,
            CursorPosition {
                x: 61,
                y: 82,
                ..pos
            },
        ));
        let after = plane.picture(shape_map).unwrap();
        assert_ne!(before.rect, after.rect);
        assert!(before.same_pixels(&after));
    }
}
