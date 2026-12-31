//! Project the comparison pane's immutable directory off the GTK thread.
use super::{State, replace_visible};
use crate::{drop_copy_ui::FolderRowTargets, find_in_folder::QueryWork, row_model::FileRowModel};
use gtk4::{self as gtk, glib, prelude::*};
use jwm_file_core::{Cancellation, FileEntry, NameQuery, ScanId};
use std::{cell::RefCell, rc::Rc, sync::Arc};

type Entries = Arc<Vec<FileEntry>>;

#[derive(Default)]
pub(super) struct Query {
    pub(super) committed: String,
    active: Option<QueryWork>,
    focus: bool,
}

impl Query {
    pub(super) fn invalidate(&mut self) -> bool {
        self.focus = false;
        self.active.take().is_some()
    }
}

pub(super) struct Filter {
    state: Rc<RefCell<State>>,
    entry: glib::WeakRef<gtk::SearchEntry>,
    listing: glib::WeakRef<gtk::ListView>,
    status: gtk::Label,
    model: FileRowModel,
    selection: gtk::MultiSelection,
    rows: Rc<FolderRowTargets>,
}

impl Filter {
    pub(super) fn install(
        state: &Rc<RefCell<State>>,
        entry: &gtk::SearchEntry,
        listing: &gtk::ListView,
        status: &gtk::Label,
        model: &FileRowModel,
        selection: &gtk::MultiSelection,
        rows: &Rc<FolderRowTargets>,
    ) -> Rc<Self> {
        let filter = Rc::new(Self {
            state: state.clone(),
            entry: entry.downgrade(),
            listing: listing.downgrade(),
            status: status.clone(),
            model: model.clone(),
            selection: selection.clone(),
            rows: rows.clone(),
        });
        // GTK delays search-changed. Invalidate immediately on every edit,
        // including transitions back to the text of a superseded request.
        entry.connect_changed({
            let filter = filter.clone();
            move |_| {
                let mut state = filter.state.borrow_mut();
                if state.filter.invalidate() && state.pending.is_none() {
                    let summary = state.status_text();
                    drop(state);
                    filter.status.set_text(&summary);
                }
            }
        });
        let focus = gtk::EventControllerFocus::new();
        focus.connect_leave({
            let state = state.clone();
            move |_| state.borrow_mut().filter.focus = false
        });
        entry.add_controller(focus);
        crate::find_in_folder::connect_folder_search(entry, {
            let filter = filter.clone();
            move || filter.apply(false)
        });
        entry.connect_activate({
            let filter = filter.clone();
            move |_| filter.apply(true)
        });
        filter
    }

    fn start(
        &self,
        source: Entries,
        query: NameQuery,
    ) -> (Cancellation, impl Future<Output = Option<Entries>> + use<>) {
        let request = QueryWork::start(self.listing.upgrade());
        let cancel = request.cancellation();
        self.state.borrow_mut().filter.active = Some(request);
        self.status.set_text("正在筛选对照目录…");
        let work = crate::find_in_folder::project_literal(source, query, cancel.clone());
        (cancel, work)
    }

    fn without_query(source: Entries, text: &str) -> Entries {
        if text.trim().is_empty() {
            source
        } else {
            // An overlong query must not expose unrelated files to Ctrl+A.
            Arc::default()
        }
    }

