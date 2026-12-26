//! Explicit, read-only filename lookup below the currently loaded directory.
mod conditions;

use crate::find_in_folder::{Finder, filters::Filter};
use crate::index_worker::{Busy, IndexWorker, Ready};
use crate::{IndexedReveal, RevealRequest, Shared, native_path, tabs::TabId, trash_ui};
use conditions::Conditions;
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4::{gio, glib};
use jwm_file_core::{
    Cancellation, DirectoryHandle, FileIdentity, FileKind, NameQuery, PreviewError, WalkSummary,
    open_indexed_preview, validate_indexed_regular,
};
use jwm_file_index::{
    IndexError, IndexScope, IndexedItem, SearchCursor, SearchFilter, SearchOrder, SearchPage,
};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;

const TITLE: &str = "JWM Files · 查找子目录文件名";
pub(super) const CHANGED_ITEM: &str = "文件已变化或不可访问，请刷新此目录。";

// Cancellation cannot interrupt a blocked filesystem call. Keep two real read
// slots across all panels (including closed panels), plus one latest queued
// request per panel. A queued request owns no file descriptor or worker.
const MAX_PREVIEW_READS: usize = 2;

thread_local! {
    static PREVIEW_READS: RefCell<Vec<Weak<PathBuf>>> = const { RefCell::new(Vec::new()) };
}

fn reserve_preview_read(root: &Path) -> Option<Rc<PathBuf>> {
    PREVIEW_READS.with_borrow_mut(|reads| {
        reads.retain(|read| read.strong_count() > 0);
        if reads.len() >= MAX_PREVIEW_READS {
            return None;
        }
        let read = Rc::new(root.to_path_buf());
        reads.push(Rc::downgrade(&read));
        Some(read)
    })
}

fn preview_read_paths() -> Vec<PathBuf> {
    PREVIEW_READS.with_borrow(|reads| {
        reads
            .iter()
            .filter_map(Weak::upgrade)
            .map(|root| (*root).clone())
            .collect()
    })
}

struct PreviewRequest {
    raw: Vec<u8>,
    item: IndexedItem,
    scope: IndexScope,
    root_identity: FileIdentity,
    epoch: u64,
    generation: u64,
    cancel: Cancellation,
}

#[cfg(test)]
thread_local! {
    static TEST_PREVIEW_HELD: Cell<bool> = const { Cell::new(false) };
    static TEST_PREVIEW_HELD_PATHS: RefCell<std::collections::HashSet<PathBuf>> = RefCell::default();
    static TEST_PREVIEW_WAITING: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
    static TEST_PREVIEW_STARTED: Cell<usize> = const { Cell::new(0) };
    static TEST_SUBMITTED_QUERIES: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
pub(super) fn hold_test_preview_completion(hold: bool) {
    TEST_PREVIEW_HELD.set(hold);
}

#[cfg(test)]
pub(super) fn test_preview_completion_waiting() -> bool {
    TEST_PREVIEW_WAITING.with_borrow(|waiting| !waiting.is_empty())
}

#[cfg(test)]
pub(super) fn hold_test_preview_path(path: &str, hold: bool) {
    TEST_PREVIEW_HELD_PATHS.with_borrow_mut(|paths| {
        if hold {
            paths.insert(path.into());
        } else {
            paths.remove(Path::new(path));
        }
    });
}

#[cfg(test)]
pub(super) fn test_preview_completion_waiting_for(path: &str) -> bool {
    TEST_PREVIEW_WAITING.with_borrow(|waiting| waiting.iter().any(|item| item == Path::new(path)))
}

#[cfg(test)]
pub(super) fn test_preview_started_count() -> usize {
    TEST_PREVIEW_STARTED.get()
}

#[cfg(test)]
pub(super) fn test_submitted_query_count() -> usize {
    TEST_SUBMITTED_QUERIES.get()
}

#[cfg(test)]
async fn pause_test_preview_completion(relative: &Path) {
    let held = || {
        TEST_PREVIEW_HELD.get()
            || TEST_PREVIEW_HELD_PATHS.with_borrow(|paths| paths.contains(relative))
    };
    if held() {
        TEST_PREVIEW_WAITING.with_borrow_mut(|waiting| waiting.push(relative.to_path_buf()));
        while held() {
            glib::timeout_future(std::time::Duration::from_millis(4)).await;
        }
        TEST_PREVIEW_WAITING.with_borrow_mut(|waiting| {
            let index = waiting.iter().position(|path| path == relative).unwrap();
            waiting.swap_remove(index);
        });
    }
}

type RevealInFolder = Rc<dyn Fn(PathBuf, RevealRequest)>;

pub(super) fn install(
    window: &gtk::ApplicationWindow,
    state: &Shared,
    status: &gtk::Label,
    primary_views: &gtk::Stack,
    finder: &Rc<Finder>,
    reveal_in_folder: impl Fn(PathBuf, RevealRequest) + 'static,
) {
    let finder = Rc::downgrade(finder);
    let action = gio::SimpleAction::new("search-subdirectories", None);
    let window_ref = window.downgrade();
    let state_ref = Rc::downgrade(state);
    let status_ref = status.downgrade();
    let primary_views = primary_views.downgrade();
    let panel_ref = RefCell::new(Weak::<SearchPanel>::new());
    let reveal_in_folder: RevealInFolder = Rc::new(reveal_in_folder);
    action.connect_activate(move |_, _| {
        let (Some(window), Some(state), Some(status)) = (
            window_ref.upgrade(),
            state_ref.upgrade(),
            status_ref.upgrade(),
        ) else {
            return;
        };
        if state.borrow().in_knowledge() {
            return;
        }
        if let Some(ui) = panel_ref.borrow().upgrade().filter(|ui| !ui.closed.get())
            && let Some(panel) = ui.window.upgrade()
        {
            if current(&ui.browser) {
                panel.present();
                return;
            }
            panel.close();
        }
        let selected = {
            let browser = state.borrow();
            if browser.pending.is_some() {
                None
            } else {
                browser.parent.as_ref().map(|parent| {
                    (
                        browser.tabs.active_id(),
                        browser.path().clone(),
                        parent.clone(),
                    )
                })
            }
        };
        let Some((tab, root, held)) = selected else {
            status.set_text("请先打开一个已载入的本地目录。");
            return;
        };
        if crate::device_release::is_preparing(&root) {
            status.set_text(crate::device_release::PREPARING);
            return;
        }
        if let Some(ui) = show(
            &window,
            BrowserScope {
                state: Rc::downgrade(&state),
                tab,
                path: root,
                held: RefCell::new(Some(held)),
            },
            &status,
            &primary_views,
            &reveal_in_folder,
            finder.upgrade().and_then(|finder| finder.recursive_seed()),
        ) {
            panel_ref.replace(Rc::downgrade(&ui));
        }
    });
    window.add_action(&action);
}

struct BrowserScope {
    state: Weak<RefCell<crate::Browser>>,
    tab: TabId,
    path: PathBuf,
    held: RefCell<Option<Arc<DirectoryHandle>>>,
}

fn current(scope: &BrowserScope) -> bool {
    let Some(state) = scope.state.upgrade() else {
        return false;
    };
    let Some(held) = scope.held.borrow().as_ref().map(|handle| handle.identity()) else {
        return false;
    };
    let browser = state.borrow();
    if browser.tabs.active_id() != scope.tab {
        return browser.tabs.tab(scope.tab).is_some_and(|tab| {
            tab.path == scope.path
                && tab
                    .observed_directory
                    .as_ref()
                    .is_some_and(|directory| directory.identity == held)
        });
    }
    // A background reload of the same directory does not change the search root.
    browser.path() == &scope.path
        && browser.pending.as_ref().is_none_or(|(id, target)| {
            browser.automatic_scan == Some(*id) && target.path() == scope.path
        })
        && browser
            .parent
            .as_ref()
            .is_some_and(|parent| parent.identity() == held)
}

fn ready_label(summary: WalkSummary) -> String {
    format!(
        "目录已读取，可输入文件名。已跳过 {} 个挂载点。",
        summary.excluded_mounts
    )
}

#[derive(Clone, Copy, PartialEq)]
enum Direction {
    First,
    Previous,
    Next,
}

#[derive(Clone, Default)]
struct Bookmark {
    start: Option<SearchCursor>,
    selection: Option<Vec<u8>>,
    scroll: f64,
}

#[derive(Default)]
struct Pages {
    scope: Option<IndexScope>,
    paths: Vec<Vec<u8>>,
    items: Vec<IndexedItem>,
    start: Option<SearchCursor>,
    next: Option<SearchCursor>,
    first_ordinal: usize,
    history: VecDeque<Bookmark>,
}

// Keep navigation bounded even if future providers grow past the local walk budget.
// 4096 anchors cover 204,800 hits with the current 50-row page size.
const MAX_BOOKMARKS: usize = 4096;

struct SearchPanel {
    window: glib::WeakRef<gtk::Window>,
    browser: BrowserScope,
    primary_views: glib::WeakRef<gtk::Stack>,
    worker: RefCell<Option<IndexWorker>>,
    reveal_in_folder: RevealInFolder,
    pages: RefCell<Pages>,
    refresh_selection: RefCell<Option<(Vec<u8>, IndexedItem, f64)>>,
    worker_generation: Cell<u64>,
    hidden_scope: Cell<bool>,
    epoch: Cell<u64>,
    reading: Cell<bool>,
    query_epoch: Cell<Option<u64>>,
    revealing: Cell<bool>,
    opening: RefCell<Option<Cancellation>>,
    ready: Cell<bool>,
    stale: Cell<bool>,
    queued: Cell<bool>,
    closed: Cell<bool>,
    entry: gtk::Entry,
    entry_preedit: Cell<bool>,
    sort: gtk::CheckButton,
    conditions: Conditions,
    details: gtk::Label,
    page_plan: RefCell<Option<(String, SearchFilter)>>,
    show_hidden: gtk::CheckButton,
    search: gtk::Button,
    previous: gtk::Button,
    next: gtk::Button,
    refresh: gtk::Button,
    copy: gtk::Button,
    open: gtk::Button,
    reveal: gtk::Button,
    preview: gtk::Button,
    preview_current: RefCell<Option<Rc<PreviewRequest>>>,
    preview_queued: RefCell<Option<Rc<PreviewRequest>>>,
    preview_area: gtk::Box,
    preview_path: gtk::Label,
    preview_info: gtk::Label,
    preview_text: gtk::TextView,
    info: gtk::Label,
    list: gtk::ListBox,
    scroll: gtk::ScrolledWindow,
}

thread_local! {
    static PANELS: RefCell<Vec<Weak<SearchPanel>>> = const { RefCell::new(Vec::new()) };
}

fn open_panels() -> Vec<Rc<SearchPanel>> {
    PANELS.with_borrow(|panels| {
        panels
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|panel| !panel.closed.get())
            .collect()
    })
}

