//! A bounded process-local cache of watched root indexes. Each connection
//! and all filesystem reads stay on its owner thread.
mod cache;
#[cfg(all(test, feature = "files-hint-validation"))]
mod hint_handoff_validation;

use futures_channel::oneshot;
use jwm_file_core::{Cancellation, FileIdentity, WalkOptions, WalkSummary};
use jwm_file_index::{IndexError, IndexedItem, SearchKind, SearchOrder};
#[cfg(not(feature="files-hint-validation"))]
pub(crate) use jwm_file_index::{IndexScope, SearchCursor, SearchPage};
#[cfg(feature="files-hint-validation")]
mod hint_budget;
#[cfg(feature="files-hint-validation")]
mod hint_front;
#[cfg(feature="files-hint-validation")]
mod hint_view;
#[cfg(feature="files-hint-validation")]
pub(crate) use hint_view::{IndexScope, SearchCursor, SearchPage};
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
        kind: SearchKind,
        cancel: Cancellation,
        reply: oneshot::Sender<SearchReply>,
    },
    Reveal {
        raw: Vec<u8>,
        shown_scope: IndexScope,
        #[cfg(feature="files-hint-validation")]
        expected: Option<IndexedItem>,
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
    #[cfg(test)]
    trigrams_ready: bool,
}

struct Service {
    root: PathBuf,
    identity: FileIdentity,
    show_hidden: bool,
    requests: SyncSender<Request>,
    published: Arc<Mutex<Published>>,
    expansion: Arc<ExpansionGate>,
}

#[derive(Default)]
struct ExpansionGate(Mutex<ExpansionState>);

#[derive(Default)]
struct ExpansionState {
    owners: usize,
    active: Option<Cancellation>,
    #[cfg(feature="files-hint-validation")]
    hint_prepare: Option<Cancellation>,
    #[cfg(test)]
    pause: Option<(mpsc::SyncSender<()>, mpsc::Receiver<()>)>,
}

enum ExpansionPoll<T> {
    Request(T),
    Armed(Cancellation),
    Idle,
    Disconnected,
}

impl ExpansionGate {
    fn open(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).owners += 1;
    }

    fn close(&self) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.owners -= 1;
        if state.owners == 0
            && let Some(cancel) = state.active.as_ref()
        {
            cancel.cancel();
        }
        #[cfg(feature="files-hint-validation")]
        if state.owners == 0 && let Some(cancel)=&state.hint_prepare { cancel.cancel(); }
    }

    #[cfg(feature="files-hint-validation")]
    fn arm_hint_prepare(&self)->Option<Cancellation> {
        let mut state=self.0.lock().unwrap_or_else(|e|e.into_inner());
        if state.owners==0 { return None; }
        let cancel=Cancellation::default();
        debug_assert!(state.hint_prepare.is_none());
        state.hint_prepare=Some(cancel.clone());
        Some(cancel)
    }
    #[cfg(feature="files-hint-validation")]
    fn finish_hint_prepare(&self) {
        self.0.lock().unwrap_or_else(|e|e.into_inner()).hint_prepare=None;
    }
    fn send<T>(&self, channel: &SyncSender<T>, request: T) -> Result<(), TrySendError<T>> {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cancel) = state.active.as_ref() {
            cancel.cancel();
        }
        channel.try_send(request)
    }

    // The same short lock covers checking the queue and arming cancellation;
    // neither SQLite, filesystem work nor a blocking receive holds this lock.
    fn poll<T>(&self, channel: &mpsc::Receiver<T>) -> ExpansionPoll<T> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match channel.try_recv() {
            Ok(request) => ExpansionPoll::Request(request),
            Err(mpsc::TryRecvError::Disconnected) => ExpansionPoll::Disconnected,
            Err(mpsc::TryRecvError::Empty) if state.owners == 0 => ExpansionPoll::Idle,
            Err(mpsc::TryRecvError::Empty) => {
                debug_assert!(state.active.is_none());
                let cancel = Cancellation::default();
                state.active = Some(cancel.clone());
                ExpansionPoll::Armed(cancel)
            }
        }
    }

    #[cfg(test)]
    fn pause_next(&self) -> (mpsc::Receiver<()>, mpsc::SyncSender<()>) {
        let (notice, armed) = mpsc::sync_channel(1);
        let (release, wait) = mpsc::sync_channel(1);
        self.0.lock().unwrap_or_else(|e| e.into_inner()).pause = Some((notice, wait));
        (armed, release)
    }

    #[cfg(test)]
    fn pause_if_requested(&self) {
        let pause = self
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pause
            .take();
        if let Some((notice, wait)) = pause {
            let _ = notice.send(());
            let _ = wait.recv_timeout(Duration::from_secs(10));
        }
    }

    fn finish(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).active = None;
    }
}

