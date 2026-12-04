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
        thread::sleep(Duration::from_millis(40));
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
