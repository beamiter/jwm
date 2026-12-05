//! Poll published research sources without occupying foreground Knowledge jobs.

use super::{TabState, View};
use crate::{device_release, folder_terminal_handoff};
use gtk4::{gio, glib};
use jwm_file_core::Cancellation;
use jwm_knowledge::{
    store::{Root, SpaceId, Store},
    text_index::{IndexRevision, LiveIndexUpdate, LiveIndexWatch, TextIndex, TextIndexError},
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

const INTERVAL: Duration = Duration::from_millis(500);
const RETRY_DELAY: Duration = Duration::from_secs(3);
const PROBE_DELAY: Duration = Duration::from_secs(5);
const SERVICE_RETRY_DELAY: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
enum Service {
    NotStarted,
    Running,
    Retry(Instant),
}

thread_local! {
    static CONTENT_SERVICE: Cell<Service> = const { Cell::new(Service::NotStarted) };
}

/// A durable request or published root is already known when this is called.
/// Launch at most one child per Files process; the daemon arbitrates the profile lease.
pub(super) fn launch_content_service() -> bool {
    CONTENT_SERVICE.with(|service| {
        match service.get() {
            Service::Running => return true,
            Service::Retry(after) if Instant::now() < after => return false,
            _ => (),
        }
        service.set(Service::Retry(Instant::now() + SERVICE_RETRY_DELAY));
        let Ok(current) = std::env::current_exe() else {
            return false;
        };
        let program = current.with_file_name("jwm-contentd");
        if !program.is_absolute() || !folder_terminal_handoff::executable(&program) {
            return false;
        }
        let launcher = gio::SubprocessLauncher::new(
            gio::SubprocessFlags::STDOUT_SILENCE | gio::SubprocessFlags::STDERR_SILENCE,
        );
        launcher.set_cwd("/");
        for key in [
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "WAYLAND_SOCKET",
            "GDK_BACKEND",
            "DESKTOP_STARTUP_ID",
            "XDG_ACTIVATION_TOKEN",
        ] {
            launcher.unsetenv(key);
        }
        launcher.set_child_setup(|| {
            // Only the async-signal-safe system call runs in the forked child.
            unsafe { libc::setsid() };
        });
        let Ok(child) = launcher.spawn(&[program.as_os_str()]) else {
            return false;
        };
        service.set(Service::Running);
        // GIO reaps the child. No window or cancellation token owns its lifetime.
        child.wait_async(gio::Cancellable::NONE, |_| {
            CONTENT_SERVICE.with(|service| {
                service.set(Service::Retry(Instant::now() + SERVICE_RETRY_DELAY));
            });
        });
        true
    })
}

fn content_service_running() -> bool {
    CONTENT_SERVICE.with(|service| matches!(service.get(), Service::Running))
}

#[derive(Default)]
pub(super) struct Ticker {
    timer: RefCell<Option<glib::SourceId>>,
    space: Cell<Option<SpaceId>>,
    sources: RefCell<Vec<Rc<Source>>>,
    changed: RefCell<Vec<Root>>,
}

struct Source {
    root: Root,
    phase: RefCell<Phase>,
    revision: RefCell<Option<Option<IndexRevision>>>,
    receipt_revision: RefCell<Option<IndexRevision>>,
    receipt_epoch: Cell<u64>,
    reprobe: Cell<bool>,
    next_watch: Cell<Instant>,
}

enum Phase {
    Probe,
    Retry {
        after: Instant,
        watch: Option<LiveIndexWatch>,
    },
    Ready(Option<LiveIndexWatch>),
    Running(Cancellation),
}

impl Drop for Source {
    fn drop(&mut self) {
        if let Phase::Running(cancel) = self.phase.get_mut() {
            cancel.cancel();
        }
    }
}

impl Ticker {
    fn stop(&self) {
        if let Some(timer) = self.timer.take() {
            timer.remove();
        }
        self.space.set(None);
        self.sources.borrow_mut().clear();
        self.changed.borrow_mut().clear();
    }

    pub(super) fn take_changes(&self) -> Vec<Root> {
        self.changed.take()
    }
}

impl Drop for Ticker {
    fn drop(&mut self) {
        self.stop();
    }
}

impl View {
    pub(in crate::knowledge_ui) fn stop_live_index(&self) {
        self.search.live_index.stop();
    }

    pub(in crate::knowledge_ui) fn sync_live_index(self: &Rc<Self>, state: &TabState) {
        let ticker = &self.search.live_index;
        let roots = &self.catalog.borrow().roots;
        if ticker.space.get() != state.space || roots.is_empty() {
            ticker.stop();
        }
        let Some(space) = state.space.filter(|_| !roots.is_empty()) else {
            return;
        };
        ticker.space.set(Some(space));
        let mut sources = ticker.sources.borrow_mut();
        sources.retain(|source| roots.contains(&source.root));
        for root in roots {
            if !sources.iter().any(|source| source.root == *root) {
                sources.push(Rc::new(Source {
                    root: root.clone(),
                    phase: RefCell::new(Phase::Probe),
                    revision: RefCell::default(),
                    receipt_revision: RefCell::default(),
                    receipt_epoch: Cell::new(0),
                    reprobe: Cell::new(false),
                    next_watch: Cell::new(Instant::now()),
                }));
            }
        }
        if ticker.timer.borrow().is_none() {
            let view = Rc::downgrade(self);
            ticker
                .timer
                .replace(Some(glib::timeout_add_local(INTERVAL, move || {
                    let Some(view) = view.upgrade() else {
                        return glib::ControlFlow::Break;
                    };
                    view.tick_live_index();
                    glib::ControlFlow::Continue
                })));
        }
    }

    /// A manual or resumed publication can opt in a previously absent source.
    pub(in crate::knowledge_ui) fn reprobe_live_index(&self, space: SpaceId) {
        let ticker = &self.search.live_index;
        if ticker.space.get() == Some(space) {
            for source in ticker.sources.borrow().iter() {
                source.reprobe.set(true);
                source.next_watch.set(Instant::now());
            }
        }
    }

    pub(super) fn observe_refresh_publications(
        &self,
        space: SpaceId,
        revisions: Vec<(Root, IndexRevision)>,
    ) {
        let ticker = &self.search.live_index;
        if ticker.space.get() != Some(space) {
            return;
        }
        let sources = ticker.sources.borrow();
        let mut changed = ticker.changed.borrow_mut();
        for (root, revision) in revisions {
            if let Some(source) = sources.iter().find(|source| source.root == root) {
                // The explicit receipt will rerun the query on this revision.
                // A poll queued earlier must not undo that refresh.
                source.receipt_revision.replace(Some(revision));
                source
                    .receipt_epoch
                    .set(source.receipt_epoch.get().wrapping_add(1));
                changed.retain(|pending| pending != &root);
            }
        }
    }

    fn tick_live_index(self: &Rc<Self>) {
        let ticker = &self.search.live_index;
        let Some(space) = ticker.space.get() else {
            return;
        };
        if self.current().and_then(|state| state.space) != Some(space) {
            ticker.stop();
            return;
        }
        for source in ticker.sources.borrow().iter() {
            self.check_live_source(space, source);
        }
    }

    fn check_live_source(self: &Rc<Self>, space: SpaceId, source: &Rc<Source>) {
        let mut phase = source.phase.borrow_mut();
        let due = match &*phase {
            Phase::Probe | Phase::Ready(_) => true,
            Phase::Retry { after, .. } => source.reprobe.get() || Instant::now() >= *after,
            Phase::Running(_) => false,
        };
        if !due {
            return;
        }
        let Ok(hold) = device_release::hold_transfer(&[&source.root.path]) else {
            *phase = Phase::Retry {
                after: Instant::now() + RETRY_DELAY,
                watch: None,
            };
            source.reprobe.set(false);
            return;
        };
        let published = source
            .revision
            .borrow()
            .as_ref()
            .is_some_and(Option::is_some);
        let handoff = content_service_running() || (published && launch_content_service());
        let cancel = Cancellation::default();
        let existing = match std::mem::replace(&mut *phase, Phase::Running(cancel.clone())) {
            Phase::Ready(watch) | Phase::Retry { watch, .. } => watch,
            _ => None,
        };
        drop(phase);
        source.reprobe.set(false);
        let watch = if handoff { None } else { existing };
        let probe_watch =
            !handoff && published && watch.is_none() && Instant::now() >= source.next_watch.get();
        if probe_watch {
            // Another process may already own the watch. Continue passive
            // catalog polling while waiting to probe that lock again.
            source.next_watch.set(Instant::now() + PROBE_DELAY);
        }
        let receipt_epoch = source.receipt_epoch.get();
        let root = source.root.clone();
        let source = Rc::downgrade(source);
        let view = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result =
                gio::spawn_blocking(move || step(space, &root, watch, probe_watch, &cancel)).await;
            drop(hold);
            let (Some(view), Some(source)) = (view.upgrade(), source.upgrade()) else {
                return;
            };
            if view.current().and_then(|state| state.space) != Some(space) {
                return;
            }
            let Ok((watch, outcome, revision)) = result else {
                source.phase.replace(Phase::Retry {
                    after: Instant::now() + RETRY_DELAY,
                    watch: None,
                });
                return;
            };
            if source.receipt_epoch.get() != receipt_epoch {
                source.phase.replace(Phase::Ready(watch));
                if outcome == LiveIndexUpdate::Reconcile {
                    view.notify_live_index_reconcile(space);
                }
                return;
            }
            let changed = match revision {
                Ok(revision) => {
                    let published = revision.is_some();
                    let changed = source
                        .revision
                        .borrow()
                        .as_ref()
                        .is_some_and(|previous| previous != &revision);
                    let from_receipt = source
                        .receipt_revision
                        .take()
                        .is_some_and(|expected| revision.as_ref() == Some(&expected));
                    source.revision.replace(Some(revision));
                    if published {
                        source.phase.replace(Phase::Ready(watch));
                    } else {
                        source.phase.replace(Phase::Retry {
                            after: Instant::now() + PROBE_DELAY,
                            watch: None,
                        });
                    }
                    changed && !from_receipt
                }
                Err(error) => {
                    let unavailable = matches!(
                        error,
                        TextIndexError::RootNotAuthorized | TextIndexError::RootUnavailable
                    );
                    source.phase.replace(Phase::Retry {
                        after: Instant::now() + RETRY_DELAY,
                        watch: if unavailable { None } else { watch },
                    });
                    if published && unavailable {
                        source.revision.replace(Some(None));
                    }
                    published && unavailable
                }
            };
            if changed || outcome != LiveIndexUpdate::Idle {
                view.record_live_change(&source.root);
            }
            if outcome == LiveIndexUpdate::Reconcile {
                view.notify_live_index_reconcile(space);
            }
        });
    }

    fn record_live_change(&self, root: &Root) {
        {
            let mut changed = self.search.live_index.changed.borrow_mut();
            if !changed.contains(root) {
                changed.push(root.clone());
            }
        }
        self.publish_live_index_changes();
    }
}

fn step(
    space: SpaceId,
    root: &Root,
    mut watch: Option<LiveIndexWatch>,
    probe_watch: bool,
    cancel: &Cancellation,
) -> (
    Option<LiveIndexWatch>,
    LiveIndexUpdate,
    Result<Option<IndexRevision>, TextIndexError>,
) {
    let mut outcome = LiveIndexUpdate::Idle;
    let revision = (|| {
        cancel.check().map_err(|_| TextIndexError::Cancelled)?;
        let store = Store::from_environment()?;
        let index = TextIndex::from_environment()?;
        if let Some(watch) = &mut watch {
            debug_assert_eq!(watch.root(), root);
            outcome = index.step_index_source(&store, space, watch, cancel)?;
        } else if probe_watch {
            watch = index.watch_index_source(&store, space, root, cancel)?;
        }
        index.index_revision(&store, space, root)
    })();
    (watch, outcome, revision)
}
