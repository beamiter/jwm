use crate::{
    Cancellation, DirectoryOrder, DirectorySnapshot, FileEntry, FileProvider, ListError,
    ListOptions, Location,
};
#[cfg(target_os = "linux")]
use crate::{DirectoryChange, DirectoryWatch};
use std::io;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;

type Mailbox = (Mutex<State>, Condvar);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScanId(u64);

/// A transient rendering hint. Only the final ScanReply commits navigation.
pub struct ScanPreview {
    pub id: ScanId,
    pub entries: Vec<FileEntry>,
    /// Descriptor-free evidence from the directory that produced these rows.
    #[cfg(target_os = "linux")]
    pub observed_directory: Option<crate::ObservedDirectory>,
}

pub struct ScanReply {
    pub id: ScanId,
    pub result: Result<DirectorySnapshot, ListError>,
    /// Descriptor-free route evidence captured on the worker, never GTK.
    #[cfg(target_os = "linux")]
    pub observed_directory: Option<crate::ObservedDirectory>,
}

/// Accept the watch for a displayed snapshot. Dropping it rejects the watch.
/// The worker owns both watches and takes care of their cleanup.
pub struct ScanCommit {
    #[cfg(target_os = "linux")]
    candidate: Option<(Arc<Mailbox>, ScanId)>,
}

impl ScanCommit {
    pub fn commit(mut self) {
        self.decide(true);
    }

    fn decide(&mut self, accepted: bool) {
        #[cfg(not(target_os = "linux"))]
        let _ = accepted;
        #[cfg(target_os = "linux")]
        if let Some((shared, id)) = self.candidate.take() {
            let (mailbox, wake) = &*shared;
            let mut state = mailbox.lock().expect("scan mailbox poisoned");
            if !state.stopping && state.latest == id.0 && state.watch_reply == Some(id) {
                state.watch_reply = None;
                state.watch_decision = Some((id, accepted));
                if accepted {
                    state.notice = None;
                }
                wake.notify_one();
            }
        }
    }
}

