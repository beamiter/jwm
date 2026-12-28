//! Let the desktop compositor enlarge the encoded image. Keep SHM damage
//! in buffer pixels and pointer/cursor coordinates in the presented layout.
use super::{RemoteResult, State, ViewerSurface, damage::Layout};
use wayland_client::QueueHandle;
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};

wayland_client::delegate_noop!(State: ignore wp_viewporter::WpViewporter);
wayland_client::delegate_noop!(State: ignore wp_viewport::WpViewport);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Upload {
    pub(super) size: (u16, u16),
    // Source rectangle in Wayland fixed-point units, at buffer scale 1.
    crop: Option<[u32; 4]>,
}

impl Upload {
    pub(super) fn direct(size: (u16, u16)) -> Self {
        Self { size, crop: None }
    }

    fn upscaled(encoded: (u16, u16), physical: (u16, u16), scale: u16) -> Option<Self> {
        let layout = Layout::new(encoded, physical)?;
        // A compositor can first composite a viewport in logical pixels.
        // Leave full-resolution HiDPI images on the direct path.
        if layout.content.0 / scale < encoded.0 || layout.content.1 / scale < encoded.1 {
            return None;
        }
        let (width, x, w) = axis(encoded.0, physical.0, layout.content.0)?;
        let (height, y, h) = axis(encoded.1, physical.1, layout.content.1)?;
        if width > physical.0 || height > physical.1 || (width, height) == physical {
            return None;
        }
        Some(Self {
            size: (width, height),
            crop: Some([x, y, w, h]),
        })
    }

    pub(super) fn upscaled_by_compositor(self) -> bool {
        self.crop.is_some()
    }

    pub(super) fn damage(self, rect: (u16, u16, u16, u16)) -> (u16, u16, u16, u16) {
        let (x, y, w, h) = rect;
        if self.crop.is_none() {
            return rect;
        }
        // A bilinear sampler can use the changed texel one pixel either side.
        // This enlarges the redraw only. Repack just the changed SHM bytes.
        let left = x.saturating_sub(1);
        let top = y.saturating_sub(1);
        (
            left,
            top,
            (x + w + 1).min(self.size.0) - left,
            (y + h + 1).min(self.size.1) - top,
        )
    }
}

// Layout centers an unscaled image in whole pixels. Pad equally on both
// sides, then crop fractional pixels so odd black bars have the same edges
// as the original physical layout. A very large zoom can make 24.8 rounding
// visible. Fall back before either edge can move by half a displayed pixel.
fn axis(encoded: u16, physical: u16, content: u16) -> Option<(u16, u32, u32)> {
    let pixels = u64::from(encoded) * 256;
    let fixed = |edge: u16| {
        let ideal = u64::from(edge) * pixels;
        let span = u64::from(content);
        let rounded = (ideal + span / 2) / span;
        ((rounded * span).abs_diff(ideal) * 4 <= pixels).then_some(rounded)
    };
    let bars = physical - content;
    let left = fixed(bars / 2)?;
    let right = fixed(bars - bars / 2)?;
    let pad = right.div_ceil(256);
    Some((
        u16::try_from(u64::from(encoded) + 2 * pad).ok()?,
        u32::try_from(pad * 256 - left).ok()?,
        u32::try_from(pixels + left + right).ok()?,
    ))
}

impl State {
    fn viewporter(&self) -> Option<&wp_viewporter::WpViewporter> {
        self.desktop.as_ref()?.viewporter.as_ref()
    }

    pub(super) fn upload_plan(&self, encoded: (u16, u16)) -> Upload {
        let full = self.buffer_size();
        self.viewporter()
            .and_then(|_| Upload::upscaled(encoded, full, self.buffer_scale()))
            .unwrap_or_else(|| Upload::direct(full))
    }
}

