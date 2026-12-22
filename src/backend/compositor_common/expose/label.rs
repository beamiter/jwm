//! Title capsules remain readable over arbitrary client content.
use crate::backend::compositor_font;

use crate::backend::compositor_common::ui_theme::ink_luminance;

pub(crate) fn raster(
    text: &str,
    font: &str,
    size: f32,
    mut ink: [u8; 4],
    surface: [f32; 4],
    width: u32,
) -> (Vec<u8>, u32, u32) {
    const PAD_X: u32 = 9;
    const PAD_Y: u32 = 4;
    let width = width.min(2048);
    if width <= PAD_X * 2 + 4 || text.trim().is_empty() {
        return Default::default();
    }
    let size = if size.is_finite() {
        size.clamp(10., 48.)
    } else {
        18.
    };
    let text: String = text.chars().take(512).collect();
    let fitted = compositor_font::fit_ui_text(&text, font, size, width - PAD_X * 2);
    if fitted.is_empty() {
        return Default::default();
    }
    let bg: [u8; 3] = std::array::from_fn(|i| {
        let v = surface[i];
        (if v.is_finite() { v.clamp(0., 1.) } else { 0.1 } * 255.).round() as u8
    });
    let light = ink_luminance([bg[0], bg[1], bg[2], 255]);
    let fg = ink_luminance(ink);
    if (light.max(fg) + 0.05) / (light.min(fg) + 0.05) < 4.5 {
        ink[..3].fill(if light > 0.179 { 0 } else { 255 });
    }
    ink[3] = 255;
    let (glyphs, tw, th) = compositor_font::render_ui_text_to_rgba(&fitted, font, size, ink);
    if tw == 0 || th == 0 || tw > width - PAD_X * 2 {
        return Default::default();
    }
    let (w, h) = (tw + PAD_X * 2, th + PAD_Y * 2);
    let r = (h as f32 * 0.34).min(11.);
    let mut out = vec![0; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let dx = (r - (x.min(w - x - 1) as f32 + 0.5)).max(0.);
            let dy = (r - (y.min(h - y - 1) as f32 + 0.5)).max(0.);
            let edge = r - dx.hypot(dy);
            let coverage = (edge + 0.5).clamp(0., 1.);
            let rim = (1.5 - edge).clamp(0., 1.) * 0.18;
            let at = ((y * w + x) * 4) as usize;
            for c in 0..3 {
                out[at + c] =
                    (f32::from(bg[c]) * (1. - rim) + f32::from(ink[c]) * rim).round() as u8;
            }
            out[at + 3] = (coverage * 255.).round() as u8;
        }
    }
    for y in 0..th {
        for x in 0..tw {
            let src = ((y * tw + x) * 4) as usize;
            let dst = (((y + PAD_Y) * w + x + PAD_X) * 4) as usize;
            let alpha = f32::from(glyphs[src + 3]) / 255.;
            for c in 0..3 {
                out[dst + c] = (f32::from(glyphs[src + c]) * alpha
                    + f32::from(out[dst + c]) * (1. - alpha))
                    .round() as u8;
            }
        }
    }
    (out, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capsule_is_bounded_and_opaque_behind_text_in_both_themes() {
        for (surface, ink) in [
            ([0.96, 0.96, 0.96, 0.1], [25, 25, 25, 255]),
            ([0.06, 0.08, 0.13, 0.2], [240, 240, 240, 255]),
        ] {
            let (pixels, w, h) = raster(
                &"Very long window title 中文 ".repeat(100),
                "DejaVu Sans 11",
                18.,
                ink,
                surface,
                260,
            );
            assert!(w > 30 && w <= 260 && h > 20 && h < 80);
            assert_eq!(pixels.len(), (w * h * 4) as usize);
            assert_eq!(pixels[3], 0);
            for y in PAD_Y_TEST..h - PAD_Y_TEST {
                for x in 12..w - 12 {
                    assert_eq!(pixels[((y * w + x) * 4 + 3) as usize], 255);
                }
            }
        }
    }
    const PAD_Y_TEST: u32 = 6;
    #[test]
    fn tiny_or_empty_labels_do_not_allocate() {
        for width in [0, 8, 18, 22] {
            assert_eq!(
                raster("Hello", "Sans 11", 18., [255; 4], [0.; 4], width),
                Default::default()
            );
        }
        assert_eq!(
            raster("\n  ", "Sans 11", 18., [255; 4], [0.; 4], 300),
            Default::default()
        );
    }
}
