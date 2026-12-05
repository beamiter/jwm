//! Process-level acceptance for headless indexing and recovery.

use jwm_file_core::Cancellation;
use jwm_knowledge::{store::Store, text_index::TextIndex, text_workspace};
use std::{
    fs::{self, DirBuilder},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const OBSERVATION_INTERVAL: Duration = Duration::from_millis(40);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "jwm-content-service-{}-{nonce}",
            std::process::id()
        ));
        DirBuilder::new().mode(0o700).create(&directory).unwrap();
        Self(directory)
    }

    fn service(&self, state: &Path) -> Service {
        Service(
            self.command(env!("CARGO_BIN_EXE_jwm-contentd"), state)
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("WAYLAND_SOCKET")
                .env_remove("DBUS_SESSION_BUS_ADDRESS")
                .spawn()
                .unwrap(),
        )
    }

    fn command(&self, binary: &str, state: &Path) -> Command {
        let mut command = Command::new(binary);
        command
            .env("XDG_DATA_HOME", self.0.join("data"))
            .env("XDG_STATE_HOME", state)
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("XDG_CACHE_HOME", self.0.join("cache"))
            .stdin(Stdio::null());
        command
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Service(Child);

impl Drop for Service {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn until(description: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(12);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "content service timed out: {description}"
        );
        thread::sleep(OBSERVATION_INTERVAL);
    }
}

#[test]
fn service_reconciles_and_recovers_with_no_files_window_or_display() {
    let fixture = Fixture::new();
    let state = fixture.0.join("state");
    let source = fixture.0.join("authorized");
    let unindexed = fixture.0.join("unindexed");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&unindexed).unwrap();
    let document = source.join("note.md");
    fs::write(&document, "# Entry\ninitial-service-marker\n").unwrap();
    fs::write(unindexed.join("unindexed.md"), "not-opted-in-marker\n").unwrap();

    let mut store = Store::at(&fixture.0.join("data/jwm/knowledge")).unwrap();
    let space = store.create_space("Headless service acceptance").unwrap();
    text_workspace::attach_root(&mut store, space, &source).unwrap();
    text_workspace::attach_root(&mut store, space, &unindexed).unwrap();
    let root = store
        .roots(space)
        .unwrap()
        .into_iter()
        .find(|root| root.path == source)
        .unwrap();
    let index = TextIndex::at(&state.join("jwm/knowledge-content-index")).unwrap();
    let cancel = Cancellation::default();
    index.rebuild(&store, space, &root, &cancel).unwrap();
    let original = index.index_revision(&store, space, &root).unwrap().unwrap();

    let mut running = fixture.service(&state);
    until("initial reconciliation", || {
        assert!(
            running.0.try_wait().unwrap().is_none(),
            "service exited during startup"
        );
        index
            .index_revision(&store, space, &root)
            .is_ok_and(|revision| {
                revision
                    .as_ref()
                    .is_some_and(|revision| *revision != original)
            })
            && store
                .pending_index_refreshes(space)
                .is_ok_and(|jobs| jobs.is_empty())
    });
    let mut duplicate = fixture.service(&fixture.0.join("other-state"));
    until("duplicate service exits", || {
        duplicate.0.try_wait().unwrap().is_some_and(|status| {
            assert!(status.success(), "duplicate daemon exited with {status}");
            true
        })
    });

    let has_hit = |query| {
        index
            .search(&store, space, query, &cancel)
            .is_ok_and(|search| search.hits.len() == 1)
    };
    fs::write(&document, "# Entry\nchanged-without-a-window\n").unwrap();
    until("headless in-place update published", || {
        has_hit("changed-without-a-window")
    });
    assert!(!has_hit("initial-service-marker"));
    assert!(!has_hit("not-opted-in-marker"));

    running.0.kill().unwrap();
    running.0.wait().unwrap();
    fs::write(&document, "# Entry\nchanged-while-service-down\n").unwrap();
    store.request_index_refresh(space, &root).unwrap();
    let mut restarted = fixture.service(&state);
    until("saved request resumed after process exit", || {
        assert!(
            restarted.0.try_wait().unwrap().is_none(),
            "restarted service exited"
        );
        has_hit("changed-while-service-down")
            && store
                .pending_index_refreshes(space)
                .is_ok_and(|jobs| jobs.is_empty())
    });
    assert!(!has_hit("changed-without-a-window"));
    store.revoke_root(space, &source).unwrap();
    assert!(index.index_revision(&store, space, &root).is_err());
    assert!(!has_hit("changed-while-service-down"));
}

