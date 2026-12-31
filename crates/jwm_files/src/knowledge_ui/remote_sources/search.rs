//! Explicit bounded search across saved SFTP sources.

use super::{Content, Session, parse_root, read_with_passage, tracked, verify_route, within};
use crate::knowledge_ui::content_passage;
use crate::{
    remote_location::{RemoteEntryKind, RemoteLocation},
    remote_ssh,
};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_content_ui::results::{connect_single_selection, current_row_index};
use jwm_knowledge::store::Store;
use std::{
    cell::{Cell, RefCell},
    collections::{HashSet, VecDeque},
    ffi::OsStr,
    path::Path,
    rc::{Rc, Weak},
    time::{Duration, Instant, SystemTime},
};

const PAGE_SIZE: usize = 80;
const MAX_ENTRIES: usize = 20_000;
const MAX_DIRECTORIES: usize = 4_096;
const MAX_DEPTH: usize = 24;
// Unified discovery matches the reference index horizon; standalone stays unchanged.
const INVENTORY_MAX_DEPTH: usize = 8;
const MAX_HITS: usize = 2_000;
const MAX_CONTENT_FILES: usize = 1_500;
const MAX_SEARCH_TIME: Duration = Duration::from_secs(180);
const SKIP_DIRECTORIES: &[&str] = &[
    "node_modules",
    "target",
    "__pycache__",
    "venv",
    "build",
    "dist",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::knowledge_ui) enum Mode {
    Filename,
    Content,
}

#[derive(Clone)]
pub(in crate::knowledge_ui) struct Request {
    pub(in crate::knowledge_ui) query: String,
    pub(in crate::knowledge_ui) mode: Mode,
    pub(in crate::knowledge_ui) case_sensitive: bool,
    pub(in crate::knowledge_ui) kind: String,
    pub(in crate::knowledge_ui) tracked_only: bool,
}

#[derive(Clone)]
pub(in crate::knowledge_ui) struct Hit {
    pub(in crate::knowledge_ui) root: RemoteLocation,
    pub(in crate::knowledge_ui) target: RemoteLocation,
    pub(in crate::knowledge_ui) name: String,
    pub(in crate::knowledge_ui) relative: String,
    pub(in crate::knowledge_ui) detail: String,
    pub(in crate::knowledge_ui) passage: Option<content_passage::Match>,
    pub(in crate::knowledge_ui) modified: Option<SystemTime>,
    pub(in crate::knowledge_ui) rank: u8,
    pub(in crate::knowledge_ui) bytes: Option<u64>,
    pub(in crate::knowledge_ui) git_tracked: bool,
}

#[derive(Default)]
pub(in crate::knowledge_ui) struct Outcome {
    pub(in crate::knowledge_ui) hits: Vec<Hit>,
    pub(in crate::knowledge_ui) observed: usize,
    pub(in crate::knowledge_ui) content_files: usize,
    pub(in crate::knowledge_ui) truncated: bool,
    pub(in crate::knowledge_ui) failures: Vec<String>,
    pub(in crate::knowledge_ui) git_partial: bool,
}

pub(super) fn present(source: &Rc<Session>) {
    let Some(parent) = source.window.upgrade() else {
        return;
    };
    let (window, _) = build(source, &parent);
    window.present();
}

fn build(source: &Rc<Session>, parent: &gtk::Window) -> (gtk::Window, Rc<SearchWindow>) {
    let window = gtk::Window::builder()
        .title("远程资料全库查询")
        .default_width(1080)
        .default_height(760)
        .build();
    jwm_content_ui::forms::bind_transient_window(&window, parent);
    window.set_application(parent.application().as_ref());
    window.set_widget_name("jwm-knowledge-remote-search-window");
    crate::browser_chrome::style(&window);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
    body.set_margin_start(12);
    body.set_margin_end(12);
    body.set_margin_top(12);
    body.set_margin_bottom(12);
    let query = gtk::Entry::builder()
        .placeholder_text("搜索文件名、路径或正文")
        .hexpand(true)
        .build();
    query.set_widget_name("jwm-knowledge-remote-search-query");
    let submit = gtk::Button::with_label("查询");
    submit.set_widget_name("jwm-knowledge-remote-search-submit");
    let cancel = gtk::Button::with_label("取消");
    cancel.set_sensitive(false);
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    bar.append(&query);
    bar.append(&submit);
    bar.append(&cancel);
    body.append(&bar);
    let scope = gtk::ComboBoxText::new();
    scope.set_widget_name("jwm-knowledge-remote-search-scope");
    scope.append(Some("current"), "当前来源");
    scope.append(Some("all"), "全部已保存来源");
    scope.set_active_id(Some("current"));
    let mode = gtk::ComboBoxText::new();
    mode.set_widget_name("jwm-knowledge-remote-search-mode");
    mode.set_tooltip_text(Some("正文查询读取 UTF-8 文档、代码和配置，每份文件最多 2 MiB，单次最多读取 1500 份。PDF、音视频和二进制内容可按文件名查询。"));
    mode.append(Some("filename"), "文件名与路径");
    mode.append(Some("content"), "正文全文");
    mode.set_active_id(Some("filename"));
    let kind = gtk::ComboBoxText::new();
    kind.set_widget_name("jwm-knowledge-remote-search-kind");
    for (id, label) in [
        ("all", "全部类型"),
        ("document", "文档与报告"),
        ("code", "代码与配置"),
        ("image", "图片"),
        ("video", "视频"),
        ("audio", "音频"),
    ] {
        kind.append(Some(id), label);
    }
    kind.set_active_id(Some("all"));
    let tracked_only = gtk::CheckButton::with_label("仅 Git 跟踪文件");
    tracked_only.set_widget_name("jwm-knowledge-remote-search-tracked");
    let case_sensitive = gtk::CheckButton::with_label("区分大小写");
    let options = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    options.append(&scope);
    options.append(&mode);
    options.append(&kind);
    options.append(&case_sensitive);
    options.append(&tracked_only);
    body.append(&options);
    let status = gtk::Label::builder()
        .accessible_role(gtk::AccessibleRole::Status)
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .label("选择来源并查询。文件名查询可留空浏览资料，正文查询需要关键词。")
        .build();
    status.set_widget_name("jwm-knowledge-remote-search-status");
    body.append(&status);
    let results = gtk::ListBox::new();
    results.set_widget_name("jwm-knowledge-remote-search-results");
    results.set_activate_on_single_click(false);
    let previous = gtk::Button::with_label("上一页");
    let next = gtk::Button::with_label("下一页");
    let page = gtk::Label::builder().hexpand(true).build();
    let pagination = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    pagination.append(&previous);
    pagination.append(&page);
    pagination.append(&next);
    let left = gtk::Box::new(gtk::Orientation::Vertical, 6);
    left.append(&super::super::scroll(&results));
    left.append(&pagination);
    let title = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .selectable(true)
        .build();
    let text = gtk::TextView::builder()
        .editable(false)
        .monospace(true)
        .left_margin(10)
        .right_margin(10)
        .top_margin(8)
        .bottom_margin(8)
        .build();
    text.set_widget_name("jwm-knowledge-remote-search-preview-text");
    let document = super::reports::Pane::new(&text);
    let picture = gtk::Picture::builder()
        .can_shrink(true)
        .hexpand(true)
        .vexpand(true)
        .build();
    let preview = gtk::Stack::builder()
        .vexpand(true)
        .hhomogeneous(false)
        .vhomogeneous(false)
        .build();
    preview.add_named(document.widget(), Some("text"));
    preview.add_named(&picture, Some("image"));
    let open = gtk::Button::with_label("在来源目录中查看");
    open.set_sensitive(false);
    let right = gtk::Box::new(gtk::Orientation::Vertical, 8);
    right.append(&title);
    right.append(&preview);
    right.append(&open);
    let split = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .start_child(&left)
        .end_child(&right)
        .position(430)
        .vexpand(true)
        .build();
    body.append(&split);
    window.set_child(Some(&body));
    let state = Rc::new(SearchWindow {
        window: window.downgrade(),
        source: Rc::downgrade(source),
        query,
        submit,
        cancel,
        scope,
        mode,
        kind,
        case_sensitive,
        tracked_only,
        status,
        results,
        previous,
        next,
        page,
        title,
        preview,
        document,
        picture,
        open,
        outcome: RefCell::default(),
        offset: Cell::default(),
        epoch: Cell::default(),
        pending: RefCell::default(),
        preview_cancel: RefCell::default(),
        preview_epoch: Cell::default(),
        selected: RefCell::default(),
        rendering: Cell::default(),
    });
    state.connect();
    let shutdown = state.clone();
    window.connect_unrealize(move |_| shutdown.stop());
    (window, state)
}

