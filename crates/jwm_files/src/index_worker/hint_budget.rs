//! Bound all live and building watched catalogues in this process.
use std::sync::atomic::{AtomicUsize, Ordering};

// Allow two live catalogues so a selected root can retain both hidden modes.
// All other roots may still use the existing staged worker.
pub(super) static LIVE_CATALOGUES: Budget = Budget::new(2);

pub(super) struct Budget {
    live: AtomicUsize,
    limit: usize,
}

impl Budget {
    const fn new(limit: usize) -> Self {
        Self {
            live: AtomicUsize::new(0),
            limit,
        }
    }

    #[cfg(test)]
    pub(super) fn active_for_test(&self) -> usize {
        self.live.load(Ordering::Acquire)
    }

    pub(super) fn try_acquire(&self) -> Option<Permit<'_>> {
        let mut current = self.live.load(Ordering::Acquire);
        while current < self.limit {
            match self.live.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Permit(self)),
                Err(observed) => current = observed,
            }
        }
        None
    }
}

pub(super) struct Permit<'a>(&'a Budget);
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let previous = self.0.live.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(previous > 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::sync_channel;

    #[test]
    fn two_live_or_building_catalogues_but_never_three() {
        let budget = Budget::new(2);
        let holding = budget.try_acquire().unwrap();
        std::thread::scope(|scope| {
            let (acquired, ready) = sync_channel(0);
            let (release, go) = sync_channel(0);
            let b = &budget;
            let child = scope.spawn(move || {
                let building = b.try_acquire().unwrap();
                acquired.send(()).unwrap();
                go.recv().unwrap();
                drop(building);
            });
            ready.recv().unwrap();
            assert!(budget.try_acquire().is_none());
            release.send(()).unwrap();
            child.join().unwrap();
            let alternate = budget.try_acquire().unwrap();
            assert!(budget.try_acquire().is_none());
            drop(alternate);
        });
        drop(holding);
        assert_eq!(budget.live.load(Ordering::Acquire), 0);
    }
}
