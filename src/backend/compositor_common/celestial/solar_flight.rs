//! A camera orbit about the selected body. Solve the eye offset and the
//! off-axis aim separately so the target cannot leave the frame during a
//! turn, including flights that start at a screen edge or cross a pole.
use super::{
    CelestialRotation, Duration, Instant, SolarEphemeris, SolarNavigation, SolarProjection,
};
use crate::backend::compositor_common::wallpaper::wallpaper_fade;

#[derive(Clone, Copy)]
pub(super) struct Flight {
    overview: SolarNavigation,
    portrait: SolarNavigation,
    pub(super) returning: bool,
    fade: Duration,
    midpoint: CelestialRotation,
    phase: f64,
    last: Option<Instant>,
}

impl Flight {
    const SECONDS: f64 = 1.28;

    pub(super) fn new(
        from: SolarNavigation,
        to: SolarNavigation,
        shown: SolarProjection,
        fade: Duration,
    ) -> Option<Self> {
        let returning = to.focus.is_none();
        let (overview, portrait) = if returning { (to, from) } else { (from, to) };
        if overview.focus.is_some() {
            return None;
        }
        let body = portrait.focus?;
        let wide = overview.projection(shown.viewport, shown.phases);
        let close = portrait.projection(shown.viewport, shown.phases);
        // Overview orbits the origin. A portrait camera is relative to its
        // own target, so the latter's translation cancels even with ephemerides.
        let a = frame(wide, shown.center(body)?).0;
        let b = frame(close, close.center(body)?).0;
        Some(Self {
            midpoint: a.interpolate(b, 0.5),
            overview,
            portrait,
            returning,
            fade,
            phase: if returning { 1. } else { 0. },
            last: None,
        })
    }

    /// The neighbouring planets and guides recede on the same clock as
    /// the camera. Reversing never starts a new fade or retains a still.
    pub(super) fn overview_weight(&self) -> f32 {
        if self.fade.is_zero() {
            return 0.;
        }
        let progress = self.phase * Self::SECONDS / self.fade.as_secs_f64();
        wallpaper_fade((1. - progress) as f32)
    }

    pub(super) fn reverse(&mut self, now: Instant) {
        self.returning = !self.returning;
        self.last = Some(now);
    }

    pub(super) fn destination(&self) -> (SolarNavigation, Option<SolarNavigation>) {
        if self.returning {
            (self.overview, None)
        } else {
            (self.portrait, Some(self.overview))
        }
    }

    pub(super) fn advance(&mut self, now: Instant) -> bool {
        let last = self.last.replace(now).unwrap_or(now);
        let step = now.saturating_duration_since(last).as_secs_f64() / Self::SECONDS;
        if self.returning {
            self.phase = (self.phase - step).max(0.);
            self.phase <= 1e-9
        } else {
            self.phase = (self.phase + step).min(1.);
            self.phase >= 1. - 1e-9
        }
    }

    pub(super) fn projection(
        &self,
        viewport: [u32; 2],
        phases: [f32; 8],
        geometry: Option<&SolarEphemeris>,
    ) -> SolarProjection {
        // Re-evaluate the two ends against the same physical time. A moving
        // planet stays under the lens without freezing its orbit or spin.
        let mut p = self
            .portrait
            .projection_with_geometry(viewport, phases, geometry);
        let Some(center) = p.focus.and_then(|body| p.center(body)) else {
            return p;
        };
        let wide = self
            .overview
            .projection_with_geometry(viewport, phases, geometry);
        let (a, aim_a, r0) = frame(wide, center);
        let (b, aim_b, r1) = frame(p, center);
        let t = self.phase;
        // Quintic easing starts and stops with zero acceleration. Centre
        // slightly ahead of the move, before the disc fills the field.
        let ease = |q: f64| q * q * q * (10. + q * (6. * q - 15.));
        let travel = ease(t);
        // Preserve the launch arc when the planet moves across the 180°
        // boundary. A fixed spherical Bézier control point splits a half turn
        // into two quarter turns and yields ordinary slerp for a static body.
        let orbit = a
            .interpolate(self.midpoint, travel)
            .interpolate(self.midpoint.interpolate(b, travel), travel);
        let aim = aim_a.interpolate(aim_b, ease((t * 1.24).min(1.)));
        let radius = r0 * (r1 / r0).powf(travel);
        let outward = orbit.matrix();
        p.eye = std::array::from_fn(|i| center[i] + outward[6 + i] * radius as f32);
        p.basis = orbit.compose(aim.inverse()).matrix();
        // Camera Z points forward, whereas orbit Z points towards the eye.
        for z in &mut p.basis[6..] {
            *z = -*z;
        }
        p.focal = wide.focal * (p.focal / wide.focal).powf(travel as f32);
        p
    }
}

