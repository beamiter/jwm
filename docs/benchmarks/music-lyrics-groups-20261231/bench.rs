#![allow(dead_code)]
mod base {
    include!("base-parser.rs");
}
mod candidate {
    include!("candidate-parser.rs");
}
#[cfg(count_alloc)]
use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicU64, Ordering},
};
use std::{hint::black_box, time::Instant};
#[cfg(count_alloc)]
struct Counts;
#[cfg(count_alloc)]
static ALLOCS: AtomicU64 = AtomicU64::new(0);
#[cfg(count_alloc)]
static BYTES: AtomicU64 = AtomicU64::new(0);
#[cfg(count_alloc)]
unsafe impl GlobalAlloc for Counts {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(l.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(n as u64, Ordering::Relaxed);
        unsafe { System.realloc(p, l, n) }
    }
}
#[cfg(count_alloc)]
#[global_allocator]
static GLOBAL: Counts = Counts;

fn old(b: &[u8]) -> Result<String, String> {
    base::parse(b).map(|x| format!("{x:?}"))
}
fn new(b: &[u8]) -> Result<String, String> {
    candidate::parse(b).map(|x| format!("{x:?}"))
}
fn timed(groups: usize, count: usize, len: usize, reverse: bool) -> Vec<u8> {
    let mut s = String::new();
    for index in 0..groups {
        let i = if reverse { groups - 1 - index } else { index };
        for line in 0..count {
            s.push_str(&format!(
                "[{:02}:{:02}.{:03}]{}{}\n",
                i / 60,
                i % 60,
                0,
                line,
                "界".repeat(len)
            ));
        }
    }
    assert!(s.len() <= 256 * 1024);
    s.into_bytes()
}
fn fixtures() -> [(&'static str, Vec<u8>); 7] {
    [
        ("normal", timed(4000, 1, 8, false)),
        ("bilingual", timed(2000, 2, 8, false)),
        ("dense", timed(256, 16, 16, false)),
        ("long-dense", timed(40, 16, 120, true)),
        ("unsorted", timed(256, 16, 16, true)),
        ("plain", "普通歌词 line\n".repeat(2500).into_bytes()),
        (
            "empty",
            b"[00:01]\n[00:01]\n[00:01] hi\n[00:01] \n[00:01] there\n".to_vec(),
        ),
    ]
}
fn main() {
    for (name, b) in fixtures() {
        assert_eq!(old(&b), new(&b), "{name}");
        assert!(old(&b).is_ok(), "{name}");
        #[cfg(count_alloc)]
        {
            let run = |new: bool| {
                ALLOCS.store(0, Ordering::Relaxed);
                BYTES.store(0, Ordering::Relaxed);
                if new {
                    black_box(candidate::parse(&b).unwrap());
                } else {
                    black_box(base::parse(&b).unwrap());
                }
                (
                    ALLOCS.load(Ordering::Relaxed),
                    BYTES.load(Ordering::Relaxed),
                )
            };
            let a = run(false);
            let c = run(true);
            println!("{name},{},{},{},{}", a.0, c.0, a.1, c.1);
            continue;
        }
        for _ in 0..5 {
            black_box(base::parse(&b).unwrap());
            black_box(candidate::parse(&b).unwrap());
        }
        for i in 0..40 {
            let sample = |variant: bool| {
                let t = Instant::now();
                for _ in 0..16 {
                    if variant {
                        black_box(candidate::parse(black_box(&b)).unwrap());
                    } else {
                        black_box(base::parse(black_box(&b)).unwrap());
                    }
                }
                t.elapsed().as_nanos() as f64 / 16000.0
            };
            let (a, c) = match i % 4 {
                0 => {
                    let a = sample(false);
                    (a, sample(true))
                }
                1 => {
                    let c = sample(true);
                    (sample(false), c)
                }
                2 => {
                    let a = sample(false);
                    (a, sample(false))
                }
                _ => {
                    let c = sample(false);
                    (sample(false), c)
                }
            };
            println!(
                "{name},{i},{},{a:.3},{c:.3}",
                if i % 4 < 2 { "AB" } else { "AA" }
            );
        }
    }
}
