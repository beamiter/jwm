//! Per-CRTC VRR state. Smithay stages a value with a TEST_ONLY commit.
//! Only a matching page flip followed by a property read establishes what
//! was programmed. Changes of ownership invalidate that evidence.
use crate::backend::api::{VrrControlState, VrrControlStatus, VrrMode};

/// Connector capabilities can change while the same CRTC and panel survive.
/// Failed probes and modeset-only support do not certify a fixed-rate head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VrrProbe {
    Switchable,
    FixedRate,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct VrrCapability {
    probe: VrrProbe,
    /// Smithay's heuristic cannot supersede a real modeset fallback.
    requires_modeset: bool,
    /// Smithay retains its pending VRR bit across reset_state. A connector
    /// that just lost support may need one *disable* on its next frame.
    withdraw: bool,
}

impl VrrCapability {
    pub(super) fn new(probe: VrrProbe) -> Self {
        Self {
            probe,
            requires_modeset: false,
            withdraw: false,
        }
    }

    pub(super) fn supported(self) -> bool {
        self.probe == VrrProbe::Switchable && !self.requires_modeset
    }

    pub(super) fn fixed_rate(self) -> bool {
        self.probe == VrrProbe::FixedRate
    }

    /// A stale VRR_ENABLED bit can survive a change in connector capability
    /// (for example, if disabling the old setting failed). Keep the hardware
    /// observation intact but no longer exempt this CRTC from the fixed group.
    pub(super) fn adaptive_for_pacing(self, record: &VrrApplyRecord) -> bool {
        self.supported() && record.confirmed_adaptive()
    }

    /// Recheck a previously admitted output-management no-op. Both a lost
    /// capability and a changed policy can leave the published bit unchanged.
    pub(super) fn accepts_echo(
        self,
        expected: bool,
        observed: Option<bool>,
        confirmed_override: Option<bool>,
        keeps_mode: bool,
    ) -> bool {
        if self.fixed_rate() {
            !expected && observed != Some(true)
        } else {
            self.supported()
                && keeps_mode
                && observed == Some(expected)
                && confirmed_override == Some(expected)
        }
    }

    pub(super) fn reprobe(&mut self, probe: VrrProbe, smithay_enabled: bool) -> bool {
        if self.probe == probe {
            return false;
        }
        self.probe = probe;
        self.withdraw = !self.supported() && smithay_enabled;
        true
    }

    pub(super) fn permits(self, want: bool) -> bool {
        self.supported() || (!want && self.withdraw)
    }

