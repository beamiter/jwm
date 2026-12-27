//! Camera-aligned Milky Way guide. Project anchor directions once per material
//! frame. Labels stay horizontal through roll, with no per-pixel catalogue scan.
use super::{WallpaperImageData, WallpaperMode, gl_material, wallpaper};
use crate::backend::compositor_common::{
    animated_wallpaper::CelestialRotation,
    deep_sky::{DEEP_SKY_TARGETS, galactic_to_world, locator_radius},
    panorama::PanoramaView,
    sky_catalog::{CONSTELLATIONS, FIELDS},
};
use crate::backend::compositor_font;
use glow::HasContext;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};

const TILE: [usize; 2] = [352, 48];
const COLUMNS: usize = 4;
const TILE_COUNT: usize = FIELDS.len() * 2 + CONSTELLATIONS.len();
const MAX_LABELS: usize = 24;
type Widths = [u16; TILE_COUNT];
const VERTEX: &str = include_str!("shaders/sky_labels.vert");
const FRAGMENT: &str = include_str!("shaders/sky_labels.frag");

// ICRS axes to Galactic X,Z,Y, as in prepare-astronomy-nebulae.py.
// Increasing right ascension is to the left with celestial north up.
fn world([x, y, z]: [f64; 3]) -> [f64; 3] {
    galactic_to_world([
        -0.054875560416 * x - 0.873437090235 * y - 0.483835015549 * z,
        -0.867666149019 * x - 0.198076373431 * y + 0.455983776175 * z,
        0.494109427876 * x - 0.444829629960 * y + 0.746982244497 * z,
    ])
}

fn equatorial([ra, dec]: [f64; 2]) -> [[f64; 3]; 3] {
    let (s, c) = ra.to_radians().sin_cos();
    let (d, h) = dec.to_radians().sin_cos();
    [
        world([s, -c, 0.]),
        world([-d * c, -d * s, h]),
        world([h * c, h * s, d]),
    ]
}

pub(super) fn constellation_view(index: usize, aspect: f32) -> Option<PanoramaView> {
    let &(_, _, _, anchor, mut aim, rank) = CONSTELLATIONS.get(index)?;
    // Tall canvases can crop out the name of a long figure such as
    // Hydra. Shift along the short RA arc towards its actual label.
    let weight = (1.0 - aspect / 1.35).clamp(0., 1.);
    let arc = (anchor[0] - aim[0] + 180.).rem_euclid(360.) - 180.;
    aim[0] += arc * f64::from(weight);
    aim[1] += (anchor[1] - aim[1]) * f64::from(weight);
    let axes = equatorial(aim);
    let mut view = PanoramaView::default();
    view.set_orientation(CelestialRotation::from_matrix(&std::array::from_fn(|i| {
        axes[i / 3][i % 3] as f32
    })));
    view.set_fov_degrees(match rank {
        1 => 50.,
        2 => 43.,
        _ => 35.,
    });
    Some(view)
}

fn rasterize(
    font: &str,
    widths: &OnceLock<Widths>,
    cancelled: &AtomicBool,
) -> Option<WallpaperImageData> {
    let (width, height) = (TILE[0] * COLUMNS, TILE[1] * TILE_COUNT.div_ceil(COLUMNS));
    let mut pixels = vec![0u8; width * height * 4];
    let mut spans = [0; TILE_COUNT];
    for (i, span) in spans.iter_mut().enumerate() {
        if cancelled.load(Ordering::Acquire) {
            return None;
        }
        let (text, px) = if i < FIELDS.len() {
            (FIELDS[i].3.to_owned(), 29.)
        } else if i < 2 * FIELDS.len() {
            let (_, name, _, code) = FIELDS[i - FIELDS.len()];
            (format!("{name} · {code}"), 28.)
        } else {
            (CONSTELLATIONS[i - FIELDS.len() * 2].1.to_uppercase(), 26.)
        };
        let (mut rgba, mut w, mut h) =
            compositor_font::render_ui_text_to_rgba(&text, font, px, [255; 4]);
        if w as usize > TILE[0] - 8 {
            let fit = px * (TILE[0] - 10) as f32 / w as f32;
            (rgba, w, h) = compositor_font::render_ui_text_to_rgba(&text, font, fit, [255; 4]);
        }
        let (w, h) = (w as usize, h as usize);
        if w == 0 || h == 0 || w > TILE[0] - 6 || h > TILE[1] - 4 {
            continue;
        }
        let x = i % COLUMNS * TILE[0] + (TILE[0] - w) / 2;
        let y = i / COLUMNS * TILE[1] + (TILE[1] - h) / 2;
        for row in 0..h {
            let dst = ((y + row) * width + x) * 4;
            pixels[dst..dst + w * 4].copy_from_slice(&rgba[row * w * 4..(row + 1) * w * 4]);
        }
        *span = w as u16;
    }
    widths.set(spans).ok()?;
    Some(WallpaperImageData {
        width: width as u32,
        height: height as u32,
        rgba: pixels.into(),
        mode: WallpaperMode::Stretch,
    })
}

