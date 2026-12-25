//! Per-output policy after plane assignment and completion accounting.
//! All counters describe this KMS output lifetime. Only IPC reads sort data.
use super::{PresentationBlocker as Blocker, PresentationPlan, Submission};
use crate::backend::api::{FlipLatencyStatus, FlipTimingStatus};
use smithay::backend::drm::FrameSubmission;
use smithay::backend::renderer::element::Id;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const CAPACITY: usize = 240;

/// Store a small copyable verdict per head. Names and wire strings are
/// materialized only for an IPC read, including for a skipped slow head.
#[derive(Clone, Copy, Debug)]
pub(super) struct Decision {
    pub(super) asked: bool,
    pub(super) blocker: Option<Blocker>,
}

impl Default for Decision {
    fn default() -> Self {
        Self {
            asked: false,
            blocker: Some(Blocker::FrameNotSubmitted),
        }
    }
}

impl Decision {
    pub(super) fn status(
        &self,
        name: &str,
        vrr: bool,
    ) -> crate::backend::api::PresentationOutputStatus {
        crate::backend::api::PresentationOutputStatus {
            output_name: name.to_owned(),
            client_asked_to_tear: self.asked,
            vrr,
            tearing: self.blocker.is_none(),
            blocker: self.blocker.map(|b| b.wire_name().into()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScanoutRecheck {
    RefreshChange,
    Recovery,
}

/// Confirmed primary-plane use, independent of the compositor's candidates.
/// Accumulate only intervals bounded by two reliable DRM observations.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Scanout {
    last: Option<Duration>,
    window: Option<u64>,
    fallback: Option<&'static str>,
    recheck: Option<ScanoutRecheck>,
    sessions: u64,
    elapsed: Duration,
}

impl Scanout {
    pub(super) fn window(&self) -> Option<u64> {
        self.window
    }

    pub(super) fn invalidate(&mut self) {
        self.window = None;
        self.last = None;
        self.fallback = None;
        self.recheck = None;
    }

    /// A refresh-only modeset can leave an idle direct client on the
    /// mandatory composited repaint. Forget all evidence across the switch.
    pub(super) fn modeset(&mut self, recheck_direct: bool) {
        let was_direct = self.window.is_some();
        self.invalidate();
        if recheck_direct && was_direct {
            self.recheck = Some(ScanoutRecheck::RefreshChange);
        }
    }

    /// Only the matching blocking modeset can pass a request on to the
    /// replacement frame. A second retirement cannot extend its lifetime.
    pub(super) fn retire_blocking(&mut self) {
        let modeset = self.recheck == Some(ScanoutRecheck::RefreshChange);
        self.invalidate();
        if modeset {
            self.recheck = Some(ScanoutRecheck::Recovery);
        }
    }

    /// A timeout in an established direct session can strand a static
    /// client on the mandatory composited recovery frame. Only recheck a
    /// replacement of the same confirmed client. If that attempt times out
    /// too, the last confirmed frame is composited and cannot arm another.
    pub(super) fn invalidate_for_recovery(&mut self, timed_out_window: Option<u64>) {
        let same_client = timed_out_window.is_some() && timed_out_window == self.window;
        self.invalidate();
        if same_client {
            self.recheck = Some(ScanoutRecheck::Recovery);
        }
    }

    /// Return whether this verified composited frame can trigger a fresh
    /// policy check. Never keep a request across an ambiguous observation.
    pub(super) fn observe(
        &mut self,
        time: Option<Duration>,
        window: Option<u64>,
        fallback: Option<&'static str>,
    ) -> bool {
        let Some(time) = time else {
            self.invalidate();
            return false;
        };
        if let Some(last) = self.last {
            let Some(interval) = time.checked_sub(last) else {
                self.invalidate();
                return false;
            };
            if self.window.is_some() {
                self.elapsed = self.elapsed.saturating_add(interval);
            }
        }
        if window.is_some() && self.window != window {
            self.sessions = self.sessions.saturating_add(1);
        }
        self.window = window;
        self.fallback = fallback.filter(|_| window.is_none());
        self.last = Some(time);
        self.recheck.take().is_some() && window.is_none()
    }

    pub(super) fn status(
        &self,
        name: &str,
        eligible: bool,
        reason: &str,
    ) -> crate::backend::api::DirectScanoutOutputStatus {
        crate::backend::api::DirectScanoutOutputStatus {
            output_name: name.to_owned(),
            eligible,
            reason: reason.into(),
            active: self.last.map(|_| self.window.is_some()),
            fallback_reason: self.fallback.map(str::to_owned),
            current_window: self.window,
            scanout_count: self.sessions,
            bypass_time_ms: self.elapsed.as_millis().min(u128::from(u64::MAX)) as u64,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ScanoutTotals {
    pub(crate) active: bool,
    pub(crate) window: Option<u64>,
    pub(crate) count: u64,
    pub(crate) bypass_ms: u64,
}

impl ScanoutTotals {
    pub(super) fn collect<'a>(outputs: impl Iterator<Item = &'a Scanout>) -> Self {
        let mut totals = Self::default();
        let mut elapsed = Duration::ZERO;
        for output in outputs {
            if let Some(window) = output.window {
                // Multiple independent fullscreen clients have no single id.
                totals.window = if !totals.active || totals.window == Some(window) {
                    Some(window)
                } else {
                    None
                };
                totals.active = true;
            }
            totals.count = totals.count.saturating_add(output.sessions);
            elapsed = elapsed.saturating_add(output.elapsed);
        }
        totals.bypass_ms = elapsed.as_millis().min(u128::from(u64::MAX)) as u64;
        totals
    }
}

#[derive(Debug)]
struct Pending {
    submission: Submission,
    queued_at: Duration,
    asynchronous: bool,
}

#[derive(Debug)]
struct Refusal {
    surface: Id,
    // EBUSY can disappear without a different client or buffer configuration.
    retry_at: Option<Instant>,
}

#[derive(Debug)]
pub(super) struct FlipTracker {
    counts: FlipTimingStatus,
    samples: VecDeque<(bool, u64)>,
    pending: Option<Pending>,
    refusal: Option<Refusal>,
    timed_out: bool,
    blocking_repaint_pending: bool,
}

impl Default for FlipTracker {
    fn default() -> Self {
        Self {
            counts: FlipTimingStatus {
                sample_capacity: CAPACITY,
                ..Default::default()
            },
            samples: VecDeque::with_capacity(CAPACITY),
            pending: None,
            refusal: None,
            timed_out: false,
            blocking_repaint_pending: false,
        }
    }
}

impl FlipTracker {
    /// Also observe commits that produced no framebuffer. A committed
    /// return to vsync ends the previous surface's refusal lifetime.
    pub(super) fn observe_hint(&mut self, hinted: Option<&Id>) {
        if self
            .refusal
            .as_ref()
            .is_some_and(|r| hinted != Some(&r.surface))
        {
            self.refusal = None;
        }
    }

    pub(super) fn modeset(&mut self) {
        self.counts.modesets = self.counts.modesets.saturating_add(1);
        self.refusal = None;
        self.timed_out = false;
        self.blocking_repaint_pending = false;
        self.samples.clear();
    }

    /// The surface id includes Wayland client identity. A popup, subsurface
    /// or other plane cannot inherit an unrelated toplevel's permission.
    pub(super) fn request(
        &mut self,
        plan: PresentationPlan,
        hinted: Option<&Id>,
        primary: Option<&Id>,
        now: Instant,
    ) -> Result<(), Blocker> {
        self.observe_hint(hinted);
        if self
            .refusal
            .as_ref()
            .and_then(|r| r.retry_at)
            .is_some_and(|at| now >= at)
        {
            self.refusal = None;
        }
        if let Some(reason) = plan.blocker {
            return Err(reason);
        }
        if self.timed_out {
            return Err(Blocker::AsyncCompletionTimeout);
        }
        if self.refusal.is_some() {
            return Err(Blocker::AsyncFlipRejected);
        }
        if hinted.is_none() || primary != hinted {
            return Err(Blocker::NoMatchingPrimary);
        }
        Ok(())
    }

    /// Record the actual result, including a synchronous retry. A successful
    /// normal queue never implies that the async preference was honored.
    pub(super) fn queued(
        &mut self,
        submission: Submission,
        queued_at: Duration,
        outcome: FrameSubmission,
        request: Result<(), Blocker>,
        hinted: Option<&Id>,
        now: Instant,
    ) -> Option<Blocker> {
        self.counts.queued += 1;
        self.pending = Some(Pending {
            submission,
            queued_at,
            asynchronous: outcome == FrameSubmission::AsyncAccepted,
        });
        match outcome {
            FrameSubmission::AsyncAccepted => {
                self.counts.async_accepted += 1;
                None
            }
            FrameSubmission::AsyncFallback(errno) => {
                self.counts.async_fallbacks += 1;
                self.counts.last_async_errno = Some(errno);
                self.refusal = hinted.map(|surface| Refusal {
                    surface: surface.clone(),
                    retry_at: (errno == libc::EBUSY).then(|| now + Duration::from_millis(250)),
                });
                Some(Blocker::AsyncFlipRejected)
            }
            FrameSubmission::Deferred => Some(Blocker::SubmissionDeferred),
            FrameSubmission::Synchronous => {
                Some(request.err().unwrap_or(Blocker::PlaneStateChanged))
            }
        }
    }

    pub(super) fn queue_failed(&mut self) {
        self.counts.queue_failures += 1;
    }

    pub(super) fn stale_event(&mut self) {
        self.counts.stale_events += 1;
    }

    /// Only the DRM compositor knows whether a blocking ioctl completed.
    /// Never retry a second unobserved commit in a loop on a broken clock.
    pub(super) fn retire_blocking(
        &mut self,
        submission: Submission,
        retire: impl FnOnce() -> bool,
    ) -> bool {
        if self.blocking_repaint_pending
            || !self
                .pending
                .as_ref()
                .is_some_and(|p| p.submission == submission && !p.asynchronous)
            || !retire()
        {
            return false;
        }
        self.pending = None;
        self.counts.unmeasured += 1;
        self.counts.blocking_repaints += 1;
        self.blocking_repaint_pending = true;
        true
    }

    pub(super) fn cancel(&mut self, watchdog: bool) {
        self.blocking_repaint_pending = false;
        if let Some(pending) = self.pending.take() {
            self.counts.cancelled += 1;
            // Keep the stale-event/feedback gate strict even on hardware that
            // timestamps async events at the previous vblank. Recover via the
            // normal barrier, then use sync until the next mode or KMS reset.
            if watchdog && pending.asynchronous {
                self.counts.async_timeouts += 1;
                self.timed_out = true;
            }
        }
        self.samples.clear();
    }

    /// Only the owner of the actual returned framebuffer supplies a verified
    /// completion here. A missing timestamp must never add a zero sample.
    pub(super) fn completed(
        &mut self,
        verified: Option<(Submission, Duration)>,
        direct: bool,
    ) -> Option<Duration> {
        let pending = self.pending.take()?;
        let Some(elapsed) = verified
            .filter(|(id, _)| *id == pending.submission)
            .and_then(|(_, time)| time.checked_sub(pending.queued_at))
        else {
            self.counts.unmeasured += 1;
            return None;
        };
        self.blocking_repaint_pending = false;
        self.counts.completed += 1;
        self.counts.async_completed += u64::from(pending.asynchronous);
        self.counts.direct_completed += u64::from(direct);
        if self.samples.len() == CAPACITY {
            self.samples.pop_front();
        }
        let us = elapsed.as_micros().min(u128::from(u64::MAX)) as u64;
        self.samples.push_back((pending.asynchronous, us));
        verified.map(|(_, time)| time)
    }

    pub(super) fn snapshot(&self) -> FlipTimingStatus {
        FlipTimingStatus {
            async_pending: self.pending.as_ref().is_some_and(|p| p.asynchronous),
            synchronous: self.quantiles(false),
            asynchronous: self.quantiles(true),
            ..self.counts.clone()
        }
    }

    fn quantiles(&self, asynchronous: bool) -> Option<FlipLatencyStatus> {
        let mut values: Vec<_> = self
            .samples
            .iter()
            .filter_map(|&(mode, us)| (mode == asynchronous).then_some(us))
            .collect();
        let samples = values.len();
        if samples == 0 {
            return None;
        }
        values.sort_unstable();
        let rank = |percent: usize| values[(samples * percent).div_ceil(100) - 1];
        Some(FlipLatencyStatus {
            samples,
            p50_us: rank(50),
            p95_us: rank(95),
            p99_us: rank(99),
            max_us: values[samples - 1],
        })
    }

    pub(super) fn watchdog_repoll(&mut self) {
        self.counts.watchdog_repolls = self.counts.watchdog_repolls.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use FrameSubmission::*;

    const ID: Submission = Submission {
        output_generation: 1,
        serial: 2,
    };
    const READY: PresentationPlan = PresentationPlan {
        vrr: true,
        blocker: None,
    };
    const START: Duration = Duration::from_secs(10);

    #[test]
    fn scanout_sessions_begin_at_verified_completion_and_do_not_bridge_uncertainty() {
        let mut a = Scanout::default();
        let mut b = Scanout::default();
        let t = |ms| Some(START + Duration::from_millis(ms));
        assert_eq!(a.status("A", true, "eligible").active, None);
        a.observe(t(0), None, Some("primary_scanout_failed"));
        assert_eq!(a.status("A", true, "eligible").active, Some(false));
        assert_eq!(
            a.status("A", true, "eligible").fallback_reason.as_deref(),
            Some("primary_scanout_failed")
        );
        a.observe(t(6), Some(1), None);
        assert!(a.status("A", true, "eligible").fallback_reason.is_none());
        a.observe(t(10), Some(1), None);
        a.observe(t(12), Some(2), None);
        b.observe(t(12), Some(3), None);
        let totals = ScanoutTotals::collect([&a, &b].into_iter());
        assert_eq!(
            totals,
            ScanoutTotals {
                active: true,
                count: 3,
                window: None,
                bypass_ms: 6
            }
        );
        b.invalidate();
        assert_eq!(ScanoutTotals::collect([&b, &a].into_iter()).window, Some(2));
        a.observe(None, Some(2), None);
        assert_eq!(a.status("A", true, "eligible").active, None);
        a.observe(t(85), Some(2), None);
        a.observe(t(90), None, None);
        let finished = a.status("A", false, "overlay");
        assert_eq!(finished.active, Some(false));
        assert_eq!(finished.bypass_time_ms, 11);
        assert_eq!(finished.scanout_count, 3);
        a.observe(t(84), None, Some("primary_scanout_failed"));
        assert_eq!(a.status("A", true, "eligible").active, None);
        assert!(a.status("A", true, "eligible").fallback_reason.is_none());
    }

    #[test]
    fn only_a_previously_direct_refresh_change_rechecks_once_after_composition() {
        for retired in [false, true] {
            for direct in [false, true] {
                for refresh_change in [false, true] {
                    let mut head = Scanout::default();
                    head.observe(Some(START), direct.then_some(5), None);
                    head.modeset(refresh_change);
                    if retired {
                        head.retire_blocking();
                    }
                    assert_eq!(head.status("A", false, "modeset").active, None);
                    assert_eq!(
                        head.observe(Some(START), None, None),
                        direct && refresh_change
                    );
                    assert!(!head.observe(Some(START), None, None));
                    head.invalidate_for_recovery(Some(5));
                    assert!(!head.observe(Some(START), None, None));
                }
            }
        }
    }

    #[test]
    fn another_modeset_timeout_or_unverified_replacement_cancels_the_recheck() {
        let mut pending = Scanout::default();
        pending.observe(Some(START), Some(5), None);
        pending.modeset(true);
        pending.retire_blocking();
        for cancel in [
            |s: &mut Scanout| s.modeset(true),
            |s: &mut Scanout| s.retire_blocking(),
            |s: &mut Scanout| s.invalidate_for_recovery(Some(5)),
            |s: &mut Scanout| {
                assert!(!s.observe(None, None, None));
            },
            |s: &mut Scanout| {
                assert!(!s.observe(Some(START), Some(5), None));
            },
        ] {
            let mut head = pending;
            cancel(&mut head);
            assert!(!head.observe(Some(START), None, None));
        }
    }

    #[test]
    fn direct_timeout_rechecks_once_after_verified_composition_without_retrying_in_a_loop() {
        let mut scanout = Scanout::default();
        let time = |ms| Some(START + Duration::from_millis(ms));
        assert!(!scanout.observe(time(0), Some(5), None));
        scanout.invalidate_for_recovery(Some(5));
        assert_eq!(scanout.status("A", false, "recovering").active, None);
        assert!(scanout.observe(time(150), None, None));
        assert_eq!(scanout.window(), None);
        assert_eq!(scanout.status("A", false, "composed").bypass_time_ms, 0);

        // A second timeout on the attempted direct frame cannot self-arm.
        scanout.invalidate_for_recovery(Some(5));
        assert!(!scanout.observe(time(300), None, None));
        assert!(!scanout.observe(time(316), None, None));

        // A new, confirmed direct session permits another recovery.
        assert!(!scanout.observe(time(332), Some(5), None));
        scanout.invalidate_for_recovery(Some(5));
        assert!(scanout.observe(time(482), None, None));
        assert!(!scanout.observe(time(498), None, None));
    }

    #[test]
    fn direct_recovery_does_not_cross_a_client_reset_or_unverified_flip() {
        for (timed_out, reset, time, replacement) in [
            (None, false, Some(START), None),
            (Some(7), false, Some(START), None),
            (Some(5), true, Some(START), None),
            (Some(5), false, None, None),
            (Some(5), false, Some(START), Some(5)),
        ] {
            let mut scanout = Scanout::default();
            scanout.observe(Some(START), Some(5), None);
            scanout.invalidate_for_recovery(timed_out);
            if reset {
                scanout.invalidate();
            }
            assert!(!scanout.observe(time, replacement, None));
            assert!(!scanout.observe(Some(START + Duration::from_millis(1)), None, None));
        }
    }

    #[test]
    fn default_and_failed_decisions_do_not_claim_async_submission() {
        let mut d = Decision::default();
        assert!(!d.status("DP-1", true).tearing);
        d.asked = true;
        d.blocker = Some(Blocker::AsyncFlipRejected);
        let row = d.status("DP-1", true);
        assert!(row.vrr && row.client_asked_to_tear && !row.tearing);
        assert_eq!(
            row.blocker.as_deref(),
            Some(Blocker::AsyncFlipRejected.wire_name())
        );
        d.blocker = None;
        assert!(d.status("DP-1", false).tearing);
    }

    #[test]
    fn an_empty_vsync_commit_ends_the_refusal_for_that_client() {
        let mut tracker = FlipTracker::default();
        let now = Instant::now();
        let id = Id::new();
        let client = Some(&id);
        tracker.queued(ID, START, AsyncFallback(libc::EINVAL), Ok(()), client, now);
        tracker.completed(Some((ID, START)), true);
        assert_eq!(
            tracker.request(READY, client, client, now),
            Err(Blocker::AsyncFlipRejected)
        );
        tracker.observe_hint(None);
        assert_eq!(tracker.request(READY, client, client, now), Ok(()));
    }

    #[test]
    fn only_a_matching_primary_can_request_async_and_the_queue_has_the_final_say() {
        let mut tracker = FlipTracker::default();
        let now = Instant::now();
        let a = Id::new();
        let b = Id::new();
        for (hint, primary) in [
            (None, None),
            (Some(&a), None),
            (Some(&a), Some(&b)),
            (None, Some(&b)),
        ] {
            assert_eq!(
                tracker.request(READY, hint, primary, now),
                Err(Blocker::NoMatchingPrimary)
            );
        }
        let blocked = PresentationPlan {
            blocker: Some(Blocker::CompositedFrameRequired),
            ..READY
        };
        let request = tracker.request(blocked, Some(&a), Some(&a), now);
        assert_eq!(request, Err(Blocker::CompositedFrameRequired));
        assert_eq!(
            tracker.queued(ID, START, Synchronous, request, Some(&a), now),
            blocked.blocker
        );
        tracker.completed(Some((ID, START + Duration::from_millis(8))), false);
        let request = tracker.request(READY, Some(&a), Some(&a), now);
        assert_eq!(request, Ok(()));
        assert_eq!(
            tracker.queued(ID, START, Synchronous, request, Some(&a), now),
            Some(Blocker::PlaneStateChanged)
        );
        tracker.completed(Some((ID, START + Duration::from_millis(4))), true);
        assert_eq!(
            tracker.queued(ID, START, Deferred, request, Some(&a), now),
            Some(Blocker::SubmissionDeferred)
        );
        tracker.completed(None, true);
        assert_eq!(tracker.snapshot().async_accepted, 0);
        assert_eq!(
            tracker.queued(ID, START, AsyncAccepted, request, Some(&a), now),
            None
        );
        assert!(tracker.snapshot().async_pending);
        assert_eq!(tracker.snapshot().async_completed, 0);
        tracker.completed(Some((ID, START + Duration::from_micros(450))), true);
        let snapshot = tracker.snapshot();
        assert_eq!(snapshot.async_accepted, 1);
        assert_eq!(snapshot.async_completed, 1);
        assert_eq!(snapshot.direct_completed, 2);
        assert!(!snapshot.async_pending);
        assert_eq!(snapshot.asynchronous.unwrap().p95_us, 450);
        assert_eq!(snapshot.synchronous.unwrap().p95_us, 8000);
    }

    #[test]
    fn rejected_flip_does_not_spin_or_disable_other_surfaces_or_outputs() {
        let mut left = FlipTracker::default();
        let mut right = FlipTracker::default();
        let now = Instant::now();
        let a = Id::new();
        let b = Id::new();
        let refusal = left.queued(
            ID,
            START,
            AsyncFallback(libc::EINVAL),
            Ok(()),
            Some(&a),
            now,
        );
        assert_eq!(refusal, Some(Blocker::AsyncFlipRejected));
        left.completed(Some((ID, START + Duration::from_millis(8))), true);
        let later = now + Duration::from_secs(60);
        assert_eq!(
            left.request(READY, Some(&a), Some(&a), later),
            Err(Blocker::AsyncFlipRejected)
        );
        assert!(right.request(READY, Some(&a), Some(&a), later).is_ok());
        assert!(left.request(READY, Some(&b), Some(&b), later).is_ok());
        let snapshot = left.snapshot();
        assert_eq!(snapshot.last_async_errno, Some(libc::EINVAL));
        assert_eq!(snapshot.async_fallbacks, 1);
        assert_eq!(snapshot.async_accepted, 0);
        assert_eq!(snapshot.synchronous.unwrap().samples, 1);
        assert!(snapshot.asynchronous.is_none());
        left.queued(ID, START, AsyncFallback(libc::EBUSY), Ok(()), Some(&a), now);
        left.completed(None, true);
        assert_eq!(
            left.request(READY, Some(&a), Some(&a), now),
            Err(Blocker::AsyncFlipRejected)
        );
        assert!(
            left.request(READY, Some(&a), Some(&a), now + Duration::from_millis(250))
                .is_ok()
        );
    }

    #[test]
    fn blocking_retirement_requires_the_same_sync_frame_and_an_ioctl_barrier() {
        let mut tracker = FlipTracker::default();
        let never = || panic!("ineligible frame reached the compositor");
        assert!(!tracker.retire_blocking(ID, never));
        tracker.queued(ID, START, AsyncAccepted, Ok(()), None, Instant::now());
        assert!(!tracker.retire_blocking(ID, never));
        assert!(tracker.snapshot().async_pending);
        tracker.cancel(true);
        tracker.queued(ID, START, Synchronous, Ok(()), None, Instant::now());
        for wrong in [
            Submission {
                serial: ID.serial + 1,
                ..ID
            },
            Submission {
                output_generation: ID.output_generation + 1,
                ..ID
            },
        ] {
            assert!(!tracker.retire_blocking(wrong, never));
        }
        // A normal vsynced NONBLOCK flip has no completed ioctl barrier.
        assert!(!tracker.retire_blocking(ID, || false));
        assert_eq!(tracker.snapshot().unmeasured, 0);
        assert_eq!(tracker.completed(Some((ID, START)), false), Some(START));
        assert_eq!(tracker.snapshot().blocking_repaints, 0);
    }

    #[test]
    fn blocking_repaint_discards_feedback_and_is_bounded_until_a_verified_flip() {
        let mut tracker = FlipTracker::default();
        let queue = |t: &mut FlipTracker, serial| {
            let id = Submission { serial, ..ID };
            t.queued(id, START, Synchronous, Ok(()), None, Instant::now());
            id
        };
        let first = queue(&mut tracker, 1);
        tracker.stale_event();
        assert!(tracker.retire_blocking(first, || true));
        assert_eq!(tracker.completed(Some((first, START)), true), None);
        let counts = tracker.snapshot();
        assert_eq!(counts.completed, 0);
        assert_eq!(counts.direct_completed, 0);
        assert!(counts.synchronous.is_none());
        assert_eq!(counts.stale_events, 1);
        assert_eq!(counts.unmeasured, 1);
        assert_eq!(counts.blocking_repaints, 1);
        let retry = queue(&mut tracker, 2);
        assert!(!tracker.retire_blocking(retry, || panic!("retry loop")));
        tracker.completed(None, false);
        let replacement = queue(&mut tracker, 3);
        assert!(!tracker.retire_blocking(replacement, || true));
        let time = START + Duration::from_micros(37);
        assert_eq!(
            tracker.completed(Some((replacement, time)), false),
            Some(time)
        );
        let later = queue(&mut tracker, 4);
        assert!(tracker.retire_blocking(later, || true));
        let counts = tracker.snapshot();
        assert_eq!(counts.blocking_repaints, 2);
        assert_eq!(counts.unmeasured, 3);
        assert_eq!(
            counts.queued,
            counts.completed + counts.unmeasured + counts.cancelled
        );
        assert_eq!(counts.synchronous.unwrap().max_us, 37);
    }

    #[test]
    fn watchdog_repoll_preserves_pending_flip_and_original_latency() {
        let mut tracker = FlipTracker::default();
        tracker.queued(ID, START, AsyncAccepted, Ok(()), None, Instant::now());
        tracker.watchdog_repoll();
        let waiting = tracker.snapshot();
        assert!(waiting.async_pending);
        assert_eq!(waiting.watchdog_repolls, 1);
        assert_eq!(waiting.cancelled, 0);
        assert_eq!(waiting.completed, 0);
        assert_eq!(waiting.async_timeouts, 0);
        tracker.completed(Some((ID, START + Duration::from_millis(7))), true);
        let done = tracker.snapshot();
        assert_eq!(done.watchdog_repolls, 1);
        assert_eq!(done.async_completed, 1);
        assert_eq!(done.asynchronous.unwrap().max_us, 7_000);
    }

    #[test]
    fn watchdog_demotes_async_until_modeset_but_dpms_is_not_a_driver_timeout() {
        let now = Instant::now();
        let a = Id::new();
        for watchdog in [true, false] {
            let mut tracker = FlipTracker::default();
            tracker.queued(ID, START, AsyncAccepted, Ok(()), Some(&a), now);
            tracker.stale_event();
            tracker.cancel(watchdog);
            tracker.completed(Some((ID, START + Duration::from_secs(1))), true);
            assert_eq!(
                tracker.request(READY, Some(&a), Some(&a), now).err(),
                watchdog.then_some(Blocker::AsyncCompletionTimeout)
            );
            tracker.modeset();
            assert!(tracker.request(READY, Some(&a), Some(&a), now).is_ok());
            let stats = tracker.snapshot();
            assert_eq!(stats.completed, 0);
            assert_eq!(stats.stale_events, 1);
            assert_eq!(stats.cancelled, 1);
            assert_eq!(stats.async_timeouts, u64::from(watchdog));
            assert!(stats.asynchronous.is_none());
        }
    }

    #[test]
    fn invalid_or_duplicate_completions_never_fabricate_latency() {
        let now = Instant::now();
        let mut tracker = FlipTracker::default();
        tracker.queue_failed();
        for verified in [
            None,
            Some((ID, START - Duration::from_nanos(1))),
            Some((Submission { serial: 8, ..ID }, START)),
            Some((
                Submission {
                    output_generation: 2,
                    ..ID
                },
                START,
            )),
        ] {
            tracker.queued(ID, START, Synchronous, Ok(()), None, now);
            tracker.completed(verified, true);
            tracker.completed(Some((ID, START)), true);
        }
        let stats = tracker.snapshot();
        assert_eq!(
            (
                stats.queued,
                stats.completed,
                stats.unmeasured,
                stats.queue_failures
            ),
            (4, 0, 4, 1)
        );
        assert_eq!(stats.direct_completed, 0);
        assert_eq!(stats.async_completed, 0);
        assert!(stats.synchronous.is_none());
        assert!(stats.asynchronous.is_none());
    }

    #[test]
    fn nearest_rank_uses_only_the_latest_window_and_is_reset_on_mode_change() {
        let mut tracker = FlipTracker::default();
        for i in 1..=CAPACITY * 2 {
            let id = Submission {
                serial: i as u64,
                ..ID
            };
            tracker.queued(id, START, Synchronous, Ok(()), None, Instant::now());
            tracker.completed(Some((id, START + Duration::from_micros(i as u64))), true);
        }
        let measured = tracker.snapshot().synchronous.unwrap();
        assert_eq!(
            measured,
            FlipLatencyStatus {
                samples: 240,
                p50_us: 360,
                p95_us: 468,
                p99_us: 478,
                max_us: 480
            }
        );
        tracker.modeset();
        let reset = tracker.snapshot();
        assert_eq!(reset.modesets, 1);
        assert_eq!(reset.completed, 480);
        assert!(reset.synchronous.is_none());
    }
}