pub(super) fn device_paths() -> Vec<PathBuf> {
    open_panels()
        .iter()
        .map(|panel| panel.browser.path.clone())
        .chain(preview_read_paths())
        .collect()
}

pub(super) fn device_preflight(under: &dyn Fn(&Path) -> bool) -> Result<(), String> {
    if preview_read_paths().iter().any(|root| under(root))
        || open_panels()
            .iter()
            .any(|panel| under(&panel.browser.path) && !panel.idle())
    {
        return Err("请等此设备上的子目录搜索完成后再试。".into());
    }
    Ok(())
}

pub(super) fn release_on_mount(under: &dyn Fn(&Path) -> bool) {
    for panel in open_panels()
        .into_iter()
        .filter(|panel| under(&panel.browser.path))
    {
        panel.close();
        if let Some(window) = panel.window.upgrade() {
            window.close();
        }
    }
}

impl SearchPanel {
    fn close(&self) {
        self.closed.set(true);
        self.clear_preview();
        if let Some(cancel) = self.opening.take() {
            cancel.cancel();
        }
        self.worker.take();
        self.browser.held.take();
    }

    fn idle(&self) -> bool {
        !self.reading.get()
            && self.query_epoch.get().is_none()
            && !self.revealing.get()
            && self.opening.borrow().is_none()
    }

    fn controls(&self) {
        let idle = self.idle();
        let root_current = current(&self.browser);
        let text = self.entry.text();
        let overlong = text.len() > NameQuery::MAX_BYTES;
        if overlong {
            self.info.set_text(&format!(
                "查询最多支持 {} 个 UTF-8 字节，请缩短查询。",
                NameQuery::MAX_BYTES
            ));
        }
        let can_search = idle && self.ready.get() && self.has_query();
        let usable = can_search && !self.stale.get();
        let pages = self.pages.borrow();
        self.search.set_sensitive(can_search);
        self.previous
            .set_sensitive(usable && !pages.history.is_empty());
        self.next.set_sensitive(usable && pages.next.is_some());
        self.refresh.set_sensitive(idle && root_current);
        let editable_scope =
            !self.revealing.get() && self.opening.borrow().is_none() && root_current;
        self.show_hidden.set_sensitive(editable_scope);
        self.conditions.sync(editable_scope);
        let selected_row = self
            .list
            .selected_row()
            .filter(|_| usable && pages.scope.is_some())
            .map(|row| row.index() as usize);
        let selected = selected_row.is_some();
        self.copy.set_sensitive(selected);
        let item = selected_row.and_then(|i| {
            pages
                .items
                .get(i)
                .zip(pages.paths.get(i).map(Vec::as_slice))
        });
        self.update_details(item);
        let kind = item.and_then(|(item, _)| item.reveal_kind());
        self.open
            .set_sensitive(selected && root_current && kind == Some(FileKind::Regular));
        self.reveal.set_sensitive(selected && kind.is_some());
        let preview_visible = self.preview_area.is_visible();
        self.preview.set_label(if preview_visible {
            "关闭预览"
        } else {
            "预览文本"
        });
        self.preview.set_sensitive(
            preview_visible || selected && root_current && kind == Some(FileKind::Regular),
        );
    }

