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

    /// Source-over for a small straight-alpha glyph which shares pixels
    /// with a painted icon disc or action background.
    pub(super) fn over(&mut self, (pixels, w, h): Bitmap, left: f32, center: f32) {
        let (target, width, height) = &mut self.image;
        let x = (left * self.scale).round() as u32;
        let y = (center * self.scale - h as f32 * 0.5).round() as u32;
        if w == 0 || h == 0 || x.saturating_add(w) > *width || y.saturating_add(h) > *height {
            return;
        }
        let stride = 4 * w as usize;
        for (line, bytes) in pixels.chunks_exact(stride).enumerate() {
            let start = ((y as usize + line) * *width as usize + x as usize) * 4;
            for (src, dst) in bytes
                .chunks_exact(4)
                .zip(target[start..start + stride].chunks_exact_mut(4))
            {
                let a = u32::from(src[3]);
                if a == 0 {
                    continue;
                }
                let b = u32::from(dst[3]) * (255 - a);
                let opacity = a * 255 + b;
                for i in 0..3 {
                    dst[i] = ((u32::from(src[i]) * a * 255 + u32::from(dst[i]) * b + opacity / 2)
                        / opacity) as u8;
                }
                dst[3] = ((opacity + 127) / 255) as u8;
            }
        }
    }

    /// Antialias small circular markers (including subpixel radii) on
    /// unoccupied parts of the transparent label sheet.
    pub(super) fn dot(&mut self, center: [f32; 2], diameter: f32, ink: [u8; 4]) {
        let [cx, cy] = center.map(|c| c * self.scale);
        let r = diameter * self.scale * 0.5;
        let (pixels, width, height) = &mut self.image;
        for y in ((cy - r).floor() as u32)..((cy + r).ceil() as u32).min(*height) {
            for x in ((cx - r).floor() as u32)..((cx + r).ceil() as u32).min(*width) {
                let distance = (x as f32 + 0.5 - cx).hypot(y as f32 + 0.5 - cy);
                let coverage = (r + 0.5 - distance).clamp(0., 1.);
                let at = ((y * *width + x) * 4) as usize;
                pixels[at..at + 3].copy_from_slice(&ink[..3]);
                pixels[at + 3] = (ink[3] as f32 * coverage).round() as u8;
            }
        }
    }

    pub(super) fn rounded_label(
        &mut self,
        [x, y, w, h]: [f32; 4],
        radius: f32,
        ink: [u8; 4],
        [fill, stroke]: [u8; 2],
    ) {
        let scale = self.scale;
        for py in (y * scale).floor().max(0.) as u32..((y + h) * scale).ceil() as u32 {
            for px in (x * scale).floor().max(0.) as u32..((x + w) * scale).ceil() as u32 {
                if px >= self.image.1 || py >= self.image.2 {
                    continue;
                }
                let dx = ((px as f32 + 0.5) / scale - x - w * 0.5).abs() - (w * 0.5 - radius);
                let dy = ((py as f32 + 0.5) / scale - y - h * 0.5).abs() - (h * 0.5 - radius);
                let dist = dx.max(0.).hypot(dy.max(0.)) + dx.max(dy).min(0.) - radius;
                if dist > 0.5 {
                    continue;
                }
                let at = ((py * self.image.1 + px) * 4) as usize;
                self.image.0[at..at + 3].copy_from_slice(&ink[..3]);
                self.image.0[at + 3] = if dist > -1. { stroke } else { fill };
            }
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
