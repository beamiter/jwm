//! Retargetable magnification and cursor-stable perspective shared by the
//! sky, planetary close-ups and the Solar System camera.
use super::super::{animated_wallpaper::CelestialRotation, panorama::PanoramaView};
use std::time::{Duration, Instant};

pub(super) fn lens_tilt([x, y]: [f64; 2], tangent: f64) -> CelestialRotation {
    CelestialRotation::axis_angle([-y, x, 0.0], (x.hypot(y) * tangent).atan()).unwrap_or_default()
}

#[derive(Clone, Copy)]
pub(super) struct ZoomMotion {
    pub(super) started: Instant,
    pub(super) to: f32,
    from_log: f64,
    delta: f64,
    slope: f64,
}

impl ZoomMotion {
    pub(super) const DURATION: Duration = Duration::from_millis(180);

    pub(super) fn retarget(previous: Option<Self>, from: f32, to: f32, now: Instant) -> Self {
        // A touchpad can deliver several events before a single draw. Retarget
        // the running curve at event time instead of restarting from the last
        // rendered distance, which stalls the camera until scrolling stops.
        let (from_log, velocity) =
            previous.map_or_else(|| (f64::from(from).ln(), 0.0), |dolly| dolly.sample(now));
        let delta = f64::from(to).ln() - from_log;
        // Preserve velocity while moving towards the goal. The monotone
        // Hermite bound also prevents overshoot after a direction change.
        let limit = 3.0 * delta;
        Self {
            started: now,
            to,
            from_log,
            delta,
            slope: velocity.clamp(limit.min(0.0), limit.max(0.0)),
        }
    }

    pub(super) fn finished(self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) >= Self::DURATION
    }

    // Cubic Hermite in log distance, with zero velocity at the destination.
    // Slopes are measured per 180 ms segment, independent of frame cadence.
    pub(super) fn sample(self, now: Instant) -> (f64, f64) {
        let t = (now.saturating_duration_since(self.started).as_secs_f64()
            / Self::DURATION.as_secs_f64())
        .min(1.0);
        let rest = 1.0 - t;
        let position =
            self.from_log + self.delta * t * t * (3.0 - 2.0 * t) + self.slope * t * rest * rest;
        let velocity = rest * (6.0 * self.delta * t + self.slope * (1.0 - 3.0 * t));
        (position, velocity)
    }
}

/// An overview zoom interpolates the perspective tangent, just as local
/// flight interpolates physical distance. Keep both endpoints relative to
/// the caller’s reference frame so decorative rotation can continue.
#[derive(Clone, Copy)]
pub(super) struct LensMotion {
    pub(super) motion: ZoomMotion,
    pub(super) target: PanoramaView,
    anchor: [f64; 2],
    aim: [CelestialRotation; 2],
}

impl LensMotion {
    pub(super) fn new(
        previous: Option<Self>,
        current: PanoramaView,
        target: PanoramaView,
        anchor: [f64; 2],
        now: Instant,
    ) -> Self {
        let from = previous.map_or(current, |lens| lens.sample(now));
        let tangent = |view: PanoramaView| (view.fov_degrees() * 0.5).to_radians().tan();
        let motion = ZoomMotion::retarget(
            previous.map(|lens| lens.motion),
            tangent(from),
            tangent(target),
            now,
        );
        let aim = [from, target].map(|view| {
            view.orientation()
                .compose(lens_tilt(anchor, f64::from(tangent(view))))
        });
        Self {
            motion,
            target,
            anchor,
            aim,
        }
    }

    pub(super) fn finished(self, now: Instant) -> bool {
        self.motion.finished(now)
    }

    pub(super) fn sample(self, now: Instant) -> PanoramaView {
        let mut view = self.target;
        let motion = self.motion;
        if !motion.finished(now) {
            let log = motion.sample(now).0;
            let t = if motion.delta.abs() < 1e-8 {
                now.saturating_duration_since(motion.started).as_secs_f64()
                    / ZoomMotion::DURATION.as_secs_f64()
            } else {
                (log - motion.from_log) / motion.delta
            };
            // Interpolating camera orientation directly would drag a star at
            // the edge of a wide lens away from the pointer halfway through.
            let tangent = log.exp();
            view.set_fov_degrees((2.0 * tangent.atan()).to_degrees() as f32);
            view.set_orientation(
                self.aim[0]
                    .interpolate(self.aim[1], t)
                    .compose(lens_tilt(self.anchor, tangent).inverse()),
            );
        }
        view
    }
}
