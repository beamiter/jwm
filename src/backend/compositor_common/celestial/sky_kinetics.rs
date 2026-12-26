//! Screen-space drag dynamics shared by panorama and nebula cameras.
//! Direct manipulation still uses the captured lens and exact pointer.
//! Only the short continuation after release changes that endpoint.

use std::time::{Duration, Instant};

const SETTLE: Duration = Duration::from_millis(300);
const FILTER_SECONDS: f64 = 0.032;

#[derive(Clone, Copy)]
struct Drag {
    press: Instant,
    last: Instant,
    origin: [f64; 2],
    point: [f64; 2],
    velocity: [f64; 2],
    recent: [f64; 2],
    height: f64,
}

#[derive(Clone, Copy)]
enum Motion {
    Held(Drag),
    Released(Instant),
}

#[derive(Clone, Copy, Default)]
pub(super) struct SkyKinetics {
    motion: Option<Motion>,
    offset: [f32; 2],
    initial: [f32; 2],
    travel: [f64; 2],
}

impl SkyKinetics {
    pub(super) fn at_offset(offset: [f32; 2]) -> Self {
        Self {
            offset,
            ..Self::default()
        }
    }

    pub(super) fn begin(&mut self, time: Instant, point: [f64; 2], size: [f64; 2]) {
        // Interrupt exactly at the last displayed offset, without inheriting
        // velocity from a previous throw or integrating an unseen frame.
        let height = size[1];
        if !point.iter().all(|v| v.is_finite()) || !size.iter().all(|v| v.is_finite() && *v > 0.) {
            *self = Self::default();
            return;
        }
        self.motion = Some(Motion::Held(Drag {
            press: time,
            last: time,
            origin: point,
            point,
            velocity: [0.; 2],
            recent: [0.; 2],
            height,
        }));
        self.initial = self.offset;
        self.travel = [0.; 2];
    }

    pub(super) fn motion(&mut self, time: Instant, point: [f64; 2]) {
        let Some(Motion::Held(drag)) = &mut self.motion else {
            return;
        };
        if time < drag.last || point == drag.point || !point.iter().all(|v| v.is_finite()) {
            return;
        }
        let [x, y] = [0, 1].map(|i| point[i] - drag.origin[i]);
        let distance = x.hypot(y);
        if !distance.is_finite() {
            return;
        }
        // A lateral camera move opposite the pointer pulls nearby stars
        // further along the drag. Start beyond click slop and saturate
        // radially so diagonal pulls and very wide canvases stay bounded.
        let extent = (distance - 6.).max(0.);
        let pull = extent / (extent + 0.20 * drag.height);
        self.offset = std::array::from_fn(|i| {
            (f64::from(self.initial[i]) * (1. - pull) - [x, y][i] / distance.max(1.) * pull) as f32
        });

        // Exact low-pass update for a constant-speed segment. Weight by
        // elapsed time, so 1000 Hz devices do not drown out prior motion.
        let dt = time.duration_since(drag.last).as_secs_f64();
        let weight = -(-dt / FILTER_SECONDS).exp_m1();
        let gain = if dt == 0. {
            1. / FILTER_SECONDS
        } else {
            weight / dt
        };
        // Track a second, 8 ms estimate to veto a fling in the old
        // direction just after a reversal. Reuse the exponential above.
        let keep = 1. - weight;
        let recent_gain = gain * (1. + keep) * (1. + keep * keep);
        for (i, value) in point.iter().enumerate() {
            let step = value - drag.point[i];
            drag.velocity[i] = drag.velocity[i] * keep + step * gain;
            drag.recent[i] = drag.recent[i] * keep.powi(4) + step * recent_gain;
        }
        drag.point = point;
        drag.last = time;
    }

