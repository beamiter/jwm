//! Per-CRTC VRR state. Smithay stages a value with a TEST_ONLY commit.
//! Only a matching page flip followed by a property read establishes what
//! was programmed. Changes of ownership invalidate that evidence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct VrrApplyRecord {
    attempt: Option<bool>,
    applied: bool,
    /// A real framebuffer is still needed, even on a static desktop.
    pub(super) changing: bool,
    /// Read back after a mode change, failed read or ownership change
    /// without repeatedly forcing repaints.
    verify: bool,
}

impl VrrApplyRecord {
    pub(super) fn new(applied: bool) -> Self {
        Self {
            applied,
            verify: true,
            ..Self::default()
        }
    }

    /// Keep the last observation while an otherwise lit CRTC skips a
    /// frame. A dark output or untrusted device cannot drive the HUD.
    pub(super) fn active(&self, session_active: bool, presenting: bool, reliable: bool) -> bool {
        self.applied && session_active && presenting && reliable
    }

    pub(super) fn should_attempt(&self, want: bool) -> bool {
        self.attempt != Some(want)
    }

    pub(super) fn record(&mut self, want: bool, staged: bool) {
        self.attempt = Some(want);
        if staged {
            self.changing = want != self.applied;
            self.verify |= self.changing;
        }
    }

    /// The same connector can accept a previously rejected request in a
    /// different mode. Recheck after the first real commit in that mode.
    pub(super) fn new_mode(&mut self) {
        self.attempt = None;
        self.verify = true;
    }

    /// Only roll back a definitive rejection of a staged change. A busy
    /// CRTC or lost DRM master says nothing about driver support. Keep the
    /// failed attempt latched so the next identical frame does not retry it.
    pub(super) fn queue_rejected(&mut self, definitive: bool) -> Option<bool> {
        if !definitive || !self.changing {
            return None;
        }
        self.changing = false;
        Some(self.applied)
    }

    /// A missing read retains the last observation and retries on the next
    /// natural flip. Steady-state frames never need a property ioctl.
    pub(super) fn presented(&mut self, matched: bool, read: impl FnOnce() -> Option<bool>) {
        if !matched || !self.verify {
            return;
        }
        self.changing = false;
        if let Some(value) = read() {
            self.applied = value;
            self.verify = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vrr_only_counts_lit_outputs_owned_by_the_session() {
        let status = VrrApplyRecord::new(true);
        assert!(status.active(true, true, true));
        assert!(!status.active(false, true, true));
        assert!(!status.active(true, false, true));
        assert!(!status.active(true, true, false));
        let fixed = VrrApplyRecord::new(false);
        for presenting in [true, false] {
            let statuses = [
                fixed.active(true, true, true),
                status.active(true, presenting, true),
            ];
            assert_eq!(statuses.into_iter().any(|active| active), presenting);
        }
    }

    #[test]
    fn vrr_staging_and_stale_completions_never_announce_a_change() {
        for original in [false, true] {
            let mut status = VrrApplyRecord::new(original);
            status.record(!original, true);
            assert_eq!(status.applied, original);
            assert!(status.changing);
            status.presented(false, || panic!("stale, canceled or mismatched frame"));
            assert_eq!(status.applied, original);
            assert!(status.changing);
            status.presented(true, || Some(!original));
            assert_eq!(status.applied, !original);
            assert!(!status.changing);
            status.presented(true, || panic!("no property query per frame"));
        }
    }

    #[test]
    fn vrr_test_success_does_not_override_real_driver_refusal() {
        let mut status = VrrApplyRecord::default();
        status.record(true, true);
        assert_eq!(status.queue_rejected(false), None, "transient failure");
        assert!(status.changing);
        assert_eq!(status.queue_rejected(true), Some(false));
        assert!(!status.changing);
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
        fast.record(true, true);
        slow.record(false, true);
        fast.presented(true, || Some(true));
        assert!(fast.applied);
        assert!(slow.applied && slow.changing);
        slow.presented(true, || None);
        assert!(slow.applied && !slow.changing);
        slow.presented(true, || Some(false));
        assert!(!slow.applied && fast.applied);
    }

    #[test]
    fn vrr_readback_wins_on_resume_even_if_smithay_cached_the_same_value() {
        let mut status = VrrApplyRecord::new(false);
        status.record(false, true);
        assert!(!status.changing);
        status.presented(true, || Some(true));
        assert!(status.applied);
        status = VrrApplyRecord::new(false);
        assert!(!status.applied && status.should_attempt(false));
        status.record(false, true);
        status.presented(true, || Some(false));
        assert!(!status.applied);
    }
}
