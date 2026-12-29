include!("extracted.rs");
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);
struct Counting;
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(l.size(), Ordering::Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
}
#[cfg(allocations)]
#[global_allocator]
static A: Counting = Counting;
fn engine(n: usize, deep: bool) -> Engine {
    let f = File::open("/dev/null").unwrap();
    let entries = (0..n)
        .map(|i| Entry {
            path: if deep {
                PathBuf::from(format!(
                    "/home/fixture/视频/collection/series/2026/episode-with-long-title-{i:03}.mkv"
                ))
            } else {
                PathBuf::from(format!("/tmp/video-{i:03}.mkv"))
            },
            stamp: vec![i as u8],
            file: f.try_clone().unwrap(),
        })
        .collect();
    Engine {
        inner: Inner {
            queue: Mutex::new(Queue { entries }),
        },
    }
}
fn old(e: &Engine, shown: &[PathBuf]) -> Option<Vec<PathBuf>> {
    let queued = e.old_queued_paths();
    (queued != shown).then_some(queued)
}
fn check() {
    for n in 0..=128 {
        let e = engine(n, n % 2 == 0);
        let paths = e.queued_paths();
        assert_eq!(paths, e.old_queued_paths());
        assert_eq!(e.has_queued_paths(), !paths.is_empty());
        for mut shown in [
            paths.clone(),
            vec![],
            paths.iter().cloned().rev().collect(),
            vec![PathBuf::from("/tmp/no"); n],
        ] {
            for _ in 0..3 {
                let a = old(&e, &shown);
                assert_eq!(a, e.queued_paths_if_changed(&shown));
                if let Some(v) = a {
                    shown = v
                }
            }
        }
    }
    let e = engine(2, true);
    let shown = e.queued_paths();
    let _ = std::panic::catch_unwind(|| {
        let _g = e.inner.queue.lock().unwrap();
        panic!("poison control")
    });
    assert_eq!(e.queued_paths_if_changed(&shown), Some(vec![]));
    assert_eq!(e.queued_paths_if_changed(&[]), None);
    assert!(!e.has_queued_paths());
    assert!(e.old_queued_paths().is_empty());
    let e = engine(2, false);
    let mut q = e.inner.queue.lock().unwrap();
    q.entries[1].path = q.entries[0].path.clone();
    drop(q);
    let paths = e.queued_paths();
    assert_eq!(e.queued_paths_if_changed(&paths), None);
    assert_eq!(e.queued_paths_if_changed(&paths[..1]), Some(paths));
    // Path equality must retain the old PathBuf component semantics, including repeated separators.
    let e = engine(1, false);
    assert_eq!(
        old(&e, &[PathBuf::from("/tmp//video-000.mkv")]),
        e.queued_paths_if_changed(&[PathBuf::from("/tmp//video-000.mkv")])
    );
}
fn measure(
    e: &Engine,
    shown: &[PathBuf],
    mode: &str,
    new: bool,
    iterations: usize,
) -> (u128, usize, usize) {
    let a = ALLOCS.load(Ordering::Relaxed);
    let b = BYTES.load(Ordering::Relaxed);
    let begin = Instant::now();
    for _ in 0..iterations {
        let e = black_box(e);
        match mode {
            "bool" => {
                black_box(if new {
                    e.has_queued_paths()
                } else {
                    !e.old_queued_paths().is_empty()
                });
            }
            _ => {
                black_box(if new {
                    e.queued_paths_if_changed(black_box(shown))
                } else {
                    old(e, black_box(shown))
                });
            }
        }
    }
    (
        begin.elapsed().as_nanos(),
        ALLOCS.load(Ordering::Relaxed) - a,
        BYTES.load(Ordering::Relaxed) - b,
    )
}
fn main() {
    let aa = std::env::args().any(|a| a == "AA");
    check();
    println!(
        "count,deep,mode,pair,order,baseline_ns,candidate_ns,baseline_allocs,candidate_allocs,baseline_bytes,candidate_bytes"
    );
    for n in [0, 1, 16, 128] {
        for deep in [false, true] {
            let e = engine(n, deep);
            let paths = e.queued_paths();
            let mut tail = paths.clone();
            if let Some(last) = tail.last_mut() {
                *last = PathBuf::from("/tmp/stale-tail")
            }
            for (mode, shown) in [
                ("same", paths.clone()),
                ("changed", vec![PathBuf::from("/tmp/stale"); n]),
                ("late", tail),
                ("bool", vec![]),
            ] {
                if n == 0 && matches!(mode, "changed" | "late") {
                    continue;
                }
                assert_eq!(old(&e, &shown), e.queued_paths_if_changed(&shown));
                let iterations = if cfg!(allocations) { 1000 } else { 5000 };
                for pair in 0..=if cfg!(allocations) {
                    3
                } else if aa {
                    9
                } else {
                    21
                } {
                    let (a, b) = if pair % 2 == 0 {
                        (
                            measure(&e, &shown, mode, false, iterations),
                            measure(&e, &shown, mode, !aa, iterations),
                        )
                    } else {
                        let b = measure(&e, &shown, mode, !aa, iterations);
                        (measure(&e, &shown, mode, false, iterations), b)
                    };
                    println!(
                        "{n},{deep},{mode},{pair},{},{},{},{},{},{},{}",
                        if pair % 2 == 0 { "AB" } else { "BA" },
                        a.0 / iterations as u128,
                        b.0 / iterations as u128,
                        a.1,
                        b.1,
                        a.2,
                        b.2
                    );
                }
            }
        }
    }
}
