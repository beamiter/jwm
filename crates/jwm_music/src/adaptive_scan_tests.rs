use super::*;
use std::sync::atomic::AtomicUsize;
use std::sync::{Barrier, Mutex, mpsc};

struct Fixture {
    base: PathBuf,
    root: PathBuf,
    library: Library,
}

impl Fixture {
    fn new(name: &str, count: usize) -> Self {
        let base =
            std::env::temp_dir().join(format!("music-adaptive-{name}-{}", std::process::id()));
        std::fs::create_dir(&base).unwrap();
        let root = base.join("music");
        std::fs::create_dir(&root).unwrap();
        for n in 0..count {
            std::fs::write(root.join(format!("{n}.wav")), b"old").unwrap();
        }
        let mut library = Library::open(&base.join("db")).unwrap();
        library.add_root(&root).unwrap();
        Self {
            base,
            root,
            library,
        }
    }

    fn paths(&self) -> Vec<PathBuf> {
        std::fs::read_dir(&self.root)
            .unwrap()
            .map(|row| row.unwrap().path())
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.base).unwrap();
    }
}

fn track(path: &Path) -> Track {
    Track {
        path: path.to_str().unwrap().into(),
        title: path.file_name().unwrap().to_str().unwrap().into(),
        artist: String::new(),
        album: String::new(),
        duration_seconds: None,
    }
}

#[test]
fn large_roots_require_an_explicit_finite_entry_budget() {
    assert_eq!(entry_budget(None).unwrap(), 100_000);
    assert_eq!(entry_budget(Some("1250000")).unwrap(), 1_250_000);
    for bad in ["0", "-1", "1250001", "", "unlimited"] {
        assert!(entry_budget(Some(bad)).is_err());
    }
}

#[test]
fn a_slow_first_probe_allows_refill_without_reordering_ids() {
    let mut f = Fixture::new("refill", 12);
    let paths = f.paths();
    let (send, recv) = mpsc::channel();
    let recv = Mutex::new(recv);
    let run = |path: &Path, _: &std::fs::File, _: &AtomicBool| {
        if path == paths[0] {
            recv.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        } else if path == paths[2] {
            send.send(()).unwrap();
        }
        Ok(track(path))
    };
    // Deliberately perturb unordered SELECTs. Insertion order must remain
    // explicit, even when the second slot finishes two files before the first.
    f.library
        .connection
        .execute_batch("PRAGMA reverse_unordered_selects=ON")
        .unwrap();
    let report = f
        .library
        .scan_with_extractor(
            &f.root,
            &AtomicBool::new(false),
            || Ok(()),
            ScanExtractor::Parallel(&run, &mut || 2),
        )
        .unwrap();
    assert_eq!(report.indexed, paths.len());
    let mut rows = f
        .library
        .connection
        .prepare("SELECT path FROM tracks ORDER BY id")
        .unwrap();
    assert_eq!(
        rows.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|s| PathBuf::from(s.unwrap()))
            .collect::<Vec<_>>(),
        paths
    );
}

#[test]
fn falling_budget_stops_refills_until_active_probes_drain() {
    let mut f = Fixture::new("downshift", 24);
    let width = AtomicUsize::new(4);
    let entered = Barrier::new(4);
    let live = AtomicUsize::new(0);
    let calls = AtomicUsize::new(0);
    let run = |path: &Path, _: &std::fs::File, _: &AtomicBool| {
        let current = live.fetch_add(1, Ordering::SeqCst) + 1;
        if calls.fetch_add(1, Ordering::SeqCst) < 4 {
            if current == 4 {
                width.store(1, Ordering::SeqCst);
            }
            entered.wait();
        } else {
            assert_eq!(current, 1);
        }
        live.fetch_sub(1, Ordering::SeqCst);
        Ok(track(path))
    };
    let report = f
        .library
        .scan_with_extractor(
            &f.root,
            &AtomicBool::new(false),
            || Ok(()),
            ScanExtractor::Parallel(&run, &mut || width.load(Ordering::SeqCst)),
        )
        .unwrap();
    assert_eq!(report.indexed, 24);
    assert_eq!(live.load(Ordering::SeqCst), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 24);
}

#[test]
fn probe_io_failure_and_late_in_place_edit_cannot_publish_or_delete_queue() {
    let mut f = Fixture::new("rollback", 4);
    let flag = AtomicBool::new(false);
    let paths = f.paths();
    let ok = |path: &Path, _: &std::fs::File, _: &AtomicBool| Ok(track(path));
    f.library
        .scan_with_probe(&f.root, &flag, || Ok(()), ok)
        .unwrap();
    let id = f.library.enqueue(&paths[0]).unwrap();
    let epoch = f
        .library
        .open_queued_session(Some(id))
        .unwrap()
        .session_epoch;
    let saved = QueuePlayback {
        queue_id: id,
        session_epoch: epoch,
        position_us: 123,
        state: "Paused".into(),
    };
    assert!(f.library.save_queue_playback(&saved).unwrap());
    let before = f.library.search("", 50).unwrap();
    for path in &paths {
        std::fs::write(path, b"changed").unwrap();
    }
    for io_error in [true, false] {
        let run = |path: &Path, _: &std::fs::File, _: &AtomicBool| -> Result<Track> {
            if io_error && path == paths[0] {
                return Err(std::io::Error::from_raw_os_error(libc::EMFILE).into());
            }
            if !io_error && path == paths[3] {
                // Width one means the first file is already staged and closed.
                std::fs::write(&paths[0], b"late in-place rewrite")?;
            }
            Ok(track(path))
        };
        let error = f
            .library
            .scan_with_extractor(
                &f.root,
                &flag,
                || Ok(()),
                ScanExtractor::Parallel(&run, &mut || 1),
            )
            .unwrap_err();
        if io_error {
            assert_eq!(
                error
                    .downcast_ref::<std::io::Error>()
                    .unwrap()
                    .raw_os_error(),
                Some(libc::EMFILE)
            );
        } else {
            assert!(
                error.to_string().contains("changed before publication"),
                "{error}"
            );
        }
        assert!(f.library.connection.is_autocommit());
        assert_eq!(f.library.search("", 50).unwrap(), before);
        assert_eq!(f.library.queue().unwrap()[0].id, id);
        let persisted: (i64, i64, i64, String) = f
            .library
            .connection
            .query_row(
                "SELECT queue_id,session_epoch,position_us,state FROM queue_playback",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(persisted, (id, epoch, 123, "Paused".into()));
    }
    let retry = f
        .library
        .scan_with_probe(&f.root, &flag, || Ok(()), ok)
        .unwrap();
    assert_eq!((retry.indexed, retry.removed), (4, 0));
}
