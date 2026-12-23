//! Panel material uses the desktop palette. The shadow excludes the entire
//! card silhouette so a translucent face never receives its own dark halo.
use super::{Canvas, push_rounded, rounded_path};
use crate::backend::compositor_common::{system_ui_panel::Rect, ui_theme::UiPalette};
use tiny_skia::{
    Color, FillRule, GradientStop, LinearGradient, Paint, PathBuilder, Point, SpreadMode, Stroke,
    Transform,
};

#[derive(Clone, Copy)]
struct Material {
    face: [Rect; 3],
    rim: [Rect; 3],
    rim_width: f32,
}

fn color([r, g, b, a]: Rect) -> Color {
    Color::from_rgba(
        r.clamp(0., 1.),
        g.clamp(0., 1.),
        b.clamp(0., 1.),
        a.clamp(0., 1.),
    )
    .unwrap_or(Color::TRANSPARENT)
}

impl Material {
    fn new(ui: &UiPalette, accent: Rect, solid: bool, blurred: bool) -> Self {
        let mut base = ui.panel;
        if !blurred || ui.glass.is_none() {
            base[3] = base[3].max(0.96);
        }
        base = ui.readable_surface_fill(base, false, blurred);
        if solid {
            // The explicit solid preference and unlock prompt own full cover.
            base[3] = 1.;
        }
        let mut face = [base; 3];
        let mut rim = [UiPalette::faded(accent, ui.panel_ring_alpha); 3];
        let mut rim_width = ui.ring_width;
        if let Some(glass) = ui.glass.filter(|_| !solid) {
            // The existing veil controls contrast. Illumination changes only
            // its RGB, retaining the authored opacity across the whole face.
            for channel in 0..3 {
                face[0][channel] += (1. - base[channel]) * glass.sheen * 0.18;
                face[2][channel] *= 1. - glass.edge_shade * 0.14;
            }
            let [r, g, b] = glass.rim_tint;
            rim = [
                [r, g, b, glass.rim_intensity * 0.70],
                [r, g, b, glass.rim_intensity * 0.15],
                [r, g, b, glass.rim_intensity * 0.28],
            ];
            rim_width = glass.rim_width.clamp(1., 2.) * 0.65;
        }
        Self {
            face,
            rim,
            rim_width,
        }
    }
}

fn paint_gradient(rect: Rect, colors: [Rect; 3]) -> Paint<'static> {
    let [x, y, w, h] = rect;
    let shader = LinearGradient::new(
        Point::from_xy(x, y),
        Point::from_xy(x + w * 0.24, y + h),
        vec![
            GradientStop::new(0., color(colors[0])),
            GradientStop::new(0.54, color(colors[1])),
            GradientStop::new(1., color(colors[2])),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    );
    let mut paint = Paint::default();
    if let Some(shader) = shader {
        paint.shader = shader;
    } else {
        paint.set_color(color(colors[1]));
    }
    paint
}

fn shadow(canvas: &mut Canvas<'_>, card: Rect, radius: f32, ui: &UiPalette) {
    let [x, y, w, h] = card;
    let spread = ui.spread(12.).clamp(8., 22.) * canvas.scale;
    for layer in (1..=12).rev() {
        let t = layer as f32 / 12.;
        let reach = spread * t;
        let down = (3. * canvas.scale).min(reach * 0.65);
        let mut path = PathBuilder::new();
        push_rounded(
            &mut path,
            [x - reach, y - reach + down, w + 2. * reach, h + 2. * reach],
            radius + reach,
        );
        push_rounded(&mut path, card, radius);
        let Some(path) = path.finish() else { continue };
        let mut paint = Paint::default();
        paint.set_color(color(UiPalette::faded(
            ui.shadow,
            0.065 * (1. - t * 0.9).powf(1.35),
        )));
        canvas.pixels.fill_path(
            &path,
            &paint,
            FillRule::EvenOdd,
            Transform::identity(),
            None,
        );
    }
}

