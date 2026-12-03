use std::{
    fs,
    os::unix::net::UnixStream,
    path::Path,
    sync::mpsc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use super::{BookmarkTarget, Cancellation, run_worker_with_metadata};

// The native lifecycle test runs alone in a mapped, idle X11 process. Linux
// truncates the worker's pthread name to the first 15 bytes in task/<tid>/comm.
pub(super) fn worker_resources(config: &Path) -> (usize, usize, usize, usize) {
    let threads = fs::read_dir("/proc/self/task")
        .unwrap()
        .flatten()
        .filter_map(|entry| fs::read(entry.path().join("comm")).ok())
        .filter(|name| name == b"jwm-files-bookm\n")
        .count();
    let mut watches = 0;
    let mut sockets = 0;
    let mut config_fds = 0;
    for target in fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .filter_map(|entry| fs::read_link(entry.path()).ok())
    {
        let name = target.as_os_str().as_encoded_bytes();
        watches += usize::from(name == b"anon_inode:inotify");
        sockets += usize::from(name.starts_with(b"socket:["));
        config_fds += usize::from(target.starts_with(config));
    }
    (threads, watches, sockets, config_fds)
}

#[test]
#[ignore = "fills a private Linux inotify queue up to the host's configured limit"]
fn real_queue_overflow_reloads_snapshot_after_target_event_is_lost() {
    let limit: usize = fs::read_to_string("/proc/sys/fs/inotify/max_queued_events")
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        limit <= 65_536,
        "run this stress case on a host with a smaller queue"
    );
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let config = std::env::temp_dir().join(format!("jwm-overflow-{}-{nonce}", std::process::id()));
    fs::create_dir(&config).unwrap();
    let dir = config.join("gtk-3.0");
    fs::create_dir(&dir).unwrap();
    let source = dir.join("bookmarks");
    fs::write(&source, b"file:///before\n").unwrap();
    let (stop, worker_stop) = UnixStream::pair().unwrap();
    let (published, snapshots) = mpsc::channel();
    let (resume, gate) = mpsc::channel();
    let path = config.clone();
    let worker = std::thread::spawn(move || {
        let mut gate = Some(gate);
        run_worker_with_metadata(
            &path,
            &worker_stop,
            &Cancellation::default(),
            // The eight-second receive must succeed through inotify before
            // periodic identity reconciliation can discover the change.
            Duration::from_secs(60),
            |path| fs::symlink_metadata(path),
            |data| {
                published.send(data).unwrap();
                if let Some(gate) = gate.take() {
                    gate.recv().unwrap();
                }
            },
        );
    });

    let receive = || {
        snapshots
            .recv_timeout(Duration::from_secs(8))
            .unwrap()
            .unwrap()
    };
    assert_eq!(
        receive()[0].target,
        BookmarkTarget::Native("/before".into())
    );
    // The watch is armed and its sole reader is held in the first publish.
    // Alternating event masks prevent coalescing; the final change to
    // "bookmarks" happens only after the unrelated events saturate the queue.
    let unrelated = dir.join("unrelated");
    for _ in 0..=limit / 2 {
        fs::write(&unrelated, []).unwrap();
        fs::remove_file(&unrelated).unwrap();
    }
    fs::write(&source, b"file:///after\n").unwrap();
    resume.send(()).unwrap();
    assert_eq!(receive()[0].target, BookmarkTarget::Native("/after".into()));
    drop(stop);
    worker.join().unwrap();
    fs::remove_dir_all(config).unwrap();
}

