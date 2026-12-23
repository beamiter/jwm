//! A shared landing outline and compact placement badge. The WM publishes
//! the actual work area and target. Renderers retain only the badge texture.
use super::{
    system_ui_panel::{Control, Rect},
    ui_theme,
};
use crate::backend::{api::SnapHint, compositor_font};

#[cfg(test)]
fn rect(rect: crate::backend::api::CompositorRect) -> Rect {
    [rect.x, rect.y, rect.width, rect.height]
}

fn slot(hint: &SnapHint) -> Option<Rect> {
    let target = hint.target.normalized()?;
    let work = hint.work_area.normalized()?;
    let relative = [
        (target.x - work.x) / work.width,
        (target.y - work.y) / work.height,
        target.width / work.width,
        target.height / work.height,
    ];
    let [x, y, w, h] = relative;
    (x >= -0.01 && y >= -0.01 && x + w <= 1.01 && y + h <= 1.01).then_some(relative)
}

pub(crate) fn controls(
    primary: Rect,
    color: Rect,
    opacity: f32,
    radius: f32,
) -> impl Iterator<Item = Control> {
    let [r, g, b, a] = color.map(|v| if v.is_finite() { v.clamp(0., 1.) } else { 0. });
    let alpha = a * opacity.clamp(0., 1.);
    let edge = [
        (r * 1.5).min(1.),
        (g * 1.5).min(1.),
        (b * 1.5).min(1.),
        (alpha * 2.).min(1.),
    ];
    std::iter::once(Control {
        rect: primary,
        radius: radius.max(0.),
        fill: [r, g, b, alpha],
        stroke: Some(edge),
    })
}

pub(crate) fn badge_rect([x, y, w, h]: Rect, [bw, bh]: [f32; 2]) -> Option<Rect> {
    if ![x, y, w, h, bw, bh].iter().all(|v| v.is_finite())
        || bw <= 0.
        || bh <= 0.
        || bw + 16. > w
        || bh + 16. > h
    {
        return None;
    }
    Some([
        (x + (w - bw) * 0.5).round(),
        (y + (h - bh) * 0.5).round(),
        bw,
        bh,
    ])
}

/// Straight RGBA. A schematic shows the target within its real usable output,
/// while dimensions describe exactly the rectangle the window will occupy.
pub(crate) fn raster(hint: &SnapHint, font: &str, color: Rect) -> (Vec<u8>, u32, u32) {
    let Some([sx, sy, sw, sh]) = slot(hint) else {
        return Default::default();
    };
    let px = compositor_font::ui_font_pixel_size(font).clamp(14., 32.);
    let width = (hint.target.width - 24.).clamp(0., 340.).floor() as u32;
    let height = (px * 2.5 + 28.).ceil() as u32;
    if width < 140 || hint.target.height < height as f32 + 20. || color[3] <= 0. {
        return Default::default();
    }
    let ui = ui_theme::palette();
    let mut pixels = vec![0; (width * height * 4) as usize];
    let panel = ui.panel;
    let radius = 16f32.min(height as f32 * 0.25);
    for y in 0..height {
        for x in 0..width {
            let dx = (radius - (x.min(width - x - 1) as f32 + 0.5)).max(0.);
            let dy = (radius - (y.min(height - y - 1) as f32 + 0.5)).max(0.);
            let edge = radius - dx.hypot(dy);
            let at = ((y * width + x) * 4) as usize;
            let mix = (1.2 - edge).clamp(0., 1.) * 0.3;
            for c in 0..3 {
                pixels[at + c] = (panel[c].clamp(0., 1.) * 255. * (1. - mix)
                    + f32::from(ui.hint_ink[c]) * mix)
                    .round() as u8;
            }
            pixels[at + 3] = ((edge + 0.5).clamp(0., 1.) * 255.).round() as u8;
        }
    }
    let diagram = width >= 235;
    let offset = if diagram { 78 } else { 16 };
    if diagram {
        let [dx, dy, dw, dh] = [17f32, 16f32, 46f32, 36f32];
        let accent = ui.panel_accent(color);
        for y in dy as u32..(dy + dh) as u32 {
            for x in dx as u32..(dx + dw) as u32 {
                let u = (x as f32 - dx) / dw;
                let v = (y as f32 - dy) / dh;
                let border = x == dx as u32
                    || x + 1 == (dx + dw) as u32
                    || y == dy as u32
                    || y + 1 == (dy + dh) as u32;
                let chosen = u >= sx && u <= sx + sw && v >= sy && v <= sy + sh;
                if border || chosen {
                    let at = ((y * width + x) * 4) as usize;
                    for c in 0..3 {
                        pixels[at + c] = if chosen {
                            (accent[c] * 255.).round() as u8
                        } else {
                            ui.hint_ink[c]
                        };
                    }
                    pixels[at + 3] = 255;
                }
            }
        }
    }
    let main = format!(
        "{} × {}",
        hint.target.width.round() as u32,
        hint.target.height.round() as u32
    );
    let caption_budget = width.saturating_sub(offset + 14);
    let hint_text = [
        "Release to place · Esc cancels",
        "Release · Esc",
        "Esc cancels",
        "Esc",
    ]
    .into_iter()
    .find(|text| compositor_font::fit_ui_text(text, font, px * 0.73, caption_budget) == *text)
    .unwrap_or("");
    for (text, size, top, ink) in [
        (main.as_str(), px, 13u32, ui.item_ink),
        (hint_text, px * 0.73, (px + 24.) as u32, ui.hint_ink),
    ] {
        let fitted =
            compositor_font::fit_ui_text(text, font, size, width.saturating_sub(offset + 14));
        let (glyphs, tw, th) = compositor_font::render_ui_text_to_rgba(&fitted, font, size, ink);
        for y in 0..th.min(height.saturating_sub(top)) {
            for x in 0..tw.min(width.saturating_sub(offset)) {
                let src = ((y * tw + x) * 4) as usize;
                let dst = (((y + top) * width + x + offset) * 4) as usize;
                let a = f32::from(glyphs[src + 3]) / 255.;
                for c in 0..3 {
                    pixels[dst + c] = (f32::from(glyphs[src + c]) * a
                        + f32::from(pixels[dst + c]) * (1. - a))
                        .round() as u8;
                }
            }
        }
    }
    (pixels, width, height)
}

