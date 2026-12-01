//! Exact, opt-in retirement fence for one native X11 window lifetime.
//!
//! The x11rb observer enrolls this window before a coordinator grant. The
//! compositor consumes only the matching native destroy and completes the
//! fence after discarding the old visual sources and confirming a real swap.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static SERIAL: AtomicU64 = AtomicU64::new(0);
const MAX_PURGE_WAIT: Duration = Duration::from_secs(2);

pub(crate) fn next_serial() -> Option<u64> {
    next_serial_for(&SERIAL)
}

fn next_serial_for(serial: &AtomicU64) -> Option<u64> {
    // Preserve fetch-and-update semantics on the project's MSRV without
    // using the deprecated fetch_update or its more recent replacement.
    let mut old = serial.load(Ordering::Relaxed);
    loop {
        let next = old.checked_add(1)?;
        match serial.compare_exchange_weak(old, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Some(next),
            Err(current) => old = current,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WindowClaim {
    pub window_xid: u32,
    pub owner_pid: u32,
    pub owner_start_ticks: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Binding {
    pub binding_id: String,
    pub observer_generation: String,
    pub server_generation: String,
    pub root_xid: u32,
    pub claim: WindowClaim,
    pub window_generation: u64,
    pub route_generation: u64,
    pub enrollment_serial: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Receipt {
    pub binding: Binding,
    pub destroy_serial: u64,
    pub purge_serial: u64,
    pub frame_serial: u64,
    pub submitted_sbc: u64,
    pub completed_sbc: u64,
}

#[derive(Debug)]
enum Stage {
    Armed,
    Destroyed {
        serial: u64,
        deadline: Instant,
    },
    Purged {
        destroy: u64,
        purge: u64,
        deadline: Instant,
    },
    Submitted {
        destroy: u64,
        purge: u64,
        frame: u64,
        sbc: u64,
        deadline: Instant,
    },
    Completed(Receipt),
    Unknown,
}

#[derive(Debug)]
pub(super) struct Guard {
    binding: Binding,
    stage: Stage,
}

impl Guard {
    pub(super) fn new(binding: Binding) -> Self {
        Self {
            binding,
            stage: Stage::Armed,
        }
    }

    pub(super) fn binding(&self) -> &Binding {
        &self.binding
    }

    pub(super) fn matches_window(&self, xid: u32, window_generation: u64) -> bool {
        self.binding.claim.window_xid == xid && self.binding.window_generation == window_generation
    }

    pub(super) fn locates(&self, binding_id: &str, xid: u32, generation: u64) -> bool {
        matches!(self.stage, Stage::Armed)
            && self.binding.binding_id == binding_id
            && self.matches_window(xid, generation)
    }

    pub(super) fn destroyed(&mut self, xid: u32, window_generation: u64, now: Instant) -> bool {
        if !matches!(self.stage, Stage::Armed) || !self.matches_window(xid, window_generation) {
            return false;
        }
        let Some(serial) = next_serial() else {
            self.invalidate();
            return false;
        };
        self.stage = Stage::Destroyed {
            serial,
            deadline: now + MAX_PURGE_WAIT,
        };
        true
    }

    pub(super) fn purged(&mut self) {
        let Stage::Destroyed {
            serial: destroy,
            deadline,
        } = self.stage
        else {
            return;
        };
        let Some(purge) = next_serial() else {
            self.invalidate();
            return;
        };
        self.stage = Stage::Purged {
            destroy,
            purge,
            deadline,
        };
    }

    pub(super) fn needs_frame(&self) -> bool {
        matches!(self.stage, Stage::Purged { .. } | Stage::Submitted { .. })
    }

    pub(super) fn needs_purge_frame(&self) -> bool {
        matches!(self.stage, Stage::Purged { .. })
    }

    pub(super) fn expire(&mut self, now: Instant) {
        if matches!(self.stage, Stage::Destroyed { deadline, .. } | Stage::Purged { deadline, .. }
            | Stage::Submitted { deadline, .. } if now >= deadline)
        {
            self.invalidate();
        }
    }

    pub(super) fn submitted(&mut self, sbc: Option<i64>) {
        let Stage::Purged {
            destroy,
            purge,
            deadline,
        } = self.stage
        else {
            return;
        };
        let Some(sbc) = sbc.filter(|sbc| *sbc > 0) else {
            self.invalidate();
            return;
        };
        let Some(frame) = next_serial() else {
            self.invalidate();
            return;
        };
        self.stage = Stage::Submitted {
            destroy,
            purge,
            frame,
            sbc: sbc as u64,
            deadline,
        };
    }

    pub(super) fn waiting_for_sbc(&self) -> bool {
        matches!(self.stage, Stage::Submitted { .. })
    }

    pub(super) fn observe_sbc(&mut self, completed: Option<i64>) {
        let Stage::Submitted {
            destroy,
            purge,
            frame,
            sbc,
            ..
        } = self.stage
        else {
            return;
        };
        let Some(completed) = completed.filter(|value| *value >= sbc as i64) else {
            return;
        };
        self.stage = Stage::Completed(Receipt {
            binding: self.binding.clone(),
            destroy_serial: destroy,
            purge_serial: purge,
            frame_serial: frame,
            submitted_sbc: sbc,
            completed_sbc: completed as u64,
        });
    }

    pub(super) fn receipt(&self) -> Option<&Receipt> {
        match &self.stage {
            Stage::Completed(receipt) => Some(receipt),
            _ => None,
        }
    }

    pub(super) fn invalidate(&mut self) {
        // An already observed completion survives an observer reconnect to
        // the coordinator. An in-flight frame never survives a route change.
        if !matches!(self.stage, Stage::Completed(_)) {
            self.stage = Stage::Unknown;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_loss_sequence_is_unique_and_fails_closed_at_exhaustion() {
        let serial = AtomicU64::new(u64::MAX - 2);
        std::thread::scope(|s| {
            let a = s.spawn(|| next_serial_for(&serial));
            let b = s.spawn(|| next_serial_for(&serial));
            let mut values = [a.join().unwrap(), b.join().unwrap()];
            values.sort_unstable();
            assert_eq!(values, [Some(u64::MAX - 1), Some(u64::MAX)]);
        });
        assert_eq!(next_serial_for(&serial), None);
        assert_eq!(serial.load(Ordering::Relaxed), u64::MAX);
    }

    fn guard() -> Guard {
        Guard::new(Binding {
            binding_id: "original".into(),
            observer_generation: "wm-current".into(),
            server_generation: "x11-current".into(),
            root_xid: 1,
            claim: WindowClaim {
                window_xid: 42,
                owner_pid: 100,
                owner_start_ticks: 4,
            },
            window_generation: 27,
            route_generation: 2,
            enrollment_serial: next_serial().unwrap(),
        })
    }

    #[test]
    fn a_recycled_xid_and_mismatched_window_never_advance_the_guard() {
        let now = Instant::now();
        let mut guard = guard();
        assert!(guard.locates("original", 42, 27));
        assert!(!guard.locates("other-binding", 42, 27));
        assert!(!guard.locates("original", 42, 28));
        assert!(!guard.locates("original", 41, 27));
        assert!(!guard.destroyed(42, 28, now));
        assert!(!guard.destroyed(41, 27, now));
        assert!(!guard.needs_frame());
        assert!(guard.destroyed(42, 27, now));
        assert!(!guard.locates("original", 42, 27));
        assert!(!guard.destroyed(42, 27, now));
        assert!(!guard.needs_frame());
    }

    #[test]
    fn receipt_requires_purge_then_exact_completed_oml_sbc() {
        let mut guard = guard();
        assert!(guard.destroyed(42, 27, Instant::now()));
        guard.submitted(Some(32));
        assert!(guard.receipt().is_none());
        guard.purged();
        assert!(guard.needs_purge_frame());
        guard.submitted(Some(32));
        guard.observe_sbc(None);
        guard.observe_sbc(Some(31));
        assert!(guard.receipt().is_none());
        guard.observe_sbc(Some(33));
        let receipt = guard.receipt().unwrap();
        assert!(receipt.binding.enrollment_serial < receipt.destroy_serial);
        assert!(receipt.destroy_serial < receipt.purge_serial);
        assert!(receipt.purge_serial < receipt.frame_serial);
        assert_eq!((receipt.submitted_sbc, receipt.completed_sbc), (32, 33));
        guard.invalidate();
        assert!(guard.receipt().is_some());
        assert!(!guard.needs_frame());
    }

    #[test]
    fn failed_swap_timeout_and_route_loss_produce_no_receipt() {
        let now = Instant::now();
        for lost in [0, 1, 2] {
            let mut guard = guard();
            assert!(guard.destroyed(42, 27, now));
            guard.purged();
            guard.submitted((lost != 0).then_some(9));
            if lost == 1 {
                guard.expire(now + MAX_PURGE_WAIT)
            }
            if lost == 2 {
                guard.invalidate()
            }
            guard.observe_sbc(Some(10));
            assert!(!guard.needs_frame());
            assert!(guard.receipt().is_none());
        }
    }
}