    fn clear_rows(&self) {
        let list = self.list.upcast_ref::<gtk::Widget>();
        if list
            .root()
            .and_then(|root| root.focus())
            .is_some_and(|focus| focus == *list || focus.is_ancestor(list))
        {
            // Removing a focused row can make GTK select a different result.
            self.entry.grab_focus();
        }
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }
    }

    fn invalidate(&self) {
        self.page_plan.take();
        self.clear_preview();
        self.cancel_open();
        self.epoch.set(self.epoch.get().wrapping_add(1));
        self.queued.set(false);
        if let Some(worker) = self.worker.borrow().as_ref() {
            worker.cancel_query();
        }
        self.refresh_selection.take();
        self.pages.replace(Pages::default());
        self.clear_rows();
        if self.ready.get() && !self.has_query() {
            self.info.set_text("输入文件名或选择筛选条件。");
        } else if self.ready.get() && !self.stale.get() {
            self.info.set_text("按 Enter 或点击「查找」。");
        }
        self.controls();
    }

    fn selected(&self) -> Option<Vec<u8>> {
        let row = self.list.selected_row()?;
        self.pages.borrow().paths.get(row.index() as usize).cloned()
    }

    fn cancel_open(&self) {
        if let Some(cancel) = self.opening.borrow().as_ref() {
            cancel.cancel();
        }
    }

    fn selected_item(&self) -> Option<(Vec<u8>, IndexedItem, IndexScope)> {
        let i = self.list.selected_row()?.index() as usize;
        let pages = self.pages.borrow();
        Some((
            pages.paths.get(i)?.clone(),
            *pages.items.get(i)?,
            pages.scope?,
        ))
    }

    fn location(&self, raw: &[u8], item: IndexedItem) -> Option<IndexedReveal> {
        Some(IndexedReveal {
            root: self.browser.path.clone(),
            root_identity: self.browser.held.borrow().as_ref()?.identity(),
            relative: PathBuf::from(OsStr::from_bytes(raw)),
            parent: item.parent_identity,
            item: item.identity,
            kind: item.reveal_kind()?,
        })
    }

    fn remember_selection(&self) {
        let selection = self.list.selected_row().and_then(|row| {
            let i = row.index() as usize;
            let pages = self.pages.borrow();
            Some((
                pages.paths.get(i)?.clone(),
                *pages.items.get(i)?,
                self.scroll.vadjustment().value(),
            ))
        });
        self.refresh_selection.replace(selection);
    }

    fn index_changed(&self, shown: IndexScope) -> bool {
        self.worker
            .borrow()
            .as_ref()
            .is_some_and(|worker| worker.is_stale(shown))
    }

    fn mark_stale(&self) {
        self.clear_preview();
        self.stale.set(true);
        self.info
            .set_text("目录已更新。按 Enter 或点击「查找」重新查找。");
    }

    fn change_hidden(self: &Rc<Self>) {
        if self.closed.get() {
            return;
        }
        let include = self.show_hidden.is_active();
        if self.revealing.get() || self.opening.borrow().is_some() {
            if include != self.hidden_scope.get() {
                self.show_hidden.set_active(self.hidden_scope.get());
            }
            return;
        }
        if include == self.hidden_scope.get() && self.worker.borrow().is_some() {
            return;
        }
        if !current(&self.browser) {
            self.root_changed();
            return;
        }
        let Some(identity) = self
            .browser
            .held
            .borrow()
            .as_ref()
            .map(|root| root.identity())
        else {
            self.root_changed();
            return;
        };
        self.worker_generation
            .set(self.worker_generation.get().wrapping_add(1));
        self.hidden_scope.set(include);
        self.ready.set(false);
        self.stale.set(true);
        self.reading.set(true);
        self.query_epoch.set(None);
        self.invalidate();
        self.worker.take();
        self.queued.set(self.has_query());
        match IndexWorker::start_with_hidden(self.browser.path.clone(), identity, include) {
            Ok((worker, answer)) => {
                self.worker.replace(Some(worker));
                self.info.set_text("正在更新搜索范围…");
                self.controls();
                self.wait_for_index(answer);
            }
            Err(error) => {
                self.reading.set(false);
                self.queued.set(false);
                self.info.set_text(&format!("无法更新搜索范围：{error}"));
                self.controls();
            }
        }
    }

    fn refresh(self: &Rc<Self>) {
        if self.closed.get() || !self.idle() || !current(&self.browser) {
            return;
        }
        let missing = self.worker.borrow().is_none();
        if missing {
            self.change_hidden();
            return;
        }
        let answer = self
            .worker
            .borrow()
            .as_ref()
            .and_then(|worker| worker.refresh(self.pages.borrow().scope).ok());
        let Some(answer) = answer else {
            self.info
                .set_text("暂时无法刷新此目录，请重试或重新打开搜索。");
            return;
        };
        self.clear_preview();
        // Leave the last completed page visible and inert until its replacement
        // arrives, so a read error preserves the user's location for retry.
        self.epoch.set(self.epoch.get().wrapping_add(1));
        self.stale.set(true);
        self.remember_selection();
        self.queued.set(self.has_query());
        self.ready.set(false);
        self.reading.set(true);
        self.info.set_text("正在刷新搜索范围…");
        self.controls();
        self.wait_for_index(answer);
    }

    fn wait_for_index(self: &Rc<Self>, answer: Ready) {
        let weak = Rc::downgrade(self);
        let generation = self.worker_generation.get();
        glib::spawn_future_local(async move {
            let response = answer.await;
            let Some(ui) = weak
                .upgrade()
                .filter(|ui| !ui.closed.get() && ui.worker_generation.get() == generation)
            else {
                return;
            };
            ui.reading.set(false);
            if !current(&ui.browser) {
                ui.root_changed();
                return;
            }
            match response {
                Ok(Ok(summary)) => {
                    ui.ready.set(true);
                    ui.stale.set(false);
                    let mut label = ready_label(summary);
                    if ui
                        .worker
                        .borrow()
                        .as_ref()
                        .is_some_and(IndexWorker::limited_monitoring)
                    {
                        label.push_str(" 当前文件系统的变化监控受限，可手动刷新。");
                    }
                    ui.info.set_text(&label);
                }
                Ok(Err(IndexError::Incomplete | IndexError::ByteBudget)) => {
                    ui.info
                        .set_text("无法完整读取搜索范围。请选择更小的目录，未显示部分结果。");
                }
                _ => ui.info.set_text("无法读取此目录用于搜索。"),
            }
            ui.controls();
            if ui.queued.replace(false) && ui.ready.get() {
                ui.submit(Direction::First);
            }
        });
    }

    fn root_changed(&self) {
        self.ready.set(false);
        self.stale.set(true);
        self.invalidate();
        self.refresh.set_sensitive(false);
        self.show_hidden.set_sensitive(false);
        self.info.set_text("当前目录已变化。请关闭后重新打开搜索。");
    }

    fn submit(self: &Rc<Self>, direction: Direction) {
        if self.closed.get() {
            return;
        }
        if !current(&self.browser) {
            self.root_changed();
            return;
        }
        let literal = self.entry.text().to_string();
        if literal.is_empty() && self.conditions.read() == Filter::default() {
            return;
        }
        if literal.len() > NameQuery::MAX_BYTES {
            self.invalidate();
            return;
        }
        if !self.idle() {
            if direction == Direction::First {
                self.queued.set(true);
                self.info.set_text("已记住本次查找，准备好后会执行。");
            }
            return;
        }
        if !self.ready.get() || (self.stale.get() && direction != Direction::First) {
            return;
        }
        if self.stale.get() {
            if self
                .worker
                .borrow()
                .as_ref()
                .is_some_and(IndexWorker::limited_monitoring)
            {
                self.refresh();
                return;
            }
            self.remember_selection();
        }
        let pages = self.pages.borrow();
        let target = match direction {
            Direction::First => Bookmark::default(),
            Direction::Previous => match pages.history.back() {
                Some(bookmark) => bookmark.clone(),
                None => return,
            },
            Direction::Next => match pages.next.clone() {
                Some(start) => Bookmark {
                    start: Some(start),
                    ..Bookmark::default()
                },
                None => return,
            },
        };
        let scope = pages.scope;
        drop(pages);
        self.clear_preview();
        let order = if self.sort.is_active() {
            SearchOrder::Relevance
        } else {
            SearchOrder::Path
        };
        let epoch = self.epoch.get();
        let generation = self.worker_generation.get();
        // The first page fixes the age cutoff and tag revision for every
        // subsequent cursor, including Previous returning to a cursorless page.
        let plan = if direction == Direction::First {
            self.conditions
                .read()
                .for_index(&self.browser.path)
                .with_name_search(&literal)
        } else if let Some(plan) = self.page_plan.borrow().clone() {
            plan
        } else {
            return;
        };
        let answer = self.worker.borrow().as_ref().map(|worker| {
            worker.query_filtered(plan.0.clone(), target.start.clone(), order, plan.1.clone())
        });
        let answer = match answer {
            Some(Ok(answer)) => {
                #[cfg(test)]
                TEST_SUBMITTED_QUERIES.set(TEST_SUBMITTED_QUERIES.get() + 1);
                answer
            }
            Some(Err(Busy::Pending)) => {
                self.query_epoch.set(Some(epoch));
                self.controls();
                self.info.set_text("正在等待搜索线程…");
                let weak = Rc::downgrade(self);
                glib::timeout_add_local_once(std::time::Duration::from_millis(25), move || {
                    let Some(ui) = weak
                        .upgrade()
                        .filter(|ui| !ui.closed.get() && ui.worker_generation.get() == generation)
                    else {
                        return;
                    };
                    ui.query_epoch.set(None);
                    if ui.queued.replace(false) {
                        ui.submit(Direction::First);
                    } else if ui.epoch.get() == epoch {
                        ui.submit(direction);
                    }
                    ui.controls();
                });
                return;
            }
            _ => {
                self.info.set_text("搜索暂不可用，请重试。");
                return;
            }
        };
        self.query_epoch.set(Some(epoch));
        self.controls();
        self.info.set_text("正在查找…");
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let response = answer.await;
            let Some(ui) = weak
                .upgrade()
                .filter(|ui| !ui.closed.get() && ui.worker_generation.get() == generation)
            else {
                return;
            };
            ui.query_epoch.set(None);
            if !current(&ui.browser) {
                ui.root_changed();
                return;
            }
            if ui.queued.replace(false) {
                ui.submit(Direction::First);
                ui.controls();
                return;
            }
            if ui.epoch.get() == epoch {
                match response {
                    Ok(Ok(page))
                        if (target.start.is_none() || page.scope == scope)
                            && !page.scope.is_some_and(|shown| ui.index_changed(shown)) =>
                    {
                        // Publish the filter snapshot only with its own page.
                        // Cancelling a refresh leaves the visible cursors bound
                        // to the previous snapshot, even for identical text.
                        ui.page_plan.replace(Some(plan));
                        ui.stale.set(false);
                        if direction != Direction::First && page.scope != scope {
                            // Previous can fetch page one without a cursor. Keep the fresh
                            // page and discard the old generation's navigation bookmark.
                            ui.remember_selection();
                            ui.show_page(Direction::First, Bookmark::default(), page);
                        } else {
                            ui.show_page(direction, target, page);
                        }
                    }
                    Ok(Ok(_)) | Ok(Err(IndexError::StaleScope)) => {
                        ui.mark_stale();
                        if direction != Direction::First {
                            ui.submit(Direction::First);
                        }
                    }
                    _ if scope.is_some_and(|shown| ui.index_changed(shown)) => ui.mark_stale(),
                    _ => ui.info.set_text("查找未完成。可再次查找或重试翻页。"),
                }
            }
            ui.controls();
        });
    }

    fn show_page(self: &Rc<Self>, direction: Direction, target: Bookmark, page: SearchPage) {
        let previous_selected = self.selected();
        let mut pages = self.pages.borrow_mut();
        match direction {
            Direction::First => {
                pages.history.clear();
                pages.first_ordinal = 0;
            }
            Direction::Next => {
                if pages.history.len() == MAX_BOOKMARKS {
                    pages.history.pop_front();
                }
                let old = Bookmark {
                    start: pages.start.take(),
                    selection: previous_selected,
                    scroll: self.scroll.vadjustment().value(),
                };
                pages.first_ordinal += pages.paths.len();
                pages.history.push_back(old);
            }
            Direction::Previous => {
                pages.history.pop_back();
                pages.first_ordinal = pages.first_ordinal.saturating_sub(page.paths.len());
            }
        }
        pages.scope = page.scope;
        pages.paths = page.paths;
        pages.items = page.items;
        pages.next = page.next;
        pages.start = target.start;
        drop(pages);

        self.clear_rows();
        let pages = self.pages.borrow();
        for raw in &pages.paths {
            let full = trash_ui::display_path(OsStr::from_bytes(raw));
            let (parent, leaf) = match full.rfind('/') {
                Some(split) => full.split_at(split + 1),
                None => ("", full.as_str()),
            };
            let label = gtk::Label::new(None);
            label.set_markup(&format!(
                "{}<b>{}</b>",
                glib::markup_escape_text(parent),
                glib::markup_escape_text(leaf)
            ));
            label.set_xalign(0.0);
            label.set_wrap(true);
            label.set_margin_top(4);
            label.set_margin_bottom(4);
            let row = gtk::ListBoxRow::new();
            row.set_child(Some(&label));
            crate::browser_chrome::accessible_text(&row, &full, None);
            self.list.append(&row);
        }
        let selected = target
            .selection
            .and_then(|raw| pages.paths.iter().position(|key| key == &raw));
        let restored = self
            .refresh_selection
            .take()
            .and_then(|(raw, saved, scroll)| {
                let i = pages.paths.iter().position(|key| key == &raw)?;
                let item = pages.items.get(i)?;
                (item.identity == saved.identity
                    && item.parent_identity == saved.parent_identity
                    && item.regular == saved.regular
                    && item.directory == saved.directory)
                    .then_some((i, scroll))
            });
        drop(pages);
        self.list.unselect_all();
        let selected = selected.or(restored.map(|(i, _)| i));
        if let Some(row) = selected.and_then(|i| self.list.row_at_index(i as i32)) {
            self.list.select_row(Some(&row));
            row.grab_focus();
        }
        let position = restored.map_or(target.scroll, |(_, scroll)| scroll);
        self.scroll.vadjustment().set_value(position);
        if position > 0.0
            && let Some(first_row) = self.list.row_at_index(0)
        {
            // Coming back from a short last page, the adjustment can still be
            // clamped to the previous allocation. Tick callbacks precede layout;
            // the second tick sees the full page. A replaced row cancels this.
            let first_row = first_row.downgrade();
            let first_tick = Cell::new(true);
            self.scroll.add_tick_callback(move |scroll, _| {
                if first_row.upgrade().is_none_or(|row| row.parent().is_none()) {
                    return glib::ControlFlow::Break;
                }
                if first_tick.replace(false) {
                    return glib::ControlFlow::Continue;
                }
                scroll.vadjustment().set_value(position);
                glib::ControlFlow::Break
            });
        }
        self.info.set_text(&self.page_status());
    }

    fn page_status(&self) -> String {
        let pages = self.pages.borrow();
        if pages.paths.is_empty() {
            return "没有匹配的文件名。".into();
        }
        let first = pages.first_ordinal + 1;
        let last = pages.first_ordinal + pages.paths.len();
        let tail = if pages.next.is_some() {
            "还有结果"
        } else {
            "已到最后一页"
        };
        format!("第 {first}–{last} 项 · {tail}")
    }

    fn copy_path(&self) {
        if !self.copy.is_sensitive() || self.closed.get() {
            return;
        }
        if !current(&self.browser) {
            self.root_changed();
            return;
        }
        if self
            .pages
            .borrow()
            .scope
            .is_some_and(|shown| self.index_changed(shown))
        {
            self.mark_stale();
            self.controls();
            return;
        }
        let Some(raw) = self.selected() else { return };
        let path = self.browser.path.join(OsStr::from_bytes(&raw));
        let (text, uri) = native_path::path_text(&path);
        gtk::prelude::WidgetExt::display(&self.copy)
            .clipboard()
            .set_text(&text);
        self.info.set_text(if uri {
            "已复制文件 URI，保留完整路径。"
        } else {
            "已复制完整路径。"
        });
    }

    fn open_selected(self: &Rc<Self>) {
        if self.closed.get() || !self.open.is_sensitive() || !current(&self.browser) {
            return;
        }
        let Some((raw, item, scope)) = self.selected_item() else {
            return;
        };
        let Some(location) = self
            .location(&raw, item)
            .filter(|entry| entry.kind == FileKind::Regular)
        else {
            return;
        };
        if self.index_changed(scope) {
            self.mark_stale();
            self.controls();
            return;
        }
        if crate::device_release::is_preparing(&location.root) {
            self.info.set_text(crate::device_release::PREPARING);
            return;
        }

        let path = location.root.join(&location.relative);
        let file = gio::File::for_path(&path);
        let cancel = Cancellation::default();
        self.opening.replace(Some(cancel.clone()));
        self.controls();
        self.info.set_text("正在核对所选文件…");
        let epoch = self.epoch.get();
        let generation = self.worker_generation.get();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let checked = check_open(&file, location, &cancel).await;
            let Some(ui) = weak.upgrade().filter(|ui| !ui.closed.get()) else {
                return;
            };
            let selection_current = || {
                !ui.closed.get()
                    && cancel.check().is_ok()
                    && epoch == ui.epoch.get()
                    && generation == ui.worker_generation.get()
                    && current(&ui.browser)
                    && ui.selected().as_ref() == Some(&raw)
            };

            let message = if !selection_current() {
                None
            } else {
                match checked {
                    None => {
                        ui.clear_preview();
                        ui.stale.set(true);
                        Some(CHANGED_ITEM.to_owned())
                    }
                    Some(_) if ui.index_changed(scope) => {
                        ui.mark_stale();
                        None
                    }
                    Some(Ok(info))
                        if info.file_type() == gio::FileType::Regular
                            && crate::safe_document(
                                &path,
                                info.content_type().as_deref(),
                                info.boolean("access::can-execute"),
                            ) =>
                    {
                        let launch_context =
                            gtk::prelude::WidgetExt::display(&ui.open).app_launch_context();
                        match gio::AppInfo::launch_default_for_uri_future(
                            &file.uri(),
                            Some(&launch_context),
                        )
                        .await
                        {
                            Ok(()) => Some(ui.page_status()),
                            Err(error) => Some(format!("无法打开文件：{error}")),
                        }
                    }
                    Some(Ok(_)) => Some("该项目不是可打开的文档。".into()),
                    Some(Err(error)) => Some(format!("无法检查文件：{error}")),
                }
            };
            ui.opening.take();
            if ui.closed.get() {
                return;
            }
            if ui.queued.replace(false) {
                ui.submit(Direction::First);
            } else if selection_current()
                && let Some(message) = message
            {
                ui.info.set_text(&message);
            }
            ui.controls();
        });
    }

    fn clear_preview(&self) {
        if let Some(request) = self.preview_current.take() {
            request.cancel.cancel();
        }
        self.preview_queued.take();
        self.preview_area.set_visible(false);
        self.preview_path.set_text("");
        self.preview_path.set_tooltip_text(None);
        crate::browser_chrome::accessible_text(&self.preview_text, "只读文本预览", None);
        self.preview_text.buffer().set_text("");
    }

    fn focus_result_from_entry(&self) -> bool {
        if self.closed.get()
            || self.entry_preedit.get()
            || !self.idle()
            || !self.ready.get()
            || self.stale.get()
            || !current(&self.browser)
        {
            return false;
        }
        let Some(focus) = self
            .window
            .upgrade()
            .and_then(|window| gtk::prelude::GtkWindowExt::focus(&window))
        else {
            return false;
        };
        if focus != *self.entry.upcast_ref::<gtk::Widget>() && !focus.is_ancestor(&self.entry) {
            return false;
        }
        let scope = self.pages.borrow().scope;
        if scope.is_none_or(|scope| self.index_changed(scope)) {
            return false;
        }
        let Some(row) = self
            .list
            .selected_row()
            .or_else(|| self.list.row_at_index(0))
        else {
            return false;
        };
        if !row.grab_focus() {
            return false;
        }
        if self.list.selected_row().as_ref() != Some(&row) {
            self.list.select_row(Some(&row));
        }
        true
    }

    fn selected_row_has_focus(&self) -> bool {
        self.window
            .upgrade()
            .and_then(|window| gtk::prelude::GtkWindowExt::focus(&window))
            .zip(self.list.selected_row())
            .is_some_and(|(focus, row)| {
                focus == *row.upcast_ref::<gtk::Widget>() || focus.is_ancestor(&row)
            })
    }

    fn move_preview_row(self: &Rc<Self>, step: i32) -> bool {
        if !self.preview_area.is_visible()
            || !self.selected_row_has_focus()
            || !self.idle()
            || self.stale.get()
            || !current(&self.browser)
        {
            return false;
        }
        let scope = self.pages.borrow().scope;
        if scope.is_none_or(|scope| self.index_changed(scope)) {
            return false;
        }
        let Some(selected) = self.list.selected_row() else {
            return false;
        };
        let Some(target) = self.list.row_at_index(selected.index() + step) else {
            // Keep the current preview at the first and last row; no wrap.
            return true;
        };
        if !target.grab_focus() {
            return false;
        }
        if self.list.selected_row().as_ref() != Some(&target) {
            self.list.select_row(Some(&target));
        }
        // The row-selection handler cancels the old request before this
        // starts the new one. A directory has no text preview to start.
        self.preview_selected();
        true
    }

    fn dismiss_preview(&self) {
        self.clear_preview();
        self.controls();
    }

    fn toggle_preview(self: &Rc<Self>) {
        if self.preview_area.is_visible() {
            self.dismiss_preview();
        } else {
            self.preview_selected();
        }
    }

    fn preview_selected(self: &Rc<Self>) {
        if self.closed.get() || !self.preview.is_sensitive() || !current(&self.browser) {
            return;
        }
        let Some(row) = self.list.selected_row() else {
            return;
        };
        let index = row.index() as usize;
        let pages = self.pages.borrow();
        let (Some(raw), Some(item), Some(scope)) =
            (pages.paths.get(index), pages.items.get(index), pages.scope)
        else {
            return;
        };
        if item.reveal_kind() != Some(FileKind::Regular) {
            return;
        }
        let (raw, item) = (raw.clone(), *item);
        drop(pages);
        let Some(root_identity) = self
            .browser
            .held
            .borrow()
            .as_ref()
            .map(|held| held.identity())
        else {
            return;
        };
        if crate::device_release::is_preparing(&self.browser.path) {
            self.info.set_text(crate::device_release::PREPARING);
            return;
        }
        self.clear_preview();
        let request = Rc::new(PreviewRequest {
            raw: raw.clone(),
            item,
            scope,
            root_identity,
            epoch: self.epoch.get(),
            generation: self.worker_generation.get(),
            cancel: Cancellation::default(),
        });
        self.preview_current.replace(Some(request.clone()));
        self.preview_queued.replace(Some(request));
        let display_path = trash_ui::display_path(OsStr::from_bytes(&raw));
        self.preview_path.set_text(&display_path);
        self.preview_path.set_tooltip_text(Some(&display_path));
        crate::browser_chrome::accessible_text(
            &self.preview_text,
            &format!("只读文本预览：{display_path}"),
            Some("Shift+Tab 返回结果并保留预览，Esc 关闭预览。"),
        );
        self.preview_info.set_text("正在读取文本预览…");
        self.preview_area.set_visible(true);
        self.controls();
        self.start_queued_preview();
    }

    fn owns_preview(&self, request: &Rc<PreviewRequest>) -> bool {
        self.preview_current
            .borrow()
            .as_ref()
            .is_some_and(|current| Rc::ptr_eq(current, request))
    }

    fn preview_is_current(&self, request: &Rc<PreviewRequest>) -> bool {
        if !self.owns_preview(request)
            || self.closed.get()
            || request.cancel.check().is_err()
            || request.epoch != self.epoch.get()
            || request.generation != self.worker_generation.get()
            || self.stale.get()
            || !current(&self.browser)
            || crate::device_release::is_preparing(&self.browser.path)
            || self.selected().as_ref() != Some(&request.raw)
        {
            return false;
        }
        let pages = self.pages.borrow();
        pages.scope == Some(request.scope)
            && !self.index_changed(request.scope)
            && self
                .list
                .selected_row()
                .is_some_and(|row| pages.items.get(row.index() as usize) == Some(&request.item))
    }

    fn start_queued_preview(self: &Rc<Self>) {
        let Some(request) = self.preview_queued.borrow().clone() else {
            return;
        };
        if !self.preview_is_current(&request) {
            self.clear_preview();
            self.controls();
            return;
        }
        let Some(read_slot) = reserve_preview_read(&self.browser.path) else {
            return;
        };
        self.preview_queued.take();
        #[cfg(test)]
        TEST_PREVIEW_STARTED.set(TEST_PREVIEW_STARTED.get() + 1);
        let root = self.browser.path.clone();
        let relative = PathBuf::from(OsStr::from_bytes(&request.raw));
        let root_identity = request.root_identity;
        let item = request.item;
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let read_cancel = request.cancel.clone();
            #[cfg(test)]
            let held_relative = relative.clone();
            let result = gio::spawn_blocking(move || {
                let text = open_indexed_preview(
                    &root,
                    root_identity,
                    &relative,
                    item.parent_identity,
                    item.identity,
                    &read_cancel,
                )?
                .read_text(&read_cancel)?;
                validate_indexed_regular(
                    &root,
                    root_identity,
                    &relative,
                    item.parent_identity,
                    item.identity,
                    &read_cancel,
                )
                .map_err(|_| PreviewError::Changed)?;
                Ok::<_, PreviewError>(text)
            })
            .await;
            #[cfg(test)]
            pause_test_preview_completion(&held_relative).await;
            // Only this completed worker releases its slot. Even a cancelled
            // read from a destroyed panel remains visible to device preflight.
            drop(read_slot);
            if let Some(ui) = weak.upgrade()
                && ui.owns_preview(&request)
            {
                if ui.preview_is_current(&request) {
                    ui.preview_current.take();
                    match result {
                        Ok(Ok(text)) => {
                            ui.preview_info.set_text(if text.truncated {
                                "只读文本预览（已截断） · Tab 阅读 · Esc 返回结果"
                            } else {
                                "只读文本预览 · Tab 阅读 · Esc 返回结果"
                            });
                            ui.preview_text.buffer().set_text(&text.text);
                        }
                        Ok(Err(error)) => ui.preview_info.set_text(&format!("无法预览：{error}")),
                        Err(_) => ui.preview_info.set_text("无法读取文本预览。"),
                    }
                } else {
                    ui.clear_preview();
                }
                ui.controls();
            }
            // An obsolete completion must not clear text, accessibility labels
            // or focus. It can only make room for each panel's latest request.
            for panel in open_panels() {
                panel.start_queued_preview();
            }
        });
    }

    fn reveal_selected(self: &Rc<Self>) {
        if !self.reveal.is_sensitive() || self.closed.get() {
            return;
        }
        if !current(&self.browser) {
            self.root_changed();
            return;
        }
        let Some((raw, saved, scope)) = self.selected_item() else {
            return;
        };
        let Some(indexed) = self.location(&raw, saved) else {
            return;
        };
        let (Some(name), Some(parent)) = (indexed.relative.file_name(), indexed.relative.parent())
        else {
            return;
        };
        let name = name.to_os_string();
        let parent = indexed.root.join(parent);
        let answer = self
            .worker
            .borrow()
            .as_ref()
            .and_then(|worker| worker.reveal(raw.clone(), scope).ok());
        let Some(answer) = answer else {
            self.info.set_text("定位暂不可用，请重试。");
            return;
        };
        self.clear_preview();
        self.revealing.set(true);
        self.controls();
        self.info.set_text("正在核对位置…");
        let epoch = self.epoch.get();
        let generation = self.worker_generation.get();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let response = answer.await;
            let Some(ui) = weak
                .upgrade()
                .filter(|ui| !ui.closed.get() && ui.worker_generation.get() == generation)
            else {
                return;
            };
            if ui.queued.replace(false) {
                ui.revealing.set(false);
                ui.submit(Direction::First);
                ui.controls();
                return;
            }
            if epoch != ui.epoch.get()
                || !current(&ui.browser)
                || ui.selected().as_ref() != Some(&raw)
            {
                ui.revealing.set(false);
                ui.controls();
                return;
            }
            if !matches!(response, Ok(Ok(Some(observed))) if observed == saved) {
                ui.revealing.set(false);
                ui.stale.set(true);
                ui.info.set_text(CHANGED_ITEM);
                ui.controls();
                return;
            };
            // Keep the modal panel and its result selection until the scan commits.
            let Some(window) = ui.window.upgrade() else {
                ui.revealing.set(false);
                return;
            };
            let resume = suspend_for_reveal(&window);
            (ui.reveal_in_folder)(
                parent,
                RevealRequest {
                    names: vec![name],
                    indexed: Some(indexed),
                    expires: None,
                    expected_selection: None,
                    complete: Some(Box::new(move |outcome| {
                        glib::idle_add_local_once(move || {
                            let Some(ui) = weak.upgrade().filter(|ui| {
                                !ui.closed.get() && ui.worker_generation.get() == generation
                            }) else {
                                return;
                            };
                            ui.revealing.set(false);
                            let Some(window) = ui.window.upgrade() else {
                                return;
                            };
                            resume(&window);
                            match outcome {
                                Ok(()) => {
                                    ui.info.set_text(&ui.page_status());
                                    ui.controls();
                                    window.set_visible(false);
                                    if let Some(parent) = window.transient_for() {
                                        parent.present();
                                    }
                                    crate::focus_current_view(&ui.primary_views);
                                }
                                Err(reason) => {
                                    if reason == CHANGED_ITEM {
                                        ui.stale.set(true);
                                    }
                                    ui.info.set_text(reason);
                                    ui.controls();
                                }
                            }
                        });
                    })),
                },
            );
        });
    }
}