struct SearchWindow {
    window: glib::WeakRef<gtk::Window>,
    source: Weak<Session>,
    query: gtk::Entry,
    submit: gtk::Button,
    cancel: gtk::Button,
    scope: gtk::ComboBoxText,
    mode: gtk::ComboBoxText,
    kind: gtk::ComboBoxText,
    case_sensitive: gtk::CheckButton,
    tracked_only: gtk::CheckButton,
    status: gtk::Label,
    results: gtk::ListBox,
    previous: gtk::Button,
    next: gtk::Button,
    page: gtk::Label,
    title: gtk::Label,
    preview: gtk::Stack,
    document: super::reports::Pane,
    picture: gtk::Picture,
    open: gtk::Button,
    outcome: RefCell<Outcome>,
    offset: Cell<usize>,
    epoch: Cell<u64>,
    pending: RefCell<Option<gio::Cancellable>>,
    preview_cancel: RefCell<Option<gio::Cancellable>>,
    preview_epoch: Cell<u64>,
    selected: RefCell<Option<Hit>>,
    rendering: Cell<bool>,
}

impl SearchWindow {
    fn connect(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.submit.connect_clicked(move |_| {
            if let Some(state) = weak.upgrade() {
                state.start();
            }
        });
        let weak = Rc::downgrade(self);
        self.query.connect_activate(move |_| {
            if let Some(state) = weak.upgrade() {
                state.start();
            }
        });
        let weak = Rc::downgrade(self);
        self.cancel.connect_clicked(move |_| {
            if let Some(state) = weak.upgrade() {
                let message = if state.pending.borrow().is_some() {
                    "已取消远程查询。"
                } else {
                    "已取消读取远程预览。"
                };
                state.stop();
                state.show_error(message);
            }
        });
        for (button, back) in [(&self.previous, true), (&self.next, false)] {
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(state) = weak.upgrade() {
                    state.offset.set(if back {
                        state.offset.get().saturating_sub(PAGE_SIZE)
                    } else {
                        state.offset.get() + PAGE_SIZE
                    });
                    state.render();
                }
            });
        }
        let weak = Rc::downgrade(self);
        connect_single_selection(&self.results, move |index| {
            let Some(state) = weak.upgrade().filter(|state| !state.rendering.get()) else {
                return;
            };
            if let Some(index) = index {
                state.preview_hit(index);
            } else if state.selected.borrow().is_some() {
                state.clear_selection();
                state.preview_message("选择一个结果以预览内容。");
            }
        });
        let weak = Rc::downgrade(self);
        self.open.connect_clicked(move |_| {
            if let Some(state) = weak.upgrade() {
                state.reveal();
            }
        });
        let weak = Rc::downgrade(self);
        self.results.connect_row_activated(move |list, row| {
            if let Some(state) = weak.upgrade()
                && current_row_index(list, row).is_some()
                && list.selected_row().as_ref() == Some(row)
            {
                state.reveal();
            }
        });
    }

    fn show_error(&self, message: &str) {
        self.status.set_text(message);
        self.preview_message(message);
    }

    fn preview_message(&self, message: &str) {
        self.document.show_message(message);
        self.preview.set_visible_child_name("text");
    }

    fn begin_preview(&self) -> gio::Cancellable {
        let cancel = gio::Cancellable::new();
        self.preview_cancel.replace(Some(cancel.clone()));
        jwm_content_ui::accessibility::set_busy(&self.preview, true);
        self.cancel.set_sensitive(true);
        self.document.show_message("正在读取远程预览…");
        cancel
    }

    fn finish_preview(&self) -> Option<gio::Cancellable> {
        let current = self.preview_cancel.take()?;
        jwm_content_ui::accessibility::set_busy(&self.preview, false);
        self.cancel.set_sensitive(self.pending.borrow().is_some());
        Some(current)
    }

    fn stop_preview(&self) {
        self.preview_epoch
            .set(self.preview_epoch.get().wrapping_add(1));
        if let Some(cancel) = self.finish_preview() {
            cancel.cancel();
        }
    }

    fn finish_search(&self) -> Option<gio::Cancellable> {
        let current = self.pending.take()?;
        jwm_content_ui::accessibility::set_busy(&self.results, false);
        self.cancel
            .set_sensitive(self.preview_cancel.borrow().is_some());
        self.submit.set_sensitive(true);
        Some(current)
    }

    fn stop(&self) {
        self.epoch.set(self.epoch.get().wrapping_add(1));
        if let Some(cancel) = self.finish_search() {
            cancel.cancel();
        }
        self.stop_preview();
    }

    fn start(self: &Rc<Self>) {
        let query = self.query.text().trim().to_owned();
        if query.len() > 4096 {
            self.status.set_text("查询最多 4096 字节。");
            return;
        }
        let mode = if self.mode.active_id().as_deref() == Some("content") {
            Mode::Content
        } else {
            Mode::Filename
        };
        if mode == Mode::Content && query.is_empty() {
            self.status.set_text("请输入正文查询关键词。");
            return;
        }
        let Some(source) = self.source.upgrade() else {
            return;
        };
        let Some(parent) = source.parent.upgrade() else {
            return;
        };
        let current = source.root.borrow().clone();
        let space = source.space;
        let all = self.scope.active_id().as_deref() == Some("all");
        if !all && current.is_none() {
            self.status
                .set_text("请先连接当前来源，或选择全部已保存来源。");
            return;
        }
        let request = Request {
            query,
            mode,
            case_sensitive: self.case_sensitive.is_active(),
            tracked_only: self.tracked_only.is_active(),
            kind: self
                .kind
                .active_id()
                .map_or_else(|| "all".into(), |id| id.to_string()),
        };
        self.stop();
        let epoch = self.epoch.get();
        let cancel = gio::Cancellable::new();
        self.pending.replace(Some(cancel.clone()));
        jwm_content_ui::accessibility::set_busy(&self.results, true);
        self.submit.set_sensitive(false);
        self.cancel.set_sensitive(true);
        self.status.set_text("正在查询远程资料…");
        self.outcome.replace(Outcome::default());
        self.offset.set(0);
        self.render();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let roots = if all {
                match gio::spawn_blocking(move || Store::from_environment()?.remote_sources(space))
                    .await
                {
                    Ok(Ok(saved)) => saved
                        .into_iter()
                        .filter_map(|uri| parse_root(&uri).ok())
                        .collect(),
                    Ok(Err(error)) => {
                        if let Some(state) =
                            weak.upgrade().filter(|state| state.epoch.get() == epoch)
                        {
                            state.finish_search();
                            state.show_error(&format!("无法读取远程来源。{error}"));
                        }
                        return;
                    }
                    Err(_) => {
                        if let Some(state) =
                            weak.upgrade().filter(|state| state.epoch.get() == epoch)
                        {
                            state.finish_search();
                            state.show_error("无法读取已保存的远程来源。");
                        }
                        return;
                    }
                }
            } else {
                current.into_iter().collect()
            };
            let result = match glib::future_with_timeout(
                MAX_SEARCH_TIME,
                scan(roots, &parent, &request, &cancel),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => {
                    cancel.cancel();
                    Err("远程查询超时。请缩小来源范围后重试。".into())
                }
            };
            let Some(state) = weak.upgrade().filter(|state| state.epoch.get() == epoch) else {
                return;
            };
            state.finish_search();
            match result {
                Ok(outcome) => {
                    state.outcome.replace(outcome);
                    state.render();
                }
                Err(error) => state.show_error(&error),
            }
        });
    }

    fn clear_selection(&self) {
        self.stop_preview();
        self.selected.take();
        self.open.set_sensitive(false);
        self.title.set_text("");
        self.picture.set_paintable(None::<&gdk::Paintable>);
    }

    fn render(self: &Rc<Self>) {
        self.clear_selection();
        self.rendering.set(true);
        super::super::clear_rows(&self.results);
        let result = self.outcome.borrow();
        let start = self
            .offset
            .get()
            .min(result.hits.len().saturating_sub(1) / PAGE_SIZE * PAGE_SIZE);
        self.offset.set(start);
        for hit in result.hits.iter().skip(start).take(PAGE_SIZE) {
            let body = gtk::Box::new(gtk::Orientation::Vertical, 3);
            body.set_margin_start(8);
            body.set_margin_end(8);
            body.set_margin_top(6);
            body.set_margin_bottom(6);
            let label = gtk::Label::builder()
                .label(&hit.name)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            label.add_css_class("heading");
            body.append(&label);
            let path = gtk::Label::builder()
                .label(&hit.relative)
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::Middle)
                .build();
            path.add_css_class("dim-label");
            body.append(&path);
            let detail = gtk::Label::builder()
                .label(&hit.detail)
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .xalign(0.0)
                .lines(3)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            body.append(&detail);
            let row = gtk::ListBoxRow::builder()
                .child(&body)
                .tooltip_text(hit.target.uri())
                .build();
            self.results.append(&row);
        }
        self.previous.set_sensitive(start > 0);
        self.next
            .set_sensitive(start + PAGE_SIZE < result.hits.len());
        self.page.set_text(&format!(
            "{} / {}",
            start / PAGE_SIZE + 1,
            result.hits.len().div_ceil(PAGE_SIZE).max(1)
        ));
        if self.pending.borrow().is_none() {
            let partial = if result.truncated {
                " · 达到扫描额度，结果不完整"
            } else {
                ""
            };
            let mut status = format!(
                "{} 个命中 · 检查 {} 项 · 读取 {} 份正文{partial}",
                result.hits.len(),
                result.observed,
                result.content_files
            );
            if result.git_partial {
                status.push_str(" · Git 分类不完整");
            }
            if !result.failures.is_empty() {
                status.push_str(&format!(" · {} 个位置读取失败", result.failures.len()));
                self.status.set_tooltip_text(Some(&format!(
                    "单次最多检查 {MAX_ENTRIES} 项、读取 {MAX_CONTENT_FILES} 份 UTF-8 正文，保留排序前 {MAX_HITS} 个命中。\n{}",
                    result.failures.join("\n")
                )));
            } else {
                self.status.set_tooltip_text(Some(&format!("单次最多检查 {MAX_ENTRIES} 项、读取 {MAX_CONTENT_FILES} 份 UTF-8 正文，保留排序前 {MAX_HITS} 个命中。")));
            }
            self.status.set_text(&status);
        }
        drop(result);
        self.rendering.set(false);
        if let Some(row) = self.results.row_at_index(0) {
            self.results.select_row(Some(&row));
        } else {
            self.preview_message(if self.pending.borrow().is_some() {
                "正在查询远程资料…"
            } else {
                "没有符合条件的远程资料。"
            });
        }
    }

    fn preview_hit(self: &Rc<Self>, row: i32) {
        let Some(hit) = usize::try_from(row).ok().and_then(|row| {
            self.outcome
                .borrow()
                .hits
                .get(self.offset.get() + row)
                .cloned()
        }) else {
            return;
        };
        self.stop_preview();
        self.selected.replace(Some(hit.clone()));
        self.open.set_sensitive(true);
        self.title.set_text(&match &hit.passage {
            Some(passage) => format!("{} · 第 {} 行", hit.target.uri(), passage.line),
            None => hit.target.uri(),
        });
        self.picture.set_paintable(None::<&gdk::Paintable>);
        self.preview.set_visible_child_name("text");
        let path = hit.target.path();
        let format = crate::preview_ui::image_format(path);
        if !is_content_path(path) && format.is_none() {
            self.document
                .show_message("选择「在来源目录中查看」可打开此资料的预览或播放器。");
            return;
        }
        if format.is_some()
            && hit
                .bytes
                .is_some_and(|size| size > jwm_file_core::IMAGE_PREVIEW_BYTE_LIMIT as u64)
        {
            self.document.show_message("图片超过远程预览大小上限。");
            return;
        }
        let epoch = self.preview_epoch.get();
        let cancel = self.begin_preview();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let limit = if format.is_some() {
                jwm_file_core::IMAGE_PREVIEW_BYTE_LIMIT
            } else {
                jwm_file_core::TEXT_PREVIEW_LIMIT
            };
            let result = match glib::future_with_timeout(
                Duration::from_secs(40),
                read_with_passage(&hit.target, limit, format, hit.passage, &cancel),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => {
                    cancel.cancel();
                    Err("远程结果预览超时。".into())
                }
            };
            let Some(state) = weak
                .upgrade()
                .filter(|state| state.preview_epoch.get() == epoch)
            else {
                return;
            };
            state.finish_preview();
            match result {
                Ok((Content::Image(image), _)) => {
                    let texture = gdk::MemoryTexture::new(
                        image.width as i32,
                        image.height as i32,
                        gdk::MemoryFormat::R8g8b8a8,
                        &glib::Bytes::from_owned(image.rgba),
                        image.width as usize * 4,
                    );
                    state.picture.set_paintable(Some(&texture));
                    state.preview.set_visible_child_name("image");
                }
                Ok((Content::Text { document, .. }, passage)) => {
                    state.document.show_document(document);
                    if let Some(passage) = passage {
                        state.document.reveal_passage(passage);
                    }
                }
                Err(error) => state.document.show_message(&error),
            }
        });
    }

    fn reveal(&self) {
        let (Some(hit), Some(source)) = (self.selected.borrow().clone(), self.source.upgrade())
        else {
            return;
        };
        source.reveal_search_hit(hit.root, hit.target);
        if let Some(window) = self.window.upgrade() {
            window.close();
        }
    }
}

