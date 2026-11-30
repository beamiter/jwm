use crate::{
    Cancellation, DirectorySnapshot, FileEntry, FileProvider, ListError, ListOptions, Location,
};
#[cfg(target_os = "linux")]
use crate::{DirectoryChange, DirectoryWatch};
use std::io;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScanId(u64);

/// A transient rendering hint. Only the final ScanReply commits navigation.
pub struct ScanPreview {
    pub id: ScanId,
    pub entries: Vec<FileEntry>,
}

pub struct ScanReply {
    pub id: ScanId,
    pub result: Result<DirectorySnapshot, ListError>,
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
}

struct Request {
    id: ScanId,
    target: ScanTarget,
    options: ListOptions,
    cancel: Cancellation,
}

#[derive(Default)]
struct State {
    latest: u64,
    pending: Option<Request>,
    active: Option<Cancellation>,
    ready: Option<ScanReply>,
    preview: Option<ScanPreview>,
    #[cfg(target_os = "linux")]
    notice: Option<WatchNotice>,
    stopping: bool,
}

/// Bounded dispatcher for a desktop browsing session: one scan in flight,
/// one replaceable pending request and one latest result. No filesystem work
/// runs in submit or take_reply.
pub struct ScanWorker {
    shared: Arc<(Mutex<State>, Condvar)>,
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
        self.enqueue(ScanTarget::Location(location), options)
    }

    /// Enumerate the selected local result's verified parent, anchored below its root.
    #[cfg(target_os = "linux")]
    pub fn submit_indexed(&self, observed: crate::IndexedLocation, options: ListOptions) -> ScanId {
        self.enqueue(ScanTarget::Indexed(observed), options)
    }

    fn enqueue(&self, target: ScanTarget, options: ListOptions) -> ScanId {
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
        state.pending = Some(Request {
            id,
            target,
            options,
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
        self.shared
            .0
            .lock()
            .expect("scan mailbox poisoned")
            .preview
            .take()
    }

    pub fn take_reply(&self) -> Option<ScanReply> {
        let mut state = self.shared.0.lock().expect("scan mailbox poisoned");
        if state.ready.as_ref()?.id.0 != state.latest {
            return None;
        }
        state.ready.take()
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

fn run(
    shared: &(Mutex<State>, Condvar),
    provider: impl FileProvider,
    notify: impl Fn(),
    progressive: bool,
) {
    let (mailbox, wake) = shared;
    #[cfg(target_os = "linux")]
    let mut watch = None::<(ScanId, DirectoryWatch)>;
    loop {
        let (request, superseded) = {
            let state = mailbox.lock().expect("scan mailbox poisoned");
            #[cfg(target_os = "linux")]
            let watched = watch.is_some();
            #[cfg(not(target_os = "linux"))]
            let watched = false;
            let mut state = if watched {
                wake.wait_timeout_while(state, std::time::Duration::from_millis(120), |s| {
                    s.pending.is_none() && !s.stopping
                })
                .expect("scan mailbox poisoned")
                .0
            } else {
                wake.wait_while(state, |s| s.pending.is_none() && !s.stopping)
                    .expect("scan mailbox poisoned")
            };
            if state.stopping {
                return;
            }
            let request = state.pending.take();
            state.active = request.as_ref().map(|req| req.cancel.clone());
            let superseded = request.as_ref().and_then(|_| state.ready.take());
            (request, superseded)
        };
        drop(superseded);
        let Some(request) = request else {
            #[cfg(target_os = "linux")]
            if let Some((id, directory_watch)) = &watch {
                let change = directory_watch
                    .read_change()
                    .unwrap_or(DirectoryChange::Invalidated);
                if change != DirectoryChange::Unchanged {
                    let mut state = mailbox.lock().expect("scan mailbox poisoned");
                    // Keep invalidation if several notifications arrive before GTK drains them.
                    if !state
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
        let result = match request.target {
            ScanTarget::Location(location) if progressive => provider.list_with_preview(
                &location,
                request.options,
                &request.cancel,
                &mut |entries| {
                    let mut state = mailbox.lock().expect("scan mailbox poisoned");
                    if !state.stopping && request.id.0 == state.latest {
                        state.preview = Some(ScanPreview {
                            id: request.id,
                            entries,
                        });
                        drop(state);
                        notify();
                    }
                },
            ),
            ScanTarget::Location(location) => {
                provider.list_with_watch(&location, request.options, &request.cancel)
            }
            #[cfg(target_os = "linux")]
            ScanTarget::Indexed(observed) => observed.list(request.options, &request.cancel),
        };
        let mut state = mailbox.lock().expect("scan mailbox poisoned");
        state.active = None;
        if !state.stopping && request.id.0 == state.latest {
            #[cfg(target_os = "linux")]
            let result = result.map(|mut snapshot| {
                // The watch was armed before the scan and captures events that
                // happened during enumeration or while GTK applies row batches.
                watch = snapshot.local_watch.take().map(|watch| (request.id, watch));
                state.notice = None;
                snapshot
            });
            state.preview = None;
            state.ready = Some(ScanReply {
                id: request.id,
                result,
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
            })
        }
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
        assert_eq!(worker.take_preview().unwrap().id, last);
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
}
