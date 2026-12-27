//! Interactive navigation, picking, zoom easing, panorama flight and inertia
//! state for Astronomy globes and Milky Way deep-sky scenes.
use super::camera_motion::{LensMotion, ZoomMotion, lens_tilt};
use super::sky_kinetics::SkyKinetics;
use crate::backend::compositor_common::animated_wallpaper::{
    AstronomyDraw, CelestialArcball, CelestialBody, CelestialRotation,
};
use crate::backend::compositor_common::deep_sky::{
    DEEP_SKY_TARGETS, NebulaView, galactic_to_world, locator_radius,
};
use crate::backend::compositor_common::panorama::{PanoramaDrag, PanoramaView};
use crate::backend::compositor_common::solar_system::BODY_POLAR_RATIOS;
use std::time::{Duration, Instant};

pub(super) const MIN_BODY_ZOOM: f64 = 0.35;
pub(super) const MAX_BODY_ZOOM: f64 = 8.0;
pub(super) const ZOOM_LOG_STEP: f64 = 0.15;

/// CPU picking and the shader share one generated observed-image catalogue.
pub(super) fn galaxy_galactic_direction(world: [f64; 3]) -> [f64; 3] {
    [
        world[2],
        -0.3746065934 * world[0] + 0.9271838546 * world[1],
        -0.9271838546 * world[0] - 0.3746065934 * world[1],
    ]
}