pub(super) fn surface(
    canvas: &mut Canvas<'_>,
    rect: Rect,
    ui: &UiPalette,
    accent: Rect,
    solid: bool,
    blurred: bool,
) {
    if !rect.iter().all(|v| v.is_finite()) || rect[2] <= 0. || rect[3] <= 0. {
        return;
    }
    let card = canvas.local(rect);
    let radius = ui.panel_radius * canvas.scale;
    let Some(path) = rounded_path(card, radius) else {
        return;
    };
    shadow(canvas, card, radius, ui);
    let material = Material::new(ui, accent, solid, blurred);
    canvas.pixels.fill_path(
        &path,
        &paint_gradient(card, material.face),
        FillRule::Winding,
        Transform::identity(),
        None,
    );
    let width = material.rim_width.max(0.) * canvas.scale;
    if width <= 0. || !material.rim.iter().any(|c| c[3] > 0.) {
        return;
    }
    let inset = width * 0.5;
    let [x, y, w, h] = card;
    let Some(rim) = rounded_path(
        [x + inset, y + inset, w - width, h - width],
        (radius - inset).max(0.),
    ) else {
        return;
    };
    canvas.pixels.stroke_path(
        &rim,
        &paint_gradient(card, material.rim),
        &Stroke {
            width,
            ..Default::default()
        },
        Transform::identity(),
        None,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::compositor_common::ui_theme::UiTheme;

    #[test]
    fn nested_material_keeps_palette_veils_and_solid_overrides() {
        for name in [
            "material",
            "glass",
            "glass-dark",
            "aurora",
            "nord",
            "tokyo-night",
            "paper",
        ] {
            let ui = UiTheme::from_config(name).palette();
            let glass = Material::new(ui, [0.1, 0.4, 0.8, 1.], false, true);
            let fallback = Material::new(ui, [0.1, 0.4, 0.8, 1.], false, false);
            let solid = Material::new(ui, [0.1, 0.4, 0.8, 1.], true, true);
            for face in solid.face {
                assert_eq!(face[3], 1.);
            }
            let fallback_alpha = ui.readable_surface_fill(
                [ui.panel[0], ui.panel[1], ui.panel[2], ui.panel[3].max(0.96)],
                false,
                false,
            )[3];
            for face in fallback.face {
                assert_eq!(face[3], fallback_alpha);
            }
            if ui.glass.is_some() {
                for face in glass.face {
                    assert_eq!(face[3], ui.readable_surface_fill(ui.panel, false, true)[3]);
                }
                assert!(glass.rim[0][3] > glass.rim[1][3]);
            }
            assert!(
                glass
                    .face
                    .iter()
                    .chain(glass.rim.iter())
                    .flatten()
                    .all(|v| v.is_finite() && (0.0..=1.0).contains(v))
            );
        }
    }

    #[test]
    fn nested_material_shadow_is_outside_the_translucent_card_at_each_density() {
        let ui = UiTheme::from_config("glass-dark").palette();
        for scale in [1., 1.25, 2.] {
            let labels = std::array::from_fn(|_| None);
            let mut canvas = Canvas::new([0., 0., 180., 150.], scale, &labels).unwrap();
            shadow(
                &mut canvas,
                [30. * scale, 25. * scale, 120. * scale, 90. * scale],
                18. * scale,
                ui,
            );
            let pixel = |x: f32, y: f32| {
                let at = ((y * scale) as usize * canvas.pixels.width() as usize
                    + (x * scale) as usize)
                    * 4;
                canvas.pixels.data()[at + 3]
            };
            assert_eq!(pixel(90., 70.), 0, "shadow darkens the card center");
            assert_eq!(pixel(90., 26.), 0, "shadow darkens the top interior");
            assert!(pixel(90., 118.) > 0, "shadow missing below card");
            assert_eq!(pixel(0., 0.), 0, "shadow escaped its local bounds");
        }
    }
}