fn frame(p: SolarProjection, center: [f32; 3]) -> (CelestialRotation, CelestialRotation, f64) {
    let mut basis = p.basis;
    for z in &mut basis[6..] {
        *z = -*z;
    }
    let camera = CelestialRotation::from_matrix(&basis);
    let offset: [f64; 3] = std::array::from_fn(|i| f64::from(p.eye[i] - center[i]));
    let [x, y, z] = std::array::from_fn(|k| {
        (0..3)
            .map(|i| offset[i] * f64::from(basis[3 * k + i]))
            .sum::<f64>()
    });
    let side = x.hypot(y);
    let radius = offset[0].hypot(offset[1]).hypot(offset[2]).max(1e-6);
    let axis = if side < 1e-9 {
        [0., 1., 0.]
    } else {
        [-y, x, 0.]
    };
    let aim = CelestialRotation::axis_angle(axis, side.atan2(z)).unwrap_or_default();
    (camera.compose(aim), aim, radius)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::compositor_common::solar_system::{BODY_RADII, scene_phases};

    #[test]
    fn approach_tracks_each_moving_body_without_cutting_through_the_surface() {
        for viewport in [[1920, 1080], [720, 1280]] {
            let overview = SolarNavigation::default();
            for body in 0..9 {
                let phases = scene_phases(0.).0;
                let mut portrait = overview;
                assert!(portrait.camera.focus(body, &phases));
                portrait.focus = Some(body);
                let mut f = Flight::new(
                    overview,
                    portrait,
                    overview.projection(viewport, phases),
                    Duration::ZERO,
                )
                .unwrap();
                for step in 0..=50 {
                    f.phase = f64::from(step) / 50.;
                    let phases = scene_phases(f.phase * 2.).0;
                    let p = f.projection(viewport, phases, None);
                    let center = p.center(body).unwrap();
                    let distance = (0..3)
                        .map(|i| (center[i] - p.eye[i]).powi(2))
                        .sum::<f32>()
                        .sqrt();
                    assert!(distance > BODY_RADII[body as usize]);
                    let pixel = p.project(center).unwrap();
                    if p.ray_at(pixel[0], pixel[1]).is_some() {
                        assert_eq!(p.pick(pixel[0], pixel[1]), Some(body));
                    } else {
                        assert!(step < 30);
                    }
                    if step == 0 || step == 50 {
                        let expected = if step == 0 { overview } else { portrait }
                            .projection(viewport, phases);
                        for (a, b) in p
                            .basis
                            .into_iter()
                            .chain(p.eye)
                            .zip(expected.basis.into_iter().chain(expected.eye))
                        {
                            assert!((a - b).abs() < 2e-5, "body {body}: {a} vs {b}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn moving_saturn_crossing_the_half_turn_does_not_flip_the_camera() {
        let start = 8.12;
        let viewport = [1920, 1080];
        let overview = SolarNavigation::default();
        let phases = scene_phases(start).0;
        let mut portrait = overview;
        assert!(portrait.camera.focus(6, &phases));
        portrait.focus = Some(6);
        let shown = overview.projection(viewport, phases);
        let mut f = Flight::new(overview, portrait, shown, Duration::ZERO).unwrap();
        let mut prev = shown.basis;
        for i in 1..=20 {
            let time = (f64::from(i) / 15.).min(Flight::SECONDS);
            f.phase = time / Flight::SECONDS;
            let basis = f
                .projection(viewport, scene_phases(start + time).0, None)
                .basis;
            let trace = prev.into_iter().zip(basis).map(|(x, y)| x * y).sum::<f32>();
            assert!(trace > 2.6, "discontinuous turn at {time}s, trace {trace}");
            prev = basis;
        }
    }

    #[test]
    fn overview_and_camera_retrace_the_same_live_blend() {
        let now = Instant::now();
        let time = |ms| now + Duration::from_millis(ms);
        let phases = scene_phases(0.).0;
        let viewport = [1280, 800];
        let wide = SolarNavigation::default();
        let mut close = wide;
        assert!(close.camera.focus(5, &phases));
        close.focus = Some(5);
        let mut f = Flight::new(
            wide,
            close,
            wide.projection(viewport, phases),
            Duration::from_millis(400),
        )
        .unwrap();
        assert!(!f.advance(now));
        assert_eq!(f.overview_weight(), 1.);
        assert!(!f.advance(time(200)));
        assert_eq!(f.overview_weight(), 0.5);
        let half = f.projection(viewport, phases, None);
        assert!(!f.advance(time(500)));
        assert_eq!(f.overview_weight(), 0.);
        f.reverse(time(500));
        assert!(!f.advance(time(800)));
        assert_eq!(f.overview_weight(), 0.5);
        assert_eq!(f.projection(viewport, phases, None), half);
        f.reverse(time(800));
        assert_eq!(f.overview_weight(), 0.5);
        assert!(!f.advance(time(900)));
        assert!(f.overview_weight() < 0.5);
        f.reverse(time(900));
        assert!(f.advance(time(1200)));
        assert_eq!(f.overview_weight(), 1.);
        f.fade = Duration::ZERO;
        assert_eq!(f.overview_weight(), 0.);
    }

    #[test]
    fn reversing_a_flight_retraces_the_exact_displayed_pose() {
        let now = Instant::now();
        let mut portrait = SolarNavigation::default();
        let phases = scene_phases(0.).0;
        assert!(portrait.camera.focus(6, &phases));
        portrait.focus = Some(6);
        let mut f = Flight::new(
            SolarNavigation::default(),
            portrait,
            SolarNavigation::default().projection([1280, 800], phases),
            Duration::ZERO,
        )
        .unwrap();
        assert!(!f.advance(now));
        assert!(!f.advance(now + Duration::from_millis(450)));
        let before = f.projection([1280, 800], phases, None);
        f.reverse(now + Duration::from_millis(490));
        assert_eq!(before, f.projection([1280, 800], phases, None));
        assert!(f.advance(now + Duration::from_millis(940)));
    }
}
