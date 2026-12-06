//! A sorted first page can paint while a scan is pending. Keep it separate
//! from the selection model that file operations use and restore that model
//! synchronously when navigation supersedes the preview or the scan finishes.
#[cfg(test)]
use crate::selection::PrimarySelectionExt;
use crate::{row_model::FileRowModel, tabs::TabId};
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4::glib;
use jwm_file_core::{FileEntry, ScanId};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

pub(crate) type PreviewScope = (ScanId, TabId);

pub(crate) struct PendingHome {
    scope: PreviewScope,
    item: FileEntry,
    queued: Instant,
}

impl PendingHome {
    pub(crate) fn matches(&self, scope: PreviewScope, first: Option<&FileEntry>) -> bool {
        self.scope == scope
            && self.queued.elapsed() <= Duration::from_secs(2)
            && first.is_some_and(|first| {
                self.item.location == first.location
                    && self.item.name == first.name
                    && self.item.kind == first.kind
                    && self.item.identity.is_some()
                    && self.item.identity == first.identity
            })
    }
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) struct ScrollOffsets {
    list: f64,
    grid: f64,
}

pub(crate) struct ListingPreview {
    list: glib::WeakRef<gtk::ListView>,
    grid: glib::WeakRef<gtk::GridView>,
    committed: glib::WeakRef<gtk::MultiSelection>,
    active: Cell<bool>,
    committed_offsets: Cell<ScrollOffsets>,
    first: RefCell<Option<(PreviewScope, FileEntry)>>,
    pending_home: RefCell<Option<PendingHome>>,
}

impl ListingPreview {
    pub(crate) fn new(
        list: &gtk::ListView,
        grid: &gtk::GridView,
        committed: &gtk::MultiSelection,
    ) -> Self {
        Self {
            list: list.downgrade(),
            grid: grid.downgrade(),
            committed: committed.downgrade(),
            active: Cell::new(false),
            committed_offsets: Cell::new(ScrollOffsets::default()),
            first: RefCell::default(),
            pending_home: RefCell::default(),
        }
    }

    pub(crate) fn show(&self, entries: Vec<FileEntry>, scope: Option<PreviewScope>) {
        self.cancel_home();
        *self.first.borrow_mut() = scope
            .zip(entries.first().cloned())
            .filter(|(_, first)| first.identity.is_some());
        let rows = FileRowModel::new();
        rows.replace(Arc::new(entries));
        if !self.active.replace(true) {
            self.committed_offsets.set(self.current_offsets());
        }
        self.set_model(&gtk::NoSelection::new(Some(rows)));
    }

    fn current_offsets(&self) -> ScrollOffsets {
        let list = self
            .list
            .upgrade()
            .and_then(|list| list.vadjustment())
            .map_or(0.0, |adjustment| adjustment.value());
        let grid = self
            .grid
            .upgrade()
            .and_then(|grid| grid.vadjustment())
            .map_or(0.0, |adjustment| adjustment.value());
        ScrollOffsets { list, grid }
    }

    pub(crate) fn offsets(&self) -> ScrollOffsets {
        if self.active.get() {
            self.committed_offsets.get()
        } else {
            self.current_offsets()
        }
    }

    pub(crate) fn restore_offsets(
        &self,
        views: &gtk::Stack,
        offsets: ScrollOffsets,
        is_current: impl Fn() -> bool + 'static,
    ) {
        let (list, grid) = (self.list.clone(), self.grid.clone());
        let first_tick = Cell::new(true);
        views.add_tick_callback(move |_, _| {
            if !is_current() {
                return glib::ControlFlow::Break;
            }
            // Let the new model allocate its own scroll range first.
            if first_tick.replace(false) {
                return glib::ControlFlow::Continue;
            }
            if let Some(adjustment) = list.upgrade().and_then(|list| list.vadjustment()) {
                adjustment.set_value(offsets.list);
            }
            if let Some(adjustment) = grid.upgrade().and_then(|grid| grid.vadjustment()) {
                adjustment.set_value(offsets.grid);
            }
            glib::ControlFlow::Break
        });
    }

    pub(crate) fn restore(&self) {
        self.cancel_home();
        self.first.borrow_mut().take();
        if self.active.replace(false)
            && let Some(committed) = self.committed.upgrade()
        {
            self.set_model(&committed);
        }
    }

    pub(crate) fn list_is_focused(&self, window: &gtk::ApplicationWindow) -> bool {
        window.is_active()
            && self.list.upgrade().is_some_and(|list| {
                list.is_mapped()
                    && gtk::prelude::GtkWindowExt::focus(window).is_some_and(|focus| {
                        let view = list.upcast_ref::<gtk::Widget>();
                        &focus == view || focus.is_ancestor(view)
                    })
            })
    }