    pub(super) fn release(&mut self, time: Instant, coast: bool) {
        let Some(Motion::Held(drag)) = self.motion else {
            return;
        };
        if coast {
            self.travel = drag.throw(time);
        }
        self.initial = self.offset;
        self.motion =
            (self.offset != [0.; 2] || self.travel != [0.; 2]).then_some(Motion::Released(time));
    }

    /// Absolute extra pixels from the release point, never a frame delta.
    pub(super) fn sample(&mut self, time: Instant) -> [f64; 2] {
        let Some(Motion::Released(start)) = self.motion else {
            return self.travel;
        };
        let elapsed = time.saturating_duration_since(start);
        if elapsed >= SETTLE {
            self.offset = [0.; 2];
            self.motion = None;
            return self.travel;
        }
        let t = elapsed.as_secs_f64() / SETTLE.as_secs_f64();
        let rest = 1. - t;
        // The lateral lean starts and ends at rest. The angular continuation
        // starts at release velocity and brakes with zero final acceleration.
        self.offset = self
            .initial
            .map(|v| v * (rest * rest * (1. + 2. * t)) as f32);
        self.travel.map(|v| v * (1. - rest * rest * rest))
    }

    pub(super) fn offset(&self) -> [f32; 2] {
        self.offset
    }

    pub(super) fn animated(&self) -> bool {
        matches!(self.motion, Some(Motion::Released(_)))
    }
}

