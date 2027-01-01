#![allow(dead_code)]
use jwm_content_core::FileVersion;
use std::{
    fs::{self, File},
    io::Write,
    os::{
        fd::AsRawFd,
        unix::{
            fs::{DirBuilderExt, PermissionsExt},
            net::UnixDatagram,
        },
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
mod resume;
mod thumbnail;
mod gst {
    pub struct ClockTime;
    impl ClockTime {
        pub fn try_from_seconds_f64(t: f64) -> Result<Self, ()> {
            if (0. ..1e9).contains(&t) {
                Ok(Self)
            } else {
                Err(())
            }
        }
    }
}
struct LocalSource {
    path: PathBuf,
    version: FileVersion,
    stamp: Vec<u8>,
    file: File,
    display_path_only: bool,
}
struct Source {
    id: u64,
    local: LocalSource,
}
impl Source {
    fn local(&self) -> Option<&LocalSource> {
        Some(&self.local)
    }
}
struct Inner {
    source: Mutex<Option<Source>>,
}
struct Engine {
    inner: Inner,
}
impl Engine {
    fn source_generation(&self) -> Option<u64> {
        self.inner
            .source
            .lock()
            .ok()
            .and_then(|s| s.as_ref().map(|s| s.id))
    }
    fn decoded_frames(&self) -> u64 {
        1
    }
    fn new(path: &Path, id: u64) -> Self {
        let file = File::open(path).unwrap();
        let metadata = file.metadata().unwrap();
        Self {
            inner: Inner {
                source: Mutex::new(Some(Source {
                    id,
                    local: LocalSource {
                        path: path.to_owned(),
                        version: FileVersion::from(&metadata),
                        stamp: resume::stamp(&metadata),
                        file,
                        display_path_only: false,
                    },
                })),
            },
        }
    }
}
fn make(root: &Path) -> (thumbnail::Thumbnailer, UnixDatagram, PathBuf, PathBuf) {
    let modes = root.join("modes");
    let wrapper = root.join("wrapper");
    let quote = |p: &Path| {
        let p = p.to_str().unwrap();
        assert!(!p.contains(char::from(39)));
        format!("'{}'", p)
    };
    // Fixture paths are controlled and contain no quotes.
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$1\" >> {}\nexec {} \"$@\"\n",
            quote(&modes),
            quote(&std::env::current_exe().unwrap())
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let (tx, rx) = UnixDatagram::pair().unwrap();
    rx.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    (
        thumbnail::Thumbnailer::with_executable_and_wake(wrapper.clone(), Some(tx)).unwrap(),
        rx,
        modes,
        wrapper,
    )
}
fn fetch(
    worker: &thumbnail::Thumbnailer,
    rx: &UnixDatagram,
    engine: &Engine,
    t: f64,
    early: bool,
) -> thumbnail::Thumbnail {
    if early {
        assert!(worker.request_cached(engine, t).unwrap());
    } else {
        worker.request(engine, t).unwrap();
    }
    assert_eq!(rx.recv(&mut [0]).unwrap(), 1);
    worker.poll(engine).unwrap().unwrap()
}
fn main() {
    let args = std::env::args().collect::<Vec<_>>();
    if args.get(1).is_some_and(|s| s == "--thumbnail-validate") {
        if thumbnail::run_validation(&args[2], Path::new(&args[3])).is_err() {
            std::process::exit(1)
        }
        return;
    }
    if args.get(1).is_some_and(|s| s == "--thumbnail-worker") {
        // Deliberately synthetic packet; real validation subprocess remains
        // production code. Exact fixture bytes encode the target time.
        let t = args[2].parse::<f64>().unwrap();
        let mut packet = b"JWMTILE1".to_vec();
        packet.extend_from_slice(&160u32.to_le_bytes());
        packet.extend_from_slice(&90u32.to_le_bytes());
        packet.extend_from_slice(&((t * 1e9) as u64).to_le_bytes());
        packet.resize(57624, (t * 10.) as u8);
        std::io::stdout().write_all(&packet).unwrap();
        return;
    }
    let root = std::env::temp_dir().join(format!("jwm-cached-hover-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let path = root.join("source");
    fs::write(&path, b"owned synthetic source").unwrap();
    let engine = Engine::new(&path, 1);
    let (mut worker, rx, modes, wrapper) = make(&root);
    let count = || {
        fs::read_to_string(&modes)
            .unwrap_or_default()
            .lines()
            .count()
    };
    assert!(!worker.request_cached(&engine, 1.).unwrap());
    assert_eq!(count(), 0);
    let frame = fetch(&worker, &rx, &engine, 1., false);
    assert_eq!(count(), 1);
    let observed = fetch(&worker, &rx, &engine, 1., true);
    assert_eq!(frame.rgba.as_ref(), observed.rgba.as_ref());
    assert_eq!(
        frame.actual_seconds.to_bits(),
        observed.actual_seconds.to_bits()
    );
    assert_eq!(count(), 2);
    assert_eq!(
        fs::read_to_string(&modes).unwrap().lines().last().unwrap(),
        "--thumbnail-validate"
    );
    assert!(!worker.request_cached(&engine, 1.000001).unwrap());
    assert_eq!(count(), 2);
    let other = Engine::new(&path, 2);
    assert!(!worker.request_cached(&other, 1.).unwrap());
    if args.get(1).is_some_and(|s| s == "bench") {
        for trial in 0..24 {
            let control = trial % 4 >= 2;
            let mut ms = [0.; 2];
            for arm in [trial % 2, 1 - trial % 2] {
                worker.cancel();
                let start = Instant::now();
                if arm == 0 || control {
                    std::thread::sleep(Duration::from_millis(120));
                }
                let result = fetch(&worker, &rx, &engine, 1., arm != 0 && !control);
                assert_eq!(result.rgba.as_ref(), frame.rgba.as_ref());
                assert_eq!(
                    result.actual_seconds.to_bits(),
                    frame.actual_seconds.to_bits()
                );
                ms[arm] = start.elapsed().as_secs_f64() * 1000.;
            }
            println!("PAIR,{trial},{control},{},{}", ms[0], ms[1]);
        }
    } else {
        // Executable replacement makes an advisory cache key stale. A
        // cache-only request must not launch a decoder, even on this race.
        let replacement = root.join("replacement-wrapper");
        fs::copy(&wrapper, &replacement).unwrap();
        fs::set_permissions(&replacement, fs::Permissions::from_mode(0o700)).unwrap();
        fs::rename(&replacement, &wrapper).unwrap();
        let before = count();
        assert!(worker.request_cached(&engine, 1.).unwrap());
        // Wait for the worker to consume and clear the hint, with no packet.
        rx.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        assert!(rx.recv(&mut [0]).is_err());
        assert_eq!(count(), before);
        rx.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        assert!(!worker.request_cached(&engine, 1.).unwrap());
        let _ = fetch(&worker, &rx, &engine, 1., false);
        assert_eq!(count(), before + 1);
        let replacement = root.join("new-source");
        fs::write(&replacement, b"new").unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert!(worker.request_cached(&engine, 1.).unwrap());
        assert_eq!(rx.recv(&mut [0]).unwrap(), 1);
        assert!(worker.poll(&engine).unwrap().is_err());
        assert_eq!(
            fs::read_to_string(&modes).unwrap().lines().last().unwrap(),
            "--thumbnail-validate"
        );
        assert!(!worker.request_cached(&engine, 1.).unwrap());
        println!(
            "CONTROL cold miss, exact hit, nonalias, new source, stale executable advisory miss without spawn, changed-source rejection PASS"
        );
    }
    worker.shutdown();
    std::thread::sleep(Duration::from_millis(50));
    fs::remove_dir_all(root).unwrap();
}