    fn cancel_home(&self) {
        self.pending_home.borrow_mut().take();
    }

    pub(crate) fn take_home(&self, window: &gtk::ApplicationWindow) -> Option<PendingHome> {
        self.pending_home
            .borrow_mut()
            .take()
            .filter(|_| self.list_is_focused(window))
    }

    pub(crate) fn install_home_key(self: &Rc<Self>, window: &gtk::ApplicationWindow) {
        let controller = gtk::EventControllerKey::new();
        controller.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak_window = window.downgrade();
        let weak_preview = Rc::downgrade(self);
        controller.connect_key_pressed(move |_, key, _, modifiers| {
            let Some(p) = weak_preview.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if key == gtk::gdk::Key::Home
                && !modifiers.intersects(
                    gtk::gdk::ModifierType::SHIFT_MASK
                        | gtk::gdk::ModifierType::CONTROL_MASK
                        | gtk::gdk::ModifierType::ALT_MASK
                        | gtk::gdk::ModifierType::SUPER_MASK
                        | gtk::gdk::ModifierType::META_MASK
                        | gtk::gdk::ModifierType::HYPER_MASK,
                )
                && weak_window.upgrade().is_some_and(|w| p.list_is_focused(&w))
                && p.list
                    .upgrade()
                    .and_then(|list| list.model())
                    .is_some_and(|model| model.is::<gtk::NoSelection>())
                && let Some((scope, item)) = p.first.borrow().as_ref()
            {
                // Retain one selection-only intent. Do not replay an event,
                // open a file, or act on the provisional model.
                *p.pending_home.borrow_mut() = Some(PendingHome {
                    scope: *scope,
                    item: item.clone(),
                    queued: Instant::now(),
                });
                return glib::Propagation::Stop;
            }
            p.cancel_home();
            glib::Propagation::Proceed
        });
        window.add_controller(controller);

        let pointing = gtk::EventControllerLegacy::new();
        pointing.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak_preview = Rc::downgrade(self);
        pointing.connect_event(move |_, event| {
            if matches!(
                event.event_type(),
                gtk::gdk::EventType::ButtonPress
                    | gtk::gdk::EventType::TouchBegin
                    | gtk::gdk::EventType::Scroll
            ) && let Some(p) = weak_preview.upgrade()
            {
                p.cancel_home();
            }
            glib::Propagation::Proceed
        });
        window.add_controller(pointing);

        if let Some(list) = self.list.upgrade() {
            let focus = gtk::EventControllerFocus::new();
            let weak_preview = Rc::downgrade(self);
            focus.connect_leave(move |_| {
                if let Some(p) = weak_preview.upgrade() {
                    p.cancel_home();
                }
            });
            list.add_controller(focus);
        }
        let weak_preview = Rc::downgrade(self);
        window.connect_is_active_notify(move |window| {
            if !window.is_active()
                && let Some(p) = weak_preview.upgrade()
            {
                p.cancel_home();
            }
        });
    }