/// Deliver focus-out while GTK can still dispatch it to the query's GtkText.
/// Disabling the whole panel first leaves its text cursor active during the scan.
pub(super) fn suspend_for_reveal(window: &gtk::Window) -> impl FnOnce(&gtk::Window) + use<> {
    let previous = gtk::prelude::GtkWindowExt::focus(window).map(|focus| {
        let selection = focus.downcast_ref::<gtk::Text>().map(|text| {
            let cursor = text.position();
            let anchor = text
                .selection_bounds()
                .map_or(cursor, |(a, b)| if a == cursor { b } else { a });
            (anchor, cursor)
        });
        (focus.downgrade(), selection)
    });
    gtk::prelude::GtkWindowExt::set_focus(window, None::<&gtk::Widget>);
    window.set_sensitive(false);
    move |window| {
        window.set_sensitive(true);
        if gtk::prelude::GtkWindowExt::focus(window).is_none()
            && let Some((weak, selection)) = previous
            && let Some(focus) = weak.upgrade()
            && focus.is_ancestor(window)
            && focus.is_visible()
            && focus.is_sensitive()
        {
            if let Some((anchor, cursor)) = selection
                && let Some(text) = focus.downcast_ref::<gtk::Text>()
            {
                if text.grab_focus_without_selecting() {
                    text.select_region(anchor, cursor);
                }
            } else {
                focus.grab_focus();
            }
        }
    }
}

