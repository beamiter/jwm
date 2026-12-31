//! Search the current directory snapshot without reordering its rows.
pub(crate) mod filters;

use crate::listing_preview::ScrollOffsets;
use crate::row_model::FileRowModel;
use crate::selection::PrimarySelectionExt;
use crate::{Browser, Shared};
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4::{gio, glib};
use jwm_file_core::{Cancellation, FileEntry, FileKind, NameQuery};
use std::{
    cell::{Cell, RefCell},
    ffi::OsStr,
    path::Path,
    rc::{Rc, Weak},
    sync::Arc,
};

pub(crate) const NAME_SEARCH_HINT: &str = "输入“组合：预算 2026 -草稿”或“all: 预算 2026 -草稿”查找同时包含预算和 2026 且不含草稿的文件名。用“原文：”查找带前缀的原文。";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum KindFilter {
    #[default]
    All,
    Regular,
    Tagged,
    Folders,
    Images,
    Documents,
    Code,
    Archives,
    Media,
}

impl KindFilter {
    const ALL: [(Self, &'static str, &'static str); 8] = [
        (Self::All, "全部", "jwm-files-filter-kind-all"),
        (Self::Tagged, "已加标签", "jwm-files-filter-kind-tagged"),
        (Self::Folders, "文件夹", "jwm-files-filter-kind-folders"),
        (Self::Images, "图片", "jwm-files-filter-kind-images"),
        (Self::Documents, "文档", "jwm-files-filter-kind-documents"),
        (Self::Code, "代码", "jwm-files-filter-kind-code"),
        (Self::Archives, "压缩包", "jwm-files-filter-kind-archives"),
        (Self::Media, "音视频", "jwm-files-filter-kind-media"),
    ];

    pub(crate) fn matches(self, entry: &FileEntry) -> bool {
        self.matches_name(Path::new(&entry.name), entry.kind)
    }

    fn matches_name(self, name: &Path, kind: FileKind) -> bool {
        match self {
            // The tag predicate uses the captured store in filters::Criteria.
            Self::All | Self::Tagged => true,
            Self::Regular => kind == FileKind::Regular,
            Self::Folders => kind == FileKind::Directory,
            Self::Images | Self::Documents | Self::Code | Self::Archives | Self::Media => {
                if kind != FileKind::Regular {
                    return false;
                }
                let ext = name.extension().and_then(OsStr::to_str).unwrap_or_default();
                let lower;
                let ext = if ext.bytes().any(|b| b.is_ascii_uppercase()) {
                    lower = ext.to_ascii_lowercase();
                    lower.as_str()
                } else {
                    ext
                };
                match self {
                    Self::Images => matches!(
                        ext,
                        "png"
                            | "jpg"
                            | "jpeg"
                            | "gif"
                            | "webp"
                            | "avif"
                            | "heic"
                            | "svg"
                            | "bmp"
                            | "tif"
                            | "tiff"
                    ),
                    Self::Documents => matches!(
                        ext,
                        "pdf"
                            | "md"
                            | "markdown"
                            | "txt"
                            | "rtf"
                            | "doc"
                            | "docx"
                            | "odt"
                            | "epub"
                            | "csv"
                            | "tsv"
                            | "xls"
                            | "xlsx"
                            | "ods"
                            | "ppt"
                            | "pptx"
                            | "odp"
                    ),
                    Self::Code => matches!(
                        ext,
                        "rs" | "py"
                            | "go"
                            | "sh"
                            | "bash"
                            | "zsh"
                            | "c"
                            | "h"
                            | "cpp"
                            | "hpp"
                            | "cc"
                            | "js"
                            | "jsx"
                            | "ts"
                            | "tsx"
                            | "java"
                            | "kt"
                            | "swift"
                            | "css"
                            | "scss"
                            | "html"
                            | "xml"
                            | "json"
                            | "toml"
                            | "yaml"
                            | "yml"
                            | "sql"
                            | "lua"
                            | "rb"
                    ),
                    Self::Archives => matches!(
                        ext,
                        "zip"
                            | "7z"
                            | "rar"
                            | "tar"
                            | "tgz"
                            | "gz"
                            | "bz2"
                            | "tbz"
                            | "tbz2"
                            | "xz"
                            | "txz"
                            | "zst"
                    ),
                    Self::Media => matches!(
                        ext,
                        "mp3"
                            | "flac"
                            | "aac"
                            | "m4a"
                            | "wav"
                            | "ogg"
                            | "opus"
                            | "mp4"
                            | "mkv"
                            | "mov"
                            | "webm"
                            | "avi"
                            | "m4v"
                            | "mpeg"
                    ),
                    Self::All | Self::Regular | Self::Tagged | Self::Folders => unreachable!(),
                }
            }
        }
    }
}

// Only UI choices belong to a tab. Results and queued actions are scoped to
// one scan, and the explicit on-disk tab snapshot never includes search text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct TabState {
    open: bool,
    text: String,
    live: bool,
    filter: filters::Filter,
    expanded: bool,
}

impl TabState {
    pub(super) fn needs_projection(&self) -> bool {
        self.open
            && (self.filter != filters::Filter::default()
                || (self.live && !self.text.trim().is_empty()))
    }
}

/// The visible listing is an ordered subset of exactly one directory scan.
/// Keep original positions so changing filters never reuses visible row numbers.
pub(super) struct FilteredView {
    pub(super) full: Arc<Vec<FileEntry>>,
    rows: Vec<usize>,
    pub(super) deferred: Option<gtk::Bitset>,
    pub(super) scroll: Option<ScrollOffsets>,
}

impl FilteredView {
    pub(super) fn defer(
        browser: &mut Browser,
        restore: Option<gtk::Bitset>,
        scroll: Option<ScrollOffsets>,
    ) {
        // Never expose nonmatching rows to Ctrl+A while the new scan is being
        // filtered. Restore positions from this scan after filtering finishes.
        browser.folder_filter = Some(Self {
            full: std::mem::take(&mut browser.entries),
            rows: Vec::new(),
            deferred: restore,
            scroll,
        });
    }

    fn original_selection(&self, selected: &gtk::Bitset) -> gtk::Bitset {
        if let Some(deferred) = &self.deferred {
            return deferred.clone();
        }
        let original = gtk::Bitset::new_empty();
        for row in crate::selection::positions(selected) {
            if let Some(&source) = self.rows.get(row as usize)
                && let Ok(source) = u32::try_from(source)
            {
                original.add(source);
            }
        }
        original
    }
}