    pub(super) fn attempted(&mut self, required_modeset: bool) {
        self.requires_modeset |= required_modeset;
        self.withdraw = false;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct VrrApplyRecord {
    attempt: Option<bool>,
    rejected: bool,
    applied: bool,
    /// Value to restore if the pending synchronous submission is rejected.
    change_from: Option<bool>,
    /// Smithay still holds the refused bit if testing its replacement
    /// failed. Keep this separate from a new policy change or an armed flip.
    pending_rollback: Option<bool>,
    /// VRR_ENABLED sent with the last accepted atomic request. A driver
    /// can leave a different value programmed after an HDR transition.
    submitted: bool,
    /// A color or recovery commit can reprogram this CRTC without a
    /// VRR policy change.
    crtc_readback: bool,
    /// One extra synchronous submission on a quiet desktop after a missed
    /// read. A permanently unreadable property must not drive a repaint loop.
    retry_readback: bool,
    /// Read back after a mode change, failed read or ownership change
    /// without repeatedly forcing repaints.
    verify: bool,
}

impl VrrApplyRecord {
    pub(super) fn new(applied: bool) -> Self {
        Self {
            applied,
            submitted: applied,
            verify: true,
            ..Self::default()
        }
    }

    /// Keep the last observation while an otherwise lit CRTC skips a
    /// frame. A dark output or untrusted device cannot drive the HUD.
    pub(super) fn observed(
        &self,
        session_active: bool,
        presenting: bool,
        reliable: bool,
    ) -> Option<bool> {
        (session_active && presenting && reliable).then_some(self.applied)
    }

    /// Only a confirmed "off" can justify a fixed wp_presentation period.
    pub(super) fn confirmed_fixed(&self) -> bool {
        !self.applied && !self.verify
    }

    /// A nominal refresh period is not a deadline on an adaptive head.
    pub(super) fn confirmed_adaptive(&self) -> bool {
        self.applied && !self.verify
    }

    pub(super) fn needs_frame(&self) -> bool {
        self.change_from.is_some() || self.retry_readback
    }

    /// A cached bit that differs from the last observation may change
    /// the CRTC on a natural flip. Do not schedule a frame for it.
    pub(super) fn requires_sync_submission(&self) -> bool {
        self.needs_frame() || self.pending_rollback.is_some() || self.submitted != self.applied
    }

    /// An output-management echo can only preserve an explicit override
    /// already observed on this CRTC, never freeze an automatic decision.
    pub(super) fn confirmed_override(
        &self,
        requested: Option<bool>,
        supported: bool,
        active: bool,
    ) -> Option<bool> {
        requested.filter(|&value| {
            self.applied == value
                && self.control_status(requested, supported, active).state
                    == VrrControlState::Confirmed
        })
    }

    /// The render loop owns the DRM transaction. A new policy can arrive
    /// while the previous frame is queued, so never discard its readback.
    pub(super) fn request(
        &mut self,
        current: &mut Option<bool>,
        mode: VrrMode,
        supported: bool,
    ) -> Result<(), &'static str> {
        let requested = mode.override_enabled();
        // A driver can withdraw control after a failed non-modeset test.
        // Still let the user remove an override carried into that state.
        if !supported && (requested.is_some() || current.is_none()) {
            return Err("VRR is unsupported on this output, or cannot change without a modeset");
        }
        // Reissuing a command can also recover an exhausted readback retry
        // without another TEST_ONLY submission for the same staged value.
        if supported && self.verify && self.change_from.is_none() {
            self.retry_readback = true;
        }
        let mismatch = !self.verify && self.attempt.is_some_and(|want| want != self.applied);
        if requested != *current || self.rejected || mismatch {
            self.attempt = None;
            self.rejected = false;
            self.pending_rollback = None;
            *current = requested;
        }
        Ok(())
    }

    pub(super) fn control_status(
        &self,
        requested: Option<bool>,
        supported: bool,
        active: bool,
    ) -> VrrControlStatus {
        let state = if !supported {
            VrrControlState::Unsupported
        } else if !active {
            VrrControlState::Inactive
        } else if self.attempt.is_none() {
            VrrControlState::AwaitingFrame
        } else if self.rejected {
            VrrControlState::Rejected
        } else if self.change_from.is_some() {
            VrrControlState::AwaitingFlip
        } else if self.verify {
            VrrControlState::AwaitingReadback
        } else if self.attempt == Some(self.applied) {
            VrrControlState::Confirmed
        } else {
            VrrControlState::Mismatch
        };
        VrrControlStatus {
            mode: VrrMode::from_override(requested),
            target_enabled: self.attempt,
            state,
        }
    }

    pub(super) fn should_attempt(&self, want: bool) -> bool {
        self.attempt != Some(want)
    }

    /// On success, pass the value Smithay held immediately before use_vrr.
    /// A previous flip may have succeeded without a readable property. In
    /// that case reverting to the last *observed* value is a real change.
    pub(super) fn record(&mut self, want: bool, staged_from: Option<bool>) {
        self.attempt = Some(want);
        self.rejected = staged_from.is_none();
        if let Some(previous) = staged_from {
            self.pending_rollback = None;
            // A completed read outranks a disagreeing cache. If the last
            // read was missed and this reverses the pending bit, restore
            // the previous bit on rejection without reporting it as seen.
            let rollback = if self.verify && previous != want {
                previous
            } else {
                self.applied
            };
            self.change_from = (previous != want || self.applied != want).then_some(rollback);
            self.verify |= self.change_from.is_some();
            self.retry_readback &= self.change_from.is_none();
        }
    }

    /// The same connector can accept a previously rejected request in a
    /// different mode. Recheck after the first real commit in that mode.
    pub(super) fn new_mode(&mut self) {
        self.attempt = None;
        self.rejected = false;
        self.pending_rollback = None;
        self.verify = true;
    }

    /// Roll back only on a definitive refusal. A busy CRTC or lost DRM
    /// master says nothing about driver support. Latch each refusal until
    /// a new policy or explicit retry permits another attempt.
    pub(super) fn queue_rejected(&mut self, definitive: bool) -> Option<bool> {
        if !definitive {
            return None;
        }
        // A plain flip can be the first request to reassert the cached
        // VRR bit after an HDR commit changed the hardware value. Retry
        // with that verified readback before downgrading PRIME storage.
        let previous = self.change_from.take().or_else(|| {
            (!self.verify
                && !self.rejected
                && self.attempt == Some(self.submitted)
                && self.submitted != self.applied)
                .then_some(self.applied)
        })?;
        self.verify = true;
        self.rejected = true;
        Some(previous)
    }

    /// A failed TEST_ONLY restore leaves the next submission ambiguous.
    /// Only the output's existing retry deadline may retry the restore.
    pub(super) fn pending_rollback(&self) -> Option<bool> {
        self.pending_rollback
    }

    pub(super) fn rollback_staged(&mut self, previous: bool, staged: bool) {
        self.pending_rollback = (!staged).then_some(previous);
    }

    /// Even an ordinary atomic page flip reasserts Smithay's cached VRR bit.
    /// After a mismatch, the next accepted request may change VRR again.
    /// Sample the cache on transitions only. Once the readback agrees, the
    /// steady-state path needs neither a compositor lock nor a DRM query.
    pub(super) fn committed(&mut self, reprogrammed: bool, cached: impl FnOnce() -> bool) {
        self.crtc_readback |= reprogrammed;
        self.verify |= reprogrammed;
        if self.verify || self.submitted != self.applied {
            self.submitted = cached();
            self.verify |= self.submitted != self.applied;
        }
        // A blocked rollback must not hold up an otherwise valid frame.
        // The driver may have accepted the original target on this retry.
        // In that case, defer the verdict to the matching flip's readback.
        if self.pending_rollback.take().is_some() && self.attempt == Some(self.submitted) {
            self.rejected = false;
            self.verify = true;
        }
    }

    /// Only a missed read on a real change warrants an extra frame. Further
    /// misses wait for natural flips. Steady-state frames avoid the ioctl.
    pub(super) fn presented(&mut self, matched: bool, read: impl FnOnce() -> Option<bool>) {
        if !matched || !self.verify {
            return;
        }
        let changed = self.change_from.take().is_some();
        let reprogrammed = std::mem::take(&mut self.crtc_readback);
        self.retry_readback = false;
        if let Some(value) = read() {
            self.applied = value;
            self.verify = false;
        } else {
            self.retry_readback = changed || reprogrammed;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stale_enabled_bit_after_a_failed_withdrawal_cannot_split_fixed_heads() {
        let mut record = VrrApplyRecord::new(true);
        let mut capability = VrrCapability::new(VrrProbe::Switchable);
        assert!(!capability.adaptive_for_pacing(&record));
        record.presented(true, || Some(true));
        assert!(capability.adaptive_for_pacing(&record));
        for probe in [VrrProbe::FixedRate, VrrProbe::Unknown] {
            assert!(capability.reprobe(probe, true));
            record.new_mode();
            record.record(false, None);
            record.presented(true, || Some(true));
            assert_eq!(record.observed(true, true, true), Some(true));
            assert!(!capability.adaptive_for_pacing(&record));
        }
    }

    #[test]
    fn output_management_rechecks_capability_even_when_the_published_bit_did_not_change() {
        let mut capability = VrrCapability::new(VrrProbe::FixedRate);
        assert!(capability.accepts_echo(false, Some(false), None, false));
        assert!(capability.accepts_echo(false, None, None, true));
        assert!(!capability.accepts_echo(false, Some(true), None, true));
        assert!(!capability.accepts_echo(true, Some(true), Some(true), true));
        capability.reprobe(VrrProbe::Unknown, false);
        assert!(!capability.accepts_echo(false, Some(false), None, true));
        capability.reprobe(VrrProbe::Switchable, false);
        assert!(!capability.accepts_echo(false, Some(false), None, true));
        for value in [false, true] {
            assert!(capability.accepts_echo(value, Some(value), Some(value), true));
            assert!(!capability.accepts_echo(value, Some(value), Some(value), false));
            assert!(!capability.accepts_echo(value, None, Some(value), true));
            assert!(!capability.accepts_echo(value, Some(!value), Some(value), true));
        }
    }

    #[test]
    fn losing_support_only_allows_withdrawing_smithays_retained_vrr_bit() {
        for probe in [VrrProbe::FixedRate, VrrProbe::Unknown] {
            for cached in [false, true] {
                let mut cap = VrrCapability::new(VrrProbe::Switchable);
                assert!(cap.reprobe(probe, cached));
                assert_eq!(cap.fixed_rate(), probe == VrrProbe::FixedRate);
                assert!(!cap.supported());
                assert!(!cap.permits(true));
                assert_eq!(cap.permits(false), cached);
                cap.attempted(false);
                assert!(!cap.permits(false));
                assert!(!cap.reprobe(probe, cached));
                assert!(!cap.permits(false));
                assert!(cap.reprobe(VrrProbe::Switchable, false));
                assert!(cap.permits(true));
                assert!(cap.permits(false));
            }
        }
    }

    #[test]
    fn a_new_connector_probe_cannot_undo_a_real_modeset_verdict() {
        let mut cap = VrrCapability::new(VrrProbe::Switchable);
        cap.attempted(true);
        assert!(!cap.reprobe(VrrProbe::Switchable, false));
        assert!(!cap.permits(true));
        assert!(cap.reprobe(VrrProbe::Unknown, false));
        assert!(cap.reprobe(VrrProbe::Switchable, false));
        assert!(!cap.permits(true));
        assert!(!cap.fixed_rate());
    }

    #[test]
    fn vrr_only_counts_lit_outputs_owned_by_the_session() {
        let status = VrrApplyRecord::new(true);
        assert_eq!(status.observed(true, true, true), Some(true));
        assert_eq!(status.observed(false, true, true), None);
        assert_eq!(status.observed(true, false, true), None);
        assert_eq!(status.observed(true, true, false), None);
        let fixed = VrrApplyRecord::new(false);
        for presenting in [true, false] {
            let statuses = [
                fixed.observed(true, true, true).unwrap_or(false),
                status.observed(true, presenting, true).unwrap_or(false),
            ];
            assert_eq!(statuses.into_iter().any(|active| active), presenting);
        }
    }

    #[test]
    fn override_and_clear_while_flipping_keep_each_observation_on_its_frame() {
        use VrrControlState::*;
        let mut vrr = VrrApplyRecord::default();
        let mut requested = None;
        vrr.request(&mut requested, VrrMode::On, true).unwrap();
        let status = vrr.control_status(requested, true, true);
        assert_eq!(status.mode, VrrMode::On);
        assert_eq!(status.state, AwaitingFrame);
        assert_eq!(status.target_enabled, None);
        vrr.record(true, Some(false));
        assert_eq!(
            vrr.control_status(requested, true, true).state,
            AwaitingFlip
        );
        assert_eq!(vrr.control_status(requested, true, false).state, Inactive);
        vrr.request(&mut requested, VrrMode::Auto, true).unwrap();
        assert_eq!(requested, None);
        vrr.presented(false, || panic!("stale completion"));
        assert!(!vrr.applied);
        vrr.presented(true, || Some(true));
        assert!(vrr.applied);
        let status = vrr.control_status(requested, true, true);
        assert_eq!(status.mode, VrrMode::Auto);
        assert_eq!(status.state, AwaitingFrame);
        assert!(vrr.should_attempt(false));
        vrr.record(false, Some(true));
        vrr.presented(true, || None);
        assert!(vrr.applied);
        assert_eq!(
            vrr.control_status(requested, true, true).state,
            AwaitingReadback
        );
        vrr.presented(true, || Some(false));
        assert_eq!(vrr.control_status(requested, true, true).state, Confirmed);
        assert!(!vrr.applied);
    }

    #[test]
    fn explicit_retry_rearms_rejections_and_mismatches_but_preserves_inflight_work() {
        use VrrControlState::*;
        let mut vrr = VrrApplyRecord::new(true);
        let mut requested = None;
        let retry = |vrr: &mut VrrApplyRecord, requested: &mut Option<bool>| {
            vrr.request(requested, VrrMode::Off, true).unwrap();
            assert_eq!(*requested, Some(false));
            assert!(vrr.should_attempt(false));
        };
        retry(&mut vrr, &mut requested);
        vrr.record(false, None);
        assert!(!vrr.should_attempt(false));
        assert_eq!(vrr.control_status(requested, true, true).state, Rejected);
        retry(&mut vrr, &mut requested);
        vrr.record(false, Some(true));
        assert_eq!(vrr.queue_rejected(true), Some(true));
        assert_eq!(vrr.control_status(requested, true, true).state, Rejected);
        retry(&mut vrr, &mut requested);
        vrr.record(false, Some(true));
        vrr.request(&mut requested, VrrMode::Off, true).unwrap();
        assert!(!vrr.should_attempt(false));
        vrr.presented(true, || Some(true));
        assert_eq!(vrr.control_status(requested, true, true).state, Mismatch);
        retry(&mut vrr, &mut requested);
        vrr.record(false, Some(true));
        vrr.presented(true, || Some(false));
        assert_eq!(vrr.control_status(requested, true, true).state, Confirmed);
        vrr.request(&mut requested, VrrMode::Off, true).unwrap();
        assert!(!vrr.should_attempt(false));
    }

    #[test]
    fn withdrawn_vrr_support_allows_only_removing_an_existing_override() {
        let mut vrr = VrrApplyRecord::new(false);
        let mut requested = None;
        for mode in [VrrMode::Off, VrrMode::On, VrrMode::Auto] {
            assert!(vrr.request(&mut requested, mode, false).is_err());
            assert_eq!(requested, None);
        }
        vrr.request(&mut requested, VrrMode::On, true).unwrap();
        vrr.record(true, None);
        assert!(vrr.request(&mut requested, VrrMode::Off, false).is_err());
        assert_eq!(requested, Some(true));
        assert_eq!(
            vrr.control_status(requested, false, true).state,
            VrrControlState::Unsupported
        );
        vrr.request(&mut requested, VrrMode::Auto, false).unwrap();
        assert_eq!(requested, None);
        assert_eq!(vrr.observed(true, true, true), Some(false));
    }

    #[test]
    fn vrr_staging_and_stale_completions_never_announce_a_change() {
        for original in [false, true] {
            let mut status = VrrApplyRecord::new(original);
            status.record(!original, Some(original));
            assert_eq!(status.applied, original);
            assert!(status.needs_frame());
            status.presented(false, || panic!("stale, canceled or mismatched frame"));
            assert_eq!(status.applied, original);
            assert!(status.needs_frame());
            status.presented(true, || Some(!original));
            assert_eq!(status.applied, !original);
            assert!(!status.needs_frame());
            status.presented(true, || panic!("no property query per frame"));
        }
    }

    #[test]
    fn color_commit_rechecks_vrr_even_when_the_override_stays_the_same() {
        for active in [false, true] {
            let mut vrr = VrrApplyRecord::new(active);
            vrr.record(active, Some(active));
            vrr.presented(true, || Some(active));
            assert_eq!(
                vrr.confirmed_override(Some(active), true, true),
                Some(active)
            );
            vrr.committed(true, || active);
            assert_eq!(vrr.confirmed_override(Some(active), true, true), None);
            assert!(!vrr.confirmed_adaptive() && !vrr.confirmed_fixed());
            assert!(!vrr.needs_frame() && !vrr.should_attempt(active));
            assert_eq!(vrr.queue_rejected(true), None);
            vrr.presented(false, || panic!("stale color frame"));
            vrr.presented(true, || Some(!active));
            assert_eq!(vrr.observed(true, true, true), Some(!active));
            assert_eq!(
                vrr.control_status(Some(active), true, true).state,
                VrrControlState::Mismatch
            );
            vrr.presented(true, || panic!("steady state"));

            // An explicit retry can be rejected with Smithay still caching
            // the target. Restore the post-color readback in that case.
            let mut policy = Some(active);
            let mode = VrrMode::from_override(policy);
            vrr.request(&mut policy, mode, true).unwrap();
            assert!(vrr.should_attempt(active));
            vrr.record(active, Some(active));
            assert_eq!(vrr.queue_rejected(true), Some(!active));
            vrr.presented(true, || Some(!active));
            assert_eq!(
                vrr.control_status(policy, true, true).state,
                VrrControlState::Rejected
            );
            assert_eq!(vrr.observed(true, true, true), Some(!active));
        }
    }

    #[test]
    fn ordinary_flips_reassert_the_cached_bit_after_an_hdr_mismatch() {
        let cap = VrrCapability::new(VrrProbe::Switchable);
        for target in [false, true] {
            let mut vrr = VrrApplyRecord::new(target);
            vrr.record(target, Some(target));
            vrr.committed(true, || target);
            vrr.presented(true, || Some(!target));
            assert_eq!(cap.adaptive_for_pacing(&vrr), !target);
            assert_eq!(vrr.confirmed_fixed(), target);
            assert!(!vrr.needs_frame());

            // A busy queue leaves the last observation intact.
            assert_eq!(vrr.queue_rejected(false), None);
            assert_eq!(vrr.confirmed_fixed(), target);
            for read in [None, Some(!target), Some(target)] {
                vrr.committed(false, || target);
                assert!(!cap.adaptive_for_pacing(&vrr) && !vrr.confirmed_fixed());
                vrr.presented(false, || panic!("stale flip"));
                vrr.presented(true, || read);
                assert!(!vrr.needs_frame(), "no repaint loop on a mismatch");
            }
            assert_eq!(cap.adaptive_for_pacing(&vrr), target);
            assert_eq!(vrr.confirmed_fixed(), !target);
            assert_eq!(
                vrr.confirmed_override(Some(target), true, true),
                Some(target)
            );
            vrr.committed(false, || panic!("steady-state cache lookup"));
            vrr.presented(true, || panic!("steady-state property query"));
        }
    }

    #[test]
    fn rejected_cached_vrr_reassertion_rolls_back_once_then_allows_an_explicit_retry() {
        for target in [false, true] {
            let mut policy = Some(target);
            let mut vrr = VrrApplyRecord::new(target);
            vrr.record(target, Some(target));
            vrr.committed(true, || target);
            vrr.presented(true, || Some(!target));

            // This ordinary flip reuses the cached bit without a new use_vrr call.
            assert!(vrr.requires_sync_submission());
            assert!(!vrr.needs_frame());
            let mismatch = vrr;
            assert_eq!(vrr.queue_rejected(false), None, "busy CRTC");
            assert_eq!(vrr, mismatch);
            assert_eq!(vrr.queue_rejected(true), Some(!target));
            assert_eq!(vrr.queue_rejected(true), None);
            assert!(!vrr.should_attempt(target));
            assert_eq!(vrr.observed(true, true, true), Some(!target));

            // Staging the rollback cannot confirm the replacement's period.
            vrr.committed(false, || !target);
            vrr.presented(false, || panic!("stale rollback flip"));
            assert!(!vrr.confirmed_fixed() && !vrr.confirmed_adaptive());
            vrr.presented(true, || Some(!target));
            assert_eq!(vrr.confirmed_fixed(), target);
            assert_eq!(vrr.confirmed_adaptive(), !target);
            assert_eq!(
                vrr.control_status(policy, true, true).state,
                VrrControlState::Rejected
            );
            assert!(!vrr.requires_sync_submission() && !vrr.should_attempt(target));

            let mode = VrrMode::from_override(policy);
            vrr.request(&mut policy, mode, true).unwrap();
            assert!(vrr.should_attempt(target));
            vrr.record(target, Some(!target));
            vrr.committed(false, || target);
            assert_eq!(vrr.confirmed_override(policy, true, true), None);
            vrr.presented(true, || Some(target));
            assert_eq!(vrr.confirmed_override(policy, true, true), policy);
            assert!(!vrr.needs_frame());
        }
    }

    #[test]
    fn blocked_rollback_stays_local_until_the_replacement_is_staged() {
        for target in [false, true] {
            for reassert in [false, true] {
                let mut vrr = VrrApplyRecord::new(!target);
                vrr.record(target, Some(!target));
                if reassert {
                    vrr.committed(true, || target);
                    vrr.presented(true, || Some(!target));
                }
                assert_eq!(vrr.queue_rejected(true), Some(!target));
                vrr.rollback_staged(!target, false);
                for definitive in [false, true, true] {
                    // No immediate retest or self-scheduled frame. An actual
                    // retry can still deliver the scene synchronously.
                    assert_eq!(vrr.queue_rejected(definitive), None);
                    assert_eq!(vrr.pending_rollback(), Some(!target));
                    assert!(vrr.requires_sync_submission());
                    assert!(!vrr.needs_frame() && !vrr.should_attempt(target));
                }
                vrr.rollback_staged(!target, true);
                assert_eq!(vrr.pending_rollback(), None);
                assert!(!vrr.confirmed_fixed() && !vrr.confirmed_adaptive());
                vrr.committed(false, || !target);
                vrr.presented(true, || Some(!target));
                assert_eq!(vrr.confirmed_fixed(), target);
                assert_eq!(vrr.confirmed_adaptive(), !target);
                assert_eq!(
                    vrr.control_status(Some(target), true, true).state,
                    VrrControlState::Rejected
                );
            }
        }
    }

    #[test]
    fn accepted_original_value_after_blocked_rollback_needs_a_matching_readback() {
        for observed in [false, true] {
            let mut vrr = VrrApplyRecord::new(false);
            vrr.record(true, Some(false));
            assert_eq!(vrr.queue_rejected(true), Some(false));
            vrr.rollback_staged(false, false);
            vrr.committed(false, || true);
            assert_eq!(vrr.pending_rollback(), None);
            vrr.presented(false, || panic!("stale replacement"));
            assert_eq!(
                vrr.control_status(Some(true), true, true).state,
                VrrControlState::AwaitingReadback
            );
            vrr.presented(true, || Some(observed));
            assert_eq!(
                vrr.control_status(Some(true), true, true).state,
                if observed {
                    VrrControlState::Confirmed
                } else {
                    VrrControlState::Mismatch
                }
            );
        }
    }

    #[test]
    fn a_new_mode_or_explicit_policy_supersedes_a_blocked_rollback() {
        let mut vrr = VrrApplyRecord::new(false);
        vrr.record(true, Some(false));
        assert_eq!(vrr.queue_rejected(true), Some(false));
        vrr.rollback_staged(false, false);
        for mode in [VrrMode::Auto, VrrMode::On, VrrMode::Off] {
            let mut next = vrr;
            let mut requested = Some(true);
            next.request(&mut requested, mode, true).unwrap();
            assert_eq!(next.pending_rollback(), None);
            assert!(next.should_attempt(true) && next.should_attempt(false));
        }
        vrr.new_mode();
        assert_eq!(vrr.pending_rollback(), None);
        assert!(vrr.should_attempt(true));
    }

    #[test]
    fn a_queue_error_without_a_verified_cache_mismatch_does_not_reject_vrr() {
        for target in [false, true] {
            let mut vrr = VrrApplyRecord::new(target);
            vrr.record(target, Some(target));
            vrr.committed(false, || target);
            vrr.presented(true, || Some(target));
            let confirmed = vrr;
            assert_eq!(vrr.queue_rejected(true), None);
            assert_eq!(vrr, confirmed);

            vrr.committed(true, || target);
            vrr.presented(true, || Some(!target));
            vrr.new_mode();
            let unverified = vrr;
            assert_eq!(vrr.queue_rejected(true), None);
            assert_eq!(vrr, unverified);
        }
    }

    #[test]
    fn recovery_barrier_waits_for_the_replacement_flip_and_bounds_readback_retries() {
        let mut vrr = VrrApplyRecord::new(true);
        vrr.record(true, Some(true));
        vrr.presented(true, || Some(true));
        assert!(vrr.confirmed_adaptive());
        vrr.committed(true, || true);
        assert_eq!(vrr.confirmed_override(Some(true), true, true), None);
        vrr.presented(false, || panic!("canceled frame"));
        for retry in [true, false, false] {
            vrr.committed(false, || true);
            vrr.presented(true, || None);
            assert!(!vrr.confirmed_adaptive());
            assert_eq!(vrr.needs_frame(), retry);
        }
        vrr.committed(false, || true);
        vrr.presented(true, || Some(false));
        assert!(vrr.confirmed_fixed());
    }

    #[test]
    fn color_readback_miss_keeps_the_last_observation_and_retries_only_once() {
        for toggle in [false, true] {
            let mut vrr = VrrApplyRecord::new(true);
            vrr.record(true, Some(true));
            vrr.presented(true, || Some(true));
            if toggle {
                vrr.record(false, Some(true));
            }
            vrr.committed(true, || !toggle);
            vrr.presented(true, || None);
            assert!(vrr.needs_frame());
            assert_eq!(vrr.observed(true, true, true), Some(true));
            assert_eq!(
                vrr.control_status(Some(!toggle), true, true).state,
                VrrControlState::AwaitingReadback
            );
            vrr.presented(true, || None);
            assert!(!vrr.needs_frame());
            assert!(!vrr.confirmed_adaptive() && !vrr.confirmed_fixed());
            vrr.presented(true, || Some(!toggle));
            assert_eq!(vrr.confirmed_adaptive(), !toggle);
            assert_eq!(vrr.confirmed_fixed(), toggle);
        }
    }

    #[test]
    fn vrr_test_success_does_not_override_real_driver_refusal() {
        let mut status = VrrApplyRecord::default();
        status.record(true, Some(false));
        assert_eq!(status.queue_rejected(false), None, "transient failure");
        assert!(status.needs_frame());
        assert_eq!(status.queue_rejected(true), Some(false));
        assert!(!status.needs_frame());
        assert!(!status.should_attempt(true));
        assert_eq!(status.queue_rejected(true), None, "one rollback only");
        status.presented(true, || Some(false));
        assert!(!status.applied);
        status.new_mode();
        assert!(status.should_attempt(true));
    }

    #[test]
    fn vrr_change_on_one_output_never_promotes_another() {
        let mut fast = VrrApplyRecord::new(false);
        let mut slow = VrrApplyRecord::new(true);
        fast.record(true, Some(false));
        slow.record(false, Some(true));
        fast.presented(true, || Some(true));
        assert!(fast.applied);
        assert!(slow.applied && slow.needs_frame());
        slow.presented(true, || None);
        assert!(slow.applied && slow.needs_frame());
        slow.presented(true, || Some(false));
        assert!(!slow.applied && fast.applied);
    }

    #[test]
    fn vrr_readback_wins_on_resume_even_if_smithay_cached_the_same_value() {
        let mut status = VrrApplyRecord::new(false);
        status.record(false, Some(false));
        assert!(!status.needs_frame());
        status.presented(true, || Some(true));
        assert!(status.applied);
        status = VrrApplyRecord::new(false);
        assert!(!status.applied && status.should_attempt(false));
        status.record(false, Some(false));
        status.presented(true, || Some(false));
        assert!(!status.applied);
    }

    #[test]
    fn one_synchronous_retry_after_missed_readback_then_wait_for_a_flip_or_request() {
        for old in [true, false] {
            let mut vrr = VrrApplyRecord::new(old);
            vrr.presented(true, || Some(old));
            assert_eq!(vrr.confirmed_adaptive(), old);
            assert_eq!(vrr.confirmed_fixed(), !old);
            let mut requested = Some(!old);
            vrr.record(!old, Some(old));
            vrr.presented(true, || None);
            assert!(vrr.needs_frame());
            assert!(!vrr.confirmed_adaptive() && !vrr.confirmed_fixed());
            assert_eq!(
                vrr.control_status(requested, true, true).state,
                VrrControlState::AwaitingReadback
            );
            vrr.presented(false, || panic!("other output or stale frame"));
            assert!(vrr.needs_frame());
            for _ in 0..3 {
                vrr.presented(true, || None);
                assert!(!vrr.needs_frame());
                assert_eq!(vrr.applied, old);
            }
            let mode = VrrMode::from_override(requested);
            vrr.request(&mut requested, mode, true).unwrap();
            assert!(!vrr.should_attempt(!old));
            assert!(vrr.needs_frame());
            vrr.presented(true, || Some(!old));
            assert!(!vrr.needs_frame());
            assert_eq!(vrr.confirmed_adaptive(), !old);
            assert_eq!(vrr.confirmed_fixed(), old);
        }
    }

    #[test]
    fn reversing_an_unobserved_flip_requires_a_commit_and_preserves_the_rollback_value() {
        for old in [true, false] {
            for read in [None, Some(old)] {
                let mut vrr = VrrApplyRecord::new(old);
                vrr.record(!old, Some(old));
                vrr.presented(true, || read);
                assert_eq!(vrr.applied, old);
                vrr.record(old, Some(!old));
                assert!(vrr.needs_frame());
                assert_eq!(
                    vrr.control_status(Some(old), true, true).state,
                    VrrControlState::AwaitingFlip
                );
                let mut rejected = vrr;
                assert_eq!(rejected.queue_rejected(true), Some(read.unwrap_or(!old)));
                assert_eq!(rejected.applied, old);
                assert_eq!(rejected.queue_rejected(true), None);
                assert!(!rejected.needs_frame());
                vrr.presented(true, || Some(old));
                assert_eq!(
                    vrr.control_status(Some(old), true, true).state,
                    VrrControlState::Confirmed
                );
                assert!(!vrr.needs_frame());
            }
        }
    }

    #[test]
    fn only_confirmed_active_overrides_can_be_echoed() {
        for value in [true, false] {
            let mut vrr = VrrApplyRecord::new(!value);
            let mut policy = Some(value);
            let echo = |vrr: &VrrApplyRecord| vrr.confirmed_override(Some(value), true, true);
            assert_eq!(echo(&vrr), None);
            vrr.record(value, Some(!value));
            assert_eq!(echo(&vrr), None);
            vrr.presented(true, || None);
            assert_eq!(echo(&vrr), None);
            vrr.presented(true, || Some(value));
            assert_eq!(echo(&vrr), Some(value));
            assert_eq!(vrr.confirmed_override(None, true, true), None);
            assert_eq!(vrr.confirmed_override(policy, true, false), None);
            assert_eq!(vrr.confirmed_override(policy, false, true), None);
            vrr.request(&mut policy, VrrMode::Auto, true).unwrap();
            assert_eq!(echo(&vrr), None);
        }
    }
}
