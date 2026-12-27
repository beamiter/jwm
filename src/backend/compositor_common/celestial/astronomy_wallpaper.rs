//! Astronomy is a wallpaper material, rendered below every client window.
use super::camera_motion::{LensMotion, ZoomMotion, lens_tilt};
use super::planet_map::PlanetMap;
use super::sky_kinetics::SkyKinetics;
use super::*;
use crate::backend::api::AstronomyDragEnd;
use crate::backend::compositor_common::animated_wallpaper::{
    AstronomyDraw, CelestialArcball, CelestialBody, CelestialRotation, CelestialView,
    POWER_QUERY_INTERVAL, WallpaperClock, astronomy_draw_plan, astronomy_frame_interval,
    celestial_assignments, lunar_phase_light, material_load_frame, presentation_offset,
    resolve_cloud_texture, resolve_deep_sky_texture, resolve_earth_night_texture,
    resolve_earth_texture, resolve_moon_detail_texture, resolve_moon_texture, resolve_sky_texture,
    sky_rotation, solar_direction, transform_direction, wall_clock_seconds,
};
use crate::backend::compositor_common::celestial_layout::{
    CelestialCanvas, resolve_celestial_canvases, update_clip_visibility,
};
use crate::backend::compositor_common::deep_sky::{
    DEEP_SKY_TARGETS, GALAXY_ENTRY_FOV, NebulaView, galactic_to_world, locator_radius,
    omitted_fields,
};
use crate::backend::compositor_common::panorama::{PanoramaDrag, PanoramaView, panorama_rotation};
use crate::backend::compositor_common::sky_catalog::{self, Destination};
use crate::backend::compositor_common::solar_system::BODY_POLAR_RATIOS;
use glow::HasContext;
use std::time::{Duration, Instant, SystemTime};

const VERTEX: &str = "#version 330 core\nvoid main(){vec2 p=vec2((gl_VertexID<<1)&2,gl_VertexID&2);gl_Position=vec4(p*2.0-1.0,0.0,1.0);}";
const FRAGMENT: &str = include_str!("shaders/animated_wallpaper.frag");
/// Pointer motion is coalesced independently of the low-power astronomy clock.
/// A stationary grab still uses the ordinary physical-light refresh cadence.
const DRAG_FRAME_INTERVAL: Duration = Duration::from_nanos(16_666_667);
const MIN_BODY_ZOOM: f64 = 0.35;
const MAX_BODY_ZOOM: f64 = 8.0;
const ZOOM_LOG_STEP: f64 = 0.15;

/// CPU picking and the shader share one generated observed-image catalogue.
fn galaxy_galactic_direction(world: [f64; 3]) -> [f64; 3] {
    [
        world[2],
        -0.3746065934 * world[0] + 0.9271838546 * world[1],
        -0.9271838546 * world[0] - 0.3746065934 * world[1],
    ]
}

fn galaxy_pick_target(
    shown: PanoramaView,
    point: [f64; 2],
    size: [f64; 2],
    locators: bool,
) -> Option<u8> {
    let q = galaxy_galactic_direction(shown.ray(point, size)?);
    let footprint = shown.angular_pixel_size(point, size)?;
    let radius = locator_radius(shown.fov_degrees(), size[1]) + 4.5;
    let mut nearest: Option<(u8, f64)> = None;
    for (index, target) in DEEP_SKY_TARGETS.iter().enumerate() {
        let direction = target.direction();
        if shown.project(galactic_to_world(direction), size).is_none() {
            continue;
        }
        if q.iter().zip(direction).map(|(a, b)| a * b).sum::<f64>() <= 0.0 {
            continue;
        }
        let distance2 = q
            .iter()
            .zip(direction)
            .map(|(a, b)| (a - b).powi(2))
            .sum::<f64>()
            / footprint.powi(2);
        // The source is rectangular, but the ray marcher clips its volume
        // to an ellipsoid. Keep blank corners out of the click target.
        let inside_image = target
            .image_uv(q)
            .is_some_and(|[u, v]| (u - 0.5).hypot(v - 0.5) <= 0.475);
        if (inside_image || (locators && distance2 <= radius * radius))
            && nearest.is_none_or(|(_, best)| distance2 < best)
        {
            nearest = Some((index as u8, distance2));
        }
    }
    nearest.map(|(index, _)| index)
}

fn galaxy_target_orientation(target: u8) -> Option<CelestialRotation> {
    let target = DEEP_SKY_TARGETS.get(usize::from(target))?;
    let axes = [target.right, target.up, target.direction()].map(galactic_to_world);
    let matrix = std::array::from_fn(|i| axes[i / 3][i % 3] as f32);
    Some(CelestialRotation::from_matrix(&matrix))
}

fn polar_ratio(body: CelestialBody) -> f32 {
    BODY_POLAR_RATIOS
        .get(body.shader_id() as usize)
        .copied()
        .unwrap_or(1.)
}

/// Length of the visible surface point in equatorial radii. Match the
/// orthographic shader using the *presented* pole, including axis roll. A
/// tilted spheroid can be shorter than its equatorial radius at the pointer.
fn surface_radius(body: CelestialBody, basis: Option<&[f32; 9]>, [x, y]: [f64; 2]) -> Option<f64> {
    let xy = x * x + y * y;
    if xy > 1. || !xy.is_finite() || body == CelestialBody::Galaxy {
        return None;
    }
    let ratio = f64::from(polar_ratio(body));
    let Some(m) = basis.filter(|_| ratio < 1.) else {
        return Some(1.);
    };
    // Solve x² + y² + z² + f (h + v z)² = 1 for the near surface.
    let f = ratio.recip().powi(2) - 1.;
    let h = x * f64::from(m[1]) + y * f64::from(m[4]);
    let v = f64::from(m[7]);
    let a = 1. + f * v * v;
    let remaining = 1. - xy - f * h * h / a;
    (remaining >= 0.).then(|| {
        let z = (remaining / a).sqrt() - f * h * v / a;
        (xy + z * z).sqrt()
    })
}

/// Logarithmic wheel motion is reversible and independent of event grouping.
/// Requested, admitted and actually presented scales are deliberately separate:
/// a fast wheel burst must not change hit testing before its pixels are visible.
#[derive(Clone, Copy, Default)]
struct AstronomyZoom {
    requested_log: f64,
    admitted_log: f64,
    motion: Option<ZoomMotion>,
    // Cursor in units of the unzoomed surface point’s radius, +Y up.
    anchor: Option<[f64; 2]>,
    presented: Option<f32>,
}

impl AstronomyZoom {
    fn request(&mut self, steps: f64) -> bool {
        if !steps.is_finite() || steps == 0.0 {
            return false;
        }
        let next = (self.requested_log + steps.clamp(-32.0, 32.0) * ZOOM_LOG_STEP)
            .clamp(MIN_BODY_ZOOM.ln(), MAX_BODY_ZOOM.ln());
        if next == self.requested_log {
            return false;
        }
        self.requested_log = next;
        true
    }

    fn ease(&mut self, now: Instant) {
        let target = self.requested_log.exp() as f32;
        if self.motion.is_some_and(|motion| motion.to == target)
            || (self.motion.is_none() && self.requested_log == self.admitted_log)
        {
            return;
        }
        self.motion = Some(ZoomMotion::retarget(self.motion, self.scale(), target, now));
    }

    fn sample(&mut self, now: Option<Instant>) {
        if let (Some(motion), Some(now)) = (self.motion, now)
            && !motion.finished(now)
        {
            self.admitted_log = motion.sample(now).0;
        } else {
            self.admit();
        }
    }

    fn sample_at_cursor(&mut self, now: Option<Instant>, offset: &mut Option<CelestialRotation>) {
        let start = self.scale();
        let anchor = self.anchor;
        self.sample(now);
        let end = self.scale();
        if start == end {
            return;
        }
        let Some([x, y]) = anchor else { return };
        // Undo the change in surface normal under the pointer in the same
        // camera frame as dragging. Preserve the body's own spin and UTC.
        // Near the limb continue smoothly towards the horizon: solving asin
        // all the way to 1 gives unbounded angular velocity on a pullback.
        let angle = |zoom: f32| {
            let r = x.hypot(y) / f64::from(zoom);
            const EDGE: f64 = 0.94;
            if r <= EDGE {
                r.asin()
            } else {
                let tail = EDGE.acos();
                let slope = (1. - EDGE * EDGE).sqrt();
                std::f64::consts::FRAC_PI_2 - tail / (1. + (r - EDGE) / (tail * slope))
            }
        };
        if let Some(turn) = CelestialRotation::axis_angle([-y, x, 0.], angle(start) - angle(end)) {
            *offset = Some(offset.unwrap_or_default().compose(turn));
        }
    }

    fn admit(&mut self) {
        self.anchor = None;
        self.motion = None;
        self.admitted_log = self.requested_log;
    }

    fn scale(&self) -> f32 {
        self.admitted_log.exp() as f32
    }

    fn presented_scale(&self) -> f32 {
        self.presented.unwrap_or(1.0)
    }
}

struct AstronomyDrag {
    group: String,
    body: CelestialBody,
    canvas: AstronomyDraw,
    arcball: CelestialArcball,
    motion_pending: bool,
    orientation: CelestialRotation,
    pending_point: [f64; 2],
    pending_before_begin: bool,
    zoom_before_begin: AstronomyZoom,
    reset_before_begin: bool,
}

/// Close-up surfaces are optional and independent from the required startup
/// textures. A missing, oversized or failed detail image never hides a globe.
#[derive(Default)]
struct AstronomyDetail {
    pending: Option<wallpaper::DeferredWallpaperLoad>,
    texture: Option<glow::Texture>,
    attempted: bool,
}

/// Extra travel uses the original grip and lens. Wheel zoom cancels that
/// angular path without dropping the lateral return to the optical axis.
struct SkyGlide {
    kinetics: SkyKinetics,
    path: Option<(PanoramaDrag, [f64; 2])>,
}

struct AstronomySkyDrag {
    kinetics: Option<SkyKinetics>,
    observer: [f32; 2],
    glide_before_begin: Option<SkyGlide>,
    group: String,
    canvas: AstronomyDraw,
    gesture: PanoramaDrag,
    orientation: CelestialRotation,
    pending_point: [f64; 2],
    pending_before_begin: bool,
    view_before_begin: PanoramaView,
    requested_before_begin: Option<PanoramaView>,
    reset_before_begin: bool,
    origin: [f64; 2],
    moved: bool,
    motion_pending: bool,
    candidate: Option<u8>,
    nebula_start: Option<NebulaView>,
    nebula_before_begin: Option<NebulaNavigation>,
}

#[derive(Clone, Copy)]
struct GalaxyFlight {
    overview: PanoramaView,
    closeup: PanoramaView,
    log_tangents: [f64; 2],
    offset: [f64; 2],
    centred: CelestialRotation,
    started: Instant,
    paused_at: Option<Instant>,
    exiting: bool,
    start_phase: f64,
    phase: f64,
}

impl GalaxyFlight {
    const RETURN_SECONDS: f64 = 0.9;

    fn new(overview: PanoramaView, closeup: PanoramaView, started: Instant, exiting: bool) -> Self {
        let tangents =
            [overview, closeup].map(|v| (f64::from(v.fov_degrees()).to_radians() * 0.5).tan());
        // Resolve the off-axis target once, in canvas half-heights. Removing
        // this tilt isolates roll about the target, even on a wide panorama.
        let local = overview
            .orientation()
            .inverse()
            .compose(closeup.orientation())
            .matrix();
        let depth = f64::from(local[8]) * tangents[0];
        let offset = if depth > 0.0 {
            [f64::from(local[6]) / depth, f64::from(local[7]) / depth]
        } else {
            [0.0; 2]
        };
        let centred = overview
            .orientation()
            .compose(lens_tilt(offset, tangents[0]));
        let phase = if exiting { 1.0 } else { 0.0 };
        Self {
            overview,
            closeup,
            log_tangents: tangents.map(f64::ln),
            offset,
            centred,
            started,
            paused_at: None,
            exiting,
            start_phase: phase,
            phase,
        }
    }

    fn reverse(&mut self, now: Instant) {
        // Use the last sampled phase, not elapsed time since the last frame.
        // Even repeated reversals retrace one path without fitting new poses.
        self.start_phase = self.phase;
        self.started = now;
        self.exiting = !self.exiting;
    }

    fn sample(&mut self, now: Instant) -> (PanoramaView, f32) {
        let elapsed = now.saturating_duration_since(self.started).as_secs_f64();
        let duration = if self.exiting {
            -Self::RETURN_SECONDS
        } else {
            super::tour::FIELD_APPROACH.as_secs_f64()
        };
        self.phase = self.start_phase + elapsed / duration;
        // Round within one clock tick so a reversal ending at the deadline
        // does not schedule an extra identical frame.
        if self.phase <= 1e-9 {
            self.phase = 0.0;
            return (self.overview, 0.0);
        }
        if self.phase >= 1.0 - 1e-9 {
            self.phase = 1.0;
            return (self.closeup, 1.0);
        }
        // Logarithmic perspective magnification keeps the zoom rate consistent
        // from a wide panorama down to an arcminute field. Once the volume
        // starts fading in, hold the exact catalogue pose for the whole fade.
        let ease = |t: f64| t * t * (3.0 - 2.0 * t);
        let [wide, narrow] = self.log_tangents;
        let tangent = (wide + (narrow - wide) * ease(self.phase)).exp();
        let mut view = self.closeup;
        view.set_fov_degrees((2.0 * tangent.atan()).to_degrees() as f32);
        if self.phase >= 0.4 {
            return (view, ease((self.phase - 0.4) / 0.6) as f32);
        }
        let pan = ease(self.phase / 0.4);
        let tilt = lens_tilt(self.offset, tangent * (1.0 - pan));
        view.set_orientation(
            self.centred
                .interpolate(self.closeup.orientation(), pan)
                .compose(tilt.inverse()),
        );
        (view, 0.0)
    }
}

#[derive(Clone, Copy)]
struct OverviewPullback {
    target: PanoramaView,
    anchor: [f64; 2],
    started: Instant,
}

#[derive(Clone, Copy, Default)]
struct NebulaNavigation {
    lens: Option<LensMotion>,
    after_return: Option<OverviewPullback>,
    // Signed remainder belongs to the wheel gesture, which can outlive
    // either flight endpoint. A stale remainder never schedules a frame.
    turn_remaining: Option<(f64, Instant)>,
    view: NebulaView,
    presented: Option<NebulaView>,
    flight: Option<GalaxyFlight>,
    blend: f32,
    field_fov: f32,
    fitted_distance: f32,
    dolly: Option<ZoomMotion>,
}

impl NebulaNavigation {
    fn consume_turn(&mut self, steps: f64, now: Instant) -> f64 {
        let Some((remaining, last)) = self.turn_remaining.take() else {
            return steps;
        };
        if now.saturating_duration_since(last) >= ZoomMotion::DURATION
            || steps.signum() != remaining.signum()
        {
            return steps;
        }
        if steps.abs() < remaining.abs() {
            self.turn_remaining = Some((remaining - steps, now));
            return 0.0;
        }
        steps - remaining
    }

    fn animated(&self) -> bool {
        self.lens.is_some()
            || self.dolly.is_some()
            || self.flight.is_some_and(|flight| flight.paused_at.is_none())
    }

    fn projected_view(&self, sky: PanoramaView) -> NebulaView {
        let mut camera = self.view;
        if self.flight.is_some() {
            let magnification = (sky.fov_degrees() * 0.5).to_radians().tan()
                / (self.field_fov * 0.5).to_radians().tan();
            // Keep the approaching volume at catalogue scale while the
            // overview dominates. Ease surplus inward wheel travel into the
            // second half of the fade, retracing it exactly on reversal.
            // An already distant camera must never push in on the way out.
            if camera.distance < self.fitted_distance {
                let t = (self.blend * 2.0 - 1.0).max(0.0);
                let weight = t * t * (3.0 - 2.0 * t);
                camera.distance =
                    self.fitted_distance * (camera.distance / self.fitted_distance).powf(weight);
            }
            camera.distance = 0.5 + (camera.distance - 0.5) * magnification;
        }
        camera
    }

    fn zoom_target(&self) -> NebulaView {
        let mut target = self.view;
        target.distance = self.dolly.map_or(target.distance, |dolly| dolly.to);
        target
    }

    fn request_zoom(&mut self, steps: f64, now: Instant) -> bool {
        let mut target = self.zoom_target();
        if !target.zoom(steps) {
            return false;
        }
        self.dolly = Some(ZoomMotion::retarget(
            self.dolly,
            self.view.distance,
            target.distance,
            now,
        ));
        true
    }

    fn pause(&mut self, now: Instant) {
        self.dolly = None;
        if let Some(flight) = &mut self.flight {
            flight.paused_at = Some(now.max(flight.started));
        }
    }

    fn resume(&mut self, now: Instant) {
        if let Some(flight) = &mut self.flight
            && let Some(paused) = flight.paused_at.take()
        {
            flight.started += now.saturating_duration_since(paused);
        }
    }

    /// True means the reverse flight reached the saved overview. The caller
    /// then restores its tour offset and retires the focused navigation state.
    fn advance(&mut self, now: Instant, panorama: &mut PanoramaView) -> bool {
        if let Some(dolly) = self.dolly {
            if dolly.finished(now) {
                self.view.distance = dolly.to;
                self.dolly = None;
            } else {
                self.view.distance = dolly.sample(now).0.exp() as f32;
            }
        }
        let Some(flight) = self.flight.as_mut() else {
            return false;
        };
        if flight.paused_at.is_some() {
            return false;
        }
        (*panorama, self.blend) = flight.sample(now);
        let returned = flight.exiting && flight.phase == 0.0;
        if returned && let Some(pullback) = &mut self.after_return {
            // Continue from the actual arrival, even when a slow frame skips
            // the transition. Never start before the last wheel event.
            let arrival = flight.started
                + Duration::from_secs_f64(flight.start_phase * GalaxyFlight::RETURN_SECONDS);
            pullback.started = pullback.started.max(arrival);
        }
        if returned || (!flight.exiting && flight.phase == 1.0) {
            self.flight = None;
        }
        returned
    }
}

struct AstronomyRelease {
    /// Continue showing this exact frame until both the release offset and a
    /// fresh physical-time sample are admitted together by update_clock().
    presented: [f32; 9],
    offset: CelestialRotation,
}

/// X11 positions identify framebuffer pixels. Use the same pixel center and
/// bottom-left coordinates as gl_FragCoord, retaining the captured canvas when
/// the pointer crosses a monitor boundary during an active grab.
fn canvas_pointer(
    canvas: &AstronomyDraw,
    root: [f64; 2],
    screen_height: u32,
) -> Option<([f64; 2], [f64; 2])> {
    if !root.iter().all(|component| component.is_finite()) {
        return None;
    }
    let pixel = [root[0] + 0.5, f64::from(screen_height) - root[1] - 0.5];
    let radius = f64::from(canvas.radius.max(1.0));
    let point = std::array::from_fn(|axis| {
        (pixel[axis] - f64::from(canvas.origin[axis]) - f64::from(canvas.size[axis]) * 0.5) / radius
    });
    point
        .iter()
        .all(|component| component.is_finite())
        .then_some((pixel, point))
}

fn panorama_pointer(
    canvas: &AstronomyDraw,
    root: [f64; 2],
    screen_height: u32,
) -> Option<[f64; 2]> {
    let (pixel, _) = canvas_pointer(canvas, root, screen_height)?;
    Some(std::array::from_fn(|axis| {
        pixel[axis] - f64::from(canvas.origin[axis])
    }))
}

