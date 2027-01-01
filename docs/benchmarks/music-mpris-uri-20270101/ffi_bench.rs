use std::cell::OnceCell;
use std::{
    ffi::{CStr, CString, c_char, c_void},
    fmt,
    hint::black_box,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::Instant,
};
include!("candidate.rs");
static GIO_CALLS: AtomicUsize = AtomicUsize::new(0);
mod gtk {
    pub mod gio {
        use super::super::*;
        #[link(name = "libgio-2.0.so.0", modifiers = "+verbatim")]
        unsafe extern "C" {
            fn g_file_new_for_path(path: *const c_char) -> *mut c_void;
            fn g_file_get_uri(file: *mut c_void) -> *mut c_char;
        }
        #[link(name = "libgobject-2.0.so.0", modifiers = "+verbatim")]
        unsafe extern "C" {
            fn g_object_unref(p: *mut c_void);
        }
        #[link(name = "libglib-2.0.so.0", modifiers = "+verbatim")]
        unsafe extern "C" {
            fn g_free(p: *mut c_void);
        }
        pub struct File(*mut c_void);
        impl File {
            pub fn for_path(path: impl AsRef<Path>) -> Self {
                let path = CString::new(path.as_ref().as_os_str().as_bytes()).unwrap();
                let file = unsafe { g_file_new_for_path(path.as_ptr()) };
                assert!(!file.is_null());
                Self(file)
            }
            pub fn uri(&self) -> GString {
                GIO_CALLS.fetch_add(1, Ordering::Relaxed);
                let uri = unsafe { g_file_get_uri(self.0) };
                assert!(!uri.is_null());
                GString(uri)
            }
        }
        impl Drop for File {
            fn drop(&mut self) {
                unsafe { g_object_unref(self.0) }
            }
        }
        pub struct GString(*mut c_char);
        impl fmt::Display for GString {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(unsafe { CStr::from_ptr(self.0) }.to_str().unwrap())
            }
        }
        impl Drop for GString {
            fn drop(&mut self) {
                unsafe { g_free(self.0.cast()) }
            }
        }
    }
}
fn before(path: &str, tag: &str) -> (String, String) {
    let uri = gtk::gio::File::for_path(path).uri().to_string();
    let title = if tag.is_empty() {
        PathBuf::from(path)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    } else {
        tag.to_owned()
    };
    (uri, title)
}
fn after(source: &NowPlaying, tag: &str) -> (String, String) {
    let uri = source.mpris_uri();
    let title = if tag.is_empty() {
        source.fallback_title()
    } else {
        tag.to_owned()
    };
    (uri, title)
}
fn run(mut f: impl FnMut(usize) -> (String, String), n: usize) -> (u128, usize) {
    let calls = GIO_CALLS.load(Ordering::Relaxed);
    let start = Instant::now();
    for i in 0..n {
        black_box(f(i));
    }
    (
        start.elapsed().as_nanos(),
        GIO_CALLS.load(Ordering::Relaxed) - calls,
    )
}
fn main() {
    let cases = [
        ("ascii", "/tmp/music/Example #1.wav".to_owned()),
        ("unicode", "/tmp/music/中文 #?🎵.flac".to_owned()),
        ("canonical", "/tmp/music/../a%20b.wav".to_owned()),
        (
            "deep",
            format!("/tmp/{}file #%.ogg", "路径 long#? segment/".repeat(120)),
        ),
        ("relative", "../relative #.wav".to_owned()),
    ];
    let tags = ["", "Tagged ♫", "", "changed artist title"];
    for i in 0..4096u64 {
        let path = format!(
            "/tmp/{i}/え#? % +{}🎵.flac",
            "路径".repeat((i % 100) as usize)
        );
        let source = NowPlaying::new(i, path.clone());
        assert_eq!(source.id, i);
        for tag in tags {
            assert_eq!(before(&path, tag), after(&source, tag));
        }
    }
    eprintln!("4096 identities × 4 tag values exactly matched");
    for (name, path) in &cases {
        let source = NowPlaying::new(7, path.clone());
        assert_eq!(before(path, ""), after(&source, ""));
        for cold in [false, true] {
            for i in 0..24 {
                let n = if cold { 128 } else { 6000 };
                let a = || run(|j| before(black_box(path), tags[j % 4]), n);
                let b = || {
                    if cold {
                        let sources = (0..n)
                            .map(|j| NowPlaying::new(j as u64, path.clone()))
                            .collect::<Vec<_>>();
                        run(|j| after(black_box(&sources[j]), tags[j % 4]), n)
                    } else {
                        run(|j| after(black_box(&source), tags[j % 4]), n)
                    }
                };
                let (kind, x, y) = match i % 3 {
                    0 => ("AB", a(), b()),
                    1 => ("BA", b(), a()),
                    _ => ("AA", a(), a()),
                };
                let expected = if cold || name == &"relative" { n } else { 0 };
                assert_eq!(x.1, if kind == "BA" { expected } else { n });
                assert_eq!(y.1, if kind == "AB" { expected } else { n });
                println!(
                    "{name},{cold},{i},{kind},{n},{},{},{},{}",
                    x.0, y.0, x.1, y.1
                );
            }
        }
    }
}
