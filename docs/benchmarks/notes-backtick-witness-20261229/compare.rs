#[allow(dead_code)]
#[path = "after-array.rs"]
mod after;
#[allow(dead_code)]
#[path = "before.rs"]
mod before;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Instant,
};
struct Counting;
static TRACK: AtomicBool = AtomicBool::new(false);
static NUM: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if TRACK.load(Ordering::Relaxed) {
            NUM.fetch_add(1, Ordering::Relaxed);
            BYTES.fetch_add(l.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc(l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        if TRACK.load(Ordering::Relaxed) {
            NUM.fetch_add(1, Ordering::Relaxed);
            BYTES.fetch_add(n, Ordering::Relaxed);
        }
        unsafe { System.realloc(p, l, n) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
}
#[global_allocator]
static ALLOC: Counting = Counting;
fn check(text: &str) {
    assert_eq!(
        before::outside_code_spans(text),
        after::outside_code_spans(text),
        "{text:?}"
    );
    assert_eq!(before::tags(text), after::tags(text), "{text:?}");
}
fn main() {
    let cpu = std::env::args().nth(1).unwrap();
    let fragments = [
        "",
        "`",
        "``",
        "```",
        "````",
        "\n",
        "\r\n",
        "~~~",
        "#Tag",
        "中文",
        "  ",
        "    ",
        "x`#q`",
        "``x\nq``",
        "<!-- jwm-tags: One -->\n",
        "# Heading\n",
        " ```rust\n",
        "\n```\n",
        "\n~~~\n",
        "`unmatched",
    ];
    let mut n = 0;
    for a in fragments {
        for b in fragments {
            for c in fragments {
                for d in fragments {
                    check(&format!("{a}{b}{c}{d}"));
                    n += 1;
                }
            }
        }
    }
    let unique = (1..=256)
        .map(|n| format!("x {}code{} #outside\n", "`".repeat(n), "`".repeat(n)))
        .collect::<String>();
    let cases = [
        ("ordinary", "普通 plain line #visible\n".repeat(8192)),
        (
            "inline-8k",
            "前缀 `#hidden` ``#also-hidden`` #visible\r\n".repeat(8192),
        ),
        ("inline-32k", "text `#hidden` #visible\n".repeat(32768)),
        (
            "fenced",
            format!("~~~rust\n{}~~~\n#visible\n", "a `b` ``c``\n".repeat(32768)),
        ),
        (
            "fenced-backtick",
            format!("```rust\n{}```\n#visible\n", "a `b` ``c``\n".repeat(32768)),
        ),
        (
            "mixed",
            "plain\n``code\n#hidden\nmore`` #visible\r\n~~~\n`x`\n~~~\n".repeat(8192),
        ),
        ("unique-lengths", unique),
        ("short", "x `#hidden` #visible".into()),
    ];
    eprintln!("verified {n} exact four-fragment cases");
    for (name, body) in cases {
        check(&body);
        for op in [0, 1] {
            let work = |new: bool| -> usize {
                if op == 0 {
                    if new {
                        black_box(after::outside_code_spans(black_box(&body))).len()
                    } else {
                        black_box(before::outside_code_spans(black_box(&body))).len()
                    }
                } else if new {
                    black_box(after::tags(black_box(&body))).len()
                } else {
                    black_box(before::tags(black_box(&body))).len()
                }
            };
            for trial in 0..26 {
                for aa in [false, true] {
                    let loops = if name == "short" { 1000 } else { 4 };
                    let measure = |new| {
                        let t = Instant::now();
                        for _ in 0..loops {
                            black_box(work(new));
                        }
                        t.elapsed().as_nanos() / loops
                    };
                    let (a, b) = if trial % 2 == 0 {
                        (measure(false), measure(!aa))
                    } else {
                        let b = measure(!aa);
                        (measure(false), b)
                    };
                    println!("time,{cpu},{name},{op},{trial},{aa},{a},{b}");
                }
            }
            for new in [false, true] {
                NUM.store(0, Ordering::Relaxed);
                BYTES.store(0, Ordering::Relaxed);
                TRACK.store(true, Ordering::Relaxed);
                black_box(work(new));
                TRACK.store(false, Ordering::Relaxed);
                println!(
                    "alloc,{cpu},{name},{op},{new},{},{}",
                    NUM.load(Ordering::Relaxed),
                    BYTES.load(Ordering::Relaxed)
                );
            }
        }
    }
}