impl Drop for ScanCommit {
    fn drop(&mut self) {
        self.decide(false);
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WatchNotice {
    pub id: ScanId,
    pub change: DirectoryChange,
}

enum ScanTarget {
    Location(Location),
    #[cfg(target_os = "linux")]
    Indexed(crate::IndexedLocation),
    #[cfg(target_os = "linux")]
    ListedDirectory(crate::ListedDirectory),
    #[cfg(target_os = "linux")]
    ObservedListed {
        directory: crate::ObservedListedDirectory,
        companions: Vec<crate::ObservedListedDirectory>,
    },
    #[cfg(target_os = "linux")]
    Observed {
        directory: crate::ObservedDirectory,
        held: Option<Arc<crate::DirectoryHandle>>,
    },
}

struct Request {
    id: ScanId,
    target: ScanTarget,
    options: ListOptions,
    order: DirectoryOrder,
    cancel: Cancellation,
}

#[derive(Default)]
struct State {
    latest: u64,
    pending: Option<Request>,
    active: Option<Cancellation>,
    ready: Option<ScanReply>,
    preview: Option<ScanPreview>,
    releases: Vec<mpsc::Sender<()>>,
    #[cfg(target_os = "linux")]
    notice: Option<WatchNotice>,
    #[cfg(target_os = "linux")]
    watch_reply: Option<ScanId>,
    #[cfg(target_os = "linux")]
    watch_decision: Option<(ScanId, bool)>,
    stopping: bool,
}

impl State {
    fn idle(&self) -> bool {
        if self.pending.is_some() || !self.releases.is_empty() || self.stopping {
            return false;
        }
        #[cfg(target_os = "linux")]
        if self.watch_decision.is_some() {
            return false;
        }
        true
    }
}

/// Bounded dispatcher for a desktop browsing session: one scan in flight,
/// one replaceable pending request and one latest result. No filesystem work
/// runs in submit or take_reply.
pub struct ScanWorker {
    shared: Arc<Mailbox>,
}

impl ScanWorker {
    pub fn start(provider: impl FileProvider + 'static) -> io::Result<Self> {
        Self::start_notifying(provider, || {})
    }

    /// Call a nonblocking notification hook after publishing a new reply or
    /// watch notice. The hook runs off the consumer thread, outside the lock.
    pub fn start_notifying(
        provider: impl FileProvider + 'static,
        notify: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        Self::spawn(provider, notify, false)
    }

    pub fn start_progressive_notifying(
        provider: impl FileProvider + 'static,
        notify: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        Self::spawn(provider, notify, true)
    }

    fn spawn(
        provider: impl FileProvider + 'static,
        notify: impl Fn() + Send + 'static,
        progressive: bool,
    ) -> io::Result<Self> {
        let shared = Arc::new((Mutex::new(State::default()), Condvar::new()));
        let inner = Arc::clone(&shared);
        thread::Builder::new()
            .name("jwm-file-scan".into())
            .spawn(move || run(&inner, provider, notify, progressive))?;
        Ok(Self { shared })
    }

    pub fn submit(&self, location: Location, options: ListOptions) -> ScanId {
        self.submit_ordered(location, options, DirectoryOrder::default())
    }

    pub fn submit_ordered(
        &self,
        location: Location,
        options: ListOptions,
        order: DirectoryOrder,
    ) -> ScanId {
        self.enqueue(ScanTarget::Location(location), options, order)
    }

    /// Enumerate the selected local result's verified parent, anchored below its root.
    #[cfg(target_os = "linux")]
    pub fn submit_indexed(&self, observed: crate::IndexedLocation, options: ListOptions) -> ScanId {
        self.submit_indexed_ordered(observed, options, DirectoryOrder::default())
    }

    #[cfg(target_os = "linux")]
    pub fn submit_indexed_ordered(
        &self,
        observed: crate::IndexedLocation,
        options: ListOptions,
        order: DirectoryOrder,
    ) -> ScanId {
        self.enqueue(ScanTarget::Indexed(observed), options, order)
    }

    /// List only the directory still resolved by this observed route. The
    /// worker validates its identity before and after enumeration and final
    /// sorting. This target publishes a final snapshot with no provisional rows.
    #[cfg(target_os = "linux")]
    pub fn submit_observed_ordered(
        &self,
        observed: crate::ObservedDirectory,
        options: ListOptions,
        order: DirectoryOrder,
    ) -> ScanId {
        self.enqueue(
            ScanTarget::Observed {
                directory: observed,
                held: None,
            },
            options,
            order,
        )
    }

    /// Refresh a displayed route only while it resolves to the held directory.
    /// Like observed scans, this does not publish provisional rows.
    #[cfg(target_os = "linux")]
    pub fn submit_refresh_ordered(
        &self,
        path: std::path::PathBuf,
        parent: Arc<crate::DirectoryHandle>,
        options: ListOptions,
        order: DirectoryOrder,
    ) -> ScanId {
        let directory = crate::ObservedDirectory::pinned(path, &parent);
        self.enqueue(
            ScanTarget::Observed {
                directory,
                held: Some(parent),
            },
            options,
            order,
        )
    }

    /// Open only the real child selected from its held parent observation.
    /// The selected parent and child are rechecked after enumeration and sort.
    /// This target publishes no provisional rows.
    #[cfg(target_os = "linux")]
    pub fn submit_listed_directory_ordered(
        &self,
        listed: crate::ListedDirectory,
        options: ListOptions,
        order: DirectoryOrder,
    ) -> ScanId {
        self.enqueue(ScanTarget::ListedDirectory(listed), options, order)
    }

    /// Scan one exact deferred real directory, then revalidate all companions.
    /// No provisional rows are published for this target.
    #[cfg(target_os = "linux")]
    pub fn submit_observed_listed_ordered(
        &self,
        directory: crate::ObservedListedDirectory,
        companions: Vec<crate::ObservedListedDirectory>,
        options: ListOptions,
        order: DirectoryOrder,
    ) -> ScanId {
        self.enqueue(
            ScanTarget::ObservedListed {
                directory,
                companions,
            },
            options,
            order,
        )
    }

    fn enqueue(&self, target: ScanTarget, options: ListOptions, order: DirectoryOrder) -> ScanId {
        let (state, wake) = &*self.shared;
        let mut state = state.lock().expect("scan mailbox poisoned");
        state.latest = state
            .latest
            .checked_add(1)
            .expect("scan generation exhausted");
        let id = ScanId(state.latest);
        if let Some(active) = &state.active {
            active.cancel();
        }
        // A ready result can own 100k rows. Invalidate it by generation now;
        // the worker reclaims it when it takes the next request.
        state.preview = None;
        #[cfg(target_os = "linux")]
        {
            state.watch_reply = None;
        }
        state.pending = Some(Request {
            id,
            target,
            options,
            order,
            cancel: Cancellation::default(),
        });
        wake.notify_one();
        id
    }

    #[cfg(target_os = "linux")]
    pub fn take_directory_change(&self) -> Option<WatchNotice> {
        self.shared
            .0
            .lock()
            .expect("scan mailbox poisoned")
            .notice
            .take()
    }

    pub fn take_preview(&self) -> Option<ScanPreview> {
        let mut state = self.shared.0.lock().expect("scan mailbox poisoned");
        if state.preview.as_ref()?.id.0 != state.latest {
            return None;
        }
        state.preview.take()
    }

    pub fn take_reply(&self) -> Option<ScanReply> {
        let (reply, commit) = self.take_reply_for_commit()?;
        commit.commit();
        Some(reply)
    }

    /// Take a result whose watch becomes current only if the caller commits it.
    pub fn take_reply_for_commit(&self) -> Option<(ScanReply, ScanCommit)> {
        let mut state = self.shared.0.lock().expect("scan mailbox poisoned");
        if state.ready.as_ref()?.id.0 != state.latest {
            return None;
        }
        let reply = state.ready.take()?;
        let commit = ScanCommit {
            #[cfg(target_os = "linux")]
            candidate: reply.result.is_ok().then(|| {
                state.watch_reply = Some(reply.id);
                (self.shared.clone(), reply.id)
            }),
        };
        Some((reply, commit))
    }

    /// Cancel this directory and ask its owner thread to release retained
    /// snapshots and the directory watch. The returned receiver completes only
    /// after the active provider call has returned and those resources are
    /// dropped. A blocked filesystem call can therefore delay it indefinitely.
    ///
    /// Already-consumed snapshots belong to the caller and must be released
    /// separately. A subsequent submit runs after this release barrier.
    pub fn release_directory(&self) -> mpsc::Receiver<()> {
        let (send, receive) = mpsc::channel();
        let (mailbox, wake) = &*self.shared;
        let mut state = mailbox.lock().expect("scan mailbox poisoned");
        state.latest = state
            .latest
            .checked_add(1)
            .expect("scan generation exhausted");
        if let Some(active) = &state.active {
            active.cancel();
        }
        state.pending = None;
        #[cfg(target_os = "linux")]
        {
            state.notice = None;
            state.watch_reply = None;
            state.watch_decision = None;
        }
        state.releases.push(send);
        wake.notify_one();
        receive
    }
}

impl Drop for ScanWorker {
    fn drop(&mut self) {
        let (state, wake) = &*self.shared;
        let mut state = state.lock().expect("scan mailbox poisoned");
        state.stopping = true;
        state.pending = None;
        if let Some(active) = &state.active {
            active.cancel();
        }
        // Do not join: an OS call in a dead mount may not respond to cancellation.
        wake.notify_one();
    }
}

fn run(shared: &Mailbox, provider: impl FileProvider, notify: impl Fn(), progressive: bool) {
    let (mailbox, wake) = shared;
    #[cfg(target_os = "linux")]
    let mut watch = None::<(ScanId, DirectoryWatch)>;
    #[cfg(target_os = "linux")]
    let mut candidate_watch = None::<(ScanId, Option<DirectoryWatch>)>;
    loop {
        #[cfg(target_os = "linux")]
        let watch_decision;
        let (request, superseded) = {
            let state = mailbox.lock().expect("scan mailbox poisoned");
            #[cfg(target_os = "linux")]
            let watched = watch.is_some();
            #[cfg(not(target_os = "linux"))]
            let watched = false;
            let mut state = if watched {
                wake.wait_timeout_while(state, std::time::Duration::from_millis(120), |s| s.idle())
                    .expect("scan mailbox poisoned")
                    .0
            } else {
                wake.wait_while(state, |s| s.idle())
                    .expect("scan mailbox poisoned")
            };
            if state.stopping || !state.releases.is_empty() {
                let stopping = state.stopping;
                let releases = std::mem::take(&mut state.releases);
                let ready = state.ready.take();
                let preview = state.preview.take();
                state.active = None;
                #[cfg(target_os = "linux")]
                {
                    state.notice = None;
                }
                drop(state);
                drop(ready);
                drop(preview);
                #[cfg(target_os = "linux")]
                {
                    watch = None;
                    candidate_watch = None;
                }
                for release in releases {
                    let _ = release.send(());
                }
                if stopping {
                    return;
                }
                continue;
            }
            let request = state.pending.take();
            #[cfg(target_os = "linux")]
            {
                watch_decision = state.watch_decision.take();
            }
            state.active = request.as_ref().map(|req| req.cancel.clone());
            let superseded = request.as_ref().and_then(|_| state.ready.take());
            (request, superseded)
        };
        drop(superseded);
        #[cfg(target_os = "linux")]
        if let Some((id, accepted)) = watch_decision
            && candidate_watch
                .as_ref()
                .is_some_and(|(candidate, _)| *candidate == id)
        {
            let candidate = candidate_watch.take().and_then(|(_, watch)| watch);
            if accepted {
                watch = candidate.map(|watch| (id, watch));
            }
        }
        let Some(request) = request else {
            #[cfg(target_os = "linux")]
            if let Some((id, directory_watch)) = &watch {
                let change = directory_watch
                    .read_change()
                    .unwrap_or(DirectoryChange::Invalidated);
                if change != DirectoryChange::Unchanged {
                    let mut state = mailbox.lock().expect("scan mailbox poisoned");
                    // Keep invalidation if several notifications arrive before GTK drains them.
                    if !state.stopping
                        && state.releases.is_empty()
                        && !state.watch_decision.is_some_and(|(_, accepted)| accepted)
                        && !state
                            .notice
                            .is_some_and(|n| n.change == DirectoryChange::Invalidated)
                    {
                        state.notice = Some(WatchNotice { id: *id, change });
                        drop(state);
                        notify();
                    }
                    if change == DirectoryChange::Invalidated {
                        watch = None;
                    }
                }
            }
            continue;
        };
        #[cfg(target_os = "linux")]
        {
            candidate_watch = None;
        }
        #[cfg(target_os = "linux")]
        let observed_directory = match &request.target {
            ScanTarget::Observed { directory, .. } => Some(directory.clone()),
            _ => None,
        };
        #[cfg(target_os = "linux")]
        let listed_directory = match &request.target {
            ScanTarget::ListedDirectory(listed) => Some(listed.clone()),
            _ => None,
        };
        #[cfg(target_os = "linux")]
        let observed_listed = match &request.target {
            ScanTarget::ObservedListed {
                directory,
                companions,
            } => Some((directory.clone(), companions.clone())),
            _ => None,
        };
        let result = match request.target {
            ScanTarget::Location(location)
                if progressive && request.order == DirectoryOrder::NameAscending =>
            {
                let publish = |preview| {
                    let mut state = mailbox.lock().expect("scan mailbox poisoned");
                    if !state.stopping && request.id.0 == state.latest {
                        state.preview = Some(preview);
                        drop(state);
                        notify();
                    }
                };
                #[cfg(target_os = "linux")]
                let snapshot = provider.list_with_observed_preview(
                    &location,
                    request.options,
                    &request.cancel,
                    &mut |entries, observed_directory| {
                        publish(ScanPreview {
                            id: request.id,
                            entries,
                            observed_directory,
                        })
                    },
                );
                #[cfg(not(target_os = "linux"))]
                let snapshot = provider.list_with_preview(
                    &location,
                    request.options,
                    &request.cancel,
                    &mut |entries| {
                        publish(ScanPreview {
                            id: request.id,
                            entries,
                        })
                    },
                );
                snapshot
            }
            ScanTarget::Location(location) if request.order == DirectoryOrder::NameAscending => {
                provider.list_with_watch(&location, request.options, &request.cancel)
            }
            ScanTarget::Location(location) => {
                provider.list_unordered_with_watch(&location, request.options, &request.cancel)
            }
            #[cfg(target_os = "linux")]
            ScanTarget::Indexed(observed) => observed.list(
                request.options,
                &request.cancel,
                request.order == DirectoryOrder::NameAscending,
            ),
            #[cfg(target_os = "linux")]
            ScanTarget::ListedDirectory(listed) => listed.list(
                request.options,
                &request.cancel,
                request.order == DirectoryOrder::NameAscending,
            ),
            #[cfg(target_os = "linux")]
            ScanTarget::ObservedListed { directory, .. } => directory.list(
                request.options,
                &request.cancel,
                request.order == DirectoryOrder::NameAscending,
            ),
            #[cfg(target_os = "linux")]
            ScanTarget::Observed { directory, held } => {
                let result = directory.list(
                    request.options,
                    &request.cancel,
                    request.order == DirectoryOrder::NameAscending,
                );
                drop(held);
                result
            }
        }
        .and_then(|mut snapshot| {
            if request.order != DirectoryOrder::NameAscending {
                snapshot.entries = crate::directory_order::sort_entries(
                    snapshot.entries,
                    request.order,
                    &request.cancel,
                )?;
            }
            request.cancel.check()?;
            #[cfg(target_os = "linux")]
            if let Some(observed) = observed_directory {
                observed.open(&request.cancel)?;
            }
            #[cfg(target_os = "linux")]
            if let Some(listed) = listed_directory {
                listed.open(&request.cancel)?;
            }
            #[cfg(target_os = "linux")]
            if let Some((directory, companions)) = observed_listed {
                directory.open(&request.cancel)?;
                for companion in companions {
                    companion.open(&request.cancel)?;
                }
            }
            Ok(snapshot)
        });
        #[cfg(target_os = "linux")]
        let reply_observed_directory = result.as_ref().ok().and_then(|snapshot| {
            let Location::Local(path) = &snapshot.location;
            snapshot
                .local_parent
                .as_ref()
                .map(|parent| crate::ObservedDirectory::capture(path.clone(), parent))
        });
        let mut state = mailbox.lock().expect("scan mailbox poisoned");
        state.active = None;
        if !state.stopping && request.id.0 == state.latest {
            #[cfg(target_os = "linux")]
            let result = result.map(|mut snapshot| {
                // Keep the armed watch separate until the caller accepts the
                // snapshot. Failed, rejected or unread visits leave the old watch live.
                candidate_watch = Some((request.id, snapshot.local_watch.take()));
                snapshot
            });
            state.preview = None;
            state.ready = Some(ScanReply {
                id: request.id,
                result,
                #[cfg(target_os = "linux")]
                observed_directory: reply_observed_directory,
            });
            drop(state);
            notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::time::{Duration, Instant};

    struct Controlled {
        started: Sender<Location>,
        unblock_first: Mutex<Receiver<()>>,
    }

    impl FileProvider for Controlled {
        fn list(
            &self,
            location: &Location,
            _: ListOptions,
            _: &Cancellation,
        ) -> Result<DirectorySnapshot, ListError> {
            self.started.send(location.clone()).unwrap();
            if *location == Location::Local("first".into()) {
                self.unblock_first
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap();
            }
            // Deliberately ignores cancellation, as a blocking filesystem can.
            Ok(DirectorySnapshot {
                location: location.clone(),
                entries: Vec::new(),
                skipped_entries: 0,
                #[cfg(target_os = "linux")]
                local_parent: None,
                #[cfg(target_os = "linux")]
                local_watch: None,
                #[cfg(target_os = "linux")]
                storage_space: None,
            })
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn progressive_reply_directory_witness_survives_release_and_guards_later_reopen() {
        use std::{
            fs,
            os::unix::{ffi::OsStrExt, fs::symlink},
            time::{SystemTime, UNIX_EPOCH},
        };
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("jwm-reply-witness-{}-{stamp}", std::process::id());
        let fixture = Fixture(std::env::temp_dir().join(name));
        let path = fixture.0.join(std::ffi::OsStr::from_bytes(b"raw-\x80"));
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("original"), b"exact original").unwrap();
        let worker = ScanWorker::start_progressive_notifying(crate::LocalProvider, || {}).unwrap();
        let reply = |expected| {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if let Some(reply) = worker.take_reply() {
                    assert_eq!(reply.id, expected);
                    return reply;
                }
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
            }
        };
        let initial = worker.submit(Location::Local(path.clone()), ListOptions::default());
        let initial = reply(initial);
        let observation = initial
            .observed_directory
            .expect("successful local reply carries worker evidence");
        assert_eq!(observation.path, path);
        let snapshot = initial.result.unwrap();
        assert_eq!(
            snapshot.local_parent.as_ref().unwrap().identity(),
            observation.identity
        );
        drop(snapshot);
        worker
            .release_directory()
            .recv_timeout(Duration::from_secs(3))
            .unwrap();

        let held = fixture.0.join("held-original");
        fs::rename(&path, &held).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("foreign"), b"replacement").unwrap();
        let rejected = worker.submit_observed_ordered(
            observation.clone(),
            ListOptions::default(),
            DirectoryOrder::NameAscending,
        );
        let rejected = reply(rejected);
        assert!(rejected.result.is_err());
        assert!(rejected.observed_directory.is_none());
        fs::remove_dir_all(&path).unwrap();
        let foreign = fixture.0.join("other-directory");
        fs::create_dir(&foreign).unwrap();
        symlink(&foreign, &path).unwrap();
        let rejected = worker.submit_observed_ordered(
            observation.clone(),
            ListOptions::default(),
            DirectoryOrder::NameAscending,
        );
        assert!(reply(rejected).result.is_err());
        fs::remove_file(&path).unwrap();
        fs::rename(&held, &path).unwrap();
        let restored = worker.submit_observed_ordered(
            observation.clone(),
            ListOptions::default(),
            DirectoryOrder::NameAscending,
        );
        let restored = reply(restored);
        assert_eq!(restored.observed_directory, Some(observation));
        assert_eq!(restored.result.unwrap().entries[0].name, "original");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn observed_listed_companion_refusal_prevents_first_snapshot_publication() {
        use std::{
            fs,
            os::unix::ffi::OsStrExt,
            time::{SystemTime, UNIX_EPOCH},
        };
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("jwm-observed-listed-{}-{stamp}", std::process::id());
        let fixture = Fixture(std::env::temp_dir().join(name));
        let first = fixture.0.join(std::ffi::OsStr::from_bytes(b"first-\x80"));
        let companion = fixture.0.join("companion");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir(&companion).unwrap();
        fs::write(first.join("a-small"), b"a").unwrap();
        fs::write(first.join("z-large"), vec![b'z'; 32]).unwrap();
        let parent = Arc::new(crate::DirectoryHandle::open(&fixture.0).unwrap());
        let observe = |path: &std::path::Path| {
            crate::ListedDirectory {
                parent: parent.clone(),
                path: path.to_owned(),
                identity: crate::DirectoryHandle::open(path).unwrap().identity(),
            }
            .observe(&Cancellation::default())
            .unwrap()
        };
        let first_observation = observe(&first);
        let companion_observation = observe(&companion);
        let (started, watching) = mpsc::channel();
        let (release, unblock_first) = mpsc::channel();
        let worker = ScanWorker::start_progressive_notifying(
            Controlled {
                started,
                unblock_first: Mutex::new(unblock_first),
            },
            || {},
        )
        .unwrap();
        worker.submit(Location::Local("first".into()), ListOptions::default());
        watching.recv_timeout(Duration::from_secs(3)).unwrap();
        let rejected = worker.submit_observed_listed_ordered(
            first_observation.clone(),
            vec![companion_observation],
            ListOptions::default(),
            DirectoryOrder::SizeDescending,
        );
        fs::rename(&companion, fixture.0.join("held-companion")).unwrap();
        fs::create_dir(&companion).unwrap();
        release.send(()).unwrap();
        let reply = |expected| {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                assert!(worker.take_preview().is_none());
                if let Some((reply, commit)) = worker.take_reply_for_commit() {
                    assert_eq!(reply.id, expected);
                    return (reply, commit);
                }
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
            }
        };
        let (refused, commit) = reply(rejected);
        assert!(refused.result.is_err());
        drop(commit);
        let accepted = worker.submit_observed_listed_ordered(
            first_observation,
            Vec::new(),
            ListOptions::default(),
            DirectoryOrder::SizeDescending,
        );
        let (accepted, commit) = reply(accepted);
        let snapshot = accepted.result.unwrap();
        assert_eq!(snapshot.location, Location::Local(first));
        assert_eq!(snapshot.entries[0].name, "z-large");
        commit.commit();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn listed_directory_checks_after_queue_wait_and_never_publishes_a_prefix() {
        use std::{
            fs,
            time::{SystemTime, UNIX_EPOCH},
        };
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "jwm-listed-scan-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        )));
        let path = fixture.0.join("selected");
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("a-small"), b"a").unwrap();
        fs::write(path.join("z-large"), vec![b'z'; 32]).unwrap();
        let listed = crate::ListedDirectory {
            parent: Arc::new(crate::DirectoryHandle::open(&fixture.0).unwrap()),
            path: path.clone(),
            identity: crate::DirectoryHandle::open(&path).unwrap().identity(),
        };
        let (started, watching) = mpsc::channel();
        let (release, unblock_first) = mpsc::channel();
        let worker = ScanWorker::start_progressive_notifying(
            Controlled {
                started,
                unblock_first: Mutex::new(unblock_first),
            },
            || {},
        )
        .unwrap();
        worker.submit(Location::Local("first".into()), ListOptions::default());
        assert_eq!(
            watching.recv_timeout(Duration::from_secs(3)).unwrap(),
            Location::Local("first".into())
        );
        let failed = worker.submit_listed_directory_ordered(
            listed.clone(),
            ListOptions::default(),
            DirectoryOrder::NameAscending,
        );
        let original = fixture.0.join("original");
        fs::rename(&path, &original).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("replacement-sentinel"), b"other directory").unwrap();
        release.send(()).unwrap();
        let reply = |expected| {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                assert!(worker.take_preview().is_none());
                if let Some((reply, commit)) = worker.take_reply_for_commit() {
                    assert_eq!(reply.id, expected);
                    return (reply, commit);
                }
                assert!(
                    Instant::now() < deadline,
                    "listed directory scan never completed"
                );
                thread::sleep(Duration::from_millis(1));
            }
        };
        assert!(reply(failed).0.result.is_err());
        fs::remove_file(path.join("replacement-sentinel")).unwrap();
        fs::remove_dir(&path).unwrap();
        fs::rename(&original, &path).unwrap();
        let valid = worker.submit_listed_directory_ordered(
            listed.clone(),
            ListOptions::default(),
            DirectoryOrder::SizeDescending,
        );
        let (accepted, commit) = reply(valid);
        let snapshot = accepted.result.unwrap();
        assert_eq!(snapshot.local_parent.unwrap().identity(), listed.identity);
        assert_eq!(
            snapshot
                .entries
                .iter()
                .map(|entry| entry.name.as_os_str())
                .collect::<Vec<_>>(),
            [
                std::ffi::OsStr::new("z-large"),
                std::ffi::OsStr::new("a-small")
            ]
        );
        commit.commit();
    }

    #[test]
    fn ready_hook_follows_reply_publication_and_ignores_superseded_scans() {
        let (started, watching) = mpsc::channel();
        let (release, unblock_first) = mpsc::channel();
        let (signal, readable) = mpsc::channel();
        let worker = ScanWorker::start_notifying(
            Controlled {
                started,
                unblock_first: Mutex::new(unblock_first),
            },
            move || {
                let _ = signal.send(());
            },
        )
        .unwrap();
        worker.submit(Location::Local("first".into()), ListOptions::default());
        watching.recv_timeout(Duration::from_secs(3)).unwrap();
        let id = worker.submit(Location::Local("second".into()), ListOptions::default());
        assert!(readable.try_recv().is_err());
        release.send(()).unwrap();
        readable.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(worker.take_reply().unwrap().id, id);
        assert!(readable.try_recv().is_err());
    }

    #[test]
    fn rapid_revisits_reject_queued_preview_late_preview_and_final_from_first_visit() {
        struct Publishing {
            resume: Mutex<Receiver<()>>,
        }
        impl FileProvider for Publishing {
            fn list(
                &self,
                _: &Location,
                _: ListOptions,
                _: &Cancellation,
            ) -> Result<DirectorySnapshot, ListError> {
                unreachable!()
            }

            fn list_with_preview(
                &self,
                location: &Location,
                _: ListOptions,
                cancel: &Cancellation,
                publish: &mut dyn FnMut(Vec<FileEntry>),
            ) -> Result<DirectorySnapshot, ListError> {
                publish(Vec::new());
                self.resume
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
                if cancel.check().is_err() {
                    // A slow provider can produce both callbacks after cancellation.
                    publish(Vec::new());
                }
                Ok(DirectorySnapshot {
                    location: location.clone(),
                    entries: Vec::new(),
                    skipped_entries: 0,
                    #[cfg(target_os = "linux")]
                    local_parent: None,
                    #[cfg(target_os = "linux")]
                    local_watch: None,
                    #[cfg(target_os = "linux")]
                    storage_space: None,
                })
            }
        }
        let (resume, wait) = mpsc::channel();
        let (signal, wake) = mpsc::channel();
        let worker = ScanWorker::start_progressive_notifying(
            Publishing {
                resume: Mutex::new(wait),
            },
            move || {
                let _ = signal.send(());
            },
        )
        .unwrap();
        let directory = Location::Local("same-directory".into());
        let first = worker.submit(directory.clone(), ListOptions::default());
        wake.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.submit(Location::Local("elsewhere".into()), ListOptions::default());
        let last = worker.submit(directory, ListOptions { show_hidden: true });
        assert_ne!(first, last);
        assert!(worker.take_preview().is_none());
        resume.send(()).unwrap();
        wake.recv_timeout(Duration::from_secs(5)).unwrap();
        let preview = worker.take_preview().unwrap();
        assert_eq!(preview.id, last);
        #[cfg(target_os = "linux")]
        assert!(preview.observed_directory.is_none());
        assert!(worker.take_reply().is_none());
        resume.send(()).unwrap();
        wake.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(worker.take_reply().unwrap().id, last);
        assert!(wake.try_recv().is_err());
    }

    #[test]
    fn new_generation_invalidates_an_unread_full_snapshot() {
        let (started, watching) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let (signal, wake) = mpsc::channel();
        let worker = ScanWorker::start_notifying(
            Controlled {
                started,
                unblock_first: Mutex::new(wait),
            },
            move || {
                let _ = signal.send(());
            },
        )
        .unwrap();
        worker.submit(Location::Local("completed".into()), ListOptions::default());
        watching.recv_timeout(Duration::from_secs(5)).unwrap();
        wake.recv_timeout(Duration::from_secs(5)).unwrap();
        // "first" is the mock's blocking mount. Keep its result in flight while
        // checking for the undrained snapshot from the previous directory.
        let id = worker.submit(Location::Local("first".into()), ListOptions::default());
        assert!(worker.take_reply().is_none());
        watching.recv_timeout(Duration::from_secs(5)).unwrap();
        release.send(()).unwrap();
        wake.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(worker.take_reply().unwrap().id, id);
    }

    #[test]
    fn directory_release_waits_for_active_io_and_precedes_a_later_submission() {
        struct Releasing {
            started: Sender<Location>,
            resume: Mutex<Receiver<()>>,
            acknowledgements: Arc<Mutex<Vec<Receiver<()>>>>,
        }
        impl FileProvider for Releasing {
            fn list(
                &self,
                location: &Location,
                _: ListOptions,
                _: &Cancellation,
            ) -> Result<DirectorySnapshot, ListError> {
                if *location == Location::Local("blocked".into()) {
                    self.started.send(location.clone()).unwrap();
                    self.resume
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(3))
                        .unwrap();
                } else {
                    let mut acknowledgements = self.acknowledgements.lock().unwrap();
                    assert_eq!(acknowledgements.len(), 2);
                    for acknowledgement in acknowledgements.drain(..) {
                        assert_eq!(acknowledgement.try_recv(), Ok(()));
                    }
                    self.started.send(location.clone()).unwrap();
                }
                // Ignore cancellation to model a provider returning late.
                Ok(DirectorySnapshot {
                    location: location.clone(),
                    entries: Vec::new(),
                    skipped_entries: 0,
                    #[cfg(target_os = "linux")]
                    local_parent: None,
                    #[cfg(target_os = "linux")]
                    local_watch: None,
                    #[cfg(target_os = "linux")]
                    storage_space: None,
                })
            }
        }
        let (started, watching) = mpsc::channel();
        let (resume, blocked) = mpsc::channel();
        let acknowledgements = Arc::new(Mutex::new(Vec::new()));
        let worker = ScanWorker::start(Releasing {
            started,
            resume: Mutex::new(blocked),
            acknowledgements: acknowledgements.clone(),
        })
        .unwrap();
        worker.submit(Location::Local("blocked".into()), ListOptions::default());
        watching.recv_timeout(Duration::from_secs(3)).unwrap();
        let first = worker.release_directory();
        assert_eq!(first.try_recv(), Err(mpsc::TryRecvError::Empty));
        let second = worker.release_directory();
        acknowledgements.lock().unwrap().extend([first, second]);
        let latest = worker.submit(
            Location::Local("after-release".into()),
            ListOptions::default(),
        );
        assert!(worker.take_reply().is_none());
        resume.send(()).unwrap();
        assert_eq!(
            watching.recv_timeout(Duration::from_secs(3)).unwrap(),
            Location::Local("after-release".into())
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        let reply = loop {
            if let Some(reply) = worker.take_reply() {
                break reply;
            }
            assert!(Instant::now() < deadline, "later scan did not publish");
            thread::yield_now();
        };
        assert_eq!(reply.id, latest);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn directory_release_drops_unread_parent_and_watch_before_acknowledging() {
        use std::fs;
        use std::time::{SystemTime, UNIX_EPOCH};
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "jwm-scan-release-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
        )));
        fs::create_dir(&fixture.0).unwrap();
        let (send, completed) = mpsc::channel();
        let worker = ScanWorker::start_notifying(crate::LocalProvider, move || {
            let _ = send.send(());
        })
        .unwrap();
        worker.submit(Location::Local(fixture.0.clone()), ListOptions::default());
        completed.recv_timeout(Duration::from_secs(3)).unwrap();
        let parent = worker
            .shared
            .0
            .lock()
            .unwrap()
            .ready
            .as_ref()
            .unwrap()
            .result
            .as_ref()
            .unwrap()
            .local_parent
            .as_ref()
            .unwrap()
            .clone();
        let weak_parent = Arc::downgrade(&parent);
        drop(parent);
        let released = worker.release_directory();
        assert!(worker.take_reply().is_none());
        released.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(weak_parent.upgrade().is_none());
        // After acknowledgement the previous watch must no longer produce
        // notices, even when its directory changes.
        fs::write(fixture.0.join("after-release"), b"new").unwrap();
        assert!(completed.recv_timeout(Duration::from_millis(250)).is_err());
        assert!(worker.take_directory_change().is_none());
    }

    #[test]
    fn superseded_running_and_queued_requests_never_reach_the_view() {
        let (started, watching) = mpsc::channel();
        let (release, unblock_first) = mpsc::channel();
        let worker = ScanWorker::start(Controlled {
            started,
            unblock_first: Mutex::new(unblock_first),
        })
        .unwrap();
        let first = Location::Local("first".into());
        worker.submit(first.clone(), ListOptions::default());
        assert_eq!(
            watching.recv_timeout(Duration::from_secs(3)).unwrap(),
            first
        );
        for n in 0..100 {
            worker.submit(
                Location::Local(format!("skipped-{n}").into()),
                ListOptions::default(),
            );
        }
        let last = Location::Local("last".into());
        let id = worker.submit(last.clone(), ListOptions::default());
        release.send(()).unwrap();
        assert_eq!(watching.recv_timeout(Duration::from_secs(3)).unwrap(), last);
        let deadline = Instant::now() + Duration::from_secs(3);
        let reply = loop {
            if let Some(reply) = worker.take_reply() {
                break reply;
            }
            assert!(Instant::now() < deadline, "latest scan never completed");
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(reply.id, id);
        assert_eq!(reply.result.unwrap().location, last);
        assert!(worker.take_reply().is_none());
    }

    #[test]
    fn thousand_consecutive_switches_keep_only_latest_preview_and_final_with_bounded_io() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Default)]
        struct Counts {
            calls: AtomicUsize,
            active: AtomicUsize,
            peak: AtomicUsize,
            previews: AtomicUsize,
            late_previews: AtomicUsize,
            finals: AtomicUsize,
        }
        struct Uncancellable {
            counts: Arc<Counts>,
            started: Sender<(Location, ListOptions)>,
            release: Mutex<Receiver<()>>,
        }
        fn row(location: &Location, name: &str) -> FileEntry {
            let Location::Local(directory) = location;
            FileEntry {
                location: Location::Local(directory.join(name)),
                name: name.into(),
                kind: crate::FileKind::Regular,
                identity: None,
                bytes: Some(1),
                modified: None,
            }
        }
        impl FileProvider for Uncancellable {
            fn list(
                &self,
                _: &Location,
                _: ListOptions,
                _: &Cancellation,
            ) -> Result<DirectorySnapshot, ListError> {
                unreachable!("the acceptance must exercise progressive production dispatch")
            }
            fn list_with_preview(
                &self,
                location: &Location,
                options: ListOptions,
                cancel: &Cancellation,
                publish: &mut dyn FnMut(Vec<FileEntry>),
            ) -> Result<DirectorySnapshot, ListError> {
                let active = self.counts.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.counts.peak.fetch_max(active, Ordering::SeqCst);
                let call = self.counts.calls.fetch_add(1, Ordering::SeqCst) + 1;
                assert!(
                    call <= 2,
                    "a superseded pending request reached the provider"
                );
                let entries = vec![row(location, if call == 1 { "obsolete" } else { "latest" })];
                self.counts.previews.fetch_add(1, Ordering::SeqCst);
                publish(entries.clone());
                self.started.send((location.clone(), options)).unwrap();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
                if call == 1 {
                    assert!(
                        cancel.check().is_err(),
                        "the obsolete active scan was not cancelled"
                    );
                    // A blocked filesystem may still deliver both after cancellation.
                    self.counts.late_previews.fetch_add(1, Ordering::SeqCst);
                    publish(entries.clone());
                }
                self.counts.finals.fetch_add(1, Ordering::SeqCst);
                self.counts.active.fetch_sub(1, Ordering::SeqCst);
                Ok(DirectorySnapshot {
                    location: location.clone(),
                    entries,
                    skipped_entries: 0,
                    #[cfg(target_os = "linux")]
                    local_parent: None,
                    #[cfg(target_os = "linux")]
                    local_watch: None,
                    #[cfg(target_os = "linux")]
                    storage_space: None,
                })
            }
        }

        let counts = Arc::new(Counts::default());
        let (started, calls) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (notify, notifications) = mpsc::channel();
        let worker = ScanWorker::start_progressive_notifying(
            Uncancellable {
                counts: counts.clone(),
                started,
                release: Mutex::new(blocked),
            },
            move || {
                let _ = notify.send(());
            },
        )
        .unwrap();
        // Release blocked fixture calls even if an acceptance assertion panics.
        struct ReleaseOnDrop(Sender<()>);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = self.0.send(());
                let _ = self.0.send(());
            }
        }
        let _release_on_drop = ReleaseOnDrop(release.clone());
        let first_location = Location::Local("directory-a".into());
        let first = worker.submit(first_location.clone(), ListOptions::default());
        assert_eq!(
            calls.recv_timeout(Duration::from_secs(10)).unwrap().0,
            first_location
        );
        notifications.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(
            worker.shared.0.lock().unwrap().preview.as_ref().unwrap().id,
            first
        );

        let mut last = first;
        for switch in 1..=1_000 {
            let destination = Location::Local(
                if switch % 2 == 0 {
                    "directory-a"
                } else {
                    "directory-b"
                }
                .into(),
            );
            last = worker.submit(
                destination.clone(),
                ListOptions {
                    show_hidden: switch % 2 == 0,
                },
            );
            assert_eq!(last.0, first.0 + switch);
            assert!(
                worker.take_preview().is_none(),
                "obsolete preview became visible at switch {switch}"
            );
            assert!(
                worker.take_reply_for_commit().is_none(),
                "obsolete final became visible at switch {switch}"
            );
            let state = worker.shared.0.lock().unwrap();
            let pending = state
                .pending
                .as_ref()
                .expect("the latest request must replace the pending slot");
            assert_eq!(pending.id, last);
            assert!(
                matches!(&pending.target, ScanTarget::Location(location) if location == &destination)
            );
            assert!(state.active.as_ref().unwrap().check().is_err());
            assert!(state.preview.is_none());
            assert!(state.ready.is_none());
            assert_eq!(counts.calls.load(Ordering::SeqCst), 1);
            assert_eq!(counts.active.load(Ordering::SeqCst), 1);
        }
        assert_eq!(last.0, first.0 + 1_000);
        assert!(notifications.try_recv().is_err());
        release.send(()).unwrap();
        let (location, options) = calls.recv_timeout(Duration::from_secs(10)).unwrap();
        // The pathname is revisited, so pathname equality cannot fence this scan.
        assert_eq!(location, first_location);
        assert!(options.show_hidden);
        notifications.recv_timeout(Duration::from_secs(10)).unwrap();
        let preview = worker
            .take_preview()
            .expect("latest progressive rows missing");
        assert_eq!(preview.id, last);
        assert_eq!(preview.entries, vec![row(&first_location, "latest")]);
        assert!(worker.take_reply_for_commit().is_none());
        assert!(
            notifications.try_recv().is_err(),
            "obsolete late publication triggered a visible notification"
        );
        assert_eq!(counts.calls.load(Ordering::SeqCst), 2);
        assert_eq!(counts.peak.load(Ordering::SeqCst), 1);
        assert_eq!(counts.active.load(Ordering::SeqCst), 1);
        assert_eq!(counts.late_previews.load(Ordering::SeqCst), 1);
        assert_eq!(counts.finals.load(Ordering::SeqCst), 1);

        release.send(()).unwrap();
        notifications.recv_timeout(Duration::from_secs(10)).unwrap();
        let (reply, commit) = worker
            .take_reply_for_commit()
            .expect("latest final missing");
        assert_eq!(reply.id, last);
        let snapshot = reply.result.unwrap();
        assert_eq!(snapshot.location, first_location);
        assert_eq!(snapshot.entries, vec![row(&snapshot.location, "latest")]);
        commit.commit();
        assert!(worker.take_preview().is_none());
        assert!(worker.take_reply_for_commit().is_none());
        assert!(notifications.try_recv().is_err());
        // Fence coordinator cleanup so the exact provider-call count is not
        // merely a sampling-time observation before an extra queued call.
        worker
            .release_directory()
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        assert_eq!(counts.calls.load(Ordering::SeqCst), 2);
        assert_eq!(counts.active.load(Ordering::SeqCst), 0);
        assert_eq!(counts.peak.load(Ordering::SeqCst), 1);
        assert_eq!(counts.previews.load(Ordering::SeqCst), 2);
        assert_eq!(counts.finals.load(Ordering::SeqCst), 2);
        println!(
            "FILES-006 core scope=coordinator-fixture switches=1000 navigation_generations=1001 provider_calls=2 active_peak=1 pending_peak=1 stale_queued_preview=0 stale_late_preview=0 stale_final=0 accepted_preview=1 accepted_final=1 same_path_revisit=true"
        );
    }

    #[test]
    fn ordered_requests_sort_on_worker_and_discard_the_prior_generation_without_a_preview() {
        struct OrderedProvider {
            started: Sender<()>,
            release: Mutex<Receiver<()>>,
            previews: Arc<std::sync::atomic::AtomicUsize>,
            unordered: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl FileProvider for OrderedProvider {
            fn list(
                &self,
                location: &Location,
                _: ListOptions,
                _: &Cancellation,
            ) -> Result<DirectorySnapshot, ListError> {
                if *location == Location::Local("blocked".into()) {
                    self.started.send(()).unwrap();
                    self.release
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(3))
                        .unwrap();
                }
                Ok(DirectorySnapshot {
                    location: location.clone(),
                    entries: [("a", 4), ("b", 1), ("c", 2)]
                        .map(|(name, bytes)| FileEntry {
                            name: name.into(),
                            location: Location::Local(name.into()),
                            kind: crate::FileKind::Regular,
                            bytes: Some(bytes),
                            modified: None,
                            identity: None,
                        })
                        .to_vec(),
                    skipped_entries: 0,
                    #[cfg(target_os = "linux")]
                    local_parent: None,
                    #[cfg(target_os = "linux")]
                    local_watch: None,
                    #[cfg(target_os = "linux")]
                    storage_space: None,
                })
            }

            fn list_with_preview(
                &self,
                location: &Location,
                options: ListOptions,
                cancel: &Cancellation,
                publish: &mut dyn FnMut(Vec<FileEntry>),
            ) -> Result<DirectorySnapshot, ListError> {
                self.previews
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                publish(Vec::new());
                self.list(location, options, cancel)
            }

            fn list_unordered_with_watch(
                &self,
                location: &Location,
                options: ListOptions,
                cancel: &Cancellation,
            ) -> Result<DirectorySnapshot, ListError> {
                self.unordered
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.list(location, options, cancel)
            }
        }
        let (started, waiting) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let (wake, notified) = mpsc::channel();
        let previews = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let unordered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker = ScanWorker::start_progressive_notifying(
            OrderedProvider {
                started,
                release: Mutex::new(resume),
                previews: previews.clone(),
                unordered: unordered.clone(),
            },
            move || {
                let _ = wake.send(());
            },
        )
        .unwrap();
        worker.submit_ordered(
            Location::Local("blocked".into()),
            ListOptions::default(),
            DirectoryOrder::SizeAscending,
        );
        waiting.recv_timeout(Duration::from_secs(3)).unwrap();
        let id = worker.submit_ordered(
            Location::Local("latest".into()),
            ListOptions::default(),
            DirectoryOrder::SizeDescending,
        );
        release.send(()).unwrap();
        notified.recv_timeout(Duration::from_secs(3)).unwrap();
        let reply = worker.take_reply().unwrap();
        assert_eq!(reply.id, id);
        assert_eq!(
            reply
                .result
                .unwrap()
                .entries
                .into_iter()
                .map(|entry| entry.name)
                .collect::<Vec<_>>(),
            ["a", "c", "b"].map(std::ffi::OsString::from)
        );
        assert!(worker.take_preview().is_none());
        assert_eq!(previews.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(unordered.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert!(notified.try_recv().is_err());
    }
}
