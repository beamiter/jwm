use std::{
    fs,
    os::unix::net::UnixStream,
    sync::mpsc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use super::{Cancellation, run_worker};

// The native lifecycle test runs alone in a mapped, idle X11 process. Linux
// truncates the worker's pthread name to the first 15 bytes in task/<tid>/comm.
pub(super) fn worker_resources() -> (usize, usize, usize) {
    let threads = fs::read_dir("/proc/self/task")
        .unwrap()
        .flatten()
        .filter_map(|entry| fs::read(entry.path().join("comm")).ok())
        .filter(|name| name == b"jwm-files-bookm\n")
        .count();
    let mut watches = 0;
    let mut sockets = 0;
    for target in fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .filter_map(|entry| fs::read_link(entry.path()).ok())
    {
        let name = target.as_os_str().as_encoded_bytes();
        watches += usize::from(name == b"anon_inode:inotify");
        sockets += usize::from(name.starts_with(b"socket:["));
    }
    (threads, watches, sockets)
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
        run_worker(&path, &worker_stop, &Cancellation::default(), |data| {
            published.send(data).unwrap();
            if let Some(gate) = gate.take() {
                gate.recv().unwrap();
            }
        });
    });

    let receive = || {
        snapshots
            .recv_timeout(Duration::from_secs(8))
            .unwrap()
            .unwrap()
    };
    assert_eq!(receive()[0].path, std::path::Path::new("/before"));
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
    assert_eq!(receive()[0].path, std::path::Path::new("/after"));
    drop(stop);
    worker.join().unwrap();
    fs::remove_dir_all(config).unwrap();
}