fn visible_selection(rows: &[usize], selected: &gtk::Bitset) -> gtk::Bitset {
    let visible = gtk::Bitset::new_empty();
    if selected.size() > rows.len() as u64 / 8 {
        for (i, &source) in rows.iter().enumerate() {
            if selected.contains(source as u32) {
                visible.add(i as u32);
            }
        }
    } else {
        for source in crate::selection::positions(selected) {
            if let Ok(i) = rows.binary_search(&(source as usize)) {
                visible.add(i as u32);
            }
        }
    }
    visible
}

enum QueryResult {
    Found(Vec<usize>),
    Filtered(filters::Projection),
}

/// Complete name hits in the full, sorted directory, before any metadata
/// conditions. Neither the visible row numbers nor the visible subset can
/// recover matches when a size, age, type or tag condition changes.
struct SparseNames {
    source: std::sync::Weak<Vec<FileEntry>>,
    rows: Vec<usize>,
}

impl SparseNames {
    fn eligible(total: usize, matched: usize) -> bool {
        matched <= 1024 && matched <= total / 8
    }

    fn new(source: &Arc<Vec<FileEntry>>, rows: Vec<usize>) -> Option<Self> {
        Self::eligible(source.len(), rows.len()).then(|| Self {
            source: Arc::downgrade(source),
            rows,
        })
    }

    fn candidates(
        self,
        source: &Arc<Vec<FileEntry>>,
        previous: &str,
        text: &str,
        query: &NameQuery,
    ) -> Option<Vec<usize>> {
        if !self.source.ptr_eq(&Arc::downgrade(source)) {
            return None;
        }
        let same = text.trim() == previous.trim();
        (same || query.refines(&NameQuery::parse_search(previous.trim())?.1)).then_some(self.rows)
    }
}

fn run_query(
    source: &Arc<Vec<FileEntry>>,
    query: Option<NameQuery>,
    candidates: Option<Vec<usize>>,
    criteria: Option<filters::Criteria>,
    cancel: &Cancellation,
) -> Result<QueryResult, jwm_file_core::ListError> {
    let rows = query
        .map(|query| match candidates {
            Some(rows) => query.matching_rows_within(source, &rows, cancel),
            None => query.matching_rows(source, cancel),
        })
        .transpose()?;
    match criteria {
        Some(criteria) => criteria
            .project(source, rows, cancel)
            .map(QueryResult::Filtered),
        None => Ok(QueryResult::Found(rows.unwrap_or_default())),
    }
}

fn start_query(
    source: Arc<Vec<FileEntry>>,
    query: Option<NameQuery>,
    candidates: Option<Vec<usize>>,
    criteria: Option<filters::Criteria>,
    cancel: Cancellation,
) -> gio::JoinHandle<Result<QueryResult, jwm_file_core::ListError>> {
    #[cfg(test)]
    let barrier = PAUSE_NEXT_QUERY.with(RefCell::take);
    gio::spawn_blocking(move || {
        #[cfg(test)]
        if let Some(barrier) = &barrier {
            let _ = barrier
                .resume
                .recv_timeout(std::time::Duration::from_secs(3));
        }
        let result = run_query(&source, query, candidates, criteria, &cancel);
        #[cfg(test)]
        if let Some(barrier) = barrier {
            let _ = barrier.finished.send(());
        }
        result
    })
}

/// The comparison pane uses literal names, even for text starting with "all:".
/// Keep the same cancellable matching and projection work off the GTK thread.
pub(super) fn project_literal(
    source: Arc<Vec<FileEntry>>,
    query: NameQuery,
    cancel: Cancellation,
) -> impl Future<Output = Option<Arc<Vec<FileEntry>>>> {
    let criteria = filters::Filter::default().snapshot();
    let worker = start_query(source, Some(query), None, Some(criteria), cancel);
    async move {
        let Ok(Ok(QueryResult::Filtered(projection))) = worker.await else {
            return None;
        };
        Some(projection.entries)
    }
}

enum MatchRows {
    Found(Vec<usize>),
    Visible(usize, Option<SparseNames>),
}

impl MatchRows {
    fn len(&self) -> usize {
        match self {
            Self::Found(rows) => rows.len(),
            Self::Visible(count, _) => *count,
        }
    }

    fn position(&self, index: usize) -> usize {
        match self {
            Self::Found(rows) => rows[index],
            Self::Visible(..) => index,
        }
    }

    fn bitset(&self, count: u32) -> Option<gtk::Bitset> {
        match self {
            Self::Found(rows) => matching_bitset(rows, count),
            Self::Visible(n, _) if *n == count as usize => Some(gtk::Bitset::new_range(0, count)),
            Self::Visible(..) => None,
        }
    }
}

struct Target {
    entries: Arc<Vec<FileEntry>>,
    text: String,
}

impl Target {
    fn is_current(&self, entries: &Arc<Vec<FileEntry>>, text: &str) -> bool {
        Arc::ptr_eq(&self.entries, entries) && self.text == text
    }
}

#[derive(Clone, Copy)]
enum Direction {
    Next,
    Previous,
}

enum Intent {
    Step(Direction),
    SelectAll(gtk::Bitset),
}

/// Only the current request owns the busy indication. Release it when the
/// request is retired, even if GTK never receives the worker's reply.
pub(super) struct QueryWork {
    cancel: Cancellation,
    view: Option<glib::WeakRef<gtk::Widget>>,
}

impl QueryWork {
    pub(super) fn start(view: Option<impl IsA<gtk::Widget>>) -> Self {
        let view = view.map(|view| {
            jwm_content_ui::accessibility::set_busy(&view, true);
            view.upcast_ref::<gtk::Widget>().downgrade()
        });
        Self {
            cancel: Cancellation::default(),
            view,
        }
    }

    pub(super) fn cancellation(&self) -> Cancellation {
        self.cancel.clone()
    }
}

impl Drop for QueryWork {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(view) = self.view.as_ref().and_then(glib::WeakRef::upgrade) {
            jwm_content_ui::accessibility::set_busy(&view, false);
        }
    }
}

struct Pending {
    target: Target,
    work: QueryWork,
    intent: Option<Intent>,
}

