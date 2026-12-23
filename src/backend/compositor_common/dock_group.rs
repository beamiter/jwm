//! Monitor-clamped read-only Dock previews.
use crate::backend::api::DockGroupPreview;
pub(crate) fn frames(group: &DockGroupPreview) -> Option<([f32; 4], Vec<[f32; 4]>)> {
    let o = group.output;
    let a = group.anchor;
    if ![o.x, o.y, o.width, o.height, a.x, a.y, a.width, a.height]
        .iter()
        .all(|v| v.is_finite())
        || o.width < 100.
        || o.height < 100.
        || a.width <= 0.
        || a.height <= 0.
        || a.x < o.x
        || a.x + a.width > o.x + o.width
        || a.y < o.y
        || a.y + a.height > o.y + o.height
        || group.selected >= group.windows.len()
        || group.windows.is_empty()
        || group.windows.len() > 3
    {
        return None;
    }
    let n = group.windows.len();
    let gap = 10.;
    let width = (o.width - 24.).min(n as f32 * 232. + 16. + (n - 1) as f32 * gap);
    let h = (a.y - o.y - 36.).min(192.);
    if h < 80. {
        return None;
    }
    let x = (a.x + a.width * 0.5 - width * 0.5).clamp(o.x + 12., o.x + o.width - width - 12.);
    let y = a.y - h - 24.;
    let item = (width - 16. - (n - 1) as f32 * gap) / n as f32;
    Some((
        [x, y, width, h],
        (0..n)
            .map(|i| [x + 8. + i as f32 * (item + gap), y + 8., item, h - 16.])
            .collect(),
    ))
}
/// Capsules use straight RGBA. The ordinary client shader consumes premultiplied pixels.
pub(crate) fn premultiply(pixels: &mut [u8]) {
    for p in pixels.chunks_exact_mut(4) {
        let a = u16::from(p[3]);
        for c in &mut p[..3] {
            *c = ((u16::from(*c) * a + 127) / 255) as u8;
        }
    }
}

/// Typography and color identity for the small GPU title cache.
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) struct LabelStyle {
    width: u32,
    font: String,
    ink: [u8; 4],
    panel: [f32; 4],
}
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
impl LabelStyle {
    pub(crate) fn new(width: u32, font: &str, ui: &super::ui_theme::UiPalette) -> Self {
        Self {
            width,
            font: font.into(),
            ink: ui.item_ink,
            panel: ui.panel,
        }
    }
    pub(crate) fn matches(&self, width: u32, font: &str, ui: &super::ui_theme::UiPalette) -> bool {
        self.width == width
            && self.font == font
            && self.ink == ui.item_ink
            && self.panel == ui.panel
    }
}
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) fn labels_changed<'a>(
    style: Option<&LabelStyle>,
    width: u32,
    font: &str,
    ui: &super::ui_theme::UiPalette,
    cached: impl Iterator<Item = &'a str>,
    group: &DockGroupPreview,
) -> bool {
    style.is_none_or(|style| !style.matches(width, font, ui))
        || !cached.eq(group.windows.iter().map(|item| item.title.as_str()))
}
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) fn label_size(font: &str) -> f32 {
    crate::backend::compositor_font::ui_font_pixel_size(font).clamp(14., 32.)
}
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) fn raster_label(
    title: &str,
    font: &str,
    width: u32,
    ui: &super::ui_theme::UiPalette,
) -> (Vec<u8>, u32, u32) {
    let (mut pixels, w, h) = super::expose::label::raster(
        if title.trim().is_empty() {
            "Window"
        } else {
            title
        },
        font,
        label_size(font),
        ui.item_ink,
        ui.panel,
        width,
    );
    premultiply(&mut pixels);
    (pixels, w, h)
}
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) fn image_frame(rect: [f32; 4], label_h: f32) -> [f32; 4] {
    [
        rect[0] + 6.,
        rect[1] + 6.,
        rect[2] - 12.,
        (rect[3] - label_h - 18.).max(1.),
    ]
}
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) fn label_frame(rect: [f32; 4], w: u32, h: u32) -> Option<[f32; 4]> {
    (w > 0 && h > 0 && w as f32 <= rect[2] - 8. && (h as f32) < rect[3]).then_some([
        rect[0] + (rect[2] - w as f32) * 0.5,
        rect[1] + rect[3] - h as f32 - 5.,
        w as f32,
        h as f32,
    ])
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::api::{CompositorRect, DockGroupItem};
    use crate::backend::common_define::WindowId;
    #[test]
    fn cards_stay_in_negative_origin_output() {
        let g = DockGroupPreview {
            output: CompositorRect::new(-800., 0., 800., 600.),
            anchor: CompositorRect::new(-30., 560., 20., 30.),
            windows: (0..3)
                .map(|i| DockGroupItem {
                    window: WindowId::from_raw(i),
                    title: String::new(),
                })
                .collect(),
            selected: 0,
        };
        let (r, c) = frames(&g).unwrap();
        assert!(r[0] >= -788. && r[0] + r[2] <= -12.);
        assert!(r[1] + r[3] <= g.anchor.y);
        assert_eq!(c.len(), 3);
        assert!(c.windows(2).all(|p| p[0][0] + p[0][2] < p[1][0]));
    }
}