pub(in crate::knowledge_ui) async fn scan(
    roots: Vec<RemoteLocation>,
    parent: &gtk::ApplicationWindow,
    request: &Request,
    cancel: &gio::Cancellable,
) -> Result<Outcome, String> {
    scan_with_limit(roots, parent, request, cancel, MAX_HITS, false).await
}

/// Unified filename queries need matching tracked files alongside assets. Keep
/// the original standalone dialog's explicit tracked-only mode unchanged.
pub(in crate::knowledge_ui) async fn scan_inventory_all(
    roots: Vec<RemoteLocation>,
    parent: &gtk::ApplicationWindow,
    request: &Request,
    cancel: &gio::Cancellable,
) -> Result<Outcome, String> {
    scan_with_limit(roots, parent, request, cancel, MAX_ENTRIES, true).await
}

async fn scan_with_limit(
    roots: Vec<RemoteLocation>,
    parent: &gtk::ApplicationWindow,
    request: &Request,
    cancel: &gio::Cancellable,
    hit_limit: usize,
    all_git: bool,
) -> Result<Outcome, String> {
    let mut outcome = Outcome::default();
    let mut roots_seen = HashSet::new();
    let started = Instant::now();
    let needle = fold(&request.query, request.case_sensitive);
    let content_query = content_passage::Query::new(&request.query, request.case_sensitive);
    let mut directories = 0;
    'sources: for root in roots {
        if !roots_seen.insert(root.uri()) {
            continue;
        }
        if cancel.is_cancelled() {
            return Err("已取消远程查询。".into());
        }
        let mut pending = VecDeque::from([(root.clone(), 0usize)]);
        let mut git = None;
        while let Some((directory, depth)) = pending.pop_front() {
            if cancel.is_cancelled() {
                return Err("已取消远程查询。".into());
            }
            if directories >= MAX_DIRECTORIES
                || outcome.observed >= MAX_ENTRIES
                || started.elapsed() >= MAX_SEARCH_TIME
            {
                outcome.truncated = true;
                break 'sources;
            }
            directories += 1;
            let listing = glib::future_with_timeout(
                Duration::from_secs(30),
                remote_ssh::list(&directory.uri(), parent, cancel),
            )
            .await;
            let mut entries = match listing {
                Ok(Ok(entries)) => entries,
                Ok(Err(error)) => {
                    outcome
                        .failures
                        .push(format!("{} · {error}", directory.uri()));
                    continue;
                }
                Err(_) => {
                    cancel.cancel();
                    return Err("远程目录查询超时，请检查连接后重试。".into());
                }
            };
            if let Err(error) = verify_route(&directory, cancel).await {
                outcome
                    .failures
                    .push(format!("{} · {error}", directory.uri()));
                continue;
            }
            let classifier = match git.as_mut() {
                Some(classifier) => classifier,
                None => git.insert(tracked::Classifier::new(&root, cancel).await),
            };
            if entries.iter().any(|entry| entry.name == ".git") {
                classifier.inspect(&directory, cancel).await;
            }
            outcome.git_partial |= classifier.partial;
            entries.sort_by(|left, right| left.name.cmp(&right.name));
            for entry in entries {
                if cancel.is_cancelled() {
                    return Err("已取消远程查询。".into());
                }
                if outcome.observed >= MAX_ENTRIES || started.elapsed() >= MAX_SEARCH_TIME {
                    outcome.truncated = true;
                    break 'sources;
                }
                outcome.observed += 1;
                if entry.name == ".git" {
                    continue;
                }
                let Some(target) = directory
                    .child(&entry.name)
                    .filter(|target| within(&root, target))
                else {
                    continue;
                };
                if entry.kind == RemoteEntryKind::Directory {
                    if !request.tracked_only
                        && !all_git
                        && (entry.name.as_encoded_bytes().starts_with(b".")
                            || SKIP_DIRECTORIES.iter().any(|name| entry.name == *name))
                    {
                        continue;
                    }
                    if depth
                        < if all_git {
                            INVENTORY_MAX_DEPTH
                        } else {
                            MAX_DEPTH
                        }
                    {
                        pending.push_back((target, depth + 1));
                    } else {
                        outcome.truncated = true;
                    }
                    continue;
                }
                if entry.kind != RemoteEntryKind::File {
                    continue;
                }
                let tracked = classifier.contains(&target);
                if (!all_git && tracked != request.tracked_only)
                    || (!tracked && entry.name.as_encoded_bytes().starts_with(b"."))
                {
                    continue;
                }
                let path = target.path();
                if all_git
                    && !tracked
                    && super::super::source_browser::catalog::FileCategory::of_path(path).is_none()
                {
                    continue;
                }
                if !tracked
                    && path
                        .strip_prefix(root.path())
                        .ok()
                        .and_then(Path::parent)
                        .is_some_and(|parent| {
                            parent.components().any(|part| {
                                part.as_os_str().as_encoded_bytes().starts_with(b".")
                                    || SKIP_DIRECTORIES
                                        .iter()
                                        .any(|name| part.as_os_str() == *name)
                            })
                        })
                {
                    continue;
                }
                if !kind_matches(&request.kind, path) {
                    continue;
                }
                let relative = path
                    .strip_prefix(root.path())
                    .unwrap_or(path)
                    .to_string_lossy()
                    .into_owned();
                let name = jwm_file_core::display_native_name(&entry.name);
                if request.mode == Mode::Filename {
                    let haystack = fold(
                        &format!(
                            "{relative}\n{}",
                            jwm_file_core::display_native_name(path.as_os_str())
                        ),
                        request.case_sensitive,
                    );
                    let name_key = fold(&name, request.case_sensitive);
                    let path_needle = needle.trim_start_matches("dir:").replace('\\', "/");
                    if !haystack.contains(&path_needle) {
                        continue;
                    }
                    let rank = if name_key == needle {
                        0
                    } else if name_key.contains(&needle) {
                        1
                    } else {
                        2
                    };
                    outcome.hits.push(Hit {
                        root: root.clone(),
                        target,
                        name,
                        relative,
                        detail: if tracked {
                            "Git 跟踪 · 文件名或路径匹配".into()
                        } else {
                            "文件名或路径匹配".into()
                        },
                        passage: None,
                        modified: entry.modified,
                        bytes: entry.size,
                        git_tracked: tracked,
                        rank,
                    });
                } else {
                    if !is_content_path(path)
                        || entry
                            .size
                            .is_some_and(|bytes| bytes > content_passage::MAX_BYTES as u64)
                    {
                        continue;
                    }
                    if outcome.content_files >= MAX_CONTENT_FILES {
                        outcome.truncated = true;
                        break 'sources;
                    }
                    outcome.content_files += 1;
                    match content_hits(&target, &content_query, cancel).await {
                        Ok(Some(passage)) => outcome.hits.push(Hit {
                            root: root.clone(),
                            target,
                            name,
                            relative,
                            detail: format!("第 {} 行 · {}", passage.line, passage.snippet),
                            rank: passage.rank,
                            passage: Some(passage),
                            modified: entry.modified,
                            bytes: entry.size,
                            git_tracked: tracked,
                        }),
                        Ok(None) => {}
                        Err(error) => outcome.failures.push(format!("{} · {error}", target.uri())),
                    }
                }
            }
        }
    }
    outcome.hits.sort_by(|left, right| {
        left.rank
            .cmp(&right.rank)
            .then_with(|| right.modified.cmp(&left.modified))
            .then_with(|| left.target.uri().cmp(&right.target.uri()))
    });
    if outcome.hits.len() > hit_limit {
        outcome.hits.truncate(hit_limit);
        outcome.truncated = true;
    }
    Ok(outcome)
}

