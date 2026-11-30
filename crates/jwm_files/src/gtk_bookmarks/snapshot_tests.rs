use super::*;
use std::{os::unix::fs::symlink, sync::mpsc, thread};

const TIMEOUT: Duration = Duration::from_secs(10);

#[test]
fn replacement_during_load_never_publishes_the_obsolete_leaf() {
    // Exercise both early returns (missing and nonregular), and the window
    // after a successful descriptor read but before the final path lookup.
    for case in ["missing", "symlink", "after-read"] {
        let config =
            std::env::temp_dir().join(format!("jwm-snapshot-{case}-{}", std::process::id()));
        let parent = config.join("gtk-3.0");
        fs::create_dir_all(&parent).unwrap();
        let source = parent.join("bookmarks");
        let staged = config.join("staged");
        fs::write(&staged, b"file:///keep Latest").unwrap();
        match case {
            "missing" => {}
            "symlink" => symlink(&staged, &source).unwrap(),
            _ => fs::write(&source, b"file:///obsolete Old").unwrap(),
        }
        let (peer, stop) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();
        let worker_config = config.clone();
        let worker = thread::spawn(move || {
            let mut lookups = 0;
            run_worker_with_metadata(
                &worker_config,
                &stop,
                &Cancellation::default(),
                IDENTITY_CHECK_INTERVAL,
                |file| {
                    lookups += 1;
                    if case == "after-read" && lookups == 2 {
                        fs::rename(&staged, file)?;
                    }
                    let observed = fs::symlink_metadata(file);
                    if case != "after-read" && lookups == 1 {
                        fs::rename(&staged, file)?;
                    }
                    observed
                },
                |data| tx.send(data).unwrap(),
            );
        });
        // The first publication matters: eventual convergence alone permits
        // an empty/error or obsolete row to reach GTK and evict focus.
        let first = rx.recv_timeout(TIMEOUT);
        drop(peer);
        worker.join().unwrap();
        fs::remove_dir_all(config).unwrap();
        assert_eq!(first.unwrap(), Ok(parse("file:///keep Latest")), "{case}");
    }
}

#[test]
fn external_hard_link_write_refreshes_an_expanded_subscription() {
    let config = std::env::temp_dir().join(format!("jwm-bookmark-alias-{}", std::process::id()));
    let parent = config.join("gtk-3.0");
    fs::create_dir_all(&parent).unwrap();
    let source = parent.join("bookmarks");
    let alias = config.join("writer");
    fs::write(&source, b"file:///keep First").unwrap();
    fs::hard_link(&source, &alias).unwrap();
    // Ensure the equal-length write changes the version even on a filesystem
    // with coarse timestamp resolution.
    fs::File::open(&source)
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH)
        .unwrap();
    let (peer, stop) = UnixStream::pair().unwrap();
    let (tx, rx) = mpsc::channel();
    let worker_config = config.clone();
    let worker = thread::spawn(move || {
        run_worker(&worker_config, &stop, &Cancellation::default(), |data| {
            tx.send(data).unwrap()
        });
    });
    assert_eq!(
        rx.recv_timeout(TIMEOUT).unwrap(),
        Ok(parse("file:///keep First"))
    );
    fs::write(alias, b"file:///keep Final").unwrap();
    let next = rx.recv_timeout(TIMEOUT);
    drop(peer);
    worker.join().unwrap();
    fs::remove_dir_all(config).unwrap();
    assert_eq!(next.unwrap(), Ok(parse("file:///keep Final")));
}
