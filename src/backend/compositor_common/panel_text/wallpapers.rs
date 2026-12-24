//! Wallpaper rows share a single texture with the list's scroll guards.
//! Scene symbols use no font glyphs and never request a wallpaper decode.
use super::{Bitmap, SystemUiOverlay, hub::icons, panel, surface::Surface, ui_theme};
use crate::backend::api::{SearchScope, WallpaperScope};

pub(super) fn has_tabs(overlay: &SystemUiOverlay) -> bool {
    matches!(
        overlay.search_tabs.map(|tabs| tabs.active),
        Some(SearchScope::Wallpaper(_))
    )
}

// A small shaded disc in a 24px box. The tilted coordinates also describe
// the foreground and background halves of Saturn's ring.
fn scene_icon(scene: &str, scale: f32) -> Bitmap {
    if !(1. ..=4.).contains(&scale) {
        return Bitmap::default();
    }
    let side = (24. * scale).ceil() as u32;
    let mut pixels = Vec::with_capacity((side * side * 4) as usize);
    let radius = if matches!(scene, "saturn" | "solar-system") {
        6.
    } else {
        10.
    };
    for row in 0..side {
        for col in 0..side {
            let x = (col as f32 + 0.5) / scale - 12.;
            let y = (row as f32 + 0.5) / scale - 12.;
            let u = x * 0.94 - y * 0.34;
            let v = x * 0.34 + y * 0.94;
            let r = x.hypot(y);
            let disk = ((radius - r) * scale + 0.5).clamp(0., 1.);
            let z = (1. - (r / radius).powi(2)).max(0.).sqrt();
            let light = (0.62 + 0.42 * z - 0.025 * (x + y)).clamp(0.4, 1.2);
            let base = match scene {
                "earth"
                    if (x + 2. * (0.7 * y).sin()).abs() < 2.8 || (u + 8.).hypot(v + 1.) < 3. =>
                {
                    [97, 217, 165]
                }
                "earth" => [72, 155, 251],
                "moon" if (u + 3.).hypot(v + 3.) < 2.7 || (u - 4.).hypot(v - 1.) < 3.3 => {
                    [147, 157, 175]
                }
                "moon" => [216, 224, 234],
                "mercury" => [174, 156, 145],
                "venus" => [251, 195, 128],
                "mars" => [243, 121, 85],
                "jupiter" if (v * 1.13).sin() > 0. => [214, 143, 105],
                "jupiter" => [246, 218, 186],
                "neptune" => [92, 135, 255],
                "uranus" => [127, 218, 228],
                "saturn" => [248, 210, 156],
                "galaxy" if v.abs() < 1.6 => [255, 220, 225],
                "galaxy" => [161, 129, 240],
                _ => [255, 186, 58],
            };
            let mut rgb = base.map(|c| (c as f32 * light) as u8);
            let mut alpha = disk;
            if radius < 10. {
                let ring = if scene == "saturn" {
                    if v >= 0. || r > radius {
                        (u.hypot(v * 3.) - 9.3).abs() - 1.4
                    } else {
                        1.
                    }
                } else {
                    ((r - 9.5).abs() - 0.58).min((u + 9.5).hypot(v) - 2.)
                };
                let opacity = (0.5 - ring * scale).clamp(0., 1.);
                if opacity > 0. {
                    rgb = [250, 216, 158];
                    alpha = alpha.max(opacity);
                }
            }
            pixels.extend(rgb);
            pixels.push((alpha * 255.) as u8);
        }
    }
    (pixels, side, side)
}

pub(super) fn raster(
    overlay: &SystemUiOverlay,
    width: u32,
    pitch: f32,
    font: &str,
    size: f32,
    scale: f32,
) -> Option<Bitmap> {
    if overlay.wallpaper_rows.is_empty() && !has_tabs(overlay) {
        return None;
    }
    let ui = ui_theme::palette();
    let width = width as f32;
    let h = 2. * panel::TEXT_PAD + pitch * overlay.items.len() as f32;
    let mut sheet = Surface::new(width, h, font, scale)?;
    for (i, text) in overlay.items.iter().enumerate() {
        let y = panel::TEXT_PAD + (i as f32 + 0.5) * pitch;
        let Some(row) = overlay.wallpaper_rows.get(i) else {
            sheet.put(sheet.label(text, size, width, ui.hint_ink), 0., y);
            continue;
        };
        let mut left: f32 = 0.;
        if width >= 170. && pitch >= 26. {
            let icon = if let Some(scene) = row.scene {
                scene_icon(scene, scale)
            } else {
                let symbol = match row.category {
                    WallpaperScope::Images => 'W',
                    WallpaperScope::Display => 'R',
                    _ => '☾',
                };
                icons::raster(symbol, ui.item_ink, scale)
            };
            sheet.centered(icon, 13., y);
            left = 34.;
        }
        let mut right = width - 2.;
        if row.current && width >= 200. && pitch >= 24. {
            let px = (size * 0.82).round().clamp(12., pitch - 10.);
            let text = sheet.label("Current", px, width * 0.42, ui.panel_title_ink);
            let w = text.1 as f32 / scale + 18.;
            let h = px + 8.;
            sheet.rounded_label(
                [right - w, y - h * 0.5, w, h],
                h * 0.5,
                ui.panel_title_ink,
                [23, 57],
            );
            sheet.over(text, right - w + 9., y);
            right -= w + 12.;
        } else if row.current {
            sheet.rounded_label([0., y - 4., 4., 8.], 2., ui.item_ink, [245, 245]);
            left = left.max(10.);
        } else if width >= 300. && !row.detail.is_empty() {
            let detail = sheet.label(&row.detail, (size * 0.8).max(12.), width * 0.2, ui.hint_ink);
            right -= detail.1 as f32 / scale;
            sheet.put(detail, right, y);
            right -= 14.;
        }
        sheet.put(sheet.label(text, size, right - left, ui.item_ink), left, y);
    }
    Some(sheet.image)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wallpaper_scene_badges_have_distinct_scaled_ink_and_transparent_corners() {
        for scale in [1., 1.5, 2.] {
            let mut symbols = std::collections::HashSet::new();
            for (_, scene, _) in crate::backend::compositor_common::wallpaper::SCENE_CHOICES {
                let (pixels, w, h) = scene_icon(scene, scale);
                assert_eq!(w, h);
                assert_eq!(pixels[3], 0);
                assert!(pixels.chunks_exact(4).any(|p| p[3] == 255));
                assert!(symbols.insert(pixels), "{scene}");
            }
        }
    }
}