    fn set_model(&self, model: &impl IsA<gtk::SelectionModel>) {
        if let (Some(list), Some(grid)) = (self.list.upgrade(), self.grid.upgrade()) {
            // Swapping the backing model can remove a focused row widget.
            // Preserve the user's active pane without pulling focus from the
            // location entry, sidebar, comparison pane or another window.
            let contains_focus = |view: &gtk::Widget| {
                view.root()
                    .and_then(|root| root.focus())
                    .is_some_and(|focus| focus == *view || focus.is_ancestor(view))
            };
            let active_view = [list.upcast_ref::<gtk::Widget>(), grid.upcast_ref()]
                .into_iter()
                .find(|view| contains_focus(view));
            #[cfg(all(test, target_os = "linux"))]
            let started = crate::bench_ui::listing_trace_start();
            list.set_model(Some(model));
            // A synchronous notify::model handler may already have navigated
            // again and restored both views. Do not reattach the stale grid.
            if list.model().as_ref() != Some(model.as_ref()) {
                return;
            }
            grid.set_model(Some(model));
            #[cfg(all(test, target_os = "linux"))]
            if let Some(start) = started {
                eprintln!(
                    "files-list-views rows={} list_grid_set_model_ms={:.3}",
                    model.upcast_ref::<gtk::SelectionModel>().n_items(),
                    start.elapsed().as_secs_f64() * 1000.0
                );
            }
            if let Some(view) = active_view
                && !contains_focus(view)
            {
                view.grab_focus();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_file_core::{FileKind, Location};

    fn entry(name: &str) -> FileEntry {
        FileEntry {
            location: Location::Local(name.into()),
            name: name.into(),
            kind: FileKind::Regular,
            identity: None,
            bytes: None,
            modified: None,
        }
    }

    #[test]
    fn home_matches_only_same_scan_tab_and_first_file_observation() {
        use crate::tabs::Tabs;
        use jwm_file_core::{FileIdentity, ListOptions, LocalProvider, ScanWorker};
        use std::path::PathBuf;

        // Generate real opaque scope identifiers, without exposing their constructors.
        let path = PathBuf::from("/.jwm-files-test-unavailable-home-target");
        let mut tabs = Tabs::new(path.clone());
        let tab = tabs.active_id();
        assert!(tabs.new_next_at(path.clone()));
        let other_tab = tabs.active_id();
        let worker = ScanWorker::start(LocalProvider).unwrap();
        let scan = worker.submit(Location::Local(path.clone()), ListOptions::default());
        let other_scan = worker.submit(Location::Local(path), ListOptions::default());

        let mut first = entry("first.txt");
        first.identity = Some(FileIdentity {
            device: 1,
            inode: 2,
        });
        let mut home = PendingHome {
            scope: (scan, tab),
            item: first.clone(),
            queued: Instant::now(),
        };
        assert!(home.matches((scan, tab), Some(&first)));
        assert!(!home.matches((other_scan, tab), Some(&first)));
        assert!(!home.matches((scan, other_tab), Some(&first)));
        assert!(!home.matches((scan, tab), None));

        let mut replacement = first.clone();
        replacement.identity = Some(FileIdentity {
            device: 1,
            inode: 3,
        });
        assert!(!home.matches((scan, tab), Some(&replacement)));
        replacement = first.clone();
        replacement.name = "alias.txt".into();
        assert!(!home.matches((scan, tab), Some(&replacement)));
        replacement = first.clone();
        replacement.identity = None;
        assert!(!home.matches((scan, tab), Some(&replacement)));

        home.queued -= Duration::from_secs(3);
        assert!(!home.matches((scan, tab), Some(&first)));
    }

    #[test]
    #[ignore = "requires a private GTK display"]
    fn preview_preserves_committed_models_and_selection() {
        gtk::init().unwrap();
        let rows = FileRowModel::new();
        rows.replace(Arc::new(vec![entry("old-a"), entry("old-b")]));
        let committed = gtk::MultiSelection::new(Some(rows.clone()));
        committed.set_selected(1);
        let selected = committed.selected_item().unwrap();
        let list = gtk::ListView::builder().model(&committed).build();
        let grid = gtk::GridView::builder().model(&committed).build();
        let preview = std::rc::Rc::new(ListingPreview::new(&list, &grid, &committed));

        preview.show(vec![entry("next-a")], None);
        let prefix = list
            .model()
            .unwrap()
            .downcast::<gtk::NoSelection>()
            .unwrap();
        assert_eq!(grid.model().as_ref(), Some(prefix.upcast_ref()));
        assert_eq!(prefix.n_items(), 1);
        prefix.select_item(0, true);
        assert!(!prefix.is_selected(0));
        assert_eq!(committed.selected_item(), Some(selected.clone()));

        // Supersession or failure restores the exact selection and row object.
        preview.restore();
        assert_eq!(list.model().as_ref(), Some(committed.upcast_ref()));
        assert_eq!(grid.model(), list.model());
        assert_eq!(committed.selected_item(), Some(selected));

        // Supersession can be synchronous during the list's model notification.
        let handler = list.connect_model_notify({
            let preview = std::rc::Rc::downgrade(&preview);
            move |list| {
                if list
                    .model()
                    .is_some_and(|model| model.is::<gtk::NoSelection>())
                {
                    preview.upgrade().unwrap().restore();
                }
            }
        });
        preview.show(vec![entry("superseded")], None);
        assert_eq!(list.model().as_ref(), Some(committed.upcast_ref()));
        assert_eq!(grid.model(), list.model());
        list.disconnect(handler);

        // On success, install the complete snapshot before reattaching it.
        preview.show(vec![entry("final-a")], None);
        rows.replace(Arc::new(vec![entry("final-a"), entry("final-b")]));
        preview.restore();
        assert_eq!(list.model().unwrap().n_items(), 2);
        assert_eq!(grid.model(), list.model());
        assert_eq!(
            rows.native_name_at(1).as_deref(),
            Some(std::ffi::OsStr::new("final-b"))
        );
    }
}