#[derive(Clone, Copy)]
pub(super) struct Camera {
    pub view: PanoramaView,
    pub size: [f32; 2],
    pub focus: Option<u8>,
    pub blend: f32,
}

impl Camera {
    fn scale(self) -> f32 {
        (self.size[0].min(self.size[1]) / 1550.).clamp(0.62, 1.45)
    }

    fn layout(self, widths: &Widths) -> Vec<[f32; 4]> {
        let [w, h] = self.size;
        let size = self.size.map(f64::from);
        let scale = self.scale();
        let limit = ((w * h / (scale * scale * 225_000.)) as usize).clamp(10, MAX_LABELS);
        let mut labels: Vec<[f32; 4]> = Vec::with_capacity(limit);
        let mut occupied: Vec<[f32; 4]> = Vec::with_capacity(limit + FIELDS.len());
        let mut place = |tile: usize, x: f32, y: f32, alpha: f32, boxes: &mut Vec<[f32; 4]>| {
            if labels.len() >= limit || widths[tile] == 0 || alpha <= 0.01 {
                return;
            }
            let half = f32::from(widths[tile]) * scale * 0.5;
            let edge =
                (x.min(w - x) - half - 5.).min(y.min(h - y) - TILE[1] as f32 * scale * 0.5 - 4.);
            if edge <= 0.
                || boxes.iter().any(|&[cx, cy, rx, ry]| {
                    (cx - x).abs() < rx + half + 12. * scale && (cy - y).abs() < ry + 20. * scale
                })
            {
                return;
            }
            boxes.push([x, y, half + 14. * scale, 20. * scale]);
            labels.push([
                x.round(),
                y.round(),
                tile as f32,
                alpha * (edge / (40. * scale)).min(1.),
            ]);
        };
        if let Some(target) = self.focus {
            // The source credit uses the bottom edge, leave it completely free.
            if usize::from(target) < FIELDS.len() && h > 150. {
                place(
                    usize::from(target) + FIELDS.len(),
                    w * 0.5,
                    h - 70. * scale,
                    0.94 * self.blend,
                    &mut occupied,
                );
            }
            return labels;
        }
        let radius = locator_radius(self.view.fov_degrees(), size[1]) as f32;
        let Some(project) = self.view.projector(size) else {
            return labels;
        };
        static MARKERS: OnceLock<[[f64; 3]; FIELDS.len()]> = OnceLock::new();
        let directions = MARKERS
            .get_or_init(|| DEEP_SKY_TARGETS.map(|target| galactic_to_world(target.direction())));
        let markers = directions.map(&project);
        for [x, y] in markers.iter().flatten() {
            occupied.push([*x as f32, *y as f32, radius, radius]);
        }
        for (i, point) in markers.iter().enumerate() {
            let Some([x, y]) = point else { continue };
            if !(0.0..size[0]).contains(x) || !(0.0..size[1]).contains(y) {
                continue;
            }
            place(
                i,
                *x as f32,
                *y as f32 - radius - 30. * scale,
                0.95,
                &mut occupied,
            );
        }
        let zoom = ((self.view.fov_degrees() - 5.) / 12.).clamp(0., 1.);
        if zoom == 0. {
            return labels;
        }
        // Label coordinates are fixed in ICRS. Rotating a camera never
        // requires recomputing all of their spherical transforms.
        static ANCHORS: OnceLock<[[f64; 3]; CONSTELLATIONS.len()]> = OnceLock::new();
        let anchors = ANCHORS.get_or_init(|| CONSTELLATIONS.map(|row| equatorial(row.3)[2]));
        // A stable order avoids names swapping on every tiny camera rotation.
        // Major figures and real locator centres always take priority.
        for priority in 1..=3 {
            for (i, &(_, _, _, _, _, rank)) in CONSTELLATIONS.iter().enumerate() {
                if priority != rank {
                    continue;
                }
                let Some([x, y]) = project(anchors[i]) else {
                    continue;
                };
                let fade = if rank == 3 {
                    ((78. - self.view.fov_degrees()) / 30.).clamp(0., 1.)
                } else {
                    1.
                };
                place(
                    FIELDS.len() * 2 + i,
                    x as f32,
                    y as f32,
                    (0.90 - f32::from(rank) * 0.08) * zoom * fade,
                    &mut occupied,
                );
            }
        }
        labels
    }
}

