//! A sorted first page can paint while a scan is pending. Keep it separate
//! from the selection model that file operations use and restore that model
//! synchronously when navigation supersedes the preview or the scan finishes.
use crate::row_model::FileRowModel;
#[cfg(test)]
use crate::selection::PrimarySelectionExt;
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4::glib;
use jwm_file_core::FileEntry;
use std::{cell::Cell, sync::Arc};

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
        }
    }

    pub(crate) fn show(&self, entries: Vec<FileEntry>) {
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
        if self.active.replace(false)
            && let Some(committed) = self.committed.upgrade()
        {
            self.set_model(&committed);
        }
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

        preview.show(vec![entry("next-a")]);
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
        preview.show(vec![entry("superseded")]);
        assert_eq!(list.model().as_ref(), Some(committed.upcast_ref()));
        assert_eq!(grid.model(), list.model());
        list.disconnect(handler);

        // On success, install the complete snapshot before reattaching it.
        preview.show(vec![entry("final-a")]);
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