pub(in crate::knowledge_ui) async fn content_hits(
    target: &RemoteLocation,
    query: &content_passage::Query,
    cancel: &gio::Cancellable,
) -> Result<Option<content_passage::Match>, String> {
    let parent = target.parent().ok_or("远程文件没有所在目录。")?;
    verify_route(&parent, cancel).await?;
    let bytes =
        remote_ssh::read_preview(&target.uri(), content_passage::MAX_BYTES + 1, cancel).await?;
    verify_route(&parent, cancel).await?;
    if bytes.len() > content_passage::MAX_BYTES {
        return Ok(None);
    }
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => return Ok(None),
    };
    let result = query.find(&text);
    if cancel.is_cancelled() {
        return Err("已取消正文检索。".into());
    }
    Ok(result)
}

pub(in crate::knowledge_ui) fn fold(text: &str, case_sensitive: bool) -> String {
    if case_sensitive {
        text.to_owned()
    } else {
        text.to_lowercase()
    }
}
pub(in crate::knowledge_ui) fn kind_matches(kind: &str, path: &Path) -> bool {
    if kind == "all" {
        return true;
    }
    let ext = path
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    match kind {
        "document" => matches!(
            ext.as_str(),
            "md" | "markdown" | "txt" | "htm" | "html" | "pdf"
        ),
        "code" => jwm_knowledge::code_workspace::supports_code(path),
        "image" => crate::preview_ui::image_format(path).is_some(),
        "audio" => matches!(
            ext.as_str(),
            "wav" | "mp3" | "flac" | "ogg" | "opus" | "m4a" | "aac"
        ),
        "video" => super::is_media(path) && !kind_matches("audio", path),
        _ => super::super::source_browser::catalog::FileCategory::of_path(path)
            .is_some_and(|category| category.id() == kind),
    }
}
pub(in crate::knowledge_ui) fn is_content_path(path: &Path) -> bool {
    jwm_knowledge::text_workspace::supports_text(path)
        || jwm_knowledge::code_workspace::supports_code(path)
        || path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find<T: IsA<gtk::Widget> + Clone + 'static>(root: &gtk::Widget, name: &str) -> Option<T> {
        let mut pending = vec![root.clone()];
        while let Some(widget) = pending.pop() {
            if widget.widget_name() == name
                && let Ok(typed) = widget.clone().downcast::<T>()
            {
                return Some(typed);
            }
            let mut child = widget.first_child();
            while let Some(widget) = child {
                child = widget.next_sibling();
                pending.push(widget);
            }
        }
        None
    }

    #[test]
    #[ignore = "isolated XDG and GTK display"]
    fn native_empty_remote_search_and_oversized_preview_release_actions() {
        use crate::find_selection_acceptance::assert_filter_busy as assert_busy;
        use std::path::PathBuf;

        gtk::init().unwrap();
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG data"));
        assert!(data.starts_with(std::env::temp_dir()));
        let space = Store::from_environment()
            .unwrap()
            .create_space("Offline search")
            .unwrap();
        let owner = gtk::ApplicationWindow::builder().build();
        let source = super::super::create_session(Weak::new(), &owner, space, owner.upcast_ref());
        owner.set_child(Some(&source.page_widget));
        owner.present();
        let (window, state) = build(&source, owner.upcast_ref());
        window.present();
        wait(|| window.is_mapped(), "remote search mapped");

        // No saved roots. Both the cancelled request and its replacement
        // end locally, irrespective of the desktop's GIO configuration.
        state.scope.set_active_id(Some("all"));
        state.start();
        assert_busy(&state.results, true);
        let first = state.pending.borrow().clone().unwrap();
        state.cancel.emit_clicked();
        assert!(first.is_cancelled());
        assert_busy(&state.results, false);
        assert!(state.submit.is_sensitive());
        state.start();
        wait(
            || state.pending.borrow().is_none(),
            "empty search completed",
        );
        assert_busy(&state.results, false);
        assert!(!state.cancel.is_sensitive());
        assert!(state.document.comparison_text().is_none());

        let root = parse_root("sftp://example.invalid/fixtures").unwrap();
        state.outcome.borrow_mut().hits.push(Hit {
            target: root.child(OsStr::new("large.png")).unwrap(),
            root,
            name: "large.png".into(),
            relative: "large.png".into(),
            detail: String::new(),
            passage: None,
            modified: None,
            rank: 0,
            bytes: Some(jwm_file_core::IMAGE_PREVIEW_BYTE_LIMIT as u64 + 1),
            git_tracked: false,
        });
        state.render();
        let preview = find::<gtk::TextView>(
            state.document.widget().upcast_ref(),
            "jwm-knowledge-remote-search-preview-text",
        )
        .unwrap();
        let buffer = preview.buffer();
        assert!(
            buffer
                .text(&buffer.start_iter(), &buffer.end_iter(), true)
                .contains("上限")
        );
        assert!(state.preview_cancel.borrow().is_none());
        assert!(state.document.comparison_text().is_none());
        assert!(state.open.is_sensitive());
        let row = state.results.selected_row().unwrap();
        let reading = state.begin_preview();
        assert_busy(&state.preview, true);
        state.results.unselect_all();
        assert!(state.results.selected_row().is_none());
        assert!(state.selected.borrow().is_none());
        assert!(!state.open.is_sensitive());
        assert!(reading.is_cancelled());
        assert_busy(&state.preview, false);
        assert!(!state.cancel.is_sensitive());
        assert!(state.title.text().is_empty());
        assert!(state.document.comparison_text().is_none());
        // A delayed signal can still refer to a live but unselected row.
        state.results.emit_by_name::<()>("row-selected", &[&row]);
        assert!(!state.open.is_sensitive());
        state.results.select_row(Some(&row));
        assert!(state.open.is_sensitive());
        let cancelled = state.begin_preview();
        assert_busy(&state.preview, true);
        assert!(state.cancel.is_sensitive());
        state.cancel.emit_clicked();
        assert!(cancelled.is_cancelled());
        assert_busy(&state.preview, false);
        assert!(state.status.text().contains("已取消读取远程预览"));
        assert!(!state.cancel.is_sensitive());
        state.outcome.replace(Outcome::default());
        state.render();
        assert!(state.title.text().is_empty());
        assert!(!state.open.is_sensitive());
        let closing = state.begin_preview();
        owner.destroy();
        wait(
            || closing.is_cancelled(),
            "closing the owner cancels a retained preview",
        );
        assert!(window.transient_for().is_none());
        assert_busy(&state.preview, false);
    }

    fn wait(check: impl Fn() -> bool, message: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let context = glib::MainContext::default();
        loop {
            while context.pending() {
                context.iteration(false);
            }
            if check() {
                return;
            }
            assert!(Instant::now() < deadline, "{message}");
            std::thread::sleep(Duration::from_millis(15));
        }
    }
    #[test]
    fn source_search_terms_and_snippets_keep_unicode_and_types() {
        assert!(kind_matches("document", Path::new("report.HTML")));
        assert!(kind_matches("audio", Path::new("voice.WAV")));
        assert!(!kind_matches("video", Path::new("voice.WAV")));
        assert!(is_content_path(Path::new("run.tsx")));
        assert_eq!(fold("报告 HELLO", false), "报告 hello");
        let line = format!("{} unique {}", "汉字".repeat(90), "长尾".repeat(100));
        let snippet = content_passage::Match::find(&line, "unique", false)
            .unwrap()
            .snippet;
        assert!(snippet.contains("unique"));
        assert!(snippet.chars().count() <= 248);
    }

    #[test]
    #[ignore = "requires the private loopback SFTP fixture and isolated GTK display"]
    fn native_sftp_search_reads_names_and_text_across_root() {
        let root = parse_root(&std::env::var("JWM_KNOWLEDGE_SFTP_FIXTURE").unwrap()).unwrap();
        assert!(
            matches!(&root,RemoteLocation::Sftp{server,path}if server.contains("@127.0.0.1:")&&path.starts_with("/tmp"))
        );
        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.RemoteSearchFixture")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let window = gtk::ApplicationWindow::builder().application(&app).build();
        let cancel = gio::Cancellable::new();
        glib::MainContext::default().block_on(async {
            let request = Request {
                query: "report".into(),
                mode: Mode::Filename,
                case_sensitive: false,
                tracked_only: false,
                kind: "all".into(),
            };
            let outcome = scan(vec![root.clone()], &window, &request, &cancel)
                .await
                .unwrap();
            assert!(outcome.hits.iter().any(|hit| hit.name == "report.md"));
            assert!(outcome.hits.iter().any(|hit| hit.name == "report.html"));
            assert!(!outcome.hits.iter().any(|hit| hit.name == "linked.md"));
            let request = Request {
                query: "Loopback knowledge report".into(),
                mode: Mode::Content,
                case_sensitive: true,
                tracked_only: false,
                kind: "document".into(),
            };
            let outcome = scan(vec![root.clone()], &window, &request, &cancel)
                .await
                .unwrap();
            assert!(outcome.hits.iter().any(|hit| {
                hit.name == "report.md"
                    && hit
                        .passage
                        .as_ref()
                        .is_some_and(|passage| passage.line == 1)
            }));
            assert!(!outcome.hits.iter().any(|hit| hit.name == "linked.md"));
            let request = Request {
                query: "loopback knowledge report".into(),
                mode: Mode::Content,
                case_sensitive: true,
                tracked_only: false,
                kind: "document".into(),
            };
            assert!(
                scan(vec![root], &window, &request, &cancel)
                    .await
                    .unwrap()
                    .hits
                    .is_empty()
            );
        });
        window.close();
    }

    #[test]
    #[ignore = "requires the private loopback SFTP fixture and isolated GTK display"]
    fn native_sftp_search_result_reveals_and_previews_verified_file() {
        let root = parse_root(&std::env::var("JWM_KNOWLEDGE_SFTP_FIXTURE").unwrap()).unwrap();
        assert!(
            matches!(&root, RemoteLocation::Sftp { server, path } if server.contains("@127.0.0.1:") && path.starts_with("/tmp"))
        );
        gtk::init().unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Remote search acceptance").unwrap();
        store.add_remote_source(space, &root.uri()).unwrap();
        let local = std::path::PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.RemoteSearchUiFixture")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        crate::open_window(
            &app,
            &local,
            &local,
            &[],
            &crate::copy_ui::CopyBuffer::default(),
        );
        let main = app.active_window().unwrap();
        gtk::prelude::WidgetExt::activate_action(&main, "win.knowledge", None).unwrap();
        let button =
            find::<gtk::Button>(main.upcast_ref(), "jwm-knowledge-remote-sources").unwrap();
        wait(
            || button.is_mapped() && button.is_sensitive(),
            "remote source button ready",
        );
        button.emit_clicked();
        let remote_window = || {
            gtk::Window::list_toplevels()
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
                .find(|window| {
                    window.widget_name() == "jwm-knowledge-remote-window" && window.is_mapped()
                })
        };
        wait(|| remote_window().is_some(), "remote source window opens");
        let remote = remote_window().unwrap();
        let address =
            find::<gtk::Entry>(remote.upcast_ref(), "jwm-knowledge-remote-address").unwrap();
        address.set_text(&root.uri());
        find::<gtk::Button>(remote.upcast_ref(), "jwm-knowledge-remote-connect")
            .unwrap()
            .emit_clicked();
        let list = find::<gtk::ListBox>(remote.upcast_ref(), "jwm-knowledge-remote-files").unwrap();
        wait(|| list.row_at_index(0).is_some(), "remote directory loaded");
        find::<gtk::Button>(remote.upcast_ref(), "jwm-knowledge-remote-search")
            .unwrap()
            .emit_clicked();
        let search_window = || {
            gtk::Window::list_toplevels()
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
                .find(|window| {
                    window.widget_name() == "jwm-knowledge-remote-search-window"
                        && window.is_mapped()
                })
        };
        wait(|| search_window().is_some(), "remote search window opens");
        let search = search_window().unwrap();
        let query =
            find::<gtk::Entry>(search.upcast_ref(), "jwm-knowledge-remote-search-query").unwrap();
        let scope =
            find::<gtk::ComboBoxText>(search.upcast_ref(), "jwm-knowledge-remote-search-scope")
                .unwrap();
        let mode =
            find::<gtk::ComboBoxText>(search.upcast_ref(), "jwm-knowledge-remote-search-mode")
                .unwrap();
        scope.set_active_id(Some("all"));
        mode.set_active_id(Some("content"));
        query.set_text("Loopback knowledge report");
        find::<gtk::Button>(search.upcast_ref(), "jwm-knowledge-remote-search-submit")
            .unwrap()
            .emit_clicked();
        let results =
            find::<gtk::ListBox>(search.upcast_ref(), "jwm-knowledge-remote-search-results")
                .unwrap();
        let preview = find::<gtk::TextView>(
            search.upcast_ref(),
            "jwm-knowledge-remote-search-preview-text",
        )
        .unwrap();
        wait(
            || results.row_at_index(0).is_some(),
            "saved-source content query returns hit",
        );
        wait(
            || {
                let buffer = preview.buffer();
                buffer
                    .text(&buffer.start_iter(), &buffer.end_iter(), false)
                    .contains("Loopback knowledge report")
            },
            "search hit shows body preview",
        );
        let row = results.row_at_index(0).unwrap();
        results.emit_by_name::<()>("row-activated", &[&row]);
        let filter =
            find::<gtk::Entry>(remote.upcast_ref(), "jwm-knowledge-remote-filter").unwrap();
        let title =
            find::<gtk::Label>(remote.upcast_ref(), "jwm-knowledge-remote-preview-title").unwrap();
        wait(
            || !search.is_visible() && filter.text().is_empty() && title.text() == "report.md",
            "search result reveals exact source file",
        );
        assert!(store.documents(space, None).unwrap().is_empty());
        remote.close();
        main.close();
    }
    #[test]
    #[ignore = "requires the private loopback SFTP fixture and isolated GTK display"]
    fn native_sftp_tracked_search_classifies_and_reveals_exact_working_file() {
        let root = parse_root(&std::env::var("JWM_KNOWLEDGE_SFTP_FIXTURE").unwrap()).unwrap();
        assert!(
            matches!(&root, RemoteLocation::Sftp { server, path } if server.contains("@127.0.0.1:") && path.starts_with("/tmp"))
        );
        gtk::init().unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Remote search acceptance").unwrap();
        store.add_remote_source(space, &root.uri()).unwrap();
        let local = std::path::PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.RemoteSearchUiFixture")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        crate::open_window(
            &app,
            &local,
            &local,
            &[],
            &crate::copy_ui::CopyBuffer::default(),
        );
        let main = app.active_window().unwrap();
        gtk::prelude::WidgetExt::activate_action(&main, "win.knowledge", None).unwrap();
        let button =
            find::<gtk::Button>(main.upcast_ref(), "jwm-knowledge-remote-sources").unwrap();
        wait(
            || button.is_mapped() && button.is_sensitive(),
            "remote source button ready",
        );
        button.emit_clicked();
        let remote_window = || {
            gtk::Window::list_toplevels()
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
                .find(|window| {
                    window.widget_name() == "jwm-knowledge-remote-window" && window.is_mapped()
                })
        };
        wait(|| remote_window().is_some(), "remote source window opens");
        let remote = remote_window().unwrap();
        let address =
            find::<gtk::Entry>(remote.upcast_ref(), "jwm-knowledge-remote-address").unwrap();
        address.set_text(&root.uri());
        find::<gtk::Button>(remote.upcast_ref(), "jwm-knowledge-remote-connect")
            .unwrap()
            .emit_clicked();
        let list = find::<gtk::ListBox>(remote.upcast_ref(), "jwm-knowledge-remote-files").unwrap();
        wait(|| list.row_at_index(0).is_some(), "remote directory loaded");
        find::<gtk::Button>(remote.upcast_ref(), "jwm-knowledge-remote-search")
            .unwrap()
            .emit_clicked();
        let search_window = || {
            gtk::Window::list_toplevels()
                .into_iter()
                .filter_map(|widget| widget.downcast::<gtk::Window>().ok())
                .find(|window| {
                    window.widget_name() == "jwm-knowledge-remote-search-window"
                        && window.is_mapped()
                })
        };
        wait(|| search_window().is_some(), "remote search window opens");
        let search = search_window().unwrap();
        let query =
            find::<gtk::Entry>(search.upcast_ref(), "jwm-knowledge-remote-search-query").unwrap();
        let scope =
            find::<gtk::ComboBoxText>(search.upcast_ref(), "jwm-knowledge-remote-search-scope")
                .unwrap();
        let mode =
            find::<gtk::ComboBoxText>(search.upcast_ref(), "jwm-knowledge-remote-search-mode")
                .unwrap();
        scope.set_active_id(Some("all"));
        mode.set_active_id(Some("content"));
        find::<gtk::CheckButton>(search.upcast_ref(), "jwm-knowledge-remote-search-tracked")
            .unwrap()
            .set_active(true);
        query.set_text("Tracked remote report");
        find::<gtk::Button>(search.upcast_ref(), "jwm-knowledge-remote-search-submit")
            .unwrap()
            .emit_clicked();
        let results =
            find::<gtk::ListBox>(search.upcast_ref(), "jwm-knowledge-remote-search-results")
                .unwrap();
        let preview = find::<gtk::TextView>(
            search.upcast_ref(),
            "jwm-knowledge-remote-search-preview-text",
        )
        .unwrap();
        wait(
            || results.row_at_index(0).is_some(),
            "saved-source content query returns hit",
        );
        wait(
            || {
                let buffer = preview.buffer();
                buffer
                    .text(&buffer.start_iter(), &buffer.end_iter(), false)
                    .contains("Tracked remote report")
            },
            "search hit shows body preview",
        );
        let row = results.row_at_index(0).unwrap();
        results.emit_by_name::<()>("row-activated", &[&row]);
        let filter =
            find::<gtk::Entry>(remote.upcast_ref(), "jwm-knowledge-remote-filter").unwrap();
        let title =
            find::<gtk::Label>(remote.upcast_ref(), "jwm-knowledge-remote-preview-title").unwrap();
        wait(
            || !search.is_visible() && filter.text().is_empty() && title.text() == "tracked.md",
            "search result reveals exact source file",
        );
        assert!(
            find::<gtk::ToggleButton>(remote.upcast_ref(), "jwm-knowledge-remote-tracked-toggle")
                .unwrap()
                .is_active()
        );
        assert!(store.documents(space, None).unwrap().is_empty());
        remote.close();
        main.close();
    }
    #[test]
    #[ignore = "requires private loopback SFTP Git fixture and isolated display"]
    fn native_sftp_git_keeps_generated_assets_and_finds_hidden_nested_tracked_files() {
        let root = parse_root(&std::env::var("JWM_KNOWLEDGE_SFTP_FIXTURE").unwrap()).unwrap();
        assert!(
            matches!(&root, RemoteLocation::Sftp { server,.. } if server.contains("@127.0.0.1:"))
        );
        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.RemoteGitFixture")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let window = gtk::ApplicationWindow::builder().application(&app).build();
        let cancel = gio::Cancellable::new();
        glib::MainContext::default().block_on(async {
            let mut request = Request {
                query: String::new(),
                mode: Mode::Filename,
                case_sensitive: false,
                kind: "all".into(),
                tracked_only: false,
            };
            let assets = scan(vec![root.clone()], &window, &request, &cancel)
                .await
                .unwrap();
            assert!(!assets.git_partial);
            assert!(assets.hits.iter().any(|hit| hit.name == "generated.md"));
            assert!(!assets.hits.iter().any(|hit| hit.name == "tracked.md"));
            request.tracked_only = true;
            let tracked = scan(vec![root.clone()], &window, &request, &cancel)
                .await
                .unwrap();
            assert!(tracked.hits.iter().any(|hit| hit.name == "tracked.md"));
            assert!(tracked.hits.iter().any(|hit| hit.name == ".hidden.md"));
            assert!(
                tracked
                    .hits
                    .iter()
                    .any(|hit| hit.relative == "nested/nested.md")
            );
            assert!(
                tracked
                    .hits
                    .iter()
                    .any(|hit| hit.relative == "worktree/tracked.md")
            );
            assert!(!tracked.hits.iter().any(|hit| hit.name == "generated.md"));
            assert!(!tracked.hits.iter().any(|hit| hit.name == "linked.md"));
        });
        window.close();
    }
}
