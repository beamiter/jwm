//! Shortcuts are annotations, not interactive keys. Paint them into the same
//! scrolling texture as the actions, including the fractional guard row.
use super::{Bitmap, panel, surface::Surface, ui_theme};
use crate::backend::api::ShortcutRow;

struct Cap {
    glyphs: Bitmap,
    width: f32,
    separator: bool,
}

fn caps(surface: &Surface<'_>, keys: &str, px: f32, limit: f32, ink: [u8; 4]) -> Vec<Cap> {
    let make = |key: &str, separator: bool| {
        let padding = if separator { 0. } else { px * 0.9 };
        let glyphs = surface.label(key, px, limit - padding, ink);
        let width = (glyphs.1 as f32 / surface.scale + padding)
            .ceil()
            .max(px * 1.6)
            .min(limit);
        Cap {
            glyphs,
            width,
            separator,
        }
    };
    let mut parts = Vec::new();
    let mut used = 0.;
    for (i, step) in keys.split(" then ").enumerate() {
        if i > 0 {
            let next = make("then", true);
            used += next.width + GAP;
            parts.push(next);
        }
        for k in step.split('+') {
            let next = make(k, false);
            used += next.width;
            if used > limit || k.is_empty() {
                // Keep an oversized chord together instead of losing its last key.
                return vec![make(keys, false)];
            }
            parts.push(next);
            used += GAP;
        }
    }
    parts
}

const GAP: f32 = 5.;

pub(super) fn raster(
    rows: &[ShortcutRow],
    layout: &panel::ShortcutLayout,
    desc: &str,
    size: f32,
    scale: f32,
) -> Option<Bitmap> {
    let panel::ShortcutLayout {
        width,
        pitch,
        stacked,
        ..
    } = *layout;
    if width < 3. * size || rows.is_empty() {
        return None;
    }
    let mut surface = Surface::new(
        width,
        pitch * rows.len() as f32 + 2. * panel::TEXT_PAD,
        desc,
        scale,
    )?;
    let ui = ui_theme::palette();
    let accent = ui
        .semantic_tokens()
        .accent
        .map(|v| (v * 255.).round() as u8);
    let px = (size * 0.88).round().max(12.);
    let limit = if stacked {
        width - 4.
    } else {
        (width * 0.53).floor()
    };
    for (i, row) in rows.iter().enumerate() {
        if row.keys.is_empty() {
            let text = surface.label(&row.action, size, width - 4., ui.hint_ink);
            surface.put(text, 2., panel::TEXT_PAD + (i as f32 + 0.5) * pitch);
            continue;
        }
        let parts = caps(&surface, &row.keys, px, limit, ui.item_ink);
        let total =
            parts.iter().map(|p| p.width).sum::<f32>() + parts.len().saturating_sub(1) as f32 * GAP;
        let center = panel::TEXT_PAD + (i as f32 + 0.5) * pitch;
        let (mut x, cy, action_width, action_y) = if stacked {
            (
                2.,
                center + pitch * 0.225,
                width - 4.,
                center - pitch * 0.235,
            )
        } else {
            let left = width - total - 2.;
            (left, center, left - size, center)
        };
        let action = surface.label(&row.action, size, action_width, ui.item_ink);
        surface.put(action, 2., action_y);
        let height = (px + 8.)
            .min(if stacked { pitch * 0.47 } else { pitch - 4. })
            .floor();
        let last = parts.len().saturating_sub(1);
        for (n, part) in parts.into_iter().enumerate() {
            if !part.separator {
                let rect = [x, cy - height * 0.5, part.width, height];
                let (ink, alpha) = if n == last {
                    (accent, [39, 96])
                } else {
                    (ui.hint_ink, super::picker::KEYCAP_ALPHA)
                };
                surface.rounded_label(rect, super::picker::keycap_radius(height), ink, alpha);
            }
            let left = x + (part.width - part.glyphs.1 as f32 / scale) * 0.5;
            surface.over(part.glyphs, left, cy);
            x += part.width + GAP;
        }
    }
    Some(surface.image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guide_aligns_keycaps_and_actions_at_fractional_scale_and_stacks_on_small_outputs() {
        let rows = [ShortcutRow {
            keys: "Alt+Shift+Ctrl+X then Super+V".into(),
            action: "Custom command".into(),
            scope: crate::backend::api::ShortcutScope::Apps,
        }];
        for (viewport, stacked) in [([400., 570.], true), ([1280., 800.], false)] {
            let layout = panel::ShortcutLayout::new(viewport, 18.);
            assert_eq!(layout.stacked, stacked);
            assert!(layout.width <= panel::max_content_width(viewport[0]) as f32);
            for scale in [1., 1.5, 2.] {
                let (bitmap, w, h) = raster(&rows, &layout, "monospace", 18., scale).unwrap();
                assert_eq!(
                    h,
                    ((layout.pitch + 2. * panel::TEXT_PAD) * scale).ceil() as u32
                );
                let painted = |bottom_or_right: bool| {
                    bitmap.chunks_exact(4).enumerate().any(|(i, p)| {
                        let second = if stacked {
                            i / w as usize >= h as usize / 2
                        } else {
                            i % w as usize >= w as usize / 2
                        };
                        bottom_or_right == second && p[3] != 0
                    })
                };
                assert!(painted(true) && painted(false));
            }
        }
    }
}
