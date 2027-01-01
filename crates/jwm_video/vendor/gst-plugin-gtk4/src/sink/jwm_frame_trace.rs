// SPDX-License-Identifier: MPL-2.0
// Debug-only numeric frame correlation for the owned JWM subtitle fixture.
// A sink callback is not a paint; a snapshot is not physical presentation.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

const FRAME_LIMIT: usize = 256;
static ENABLED: OnceLock<bool> = OnceLock::new();
static FRAMES: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Marker {
    id: usize,
    pts_ns: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Stage {
    MapBegin,
    Mapped,
    Consumed,
    Applied,
    Snapshot,
}

fn claim(counter: &AtomicUsize, pts_ns: Option<u64>) -> Option<Marker> {
    let mut prior = counter.load(Ordering::Relaxed);
    while prior < FRAME_LIMIT {
        match counter.compare_exchange_weak(prior, prior + 1, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => {
                return Some(Marker {
                    id: prior + 1,
                    pts_ns,
                });
            }
            Err(actual) => prior = actual,
        }
    }
    None
}

pub(crate) fn begin(pts_ns: Option<u64>, clock: impl FnOnce() -> i64) -> Option<Marker> {
    if !*ENABLED
        .get_or_init(|| std::env::var_os("JWM_VIDEO_FRAME_TRACE").as_deref() == Some("1".as_ref()))
    {
        return None;
    }
    let marker = claim(&FRAMES, pts_ns)?;
    record(Some(marker), Stage::MapBegin, clock);
    Some(marker)
}

pub(crate) fn record(marker: Option<Marker>, stage: Stage, clock: impl FnOnce() -> i64) {
    if let Some(marker) = marker {
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr().lock(),
            "JWM_VIDEO_NATIVE_FRAME stage={stage:?} id={} pts_ns={:?} monotonic_us={}",
            marker.id,
            marker.pts_ns,
            clock(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_pts_and_missing_pts_get_distinct_receipts() {
        let count = AtomicUsize::new(0);
        let a = claim(&count, Some(7)).unwrap();
        let b = claim(&count, Some(7)).unwrap();
        let c = claim(&count, None).unwrap();
        assert_eq!((a.id, b.id, c.id), (1, 2, 3));
        assert_eq!(a.pts_ns, b.pts_ns);
        assert_eq!(c.pts_ns, None);
    }

    #[test]
    fn claims_saturate_under_concurrent_producers() {
        let count = AtomicUsize::new(0);
        let ids = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..FRAME_LIMIT {
                        if let Some(marker) = claim(&count, Some(42)) {
                            ids.lock().unwrap().push(marker.id);
                        }
                    }
                });
            }
        });
        let mut ids = ids.into_inner().unwrap();
        ids.sort_unstable();
        assert_eq!(ids, (1..=FRAME_LIMIT).collect::<Vec<_>>());
        assert!(claim(&count, None).is_none());
    }

    #[test]
    fn opt_in_never_reads_clock_for_missing_marker() {
        let active = std::env::var_os("JWM_VIDEO_FRAME_TRACE").as_deref() == Some("1".as_ref());
        let marker = begin(Some(11), || {
            assert!(active);
            21
        });
        assert_eq!(marker.is_some(), active);
        record(None, Stage::Mapped, || panic!("no marker"));
        if marker.is_some() {
            for stage in [
                Stage::Mapped,
                Stage::Consumed,
                Stage::Applied,
                Stage::Snapshot,
            ] {
                record(marker, stage, || 22);
            }
        }
    }
}