async fn verify_open(location: IndexedReveal, cancel: Cancellation) -> bool {
    matches!(
        gio::spawn_blocking(move || validate_indexed_regular(
            &location.root,
            location.root_identity,
            &location.relative,
            location.parent,
            location.item,
            &cancel,
        ))
        .await,
        Ok(Ok(()))
    )
}

async fn check_open(
    file: &gio::File,
    location: IndexedReveal,
    cancel: &Cancellation,
) -> Option<Result<gio::FileInfo, glib::Error>> {
    if !verify_open(location.clone(), cancel.clone()).await {
        return None;
    }
    let info = file
        .query_info_future(
            "standard::type,standard::content-type,access::can-execute",
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            glib::Priority::DEFAULT,
        )
        .await;
    // The MIME query can take time. Check the same root, parent and item
    // again before passing its original URI to the default app.
    verify_open(location, cancel.clone()).await.then_some(info)
}

fn page_button(label: &str, name: &str) -> gtk::Button {
    let button = gtk::Button::with_label(label);
    button.set_widget_name(name);
    button
}

fn on_click(
    button: &gtk::Button,
    ui: &Rc<SearchPanel>,
    action: impl Fn(&Rc<SearchPanel>) + 'static,
) {
    let weak = Rc::downgrade(ui);
    button.connect_clicked(move |_| {
        if let Some(ui) = weak.upgrade() {
            action(&ui);
        }
    });
}