struct Matches {
    target: Target,
    rows: MatchRows,
    cursor: Option<usize>,
}

impl Matches {
    fn into_refinement(self) -> Option<(String, SparseNames)> {
        let names = match self.rows {
            MatchRows::Found(rows) => SparseNames::new(&self.target.entries, rows)?,
            MatchRows::Visible(_, names) => names?,
        };
        Some((self.target.text, names))
    }
}

#[derive(Default)]
struct Requests {
    generation: u64,
    pending: Option<Pending>,
    matches: Option<Matches>,
    refinement: Option<(String, SparseNames)>,
}

#[cfg(test)]
struct QueryPause {
    resume: std::sync::mpsc::Receiver<()>,
    finished: std::sync::mpsc::Sender<()>,
}

#[cfg(test)]
thread_local! {
    static PAUSE_NEXT_QUERY: RefCell<Option<QueryPause>> = const { RefCell::new(None) };
    static REFINEMENT_WITNESS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(super) fn take_refinement_witness() -> Option<usize> {
    REFINEMENT_WITNESS.with(std::cell::Cell::take)
}

#[cfg(test)]
pub(super) fn pause_next_query() -> (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>) {
    let (release, resume) = std::sync::mpsc::channel();
    let (finished, done) = std::sync::mpsc::channel();
    PAUSE_NEXT_QUERY.with(|slot| {
        assert!(
            slot.replace(Some(QueryPause { resume, finished }))
                .is_none()
        );
    });
    (release, done)
}

/// GtkSearchEntry emits an empty search-changed while replacing text.
/// Keep GTK's delay for typing but use the final text notification to
/// recognize a real clear without exposing an intermediate full directory.
pub(super) fn connect_folder_search(entry: &gtk::SearchEntry, search: impl Fn() + Clone + 'static) {
    entry.connect_search_changed({
        let search = search.clone();
        move |entry| {
            if !entry.text().is_empty() {
                search();
            }
        }
    });
    entry.connect_text_notify(move |entry| {
        if entry.text().is_empty() {
            search();
        }
    });
}

pub(super) struct Finder {
    browser: Weak<RefCell<Browser>>,
    requests: RefCell<Requests>,
    entry: gtk::SearchEntry,
    bar: gtk::Revealer,
    info: gtk::Label,
    next: gtk::Button,
    prev: gtk::Button,
    select_matches: gtk::Button,
    filter_mode: gtk::ToggleButton,
    clear_filter: gtk::Button,
    names_only: gtk::Button,
    summary: gtk::Box,
    kind_filter: Cell<KindFilter>,
    chips: Vec<(KindFilter, gtk::ToggleButton)>,
    extra: filters::Controls,
    clearing: Cell<bool>,
    selection: gtk::MultiSelection,
    views: glib::WeakRef<gtk::Stack>,
    grid_initializer: Rc<crate::grid::GridInitializer>,
}

impl Finder {
    fn controls(&self) -> TabState {
        TabState {
            open: self.bar.reveals_child(),
            text: self.entry.text().into(),
            live: self.filter_mode.is_active(),
            filter: self.filter(),
            expanded: self.extra.toggle.is_active(),
        }
    }

    fn remember_tab(&self) {
        if self.clearing.get() {
            return;
        }
        if let Some(state) = self.browser.upgrade() {
            let mut browser = state.borrow_mut();
            if browser.tabs.active().remote.is_none() {
                browser.tabs.active_mut().finder = self.controls();
            }
        }
    }

    fn select_kind(&self, selected: KindFilter) {
        if let Some((_, chip)) = self.chips.iter().find(|(kind, _)| *kind == selected) {
            chip.set_active(true);
        }
    }

    pub(super) fn activate_tab(&self) {
        self.reset();
        let Some(state) = self.browser.upgrade() else {
            return;
        };
        let saved = state.borrow().tabs.active().finder.clone();
        if self.controls() == saved {
            return;
        }
        self.clearing.set(true);
        self.bar.set_reveal_child(saved.open);
        self.filter_mode.set_active(saved.live);
        self.select_kind(saved.filter.kind);
        self.extra.set(saved.filter);
        self.extra.toggle.set_active(saved.expanded);
        self.entry.set_text(&saved.text);
        self.clearing.set(false);
        self.sync_filter_actions();
        self.info.set_text("请等待目录加载完成。");
    }

    pub(crate) fn recursive_seed(&self) -> Option<(String, filters::Filter)> {
        let saved = self.controls();
        (saved.open && (!saved.text.is_empty() || saved.filter != filters::Filter::default()))
            .then_some((saved.text, saved.filter))
    }

    pub(super) fn cancel_pending_selection(&self) {
        if let Some(pending) = self.requests.borrow_mut().pending.as_mut() {
            pending.intent = None;
        }
    }

    fn reset(&self) -> u64 {
        self.reset_requests(false)
    }

    fn reset_requests(&self, edited: bool) -> u64 {
        let mut r = self.requests.borrow_mut();
        let pending = r.pending.take();
        if edited {
            if let Some(matches) = r.matches.take() {
                r.refinement = matches.into_refinement();
            }
        } else {
            r.matches = None;
            r.refinement = None;
        }
        r.generation = r.generation.wrapping_add(1);
        let generation = r.generation;
        drop(r);
        drop(pending);
        self.next.set_sensitive(false);
        self.prev.set_sensitive(false);
        self.select_matches.set_sensitive(false);
        self.info.remove_css_class("jwm-find-empty");
        self.names_only.set_visible(false);
        generation
    }

    fn clear(&self) {
        self.reset();
        self.clearing.set(true);
        self.filter_mode.set_active(false);
        self.select_kind(KindFilter::All);
        self.extra.clear();
        self.entry.set_text("");
        self.clearing.set(false);
        self.remember_tab();
        self.restore_unfiltered();
        self.info.set_text("输入文件名中的文字。");
        self.sync_filter_actions();
    }

    fn keep_name(self: &Rc<Self>) {
        self.clearing.set(true);
        self.filter_mode.set_active(true);
        self.select_kind(KindFilter::All);
        self.extra.clear();
        self.clearing.set(false);
        self.filter_changed();
        self.entry.grab_focus();
        self.entry.set_position(-1);
    }

    fn close(&self) {
        self.bar.set_reveal_child(false);
        self.clear();
        self.extra.toggle.set_active(false);
        self.focus_primary();
    }

    fn sync_filter_actions(&self) {
        self.summary
            .set_visible(!self.extra.toggle.is_active() && self.filter().has_extra());
        self.clear_filter
            .set_visible(self.filtering_active() || !self.entry.text().is_empty());
    }

    fn filter(&self) -> filters::Filter {
        self.extra.read(self.kind_filter.get())
    }

    fn filtering_active(&self) -> bool {
        self.filter_mode.is_active() || self.filter() != filters::Filter::default()
    }

    fn needs_projection(&self) -> bool {
        self.controls().needs_projection()
    }

    fn filter_changed(self: &Rc<Self>) {
        if self.clearing.get() {
            return;
        }
        self.remember_tab();
        self.extra.sync();
        self.sync_filter_actions();
        self.reset_requests(true);
        self.query(None);
    }

    // Only the visible listing and the directory snapshot that produced it
    // share these indices. Navigation drops the mapping before changing rows.
    fn swap_projection(&self, next: Option<filters::Projection>) -> Option<Arc<Vec<FileEntry>>> {
        let state = self.browser.upgrade()?;
        let model = self.selection.model().and_downcast::<FileRowModel>()?;
        let (entries, prior, selection, scroll) = {
            let mut browser = state.borrow_mut();
            if !model.represents(&browser.entries) {
                return None;
            }
            if browser.folder_filter.is_none() && next.is_none() {
                return Some(browser.entries.clone());
            }
            let selected = self.selection.selection();
            let (full, original, scroll) = match browser.folder_filter.take() {
                Some(view) => {
                    let rows = view.original_selection(&selected);
                    (view.full, rows, view.scroll)
                }
                None => (browser.entries.clone(), selected, None),
            };
            if !full.is_empty() {
                if let Some(result) = next.as_ref().filter(|result| result.rows.is_empty()) {
                    browser.empty_folder.show_no_matches(result.name_matches);
                } else {
                    browser.empty_folder.hide();
                }
            }
            let (entries, selection) = if let Some(next) = next {
                let restored = visible_selection(&next.rows, &original);
                browser.folder_filter = Some(FilteredView {
                    full,
                    rows: next.rows,
                    deferred: None,
                    scroll: None,
                });
                (next.entries, restored)
            } else {
                (full, original)
            };
            if Arc::ptr_eq(&browser.entries, &entries) {
                return Some(entries);
            }
            let prior = std::mem::replace(&mut browser.entries, entries.clone());
            (entries, prior, selection, scroll.zip(browser.active_scan))
        };
        // items_changed synchronously notifies the inspector and selection
        // actions, which must already see the same rows as the list model.
        self.grid_initializer
            .prepare_snapshot(&self.views, model.n_items(), entries.len());
        if !model.represents(&prior) || !Arc::ptr_eq(&state.borrow().entries, &entries) {
            return None;
        }
        model.replace(entries.clone());
        if !model.represents(&entries) {
            return None;
        }
        if !selection.is_empty() {
            self.selection.set_selection(&selection, &selection);
        }
        if let Some((offsets, id)) = scroll {
            self.restore_offsets(offsets, id);
        }
        Some(entries)
    }

    // The projected rows may arrive several frames after a tab switch. Wait
    // for the final model, then abandon the scroll if the user moved on.
    pub(super) fn restore_offsets(&self, offsets: ScrollOffsets, id: jwm_file_core::ScanId) {
        let (Some(state), Some(views)) = (self.browser.upgrade(), self.views.upgrade()) else {
            return;
        };
        let selected = self.selection.selection();
        let selection = self.selection.downgrade();
        let state = state.borrow();
        let entries = Arc::downgrade(&state.entries);
        let browser = self.browser.clone();
        state
            .listing_preview
            .restore_offsets(&views, offsets, move || {
                browser.upgrade().is_some_and(|state| {
                    let state = state.borrow();
                    state.active_scan == Some(id)
                        && state.pending.is_none()
                        && entries.ptr_eq(&Arc::downgrade(&state.entries))
                }) && selection
                    .upgrade()
                    .is_some_and(|selection| selected.equals(&selection.selection()))
            });
    }

    fn restore_unfiltered(&self) {
        self.swap_projection(None);
    }

    fn committed_entries(&self) -> Option<Arc<Vec<FileEntry>>> {
        let browser = self.browser.upgrade()?;
        let browser = browser.borrow();
        (browser.pending.is_none()
            && browser.parent.is_some()
            && !browser.dialog_open
            && self
                .selection
                .model()
                .and_downcast::<FileRowModel>()
                .is_some_and(|model| model.represents(&browser.entries)))
        .then(|| browser.entries.clone())
    }

    pub(super) fn snapshot_changed(self: &Rc<Self>, revealing: bool) {
        self.activate_tab();
        if self.bar.reveals_child() {
            // Explicit reveal receipts and scroll anchors refer to full rows.
            if revealing && self.filtering_active() {
                self.clear();
            } else {
                self.query(None);
            }
        }
    }

    fn query(self: &Rc<Self>, intent: Option<Intent>) {
        if self.clearing.get() || !self.bar.reveals_child() {
            return;
        }
        let text = self.entry.text();
        let projecting = self.needs_projection();
        if !projecting {
            self.restore_unfiltered();
        }
        let query = NameQuery::parse_search(text.trim()).map(|(_, query)| query);
        if query.is_none() && !text.trim().is_empty() {
            self.reset();
            self.info
                .set_text(&format!("查找文字不能超过 {} 字节", NameQuery::MAX_BYTES));
            self.info.add_css_class("jwm-find-empty");
            return;
        }
        if query.is_none() && !projecting {
            self.reset();
            self.info.set_text(if self.filter_mode.is_active() {
                "输入文字或选择条件以筛选"
            } else {
                "输入文件名中的文字。"
            });
            return;
        }
        let Some(entries) = self.committed_entries() else {
            self.reset();
            self.info.set_text("请等待目录加载完成，再按回车查找。");
            return;
        };
        let Some(state) = self.browser.upgrade() else {
            return;
        };
        let source = state.borrow().full_entries().clone();
        let candidates = {
            let mut requests = self.requests.borrow_mut();
            if let Some(pending) = requests.pending.as_mut()
                && pending.target.is_current(&entries, text.as_str())
            {
                if intent.is_some() {
                    pending.intent = intent;
                }
                return;
            }
            if requests
                .matches
                .as_ref()
                .is_some_and(|ready| ready.target.is_current(&entries, text.as_str()))
            {
                drop(requests);
                if let Some(intent) = intent {
                    self.apply(intent);
                }
                return;
            }
            requests.refinement.take().and_then(|(previous, names)| {
                names.candidates(&source, &previous, text.as_str(), query.as_ref()?)
            })
        };
        #[cfg(test)]
        REFINEMENT_WITNESS.with(|witness| witness.set(candidates.as_ref().map(Vec::len)));
        let generation = self.reset();
        let criteria = projecting.then(|| self.filter().snapshot());
        self.info.set_text(if projecting {
            "正在筛选…"
        } else {
            "正在查找…"
        });
        let work = QueryWork::start(self.views.upgrade());
        let cancel = work.cancellation();
        self.requests.borrow_mut().pending = Some(Pending {
            target: Target {
                entries,
                text: text.to_string(),
            },
            work,
            intent,
        });
        let total = source.len();
        let worker = start_query(source, query, candidates, criteria, cancel);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let received = worker.await;
            let Some(finder) = weak.upgrade() else {
                return;
            };
            let Some(mut pending) = ({
                let mut requests = finder.requests.borrow_mut();
                if requests.generation != generation {
                    return;
                }
                requests.pending.take()
            }) else {
                return;
            };
            drop(pending.work);
            if !finder.bar.reveals_child()
                || !finder.committed_entries().is_some_and(|entries| {
                    pending
                        .target
                        .is_current(&entries, finder.entry.text().as_str())
                })
            {
                finder.info.set_text("目录已更新。按回车重新查找。");
                return;
            }
            let Ok(Ok(result)) = received else {
                finder.info.set_text("未收到查找结果。按回车重试。");
                return;
            };
            let rows = match result {
                QueryResult::Found(rows) => MatchRows::Found(rows),
                QueryResult::Filtered(mut projection) => {
                    // Validate intent against the old view before remapping it.
                    if let Some(Intent::SelectAll(prior)) = &pending.intent
                        && !prior.equals(&finder.selection.selection())
                    {
                        pending.intent = None;
                    }
                    let names = projection.sparse_names.take();
                    let Some(visible) = finder.swap_projection(Some(projection)) else {
                        return;
                    };
                    if let Some(Intent::SelectAll(prior)) = &mut pending.intent {
                        *prior = finder.selection.selection().copy();
                    }
                    let count = visible.len();
                    pending.target.entries = visible;
                    MatchRows::Visible(count, names)
                }
            };
            if finder.requests.borrow().generation != generation {
                return;
            }
            let count = rows.len();
            finder.requests.borrow_mut().matches = Some(Matches {
                target: pending.target,
                rows,
                cursor: None,
            });
            let status = if projecting {
                format!("已筛选 {count} / {total} 项")
            } else {
                format!("{count} 个匹配项")
            };
            finder.info.set_text(&status);
            if count == 0 {
                finder.info.add_css_class("jwm-find-empty");
            } else {
                finder.info.remove_css_class("jwm-find-empty");
            }
            finder.next.set_sensitive(count != 0);
            finder.prev.set_sensitive(count != 0);
            finder.select_matches.set_sensitive(count != 0);
            if finder.requests.borrow().generation == generation
                && let Some(intent) = pending.intent
            {
                finder.apply(intent);
            }
        });
    }

    fn step(self: &Rc<Self>, direction: Direction) {
        if !self.bar.reveals_child() {
            return;
        }
        let current = self.committed_entries();
        let text = self.entry.text();
        let mut request = self.requests.borrow_mut();
        let matched = current
            .as_ref()
            .zip(request.matches.as_mut())
            .filter(|(entries, ready)| ready.target.is_current(entries, text.as_str()));
        let Some((_, matches)) = matched else {
            drop(request);
            self.query(Some(Intent::Step(direction)));
            return;
        };
        let count = matches.rows.len();
        if count == 0 {
            return;
        }
        let next = match (matches.cursor, direction) {
            (None, Direction::Next) => 0,
            (None, Direction::Previous) => count - 1,
            (Some(i), Direction::Next) => (i + 1) % count,
            (Some(i), Direction::Previous) => i.checked_sub(1).unwrap_or(count - 1),
        };
        let Ok(row) = u32::try_from(matches.rows.position(next)) else {
            return;
        };
        matches.cursor = Some(next);
        drop(request);
        self.selection.set_selected(row);
        self.info.set_text(&format!("{} / {count}", next + 1));
        self.scroll_to(row);
    }

    fn apply(self: &Rc<Self>, intent: Intent) {
        match intent {
            Intent::Step(direction) => self.step(direction),
            Intent::SelectAll(prior) => self.select_all(&prior),
        }
    }

    fn select_matching(self: &Rc<Self>) {
        self.query(Some(Intent::SelectAll(self.selection.selection().copy())));
    }

    fn select_all(&self, prior: &gtk::Bitset) {
        if !self.bar.reveals_child() || !prior.equals(&self.selection.selection()) {
            return;
        }
        let Some(entries) = self.committed_entries() else {
            return;
        };
        let text = self.entry.text();
        let (selected, count, anchor) = {
            let mut requests = self.requests.borrow_mut();
            let Some(matches) = requests
                .matches
                .as_mut()
                .filter(|matches| matches.target.is_current(&entries, text.as_str()))
            else {
                return;
            };
            if matches.rows.len() == 0 {
                return;
            }
            let Some(selected) = matches.rows.bitset(self.selection.n_items()) else {
                return;
            };
            let anchor = selected.minimum();
            matches.cursor = None;
            (selected, matches.rows.len(), anchor)
        };
        self.focus_primary();
        self.selection.set_selection(
            &selected,
            &gtk::Bitset::new_range(0, self.selection.n_items()),
        );
        self.info.set_text(&format!("已选择 {count} 个匹配项"));
        self.scroll_to(anchor);
    }

    fn focus_primary(&self) {
        crate::focus_current_view(&self.views);
    }

    fn scroll_to(&self, row: u32) {
        if let Some(views) = self.views.upgrade()
            && let Some(view) = crate::primary_list::active_view(&views)
            && view.is_mapped()
        {
            let _ = view.activate_action("list.scroll-to-item", Some(&row.to_variant()));
        }
    }
}