fn decode_astronomy_sky(
    path: &str,
    max_edge: u32,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<WallpaperImageData> {
    decode_celestial_map(path, max_edge, 4096, cancelled)
}

fn open_celestial_map(
    path: &str,
    source_edge: u32,
    max_bytes: u64,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<image::DynamicImage> {
    use std::sync::atomic::Ordering;
    if cancelled.load(Ordering::Acquire) {
        return None;
    }
    let img = match crate::backend::compositor_common::image_source::open_regular_image_bounded(
        path,
        source_edge,
        source_edge / 2,
        max_bytes,
    ) {
        Ok(img) => img,
        Err(error) => {
            log::warn!("astronomy wallpaper: optional catalogue/surface unavailable: {error}");
            return None;
        }
    };
    // A few NASA cylindrical maps retain the duplicated endpoint column/row
    // (Cassini PIA07782 is 3601×1801). Normalize that one-pixel boundary without
    // admitting arbitrary non-equirectangular photographs as planetary maps.
    let exact = img.width() == img.height().saturating_mul(2);
    let boundary_sample =
        img.width() >= 1024 && img.width().abs_diff(img.height().saturating_mul(2)) == 1;
    if cancelled.load(Ordering::Acquire) || (!exact && !boundary_sample) {
        return None;
    }
    Some(img)
}

/// One worker owns both the colour map and the optional topography. This
/// preserves the existing atomic swap of base/detail textures on full frames.
fn load_moon_map(path: String, edge: u32, configured: &str) -> wallpaper::DeferredWallpaperLoad {
    let catalogue = configured.is_empty();
    wallpaper::DeferredWallpaperLoad::new(move |cancelled| {
        decode_moon_map(&path, edge, catalogue, cancelled)
    })
}

pub(super) fn terrain_grid(
    surface: &std::path::Path,
    name: &str,
    size: (u32, u32),
) -> Option<image::GrayImage> {
    use crate::backend::compositor_common::image_source;
    // An XDG user map may override just the colour image. Only accept its
    // sibling, never a different installation's topography.
    let path = surface.with_file_name(name);
    let image::DynamicImage::ImageLuma8(grid) =
        image_source::open_regular_image_bounded(path, size.0, size.1, 8 * 1024 * 1024).ok()?
    else {
        return None;
    };
    (grid.dimensions() == size && !grid.as_raw().contains(&255)).then_some(grid)
}

fn decode_moon_map(
    path: &str,
    edge: u32,
    catalogue: bool,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<WallpaperImageData> {
    use crate::backend::compositor_common::image_source;
    use std::sync::atomic::Ordering;
    if cancelled.load(Ordering::Acquire) || edge < 2 {
        return None;
    }
    // A user-owned base image can also win the detail lookup. Give only
    // the named 8K catalogue JPEG the larger decode budget.
    let surface = std::path::Path::new(path);
    let mut map = if catalogue && surface.ends_with("moon-nasa-lroc-8k.jpg") {
        let img = image_source::open_lroc_detail(surface).ok()?;
        if cancelled.load(Ordering::Acquire) {
            return None;
        }
        // Downsample to the GPU limit without creating an 8K float work buffer.
        let width = img.width().min(edge) & !1;
        let img = if width < img.width() {
            img.thumbnail_exact(width, width / 2)
        } else {
            img
        };
        if cancelled.load(Ordering::Acquire) {
            return None;
        }
        WallpaperImageData {
            width,
            height: width / 2,
            rgba: img.into_rgba8().into_raw().into(),
            mode: WallpaperMode::Stretch,
        }
    } else {
        decode_celestial_map(path, edge, 8192, cancelled)?
    };
    if cancelled.load(Ordering::Acquire) {
        return None;
    }
    let elevation = if catalogue {
        terrain_grid(surface, "moon-nasa-lola.png", (4096, 2048))
    } else {
        None
    };
    // Alpha is height data, never transparency. Custom images can have
    // arbitrary alpha, so explicitly mark every unsupported sample flat.
    let pixels = std::sync::Arc::get_mut(&mut map.rgba)?;
    if let Some(grid) = elevation {
        pack_moon_relief(pixels, map.width, &grid, cancelled)?;
    } else {
        for a in pixels.iter_mut().skip(3).step_by(4) {
            *a = 255;
        }
    }
    (!cancelled.load(Ordering::Acquire)).then_some(map)
}

/// Bilinear sampling at texel centres is an exact 2 × 2 box for the 2K base.
/// Wrap longitude and clamp latitude. Filter directly into the colour texture,
/// with no 4K/8K staging texture or RGBA32F resampling buffer.
fn pack_moon_relief(
    rgba: &mut [u8],
    width: u32,
    grid: &image::GrayImage,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<()> {
    let stride = grid.width() as usize;
    let scale = grid.width() as f64 / f64::from(width);
    let sample = |index: usize| (index as f64 + 0.5) * scale - 0.5;
    let columns: Vec<_> = (0..width as usize)
        .map(|x| {
            let u = sample(x);
            let left = (u.floor() as isize).rem_euclid(stride as isize) as usize;
            (left, (left + 1) % stride, (u - u.floor()) as f32)
        })
        .collect();
    let last = grid.height() as usize - 1;
    for (y, row) in rgba.chunks_exact_mut(width as usize * 4).enumerate() {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        let v = sample(y).clamp(0., last as f64);
        let top = v as usize;
        let bottom = (top + 1).min(last);
        let fy = (v - top as f64) as f32;
        let rows = |i| &grid.as_raw()[i * stride..(i + 1) * stride];
        let (a, b) = (rows(top), rows(bottom));
        for (pixel, &(left, right, fx)) in row.chunks_exact_mut(4).zip(&columns) {
            let lerp = |row: &[u8]| f32::from(row[left]) * (1. - fx) + f32::from(row[right]) * fx;
            pixel[3] = (lerp(a) * (1. - fy) + lerp(b) * fy).round() as u8;
        }
    }
    Some(())
}

fn decode_celestial_map(
    path: &str,
    max_edge: u32,
    source_edge: u32,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<WallpaperImageData> {
    decode_map_with_source_size(path, max_edge, source_edge, cancelled).map(|(map, _)| map)
}

/// Keep the source dimensions for matching terrain before resizing maps
/// with a duplicated endpoint or reducing them to the driver's texture limit.
pub(super) fn decode_map_with_source_size(
    path: &str,
    max_edge: u32,
    source_edge: u32,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<(WallpaperImageData, (u32, u32))> {
    use std::sync::atomic::Ordering;
    let img = open_celestial_map(path, source_edge, 128 * 1024 * 1024, cancelled)?;
    let source_size = (img.width(), img.height());
    let edge = if max_edge == 0 {
        4096
    } else {
        max_edge.min(source_edge) & !1
    };
    if edge == 0 {
        return None;
    }
    let width = img.width().min(edge) & !1;
    if width == 0 {
        return None;
    }
    let img = if img.width() != width || img.height() != width / 2 {
        // These are independent data channels. Inverse constellation intensity
        // is not opacity: preserve its RGB even where alpha is zero. image's
        // resampler filters channels independently and does not premultiply.
        img.resize_exact(width, width / 2, image::imageops::FilterType::Lanczos3)
    } else {
        img
    };
    if cancelled.load(Ordering::Acquire) {
        return None;
    }
    let rgba = img.into_rgba8();
    Some((
        WallpaperImageData {
            width: rgba.width(),
            height: rgba.height(),
            rgba: rgba.into_raw().into(),
            mode: WallpaperMode::Stretch,
        },
        source_size,
    ))
}

/// Pack independent Earth masks into the existing cloud sampler. Red is cloud
/// density, alpha is inverse night radiance so opaque legacy clouds add no light.
/// Resize the two maps separately: this alpha is data, never opacity.
fn decode_earth_layers(
    cloud: Option<&str>,
    night: Option<&str>,
    width: u32,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<WallpaperImageData> {
    use std::sync::atomic::Ordering;
    let width = width.clamp(2, 2048) & !1;
    let height = width / 2;
    let load = |path: Option<&str>| {
        let img = open_celestial_map(path?, 4096, 64 * 1024 * 1024, cancelled)?;
        let img = if img.width() == width && img.height() == height {
            img
        } else {
            img.resize_exact(width, height, image::imageops::FilterType::Lanczos3)
        };
        (!cancelled.load(Ordering::Acquire)).then_some(img)
    };
    let clouds = load(cloud);
    let lights = load(night);
    if cancelled.load(Ordering::Acquire) || (clouds.is_none() && lights.is_none()) {
        return None;
    }
    let have_clouds = clouds.is_some();
    let mut rgba = clouds.map_or_else(
        || image::RgbaImage::new(width, height),
        image::DynamicImage::into_rgba8,
    );
    let lights = lights.map(image::DynamicImage::into_luma8);
    // Reuse the cloud sampler's G/B channels for east/south differences
    // in coverage. Read only R while writing the other channels in place.
    // Truncation towards zero keeps opposite slopes symmetric, with 128
    // for flat and G=0 reserved for the night-only fallback.
    let slope = |a: u8, b: u8| (128 + (i16::from(a) - i16::from(b)) / 2) as u8;
    let pixels: &mut [u8] = rgba.as_mut();
    let stride = width as usize * 4;
    for y in 0..height as usize {
        if cancelled.load(Ordering::Acquire) {
            return None;
        }
        let start = y * stride;
        let north = start.saturating_sub(stride);
        let south = (start + stride).min(pixels.len() - stride);
        for x in (0..stride).step_by(4) {
            let i = start + x;
            if have_clouds {
                let west = if x == 0 { i + stride - 4 } else { i - 4 };
                let east = if x + 4 == stride { start } else { i + 4 };
                pixels[i + 1] = slope(pixels[east], pixels[west]);
                pixels[i + 2] = slope(pixels[south + x], pixels[north + x]);
            }
            pixels[i + 3] = 255 - lights.as_ref().map_or(0, |map| map.as_raw()[i / 4]);
        }
    }
    Some(WallpaperImageData {
        width,
        height,
        rgba: rgba.into_raw().into(),
        mode: WallpaperMode::Stretch,
    })
}

fn configured_views(behavior: &crate::config::BehaviorConfig) -> (CelestialView, CelestialView) {
    (
        CelestialView {
            rotating: behavior.wallpaper_earth_view == "rotating",
            latitude: behavior.wallpaper_earth_latitude,
            longitude: behavior.wallpaper_earth_longitude,
            roll: behavior.wallpaper_earth_roll,
            axis: behavior.wallpaper_earth_rotation_axis,
        },
        CelestialView {
            rotating: behavior.wallpaper_moon_view == "rotating",
            latitude: behavior.wallpaper_moon_latitude,
            longitude: behavior.wallpaper_moon_longitude,
            roll: behavior.wallpaper_moon_roll,
            axis: behavior.wallpaper_moon_rotation_axis,
        },
    )
}

/// Uniform locations belong to one successfully linked program. Keeping them
/// with its handle prevents stale locations from surviving program recreation.
struct AstronomyProgram {
    label_program: Option<glow::Program>,
    hide_figures: Option<glow::UniformLocation>,
    omitted_fields: Option<glow::UniformLocation>,
    sky_observer: Option<glow::UniformLocation>,
    nebula_observer: Option<glow::UniformLocation>,
    motion: sky_motion::Program,
    program: glow::Program,
    sun_direction: Option<glow::UniformLocation>,
    view_to_body: Option<glow::UniformLocation>,
    earth_map: Option<glow::UniformLocation>,
    moon_material: Option<glow::UniformLocation>,
    cloud_map: Option<glow::UniformLocation>,
    clouds_enabled: Option<glow::UniformLocation>,
    sky_map: Option<glow::UniformLocation>,
    sky_enabled: Option<glow::UniformLocation>,
    sky_rotation: Option<glow::UniformLocation>,
    panorama_enabled: Option<glow::UniformLocation>,
    panorama_view: Option<glow::UniformLocation>,
    panorama_fov: Option<glow::UniformLocation>,
    canvas_origin: Option<glow::UniformLocation>,
    resolution: Option<glow::UniformLocation>,
    sphere_radius: Option<glow::UniformLocation>,
    surface_detail: Option<glow::UniformLocation>,
    celestial_body: Option<glow::UniformLocation>,
    surface_mapped: Option<glow::UniformLocation>,
    cosmic_scientific: Option<glow::UniformLocation>,
    cosmic_focus_target: Option<glow::UniformLocation>,
    mars_height_map: Option<glow::UniformLocation>,
    mars_height_enabled: Option<glow::UniformLocation>,
    deep_sky_map: Option<glow::UniformLocation>,
    deep_sky_mapped: Option<glow::UniformLocation>,
    nebula_orbit: Option<glow::UniformLocation>,
    nebula_distance: Option<glow::UniformLocation>,
    nebula_blend: Option<glow::UniformLocation>,
    deep_sky_locator_radius: Option<glow::UniformLocation>,
}

impl AstronomyProgram {
    unsafe fn new(gl: &glow::Context, program: glow::Program, catalogue: bool) -> Self {
        unsafe {
            Self {
                program,
                label_program: if catalogue {
                    sky_labels::program(gl)
                } else {
                    None
                },
                hide_figures: gl.get_uniform_location(program, "hide_figures"),
                omitted_fields: gl.get_uniform_location(program, "omitted_fields"),
                sky_observer: gl.get_uniform_location(program, "sky_observer"),
                nebula_observer: gl.get_uniform_location(program, "nebula_observer"),
                motion: sky_motion::Program::new(gl, program),
                sun_direction: gl.get_uniform_location(program, "sun_direction"),
                view_to_body: gl.get_uniform_location(program, "view_to_body"),
                earth_map: gl.get_uniform_location(program, "earth_map"),
                moon_material: gl.get_uniform_location(program, "moon_material"),
                cloud_map: gl.get_uniform_location(program, "cloud_map"),
                clouds_enabled: gl.get_uniform_location(program, "clouds_enabled"),
                sky_map: gl.get_uniform_location(program, "sky_map"),
                sky_enabled: gl.get_uniform_location(program, "sky_enabled"),
                sky_rotation: gl.get_uniform_location(program, "sky_rotation"),
                panorama_enabled: gl.get_uniform_location(program, "panorama_enabled"),
                panorama_view: gl.get_uniform_location(program, "panorama_view"),
                panorama_fov: gl.get_uniform_location(program, "panorama_fov"),
                canvas_origin: gl.get_uniform_location(program, "canvas_origin"),
                resolution: gl.get_uniform_location(program, "resolution"),
                sphere_radius: gl.get_uniform_location(program, "sphere_radius"),
                surface_detail: gl.get_uniform_location(program, "surface_detail"),
                celestial_body: gl.get_uniform_location(program, "celestial_body"),
                surface_mapped: gl.get_uniform_location(program, "surface_mapped"),
                cosmic_scientific: gl.get_uniform_location(program, "cosmic_scientific"),
                cosmic_focus_target: gl.get_uniform_location(program, "cosmic_focus_target"),
                mars_height_map: gl.get_uniform_location(program, "mars_height_map"),
                mars_height_enabled: gl.get_uniform_location(program, "mars_height_enabled"),
                deep_sky_map: gl.get_uniform_location(program, "deep_sky_map"),
                deep_sky_mapped: gl.get_uniform_location(program, "deep_sky_mapped"),
                nebula_orbit: gl.get_uniform_location(program, "nebula_orbit"),
                nebula_distance: gl.get_uniform_location(program, "nebula_distance"),
                nebula_blend: gl.get_uniform_location(program, "nebula_blend"),
                deep_sky_locator_radius: gl
                    .get_uniform_location(program, "deep_sky_locator_radius"),
            }
        }
    }
}

/// Compile only programs used by visible canvases. Slot zero is also
/// the fallback for drivers that reject a constant-input globe shader.
#[derive(Default)]
struct AstronomyPrograms {
    slots: [Option<Box<AstronomyProgram>>; 3],
    fallback: [bool; 3],
}

impl AstronomyPrograms {
    fn slot(&self, body: CelestialBody) -> usize {
        let index = match body {
            CelestialBody::Earth => 1,
            CelestialBody::Moon => 2,
            _ => 0,
        };
        if self.fallback[index] { 0 } else { index }
    }

    fn source(globe: Option<CelestialBody>) -> String {
        let mut source =
            crate::backend::compositor_common::panorama::cosmic_shader_source(FRAGMENT);
        if let Some(body) = globe {
            let after_version = source.find('\n').expect("GLSL version line") + 1;
            source.insert_str(
                after_version,
                &format!("#define JWM_GLOBE {}\n", body.shader_id() + 1),
            );
        }
        source
    }

    unsafe fn ensure(&mut self, gl: &glow::Context, body: CelestialBody) -> Result<(), String> {
        let mut index = self.slot(body);
        while self.slots[index].is_none() {
            let source = Self::source((index != 0).then_some(body));
            match unsafe { gl_material::create_program(gl, VERTEX, &source) } {
                Ok(program) => {
                    self.slots[index] = Some(Box::new(unsafe {
                        AstronomyProgram::new(gl, program, index == 0)
                    }));
                }
                Err(error) if index != 0 => {
                    log::warn!(
                        "astronomy wallpaper: using catalogue program for {body:?} after shader failure: {error}"
                    );
                    self.fallback[index] = true;
                    index = 0;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn software(&self) -> bool {
        self.slots.iter().flatten().any(|p| p.motion.software)
    }

    unsafe fn cleanup(&mut self, gl: &glow::Context) {
        for p in std::mem::take(self).slots.into_iter().flatten() {
            unsafe {
                if let Some(labels) = p.label_program {
                    gl.delete_program(labels);
                }
                gl.delete_program(p.program);
            }
        }
    }
}

/// Only navigation is duplicated per scene group. Large decoded maps, textures,
/// the frame cache and the wallpaper worker remain shared across all outputs.
#[derive(Default)]
struct AstronomyNavigation {
    reset_requested: bool,
    earth_offset: Option<CelestialRotation>,
    moon_offset: Option<CelestialRotation>,
    earth_release: Option<AstronomyRelease>,
    moon_release: Option<AstronomyRelease>,
    earth_zoom: AstronomyZoom,
    moon_zoom: AstronomyZoom,
    presented_earth: Option<[f32; 9]>,
    presented_moon: Option<[f32; 9]>,
    panorama: PanoramaView,
    requested_panorama: Option<PanoramaView>,
    sky_offset: CelestialRotation,
    sky_release: Option<AstronomyRelease>,
    glide: Option<SkyGlide>,
    presented_observer: [f32; 2],
    presented_sky: Option<PanoramaView>,
    galaxy_overview: Option<PanoramaView>,
    galaxy_focus: Option<u8>,
    nebula: NebulaNavigation,
}

impl AstronomyNavigation {
    fn exchange(&mut self, wallpaper: &mut AstronomyWallpaper) {
        std::mem::swap(&mut self.reset_requested, &mut wallpaper.reset_requested);
        std::mem::swap(&mut self.earth_offset, &mut wallpaper.earth_offset);
        std::mem::swap(&mut self.moon_offset, &mut wallpaper.moon_offset);
        std::mem::swap(&mut self.earth_release, &mut wallpaper.earth_release);
        std::mem::swap(&mut self.moon_release, &mut wallpaper.moon_release);
        std::mem::swap(&mut self.earth_zoom, &mut wallpaper.earth_zoom);
        std::mem::swap(&mut self.moon_zoom, &mut wallpaper.moon_zoom);
        std::mem::swap(&mut self.presented_earth, &mut wallpaper.presented_earth);
        std::mem::swap(&mut self.presented_moon, &mut wallpaper.presented_moon);
        std::mem::swap(&mut self.panorama, &mut wallpaper.panorama);
        std::mem::swap(
            &mut self.requested_panorama,
            &mut wallpaper.requested_panorama,
        );
        std::mem::swap(&mut self.sky_offset, &mut wallpaper.sky_offset);
        std::mem::swap(&mut self.sky_release, &mut wallpaper.sky_release);
        std::mem::swap(&mut self.glide, &mut wallpaper.glide);
        std::mem::swap(
            &mut self.presented_observer,
            &mut wallpaper.presented_observer,
        );
        std::mem::swap(&mut self.presented_sky, &mut wallpaper.presented_sky);
        std::mem::swap(&mut self.galaxy_overview, &mut wallpaper.galaxy_overview);
        std::mem::swap(&mut self.galaxy_focus, &mut wallpaper.galaxy_focus);
        std::mem::swap(&mut self.nebula, &mut wallpaper.nebula);
    }

    fn zoom(&self, body: CelestialBody) -> &AstronomyZoom {
        if body == CelestialBody::Moon {
            &self.moon_zoom
        } else {
            &self.earth_zoom
        }
    }
}

#[derive(Default)]
struct AtlasMap {
    pending: Option<wallpaper::DeferredWallpaperLoad>,
    texture: Option<glow::Texture>,
}

#[derive(PartialEq)]
struct AstronomyFrame {
    moving: bool,
    observer: [f32; 2],
    canvas: AstronomyDraw,
    body: CelestialBody,
    group: String,
    basis: [f32; 9],
    light: [f32; 3],
    light_at: f64,
    sky: PanoramaView,
    zoom: f32,
    galaxy_focus: Option<u8>,
    nebula: NebulaView,
    nebula_blend: f32,
}

type FrameClip = (i32, i32, i32, i32);

impl AstronomyFrame {
    fn same_native_disc(&self, old: &Self) -> bool {
        !self.moving
            && !old.moving
            && self.canvas == old.canvas
            && self.body == old.body
            && matches!(self.body, CelestialBody::Earth | CelestialBody::Moon)
            && self.group == old.group
            && self.observer == old.observer
            && self.basis == old.basis
            && self.zoom == old.zoom
    }

    // Fast panoramas and neighbouring outputs can tick much faster than
    // the one-second physical light clock. Reuse the actual last sample,
    // never the previous compositor tick. Cap projected terminator drift
    // at a quarter pixel even on very large or highly magnified canvases.
    fn retain_light(&mut self, old: &Self) {
        // A refinement between scheduled ticks must not postpone the next
        // second's sample, even when the two draws are less than a second apart.
        if self.light_at < old.light_at
            || self.light_at.floor() != old.light_at.floor()
            || !self.same_native_disc(old)
        {
            return;
        }
        let shift2: f32 = self
            .light
            .iter()
            .zip(old.light)
            .map(|(a, b)| (a - b) * (a - b))
            .sum();
        let radius = self.canvas.radius * self.zoom;
        if shift2 * radius * radius <= 0.25 * 0.25 {
            self.light = old.light;
            self.light_at = old.light_at;
        }
    }

    // With a stationary panorama only the disc and its immediate surroundings
    // can change. Include the old radius for zoom-outs, Earth's atmosphere
    // (1.018 R), the full lunar relief envelope and filtered edge coverage.
    // Motion passes use a different sample lattice and require full repair.
    fn native_repair(&self, old: &Self) -> Option<FrameClip> {
        let canvas = &self.canvas;
        if self.moving
            || old.moving
            || self.canvas != old.canvas
            || self.body != old.body
            || !matches!(self.body, CelestialBody::Earth | CelestialBody::Moon)
            || self.sky != old.sky
            || self.group != old.group
            || self.observer != old.observer
        {
            return Some(canvas.clip);
        }
        let radius = (canvas.radius * self.zoom.max(old.zoom)).max(1.);
        let reach = radius * 1.02 + 3.;
        let bounds = |axis: usize| {
            let centre = canvas.origin[axis] + 0.5 * canvas.size[axis];
            let lo = (centre - reach).floor().max(0.) as i32;
            let hi = (centre + reach).ceil().max(0.) as i32;
            (lo, hi - lo)
        };
        let (x, w) = bounds(0);
        let (y, h) = bounds(1);
        canvas.repair_clip(Some((x, y, w, h)))
    }
}

/// A valid cache preserves the last draw in every clip. The layout, visibility,
/// material and precision paths invalidate the whole target separately. Within
/// a stable layout the per-frame uniforms determine what must be shaded again.
fn changed_frames<'a>(
    frames: &'a [AstronomyFrame],
    previous: &'a [AstronomyFrame],
) -> impl Iterator<Item = (&'a AstronomyFrame, FrameClip, bool)> {
    // A legacy layout can overlap. A changed lower layer also damages any
    // unchanged clip above it. Accumulate a conservative bounding box in
    // painter order, keeping the check linear in the number of fragments.
    let mut damage = None;
    frames.iter().enumerate().filter_map(move |(index, frame)| {
        let mut clip = frame.canvas.clip;
        let mut preserve_disc = false;
        if let Some(old) = previous.get(index)
            && !damage.is_some_and(|rect| frame.canvas.repair_clip(Some(rect)).is_some())
        {
            if old == frame {
                return None;
            }
            if frame.light == old.light && frame.same_native_disc(old) {
                // Only the sky (including partially covered limb pixels) can
                // have changed. Still record the new camera for hit testing.
                if frame.sky == old.sky
                    || AstronomyWallpaper::globe_covers_clip(
                        &frame.canvas,
                        frame.canvas.radius * frame.zoom,
                    )
                {
                    return None;
                }
                preserve_disc = true;
            } else {
                clip = frame.native_repair(old)?;
            }
        }
        // Clips lie inside the GL viewport (non-negative, at most i32::MAX).
        let (x, y, w, h) = clip;
        let (a, b, c, d) = damage.unwrap_or(clip);
        let left = x.min(a);
        let bottom = y.min(b);
        damage = Some((
            left,
            bottom,
            (x + w).max(a + c) - left,
            (y + h).max(b + d) - bottom,
        ));
        Some((frame, clip, preserve_disc))
    })
}

/// Bound the scratch target by actively moving canvases. A static portrait
/// display should not reserve space for a landscape drag on another screen.
fn motion_capacity(frames: &[AstronomyFrame]) -> Option<[u32; 2]> {
    let size = sky_motion::capacity(
        frames
            .iter()
            .filter(|f| f.moving)
            .map(|f| (f.canvas.clip, f.body)),
    );
    (size != [0, 0]).then_some(size)
}

#[derive(Default)]
pub(super) struct AstronomyWallpaper {
    pub(super) cache: procedural_wallpaper_cache::ProceduralFrameCache,
    cached_frames: Vec<AstronomyFrame>,
    // The last presentation remains available to compare against while the
    // other buffer is overwritten. No textures live in these records.
    frame_scratch: Vec<AstronomyFrame>,
    cache_refresh: bool,
    motion_buffer: procedural_wallpaper_cache::ProceduralFrameCache,
    refine: sky_motion::Refinement,
    enabled: bool,
    path: String,
    configured_path: String,
    pending: Option<wallpaper::DeferredWallpaperLoad>,
    texture: Option<glow::Texture>,
    moon_configured_path: String,
    moon_pending: Option<wallpaper::DeferredWallpaperLoad>,
    moon_texture: Option<glow::Texture>,
    cloud_pending: Option<wallpaper::DeferredWallpaperLoad>,
    cloud_texture: Option<glow::Texture>,
    sky_pending: Option<wallpaper::DeferredWallpaperLoad>,
    sky_texture: Option<glow::Texture>,
    sky_path: String,
    sky_attempted: bool,
    dual_material: bool,
    earth_material: bool,
    sky_period: u32,
    earth_period: u32,
    earth_view: CelestialView,
    moon_view: CelestialView,
    moon_period: u32,
    // The active group retains the legacy fields; inactive groups exchange this
    // compact navigation state without duplicating material/GPU resources.
    active_navigation: String,
    reset_requested: bool,
    navigation_states: std::collections::BTreeMap<String, AstronomyNavigation>,
    scene_plan: Vec<CelestialCanvas>,
    default_scene: String,
    output_scenes: std::collections::BTreeMap<String, crate::config::AstronomyOutputConfig>,
    presentation: String,
    planet_maps: std::collections::BTreeMap<CelestialBody, PlanetMap>,
    deep_sky_atlas: Option<AtlasMap>,
    galaxy_guide: String,
    sky_labels: Option<sky_labels::SkyLabels>,
    destination: Option<(Option<String>, Destination)>,
    // One session-only orientation per body, shared by its scene group.
    // None preserves the original no-interaction f32 matrix bit-for-bit.
    earth_offset: Option<CelestialRotation>,
    moon_offset: Option<CelestialRotation>,
    earth_release: Option<AstronomyRelease>,
    moon_release: Option<AstronomyRelease>,
    earth_zoom: AstronomyZoom,
    moon_zoom: AstronomyZoom,
    earth_detail: AstronomyDetail,
    moon_detail: AstronomyDetail,
    earth_width: u32,
    moon_width: u32,
    max_texture_edge: u32,
    presented_earth: Option<[f32; 9]>,
    presented_moon: Option<[f32; 9]>,
    drag: Option<AstronomyDrag>,
    sky_drag: Option<AstronomySkyDrag>,
    reduced_motion: bool,
    panorama: PanoramaView,
    requested_panorama: Option<PanoramaView>,
    sky_offset: CelestialRotation,
    sky_release: Option<AstronomyRelease>,
    glide: Option<SkyGlide>,
    presented_observer: [f32; 2],
    presented_sky: Option<PanoramaView>,
    galaxy_overview: Option<PanoramaView>,
    galaxy_focus: Option<u8>,
    nebula: NebulaNavigation,
    interaction_pending: bool,
    last_interaction_frame: Option<Instant>,
    interaction_revision: u64,
    output_identities: Vec<(String, i32, i32, u32, u32)>,
    identities_changed: bool,
    body_overrides: std::collections::BTreeMap<String, String>,
    bodies: Vec<CelestialBody>,
    retired: Vec<glow::Texture>,
    programs: AstronomyPrograms,
    failed: bool,
    powered: bool,
    last_power_query: Option<Instant>,
    clock: WallpaperClock,
    sample_unix: f64,
    sample_offset: i32,
    frame_changed: bool,
    layout: String,
    draw_plan: Vec<AstronomyDraw>,
    visible_canvases: Vec<bool>,
    material_active: bool,
    layout_screen: (u32, u32),
    layout_outputs: Vec<(i32, i32, u32, u32)>,
}

impl AstronomyWallpaper {
    pub(super) fn tour_at(&self, point: [f64; 2]) -> Option<(&CelestialCanvas, Option<u8>)> {
        let index = self.pointer_canvas(point)?;
        let canvas = self.scene_plan.get(index)?;
        let focus = if canvas.group_key == self.active_navigation {
            self.presented_sky?;
            self.galaxy_focus
        } else {
            let navigation = self.navigation_states.get(&canvas.group_key)?;
            navigation.presented_sky?;
            navigation.galaxy_focus
        };
        Some((canvas, focus))
    }

    pub(super) fn tour_canvases(&self) -> impl Iterator<Item = &CelestialCanvas> {
        self.scene_plan
            .iter()
            .enumerate()
            .filter(|(i, _)| self.canvas_visible(*i))
            .map(|(_, c)| c)
    }

    pub(super) fn settled_field(&self, group: &str) -> Option<Option<u8>> {
        let (focus, nebula) = if group == self.active_navigation {
            (self.galaxy_focus, &self.nebula)
        } else {
            let navigation = self.navigation_states.get(group)?;
            (navigation.galaxy_focus, &navigation.nebula)
        };
        nebula.flight.is_none().then_some(focus)
    }

    pub(super) fn tour_plan(&self) -> &[CelestialCanvas] {
        &self.scene_plan
    }

    pub(super) fn tour_destination(&mut self, field: Option<(String, usize)>) {
        self.destination = field.map(|(name, i)| (Some(name), Destination::DeepSky(i)));
    }

    /// While a transition still covers the incoming scene, keep only the
    /// new field's clock at its first pose. Never rewind a sampled flight,
    /// interrupt a drag or delay another output's live camera.
    pub(super) fn defer_field_launch(&mut self, connector: &str, now: Instant) -> bool {
        if self.reduced_motion {
            return false;
        }
        let Some(canvas) = self
            .scene_plan
            .iter()
            .find(|c| c.connector == connector && c.scene == "galaxy")
        else {
            return false;
        };
        let nebula = if canvas.group_key == self.active_navigation {
            &mut self.nebula
        } else if let Some(other) = self.navigation_states.get_mut(&canvas.group_key) {
            &mut other.nebula
        } else {
            return false;
        };
        let Some(flight) = nebula.flight.as_mut() else {
            return false;
        };
        if flight.exiting || flight.phase != 0. || flight.paused_at.is_some() {
            return false;
        }
        flight.started = flight.started.max(now);
        true
    }

    pub(super) fn sky_texture(&self) -> Option<glow::Texture> {
        self.sky_texture
    }

    pub(super) fn tour_ready(&self) -> bool {
        self.cache.valid() && !self.visible_material_pending()
    }

    pub(super) fn tour_visible(&self) -> bool {
        self.enabled && self.powered && !self.failed && self.any_canvas_visible()
    }

    fn canvas_group(&self, index: usize) -> &str {
        self.scene_plan
            .get(index)
            .map_or(self.active_navigation.as_str(), |s| s.group_key.as_str())
    }

    fn activate_navigation(&mut self, group: &str) {
        if self.active_navigation == group {
            return;
        }
        if self.active_navigation.is_empty() && self.navigation_states.is_empty() {
            self.active_navigation = group.into();
            return;
        }
        let (key, mut next) = self
            .navigation_states
            .remove_entry(group)
            .unwrap_or_else(|| (group.into(), AstronomyNavigation::default()));
        next.exchange(self);
        let previous = std::mem::replace(&mut self.active_navigation, key);
        self.navigation_states.insert(previous, next);
    }

    fn visit_navigation(&mut self, mut visit: impl FnMut(&mut Self)) {
        if self.navigation_states.is_empty() {
            visit(self);
            return;
        }
        let original = self.active_navigation.clone();
        let groups: Vec<_> = self.navigation_states.keys().cloned().collect();
        visit(self);
        for group in groups {
            self.activate_navigation(&group);
            visit(self);
        }
        self.activate_navigation(&original);
    }

    fn canvas_zoom_scale(&self, index: usize, presented: bool) -> f32 {
        let group = self.canvas_group(index);
        let body = self.canvas_body(index);
        let zoom = if group == self.active_navigation {
            Some(self.body_zoom(body))
        } else {
            self.navigation_states.get(group).map(|n| n.zoom(body))
        };
        zoom.map_or(1.0, |z| {
            if presented {
                z.presented_scale()
            } else {
                z.scale()
            }
        })
    }

    fn body_contains(&self, index: usize, point: [f64; 2]) -> bool {
        let body = self.canvas_body(index);
        if polar_ratio(body) == 1. {
            return surface_radius(body, None, point).is_some();
        }
        let group = self.canvas_group(index);
        let basis = if group == self.active_navigation {
            self.presented_earth
        } else {
            self.navigation_states
                .get(group)
                .and_then(|n| n.presented_earth)
        };
        if surface_radius(body, basis.as_ref(), point).is_some() {
            return true;
        }
        if body != CelestialBody::Saturn {
            return false;
        }
        let Some(basis) = basis else {
            return false;
        };
        // The same orthographic camera ray and body-equatorial plane as the
        // Saturn ring shader, so grabbing a visible ring rotates the planet.
        let origin = transform_direction(&basis, [point[0] as f32, point[1] as f32, 3.0]);
        let direction = transform_direction(&basis, [0.0, 0.0, -1.0]);
        if direction[1].abs() < 1e-5 {
            return false;
        }
        let distance = -origin[1] / direction[1];
        let x = origin[0] + distance * direction[0];
        let z = origin[2] + distance * direction[2];
        let radius = x.hypot(z);
        distance > 0.0 && ((1.24..=1.951).contains(&radius) || (2.027..=2.269).contains(&radius))
    }

    fn pointer_canvas(&self, root: [f64; 2]) -> Option<usize> {
        if !root.iter().all(|v| v.is_finite()) {
            return None;
        }
        let pixel = [
            root[0] + 0.5,
            f64::from(self.layout_screen.1) - root[1] - 0.5,
        ];
        self.draw_plan
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, canvas)| {
                if !self.canvas_visible(index) {
                    return None;
                }
                let (x, y, w, h) = canvas.clip;
                (pixel[0] >= f64::from(x)
                    && pixel[0] < f64::from(x) + f64::from(w)
                    && pixel[1] >= f64::from(y)
                    && pixel[1] < f64::from(y) + f64::from(h))
                .then_some(index)
            })
    }

    fn clear_presented(&mut self) {
        self.cached_frames.clear();
        self.frame_scratch.clear();
        self.visit_navigation(|a| {
            a.presented_earth = None;
            a.presented_moon = None;
            a.presented_sky = None;
            a.glide = None;
            a.nebula.presented = None;
            a.earth_zoom.presented = None;
            a.moon_zoom.presented = None;
        });
    }

    fn update_scene_plan(
        &mut self,
        behavior: &crate::config::BehaviorConfig,
        enabled: bool,
        force: bool,
    ) -> bool {
        if !force
            && enabled == self.enabled
            && self.default_scene == behavior.wallpaper_astronomy_scene
            && self.output_scenes == behavior.wallpaper_astronomy_outputs
            && self.presentation == behavior.wallpaper_astronomy_presentation
            && self.galaxy_guide == behavior.wallpaper_galaxy_guide
        {
            return false;
        }
        let mut identities = self.output_identities.clone();
        if identities.is_empty() {
            identities.extend(
                self.layout_outputs
                    .iter()
                    .map(|&(x, y, w, h)| (format!("geometry:{x}:{y}:{w}:{h}"), x, y, w, h)),
            );
        }
        let plan = if enabled {
            resolve_celestial_canvases(self.layout_screen, &identities, behavior)
                .into_iter()
                .filter(|s| s.scene != "solar-system")
                .collect()
        } else {
            Vec::new()
        };
        let changed = self.scene_plan != plan;
        if changed || force {
            self.end_drag(self.sample_unix);
            self.scene_plan = plan;
            self.draw_plan = self
                .scene_plan
                .iter()
                .map(|s| {
                    let mut canvas = s.canvas.clone();
                    // Leave space for Saturn's measured outer A-ring radius.
                    if s.scene == "saturn" {
                        canvas.radius *= 0.48;
                    }
                    canvas
                })
                .collect();
            self.bodies = self
                .scene_plan
                .iter()
                .map(|s| CelestialBody::from_scene(&s.scene))
                .collect();
            let groups: std::collections::BTreeSet<_> = self
                .scene_plan
                .iter()
                .map(|s| s.group_key.clone())
                .collect();
            if !groups.contains(&self.active_navigation)
                && let Some(group) = groups.first()
            {
                self.activate_navigation(group);
            }
            self.navigation_states
                .retain(|group, _| groups.contains(group));
            for group in groups {
                if group != self.active_navigation {
                    self.navigation_states.entry(group).or_default();
                }
            }
            self.clear_presented();
        }
        self.default_scene
            .clone_from(&behavior.wallpaper_astronomy_scene);
        self.output_scenes
            .clone_from(&behavior.wallpaper_astronomy_outputs);
        let presentation_changed = self.presentation != behavior.wallpaper_astronomy_presentation;
        self.presentation
            .clone_from(&behavior.wallpaper_astronomy_presentation);
        let guide_changed = self.galaxy_guide != behavior.wallpaper_galaxy_guide;
        self.galaxy_guide
            .clone_from(&behavior.wallpaper_galaxy_guide);
        changed || presentation_changed || guide_changed
    }

    fn config_matches(&self, behavior: &crate::config::BehaviorConfig) -> bool {
        let (earth, moon) = configured_views(behavior);
        self.enabled
            && behavior.wallpaper_effect == "astronomy"
            && self.layout == behavior.wallpaper_astronomy_layout
            && self.configured_path == behavior.wallpaper_earth_texture
            && self.moon_configured_path == behavior.wallpaper_moon_texture
            && self.body_overrides == behavior.wallpaper_astronomy_bodies
            && self.default_scene == behavior.wallpaper_astronomy_scene
            && self.output_scenes == behavior.wallpaper_astronomy_outputs
            && self.presentation == behavior.wallpaper_astronomy_presentation
            && self.galaxy_guide == behavior.wallpaper_galaxy_guide
            && self.earth_view == earth
            && self.moon_view == moon
            && self.earth_period == behavior.wallpaper_earth_rotation_minutes
            && self.moon_period == behavior.wallpaper_moon_rotation_minutes
            && self.sky_period == behavior.wallpaper_sky_rotation_minutes
    }

    fn has_drag(&self) -> bool {
        self.drag.is_some() || self.sky_drag.is_some()
    }

    fn sky_view(&self, unix: f64) -> PanoramaView {
        let orientation = if let Some(drag) = self
            .sky_drag
            .as_ref()
            .filter(|d| d.group == self.active_navigation)
        {
            if drag.nebula_start.is_some() {
                self.panorama.orientation()
            } else {
                drag.orientation
            }
        } else if let Some(release) = &self.sky_release {
            CelestialRotation::from_matrix(&release.presented)
        } else if self.galaxy_focus.is_some() {
            // Deep-sky closeups stay anchored while decorative sky time flows.
            self.panorama.orientation()
        } else {
            panorama_rotation(unix, self.sky_period).compose(self.sky_offset)
        };
        let mut view = self.panorama;
        view.set_orientation(orientation);
        view
    }

    fn pick_field(&self, view: PanoramaView, point: [f64; 2], size: [f64; 2]) -> Option<u8> {
        let locators = self.galaxy_guide != "off";
        if !locators
            && self
                .deep_sky_atlas
                .as_ref()
                .and_then(|map| map.texture)
                .is_none()
        {
            // An unloaded field has no visible target without its guide.
            return None;
        }
        galaxy_pick_target(view, point, size, locators)
    }

    /// The wallpaper picker can change the scene and the camera together.
    /// Resolve the connector only once the new layout has been admitted. One
    /// group can own multiple clips, but must receive a flight only once.
    fn apply_destination(&mut self, unix: f64) -> bool {
        let Some((output, target)) = self.destination.take() else {
            return false;
        };
        let groups: std::collections::BTreeSet<_> = self
            .scene_plan
            .iter()
            .filter(|s| {
                s.scene == "galaxy" && output.as_ref().is_none_or(|name| name == &s.connector)
            })
            .map(|s| s.group_key.clone())
            .collect();
        if groups.is_empty() {
            return false;
        }
        self.end_drag(unix);
        let original = self.active_navigation.clone();
        for group in groups {
            self.activate_navigation(&group);
            let mut view = PanoramaView::default();
            match target {
                Destination::Constellation(index) => {
                    let aspect = self
                        .scene_plan
                        .iter()
                        .filter(|s| s.group_key == group)
                        .map(|s| s.canvas.size[0] / s.canvas.size[1].max(1.))
                        .fold(f32::INFINITY, f32::min);
                    let Some(camera) = sky_labels::constellation_view(index, aspect) else {
                        continue;
                    };
                    view = camera;
                }
                Destination::DeepSky(index) => {
                    let Some(rotation) = galaxy_target_orientation(index as u8) else {
                        continue;
                    };
                    view.set_orientation(rotation);
                    view.set_fov_degrees(42.);
                }
            }
            self.panorama = view;
            self.sky_offset = panorama_rotation(unix, self.sky_period)
                .inverse()
                .compose(view.orientation());
            self.requested_panorama = None;
            self.reset_requested = false;
            self.sky_release = None;
            self.glide = None;
            self.galaxy_focus = None;
            self.galaxy_overview = None;
            self.nebula = NebulaNavigation::default();
            if let Destination::DeepSky(index) = target {
                // Start on the correct side of the celestial sphere even if
                // the prior camera was facing the opposite hemisphere.
                self.presented_sky = Some(view);
                self.focus_galaxy_target(index as u8, unix);
            }
            self.presented_sky = None;
        }
        self.activate_navigation(&original);
        self.settle_hidden_navigation(unix);
        self.interaction_revision = self.interaction_revision.wrapping_add(1);
        self.cache.invalidate();
        true
    }

    fn reset_sky(&mut self) {
        self.sky_drag = None;
        self.visit_navigation(|a| {
            a.sky_offset = CelestialRotation::default();
            a.sky_release = None;
            a.glide = None;
            a.presented_sky = None;
            a.panorama = PanoramaView::default();
            a.requested_panorama = None;
            a.galaxy_overview = None;
            a.galaxy_focus = None;
            a.nebula = NebulaNavigation::default();
        });
        self.interaction_revision = self.interaction_revision.wrapping_add(1);
    }

    fn reset_orientation(&mut self, body: CelestialBody) {
        self.visit_navigation(|a| a.reset_active_orientation(body));
        if self.drag.as_ref().is_some_and(|drag| drag.body == body) {
            self.drag = None;
        }
        self.interaction_revision = self.interaction_revision.wrapping_add(1);
    }

    fn reset_active_orientation(&mut self, body: CelestialBody) {
        match body {
            CelestialBody::Earth
            | CelestialBody::Sun
            | CelestialBody::Mercury
            | CelestialBody::Venus
            | CelestialBody::Mars
            | CelestialBody::Jupiter
            | CelestialBody::Saturn
            | CelestialBody::Uranus
            | CelestialBody::Neptune
            | CelestialBody::Galaxy => {
                self.earth_offset = None;
                self.earth_release = None;
                self.presented_earth = None;
                self.earth_zoom = AstronomyZoom::default();
            }
            CelestialBody::Moon => {
                self.moon_offset = None;
                self.moon_release = None;
                self.presented_moon = None;
                self.moon_zoom = AstronomyZoom::default();
            }
        }
    }

    fn base_rotation(&self, body: CelestialBody, unix: f64) -> CelestialRotation {
        let basis = match body {
            CelestialBody::Earth
            | CelestialBody::Sun
            | CelestialBody::Mercury
            | CelestialBody::Venus
            | CelestialBody::Mars
            | CelestialBody::Jupiter
            | CelestialBody::Saturn
            | CelestialBody::Uranus
            | CelestialBody::Neptune
            | CelestialBody::Galaxy => self.earth_view.matrix(unix, self.earth_period),
            CelestialBody::Moon => self.moon_view.matrix(unix, self.moon_period),
        };
        CelestialRotation::from_matrix(&basis)
    }

    fn body_matrix(&self, body: CelestialBody, unix: f64) -> [f32; 9] {
        if let Some(drag) = self
            .drag
            .as_ref()
            .filter(|drag| drag.body == body && drag.group == self.active_navigation)
        {
            return drag.orientation.matrix();
        }
        let (view, period, offset, release) = match body {
            CelestialBody::Earth
            | CelestialBody::Sun
            | CelestialBody::Mercury
            | CelestialBody::Venus
            | CelestialBody::Mars
            | CelestialBody::Jupiter
            | CelestialBody::Saturn
            | CelestialBody::Uranus
            | CelestialBody::Neptune
            | CelestialBody::Galaxy => (
                self.earth_view,
                self.earth_period,
                self.earth_offset,
                self.earth_release.as_ref(),
            ),
            CelestialBody::Moon => (
                self.moon_view,
                self.moon_period,
                self.moon_offset,
                self.moon_release.as_ref(),
            ),
        };
        if let Some(release) = release {
            return release.presented;
        }
        let basis = view.matrix(unix, period);
        offset.map_or(basis, |offset| {
            CelestialRotation::from_matrix(&basis)
                .compose(offset)
                .matrix()
        })
    }

    fn hit_test(&self, root: [f64; 2]) -> Option<(CelestialBody, AstronomyDraw, [f64; 2])> {
        // The complete topmost canvas (including its sky) hides earlier canvases.
        // Do not select a lower globe through the background of an overlapping output.
        for (index, base_canvas) in self.draw_plan.iter().enumerate().rev() {
            if !self.canvas_visible(index) {
                continue;
            }
            let body = self.canvas_body(index);
            let mut canvas = base_canvas.clone();
            canvas.radius *= self.canvas_zoom_scale(index, true);
            let (pixel, point) = canvas_pointer(&canvas, root, self.layout_screen.1)?;
            let (x, y, w, h) = canvas.clip;
            if pixel[0] < f64::from(x)
                || pixel[1] < f64::from(y)
                || pixel[0] >= f64::from(x) + f64::from(w)
                || pixel[1] >= f64::from(y) + f64::from(h)
            {
                continue;
            }
            if !self.body_contains(index, point) {
                return None;
            }
            return Some((body, canvas, point));
        }
        None
    }

    fn canvas_body(&self, index: usize) -> CelestialBody {
        // Old low-level callers have no scene plan and retain Earth-only
        // assignment outside the historic dual-material layout.
        if self.scene_plan.is_empty() && !self.dual_material {
            return CelestialBody::Earth;
        }
        self.bodies.get(index).copied().unwrap_or_default()
    }

    fn body_zoom(&self, body: CelestialBody) -> &AstronomyZoom {
        match body {
            CelestialBody::Earth
            | CelestialBody::Sun
            | CelestialBody::Mercury
            | CelestialBody::Venus
            | CelestialBody::Mars
            | CelestialBody::Jupiter
            | CelestialBody::Saturn
            | CelestialBody::Uranus
            | CelestialBody::Neptune
            | CelestialBody::Galaxy => &self.earth_zoom,
            CelestialBody::Moon => &self.moon_zoom,
        }
    }

    fn lens_anchor(point: [f64; 2], size: [f64; 2]) -> [f64; 2] {
        std::array::from_fn(|i| (2.0 * point[i] - size[i]) / size[1])
    }

    fn zoom_nebula(&mut self, mut steps: f64, point: [f64; 2], size: [f64; 2]) -> bool {
        let now = self.interaction_now();
        let outward = steps < 0.0;
        let mut reversed = false;
        if let Some(flight) = self.nebula.flight.as_mut() {
            if outward != flight.exiting {
                // Reverse from the displayed pose, consuming just one detent
                // even when a touchpad splits it across multiple events.
                flight.reverse(now);
                reversed = true;
                self.nebula.turn_remaining = Some((steps.signum(), now));
                self.nebula.after_return = None;
                self.nebula.dolly = None;
                self.glide = None;
                self.interaction_pending = true;
                steps = self.nebula.consume_turn(steps, now);
                if steps == 0.0 {
                    return true;
                }
            }
        } else if outward {
            // The next event builds on the requested distance, not the last
            // painted distance. Forward only unused travel to the sky lens.
            let surplus = steps - self.nebula.zoom_target().steps_to_exit();
            // Allow for roundoff in the accumulated f32 dolly distance.
            if surplus <= 1e-5 {
                if !self.return_galaxy_overview() {
                    return false;
                }
                steps = surplus.min(0.0);
            }
        }
        if !self.nebula.flight.is_some_and(|flight| flight.exiting) {
            let changed = self.nebula.request_zoom(steps, now);
            self.interaction_pending |= changed;
            return changed || reversed;
        }
        if let Some(mut target) = self
            .nebula
            .after_return
            .map(|pullback| pullback.target)
            .or(self.galaxy_overview)
            && target.zoom_at(steps, point, size)
        {
            self.nebula.after_return = Some(OverviewPullback {
                target,
                anchor: Self::lens_anchor(point, size),
                started: now,
            });
        }
        true
    }

    #[cfg(test)]
    fn zoom(&mut self, root: [f64; 2], steps: f64) -> bool {
        self.zoom_gesture(root, steps, false)
    }

    fn zoom_gesture(&mut self, root: [f64; 2], steps: f64, immersive: bool) -> bool {
        if !steps.is_finite()
            || steps == 0.0
            || self.has_drag()
            || !self.enabled
            || self.failed
            || !self.powered
        {
            return false;
        }
        let Some(index) = self.pointer_canvas(root) else {
            return false;
        };
        let group = self.canvas_group(index).to_owned();
        self.activate_navigation(&group);
        let Some((body, _, point)) = self.hit_test(root) else {
            if self.sky_hit_test(root).is_none() || self.presented_sky.is_none() {
                return false;
            }
            if let Some(glide) = &mut self.glide {
                glide.path = None;
            }
            let galaxy = self.canvas_body(index) == CelestialBody::Galaxy;
            let canvas = &self.draw_plan[index];
            let Some(point) = panorama_pointer(canvas, root, self.layout_screen.1) else {
                return false;
            };
            let size = canvas.size.map(f64::from);
            let steps = if galaxy && self.nebula.turn_remaining.is_some() {
                let now = self.interaction_now();
                let remaining = self.nebula.consume_turn(steps, now);
                if remaining == 0.0 {
                    return true;
                }
                remaining
            } else {
                steps
            };
            if galaxy && self.galaxy_focus.is_some() {
                return self.zoom_nebula(steps, point, size);
            }
            let tour = panorama_rotation(self.sample_unix, self.sky_period);
            let mut view = self
                .nebula
                .lens
                .map(|lens| {
                    let mut target = lens.target;
                    target.set_orientation(tour.compose(target.orientation()));
                    target
                })
                .or(self.requested_panorama)
                .unwrap_or_else(|| {
                    // A drag release and a wheel packet can share an admission
                    // frame. Keep the final drag endpoint rather than reverting
                    // to the previously displayed sky as the lens changes.
                    let mut view = self.sky_view(self.sample_unix);
                    if let Some(release) = &self.sky_release {
                        view.set_orientation(
                            panorama_rotation(self.sample_unix, self.sky_period)
                                .compose(release.offset),
                        );
                    }
                    view
                });
            let locators = self.galaxy_guide != "off";
            // A queued lens may already make a small marker much larger.
            // Never start a flight for a ring the user cannot see here yet.
            let candidate = galaxy
                .then(|| self.pick_field(view, point, size))
                .flatten()
                .filter(|&id| {
                    self.nebula.lens.is_none()
                        || self
                            .presented_sky
                            .is_some_and(|shown| self.pick_field(shown, point, size) == Some(id))
                });
            if galaxy {
                view.set_min_fov(GALAXY_ENTRY_FOV);
            }
            // Aiming at the rim of a tiny locator is enough. Keep its centre
            // steady instead of magnifying a six-pixel aiming error with each
            // wheel tick. Keep the cursor ray everywhere else, including a
            // clipped marker whose centre is on a different display.
            let anchor = candidate
                .filter(|_| locators)
                .and_then(|id| {
                    let target = DEEP_SKY_TARGETS[usize::from(id)];
                    view.project(galactic_to_world(target.direction()), size)
                })
                .filter(|centre| {
                    let dx = centre[0] - point[0];
                    let dy = centre[1] - point[1];
                    dx.hypot(dy) <= 10.0
                        && self.pointer_canvas([root[0] + dx, root[1] - dy]) == Some(index)
                })
                .unwrap_or(point);
            let before = view;
            let changed = view.zoom_at(steps, anchor, size);
            if galaxy
                && steps > 0.0
                && view.fov_degrees() <= GALAXY_ENTRY_FOV + 0.001
                && let Some(target) = candidate
            {
                if !self.focus_galaxy_target(target, self.sample_unix) {
                    return false;
                }
                let extra = (steps.min(64.0) - before.steps_to(view)).max(0.0);
                self.nebula.view.zoom(extra);
                return true;
            }
            if !changed {
                return false;
            }
            if (galaxy || immersive) && !self.reduced_motion {
                self.queue_sky_lens(
                    before,
                    view,
                    Self::lens_anchor(anchor, size),
                    self.sample_unix,
                    self.interaction_now(),
                );
            } else {
                self.nebula.lens = None;
            }
            self.requested_panorama = Some(view);
            self.interaction_pending = true;
            return true;
        };
        let ease_at = (immersive && !self.reduced_motion).then(|| self.interaction_now());
        let (zoom, presented) = match body {
            CelestialBody::Earth
            | CelestialBody::Sun
            | CelestialBody::Mercury
            | CelestialBody::Venus
            | CelestialBody::Mars
            | CelestialBody::Jupiter
            | CelestialBody::Saturn
            | CelestialBody::Uranus
            | CelestialBody::Neptune
            | CelestialBody::Galaxy => (&mut self.earth_zoom, self.presented_earth),
            CelestialBody::Moon => (&mut self.moon_zoom, self.presented_moon),
        };
        if presented.is_none() || !zoom.request(steps) {
            return false;
        }
        // A ring lies in a plane rather than on the sphere. Its zoom keeps
        // Saturn's pole fixed instead of turning the far side into view.
        zoom.anchor = if immersive {
            surface_radius(body, presented.as_ref(), point)
                .map(|r| point.map(|v| v * f64::from(zoom.presented_scale()) / r))
        } else {
            None
        };
        if let Some(now) = ease_at {
            zoom.ease(now);
        } else {
            zoom.motion = None;
        }
        self.interaction_pending = true;
        true
    }

    fn begin_drag(&mut self, root: [f64; 2]) -> bool {
        if self.has_drag() || !self.enabled || self.failed || !self.powered {
            return false;
        }
        let Some(index) = self.pointer_canvas(root) else {
            return false;
        };
        let group = self.canvas_group(index).to_owned();
        self.activate_navigation(&group);
        let Some((body, canvas, point)) = self.hit_test(root) else {
            return self.begin_sky_drag(root);
        };
        let Some(presented) = (match body {
            CelestialBody::Earth
            | CelestialBody::Sun
            | CelestialBody::Mercury
            | CelestialBody::Venus
            | CelestialBody::Mars
            | CelestialBody::Jupiter
            | CelestialBody::Saturn
            | CelestialBody::Uranus
            | CelestialBody::Neptune
            | CelestialBody::Galaxy => self.presented_earth,
            CelestialBody::Moon => self.presented_moon,
        }) else {
            // Texture loading and static fallback never capture desktop clicks.
            return false;
        };
        let orientation = CelestialRotation::from_matrix(&presented);
        let Some(arcball) = CelestialArcball::new(point, orientation) else {
            return false;
        };
        let zoom = match body {
            CelestialBody::Earth
            | CelestialBody::Sun
            | CelestialBody::Mercury
            | CelestialBody::Venus
            | CelestialBody::Mars
            | CelestialBody::Jupiter
            | CelestialBody::Saturn
            | CelestialBody::Uranus
            | CelestialBody::Neptune
            | CelestialBody::Galaxy => &mut self.earth_zoom,
            CelestialBody::Moon => &mut self.moon_zoom,
        };
        let zoom_before_begin = *zoom;
        // Grabbing the visible globe supersedes a not-yet-presented wheel step.
        // Freeze both its visible orientation and its visible size together.
        // abort_drag restores that step if native pointer acquisition fails.
        zoom.admitted_log = f64::from(zoom.presented_scale()).ln();
        zoom.requested_log = zoom.admitted_log;
        zoom.motion = None;
        zoom.anchor = None;
        self.drag = Some(AstronomyDrag {
            group,
            body,
            canvas,
            arcball,
            motion_pending: false,
            orientation,
            pending_point: point,
            pending_before_begin: self.interaction_pending,
            zoom_before_begin,
            reset_before_begin: self.reset_requested,
        });
        self.reset_requested = false;
        self.interaction_pending = true;
        true
    }

    /// Pick only the background of the topmost covering canvas. A visible
    /// globe always wins; empty pixels cannot expose a lower monitor's scene.
    fn sky_hit_test(&self, root: [f64; 2]) -> Option<AstronomyDraw> {
        for (index, base_canvas) in self.draw_plan.iter().enumerate().rev() {
            if !self.canvas_visible(index) {
                continue;
            }
            let mut canvas = base_canvas.clone();
            canvas.radius *= self.canvas_zoom_scale(index, true);
            let (pixel, point) = canvas_pointer(&canvas, root, self.layout_screen.1)?;
            let (x, y, w, h) = canvas.clip;
            if pixel[0] < f64::from(x)
                || pixel[1] < f64::from(y)
                || pixel[0] >= f64::from(x) + f64::from(w)
                || pixel[1] >= f64::from(y) + f64::from(h)
            {
                continue;
            }
            return (!self.body_contains(index, point)).then_some(canvas);
        }
        None
    }

    fn begin_sky_drag(&mut self, root: [f64; 2]) -> bool {
        let Some(index) = self.pointer_canvas(root) else {
            return false;
        };
        let group = self.canvas_group(index).to_owned();
        self.activate_navigation(&group);
        let Some(canvas) = self.sky_hit_test(root) else {
            return false;
        };
        let Some(presented) = self.presented_sky else {
            return false;
        };
        let Some(point) = panorama_pointer(&canvas, root, self.layout_screen.1) else {
            return false;
        };
        let nebula_start = self
            .galaxy_focus
            .map(|_| self.nebula.presented.unwrap_or(self.nebula.view));
        let nebula_before_begin = (nebula_start.is_some()
            || self.nebula.lens.is_some()
            || self.nebula.turn_remaining.is_some())
        .then_some(self.nebula);
        let gesture = nebula_start.map_or_else(
            || presented.begin_drag(point, canvas.size.map(f64::from)),
            |view| view.begin_drag(point, canvas.size.map(f64::from)),
        );
        let Some(gesture) = gesture else {
            return false;
        };
        let candidate = (self.canvas_body(index) == CelestialBody::Galaxy
            && self.galaxy_focus.is_none())
        .then(|| self.pick_field(presented, point, canvas.size.map(f64::from)))
        .flatten();
        let glide_before_begin = self.glide.take();
        // A flick and the next press can arrive in a single event batch.
        // Capture the same displayed frame as the orientation, even if the
        // previous release has already computed a different target.
        let observer = if glide_before_begin.is_some() {
            self.presented_observer
        } else {
            [0.; 2]
        };
        let kinetics = (self.canvas_body(index) == CelestialBody::Galaxy && !self.reduced_motion)
            .then(|| {
                let mut motion = SkyKinetics::at_offset(observer);
                motion.begin(self.interaction_now(), point, canvas.size.map(f64::from));
                motion
            });
        self.sky_drag = Some(AstronomySkyDrag {
            kinetics,
            observer,
            glide_before_begin,
            group,
            canvas,
            gesture,
            orientation: nebula_start.map_or(presented.orientation(), |view| view.orientation),
            pending_point: point,
            pending_before_begin: self.interaction_pending,
            view_before_begin: self.panorama,
            requested_before_begin: self.requested_panorama,
            reset_before_begin: self.reset_requested,
            origin: point,
            moved: false,
            motion_pending: false,
            candidate,
            nebula_start,
            nebula_before_begin,
        });
        self.nebula.lens = None;
        self.nebula.turn_remaining = None;
        if nebula_start.is_some() {
            self.nebula
                .pause(self.last_interaction_frame.unwrap_or_else(Instant::now));
        }
        self.reset_requested = false;
        self.panorama = presented;
        self.requested_panorama = None;
        self.interaction_pending = true;
        true
    }

    /// Undo an immediately refused pointer-grab acquisition. No frame can have
    /// consumed this just-created gesture; restore any earlier queued release.
    fn abort_drag(&mut self) {
        if let Some(drag) = self.drag.take() {
            self.activate_navigation(&drag.group);
            self.interaction_pending = drag.pending_before_begin;
            self.reset_requested = drag.reset_before_begin;
            match drag.body {
                CelestialBody::Earth
                | CelestialBody::Sun
                | CelestialBody::Mercury
                | CelestialBody::Venus
                | CelestialBody::Mars
                | CelestialBody::Jupiter
                | CelestialBody::Saturn
                | CelestialBody::Uranus
                | CelestialBody::Neptune
                | CelestialBody::Galaxy => self.earth_zoom = drag.zoom_before_begin,
                CelestialBody::Moon => self.moon_zoom = drag.zoom_before_begin,
            }
        }
        if let Some(drag) = self.sky_drag.take() {
            self.activate_navigation(&drag.group);
            self.interaction_pending = drag.pending_before_begin;
            self.reset_requested = drag.reset_before_begin;
            self.panorama = drag.view_before_begin;
            self.glide = drag.glide_before_begin;
            self.requested_panorama = drag.requested_before_begin;
            if let Some(nebula) = drag.nebula_before_begin {
                self.nebula = nebula;
            }
        }
    }

    fn drag_motion(&mut self, root: [f64; 2]) -> bool {
        let now = self.interaction_now();
        if let Some(drag) = &mut self.sky_drag {
            let Some(point) = panorama_pointer(&drag.canvas, root, self.layout_screen.1) else {
                return false;
            };
            if point != drag.pending_point {
                let delta = [point[0] - drag.origin[0], point[1] - drag.origin[1]];
                // Latch actual motion: returning to the origin is still a drag.
                drag.moved |= delta[0] * delta[0] + delta[1] * delta[1] > 36.0;
                drag.pending_point = point;
                drag.motion_pending = true;
                if let Some(motion) = &mut drag.kinetics {
                    motion.motion(now, point);
                }
                self.interaction_pending = true;
            }
            return true;
        }
        let Some(drag) = self.drag.as_mut() else {
            return false;
        };
        let Some((_, point)) = canvas_pointer(&drag.canvas, root, self.layout_screen.1) else {
            return false;
        };
        if point != drag.pending_point {
            drag.motion_pending = true;
            drag.pending_point = point;
            self.interaction_pending = true;
        }
        true
    }

    /// A real short click focuses a deep-sky landmark, preserving the visible
    /// overview. Drag, pointer-grab failure, scene teardown and power suspension
    /// never trigger accidental navigation.
    fn focus_galaxy_target(&mut self, target: u8, unix: f64) -> bool {
        let (Some(orientation), Some(presented)) =
            (galaxy_target_orientation(target), self.presented_sky)
        else {
            return false;
        };
        self.glide = None;
        if self.galaxy_overview.is_none() {
            self.galaxy_overview = Some(presented);
        }
        let mut closeup = presented;
        closeup.set_orientation(orientation);
        let aspect = self
            .draw_plan
            .iter()
            .enumerate()
            .find(|(index, _)| self.canvas_group(*index) == self.active_navigation)
            .map_or(16.0 / 9.0, |(_, canvas)| {
                f64::from(canvas.size[0] / canvas.size[1].max(1.0))
            });
        closeup.focus_field(DEEP_SKY_TARGETS[usize::from(target)].closeup_fov(aspect));
        let view = NebulaView::fitted(DEEP_SKY_TARGETS[usize::from(target)], aspect);
        self.nebula = NebulaNavigation {
            view,
            fitted_distance: view.distance,
            field_fov: closeup.fov_degrees(),
            flight: Some(GalaxyFlight::new(
                presented,
                closeup,
                self.interaction_now(),
                false,
            )),
            ..Default::default()
        };
        self.panorama = presented;
        self.requested_panorama = None;
        self.sky_offset = panorama_rotation(unix, self.sky_period)
            .inverse()
            .compose(orientation);
        self.sky_release = None;
        self.reset_requested = false;
        self.galaxy_focus = Some(target);
        self.interaction_pending = true;
        true
    }

    fn end_drag(&mut self, unix: f64) -> bool {
        self.finish_drag(unix, AstronomyDragEnd::Cancel)
    }

    fn interaction_now(&self) -> Instant {
        let now = Instant::now();
        self.last_interaction_frame
            .map_or(now, |last| last.max(now))
    }

    fn return_galaxy_overview(&mut self) -> bool {
        let Some(overview) = self.galaxy_overview else {
            return false;
        };
        let now = self.interaction_now();
        if let Some(flight) = self.nebula.flight.as_mut() {
            if flight.exiting {
                return true;
            }
            flight.reverse(now);
        } else {
            self.nebula.flight = Some(GalaxyFlight::new(overview, self.panorama, now, true));
        }
        self.glide = None;
        self.nebula.dolly = None;
        self.requested_panorama = None;
        self.reset_requested = false;
        self.sky_release = None;
        self.interaction_pending = true;
        self.interaction_revision = self.interaction_revision.wrapping_add(1);
        true
    }

    fn queue_sky_lens(
        &mut self,
        mut from: PanoramaView,
        mut to: PanoramaView,
        anchor: [f64; 2],
        unix: f64,
        now: Instant,
    ) {
        let inverse = panorama_rotation(unix, self.sky_period).inverse();
        for view in [&mut from, &mut to] {
            view.set_orientation(inverse.compose(view.orientation()));
        }
        self.nebula.lens = Some(LensMotion::new(self.nebula.lens, from, to, anchor, now));
    }

    fn sample_sky_lens(&mut self, unix: f64, now: Option<Instant>) {
        if let Some(lens) = self.nebula.lens {
            let view = now.map_or(lens.target, |time| lens.sample(time));
            self.sky_offset = view.orientation();
            self.panorama = view;
            self.panorama
                .set_orientation(panorama_rotation(unix, self.sky_period).compose(self.sky_offset));
            if now.is_none_or(|time| lens.finished(time)) {
                self.nebula.lens = None;
            }
        }
    }

    fn finish_galaxy_return(&mut self, unix: f64, now: Option<Instant>) {
        self.glide = None;
        if let Some(overview) = self.galaxy_overview.take() {
            self.panorama = overview;
        }
        self.sky_offset = panorama_rotation(unix, self.sky_period)
            .inverse()
            .compose(self.panorama.orientation());
        self.sky_release = None;
        self.galaxy_focus = None;
        let continuation = self.nebula.after_return;
        self.nebula = NebulaNavigation {
            turn_remaining: self.nebula.turn_remaining,
            ..Default::default()
        };
        if let Some(OverviewPullback {
            target,
            anchor,
            started,
        }) = continuation
        {
            if let Some(now) = now {
                self.queue_sky_lens(self.panorama, target, anchor, unix, started);
                if now > started {
                    self.sample_sky_lens(unix, Some(now));
                }
            } else {
                self.panorama = target;
                self.sky_offset = panorama_rotation(unix, self.sky_period)
                    .inverse()
                    .compose(target.orientation());
            }
        }
    }

    fn settle_nebula_navigation(&mut self, unix: f64) {
        self.glide = None;
        self.sample_sky_lens(unix, None);
        if let Some(dolly) = self.nebula.dolly.take() {
            self.nebula.view.distance = dolly.to;
        }
        if let Some(flight) = self.nebula.flight.take() {
            if flight.exiting {
                self.finish_galaxy_return(unix, None);
            } else {
                self.panorama = flight.closeup;
                self.nebula.blend = 1.0;
            }
        }
    }

    /// Resume decorative motion from the released pose while leaving the real
    /// Sun/phase clock untouched, even after a long hold or wall-clock correction.
    fn finish_drag(&mut self, unix: f64, end: AstronomyDragEnd) -> bool {
        if let Some(drag) = self.sky_drag.take() {
            self.activate_navigation(&drag.group);
            if end == AstronomyDragEnd::Click
                && !drag.moved
                && let Some(target) = drag.candidate
            {
                return self.focus_galaxy_target(target, unix);
            }
            let orientation = drag
                .gesture
                .orientation_at(drag.pending_point)
                .unwrap_or(drag.orientation);
            if end != AstronomyDragEnd::Cancel
                && let Some(mut kinetics) = drag.kinetics
            {
                kinetics.release(
                    self.interaction_now(),
                    end == AstronomyDragEnd::Release && drag.moved,
                );
                if kinetics.animated() {
                    self.glide = Some(SkyGlide {
                        kinetics,
                        path: Some((drag.gesture, drag.pending_point)),
                    });
                }
            }
            if let Some(mut view) = drag.nebula_start {
                view.orientation = orientation;
                self.nebula.view = view;
                self.nebula.resume(self.interaction_now());
            } else if self.galaxy_focus.is_some() {
                // A focused galaxy is a fixed observer target, not a clock orbit.
                self.panorama.set_orientation(orientation);
                self.sky_release = None;
            } else {
                self.sky_release = Some(AstronomyRelease {
                    presented: self
                        .presented_sky
                        .map_or(drag.orientation.matrix(), |view| view.matrix()),
                    offset: panorama_rotation(unix, self.sky_period)
                        .inverse()
                        .compose(orientation),
                });
            }
            self.interaction_pending = true;
            return true;
        }
        let Some(drag) = self.drag.take() else {
            return false;
        };
        self.activate_navigation(&drag.group);
        let orientation = drag
            .arcball
            .orientation_at(drag.pending_point)
            .unwrap_or(drag.orientation);
        let offset = self
            .base_rotation(drag.body, unix)
            .inverse()
            .compose(orientation);
        let presented = match drag.body {
            CelestialBody::Earth
            | CelestialBody::Sun
            | CelestialBody::Mercury
            | CelestialBody::Venus
            | CelestialBody::Mars
            | CelestialBody::Jupiter
            | CelestialBody::Saturn
            | CelestialBody::Uranus
            | CelestialBody::Neptune
            | CelestialBody::Galaxy => self.presented_earth,
            CelestialBody::Moon => self.presented_moon,
        }
        .unwrap_or_else(|| drag.orientation.matrix());
        let release = AstronomyRelease { presented, offset };
        match drag.body {
            CelestialBody::Earth
            | CelestialBody::Sun
            | CelestialBody::Mercury
            | CelestialBody::Venus
            | CelestialBody::Mars
            | CelestialBody::Jupiter
            | CelestialBody::Saturn
            | CelestialBody::Uranus
            | CelestialBody::Neptune
            | CelestialBody::Galaxy => self.earth_release = Some(release),
            CelestialBody::Moon => self.moon_release = Some(release),
        }
        self.interaction_pending = true;
        true
    }

    fn set_reduced_motion(&mut self, reduced: bool) -> bool {
        if self.reduced_motion == reduced {
            return false;
        }
        self.reduced_motion = reduced;
        if reduced {
            if let Some(drag) = &mut self.sky_drag {
                drag.kinetics = None;
                drag.observer = [0.; 2];
                drag.glide_before_begin = None;
            }
            self.visit_navigation(|a| a.glide = None);
        }
        true
    }

    fn observer(&self) -> [f32; 2] {
        self.sky_drag
            .as_ref()
            .filter(|drag| drag.group == self.active_navigation)
            .map(|drag| drag.observer)
            .or_else(|| self.glide.as_ref().map(|g| g.kinetics.offset()))
            .unwrap_or([0.; 2])
    }

    fn advance_glide(&mut self, now: Instant, unix: f64) {
        let Some(glide) = &mut self.glide else { return };
        let delta = glide.kinetics.sample(now);
        if let Some((gesture, point)) = glide.path
            && let Some(rotation) =
                gesture.orientation_at([point[0] + delta[0], point[1] + delta[1]])
        {
            if self.galaxy_focus.is_some() {
                self.nebula.view.orientation = rotation;
            } else {
                self.sky_offset = panorama_rotation(unix, self.sky_period)
                    .inverse()
                    .compose(rotation);
            }
        }
        if !glide.kinetics.animated() {
            self.glide = None;
        }
    }

    fn commit_releases(&mut self) {
        self.visit_navigation(Self::commit_active_releases);
    }

    fn commit_active_releases(&mut self) {
        let mut changed = false;
        if let Some(release) = self.earth_release.take() {
            self.earth_offset = Some(release.offset);
            changed = true;
        }
        if let Some(release) = self.moon_release.take() {
            self.moon_offset = Some(release.offset);
            changed = true;
        }
        if let Some(release) = self.sky_release.take() {
            self.sky_offset = release.offset;
            changed = true;
        }
        if changed {
            self.interaction_revision = self.interaction_revision.wrapping_add(1);
        }
    }

    fn interaction_deadline(&self, now: Instant) -> Option<Duration> {
        (self.interaction_pending && self.powered && self.any_canvas_visible()).then(|| {
            self.last_interaction_frame.map_or(Duration::ZERO, |last| {
                DRAG_FRAME_INTERVAL.saturating_sub(now.saturating_duration_since(last))
            })
        })
    }

    #[cfg(test)]
    fn consume_interaction(&mut self, now: Instant) -> bool {
        self.consume_interaction_at(now, self.sample_unix)
    }

    fn track_sky_motion(&mut self, now: Instant) {
        // Another output can keep animating while this pointer rests.
        // Only new samples extend the deadline, not the latched drag.
        if let Some(drag) = &mut self.sky_drag
            && !std::mem::take(&mut drag.motion_pending)
        {
            return;
        }
        if let Some(drag) = &mut self.drag
            && !std::mem::take(&mut drag.motion_pending)
        {
            return;
        }
        let target = if let Some(drag) = &self.drag {
            Some((drag.group.as_str(), drag.body))
        } else if let Some(drag) = &self.sky_drag {
            drag.moved
                .then_some((drag.group.as_str(), CelestialBody::Galaxy))
        } else {
            // A lens flight schedules its own final native frame.
            let body = if self.earth_zoom.requested_log != self.earth_zoom.admitted_log {
                Some(CelestialBody::Earth)
            } else if self.moon_zoom.requested_log != self.moon_zoom.admitted_log {
                Some(CelestialBody::Moon)
            } else {
                (self.requested_panorama.is_some()
                    && self.nebula.lens.is_none()
                    && !self.reduced_motion)
                    .then_some(CelestialBody::Galaxy)
            };
            body.map(|body| (self.active_navigation.as_str(), body))
        };
        let target = target.filter(|&(name, body)| {
            self.draw_plan.iter().enumerate().any(|(index, canvas)| {
                self.canvas_visible(index)
                    && self.canvas_body(index) == body
                    && self.canvas_group(index) == name
                    && match body {
                        CelestialBody::Galaxy => {
                            sky_motion::grid(canvas.clip, self.galaxy_focus.is_some()).is_some()
                        }
                        CelestialBody::Earth | CelestialBody::Moon => {
                            sky_motion::globe_grid(canvas.clip).is_some()
                        }
                        _ => false,
                    }
            })
        });
        self.refine.gesture(now, target);
    }

    fn consume_interaction_at(&mut self, now: Instant, unix: f64) -> bool {
        if self.interaction_deadline(now) != Some(Duration::ZERO) {
            return false;
        }
        // Record the gesture before admitting a queued wheel lens. A held
        // pointer can stop without a release event, so schedule one final
        // native draw. Flights and dollies already have their own last tick.
        if self.programs.software() {
            self.track_sky_motion(now);
        }
        self.commit_releases();
        self.visit_navigation(|a| a.admit_active_navigation((!a.reduced_motion).then_some(now)));
        if let Some(drag) = self.drag.as_mut()
            && let Some(orientation) = drag.arcball.orientation_at(drag.pending_point)
        {
            drag.orientation = orientation;
        }
        if let Some(drag) = self.sky_drag.as_mut()
            && let Some(orientation) = drag.gesture.orientation_at(drag.pending_point)
        {
            drag.orientation = orientation;
            drag.observer = drag.kinetics.as_ref().map_or([0.; 2], SkyKinetics::offset);
        }
        if let Some(drag) = &self.sky_drag
            && let Some(mut view) = drag.nebula_start
        {
            view.orientation = drag.orientation;
            self.nebula.view = view;
        }
        let mut flying = false;
        self.visit_navigation(|a| {
            if a.reduced_motion && a.nebula.animated() {
                a.settle_nebula_navigation(unix);
            } else if a.nebula.advance(now, &mut a.panorama) {
                a.finish_galaxy_return(unix, Some(now));
            } else {
                a.sample_sky_lens(unix, Some(now));
            }
            a.advance_glide(now, unix);
            flying |= a.nebula.animated()
                || a.glide.is_some()
                || a.earth_zoom.motion.is_some()
                || a.moon_zoom.motion.is_some();
        });
        self.interaction_pending = flying;
        self.last_interaction_frame = Some(now);
        self.interaction_revision = self.interaction_revision.wrapping_add(1);
        true
    }

    fn clear_interaction_wake(&mut self) {
        self.clear_interaction_wake_at(self.sample_unix);
    }

    fn clear_interaction_wake_at(&mut self, unix: f64) {
        self.refine = sky_motion::Refinement::default();
        // Pausing/teardown must not strand the release in a permanently frozen
        // state. Rendering resumes with a fresh time sample and this offset.
        self.commit_releases();
        self.admit_navigation();
        self.visit_navigation(|a| {
            a.nebula.turn_remaining = None;
            a.settle_nebula_navigation(unix);
        });
        self.interaction_pending = false;
        self.last_interaction_frame = None;
    }

    fn admit_navigation(&mut self) {
        self.visit_navigation(|a| a.admit_active_navigation(None));
    }

    fn admit_active_navigation(&mut self, now: Option<Instant>) {
        if self.reset_requested {
            self.reset_requested = false;
            self.reset_active_orientation(CelestialBody::Earth);
            self.reset_active_orientation(CelestialBody::Moon);
            self.sky_offset = CelestialRotation::default();
            self.sky_release = None;
            self.glide = None;
            self.panorama = PanoramaView::default();
            self.requested_panorama = None;
            self.galaxy_overview = None;
            self.galaxy_focus = None;
            self.nebula = NebulaNavigation::default();
        }
        self.earth_zoom
            .sample_at_cursor(now, &mut self.earth_offset);
        self.moon_zoom.sample_at_cursor(now, &mut self.moon_offset);
        if let Some(view) = self.requested_panorama.take()
            && self.nebula.lens.is_none()
        {
            self.panorama = view;
            self.sky_offset = panorama_rotation(self.sample_unix, self.sky_period)
                .inverse()
                .compose(view.orientation());
        }
    }

    fn active_navigation_pending(&self) -> bool {
        self.reset_requested
            || self.nebula.animated()
            || self.glide.is_some()
            || self.requested_panorama.is_some()
            || self.earth_release.is_some()
            || self.moon_release.is_some()
            || self.sky_release.is_some()
            || self.earth_zoom.requested_log != self.earth_zoom.admitted_log
            || self.moon_zoom.requested_log != self.moon_zoom.admitted_log
    }

    /// A covered group must not retain a 60 Hz pointer wake or a frozen release.
    /// Keep other groups' pending navigation and shared groups with any visible
    /// clip intact. Committing hidden state is safe: reveal samples current UTC.
    fn settle_hidden_navigation(&mut self, unix: f64) {
        let visible: std::collections::BTreeSet<_> = (0..self.draw_plan.len())
            .filter(|&index| self.canvas_visible(index))
            .map(|index| self.canvas_group(index).to_owned())
            .collect();
        let original = self.active_navigation.clone();
        let pending = self.interaction_pending;
        if self
            .drag
            .as_ref()
            .is_some_and(|d| !visible.contains(&d.group))
            || self
                .sky_drag
                .as_ref()
                .is_some_and(|d| !visible.contains(&d.group))
        {
            self.end_drag(unix);
        }
        let mut visible_pending = false;
        self.visit_navigation(|a| {
            if visible.contains(&a.active_navigation) {
                visible_pending |= a.active_navigation_pending();
            } else {
                a.commit_active_releases();
                a.admit_active_navigation(None);
                a.nebula.turn_remaining = None;
                a.settle_nebula_navigation(unix);
            }
        });
        self.activate_navigation(&original);
        self.interaction_pending = visible_pending || (pending && self.has_drag());
    }

    fn reset_at(&mut self, root: [f64; 2]) -> bool {
        if self.has_drag() || !self.enabled || self.failed || !self.powered {
            return false;
        }
        let Some(index) = self.pointer_canvas(root) else {
            return false;
        };
        let group = self.canvas_group(index).to_owned();
        self.activate_navigation(&group);
        if self.presented_earth.is_none()
            && self.presented_moon.is_none()
            && self.presented_sky.is_none()
        {
            return false;
        }
        self.nebula.turn_remaining = None;
        // The first secondary click restores the *actual* overview pose and
        // lens; only a subsequent one requests the legacy complete reset.
        if self.canvas_body(index) == CelestialBody::Galaxy && self.galaxy_overview.is_some() {
            self.nebula.after_return = None;
            return self.return_galaxy_overview();
        }
        self.reset_requested = true;
        self.interaction_pending = true;
        self.interaction_revision = self.interaction_revision.wrapping_add(1);
        true
    }

    /// Camera-only updates do not reload surfaces or reset animation clocks.
    fn update_views(&mut self, earth: CelestialView, moon: CelestialView) -> bool {
        let changed = self.earth_view != earth || self.moon_view != moon;
        if self.earth_view != earth {
            self.reset_orientation(CelestialBody::Earth);
        }
        if self.moon_view != moon {
            self.reset_orientation(CelestialBody::Moon);
        }
        self.earth_view = earth;
        self.moon_view = moon;
        changed
    }

    /// An absent mask is conservative for legacy low-level callers. Production
    /// preparation refreshes the complete mask after resolving current layout.
    fn canvas_visible(&self, index: usize) -> bool {
        self.visible_canvases.get(index).copied().unwrap_or(true)
    }

    fn any_canvas_visible(&self) -> bool {
        (0..self.draw_plan.len()).any(|index| self.canvas_visible(index))
    }

    /// Whole-desktop wallpaper readback must not sample clips deliberately
    /// omitted from this renderer's cache/presentation while covered.
    pub(super) fn has_hidden_clips(&self) -> bool {
        self.enabled
            && !self.failed
            && (0..self.draw_plan.len()).any(|index| !self.canvas_visible(index))
    }

    fn body_visible(&self, body: CelestialBody) -> bool {
        (0..self.draw_plan.len())
            .any(|index| self.canvas_visible(index) && self.canvas_body(index) == body)
    }

    fn update_visibility(&mut self, opaque_rects: &[(i32, i32, u32, u32)]) -> bool {
        update_clip_visibility(
            &mut self.visible_canvases,
            self.layout_screen,
            self.draw_plan.iter().map(|canvas| canvas.clip),
            opaque_rects,
        )
    }

    fn canvas_panorama(&self, index: usize) -> PanoramaView {
        let group = self.canvas_group(index);
        if group == self.active_navigation {
            self.panorama
        } else {
            self.navigation_states
                .get(group)
                .map_or_else(PanoramaView::default, |n| n.panorama)
        }
    }

    /// A spanning canvas can expose only its central clip. Test its farthest
    /// corner in GL coordinates, allowing for lunar relief and a filtered limb.
    fn globe_covers_clip(canvas: &AstronomyDraw, radius: f32) -> bool {
        let (x, y, w, h) = canvas.clip;
        let farthest = |axis: usize, start: i32, extent: i32| {
            let offset = start as f32 - canvas.origin[axis] - 0.5 * canvas.size[axis];
            offset.abs().max((offset + extent as f32).abs())
        };
        radius * 0.9935 > farthest(0, x, w).hypot(farthest(1, y, h)) + 4.
    }

    /// Only visible, uncaptured motion contributes. Compute each canvas before
    /// taking the minimum so a covered fast Moon or unrelated large zoom cannot
    /// raise the cadence of the Earth that is actually visible.
    fn frame_interval(&self) -> Option<Duration> {
        self.draw_plan
            .iter()
            .enumerate()
            .filter_map(|(index, canvas)| {
                if !self.canvas_visible(index) {
                    return None;
                }
                let body = self.canvas_body(index);
                let group = self.canvas_group(index);
                let captured = self
                    .drag
                    .as_ref()
                    .is_some_and(|d| d.group == group && d.body == body);
                let focused = if group == self.active_navigation {
                    self.galaxy_focus.is_some()
                } else {
                    self.navigation_states
                        .get(group)
                        .is_some_and(|n| n.galaxy_focus.is_some())
                };
                let radius = canvas.radius * self.canvas_zoom_scale(index, false);
                let moving_sky = self.sky_period != 0
                    && !focused
                    && !self.sky_drag.as_ref().is_some_and(|d| d.group == group)
                    // Only the inscribed polar disc is guaranteed to hide the
                    // sky at every possible orientation of a giant planet.
                    && (body == CelestialBody::Galaxy
                        || !Self::globe_covers_clip(canvas, radius * polar_ratio(body)));
                let period = if captured || body == CelestialBody::Galaxy {
                    None
                } else if body == CelestialBody::Moon {
                    self.moon_view.rotating.then_some(self.moon_period)
                } else {
                    self.earth_view.rotating.then_some(self.earth_period)
                };
                astronomy_frame_interval(
                    radius
                        * if body == CelestialBody::Saturn {
                            2.269
                        } else {
                            1.0
                        },
                    period,
                    moving_sky.then(|| {
                        (
                            canvas.size,
                            self.canvas_panorama(index).fov_degrees(),
                            self.sky_period,
                        )
                    }),
                    matches!(body, CelestialBody::Earth | CelestialBody::Moon),
                )
            })
            .min()
    }

    fn visible_material_pending(&self) -> bool {
        if !self.any_canvas_visible() {
            return false;
        }
        // The GL limit is first known during draw, after this prepare.
        // Keep static canvases awake until the first request can be polled.
        (self.max_texture_edge == 0
            && (self.body_visible(CelestialBody::Mars) || self.body_visible(CelestialBody::Galaxy)))
            || self.sky_pending.is_some()
            || (self.body_visible(CelestialBody::Galaxy) && self.labels_pending())
            || (self.body_visible(CelestialBody::Galaxy)
                && self
                    .deep_sky_atlas
                    .as_ref()
                    .is_some_and(|map| map.pending.is_some()))
            || (self.body_visible(CelestialBody::Earth)
                && (self.pending.is_some()
                    || self.cloud_pending.is_some()
                    || self.earth_detail.pending.is_some()))
            || (self.body_visible(CelestialBody::Moon)
                && (self.moon_pending.is_some() || self.moon_detail.pending.is_some()))
            || self
                .planet_maps
                .iter()
                .any(|(body, map)| map.pending.is_some() && self.body_visible(*body))
    }

    /// Sample one real instant for both bodies on every material repaint.
    /// Timezone changes invalidate the frame, never offset the UTC light clock.
    fn update_clock(
        &mut self,
        now: Instant,
        unix: f64,
        offset_seconds: i32,
        occluded: bool,
        invalidated: bool,
    ) -> bool {
        let timezone_changed = self.sample_offset != offset_seconds;
        self.sample_offset = offset_seconds;
        let active = self.enabled && self.powered && !occluded && self.any_canvas_visible();
        let revealed = active && !self.material_active;
        self.material_active = active;
        if !active {
            self.end_drag(unix);
            self.clear_interaction_wake_at(unix);
        }
        let interaction = self.consume_interaction_at(now, unix);
        // Decoders expose polling slots, not a completion event. Static scenes
        // therefore poll at 1 Hz while a visible material is pending, and stop
        // as soon as adoption/failure clears the slot. Never return a permanent
        // zero deadline just because a decode has not finished yet.
        let interval = self.frame_interval().or_else(|| {
            self.visible_material_pending()
                .then_some(Duration::from_secs(1))
        });
        if let Some(interval) = interval {
            self.clock.set_interval(interval);
        }
        self.clock.set_paused(!active || interval.is_none());
        let tick = self.clock.tick(now);
        let refine = self.refine.take_due(now);
        self.frame_changed =
            invalidated || timezone_changed || revealed || tick || interaction || refine;
        if self.frame_changed {
            self.sample_unix = unix;
            // A second prepare can precede the draw. Keep the refresh
            // latched until the new clip contents are actually published.
            self.cache_refresh = true;
            if invalidated || timezone_changed || revealed {
                self.cache.invalidate();
            }
        }
        self.frame_changed
    }

    /// Material identity for cached wallpaper-only bar measurements. Animation
    /// time is deliberately excluded; samples piggyback on animation frames.
    pub(super) fn bar_metric_source(&self) -> (u64, bool) {
        use std::hash::{Hash, Hasher};
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        (
            self.enabled,
            self.failed,
            self.powered,
            self.texture,
            self.moon_texture,
            self.cloud_texture,
            self.sky_texture,
            &self.layout,
            &self.layout_outputs,
            &self.body_overrides,
            &self.output_identities,
        )
            .hash(&mut hash);
        (self.earth_detail.texture, self.moon_detail.texture).hash(&mut hash);
        self.deep_sky_atlas
            .as_ref()
            .and_then(|map| map.texture)
            .hash(&mut hash);
        (&self.default_scene, &self.presentation, &self.galaxy_guide).hash(&mut hash);
        self.sky_labels
            .as_ref()
            .and_then(|l| l.texture)
            .hash(&mut hash);
        for scene in &self.scene_plan {
            (&scene.scene, &scene.group_key, &scene.connector).hash(&mut hash);
        }
        for (body, map) in &self.planet_maps {
            body.hash(&mut hash);
            (map.texture, map.elevation).hash(&mut hash);
        }
        for view in [self.earth_view, self.moon_view] {
            view.rotating.hash(&mut hash);
            for degrees in [view.latitude, view.longitude, view.roll] {
                degrees.to_bits().hash(&mut hash);
            }
            for component in view.axis {
                component.to_bits().hash(&mut hash);
            }
        }
        (self.earth_period, self.moon_period).hash(&mut hash);
        self.interaction_revision.hash(&mut hash);
        (hash.finish(), self.enabled && self.powered && !self.failed)
    }

    /// Rebuild only on material layout/topology changes, never on ordinary damage.
    fn update_layout(
        &mut self,
        enabled: bool,
        layout: &str,
        screen: (u32, u32),
        outputs: impl Iterator<Item = (i32, i32, u32, u32)> + Clone,
    ) -> bool {
        let a = self;
        let per_output = matches!(
            layout,
            "per-output" | "earth-moon" | "mirror" | "independent"
        );
        let output_count = if enabled && per_output {
            outputs.clone().take(129).count()
        } else {
            0
        };
        let topology_changed = a.layout_outputs.len() != output_count
            || (enabled
                && per_output
                && a.layout_outputs
                    .iter()
                    .zip(outputs.clone())
                    .any(|(old, m)| *old != m));
        let mut layout_changed = a.layout != layout || a.layout_screen != screen;
        if layout_changed || topology_changed || a.enabled != enabled {
            a.layout_outputs.clear();
            if enabled && per_output {
                a.layout_outputs.extend(outputs.take(129));
            }
            let plan = if enabled {
                astronomy_draw_plan(screen, &a.layout_outputs, per_output, None)
            } else {
                Vec::new()
            };
            layout_changed |= a.draw_plan != plan;
            a.draw_plan = plan;
            a.layout.clear();
            a.layout.push_str(layout);
            a.layout_screen = screen;
        }
        layout_changed
    }
    fn update_bodies(
        &mut self,
        overrides: &std::collections::BTreeMap<String, String>,
        layout_changed: bool,
    ) -> bool {
        let a = self;
        let bodies_changed =
            a.identities_changed || a.body_overrides != *overrides || layout_changed;
        if bodies_changed {
            let names: Vec<_> = a
                .draw_plan
                .iter()
                .map(|canvas| {
                    a.output_identities
                        .iter()
                        .find(|(_, x, y, w, h)| {
                            canvas.origin
                                == [*x as f32, a.layout_screen.1 as f32 - *y as f32 - *h as f32]
                                && canvas.size == [*w as f32, *h as f32]
                        })
                        .map(|o| o.0.clone())
                        .unwrap_or_else(|| {
                            format!("geometry:{:?}:{:?}", canvas.origin, canvas.size)
                        })
                })
                .collect();
            a.bodies = celestial_assignments(&names, overrides);
            a.body_overrides = overrides.clone();
            a.identities_changed = false;
        }
        bodies_changed
    }
    fn observe_power(&mut self, now: Instant, reply: Option<bool>) -> bool {
        let powered = reply == Some(true);
        let changed = self.powered != powered;
        self.powered = powered;
        self.last_power_query = Some(now);
        changed
    }

    // Keep only successfully uploaded base maps for a return trip. A tour
    // must not pin the much larger close-up maps or start offscreen decodes.
    fn retain_base_maps(&mut self, keep_earth: bool, keep_moon: bool) {
        self.pending = None;
        self.moon_pending = None;
        if !keep_earth || self.texture.is_none() {
            self.earth_width = 0;
            self.path.clear();
            self.cloud_pending = None;
            self.retired.extend(self.cloud_texture.take());
            self.retired.extend(self.texture.take());
        }
        if !keep_moon {
            self.moon_width = 0;
            self.retired.extend(self.moon_texture.take());
        }
    }

    /// Reserve worker slots only when their first consumer becomes visible.
    /// Keep pending and resident maps across transient occlusion or DPMS sleep.
    fn request_base_maps(&mut self) -> Result<(), &'static str> {
        if !self.enabled || self.failed || !self.powered {
            return Ok(());
        }
        let earth = self.earth_material
            && self.texture.is_none()
            && self.pending.is_none()
            && self.body_visible(CelestialBody::Earth);
        if earth {
            self.path = resolve_earth_texture(&self.configured_path).ok_or("Earth")?;
            self.pending = Some(CelestialWallpapers::load_celestial_map_async(
                self.path.clone(),
                4096,
            ));
        }
        if self.dual_material
            && self.moon_texture.is_none()
            && self.moon_pending.is_none()
            && self.body_visible(CelestialBody::Moon)
        {
            let path = resolve_moon_texture(&self.moon_configured_path).ok_or("Moon")?;
            self.moon_pending = Some(load_moon_map(path, 2048, &self.moon_configured_path));
        }
        // A custom Earth texture owns both hemispheres. Optional layers
        // are attempted once per material, including missing or failed maps.
        if earth && self.configured_path.is_empty() {
            self.cloud_pending = CelestialWallpapers::load_earth_layers_async();
        }
        if !self.sky_attempted && self.any_canvas_visible() {
            self.sky_attempted = true;
            if let Some(path) = resolve_sky_texture() {
                self.sky_path = path.clone();
                self.sky_pending = Some(CelestialWallpapers::load_astronomy_sky_async(
                    path,
                    self.max_texture_edge,
                ));
            }
        }
        Ok(())
    }

    /// Request each optional high-resolution image at most once per material.
    /// The shared worker bounds concurrent decoders and never performs I/O on
    /// pointer events. Do not upsample a small custom map or a low-capacity GPU.
    fn request_details(&mut self) {
        if !self.enabled || self.failed || !self.powered || self.draw_plan.is_empty() {
            return;
        }
        let edge = self.max_texture_edge.min(8192) & !1;
        if edge == 0 {
            return;
        }
        let mut earth_zoom = 0.0_f32;
        let mut moon_zoom = 0.0_f32;
        for index in 0..self.draw_plan.len() {
            if !self.canvas_visible(index) {
                continue;
            }
            match self.canvas_body(index) {
                CelestialBody::Earth => {
                    earth_zoom = earth_zoom.max(self.canvas_zoom_scale(index, false))
                }
                CelestialBody::Moon => {
                    moon_zoom = moon_zoom.max(self.canvas_zoom_scale(index, false))
                }
                _ => {}
            }
        }
        if earth_zoom > 1.3 && !self.earth_detail.attempted {
            self.earth_detail.attempted = true;
            if edge > self.earth_width && !self.path.is_empty() {
                let path = self.path.clone();
                self.earth_detail.pending =
                    Some(wallpaper::DeferredWallpaperLoad::new(move |cancelled| {
                        decode_celestial_map(&path, edge, 8192, cancelled)
                    }));
            }
        }
        // A zoom can be admitted before the first base upload sets moon_width.
        // The next visible lunar tick will retry once that width is known.
        if moon_zoom > 1.3 && self.moon_width != 0 && !self.moon_detail.attempted {
            self.moon_detail.attempted = true;
            if edge > self.moon_width.max(2048)
                && let Some(path) = resolve_moon_detail_texture(&self.moon_configured_path)
            {
                self.moon_detail.pending =
                    Some(load_moon_map(path, edge, &self.moon_configured_path));
            }
        }
    }

    fn labels_pending(&self) -> bool {
        self.sky_labels
            .as_ref()
            .is_some_and(|l| l.pending.is_some())
    }

    fn retire_labels(&mut self) {
        if let Some(labels) = self.sky_labels.take() {
            self.retired.extend(labels.texture);
        }
    }

    fn request_labels(&mut self) -> bool {
        let wanted = self.enabled
            && !self.failed
            && self.galaxy_guide == "atlas"
            && self.bodies.contains(&CelestialBody::Galaxy);
        if !wanted && self.sky_labels.is_none() {
            return false;
        }
        let config = crate::config::CONFIG.load();
        let font = config.system_ui_font();
        let stale = self
            .sky_labels
            .as_ref()
            .is_some_and(|l| !wanted || l.font != font);
        if stale {
            self.retire_labels();
            self.cache.invalidate();
        }
        if wanted
            && self.powered
            && self.body_visible(CelestialBody::Galaxy)
            && self.sky_labels.is_none()
        {
            self.sky_labels = Some(sky_labels::SkyLabels::request(font));
            return true;
        }
        stale
    }

    fn request_planet_maps(&mut self) {
        if !self.enabled || self.failed || !self.powered {
            return;
        }
        if !self.bodies.contains(&CelestialBody::Galaxy) {
            if let Some(map) = self.deep_sky_atlas.take() {
                self.retired.extend(map.texture);
            }
        } else if self.body_visible(CelestialBody::Galaxy) && self.max_texture_edge != 0 {
            let edge = self.max_texture_edge.min(4096);
            self.deep_sky_atlas.get_or_insert_with(|| AtlasMap {
                pending: resolve_deep_sky_texture().map(|path| {
                    crate::backend::compositor_common::wallpaper_decode::load_wallpaper(
                        &path,
                        edge,
                        edge * 3 / 4,
                        WallpaperMode::Fit,
                    )
                }),
                texture: None,
            });
        }
        // A covered canvas still owns its texture. Only retire maps that
        // have left the layout, and start decoding new ones on first reveal.
        let mut wanted = smallvec::SmallVec::<[CelestialBody; 8]>::new();
        for &body in &self.bodies {
            if !matches!(
                body,
                CelestialBody::Earth | CelestialBody::Moon | CelestialBody::Galaxy
            ) && !wanted.contains(&body)
            {
                wanted.push(body);
            }
        }
        self.planet_maps.retain(|body, map| {
            if wanted.contains(body) {
                true
            } else {
                self.retired.extend(map.textures());
                false
            }
        });
        wanted.sort_unstable();
        for body in wanted {
            if self.planet_maps.contains_key(&body) || !self.body_visible(body) {
                continue;
            }
            // The first draw supplies the GL limit needed by the MOLA worker.
            if body == CelestialBody::Mars && self.max_texture_edge == 0 {
                continue;
            }
            self.planet_maps
                .insert(body, PlanetMap::request(body, self.max_texture_edge));
        }
    }

    fn select_frame_group(&mut self, group: &str, restore: &mut Option<String>) {
        if self.active_navigation != group {
            restore.get_or_insert_with(|| self.active_navigation.clone());
            self.activate_navigation(group);
        }
    }

    fn material_frames(&mut self) -> Vec<AstronomyFrame> {
        let mut restore = None;
        let mut frames = std::mem::take(&mut self.frame_scratch);
        let mut written = 0;
        for index in 0..self.draw_plan.len() {
            if !self.canvas_visible(index) {
                continue;
            }
            let body = self.canvas_body(index);
            let mut group = frames
                .get_mut(written)
                .map(|frame| std::mem::take(&mut frame.group))
                .unwrap_or_default();
            self.canvas_group(index).clone_into(&mut group);
            self.select_frame_group(&group, &mut restore);
            // Galaxy has no body surface. Its camera is the panorama, so
            // Earth's decorative rotation must not dirty a stationary sky.
            let basis = if body == CelestialBody::Galaxy {
                CelestialRotation::default().matrix()
            } else {
                self.body_matrix(body, self.sample_unix)
            };
            let light = match body {
                CelestialBody::Earth => solar_direction(self.sample_unix),
                CelestialBody::Moon => {
                    transform_direction(&basis, lunar_phase_light(self.sample_unix))
                }
                // Oblique studio lighting reveals the canyon walls without
                // shifting the terminator as the user zooms.
                CelestialBody::Mars => transform_direction(&basis, [0.68, 0.68, 0.274_226_2]),
                // A fixed display light reveals mapped surfaces. These closeups
                // do not claim an IAU body-fixed ephemeris/observer position.
                _ => transform_direction(&basis, [0.48, 0.25, 0.841_486_75]),
            };
            let sky = self.sky_view(self.sample_unix);
            let nebula = self.nebula.projected_view(sky);
            let frame = AstronomyFrame {
                moving: self.refine.moving(&group, body)
                    || (body == CelestialBody::Galaxy
                        && (self.nebula.animated() || self.glide.is_some())),
                observer: self.observer(),
                canvas: self.draw_plan[index].clone(),
                body,
                group,
                basis,
                light,
                light_at: if matches!(body, CelestialBody::Earth | CelestialBody::Moon) {
                    self.sample_unix
                } else {
                    0.
                },
                sky,
                zoom: self.body_zoom(body).scale(),
                galaxy_focus: (body == CelestialBody::Galaxy)
                    .then_some(self.galaxy_focus)
                    .flatten(),
                nebula,
                nebula_blend: self.nebula.blend,
            };
            if written < frames.len() {
                frames[written] = frame;
            } else {
                frames.push(frame);
            }
            written += 1;
        }
        frames.truncate(written);
        if let Some(group) = restore {
            self.activate_navigation(&group);
        }
        frames
    }

    fn record_presented(&mut self, frames: &[AstronomyFrame]) {
        let mut restore = None;
        for frame in frames {
            self.select_frame_group(&frame.group, &mut restore);
            if frame.body == CelestialBody::Moon {
                self.presented_moon = Some(frame.basis);
                self.moon_zoom.presented = Some(frame.zoom);
            } else if frame.body != CelestialBody::Galaxy {
                self.presented_earth = Some(frame.basis);
                self.earth_zoom.presented = Some(frame.zoom);
            }
            self.presented_sky = Some(frame.sky);
            self.presented_observer = frame.observer;
            if frame.body == CelestialBody::Galaxy {
                self.nebula.presented = Some(NebulaView {
                    distance: self.nebula.view.distance,
                    ..frame.nebula
                });
            }
        }
        if let Some(group) = restore {
            self.activate_navigation(&group);
        }
    }

    fn finish_material_frames(&mut self, mut frames: Vec<AstronomyFrame>, cached: bool) {
        self.record_presented(&frames);
        if cached {
            std::mem::swap(&mut self.cached_frames, &mut frames);
            self.cache_refresh = false;
        }
        self.frame_scratch = frames;
    }

    pub(super) fn deadline(&self, now: Instant) -> Option<Duration> {
        if !self.enabled || self.failed {
            return None;
        }
        let query = self.last_power_query.map_or(Duration::ZERO, |last| {
            POWER_QUERY_INTERVAL.saturating_sub(now.saturating_duration_since(last))
        });
        Some(
            [
                Some(query),
                self.clock.deadline(now),
                self.interaction_deadline(now),
                self.refine.deadline(now),
            ]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(query),
        )
    }
    pub(super) fn due(&self) -> bool {
        self.deadline(Instant::now()) == Some(Duration::ZERO)
    }
    fn take_failed_material(&mut self) -> [Option<glow::Texture>; 6] {
        self.end_drag(self.sample_unix);
        self.clear_interaction_wake();
        self.clear_presented();
        if let Some(map) = self.deep_sky_atlas.take() {
            self.retired.extend(map.texture);
        }
        self.retire_labels();
        for (_, map) in std::mem::take(&mut self.planet_maps) {
            self.retired.extend(map.textures());
        }
        self.pending = None;
        self.moon_pending = None;
        self.cloud_pending = None;
        self.sky_pending = None;
        self.earth_detail.pending = None;
        self.moon_detail.pending = None;
        self.failed = true;
        [
            self.texture.take(),
            self.moon_texture.take(),
            self.cloud_texture.take(),
            self.sky_texture.take(),
            self.earth_detail.texture.take(),
            self.moon_detail.texture.take(),
        ]
    }

    /// A terminal image or program failure must not strand GPU allocations once wakes stop.
    unsafe fn fail_material(&mut self, gl: &glow::Context) {
        unsafe {
            self.programs.cleanup(gl);
            self.cache.cleanup(gl);
            self.motion_buffer.cleanup(gl);
        }
        for texture in self.take_failed_material().into_iter().flatten() {
            unsafe {
                gl.delete_texture(texture);
            }
        }
        for texture in self.retired.drain(..) {
            unsafe {
                gl.delete_texture(texture);
            }
        }
    }

    pub(super) unsafe fn cleanup(&mut self, gl: &glow::Context) {
        self.drag = None;
        self.sky_drag = None;
        self.clear_interaction_wake();
        self.clear_presented();
        if let Some(map) = self.deep_sky_atlas.take() {
            self.retired.extend(map.texture);
        }
        self.retire_labels();
        for (_, map) in std::mem::take(&mut self.planet_maps) {
            self.retired.extend(map.textures());
        }
        unsafe {
            self.cache.cleanup(gl);
            self.motion_buffer.cleanup(gl);
        }
        self.pending = None;
        self.moon_pending = None;
        self.cloud_pending = None;
        self.sky_pending = None;
        self.earth_detail.pending = None;
        self.moon_detail.pending = None;
        unsafe {
            for tex in self
                .retired
                .drain(..)
                .chain(self.texture.take())
                .chain(self.moon_texture.take())
                .chain(self.cloud_texture.take())
                .chain(self.sky_texture.take())
                .chain(self.earth_detail.texture.take())
                .chain(self.moon_detail.texture.take())
            {
                gl.delete_texture(tex);
            }
            self.programs.cleanup(gl);
        }
    }
}

impl CelestialWallpapers {
    pub(crate) fn astronomy_locate(&mut self, connector: Option<&str>, key: &str) {
        if let Some(target) = sky_catalog::destination(key) {
            self.end_tour();
            self.astronomy_wallpaper.destination = Some((connector.map(str::to_owned), target));
            self.needs_render = true;
        }
    }

    pub(super) fn astronomy_interaction_available(&self) -> bool {
        let a = &self.astronomy_wallpaper;
        a.enabled
            && !a.failed
            && a.powered
            && !a.identities_changed
            && a.layout_screen == (self.screen_w, self.screen_h)
            && a.config_matches(self.effective_behavior(crate::config::CONFIG.load().behavior()))
            && (!matches!(
                a.layout.as_str(),
                "per-output" | "earth-moon" | "mirror" | "independent"
            ) || self
                .monitor_rects
                .iter()
                .copied()
                .eq(a.layout_outputs.iter().copied()))
    }

    // The incoming camera can already have a hit map while the old scene is
    // still opaque. Match the solar controller and guard just the fading group.
    fn astronomy_transition_at(&self, root: [f64; 2]) -> bool {
        let a = &self.astronomy_wallpaper;
        self.transition.active()
            && a.pointer_canvas(root)
                .is_some_and(|index| self.transition.covers(a.draw_plan[index].clip))
    }

    /// The WM admits unmodified primary-button desktop presses and owns the
    /// pointer grab. The renderer selects the body actually visible at that point.
    pub(crate) fn astronomy_begin_drag(&mut self, root_x: f64, root_y: f64) -> bool {
        self.astronomy_interaction_available()
            && !self.astronomy_transition_at([root_x, root_y])
            && self.astronomy_wallpaper.begin_drag([root_x, root_y])
    }

    pub(crate) fn astronomy_drag_active(&self) -> bool {
        self.astronomy_wallpaper.has_drag() && self.astronomy_interaction_available()
    }

    pub(crate) fn astronomy_drag_motion(&mut self, root_x: f64, root_y: f64) -> bool {
        if !self.astronomy_drag_active() || !self.astronomy_wallpaper.drag_motion([root_x, root_y])
        {
            self.astronomy_end_drag(AstronomyDragEnd::Cancel);
            return false;
        }
        // deadline()/due() already join the compositor's wakeup and unchanged
        // gates. Do not set needs_render for every high-frequency MotionNotify.
        true
    }

    pub(crate) fn astronomy_end_drag(&mut self, end: AstronomyDragEnd) {
        let a = &self.astronomy_wallpaper;
        let tap = if end == AstronomyDragEnd::Click
            && self.touring()
            && self.astronomy_interaction_available()
        {
            a.drag.as_ref().map(|d| d.canvas.clip).or_else(|| {
                a.sky_drag
                    .as_ref()
                    .filter(|d| !d.moved && d.candidate.is_none())
                    .map(|d| d.canvas.clip)
            })
        } else {
            None
        };
        self.astronomy_wallpaper
            .finish_drag(wall_clock_seconds(SystemTime::now()), end);
        if let Some(clip) = tap {
            self.tap_tour_title(clip);
        }
    }

    pub(crate) fn astronomy_abort_drag(&mut self) {
        self.astronomy_wallpaper.abort_drag();
    }

    /// Positive wheel detents approach the globe under the pointer. Texture
    /// loading, ordinary desktop bindings and active grabs keep their priority.
    pub(crate) fn astronomy_zoom(&mut self, root_x: f64, root_y: f64, steps: f64) -> bool {
        if !self.astronomy_interaction_available() {
            return false;
        }
        let root = [root_x, root_y];
        if self.astronomy_transition_at(root) {
            return true;
        }
        let a = &mut self.astronomy_wallpaper;
        let immersive = self.tour.as_ref().is_some_and(|t| {
            a.pointer_canvas(root).is_some_and(|index| {
                a.scene_plan
                    .iter()
                    .any(|c| c.connector == t.connector && c.group_key == a.canvas_group(index))
            })
        });
        a.zoom_gesture(root, steps, immersive)
    }

    /// Reset the scene under the pointer, including every output in its group.
    /// The physical UTC illumination sample remains unchanged.
    pub(crate) fn astronomy_reset(&mut self, root_x: f64, root_y: f64) -> bool {
        self.astronomy_interaction_available()
            && (self.astronomy_transition_at([root_x, root_y])
                || self.astronomy_wallpaper.reset_at([root_x, root_y]))
    }

    fn poll_astronomy_detail(
        gl: &glow::Context,
        detail: &mut AstronomyDetail,
        base_width: u32,
    ) -> bool {
        let Some(load) = detail.pending.as_ref() else {
            return false;
        };
        match load.try_recv() {
            Ok(data) => {
                detail.pending = None;
                if data.width != data.height.saturating_mul(2) || data.width <= base_width {
                    return false;
                }
                let Some((texture, _, _)) = gl_material::upload_wallpaper_texture(gl, &data) else {
                    log::warn!("astronomy wallpaper: detail upload unavailable; keeping base map");
                    return false;
                };
                if !unsafe {
                    procedural_wallpaper_cache::prepare_equirectangular_texture(gl, texture)
                } {
                    // A valid base-level image remains usable without mipmaps.
                    log::warn!("astronomy wallpaper: detail mipmaps unavailable");
                }
                detail.texture = Some(texture);
                true
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                detail.pending = None;
                log::warn!("astronomy wallpaper: detail image unavailable; keeping base map");
                false
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => false,
        }
    }

    pub(super) fn load_astronomy_sky_async(
        path: String,
        max_edge: u32,
    ) -> wallpaper::DeferredWallpaperLoad {
        wallpaper::DeferredWallpaperLoad::new(move |cancelled| {
            decode_astronomy_sky(&path, max_edge, cancelled)
        })
    }

    /// Both renderers share one bounded worker slot per Earth layer texture.
    pub(super) fn load_earth_layers_async() -> Option<wallpaper::DeferredWallpaperLoad> {
        let cloud = resolve_cloud_texture();
        let night = resolve_earth_night_texture();
        if cloud.is_none() && night.is_none() {
            return None;
        }
        Some(wallpaper::DeferredWallpaperLoad::new(move |cancelled| {
            decode_earth_layers(cloud.as_deref(), night.as_deref(), 2048, cancelled)
        }))
    }

    /// Decode at native resolution and only shrink to the GPU/source budget.
    /// This avoids inventing resolution or wasting VRAM on small observed maps.
    pub(super) fn load_celestial_map_async(
        path: String,
        max_edge: u32,
    ) -> wallpaper::DeferredWallpaperLoad {
        wallpaper::DeferredWallpaperLoad::new(move |cancelled| {
            decode_celestial_map(&path, max_edge, 8192, cancelled)
        })
    }

    pub(crate) fn set_astronomy_output_identities(
        &mut self,
        outputs: &[crate::backend::api::OutputInfo],
    ) {
        let mut identities: Vec<_> = outputs
            .iter()
            .take(128)
            .filter(|o| o.width > 0 && o.height > 0)
            .map(|o| {
                let connector = if o.identity.connector.is_empty() {
                    &o.name
                } else {
                    &o.identity.connector
                };
                (connector.clone(), o.x, o.y, o.width as u32, o.height as u32)
            })
            .collect();
        // Mirrors with different connector names choose the first name consistently.
        identities.sort_unstable();
        self.set_solar_output_identities(&identities);
        let a = &mut self.astronomy_wallpaper;
        if a.output_identities != identities {
            a.output_identities = identities;
            a.identities_changed = true;
            self.end_tour();
            self.needs_render = true;
        }
    }

    /// CPU-only maintenance, deliberately before fullscreen/unchanged gates.
    pub(super) fn prepare_astronomy_wallpaper(
        &mut self,
        behavior: &crate::config::BehaviorConfig,
        power: &mut impl FnMut() -> Option<bool>,
        opaque_rects: &[(i32, i32, u32, u32)],
        tour_connector: Option<&str>,
    ) -> bool {
        let now = Instant::now();
        let touring = tour_connector.is_some();
        let enabled = behavior.wallpaper_effect == "astronomy";
        let configured = &behavior.wallpaper_earth_texture;
        let layout = &behavior.wallpaper_astronomy_layout;
        let sample_unix = if enabled {
            wall_clock_seconds(SystemTime::now())
        } else {
            0.0
        };
        let use_system_zone = enabled && behavior.wallpaper_astronomy_timezone == "system";
        let system_offset = if use_system_zone {
            chrono::TimeZone::timestamp_opt(&chrono::Local, sample_unix.floor() as i64, 0)
                .single()
                .map(|time| time.offset().local_minus_utc())
        } else {
            None
        };
        let offset_seconds = presentation_offset(
            use_system_zone,
            behavior.wallpaper_timezone_offset_hours,
            system_offset,
        );
        let a = &mut self.astronomy_wallpaper;
        if a.has_drag() && !a.config_matches(behavior) {
            a.end_drag(wall_clock_seconds(SystemTime::now()));
        }
        let layout_changed = a.update_layout(
            enabled,
            layout,
            (self.screen_w, self.screen_h),
            self.monitor_rects.iter().copied(),
        );
        let moon_configured = &behavior.wallpaper_moon_texture;
        let overrides = &behavior.wallpaper_astronomy_bodies;
        let assignments_changed = a.update_bodies(overrides, layout_changed);
        let scenes_changed =
            a.update_scene_plan(behavior, enabled, assignments_changed || layout_changed);
        let bodies_changed = assignments_changed || scenes_changed;
        let visibility_changed = a.update_visibility(opaque_rects);
        if visibility_changed {
            a.settle_hidden_navigation(sample_unix);
        }
        let occluded = !a.any_canvas_visible();
        let dual = a.bodies.contains(&CelestialBody::Moon);
        let earth_required = a.bodies.contains(&CelestialBody::Earth);
        if layout_changed || bodies_changed {
            a.end_drag(sample_unix);
            a.clear_presented();
        }
        let (earth_view, moon_view) = configured_views(behavior);
        let view_changed = a.update_views(earth_view, moon_view);
        let sky_changed = a.sky_period != behavior.wallpaper_sky_rotation_minutes;
        if sky_changed {
            a.reset_sky();
        }
        a.sky_period = behavior.wallpaper_sky_rotation_minutes;
        let earth_period_changed = a.earth_period != behavior.wallpaper_earth_rotation_minutes;
        let moon_period_changed = a.moon_period != behavior.wallpaper_moon_rotation_minutes;
        let periods_changed = sky_changed || earth_period_changed || moon_period_changed;
        if earth_period_changed {
            a.reset_orientation(CelestialBody::Earth);
        }
        if moon_period_changed {
            a.reset_orientation(CelestialBody::Moon);
        }
        a.earth_period = behavior.wallpaper_earth_rotation_minutes;
        a.moon_period = behavior.wallpaper_moon_rotation_minutes;
        let mut changed = a.enabled != enabled
            || a.configured_path != *configured
            || a.moon_configured_path != *moon_configured
            || a.dual_material != dual
            || a.earth_material != earth_required
            || (!touring
                && ((!earth_required && a.texture.is_some())
                    || (!dual && a.moon_texture.is_some())));
        if changed {
            a.end_drag(sample_unix);
            a.clear_presented();
            a.cache.invalidate();
            a.enabled = enabled;
            if !enabled {
                if let Some(map) = a.deep_sky_atlas.take() {
                    a.retired.extend(map.texture);
                }
                for (_, map) in std::mem::take(&mut a.planet_maps) {
                    a.retired.extend(map.textures());
                }
            }
            a.retain_base_maps(
                enabled
                    && !a.failed
                    && (earth_required || touring)
                    && a.configured_path == *configured,
                enabled
                    && !a.failed
                    && (dual || touring)
                    && a.moon_configured_path == *moon_configured,
            );
            a.configured_path = configured.clone();
            a.moon_configured_path = moon_configured.clone();
            a.dual_material = dual;
            a.earth_material = earth_required;
            // The all-sky atlas is independent of Earth and Moon materials.
            // Keep a successful decode when switching between celestial bodies.
            if !enabled || a.failed || a.sky_texture.is_none() {
                a.sky_pending = None;
                a.retired.extend(a.sky_texture.take());
                a.sky_path.clear();
                a.sky_attempted = false;
            }
            a.retired.extend(a.earth_detail.texture.take());
            a.retired.extend(a.moon_detail.texture.take());
            a.earth_detail = AstronomyDetail::default();
            a.moon_detail = AstronomyDetail::default();
            a.failed = false;
            a.last_power_query = None;
            a.clock = WallpaperClock::default();
        }
        let power_changed = if a.enabled
            && !a.failed
            && a.last_power_query
                .is_none_or(|last| now.saturating_duration_since(last) >= POWER_QUERY_INTERVAL)
        {
            a.observe_power(now, power())
        } else {
            false
        };
        if let Err(body) = a.request_base_maps() {
            a.failed = true;
            changed = true;
            log::warn!("astronomy wallpaper: {body} texture unavailable; keeping static wallpaper");
        }
        if !a.enabled || a.failed {
            a.destination = None;
            a.retire_labels();
            a.clear_interaction_wake();
            return changed || layout_changed || bodies_changed || periods_changed || view_changed;
        }

        let motion_changed = a.set_reduced_motion(!crate::config::CONFIG.load().motion_enabled());
        let guide_changed = a.request_labels();
        let destination_changed = a.apply_destination(sample_unix);
        if self.transition.awaiting_material()
            && let Some(connector) = tour_connector
        {
            a.defer_field_launch(connector, now);
        }
        let invalidated = changed
            || guide_changed
            || motion_changed
            || destination_changed
            || layout_changed
            || bodies_changed
            || periods_changed
            || view_changed
            || power_changed
            || visibility_changed;
        // Static planet scenes need the pending slot visible to update_clock
        // on this same preparation; otherwise first adoption waits for DPMS.
        if !occluded {
            a.request_planet_maps();
        }
        let changed = a.update_clock(now, sample_unix, offset_seconds, occluded, invalidated);
        if !occluded {
            // Earth/Moon already retain the 1 Hz physical-light floor. Detail
            // requests must see navigation admitted by update_clock above.
            a.request_details();
        }
        changed
    }

    /// Called with a current context, after the normal static wallpaper pass.
    pub(super) fn draw_astronomy_wallpaper(
        &mut self,
        gl: &glow::Context,
        quad_vao: glow::VertexArray,
        cache_ten_bit: bool,
        repair: Option<(i32, i32, i32, i32)>,
    ) {
        let a = &mut self.astronomy_wallpaper;
        unsafe {
            for tex in a.retired.drain(..) {
                gl.delete_texture(tex);
            }
        }
        if a.failed {
            unsafe {
                a.fail_material(gl);
            }
            return;
        }
        if !a.enabled || a.draw_plan.is_empty() {
            unsafe {
                a.cache.cleanup(gl);
                a.motion_buffer.cleanup(gl);
            }
            return;
        }
        if !a.powered || !a.any_canvas_visible() {
            // A covered or suspended scene has no final refinement tick.
            // Retire the transient target now while the GL context is current.
            unsafe { a.motion_buffer.cleanup(gl) };
            return;
        }
        // First adoption changes the entire material, so wait for a frame
        // whose prepare step already requested full repair/blur invalidation.
        // Unrelated client damage between animation ticks must stay static.
        let earth_visible = a.body_visible(CelestialBody::Earth);
        let moon_visible = a.body_visible(CelestialBody::Moon);
        let required_pending =
            (earth_visible && a.pending.is_some()) || (moon_visible && a.moon_pending.is_some());
        if required_pending {
            // A material switch can interrupt an active gesture. Both the
            // frame gate and the individual decode polls below may return.
            unsafe { a.motion_buffer.cleanup(gl) };
        }
        if a.max_texture_edge == 0 {
            a.max_texture_edge =
                unsafe { gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE) }.max(0) as u32;
            if a.body_visible(CelestialBody::Mars) || a.body_visible(CelestialBody::Galaxy) {
                a.request_planet_maps();
            }
        }
        let (may_draw, poll_optional) = material_load_frame(
            required_pending,
            a.cloud_pending.is_some()
                || a.labels_pending()
                || a.sky_pending.is_some()
                || a.earth_detail.pending.is_some()
                || a.moon_detail.pending.is_some()
                || a.planet_maps.values().any(|map| map.pending.is_some())
                || a.deep_sky_atlas
                    .as_ref()
                    .is_some_and(|map| map.pending.is_some()),
            a.frame_changed,
        );
        if !may_draw {
            return;
        }
        // Upload helpers bind the active unit; compositor convention is unit zero.
        unsafe { gl.active_texture(glow::TEXTURE0) };
        if let Some(load) = a.pending.as_ref().filter(|_| earth_visible) {
            match load.try_recv() {
                Ok(data) => {
                    a.cache.invalidate();
                    a.pending = None;
                    if data.width != data.height.saturating_mul(2) {
                        log::warn!(
                            "astronomy wallpaper: Earth texture must be equirectangular 2:1; keeping static wallpaper"
                        );
                        unsafe {
                            a.fail_material(gl);
                        }
                        return;
                    }
                    a.texture = gl_material::upload_wallpaper_texture(gl, &data).map(|v| v.0);
                    if a.texture.is_none() {
                        unsafe {
                            a.fail_material(gl);
                        }
                        return;
                    }
                    a.earth_width = data.width;
                    if let Some(texture) = a.texture
                        && !unsafe {
                            procedural_wallpaper_cache::prepare_equirectangular_texture(gl, texture)
                        }
                    {
                        log::warn!(
                            "astronomy wallpaper: mipmaps unavailable; retaining base texture"
                        );
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    a.pending = None;
                    unsafe {
                        a.fail_material(gl);
                    }
                    log::warn!("astronomy wallpaper: Earth image failed; keeping static wallpaper");
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
            }
        }
        if let Some(load) = a.moon_pending.as_ref().filter(|_| moon_visible) {
            match load.try_recv() {
                Ok(data) => {
                    a.cache.invalidate();
                    a.moon_pending = None;
                    if data.width != data.height.saturating_mul(2) {
                        log::warn!(
                            "astronomy wallpaper: Moon texture must be equirectangular 2:1; keeping static wallpaper"
                        );
                        unsafe {
                            a.fail_material(gl);
                        }
                        return;
                    }
                    a.moon_texture = gl_material::upload_wallpaper_texture(gl, &data).map(|v| v.0);
                    if a.moon_texture.is_none() {
                        unsafe {
                            a.fail_material(gl);
                        }
                        return;
                    }
                    a.moon_width = data.width;
                    if let Some(texture) = a.moon_texture
                        && !unsafe {
                            procedural_wallpaper_cache::prepare_equirectangular_texture(gl, texture)
                        }
                    {
                        log::warn!(
                            "astronomy wallpaper: mipmaps unavailable; retaining base texture"
                        );
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    a.moon_pending = None;
                    unsafe {
                        a.fail_material(gl);
                    }
                    log::warn!("astronomy wallpaper: Moon image failed; keeping static wallpaper");
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
            }
        }
        if let Some(load) = a
            .cloud_pending
            .as_ref()
            .filter(|_| poll_optional && earth_visible)
        {
            match load.try_recv() {
                Ok(data) => {
                    a.cache.invalidate();
                    a.cloud_pending = None;
                    if data.width == data.height.saturating_mul(2) {
                        a.cloud_texture =
                            gl_material::upload_wallpaper_texture(gl, &data).map(|v| v.0);
                        if let Some(texture) = a.cloud_texture
                            && !unsafe {
                                procedural_wallpaper_cache::prepare_equirectangular_texture(
                                    gl, texture,
                                )
                            }
                        {
                            log::warn!(
                                "astronomy wallpaper: mipmaps unavailable; retaining base texture"
                            );
                        }
                    }
                    // Optional Earth layers may fail without disabling either required surface.
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    a.cloud_pending = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(load) = a.sky_pending.as_ref().filter(|_| poll_optional) {
            match load.try_recv() {
                Ok(data) => {
                    a.cache.invalidate();
                    a.sky_pending = None;
                    if a.max_texture_edge != 0 && data.width > a.max_texture_edge {
                        // A first decode may precede the first current GL
                        // context. Requeue once at the observed GPU limit;
                        // do not resize or reopen the source on the render thread.
                        a.sky_pending = Some(Self::load_astronomy_sky_async(
                            a.sky_path.clone(),
                            a.max_texture_edge,
                        ));
                    } else if data.width == data.height.saturating_mul(2) {
                        a.sky_texture =
                            gl_material::upload_wallpaper_texture(gl, &data).map(|v| v.0);
                        if let Some(texture) = a.sky_texture
                            && !unsafe {
                                procedural_wallpaper_cache::prepare_equirectangular_texture(
                                    gl, texture,
                                )
                            }
                        {
                            log::warn!(
                                "astronomy wallpaper: mipmaps unavailable; retaining base texture"
                            );
                        }
                    }
                    // Optional sky may fail without disabling either required surface.
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    a.sky_pending = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if poll_optional {
            let galaxy_visible = a.body_visible(CelestialBody::Galaxy);
            if galaxy_visible && a.sky_labels.as_mut().is_some_and(|labels| labels.poll(gl)) {
                a.cache.invalidate();
            }
            if let Some(map) = a.deep_sky_atlas.as_mut().filter(|_| galaxy_visible) {
                if let Some(load) = map.pending.as_ref() {
                    match load.try_recv() {
                        Ok(data) => {
                            map.pending = None;
                            if data.width * 3 == data.height * 4 {
                                map.texture =
                                    gl_material::upload_wallpaper_texture(gl, &data).map(|v| v.0);
                                if let Some(texture) = map.texture {
                                    unsafe {
                                        procedural_wallpaper_cache::prepare_equirectangular_texture(
                                            gl, texture,
                                        );
                                    }
                                    a.cache.invalidate();
                                }
                            }
                        }
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => map.pending = None,
                        Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    }
                }
            }
            let earth_changed = earth_visible
                && Self::poll_astronomy_detail(gl, &mut a.earth_detail, a.earth_width);
            let moon_changed =
                moon_visible && Self::poll_astronomy_detail(gl, &mut a.moon_detail, a.moon_width);
            if earth_changed || moon_changed {
                a.cache.invalidate();
            }
            let visible_bodies: std::collections::BTreeSet<_> = (0..a.draw_plan.len())
                .filter(|&index| a.canvas_visible(index))
                .map(|index| a.canvas_body(index))
                .collect();
            for (body, map) in &mut a.planet_maps {
                if visible_bodies.contains(body) && map.poll(gl) {
                    a.cache.invalidate();
                }
            }
        }
        if (earth_visible && a.texture.is_none()) || (moon_visible && a.moon_texture.is_none()) {
            unsafe { a.motion_buffer.cleanup(gl) };
            return;
        }
        let cached = unsafe {
            a.cache
                .ensure(gl, self.screen_w, self.screen_h, cache_ten_bit)
        };
        let reusable = cached && a.cache.valid();
        if reusable && !a.cache_refresh {
            unsafe {
                a.cache.present(
                    gl,
                    a.draw_plan
                        .iter()
                        .enumerate()
                        .filter(|(index, _)| a.canvas_visible(*index))
                        .map(|(_, canvas)| canvas.clip),
                );
            }
            return;
        }
        let mut frames = a.material_frames();
        if reusable {
            for (frame, old) in frames.iter_mut().zip(&a.cached_frames) {
                frame.retain_light(old);
            }
        }
        for frame in &frames {
            if let Err(error) = unsafe { a.programs.ensure(gl, frame.body) } {
                unsafe {
                    a.fail_material(gl);
                }
                log::warn!("astronomy wallpaper shader failed; keeping static wallpaper: {error}");
                return;
            }
        }
        let cache_state = cached.then(|| unsafe { a.cache.begin(gl) });
        let repair = if cached { None } else { repair };
        // Earth/Moon-only layouts also use this target. Reuse its allocation
        // throughout a gesture and release it on the final native repaint.
        let motion_texture = if cached
            && a.programs.software()
            && let Some(size) = motion_capacity(&frames)
        {
            unsafe { a.motion_buffer.motion_target(gl, size, cache_ten_bit) }
        } else {
            unsafe { a.motion_buffer.cleanup(gl) };
            None
        };
        unsafe {
            let mut bound = None;
            let elevation = a
                .planet_maps
                .get(&CelestialBody::Mars)
                .and_then(|map| map.elevation);
            gl.active_texture(glow::TEXTURE4);
            gl.bind_texture(glow::TEXTURE_2D, elevation);
            let deep_sky_texture = a.deep_sky_atlas.as_ref().and_then(|map| map.texture);
            gl.active_texture(glow::TEXTURE3);
            gl.bind_texture(glow::TEXTURE_2D, deep_sky_texture);
            gl.active_texture(glow::TEXTURE2);
            gl.bind_texture(glow::TEXTURE_2D, a.sky_texture);
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, a.cloud_texture);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_vertex_array(Some(quad_vao));
            gl.enable(glow::SCISSOR_TEST);
            let previous = if reusable {
                a.cached_frames.as_slice()
            } else {
                &[]
            };
            for (frame, clip, preserve_disc) in changed_frames(&frames, previous) {
                let slot = a.programs.slot(frame.body);
                let program = a.programs.slots[slot]
                    .as_ref()
                    .expect("visible program linked before cache access");
                if bound != Some(slot) {
                    bound = Some(slot);
                    gl.use_program(Some(program.program));
                    gl.uniform_1_i32(program.earth_map.as_ref(), 0);
                    gl.uniform_1_i32(program.cloud_map.as_ref(), 1);
                    gl.uniform_1_i32(
                        program.clouds_enabled.as_ref(),
                        i32::from(a.cloud_texture.is_some()),
                    );
                    let roll = sky_rotation(a.sample_unix, a.sky_period);
                    gl.uniform_2_f32(program.sky_rotation.as_ref(), roll[0], roll[1]);
                    gl.uniform_1_i32(program.panorama_enabled.as_ref(), 1);
                    gl.uniform_1_i32(
                        program.cosmic_scientific.as_ref(),
                        i32::from(a.presentation == "scientific"),
                    );
                    gl.uniform_1_i32(
                        program.hide_figures.as_ref(),
                        i32::from(a.galaxy_guide == "off"),
                    );
                    gl.uniform_1_i32(program.mars_height_map.as_ref(), 4);
                    gl.uniform_1_i32(
                        program.mars_height_enabled.as_ref(),
                        i32::from(elevation.is_some()),
                    );
                    gl.uniform_1_i32(program.deep_sky_map.as_ref(), 3);
                    gl.uniform_1_i32(
                        program.deep_sky_mapped.as_ref(),
                        i32::from(deep_sky_texture.is_some()),
                    );
                    gl.uniform_1_i32(program.sky_map.as_ref(), 2);
                    gl.uniform_1_i32(
                        program.sky_enabled.as_ref(),
                        i32::from(a.sky_texture.is_some()),
                    );
                }
                let canvas = &frame.canvas;
                let moon = frame.body == CelestialBody::Moon;
                gl.uniform_1_i32(program.moon_material.as_ref(), i32::from(moon));
                gl.uniform_1_i32(program.celestial_body.as_ref(), frame.body.shader_id() + 1);
                gl.uniform_matrix_3_f32_slice(program.view_to_body.as_ref(), false, &frame.basis);
                gl.uniform_3_f32(
                    program.sun_direction.as_ref(),
                    frame.light[0],
                    frame.light[1],
                    frame.light[2],
                );
                let sky_matrix = frame.sky.matrix();
                gl.uniform_matrix_3_f32_slice(program.panorama_view.as_ref(), false, &sky_matrix);
                let [x, y] = frame.observer;
                let eye = transform_direction(&sky_matrix, [x, y, 0.]);
                gl.uniform_3_f32(program.sky_observer.as_ref(), eye[0], eye[1], eye[2]);
                gl.uniform_2_f32(program.nebula_observer.as_ref(), x, y);
                gl.uniform_1_f32(program.panorama_fov.as_ref(), frame.sky.fov_degrees());
                gl.uniform_1_i32(
                    program.cosmic_focus_target.as_ref(),
                    frame.galaxy_focus.map_or(0, |target| i32::from(target) + 1),
                );
                gl.uniform_matrix_3_f32_slice(
                    program.nebula_orbit.as_ref(),
                    false,
                    &frame.nebula.orientation.matrix(),
                );
                gl.uniform_1_f32(program.nebula_distance.as_ref(), frame.nebula.distance);
                gl.uniform_1_f32(program.nebula_blend.as_ref(), frame.nebula_blend);
                let locator = if a.galaxy_guide == "off" {
                    -1.
                } else {
                    locator_radius(frame.sky.fov_degrees(), f64::from(canvas.size[1])) as f32
                };
                gl.uniform_1_f32(program.deep_sky_locator_radius.as_ref(), locator);
                if frame.body == CelestialBody::Galaxy {
                    let mask = if frame.galaxy_focus.is_some() {
                        0
                    } else {
                        omitted_fields(frame.sky, canvas.size, locator)
                    };
                    gl.uniform_1_i32(program.omitted_fields.as_ref(), mask);
                }
                let texture = match frame.body {
                    CelestialBody::Earth => a.earth_detail.texture.or(a.texture),
                    CelestialBody::Moon => a.moon_detail.texture.or(a.moon_texture),
                    _ => a.planet_maps.get(&frame.body).and_then(|map| map.texture),
                };
                gl.uniform_1_i32(
                    program.surface_mapped.as_ref(),
                    i32::from(texture.is_some()),
                );
                gl.bind_texture(glow::TEXTURE_2D, texture);
                let clip = if let Some(repair) = repair {
                    let Some(clip) = canvas.repair_clip(Some(repair)) else {
                        continue;
                    };
                    clip
                } else {
                    clip
                };
                gl.scissor(clip.0, clip.1, clip.2, clip.3);
                gl.uniform_2_f32(
                    program.canvas_origin.as_ref(),
                    canvas.origin[0],
                    canvas.origin[1],
                );
                gl.uniform_2_f32(program.resolution.as_ref(), canvas.size[0], canvas.size[1]);
                gl.uniform_1_f32(program.sphere_radius.as_ref(), canvas.radius * frame.zoom);
                gl.uniform_1_f32(
                    program.surface_detail.as_ref(),
                    if a.presentation == "scientific" {
                        1.0
                    } else {
                        frame.zoom
                    },
                );
                if preserve_disc {
                    canvas.sky_repairs(frame.zoom, |(x, y, w, h)| {
                        gl.scissor(x, y, w, h);
                        gl.draw_arrays(glow::TRIANGLES, 0, 3);
                    });
                } else if let Some(texture) = motion_texture.filter(|_| frame.moving)
                    && let Some(grid) = if frame.body == CelestialBody::Galaxy {
                        sky_motion::observer_grid(
                            clip,
                            frame.galaxy_focus.is_some(),
                            frame.observer,
                        )
                    } else {
                        sky_motion::globe_grid(clip)
                    }
                {
                    program
                        .motion
                        .draw(gl, &a.motion_buffer, texture, clip, grid);
                } else {
                    gl.draw_arrays(glow::TRIANGLES, 0, 3);
                }
                if frame.body == CelestialBody::Galaxy
                    // The tour uses a transient caption in place of the fixed
                    // field name. Keep the sky overview and credits intact.
                    && !(frame.galaxy_focus.is_some() && self.tour.as_ref().is_some_and(|t|
                        a.scene_plan.iter().any(|c| c.connector == t.connector && c.canvas.clip == canvas.clip)))
                    && let (Some(labels), Some(shader)) = (&a.sky_labels, program.label_program)
                {
                    labels.draw(
                        gl,
                        shader,
                        canvas.origin,
                        (self.screen_w, self.screen_h),
                        sky_labels::Camera {
                            view: frame.sky,
                            size: canvas.size,
                            focus: frame.galaxy_focus,
                            blend: frame.nebula_blend,
                        },
                    );
                    gl.use_program(Some(program.program));
                }
            }
            if let Some(clip) = repair {
                gl.scissor(clip.0, clip.1, clip.2, clip.3);
            } else {
                gl.disable(glow::SCISSOR_TEST);
            }
            gl.active_texture(glow::TEXTURE4);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.active_texture(glow::TEXTURE3);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.active_texture(glow::TEXTURE2);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.bind_vertex_array(None);
            gl.use_program(None);
        }
        drop(cache_state);
        if cached {
            a.cache.finish();
            unsafe {
                a.cache.present(
                    gl,
                    a.draw_plan
                        .iter()
                        .enumerate()
                        .filter(|(index, _)| a.canvas_visible(*index))
                        .map(|(_, canvas)| canvas.clip),
                );
            }
        }
        a.finish_material_frames(frames, cached);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tour_returns_to_earth_without_decoding_or_leaving_unused_moon_maps() {
        let texture = |n| glow::NativeTexture(std::num::NonZeroU32::new(n).unwrap());
        let mut a = AstronomyWallpaper {
            texture: Some(texture(1)),
            cloud_texture: Some(texture(2)),
            moon_texture: Some(texture(3)),
            earth_width: 4096,
            moon_width: 2048,
            ..Default::default()
        };
        a.retain_base_maps(true, true);
        assert!(a.retired.is_empty());
        a.retain_base_maps(true, false);
        assert_eq!(a.retired, vec![texture(3)]);
        assert_eq!(a.earth_width, 4096);
        assert_eq!(a.moon_width, 0);
        assert_eq!(a.texture, Some(texture(1)));
        assert_eq!(a.cloud_texture, Some(texture(2)));
        a.retain_base_maps(false, false);
        assert_eq!(a.retired, vec![texture(3), texture(2), texture(1)]);
    }

    #[test]
    fn tour_globe_zoom_retargets_from_current_motion_and_settles_exactly() {
        let mut zoom = AstronomyZoom::default();
        let start = Instant::now();
        assert!(zoom.request(3.));
        zoom.ease(start);
        let half = start + ZoomMotion::DURATION / 2;
        zoom.sample(Some(half));
        let mid = zoom.scale();
        assert!(mid > 1. && mid < zoom.requested_log.exp() as f32);
        assert!(zoom.request(-3.));
        zoom.ease(half);
        zoom.sample(Some(half));
        assert_eq!(zoom.scale(), mid);
        zoom.sample(Some(half + ZoomMotion::DURATION));
        assert_eq!(zoom.scale(), 1.);
        assert!(zoom.motion.is_none());
        assert!(zoom.request(1.));
        zoom.ease(half);
        zoom.sample(None);
        assert_eq!(zoom.admitted_log, zoom.requested_log);
        assert!(zoom.motion.is_none());
    }

    fn close_matrix(actual: [f32; 9], expected: [f32; 9]) {
        assert!(
            actual
                .iter()
                .zip(expected)
                .all(|(a, b)| (a - b).abs() < 3e-6),
            "{actual:?} != {expected:?}"
        );
    }

    fn active_wallpaper() -> AstronomyWallpaper {
        AstronomyWallpaper {
            enabled: true,
            powered: true,
            default_scene: "earth".into(),
            galaxy_guide: "atlas".into(),
            presentation: "scientific".into(),
            earth_period: 20,
            moon_period: 30,
            draw_plan: astronomy_draw_plan((1920, 1080), &[], false, None),
            ..Default::default()
        }
    }

    fn draggable_wallpaper() -> AstronomyWallpaper {
        let mut a = active_wallpaper();
        a.layout_screen = (1920, 1080);
        a.layout = "span".into();
        a.sample_unix = 1792108800.0;
        a.presented_earth = Some(a.body_matrix(CelestialBody::Earth, a.sample_unix));
        a.presented_moon = Some(a.body_matrix(CelestialBody::Moon, a.sample_unix));
        a
    }

    fn panoramic_wallpaper() -> AstronomyWallpaper {
        let mut a = draggable_wallpaper();
        a.presented_sky = Some(a.sky_view(a.sample_unix));
        a
    }

    #[test]
    fn galaxy_landmark_picking_matches_shader_galactic_coordinates() {
        for (index, target) in DEEP_SKY_TARGETS.iter().enumerate() {
            let expected = target.direction();
            let mut view = PanoramaView::default();
            view.set_orientation(galaxy_target_orientation(index as u8).unwrap());
            let ray = view.ray([960.0, 540.0], [1920.0, 1080.0]).unwrap();
            let galactic = galaxy_galactic_direction(ray);
            for axis in 0..3 {
                assert!((galactic[axis] - expected[axis]).abs() < 1e-5);
            }
            assert_eq!(
                galaxy_pick_target(view, [960.0, 540.0], [1920.0, 1080.0], true),
                Some(index as u8)
            );
            assert!(galaxy_target_orientation(12).is_none());
        }
    }

    #[test]
    fn galaxy_small_observed_fields_have_clickable_locators_without_enlarging_the_images() {
        let mut view = PanoramaView::default();
        view.set_orientation(galaxy_target_orientation(1).unwrap());
        let size = [1920.0, 1080.0];
        let point = [966.0, 540.0];
        let ray = galaxy_galactic_direction(view.ray(point, size).unwrap());
        assert!(DEEP_SKY_TARGETS[1].image_uv(ray).unwrap()[0] > 1.0);
        assert_eq!(galaxy_pick_target(view, point, size, true), Some(1));
        assert_eq!(galaxy_pick_target(view, [990.0, 540.0], size, true), None);
        assert_eq!(galaxy_pick_target(view, point, size, false), None);
        assert_eq!(
            galaxy_pick_target(view, [960.0, 540.0], size, false),
            Some(1)
        );
    }

    #[test]
    fn galaxy_wheel_keeps_a_small_visible_locator_in_reach_but_ignores_hidden_rings() {
        for guide in ["atlas", "off"] {
            let (mut a, _) = independent_scenes("galaxy", false);
            let group = a.canvas_group(0).to_owned();
            a.activate_navigation(&group);
            a.galaxy_guide = guide.into();
            a.sky_offset = galaxy_target_orientation(1).unwrap();
            let before = a.material_frames();
            assert_eq!(
                a.pick_field(before[0].sky, [100., 100.], [200., 200.]),
                (guide != "off").then_some(1)
            );
            a.record_presented(&before);
            let mut root = pointer_at(&a.draw_plan[0], 200, [0.0, 0.0]);
            root[0] += 6.0;
            let point = panorama_pointer(&a.draw_plan[0], root, 200).unwrap();
            let size = a.draw_plan[0].size.map(f64::from);
            let star = before[0].sky.ray(point, size).unwrap();
            assert!(a.begin_drag(root));
            assert_eq!(
                a.sky_drag.as_ref().unwrap().candidate,
                (guide != "off").then_some(1)
            );
            a.abort_drag();
            for _ in 0..22 {
                assert!(a.zoom(root, 1.0));
            }
            if guide != "off" {
                assert_eq!(a.galaxy_focus, Some(1));
            } else {
                assert!(a.galaxy_focus.is_none());
                let lens = a.requested_panorama.unwrap();
                assert_eq!(lens.fov_degrees(), GALAXY_ENTRY_FOV);
                let pixel = lens.project(star, size).unwrap();
                assert!((pixel[0] - point[0]).hypot(pixel[1] - point[1]) < 0.001);
            }
        }
    }

    #[test]
    fn galaxy_overview_eases_at_the_star_across_clips_and_restores_a_refused_grab() {
        let (mut a, _) = independent_scenes("galaxy", true);
        a.galaxy_guide = "off".into();
        let before = a.material_frames();
        let root = [391.0, 13.25];
        let point = [391.5, 186.25];
        let size = [400.0, 200.0];
        let star = before[1].sky.ray(point, size).unwrap();
        assert!(a.zoom(root, 7.0));
        let lens = a.nebula.lens.unwrap();
        let mut previous = before[1].sky.fov_degrees();
        for ms in [30, 60, 90, 120, 150, 180] {
            assert!(a.consume_interaction(lens.motion.started + Duration::from_millis(ms)));
            let frames = a.material_frames();
            assert_eq!(frames[0].sky, frames[1].sky);
            assert_eq!(frames[2].sky, before[2].sky);
            let view = frames[1].sky;
            assert!(view.fov_degrees() < previous);
            previous = view.fov_degrees();
            let [x, y] = view.project(star, size).unwrap();
            assert!((x - point[0]).hypot(y - point[1]) < 0.001);
            a.record_presented(&frames);
            if ms == 60 {
                assert!(a.begin_drag(root));
                assert!(a.nebula.lens.is_none());
                a.abort_drag();
                assert_eq!(a.nebula.lens.unwrap().motion.started, lens.motion.started);
            }
        }
        assert_eq!(previous, lens.target.fov_degrees());
        assert!(!a.nebula.animated() && !a.interaction_pending);
        assert!(a.zoom(root, -2.0));
        assert!(a.reset_at(root));
        assert!(a.consume_interaction(lens.motion.started + Duration::from_secs(1)));
        assert!(!a.interaction_pending);
        assert_eq!(a.material_frames()[1].sky, before[1].sky);
    }

    #[test]
    fn galaxy_entry_carries_only_unused_wheel_travel_into_the_nebula() {
        let mut distances = Vec::new();
        for packets in [vec![25.0], vec![1.0; 25], vec![15.5, 9.5]] {
            let mut a = cadence_pair(CelestialBody::Galaxy, CelestialBody::Galaxy);
            a.sky_offset = galaxy_target_orientation(1).unwrap();
            let before = a.material_frames();
            a.record_presented(&before);
            for steps in packets {
                assert!(a.zoom([959.5, 539.5], steps));
            }
            assert_eq!(a.galaxy_focus, Some(1));
            let flight = a.nebula.flight.unwrap();
            assert_eq!(flight.overview, before[0].sky);
            assert!(a.consume_interaction(flight.started + Duration::from_secs(2)));
            assert!(!a.interaction_pending);
            let frames = a.material_frames();
            assert_eq!(frames[1].sky, before[1].sky);
            let distance = frames[0].nebula.distance;
            let fitted = NebulaView::fitted(DEEP_SKY_TARGETS[1], 16.0 / 9.0);
            assert!(distance > 0.7 && distance < fitted.distance);
            distances.push(distance);
        }
        for distance in distances {
            let steps =
                25.0 - (30.0_f64.to_radians().tan() / 1.0_f64.to_radians().tan()).ln() / 0.16;
            let mut expected = NebulaView::fitted(DEEP_SKY_TARGETS[1], 16.0 / 9.0);
            expected.zoom(steps);
            assert!((distance - expected.distance).abs() < 1e-5);
        }
    }

    #[test]
    fn galaxy_surplus_travel_preserves_projected_scale_then_retraces_the_fade() {
        let mut a = cadence_pair(CelestialBody::Galaxy, CelestialBody::Galaxy);
        a.sky_offset = galaxy_target_orientation(0).unwrap();
        let frames = a.material_frames();
        a.record_presented(&frames);
        assert!(a.zoom([959.5, 539.5], 64.0));
        let start = a.nebula.flight.unwrap().started;
        let mut travel = Vec::new();
        let mut previous = f32::INFINITY;
        for step in 0..=50 {
            assert!(a.consume_interaction(start + Duration::from_millis(28 * step)));
            let frame = &a.material_frames()[0];
            let distance = frame.nebula.distance;
            assert!(distance <= previous && distance >= 0.7);
            if frame.nebula_blend <= 0.5 {
                let scale = (frame.sky.fov_degrees() * 0.5).to_radians().tan()
                    / (a.nebula.field_fov * 0.5).to_radians().tan();
                assert!((0.5 + (distance - 0.5) / scale - a.nebula.fitted_distance).abs() < 1e-5);
            }
            travel.push(distance);
            previous = distance;
        }
        assert_eq!(previous, 0.7);
        assert!(a.reset_at([959.5, 539.5]));
        let returning = a.nebula.flight.unwrap().started;
        for step in 1..50 {
            assert!(a.consume_interaction(returning + Duration::from_millis(18 * step)));
            let distance = a.material_frames()[0].nebula.distance;
            assert!((distance - travel[50 - step as usize]).abs() < 1e-4);
        }
    }

    #[test]
    fn galaxy_wheel_continues_beyond_the_saved_overview_and_reversal_cancels_it() {
        let root = [1800.0, 900.0];
        for reverse in [false, true] {
            let mut a = cadence_pair(CelestialBody::Galaxy, CelestialBody::Galaxy);
            let before = a.material_frames();
            assert!(a.focus_galaxy_target(0, a.sample_unix));
            let start = a.nebula.flight.unwrap().started;
            assert!(a.consume_interaction(start + Duration::from_secs(2)));
            assert!(a.zoom(root, a.nebula.view.steps_to_exit()));
            let back = a.nebula.flight.unwrap().started;
            assert!(a.zoom(root, -1.0));
            assert!(a.zoom(root, -2.0));
            assert_eq!(a.galaxy_overview, Some(before[0].sky));
            if reverse {
                assert!(a.consume_interaction(back + Duration::from_millis(450)));
                assert!(a.zoom(root, 1.0));
                assert!(a.nebula.after_return.is_none());
                assert!(a.consume_interaction(back + Duration::from_secs(2)));
                assert!(a.reset_at(root));
                assert!(a.consume_interaction(back + Duration::from_secs(3)));
                assert_eq!(a.material_frames()[0].sky, before[0].sky);
            } else {
                assert!(a.consume_interaction(back + Duration::from_millis(900)));
                assert_eq!(a.material_frames()[0].sky, before[0].sky);
                assert!(a.galaxy_focus.is_none() && a.interaction_pending);
                assert!(a.consume_interaction(back + Duration::from_millis(990)));
                let middle = a.material_frames()[0].sky.fov_degrees();
                assert!(middle > before[0].sky.fov_degrees());
                assert!(a.consume_interaction(back + Duration::from_millis(1080)));
                let mut expected = before[0].sky;
                assert!(expected.zoom_at(-3.0, [1800.5, 179.5], [1920.0, 1080.0]));
                let restored = a.material_frames()[0].sky;
                assert!(restored.fov_degrees() > middle);
                close_matrix(restored.matrix(), expected.matrix());
                assert!((restored.fov_degrees() - expected.fov_degrees()).abs() < 0.001);
            }
            assert_eq!(a.material_frames()[1].sky, before[1].sky);
            assert!(!a.interaction_pending);
        }
    }

    #[test]
    fn galaxy_exit_splits_fractional_travel_on_the_requested_distance() {
        let root = [1800.0, 900.0];
        for packets in [1, 3, 40] {
            let mut a = cadence_pair(CelestialBody::Galaxy, CelestialBody::Galaxy);
            let before = a.material_frames();
            assert!(a.focus_galaxy_target(0, a.sample_unix));
            let start = a.nebula.flight.unwrap().started;
            assert!(a.consume_interaction(start + Duration::from_secs(2)));
            // No intervening draws. The second and subsequent packets must
            // build on the queued dolly, not the visible initial distance.
            let total = a.nebula.view.steps_to_exit() - 3.5;
            for _ in 0..packets {
                assert!(a.zoom(root, total / f64::from(packets)));
            }
            let back = a.nebula.flight.unwrap().started;
            // Skip the entire continuation. A slow GPU must still land at
            // the same point and must not start another 180 ms of frames.
            assert!(a.consume_interaction(back + Duration::from_millis(1120)));
            let frames = a.material_frames();
            let mut expected = before[0].sky;
            assert!(expected.zoom_at(-3.5, [1800.5, 179.5], [1920.0, 1080.0]));
            assert!((frames[0].sky.fov_degrees() - expected.fov_degrees()).abs() < 0.001);
            close_matrix(frames[0].sky.matrix(), expected.matrix());
            assert_eq!(frames[1].sky, before[1].sky);
            assert!(a.galaxy_focus.is_none());
            assert!(!a.nebula.animated() && !a.interaction_pending);
        }
    }

    #[test]
    fn galaxy_pullback_follows_the_paused_flight_clock() {
        let root = [959.5, 539.5];
        let mut lenses = Vec::new();
        for wait_ms in [0, 1000] {
            let mut a = cadence_pair(CelestialBody::Galaxy, CelestialBody::Galaxy);
            assert!(a.focus_galaxy_target(0, a.sample_unix));
            let start = a.nebula.flight.unwrap().started;
            assert!(a.consume_interaction(start + Duration::from_secs(2)));
            assert!(a.zoom(root, -64.0));
            let back = a.nebula.flight.unwrap().started;
            if wait_ms != 0 {
                assert!(a.consume_interaction(back + Duration::from_millis(300)));
                let shown = a.material_frames();
                a.record_presented(&shown);
                assert!(a.begin_drag(root));
                assert!(a.consume_interaction(back + Duration::from_millis(300 + wait_ms)));
                assert!(!a.interaction_pending);
                assert!(a.finish_drag(a.sample_unix, AstronomyDragEnd::Cancel));
            }
            let arrival = back + Duration::from_millis(900 + wait_ms);
            assert!(a.consume_interaction(arrival + Duration::from_millis(90)));
            let fov = a.sky_view(a.sample_unix).fov_degrees();
            assert!(fov > 60.0 && fov < 110.0);
            lenses.push(fov);
            assert!(a.consume_interaction(arrival + Duration::from_millis(180)));
            assert_eq!(a.sky_view(a.sample_unix).fov_degrees(), 110.0);
            assert!(!a.interaction_pending);
        }
        assert_eq!(lenses[0], lenses[1]);
    }

    #[test]
    fn galaxy_turn_uses_one_detent_and_can_be_cancelled_or_settled() {
        let root = [959.5, 539.5];
        for packets in [1, 14] {
            let mut a = cadence_pair(CelestialBody::Galaxy, CelestialBody::Galaxy);
            let original = a.material_frames();
            assert!(a.focus_galaxy_target(0, a.sample_unix));
            let start = a.nebula.flight.unwrap().started;
            assert!(a.consume_interaction(start + Duration::from_millis(840)));
            let turning = a.material_frames();
            for _ in 0..packets {
                assert!(a.zoom(root, -3.5 / f64::from(packets)));
            }
            let mut goal = original[0].sky;
            assert!(goal.zoom(-2.5));
            let queued = a.nebula.after_return.unwrap().target;
            assert!((queued.fov_degrees() - goal.fov_degrees()).abs() < 0.001);
            assert_eq!(a.material_frames()[0].sky, turning[0].sky);
            if packets == 1 {
                assert!(a.reset_at(root));
                assert!(a.nebula.after_return.is_none());
                assert!(a.set_reduced_motion(true));
                assert!(a.consume_interaction(start + Duration::from_millis(900)));
                assert_eq!(a.sky_view(a.sample_unix), original[0].sky);
            } else {
                assert!(a.update_visibility(&[(0, 0, 1920, 1080)]));
                a.settle_hidden_navigation(a.sample_unix);
                assert_eq!(a.sky_view(a.sample_unix), queued);
            }
            assert!(a.galaxy_focus.is_none());
            assert!(!a.nebula.animated() && !a.interaction_pending);
        }
    }

    #[test]
    fn galaxy_fractional_turn_survives_either_endpoint_without_a_wake() {
        let root = [959.5, 539.5];
        for inward in [false, true] {
            for reduced in [false, true] {
                let mut a = cadence_pair(CelestialBody::Galaxy, CelestialBody::Galaxy);
                assert!(a.focus_galaxy_target(0, a.sample_unix));
                let start = a.nebula.flight.unwrap().started;
                if inward {
                    assert!(a.consume_interaction(start + Duration::from_secs(2)));
                    assert!(a.reset_at(root));
                }
                a.set_reduced_motion(reduced);
                let step = if inward { 1.0 } else { -1.0 };
                assert!(a.zoom(root, step * 0.25));
                let now = a.nebula.flight.unwrap().started + DRAG_FRAME_INTERVAL;
                assert!(a.consume_interaction(now));
                assert_eq!(a.galaxy_focus.is_some(), inward);
                assert!(!a.interaction_pending);
                assert!(a.zoom(root, step * 0.75));
                assert!(!a.interaction_pending && !a.nebula.animated());
                assert!(a.zoom(root, step));
                assert!(a.interaction_pending);
            }
        }
    }

    #[test]
    fn galaxy_fractional_turn_expires_before_another_gesture() {
        let mut a = cadence_pair(CelestialBody::Galaxy, CelestialBody::Galaxy);
        let root = [959.5, 539.5];
        assert!(a.focus_galaxy_target(0, a.sample_unix));
        assert!(a.zoom(root, -0.25));
        let start = a.nebula.flight.unwrap().started;
        assert!(a.consume_interaction(start + Duration::from_secs(1)));
        assert!(!a.interaction_pending);
        assert!(a.zoom(root, -0.75));
        assert!(a.nebula.lens.is_some() && a.interaction_pending);
    }

    #[test]
    fn galaxy_motion_disable_and_occlusion_resolve_lenses_without_a_wake() {
        let root = [959.5, 539.5];
        let mut a = cadence_pair(CelestialBody::Galaxy, CelestialBody::Galaxy);
        assert!(a.zoom(root, 3.0));
        let target = a.requested_panorama.unwrap();
        assert!(a.update_visibility(&[(0, 0, 1920, 1080)]));
        a.settle_hidden_navigation(a.sample_unix);
        assert!(!a.interaction_pending);
        assert_eq!(a.sky_view(a.sample_unix), target);
        assert!(a.update_visibility(&[]));
        let frames = a.material_frames();
        a.record_presented(&frames);
        assert!(a.zoom(root, -1.0));
        assert!(a.set_reduced_motion(true));
        let mut now = a.interaction_now();
        assert!(a.consume_interaction(now));
        assert!(!a.interaction_pending);
        assert!(a.focus_galaxy_target(1, a.sample_unix));
        now += DRAG_FRAME_INTERVAL;
        assert!(a.consume_interaction(now));
        assert_eq!(a.nebula.blend, 1.0);
        assert!(!a.interaction_pending);
        assert!(a.zoom(root, 2.0));
        now += DRAG_FRAME_INTERVAL;
        assert!(a.consume_interaction(now));
        assert!(!a.nebula.animated());
        assert!(a.reset_at(root));
        now += DRAG_FRAME_INTERVAL;
        assert!(a.consume_interaction(now));
        assert!(a.galaxy_focus.is_none());
        assert!(!a.interaction_pending);
    }

    #[test]
    fn galaxy_click_focus_zoom_and_return_preserve_other_outputs() {
        let (mut a, _) = independent_scenes("galaxy", false);
        let now = Instant::now();
        let left = pointer_at(&a.draw_plan[0], 200, [0.0, 0.0]);
        let right = pointer_at(&a.draw_plan[1], 200, [0.0, 0.0]);
        let group = a.canvas_group(0).to_owned();
        a.activate_navigation(&group);
        let oriented = galaxy_target_orientation(4).unwrap();
        a.sky_offset = panorama_rotation(a.sample_unix, a.sky_period)
            .inverse()
            .compose(oriented);
        let before = a.material_frames();
        a.record_presented(&before);
        assert!(a.begin_drag(left));
        assert_eq!(a.sky_drag.as_ref().unwrap().candidate, Some(4));
        assert!(a.finish_drag(a.sample_unix, AstronomyDragEnd::Click));
        assert_eq!(a.galaxy_focus, Some(4));
        assert!(a.galaxy_overview.is_some());
        assert!(a.consume_interaction(now + Duration::from_secs(2)));
        let focused = a.material_frames();
        assert!(focused[0].sky.fov_degrees() < before[0].sky.fov_degrees());
        assert_eq!(focused[1].sky, before[1].sky);
        a.record_presented(&focused);
        assert!(a.zoom(left, 1.0));
        assert!(a.consume_interaction(now + Duration::from_secs(2) + DRAG_FRAME_INTERVAL));
        let zoomed = a.material_frames();
        assert!(zoomed[0].nebula.distance < focused[0].nebula.distance);
        assert_eq!(zoomed[1].sky, before[1].sky);
        a.record_presented(&zoomed);
        assert!(a.begin_drag(left));
        assert_eq!(a.sky_drag.as_ref().unwrap().candidate, None);
        assert!(a.finish_drag(a.sample_unix, AstronomyDragEnd::Click));
        assert_eq!(a.panorama.fov_degrees(), zoomed[0].sky.fov_degrees());
        assert!(a.reset_at(left));
        assert!(a.nebula.flight.unwrap().exiting);
        let return_start = a.nebula.flight.unwrap().started;
        assert!(a.consume_interaction(return_start + Duration::from_secs(1)));
        assert!(a.galaxy_focus.is_none());
        assert!(a.galaxy_overview.is_none());
        let restored = a.material_frames();
        assert_eq!(restored[0].sky.fov_degrees(), before[0].sky.fov_degrees());
        assert_eq!(restored[1].sky, before[1].sky);
        assert!(a.reset_at(right));
    }

    #[test]
    fn galaxy_drag_and_refused_grab_do_not_activate_landmarks() {
        let (mut a, _) = independent_scenes("galaxy", false);
        let group = a.canvas_group(0).to_owned();
        a.activate_navigation(&group);
        let orientation = galaxy_target_orientation(0).unwrap();
        a.sky_offset = panorama_rotation(a.sample_unix, a.sky_period)
            .inverse()
            .compose(orientation);
        let frames = a.material_frames();
        a.record_presented(&frames);
        let left = pointer_at(&a.draw_plan[0], 200, [0.0, 0.0]);
        assert!(a.begin_drag(left));
        assert_eq!(a.sky_drag.as_ref().unwrap().candidate, Some(0));
        assert!(a.drag_motion([left[0] + 100.0, left[1] + 70.0]));
        assert!(a.drag_motion(left));
        assert!(a.finish_drag(a.sample_unix, AstronomyDragEnd::Click));
        assert_eq!(a.galaxy_focus, None);
        let frames = a.material_frames();
        a.record_presented(&frames);
        assert!(a.begin_drag(left));
        a.abort_drag();
        assert!(a.galaxy_focus.is_none());
    }

    #[test]
    fn galaxy_flight_retains_edge_targets_and_aligns_the_volume_during_both_fades() {
        let started = Instant::now();
        let roll = CelestialRotation::axis_angle([0.0, 0.0, 1.0], 2.85).unwrap();
        for size in [[1920.0_f64, 1080.0], [1080.0, 1920.0], [5120.0, 1440.0]] {
            let centre = size.map(|v| v * 0.5);
            let aspect = size[0] / size[1];
            // Click near the top-right corner with the camera rolled far
            // from the target's projected north.
            let angle = (aspect.hypot(1.0) * 0.9 * 30.0_f64.to_radians().tan()).atan();
            let tilt = CelestialRotation::axis_angle([1.0, -aspect, 0.0], angle).unwrap();
            for (i, field) in DEEP_SKY_TARGETS.iter().enumerate() {
                let target = galaxy_target_orientation(i as u8).unwrap();
                let ray = galactic_to_world(field.direction());
                let mut sky = PanoramaView::default();
                sky.set_orientation(target.compose(roll).compose(tilt));
                let point = sky.project(ray, size).unwrap();
                assert_eq!(galaxy_pick_target(sky, point, size, true), Some(i as u8));
                let mut closeup = sky;
                closeup.set_orientation(target);
                closeup.focus_field(field.closeup_fov(aspect));
                for (from, to, exiting, millis) in
                    [(sky, closeup, false, 1400), (closeup, sky, true, 900)]
                {
                    let mut nav = NebulaNavigation {
                        flight: Some(GalaxyFlight::new(sky, closeup, started, exiting)),
                        ..Default::default()
                    };
                    let mut view = from;
                    let mut previous = view.project(ray, size).unwrap();
                    for tick in 0..=100 {
                        nav.advance(
                            started + Duration::from_millis(tick * millis / 100),
                            &mut view,
                        );
                        let projected = view.project(ray, size).unwrap();
                        for axis in 0..2 {
                            let x = projected[axis];
                            assert!(x >= centre[axis] - 0.1 && x <= point[axis] + 0.1);
                            let delta = x - previous[axis];
                            assert!(if exiting { delta >= -0.1 } else { delta <= 0.1 });
                            if nav.blend > 0.0 {
                                assert!((x - centre[axis]).abs() < 0.1);
                            }
                        }
                        previous = projected;
                    }
                    assert_eq!(view, to);
                    assert!(!nav.animated());
                }
            }
        }
    }

    #[test]
    fn galaxy_wheel_interrupts_approach_from_the_presented_frame() {
        let (mut a, _) = independent_scenes("galaxy", false);
        let group = a.canvas_group(0).to_owned();
        a.activate_navigation(&group);
        a.sky_offset = galaxy_target_orientation(1).unwrap();
        let before = a.material_frames();
        a.record_presented(&before);
        let root = pointer_at(&a.draw_plan[0], 200, [0.0, 0.0]);
        assert!(a.zoom(root, 64.0));
        let start = a.nebula.flight.unwrap().started;
        assert!(a.consume_interaction(start + Duration::from_millis(840)));
        let entering = a.material_frames();
        a.record_presented(&entering);
        assert!(a.zoom(root, -1.0));
        let back = a.nebula.flight.unwrap();
        assert!(back.exiting);
        assert_eq!(a.panorama, entering[0].sky);
        assert_eq!(a.nebula.blend, entering[0].nebula_blend);
        assert!(a.nebula.dolly.is_none());
        assert!(a.consume_interaction(back.started + Duration::from_millis(150)));
        let reversing = a.material_frames();
        assert!(reversing[0].sky.fov_degrees() > entering[0].sky.fov_degrees());
        assert!(reversing[0].nebula_blend < entering[0].nebula_blend);
        assert!(a.consume_interaction(back.started + Duration::from_secs(1)));
        let restored = a.material_frames();
        assert_eq!(restored[0].sky.fov_degrees(), before[0].sky.fov_degrees());
        close_matrix(restored[0].sky.matrix(), before[0].sky.matrix());
        assert_eq!(restored[1].sky, before[1].sky);
        assert!(
            a.interaction_deadline(back.started + Duration::from_secs(2))
                .is_none()
        );
    }

    #[test]
    fn galaxy_wheel_enters_volume_gradually_then_orbits_and_retires_its_wake() {
        let (mut a, _) = independent_scenes("galaxy", false);
        let group = a.canvas_group(0).to_owned();
        a.activate_navigation(&group);
        a.sky_offset = galaxy_target_orientation(0).unwrap();
        let before = a.material_frames();
        a.record_presented(&before);
        let root = pointer_at(&a.draw_plan[0], 200, [0.0, 0.0]);
        assert!(a.zoom(root, 64.0));
        assert_eq!(a.galaxy_focus, Some(0));
        assert_eq!(a.nebula.blend, 0.0);
        let start = a.nebula.flight.unwrap().started;
        assert!(a.consume_interaction(start + Duration::from_millis(700)));
        let halfway = a.material_frames();
        assert!(halfway[0].nebula_blend > 0.0 && halfway[0].nebula_blend < 1.0);
        assert!(halfway[0].sky.fov_degrees() < before[0].sky.fov_degrees());
        assert_eq!(halfway[1].sky, before[1].sky);
        assert!(
            a.interaction_deadline(start + Duration::from_millis(800))
                .is_some()
        );
        assert!(a.consume_interaction(start + Duration::from_millis(1500)));
        let finished = a.material_frames();
        a.record_presented(&finished);
        assert_eq!(a.nebula.blend, 1.0);
        assert!(a.nebula.flight.is_none());
        assert!(
            a.interaction_deadline(start + Duration::from_secs(2))
                .is_none()
        );
        assert!(a.begin_drag(root));
        assert!(a.drag_motion([root[0] + 80.0, root[1] + 40.0]));
        assert!(a.consume_interaction(start + Duration::from_secs(2)));
        let orbiting = a.material_frames();
        assert_ne!(
            orbiting[0].nebula.orientation,
            finished[0].nebula.orientation
        );
        assert_eq!(orbiting[0].sky, finished[0].sky);
        assert!(a.finish_drag(a.sample_unix, AstronomyDragEnd::Cancel));
        assert!(a.reset_at(root));
        let return_start = a.nebula.flight.unwrap().started;
        assert!(a.consume_interaction(return_start + Duration::from_secs(1)));
        assert_eq!(a.nebula.blend, 0.0);
        assert!(a.galaxy_focus.is_none());
    }

    #[test]
    fn galaxy_edge_locator_picking_uses_the_rendered_angular_footprint() {
        let size = [3840.0, 1080.0];
        let mut view = PanoramaView::default();
        let scale = size[1] / (2.0 * (30.0_f64.to_radians()).tan());
        let yaw = -(size[0] * 0.4 / scale).atan();
        view.set_orientation(
            galaxy_target_orientation(1)
                .unwrap()
                .compose(CelestialRotation::axis_angle([0.0, 1.0, 0.0], yaw).unwrap()),
        );
        let centre = view
            .project(galactic_to_world(DEEP_SKY_TARGETS[1].direction()), size)
            .unwrap();
        let point = [centre[0] + 11.0, centre[1]];
        let q = galaxy_galactic_direction(view.ray(point, size).unwrap());
        let pixels = q
            .iter()
            .zip(DEEP_SKY_TARGETS[1].direction())
            .map(|(a, b)| (a - b).powi(2))
            .sum::<f64>()
            .sqrt()
            / view.angular_pixel_size(point, size).unwrap();
        assert!(
            (pixels - locator_radius(view.fov_degrees(), size[1])).abs() < 1.65,
            "probe must lie on the actual shader's ring, {pixels}"
        );
        assert_eq!(galaxy_pick_target(view, point, size, true), Some(1));
        assert!(DEEP_SKY_TARGETS[1].image_uv(q).unwrap()[0] > 1.0);
    }

    #[test]
    fn nebula_zoom_eases_reversibly_without_an_idle_animation_wake() {
        let now = Instant::now();
        let mut navigation = NebulaNavigation::default();
        let original = navigation.view.distance;
        assert!(navigation.request_zoom(2.0, now));
        let goal = navigation.dolly.unwrap().to;
        assert_eq!(navigation.view.distance, original);
        let mut panorama = PanoramaView::default();
        navigation.advance(now + Duration::from_millis(90), &mut panorama);
        assert!(navigation.view.distance > goal && navigation.view.distance < original);
        assert!(navigation.request_zoom(-2.0, now + Duration::from_millis(90)));
        navigation.advance(now + Duration::from_millis(270), &mut panorama);
        assert!((navigation.view.distance - original).abs() < 1e-5);
        assert!(!navigation.animated());
        assert!(!navigation.request_zoom(f64::NAN, now));
    }

    #[test]
    fn nebula_zoom_under_continuous_input_is_independent_of_draws() {
        let started = Instant::now();
        let at = |ms| started + Duration::from_millis(ms);
        let scroll = |interval| {
            let mut nav = NebulaNavigation::default();
            let mut sky = PanoramaView::default();
            // Scroll for 600 ms at 250 Hz, faster than the compositor draws.
            for ms in 0..600 {
                if ms % 4 == 0 {
                    assert!(nav.request_zoom(0.05, at(ms)));
                }
                if ms % interval == 0 {
                    nav.advance(at(ms), &mut sky);
                }
            }
            nav.advance(at(600), &mut sky);
            let distance = nav.view.distance;
            let goal = nav.dolly.unwrap().to;
            assert!(distance > goal && distance < 1.5);
            nav.advance(at(780), &mut sky);
            assert_eq!(nav.view.distance, goal);
            assert!(!nav.animated());
            distance
        };
        assert_eq!(scroll(4), scroll(33));
        assert_eq!(scroll(20), scroll(600));
    }

    #[test]
    fn nebula_zoom_retargets_at_the_event_without_overshoot() {
        let started = Instant::now();
        let at = |ms| started + Duration::from_millis(ms);
        let mut nav = NebulaNavigation::default();
        assert!(nav.request_zoom(4.0, started));
        let (position, velocity) = nav.dolly.unwrap().sample(at(90));
        assert!(nav.request_zoom(1.0, at(90)));
        assert_eq!(nav.dolly.unwrap().sample(at(90)), (position, velocity));
        assert!(nav.request_zoom(-5.0, at(90)));
        let back = nav.dolly.unwrap();
        let mut previous = position.exp() as f32;
        let mut sky = PanoramaView::default();
        for ms in 90..=270 {
            nav.advance(at(ms), &mut sky);
            assert!((previous..=back.to).contains(&nav.view.distance));
            previous = nav.view.distance;
        }
        assert_eq!(previous, back.to);
        assert!(!nav.animated());
    }

    #[test]
    fn galaxy_flight_reversals_retrace_the_same_pan_and_fade_without_drift() {
        let started = Instant::now();
        let mut overview = PanoramaView::default();
        let orientation = galaxy_target_orientation(1).unwrap();
        let tilt = CelestialRotation::axis_angle([0.6, -0.2, 0.7], 0.7).unwrap();
        overview.set_orientation(orientation.compose(tilt));
        let mut closeup = overview;
        closeup.set_orientation(orientation);
        closeup.focus_field(DEEP_SKY_TARGETS[1].closeup_fov(1.5));
        for tenth in [2, 7] {
            let mut flight = GalaxyFlight::new(overview, closeup, started, false);
            let mut now = started + Duration::from_millis(140 * tenth);
            let (turn, blend) = flight.sample(now);
            for _ in 0..32 {
                flight.reverse(now);
                now += Duration::from_millis(90);
                let (back, _) = flight.sample(now);
                assert!(back.fov_degrees() > turn.fov_degrees());
                flight.reverse(now);
                now += Duration::from_millis(140);
                let (again, opacity) = flight.sample(now);
                assert_eq!(again.matrix(), turn.matrix());
                assert_eq!(again.fov_degrees(), turn.fov_degrees());
                assert_eq!(opacity, blend);
            }
            // Returning from 20% only needs 180 ms of a 900 ms trip.
            flight.reverse(now);
            let mut nav = NebulaNavigation {
                flight: Some(flight),
                ..Default::default()
            };
            let mut sky = turn;
            assert!(nav.advance(now + Duration::from_millis(90 * tenth), &mut sky));
            assert_eq!(sky, overview);
            assert_eq!(nav.blend, 0.0);
            assert!(!nav.animated());
        }
    }

    #[test]
    fn grabbing_an_entering_nebula_pauses_the_flight_at_the_presented_pose() {
        let (mut a, _) = independent_scenes("galaxy", false);
        let group = a.canvas_group(0).to_owned();
        a.activate_navigation(&group);
        assert!(a.focus_galaxy_target(0, a.sample_unix));
        let start = a.nebula.flight.unwrap().started;
        assert!(a.consume_interaction(start + Duration::from_millis(700)));
        let before = a.material_frames();
        a.record_presented(&before);
        let root = pointer_at(&a.draw_plan[0], 200, [0.0, 0.0]);
        assert!(a.begin_drag(root));
        assert!(a.consume_interaction(start + Duration::from_secs(2)));
        let held = a.material_frames();
        assert_eq!(held[0].sky, before[0].sky);
        assert_eq!(held[0].nebula, before[0].nebula);
        assert_eq!(held[0].nebula_blend, before[0].nebula_blend);
        assert!(
            a.interaction_deadline(start + Duration::from_secs(3))
                .is_none()
        );
        assert!(a.finish_drag(a.sample_unix, AstronomyDragEnd::Cancel));
        assert!(a.consume_interaction(start + Duration::from_millis(2100)));
        assert!(a.panorama.fov_degrees() < held[0].sky.fov_degrees());
        assert!(a.consume_interaction(start + Duration::from_secs(4)));
        assert!(a.nebula.flight.is_none());
    }

    #[test]
    fn galaxy_return_is_smooth_reversible_and_wheel_can_restore_the_overview() {
        let (mut a, _) = independent_scenes("galaxy", false);
        let group = a.canvas_group(0).to_owned();
        a.activate_navigation(&group);
        let original = a.material_frames();
        a.record_presented(&original);
        assert!(a.focus_galaxy_target(0, a.sample_unix));
        let start = a.nebula.flight.unwrap().started;
        assert!(a.consume_interaction(start + Duration::from_secs(2)));
        let focused = a.material_frames();
        a.record_presented(&focused);
        let root = pointer_at(&a.draw_plan[0], 200, [0.0, 0.0]);
        assert!(a.reset_at(root));
        assert_eq!(a.material_frames()[0].sky, focused[0].sky);
        let returning = a.nebula.flight.unwrap().started;
        assert!(a.consume_interaction(returning + Duration::from_millis(450)));
        assert!(a.nebula.blend > 0.0 && a.nebula.blend < 1.0);
        let half = a.material_frames();
        a.record_presented(&half);
        assert!(half[0].sky.fov_degrees() > focused[0].sky.fov_degrees());
        assert_eq!(half[1].sky, original[1].sky);
        assert!(a.zoom(root, 1.0));
        assert!(!a.nebula.flight.unwrap().exiting);
        assert_eq!(a.material_frames()[0].sky, half[0].sky);
        let reversed = a.nebula.flight.unwrap().started;
        assert!(a.consume_interaction(reversed + Duration::from_secs(2)));
        let focused_again = a.material_frames();
        a.record_presented(&focused_again);
        assert!(a.zoom(root, a.nebula.view.steps_to_exit()));
        assert!(a.nebula.flight.unwrap().exiting);
        let last = a.nebula.flight.unwrap().started;
        assert!(a.consume_interaction(last + Duration::from_secs(1)));
        let restored = a.material_frames();
        assert_eq!(restored[0].sky, original[0].sky);
        assert!(a.galaxy_focus.is_none());
        assert!(
            a.interaction_deadline(last + Duration::from_secs(2))
                .is_none()
        );
    }

    #[test]
    fn galaxy_grab_before_the_first_entry_frame_can_pause_and_abort_without_a_jump() {
        let (mut a, _) = independent_scenes("galaxy", false);
        let group = a.canvas_group(0).to_owned();
        a.activate_navigation(&group);
        let before = a.presented_sky.unwrap();
        assert!(a.focus_galaxy_target(0, a.sample_unix));
        let start = a.nebula.flight.unwrap().started;
        assert!(a.nebula.presented.is_none());
        let root = pointer_at(&a.draw_plan[0], 200, [0.0, 0.0]);
        assert!(a.begin_drag(root));
        assert!(a.nebula.flight.unwrap().paused_at.is_some());
        a.abort_drag();
        assert_eq!(a.nebula.flight.unwrap().started, start);
        assert!(a.nebula.flight.unwrap().paused_at.is_none());
        assert!(a.begin_drag(root));
        assert!(a.consume_interaction(start + Duration::from_secs(2)));
        assert_eq!(a.panorama, before);
        assert_eq!(a.nebula.blend, 0.0);
        assert!(
            a.interaction_deadline(start + Duration::from_secs(3))
                .is_none()
        );
        assert!(a.finish_drag(a.sample_unix, AstronomyDragEnd::Cancel));
        assert!(a.consume_interaction(start + Duration::from_secs(4)));
        assert_eq!(a.nebula.blend, 1.0);
    }

    #[test]
    fn galaxy_return_rebases_the_tour_at_the_actual_completion_or_suspension_time() {
        let (mut a, _) = independent_scenes("galaxy", false);
        a.sky_period = 1;
        let group = a.canvas_group(0).to_owned();
        a.activate_navigation(&group);
        let original = a.material_frames();
        a.record_presented(&original);
        let root = pointer_at(&a.draw_plan[0], 200, [0.0, 0.0]);
        let unix = a.sample_unix;
        assert!(a.focus_galaxy_target(0, unix));
        let start = a.nebula.flight.unwrap().started;
        assert!(a.update_clock(start + Duration::from_secs(2), unix + 2.0, 0, false, false));
        let focused = a.material_frames();
        a.record_presented(&focused);
        assert!(a.reset_at(root));
        let returning = a.nebula.flight.unwrap().started;
        assert!(a.update_clock(
            returning + Duration::from_secs(1),
            unix + 12.0,
            0,
            false,
            false
        ));
        let restored = a.material_frames();
        close_matrix(restored[0].sky.matrix(), original[0].sky.matrix());
        assert_eq!(restored[0].sky.fov_degrees(), original[0].sky.fov_degrees());
        a.record_presented(&restored);
        assert!(a.focus_galaxy_target(0, a.sample_unix));
        let start = a.nebula.flight.unwrap().started;
        assert!(a.update_clock(start + Duration::from_secs(2), unix + 14.0, 0, false, false));
        let focused = a.material_frames();
        a.record_presented(&focused);
        assert!(a.reset_at(root));
        a.powered = false;
        a.update_clock(start + Duration::from_secs(3), unix + 30.0, 0, false, true);
        assert!(a.galaxy_focus.is_none());
        a.powered = true;
        assert!(a.update_clock(start + Duration::from_secs(4), unix + 30.0, 0, false, false));
        close_matrix(
            a.material_frames()[0].sky.matrix(),
            restored[0].sky.matrix(),
        );
    }

    fn pointer_at(canvas: &AstronomyDraw, height: u32, point: [f64; 2]) -> [f64; 2] {
        let x = f64::from(canvas.origin[0])
            + f64::from(canvas.size[0]) * 0.5
            + f64::from(canvas.radius.max(1.0)) * point[0];
        let y = f64::from(canvas.origin[1])
            + f64::from(canvas.size[1]) * 0.5
            + f64::from(canvas.radius.max(1.0)) * point[1];
        [x - 0.5, f64::from(height) - y - 0.5]
    }

    fn independent_scenes(
        scene: &str,
        shared: bool,
    ) -> (AstronomyWallpaper, crate::config::BehaviorConfig) {
        let mut b = crate::config::Config::default().behavior().clone();
        b.wallpaper_astronomy_layout = "independent".into();
        b.wallpaper_astronomy_scene = scene.into();
        let mut a = active_wallpaper();
        a.layout = b.wallpaper_astronomy_layout.clone();
        a.layout_screen = (600, 200);
        a.sample_unix = 1_792_108_800.0;
        (a.earth_view, a.moon_view) = configured_views(&b);
        a.output_identities = vec![
            ("A".into(), 0, 0, 200, 200),
            ("B".into(), 200, 0, 200, 200),
            ("C".into(), 400, 0, 200, 200),
        ];
        if shared {
            for name in ["A", "B"] {
                b.wallpaper_astronomy_outputs.insert(
                    name.into(),
                    crate::config::AstronomyOutputConfig {
                        scene: scene.into(),
                        group: "observatory".into(),
                    },
                );
            }
        }
        assert!(a.update_scene_plan(&b, true, true));
        a.dual_material = scene == "moon";
        let frames = a.material_frames();
        a.record_presented(&frames);
        (a, b)
    }

    #[test]
    fn immersive_zoom_tracks_surface_features_and_returns_to_the_initial_pose() {
        for scene in [
            "earth", "moon", "mars", "jupiter", "saturn", "uranus", "neptune",
        ] {
            for reduced in [false, true] {
                let (mut a, _) = independent_scenes(scene, false);
                a.set_reduced_motion(reduced);
                let before = a.material_frames();
                let point = [0.58, -0.39];
                let root = pointer_at(&a.draw_plan[0], 200, point);
                let normal = |frame: &AstronomyFrame| {
                    let [x, y] = point.map(|v| v as f32 / frame.zoom);
                    let r = surface_radius(frame.body, Some(&frame.basis), [x.into(), y.into()])
                        .unwrap() as f32;
                    let p =
                        transform_direction(&frame.basis, [x, y, (r * r - x * x - y * y).sqrt()]);
                    let metric =
                        p[0].powi(2) + (p[1] / polar_ratio(frame.body)).powi(2) + p[2].powi(2);
                    assert!((metric - 1.).abs() < 2e-6);
                    p
                };
                let expected = normal(&before[0]);
                for steps in [4., -4.] {
                    assert!(a.zoom_gesture(root, steps, true));
                    let start = a.interaction_now();
                    for ms in [35, 90, 200] {
                        assert!(a.consume_interaction(start + Duration::from_millis(ms)));
                        let frames = a.material_frames();
                        a.record_presented(&frames);
                        assert_eq!(frames[1].basis, before[1].basis);
                        assert_eq!(frames[1].zoom, 1.);
                        for (v, w) in normal(&frames[0]).into_iter().zip(expected) {
                            assert!((v - w).abs() < 3e-6, "{scene} {ms}: {v} vs {w}");
                        }
                        if reduced {
                            break;
                        }
                    }
                    assert!(!a.interaction_pending);
                }
                close_matrix(a.material_frames()[0].basis, before[0].basis);
            }
        }
    }

    #[test]
    fn tour_lens_on_globe_sky_preserves_star_and_retires_on_occlusion() {
        let mut a = panoramic_wallpaper();
        let root = [180., 80.];
        let size = a.draw_plan[0].size.map(f64::from);
        let point = panorama_pointer(&a.draw_plan[0], root, 1080).unwrap();
        let star = a.presented_sky.unwrap().ray(point, size).unwrap();
        assert!(a.zoom_gesture(root, 3., true));
        let lens = a.nebula.lens.unwrap();
        assert!(a.consume_interaction(lens.motion.started + Duration::from_millis(80)));
        let view = a.sky_view(a.sample_unix);
        assert!(view.fov_degrees() > lens.target.fov_degrees());
        let pixel = view.project(star, size).unwrap();
        assert!((pixel[0] - point[0]).hypot(pixel[1] - point[1]) < 0.001);
        a.clear_interaction_wake();
        assert!(!a.interaction_pending && !a.nebula.animated());
        assert_eq!(a.panorama.fov_degrees(), lens.target.fov_degrees());
    }

    #[test]
    fn zoom_beyond_limb_stays_finite_and_retains_the_original_hit_policy() {
        let mut a = draggable_wallpaper();
        let initial = a.presented_earth.unwrap();
        let root = pointer_at(&a.draw_plan[0], 1080, [0.999, 0.]);
        assert!(a.zoom_gesture(root, -20., true));
        let start = a.interaction_now();
        let mut last = initial;
        for i in 1..=12 {
            let time = start + Duration::from_millis(i * 19);
            if !a.consume_interaction(time) {
                break;
            }
            let pose = a.body_matrix(CelestialBody::Earth, a.sample_unix);
            assert!(last.into_iter().zip(pose).all(|(v, w)| (v - w).abs() < 0.2));
            last = pose;
        }
        assert!(!a.interaction_pending);
        assert!(a.hit_test(root).is_some());
        a.earth_zoom.presented = Some(a.earth_zoom.scale());
        assert!(a.hit_test(root).is_none());
    }

    #[test]
    fn equal_planets_on_independent_connectors_keep_separate_pending_zoom_and_drag() {
        let (mut a, _) = independent_scenes("earth", false);
        let now = Instant::now();
        let left = pointer_at(&a.draw_plan[0], 200, [0.0, 0.0]);
        let right = pointer_at(&a.draw_plan[1], 200, [0.0, 0.0]);
        assert!(a.zoom(left, 2.0));
        assert!(a.zoom(right, 4.0));
        assert!(a.consume_interaction(now));
        let frames = a.material_frames();
        assert!(frames[1].zoom > frames[0].zoom && frames[0].zoom > 1.0);
        assert_eq!(frames[2].zoom, 1.0);
        a.record_presented(&frames);
        let frozen = frames[1].basis;
        assert!(a.begin_drag(left));
        let captured = a.drag.as_ref().unwrap().canvas.clone();
        assert!(a.drag_motion(pointer_at(&captured, 200, [0.3, -0.35])));
        assert!(a.consume_interaction(now + DRAG_FRAME_INTERVAL));
        let moving = a.material_frames();
        assert_ne!(moving[0].basis, frames[0].basis);
        assert_eq!(moving[1].basis, frozen);
        assert_eq!(moving[0].light, moving[1].light);
        assert!(a.end_drag(a.sample_unix));
    }

    #[test]
    fn grouped_spanning_canvases_share_zoom_and_reset_without_changing_other_groups_or_utc() {
        let (mut a, _) = independent_scenes("earth", true);
        let now = Instant::now();
        let left = pointer_at(&a.draw_plan[0], 200, [-0.5, 0.0]);
        let third = pointer_at(&a.draw_plan[2], 200, [0.0, 0.0]);
        assert!(a.zoom(left, 2.0));
        assert!(a.zoom(third, 3.0));
        assert!(a.consume_interaction(now));
        let before = a.material_frames();
        assert_eq!(before[0].zoom, before[1].zoom);
        assert_ne!(before[0].zoom, before[2].zoom);
        a.record_presented(&before);
        let unix = a.sample_unix;
        let right = pointer_at(&a.draw_plan[1], 200, [0.5, 0.0]);
        assert!(a.reset_at(right));
        // Queued reset may not alter hit testing before the replacement pixels.
        assert_eq!(a.canvas_zoom_scale(0, true), before[0].zoom);
        assert!(a.consume_interaction(now + DRAG_FRAME_INTERVAL));
        let after = a.material_frames();
        assert_eq!((after[0].zoom, after[1].zoom), (1.0, 1.0));
        assert_eq!(after[2].zoom, before[2].zoom);
        assert_eq!(a.sample_unix, unix);
        assert_eq!(after[0].light, before[0].light);
    }

    #[test]
    fn cold_tour_material_preserves_the_full_field_approach_only_for_its_group() {
        let (mut a, _) = independent_scenes("galaxy", true);
        a.tour_destination(Some(("B".into(), 0)));
        assert!(a.apply_destination(a.sample_unix));
        let group = a.scene_plan[0].group_key.clone();
        let other = a.scene_plan[2].group_key.clone();
        a.activate_navigation(&group);
        let start = a.nebula.flight.as_ref().unwrap().started;
        let first = a.panorama;
        a.activate_navigation(&other);
        assert!(!a.defer_field_launch("C", start));
        assert!(!a.defer_field_launch("unknown", start));
        // Repeated prepares and one slow first draw, all while the old
        // image is the only one visible. No wall-clock sleeps in this test.
        for ms in [50, 900, 1400, 2000] {
            let now = start + Duration::from_millis(ms);
            assert!(a.defer_field_launch("B", now));
            assert!(a.consume_interaction(now));
            assert_eq!(a.active_navigation, other);
            assert_eq!(a.navigation_states[&group].panorama, first);
        }
        let reveal = start + Duration::from_millis(2600);
        assert!(a.defer_field_launch("A", reveal));
        assert!(a.consume_interaction(reveal + Duration::from_millis(700)));
        assert!(!a.defer_field_launch("B", reveal + Duration::from_millis(740)));
        a.activate_navigation(&group);
        assert!((a.nebula.flight.as_ref().unwrap().phase - 0.5).abs() < 1e-6);
        assert_ne!(a.panorama, first);
        assert!(a.consume_interaction(reveal + Duration::from_millis(1400)));
        assert_eq!(a.settled_field(&group), Some(Some(0)));
        assert!(!a.defer_field_launch("B", reveal + Duration::from_secs(2)));
        a.tour_destination(Some(("B".into(), 1)));
        assert!(a.apply_destination(a.sample_unix));
        a.set_reduced_motion(true);
        assert!(!a.defer_field_launch("A", reveal + Duration::from_secs(3)));
        assert!(a.consume_interaction(reveal + Duration::from_secs(3)));
        assert_eq!(a.settled_field(&group), Some(Some(1)));
    }

    #[test]
    fn sky_search_respects_the_output_group_and_settles_hidden_flights() {
        let (mut a, _) = independent_scenes("galaxy", true);
        let original = a.material_frames();
        let orion =
            crate::backend::compositor_common::sky_catalog::destination("jwm-wallpaper:sky:Ori")
                .unwrap();
        a.destination = Some((Some("missing".into()), orion));
        assert!(!a.apply_destination(a.sample_unix));
        a.destination = Some((Some("A".into()), orion));
        assert!(a.apply_destination(a.sample_unix));
        let moved = a.material_frames();
        assert_ne!(original[0].sky, moved[0].sky);
        assert_eq!(moved[0].sky, moved[1].sky);
        assert_eq!(original[2].sky, moved[2].sky);
        a.visible_canvases = vec![false, false, true];
        a.destination = Some((Some("B".into()), Destination::DeepSky(0)));
        assert!(a.apply_destination(a.sample_unix));
        let group = a.scene_plan[0].group_key.clone();
        a.activate_navigation(&group);
        assert_eq!(a.galaxy_focus, Some(0));
        assert!(!a.nebula.animated());
        assert_eq!(a.nebula.blend, 1.);
        assert!(!a.apply_destination(a.sample_unix));
    }

    // Supply a deterministic timestamp for pointer batches that arrive
    // between draws. The production clock never precedes the last frame.
    fn flick(a: &mut AstronomyWallpaper, t: Instant, end: AstronomyDragEnd) {
        a.last_interaction_frame = Some(t);
        assert!(a.begin_drag([800., 400.]));
        a.last_interaction_frame = Some(t + Duration::from_millis(60));
        assert!(a.drag_motion([960., 480.]));
        assert!(a.finish_drag(a.sample_unix, end));
    }

    #[test]
    fn galaxy_glide_is_frame_independent_regrabbable_and_local_to_one_screen() {
        let t = Instant::now() + Duration::from_secs(10);
        let mut a = cadence_pair(CelestialBody::Galaxy, CelestialBody::Galaxy);
        let mut b = cadence_pair(CelestialBody::Galaxy, CelestialBody::Galaxy);
        let right = a.material_frames()[1].sky;
        for scene in [&mut a, &mut b] {
            flick(scene, t, AstronomyDragEnd::Release);
        }
        let at = |ms| t + Duration::from_millis(ms);
        assert!(a.consume_interaction(at(90)));
        let first = a.material_frames();
        assert!(first[0].observer[0] < 0.0 && first[0].observer[1] > 0.0);
        assert!(first[0].moving && !first[1].moving);
        assert_eq!(first[1].observer, [0.; 2]);
        assert_eq!(first[1].sky, right);
        a.record_presented(&first);
        assert!(a.begin_drag([720., 360.]));
        assert_eq!(a.observer(), first[0].observer);
        assert_eq!(a.material_frames()[0].sky, first[0].sky);
        assert!(a.glide.is_none());
        a.abort_drag();
        assert!(a.glide.is_some());
        assert!(a.consume_interaction(at(210)));
        let middle = a.material_frames();
        assert_ne!(middle[0].sky, first[0].sky);
        assert!(middle[0].observer[0].abs() < first[0].observer[0].abs());
        for scene in [&mut a, &mut b] {
            assert!(scene.consume_interaction(at(390)));
            assert!(scene.interaction_deadline(at(420)).is_none());
            assert_eq!(scene.observer(), [0.; 2]);
            assert!(scene.glide.is_none());
        }
        assert_eq!(a.material_frames()[0].sky, b.material_frames()[0].sky);
    }

    #[test]
    fn regrab_before_an_admitted_release_preserves_the_presented_observer() {
        let t = Instant::now() + Duration::from_secs(10);
        let mut a = cadence_pair(CelestialBody::Galaxy, CelestialBody::Galaxy);
        let original = a.material_frames();
        flick(&mut a, t, AstronomyDragEnd::Release);
        assert_ne!(a.observer(), original[0].observer);
        assert!(a.begin_drag([730., 320.]));
        assert!(a.consume_interaction(t + Duration::from_millis(120)));
        let captured = a.material_frames();
        assert_eq!(captured[0].sky, original[0].sky);
        assert_eq!(captured[0].observer, original[0].observer);
        assert!(a.drag_motion([820., 390.]));
        assert_eq!(a.observer(), original[0].observer);
        assert!(a.consume_interaction(t + Duration::from_millis(150)));
        assert_ne!(a.observer(), original[0].observer);
    }

    #[test]
    fn galaxy_glide_cancellation_zoom_and_occlusion_preserve_navigation() {
        let t = Instant::now() + Duration::from_secs(10);
        let mut a = cadence_pair(CelestialBody::Galaxy, CelestialBody::Galaxy);
        flick(&mut a, t, AstronomyDragEnd::Cancel);
        assert!(a.glide.is_none());
        a.set_reduced_motion(true);
        flick(&mut a, t, AstronomyDragEnd::Release);
        assert!(a.glide.is_none());
        a.set_reduced_motion(false);
        flick(&mut a, t, AstronomyDragEnd::Release);
        assert!(a.consume_interaction(t + Duration::from_millis(110)));
        let frames = a.material_frames();
        a.record_presented(&frames);
        assert!(a.zoom([300., 350.], 1.0));
        assert!(a.consume_interaction(t + Duration::from_millis(140)));
        let zoomed = a.material_frames()[0].sky;
        assert!(zoomed.fov_degrees() < frames[0].sky.fov_degrees());
        assert!(a.consume_interaction(t + Duration::from_millis(450)));
        let settled = a.material_frames()[0].sky;
        assert!(settled.fov_degrees() < zoomed.fov_degrees());
        assert!(!a.interaction_pending);
        flick(
            &mut a,
            t + Duration::from_secs(1),
            AstronomyDragEnd::Release,
        );
        assert!(a.glide.is_some());
        assert!(a.update_visibility(&[(0, 0, 1920, 1080)]));
        a.settle_hidden_navigation(a.sample_unix);
        assert!(a.glide.is_none());
        assert!(!a.interaction_pending);
    }

    #[test]
    fn nebula_throw_changes_only_the_model_and_can_be_stopped() {
        let mut a = cadence_pair(CelestialBody::Galaxy, CelestialBody::Galaxy);
        a.galaxy_focus = Some(0);
        a.nebula.blend = 1.;
        let start = a.material_frames();
        a.record_presented(&start);
        let t = Instant::now() + Duration::from_secs(10);
        flick(&mut a, t, AstronomyDragEnd::Release);
        assert!(a.consume_interaction(t + Duration::from_millis(90)));
        let first = a.material_frames();
        assert!(a.consume_interaction(t + Duration::from_millis(170)));
        let later = a.material_frames();
        assert_ne!(first[0].nebula.orientation, later[0].nebula.orientation);
        assert_eq!(later[0].sky, start[0].sky);
        assert_eq!(later[0].nebula.distance, start[0].nebula.distance);
        assert!(a.set_reduced_motion(true));
        assert_eq!(a.observer(), [0.; 2]);
        assert!(a.glide.is_none());
    }

    #[test]
    fn other_output_ticks_do_not_keep_a_stationary_drag_soft() {
        let mut a = cadence_pair(CelestialBody::Galaxy, CelestialBody::Galaxy);
        let start = Instant::now();
        assert!(a.begin_drag([100., 100.]));
        assert!(a.drag_motion([580., 350.]));
        a.track_sky_motion(start);
        let frames = a.material_frames();
        assert!(frames[0].moving && !frames[1].moving);
        // The other output continues requesting frames without pointer events.
        a.track_sky_motion(start + Duration::from_millis(90));
        assert!(a.refine.take_due(start + Duration::from_millis(120)));
        a.track_sky_motion(start + Duration::from_millis(140));
        assert!(!a.material_frames()[0].moving);
        assert!(a.drag_motion([620., 320.]));
        a.track_sky_motion(start + Duration::from_millis(160));
        assert!(a.material_frames()[0].moving);
    }

    #[test]
    fn independent_galaxy_panoramas_hold_their_own_pose_and_lens() {
        let (mut a, _) = independent_scenes("galaxy", false);
        let now = Instant::now();
        let baseline = a.material_frames();
        assert!(a.begin_drag([100.0, 100.0]));
        assert!(a.sky_drag.is_some() && a.drag.is_none());
        assert!(a.drag_motion([580.0, 350.0]));
        assert!(a.consume_interaction(now));
        let moved = a.material_frames();
        assert_ne!(moved[0].sky.matrix(), baseline[0].sky.matrix());
        assert_eq!(moved[1].sky, baseline[1].sky);
        a.record_presented(&moved);
        assert!(a.end_drag(a.sample_unix));
        assert!(a.zoom([300.0, 100.0], 3.0));
        assert!(a.consume_interaction(now + DRAG_FRAME_INTERVAL));
        let zoomed = a.material_frames();
        assert_eq!(zoomed[0].sky.fov_degrees(), baseline[0].sky.fov_degrees());
        assert!(zoomed[1].sky.fov_degrees() < baseline[1].sky.fov_degrees());
    }

    #[test]
    fn scene_navigation_follows_connector_across_reordering_and_geometry_changes() {
        let (mut a, b) = independent_scenes("mars", false);
        let center = pointer_at(&a.draw_plan[0], 200, [0.0, 0.0]);
        assert!(a.zoom(center, 3.0));
        assert!(a.consume_interaction(Instant::now()));
        let before = a.material_frames();
        a.record_presented(&before);
        a.output_identities[0].1 = 400;
        a.output_identities[2].1 = 0;
        a.output_identities.reverse();
        a.update_scene_plan(&b, true, true);
        let after = a.material_frames();
        let a_frame = after.iter().find(|f| f.group == before[0].group).unwrap();
        assert_eq!(a_frame.zoom, before[0].zoom);
        assert_eq!(a_frame.canvas.origin, [400.0, 0.0]);
        assert_eq!(after[0].zoom, 1.0);
    }

    #[test]
    fn giant_planet_picking_uses_each_displays_presented_pole_and_visible_sky() {
        for scene in ["jupiter", "saturn", "uranus", "neptune"] {
            let (mut a, _) = independent_scenes(scene, false);
            let mut frames = a.material_frames();
            let body = frames[0].body;
            let turn = |axis| {
                CelestialRotation::axis_angle(axis, std::f64::consts::FRAC_PI_2)
                    .unwrap()
                    .matrix()
            };
            frames[0].basis = CelestialRotation::default().matrix();
            frames[1].basis = turn([0., 0., 1.]);
            frames[2].basis = turn([1., 0., 0.]);
            a.record_presented(&frames);
            let rim = (1. + f64::from(polar_ratio(body))) * 0.5;
            for (index, vertical, horizontal) in
                [(0, false, true), (1, true, false), (2, true, true)]
            {
                for (p, surface) in [([0., rim], vertical), ([rim, 0.], horizontal)] {
                    let root = pointer_at(&a.draw_plan[index], 200, p);
                    assert_eq!(a.hit_test(root).is_some(), surface, "{scene} {index} {p:?}");
                    assert_eq!(a.sky_hit_test(root).is_some(), !surface);
                }
            }
        }
    }

    #[test]
    fn rotating_sky_remains_active_until_even_the_polar_limb_covers_the_clip() {
        let (mut a, _) = independent_scenes("jupiter", false);
        a.earth_view.rotating = false;
        a.sky_period = 1;
        a.visible_canvases = vec![true, false, false];
        let key = a.canvas_group(0).to_owned();
        a.activate_navigation(&key);
        let radius = f64::from(a.draw_plan[0].radius);
        a.earth_zoom.admitted_log = (148. / radius).ln();
        assert!(a.frame_interval().is_some());
        a.earth_zoom.admitted_log = (190. / radius).ln();
        assert!(a.frame_interval().is_none());
    }

    #[test]
    fn a_visible_saturn_ring_grabs_the_body_instead_of_the_background_panorama() {
        let (mut a, _) = independent_scenes("saturn", false);
        let point = pointer_at(&a.draw_plan[0], 200, [1.6, 0.0]);
        assert_eq!(a.hit_test(point).unwrap().0, CelestialBody::Saturn);
        assert!(a.begin_drag(point));
        assert!(a.drag.is_some() && a.sky_drag.is_none());
        a.abort_drag();
        assert!(!a.has_drag());
    }

    fn assert_same_basis(actual: [f32; 9], expected: [f32; 9]) {
        for (actual, expected) in actual.into_iter().zip(expected) {
            assert!((actual - expected).abs() < 2e-6, "{actual} != {expected}");
        }
    }

    #[test]
    fn wheel_zoom_is_coalesced_bounded_and_hit_tests_only_presented_pixels() {
        let now = Instant::now();
        let mut a = draggable_wallpaper();
        let base = a.draw_plan[0].clone();
        let center = pointer_at(&base, a.layout_screen.1, [0.0, 0.0]);
        let outside = pointer_at(&base, a.layout_screen.1, [1.3, 0.0]);
        let unix = a.sample_unix;
        assert!(a.zoom(center, 4.0));
        assert_eq!(a.earth_zoom.scale(), 1.0);
        assert_eq!(a.moon_zoom.scale(), 1.0);
        assert!(a.hit_test(outside).is_none());
        assert!(a.consume_interaction(now));
        assert!((a.earth_zoom.scale() - (4.0 * ZOOM_LOG_STEP).exp() as f32).abs() < 1e-6);
        assert!(a.hit_test(outside).is_none());
        a.earth_zoom.presented = Some(a.earth_zoom.scale());
        assert_eq!(a.hit_test(outside).unwrap().0, CelestialBody::Earth);
        assert!(
            (a.hit_test(outside).unwrap().1.radius - base.radius * a.earth_zoom.scale()).abs()
                < 1e-5
        );
        assert_eq!(a.sample_unix, unix);
        assert!(a.zoom(center, -4.0));
        assert!(a.consume_interaction(now + DRAG_FRAME_INTERVAL));
        assert!((a.earth_zoom.scale() - 1.0).abs() < 1e-6);
        assert!(a.interaction_deadline(now).is_none());
        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0] {
            assert!(!a.zoom(center, invalid));
        }
        assert!(!a.zoom([f64::NAN, 0.0], 1.0));
        assert!(a.zoom(center, 1e100));
        assert!(a.consume_interaction(now + DRAG_FRAME_INTERVAL * 2));
        assert_eq!(a.earth_zoom.scale(), MAX_BODY_ZOOM as f32);
        assert!(!a.zoom(center, 1.0));
        assert!(a.zoom(center, -1e100));
        assert!(a.consume_interaction(now + DRAG_FRAME_INTERVAL * 3));
        assert_eq!(a.earth_zoom.scale(), MIN_BODY_ZOOM as f32);
        assert!(!a.zoom(center, -1.0));
    }

    #[test]
    fn grabbing_visible_zoom_freezes_geometry_and_refusal_restores_queued_wheel() {
        let now = Instant::now();
        let mut a = draggable_wallpaper();
        let center = pointer_at(&a.draw_plan[0], a.layout_screen.1, [0.0, 0.0]);
        assert!(a.zoom(center, 3.0));
        assert!(a.consume_interaction(now));
        let requested = a.earth_zoom.requested_log;
        let admitted = a.earth_zoom.admitted_log;
        assert!(a.begin_drag(center));
        assert_eq!(a.earth_zoom.scale(), 1.0);
        assert!(!a.zoom(center, 1.0));
        a.abort_drag();
        assert_eq!(a.earth_zoom.requested_log, requested);
        assert_eq!(a.earth_zoom.admitted_log, admitted);
        assert!(!a.has_drag());
        a.earth_zoom.presented = Some(a.earth_zoom.scale());
        assert!(a.begin_drag(center));
        let canvas = a.drag.as_ref().unwrap().canvas.clone();
        let target = pointer_at(&canvas, a.layout_screen.1, [0.4, 0.3]);
        assert!(a.drag_motion(target));
        assert!(a.consume_interaction(now + DRAG_FRAME_INTERVAL));
        let expected = CelestialArcball::new(
            [0.0, 0.0],
            CelestialRotation::from_matrix(&a.presented_earth.unwrap()),
        )
        .unwrap()
        .orientation_at([0.4, 0.3])
        .unwrap()
        .matrix();
        assert_same_basis(a.body_matrix(CelestialBody::Earth, a.sample_unix), expected);
    }

    #[test]
    fn earth_and_moon_zoom_are_independent_and_reset_only_matching_configuration() {
        let now = Instant::now();
        let mut a = draggable_wallpaper();
        a.layout_screen = (200, 100);
        a.draw_plan = astronomy_draw_plan(
            a.layout_screen,
            &[(0, 0, 100, 100), (100, 0, 100, 100)],
            true,
            None,
        );
        a.dual_material = true;
        a.bodies = vec![CelestialBody::Earth, CelestialBody::Moon];
        let earth = pointer_at(&a.draw_plan[0], a.layout_screen.1, [0.0, 0.0]);
        let moon = pointer_at(&a.draw_plan[1], a.layout_screen.1, [0.0, 0.0]);
        assert!(a.zoom(earth, 2.0));
        assert!(a.zoom(moon, 5.0));
        assert!(a.consume_interaction(now));
        let moon_scale = a.moon_zoom.scale();
        assert!(moon_scale > a.earth_zoom.scale());
        assert!(!a.update_views(a.earth_view, a.moon_view));
        assert_eq!(a.moon_zoom.scale(), moon_scale);
        let mut earth_view = a.earth_view;
        earth_view.roll += 45.0;
        assert!(a.update_views(earth_view, a.moon_view));
        assert_eq!(a.earth_zoom.scale(), 1.0);
        assert_eq!(a.moon_zoom.scale(), moon_scale);
    }

    #[test]
    fn panorama_drag_freezes_presented_sky_and_keeps_true_light_and_release_endpoint() {
        let now = Instant::now();
        let mut a = panoramic_wallpaper();
        let unix = a.sample_unix;
        a.sky_period = 1;
        let displayed = a.sky_view(unix - 0.7);
        a.presented_sky = Some(displayed);
        let start = [8.0, 8.0];
        let endpoint = [2220.0, 1450.0];
        let body = a.body_matrix(CelestialBody::Earth, unix);
        assert!(a.begin_drag(start));
        assert!(a.drag.is_none() && a.sky_drag.is_some());
        let capture = a.sky_drag.as_ref().unwrap();
        let expected = capture
            .gesture
            .orientation_at(panorama_pointer(&capture.canvas, endpoint, a.layout_screen.1).unwrap())
            .unwrap();
        assert!(a.update_clock(now, unix, 28800, false, false));
        assert_same_basis(a.sky_view(unix).matrix(), displayed.matrix());
        assert_eq!(a.frame_interval(), Some(Duration::from_secs(1)));
        assert!(a.drag_motion([200.0, 500.0]));
        assert!(a.drag_motion(endpoint));
        assert!(a.update_clock(
            now + DRAG_FRAME_INTERVAL,
            unix + 7200.0,
            28800,
            false,
            false
        ));
        assert_same_basis(a.sky_view(a.sample_unix).matrix(), expected.matrix());
        assert_same_basis(a.body_matrix(CelestialBody::Earth, a.sample_unix), body);
        assert_ne!(solar_direction(unix), solar_direction(a.sample_unix));
        assert_ne!(lunar_phase_light(unix), lunar_phase_light(a.sample_unix));
        a.presented_sky = Some(a.sky_view(a.sample_unix));
        let old_sample = a.sample_unix;
        // Releasing without another MotionNotify still incorporates its endpoint.
        let final_point = [-1100.0, -720.0];
        let capture = a.sky_drag.as_ref().unwrap();
        let final_pose = capture
            .gesture
            .orientation_at(
                panorama_pointer(&capture.canvas, final_point, a.layout_screen.1).unwrap(),
            )
            .unwrap();
        assert!(a.drag_motion(final_point));
        assert!(a.end_drag(unix + 7210.0));
        assert_same_basis(a.sky_view(old_sample).matrix(), expected.matrix());
        assert!(a.sky_release.is_some());
        assert!(a.update_clock(
            now + DRAG_FRAME_INTERVAL * 2,
            unix + 7210.0,
            28800,
            false,
            false
        ));
        assert_same_basis(a.sky_view(a.sample_unix).matrix(), final_pose.matrix());
        assert!(a.sky_release.is_none());
        assert!(a.interaction_deadline(now).is_none());
    }

    #[test]
    fn panorama_wheel_changes_only_sky_and_grab_refusal_preserves_pending_state() {
        let now = Instant::now();
        let mut a = panoramic_wallpaper();
        let corner = [8.0, 8.0];
        let initial = a.panorama;
        assert!(a.zoom(corner, 3.0));
        let requested = a.requested_panorama.unwrap();
        assert!(requested.fov_degrees() < initial.fov_degrees());
        assert_eq!(a.panorama, initial);
        assert_eq!(a.earth_zoom.scale(), 1.0);
        assert_eq!(a.moon_zoom.scale(), 1.0);
        assert!(a.begin_drag(corner));
        assert!(a.requested_panorama.is_none());
        assert!(!a.zoom(corner, 1.0));
        a.abort_drag();
        assert!(a.sky_drag.is_none());
        assert_eq!(a.panorama, initial);
        assert_eq!(a.requested_panorama, Some(requested));
        assert!(a.interaction_pending);
        assert!(a.consume_interaction(now));
        assert_eq!(a.panorama.fov_degrees(), requested.fov_degrees());
        assert_eq!(
            a.presented_sky.unwrap().fov_degrees(),
            initial.fov_degrees()
        );
        assert!(!a.zoom([-100.0, -100.0], 1.0));
        assert!(!a.zoom(corner, f64::NAN));
    }

    #[test]
    fn panorama_wheel_keeps_the_star_in_the_pointed_clip_of_a_spanning_sky() {
        let (mut a, _) = independent_scenes("earth", true);
        let now = Instant::now();
        let before = a.material_frames();
        let root = [391.0, 13.25];
        // Second monitor of a 400x200 group, plus an independent 200x200
        // monitor. Use the shared canvas's bottom-left pixel coordinates.
        let point = [391.5, 186.25];
        let size = [400.0, 200.0];
        let star = before[1].sky.ray(point, size).unwrap();
        for _ in 0..4 {
            assert!(a.zoom(root, 1.0));
        }
        assert!(a.consume_interaction(now));
        let after = a.material_frames();
        assert!(after[1].sky.fov_degrees() < before[1].sky.fov_degrees());
        let pixel = after[1].sky.project(star, size).unwrap();
        assert!((pixel[0] - point[0]).hypot(pixel[1] - point[1]) < 0.001);
        assert_eq!(after[1].sky, after[0].sky);
        assert_eq!(after[2].sky, before[2].sky);
        assert_eq!(after[1].basis, before[1].basis);
        assert_eq!(after[1].zoom, before[1].zoom);
        a.record_presented(&after);
        assert!(a.reset_at([8.0, 8.0]));
        assert!(a.consume_interaction(now + DRAG_FRAME_INTERVAL));
        assert_eq!(a.material_frames()[1].sky, before[1].sky);
    }

    #[test]
    fn panorama_wheel_preserves_a_queued_drag_endpoint_and_resumes_the_sky_tour() {
        let mut a = panoramic_wallpaper();
        let unix = a.sample_unix;
        a.sky_period = 1;
        a.presented_sky = Some(a.sky_view(unix));
        let endpoint = [1870.25, 47.5];
        assert!(a.begin_drag([8.0, 8.0]));
        assert!(a.drag_motion(endpoint));
        let drag = a.sky_drag.as_ref().unwrap();
        let point = panorama_pointer(&drag.canvas, endpoint, a.layout_screen.1).unwrap();
        let size = drag.canvas.size.map(f64::from);
        let mut turned = a.presented_sky.unwrap();
        turned.set_orientation(drag.gesture.orientation_at(point).unwrap());
        let star = turned.ray(point, size).unwrap();
        assert!(a.end_drag(unix));
        assert!(a.zoom(endpoint, 3.0));
        assert!(a.consume_interaction(Instant::now()));
        let zoomed = a.sky_view(unix);
        let pixel = zoomed.project(star, size).unwrap();
        assert!((pixel[0] - point[0]).hypot(pixel[1] - point[1]) < 0.001);
        assert_ne!(a.sky_view(unix + 1.0).matrix(), zoomed.matrix());
    }

    #[test]
    fn panorama_body_priority_and_lifecycle_retire_all_interaction_wakes() {
        let now = Instant::now();
        for reason in 0..3 {
            let mut a = panoramic_wallpaper();
            let center = pointer_at(&a.draw_plan[0], a.layout_screen.1, [0.0, 0.0]);
            assert!(a.begin_drag(center));
            assert!(a.drag.is_some() && a.sky_drag.is_none());
            a.abort_drag();
            assert!(a.begin_drag([8.0, 8.0]));
            assert!(a.drag_motion([600.0, 500.0]));
            match reason {
                0 => {
                    a.powered = false;
                    a.update_clock(now, a.sample_unix, 0, false, false);
                }
                1 => {
                    a.update_clock(now, a.sample_unix, 0, true, false);
                }
                _ => {
                    a.take_failed_material();
                }
            }
            assert!(!a.has_drag());
            assert!(a.sky_release.is_none());
            assert!(!a.interaction_pending);
            assert!(a.interaction_deadline(now).is_none());
        }
        let mut a = panoramic_wallpaper();
        assert!(a.zoom([8.0, 8.0], 2.0));
        assert!(a.consume_interaction(now));
        a.reset_sky();
        assert_eq!(a.panorama, PanoramaView::default());
        assert!(a.requested_panorama.is_none());
        assert!(a.presented_sky.is_none());
    }

    #[test]
    fn detail_loading_is_lazy_gpu_bounded_and_attempted_once_without_blocking_base() {
        let mut a = draggable_wallpaper();
        a.path = "/unused/detail-source.jpg".into();
        a.earth_width = 4096;
        a.earth_zoom.request(4.0);
        a.earth_zoom.admit();
        a.request_details();
        assert!(!a.earth_detail.attempted);
        a.max_texture_edge = 4096;
        a.request_details();
        assert!(a.earth_detail.attempted);
        assert!(a.earth_detail.pending.is_none());
        a.earth_detail = AstronomyDetail::default();
        a.max_texture_edge = 16384;
        a.request_details();
        assert!(a.earth_detail.pending.is_some());
        assert!(!a.moon_detail.attempted);
        // A cancelled/failed optional result must not start a decoder each tick.
        a.earth_detail.pending = None;
        a.request_details();
        assert!(a.earth_detail.pending.is_none());
        assert!(!a.failed);
        assert!(a.presented_earth.is_some());
        let mut ordinary = draggable_wallpaper();
        ordinary.max_texture_edge = 8192;
        ordinary.earth_width = 4096;
        ordinary.path = a.path;
        ordinary.request_details();
        assert!(!ordinary.earth_detail.attempted);
        ordinary.earth_zoom.request(4.0);
        ordinary.earth_zoom.admit();
        ordinary.powered = false;
        ordinary.request_details();
        assert!(!ordinary.earth_detail.attempted);
    }

    #[test]
    fn moon_detail_waits_for_the_base_and_skips_a_2k_gpu() {
        let custom = tempfile::NamedTempFile::new().unwrap();
        for edge in [2048, 8192] {
            let mut a = draggable_wallpaper();
            a.dual_material = true;
            a.bodies = vec![CelestialBody::Moon];
            a.moon_configured_path = custom.path().to_str().unwrap().to_owned();
            a.moon_zoom.request(4.0);
            a.moon_zoom.admit();
            a.max_texture_edge = edge;
            a.request_details();
            assert!(!a.moon_detail.attempted);
            assert!(a.moon_detail.pending.is_none());
            assert!(a.frame_interval().is_some());

            a.moon_width = 2048;
            a.request_details();
            assert!(a.moon_detail.attempted);
            assert_eq!(a.moon_detail.pending.is_some(), edge > 2048);
        }
    }

    #[test]
    fn terminal_material_failure_releases_optional_detail_textures_too() {
        let earth = glow::NativeTexture(std::num::NonZeroU32::new(101).unwrap());
        let moon = glow::NativeTexture(std::num::NonZeroU32::new(102).unwrap());
        let mut a = panoramic_wallpaper();
        a.earth_detail.texture = Some(earth);
        a.moon_detail.texture = Some(moon);
        assert_eq!(
            a.take_failed_material(),
            [None, None, None, None, Some(earth), Some(moon)]
        );
        assert_eq!(a.take_failed_material(), [None; 6]);
        assert!(a.presented_sky.is_none());
    }

    #[test]
    fn earth_layers_keep_independent_cloud_and_inverted_light_channels() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let cloud = dir.path().join("cloud.png");
        let night = dir.path().join("night.png");
        let invalid = dir.path().join("wrong-projection.png");
        image::RgbaImage::from_pixel(16, 8, image::Rgba([93, 140, 210, 0]))
            .save(&cloud)
            .unwrap();
        image::GrayImage::from_fn(8, 4, |x, y| image::Luma([(8 * y + x) as u8 * 8]))
            .save(&night)
            .unwrap();
        image::GrayImage::new(3, 2).save(&invalid).unwrap();
        let cancelled = AtomicBool::new(false);
        let decode = |cloud, night| decode_earth_layers(cloud, night, 8, &cancelled);
        let (cloud, night, invalid) = (cloud.to_str(), night.to_str(), invalid.to_str());
        let both = decode(cloud, night).unwrap();
        assert_eq!((both.width, both.height), (8, 4));
        for (i, pixel) in both.rgba.chunks_exact(4).enumerate() {
            assert_eq!(&pixel[..3], &[93, 128, 128]);
            assert_eq!(pixel[3], 255 - i as u8 * 8);
        }
        for absent in [None, invalid] {
            let clouds = decode(cloud, absent).unwrap();
            let lights = decode(absent, night).unwrap();
            assert!(
                clouds
                    .rgba
                    .chunks_exact(4)
                    .all(|p| p == [93, 128, 128, 255])
            );
            for (i, pixel) in lights.rgba.chunks_exact(4).enumerate() {
                assert_eq!(&pixel[..3], &[0, 0, 0]);
                assert_eq!(pixel[3], 255 - i as u8 * 8);
            }
            assert!(decode(absent, absent).is_none());
        }
        cancelled.store(true, Ordering::Release);
        assert!(decode(cloud, night).is_none());
    }

    #[test]
    fn cloud_slopes_wrap_longitude_clamp_latitude_and_reserve_missing_map_code() {
        let dir = tempfile::tempdir().unwrap();
        let cloud = dir.path().join("ramp.png");
        let ramp = [128, 255, 128, 0, 255, 0, 255, 255];
        image::GrayImage::from_raw(4, 2, ramp.to_vec())
            .unwrap()
            .save(&cloud)
            .unwrap();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let data = decode_earth_layers(cloud.to_str(), None, 4, &cancel).unwrap();
        let east = [255, 128, 1, 128, 1, 128, 255, 128];
        let south = [191, 1, 191, 255];
        for (i, pixel) in data.rgba.chunks_exact(4).enumerate() {
            assert_eq!(pixel, [ramp[i], east[i], south[i % 4], 255]);
        }
    }

    #[test]
    fn moon_relief_filters_at_texel_centres_across_the_seam_and_clamps_the_poles() {
        use std::sync::atomic::AtomicBool;
        let grid =
            image::GrayImage::from_raw(4, 2, vec![0, 40, 80, 120, 160, 180, 200, 220]).unwrap();
        let cancelled = AtomicBool::new(false);
        let mut pixels = vec![17; 8 * 4 * 4];
        pack_moon_relief(&mut pixels, 8, &grid, &cancelled).unwrap();
        assert_eq!(pixels[3], 30); // 1/4 of the last column, 3/4 of the first
        assert_eq!(pixels[31], 90);
        assert_eq!(pixels[99], 175); // clamp the southern edge
        assert!(pixels.chunks_exact(4).all(|p| p[..3] == [17; 3]));
        pack_moon_relief(&mut pixels[..8], 2, &grid, &cancelled).unwrap();
        assert_eq!((pixels[3], pixels[7]), (95, 155));
        assert!(pack_moon_relief(&mut pixels, 8, &grid, &AtomicBool::new(true)).is_none());
    }

    #[test]
    fn lunar_height_is_optional_and_never_comes_from_custom_alpha() {
        use std::sync::atomic::AtomicBool;
        let cancelled = AtomicBool::new(false);
        let dir = tempfile::tempdir().unwrap();
        let fixture = dir.path().join("custom.png");
        image::RgbaImage::from_pixel(8, 4, image::Rgba([32, 90, 160, 8]))
            .save(&fixture)
            .unwrap();
        let path = fixture.to_str().unwrap();
        let map = decode_moon_map(path, 2048, false, &cancelled).unwrap();
        assert!(map.rgba.chunks_exact(4).all(|p| p == [32, 90, 160, 255]));
        assert!(decode_moon_map(path, 2048, false, &AtomicBool::new(true)).is_none());
    }

    #[test]
    fn moon_override_keeps_its_own_geography_at_both_levels_of_detail() {
        use std::sync::atomic::AtomicBool;
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("moon-nasa-lroc.jpg");
        let relief = dir.path().join("moon-nasa-lola.png");
        let detail = dir.path().join("moon-nasa-lroc-8k.jpg");
        image::RgbImage::new(8, 4).save(&base).unwrap();
        let cancelled = AtomicBool::new(false);
        let decode = |edge, catalogue| {
            decode_moon_map(base.to_str().unwrap(), edge, catalogue, &cancelled).unwrap()
        };
        let flat = |data: &WallpaperImageData| data.rgba.chunks_exact(4).all(|p| p[3] == 255);
        assert!(flat(&decode(2048, true))); // no sibling
        image::GrayImage::new(8, 4).save(&relief).unwrap();
        assert!(flat(&decode(8192, true))); // wrong grid
        std::fs::copy(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/assets/astronomy/moon-nasa-lola.png"
            ),
            &relief,
        )
        .unwrap();
        assert!(!flat(&decode(2048, true)));
        assert!(!flat(&decode(8192, true)));
        assert!(flat(&decode(8192, false))); // explicit path
        std::fs::copy(&base, &detail).unwrap();
        assert!(decode_moon_map(detail.to_str().unwrap(), 8192, true, &cancelled).is_none());
    }

    #[test]
    fn lroc_closeup_fits_only_the_narrow_detail_budget_and_keeps_lola_registration() {
        use crate::backend::compositor_common::image_source;
        use std::sync::atomic::AtomicBool;
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/astronomy/");
        let detail = format!("{dir}moon-nasa-lroc-8k.jpg");
        assert!(
            image_source::open_regular_image_bounded(&detail, 8192, 4096, 128 * 1024 * 1024)
                .is_err()
        );
        let map = decode_moon_map(&detail, 4096, true, &AtomicBool::new(false)).unwrap();
        assert_eq!((map.width, map.height), (4096, 2048));
        let height = |x: usize, y: usize| map.rgba[4 * (y * 4096 + x) + 3];
        assert_eq!(height(1918, 1516), 106); // Tycho
        assert_eq!(height(1819, 914), 91); // Copernicus
        assert_eq!(height(2719, 830), 87); // Mare Crisium
    }

    #[test]
    fn sky_decoder_preserves_packed_rgba_and_gpu_downscale_never_uses_alpha_as_opacity() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "jwm-packed-sky-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("sky.png");
        let fixture = image::RgbaImage::from_fn(16, 8, |x, _| {
            image::Rgba([80, 140, 190, if x < 8 { 0 } else { 255 }])
        });
        fixture.save(&path).unwrap();
        let cancelled = AtomicBool::new(false);
        let native = decode_astronomy_sky(path.to_str().unwrap(), 0, &cancelled).unwrap();
        assert_eq!((native.width, native.height), (16, 8));
        assert_eq!(&*native.rgba, fixture.as_raw());
        let detail = decode_celestial_map(path.to_str().unwrap(), 8192, 8192, &cancelled).unwrap();
        assert_eq!(
            (detail.width, detail.height),
            (16, 8),
            "detail requests must never upscale a small observed image"
        );
        let reduced = decode_astronomy_sky(path.to_str().unwrap(), 8, &cancelled).unwrap();
        assert_eq!((reduced.width, reduced.height), (8, 4));
        for pixel in reduced.rgba.chunks_exact(4) {
            for (actual, expected) in pixel[..3].iter().zip([80, 140, 190]) {
                assert!((i16::from(*actual) - expected).abs() <= 1);
            }
        }
        assert!(reduced.rgba.chunks_exact(4).any(|pixel| pixel[3] == 0));
        assert!(reduced.rgba.chunks_exact(4).any(|pixel| pixel[3] == 255));
        assert!(decode_astronomy_sky(path.to_str().unwrap(), 1, &cancelled).is_none());
        let legacy = directory.join("legacy.jpg");
        image::RgbImage::from_pixel(16, 8, image::Rgb([80, 140, 190]))
            .save(&legacy)
            .unwrap();
        let legacy = decode_astronomy_sky(legacy.to_str().unwrap(), 8, &cancelled).unwrap();
        assert!(legacy.rgba.chunks_exact(4).all(|pixel| pixel[3] == 255));
        image::RgbaImage::new(3, 2).save(&path).unwrap();
        assert!(decode_astronomy_sky(path.to_str().unwrap(), 4096, &cancelled).is_none());
        image::RgbaImage::new(1025, 513).save(&path).unwrap();
        let boundary =
            decode_celestial_map(path.to_str().unwrap(), 4096, 8192, &cancelled).unwrap();
        assert_eq!((boundary.width, boundary.height), (1024, 512));
        cancelled.store(true, Ordering::Release);
        assert!(decode_astronomy_sky(path.to_str().unwrap(), 4096, &cancelled).is_none());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn pointer_hit_testing_matches_rendered_globe_clip_origin_and_painter_order() {
        let mut a = draggable_wallpaper();
        a.layout_screen = (200, 100);
        a.draw_plan = astronomy_draw_plan(
            a.layout_screen,
            &[(0, 0, 100, 100), (100, 0, 100, 100)],
            true,
            None,
        );
        a.dual_material = true;
        a.bodies = vec![CelestialBody::Earth, CelestialBody::Moon];
        for (index, body) in [CelestialBody::Earth, CelestialBody::Moon]
            .into_iter()
            .enumerate()
        {
            let point = [0.3, -0.2];
            let root = pointer_at(&a.draw_plan[index], a.layout_screen.1, point);
            let hit = a.hit_test(root).unwrap();
            assert_eq!(hit.0, body);
            assert_eq!(hit.1, a.draw_plan[index]);
            assert!((hit.2[0] - point[0]).abs() < 1e-12);
            assert!((hit.2[1] - point[1]).abs() < 1e-12);
        }
        assert!(a.hit_test([0.0, 0.0]).is_none());
        assert!(a.hit_test([-1.0, 50.0]).is_none());
        assert!(a.hit_test([f64::NAN, 50.0]).is_none());

        a.layout_screen = (200, 200);
        a.draw_plan = astronomy_draw_plan(
            a.layout_screen,
            &[(0, 0, 200, 200), (120, 0, 40, 200)],
            true,
            None,
        );
        // This point is on the lower Earth, but covered by the upper canvas sky.
        assert!(a.hit_test([129.5, 159.5]).is_none());
        assert_eq!(a.hit_test([139.5, 99.5]).unwrap().0, CelestialBody::Moon);

        a.layout_screen = (100, 100);
        a.draw_plan = astronomy_draw_plan(a.layout_screen, &[(-20, -20, 200, 200)], true, None);
        a.bodies = vec![CelestialBody::Earth];
        assert_eq!(a.hit_test([79.5, 79.5]).unwrap().2, [0.0, 0.0]);
        // The original sphere extends beyond the root; its clipped pixels cannot be grabbed.
        assert!(a.hit_test([-4.5, 79.5]).is_none());
    }

    #[test]
    fn press_freezes_the_presented_pose_while_true_sun_and_phase_keep_advancing() {
        let now = Instant::now();
        let mut a = draggable_wallpaper();
        a.earth_view.rotating = true;
        a.earth_period = 1;
        let displayed = a.earth_view.matrix(a.sample_unix - 0.9, a.earth_period);
        a.presented_earth = Some(displayed);
        let root = pointer_at(&a.draw_plan[0], a.layout_screen.1, [0.0, 0.0]);
        assert!(a.begin_drag(root));
        let unix = a.sample_unix;
        assert!(a.update_clock(now, unix, 28800, false, false));
        assert_same_basis(a.body_matrix(CelestialBody::Earth, unix), displayed);
        assert_eq!(a.frame_interval(), Some(Duration::from_secs(1)));
        let sun = solar_direction(a.sample_unix);
        let phase = lunar_phase_light(a.sample_unix);
        assert!(a.update_clock(
            now + Duration::from_secs(7200),
            unix + 7200.0,
            28800,
            false,
            false
        ));
        assert_eq!(a.sample_unix, unix + 7200.0);
        assert_ne!(solar_direction(a.sample_unix), sun);
        assert_ne!(lunar_phase_light(a.sample_unix), phase);
        assert_same_basis(
            a.body_matrix(CelestialBody::Earth, a.sample_unix),
            displayed,
        );
        assert!(
            a.interaction_deadline(now + Duration::from_secs(7200))
                .is_none()
        );
    }

    #[test]
    fn queued_mouse_motion_is_coalesced_and_stationary_grabs_stop_fast_wakes() {
        let now = Instant::now();
        let mut a = draggable_wallpaper();
        a.last_power_query = Some(now);
        let start = pointer_at(&a.draw_plan[0], a.layout_screen.1, [0.0, 0.0]);
        let first = pointer_at(&a.draw_plan[0], a.layout_screen.1, [0.1, 0.2]);
        let last = pointer_at(&a.draw_plan[0], a.layout_screen.1, [0.65, -0.4]);
        let unix = a.sample_unix;
        assert!(a.begin_drag(start));
        assert!(a.update_clock(now, unix, 0, false, false));
        let before = a.body_matrix(CelestialBody::Earth, unix);
        let key = a.bar_metric_source().0;
        assert!(a.drag_motion(first));
        assert!(!a.update_clock(
            now + Duration::from_millis(1),
            unix + 0.001,
            0,
            false,
            false
        ));
        assert_eq!(a.body_matrix(CelestialBody::Earth, unix), before);
        assert_eq!(a.bar_metric_source().0, key);
        assert_eq!(
            a.deadline(now + Duration::from_millis(1)),
            Some(DRAG_FRAME_INTERVAL - Duration::from_millis(1))
        );
        assert!(a.drag_motion(last));
        assert!(a.update_clock(
            now + DRAG_FRAME_INTERVAL,
            unix + 1.0 / 60.0,
            0,
            false,
            false
        ));
        let expected = CelestialArcball::new([0.0, 0.0], CelestialRotation::from_matrix(&before))
            .unwrap()
            .orientation_at([0.65, -0.4])
            .unwrap()
            .matrix();
        assert_same_basis(a.body_matrix(CelestialBody::Earth, a.sample_unix), expected);
        assert_ne!(a.bar_metric_source().0, key);
        assert!(a.interaction_deadline(now + DRAG_FRAME_INTERVAL).is_none());
        assert!(!a.update_clock(
            now + Duration::from_millis(80),
            unix + 0.08,
            0,
            false,
            false
        ));
        // Repeated identical motion events must not re-arm the fast clock.
        assert!(a.drag_motion(last));
        assert!(!a.interaction_pending);
    }

    #[test]
    fn releasing_unrendered_final_motion_rebases_without_snapping_after_clock_correction() {
        let mut a = draggable_wallpaper();
        a.earth_view = CelestialView {
            rotating: true,
            latitude: 77.0,
            longitude: 168.0,
            roll: -65.0,
            axis: [0.2, -1.0, 0.3],
        };
        a.presented_earth = Some(a.body_matrix(CelestialBody::Earth, a.sample_unix));
        let press_basis = CelestialRotation::from_matrix(&a.presented_earth.unwrap());
        let start = [0.2, -0.3];
        let end = [2.5, -1.8];
        assert!(a.begin_drag(pointer_at(&a.draw_plan[0], a.layout_screen.1, start)));
        // Captured motion remains valid outside the starting globe and output.
        assert!(a.drag_motion(pointer_at(&a.draw_plan[0], a.layout_screen.1, end)));
        let released = a.sample_unix - 3600.0;
        let target = CelestialArcball::new(start, press_basis)
            .unwrap()
            .orientation_at(end)
            .unwrap();
        assert!(a.end_drag(released));
        assert!(!a.end_drag(released));
        assert!(a.interaction_pending);
        assert!(a.consume_interaction(Instant::now()));
        assert_same_basis(
            a.body_matrix(CelestialBody::Earth, released),
            target.matrix(),
        );
        let later = released + 0.1;
        let expected = a
            .base_rotation(CelestialBody::Earth, later)
            .compose(a.base_rotation(CelestialBody::Earth, released).inverse())
            .compose(target);
        assert_same_basis(
            a.body_matrix(CelestialBody::Earth, later),
            expected.matrix(),
        );
        assert!(a.interaction_deadline(Instant::now()).is_none());
    }

    #[test]
    fn release_and_time_sample_commit_together_even_without_a_framebuffer_cache() {
        let now = Instant::now();
        let mut a = draggable_wallpaper();
        a.earth_view.rotating = true;
        a.earth_period = 1;
        let unix = a.sample_unix;
        a.presented_earth = Some(a.body_matrix(CelestialBody::Earth, unix));
        let press = CelestialRotation::from_matrix(&a.presented_earth.unwrap());
        assert!(a.begin_drag(pointer_at(&a.draw_plan[0], a.layout_screen.1, [0.0, 0.0])));
        assert!(a.update_clock(now, unix, 0, false, false));
        assert!(a.drag_motion(pointer_at(&a.draw_plan[0], a.layout_screen.1, [0.3, 0.2])));
        let last_frame = now + DRAG_FRAME_INTERVAL;
        assert!(a.update_clock(
            last_frame,
            unix + DRAG_FRAME_INTERVAL.as_secs_f64(),
            0,
            false,
            false
        ));
        // Record the exact pose produced by an actual material draw.
        let presented = a.body_matrix(CelestialBody::Earth, a.sample_unix);
        a.presented_earth = Some(presented);
        let last_sample = a.sample_unix;
        let endpoint = [-0.4, 0.55];
        assert!(a.drag_motion(pointer_at(&a.draw_plan[0], a.layout_screen.1, endpoint)));
        // A wall-clock adjustment makes accidental use of the old time obvious.
        let released = last_sample + 15.008;
        assert!(a.end_drag(released));
        assert!(!a.update_clock(
            last_frame + Duration::from_millis(8),
            released,
            0,
            false,
            false
        ));
        assert_eq!(a.sample_unix, last_sample);
        assert_eq!(a.body_matrix(CelestialBody::Earth, last_sample), presented);
        assert!(a.earth_offset.is_none());
        assert!(a.earth_release.is_some());

        // Unrelated client damage can draw directly without a cache before the
        // input deadline. It must see the previously presented complete frame.
        assert!(!a.cache.valid());
        assert_eq!(
            a.body_matrix(CelestialBody::Earth, a.sample_unix),
            presented
        );
        let next_sample = released + DRAG_FRAME_INTERVAL.as_secs_f64() - 0.008;
        assert!(a.update_clock(
            last_frame + DRAG_FRAME_INTERVAL,
            next_sample,
            0,
            false,
            false
        ));
        let final_pose = CelestialArcball::new([0.0, 0.0], press)
            .unwrap()
            .orientation_at(endpoint)
            .unwrap();
        let expected = a
            .base_rotation(CelestialBody::Earth, next_sample)
            .compose(a.base_rotation(CelestialBody::Earth, released).inverse())
            .compose(final_pose);
        assert_eq!(a.sample_unix, next_sample);
        assert!(a.earth_release.is_none());
        assert_same_basis(
            a.body_matrix(CelestialBody::Earth, a.sample_unix),
            expected.matrix(),
        );
    }

    #[test]
    fn refused_grab_restores_unchanged_state_and_preserves_an_earlier_queued_release() {
        let now = Instant::now();
        let mut a = draggable_wallpaper();
        a.last_power_query = Some(now);
        let unix = a.sample_unix;
        assert!(a.update_clock(now, unix, 0, false, false));
        let center = pointer_at(&a.draw_plan[0], a.layout_screen.1, [0.0, 0.0]);
        let previous = (
            a.earth_offset,
            a.moon_offset,
            a.deadline(now),
            a.sample_unix,
            a.interaction_revision,
            a.last_interaction_frame,
        );
        assert!(a.begin_drag(center));
        a.abort_drag();
        assert!(a.drag.is_none());
        assert!(!a.interaction_pending);
        assert_eq!(
            (
                a.earth_offset,
                a.moon_offset,
                a.deadline(now),
                a.sample_unix,
                a.interaction_revision,
                a.last_interaction_frame,
            ),
            previous,
        );

        assert!(a.begin_drag(center));
        assert!(a.drag_motion(pointer_at(&a.draw_plan[0], a.layout_screen.1, [0.4, -0.3])));
        assert!(a.end_drag(unix + 0.01));
        let release = a.earth_release.as_ref().unwrap();
        let previous_release = (release.presented, release.offset);
        let deadline = a.deadline(now);
        assert!(a.begin_drag(center));
        // An immediate regrab starts from pixels already displayed, not from
        // the invisible endpoint of the still-queued previous gesture.
        assert_same_basis(
            a.body_matrix(CelestialBody::Earth, unix),
            a.presented_earth.unwrap(),
        );
        a.abort_drag();
        let release = a.earth_release.as_ref().unwrap();
        assert_eq!((release.presented, release.offset), previous_release);
        assert!(a.interaction_pending);
        assert_eq!(a.deadline(now), deadline);
        assert!(a.consume_interaction(now));
        assert_eq!(a.earth_offset, Some(previous_release.1));
        assert!(a.earth_release.is_none());
    }

    #[test]
    fn earth_and_moon_have_independent_session_offsets_and_targeted_config_resets() {
        let mut a = draggable_wallpaper();
        a.layout_screen = (200, 100);
        a.draw_plan = astronomy_draw_plan(
            a.layout_screen,
            &[(0, 0, 100, 100), (100, 0, 100, 100)],
            true,
            None,
        );
        a.dual_material = true;
        a.bodies = vec![CelestialBody::Earth, CelestialBody::Moon];
        for index in [1, 0] {
            let other = if index == 1 {
                CelestialBody::Earth
            } else {
                CelestialBody::Moon
            };
            let previous = a.body_matrix(other, a.sample_unix);
            assert!(a.begin_drag(pointer_at(
                &a.draw_plan[index],
                a.layout_screen.1,
                [0.0, 0.0]
            )));
            assert!(a.drag_motion(pointer_at(
                &a.draw_plan[index],
                a.layout_screen.1,
                [-0.3, 0.55]
            )));
            assert!(a.end_drag(a.sample_unix));
            assert_same_basis(a.body_matrix(other, a.sample_unix), previous);
        }
        // Both bodies can finish a quick gesture before one coalesced frame.
        assert!(a.earth_release.is_some() && a.moon_release.is_some());
        assert!(a.consume_interaction(Instant::now()));
        assert!(a.earth_offset.is_some());
        let moon_offset = a.moon_offset.unwrap().matrix();
        assert!(!a.update_views(a.earth_view, a.moon_view));
        assert!(a.earth_offset.is_some());
        let mut earth = a.earth_view;
        earth.roll = 45.0;
        assert!(a.update_views(earth, a.moon_view));
        assert!(a.earth_offset.is_none());
        assert_eq!(a.moon_offset.unwrap().matrix(), moon_offset);
        let fixed_moon = a.body_matrix(CelestialBody::Moon, a.sample_unix);
        assert_eq!(
            a.body_matrix(CelestialBody::Moon, a.sample_unix + 86400.0),
            fixed_moon
        );
    }

    #[test]
    fn camera_changes_discard_only_the_matching_bodys_queued_release() {
        let mut a = draggable_wallpaper();
        a.layout_screen = (200, 100);
        a.draw_plan = astronomy_draw_plan(
            a.layout_screen,
            &[(0, 0, 100, 100), (100, 0, 100, 100)],
            true,
            None,
        );
        a.dual_material = true;
        a.bodies = vec![CelestialBody::Earth, CelestialBody::Moon];
        for index in [0, 1] {
            assert!(a.begin_drag(pointer_at(
                &a.draw_plan[index],
                a.layout_screen.1,
                [0.0, 0.0]
            )));
            assert!(a.drag_motion(pointer_at(
                &a.draw_plan[index],
                a.layout_screen.1,
                [0.3, 0.2]
            )));
            assert!(a.end_drag(a.sample_unix));
        }
        let moon_offset = a.moon_release.as_ref().unwrap().offset;
        let mut earth = a.earth_view;
        earth.roll = 45.0;
        assert!(a.update_views(earth, a.moon_view));
        assert!(a.earth_release.is_none());
        assert!(a.moon_release.is_some());
        assert!(a.consume_interaction(Instant::now()));
        assert!(a.earth_offset.is_none());
        assert_eq!(a.moon_offset, Some(moon_offset));
    }

    #[test]
    fn lost_power_occlusion_and_failed_material_clear_capture_and_fast_deadlines() {
        for reason in 0..3 {
            let now = Instant::now();
            let mut a = draggable_wallpaper();
            let unix = a.sample_unix;
            assert!(a.begin_drag(pointer_at(&a.draw_plan[0], a.layout_screen.1, [0.0, 0.0])));
            assert!(a.drag_motion(pointer_at(&a.draw_plan[0], a.layout_screen.1, [0.5, 0.2])));
            if reason == 2 {
                a.take_failed_material();
                assert!(a.deadline(now).is_none());
                assert!(a.presented_earth.is_none() && a.presented_moon.is_none());
            } else {
                if reason == 0 {
                    a.powered = false;
                }
                a.update_clock(now, unix + 1.0, 0, reason == 1, false);
                assert!(a.clock.deadline(now).is_none());
            }
            assert!(a.drag.is_none());
            assert!(a.earth_offset.is_some());
            assert!(!a.interaction_pending);
            assert!(a.interaction_deadline(now).is_none());
        }
    }

    #[test]
    fn unpresented_fallback_and_stale_camera_configuration_reject_capture() {
        let mut a = draggable_wallpaper();
        let center = pointer_at(&a.draw_plan[0], a.layout_screen.1, [0.0, 0.0]);
        a.presented_earth = None;
        assert!(!a.begin_drag(center));
        let mut behavior = crate::config::Config::default().behavior().clone();
        behavior.wallpaper_effect = "astronomy".into();
        a.layout = behavior.wallpaper_astronomy_layout.clone();
        a.configured_path = behavior.wallpaper_earth_texture.clone();
        a.moon_configured_path = behavior.wallpaper_moon_texture.clone();
        a.body_overrides = behavior.wallpaper_astronomy_bodies.clone();
        (a.earth_view, a.moon_view) = configured_views(&behavior);
        a.earth_period = behavior.wallpaper_earth_rotation_minutes;
        a.moon_period = behavior.wallpaper_moon_rotation_minutes;
        a.sky_period = behavior.wallpaper_sky_rotation_minutes;
        assert!(a.config_matches(&behavior));
        behavior.wallpaper_moon_roll += 1.0;
        assert!(!a.config_matches(&behavior));
        behavior.wallpaper_moon_roll -= 1.0;
        behavior.wallpaper_effect = "none".into();
        assert!(!a.config_matches(&behavior));
    }

    #[test]
    fn camera_reload_changes_only_framing_and_requests_one_repaint() {
        let mut a = AstronomyWallpaper {
            sample_unix: 1792108800.0,
            texture: Some(glow::NativeTexture(std::num::NonZeroU32::new(1).unwrap())),
            moon_texture: Some(glow::NativeTexture(std::num::NonZeroU32::new(2).unwrap())),
            ..active_wallpaper()
        };
        let textures = (a.texture, a.moon_texture);
        let mut earth = CelestialView {
            latitude: 25.0,
            longitude: 120.0,
            ..Default::default()
        };
        let mut moon = CelestialView::default();
        assert!(a.update_views(earth, moon));
        assert!(!a.update_views(earth, moon));
        let key = a.bar_metric_source().0;
        earth.roll = 45.0;
        earth.axis = [1.0, 1.0, -0.5];
        earth.rotating = true;
        assert!(a.update_views(earth, moon));
        assert_ne!(a.bar_metric_source().0, key);
        assert!(!a.update_views(earth, moon));
        moon.latitude = -90.0;
        moon.longitude = 180.0;
        moon.roll = -120.0;
        moon.axis = [-1.0, 0.0, 0.0];
        moon.rotating = true;
        assert!(a.update_views(earth, moon));
        assert!(!a.update_views(earth, moon));
        assert_eq!(
            (a.sample_unix, a.earth_period, a.moon_period),
            (1792108800.0, 20, 30)
        );
        assert_eq!((a.texture, a.moon_texture), textures);
        assert!(a.pending.is_none() && a.moon_pending.is_none());
        assert!(a.retired.is_empty());
    }

    fn cadence_scene(body: CelestialBody, size: (u32, u32)) -> AstronomyWallpaper {
        let mut a = active_wallpaper();
        a.layout_screen = size;
        a.draw_plan = astronomy_draw_plan(size, &[], false, None);
        a.bodies = vec![body];
        a.scene_plan = vec![CelestialCanvas {
            scene: "cadence-test".into(),
            group_key: "cadence-test".into(),
            connector: "DP-1".into(),
            canvas: a.draw_plan[0].clone(),
        }];
        a.active_navigation = "cadence-test".into();
        a
    }

    #[test]
    fn static_first_frame_polls_maps_that_need_a_gl_limit() {
        for body in [CelestialBody::Mars, CelestialBody::Galaxy] {
            let mut a = cadence_scene(body, (1920, 1080));
            a.earth_view.rotating = false;
            let now = Instant::now();
            a.request_planet_maps();
            assert!(a.update_clock(now, 1000., 0, false, true));
            assert_eq!(a.clock.deadline(now), Some(Duration::from_secs(1)));
            // Simulate draw learning the limit, then a completed or missing map.
            a.max_texture_edge = 8192;
            assert!(!a.visible_material_pending());
            a.update_clock(now + Duration::from_secs(1), 1001., 0, false, false);
            assert_eq!(a.clock.deadline(now + Duration::from_secs(1)), None);
        }
    }

    #[test]
    fn settled_static_galaxy_has_no_material_deadline() {
        let mut a = cadence_scene(CelestialBody::Galaxy, (3840, 2160));
        a.max_texture_edge = 4096;
        let now = Instant::now();
        assert!(a.update_clock(now, 1000.0, 0, false, true));
        assert_eq!(a.clock.deadline(now), None);
        assert!(!a.update_clock(now + Duration::from_secs(2), 1002.0, 0, false, false));
        assert_eq!(a.sample_unix, 1000.0);
    }

    #[test]
    fn admitted_panorama_lens_changes_sky_cadence() {
        let mut a = cadence_scene(CelestialBody::Galaxy, (3840, 2160));
        a.sky_period = 120;
        let wide = a.frame_interval();
        let mut requested = a.panorama;
        assert!(requested.zoom(1000.0));
        a.requested_panorama = Some(requested);
        assert_eq!(a.frame_interval(), wide);
        a.admit_navigation();
        assert!(a.frame_interval() < wide);
    }

    fn cadence_pair(left: CelestialBody, right: CelestialBody) -> AstronomyWallpaper {
        let mut a = cadence_scene(left, (3840, 1080));
        a.draw_plan = astronomy_draw_plan(
            (3840, 1080),
            &[(0, 0, 1920, 1080), (1920, 0, 1920, 1080)],
            true,
            None,
        );
        a.bodies = vec![left, right];
        a.scene_plan = a
            .draw_plan
            .iter()
            .enumerate()
            .map(|(index, canvas)| CelestialCanvas {
                scene: "cadence-test".into(),
                group_key: format!("group:{index}"),
                connector: format!("DP-{index}"),
                canvas: canvas.clone(),
            })
            .collect();
        a.active_navigation = "group:0".into();
        a.navigation_states
            .insert("group:1".into(), AstronomyNavigation::default());
        a.sample_unix = 1000.0;
        let frames = a.material_frames();
        a.record_presented(&frames);
        a
    }

    #[test]
    fn material_buffers_alternate_without_aliasing_presented_cameras_or_hidden_clips() {
        let mut a = cadence_pair(CelestialBody::Jupiter, CelestialBody::Mars);
        let first = a.material_frames();
        let ptr = first.as_ptr();
        let group = first[0].group.as_ptr();
        a.finish_material_frames(first, true);
        let second = a.material_frames();
        assert_ne!(second.as_ptr(), ptr);
        a.finish_material_frames(second, true);
        assert!(a.update_visibility(&[(0, 0, 1920, 1080)]));
        let next = a.material_frames();
        assert_eq!(next.len(), 1);
        assert_eq!(next.as_ptr(), ptr);
        assert_eq!(next[0].group.as_ptr(), group);
        assert_eq!(next[0].group, "group:1");
        assert_eq!(next[0].body, CelestialBody::Mars);
        assert_eq!(a.cached_frames[0].group, "group:0");
        assert_eq!(a.active_navigation, "group:0");
        a.finish_material_frames(next, false);
        assert_eq!(a.cached_frames.len(), 2);
        assert_eq!(a.active_navigation, "group:0");
        assert!(a.update_visibility(&[]));
        let both = a.material_frames();
        assert_eq!(both.len(), 2);
        assert_eq!(both[0].body, CelestialBody::Jupiter);
        assert_eq!(both[1].body, CelestialBody::Mars);
        a.finish_material_frames(both, true);
        a.clear_presented();
        assert!(a.cached_frames.is_empty() && a.frame_scratch.is_empty());
    }

    #[test]
    fn covered_planet_maps_survive_until_the_last_canvas_is_removed() {
        let mut a = cadence_pair(CelestialBody::Mars, CelestialBody::Jupiter);
        a.enabled = true;
        a.powered = true;
        let texture = |n| glow::NativeTexture(std::num::NonZeroU32::new(n).unwrap());
        for (body, n) in [(CelestialBody::Mars, 4), (CelestialBody::Jupiter, 9)] {
            a.planet_maps.insert(
                body,
                PlanetMap {
                    pending: None,
                    texture: Some(texture(n)),
                    elevation: (body == CelestialBody::Mars).then(|| texture(11)),
                },
            );
        }
        assert!(a.update_visibility(&[(0, 0, 1920, 1080)]));
        a.request_planet_maps();
        assert_eq!(a.planet_maps.len(), 2);
        assert!(a.retired.is_empty());
        a.bodies[1] = CelestialBody::Mars;
        a.request_planet_maps();
        assert_eq!(a.retired, vec![texture(9)]);
        assert_eq!(
            a.planet_maps[&CelestialBody::Mars].texture,
            Some(texture(4))
        );
        a.bodies[0] = CelestialBody::Moon;
        a.request_planet_maps();
        assert_eq!(a.retired, vec![texture(9)]);
        a.bodies[1] = CelestialBody::Earth;
        a.request_planet_maps();
        assert!(a.planet_maps.is_empty());
        assert_eq!(a.retired, vec![texture(9), texture(4), texture(11)]);
    }

    #[test]
    fn cached_static_galaxy_skips_another_outputs_rotation_and_utc_updates() {
        let mut a = cadence_pair(CelestialBody::Earth, CelestialBody::Galaxy);
        a.earth_view.rotating = true;
        a.earth_period = 1;
        let previous = a.material_frames();
        let mut frames = a.material_frames();
        assert_eq!(changed_frames(&frames, &[]).count(), 2);
        assert_eq!(changed_frames(&frames, &previous).count(), 0);
        for _ in 0..15 {
            a.sample_unix += 1. / 15.;
            frames = a.material_frames();
            let mut draw = changed_frames(&frames, &previous);
            assert_eq!(draw.next().unwrap().0.body, CelestialBody::Earth);
            assert!(draw.next().is_none());
        }
        // The sky's own motion has to draw, even with a stationary globe.
        a.sky_period = 1;
        let moving = a.material_frames();
        assert_eq!(changed_frames(&moving, &frames).count(), 2);
        // The same clips always have to repaint on a cold or resized target.
        assert_eq!(changed_frames(&frames, &[]).count(), 2);
    }

    #[test]
    fn cached_clips_keep_painter_order_and_track_refinement_and_lighting() {
        let mut a = cadence_pair(CelestialBody::Moon, CelestialBody::Galaxy);
        a.moon_view.rotating = false;
        // The lower globe fills its clip, including the one-pixel overlap.
        a.draw_plan[1].clip.0 -= 1;
        a.draw_plan[0].radius = 2000.;
        let previous = a.material_frames();
        a.sample_unix += 1.;
        let mut frames = a.material_frames();
        assert_eq!(previous[0].basis, frames[0].basis);
        assert_ne!(previous[0].light, frames[0].light);
        // Even a single repainted column requires the upper layer to redraw.
        assert_eq!(changed_frames(&frames, &previous).count(), 2);
        frames[0].light = previous[0].light;
        frames[1].moving = true;
        assert_eq!(changed_frames(&frames, &previous).count(), 1);
        assert_eq!(changed_frames(&previous, &frames).count(), 1);
    }

    #[test]
    fn globe_programs_keep_the_gles_version_line_and_catalogue_fallback() {
        let mut programs = AstronomyPrograms::default();
        for (body, id) in [(CelestialBody::Earth, 4), (CelestialBody::Moon, 10)] {
            let slot = programs.slot(body);
            assert_ne!(slot, 0);
            let src = AstronomyPrograms::source(Some(body));
            let define = format!("#define JWM_GLOBE {id}\n");
            assert!(src.starts_with(&format!("#version 330 core\n{define}")));
            assert!(gl_material::prepare_source(&src, true).contains(&define));
            programs.fallback[slot] = true;
            assert_eq!(programs.slot(body), 0);
        }
        assert_eq!(programs.slot(CelestialBody::Galaxy), 0);
        assert!(!AstronomyPrograms::source(None).contains("#define JWM_GLOBE"));
    }

    #[test]
    fn cached_globe_repair_bounds_both_radii_and_preserves_untouched_sky() {
        let mut a = cadence_pair(CelestialBody::Earth, CelestialBody::Moon);
        a.sky_period = 0;
        let mut old = a.material_frames();
        let mut new = a.material_frames();
        old[0].zoom = 1.5;
        new[1].zoom = 0.5;
        let repairs = changed_frames(&new, &old)
            .map(|(_, clip, _)| clip)
            .collect::<Vec<_>>();
        assert_eq!(repairs.len(), 2);
        let (x, y, w, h) = repairs[0];
        assert!(x > 0 && x + w < 1920 && y == 0 && h == 1080);
        let r = old[0].canvas.radius * 1.5 * 1.018;
        assert!((x as f32) < 960. - r && (x + w) as f32 > 960. + r);
        assert_eq!(repairs[0], old[0].native_repair(&new[0]).unwrap());
        let (x, y, w, h) = repairs[1];
        assert!(x > 1920 && x + w < 3840 && y > 0 && y + h < 1080);
        old[0].moving = true;
        assert_eq!(new[0].native_repair(&old[0]), Some(new[0].canvas.clip));
        old[0].moving = false;
        new[0].observer[0] = 0.1;
        assert_eq!(new[0].native_repair(&old[0]), Some(new[0].canvas.clip));
        // A clipped span fragment lying completely outside the globe.
        for f in [&mut old[1], &mut new[1]] {
            f.canvas.clip = (1920, 0, 128, 1080);
        }
        assert!(new[1].native_repair(&old[1]).is_none());
    }

    #[test]
    fn a_faster_output_cannot_restart_a_stationary_globes_light_clock() {
        let mut a = cadence_pair(CelestialBody::Earth, CelestialBody::Moon);
        a.moon_view.rotating = false;
        a.earth_view.rotating = false;
        let mut old = a.material_frames();
        for tick in 1..=16 {
            a.sample_unix = 1000. + f64::from(tick) / 16.;
            let mut frames = a.material_frames();
            for (frame, last) in frames.iter_mut().zip(&old) {
                frame.retain_light(last);
                assert_eq!(frame.light_at, if tick < 16 { 1000. } else { 1001. });
            }
            let draws = changed_frames(&frames, &old).count();
            assert_eq!(draws, if tick < 16 { 0 } else { 2 });
            old = frames;
        }
    }

    #[test]
    fn refinement_between_ticks_does_not_skip_the_next_light_sample() {
        let mut a = cadence_pair(CelestialBody::Earth, CelestialBody::Moon);
        a.earth_view.rotating = false;
        a.moon_view.rotating = false;
        a.sample_unix = 1000.2;
        let refined = a.material_frames();
        a.sample_unix = 1001.;
        let mut scheduled = a.material_frames();
        for (frame, last) in scheduled.iter_mut().zip(&refined) {
            frame.retain_light(last);
            assert_eq!(frame.light_at, 1001.);
        }
        assert_eq!(changed_frames(&scheduled, &refined).count(), 2);
    }

    #[test]
    fn native_sky_refresh_obeys_pose_edge_clock_and_overlapping_damage() {
        let mut a = cadence_pair(CelestialBody::Earth, CelestialBody::Moon);
        a.earth_view.rotating = false;
        a.moon_view.rotating = false;
        a.sky_period = 1;
        let mut old = a.material_frames();
        a.sample_unix += 0.125;
        let mut frames = a.material_frames();
        for (f, last) in frames.iter_mut().zip(&old) {
            f.retain_light(last);
            assert_ne!(f.sky, last.sky);
        }
        let draws = changed_frames(&frames, &old).collect::<Vec<_>>();
        assert_eq!(draws.len(), 2);
        assert!(
            draws
                .iter()
                .all(|(f, clip, keep)| *keep && *clip == f.canvas.clip)
        );
        assert!(changed_frames(&frames, &[]).all(|(_, _, keep)| !keep));
        // An earlier draw touching an upper canvas must repair that whole canvas.
        old[1].canvas.clip.0 -= 1;
        frames[1].canvas.clip.0 -= 1;
        assert!(!changed_frames(&frames, &old).nth(1).unwrap().2);
        for pair in [&mut old, &mut frames] {
            pair[0].zoom = 8.;
            pair[1].zoom = 8.;
        }
        assert_eq!(changed_frames(&frames, &old).count(), 0);
        frames[0].basis[0] += 0.01;
        assert!(!changed_frames(&frames, &old).next().unwrap().2);
        let last = &old[1];
        let f = &mut frames[1];
        // A clock step backwards, a resolved terminator shift or a low-res
        // gesture invalidates the cached sample even before one second.
        for (delta, drift, motion) in [(-0.5, 0., false), (0.5, 0.001, false), (0.5, 0., true)] {
            f.light_at = last.light_at + delta;
            f.light = last.light;
            f.light[0] += drift;
            f.moving = motion;
            f.retain_light(last);
            assert_ne!(f.light_at, last.light_at);
        }
    }

    #[test]
    fn scratch_target_tracks_only_moving_globes_and_retires_at_rest() {
        let mut a = cadence_pair(CelestialBody::Earth, CelestialBody::Moon);
        a.draw_plan[1].clip = (1920, 0, 2160, 3840);
        let mut frames = a.material_frames();
        assert_eq!(motion_capacity(&frames), None);
        frames[0].moving = true;
        assert_eq!(motion_capacity(&frames), Some([960, 540]));
        frames[1].moving = true;
        assert_eq!(motion_capacity(&frames), Some([960, 1280]));
        frames[0].moving = false;
        assert_eq!(motion_capacity(&frames), Some([720, 1280]));
        frames[1].moving = false;
        assert_eq!(motion_capacity(&frames), None);
    }

    #[test]
    fn globe_motion_refines_only_the_manipulated_material_once() {
        let mut a = cadence_pair(CelestialBody::Earth, CelestialBody::Moon);
        let t = Instant::now();
        assert!(a.begin_drag([960., 540.]));
        a.track_sky_motion(t);
        assert!(a.refine.deadline(t).is_none());
        assert!(a.drag_motion([1130., 590.]));
        a.track_sky_motion(t);
        let frames = a.material_frames();
        assert!(frames[0].moving && !frames[1].moving);
        a.track_sky_motion(t + Duration::from_millis(100));
        assert!(a.refine.take_due(t + Duration::from_millis(120)));
        assert!(!a.material_frames()[0].moving);
        a.end_drag(a.sample_unix);
        assert!(a.zoom([2880., 540.], 2.));
        a.track_sky_motion(t);
        let frames = a.material_frames();
        assert!(!frames[0].moving && frames[1].moving);
    }

    #[test]
    fn a_hidden_star_field_cannot_raise_the_full_screen_globe_cadence() {
        for body in [CelestialBody::Earth, CelestialBody::Moon] {
            let mut a = cadence_scene(body, (1920, 1080));
            a.earth_view.rotating = false;
            a.moon_view.rotating = false;
            a.sky_period = 1;
            let physical = Duration::from_secs(1);
            assert!(a.frame_interval().unwrap() < physical);
            let zoom = if body == CelestialBody::Earth {
                &mut a.earth_zoom
            } else {
                &mut a.moon_zoom
            };
            assert!(zoom.request(32.));
            zoom.admit();
            assert_eq!(a.frame_interval(), Some(physical));
            a.earth_zoom = AstronomyZoom::default();
            a.moon_zoom = AstronomyZoom::default();
            assert!(a.frame_interval().unwrap() < physical);
        }
    }

    #[test]
    fn rotating_sky_needs_a_visible_pixel_on_a_spanning_canvas() {
        for body in [CelestialBody::Moon, CelestialBody::Mars] {
            let mut a = cadence_scene(body, (5760, 1080));
            a.sky_period = 1;
            a.moon_view.rotating = false;
            a.earth_view.rotating = false;
            for zoom in [&mut a.moon_zoom, &mut a.earth_zoom] {
                assert!(zoom.request(8.));
                zoom.admit();
            }
            // Only the middle of three grouped displays is visible. Its
            // entire clip is inside the disc, unlike either outer display.
            a.draw_plan[0].origin = [100., 50.];
            a.draw_plan[0].clip = (2020, 50, 1920, 1080);
            let floor = (body == CelestialBody::Moon).then_some(Duration::from_secs(1));
            assert_eq!(a.frame_interval(), floor);
            for x in [100, 3940] {
                a.draw_plan[0].clip.0 = x;
                assert!(a.frame_interval().unwrap() < Duration::from_secs(1));
            }
        }
    }

    #[test]
    fn base_maps_wait_for_power_and_their_first_visible_clip() {
        let mut a = cadence_pair(CelestialBody::Earth, CelestialBody::Moon);
        a.earth_material = true;
        a.dual_material = true;
        // A directory is never a valid override. Resolution of either
        // invisible body would therefore cause a premature terminal failure.
        a.configured_path = ".".into();
        a.moon_configured_path = ".".into();
        a.powered = false;
        assert_eq!(a.request_base_maps(), Ok(()));
        a.powered = true;
        a.update_visibility(&[(0, 0, 3840, 1080)]);
        assert_eq!(a.request_base_maps(), Ok(()));
        assert!(!a.sky_attempted && a.sky_pending.is_none());
        assert!(a.pending.is_none() && a.cloud_pending.is_none() && a.moon_pending.is_none());

        a.update_visibility(&[(1920, 0, 1920, 1080)]);
        assert_eq!(a.request_base_maps(), Err("Earth"));
        // An existing request survives hiding and revealing without
        // resolving the path again. The sky is optional and attempted once.
        a.pending = Some(wallpaper::DeferredWallpaperLoad::new(|_| None));
        a.sky_attempted = true;
        assert_eq!(a.request_base_maps(), Ok(()));
        a.update_visibility(&[(0, 0, 1920, 1080)]);
        assert_eq!(a.request_base_maps(), Err("Moon"));
        a.update_visibility(&[(1920, 0, 1920, 1080)]);
        assert_eq!(a.request_base_maps(), Ok(()));
        assert!(a.pending.is_some() && a.sky_pending.is_none());
    }

    #[test]
    fn cadence_hidden_fast_moon_cannot_drive_visible_slow_earth() {
        let mut a = cadence_pair(CelestialBody::Earth, CelestialBody::Moon);
        a.earth_view.rotating = true;
        a.moon_view.rotating = true;
        a.earth_period = 1440;
        a.moon_period = 1;
        assert_eq!(
            a.frame_interval(),
            Some(crate::backend::compositor_common::animated_wallpaper::FRAME_INTERVAL)
        );
        assert!(a.update_visibility(&[(1920, 0, 1920, 1080)]));
        assert_eq!(a.visible_canvases, [true, false]);
        assert_eq!(a.frame_interval(), Some(Duration::from_secs(1)));
        assert_eq!(a.material_frames().len(), 1);
        assert!(!a.body_visible(CelestialBody::Moon));
        let now = Instant::now();
        assert!(a.update_clock(now, 1000.0, 0, false, true));
        assert!(!a.update_clock(now + Duration::from_millis(100), 1000.1, 0, false, false));
        let revealed = a.update_visibility(&[]);
        assert!(revealed);
        assert!(a.update_clock(
            now + Duration::from_millis(101),
            -5000.0,
            0,
            false,
            revealed
        ));
        assert_eq!(a.sample_unix, -5000.0);
        assert_eq!(a.material_frames().len(), 2);
        assert!(!a.update_clock(now + Duration::from_millis(101), -5000.0, 0, false, false));
        // A single visible column remains conservatively animated.
        a.update_visibility(&[(1921, 0, 1919, 1080)]);
        assert!(a.body_visible(CelestialBody::Moon));
    }

    #[test]
    fn cadence_uses_each_visible_groups_admitted_lens_and_body_zoom() {
        let mut a = cadence_pair(CelestialBody::Galaxy, CelestialBody::Galaxy);
        a.sky_period = 120;
        let wide = a.frame_interval();
        a.activate_navigation("group:1");
        let mut zoomed = a.panorama;
        zoomed.zoom(1000.0);
        a.requested_panorama = Some(zoomed);
        a.presented_sky = Some(zoomed);
        a.activate_navigation("group:0");
        assert_eq!(a.frame_interval(), wide);
        a.admit_navigation();
        assert!(a.frame_interval() < wide);
        a.update_visibility(&[(1920, 0, 1920, 1080)]);
        assert_eq!(a.frame_interval(), wide);
        let mut a = cadence_pair(CelestialBody::Earth, CelestialBody::Moon);
        a.earth_view.rotating = true;
        a.earth_period = 120;
        a.moon_view.rotating = false;
        let small = a.frame_interval();
        a.earth_zoom.request(1000.0);
        a.earth_zoom.presented = Some(8.0);
        assert_eq!(a.frame_interval(), small);
        a.admit_navigation();
        assert!(a.frame_interval() < small);
    }

    #[test]
    fn cadence_stationary_grabs_suppress_only_their_groups_decorative_motion() {
        let mut a = cadence_pair(CelestialBody::Galaxy, CelestialBody::Galaxy);
        a.sky_period = 1;
        let now = Instant::now();
        assert!(a.begin_sky_drag([959.5, 539.5]));
        assert!(a.consume_interaction(now));
        a.update_visibility(&[(1920, 0, 1920, 1080)]);
        assert_eq!(a.frame_interval(), None);
        assert_eq!(a.interaction_deadline(now), None);
        a.update_visibility(&[]);
        assert_eq!(
            a.frame_interval(),
            Some(crate::backend::compositor_common::animated_wallpaper::FRAME_INTERVAL)
        );
        let mut a = cadence_pair(CelestialBody::Earth, CelestialBody::Moon);
        a.earth_view.rotating = true;
        a.earth_period = 1;
        a.update_visibility(&[(1920, 0, 1920, 1080)]);
        assert!(a.begin_drag([959.5, 539.5]));
        assert!(a.consume_interaction(now));
        assert_eq!(a.frame_interval(), Some(Duration::from_secs(1)));
    }

    #[test]
    fn galaxy_closeup_stops_touring_only_its_own_scene_group() {
        let mut a = cadence_pair(CelestialBody::Galaxy, CelestialBody::Galaxy);
        a.sky_period = 1;
        a.activate_navigation("group:0");
        a.galaxy_focus = Some(0);
        assert!(a.frame_interval().is_some());
        a.update_visibility(&[(1920, 0, 1920, 1080)]);
        assert_eq!(a.frame_interval(), None);
        a.galaxy_focus = None;
        assert!(a.frame_interval().is_some());
    }

    #[test]
    fn cadence_hidden_group_settles_input_without_losing_visible_pending_navigation() {
        let mut a = cadence_pair(CelestialBody::Galaxy, CelestialBody::Galaxy);
        let now = Instant::now();
        assert!(a.zoom([2879.5, 539.5], 2.0));
        assert!(a.begin_sky_drag([959.5, 539.5]));
        assert!(a.drag_motion([1059.5, 539.5]));
        a.update_visibility(&[(0, 0, 1920, 1080)]);
        a.settle_hidden_navigation(1100.0);
        assert!(!a.has_drag());
        assert!(a.interaction_pending);
        assert!(a.consume_interaction(now + Duration::from_millis(90)));
        let middle = a.canvas_panorama(1).fov_degrees();
        assert!(middle < 60.0);
        assert!(a.interaction_pending);
        assert!(a.consume_interaction(now + Duration::from_millis(250)));
        assert!(a.canvas_panorama(1).fov_degrees() < middle);
        assert!(!a.interaction_pending);
        a.activate_navigation("group:0");
        assert!(a.sky_release.is_none());
        assert_eq!(a.pointer_canvas([959.5, 539.5]), None);
        // Both output clips in one group share a gesture until its last clip hides.
        let mut a = cadence_pair(CelestialBody::Galaxy, CelestialBody::Galaxy);
        a.scene_plan[1].group_key = "group:0".into();
        assert!(a.begin_sky_drag([959.5, 539.5]));
        a.update_visibility(&[(0, 0, 1920, 1080)]);
        a.settle_hidden_navigation(1100.0);
        assert!(a.has_drag());
        a.update_visibility(&[(0, 0, 3840, 1080)]);
        a.settle_hidden_navigation(1101.0);
        assert!(!a.has_drag() && !a.interaction_pending);
    }

    #[test]
    fn cadence_static_galaxy_refreshes_for_reveal_input_config_and_power_only() {
        let mut a = cadence_scene(CelestialBody::Galaxy, (1920, 1080));
        a.max_texture_edge = 4096;
        let now = Instant::now();
        assert!(!a.observe_power(now, Some(true)));
        assert!(a.update_clock(now, 1000.0, 0, false, true));
        assert_eq!(a.clock.deadline(now), None);
        for seconds in [2, 4, 1000] {
            let time = now + Duration::from_secs(seconds);
            let changed = a.observe_power(time, Some(true));
            assert!(!a.update_clock(time, 1000.0 + seconds as f64, 0, false, changed));
        }
        assert_eq!(a.sample_unix, 1000.0);
        assert!(a.update_clock(now + Duration::from_secs(1001), 5000.0, 0, false, true));
        let frames = a.material_frames();
        a.record_presented(&frames);
        assert!(a.zoom([959.5, 539.5], 1.0));
        assert!(a.update_clock(now + Duration::from_secs(1002), 5001.0, 0, false, false));
        assert_eq!(a.clock.deadline(now + Duration::from_secs(1002)), None);
        assert!(!a.update_clock(now + Duration::from_secs(1003), 5002.0, 0, true, false));
        assert!(a.update_clock(now + Duration::from_secs(1004), -1000.0, 0, false, false));
        assert_eq!(a.sample_unix, -1000.0);
        assert!(!a.update_clock(now + Duration::from_secs(1004), -1000.0, 0, false, false));
        let off = a.observe_power(now + Duration::from_secs(1005), Some(false));
        a.update_clock(now + Duration::from_secs(1005), 0.0, 0, false, off);
        let on = a.observe_power(now + Duration::from_secs(1006), Some(true));
        assert!(a.update_clock(now + Duration::from_secs(1006), 9000.0, 0, false, on));
        assert_eq!(a.sample_unix, 9000.0);
        assert_eq!(a.clock.deadline(now + Duration::from_secs(1006)), None);
    }

    #[test]
    fn cadence_pending_static_material_has_bounded_polling_and_stops_after_adoption() {
        let mut a = cadence_scene(CelestialBody::Galaxy, (1920, 1080));
        a.max_texture_edge = 4096;
        a.sky_pending = Some(wallpaper::DeferredWallpaperLoad::new(|_| None));
        let now = Instant::now();
        assert!(a.update_clock(now, 1000.0, 0, false, true));
        assert_eq!(a.clock.deadline(now), Some(Duration::from_secs(1)));
        for ms in 1..1000 {
            assert!(!a.update_clock(now + Duration::from_millis(ms), 1000.0, 0, false, false));
        }
        assert!(a.update_clock(now + Duration::from_secs(1), 1001.0, 0, false, false));
        // Model draw's adoption/failure clearing the production deferred slot.
        a.sky_pending = None;
        assert!(!a.update_clock(now + Duration::from_secs(2), 1002.0, 0, false, false));
        assert_eq!(a.clock.deadline(now + Duration::from_secs(2)), None);
        a.pending = Some(wallpaper::DeferredWallpaperLoad::new(|_| None));
        assert!(!a.visible_material_pending());
        a.sky_pending = Some(wallpaper::DeferredWallpaperLoad::new(|_| None));
        a.update_visibility(&[(0, 0, 1920, 1080)]);
        assert!(!a.visible_material_pending());
        assert!(!a.update_clock(now + Duration::from_secs(3), 1003.0, 0, true, false));
        assert_eq!(a.clock.deadline(now + Duration::from_secs(3)), None);
    }

    #[test]
    fn cadence_hidden_clips_block_whole_desktop_readback_until_reveal() {
        let mut a = cadence_pair(CelestialBody::Earth, CelestialBody::Moon);
        assert!(!a.has_hidden_clips());
        a.update_visibility(&[(1920, 0, 1920, 1080)]);
        assert!(a.has_hidden_clips() && a.any_canvas_visible());
        a.failed = true;
        assert!(!a.has_hidden_clips());
        a.failed = false;
        a.enabled = false;
        assert!(!a.has_hidden_clips());
        a.enabled = true;
        a.update_visibility(&[]);
        assert!(!a.has_hidden_clips());
    }

    #[test]
    fn cadence_excessive_clips_conservatively_skip_coverage_work() {
        let mut a = cadence_scene(CelestialBody::Galaxy, (1920, 1080));
        a.draw_plan = vec![a.draw_plan[0].clone(); 128];
        a.update_visibility(&[(0, 0, 1920, 1080)]);
        assert!(a.visible_canvases.iter().all(|visible| !visible));
        a.draw_plan.push(a.draw_plan[0].clone());
        assert!(a.update_visibility(&[(0, 0, 1920, 1080)]));
        assert_eq!(a.visible_canvases.len(), 129);
        assert!(a.visible_canvases.iter().all(|visible| *visible));
        assert!(!a.has_hidden_clips());
        assert!(!a.update_visibility(&[(0, 0, 1920, 1080)]));
    }

    #[test]
    fn fixed_and_hidden_bodies_do_not_raise_render_cadence() {
        let mut a = active_wallpaper();
        a.earth_period = 1;
        a.moon_period = 1;
        a.moon_view.rotating = true;
        a.bodies = vec![CelestialBody::Moon];
        // A Moon assignment is ignored outside earth-moon layout.
        assert_eq!(a.frame_interval(), Some(Duration::from_secs(1)));
        a.earth_view.rotating = true;
        assert_eq!(
            a.frame_interval(),
            Some(crate::backend::compositor_common::animated_wallpaper::FRAME_INTERVAL)
        );
        a.dual_material = true;
        a.moon_view.rotating = false;
        assert_eq!(a.frame_interval(), Some(Duration::from_secs(1)));
        a.moon_view.rotating = true;
        a.moon_period = 39343;
        assert_eq!(a.frame_interval(), Some(Duration::from_secs(1)));
        a.bodies = vec![CelestialBody::Earth];
        a.earth_view.rotating = false;
        a.moon_period = 1;
        assert_eq!(a.frame_interval(), Some(Duration::from_secs(1)));
        a.sky_period = 1;
        assert_eq!(
            a.frame_interval(),
            Some(crate::backend::compositor_common::animated_wallpaper::FRAME_INTERVAL)
        );
    }

    #[test]
    fn timezone_and_midnight_changes_preserve_one_real_lighting_instant() {
        let mut a = active_wallpaper();
        let now = Instant::now();
        a.earth_view = CelestialView {
            rotating: true,
            latitude: 80.0,
            longitude: -175.0,
            roll: 67.0,
            axis: [0.4, -0.3, 1.0],
        };
        let local_times = [
            "2026-10-17T00:05:00+08:00",
            "2026-10-16T16:05:00Z",
            "2026-10-16T12:05:00-04:00",
            "2026-10-16T21:50:00+05:45",
        ];
        let mut first_frame = None;
        for (index, local) in local_times.into_iter().enumerate() {
            let local = chrono::DateTime::parse_from_rfc3339(local).unwrap();
            assert!(a.update_clock(
                now + Duration::from_millis(index as u64 * 10),
                local.timestamp() as f64,
                local.offset().local_minus_utc(),
                false,
                false,
            ));
            let frame = (
                a.sample_unix,
                a.earth_view.matrix(a.sample_unix, a.earth_period),
                solar_direction(a.sample_unix),
                lunar_phase_light(a.sample_unix),
            );
            if let Some(expected) = first_frame {
                assert_eq!(frame, expected);
            } else {
                first_frame = Some(frame);
            }
        }
        // A timezone repaint never resets the capped monotonic frame clock.
        assert!(!a.update_clock(
            now + Duration::from_millis(31),
            a.sample_unix + 0.031,
            a.sample_offset,
            false,
            false,
        ));
    }

    #[test]
    fn repeated_dst_local_hour_advances_the_sun_by_the_real_elapsed_hour() {
        let mut a = active_wallpaper();
        let now = Instant::now();
        let before = chrono::DateTime::parse_from_rfc3339("2026-11-01T01:30:00-04:00").unwrap();
        let after = chrono::DateTime::parse_from_rfc3339("2026-11-01T01:30:00-05:00").unwrap();
        assert_eq!(after.timestamp() - before.timestamp(), 3600);
        assert!(a.update_clock(
            now,
            before.timestamp() as f64,
            before.offset().local_minus_utc(),
            false,
            false,
        ));
        let sun = solar_direction(a.sample_unix);
        assert!(a.update_clock(
            now + Duration::from_secs(3600),
            after.timestamp() as f64,
            after.offset().local_minus_utc(),
            false,
            false,
        ));
        assert_eq!(a.sample_unix, after.timestamp() as f64);
        assert_ne!(sun, solar_direction(a.sample_unix));
        assert_eq!(
            solar_direction(a.sample_unix),
            solar_direction(before.timestamp() as f64 + 3600.0)
        );
    }

    #[test]
    fn control_updates_and_resume_take_fresh_time_without_catchup_frames() {
        let mut a = active_wallpaper();
        let now = Instant::now();
        let unix = 1792108800.0;
        assert!(a.update_clock(now, unix, 28800, false, false));
        assert!(!a.update_clock(
            now + Duration::from_millis(10),
            unix + 0.01,
            28800,
            false,
            false
        ));
        // A hot camera edit before the next tick must not render stale sunlight.
        let mut earth = a.earth_view;
        earth.roll = 90.0;
        let edited = a.update_views(earth, a.moon_view);
        assert!(a.update_clock(
            now + Duration::from_millis(20),
            unix + 0.02,
            28800,
            false,
            edited
        ));
        assert_eq!(a.sample_unix, unix + 0.02);
        // Cover occlusion, backwards wall-clock correction and a long suspend.
        assert!(!a.update_clock(now + Duration::from_secs(1), unix + 1.0, 28800, true, false));
        assert!(a.update_clock(
            now + Duration::from_secs(2),
            unix - 3600.0,
            28800,
            false,
            false
        ));
        assert_eq!(a.sample_unix, unix - 3600.0);
        assert!(!a.update_clock(
            now + Duration::from_secs(3),
            unix - 3599.0,
            28800,
            true,
            false
        ));
        assert!(a.update_clock(
            now + Duration::from_secs(7200),
            unix + 7200.0,
            28800,
            false,
            false
        ));
        assert_eq!(a.sample_unix, unix + 7200.0);
        assert!(!a.update_clock(
            now + Duration::from_secs(7200),
            unix + 7200.0,
            28800,
            false,
            false
        ));
    }

    #[test]
    fn layout_updates_preserve_image_lifecycle_and_ignore_stable_frames() {
        let mut a = AstronomyWallpaper::default();
        a.path = "loaded-earth.jpg".into();
        a.configured_path = "configured-earth.jpg".into();
        a.failed = true;
        let outputs = [(0, 0, 100, 100), (100, 0, 100, 100)];
        assert!(a.update_layout(true, "span", (200, 100), outputs.into_iter()));
        a.enabled = true;
        let ptr = a.draw_plan.as_ptr();
        assert!(!a.update_layout(true, "span", (200, 100), outputs.into_iter()));
        assert_eq!(ptr, a.draw_plan.as_ptr());
        assert!(a.update_layout(true, "per-output", (200, 100), outputs.into_iter()));
        assert_eq!(a.draw_plan.len(), 2);
        let old = a.draw_plan.clone();
        assert!(!a.update_layout(true, "per-output", (200, 100), outputs.into_iter().rev()));
        assert_eq!(a.draw_plan, old);
        assert!(a.update_layout(
            true,
            "per-output",
            (200, 100),
            [(0, 0, 200, 100)].into_iter()
        ));
        assert!(a.update_layout(
            true,
            "per-output",
            (200, 200),
            [(0, 0, 200, 100)].into_iter()
        ));
        assert_eq!(a.path, "loaded-earth.jpg");
        assert_eq!(a.configured_path, "configured-earth.jpg");
        assert!(a.failed);
        assert!(a.update_layout(false, "per-output", (200, 200), outputs.into_iter()));
        assert!(a.draw_plan.is_empty());
    }

    #[test]
    fn identities_follow_outputs_after_move_mirror_and_hotplug() {
        use CelestialBody::*;
        let mut a = AstronomyWallpaper::default();
        let overrides = std::collections::BTreeMap::from([
            ("DP-1".into(), "earth".into()),
            ("HDMI-1".into(), "moon".into()),
        ]);
        a.output_identities = vec![
            ("DP-1".into(), 100, 0, 100, 100),
            ("HDMI-1".into(), 0, 0, 100, 100),
        ];
        a.update_layout(
            true,
            "earth-moon",
            (200, 100),
            [(0, 0, 100, 100), (100, 0, 100, 100)].into_iter(),
        );
        assert!(a.update_bodies(&overrides, true));
        assert_eq!(a.bodies, [Moon, Earth]);
        let ptr = a.bodies.as_ptr();
        assert!(!a.update_bodies(&overrides, false));
        assert_eq!(ptr, a.bodies.as_ptr());
        a.output_identities = vec![("HDMI-1".into(), 0, 0, 100, 100)];
        a.update_layout(
            true,
            "earth-moon",
            (100, 100),
            [(0, 0, 100, 100)].into_iter(),
        );
        a.update_bodies(&overrides, true);
        assert_eq!(a.bodies, [Moon]);
        // Duplicate geometries (mirrors) retain one deterministic canvas.
        a.output_identities = vec![
            ("DP-1".into(), 0, 0, 100, 100),
            ("HDMI-1".into(), 0, 0, 100, 100),
        ];
        a.update_layout(
            true,
            "earth-moon",
            (100, 100),
            [(0, 0, 100, 100), (0, 0, 100, 100)].into_iter(),
        );
        a.update_bodies(&overrides, true);
        assert_eq!(a.bodies, [Earth]);
    }

    #[test]
    fn terminal_failure_releases_all_partial_materials_exactly_once() {
        let earth = glow::NativeTexture(std::num::NonZeroU32::new(1).unwrap());
        let moon = glow::NativeTexture(std::num::NonZeroU32::new(2).unwrap());
        let cloud = glow::NativeTexture(std::num::NonZeroU32::new(3).unwrap());
        let sky = glow::NativeTexture(std::num::NonZeroU32::new(4).unwrap());
        for (e, m, c, s) in [
            (Some(earth), None, None, Some(sky)),
            (None, Some(moon), None, None),
            (Some(earth), Some(moon), Some(cloud), Some(sky)),
        ] {
            let mut a = AstronomyWallpaper {
                enabled: true,
                texture: e,
                moon_texture: m,
                cloud_texture: c,
                sky_texture: s,
                deep_sky_atlas: Some(AtlasMap {
                    pending: None,
                    texture: Some(glow::NativeTexture(std::num::NonZeroU32::new(5).unwrap())),
                }),
                ..Default::default()
            };
            assert_eq!(a.take_failed_material(), [e, m, c, s, None, None]);
            assert_eq!(a.take_failed_material(), [None; 6]);
            assert!(a.deep_sky_atlas.is_none());
            assert_eq!(a.retired.len(), 1, "atlas must be retired exactly once");
            assert!(a.failed);
            assert_eq!(a.deadline(Instant::now()), None);
            assert!(
                a.pending.is_none()
                    && a.moon_pending.is_none()
                    && a.cloud_pending.is_none()
                    && a.sky_pending.is_none()
            );
        }
    }

    #[test]
    fn power_loss_or_query_error_requests_one_fallback_repaint() {
        let now = Instant::now();
        let mut a = AstronomyWallpaper::default();
        assert!(a.observe_power(now, Some(true)));
        assert!(!a.observe_power(now, Some(true)));
        assert!(a.observe_power(now, Some(false)));
        assert!(!a.observe_power(now, None));
        assert!(a.observe_power(now, Some(true)));
        assert!(a.observe_power(now, None));
        assert!(!a.powered);
        assert_eq!(a.last_power_query, Some(now));
    }

    #[test]
    fn disabled_and_failed_materials_do_not_schedule_wakes() {
        let now = Instant::now();
        let mut a = AstronomyWallpaper::default();
        assert_eq!(a.deadline(now), None);
        a.enabled = true;
        a.failed = true;
        assert_eq!(a.deadline(now), None);
    }
    #[test]
    fn paused_or_unknown_power_keeps_only_the_recovery_deadline() {
        let now = Instant::now();
        let mut a = AstronomyWallpaper {
            enabled: true,
            ..Default::default()
        };
        assert_eq!(a.deadline(now), Some(Duration::ZERO));
        a.last_power_query = Some(now);
        assert_eq!(a.deadline(now), Some(POWER_QUERY_INTERVAL));
        assert_eq!(a.deadline(now + POWER_QUERY_INTERVAL), Some(Duration::ZERO));
        a.last_power_query = Some(now + POWER_QUERY_INTERVAL);
        assert_eq!(
            a.deadline(now + POWER_QUERY_INTERVAL),
            Some(POWER_QUERY_INTERVAL)
        );
    }
    #[test]
    fn animation_deadline_is_capped_and_power_check_cannot_starve() {
        let now = Instant::now();
        let mut a = AstronomyWallpaper {
            enabled: true,
            last_power_query: Some(now),
            ..Default::default()
        };
        a.clock.set_paused(false);
        assert!(a.clock.tick(now));
        assert_eq!(
            a.deadline(now),
            Some(crate::backend::compositor_common::animated_wallpaper::FRAME_INTERVAL)
        );
        a.clock.set_paused(true);
        assert_eq!(a.deadline(now), Some(POWER_QUERY_INTERVAL));
        a.clock.set_paused(false);
        assert!(a.clock.tick(now + POWER_QUERY_INTERVAL));
        assert_eq!(a.deadline(now + POWER_QUERY_INTERVAL), Some(Duration::ZERO));
    }
}