// Retain both hidden-name modes for the most recently attached exact root.
// Other roots live while a surface owns them. Idle services still expire.
struct Services {
    recent: Vec<Arc<Service>>,
    live: Vec<Weak<Service>>,
}
static SERVICES: Mutex<Services> = Mutex::new(Services {
    recent: Vec::new(),
    live: Vec::new(),
});
const MAX_ACTIVE_ROOTS: usize = 4;
const IDLE: Duration = Duration::from_secs(30);
const EXPANSION_QUIET: Duration = Duration::from_millis(400);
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
        Self::start_with_hidden(selected_root, expected_identity, false)
    }

    /// Attach only to an index with the same explicit hidden-name scope.
    pub(crate) fn start_with_hidden(
        selected_root: PathBuf,
        expected_identity: FileIdentity,
        show_hidden: bool,
    ) -> io::Result<(Self, Ready)> {
        let mut services = SERVICES.lock().unwrap_or_else(|poison| poison.into_inner());
        services.recent.retain(|service| {
            service.root == selected_root && service.identity == expected_identity
        });
        services.live.retain(|service| service.strong_count() > 0);
        let existing = services
            .live
            .iter()
            .filter_map(Weak::upgrade)
            .find(|service| {
                service.root == selected_root
                    && service.identity == expected_identity
                    && service.show_hidden == show_hidden
            });
        let service = match existing {
            Some(service) => service,
            None => {
                if services.live.len() >= MAX_ACTIVE_ROOTS {
                    // Cached-only modes yield their slot to an active user
                    // request when other windows already occupy the budget.
                    services
                        .recent
                        .retain(|service| Arc::strong_count(service) > 1);
                    services.live.retain(|service| service.strong_count() > 0);
                }
                if services.live.len() >= MAX_ACTIVE_ROOTS {
                    return Err(io::Error::other("too many active search roots"));
                }
                let (send, requests) = mpsc::sync_channel(8);
                let published = Arc::new(Mutex::new(Published::default()));
                let expansion = Arc::new(ExpansionGate::default());
                let service = Arc::new(Service {
                    root: selected_root.clone(),
                    identity: expected_identity,
                    show_hidden,
                    requests: send,
                    published: published.clone(),
                    expansion: expansion.clone(),
                });
                let token = Arc::downgrade(&service);
                thread::Builder::new()
                    .name("jwm-file-index".to_owned())
                    .spawn(move || {
                        serve(
                            selected_root,
                            expected_identity,
                            show_hidden,
                            requests,
                            token,
                            published,
                            expansion,
                        );
                    })?;
                services.live.push(Arc::downgrade(&service));
                service
            }
        };
        services
            .recent
            .retain(|recent| !Arc::ptr_eq(recent, &service));
        services.recent.push(service.clone());
        drop(services);
        service.expansion.open();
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

    #[cfg(test)]
    pub(crate) fn query(
        &self,
        literal: String,
        after: Option<SearchCursor>,
        order: SearchOrder,
    ) -> Result<oneshot::Receiver<SearchReply>, Busy> {
        self.query_filtered(literal, after, order, SearchKind::Any)
    }

    pub(crate) fn query_filtered(
        &self,
        literal: String,
        after: Option<SearchCursor>,
        order: SearchOrder,
        kind: SearchKind,
    ) -> Result<oneshot::Receiver<SearchReply>, Busy> {
        self.cancel_query();
        let cancel = Cancellation::default();
        let (reply, receive) = oneshot::channel();
        self.send(Request::Query {
            literal,
            after,
            order,
            kind,
            cancel: cancel.clone(),
            reply,
        })?;
        self.query_cancel.replace(Some(cancel));
        Ok(receive)
    }

    #[cfg(test)]
    pub(crate) fn reveal(
        &self,
        raw: Vec<u8>,
        shown_scope: IndexScope,
    ) -> Result<oneshot::Receiver<RevealReply>, Busy> {
        self.reveal_impl(raw, shown_scope, None)
    }
    pub(crate) fn reveal_checked(
        &self, raw: Vec<u8>, shown_scope: IndexScope, expected: IndexedItem,
    ) -> Result<oneshot::Receiver<RevealReply>, Busy> {
        self.reveal_impl(raw, shown_scope, Some(expected))
    }
    fn reveal_impl(
        &self, raw: Vec<u8>, shown_scope: IndexScope, _expected: Option<IndexedItem>,
    ) -> Result<oneshot::Receiver<RevealReply>, Busy> {
        let (reply, receive) = oneshot::channel();
        self.send(Request::Reveal {
            raw,
            shown_scope,
            #[cfg(feature="files-hint-validation")]
            expected:_expected,
            cancel: self.cancel.clone(),
            reply,
        })?;
        Ok(receive)
    }

    fn send(&self, request: Request) -> Result<(), Busy> {
        self.service
            .expansion
            .send(&self.service.requests, request)
            .map_err(|e| match e {
                TrySendError::Full(_) => Busy::Pending,
                TrySendError::Disconnected(_) => Busy::Stopped,
            })
    }
}

impl Drop for IndexWorker {
    fn drop(&mut self) {
        self.service.expansion.close();
        self.cancel_query();
        self.cancel.cancel();
    }
}

