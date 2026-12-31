//! Confirmation gestures shared by modal surfaces. Event timestamps are
//! wrapping X11/Wayland milliseconds, independent of compositor frame time.

pub(super) const CONFIRM_DOUBLE_CLICK_MS: u32 = 400;
pub(super) const CONFIRM_DOUBLE_CLICK_SLOP: i32 = 8;

/// The caller supplies a stable target for each edge, such as a crop
/// surface or a window identity. Only the second release can confirm.
#[derive(Debug, Default, Clone)]
pub(super) struct DoubleClick<T> {
    pending: Option<(u32, i32, i32, T)>,
    previous: Option<(u32, i32, i32, T)>,
}

impl<T: Copy + Eq> DoubleClick<T> {
    pub(super) fn clear(&mut self) {
        self.pending = None;
        self.previous = None;
    }

    pub(super) fn press(&mut self, time: u32, x: i32, y: i32, target: T) {
        if self.pending.is_some() {
            self.previous = None;
        }
        self.pending = Some((time, x, y, target));
    }

    fn near(a: (i32, i32), b: (i32, i32)) -> bool {
        (i64::from(a.0) - i64::from(b.0)).abs() <= i64::from(CONFIRM_DOUBLE_CLICK_SLOP)
            && (i64::from(a.1) - i64::from(b.1)).abs() <= i64::from(CONFIRM_DOUBLE_CLICK_SLOP)
    }

    /// A drag away and back cannot become a click.
    pub(super) fn motion(&mut self, x: i32, y: i32, target: T) {
        if self.pending.is_some() {
            self.track_pointer(x, y, target);
        }
    }

    /// Controls which also track hover can cancel the gap between clicks.
    pub(super) fn track_pointer(&mut self, x: i32, y: i32, target: T) {
        if self
            .pending
            .or(self.previous)
            .is_some_and(|(_, px, py, original)| {
                original != target || !Self::near((px, py), (x, y))
            })
        {
            self.clear();
        }
    }

    pub(super) fn release(&mut self, time: u32, x: i32, y: i32, target: T) -> bool {
        self.motion(x, y, target);
        let Some(click @ (pressed, px, py, original)) = self.pending.take() else {
            return false;
        };
        if time.wrapping_sub(pressed) > CONFIRM_DOUBLE_CLICK_MS {
            self.previous = None;
            return false;
        }
        let confirmed = self.previous.is_some_and(|(previous, ox, oy, old_target)| {
            pressed.wrapping_sub(previous) <= CONFIRM_DOUBLE_CLICK_MS
                && original == old_target
                && Self::near((px, py), (ox, oy))
        });
        self.previous = if confirmed { None } else { Some(click) };
        confirmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_must_match_on_every_edge() {
        let mut clicks = DoubleClick::default();
        clicks.press(100, 12, 10, 11);
        assert!(!clicks.release(120, 12, 10, 11));
        clicks.press(200, 12, 10, 12);
        assert!(!clicks.release(220, 12, 10, 12));
        clicks.press(300, 12, 10, 12);
        assert!(!clicks.release(320, 12, 10, 13));
    }

    #[test]
    fn only_controls_tracking_hover_cancel_travel_between_clicks() {
        for track_hover in [true, false] {
            let mut clicks = DoubleClick::default();
            clicks.press(100, 10, 10, false);
            assert!(!clicks.release(120, 10, 10, false));
            if track_hover {
                clicks.track_pointer(100, 100, false);
            } else {
                clicks.motion(100, 100, false);
            }
            clicks.press(200, 10, 10, false);
            assert_eq!(clicks.release(220, 10, 10, false), !track_hover);
        }
    }
}
