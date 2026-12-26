//! Keep at most two detail readers across windows. File-system calls can
//! block after cancellation, so a busy window retains only its newest
//! request and a queued request never keeps a directory descriptor open.
use super::{FileRowModel, Inspector, load_detail_in_background};
use crate::device_release;
use gtk4::{gio, glib, prelude::*};
use jwm_file_core::{Cancellation, DirectoryHandle, FileEntry, FileKind, Location};
use std::{
    cell::RefCell,
    collections::VecDeque,
    path::PathBuf,
    rc::{Rc, Weak},
    sync::{self, Arc},
    time::Duration,
};

const READER_LIMIT: usize = 2;
const IDLE_BEFORE_READ: Duration = Duration::from_millis(70);

struct Request {
    generation: u64,
    position: u32,
    entries: sync::Weak<Vec<FileEntry>>,
    parent: sync::Weak<DirectoryHandle>,
    folder: PathBuf,
    cancel: Cancellation,
}

impl Request {
    fn current(&self, inspector: &Inspector) -> bool {
        inspector.visible.get()
            && inspector.generation.get() == self.generation
            && self.cancel.check().is_ok()
            && inspector.selection.is_selected(self.position)
            && inspector.selection.selection().size() == 1
            && self.entries.upgrade().is_some_and(|entries| {
                inspector
                    .selection
                    .model()
                    .and_downcast::<FileRowModel>()
                    .is_some_and(|model| model.represents(&entries))
            })
    }
}

#[derive(Default)]
pub(super) struct Scheduled {
    cancel: RefCell<Option<Cancellation>>,
    delay: RefCell<Option<glib::SourceId>>,
    waiting: RefCell<Option<Request>>,
}

impl Scheduled {
    pub(super) fn cancel(&self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        if let Some(source) = self.delay.take() {
            source.remove();
        }
        self.waiting.take();
    }
}

impl Drop for Scheduled {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Default)]
struct Readers {
    active: usize,
    queue: VecDeque<Weak<Inspector>>,
}

thread_local! {
    static READERS: RefCell<Readers> = RefCell::default();
}

impl Inspector {
    /// Delay I/O only. Selection state and commands update synchronously.
    pub(super) fn schedule(
        self: &Rc<Self>,
        parent: &Arc<DirectoryHandle>,
        folder: PathBuf,
        entries: &Arc<Vec<FileEntry>>,
        position: u32,
        generation: u64,
    ) {
        let cancel = Cancellation::default();
        self.details.cancel.replace(Some(cancel.clone()));
        let request = Request {
            generation,
            position,
            entries: Arc::downgrade(entries),
            parent: Arc::downgrade(parent),
            folder,
            cancel,
        };
        let weak = Rc::downgrade(self);
        let delay = glib::timeout_add_local_once(IDLE_BEFORE_READ, move || {
            let Some(inspector) = weak.upgrade() else {
                return;
            };
            inspector.details.delay.take();
            if !request.current(&inspector) {
                return;
            }
            inspector.details.waiting.replace(Some(request));
            READERS.with_borrow_mut(|readers| {
                readers
                    .queue
                    .retain(|entry| entry.strong_count() > 0 && !entry.ptr_eq(&weak));
                readers.queue.push_back(weak);
            });
            dispatch();
        });
        self.details.delay.replace(Some(delay));
    }
}

fn dispatch() {
    while let Some(weak) = READERS.with_borrow_mut(|readers| {
        if readers.active >= READER_LIMIT {
            return None;
        }
        readers.queue.pop_front()
    }) {
        let Some(inspector) = weak.upgrade() else {
            continue;
        };
        let Some(request) = inspector.details.waiting.take() else {
            continue;
        };
        if !request.current(&inspector) || device_release::is_preparing(&request.folder) {
            continue;
        }
        let Some(entries) = request.entries.upgrade() else {
            continue;
        };
        let Some(entry) = entries.get(request.position as usize) else {
            continue;
        };
        let (Some(parent), Some(identity)) = (request.parent.upgrade(), entry.identity) else {
            continue;
        };
        let Location::Local(path) = &entry.location;
        let (path, name, kind) = (path.clone(), entry.name.clone(), entry.kind);
        let folder = request.folder.clone();
        let cancel = request.cancel.clone();
        // The selected directory can itself be a mount point in a parent
        // list on another device. For links only the parent is opened.
        let scope = if kind == FileKind::Directory {
            &path
        } else {
            &folder
        };
        if device_release::is_preparing(scope) {
            continue;
        }
        let work = device_release::ActiveRead::track(scope, cancel.clone());
        READERS.with_borrow_mut(|readers| readers.active += 1);
        #[cfg(test)]
        probe::started();
        let reader = gio::spawn_blocking(move || {
            load_detail_in_background(&parent, &folder, &path, &name, kind, identity, &cancel)
        });
        glib::spawn_future_local(async move {
            let result = reader.await;
            #[cfg(test)]
            probe::wait().await;
            work.finish();
            READERS.with_borrow_mut(|readers| readers.active -= 1);
            dispatch();
            if let Some(inspector) = weak.upgrade().filter(|owner| request.current(owner))
                && let Ok(Some(payload)) = result
            {
                inspector.apply_payload(payload);
            }
        });
    }
}

#[cfg(test)]
pub(super) mod probe {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        pub(in crate::inspector_ui) static HOLD: Cell<bool> = const { Cell::new(false) };
        pub(in crate::inspector_ui) static HELD: Cell<usize> = const { Cell::new(0) };
        pub(in crate::inspector_ui) static STARTED: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn started() {
        STARTED.set(STARTED.get() + 1);
    }

    pub(in crate::inspector_ui) fn pending() -> usize {
        READERS.with_borrow(|readers| {
            readers
                .queue
                .iter()
                .filter_map(Weak::upgrade)
                .filter(|inspector| inspector.details.waiting.borrow().is_some())
                .count()
        })
    }

    pub(super) async fn wait() {
        if HOLD.get() {
            HELD.set(HELD.get() + 1);
            while HOLD.get() {
                glib::timeout_future(Duration::from_millis(10)).await;
            }
            HELD.set(HELD.get() - 1);
        }
    }
}
