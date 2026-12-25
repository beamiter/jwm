//! Shared desktop frames and per-output backpressure. A slower CRTC retains
//! only a dirty bit. It never keeps another buffer, client, or callback alive.
use std::time::{Duration, Instant};

/// A failed render or refused CRTC submission owns no queued frame. Wake it
/// once after a delay, even if no clients or other heads produce damage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct RenderRetry {
    deadline: Option<Instant>,
    /// A new lock epoch can preempt a deadline. Some(0) still requires a
    /// real submission, with a fresh backoff if the first attempt fails.
    failures: Option<u8>,
    storage_refused: bool,
    lock_epoch: Option<u64>,
}

impl RenderRetry {
    /// Two consecutive hard refusals can indicate an import that passes
    /// TEST_ONLY but cannot be pinned for scanout. Busy queues, rendering
    /// failures and unrelated property transitions break the sequence.
    pub(super) fn failed(
        &mut self,
        now: Instant,
        lock_epoch: Option<u64>,
        storage_refused: bool,
    ) -> bool {
        let repeated = self.storage_refused && storage_refused && self.lock_epoch == lock_epoch;
        self.storage_refused = storage_refused;
        let failures = self.failures.unwrap_or_default();
        let delay = Duration::from_millis(50 << failures).min(Duration::from_secs(2));
        self.failures = Some((failures + 1).min(6));
        self.deadline = Some(now + delay);
        self.lock_epoch = lock_epoch;
        repeated
    }

    pub(super) fn waiting(&self) -> bool {
        self.deadline.is_some()
    }

    /// Successful rendering alone does not end backoff. A real queue must
    /// succeed before another failure can start again at the shortest delay.
    pub(super) fn retrying(&self) -> bool {
        self.failures.is_some() && !self.waiting()
    }

    pub(super) fn submitted(&mut self) {
        *self = Self::default();
    }

    pub(super) fn next_wakeup(&self, now: Instant) -> Option<Duration> {
        self.deadline.map(|at| at.saturating_duration_since(now))
    }

