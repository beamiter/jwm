//! Font-independent search and lock icons beside tail-fitted single-line input.
use super::{Bitmap, font};

const MAX_WIDTH: u32 = 4096;

/// The workspace grid already reserves one title band. Keep the count
/// pinned to its far side while the query scrolls to its newest character.
pub(super) fn workspace_header(
    query: &str,
    count: &str,
    description: &str,
    size: f32,
    scale: f32,
    width: u32,
) -> Option<Bitmap> {
    let ui = super::ui_theme::palette();
    let size = size.min(22.);
    let right_size = (size * 0.82).max(12.);
    let width = width.min(MAX_WIDTH);
    let count = if font::measure_ui_text_width(count, description, right_size) > width / 2 {
        count.split_whitespace().next().unwrap_or_default()
    } else {
        count
    };
    let badge = font::render_ui_rows(count, description, right_size, scale, ui.hint_ink, 0.);
    let free = width.saturating_sub((badge.1 as f32 / scale).ceil() as u32);
    let text = if query.is_empty() {
        "Find a window or application".into()
    } else {
        format!("{query}│")
    };
    let field = raster(
        &text,
        description,
        size,
        scale,
        free.saturating_sub(12),
        ui.panel_title_ink,
    );
    let height = field.2.max(badge.2) as f32 / scale;
    let mut surface = super::surface::Surface::new(width as f32, height, description, scale)?;
    surface.put(field, 0., height * 0.5);
    surface.put(badge, free as f32, height * 0.5);
    Some(surface.image)
}

fn pixel_size(size: f32) -> f32 {
    if size.is_finite() {
        size.clamp(1.0, 128.0)
    } else {
        16.0
    }
}

/// Logical advance including the clear gap after the magnifying glass.
pub(super) fn icon_slot(size: f32, max_width: u32) -> u32 {
    ((pixel_size(size) * 1.25).ceil() as u32)
        .min(max_width)
        .min(MAX_WIDTH)
}

pub(super) fn raster(
    query: &str,
    description: &str,
    size: f32,
    scale: f32,
    max_width: u32,
    ink: [u8; 4],
) -> Bitmap {
    field(query, description, size, scale, max_width, ink, false)
}

