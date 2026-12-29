//! Wheel detents for the native remote dialogs and desktop viewer.
//! A single wl_pointer frame can carry the same motion in several units.
use wayland_client::{WEnum, protocol::wl_pointer as ptr};
use xbar_core::SCROLL_GESTURE_IDLE;

const MAX_STEPS: i32 = 16;
const UNIT: f64 = 120.0;

#[derive(Default)]
pub(super) struct Scroll {
    axes: [Axis; 2],
    source: Option<WEnum<ptr::AxisSource>>,
    time: u32,
}

#[derive(Default)]
struct Axis {
    continuous: f64,
    discrete: Option<i32>,
    v120: Option<i32>,
    stop: bool,
    remainder: f64,
    last_time: Option<u32>,
}

impl Axis {
    fn take_steps(&mut self) -> i32 {
        let frame = std::mem::take(self);
        // Keep wheel fragments in 120ths until the last division. Adding
        // 120 individually rounded fractions can otherwise lose a notch.
        let delta = if let Some(v) = frame.v120 {
            f64::from(v)
        } else if let Some(v) = frame.discrete {
            f64::from(v) * UNIT
        } else {
            frame.continuous * (UNIT / 15.0)
        };
        if !delta.is_finite() {
            return 0;
        }
        let limit = f64::from(MAX_STEPS) * UNIT;
        // A direction change starts a fresh notch. Otherwise a trailing
        // fraction can swallow an entire detent in the opposite direction.
        let value = if frame.remainder * delta < 0.0 {
            delta
        } else {
            frame.remainder + delta
        }
        .clamp(-limit, limit);
        if !frame.stop {
            self.remainder = value % UNIT;
            self.last_time = frame.last_time;
        }
        (value / UNIT).trunc() as i32
    }
}

impl Scroll {
    fn axis(&mut self, axis: WEnum<ptr::Axis>) -> Option<&mut Axis> {
        match axis {
            WEnum::Value(ptr::Axis::VerticalScroll) => Some(&mut self.axes[0]),
            WEnum::Value(ptr::Axis::HorizontalScroll) => Some(&mut self.axes[1]),
            _ => None,
        }
    }

    pub(super) fn observe(&mut self, event: ptr::Event) {
        match event {
            ptr::Event::Axis { axis, value, time } => {
                self.time = time;
                if let Some(a) = self.axis(axis) {
                    // Wheels may omit axis_stop. Time each axis separately
                    // using the compositor's wrapping millisecond clock.
                    if a.last_time.is_some_and(|last| {
                        time.wrapping_sub(last) >= SCROLL_GESTURE_IDLE.as_millis() as u32
                    }) {
                        a.remainder = 0.0;
                    }
                    a.last_time = Some(time);
                    a.continuous += value;
                }
            }
            ptr::Event::AxisSource { axis_source } if self.source != Some(axis_source) => {
                self.source = Some(axis_source);
                // Source applies to the entire frame, including any axis
                // events already received. Drop only earlier fragments.
                for axis in &mut self.axes {
                    axis.remainder = 0.0;
                }
            }
            ptr::Event::AxisDiscrete { axis, discrete } => {
                if let Some(a) = self.axis(axis) {
                    a.discrete = Some(a.discrete.unwrap_or_default().saturating_add(discrete));
                }
            }
            ptr::Event::AxisValue120 { axis, value120 } => {
                if let Some(a) = self.axis(axis) {
                    a.v120 = Some(a.v120.unwrap_or_default().saturating_add(value120));
                }
            }
            ptr::Event::AxisStop { axis, .. } => {
                if let Some(a) = self.axis(axis) {
                    a.stop = true;
                }
            }
            _ => {}
        }
    }

    pub(super) fn finish(&mut self) -> ([i32; 2], u32) {
        (
            self.axes.each_mut().map(Axis::take_steps),
            std::mem::take(&mut self.time),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const V: WEnum<ptr::Axis> = WEnum::Value(ptr::Axis::VerticalScroll);
    const H: WEnum<ptr::Axis> = WEnum::Value(ptr::Axis::HorizontalScroll);

    #[test]
    fn fragments_expire_per_axis_even_when_the_other_axis_keeps_moving() {
        let mut scroll = Scroll::default();
        let idle = SCROLL_GESTURE_IDLE.as_millis() as u32;
        let mut half = |time, axis| {
            scroll.observe(ptr::Event::Axis {
                time,
                axis,
                value: 7.5,
            });
            scroll.finish().0
        };
        assert_eq!(half(0, V), [0, 0]);
        assert_eq!(half(idle - 1, H), [0, 0]);
        assert_eq!(half(idle, V), [0, 0]);
        assert_eq!(half(idle + 1, H), [0, 1]);
        assert_eq!(half(idle + 2, V), [1, 0]);
        // Event time is an unsigned millisecond counter and may wrap.
        assert_eq!(half(u32::MAX - 1, V), [0, 0]);
        assert_eq!(half(1, V), [1, 0]);
    }

    #[test]
    fn wheel_and_touchpad_fragments_never_complete_each_others_notch() {
        let mut scroll = Scroll::default();
        let mut half = |time, source| {
            scroll.observe(ptr::Event::Axis {
                time,
                axis: V,
                value: 7.5,
            });
            // The source can arrive after motion in the same frame.
            scroll.observe(ptr::Event::AxisSource {
                axis_source: WEnum::Value(source),
            });
            scroll.finish().0
        };
        assert_eq!(half(1, ptr::AxisSource::Wheel), [0, 0]);
        assert_eq!(half(2, ptr::AxisSource::Finger), [0, 0]);
        assert_eq!(half(3, ptr::AxisSource::Finger), [1, 0]);
    }

    #[test]
    fn fine_wheel_counts_every_notch_once() {
        let mut scroll = Scroll::default();
        for i in 1..=240 {
            scroll.observe(ptr::Event::AxisValue120 {
                axis: V,
                value120: 1,
            });
            scroll.observe(ptr::Event::Axis {
                time: i,
                axis: V,
                value: 1.,
            });
            assert_eq!(scroll.finish(), ([i32::from(i % 120 == 0), 0], i));
        }
        scroll.observe(ptr::Event::AxisDiscrete {
            axis: H,
            discrete: -2,
        });
        scroll.observe(ptr::Event::Axis {
            time: 242,
            axis: H,
            value: -9.,
        });
        assert_eq!(scroll.finish(), ([0, -2], 242));
        assert_eq!(scroll.finish(), ([0, 0], 0));
    }

    #[test]
    fn gesture_end_discards_only_its_own_remainder_and_bounds_large_frames() {
        let mut scroll = Scroll::default();
        for axis in [V, H] {
            scroll.observe(ptr::Event::Axis {
                time: 1,
                axis,
                value: 10.,
            });
        }
        scroll.observe(ptr::Event::AxisStop { time: 2, axis: V });
        assert_eq!(scroll.finish().0, [0, 0]);
        for axis in [V, H] {
            scroll.observe(ptr::Event::Axis {
                time: 3,
                axis,
                value: 5.,
            });
        }
        assert_eq!(scroll.finish().0, [0, 1]);
        scroll.observe(ptr::Event::Axis {
            time: 4,
            axis: V,
            value: 1e8,
        });
        scroll.observe(ptr::Event::Axis {
            time: 4,
            axis: H,
            value: f64::INFINITY,
        });
        assert_eq!(scroll.finish().0, [MAX_STEPS, 0]);
        assert_eq!(scroll.finish().0, [0, 0]);
    }
}
