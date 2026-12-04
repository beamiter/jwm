//! Poll published research sources without occupying foreground Knowledge jobs.

use super::{TabState, View};
use crate::device_release;
use gtk4::{gio, glib};
use jwm_file_core::Cancellation;
use jwm_knowledge::{
    store::{Root, SpaceId, Store},
    text_index::{LiveIndexUpdate, LiveIndexWatch, TextIndex, TextIndexError},
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

const INTERVAL: Duration = Duration::from_millis(500);
const RETRY_DELAY: Duration = Duration::from_secs(3);
const PROBE_DELAY: Duration = Duration::from_secs(5);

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
    reprobe: Cell<bool>,
}

enum Phase {
    Probe,
    Retry {
        after: Instant,
        watch: Option<LiveIndexWatch>,
    },
    Ready(LiveIndexWatch),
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
                    reprobe: Cell::new(false),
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
                if !matches!(*source.phase.borrow(), Phase::Ready(_)) {
                    source.reprobe.set(true);
                }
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
        let cancel = Cancellation::default();
        let watch = match std::mem::replace(&mut *phase, Phase::Running(cancel.clone())) {
            Phase::Ready(watch) => Some(watch),
            Phase::Retry { watch, .. } => watch,
            _ => None,
        };
        drop(phase);
        source.reprobe.set(false);
        let was_armed = watch.is_some();
        let root = source.root.clone();
        let source = Rc::downgrade(source);
        let view = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || step(space, &root, watch, &cancel)).await;
            drop(hold);
            let (Some(view), Some(source)) = (view.upgrade(), source.upgrade()) else {
                return;
            };
            if view.current().and_then(|state| state.space) != Some(space) {
                return;
            }
            match result {
                Ok((Some(watch), Ok(outcome))) => {
                    source.phase.replace(Phase::Ready(watch));
                    match outcome {
                        LiveIndexUpdate::Idle => (),
                        LiveIndexUpdate::Changed => view.record_live_change(&source.root),
                        LiveIndexUpdate::Reconcile => {
                            view.record_live_change(&source.root);
                            view.notify_live_index_reconcile(space);
                        }
                    }
                }
                Ok((None, Ok(_))) => {
                    // This root may be unindexed, or watched by another window.
                    source.phase.replace(Phase::Retry {
                        after: Instant::now() + PROBE_DELAY,
                        watch: None,
                    });
                }
                Ok((watch, Err(error))) => {
                    let unavailable = matches!(
                        error,
                        TextIndexError::RootNotAuthorized | TextIndexError::RootUnavailable
                    );
                    source.phase.replace(Phase::Retry {
                        after: Instant::now() + RETRY_DELAY,
                        watch: if unavailable { None } else { watch },
                    });
                    if was_armed && unavailable {
                        view.record_live_change(&source.root);
                    }
                }
                Err(_) => {
                    source.phase.replace(Phase::Retry {
                        after: Instant::now() + RETRY_DELAY,
                        watch: None,
                    });
                }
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
    cancel: &Cancellation,
) -> (
    Option<LiveIndexWatch>,
    Result<LiveIndexUpdate, TextIndexError>,
) {
    let result = (|| {
        cancel.check().map_err(|_| TextIndexError::Cancelled)?;
        let store = Store::from_environment()?;
        let index = TextIndex::from_environment()?;
        if let Some(watch) = &mut watch {
            debug_assert_eq!(watch.root(), root);
            index.step_index_source(&store, space, watch, cancel)
        } else {
            watch = index.watch_index_source(&store, space, root, cancel)?;
            Ok(LiveIndexUpdate::Idle)
        }
    })();
    (watch, result)
}