    pub(super) fn take_ready(&mut self, now: Instant, lock_epoch: Option<u64>) -> bool {
        let Some(deadline) = self.deadline else {
            return false;
        };
        // Never postpone the first locked frame behind an unlocked retry.
        // Repeated failures within the same lock retain normal backoff.
        if lock_epoch != self.lock_epoch {
            *self = Self {
                failures: Some(0),
                lock_epoch,
                ..Self::default()
            };
        } else if now >= deadline {
            self.deadline = None;
        } else {
            return false;
        }
        true
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Redraw {
    pub(super) deferred: bool,
    pub(super) coalesced: u64,
    pub(super) resumed: u64,
    pub(super) cursor_reuses: u64,
    pub(super) direct_repaints: u64,
    pub(super) retry: RenderRetry,
}

impl Redraw {
    /// A replay of an old desktop frame cannot dirty another head. Otherwise
    /// staggered completions would perpetually wake each other on an idle WM.
    pub(super) fn take(&mut self, fresh: bool, busy: bool) -> bool {
        if self.retry.waiting() {
            return false;
        }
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
    /// Confirmed by reading this CRTC after its matching flip.
    pub(super) adaptive: bool,
    pub(super) retry_waiting: bool,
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

/// Only heads that can currently show this surface compete for its idle
/// callback. Choose by period before subtracting elapsed time, so waking
/// late still picks one fastest head. Real submissions have their own clock.
pub(super) fn callback_target(
    since: Instant,
    now: Instant,
    visible_ready: impl Iterator<Item = (usize, Duration)>,
) -> Option<(usize, Duration)> {
    let (index, period) = visible_ready.min_by_key(|&(_, period)| period)?;
    Some((index, callback_delay(since, now, period)))
}

pub(super) fn callback_delay(since: Instant, now: Instant, period: Duration) -> Duration {
    // Keep the complete period even on <20 Hz heads. Pacing.retry has a
    // 50 ms ceiling because it serves a different purpose.
    period
        .max(Duration::from_millis(1))
        .saturating_sub(now.saturating_duration_since(since))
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
        self.can_update && !redraw.deferred && (disjoint || (!pending && !redraw.retry.waiting()))
    }
}

/// Fallback for work that did not queue a flip on the clock-driving head.
/// Never gates input, DRM events, or a deadline from another subsystem.
#[derive(Default)]
pub(crate) struct AnimationClock {
    armed: Option<(Instant, Duration)>,
}

impl AnimationClock {
    pub(crate) fn next_wakeup(
        &mut self,
        period: Option<Duration>,
        started: Instant,
        now: Instant,
    ) -> Option<Duration> {
        let previous = self.armed.take();
        let period = period.filter(|p| !p.is_zero())?;
        // Carry the phase through late timer dispatches. An earlier event
        // already drove an update, so start a fresh period at that update.
        let anchor = match previous {
            Some((deadline, old)) if old == period && deadline <= started => deadline,
            _ => started,
        };
        let elapsed = now.saturating_duration_since(anchor);
        let wait = if elapsed < period {
            period - elapsed
        } else {
            // Skip missed slots in one step. The period from pacing() is
            // bounded by 50 ms, so the remainder always fits in u64.
            period - Duration::from_nanos((elapsed.as_nanos() % period.as_nanos()) as u64)
        };
        self.armed = Some((now + wait, period));
        Some(wait)
    }
}

pub(super) fn pacing(heads: impl Iterator<Item = Head>, allow_mixed: bool) -> Pacing {
    let mut fastest_ready = None;
    let mut fastest_busy = None;
    let mut fixed_busy = None;
    let mut waiting = false;
    let mut can_resume = false;
    let mut independent = allow_mixed;
    for head in heads {
        independent &= head.stable;
        if head.retry_waiting {
            waiting = true;
            continue;
        }
        if head.pending {
            fastest_busy = Some(fastest_busy.unwrap_or(head.period).min(head.period));
            if !head.adaptive {
                fixed_busy = Some(fixed_busy.unwrap_or(head.period).min(head.period));
            }
        } else {
            fastest_ready = Some(fastest_ready.unwrap_or(head.period).min(head.period));
            can_resume |= head.deferred;
        }
    }
    let Some(period) = fastest_ready.or(fastest_busy) else {
        return Pacing {
            can_update: !waiting,
            ..Pacing::default()
        };
    };
    // The nominal maximum of a busy VRR head says nothing about when its
    // flip will arrive. Keep the 5% grouping for fixed or unverified heads
    // (e.g. 59.94 and 60 Hz), and never advance when every head is busy.
    // Only the retry timer is clamped. A real flip always wakes the loop.
    let mixed = independent
        && fastest_ready.is_some()
        && fixed_busy.is_none_or(|busy| busy > period + period / 20);
    Pacing {
        can_update: fastest_busy.is_none() || mixed,
        can_resume: independent && can_resume,
        retry: period.clamp(Duration::from_millis(1), Duration::from_millis(50)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undamaged_callbacks_only_follow_their_visible_ready_heads() {
        let start = Instant::now();
        let slow = head(60, false).period;
        let fast = head(240, false).period;
        let spanning = [(0, slow), (1, fast), (2, fast)];
        let target =
            |at, heads: &[(usize, Duration)]| callback_target(start, at, heads.iter().copied());
        assert_eq!(target(start + fast, &[]), None);
        assert_eq!(target(start + fast, &spanning[..1]), Some((0, slow - fast)));
        assert_eq!(target(start + fast, &spanning), Some((1, Duration::ZERO)));
        assert_eq!(target(start + slow, &spanning), Some((1, Duration::ZERO)));
        assert_eq!(
            target(start + slow, &spanning[..1]),
            Some((0, Duration::ZERO))
        );
        let ns = Duration::from_nanos(1);
        assert_eq!(target(start + fast - ns, &spanning), Some((1, ns)));
        assert_eq!(
            callback_delay(start, start, head(10, false).period),
            Duration::from_millis(100)
        );
        assert_eq!(
            callback_delay(start, start, Duration::ZERO),
            Duration::from_millis(1)
        );
    }

    fn head(hz: u64, pending: bool) -> Head {
        Head {
            period: Duration::from_nanos(1_000_000_000 / hz),
            pending,
            deferred: false,
            stable: true,
            adaptive: false,
            retry_waiting: false,
        }
    }

    #[test]
    fn unqueued_frames_charge_render_time_and_do_not_accumulate_dispatch_jitter() {
        let origin = Instant::now();
        let adaptive = Head {
            adaptive: true,
            ..head(240, true)
        };
        for mhz in [59_940, 74_993, 144_000, 165_000, 239_760, 360_000] {
            let ready = Head {
                period: Duration::from_nanos(1_000_000_000_000 / mhz),
                ..head(60, false)
            };
            let plan = pacing([adaptive, ready].into_iter(), true);
            assert!(plan.can_update);
            let mut clock = AnimationClock::default();
            let mut start = origin;
            for frame in 1..=1_000 {
                let end = start + Duration::from_micros(500 + u64::from(frame % 4) * 500);
                let wait = clock.next_wakeup(Some(plan.retry), start, end).unwrap();
                assert!(wait > Duration::ZERO && wait < ready.period);
                let deadline = origin + ready.period * frame;
                assert_eq!(end + wait, deadline);
                start = deadline + Duration::from_micros(u64::from(frame % 137));
            }
        }
    }

    #[test]
    fn a_late_update_skips_elapsed_slots_without_catch_up_polls() {
        let start = Instant::now();
        let period = head(240, false).period;
        let mut clock = AnimationClock::default();
        let end = start + period * 3;
        assert_eq!(clock.next_wakeup(Some(period), start, end), Some(period));
        let late = end + period * 1_000_000;
        let elapsed = Duration::from_micros(700);
        assert_eq!(
            clock.next_wakeup(Some(period), late, late + elapsed),
            Some(period - elapsed)
        );
    }

    #[test]
    fn earlier_events_mode_changes_and_shared_barriers_reset_the_fallback_timer() {
        let mut clock = AnimationClock::default();
        let now = Instant::now();
        let fast = head(165, false);
        let slow = head(60, true);
        let plan = pacing([fast, slow].into_iter(), true);
        let mut schedule = |plan: Pacing, busy: bool, start| {
            clock.next_wakeup(
                (busy && plan.can_update).then_some(plan.retry),
                start,
                start,
            )
        };
        assert_eq!(schedule(plan, true, now), Some(fast.period));
        let input = now + Duration::from_micros(300);
        assert_eq!(schedule(plan, true, input), Some(fast.period));
        assert_eq!(schedule(plan, false, input), None);
        let after_idle = input + Duration::from_secs(7);
        assert_eq!(schedule(plan, true, after_idle), Some(fast.period));
        let changed = pacing([head(60, false)].into_iter(), true);
        let modeset = after_idle + Duration::from_millis(9);
        assert_eq!(schedule(changed, true, modeset), Some(slow.period));
        for barrier in [
            pacing([fast, slow].into_iter(), false),
            pacing([head(165, true), slow].into_iter(), true),
            pacing(
                [
                    fast,
                    Head {
                        stable: false,
                        ..slow
                    },
                ]
                .into_iter(),
                true,
            ),
        ] {
            assert_eq!(schedule(barrier, true, modeset), None);
        }
    }

    #[test]
    fn secondary_render_errors_back_off_per_head_and_consume_each_wakeup_once() {
        let mut now = Instant::now();
        let mut failed = Redraw::default();
        let mut healthy = Redraw::default();
        for ms in [50, 100, 200, 400, 800, 1600, 2000, 2000, 2000] {
            failed.retry.failed(now, None, false);
            let delay = Duration::from_millis(ms);
            assert_eq!(failed.retry.next_wakeup(now), Some(delay));
            let waiting = Head {
                retry_waiting: failed.retry.waiting(),
                ..head(240, false)
            };
            for mixed in [true, false] {
                let ready = head(120, false);
                let clock = pacing([waiting, ready].into_iter(), mixed);
                assert!(clock.can_update);
                assert_eq!(clock.retry, ready.period);
                assert!(!pacing([waiting].into_iter(), mixed).can_update);
                assert!(!pacing([waiting, head(120, true)].into_iter(), mixed).can_update);
            }
            assert!(healthy.take(true, false));
            assert!(!failed.take(true, false));
            now += delay;
            assert!(!failed.retry.take_ready(now - Duration::from_nanos(1), None));
            assert!(failed.retry.take_ready(now, None));
            assert_eq!(failed.retry.next_wakeup(now), None);
            assert!(!failed.retry.take_ready(now, None));
            assert!(failed.take(true, false));
        }
        failed.retry = RenderRetry::default();
        failed.retry.failed(now, None, false);
        assert_eq!(
            failed.retry.next_wakeup(now),
            Some(Duration::from_millis(50))
        );
    }

    #[test]
    fn retrying_a_third_output_does_not_throttle_or_split_the_healthy_pair() {
        let now = Instant::now();
        let mut failed = Redraw::default();
        failed.retry.failed(now, None, false);
        let waiting = Head {
            retry_waiting: failed.retry.waiting(),
            ..head(240, false)
        };
        let fast = head(144, false);
        let slow = head(60, true);
        for mut heads in [
            [waiting, fast, slow],
            [fast, waiting, slow],
            [slow, fast, waiting],
        ] {
            let clock = pacing(heads.into_iter(), true);
            assert!(clock.can_update);
            assert_eq!(clock.retry, fast.period);
            assert!(!pacing(heads.into_iter(), false).can_update);
            assert!(!failed.take(true, false));

            // A free deferred monitor can replay a scene while the fast
            // one is busy. The sleeping CRTC cannot drive a new scene.
            for output in &mut heads {
                if !output.retry_waiting {
                    output.pending = !output.pending;
                    output.deferred = !output.pending;
                }
            }
            let clock = pacing(heads.into_iter(), true);
            assert!(!clock.can_update && clock.can_resume);
            assert_eq!(clock.retry, slow.period);
        }
        // A real seat or shared transaction still restores the barrier.
        let unstable = Head {
            stable: false,
            ..waiting
        };
        assert!(!pacing([fast, slow, unstable].into_iter(), true).can_update);
        assert_eq!(
            failed.retry.next_wakeup(now),
            Some(Duration::from_millis(50))
        );
    }

    #[test]
    fn repeated_queue_failures_do_not_starve_a_fixed_sibling_or_reset_backoff_on_draw() {
        // A nominal 240 Hz CRTC rejects each submission while the 120 Hz
        // CRTC completes every sixth slot. The rejected head may come first.
        for mixed in [false, true] {
            for failed in [0, 1] {
                let start = Instant::now();
                let mut output = [Redraw::default(); 2];
                let mut pending = false;
                let mut completions = 0;
                let mut attempts = Vec::new();
                for slot in 0..=720 {
                    let now = start + Duration::from_nanos(slot * 1_000_000_000 / 720);
                    output[failed].retry.take_ready(now, None);
                    if pending && slot % 6 == 0 {
                        pending = false;
                        completions += 1;
                    }
                    let clock = pacing(
                        (0..2).map(|i| {
                            if i == failed {
                                Head {
                                    adaptive: true,
                                    retry_waiting: output[i].retry.waiting(),
                                    ..head(240, false)
                                }
                            } else {
                                head(120, pending)
                            }
                        }),
                        mixed,
                    );
                    if !clock.can_update || slot == 720 {
                        continue;
                    }
                    for (i, redraw) in output.iter_mut().enumerate() {
                        if !redraw.take(true, i != failed && pending) {
                            continue;
                        }
                        if i == failed {
                            assert_eq!(redraw.retry.retrying(), slot != 0);
                            attempts.push(slot);
                            redraw.retry.failed(now, None, false);
                            assert!(!clock.permits_primary_repaint(redraw, false, false));
                            assert!(clock.permits_primary_repaint(redraw, false, true));
                            continue;
                        }
                        assert!(!pending);
                        pending = true;
                    }
                }
                assert_eq!(attempts, [0, 36, 108, 252, 540]);
                assert_eq!(completions, 120);
                // The next attempt succeeds. A later independent failure
                // starts a new sequence at 50 ms.
                let retry = &mut output[failed].retry;
                let now = start + Duration::from_millis(1550);
                assert!(retry.take_ready(now, None));
                retry.submitted();
                assert!(!retry.retrying() && !retry.waiting());
                retry.failed(now, None, false);
                assert_eq!(retry.next_wakeup(now), Some(Duration::from_millis(50)));
            }
        }
    }

    #[test]
    fn fallback_requires_consecutive_refusals_in_the_same_output_lifetime() {
        let mut retry = RenderRetry::default();
        let now = Instant::now();
        assert!(!retry.failed(now, None, true));
        assert!(!retry.failed(now, None, false));
        assert!(!retry.failed(now, None, true));
        assert!(!retry.failed(now, Some(1), true));
        assert!(retry.failed(now, Some(1), true));
        retry.submitted();
        assert!(!retry.failed(now, Some(1), true));
        assert!(retry.take_ready(now, Some(2)));
        assert!(!retry.failed(now, Some(2), true));
    }

    #[test]
    fn a_new_lock_epoch_preempts_a_render_retry_but_cannot_spin_within_that_epoch() {
        let now = Instant::now();
        let mut retry = RenderRetry::default();
        retry.failed(now, None, false);
        assert!(retry.take_ready(now, Some(7)));
        // The empty-frame path must not acknowledge this lock epoch.
        assert!(retry.retrying());
        assert!(!retry.take_ready(now, Some(7)));
        retry.failed(now, Some(7), false);
        assert_eq!(retry.next_wakeup(now), Some(Duration::from_millis(50)));
        assert!(!retry.take_ready(now, Some(7)));
        assert!(retry.take_ready(now, Some(8)));
        assert!(retry.retrying());
        retry.failed(now, Some(8), false);
        assert!(retry.take_ready(now, None));
        assert!(retry.retrying() && !retry.waiting());
        retry.submitted();
        assert!(!retry.retrying());
    }

    #[test]
    fn pending_adaptive_heads_cannot_impose_their_nominal_rate_on_ready_outputs() {
        let vrr = Head {
            adaptive: true,
            ..head(240, true)
        };
        let ready = head(120, false);
        for pair in [[vrr, ready], [ready, vrr]] {
            let clock = pacing(pair.into_iter(), true);
            assert!(clock.can_update);
            assert_eq!(clock.retry, ready.period);
            assert!(!pacing(pair.into_iter(), false).can_update);
        }
        let unstable = Head {
            stable: false,
            ..vrr
        };
        for pair in [
            [vrr, vrr],
            [vrr, head(120, true)],
            [unstable, ready],
            [head(240, true), ready],
        ] {
            assert!(!pacing(pair.into_iter(), true).can_update);
        }
        assert!(!pacing([vrr].into_iter(), true).can_update);
        assert!(!pacing([vrr, ready, head(119, true)].into_iter(), true).can_update);
        assert!(pacing([vrr, ready, head(60, true)].into_iter(), true).can_update);
    }

    #[test]
    fn delayed_vrr_flips_coalesce_without_starving_a_fixed_monitor() {
        // The 240 Hz panel completes at 24 Hz while the other runs at 120 Hz.
        let mut adaptive = Redraw::default();
        let mut frames = Vec::new();
        for tick in 1..=120 {
            let busy = tick % 5 != 0;
            let vrr = Head {
                adaptive: true,
                deferred: adaptive.deferred,
                ..head(240, busy)
            };
            let clock = pacing([vrr, head(120, false)].into_iter(), true);
            assert!(clock.can_update);
            if adaptive.take(clock.can_update, busy) {
                frames.push(tick);
            }
        }
        assert_eq!(frames, (5..=120).step_by(5).collect::<Vec<_>>());
        assert_eq!(adaptive.resumed, 24);
        assert_eq!(adaptive.coalesced, 72);
        assert!(!adaptive.deferred);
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
