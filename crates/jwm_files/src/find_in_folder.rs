//! Search the current directory snapshot without reordering its rows.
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum KindFilter {
    #[default]
    All,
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
        match self {
            Self::All => true,
            Self::Tagged => {
                let jwm_file_core::Location::Local(path) = &entry.location;
                crate::file_tags::has_any_tag(path)
            }
            Self::Folders => entry.kind == FileKind::Directory,
            Self::Images | Self::Documents | Self::Code | Self::Archives | Self::Media => {
                if entry.kind != FileKind::Regular {
                    return false;
                }
                let ext = Path::new(&entry.name)
                    .extension()
                    .and_then(OsStr::to_str)
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                match self {
                    Self::Images => matches!(
                        ext.as_str(),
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
                        ext.as_str(),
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
                        ext.as_str(),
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
                        ext.as_str(),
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
                        ext.as_str(),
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
                    Self::All | Self::Tagged | Self::Folders => unreachable!(),
                }
            }
        }
    }
}

#[derive(Clone)]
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

struct Pending {
    target: Target,
    cancel: Cancellation,
    intent: Option<Intent>,
}

struct Matches {
    target: Target,
    rows: Vec<usize>,
    cursor: Option<usize>,
}

#[derive(Default)]
struct Requests {
    generation: u64,
    pending: Option<Pending>,
    matches: Option<Matches>,
    refinement: Option<Matches>,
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
    kind_filter: Cell<KindFilter>,
    all_chip: gtk::ToggleButton,
    selection: gtk::MultiSelection,
    list: glib::WeakRef<gtk::Widget>,
    grid: glib::WeakRef<gtk::Widget>,
}

