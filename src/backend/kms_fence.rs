//! A renderer fence belongs to a particular prepared primary buffer. Keep
//! at most one per CRTC until it can be submitted or has to be discarded.
use smithay::backend::renderer::sync::SyncPoint;
use std::time::{Duration, Instant};

/// The producer may still be compiling shaders or rendering in software.
/// A page-flip deadline only makes sense once KMS accepts the frame.
pub(super) const RENDER_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Progress {
    Waiting,
    Ready,
    Expired,
}

/// A regular atomic flip can hand a native sync_file to KMS immediately.
/// A blocking modeset or property commit would wait inside the ioctl even
/// if IN_FENCE_FD were available.
pub(super) fn requires_probe(native: bool, blocking: bool, sync: &SyncPoint) -> bool {
    (!native || blocking) && !sync.is_reached()
}

pub(super) struct Producer {
    sync: SyncPoint,
    next: Instant,
    until: Instant,
    delay: Duration,
}

impl Producer {
    pub(super) fn new(sync: SyncPoint, now: Instant, timeout: Duration) -> Self {
        let delay = Duration::from_micros(250);
        Self {
            sync,
            next: now + delay.min(timeout),
            until: now + timeout,
            delay,
        }
    }

    pub(super) fn wakeup(&self, now: Instant) -> Duration {
        self.next.saturating_duration_since(now)
    }

    /// EGL client waits with a zero timeout only. Unrelated input and
    /// vblanks must not poll a slow fence on each event.
    pub(super) fn poll(&mut self, now: Instant) -> Progress {
        if now < self.next {
            return Progress::Waiting;
        }
        if self.sync.is_reached() {
            return Progress::Ready;
        }
        if now >= self.until {
            return Progress::Expired;
        }
        self.delay = (self.delay * 2).min(Duration::from_millis(2));
        self.next = self.until.min(now + self.delay);
        Progress::Waiting
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::backend::renderer::sync::{Fence, Interrupted};
    use std::os::fd::OwnedFd;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    #[derive(Debug, Default, Clone)]
    struct Delayed {
        signaled: Arc<AtomicBool>,
        probes: Arc<AtomicUsize>,
    }

    impl Fence for Delayed {
        fn wait(&self) -> Result<(), Interrupted> {
            panic!("blocking wait on the compositor thread")
        }
        fn is_signaled(&self) -> bool {
            self.probes.fetch_add(1, Ordering::Relaxed);
            self.signaled.load(Ordering::Relaxed)
        }
        fn is_exportable(&self) -> bool {
            true
        }
        fn export(&self) -> Option<OwnedFd> {
            None
        }
    }

    #[test]
    fn only_an_immediate_native_flip_can_forward_an_unfinished_render() {
        let gpu = Delayed::default();
        let sync = SyncPoint::from(gpu.clone());
        assert!(!requires_probe(true, false, &sync));
        assert_eq!(gpu.probes.load(Ordering::Relaxed), 0);
        for (native, blocking) in [(false, false), (false, true), (true, true)] {
            assert!(requires_probe(native, blocking, &sync));
        }
        gpu.signaled.store(true, Ordering::Relaxed);
        assert!(!requires_probe(false, true, &sync));
        assert!(!requires_probe(false, false, &SyncPoint::signaled()));
    }

    #[test]
    fn slow_initial_render_can_outlive_the_page_flip_watchdog() {
        let now = Instant::now();
        let gpu = Delayed::default();
        let mut pending = Producer::new(gpu.clone().into(), now, RENDER_TIMEOUT);
        let later = now + Duration::from_millis(180);
        assert_eq!(pending.poll(later), Progress::Waiting);
        gpu.signaled.store(true, Ordering::Relaxed);
        assert_eq!(pending.poll(later + pending.wakeup(later)), Progress::Ready);
    }

    #[test]
    fn slow_producer_does_not_delay_another_output_or_spin_on_input() {
        let now = Instant::now();
        let timeout = Duration::from_millis(5);
        let slow = Delayed::default();
        let fast = Delayed::default();
        let mut waiting = Producer::new(slow.clone().into(), now, timeout);
        let mut other = Producer::new(fast.clone().into(), now, timeout);
        let due = now + waiting.wakeup(now);
        for _ in 0..100 {
            assert_eq!(
                waiting.poll(due - Duration::from_nanos(1)),
                Progress::Waiting
            );
        }
        assert_eq!(slow.probes.load(Ordering::Relaxed), 0);
        assert_eq!(waiting.poll(due), Progress::Waiting);
        fast.signaled.store(true, Ordering::Relaxed);
        assert_eq!(other.poll(due), Progress::Ready);
        let mut t = due;
        while t < now + timeout {
            let wait = waiting.wakeup(t);
            assert!(!wait.is_zero() && wait <= Duration::from_millis(2));
            t += wait;
            if t < now + timeout {
                assert_eq!(waiting.poll(t), Progress::Waiting);
            }
        }
        assert_eq!(t, now + timeout);
        assert_eq!(waiting.poll(t), Progress::Expired);
        assert_eq!(slow.probes.load(Ordering::Relaxed), 5);
    }
}