struct Badge<T> {
    hint: SnapHint,
    font: String,
    color: Rect,
    panel: Rect,
    ink: [u8; 4],
    texture: T,
    size: [f32; 2],
}
pub(crate) struct Overlay<T> {
    hint: Option<SnapHint>,
    badge: Option<Badge<T>>,
}
impl<T> Default for Overlay<T> {
    fn default() -> Self {
        Self {
            hint: None,
            badge: None,
        }
    }
}
impl<T> Overlay<T> {
    pub(crate) fn set(&mut self, hint: Option<SnapHint>) -> bool {
        let hint = hint.filter(|h| slot(h).is_some());
        if self.hint == hint {
            return false;
        }
        self.hint = hint;
        true
    }
    pub(crate) fn clear(&mut self) {
        self.hint = None;
    }
    pub(crate) fn release_badge(&mut self, mut delete: impl FnMut(T)) {
        if let Some(b) = self.badge.take() {
            delete(b.texture);
        }
    }
    pub(crate) fn refresh_badge(
        &mut self,
        color: Rect,
        mut upload: impl FnMut(&[u8], u32, u32) -> Option<T>,
        delete: impl FnMut(T),
    ) {
        let Some(hint) = self.hint else {
            self.release_badge(delete);
            return;
        };
        let config = crate::config::CONFIG.load();
        let font = config.system_ui_font();
        let ui = ui_theme::palette();
        if self.badge.as_ref().is_some_and(|b| {
            b.hint == hint
                && b.font == font
                && b.color == color
                && b.panel == ui.panel
                && b.ink == ui.item_ink
        }) {
            return;
        }
        self.release_badge(delete);
        let (pixels, w, h) = raster(&hint, font, color);
        if w > 0
            && h > 0
            && let Some(texture) = upload(&pixels, w, h)
        {
            self.badge = Some(Badge {
                hint,
                font: font.into(),
                color,
                panel: ui.panel,
                ink: ui.item_ink,
                texture,
                size: [w as f32, h as f32],
            });
        }
    }
    pub(crate) fn badge_ref(&self, primary: Rect) -> Option<(&T, Rect)> {
        let b = self.badge.as_ref()?;
        self.hint.as_ref()?;
        Some((&b.texture, badge_rect(primary, b.size)?))
    }

    pub(crate) fn badge(&self, primary: Rect) -> Option<(T, Rect)>
    where
        T: Copy,
    {
        self.badge_ref(primary)
            .map(|(&texture, rect)| (texture, rect))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::api::CompositorRect;
    fn hint() -> SnapHint {
        SnapHint {
            target: CompositorRect::new(-1200., 30., 400., 720.),
            work_area: CompositorRect::new(-1200., 30., 1200., 720.),
        }
    }
    #[test]
    fn dimensions_and_diagram_use_the_same_output_relative_target() {
        assert_eq!(slot(&hint()), Some([0., 0., 1. / 3., 1.]));
        let (pixels, w, h) = raster(&hint(), "DejaVu Sans 14", [0.2, 0.5, 0.9, 0.3]);
        assert_eq!(pixels.len(), (w * h * 4) as usize);
        assert!(w > 0 && h > 0);
        let r = badge_rect(rect(hint().target), [w as f32, h as f32]).unwrap();
        assert!(r[0] >= -1200. && r[0] + r[2] <= -800.);
        let mut bad = hint();
        bad.target.x = -2000.;
        assert!(slot(&bad).is_none());
        assert_eq!(raster(&hint(), "Sans 11", [0.; 4]), (Vec::new(), 0, 0));
    }
    #[test]
    fn cached_badge_is_retired_when_intent_clears_and_rebuilt_for_new_geometry() {
        let mut overlay = Overlay::<u32>::default();
        assert!(overlay.set(Some(hint())));
        overlay.refresh_badge([0.2, 0.5, 0.9, 0.3], |_, _, _| Some(9), |_| panic!());
        assert!(overlay.badge(rect(hint().target)).is_some());
        overlay.refresh_badge([0.2, 0.5, 0.9, 0.3], |_, _, _| panic!(), |_| panic!());
        overlay.clear();
        assert!(overlay.badge(rect(hint().target)).is_none());
        let mut deleted = 0;
        overlay.refresh_badge([0.2, 0.5, 0.9, 0.3], |_, _, _| panic!(), |t| deleted = t);
        assert_eq!(deleted, 9);
    }
}