impl Finder {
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
        if let Some(pending) = r.pending.take() {
            pending.cancel.cancel();
        }
        if edited {
            if let Some(matches) = r.matches.take() {
                r.refinement = (matches.rows.len() <= 1024).then_some(matches);
            }
        } else {
            r.matches = None;
            r.refinement = None;
        }
        r.generation = r.generation.wrapping_add(1);
        let generation = r.generation;
        drop(r);
        self.next.set_sensitive(false);
        self.prev.set_sensitive(false);
        self.select_matches.set_sensitive(false);
        self.info.remove_css_class("jwm-find-empty");
        generation
    }

    fn close(&self) {
        self.reset();
        self.restore_unfiltered();
        self.filter_mode.set_active(false);
        self.kind_filter.set(KindFilter::All);
        self.all_chip.set_active(true);
        self.clear_filter.set_visible(false);
        self.bar.set_reveal_child(false);
        if !self.entry.text().is_empty() {
            self.entry.set_text("");
        }
        self.focus_primary();
    }

    fn sync_clear_button(&self) {
        self.clear_filter
            .set_visible(self.filtering_active() || !self.entry.text().is_empty());
    }

    fn filtering_active(&self) -> bool {
        self.filter_mode.is_active() || self.kind_filter.get() != KindFilter::All
    }

    fn restore_unfiltered(&self) {
        let Some(browser_rc) = self.browser.upgrade() else {
            return;
        };
        let restored = {
            let mut browser = browser_rc.borrow_mut();
            let Some(full) = browser.unfiltered_entries.take() else {
                return;
            };
            browser.entries = full.clone();
            full
        };
        if let Some(model) = self.selection.model().and_downcast::<FileRowModel>() {
            model.replace(restored);
        }
    }

    fn apply_live_filter(&self) {
        let Some(browser_rc) = self.browser.upgrade() else {
            return;
        };
        if !self.filtering_active() {
            self.restore_unfiltered();
            return;
        }
        let text = self.entry.text();
        let query = NameQuery::parse(text.as_str());
        let kind = self.kind_filter.get();

        // If filter mode is on with empty text and All kind, restore full list.
        if query.is_none() && kind == KindFilter::All {
            self.restore_unfiltered();
            self.info.remove_css_class("jwm-find-empty");
            self.info.set_text("输入文字或选择类型以过滤");
            return;
        }

        let base = {
            let mut browser = browser_rc.borrow_mut();
            if browser.pending.is_some() || browser.parent.is_none() || browser.dialog_open {
                return;
            }
            let model_ok = self
                .selection
                .model()
                .and_downcast::<FileRowModel>()
                .is_some_and(|model| model.represents(&browser.entries));
            if !model_ok {
                return;
            }
            let current = browser.entries.clone();
            browser.unfiltered_entries.get_or_insert(current).clone()
        };

        let total = base.len();
        let cancel = Cancellation::default();
        let mut filtered_entries: Vec<FileEntry> = if let Some(q) = query {
            q.matching_rows(&base, &cancel)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|idx| base.get(idx))
                .filter(|entry| kind.matches(entry))
                .cloned()
                .collect()
        } else {
            base.iter()
                .filter(|entry| kind.matches(entry))
                .cloned()
                .collect()
        };
        filtered_entries.shrink_to_fit();
        let shown = filtered_entries.len();
        let next = Arc::new(filtered_entries);
        {
            let mut browser = browser_rc.borrow_mut();
            browser.entries = next.clone();
        }
        if let Some(model) = self.selection.model().and_downcast::<FileRowModel>() {
            model.replace(next);
        }
        self.info.set_text(&format!("已筛选 {shown} / {total} 项"));
        if shown == 0 {
            self.info.add_css_class("jwm-find-empty");
        } else {
            self.info.remove_css_class("jwm-find-empty");
        }
        self.next.set_sensitive(false);
        self.prev.set_sensitive(false);
        self.select_matches.set_sensitive(false);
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

    pub(super) fn snapshot_changed(self: &Rc<Self>) {
        if let Some(browser) = self.browser.upgrade() {
            browser.borrow_mut().unfiltered_entries = None;
        }
        if self.bar.reveals_child() {
            self.reset();
            if self.filtering_active() {
                self.apply_live_filter();
            } else {
                self.query(None);
            }
        }
    }

    fn query(self: &Rc<Self>, intent: Option<Intent>) {
        if !self.bar.reveals_child() {
            return;
        }
        if self.filtering_active() {
            self.reset();
            self.apply_live_filter();
            return;
        }
        let text = self.entry.text();
        let Some(query) = NameQuery::parse(text.as_str()) else {
            self.reset();
            self.info.set_text("输入文件名中的文字。");
            return;
        };
        let Some(entries) = self.committed_entries() else {
            self.reset();
            self.info.set_text("请等待目录加载完成，再按回车查找。");
            return;
        };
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
            let completed = requests
                .matches
                .as_ref()
                .is_some_and(|ready| ready.target.is_current(&entries, text.as_str()));
            if completed {
                drop(requests);
                if let Some(intent) = intent {
                    self.apply(intent);
                }
                return;
            }
            requests.refinement.take().and_then(|ready| {
                let same_snapshot = Arc::ptr_eq(&ready.target.entries, &entries);
                let narrower =
                    NameQuery::parse(&ready.target.text).is_some_and(|prior| query.refines(&prior));
                (same_snapshot && narrower && ready.rows.len() <= entries.len() / 8)
                    .then_some(ready.rows)
            })
        };
        #[cfg(test)]
        REFINEMENT_WITNESS.with(|witness| witness.set(candidates.as_ref().map(Vec::len)));
        let generation = self.reset();
        let target = Target {
            entries,
            text: text.to_string(),
        };
        self.info.set_text("正在查找…");
        let cancel = Cancellation::default();
        self.requests.borrow_mut().pending = Some(Pending {
            target: target.clone(),
            cancel: cancel.clone(),
            intent,
        });
        let (send, receive) = futures_channel::oneshot::channel();
        let source = target.entries;
        #[cfg(test)]
        let barrier = PAUSE_NEXT_QUERY.with(RefCell::take);
        let spawned = std::thread::Builder::new()
            .name("jwm-files-find".into())
            .spawn(move || {
                #[cfg(test)]
                if let Some(barrier) = &barrier {
                    let _ = barrier
                        .resume
                        .recv_timeout(std::time::Duration::from_secs(3));
                }
                let matched = if let Some(candidates) = candidates {
                    query.matching_rows_within(&source, &candidates, &cancel)
                } else {
                    query.matching_rows(&source, &cancel)
                };
                let _ = send.send(matched);
                #[cfg(test)]
                if let Some(barrier) = barrier {
                    let _ = barrier.finished.send(());
                }
            });
        if let Err(error) = spawned {
            self.requests.borrow_mut().pending = None;
            self.info.set_text(&format!("查找未启动：{error}"));
            return;
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let received = receive.await;
            let Some(finder) = weak.upgrade() else {
                return;
            };
            let mut requests = finder.requests.borrow_mut();
            if requests.generation != generation {
                return;
            }
            let Some(pending) = requests.pending.take() else {
                return;
            };
            let current = finder.committed_entries();
            let text = finder.entry.text();
            let same = current
                .as_ref()
                .is_some_and(|entries| pending.target.is_current(entries, text.as_str()));
            if !same {
                finder.info.set_text("目录已更新。按回车重新查找。");
                return;
            }
            let Ok(Ok(rows)) = received else {
                finder.info.set_text("未收到查找结果。按回车重试。");
                return;
            };
            let count = rows.len();
            requests.matches = Some(Matches {
                target: pending.target,
                rows,
                cursor: None,
            });
            drop(requests);
            finder.info.set_text(&format!("{count} 个匹配项"));
            if count == 0 {
                finder.info.add_css_class("jwm-find-empty");
            } else {
                finder.info.remove_css_class("jwm-find-empty");
            }
            finder.next.set_sensitive(count != 0);
            finder.prev.set_sensitive(count != 0);
            finder.select_matches.set_sensitive(count != 0);
            let current = finder.requests.borrow().generation == generation;
            if current && let Some(intent) = pending.intent {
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
        let Ok(row) = u32::try_from(matches.rows[next]) else {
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
            if matches.rows.is_empty() {
                return;
            }
            let Some(selected) = matching_bitset(&matches.rows, self.selection.n_items()) else {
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
        for view in [self.list.upgrade(), self.grid.upgrade()]
            .into_iter()
            .flatten()
        {
            if view.is_mapped() {
                view.grab_focus();
                break;
            }
        }
    }

    fn scroll_to(&self, row: u32) {
        let views = [self.list.upgrade(), self.grid.upgrade()];
        for view in views.into_iter().flatten() {
            if view.is_mapped() {
                let _ = view.activate_action("list.scroll-to-item", Some(&row.to_variant()));
                break;
            }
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

impl Drop for Finder {
    fn drop(&mut self) {
        if let Some(pending) = self.requests.get_mut().pending.take() {
            pending.cancel.cancel();
        }
    }
}

pub(super) fn install(
    app: &gtk::Application,
    window: &gtk::ApplicationWindow,
    bar: gtk::Revealer,
    state: &Shared,
    selection: &gtk::MultiSelection,
    list: &gtk::Widget,
    grid: &gtk::Widget,
) -> Rc<Finder> {
    bar.set_transition_type(gtk::RevealerTransitionType::None);
    bar.bind_property("reveal-child", &bar, "visible")
        .sync_create()
        .build();
    let wrapper = gtk::Box::new(gtk::Orientation::Vertical, 4);
    wrapper.add_css_class("jwm-folder-search");
    let controls = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let entry = gtk::SearchEntry::new();
    entry.set_hexpand(true);
    entry.set_placeholder_text(Some(
        "在当前目录查找或筛选文件名…（Enter 下一个 / Shift+Enter 上一个）",
    ));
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
    recursive.set_tooltip_text(Some("在当前目录及所有子目录中搜索文件名（Ctrl+Shift+F）"));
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
    info.set_max_width_chars(20);
    info.set_tooltip_text(Some(info.text().as_str()));
    info.connect_label_notify(|label| label.set_tooltip_text(Some(label.text().as_str())));
    for child in [
        entry.upcast_ref::<gtk::Widget>(),
        filter_mode.upcast_ref(),
        step_group.upcast_ref(),
        select_matches.upcast_ref(),
        info.upcast_ref(),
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
    let all_chip = group_leader.expect("All chip always created");
    let clear_filter = gtk::Button::with_label("清除筛选");
    clear_filter.set_widget_name("jwm-files-filter-clear");
    clear_filter.add_css_class("flat");
    clear_filter.add_css_class("jwm-filter-chip");
    clear_filter.set_tooltip_text(Some("重置搜索文字、实时过滤开关与类型筛选"));
    clear_filter.set_visible(false);
    chips_row.append(&clear_filter);
    wrapper.append(&chips_row);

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
        kind_filter: Cell::new(KindFilter::All),
        all_chip,
        selection: selection.clone(),
        list: list.downgrade(),
        grid: grid.downgrade(),
    });
    finder.reset();
    finder.clear_filter.connect_clicked({
        let weak = Rc::downgrade(&finder);
        move |_| {
            if let Some(finder) = weak.upgrade() {
                finder.filter_mode.set_active(false);
                finder.kind_filter.set(KindFilter::All);
                finder.all_chip.set_active(true);
                finder.entry.set_text("");
                finder.restore_unfiltered();
                finder.reset();
                finder.info.set_text("输入文件名中的文字。");
                finder.sync_clear_button();
                finder.entry.grab_focus();
            }
        }
    });
    finder.filter_mode.connect_toggled({
        let weak = Rc::downgrade(&finder);
        move |_| {
            if let Some(finder) = weak.upgrade() {
                finder.sync_clear_button();
                if finder.filtering_active() {
                    finder.reset();
                    finder.apply_live_filter();
                } else {
                    finder.restore_unfiltered();
                    finder.query(None);
                }
            }
        }
    });
    for (kind, chip) in chip_buttons {
        let weak = Rc::downgrade(&finder);
        chip.connect_toggled(move |toggle| {
            if !toggle.is_active() {
                return;
            }
            if let Some(finder) = weak.upgrade() {
                finder.kind_filter.set(kind);
                finder.sync_clear_button();
                if finder.filtering_active() {
                    finder.reset();
                    finder.apply_live_filter();
                } else {
                    finder.restore_unfiltered();
                    finder.query(None);
                }
            }
        });
    }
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
            if matches!(key, Key::Return | Key::KP_Enter)
                && modifiers.contains(ModifierType::SHIFT_MASK)
                && !modifiers.intersects(
                    ModifierType::CONTROL_MASK | ModifierType::ALT_MASK | ModifierType::SUPER_MASK,
                )
                && let Some(finder) = weak.upgrade()
                && finder.bar.reveals_child()
            {
                finder.step(Direction::Previous);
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
            if let Some(finder) = weak.upgrade() {
                finder.sync_clear_button();
                finder.reset_requests(true);
                finder.info.set_text("输入文件名中的文字。");
            }
        }
    });
    finder.entry.connect_search_changed({
        let weak = Rc::downgrade(&finder);
        move |_| {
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
        move |_, _| {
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
    finder
}

#[cfg(test)]
mod kind_filter_tests {
    use super::*;
    use jwm_file_core::Location;
    use std::path::PathBuf;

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
