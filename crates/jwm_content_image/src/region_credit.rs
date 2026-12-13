//! Byte admission for region decode, conversion, and resident payloads.
//! Credits are process-local accounting, not an RSS or allocator limit.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

#[derive(Clone, Debug)]
pub struct ByteBudget(Arc<Budget>);

#[derive(Debug)]
struct Budget {
    limit: u64,
    used: AtomicU64,
}

/// Unique credit ownership. Keep the lease until the last accounted allocation
/// is released, including cancellation cleanup or a pinned cached payload.
#[must_use = "dropping a lease releases its reserved bytes"]
#[derive(Debug)]
pub struct ByteLease {
    budget: ByteBudget,
    bytes: u64,
}

impl ByteBudget {
    pub fn new(limit: u64) -> Self {
        Self(Arc::new(Budget {
            limit,
            used: AtomicU64::new(0),
        }))
    }

    pub fn limit(&self) -> u64 {
        self.0.limit
    }

    pub fn used(&self) -> u64 {
        self.0.used.load(Ordering::Relaxed)
    }

    /// Admit a whole job before allocation, or leave all credit available.
    pub fn reserve(&self, components: &[u64]) -> Option<ByteLease> {
        let bytes = components
            .iter()
            .try_fold(0_u64, |sum, component| sum.checked_add(*component))?;
        let mut used = self.used();
        loop {
            let total = used.checked_add(bytes).filter(|sum| *sum <= self.0.limit)?;
            match self.0.used.compare_exchange_weak(
                used,
                total,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(current) => used = current,
            }
        }
        Some(ByteLease {
            budget: self.clone(),
            bytes,
        })
    }
}

impl ByteLease {
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Transfer part of a reservation (e.g. the finished output) without
    /// releasing and re-admitting those bytes between owners.
    pub fn split_off(&mut self, bytes: u64) -> Option<Self> {
        self.bytes = self.bytes.checked_sub(bytes)?;
        Some(Self {
            budget: self.budget.clone(),
            bytes,
        })
    }
}

impl Drop for ByteLease {
    fn drop(&mut self) {
        self.budget.0.used.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn batch_rejects_over_cap_without_partial_admission() {
        let budget = ByteBudget::new(100);
        let first = budget.reserve(&[20, 32, 10]).unwrap();
        assert_eq!(first.bytes(), 62);
        assert_eq!(budget.limit(), 100);
        assert!(budget.reserve(&[9, 30]).is_none());
        assert_eq!(budget.used(), 62);
        let second = budget.reserve(&[38]).unwrap();
        assert_eq!(budget.used(), 100);
        drop(first);
        drop(second);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn checked_sums_and_existing_reservations_cannot_wrap() {
        let budget = ByteBudget::new(u64::MAX);
        assert!(budget.reserve(&[u64::MAX, 1]).is_none());
        let max = budget.reserve(&[u64::MAX]).unwrap();
        assert!(budget.reserve(&[1]).is_none());
        assert_eq!(budget.used(), u64::MAX);
        drop(max);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn output_can_outlive_worker_without_reacquiring_bytes() {
        let budget = ByteBudget::new(100);
        let mut worker = budget.reserve(&[72, 28]).unwrap();
        let output = worker.split_off(28).unwrap();
        assert!(worker.split_off(73).is_none());
        assert_eq!(worker.bytes(), 72);
        assert_eq!(budget.used(), 100);
        drop(worker);
        assert_eq!(budget.used(), 28);
        assert!(budget.reserve(&[73]).is_none());
        drop(output);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn concurrent_workers_cannot_admit_more_than_the_shared_cap() {
        let budget = ByteBudget::new(100);
        let barrier = Barrier::new(8);
        std::thread::scope(|scope| {
            let results: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        let reservation = budget.reserve(&[17, 13]);
                        barrier.wait(); // Keep all winning reservations live.
                        let observed = budget.used();
                        barrier.wait();
                        (reservation.is_some(), observed)
                    })
                })
                .collect();
            let results: Vec<_> = results.into_iter().map(|job| job.join().unwrap()).collect();
            assert!(results.iter().all(|(_, observed)| *observed == 90));
            assert_eq!(results.iter().filter(|(admitted, _)| *admitted).count(), 3);
        });
        assert_eq!(budget.used(), 0);
    }
}