#[test]
#[ignore = "opt-in save-to-search latency measurement with a real headless daemon"]
fn saved_lightweight_files_become_searchable_within_two_seconds_when_idle() {
    const SAMPLES: usize = 32;
    const MAX_P95: Duration = Duration::from_secs(2);
    let fixture = Fixture::new();
    let state = fixture.0.join("state");
    let source = fixture.0.join("research");
    fs::create_dir(&source).unwrap();
    let existing = source.join("note.md");
    fs::write(&existing, "# Entry\ninitial timing fixture\n").unwrap();

    let mut store = Store::at(&fixture.0.join("data/jwm/knowledge")).unwrap();
    let space = store.create_space("Idle save acceptance").unwrap();
    text_workspace::attach_root(&mut store, space, &source).unwrap();
    let root = store.roots(space).unwrap().remove(0);
    let index = TextIndex::at(&state.join("jwm/knowledge-content-index")).unwrap();
    let cancel = Cancellation::default();
    assert_eq!(
        index
            .rebuild(&store, space, &root, &cancel)
            .unwrap()
            .indexed,
        1
    );
    let initial = index.index_revision(&store, space, &root).unwrap().unwrap();
    let mut service = fixture.service(&state);
    until("complete startup reconciliation before timing", || {
        assert!(service.0.try_wait().unwrap().is_none(), "service exited");
        index
            .index_revision(&store, space, &root)
            .is_ok_and(|revision| revision.is_some_and(|revision| revision != initial))
            && store
                .pending_index_refreshes(space)
                .is_ok_and(|jobs| jobs.is_empty())
    });

    let mut timings = Vec::with_capacity(SAMPLES);
    for sample in 0..SAMPLES {
        // Let the service return to its idle interval, then spread saves
        // across different phases of that interval, reproducibly.
        let delay_ms = 270 + (173 + sample as u64 * 419) % 1000;
        thread::sleep(Duration::from_millis(delay_ms));
        let query = format!("idle-save-marker-{sample:02}");
        let body = format!("# Lightweight source\n{query}\n");
        let saved_path = match sample % 3 {
            0 => {
                let path = source.join(format!("created-{sample:02}.txt"));
                fs::write(&path, &body).unwrap();
                path
            }
            1 => {
                fs::write(&existing, &body).unwrap();
                existing.clone()
            }
            _ => {
                let temporary = source.join(".note-save.tmp");
                fs::write(&temporary, &body).unwrap();
                fs::rename(temporary, &existing).unwrap();
                existing.clone()
            }
        };
        let saved = Instant::now();
        until(&query, || {
            assert!(service.0.try_wait().unwrap().is_none(), "service exited");
            index
                .search(&store, space, &query, &cancel)
                .is_ok_and(|search| search.hits.len() == 1 && search.hits[0].path() == saved_path)
        });
        timings.push(saved.elapsed());
    }

    timings.sort_unstable();
    let percentile = |percentage: usize| timings[(SAMPLES * percentage).div_ceil(100) - 1];
    let milliseconds = |duration: Duration| duration.as_secs_f64() * 1000.0;
    let p95 = percentile(95);
    eprintln!(
        "knowledge-save-to-search backend=headless release={} samples={SAMPLES} poll_ms={} \
         p50_ms={:.3} p95_ms={:.3} max_ms={:.3}",
        !cfg!(debug_assertions),
        OBSERVATION_INTERVAL.as_millis(),
        milliseconds(percentile(50)),
        milliseconds(p95),
        milliseconds(*timings.last().unwrap()),
    );
    assert!(
        p95 <= MAX_P95,
        "save-to-search P95 {p95:?} exceeded {MAX_P95:?}"
    );
}

#[test]
#[ignore = "requires an isolated native display and D-Bus session"]
fn files_starts_contentd_and_indexing_survives_files_exit() {
    use std::fs::TryLockError;

    let fixture = Fixture::new();
    let state = fixture.0.join("state");
    let source = fixture.0.join("research");
    fs::create_dir(&source).unwrap();
    let document = source.join("note.md");
    fs::write(&document, "opening-knowledge-citation\n").unwrap();
    let data = fixture.0.join("data/jwm/knowledge");
    let mut store = Store::at(&data).unwrap();
    let space = store.create_space("On-demand service acceptance").unwrap();
    text_workspace::attach_root(&mut store, space, &source).unwrap();
    let root = store.roots(space).unwrap().remove(0);
    let cancel = Cancellation::default();
    let note =
        text_workspace::register_text(&mut store, space, &source, Path::new("note.md"), &cancel)
            .unwrap();
    let id = "0123456789abcdef0123456789abcdef";
    text_workspace::capture_selection(
        &mut store,
        space,
        &note,
        text_workspace::CaptureSelection {
            request_id: id,
            range: 0..7,
            comment: "open a real Files knowledge window",
            markdown_hint: None,
        },
    )
    .unwrap();
    let index = TextIndex::at(&state.join("jwm/knowledge-content-index")).unwrap();
    index.rebuild(&store, space, &root, &cancel).unwrap();
    let uri = jwm_markdown::references::excerpt_uri(id).unwrap();

    let mut files = Service(
        fixture
            .command(env!("CARGO_BIN_EXE_jwm-files"), &state)
            .args(["--open-anchor", &uri])
            .spawn()
            .unwrap(),
    );
    until("Files automatically starts the daemon", || {
        assert!(
            files.0.try_wait().unwrap().is_none(),
            "Files exited before launch"
        );
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(data.join("contentd.lock"))
            .is_ok_and(|lease| matches!(lease.try_lock(), Err(TryLockError::WouldBlock)))
    });
    files.0.kill().unwrap();
    files.0.wait().unwrap();
    fs::write(&document, "updated-with-files-stopped\n").unwrap();
    until("daemon indexes after Files exits", || {
        index
            .search(&store, space, "updated-with-files-stopped", &cancel)
            .is_ok_and(|search| search.hits.len() == 1)
    });
    store.revoke_root(space, &source).unwrap();
}
