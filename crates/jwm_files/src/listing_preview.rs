//! A sorted first page can paint and carry a provisional selection while a
//! scan is pending. File operations continue to use the committed model.
#[cfg(test)]
use crate::selection::PrimarySelectionExt;
use crate::{row_model::FileRowModel, selection::SavedSelection};
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4::glib;
use jwm_file_core::{DirectoryOrder, FileEntry, ScanId};
use std::{
    cell::{Cell, RefCell},
    sync::Arc,
};

#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) struct ScrollOffsets {
    list: f64,
    grid: f64,
}

struct Prefix {
    id: ScanId,
    rows: FileRowModel,
    entries: Arc<Vec<FileEntry>>,
    selection: gtk::SelectionModel,
}

pub(crate) struct ListingPreview {
    list: glib::WeakRef<gtk::ListView>,
    grid: glib::WeakRef<gtk::GridView>,
    committed: glib::WeakRef<gtk::MultiSelection>,
    prefix: RefCell<Option<Prefix>>,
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
            prefix: RefCell::new(None),
            committed_offsets: Cell::new(ScrollOffsets::default()),
        }
    }

    pub(crate) fn show(&self, id: ScanId, entries: Vec<FileEntry>) {
        let entries = Arc::new(entries);
        let rows = FileRowModel::new();
        #[cfg(test)]
        rows.mark_provisional();
        rows.replace(entries.clone());
        // The local provider hydrates every published entry with fstatat.
        // A provider without those witnesses still gets a presentation hint.
        let selection: gtk::SelectionModel = if entries.iter().all(|entry| entry.identity.is_some())
        {
            gtk::MultiSelection::new(Some(rows.clone())).upcast()
        } else {
            gtk::NoSelection::new(Some(rows.clone())).upcast()
        };
        let prefix = Prefix {
            id,
            rows,
            entries,
            selection: selection.clone(),
        };
        if self.prefix.replace(Some(prefix)).is_none() {
            self.committed_offsets.set(self.current_offsets());
        }
        self.set_model(&selection);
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
        if self.prefix.borrow().is_some() {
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
        if self.prefix.take().is_some()
            && let Some(committed) = self.committed.upgrade()
        {
            self.set_model(&committed);
        }
    }

    pub(crate) fn selection_for(
        &self,
        id: ScanId,
        entries: &[FileEntry],
        order: DirectoryOrder,
    ) -> Option<(gtk::Bitset, ScrollOffsets)> {
        let saved = {
            let prefix = self.prefix.borrow();
            let prefix = prefix.as_ref().filter(|prefix| prefix.id == id)?;
            let selection = prefix.selection.selection();
            if selection.is_empty() {
                return None;
            }
            SavedSelection::capture(&prefix.entries, &selection)
        };
        Some((saved.rows_for(entries, order), self.current_offsets()))
    }

    pub(crate) fn finish(&self, id: ScanId, model: &FileRowModel, entries: Arc<Vec<FileEntry>>) {
        let prefix_rows = self
            .prefix
            .borrow()
            .as_ref()
            .filter(|prefix| prefix.id == id)
            .map(|prefix| prefix.rows.clone());
        if let Some(prefix_rows) = prefix_rows {
            model.replace_reusing_prefix(entries, &prefix_rows);
        } else {
            model.replace(entries);
        }
        self.restore();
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
    use jwm_file_core::{FileIdentity, FileKind, ListOptions, LocalProvider, Location, ScanWorker};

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

    fn observed(name: &str, inode: u64) -> FileEntry {
        FileEntry {
            identity: Some(FileIdentity { device: 1, inode }),
            bytes: Some(100),
            ..entry(name)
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

        let worker = ScanWorker::start(LocalProvider).unwrap();
        let scan_a = worker.submit(Location::Local("".into()), ListOptions::default());
        let scan_b = worker.submit(Location::Local("".into()), ListOptions::default());
        let order = DirectoryOrder::NameAscending;

        preview.show(scan_a, vec![entry("no-witness")]);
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
        preview.show(scan_a, vec![entry("superseded")]);
        assert_eq!(list.model().as_ref(), Some(committed.upcast_ref()));
        assert_eq!(grid.model(), list.model());
        list.disconnect(handler);

        let abandoned = observed("abandoned-a", 10);
        preview.show(scan_a, vec![abandoned.clone()]);
        list.activate_action("list.select-item", Some(&(0u32, false, false).to_variant()))
            .unwrap();
        assert!(list.model().unwrap().is_selected(0));
        assert!(committed.is_selected(1));
        assert!(preview.selection_for(scan_b, &[abandoned], order).is_none());
        preview.restore();
        assert!(committed.is_selected(1));

        let first = observed("final-a", 11);
        let second = observed("final-b", 12);
        let third = observed("final-c", 13);
        preview.show(scan_b, vec![first.clone(), second, third.clone()]);
        let prefix = list.model().and_downcast::<gtk::MultiSelection>().unwrap();
        assert!(prefix.selection().is_empty());
        let unchanged = prefix.item(0).unwrap();
        let replaced = prefix.item(1).unwrap();
        let modified = prefix.item(2).unwrap();
        grid.activate_action("list.select-item", Some(&(0u32, false, false).to_variant()))
            .unwrap();
        assert!(prefix.is_selected(0));
        prefix.select_range(1, 2, false);
        assert_eq!(prefix.selection().size(), 3);
        assert!(committed.is_selected(1));

        let complete = Arc::new(vec![
            first,
            observed("final-b", 14),
            FileEntry {
                bytes: Some(101),
                ..third
            },
            observed("final-d", 15),
        ]);
        let (carried, _) = preview.selection_for(scan_b, &complete, order).unwrap();
        assert_eq!(carried.size(), 1);
        assert!(carried.contains(0));
        preview.finish(scan_b, &rows, complete);
        assert!(committed.selection().is_empty());
        committed.set_selection(&carried, &carried);
        assert_eq!(list.model().as_ref(), Some(committed.upcast_ref()));
        assert_eq!(list.model().unwrap().n_items(), 4);
        assert_eq!(grid.model(), list.model());
        assert_eq!(rows.item(0), Some(unchanged));
        assert_ne!(rows.item(1), Some(replaced));
        assert_ne!(rows.item(2), Some(modified));
        assert_eq!(committed.selected(), 0);
        assert_eq!(
            rows.native_name_at(3).as_deref(),
            Some(std::ffi::OsStr::new("final-d"))
        );
    }
}