pub(super) fn field(
    query: &str,
    description: &str,
    size: f32,
    scale: f32,
    max_width: u32,
    ink: [u8; 4],
    password: bool,
) -> Bitmap {
    let size = pixel_size(size);
    let scale = if scale.is_finite() {
        scale.clamp(1.0, 4.0)
    } else {
        1.0
    };
    let max_width = max_width.min(MAX_WIDTH);
    if max_width == 0 {
        return (Vec::new(), 0, 0);
    }
    let slot = icon_slot(size, max_width);
    // Bound the input independently of the font fitter, retaining the caret end.
    let mut start = query.len().saturating_sub(16 * 1024);
    while !query.is_char_boundary(start) {
        start += 1;
    }
    let cleaned: String = query[start..]
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let fitted =
        font::fit_ui_text_tail(&cleaned, description, size, max_width.saturating_sub(slot));
    let (text, tw, th) = if fitted.is_empty() {
        (Vec::new(), 0, 0)
    } else {
        font::render_ui_rows(&fitted, description, size, scale, ink, 0.0)
    };
    let offset = (slot as f32 * scale).ceil() as u32;
    let width = offset
        .saturating_add(tw)
        .min((max_width as f32 * scale).ceil() as u32);
    let height = th.max((size * 1.35 * scale).ceil() as u32).min(1024);
    let mut pixels = vec![0; width as usize * height as usize * 4];
    let diameter = (size * 0.8).min(slot as f32).max(1.0);
    let cx = diameter * 0.40;
    let cy = height as f32 / scale * 0.5 - diameter * 0.10;
    let radius = diameter * 0.29;
    let stroke = (size * 0.085).max(1.15);
    let a = [cx + radius * 0.68, cy + radius * 0.68];
    let b = [cx + diameter * 0.48, cy + diameter * 0.48];
    let v = [b[0] - a[0], b[1] - a[1]];
    let length2 = v[0] * v[0] + v[1] * v[1];
    for y in 0..height {
        for x in 0..offset.min(width) {
            let px = (x as f32 + 0.5) / scale;
            let py = (y as f32 + 0.5) / scale;
            // Signed distance in logical pixels. The lock and magnifier share
            // the same advance, so the placeholder and caret stay aligned.
            let distance = if password {
                let dx = (px - diameter * 0.5).abs();
                let dy = py - cy;
                let shackle = (dx.hypot((dy + diameter * 0.15).min(0.)) - diameter * 0.23).abs()
                    - stroke * 0.5;
                let body =
                    (dx - diameter * 0.39).max((dy - diameter * 0.27).abs() - diameter * 0.30);
                if dy < 0. { shackle.min(body) } else { body }
            } else {
                let ring = ((px - cx).hypot(py - cy) - radius).abs();
                let t = (((px - a[0]) * v[0] + (py - a[1]) * v[1]) / length2).clamp(0.0, 1.0);
                let handle = (px - a[0] - t * v[0]).hypot(py - a[1] - t * v[1]);
                ring.min(handle) - stroke * 0.5
            };
            let coverage = (0.5 - distance * scale).clamp(0.0, 1.0);
            if coverage > 0.0 {
                let at = ((y * width + x) * 4) as usize;
                pixels[at..at + 3].copy_from_slice(&ink[..3]);
                pixels[at + 3] = (ink[3] as f32 * coverage).round() as u8;
            }
        }
    }
    let copy_width = tw.min(width.saturating_sub(offset));
    let copy_height = th.min(height);
    let top = (height.saturating_sub(th)) / 2;
    for y in 0..copy_height {
        let from = (y * tw * 4) as usize;
        let to = (((y + top) * width + offset) * 4) as usize;
        let bytes = copy_width as usize * 4;
        if bytes > 0 {
            pixels[to..to + bytes].copy_from_slice(&text[from..from + bytes]);
        }
    }
    (pixels, width, height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_field_has_a_stable_advance_and_straight_alpha_icon_at_all_scales() {
        for scale in [1.0, 1.5, 2.0, 4.0] {
            let ink = [60, 100, 180, 192];
            let (pixels, w, h) = raster("", "Sans", 16.0, scale, 300, ink);
            assert_eq!(w, (icon_slot(16.0, 300) as f32 * scale).ceil() as u32);
            assert_eq!(pixels.len(), (w * h * 4) as usize);
            assert!(pixels.chunks_exact(4).any(|p| p[3] > 0 && p[3] < ink[3]));
            for p in pixels.chunks_exact(4).filter(|p| p[3] > 0) {
                assert_eq!(&p[..3], &ink[..3]);
                assert!(p[3] <= ink[3]);
            }
        }
    }

    #[test]
    fn long_unicode_queries_keep_the_same_visible_tail_without_growing_the_texture() {
        let suffix = "final 搜索 settings";
        let long = format!("{}{}", "prefix ".repeat(4000), suffix);
        for scale in [1.0, 1.5, 2.0, 4.0] {
            let actual = raster(&long, "Sans", 16.0, scale, 160, [32, 64, 128, 255]);
            let bounded = raster(
                &long[long.len() - 16380..],
                "Sans",
                16.0,
                scale,
                160,
                [32, 64, 128, 255],
            );
            assert_eq!(actual, bounded);
            assert!(actual.1 <= (160.0 * scale).ceil() as u32);
            assert!(actual.0.len() <= 160 * 4 * 1024 * 4);
        }
    }

    #[test]
    fn zero_and_narrow_widths_are_bounded_without_font_work() {
        assert_eq!(raster("", "Sans", 16.0, 4.0, 0, [0; 4]), (Vec::new(), 0, 0));
        for width in [1, 2, 7, 20] {
            let (pixels, w, h) = raster("", "Sans", 16.0, 1.5, width, [255; 4]);
            assert!(w <= (width as f32 * 1.5).ceil() as u32);
            assert_eq!(pixels.len(), (w * h * 4) as usize);
        }
        assert!(icon_slot(f32::INFINITY, u32::MAX) <= MAX_WIDTH);
        assert_eq!(icon_slot(16.0, 0), 0);
    }
}