fn show(
    parent: &gtk::ApplicationWindow,
    browser: BrowserScope,
    status: &gtk::Label,
    primary_views: &glib::WeakRef<gtk::Stack>,
    reveal_in_folder: &RevealInFolder,
    seed: Option<(String, Filter)>,
) -> Option<Rc<SearchPanel>> {
    let (text, filter) = seed.unwrap_or_default();
    let text = text.trim(); // Match the local NameQuery parser at handoff only.
    let root = &browser.path;
    let held = browser.held.borrow();
    let identity = held.as_ref()?.identity();
    drop(held);
    let (worker, ready) = match IndexWorker::start(root.to_path_buf(), identity) {
        Ok(ready) => ready,
        Err(_) => {
            status.set_text("无法启动目录搜索。");
            return None;
        }
    };
    let panel = gtk::Window::builder()
        .application(&parent.application()?)
        .transient_for(parent)
        .destroy_with_parent(true)
        .modal(true)
        .title(TITLE)
        .default_width(860)
        .default_height(500)
        .build();
    let column = gtk::Box::new(gtk::Orientation::Vertical, 8);
    column.set_margin_start(16);
    column.set_margin_end(16);
    column.set_margin_top(12);
    column.set_margin_bottom(12);
    let root_label = gtk::Label::new(Some(&trash_ui::display_path(root.as_os_str())));
    root_label.set_xalign(0.0);
    root_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    root_label.set_selectable(true);
    column.append(&root_label);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let entry = gtk::Entry::builder()
        .hexpand(true)
        .max_length(NameQuery::MAX_BYTES.max(text.chars().count()) as i32)
        .placeholder_text("输入文件名，或直接选择筛选条件")
        .build();
    entry.set_widget_name("jwm-files-index-query");
    entry.set_text(text);
    let search = page_button("查找", "jwm-files-index-search");
    let sort = gtk::CheckButton::with_label("相关度排序");
    sort.set_widget_name("jwm-files-index-relevance");
    let show_hidden = gtk::CheckButton::with_label("包含隐藏项");
    show_hidden.set_widget_name("jwm-files-index-show-hidden");
    row.append(&entry);
    row.append(&search);
    row.append(&sort);
    row.append(&show_hidden);
    column.append(&row);
    let conditions_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    column.append(&conditions_row);
    let conditions = Conditions::new(&column, &conditions_row, filter);
    let details = gtk::Label::builder()
        .hexpand(true)
        .xalign(1.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    details.set_widget_name("jwm-files-index-details");
    details.add_css_class("dim-label");
    details.add_css_class("jwm-numeric");
    conditions_row.append(&details);
    let info = gtk::Label::new(Some("正在读取此目录和子目录，索引不会写入磁盘…"));
    info.set_widget_name("jwm-files-index-status");
    info.set_xalign(0.0);
    info.set_wrap(true);
    column.append(&info);
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .activate_on_single_click(false)
        .build();
    list.set_widget_name("jwm-files-index-results");
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .child(&list)
        .build();
    column.append(&scroll);
    let preview_area = gtk::Box::new(gtk::Orientation::Vertical, 4);
    preview_area.set_visible(false);
    let preview_path = gtk::Label::new(None);
    preview_path.set_widget_name("jwm-files-index-preview-path");
    preview_path.set_xalign(0.0);
    preview_path.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    preview_path.add_css_class("heading");
    preview_area.append(&preview_path);
    let preview_info = gtk::Label::new(None);
    preview_info.set_xalign(0.0);
    preview_info.set_wrap(true);
    preview_area.append(&preview_info);
    let preview_text = gtk::TextView::builder()
        .editable(false)
        .accepts_tab(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .build();
    preview_text.set_widget_name("jwm-files-index-preview-text");
    crate::browser_chrome::accessible_text(
        &preview_text,
        "只读文本预览",
        Some("按 Esc 关闭预览并返回选中的搜索结果。"),
    );
    let preview_scroll = gtk::ScrolledWindow::builder()
        .min_content_height(104)
        .child(&preview_text)
        .build();
    preview_area.append(&preview_scroll);
    column.append(&preview_area);
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    footer.set_halign(gtk::Align::End);
    let previous = page_button("上一页", "jwm-files-index-previous-page");
    let next = page_button("下一页", "jwm-files-index-next-page");
    let refresh = page_button("刷新此目录", "jwm-files-index-refresh");
    let copy = page_button("复制完整路径", "jwm-files-index-copy-path");
    let open = page_button("打开文件", "jwm-files-index-open");
    open.set_tooltip_text(Some("结果列表中按 Enter 打开选中的文件"));
    let preview = page_button("预览文本", "jwm-files-index-preview");
    preview.set_tooltip_text(Some(
        "空格预览，↑/↓ 浏览结果，Tab 阅读正文，Shift+Tab 返回结果，Esc 关闭预览",
    ));
    let reveal = page_button("在所在目录中显示", "jwm-files-index-reveal");
    reveal.set_tooltip_text(Some("Ctrl+Enter 在新标签页中显示，Ctrl+Shift+F 返回搜索"));
    let close = gtk::Button::with_label("关闭");
    for button in [
        &previous, &next, &refresh, &copy, &preview, &open, &reveal, &close,
    ] {
        footer.append(button);
    }
    column.append(&footer);
    panel.set_child(Some(&column));

    let ui = Rc::new(SearchPanel {
        window: panel.downgrade(),
        browser,
        primary_views: primary_views.clone(),
        worker: RefCell::new(Some(worker)),
        reveal_in_folder: reveal_in_folder.clone(),
        pages: RefCell::new(Pages::default()),
        refresh_selection: RefCell::new(None),
        worker_generation: Cell::new(0),
        hidden_scope: Cell::new(false),
        epoch: Cell::new(0),
        reading: Cell::new(true),
        query_epoch: Cell::new(None),
        revealing: Cell::new(false),
        opening: RefCell::new(None),
        ready: Cell::new(false),
        stale: Cell::new(false),
        queued: Cell::new(
            text.len() <= NameQuery::MAX_BYTES && (!text.is_empty() || filter != Filter::default()),
        ),
        closed: Cell::new(false),
        entry,
        entry_preedit: Cell::new(true),
        sort,
        conditions,
        details,
        page_plan: RefCell::default(),
        show_hidden,
        search,
        previous,
        next,
        refresh,
        copy,
        open,
        reveal,
        preview,
        preview_current: RefCell::new(None),
        preview_queued: RefCell::new(None),
        preview_area,
        preview_path,
        preview_info,
        preview_text,
        info,
        list,
        scroll,
    });
    on_click(&ui.previous, &ui, |ui| ui.submit(Direction::Previous));
    on_click(&ui.next, &ui, |ui| ui.submit(Direction::Next));
    on_click(&ui.search, &ui, |ui| ui.submit(Direction::First));
    on_click(&ui.refresh, &ui, SearchPanel::refresh);
    on_click(&ui.copy, &ui, |ui| ui.copy_path());
    on_click(&ui.open, &ui, SearchPanel::open_selected);
    on_click(&ui.reveal, &ui, SearchPanel::reveal_selected);
    on_click(&ui.preview, &ui, SearchPanel::toggle_preview);
    on_click(&close, &ui, |ui| {
        if let Some(panel) = ui.window.upgrade() {
            panel.close();
        }
    });
    let weak = Rc::downgrade(&ui);
    ui.list.connect_row_selected(move |_, _| {
        if let Some(ui) = weak.upgrade() {
            ui.cancel_open();
            ui.clear_preview();
            ui.controls();
        }
    });
    let weak = Rc::downgrade(&ui);
    ui.list.connect_row_activated(move |list, row| {
        if let Some(ui) = weak.upgrade()
            && list.selected_row().as_ref() == Some(row)
        {
            ui.open_selected();
        }
    });
    let weak = Rc::downgrade(&ui);
    ui.show_hidden.connect_toggled(move |_| {
        if let Some(ui) = weak.upgrade() {
            ui.change_hidden();
        }
    });
    ui.conditions.connect(&ui);
    let weak = Rc::downgrade(&ui);
    ui.sort.connect_toggled(move |_| {
        if let Some(ui) = weak.upgrade() {
            ui.invalidate();
            ui.submit(Direction::First);
        }
    });
    // Alt-modified keys can bypass GTK's IM filter. Track the internal
    // editable's preedit explicitly, and leave the shortcut off if unavailable.
    let mut hint = format!(
        r"按显示名称查找，原始字节显示为 \xNN，字面反斜杠显示为 \\。{}",
        crate::find_in_folder::NAME_SEARCH_HINT,
    );
    if let Some(text) = ui.entry.delegate().and_downcast::<gtk::Text>() {
        ui.entry_preedit.set(false);
        hint.push_str("Alt+↓ 转到查找结果。");
        let weak = Rc::downgrade(&ui);
        text.connect_preedit_changed(move |_, value| {
            if let Some(ui) = weak.upgrade() {
                ui.entry_preedit.set(!value.is_empty());
            }
        });
    }

    ui.entry.set_tooltip_text(Some(&hint));
    crate::browser_chrome::accessible_text(&ui.entry, "查找子目录文件名", Some(&hint));

    // Start work only on explicit activation. IME preedit never queues a query.
    let weak = Rc::downgrade(&ui);
    ui.entry.connect_changed(move |_| {
        if let Some(ui) = weak.upgrade() {
            ui.invalidate();
        }
    });
    let weak = Rc::downgrade(&ui);
    ui.entry.connect_activate(move |_| {
        if let Some(ui) = weak.upgrade() {
            ui.submit(Direction::First);
        }
    });

    let keys = gtk::EventControllerKey::new();
    keys.set_name(Some("jwm-files-index-shortcuts"));
    let weak = Rc::downgrade(&ui);
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        let Some(ui) = weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        let alt = modifiers.contains(gtk::gdk::ModifierType::ALT_MASK);
        let keyboard_modifiers = modifiers & gtk::accelerator_get_default_mod_mask();
        if key == gtk::gdk::Key::f && keyboard_modifiers == gtk::gdk::ModifierType::CONTROL_MASK {
            if !ui.entry.grab_focus() {
                return glib::Propagation::Proceed;
            }
            ui.entry.select_region(0, -1);
        } else if key == gtk::gdk::Key::Down
            && keyboard_modifiers == gtk::gdk::ModifierType::ALT_MASK
        {
            if !ui.focus_result_from_entry() {
                return glib::Propagation::Proceed;
            }
        } else if matches!(key, gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter)
            && keyboard_modifiers == gtk::gdk::ModifierType::CONTROL_MASK
            && ui.reveal.is_sensitive()
            && ui.selected_row_has_focus()
        {
            ui.reveal_selected();
        } else if alt && key == gtk::gdk::Key::Left && ui.previous.is_sensitive() {
            ui.submit(Direction::Previous);
        } else if alt && key == gtk::gdk::Key::Right && ui.next.is_sensitive() {
            ui.submit(Direction::Next);
        } else if key == gtk::gdk::Key::Escape && ui.query_epoch.get().is_some() {
            ui.epoch.set(ui.epoch.get().wrapping_add(1));
            ui.queued.set(false);
            ui.refresh_selection.take();
            if let Some(worker) = ui.worker.borrow().as_ref() {
                worker.cancel_query();
            }
            ui.info.set_text("已取消查找。");
        } else {
            return glib::Propagation::Proceed;
        }
        glib::Propagation::Stop
    });
    panel.add_controller(keys);

    let preview_keys = gtk::EventControllerKey::new();
    preview_keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak = Rc::downgrade(&ui);
    preview_keys.connect_key_pressed(move |_, key, _, modifiers| {
        let Some(ui) = weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        let keyboard_modifiers = modifiers & gtk::accelerator_get_default_mod_mask();
        if keyboard_modifiers == gtk::gdk::ModifierType::SHIFT_MASK
            && matches!(key, gtk::gdk::Key::ISO_Left_Tab | gtk::gdk::Key::Tab)
            && ui.preview_area.is_visible()
            && ui.preview_text.has_focus()
            && ui.list.selected_row().is_some_and(|row| row.grab_focus())
        {
            return glib::Propagation::Stop;
        }
        if !keyboard_modifiers.is_empty() {
            return glib::Propagation::Proceed;
        }
        if key == gtk::gdk::Key::Escape
            && ui.preview_area.is_visible()
            && ui.query_epoch.get().is_none()
        {
            ui.dismiss_preview();
            if let Some(row) = ui.list.selected_row() {
                row.grab_focus();
            }
        } else if matches!(key, gtk::gdk::Key::Up | gtk::gdk::Key::Down) {
            let step = if key == gtk::gdk::Key::Up { -1 } else { 1 };
            if !ui.move_preview_row(step) {
                return glib::Propagation::Proceed;
            }
        } else if key == gtk::gdk::Key::Tab
            && ui.preview_area.is_visible()
            && ui.selected_row_has_focus()
        {
            if !ui.preview_text.grab_focus() {
                return glib::Propagation::Proceed;
            }
        } else if key == gtk::gdk::Key::space
            && ui.selected_row_has_focus()
            && ui.preview.is_sensitive()
        {
            // Repeated keypresses keep the preview open rather than toggling.
            if !ui.preview_area.is_visible() {
                ui.preview_selected();
            }
        } else if matches!(key, gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter)
            && ui.selected_row_has_focus()
        {
            if ui.open.is_sensitive() {
                ui.open_selected();
            } else if ui.stale.get() && ui.search.is_sensitive() {
                ui.submit(Direction::First);
            } else {
                return glib::Propagation::Proceed;
            }
        } else {
            return glib::Propagation::Proceed;
        }
        glib::Propagation::Stop
    });
    panel.add_controller(preview_keys);

    let weak = Rc::downgrade(&ui);
    glib::timeout_add_local(std::time::Duration::from_millis(500), move || {
        let Some(ui) = weak.upgrade().filter(|ui| !ui.closed.get()) else {
            return glib::ControlFlow::Break;
        };
        if ui.preview_area.is_visible() && !current(&ui.browser) {
            ui.root_changed();
        }
        let scope = ui.pages.borrow().scope;
        if !ui.stale.get() && ui.idle() && scope.is_some_and(|scope| ui.index_changed(scope)) {
            ui.mark_stale();
            ui.controls();
        }
        glib::ControlFlow::Continue
    });
    PANELS.with_borrow_mut(|panels| {
        panels.retain(|panel| panel.strong_count() > 0);
        panels.push(Rc::downgrade(&ui));
    });
    ui.controls();
    ui.wait_for_index(ready);
    panel.present();
    ui.entry.grab_focus();
    panel.connect_close_request({
        let ui = ui.clone();
        move |_| {
            ui.close();
            glib::Propagation::Proceed
        }
    });
    panel.connect_destroy({
        let ui = ui.clone();
        move |_| ui.close()
    });
    Some(ui)
}
