//! Panel material uses the desktop palette. The shadow excludes the entire
//! card silhouette so a translucent face never receives its own dark halo.
use super::{Canvas, push_rounded, rounded_path};
use crate::backend::compositor_common::{system_ui_panel::Rect, ui_theme::UiPalette};
use tiny_skia::{
    Color, FillRule, GradientStop, LinearGradient, Paint, PathBuilder, Point, SpreadMode, Stroke,
    Transform,
};

#[derive(Clone, Copy, PartialEq)]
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
    // A flat face or rim does not need the three-stop gradient sampler.
    // Keep translucent colors in tiny-skia's gradient pipeline so the alpha
    // multiplication rounds exactly as it does at the edges of glass cards.
    let stops = if colors[0] == colors[1] && colors[1] == colors[2] {
        let shade = color(colors[1]);
        if shade.is_opaque() {
            let mut paint = Paint::default();
            paint.set_color(shade);
            return paint;
        }
        vec![GradientStop::new(0., shade), GradientStop::new(1., shade)]
    } else {
        vec![
            GradientStop::new(0., color(colors[0])),
            GradientStop::new(0.54, color(colors[1])),
            GradientStop::new(1., color(colors[2])),
        ]
    };
    let shader = LinearGradient::new(
        Point::from_xy(x, y),
        Point::from_xy(x + w * 0.24, y + h),
        stops,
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

// The whole nested scene owns one optional card, dropped at the first
// closing frame. Never retain a fullscreen, high-scale backing store.
const MAX_BACKGROUND_BYTES: usize = 4 * 1024 * 1024;

#[derive(PartialEq)]
struct SurfaceKey {
    card: Rect,
    scale: f32,
    radius: f32,
    spread: f32,
    shadow: Rect,
    material: Material,
}

#[derive(Default)]
pub(in super::super) struct CardBackground(Option<(SurfaceKey, tiny_skia::Pixmap)>);

impl CardBackground {
    /// Only the first layer of an empty canvas may use this cache. Neither
    /// the live blur behind the card nor the labels above it enter the copy.
    pub(in super::super) fn draw(
        &mut self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        ui: &UiPalette,
        accent: Rect,
        solid: bool,
        blurred: bool,
    ) {
        if canvas.pixels.data().len() > MAX_BACKGROUND_BYTES {
            self.0 = None;
            return surface(canvas, rect, ui, accent, solid, blurred);
        }
        let key = SurfaceKey {
            card: canvas.local(rect),
            scale: canvas.scale,
            radius: ui.panel_radius,
            spread: ui.shadow_spread_scale,
            shadow: ui.shadow,
            material: Material::new(ui, accent, solid, blurred),
        };
        if let Some((old, pixels)) = &self.0
            && *old == key
            && pixels.width() == canvas.pixels.width()
            && pixels.height() == canvas.pixels.height()
        {
            canvas.pixels.data_mut().copy_from_slice(pixels.data());
            return;
        }
        self.0 = None;
        draw_material(canvas, rect, ui, key.material);
        self.0 = Some((key, canvas.pixels.clone()));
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
    draw_material(canvas, rect, ui, Material::new(ui, accent, solid, blurred));
}

fn draw_material(canvas: &mut Canvas<'_>, rect: Rect, ui: &UiPalette, material: Material) {
    if !rect.iter().all(|v| v.is_finite()) || rect[2] <= 0. || rect[3] <= 0. {
        return;
    }
    let card = canvas.local(rect);
    let radius = ui.panel_radius * canvas.scale;
    let Some(path) = rounded_path(card, radius) else {
        return;
    };
    shadow(canvas, card, radius, ui);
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
    fn flat_faces_preserve_gradient_rounding_on_clipped_edges() {
        let rect = [-6.25, -3.5, 57.5, 40.25];
        let path = rounded_path(rect, 12.5).unwrap();
        let draw = |paint: &Paint<'_>| {
            let mut pixels = tiny_skia::Pixmap::new(48, 32).unwrap();
            pixels.fill(Color::from_rgba8(93, 167, 72, 114));
            pixels.fill_path(&path, paint, FillRule::Winding, Transform::identity(), None);
            pixels
        };
        let [x, y, w, h] = rect;
        for rgba in [
            UiTheme::Paper.palette().panel,
            [0.071, 0.082, 0.114, 0.325],
            [0.143, 0.350, 0.960, 0.68],
            [0.984, 0.982, 0.976, 1.0],
        ] {
            let reference = Paint {
                shader: LinearGradient::new(
                    Point::from_xy(x, y),
                    Point::from_xy(x + w * 0.24, y + h),
                    [0., 0.54, 1.]
                        .map(|at| GradientStop::new(at, color(rgba)))
                        .to_vec(),
                    SpreadMode::Pad,
                    Transform::identity(),
                )
                .unwrap(),
                ..Default::default()
            };
            let actual = paint_gradient(rect, [rgba; 3]);
            assert!(draw(&actual).data() == draw(&reference).data(), "{rgba:?}");
        }
    }

    #[test]
    fn cached_card_tracks_material_geometry_and_clipping_without_retaining_content() {
        let labels = std::array::from_fn(|_| None);
        let mut cache = CardBackground::default();
        let mut ui = *UiTheme::Glass.palette();
        let mut accent = [0.4, 0.7, 0.8, 0.85];
        let card = [14.25, 11.5, 86.5, 47.];
        let mut bounds = [0., 0., 130., 80.];
        let mut scale = 1.;
        let mut solid = false;
        let mut blurred = true;
        for step in 0..11 {
            match step {
                1 => blurred = false,
                2 => solid = true,
                3 => accent[0] = 0.9,
                4 => ui.panel_radius = 4.,
                5 => ui.shadow[3] = 0.8,
                6 => ui.shadow_spread_scale = 1.5,
                7 => scale = 1.25,
                8 => bounds[0] = 27.,
                9 => bounds[3] = 46.,
                10 => bounds = [0., 0., 1024., 1024.],
                _ => {}
            }
            let mut expected = Canvas::new(bounds, scale, &labels).unwrap();
            surface(&mut expected, card, &ui, accent, solid, blurred);
            for _ in 0..2 {
                let mut actual = Canvas::new(bounds, scale, &labels).unwrap();
                cache.draw(&mut actual, card, &ui, accent, solid, blurred);
                assert!(
                    actual.pixels.data() == expected.pixels.data(),
                    "step {step}"
                );
                actual.pixels.fill(Color::BLACK);
            }
            assert_eq!(cache.0.is_some(), step != 10);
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