impl Drag {
    fn throw(self, time: Instant) -> [f64; 2] {
        let age = time.saturating_duration_since(self.last).as_secs_f64();
        // A queued batch with no measurable time, a click or a stop before
        // release cannot provide a useful launch velocity.
        let [x, y] = [0, 1].map(|i| self.point[i] - self.origin[i]);
        let distance = x.hypot(y);
        if age >= 0.080
            || distance <= 6.
            || self.last.duration_since(self.press) < Duration::from_millis(8)
        {
            return [0.; 2];
        }
        let speed = self.velocity[0].hypot(self.velocity[1]);
        let aligned = self.velocity[0] * self.recent[0] + self.velocity[1] * self.recent[1];
        if !speed.is_finite() || speed == 0. || aligned <= 0. {
            return [0.; 2];
        }
        // Fade out stale motion and ramp in gently above precision speeds.
        let freshness = 1. - ((age - 0.012) / 0.068).clamp(0., 1.);
        let fast = ((speed / self.height - 0.35) / 0.50).clamp(0., 1.);
        let travel = (speed * SETTLE.as_secs_f64() / 3.)
            .min(self.height * 0.16)
            .min((distance - 6.) * 0.6)
            * freshness
            * fast;
        self.velocity.map(|v| v / speed * travel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sweep(start: Instant, interval: u64, scale: f64) -> SkyKinetics {
        let mut k = SkyKinetics::default();
        k.begin(start, [0.; 2], [1800. * scale, 1000. * scale]);
        for i in 1..=200 / interval {
            let ms = interval * i;
            k.motion(
                start + Duration::from_millis(ms),
                [ms as f64 * scale, -0.75 * ms as f64 * scale],
            );
        }
        k
    }

    #[test]
    fn camera_lean_tracks_the_pointer_without_waiting_for_a_frame() {
        let t = Instant::now();
        let mut k = sweep(t, 10, 1.);
        let lean = k.offset();
        assert!(lean[0] < -0.4 && lean[1] > 0.3);
        assert!(!k.animated());
        assert_eq!(k.sample(t + Duration::from_secs(10)), [0.; 2]);
        assert_eq!(k.offset(), lean);
        // A duplicate coordinate on button-up must not revive momentum.
        let stop = t + Duration::from_secs(10);
        k.motion(stop, [200., -150.]);
        k.release(stop, true);
        assert!(k.animated());
        assert_eq!(k.sample(stop + SETTLE / 2), [0.; 2]);
        assert_eq!(k.offset(), lean.map(|v| v * 0.5));
        assert_eq!(k.sample(stop + SETTLE), [0.; 2]);
        assert_eq!(k.offset(), [0.; 2]);
        assert!(!k.animated());
    }

    #[test]
    fn throw_is_independent_of_poll_rate_display_scale_and_draws() {
        let t = Instant::now();
        let up = t + Duration::from_millis(200);
        let mut reference = sweep(t, 1, 1.);
        reference.release(up, true);
        let start = reference.offset();
        let end = reference.sample(up + SETTLE);
        assert!(end[0] > 98. && end[0] <= 100. && (end[1] + 0.75 * end[0]).abs() < 1e-9);
        for interval in [1, 4, 8, 20, 40, 100, 200] {
            for scale in [0.5, 1., 2.] {
                let mut k = sweep(t, interval, scale);
                k.release(up, true);
                assert!(k.animated());
                assert_eq!(k.sample(up), [0.; 2]);
                let mut previous = 0.;
                for ms in [8_u32, 17, 40, 91, 150, 242, 293] {
                    let u = f64::from(ms) / 300.;
                    let x = k.sample(up + Duration::from_millis(ms.into()))[0];
                    assert!(x > previous && x <= end[0] * scale);
                    assert!((x / scale - end[0] * (1. - (1. - u).powi(3))).abs() < 1e-9);
                    assert!(k.offset()[0].abs() <= start[0].abs() + 0.01);
                    previous = x;
                }
                let done = k.sample(up + Duration::from_secs(1));
                assert!((done[0] / scale - end[0]).abs() < 1e-9);
                assert_eq!(k.sample(up + Duration::from_secs(2)), done);
                assert_eq!(k.offset(), [0.; 2]);
                assert!(!k.animated());
            }
        }
    }

    #[test]
    fn precision_moves_clicks_and_coalesced_events_do_not_fling() {
        let t = Instant::now();
        for (ms, pixels, coast) in [
            (300, 6., true),
            (0, 640., true),
            (6, 70., true),
            (400, 100., true),
            (100, 400., false),
        ] {
            let mut k = SkyKinetics::default();
            k.begin(t, [0.; 2], [400., 900.]);
            let stop = t + Duration::from_millis(ms);
            k.motion(stop, [pixels, 0.]);
            k.release(stop, coast);
            assert_eq!(k.animated(), pixels > 6.);
            assert_eq!(k.sample(stop + SETTLE), [0.; 2]);
        }
    }

    #[test]
    fn reversal_and_regrab_cancel_old_velocity_without_a_pose_jump() {
        let t = Instant::now();
        let up = t + Duration::from_millis(210);
        let mut k = sweep(t, 1, 1.);
        k.motion(up, [190., -142.5]);
        k.release(up, true);
        assert_eq!(k.sample(up + SETTLE), [0.; 2]);

        let mut k = sweep(t, 8, 1.);
        k.release(up, true);
        let grab = up + Duration::from_millis(60);
        assert!(k.sample(grab)[0] > 0.);
        let lean = k.offset();
        k.begin(grab, [400.; 2], [1920., 1080.]);
        assert!(!k.animated());
        assert_eq!(k.offset(), lean);
        k.release(grab, true);
        assert_eq!(k.sample(grab + SETTLE), [0.; 2]);
    }

    #[test]
    fn outliers_are_bounded_and_invalid_motion_is_ignored() {
        let t = Instant::now();
        let up = t + Duration::from_millis(40);
        let mut k = SkyKinetics::default();
        k.begin(t, [0.; 2], [7680., 720.]);
        k.motion(up, [10000., -5000.]);
        let lean = k.offset();
        assert!(lean[0].hypot(lean[1]) <= 1.);
        k.motion(t, [1.; 2]);
        k.motion(up, [f64::NAN, f64::INFINITY]);
        assert_eq!(k.offset(), lean);
        k.release(up, true);
        let [x, y] = k.sample(up + SETTLE);
        assert!((x.hypot(y) - 0.16 * 720.).abs() < 1e-9);
    }
}
