//! A bounded transparent texture for independently positioned labels.
use super::{Bitmap, font};

pub(super) struct Surface<'a> {
    pub(super) image: Bitmap,
    pub(super) scale: f32,
    pub(super) font: &'a str,
}

impl<'a> Surface<'a> {
    pub(super) fn new(w: f32, h: f32, font: &'a str, scale: f32) -> Option<Self> {
        let [width, height] = [w, h].map(|v| (v * scale).ceil() as u32);
        let len = font::rgba_texture_len(width, height)?;
        Some(Self {
            image: (vec![0; len], width, height),
            scale,
            font,
        })
    }

    pub(super) fn put(&mut self, (pixels, w, h): Bitmap, x: f32, center: f32) {
        let (out, width, height) = &mut self.image;
        let x = (x * self.scale).round() as u32;
        let y = (center * self.scale - h as f32 * 0.5).round() as u32;
        if w == 0 || h == 0 || x + w > *width || y + h > *height {
            return;
        }
        let bytes = (4 * w) as usize;
        for (i, line) in pixels.chunks_exact(bytes).enumerate() {
            let start = ((y as usize + i) * *width as usize + x as usize) * 4;
            out[start..start + bytes].copy_from_slice(line);
        }
    }

    pub(super) fn label(&self, text: &str, px: f32, width: f32, ink: [u8; 4]) -> Bitmap {
        let fitted = font::fit_ui_text(text, self.font, px, (width - 1.).max(0.) as u32);
        font::render_ui_rows(&fitted, self.font, px, self.scale, ink, 0.)
    }

    pub(super) fn centered(&mut self, image: Bitmap, x: f32, y: f32) {
        let left = x - image.1 as f32 / self.scale * 0.5;
        self.put(image, left, y);
    }
}