    pub(super) fn apply(self: &Rc<Self>, focus: bool) {
        let Some(entry) = self.entry.upgrade() else {
            return;
        };
        let text = entry.text().to_string();
        let query = NameQuery::parse(&text);
        let (source, candidates) = {
            let mut state = self.state.borrow_mut();
            if state.parent.is_none() && state.pending.is_none() {
                return;
            }
            state.filter.focus |= focus;
            if state.pending.is_some() || state.filter.active.is_some() {
                return;
            }
            if state.filter.committed == text {
                drop(state);
                self.focus_result();
                return;
            }
            // In this pane there are no metadata predicates. The previous
            // literal projection is the complete candidate set for a longer
            // prefix. A fresh scan always goes through for_scan instead.
            let candidates = if state.visible.len() < state.entries.len()
                && let Some(query) = &query
                && let Some(previous) = NameQuery::parse(&state.filter.committed)
                && query.refines(&previous)
            {
                state.visible.clone()
            } else {
                state.entries.clone()
            };
            (state.entries.clone(), candidates)
        };
        let Some(query) = query else {
            let visible = Self::without_query(source, &text);
            self.commit(text, visible);
            return;
        };
        let (cancel, work) = self.start(candidates, query);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let received = work.await;
            let Some(filter) = weak.upgrade() else { return };
            if cancel.check().is_err() {
                return;
            }
            {
                let mut state = filter.state.borrow_mut();
                if state.filter.active.take().is_none()
                    || state.pending.is_some()
                    || !Arc::ptr_eq(&source, &state.entries)
                    || filter
                        .entry
                        .upgrade()
                        .is_none_or(|entry| entry.text().as_str() != text)
                {
                    return;
                }
            }
            let Some(visible) = received else {
                filter.state.borrow_mut().filter.focus = false;
                filter.status.set_text("未收到筛选结果。按回车重试。");
                return;
            };
            filter.commit(text, visible);
        });
    }

    fn commit(&self, text: String, visible: Entries) {
        let summary = {
            let mut state = self.state.borrow_mut();
            state.filter.committed = text;
            state.visible = visible.clone();
            state.status_text()
        };
        if !self.model.represents(&visible) {
            replace_visible(&self.model, &self.selection, visible.clone(), true);
        }
        if self.model.represents(&visible) {
            self.status.set_text(&summary);
            self.focus_result();
        }
    }

    pub(super) fn focus_result(&self) {
        {
            let mut state = self.state.borrow_mut();
            if state.pending.is_some()
                || state.filter.active.is_some()
                || !std::mem::take(&mut state.filter.focus)
                || !self.model.represents(&state.visible)
            {
                return;
            }
        }
        let Some(entry) = self.entry.upgrade() else {
            return;
        };
        let Some(list) = self.listing.upgrade() else {
            return;
        };
        let Some(root) = entry.root().and_downcast::<gtk::Window>() else {
            return;
        };
        if !entry.is_mapped()
            || !gtk::prelude::GtkWindowExt::focus(&root).is_some_and(|focus| {
                focus == *entry.upcast_ref::<gtk::Widget>() || focus.is_ancestor(&entry)
            })
            || self.selection.n_items() == 0
        {
            return;
        }
        if self.selection.selection().is_empty() {
            self.selection.select_item(0, true);
        }
        list.grab_focus();
        crate::type_ahead::focus_row(
            list.upcast_ref(),
            &self.rows,
            &self.model,
            self.selection.selection().minimum(),
        );
    }

    /// Hold the scan commit until its matching projection is ready. An edit
    /// reuses the new snapshot. A new navigation rejects the whole old scan.
    pub(super) async fn for_scan(
        &self,
        id: ScanId,
        source: &Entries,
    ) -> Result<(String, Entries), &'static str> {
        while self
            .state
            .borrow()
            .pending
            .as_ref()
            .is_some_and(|(current, _)| *current == id)
        {
            let Some(entry) = self.entry.upgrade() else {
                break;
            };
            let text = entry.text().to_string();
            let Some(query) = NameQuery::parse(&text) else {
                let visible = Self::without_query(source.clone(), &text);
                return Ok((text, visible));
            };
            let (cancel, work) = self.start(source.clone(), query);
            let result = work.await;
            if cancel.check().is_err() {
                continue;
            }
            self.state.borrow_mut().filter.active = None;
            return result
                .map(|visible| (text, visible))
                .ok_or("未收到筛选结果。请刷新后重试。");
        }
        Err("对照目录已变化。")
    }
}