impl ViewerSurface {
    pub(super) fn apply_upload(
        &mut self,
        state: &State,
        qh: &QueueHandle<State>,
        upload: Upload,
    ) -> RemoteResult<()> {
        if let Some(crop) = upload.crop {
            let manager = state
                .viewporter()
                .ok_or("missing Wayland desktop viewporter")?;
            let viewport = self
                .viewport
                .get_or_insert_with(|| manager.get_viewport(&self.surface, qh, ()));
            let [x, y, w, h] = crop.map(|v| f64::from(v) / 256.0);
            viewport.set_source(x, y, w, h);
            viewport.set_destination(i32::from(state.width), i32::from(state.height));
            self.surface.set_buffer_scale(1);
        } else {
            // Destruction clears both rectangles on the very same commit,
            // including SHM -> DMA-BUF and global withdrawal transitions.
            if let Some(viewport) = self.viewport.take() {
                viewport.destroy();
            }
            self.surface
                .set_buffer_scale(i32::from(state.buffer_scale()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_upscale_bounded_storage_without_losing_hidpi_detail() {
        for (encoded, physical, scale) in [
            ((800, 600), (800, 600), 1),
            ((1080, 720), (800, 600), 1),
            ((1200, 900), (1600, 1200), 2),
            ((0, 600), (800, 600), 1),
            ((640, 480), (0, 600), 1),
            // One pixel of margin disappears in 24.8 at this zoom.
            ((1, 1), (2001, 2000), 1),
        ] {
            assert_eq!(Upload::upscaled(encoded, physical, scale), None);
        }
        let scaled = Upload::upscaled((640, 480), (1600, 1200), 2).unwrap();
        assert_eq!(scaled.size, (640, 480));
        assert_eq!(scaled.crop, Some([0, 0, 640 * 256, 480 * 256]));
        assert_eq!(scaled.damage((0, 0, 1, 1)), (0, 0, 2, 2));
        assert_eq!(scaled.damage((639, 479, 1, 1)), (638, 478, 2, 2));
        assert_eq!(scaled.damage((4, 5, 7, 9)), (3, 4, 9, 11));
        assert_eq!(
            Upload::direct((800, 600)).damage((4, 5, 7, 9)),
            (4, 5, 7, 9)
        );
    }

    #[test]
    fn padded_upload_keeps_the_physical_input_and_cursor_edges() {
        for width in 1..=29 {
            for height in 1..=23 {
                for physical in [
                    (41, 33),
                    (100, 79),
                    (1080, 1920),
                    (4095, 2160),
                    (16384, 1024),
                ] {
                    let encoded = (width, height);
                    let Some(upload) = Upload::upscaled(encoded, physical, 1) else {
                        continue;
                    };
                    let storage = Layout::new(encoded, upload.size).unwrap();
                    assert_eq!(storage.content, encoded);
                    let layout = Layout::new(encoded, physical).unwrap();
                    let [x, y, w, h] = upload.crop.unwrap();
                    let check = |offset: u16,
                                 n: u16,
                                 pixels: u16,
                                 span: u16,
                                 start: u32,
                                 extent: u32,
                                 wanted: u16,
                                 length: u16| {
                        assert!(start + extent <= u32::from(pixels) * 256);
                        let point = |edge: u16| {
                            f64::from(u32::from(edge) * 256 - start) * f64::from(span)
                                / f64::from(extent)
                        };
                        assert!((point(offset) - f64::from(wanted)).abs() < 0.5);
                        assert!((point(offset + n) - f64::from(wanted + length)).abs() < 0.5);
                    };
                    check(
                        storage.offset.0,
                        width,
                        upload.size.0,
                        physical.0,
                        x,
                        w,
                        layout.offset.0,
                        layout.content.0,
                    );
                    check(
                        storage.offset.1,
                        height,
                        upload.size.1,
                        physical.1,
                        y,
                        h,
                        layout.offset.1,
                        layout.content.1,
                    );
                }
            }
        }
    }
}
