//! CPU backing for a nested panel. Text arrives as straight-alpha RGBA from
//! the common rasterizer. Both tiny-skia and Smithay use premultiplied RGBA.
#[path = "panel_material.rs"]
mod material;

pub(super) use material::CardBackground;

use crate::backend::{
    compositor_common::{
        dock_group, panel_text,
        system_ui_panel::{self as panel, Rect},
    },
    compositor_font,
};
use tiny_skia::{
    Color, FillRule, FilterQuality, IntSize, Paint, PathBuilder, Pattern, Pixmap, SpreadMode,
    Stroke, Transform,
};

pub(super) type Labels = [Option<Pixmap>; panel_text::SLOTS];
type Bitmap = (Vec<u8>, u32, u32);

pub(super) fn pixmap((mut pixels, width, height): Bitmap) -> Option<Pixmap> {
    let size = IntSize::from_wh(width, height)?;
    if compositor_font::rgba_texture_len(width, height)? != pixels.len() {
        return None;
    }
    dock_group::premultiply(&mut pixels);
    Pixmap::from_vec(pixels, size)
}

pub(super) fn dimensions(labels: &Labels, slot: usize, scale: f32) -> (f32, f32) {
    labels[slot].as_ref().map_or((0., 0.), |image| {
        (image.width() as f32 / scale, image.height() as f32 / scale)
    })
}

pub(super) struct Canvas<'a> {
    pub(super) pixels: Pixmap,
    pub(super) origin: [f32; 2],
    scale: f32,
    labels: &'a Labels,
}

impl<'a> Canvas<'a> {
    pub(super) fn new(bounds: Rect, scale: f32, labels: &'a Labels) -> Option<Self> {
        let [x, y, w, h] = bounds;
        let [ox, oy] = [(x * scale).floor(), (y * scale).floor()];
        let width = ((x + w) * scale - ox).ceil() as u32;
        let height = ((y + h) * scale - oy).ceil() as u32;
        compositor_font::rgba_texture_len(width, height)?;
        Some(Self {
            pixels: Pixmap::new(width, height)?,
            origin: [ox, oy],
            scale,
            labels,
        })
    }

    fn local(&self, [x, y, w, h]: Rect) -> Rect {
        [
            x * self.scale - self.origin[0],
            y * self.scale - self.origin[1],
            w * self.scale,
            h * self.scale,
        ]
    }

    pub(super) fn round(&mut self, rect: Rect, radius: f32, fill: Rect, stroke: Option<Rect>) {
        self.shape(rect, radius, fill, stroke.map(|color| (color, 1.)));
    }

    pub(super) fn control(&mut self, control: panel::Control) {
        self.round(control.rect, control.radius, control.fill, control.stroke);
    }

    pub(super) fn surface(
        &mut self,
        rect: Rect,
        ui: &crate::backend::compositor_common::ui_theme::UiPalette,
        accent: [f32; 4],
        solid: bool,
        blurred: bool,
    ) {
        material::surface(self, rect, ui, accent, solid, blurred);
    }

    pub(super) fn shape(
        &mut self,
        rect: Rect,
        radius: f32,
        fill: Rect,
        stroke: Option<(Rect, f32)>,
    ) {
        let [x, y, w, h] = self.local(rect);
        if w <= 0. || h <= 0. {
            return;
        }
        let Some(path) = rounded_path([x, y, w, h], radius * self.scale) else {
            return;
        };
        let mut paint = Paint::default();
        let color = |[r, g, b, a]: Rect| Color::from_rgba(r, g, b, a).unwrap_or(Color::TRANSPARENT);
        if fill[3] > 0. {
            paint.set_color(color(fill));
            self.pixels.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
        if let Some((ink, width)) = stroke {
            paint.set_color(color(ink));
            let stroke = Stroke {
                width: width * self.scale,
                ..Default::default()
            };
            self.pixels
                .stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }

    pub(super) fn dims(&self, slot: usize) -> (f32, f32) {
        dimensions(self.labels, slot, self.scale)
    }

    pub(super) fn label(&mut self, slot: usize, x: f32, y: f32, clip: Option<Rect>) {
        if let Some(image) = &self.labels[slot] {
            self.text(image, x, y, clip);
        }
    }

    pub(super) fn bitmap(&mut self, data: Bitmap, x: f32, y: f32) {
        if let Some(image) = pixmap(data) {
            self.text(&image, x, y, None);
        }
    }

    fn text(&mut self, image: &Pixmap, x: f32, y: f32, clip: Option<Rect>) {
        let w = image.width() as f32 / self.scale;
        let h = image.height() as f32 / self.scale;
        self.blit(image, [x, y, w, h], clip, FilterQuality::Nearest);
    }

    pub(super) fn picture(&mut self, image: &Pixmap, frame: Rect, clip: Option<Rect>) {
        if let Some(rect) = panel::letterbox(frame, image.width() as f32, image.height() as f32) {
            self.blit(image, rect, clip, FilterQuality::Bilinear);
        }
    }

    fn blit(&mut self, image: &Pixmap, frame: Rect, clip: Option<Rect>, quality: FilterQuality) {
        let [x, y, w, h] = self.local(frame);
        let visible = match clip {
            Some(clip) => {
                let Some(rect) = panel::clip_rect(frame, clip) else {
                    return;
                };
                rect
            }
            None => frame,
        };
        let [left, top, width, height] = self.local(visible);
        let Some(area) = tiny_skia::Rect::from_ltrb(
            left.round(),
            top.round(),
            (left + width).round(),
            (top + height).round(),
        ) else {
            return;
        };
        let transform = Transform::from_row(
            w / image.width() as f32,
            0.,
            0.,
            h / image.height() as f32,
            x.round(),
            y.round(),
        );
        let paint = Paint {
            shader: Pattern::new(image.as_ref(), SpreadMode::Pad, quality, 1., transform),
            anti_alias: false,
            ..Default::default()
        };
        self.pixels
            .fill_rect(area, &paint, Transform::identity(), None);
    }
}

fn rounded_path(rect: Rect, radius: f32) -> Option<tiny_skia::Path> {
    let mut builder = PathBuilder::new();
    push_rounded(&mut builder, rect, radius);
    builder.finish()
}

fn push_rounded(builder: &mut PathBuilder, [x, y, w, h]: Rect, radius: f32) {
    if ![x, y, w, h, radius].iter().all(|v| v.is_finite()) || w <= 0. || h <= 0. {
        return;
    }
    let r = radius.clamp(0., w.min(h) * 0.5);
    let d = r * 0.552_284_8;
    builder.move_to(x + r, y);
    builder.line_to(x + w - r, y);
    builder.cubic_to(x + w - r + d, y, x + w, y + r - d, x + w, y + r);
    builder.line_to(x + w, y + h - r);
    builder.cubic_to(x + w, y + h - r + d, x + w - r + d, y + h, x + w - r, y + h);
    builder.line_to(x + r, y + h);
    builder.cubic_to(x + r - d, y + h, x, y + h - r + d, x, y + h - r);
    builder.line_to(x, y + r);
    builder.cubic_to(x, y + r - d, x + r - d, y, x + r, y);
    builder.close();
}