fn matching_bitset(rows: &[usize], count: u32) -> Option<gtk::Bitset> {
    let (&first, rest) = rows.split_first()?;
    let mut start = u32::try_from(first).ok().filter(|row| *row < count)?;
    let mut end = start;
    let selected = gtk::Bitset::new_empty();
    for &position in rest {
        let row = u32::try_from(position).ok().filter(|row| *row < count)?;
        if row <= end {
            return None;
        }
        if row != end + 1 {
            selected.add_range_closed(start, end);
            start = row;
        }
        end = row;
    }
    selected.add_range_closed(start, end);
    Some(selected)
}

pub(super) fn install(
    app: &gtk::Application,
    window: &gtk::ApplicationWindow,
    bar: gtk::Revealer,
    state: &Shared,
    selection: &gtk::MultiSelection,
    views: &gtk::Stack,
    grid_initializer: Rc<crate::grid::GridInitializer>,
) -> Rc<Finder> {
    bar.set_transition_type(gtk::RevealerTransitionType::SlideDown);
    bar.set_transition_duration(150);
    bar.bind_property("reveal-child", &bar, "visible")
        .sync_create()
        .build();
    let wrapper = gtk::Box::new(gtk::Orientation::Vertical, 4);
    wrapper.add_css_class("jwm-folder-search");
    let controls = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let entry = gtk::SearchEntry::new();
    entry.set_hexpand(true);
    entry.set_placeholder_text(Some("文件名或组合：预算 2026 -草稿"));
    entry.set_tooltip_text(Some(&format!(
        "{NAME_SEARCH_HINT} Shift+Esc 保留查找文字并移除其他条件。"
    )));
    crate::browser_chrome::accessible_text(
        &entry,
        "查找文件名",
        Some(&format!(
            "Enter 下一个，Shift+Enter 上一个，Ctrl+Shift+A 全选匹配项，Shift+Esc 仅按名称显示。{NAME_SEARCH_HINT}"
        )),
    );
    entry.set_widget_name("jwm-files-folder-find-input");
    let filter_mode = gtk::ToggleButton::with_label("仅显示匹配");
    filter_mode.set_widget_name("jwm-files-folder-find-filter-mode");
    filter_mode.add_css_class("jwm-filter-mode-toggle");
    filter_mode.set_tooltip_text(Some("开启后实时隐藏不匹配的项目，仅显示符合条件的文件"));
    let step_group = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    step_group.add_css_class("linked");
    let prev = gtk::Button::from_icon_name("go-up-symbolic");
    prev.set_tooltip_text(Some("上一个匹配项（Shift+Enter）"));
    crate::browser_chrome::accessible_text(&prev, "上一个", Some("Shift+Enter"));
    let next = gtk::Button::from_icon_name("go-down-symbolic");
    next.set_tooltip_text(Some("下一个匹配项（Enter）"));
    crate::browser_chrome::accessible_text(&next, "下一个", Some("Enter"));
    step_group.append(&prev);
    step_group.append(&next);
    let select_matches = gtk::Button::with_label("全选匹配项");
    select_matches.set_widget_name("jwm-files-folder-find-select-matches");
    select_matches.set_tooltip_text(Some("全选匹配项（Ctrl+Shift+A）"));
    select_matches.set_action_name(Some("win.select-find-matches"));
    let recursive = gtk::Button::with_label("子目录搜索…");
    recursive.set_widget_name("jwm-files-folder-find-recursive");
    recursive.set_tooltip_text(Some(
        "在当前目录及子目录中按相同文件名和条件搜索（Ctrl+Shift+F）",
    ));
    recursive.set_action_name(Some("win.search-subdirectories"));
    let close = gtk::Button::from_icon_name("window-close-symbolic");
    close.add_css_class("flat");
    close.set_tooltip_text(Some("关闭查找（Esc）"));
    crate::browser_chrome::accessible_text(&close, "关闭查找", Some("Esc"));
    let info = gtk::Label::new(Some("输入文件名中的文字。"));
    info.set_widget_name("jwm-files-folder-find-status");
    info.add_css_class("jwm-find-status");
    info.add_css_class("jwm-numeric");
    info.set_ellipsize(gtk::pango::EllipsizeMode::End);
    info.set_hexpand(true);
    info.set_halign(gtk::Align::End);
    info.set_tooltip_text(Some(info.text().as_str()));
    info.connect_label_notify(|label| label.set_tooltip_text(Some(label.text().as_str())));
    for child in [
        entry.upcast_ref::<gtk::Widget>(),
        filter_mode.upcast_ref(),
        step_group.upcast_ref(),
        select_matches.upcast_ref(),
        recursive.upcast_ref(),
        close.upcast_ref(),
    ] {
        controls.append(child);
    }
    wrapper.append(&controls);

    let chips_row = gtk::Box::new(gtk::Orientation::Horizontal, 5);
    chips_row.add_css_class("jwm-filter-chips");
    let chips_label = gtk::Label::new(Some("类型："));
    chips_label.add_css_class("dim-label");
    chips_row.append(&chips_label);
    let mut chip_buttons: Vec<(KindFilter, gtk::ToggleButton)> = Vec::new();
    let mut group_leader: Option<gtk::ToggleButton> = None;
    for (kind, label, widget_name) in KindFilter::ALL {
        let chip = gtk::ToggleButton::with_label(label);
        chip.set_widget_name(widget_name);
        chip.add_css_class("flat");
        chip.add_css_class("jwm-filter-chip");
        if let Some(leader) = &group_leader {
            chip.set_group(Some(leader));
        } else {
            chip.set_active(true);
            group_leader = Some(chip.clone());
        }
        chips_row.append(&chip);
        chip_buttons.push((kind, chip));
    }
    let clear_filter = gtk::Button::with_label("清除筛选");
    clear_filter.set_widget_name("jwm-files-filter-clear");
    clear_filter.add_css_class("flat");
    clear_filter.add_css_class("jwm-filter-chip");
    clear_filter.set_tooltip_text(Some("重置查找文字、实时筛选和全部条件"));
    clear_filter.set_visible(false);
    wrapper.append(&chips_row);
    let extra = filters::Controls::new(&wrapper);
    let summary = extra.summary(&entry);
    wrapper.append(&summary);
    chips_row.append(&extra.toggle);
    chips_row.append(&clear_filter);
    chips_row.append(&info);

    bar.set_child(Some(&wrapper));
    let finder = Rc::new(Finder {
        browser: Rc::downgrade(state),
        requests: RefCell::default(),
        entry,
        bar,
        info,
        next,
        prev,
        select_matches,
        filter_mode,
        clear_filter,
        names_only: state.borrow().empty_folder.names_only.clone(),
        summary,
        kind_filter: Cell::new(KindFilter::All),
        chips: chip_buttons,
        extra,
        clearing: Cell::new(false),
        selection: selection.clone(),
        views: views.downgrade(),
        grid_initializer,
    });
    for button in [
        &finder.clear_filter,
        &state.borrow().empty_folder.clear_filter,
    ] {
        let weak = Rc::downgrade(&finder);
        button.connect_clicked(move |_| {
            if let Some(finder) = weak.upgrade() {
                finder.clear();
                finder.entry.grab_focus();
            }
        });
    }
    finder.names_only.connect_clicked({
        let weak = Rc::downgrade(&finder);
        move |button| {
            if button.is_mapped()
                && let Some(finder) = weak.upgrade()
            {
                finder.keep_name();
            }
        }
    });
    let escape = gtk::EventControllerKey::new();
    escape.connect_key_pressed({
        let weak = Rc::downgrade(&finder);
        move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape
                && let Some(finder) = weak.upgrade()
            {
                finder.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        }
    });
    finder.bar.add_controller(escape);
    finder.filter_mode.connect_toggled({
        let weak = Rc::downgrade(&finder);
        move |_| {
            if let Some(finder) = weak.upgrade() {
                finder.filter_changed();
            }
        }
    });
    for (kind, chip) in &finder.chips {
        let kind = *kind;
        let weak = Rc::downgrade(&finder);
        chip.connect_toggled(move |toggle| {
            if toggle.is_active()
                && let Some(finder) = weak.upgrade()
            {
                finder.kind_filter.set(kind);
                finder.filter_changed();
            }
        });
    }
    finder.extra.toggle.connect_toggled({
        let weak = Rc::downgrade(&finder);
        move |_| {
            if let Some(finder) = weak.upgrade() {
                finder.remember_tab();
                finder.sync_filter_actions();
            }
        }
    });
    for field in &finder.extra.fields {
        let weak = Rc::downgrade(&finder);
        field.connect_selected_notify(move |_| {
            if let Some(finder) = weak.upgrade() {
                finder.filter_changed();
            }
        });
    }
    crate::file_tags::watch_tags({
        let weak = Rc::downgrade(&finder);
        move || {
            let Some(finder) = weak.upgrade() else {
                return false;
            };
            if finder.bar.reveals_child() && finder.filter().uses_tags() {
                finder.filter_changed();
            }
            true
        }
    });
    let select = gio::SimpleAction::new("select-find-matches", None);
    select.connect_activate({
        let weak = Rc::downgrade(&finder);
        move |_, _| {
            if let Some(finder) = weak.upgrade() {
                finder.select_matching();
            }
        }
    });
    window.add_action(&select);
    let keys = gtk::EventControllerKey::new();
    keys.set_property("name", "jwm-files-folder-find-shortcuts");
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let weak = Rc::downgrade(&finder);
        move |_, key, _, modifiers| {
            use gtk::gdk::{Key, ModifierType};
            if matches!(key, Key::Return | Key::KP_Enter | Key::Escape)
                && modifiers.contains(ModifierType::SHIFT_MASK)
                && !modifiers.intersects(
                    ModifierType::CONTROL_MASK | ModifierType::ALT_MASK | ModifierType::SUPER_MASK,
                )
                && let Some(finder) = weak.upgrade()
                && finder.bar.reveals_child()
            {
                if key == Key::Escape {
                    if NameQuery::parse_search(finder.entry.text().trim()).is_some() {
                        finder.keep_name();
                    }
                } else {
                    finder.step(Direction::Previous);
                }
                return glib::Propagation::Stop;
            }
            if matches!(key, Key::a | Key::A)
                && modifiers.contains(ModifierType::CONTROL_MASK | ModifierType::SHIFT_MASK)
                && !modifiers.intersects(ModifierType::ALT_MASK | ModifierType::SUPER_MASK)
                && let Some(finder) = weak.upgrade()
                && finder.bar.reveals_child()
            {
                finder.select_matching();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        }
    });
    finder.entry.add_controller(keys);
    finder.entry.connect_changed({
        let weak = Rc::downgrade(&finder);
        move |_| {
            if let Some(finder) = weak.upgrade()
                && !finder.clearing.get()
            {
                finder.remember_tab();
                finder.sync_filter_actions();
                finder.reset_requests(true);
                finder.info.set_text(if finder.needs_projection() {
                    "正在筛选…"
                } else if finder.entry.text().is_empty() {
                    "输入文件名中的文字。"
                } else {
                    "正在查找…"
                });
            }
        }
    });
    connect_folder_search(&finder.entry, {
        let weak = Rc::downgrade(&finder);
        move || {
            if let Some(finder) = weak.upgrade() {
                finder.query(None);
            }
        }
    });
    finder.entry.connect_activate({
        let weak = Rc::downgrade(&finder);
        move |_| {
            if let Some(finder) = weak.upgrade() {
                finder.step(Direction::Next);
            }
        }
    });
    finder.entry.connect_next_match({
        let weak = Rc::downgrade(&finder);
        move |_| {
            if let Some(finder) = weak.upgrade() {
                finder.step(Direction::Next);
            }
        }
    });
    finder.entry.connect_previous_match({
        let weak = Rc::downgrade(&finder);
        move |_| {
            if let Some(finder) = weak.upgrade() {
                finder.step(Direction::Previous);
            }
        }
    });
    finder.entry.connect_stop_search({
        let weak = Rc::downgrade(&finder);
        move |_| {
            if let Some(finder) = weak.upgrade() {
                finder.close();
            }
        }
    });
    close.connect_clicked({
        let weak = Rc::downgrade(&finder);
        move |_| {
            if let Some(finder) = weak.upgrade() {
                finder.close();
            }
        }
    });
    for (button, direction) in [
        (&finder.prev, Direction::Previous),
        (&finder.next, Direction::Next),
    ] {
        let weak = Rc::downgrade(&finder);
        button.connect_clicked(move |_| {
            if let Some(finder) = weak.upgrade() {
                finder.step(direction);
            }
        });
    }
    let action = gio::SimpleAction::new("find-in-folder", None);
    action.connect_activate({
        let finder = finder.clone();
        let window_weak = window.downgrade();
        move |_, _| {
            if window_weak
                .upgrade()
                .is_some_and(|w| crate::comparison::focus_filter_if_active(&w))
            {
                return;
            }
            if finder
                .browser
                .upgrade()
                .is_some_and(|state| state.borrow().in_knowledge())
            {
                return;
            }
            let remote_view = finder.browser.upgrade().and_then(|state| {
                let browser = state.borrow();
                browser
                    .tabs
                    .active()
                    .remote
                    .as_ref()
                    .map(|_| browser.remote_view.clone())
            });
            if let Some(view) = remote_view {
                view.open_search();
                return;
            }
            finder.bar.set_reveal_child(true);
            finder.remember_tab();
            if !finder.entry.grab_focus() {
                let weak = Rc::downgrade(&finder);
                glib::idle_add_local_once(move || {
                    if let Some(finder) = weak.upgrade()
                        && finder.bar.reveals_child()
                    {
                        finder.entry.grab_focus();
                    }
                });
            }
            finder.query(None);
        }
    });
    window.add_action(&action);
    app.set_accels_for_action("win.find-in-folder", &["<Control>f"]);
    finder.activate_tab();
    finder
}