fn serve(
    root: PathBuf,
    identity: FileIdentity,
    show_hidden: bool,
    requests: mpsc::Receiver<Request>,
    token: Weak<Service>,
    published: Arc<Mutex<Published>>,
    expansion: Arc<ExpansionGate>,
) {
    let publish = |index: &cache::RootIndex| {
        *published.lock().unwrap_or_else(|e| e.into_inner()) = Published {
            #[cfg(feature="files-hint-validation")]
            scope:index.published_scope().map(IndexScope::Staged),
            #[cfg(not(feature="files-hint-validation"))]
            scope: index.published_scope(),
            limited_monitoring: index.limited_monitoring(),
            #[cfg(test)]
            trigrams_ready: index.trigrams_ready_for_test(),
        };
    };
    let mut index: Option<cache::RootIndex> = None;
    #[cfg(feature="files-hint-validation")]
    let mut hints=hint_front::Front::new();
    let mut last_request = Instant::now();
    loop {
        let request = match requests.recv_timeout(Duration::from_millis(200)) {
            Ok(request) => request,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let mut services = SERVICES.lock().unwrap_or_else(|poison| poison.into_inner());
                if let Some(position) = services.recent.iter().position(|hot| {
                    Weak::ptr_eq(&token, &Arc::downgrade(hot)) && Arc::strong_count(hot) == 1
                }) {
                    if last_request.elapsed() >= IDLE {
                        services.recent.remove(position);
                        return;
                    }
                    continue;
                }
                drop(services);
                #[cfg(feature="files-hint-validation")]
                hints.maintain(&published);
                let Some(index) = index.as_mut() else {
                    continue;
                };
                index.maintain();
                publish(index);
                if last_request.elapsed() < EXPANSION_QUIET || !index.can_expand_trigrams() {
                    continue;
                }
                match expansion.poll(&requests) {
                    ExpansionPoll::Request(request) => request,
                    ExpansionPoll::Disconnected => return,
                    ExpansionPoll::Idle => continue,
                    ExpansionPoll::Armed(cancel) => {
                        #[cfg(test)]
                        expansion.pause_if_requested();
                        index.expand_trigrams(&cancel);
                        expansion.finish();
                        #[cfg(test)]
                        publish(index);
                        continue;
                    }
                }
            }
        };
        last_request = Instant::now();
        #[cfg(feature="files-hint-validation")]
        let Some(request)=hints.forward(&root,identity,show_hidden,&expansion,&published,request) else {
            continue;
        };
        if index.is_none() {
            match cache::RootIndex::new(root.clone(), identity, show_hidden) {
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
                kind,
                cancel,
                reply,
            } => {
                #[cfg(feature="files-hint-validation")]
                let result=after.as_ref().map(SearchCursor::staged).transpose().and_then(|cursor|
                    index.query_filtered(&literal,cursor,order,kind,&cancel).map(Into::into)
                );
                #[cfg(not(feature="files-hint-validation"))]
                let result = index.query_filtered(&literal, after.as_ref(), order, kind, &cancel);
                publish(index);
                let _ = reply.send(result);
            }
            Request::Reveal {
                raw,
                shown_scope,
                #[cfg(feature="files-hint-validation")]
                expected:_,
                cancel,
                reply,
            } => {
                #[cfg(feature="files-hint-validation")]
                let result=shown_scope.staged().and_then(|scope| index.reveal(&raw,scope,&cancel));
                #[cfg(not(feature="files-hint-validation"))]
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

    // These tests intentionally exercise the one-recent-root process cache.
    static CACHE_TEST: Mutex<()> = Mutex::new(());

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
    fn expansion_gate_prioritizes_queued_and_racing_requests() {
        let gate = Arc::new(ExpansionGate::default());
        let (send, receive) = mpsc::sync_channel(1);
        assert!(matches!(gate.poll(&receive), ExpansionPoll::Idle));
        gate.open();
        gate.send(&send, 17).unwrap();
        assert!(matches!(gate.poll(&receive), ExpansionPoll::Request(17)));
        let ExpansionPoll::Armed(cancel) = gate.poll(&receive) else {
            panic!("expected idle stage")
        };
        let incoming = gate.clone();
        thread::spawn(move || incoming.send(&send, 42).unwrap())
            .join()
            .unwrap();
        assert!(cancel.check().is_err());
        gate.finish();
        assert!(matches!(gate.poll(&receive), ExpansionPoll::Request(42)));
        assert!(matches!(gate.poll(&receive), ExpansionPoll::Disconnected));
    }

    #[test]
    fn expansion_gate_cancels_only_when_last_owner_closes_and_can_reopen() {
        let gate = ExpansionGate::default();
        let (send, receive) = mpsc::sync_channel(1);
        gate.open();
        gate.open();
        let ExpansionPoll::Armed(cancel) = gate.poll(&receive) else {
            panic!("expected idle stage")
        };
        gate.close();
        assert!(cancel.check().is_ok());
        gate.close();
        assert!(cancel.check().is_err());
        gate.finish();
        assert!(matches!(gate.poll(&receive), ExpansionPoll::Idle));
        gate.open();
        gate.send(&send, 13).unwrap();
        assert!(matches!(gate.poll(&receive), ExpansionPoll::Request(13)));
        gate.close();
    }

    #[test]
    #[ignore = "requires a disposable canonical 10k or 100k filename fixture"]
    fn staged_index_repeated_queries_keep_scope_and_preempt_background_work() {
        use jwm_file_core::DirectoryHandle;

        let _cache = CACHE_TEST.lock().unwrap();
        let root = PathBuf::from(std::env::var_os("JWM_FILE_SEARCH_PILOT_ROOT").unwrap());
        let files = std::env::var("JWM_FILE_SEARCH_PROFILE_FILES")
            .unwrap()
            .parse::<usize>()
            .unwrap();
        let expect_staged = match files {
            10_000 => false,
            100_000 => true,
            _ => panic!("expected canonical 10k or 100k fixture"),
        };
        let identity = DirectoryHandle::open(&root).unwrap().identity();
        let (worker, ready) = IndexWorker::start(root.clone(), identity).unwrap();
        let phase = || worker.service.published.lock().unwrap().trigrams_ready;
        let hold = expect_staged.then(|| worker.service.expansion.pause_next());
        let summary = receive(ready).unwrap();
        assert!(!summary.incomplete);
        assert!(!worker.limited_monitoring());
        assert_eq!(phase(), !expect_staged);
        let expected = [
            "projects/alpha/records/机房交接.txt".as_bytes().to_vec(),
            "projects/beta/records/机房交接.txt".as_bytes().to_vec(),
        ];
        let first = if let Some((armed, release)) = hold {
            armed.recv_timeout(Duration::from_secs(10)).unwrap();
            let foreground = worker
                .query("机房交接".into(), None, SearchOrder::Path)
                .unwrap();
            release.send(()).unwrap();
            let result = receive(foreground).unwrap();
            assert!(!phase(), "racing foreground must prevent staged commit");
            println!("staged-index foreground query preempted an armed expansion");
            result
        } else {
            receive(
                worker
                    .query("机房交接".into(), None, SearchOrder::Path)
                    .unwrap(),
            )
            .unwrap()
        };
        assert_eq!(first.paths, expected);
        let dense = receive(
            worker
                .query("entry-".into(), None, SearchOrder::Path)
                .unwrap(),
        )
        .unwrap();
        let cursor = dense.next.unwrap();
        let tail = receive(
            worker
                .query("entry-".into(), Some(cursor.clone()), SearchOrder::Path)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(tail.paths.len(), 50);
        let deadline = Instant::now() + Duration::from_secs(20);
        while !phase() {
            assert!(
                Instant::now() < deadline,
                "quiet expansion did not become ready"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let again = receive(
            worker
                .query("机房交接".into(), None, SearchOrder::Path)
                .unwrap(),
        )
        .unwrap();
        let same_page = receive(
            worker
                .query("entry-".into(), Some(cursor), SearchOrder::Path)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(again.scope, first.scope);
        assert_eq!(again.paths, first.paths);
        assert_eq!(again.items, first.items);
        assert_eq!(same_page.scope, tail.scope);
        assert_eq!(same_page.paths, tail.paths);
        assert_eq!(same_page.items, tail.items);
        let changed = "projects/alpha/records/机房交接-变更.txt";
        fs::rename(
            root.join(std::str::from_utf8(&expected[0]).unwrap()),
            root.join(changed),
        )
        .unwrap();
        let latest = receive(
            worker
                .query("机房交接".into(), None, SearchOrder::Path)
                .unwrap(),
        )
        .unwrap();
        assert_ne!(latest.scope, first.scope);
        assert_eq!(
            latest.paths,
            [changed.as_bytes().to_vec(), expected[1].clone()]
        );
        assert_eq!(latest.items, first.items);
        println!(
            "staged-index files={files} scoped-first-and-repeat exact, cursor stable, live rename fresh"
        );
    }

    #[test]
    fn reuse_reconciles_dirty_parents_and_never_rebinds_a_displayed_result() {
        let _cache = CACHE_TEST.lock().unwrap();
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
    fn hidden_scope_services_are_separate_and_reconcile_their_own_names() {
        let _cache = CACHE_TEST.lock().unwrap();
        let root = Fixture(std::env::temp_dir().join(format!(
            "jwm-hidden-search-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        )));
        fs::create_dir(&root.0).unwrap();
        fs::create_dir(root.0.join(".vault")).unwrap();
        fs::write(root.0.join(".vault/needle-secret"), b"hidden descendant").unwrap();
        fs::write(root.0.join(".needle-root"), b"hidden root file").unwrap();
        for index in 0..55 {
            fs::write(root.0.join(format!("needle-{index:02}")), b"visible").unwrap();
        }
        let metadata = fs::metadata(&root.0).unwrap();
        let identity = FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        let query = |worker: &IndexWorker, literal: &str| {
            receive(
                worker
                    .query(literal.into(), None, SearchOrder::Path)
                    .unwrap(),
            )
            .unwrap()
        };
        let (plain, ready) = IndexWorker::start(root.0.clone(), identity).unwrap();
        receive(ready).unwrap();
        let cached_plain = query(&plain, "needle").scope;
        drop(plain);
        let (hidden, ready) =
            IndexWorker::start_with_hidden(root.0.clone(), identity, true).unwrap();
        receive(ready).unwrap();
        let cached_hidden = query(&hidden, "needle").scope;
        drop(hidden);
        let (plain, ready) = IndexWorker::start(root.0.clone(), identity).unwrap();
        receive(ready).unwrap();
        assert_eq!(query(&plain, "needle").scope, cached_plain);
        let (hidden, ready) =
            IndexWorker::start_with_hidden(root.0.clone(), identity, true).unwrap();
        receive(ready).unwrap();
        assert_eq!(query(&hidden, "needle").scope, cached_hidden);
        let folders = receive(
            hidden
                .query_filtered(
                    "vault".into(),
                    None,
                    SearchOrder::Path,
                    SearchKind::Directory,
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(folders.scope, cached_hidden);
        assert_eq!(folders.paths, [b".vault".to_vec()]);
        assert_eq!(
            receive(
                hidden
                    .reveal(folders.paths[0].clone(), folders.scope.unwrap())
                    .unwrap()
            )
            .unwrap(),
            folders.items.first().copied()
        );
        let files = receive(
            hidden
                .query_filtered("vault".into(), None, SearchOrder::Path, SearchKind::Regular)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(files.scope, cached_hidden);
        assert!(files.paths.is_empty());
        let (same_plain, ready) =
            IndexWorker::start_with_hidden(root.0.clone(), identity, false).unwrap();
        receive(ready).unwrap();
        assert!(Arc::ptr_eq(&plain.service, &same_plain.service));
        assert!(!Arc::ptr_eq(&plain.service, &hidden.service));
        let visible = query(&plain, "needle");
        let inclusive = query(&hidden, "needle");
        assert_ne!(visible.scope, inclusive.scope);
        assert_eq!(visible.paths.len(), 50);
        assert!(visible.paths.iter().all(|path| !path.starts_with(b".")));
        assert!(inclusive.paths.contains(&b".needle-root".to_vec()));
        assert!(inclusive.paths.contains(&b".vault/needle-secret".to_vec()));
        assert!(matches!(
            receive(
                plain
                    .query("needle".into(), inclusive.next.clone(), SearchOrder::Path)
                    .unwrap()
            ),
            Err(IndexError::StaleScope)
        ));
        assert!(matches!(
            receive(
                hidden
                    .query("needle".into(), visible.next.clone(), SearchOrder::Path)
                    .unwrap()
            ),
            Err(IndexError::StaleScope)
        ));
        assert_eq!(query(&same_plain, "needle").scope, visible.scope);

        fs::write(root.0.join(".new-needle"), b"new hidden file").unwrap();
        assert!(query(&plain, ".new-needle").paths.is_empty());
        assert_eq!(
            query(&hidden, ".new-needle").paths,
            [b".new-needle".to_vec()]
        );
        fs::rename(root.0.join("needle-00"), root.0.join(".renamed-needle")).unwrap();
        assert!(query(&plain, "renamed-needle").paths.is_empty());
        assert_eq!(
            query(&hidden, "renamed-needle").paths,
            [b".renamed-needle".to_vec()]
        );
        receive(hidden.refresh(None).unwrap()).unwrap();
        assert_eq!(
            query(&hidden, "needle-secret").paths,
            [b".vault/needle-secret".to_vec()]
        );
        let current_plain = query(&plain, "needle-secret");
        assert!(current_plain.paths.is_empty());
        assert!(
            receive(
                plain
                    .reveal(
                        b".vault/needle-secret".to_vec(),
                        current_plain.scope.unwrap()
                    )
                    .unwrap()
            )
            .unwrap()
            .is_none()
        );
        let current_hidden = query(&hidden, "needle-secret");
        assert!(
            receive(
                hidden
                    .reveal(
                        b".vault/needle-secret".to_vec(),
                        current_hidden.scope.unwrap()
                    )
                    .unwrap()
            )
            .unwrap()
            .is_some()
        );
        let scope_before_hidden_branch_change = query(&plain, "needle").scope;
        fs::write(root.0.join(".vault/.new-needle-inside"), b"hidden child").unwrap();
        assert_eq!(
            query(&hidden, "new-needle-inside").paths,
            [b".vault/.new-needle-inside".to_vec()]
        );
        assert_eq!(
            query(&plain, "needle").scope,
            scope_before_hidden_branch_change
        );
    }

    #[cfg(feature = "files-hint-validation")]
    #[test]
    #[ignore = "run in a separate process with JWM_FILES_HINT_VALIDATION=1"]
    fn watched_workspace_keeps_content_churn_and_rejects_replaced_name() {
        use jwm_file_core::DirectoryHandle;

        assert!(std::env::var_os("JWM_FILES_HINT_VALIDATION").is_some_and(|value| value == "1"));
        let _isolate = CACHE_TEST.lock().unwrap();
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "jwm-watched-content-churn-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        )));
        let scope = fixture.0.join("project");
        let outside = fixture.0.join("outside");
        fs::create_dir_all(&scope).unwrap();
        fs::create_dir(&outside).unwrap();
        let original = "机房交接.txt";
        let new_name = "移交归档.txt";
        let old_path = scope.join(original);
        fs::write(&old_path, b"content 0").unwrap();
        let id = DirectoryHandle::open(&scope).unwrap().identity();
        let (a, ready) = IndexWorker::start(scope.clone(), id).unwrap();
        receive(ready).unwrap();
        let (b, ready) = IndexWorker::start(scope.clone(), id).unwrap();
        receive(ready).unwrap();
        let first = receive(a.query("机房交接".into(), None, SearchOrder::Path).unwrap()).unwrap();
        let raw = first.paths[0].clone();
        let saved = first.items[0];
        let initial = first.scope.unwrap();
        assert!(matches!(initial, IndexScope::Hint(_)));
        assert_eq!(raw, original.as_bytes());
        // Same-name content edits intentionally don't change filename indexing.
        // The sibling is outside the selected root, even though it shares a parent.
        for number in 1..=24 {
            let payload = format!("confirmed rewritten content {number}");
            fs::write(&old_path, payload.as_bytes()).unwrap();
            let unrelated = outside.join(format!("sibling-{number:02}"));
            fs::write(&unrelated, b"outside").unwrap();
            fs::remove_file(unrelated).unwrap();
            let repeated = receive(b.query("机房交接".into(), None, SearchOrder::Path).unwrap()).unwrap();
            assert_eq!(repeated.scope, Some(initial));
            assert_eq!(repeated.paths, [raw.clone()]);
            assert_eq!(repeated.items, [saved]);
            assert_eq!(receive(
                b.reveal_checked(raw.clone(), initial, saved).unwrap()
            ).unwrap(), Some(saved));
            assert_eq!(fs::read(&old_path).unwrap(), payload.as_bytes());
        }

        // Keep the original inode alive via rename, then create a distinct
        // file at the former name. No pre-change action may rebind to it.
        fs::rename(&old_path, scope.join(new_name)).unwrap();
        fs::write(&old_path, b"new file at old path").unwrap();
        assert!(matches!(
            receive(a.reveal_checked(raw.clone(), initial, saved).unwrap()),
            Err(IndexError::StaleScope),
        ));
        let renamed = receive(b.query("移交归档".into(), None, SearchOrder::Path).unwrap()).unwrap();
        assert!(matches!(renamed.scope, Some(IndexScope::Staged(_))));
        assert_eq!(renamed.paths, [new_name.as_bytes()]);
        assert_eq!(renamed.items[0].identity, saved.identity);
        assert_eq!(fs::read(scope.join(new_name)).unwrap(), b"confirmed rewritten content 24");
        let replacement = receive(a.query("机房交接".into(), None, SearchOrder::Path).unwrap()).unwrap();
        assert_eq!(replacement.scope, renamed.scope);
        assert_ne!(replacement.items[0].identity, saved.identity);
        assert_eq!(fs::read(&old_path).unwrap(), b"new file at old path");
        assert!(a.is_stale(initial));
        println!("watched churn: 24 same-inode rewrites plus sibling changes, exact staged handoff after rename/replacement");
    }

    #[cfg(feature = "files-hint-validation")]
    #[test]
    #[ignore = "run in a separate process with JWM_FILES_HINT_VALIDATION=1"]
    fn real_root_worker_admission_falls_back_and_reuses_a_released_slot() {
        use jwm_file_core::DirectoryHandle;

        assert!(std::env::var_os("JWM_FILES_HINT_VALIDATION").is_some_and(|value| value == "1"));
        let _isolate = CACHE_TEST.lock().unwrap();
        assert_eq!(hint_budget::LIVE_CATALOGUES.active_for_test(), 0);
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "jwm-watched-root-limit-{}-{}", std::process::id(),
            SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
        )));
        fs::create_dir(&fixture.0).unwrap();
        let attach = |number| {
            let scope = fixture.0.join(format!("root-{number}"));
            fs::create_dir(&scope).unwrap();
            fs::write(scope.join("same-marker.txt"), format!("content from root {number}")).unwrap();
            let id = DirectoryHandle::open(&scope).unwrap().identity();
            let (worker, ready) = IndexWorker::start(scope, id).unwrap();
            receive(ready).unwrap();
            let page = receive(worker.query("same-marker".into(), None, SearchOrder::Path).unwrap()).unwrap();
            assert_eq!(page.paths, [b"same-marker.txt".as_slice()]);
            (worker, page)
        };
        let (one, first) = attach(1);
        let (two, second) = attach(2);
        let (three, third) = attach(3);
        assert!(matches!(first.scope, Some(IndexScope::Hint(_))));
        assert!(matches!(second.scope, Some(IndexScope::Hint(_))));
        assert!(matches!(third.scope, Some(IndexScope::Staged(_))));
        assert_ne!(first.scope, second.scope);
        assert_eq!(hint_budget::LIVE_CATALOGUES.active_for_test(), 2);
        drop(one); // no longer the retained root; waits for actual worker release
        let deadline = Instant::now() + Duration::from_secs(5);
        while hint_budget::LIVE_CATALOGUES.active_for_test() == 2 {
            assert!(Instant::now() < deadline, "retired watcher didn't release its permit");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(hint_budget::LIVE_CATALOGUES.active_for_test(), 1);
        let (four, fourth) = attach(4);
        assert!(matches!(fourth.scope, Some(IndexScope::Hint(_))));
        assert_ne!(fourth.scope, first.scope);
        assert!(matches!(
            receive(four.reveal_checked(first.paths[0].clone(), first.scope.unwrap(), first.items[0]).unwrap()),
            Err(IndexError::StaleScope),
        ));
        assert!(matches!(
            receive(two.query("same-marker".into(), None, SearchOrder::Path).unwrap()).unwrap().scope,
            Some(IndexScope::Hint(_)),
        ));
        assert!(matches!(
            receive(three.query("same-marker".into(), None, SearchOrder::Path).unwrap()).unwrap().scope,
            Some(IndexScope::Staged(_)),
        ));
        println!("real root workers: two admitted, third staged, released permit reused by a new root only");
    }

    #[cfg(feature = "files-hint-validation")]
    #[test]
    fn scoped_mount_decline_disables_old_catalogue_permanently() {
        use jwm_file_core::{DirectoryHandle, HintParityError, HintParityProbe};
        use std::sync::atomic::{AtomicBool, Ordering};

        let root = Fixture(std::env::temp_dir().join(format!(
            "jwm-scoped-mount-probe-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        )));
        fs::create_dir(&root.0).unwrap();
        fs::write(root.0.join("stable-name"), b"exact").unwrap();
        let id = DirectoryHandle::open(&root.0).unwrap().identity();
        let cancel = Cancellation::default();
        // No mount operations: simulate the selected-root metadata policy
        // refusing an unsupported topology while observing a real fixture.
        let nested = Arc::new(AtomicBool::new(false));
        let observe = {
            let nested = nested.clone();
            move || (!nested.load(Ordering::Acquire)).then(|| b"known root metadata".to_vec())
        };
        let mut hints = HintParityProbe::build_with_mounts(&root.0, id, OPTIONS, &cancel, observe).unwrap();
        let page = hints.query_page("stable", None, false, None, &cancel).unwrap();
        assert_eq!(page.rows.len(), 1);
        let ((name, item, parent), kind) = &page.rows[0];
        assert_eq!(name, b"stable-name");
        hints.validate_member(std::path::Path::new("stable-name"), *parent, *item, kind.unwrap(), &cancel).unwrap();
        nested.store(true, Ordering::Release);
        assert_eq!(hints.query_page("missing", None, false, None, &cancel).unwrap_err(), HintParityError::Invalidated);
        nested.store(false, Ordering::Release);
        assert_eq!(hints.check_live(), Err(HintParityError::Invalidated));
        assert!(matches!(
            HintParityProbe::build_with_mounts(&root.0, id, OPTIONS, &cancel, || None),
            Err(HintParityError::Fallback),
        ));
    }

    #[cfg(feature = "files-hint-validation")]
    #[test]
    #[ignore = "run in a separate process with JWM_FILES_HINT_VALIDATION=1"]
    fn experimental_backend_drives_shared_worker_and_hands_off_without_rebinding() {
        use jwm_file_core::DirectoryHandle;
        assert!(std::env::var_os("JWM_FILES_HINT_VALIDATION").is_some_and(|v|v=="1"));
        let _isolate=CACHE_TEST.lock().unwrap();
        let root=Fixture(std::env::temp_dir().join(format!("jwm-files-opt-in-{}-{}",std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos())));
        fs::create_dir(&root.0).unwrap();
        fs::write(root.0.join("机房交接.txt"),b"exact pinned file").unwrap();
        for i in 0..105 {fs::write(root.0.join(format!("dense-{i:03}.txt")),b"").unwrap();}
        let id=DirectoryHandle::open(&root.0).unwrap().identity();
        let (a,ready)=IndexWorker::start(root.0.clone(),id).unwrap();receive(ready).unwrap();
        let (b,ready)=IndexWorker::start(root.0.clone(),id).unwrap();receive(ready).unwrap();
        let sparse=receive(a.query("机房交接".into(),None,SearchOrder::Path).unwrap()).unwrap();
        assert_eq!(sparse.paths,["机房交接.txt".as_bytes()]);
        let old=sparse.scope.unwrap();
        assert!(matches!(old,IndexScope::Hint(_)));
        let dense=receive(b.query("dense-".into(),None,SearchOrder::Relevance).unwrap()).unwrap();
        assert_eq!(dense.scope,Some(old));
        assert!(matches!(&dense.next,Some(SearchCursor::Hint(_))));
        let second=receive(b.query("dense-".into(),dense.next,SearchOrder::Relevance).unwrap()).unwrap();
        assert_eq!(second.paths.first().unwrap(),b"dense-050.txt");
        let saved=sparse.items[0];
        assert_eq!(receive(a.reveal_checked(sparse.paths[0].clone(),old,saved).unwrap()).unwrap(),Some(saved));
        fs::rename(root.0.join("机房交接.txt"),root.0.join("已归档.txt")).unwrap();
        assert!(matches!(receive(a.reveal_checked(sparse.paths[0].clone(),old,saved).unwrap()),Err(IndexError::StaleScope)));
        let fresh=receive(b.query("已归档".into(),None,SearchOrder::Path).unwrap()).unwrap();
        assert!(matches!(fresh.scope,Some(IndexScope::Staged(_))));
        assert_eq!(fresh.paths,["已归档.txt".as_bytes()]);
        assert_eq!(fresh.items[0].identity,saved.identity);
        assert!(a.is_stale(old));
    }

    #[cfg(feature = "files-hint-validation")]
    #[test]
    fn bounded_hint_pagination_preserves_staged_order_cursor_and_kind() {
        use jwm_file_core::{DirectoryHandle, FileKind, HintParityError, HintParityProbe};
        use std::ffi::OsStr;
        use std::os::unix::{ffi::OsStrExt, fs::symlink};

        let _isolate = CACHE_TEST.lock().unwrap();
        let root = Fixture(std::env::temp_dir().join(format!(
            "jwm-hint-page-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        )));
        fs::create_dir(&root.0).unwrap();
        for n in 0..65 {
            let folder = root.0.join(format!("group{n:03}"));
            fs::create_dir_all(folder.join("needle-directory")).unwrap();
            fs::create_dir_all(folder.join("deep")).unwrap();
            fs::write(folder.join("needle"), b"exact").unwrap();
            fs::write(folder.join("deep/needle"), b"deep").unwrap();
            fs::write(folder.join("needle-prefix"), b"prefix").unwrap();
            fs::write(folder.join("inner-needle"), b"interior").unwrap();
            fs::write(folder.join(".needle-hidden"), b"hidden").unwrap();
            fs::write(folder.join(OsStr::from_bytes(b"needle-\x80")), b"byte").unwrap();
            fs::write(folder.join("needle-\\x80"), b"literal").unwrap();
            symlink("needle", folder.join("needle-link")).unwrap();
        }
        let id = DirectoryHandle::open(&root.0).unwrap().identity();
        let cancel = Cancellation::default();
        for show_hidden in [false, true] {
            let mut probe = HintParityProbe::build(
                &root.0,
                id,
                WalkOptions {
                    show_hidden,
                    ..OPTIONS
                },
                &cancel,
            )
            .unwrap();
            let (worker, ready) =
                IndexWorker::start_with_hidden(root.0.clone(), id, show_hidden).unwrap();
            assert!(!receive(ready).unwrap().incomplete && !worker.limited_monitoring());
            for order in [SearchOrder::Path, SearchOrder::Relevance] {
                for (kind, native_kind) in [
                    (SearchKind::Any, None),
                    (SearchKind::Regular, Some(FileKind::Regular)),
                    (SearchKind::Directory, Some(FileKind::Directory)),
                ] {
                    for query in ["NEEDLE", r"\x80", r"\\x80", "no-result"] {
                        let relevance = order == SearchOrder::Relevance;
                        let mut staged_cursor = None;
                        let mut hint_cursor = None;
                        let mut seen = 0;
                        let mut first = None;
                        let mut second = None;
                        let mut after_first = None;
                        loop {
                            let hints = probe
                                .query_page(
                                    query,
                                    native_kind,
                                    relevance,
                                    hint_cursor.as_ref(),
                                    &cancel,
                                )
                                .unwrap();
                            let normal = receive(
                                worker
                                    .query_filtered(query.to_owned(), staged_cursor, order, kind)
                                    .unwrap(),
                            )
                            .unwrap();
                            let expected: Vec<_> = normal
                                .paths
                                .into_iter()
                                .zip(normal.items)
                                .map(|(raw, item)| {
                                    (
                                        (raw, item.identity, item.parent_identity),
                                        item.reveal_kind(),
                                    )
                                })
                                .collect();
                            assert_eq!(
                                hints.rows, expected,
                                "{show_hidden} {order:?} {kind:?} {query}"
                            );
                            assert_eq!(hints.next.is_some(), normal.next.is_some());
                            if first.is_none() {
                                first = Some(hints.rows.clone());
                                after_first = hints.next.clone();
                            } else if second.is_none() {
                                second = Some(hints.rows.clone());
                            }
                            seen += hints.rows.len();
                            hint_cursor = hints.next;
                            staged_cursor = normal.next;
                            if hint_cursor.is_none() {
                                break;
                            }
                            assert!(seen < 600, "cursor did not advance");
                        }
                        if query == "NEEDLE" {
                            let per_group = match kind {
                                SearchKind::Any => 8 + usize::from(show_hidden),
                                SearchKind::Regular => 6 + usize::from(show_hidden),
                                SearchKind::Directory => 1,
                            };
                            assert_eq!(seen, 65 * per_group);
                        }
                        if let Some(marker) = after_first {
                            // A cached first-page cursor remains usable for Back/Next.
                            let back = probe
                                .query_page(query, native_kind, relevance, None, &cancel)
                                .unwrap();
                            assert_eq!(back.rows, first.unwrap());
                            let next = probe
                                .query_page(query, native_kind, relevance, Some(&marker), &cancel)
                                .unwrap();
                            assert_eq!(next.rows, second.unwrap());
                            assert_eq!(
                                probe
                                    .query_page(
                                        "other term",
                                        native_kind,
                                        relevance,
                                        Some(&marker),
                                        &cancel
                                    )
                                    .unwrap_err(),
                                HintParityError::Invalidated
                            );
                            assert_eq!(
                                probe
                                    .query_page(
                                        query,
                                        native_kind,
                                        !relevance,
                                        Some(&marker),
                                        &cancel
                                    )
                                    .unwrap_err(),
                                HintParityError::Invalidated
                            );
                            let other_kind = if native_kind.is_none() {
                                Some(FileKind::Regular)
                            } else {
                                None
                            };
                            assert_eq!(
                                probe
                                    .query_page(
                                        query,
                                        other_kind,
                                        relevance,
                                        Some(&marker),
                                        &cancel
                                    )
                                    .unwrap_err(),
                                HintParityError::Invalidated
                            );
                        }
                    }
                }
            }
        }
        let build = || HintParityProbe::build(&root.0, id, OPTIONS, &cancel).unwrap();
        let mut first_owner = build();
        let mut other_owner = build();
        let marker = first_owner
            .query_page("needle", None, true, None, &cancel)
            .unwrap()
            .next
            .unwrap();
        assert_eq!(
            other_owner
                .query_page("needle", None, true, Some(&marker), &cancel)
                .unwrap_err(),
            HintParityError::Invalidated
        );
        // Even a correctly bound cursor cannot cross a real watched rename.
        fs::rename(
            root.0.join("group000/needle"),
            root.0.join("group000/renamed"),
        )
        .unwrap();
        assert_eq!(
            first_owner
                .query_page("needle", None, true, Some(&marker), &cancel)
                .unwrap_err(),
            HintParityError::Invalidated
        );
        let cancelled = Cancellation::default();
        cancelled.cancel();
        assert_eq!(
            other_owner
                .query_page("needle", None, true, None, &cancelled)
                .unwrap_err(),
            HintParityError::Cancelled
        );
    }

    #[cfg(feature = "files-hint-validation")]
    #[test]
    fn watched_hint_pages_match_staged_search_or_decline() {
        use jwm_file_core::{
            DirectoryHandle, FileKind, HintParityError, HintParityProbe, display_native_name,
        };
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;

        let _isolate = CACHE_TEST.lock().unwrap();
        let root = Fixture(std::env::temp_dir().join(format!(
            "jwm-hint-parity-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        )));
        fs::create_dir_all(root.0.join("nested/deep")).unwrap();
        fs::create_dir(root.0.join("report-folder")).unwrap();
        for name in [
            b"report".as_slice(),
            b"nested/deep/report",
            b"report-prefix.txt",
            b"interior-report.txt",
            b".report-hidden",
            b"item-\x80",
            b"item-\\x80",
        ] {
            fs::write(root.0.join(OsStr::from_bytes(name)), b"").unwrap();
        }
        symlink("report", root.0.join("report-link")).unwrap();
        let long_name = vec![0x81; 100];
        let long_query = display_native_name(OsStr::from_bytes(&long_name));
        assert!(long_query.len() > 256);
        fs::write(root.0.join(OsStr::from_bytes(&long_name)), b"").unwrap();
        for count in [1, 49, 50, 51, 500] {
            for i in 0..count {
                fs::write(root.0.join(format!("count{count:03}-{i:03}")), b"").unwrap();
            }
        }

        let id = DirectoryHandle::open(&root.0).unwrap().identity();
        let cancel = Cancellation::default();
        for hidden in [false, true] {
            let mut hint = HintParityProbe::build(
                &root.0,
                id,
                WalkOptions {
                    show_hidden: hidden,
                    ..OPTIONS
                },
                &cancel,
            )
            .unwrap();
            let (worker, ready) =
                IndexWorker::start_with_hidden(root.0.clone(), id, hidden).unwrap();
            assert!(!receive(ready).unwrap().incomplete && !worker.limited_monitoring());
            for order in [SearchOrder::Path, SearchOrder::Relevance] {
                for (kind, observed_kind) in [
                    (SearchKind::Any, None),
                    (SearchKind::Regular, Some(FileKind::Regular)),
                    (SearchKind::Directory, Some(FileKind::Directory)),
                ] {
                    for (query, count, declines) in [
                        ("no-match-marker", 0, false),
                        ("count001-", 1, false),
                        ("count049-", 49, false),
                        ("count050-", 50, false),
                        ("count051-", 51, true),
                        ("count500-", 500, true),
                        ("report", 0, false),
                        (r"\x80", 1, false),
                        (r"\\x80", 1, false),
                        (long_query.as_str(), 1, true),
                    ] {
                        let candidate = hint.query(
                            query,
                            observed_kind,
                            order == SearchOrder::Relevance,
                            &cancel,
                        );
                        let mut staged = Vec::new();
                        let mut cursor = None;
                        loop {
                            let page = receive(
                                worker
                                    .query_filtered(query.to_owned(), cursor, order, kind)
                                    .unwrap(),
                            )
                            .unwrap();
                            staged.extend(page.paths.into_iter().zip(page.items).map(
                                |(raw, item)| {
                                    (
                                        (raw, item.identity, item.parent_identity),
                                        item.reveal_kind(),
                                    )
                                },
                            ));
                            cursor = page.next;
                            if cursor.is_none() {
                                break;
                            }
                            assert!(staged.len() < 500);
                        }
                        if query != "report" {
                            assert_eq!(
                                staged.len(),
                                if kind == SearchKind::Directory {
                                    0
                                } else {
                                    count
                                },
                                "{hidden} {order:?} {kind:?} {query:?}",
                            );
                        } else {
                            let expected = match kind {
                                SearchKind::Any => 6 + usize::from(hidden),
                                SearchKind::Regular => 4 + usize::from(hidden),
                                SearchKind::Directory => 1,
                            };
                            assert_eq!(staged.len(), expected);
                        }
                        if declines
                            && (query == long_query.as_str() || kind != SearchKind::Directory)
                        {
                            assert_eq!(candidate, Err(HintParityError::Fallback));
                        } else {
                            assert_eq!(
                                candidate.unwrap(),
                                staged,
                                "{hidden} {order:?} {kind:?} {query:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[cfg(feature = "files-hint-validation")]
    #[test]
    #[ignore = "requires a disposable canonical 10k or 100k fixture"]
    fn compare_staged_worker_with_watched_hints() {
        use jwm_file_core::{DirectoryHandle, FileKind, HintBenchPhase, HintBenchWitness};
        use std::ffi::OsStr;
        use std::hash::{DefaultHasher, Hash, Hasher};
        use std::os::unix::ffi::OsStrExt;
        use std::path::Path;

        let root = PathBuf::from(std::env::var_os("JWM_FILE_SEARCH_PILOT_ROOT").unwrap());
        let mode = std::env::var("JWM_HINT_COMPARISON_MODE").unwrap();
        let files = std::env::var("JWM_FILE_SEARCH_PROFILE_FILES")
            .unwrap()
            .parse::<usize>()
            .unwrap();
        assert!(matches!(files, 10_000 | 100_000));
        let identity = DirectoryHandle::open(&root).unwrap().identity();
        let pause = Duration::from_millis(800);
        let (build_us, logical_bytes, first, repeat) = match mode.as_str() {
            "hint" => {
                let r = jwm_file_core::benchmark_watched_hints(&root, identity, pause);
                (r.build_us, r.logical_bytes, r.first, r.repeat)
            }
            "staged" => {
                let context = gtk4::glib::MainContext::new();
                let t = Instant::now();
                let (worker, ready) = IndexWorker::start(root.clone(), identity).unwrap();
                let summary = context.block_on(ready).unwrap().unwrap();
                let elapsed = t.elapsed().as_micros();
                assert!(!worker.limited_monitoring() && !summary.incomplete);
                let check = Cancellation::default();
                let phase = |query: &str| {
                    let t = Instant::now();
                    let page = context
                        .block_on(
                            worker
                                .query(query.to_owned(), None, SearchOrder::Path)
                                .unwrap(),
                        )
                        .unwrap()
                        .unwrap();
                    let query_us = t.elapsed().as_micros();
                    assert_eq!(page.paths.len(), 2);
                    assert!(page.next.is_none());
                    let witnesses = page
                        .paths
                        .into_iter()
                        .zip(page.items)
                        .map(|(raw, item)| {
                            jwm_file_core::validate_indexed_entry(
                                &root,
                                identity,
                                Path::new(OsStr::from_bytes(&raw)),
                                item.parent_identity,
                                item.identity,
                                FileKind::Regular,
                                &check,
                            )
                            .unwrap();
                            (raw, item.identity, item.parent_identity)
                        })
                        .collect();
                    (
                        HintBenchPhase {
                            query_us,
                            witnesses,
                        },
                        page.scope,
                    )
                };
                let (first, scope) = phase("机房交接");
                thread::sleep(pause);
                let (repeat, second_scope) = phase("机房交接.txt");
                assert_eq!(scope, second_scope);
                (elapsed, 0, first, repeat)
            }
            _ => panic!("expected hint or staged"),
        };
        let verify = |receipts: &[HintBenchWitness]| {
            let mut digest = DefaultHasher::new();
            assert_eq!(receipts.len(), 2);
            for ((raw, item, parent), (name, wanted)) in receipts.iter().zip([
                (
                    "projects/alpha/records/机房交接.txt",
                    b"alpha-proof-4701\n".as_slice(),
                ),
                (
                    "projects/beta/records/机房交接.txt",
                    b"beta-proof-7193\n".as_slice(),
                ),
            ]) {
                assert_eq!(raw, name.as_bytes());
                let bytes = std::fs::read(root.join(OsStr::from_bytes(raw))).unwrap();
                assert_eq!(bytes, wanted);
                (
                    raw,
                    item.device,
                    item.inode,
                    parent.device,
                    parent.inode,
                    bytes,
                )
                    .hash(&mut digest);
            }
            format!("{:016x}", digest.finish())
        };
        let first_exact = verify(&first.witnesses);
        let repeat_exact = verify(&repeat.witnesses);
        assert_eq!(first_exact, repeat_exact);
        let row = serde_json::json!({
            "mode":mode,"files":files,"build_us":build_us,"first_query_us":first.query_us,
            "repeat_query_us":repeat.query_us,"first_paired_total_us":build_us + first.query_us,
            "logical_hint_bytes":logical_bytes,"identity_digest":first_exact,"think_ms":800,
        });
        println!("watch-hint-ab {row}");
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
