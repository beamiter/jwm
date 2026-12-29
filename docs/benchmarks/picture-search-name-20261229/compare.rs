include!("functions.rs");
use std::{
    alloc::{GlobalAlloc, Layout, System},
    ffi::OsStr,
    hint::black_box,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::Instant,
};
#[cfg_attr(not(count_alloc), allow(dead_code))]
struct Counter;
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for Counter {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(l.size(), Ordering::Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(n, Ordering::Relaxed);
        unsafe { System.realloc(p, l, n) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
}
#[cfg(count_alloc)]
#[global_allocator]
static A: Counter = Counter;
fn old(paths: &[PathBuf], needle: &str) -> (usize, Vec<(usize, String)>) {
    let mut count = 0;
    let mut rows = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        let title = baseline::ui_name(path);
        let name = title.to_lowercase();
        if name.contains(needle) {
            count += 1;
            if rows.len() < 512 {
                rows.push((index, title));
            }
        }
    }
    (count, rows)
}
fn new(paths: &[PathBuf], needle: &str) -> (usize, Vec<(usize, String)>) {
    let mut count = 0;
    let mut rows = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        let title = candidate::ui_name(path);
        let name = candidate::folded_name(&title);
        if name.contains(needle) {
            count += 1;
            if rows.len() < 512 {
                rows.push((index, title.into_owned()));
            }
        }
    }
    (count, rows)
}
fn measure(
    f: fn(&[PathBuf], &str) -> (usize, Vec<(usize, String)>),
    paths: &[PathBuf],
    needle: &str,
) -> (u128, usize, usize) {
    ALLOCS.store(0, Ordering::Relaxed);
    BYTES.store(0, Ordering::Relaxed);
    let start = Instant::now();
    let r = black_box(f(black_box(paths), black_box(needle)));
    let ns = start.elapsed().as_nanos();
    let a = ALLOCS.load(Ordering::Relaxed);
    let b = BYTES.load(Ordering::Relaxed);
    drop(r);
    (ns, a, b)
}
fn main() {
    for i in 0..=65535u32 {
        let bytes = i.to_le_bytes();
        let p = Path::new(OsStr::from_bytes(&bytes[..2]));
        let a = baseline::ui_name(p);
        let b = candidate::ui_name(p);
        assert_eq!(a, b);
        assert_eq!(a.to_lowercase(), candidate::folded_name(&b));
    }
    for c in (0..=0x10ffff).filter_map(char::from_u32) {
        let p = PathBuf::from(format!("a{c}ΟΣ-İ-K.png"));
        let a = baseline::ui_name(&p);
        let b = candidate::ui_name(&p);
        assert_eq!(a, b);
        assert_eq!(a.to_lowercase(), candidate::folded_name(&b));
    }
    println!("kind,needle,arm,trial,old_ns,new_ns,old_alloc,new_alloc,old_bytes,new_bytes");
    for kind in ["lower", "upper", "mixed", "unicode"] {
        let paths = (0..100000)
            .map(|i| {
                PathBuf::from(match kind {
                    "lower" => format!("/photos/album-{}/image-{i:06}.png", i % 100),
                    "upper" => format!("/photos/album-{}/IMG-{i:06}.JPG", i % 100),
                    "mixed" => {
                        if i % 4 == 0 {
                            format!("/photos/album-{}/IMG-{i:06}.JPG", i % 100)
                        } else {
                            format!("/photos/album-{}/image-{i:06}.png", i % 100)
                        }
                    }
                    _ => format!("/photos/album-{}/花-ΟΣ-İ-K-{i:06}.png", i % 100),
                })
            })
            .collect::<Vec<_>>();
        let needles: &[&str] = if cfg!(count_alloc) {
            &["missing", "000", "png", "jpg"]
        } else {
            &["missing", "000"]
        };
        for &needle in needles {
            assert_eq!(old(&paths, needle), new(&paths, needle));
            for arm in ["AB", "AA"] {
                for trial in 0..26 {
                    let right = if arm == "AB" { new } else { old };
                    let (a, b) = if trial % 2 == 0 {
                        (measure(old, &paths, needle), measure(right, &paths, needle))
                    } else {
                        let b = measure(right, &paths, needle);
                        let a = measure(old, &paths, needle);
                        (a, b)
                    };
                    println!(
                        "{kind},{needle},{arm},{trial},{},{},{},{},{},{}",
                        a.0, b.0, a.1, b.1, a.2, b.2
                    );
                }
            }
        }
    }
}