#[cfg(test)]
mod kind_filter_tests {
    use super::*;
    use jwm_file_core::Location;
    use std::path::PathBuf;

    #[test]
    fn tab_search_is_memory_only_even_when_saved_explicitly() {
        let mut tabs = crate::tabs::Tabs::new("/fixture".into());
        let before = tabs.snapshot().encode().unwrap();
        tabs.active_mut().finder = TabState {
            open: true,
            text: "private-name".into(),
            live: true,
            expanded: true,
            ..Default::default()
        };
        assert_eq!(tabs.snapshot().encode().unwrap(), before);
        let restored = crate::saved_session::SavedTabs::decode(&before).unwrap();
        let restored = crate::tabs::Tabs::from_saved(restored).unwrap();
        assert_eq!(restored.active().finder, TabState::default());
    }

    fn sample(name: &str, kind: FileKind) -> FileEntry {
        FileEntry {
            location: Location::Local(PathBuf::from(name)),
            name: name.into(),
            kind,
            identity: None,
            bytes: Some(12),
            modified: None,
        }
    }

    #[test]
    fn sparse_name_reuse_requires_the_same_snapshot_and_a_proven_subset() {
        let source = Arc::new(vec![sample("report", FileKind::Regular); 16]);
        let refreshed = Arc::new(source.as_ref().clone());
        let candidates = |target: &Arc<_>, previous: &str, text: &str| {
            let (_, query) = NameQuery::parse_search(text.trim()).unwrap();
            SparseNames::new(&source, vec![3, 15])
                .unwrap()
                .candidates(target, previous, text, &query)
        };
        assert_eq!(candidates(&source, "rep", "REPORT"), Some(vec![3, 15]));
        assert_eq!(
            candidates(&source, "all: rep -tmp", " all: rep -tmp "),
            Some(vec![3, 15])
        );
        assert_eq!(candidates(&refreshed, "rep", "report"), None);
        assert_eq!(candidates(&source, "report", "rep"), None);
        assert_eq!(candidates(&source, "all: rep -t", "all: rep -tmp"), None);
        assert!(SparseNames::new(&source, vec![1, 3, 15]).is_none());
        let large = Arc::new(vec![sample("report", FileKind::Regular); 16_384]);
        assert!(SparseNames::new(&large, (0..1025).collect()).is_none());
        let empty = SparseNames::new(&source, Vec::new()).unwrap();
        assert_eq!(
            empty.candidates(
                &source,
                "not",
                "nothing",
                &NameQuery::parse("nothing").unwrap()
            ),
            Some(vec![])
        );
    }

