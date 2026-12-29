mod new;
mod old;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};
struct Counting;
static CALLS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);
static TRACK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if TRACK.load(Ordering::Relaxed) {
            CALLS.fetch_add(1, Ordering::Relaxed);
            BYTES.fetch_add(l.size() as u64, Ordering::Relaxed);
        }
        unsafe { System.alloc(l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        if TRACK.load(Ordering::Relaxed) {
            CALLS.fetch_add(1, Ordering::Relaxed);
            BYTES.fetch_add(n as u64, Ordering::Relaxed);
        }
        unsafe { System.realloc(p, l, n) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
}
#[global_allocator]
static ALLOC: Counting = Counting;
fn main() {
    println!(
        "mode,bytes,round,order,kind,old_ns,new_ns,matches,old_alloc,new_alloc,old_bytes,new_bytes"
    );
    for len in [128usize, 4096, 262144, 1048576] {
        for (mode, head, q, tail) in [
            ("upper-early", "中文 Z", "z", ""),
            ("upper-late", "中文", "z", " Z"),
            ("lower", "中文 z", "z", ""),
            ("miss", "中文", "z", ""),
            ("kelvin", "中文", "k", "K"),
            ("dotted", "中文", "i", "İ"),
            ("ki-miss", "中文", "k", ""),
            ("ascii-miss", "ASCII", "z", ""),
            ("ascii-upper", "ASCII Z", "z", ""),
        ] {
            let mut corpus = Vec::new();
            let count = (16 * 1024 * 1024 / len).clamp(16, 32768);
            for j in 0..count {
                let pattern = if mode.starts_with("ascii") {
                    "ASCII BODY "
                } else {
                    "中文 BODY Σ xxx "
                };
                let mut t = format!("{head} {j} ");
                let repeats = (len - t.len()) / pattern.len();
                t.push_str(&pattern.repeat(repeats));
                t.push_str(&"x".repeat(len - t.len()));
                t.push_str(tail);
                corpus.push(t);
            }
            let reference = corpus
                .iter()
                .filter(|t| t.to_lowercase().contains(q))
                .count();
            let run = |f: fn(&str, &str) -> bool, track: bool| {
                CALLS.store(0, Ordering::Relaxed);
                BYTES.store(0, Ordering::Relaxed);
                TRACK.store(track, Ordering::Relaxed);
                let start = Instant::now();
                let mut hits = 0;
                for t in &corpus {
                    hits += usize::from(black_box(f(black_box(t), black_box(q))));
                }
                let ns = start.elapsed().as_nanos();
                TRACK.store(false, Ordering::Relaxed);
                assert_eq!(hits, reference);
                (
                    ns,
                    hits,
                    CALLS.load(Ordering::Relaxed),
                    BYTES.load(Ordering::Relaxed),
                )
            };
            let a = run(old::contains_folded_literal, true);
            let b = run(new::contains_folded_literal, true);
            for r in 0..20 {
                for (kind, f) in [
                    ("AB", new::contains_folded_literal as fn(&str, &str) -> bool),
                    ("AA", old::contains_folded_literal as fn(&str, &str) -> bool),
                ] {
                    let (x, y) = if r % 2 == 0 {
                        (run(old::contains_folded_literal, false), run(f, false))
                    } else {
                        let y = run(f, false);
                        (run(old::contains_folded_literal, false), y)
                    };
                    println!(
                        "{mode},{len},{r},{},{kind},{},{},{},{},{},{},{}",
                        r % 2,
                        x.0,
                        y.0,
                        x.1,
                        a.2,
                        b.2,
                        a.3,
                        b.3
                    );
                }
            }
        }
    }
}