pub(super) struct SkyLabels {
    pub font: String,
    pub pending: Option<wallpaper::DeferredWallpaperLoad>,
    pub texture: Option<glow::Texture>,
    widths: Arc<OnceLock<Widths>>,
}

impl SkyLabels {
    pub(super) fn request(font: &str) -> Self {
        let widths = Arc::new(OnceLock::new());
        let output = Arc::clone(&widths);
        let description = font.to_owned();
        Self {
            font: font.to_owned(),
            widths,
            texture: None,
            pending: Some(wallpaper::DeferredWallpaperLoad::new(move |cancelled| {
                rasterize(&description, &output, cancelled)
            })),
        }
    }

    pub(super) fn poll(&mut self, gl: &glow::Context) -> bool {
        let Some(load) = self.pending.as_ref() else {
            return false;
        };
        match load.try_recv() {
            Ok(data) => {
                self.pending = None;
                self.texture = gl_material::upload_wallpaper_texture(gl, &data).map(|v| v.0);
                self.texture.is_some()
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.pending = None;
                false
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => false,
        }
    }

    // Runs inside the current scissor and material cache. The vertex shader
    // needs only the existing empty VAO. The caller restores unit 0/program.
    pub(super) unsafe fn draw(
        &self,
        gl: &glow::Context,
        program: glow::Program,
        origin: [f32; 2],
        screen: (u32, u32),
        camera: Camera,
    ) {
        let (Some(atlas), Some(widths)) = (self.texture, self.widths.get()) else {
            return;
        };
        let labels = camera.layout(widths);
        if labels.is_empty() {
            return;
        }
        unsafe {
            with_premultiplied_blend(gl, || {
                gl.use_program(Some(program));
                gl.bind_texture(glow::TEXTURE_2D, Some(atlas));
                let loc = |name| gl.get_uniform_location(program, name);
                gl.uniform_1_i32(loc("atlas").as_ref(), 0);
                gl.uniform_1_i32(loc("field_count").as_ref(), FIELDS.len() as i32);
                gl.uniform_2_f32(loc("tile_size").as_ref(), TILE[0] as f32, TILE[1] as f32);
                gl.uniform_2_f32(loc("canvas_origin").as_ref(), origin[0], origin[1]);
                gl.uniform_2_f32(loc("screen").as_ref(), screen.0 as f32, screen.1 as f32);
                gl.uniform_1_f32(loc("scale").as_ref(), camera.scale());
                gl.uniform_4_f32_slice(loc("labels[0]").as_ref(), labels.as_flattened());
                gl.draw_arrays_instanced(glow::TRIANGLE_STRIP, 0, 4, labels.len() as i32);
            });
        }
    }
}

pub(super) unsafe fn with_premultiplied_blend(gl: &glow::Context, draw: impl FnOnce()) {
    unsafe {
        let blend = gl.is_enabled(glow::BLEND);
        let [src, dst, src_a, dst_a, eq, eq_a] = [
            glow::BLEND_SRC_RGB,
            glow::BLEND_DST_RGB,
            glow::BLEND_SRC_ALPHA,
            glow::BLEND_DST_ALPHA,
            glow::BLEND_EQUATION_RGB,
            glow::BLEND_EQUATION_ALPHA,
        ]
        .map(|key| gl.get_parameter_i32(key) as u32);
        gl.enable(glow::BLEND);
        gl.blend_equation(glow::FUNC_ADD);
        gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
        draw();
        gl.blend_equation_separate(eq, eq_a);
        gl.blend_func_separate(src, dst, src_a, dst_a);
        if !blend {
            gl.disable(glow::BLEND);
        }
    }
}

pub(super) unsafe fn program(gl: &glow::Context) -> Option<glow::Program> {
    unsafe {
        super::gl_shader_cache::create_or_load_program(gl, "celestial_sky_labels", VERTEX, FRAGMENT)
    }
    .map_err(|e| log::warn!("Milky Way labels unavailable: {e}"))
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atlas_matches_catalogue_order_and_observed_sky_directions() {
        let catalogue: Vec<serde_json::Value> = serde_json::from_str(include_str!(
            "../../../../assets/astronomy/deep-sky-catalog.json"
        ))
        .unwrap();
        assert_eq!(catalogue.len(), FIELDS.len());
        assert_eq!(FIELDS.len(), DEEP_SKY_TARGETS.len());
        for (index, field) in catalogue.iter().enumerate() {
            assert_eq!(field["id"], FIELDS[index].0);
            let axes = equatorial([
                field["ra_degrees"].as_f64().unwrap(),
                field["dec_degrees"].as_f64().unwrap(),
            ]);
            let target = DEEP_SKY_TARGETS[index];
            let (s, c) = field["north_left_degrees"]
                .as_f64()
                .unwrap()
                .to_radians()
                .sin_cos();
            let expected = [
                std::array::from_fn(|i| c * target.right[i] + s * target.up[i]),
                std::array::from_fn(|i| c * target.up[i] - s * target.right[i]),
                target.direction(),
            ];
            for (axis, world_axis) in axes.into_iter().zip(expected) {
                for (x, y) in axis.into_iter().zip(galactic_to_world(world_axis)) {
                    assert!((x - y).abs() < 1e-8, "{}", FIELDS[index].0);
                }
            }
        }
    }

    #[test]
    fn every_named_figure_has_room_on_landscape_portrait_and_spanned_canvases() {
        assert_eq!(CONSTELLATIONS.len(), 89); // Serpens has two anchors
        let widths = [110; TILE_COUNT];
        for size in [[480., 900.], [1080., 1920.], [1920., 1080.], [5120., 1440.]] {
            for (index, figure) in CONSTELLATIONS.iter().enumerate() {
                let camera = Camera {
                    view: constellation_view(index, size[0] / size[1]).unwrap(),
                    size,
                    focus: None,
                    blend: 0.,
                };
                let labels = camera.layout(&widths);
                assert!(labels.len() <= MAX_LABELS);
                assert!(
                    labels
                        .iter()
                        .any(|label| label[2] as usize == index + 2 * FIELDS.len()),
                    "{} {size:?}",
                    figure.0
                );
                for (i, &[x, y, _, a]) in labels.iter().enumerate() {
                    let scale = camera.scale();
                    assert!(x.min(size[0] - x) > 55. * scale && y.min(size[1] - y) > 24. * scale);
                    assert!(a > 0. && a <= 1.);
                    for other in &labels[..i] {
                        assert!(
                            (x - other[0]).abs() >= 110. * scale
                                || (y - other[1]).abs() >= 38. * scale
                        );
                    }
                }
            }
        }
        assert!(constellation_view(CONSTELLATIONS.len(), 1.).is_none());
    }

    #[test]
    fn cancelled_font_job_never_publishes_partial_metrics() {
        let widths = OnceLock::new();
        assert!(rasterize("Sans", &widths, &AtomicBool::new(true)).is_none());
        assert!(widths.get().is_none());
    }
}
