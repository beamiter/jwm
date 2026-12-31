//! Validate the host back buffer before asking Smithay to reuse pixels.

use smithay::utils::{Physical, Size};

// Smithay keeps a short history in OutputDamageTracker. Very old buffers
// (e.g. a spare returned after a resize) can always be repainted in full.
const MAX_AGE: usize = 4;

#[derive(Clone, Copy, Debug)]
pub(super) struct SwapHistory {
    size: Size<i32, Physical>,
    epoch: u64,
    swaps: usize,
}

impl SwapHistory {
    /// A growing host can expose a strip that the old fullscreen buffer
    /// cannot cover. Shrinks can immediately present the clipped contents.
    pub(super) fn before_growth(
        self,
        new: Size<i32, Physical>,
        epoch: u64,
    ) -> Option<Size<i32, Physical>> {
        (self.epoch == epoch
            && new.w > 0
            && new.h > 0
            && (new.w > self.size.w || new.h > self.size.h))
            .then_some(self.size)
    }

    /// The caller takes its history before rendering and restores the returned
    /// value only after a successful submit. Any early return breaks the chain.
    pub(super) fn prepare(
        previous: Option<Self>,
        output: Size<i32, Physical>,
        window: Size<i32, Physical>,
        unlocked_epoch: Option<u64>,
        query: impl FnOnce() -> Option<usize>,
    ) -> (usize, Option<Self>) {
        let Some(epoch) = unlocked_epoch else {
            return (0, None);
        };
        if output != window || output.w <= 0 || output.h <= 0 {
            return (0, None);
        }
        let swaps = previous
            .filter(|last| last.size == output && last.epoch == epoch)
            .map_or(0, |last| last.swaps);
        let age = if swaps > 0 {
            query().filter(|&age| age <= swaps).unwrap_or(0)
        } else {
            0
        };
        let next = Self {
            size: output,
            epoch,
            swaps: (swaps + 1).min(MAX_AGE),
        };
        (age, Some(next))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_query() -> Option<usize> {
        panic!("must not query a fresh, resized or locked surface")
    }

    #[test]
    fn a_swap_must_refer_to_a_buffer_from_the_current_unlocked_scene() {
        let size = (1280, 800).into();
        let small = (811, 501).into();
        let (age, first) = SwapHistory::prepare(None, size, size, Some(0), no_query);
        assert_eq!(age, 0);
        let (age, next) = SwapHistory::prepare(first, size, size, Some(0), || Some(2));
        assert_eq!(age, 0);
        assert_eq!(
            SwapHistory::prepare(next, size, size, Some(0), || Some(2)).0,
            2
        );
        for (mode, window, epoch) in [
            (size, small, Some(0)),
            (small, size, Some(0)),
            ((0, 0).into(), (0, 0).into(), Some(0)),
            (size, size, None),
        ] {
            let (age, invalid) = SwapHistory::prepare(next, mode, window, epoch, no_query);
            assert_eq!(age, 0);
            assert!(invalid.is_none());
        }
        for (mode, epoch) in [(small, Some(0)), (size, Some(1))] {
            let (age, fresh) = SwapHistory::prepare(next, mode, mode, epoch, no_query);
            assert_eq!(age, 0);
            assert_eq!(
                SwapHistory::prepare(fresh, mode, mode, epoch, || Some(2)).0,
                0
            );
        }
    }

    #[test]
    fn only_a_growing_output_in_the_same_lock_epoch_needs_a_larger_buffer() {
        let size = (800, 600).into();
        let (_, history) = SwapHistory::prepare(None, size, size, Some(2), no_query);
        let history = history.unwrap();
        for new in [(800, 600), (400, 300), (0, 1200), (1200, 0)] {
            assert_eq!(history.before_growth(new.into(), 2), None);
        }
        for new in [(801, 600), (800, 601), (640, 900), (1200, 800)] {
            assert_eq!(history.before_growth(new.into(), 2), Some(size));
            assert_eq!(history.before_growth(new.into(), 3), None);
        }
    }

    #[test]
    fn missing_or_out_of_range_age_falls_back_to_a_full_redraw() {
        let size = (640, 480).into();
        let mut last = None;
        for _ in 0..MAX_AGE + 2 {
            last = SwapHistory::prepare(last, size, size, Some(2), || Some(1)).1;
        }
        for invalid in [None, Some(0), Some(MAX_AGE + 1), Some(usize::MAX)] {
            assert_eq!(
                SwapHistory::prepare(last, size, size, Some(2), || invalid).0,
                0
            );
        }
        for age in 1..=MAX_AGE {
            assert_eq!(
                SwapHistory::prepare(last, size, size, Some(2), || Some(age)).0,
                age
            );
        }
    }
}