    #[test]
    fn live_refinement_keeps_all_name_hits_even_when_the_visible_set_is_empty() {
        let mut entries = vec![sample("unrelated", FileKind::Regular); 100_000];
        entries[12_345] = sample("review.rs", FileKind::Regular);
        entries[99_999] = sample("review.md", FileKind::Regular);
        let source = Arc::new(entries);
        let mut filter = filters::Filter::default();
        filter.kind = KindFilter::Images;
        let cancel = Cancellation::default();
        let QueryResult::Filtered(projected) = run_query(
            &source,
            NameQuery::parse("rev"),
            None,
            Some(filter.snapshot()),
            &cancel,
        )
        .unwrap() else {
            unreachable!()
        };
        assert!(projected.rows.is_empty());
        assert_eq!(projected.name_matches, 2);
        let query = NameQuery::parse("review.m").unwrap();
        let candidates = projected
            .sparse_names
            .unwrap()
            .candidates(&source, "rev", "review.m", &query);
        assert_eq!(candidates.as_deref(), Some(&[12_345, 99_999][..]));
        filter.kind = KindFilter::Documents;
        let QueryResult::Filtered(narrowed) = run_query(
            &source,
            Some(query),
            candidates,
            Some(filter.snapshot()),
            &cancel,
        )
        .unwrap() else {
            unreachable!()
        };
        assert_eq!(narrowed.rows, [99_999]);
        assert_eq!(narrowed.entries[0].name, "review.md");
        assert_eq!(narrowed.name_matches, 1);
    }

    #[test]
    fn kind_filter_classifies_common_file_categories() {
        assert!(KindFilter::Folders.matches(&sample("docs", FileKind::Directory)));
        assert!(!KindFilter::Folders.matches(&sample("docs.txt", FileKind::Regular)));
        assert!(KindFilter::Images.matches(&sample("photo.PNG", FileKind::Regular)));
        assert!(KindFilter::Documents.matches(&sample("report.pdf", FileKind::Regular)));
        assert!(KindFilter::Code.matches(&sample("main.rs", FileKind::Regular)));
        assert!(KindFilter::Archives.matches(&sample("backup.tar.gz", FileKind::Regular)));
        assert!(KindFilter::Media.matches(&sample("clip.mp4", FileKind::Regular)));
        assert!(!KindFilter::Images.matches(&sample("main.rs", FileKind::Regular)));
    }
}