#[test]
fn failed_watch_setup_recovers_and_its_retry_is_interruptible() {
    use super::{BookmarkError, parse};
    use std::os::unix::fs::symlink;

    let config = std::env::temp_dir().join(format!("jwm-watch-retry-{}", std::process::id()));
    fs::create_dir(&config).unwrap();
    let gtk = config.join("gtk-3.0");
    // A real ELOOP from opening the watch target, even for a privileged runner.
    symlink("gtk-3.0", &gtk).unwrap();
    let timeout = Duration::from_secs(5);
    for (repair, interval) in [
        (false, Duration::from_secs(60)),
        (true, Duration::from_millis(50)),
    ] {
        let (peer, stop) = UnixStream::pair().unwrap();
        let (tx, snapshots) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let path = config.clone();
        let worker = std::thread::spawn(move || {
            run_worker_with_metadata(
                &path,
                &stop,
                &Cancellation::default(),
                interval,
                |file| fs::symlink_metadata(file),
                |data| tx.send(data).unwrap(),
            );
            finished.send(()).unwrap();
        });
        assert_eq!(
            snapshots.recv_timeout(timeout).unwrap(),
            Err(BookmarkError::Unavailable)
        );
        if repair {
            // Publish a complete directory without a missing-file window.
            let ready = config.join("ready");
            fs::create_dir(&ready).unwrap();
            fs::write(ready.join("bookmarks"), b"file:///after").unwrap();
            let next = config.join("next");
            symlink("ready", &next).unwrap();
            fs::rename(next, &gtk).unwrap();
            assert_eq!(
                snapshots.recv_timeout(timeout).unwrap(),
                Ok(parse("file:///after"))
            );
        }
        drop(peer);
        // On the first pass the retry timeout is twelve times this bound.
        done.recv_timeout(timeout).unwrap();
        worker.join().unwrap();
    }
    fs::remove_dir_all(config).unwrap();
}

#[test]
fn armed_worker_retries_read_after_fd_pressure_eases() {
    use std::process::Command;

    const CHILD: &str = "JWM_BOOKMARK_FD_PRESSURE_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let test =
            "gtk_bookmarks::resource_tests::armed_worker_retries_read_after_fd_pressure_eases";
        let output = Command::new("prlimit")
            .arg("--nofile=64:64")
            .arg("--")
            .arg(std::env::current_exe().unwrap())
            .args([test, "--exact", "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains(&format!("test {test} ... ok")),
            "isolated FD-pressure test: {output:?}"
        );
        return;
    }

    let dir = std::env::temp_dir().join(format!("jwm-watch-emfile-{}", std::process::id()));
    let gtk = dir.join("gtk-3.0");
    fs::create_dir_all(&gtk).unwrap();
    fs::write(gtk.join("bookmarks"), b"file:///keep").unwrap();
    let (peer, stop) = UnixStream::pair().unwrap();
    let (tx, snapshots) = mpsc::channel();
    let mut held = Vec::new();
    loop {
        match fs::File::open("/dev/null") {
            Ok(file) => {
                held.push(file);
                assert!(held.len() <= 64, "missing child FD limit");
            }
            Err(error) => {
                assert_eq!(error.raw_os_error(), Some(24)); // Linux EMFILE
                break;
            }
        }
    }
    // Enough for the parent and inotify, but not the extra verified-read FDs.
    held.truncate(held.len() - 2);
    let path = dir.clone();
    let worker = std::thread::spawn(move || {
        run_worker_with_metadata(
            &path,
            &stop,
            &Cancellation::default(),
            Duration::from_millis(50),
            |file| fs::symlink_metadata(file),
            |data| {
                if !held.is_empty() {
                    assert!(data.is_err());
                    assert_eq!(
                        worker_resources(&path).1,
                        1,
                        "watch is armed during failed read"
                    );
                    held.clear(); // No change to the watched file or directory.
                }
                tx.send(data).unwrap();
            },
        );
    });
    let timeout = Duration::from_secs(4);
    assert!(snapshots.recv_timeout(timeout).unwrap().is_err());
    let recovered = snapshots.recv_timeout(timeout);
    drop(peer);
    worker.join().unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert_eq!(
        recovered.unwrap().unwrap()[0].target,
        BookmarkTarget::Native("/keep".into())
    );
}
