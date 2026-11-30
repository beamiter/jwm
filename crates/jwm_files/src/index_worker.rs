//! A bounded process-local cache of watched root indexes. Each connection
//! and all filesystem reads stay on its owner thread.
mod cache;

use futures_channel::oneshot;
use jwm_file_core::{Cancellation, FileIdentity, WalkOptions, WalkSummary};
use jwm_file_index::{IndexError, IndexScope, IndexedItem, SearchCursor, SearchOrder, SearchPage};
use std::cell::RefCell;
use std::io;
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex, Weak,
    mpsc::{self, SyncSender, TrySendError},
};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) type SearchReply = Result<SearchPage, IndexError>;
pub(crate) type Ready = oneshot::Receiver<Result<WalkSummary, IndexError>>;
pub(crate) type RevealReply = Result<Option<IndexedItem>, IndexError>;

enum Request {
    Prepare {
        force: bool,
        cancel: Cancellation,
        reply: oneshot::Sender<Result<WalkSummary, IndexError>>,
    },
    Query {
        literal: String,
        after: Option<SearchCursor>,
        order: SearchOrder,
        cancel: Cancellation,
        reply: oneshot::Sender<SearchReply>,
    },
    Reveal {
        raw: Vec<u8>,
        shown_scope: IndexScope,
        cancel: Cancellation,
        reply: oneshot::Sender<RevealReply>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Busy {
    Pending,
    Stopped,
}

#[derive(Default)]
struct Published {
    scope: Option<IndexScope>,
    limited_monitoring: bool,
}

struct Service {
    root: PathBuf,
    identity: FileIdentity,
    requests: SyncSender<Request>,
    published: Arc<Mutex<Published>>,
}

// Keep just the most recently attached root for fast reopen. Other roots
// live only while a surface owns them. Idle connections and watches expire.
struct Services {
    recent: Option<Arc<Service>>,
    live: Vec<Weak<Service>>,
}
static SERVICES: Mutex<Services> = Mutex::new(Services {
    recent: None,
    live: Vec::new(),
});
const MAX_ACTIVE_ROOTS: usize = 4;
const IDLE: Duration = Duration::from_secs(30);
const ROOT_SLOT: i64 = 1;
const OPTIONS: WalkOptions = WalkOptions {
    entries: 160_000,
    directories: 8_192,
    depth: 48,
    show_hidden: false,
};

pub(crate) struct IndexWorker {
    service: Arc<Service>,
    cancel: Cancellation,
    query_cancel: RefCell<Option<Cancellation>>,
}

impl IndexWorker {
    pub(crate) fn start(
        selected_root: PathBuf,
        expected_identity: FileIdentity,
    ) -> io::Result<(Self, Ready)> {
        let mut services = SERVICES.lock().unwrap_or_else(|poison| poison.into_inner());
        let existing = services
            .live
            .iter()
            .filter_map(Weak::upgrade)
            .find(|service| service.root == selected_root && service.identity == expected_identity);
        let service = match existing {
            Some(service) => service,
            None => {
                services.recent.take();
                services.live.retain(|service| service.strong_count() > 0);
                if services.live.len() >= MAX_ACTIVE_ROOTS {
                    return Err(io::Error::other("too many active search roots"));
                }
                let (send, requests) = mpsc::sync_channel(8);
                let published = Arc::new(Mutex::new(Published::default()));
                let service = Arc::new(Service {
                    root: selected_root.clone(),
                    identity: expected_identity,
                    requests: send,
                    published: published.clone(),
                });
                let token = Arc::downgrade(&service);
                thread::Builder::new()
                    .name("jwm-file-index".to_owned())
                    .spawn(move || {
                        serve(selected_root, expected_identity, requests, token, published);
                    })?;
                services.live.push(Arc::downgrade(&service));
                service
            }
        };
        services.recent = Some(service.clone());
        drop(services);
        let worker = Self {
            service,
            cancel: Cancellation::default(),
            query_cancel: Default::default(),
        };
        let ready = worker
            .prepare(false)
            .map_err(|_| io::Error::other("search worker is busy"))?;
        Ok((worker, ready))
    }

    fn prepare(&self, force: bool) -> Result<Ready, Busy> {
        let (reply, receive) = oneshot::channel();
        self.send(Request::Prepare {
            force,
            cancel: self.cancel.clone(),
            reply,
        })?;
        Ok(receive)
    }

    /// The GTK thread reads a published token only. Work and callbacks never
    /// take place under this mutex.
    pub(crate) fn is_stale(&self, shown: IndexScope) -> bool {
        self.service
            .published
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .scope
            != Some(shown)
    }

    pub(crate) fn limited_monitoring(&self) -> bool {
        self.service
            .published
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .limited_monitoring
    }

    pub(crate) fn refresh(&self, shown: Option<IndexScope>) -> Result<Ready, Busy> {
        self.cancel_query();
        // An already-published update can be displayed immediately. An explicit
        // rescan of the current generation still performs a full verified walk.
        let updated = shown.is_some_and(|scope| self.is_stale(scope));
        self.prepare(!updated || self.limited_monitoring())
    }

    pub(crate) fn cancel_query(&self) {
        if let Some(cancel) = self.query_cancel.take() {
            cancel.cancel();
        }
    }

    pub(crate) fn query(
        &self,
        literal: String,
        after: Option<SearchCursor>,
        order: SearchOrder,
    ) -> Result<oneshot::Receiver<SearchReply>, Busy> {
        self.cancel_query();
        let cancel = Cancellation::default();
        let (reply, receive) = oneshot::channel();
        self.send(Request::Query {
            literal,
            after,
            order,
            cancel: cancel.clone(),
            reply,
        })?;
        self.query_cancel.replace(Some(cancel));
        Ok(receive)
    }

    pub(crate) fn reveal(
        &self,
        raw: Vec<u8>,
        shown_scope: IndexScope,
    ) -> Result<oneshot::Receiver<RevealReply>, Busy> {
        let (reply, receive) = oneshot::channel();
        self.send(Request::Reveal {
            raw,
            shown_scope,
            cancel: self.cancel.clone(),
            reply,
        })?;
        Ok(receive)
    }

    fn send(&self, request: Request) -> Result<(), Busy> {
        self.service
            .requests
            .try_send(request)
            .map_err(|e| match e {
                TrySendError::Full(_) => Busy::Pending,
                TrySendError::Disconnected(_) => Busy::Stopped,
            })
    }
}

impl Drop for IndexWorker {
    fn drop(&mut self) {
        self.cancel_query();
        self.cancel.cancel();
    }
}

fn serve(
    root: PathBuf,
    identity: FileIdentity,
    requests: mpsc::Receiver<Request>,
    token: Weak<Service>,
    published: Arc<Mutex<Published>>,
) {
    let publish = |index: &cache::RootIndex| {
        *published.lock().unwrap_or_else(|e| e.into_inner()) = Published {
            scope: index.published_scope(),
            limited_monitoring: index.limited_monitoring(),
        };
    };
    let mut index: Option<cache::RootIndex> = None;
    let mut last_request = Instant::now();
    loop {
        let request = match requests.recv_timeout(Duration::from_millis(200)) {
            Ok(request) => request,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let mut services = SERVICES.lock().unwrap_or_else(|poison| poison.into_inner());
                if services.recent.as_ref().is_some_and(|hot| {
                    Weak::ptr_eq(&token, &Arc::downgrade(hot)) && Arc::strong_count(hot) == 1
                }) {
                    if last_request.elapsed() >= IDLE {
                        services.recent = None;
                        return;
                    }
                } else {
                    drop(services);
                    if let Some(index) = index.as_mut() {
                        index.maintain();
                        publish(index);
                    }
                }
                continue;
            }
        };
        last_request = Instant::now();
        if index.is_none() {
            match cache::RootIndex::new(root.clone(), identity) {
                Ok(new) => index = Some(new),
                Err(error) => {
                    match request {
                        Request::Prepare { reply, .. } => {
                            let _ = reply.send(Err(error));
                        }
                        Request::Query { reply, .. } => {
                            let _ = reply.send(Err(error));
                        }
                        Request::Reveal { reply, .. } => {
                            let _ = reply.send(Err(error));
                        }
                    }
                    continue;
                }
            }
        }
        let index = index.as_mut().unwrap();
        match request {
            Request::Prepare {
                force,
                cancel,
                reply,
            } => {
                let result = index.sync(force, true, &cancel);
                publish(index);
                let _ = reply.send(result);
            }
            Request::Query {
                literal,
                after,
                order,
                cancel,
                reply,
            } => {
                let result = index.query(&literal, after.as_ref(), order, &cancel);
                publish(index);
                let _ = reply.send(result);
            }
            Request::Reveal {
                raw,
                shown_scope,
                cancel,
                reply,
            } => {
                let result = index.reveal(&raw, shown_scope, &cancel);
                publish(index);
                let _ = reply.send(result);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn receive<T>(mut rx: oneshot::Receiver<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(value) = rx.try_recv().expect("index worker disconnected") {
                return value;
            }
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
    }

    #[test]
    fn reuse_reconciles_dirty_parents_and_never_rebinds_a_displayed_result() {
        let root = Fixture(std::env::temp_dir().join(format!(
                "jwm-watched-search-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            )));
        fs::create_dir(&root.0).unwrap();
        fs::create_dir(root.0.join("a")).unwrap();
        fs::write(root.0.join("a/note"), b"first").unwrap();
        let meta = fs::metadata(&root.0).unwrap();
        let identity = FileIdentity {
            device: meta.dev(),
            inode: meta.ino(),
        };
        let attach = || {
            let (worker, ready) = IndexWorker::start(root.0.clone(), identity).unwrap();
            receive(ready).unwrap();
            worker
        };
        let query = |worker: &IndexWorker| {
            receive(
                worker
                    .query("note".into(), None, SearchOrder::Path)
                    .unwrap(),
            )
            .unwrap()
        };
        let first = attach();
        let original = query(&first);
        let old_scope = original.scope.unwrap();
        drop(first);
        let second = attach();
        assert_eq!(query(&second).scope, Some(old_scope));
        // Keep the old object alive; the same native name now denotes a new file.
        fs::rename(root.0.join("a/note"), root.0.join("a/saved")).unwrap();
        fs::write(root.0.join("a/note"), b"second").unwrap();
        assert!(matches!(
            receive(second.reveal(b"a/note".to_vec(), old_scope).unwrap()),
            Err(IndexError::StaleScope)
        ));
        let updated = query(&second);
        assert_ne!(updated.scope, Some(old_scope));
        assert_eq!(updated.paths, [b"a/note".to_vec()]);
        assert!(
            receive(
                second
                    .reveal(b"a/note".to_vec(), updated.scope.unwrap())
                    .unwrap()
            )
            .unwrap()
            .is_some()
        );

        // Directory topology changes require a consistent full watch-set rebuild.
        fs::create_dir(root.0.join("b")).unwrap();
        fs::rename(root.0.join("a/note"), root.0.join("b/note")).unwrap();
        // No query or refresh while waiting: the background watch pump must
        // invalidate the displayed generation on its own.
        let started = Instant::now();
        while !second.is_stale(updated.scope.unwrap()) {
            assert!(started.elapsed() < Duration::from_secs(10));
            thread::sleep(Duration::from_millis(10));
        }
        let moved = query(&second);
        assert_eq!(moved.paths, [b"b/note".to_vec()]);
        assert_ne!(moved.scope, updated.scope);
        // A manual rewalk invalidates earlier pages, even when contents match.
        receive(second.refresh(None).unwrap()).unwrap();
        assert_ne!(query(&second).scope, moved.scope);
    }

    #[test]
    #[ignore = "opt-in fresh-process search setup timing on a disposable corpus"]
    fn search_build_breakdown() {
        use jwm_file_core::{
            DirectoryHandle, FileKind, IndexWatchSet, visit_local_index, visit_watched_local_index,
        };
        use jwm_file_index::NameIndex;

        let root = PathBuf::from(std::env::var_os("JWM_FILE_SEARCH_PILOT_ROOT").unwrap());
        let mode = std::env::var("JWM_FILE_SEARCH_PROFILE_MODE").unwrap();
        let files = std::env::var("JWM_FILE_SEARCH_PROFILE_FILES")
            .unwrap()
            .parse::<usize>()
            .unwrap();
        let directories = match files {
            10_000 => 607,
            100_000 => 6_007,
            _ => panic!("use the 10k or 100k search benchmark corpus"),
        };
        let identity = DirectoryHandle::open(&root).unwrap().identity();
        let cancel = Cancellation::default();
        let expected = [
            "projects/alpha/records/机房交接.txt",
            "projects/beta/records/机房交接.txt",
        ]
        .map(|path| path.as_bytes().to_vec());
        let context = gtk4::glib::MainContext::new();
        let mut visited_files = 0;
        let mut visit = |entry: jwm_file_core::IndexEntry<'_>| {
            if entry.kind == FileKind::Regular {
                visited_files += 1;
            }
        };
        let started = Instant::now();
        let (summary, elapsed) = match mode.as_str() {
            "walk" => {
                let summary = visit_local_index(&root, identity, OPTIONS, &cancel, &mut visit);
                (summary.unwrap(), started.elapsed())
            }
            "watch" => {
                let mut watches = IndexWatchSet::new().unwrap();
                let summary = visit_watched_local_index(
                    &root,
                    identity,
                    OPTIONS,
                    &cancel,
                    &mut watches,
                    &mut visit,
                );
                let elapsed = started.elapsed();
                assert!(!watches.unavailable());
                (summary.unwrap(), elapsed)
            }
            "build" => {
                let mut db = NameIndex::memory().unwrap();
                let base = db.register(ROOT_SLOT, &root, identity).unwrap();
                let mut watches = IndexWatchSet::new().unwrap();
                let (scope, summary) = db
                    .rebuild_watched(ROOT_SLOT, base, OPTIONS, &cancel, &mut watches)
                    .unwrap();
                let elapsed = started.elapsed();
                assert!(!watches.unavailable());
                assert_eq!(db.search(ROOT_SLOT, scope, "机房交接").unwrap(), expected);
                (summary, elapsed)
            }
            "attach" => {
                let (worker, ready) = IndexWorker::start(root, identity).unwrap();
                let summary = context.block_on(ready).unwrap().unwrap();
                let elapsed = started.elapsed();
                assert!(!worker.limited_monitoring());
                let page = context
                    .block_on(
                        worker
                            .query("机房交接".into(), None, SearchOrder::Path)
                            .unwrap(),
                    )
                    .unwrap()
                    .unwrap();
                assert_eq!(page.paths, expected);
                (summary, elapsed)
            }
            _ => panic!("profile mode must be walk, watch, build, or attach"),
        };
        assert!(!summary.incomplete);
        assert_eq!(summary.excluded_mounts, 0);
        assert_eq!(summary.observed_names, files + directories - 1);
        assert_eq!(summary.read_directories, directories);
        if matches!(mode.as_str(), "walk" | "watch") {
            assert_eq!(visited_files, files);
        }
        println!(
            "search-build-profile mode={mode} files={files} dirs={directories} fresh-process-ms={:.3}",
            elapsed.as_secs_f64() * 1_000.0,
        );
    }

    #[test]
    #[ignore = "opt-in actual filesystem rename-to-publication timing"]
    fn search_incremental_rename_benchmark() {
        let root = Fixture(std::env::temp_dir().join(format!(
            "jwm-index-delta-bench-{}-{}",std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos())));
        fs::create_dir(&root.0).unwrap();
        for d in 0..10 {
            let dir = root.0.join(format!("d{d}"));
            fs::create_dir(&dir).unwrap();
            for f in 0..100 {
                fs::write(dir.join(format!("{f}.txt")), b"").unwrap();
            }
        }
        let meta = fs::metadata(&root.0).unwrap();
        let (worker, ready) = IndexWorker::start(
            root.0.clone(),
            FileIdentity {
                device: meta.dev(),
                inode: meta.ino(),
            },
        )
        .unwrap();
        receive(ready).unwrap();
        fs::rename(
            root.0.join("d0/0.txt"),
            root.0.join("d0/original-marker.txt"),
        )
        .unwrap();
        let mut old = b"d0/original-marker.txt".to_vec();
        let mut next = b"d0/renamed-marker.txt".to_vec();
        let mut timings = Vec::new();
        let mut page =
            receive(worker.query("txt".into(), None, SearchOrder::Path).unwrap()).unwrap();
        for _ in 0..30 {
            let shown = page.scope.unwrap();
            let started = Instant::now();
            fs::rename(
                root.0.join(std::str::from_utf8(&old).unwrap()),
                root.0.join(std::str::from_utf8(&next).unwrap()),
            )
            .unwrap();
            while !worker.is_stale(shown) {
                assert!(started.elapsed() < Duration::from_secs(10));
                thread::sleep(Duration::from_millis(1));
            }
            timings.push(started.elapsed());
            let literal = std::str::from_utf8(&next)
                .unwrap()
                .split('/')
                .next_back()
                .unwrap();
            page = receive(
                worker
                    .query(literal.into(), None, SearchOrder::Path)
                    .unwrap(),
            )
            .unwrap();
            assert!(page.paths.contains(&next));
            std::mem::swap(&mut old, &mut next);
        }
        timings.sort();
        println!(
            "1000-file/10-directory watched search, 30 renames, syscall start to published generation, 1ms polling, p50={:.3}ms p95={:.3}ms max={:.3}ms",
            timings[14].as_secs_f64() * 1000.0,
            timings[28].as_secs_f64() * 1000.0,
            timings[29].as_secs_f64() * 1000.0
        );
    }
}
