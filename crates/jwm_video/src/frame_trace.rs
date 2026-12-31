//! Debug-only, bounded numeric presentation evidence for the isolated
//! subtitle fixture. Never requests a frame or changes playback.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

const LIMIT: usize = 256;
static ENABLED: OnceLock<bool> = OnceLock::new();
static RECORDS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn enabled() -> bool {
    *ENABLED
        .get_or_init(|| std::env::var_os("JWM_VIDEO_FRAME_TRACE").as_deref() == Some("1".as_ref()))
        && RECORDS.load(Ordering::Relaxed) < LIMIT
}

fn claim(records: &AtomicUsize) -> bool {
    let mut prior = records.load(Ordering::Relaxed);
    while prior < LIMIT {
        match records.compare_exchange_weak(prior, prior + 1, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => return true,
            Err(actual) => prior = actual,
        }
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Observation {
    pub source: Option<u64>,
    pub decoded: u64,
    pub pts_ns: Option<u64>,
    pub stream_ns: Option<u64>,
    pub paused: bool,
    pub native: bool,
    pub attached: bool,
}

#[derive(Default)]
pub(crate) struct Changed {
    prior: Option<Observation>,
}
impl Changed {
    fn observe(&mut self, state: Observation) -> bool {
        self.prior.replace(state) != Some(state)
    }

    pub(crate) fn record(
        &mut self,
        stage: &'static str,
        monotonic_ns: Option<u64>,
        state: Observation,
    ) {
        if enabled() && self.observe(state) && claim(&RECORDS) {
            eprintln!(
                "JWM_VIDEO_FRAME_TRACE stage={stage} monotonic_ns={monotonic_ns:?} source={:?} decoded={} pts_ns={:?} stream_ns={:?} paused={} native={} attached={}",
                state.source,
                state.decoded,
                state.pts_ns,
                state.stream_ns,
                state.paused,
                state.native,
                state.attached,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn changes_record_new_source_and_timestamp_not_repeated_identical_poll() {
        let mut changed = Changed::default();
        let first = Observation {
            source: Some(1),
            decoded: 3,
            pts_ns: Some(10),
            stream_ns: Some(10),
            paused: true,
            native: true,
            attached: true,
        };
        assert!(changed.observe(first));
        assert!(!changed.observe(first));
        assert!(changed.observe(Observation {
            source: Some(2),
            ..first
        }));
        assert!(changed.observe(Observation {
            pts_ns: Some(99),
            ..first
        }));
        assert!(!changed.observe(Observation {
            pts_ns: Some(99),
            ..first
        }));
        assert!(changed.observe(Observation {
            stream_ns: None,
            ..first
        }));
    }

    #[test]
    fn opt_in_records_only_changed_observations() {
        let before = RECORDS.load(Ordering::Relaxed);
        let active = enabled();
        let mut changed = Changed::default();
        let first = Observation {
            source: Some(1),
            decoded: 2,
            pts_ns: Some(7),
            stream_ns: Some(7),
            paused: true,
            native: true,
            attached: true,
        };
        changed.record("transport", Some(1), first);
        changed.record("transport", Some(2), first);
        changed.record(
            "transport",
            Some(3),
            Observation {
                stream_ns: Some(8),
                ..first
            },
        );
        assert_eq!(
            RECORDS.load(Ordering::Relaxed),
            before + if active { 2 } else { 0 }
        );
    }

    #[test]
    fn bounded_claims_are_exact_under_concurrency() {
        let count = AtomicUsize::new(0);
        let accepted = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..LIMIT {
                        if claim(&count) {
                            accepted.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        assert_eq!(count.load(Ordering::Relaxed), LIMIT);
        assert_eq!(accepted.load(Ordering::Relaxed), LIMIT);
        assert!(!claim(&count));
    }
}
