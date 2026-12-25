//! Shared desktop frames and per-output backpressure. A slower CRTC retains
//! only a dirty bit. It never keeps another buffer, client, or callback alive.
use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Redraw {
    pub(super) deferred: bool,
    pub(super) coalesced: u64,
    pub(super) resumed: u64,
    pub(super) cursor_reuses: u64,
    pub(super) direct_repaints: u64,
}

impl Redraw {
    /// A replay of an old desktop frame cannot dirty another head. Otherwise
    /// staggered completions would perpetually wake each other on an idle WM.
    pub(super) fn take(&mut self, fresh: bool, busy: bool) -> bool {
        if busy {
            if fresh {
                if self.deferred {
                    self.coalesced = self.coalesced.saturating_add(1);
                }
                self.deferred = true;
            }
            return false;
        }
        if std::mem::take(&mut self.deferred) {
            self.resumed = self.resumed.saturating_add(1);
            return true;
        }
        fresh
    }
}

#[derive(Clone, Copy)]
pub(super) struct Head {
    pub(super) period: Duration,
    pub(super) pending: bool,
    pub(super) deferred: bool,
    pub(super) stable: bool,
}

/// Only the fastest group drives the shared desktop clock. A free slower
/// head can consume the latest prepared desktop between those updates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pacing {
    pub(crate) can_update: bool,
    pub(crate) can_resume: bool,
    pub(crate) retry: Duration,
}

impl Default for Pacing {
    fn default() -> Self {
        Self {
            can_update: true,
            can_resume: false,
            retry: Duration::from_millis(16),
        }
    }
}

impl Pacing {
    /// A disjoint busy head is already presenting its own framebuffer.
    /// A deferred head still needs the desktop texture, which becomes
    /// stale as soon as a client advances through direct scanout.
    pub(super) fn permits_primary_repaint(
        self,
        redraw: &Redraw,
        pending: bool,
        disjoint: bool,
    ) -> bool {
        self.can_update && !redraw.deferred && (!pending || disjoint)
    }
}