pub(super) fn galaxy_pick_target(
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

pub(super) fn galaxy_target_orientation(target: u8) -> Option<CelestialRotation> {
    let target = DEEP_SKY_TARGETS.get(usize::from(target))?;
    let axes = [target.right, target.up, target.direction()].map(galactic_to_world);
    let matrix = std::array::from_fn(|i| axes[i / 3][i % 3] as f32);
    Some(CelestialRotation::from_matrix(&matrix))
}

pub(super) fn polar_ratio(body: CelestialBody) -> f32 {
    BODY_POLAR_RATIOS
        .get(body.shader_id() as usize)
        .copied()
        .unwrap_or(1.)
}

/// Length of the visible surface point in equatorial radii. Match the
/// orthographic shader using the *presented* pole, including axis roll. A
/// tilted spheroid can be shorter than its equatorial radius at the pointer.
pub(super) fn surface_radius(
    body: CelestialBody,
    basis: Option<&[f32; 9]>,
    [x, y]: [f64; 2],
) -> Option<f64> {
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
pub(super) struct AstronomyZoom {
    pub(super) requested_log: f64,
    pub(super) admitted_log: f64,
    pub(super) motion: Option<ZoomMotion>,
    // Cursor in units of the unzoomed surface point’s radius, +Y up.
    pub(super) anchor: Option<[f64; 2]>,
    pub(super) presented: Option<f32>,
}

impl AstronomyZoom {
    pub(super) fn request(&mut self, steps: f64) -> bool {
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

    pub(super) fn ease(&mut self, now: Instant) {
        let target = self.requested_log.exp() as f32;
        if self.motion.is_some_and(|motion| motion.to == target)
            || (self.motion.is_none() && self.requested_log == self.admitted_log)
        {
            return;
        }
        self.motion = Some(ZoomMotion::retarget(self.motion, self.scale(), target, now));
    }

    pub(super) fn sample(&mut self, now: Option<Instant>) {
        if let (Some(motion), Some(now)) = (self.motion, now)
            && !motion.finished(now)
        {
            self.admitted_log = motion.sample(now).0;
        } else {
            self.admit();
        }
    }

    pub(super) fn sample_at_cursor(
        &mut self,
        now: Option<Instant>,
        offset: &mut Option<CelestialRotation>,
    ) {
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

    pub(super) fn admit(&mut self) {
        self.anchor = None;
        self.motion = None;
        self.admitted_log = self.requested_log;
    }

    pub(super) fn scale(&self) -> f32 {
        self.admitted_log.exp() as f32
    }

    pub(super) fn presented_scale(&self) -> f32 {
        self.presented.unwrap_or(1.0)
    }
}

pub(super) struct AstronomyDrag {
    pub(super) group: String,
    pub(super) body: CelestialBody,
    pub(super) canvas: AstronomyDraw,
    pub(super) arcball: CelestialArcball,
    pub(super) motion_pending: bool,
    pub(super) orientation: CelestialRotation,
    pub(super) pending_point: [f64; 2],
    pub(super) pending_before_begin: bool,
    pub(super) zoom_before_begin: AstronomyZoom,
    pub(super) reset_before_begin: bool,
}

/// Extra travel uses the original grip and lens. Wheel zoom cancels that
/// angular path without dropping the lateral return to the optical axis.
pub(super) struct SkyGlide {
    pub(super) kinetics: SkyKinetics,
    pub(super) path: Option<(PanoramaDrag, [f64; 2])>,
}

pub(super) struct AstronomySkyDrag {
    pub(super) kinetics: Option<SkyKinetics>,
    pub(super) observer: [f32; 2],
    pub(super) glide_before_begin: Option<SkyGlide>,
    pub(super) group: String,
    pub(super) canvas: AstronomyDraw,
    pub(super) gesture: PanoramaDrag,
    pub(super) orientation: CelestialRotation,
    pub(super) pending_point: [f64; 2],
    pub(super) pending_before_begin: bool,
    pub(super) view_before_begin: PanoramaView,
    pub(super) requested_before_begin: Option<PanoramaView>,
    pub(super) reset_before_begin: bool,
    pub(super) origin: [f64; 2],
    pub(super) moved: bool,
    pub(super) motion_pending: bool,
    pub(super) candidate: Option<u8>,
    pub(super) nebula_start: Option<NebulaView>,
    pub(super) nebula_before_begin: Option<NebulaNavigation>,
}

#[derive(Clone, Copy)]
pub(super) struct GalaxyFlight {
    pub(super) overview: PanoramaView,
    pub(super) closeup: PanoramaView,
    pub(super) log_tangents: [f64; 2],
    pub(super) offset: [f64; 2],
    pub(super) centred: CelestialRotation,
    pub(super) started: Instant,
    pub(super) paused_at: Option<Instant>,
    pub(super) exiting: bool,
    pub(super) start_phase: f64,
    pub(super) phase: f64,
}

impl GalaxyFlight {
    pub(super) const RETURN_SECONDS: f64 = 0.9;

    pub(super) fn new(
        overview: PanoramaView,
        closeup: PanoramaView,
        started: Instant,
        exiting: bool,
    ) -> Self {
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

    pub(super) fn reverse(&mut self, now: Instant) {
        // Use the last sampled phase, not elapsed time since the last frame.
        // Even repeated reversals retrace one path without fitting new poses.
        self.start_phase = self.phase;
        self.started = now;
        self.exiting = !self.exiting;
    }

    pub(super) fn sample(&mut self, now: Instant) -> (PanoramaView, f32) {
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
pub(super) struct OverviewPullback {
    pub(super) target: PanoramaView,
    pub(super) anchor: [f64; 2],
    pub(super) started: Instant,
}

#[derive(Clone, Copy, Default)]
pub(super) struct NebulaNavigation {
    pub(super) lens: Option<LensMotion>,
    pub(super) after_return: Option<OverviewPullback>,
    // Signed remainder belongs to the wheel gesture, which can outlive
    // either flight endpoint. A stale remainder never schedules a frame.
    pub(super) turn_remaining: Option<(f64, Instant)>,
    pub(super) view: NebulaView,
    pub(super) presented: Option<NebulaView>,
    pub(super) flight: Option<GalaxyFlight>,
    pub(super) blend: f32,
    pub(super) field_fov: f32,
    pub(super) fitted_distance: f32,
    pub(super) dolly: Option<ZoomMotion>,
}

impl NebulaNavigation {
    pub(super) fn consume_turn(&mut self, steps: f64, now: Instant) -> f64 {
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

    pub(super) fn animated(&self) -> bool {
        self.lens.is_some()
            || self.dolly.is_some()
            || self.flight.is_some_and(|flight| flight.paused_at.is_none())
    }

    pub(super) fn projected_view(&self, sky: PanoramaView) -> NebulaView {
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

    pub(super) fn zoom_target(&self) -> NebulaView {
        let mut target = self.view;
        target.distance = self.dolly.map_or(target.distance, |dolly| dolly.to);
        target
    }

    pub(super) fn request_zoom(&mut self, steps: f64, now: Instant) -> bool {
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

    pub(super) fn pause(&mut self, now: Instant) {
        self.dolly = None;
        if let Some(flight) = &mut self.flight {
            flight.paused_at = Some(now.max(flight.started));
        }
    }

    pub(super) fn resume(&mut self, now: Instant) {
        if let Some(flight) = &mut self.flight
            && let Some(paused) = flight.paused_at.take()
        {
            flight.started += now.saturating_duration_since(paused);
        }
    }

    /// True means the reverse flight reached the saved overview. The caller
    /// then restores its tour offset and retires the focused navigation state.
    pub(super) fn advance(&mut self, now: Instant, panorama: &mut PanoramaView) -> bool {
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

pub(super) struct AstronomyRelease {
    /// Continue showing this exact frame until both the release offset and a
    /// fresh physical-time sample are admitted together by update_clock().
    pub(super) presented: [f32; 9],
    pub(super) offset: CelestialRotation,
}

/// Only navigation is duplicated per scene group. Large decoded maps, textures,
/// the frame cache and the wallpaper worker remain shared across all outputs.
#[derive(Default)]
pub(super) struct AstronomyNavigation {
    pub(super) reset_requested: bool,
    pub(super) earth_offset: Option<CelestialRotation>,
    pub(super) moon_offset: Option<CelestialRotation>,
    pub(super) earth_release: Option<AstronomyRelease>,
    pub(super) moon_release: Option<AstronomyRelease>,
    pub(super) earth_zoom: AstronomyZoom,
    pub(super) moon_zoom: AstronomyZoom,
    pub(super) presented_earth: Option<[f32; 9]>,
    pub(super) presented_moon: Option<[f32; 9]>,
    pub(super) panorama: PanoramaView,
    pub(super) requested_panorama: Option<PanoramaView>,
    pub(super) sky_offset: CelestialRotation,
    pub(super) sky_release: Option<AstronomyRelease>,
    pub(super) glide: Option<SkyGlide>,
    pub(super) presented_observer: [f32; 2],
    pub(super) presented_sky: Option<PanoramaView>,
    pub(super) galaxy_overview: Option<PanoramaView>,
    pub(super) galaxy_focus: Option<u8>,
    pub(super) nebula: NebulaNavigation,
}

impl AstronomyNavigation {
    pub(super) fn zoom(&self, body: CelestialBody) -> &AstronomyZoom {
        if body == CelestialBody::Moon {
            &self.moon_zoom
        } else {
            &self.earth_zoom
        }
    }
}

/// X11 positions identify framebuffer pixels. Use the same pixel center and
/// bottom-left coordinates as gl_FragCoord, retaining the captured canvas when
/// the pointer crosses a monitor boundary during an active grab.
pub(super) fn canvas_pointer(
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

pub(super) fn panorama_pointer(
    canvas: &AstronomyDraw,
    root: [f64; 2],
    screen_height: u32,
) -> Option<[f64; 2]> {
    let (pixel, _) = canvas_pointer(canvas, root, screen_height)?;
    Some(std::array::from_fn(|axis| {
        pixel[axis] - f64::from(canvas.origin[axis])
    }))
}