pub(super) fn pacing(heads: impl Iterator<Item = Head>, allow_mixed: bool) -> Pacing {
    let mut fastest = None;
    let mut fastest_busy = None;
    let mut can_resume = false;
    let mut independent = allow_mixed;
    for head in heads {
        independent &= head.stable;
        fastest = Some(fastest.unwrap_or(head.period).min(head.period));
        if head.pending {
            fastest_busy = Some(fastest_busy.unwrap_or(head.period).min(head.period));
        } else {
            can_resume |= head.deferred;
        }
    }
    let Some(period) = fastest else {
        return Pacing::default();
    };
    // Do not split effectively identical modes (e.g. 59.94 and 60 Hz).
    // Only the retry timer is clamped. A real flip always wakes the loop.
    let mixed = independent && fastest_busy.is_some_and(|busy| busy > period + period / 20);
    Pacing {
        can_update: fastest_busy.is_none() || mixed,
        can_resume: independent && can_resume,
        retry: period.clamp(Duration::from_millis(1), Duration::from_millis(50)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(hz: u64, pending: bool) -> Head {
        Head {
            period: Duration::from_nanos(1_000_000_000 / hz),
            pending,
            deferred: false,
            stable: true,
        }
    }

    #[test]
    fn fast_head_runs_when_only_a_slow_head_is_busy() {
        for enabled in [false, true] {
            for hz in [120, 144, 240, 360] {
                let fast = head(hz, false);
                let slow = head(60, true);
                for order in [[fast, slow], [slow, fast]] {
                    let clock = pacing(order.into_iter(), enabled);
                    assert_eq!(clock.can_update, enabled);
                    assert!(!clock.can_resume);
                    assert_eq!(clock.retry, fast.period);
                }
            }
        }
        for rates in [[60, 60], [59, 60], [144, 144], [240, 60]] {
            let heads = [head(rates[0], true), head(rates[1], false)];
            assert!(!pacing(heads.into_iter(), true).can_update);
        }
    }

    #[test]
    fn disjoint_slow_flip_does_not_force_fast_client_back_through_composition() {
        let mut slow = Redraw::default();
        let fast = Redraw::default();
        let heads = [head(240, false), head(60, true)];
        let mixed = pacing(heads.into_iter(), true);
        assert!(mixed.permits_primary_repaint(&fast, false, false));
        assert!(mixed.permits_primary_repaint(&slow, true, true));
        // A busy target, overlap or unsent desktop damage needs the full path.
        assert!(!mixed.permits_primary_repaint(&slow, true, false));
        assert!(!slow.take(true, true));
        assert!(!mixed.permits_primary_repaint(&slow, true, true));
        assert!(!mixed.permits_primary_repaint(&slow, false, true));
        assert!(slow.take(false, false));
        for barrier in [
            pacing(heads.into_iter(), false),
            pacing([head(60, false), head(59, true)].into_iter(), true),
            pacing(
                [
                    head(240, false),
                    Head {
                        stable: false,
                        ..heads[1]
                    },
                ]
                .into_iter(),
                true,
            ),
        ] {
            assert!(!barrier.permits_primary_repaint(&slow, true, true));
        }
    }

    #[test]
    fn recovery_and_shared_transactions_restore_the_barrier() {
        let fast = head(240, false);
        let slow = head(60, true);
        for heads in [
            [
                Head {
                    stable: false,
                    ..fast
                },
                slow,
            ],
            [
                fast,
                Head {
                    stable: false,
                    ..slow
                },
            ],
        ] {
            let clock = pacing(heads.into_iter(), true);
            assert!(!clock.can_update && !clock.can_resume);
        }
        let mut pending = head(60, false);
        pending.deferred = true;
        let heads = [head(240, true), pending];
        let clock = pacing(heads.into_iter(), true);
        assert!(clock.can_resume && !clock.can_update);
        let blocked = pacing(heads.into_iter(), false);
        assert!(!blocked.can_resume && !blocked.can_update);
        assert!(pacing([fast].into_iter(), false).can_update);
        assert!(pacing([].into_iter(), true).can_update);
    }

    #[test]
    fn one_deferred_frame_per_head_and_no_idle_ping_pong() {
        let (mut fast, mut slow) = (Redraw::default(), Redraw::default());
        for _ in 0..4 {
            assert!(fast.take(true, false));
            assert!(!slow.take(true, true));
        }
        assert_eq!(slow.coalesced, 3);
        assert!(!fast.take(false, true));
        assert!(slow.take(false, false));
        assert_eq!(slow.resumed, 1);
        assert!(!fast.deferred && !slow.deferred);
        assert!(!fast.take(false, false));
        assert!(!slow.take(false, false));
    }

    #[test]
    fn simulated_mixed_refresh_desktop_delivers_latest_generation_and_drains() {
        // Four fast frames fit in a slow refresh period. Both start with
        // frame 0 queued. The final update lands between slow completions.
        let mut slow = Redraw::default();
        let mut fast = Redraw::default();
        let mut slow_frames = Vec::new();
        let mut fast_frames = Vec::new();
        for tick in 1..=16 {
            let fresh = tick <= 13;
            if fast.take(fresh, false) {
                fast_frames.push(tick);
            }
            if slow.take(fresh, tick % 4 != 0) {
                slow_frames.push(tick.min(13));
            }
        }
        assert_eq!(fast_frames, (1..=13).collect::<Vec<_>>());
        assert_eq!(slow_frames, [4, 8, 12, 13]);
        assert!(!slow.deferred && !fast.deferred);
    }

    #[test]
    fn three_independent_clocks_consume_current_frames_and_settle_after_input_stops() {
        // 720 slots per second represents all three refresh periods exactly.
        // Exercise the scheduler and the draw gate together, including slow
        // completions that arrive while the fastest head is still occupied.
        let rates = [240, 144, 60];
        let mut draws = [Redraw::default(); 3];
        let mut pending = [None; 3];
        let mut displayed = [0; 3];
        let mut completions = [0; 3];
        let mut generation = 0;
        for slot in 0..=780 {
            for (index, hz) in rates.iter().enumerate() {
                if slot % (720 / hz) == 0
                    && let Some(newest) = pending[index].take()
                {
                    assert!(newest > displayed[index]);
                    displayed[index] = newest;
                    completions[index] += 1;
                }
            }
            let clock = pacing(
                rates.iter().enumerate().map(|(index, hz)| Head {
                    deferred: draws[index].deferred,
                    ..head(*hz, pending[index].is_some())
                }),
                true,
            );
            if !clock.can_update && !clock.can_resume {
                continue;
            }
            let fresh = clock.can_update && slot < 720;
            generation += usize::from(fresh);
            for index in 0..3 {
                if draws[index].take(fresh, pending[index].is_some()) {
                    assert!(pending[index].replace(generation).is_none());
                }
            }
        }
        assert_eq!(generation, 240);
        assert_eq!(displayed, [generation; 3]);
        // The last update may require one additional slow refresh to drain.
        assert_eq!(completions, [240, 145, 61]);
        assert!(pending.iter().all(Option::is_none));
        assert!(draws.iter().all(|draw| !draw.deferred));
        assert!(draws[2].coalesced > draws[1].coalesced);
    }
}
