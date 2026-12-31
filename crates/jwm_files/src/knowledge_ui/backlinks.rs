//! Contextual references for the currently selected collected source.

use super::{
    QUOTE_TAG, TabId, TabState, View, add_quote_tag, clear_rows, device_release, display_path,
    error_text, list_row,
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_content_ui::results::current_row_index;
use jwm_file_core::Cancellation;
use jwm_knowledge::{
    store::{SpaceId, Store},
    text_index::{Backlink, BacklinkContext, BacklinkPage, TextIndex, TextIndexError},
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

#[derive(Clone, PartialEq, Eq)]
struct Scope {
    tab: TabId,
    space: SpaceId,
    document: String,
}

pub(super) struct Pane {
    open: gtk::Button,
    close: gtk::Button,
    body: gtk::Box,
    summary: gtk::Label,
    list: gtk::ListBox,
    list_scroll: gtk::ScrolledWindow,
    detail_row: gtk::Box,
    detail: gtk::Label,
    jump_source: gtk::Button,
    context: gtk::TextView,
    context_scroll: gtk::ScrolledWindow,
    scope: RefCell<Option<Scope>>,
    hits: RefCell<Vec<Backlink>>,
    selected_path: RefCell<Option<std::path::PathBuf>>,
    epoch: Cell<u64>,
    pending: RefCell<Option<Cancellation>>,
}

impl Pane {
    pub(super) fn new(toolbar: &gtk::Box) -> Self {
        let open = gtk::Button::with_label("查看反向引用");
        open.set_widget_name("jwm-knowledge-backlinks-open");
        open.set_visible(false);
        toolbar.append(&open);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 6);
        body.set_widget_name("jwm-knowledge-backlinks");
        body.add_css_class("jwm-knowledge-backlinks-card");
        body.set_visible(false);
        let heading = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let summary = gtk::Label::builder()
            .hexpand(true)
            .wrap(true)
            .xalign(0.0)
            .build();
        summary.set_widget_name("jwm-knowledge-backlinks-summary");
        heading.append(&summary);
        let close = gtk::Button::from_icon_name("window-close-symbolic");
        close.set_tooltip_text(Some("收起反向引用"));
        heading.append(&close);
        body.append(&heading);

        let list = gtk::ListBox::new();
        list.set_widget_name("jwm-knowledge-backlinks-results");
        list.add_css_class("jwm-knowledge-list");
        list.set_activate_on_single_click(true);
        let list_scroll = gtk::ScrolledWindow::builder()
            .min_content_height(44)
            .max_content_height(110)
            .propagate_natural_height(true)
            .child(&list)
            .visible(false)
            .build();
        body.append(&list_scroll);
        let detail_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        detail_row.set_visible(false);
        let detail = gtk::Label::builder()
            .hexpand(true)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        detail.set_widget_name("jwm-knowledge-backlinks-location");
        detail.set_visible(false);
        let jump_source = gtk::Button::with_label("打开引用来源");
        jump_source.set_widget_name("jwm-knowledge-backlinks-open-source");
        jump_source.set_tooltip_text(Some("在主阅读器中直接打开该引用笔记"));
        jump_source.set_visible(false);
        detail_row.append(&detail);
        detail_row.append(&jump_source);
        body.append(&detail_row);
        let context = gtk::TextView::builder()
            .editable(false)
            .monospace(true)
            .wrap_mode(gtk::WrapMode::WordChar)
            .left_margin(8)
            .right_margin(8)
            .top_margin(6)
            .bottom_margin(6)
            .build();
        context.set_widget_name("jwm-knowledge-backlinks-context");
        context.add_css_class("jwm-knowledge-reader-surface");
        add_quote_tag(&context.buffer());
        let context_scroll = gtk::ScrolledWindow::builder()
            .min_content_height(62)
            .max_content_height(140)
            .propagate_natural_height(true)
            .child(&context)
            .visible(false)
            .build();
        body.append(&context_scroll);
        Self {
            open,
            close,
            body,
            summary,
            list,
            list_scroll,
            detail_row,
            detail,
            jump_source,
            context,
            context_scroll,
            scope: RefCell::default(),
            hits: RefCell::default(),
            selected_path: RefCell::default(),
            epoch: Cell::new(0),
            pending: RefCell::default(),
        }
    }

    pub(super) fn mount(&self, column: &gtk::Box) {
        column.append(&self.body);
    }

    pub(super) fn connect(&self, view: &Rc<View>) {
        let weak = Rc::downgrade(view);
        self.open.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.request_backlinks();
            }
        });
        let weak = Rc::downgrade(view);
        self.close.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.backlinks.close_results();
                view.backlinks.open.grab_focus();
            }
        });
        let weak = Rc::downgrade(view);
        self.list.connect_row_activated(move |list, row| {
            if let Some(view) = weak.upgrade()
                && let Some(index) = current_row_index(list, row)
            {
                view.request_backlink_context(index);
            }
        });
        let weak = Rc::downgrade(view);
        self.jump_source.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade()
                && let Some(path) = view.backlinks.selected_path.borrow().clone()
            {
                view.open_local_path_in_reader(None, path);
            }
        });
    }

    fn set_scope(&self, scope: Option<Scope>) {
        if *self.scope.borrow() != scope {
            self.open.set_visible(scope.is_some());
            self.scope.replace(scope);
            self.close_results();
        }
    }

    pub(super) fn clear(&self) {
        self.set_scope(None);
    }

    pub(super) fn cancel(&self) {
        if let Some(cancel) = self.pending.take() {
            cancel.cancel();
        }
        self.epoch.set(self.epoch.get().wrapping_add(1));
    }

    fn close_results(&self) {
        self.cancel();
        self.clear_results();
        self.summary.set_text("");
        self.body.set_visible(false);
    }

    fn clear_results(&self) {
        self.hits.borrow_mut().clear();
        clear_rows(&self.list);
        self.list_scroll.set_visible(false);
        self.clear_context();
    }

    fn clear_context(&self) {
        self.selected_path.take();
        self.detail_row.set_visible(false);
        self.detail.set_visible(false);
        self.detail.set_tooltip_text(None);
        self.detail.set_text("");
        self.jump_source.set_visible(false);
        self.context.buffer().set_text("");
        self.context_scroll.set_visible(false);
    }

    fn show_results(&self, page: BacklinkPage) {
        let mut status = Vec::new();
        if page.hits.is_empty() {
            status.push("未找到反向引用。".to_owned());
        } else if page.has_more {
            status.push(format!("显示前 {} 条反向引用。", page.hits.len()));
        } else {
            status.push(format!("找到 {} 条反向引用。", page.hits.len()));
        }
        if page.unindexed_roots > 0 {
            status.push(format!("{} 个来源目录尚未建立索引。", page.unindexed_roots));
        }
        if page.unavailable_roots > 0 {
            status.push(format!("{} 个来源目录不可用。", page.unavailable_roots));
        }
        self.summary.set_text(&status.join(" "));
        for hit in &page.hits {
            let caption = format!("{} · {}", hit.title(), display_path(&hit.path()));
            self.list.append(&list_row(&caption));
        }
        self.list_scroll.set_visible(!page.hits.is_empty());
        self.hits.replace(page.hits);
    }

    fn detail(&self, message: &str) {
        self.detail_row.set_visible(true);
        self.detail.set_text(message);
        self.detail.set_tooltip_text(Some(message));
        self.detail.set_visible(true);
    }

    fn show_context(
        &self,
        title: &str,
        path: &str,
        source_path: std::path::PathBuf,
        context: BacklinkContext,
    ) {
        let range = context.selection;
        let Some((before, quote)) = context
            .text
            .get(..range.start)
            .zip(context.text.get(range))
            .filter(|(_, quote)| !quote.is_empty())
        else {
            self.detail("无法定位引用文本。");
            return;
        };
        let first = before.chars().count();
        let (Ok(start), Ok(end)) = (
            i32::try_from(first),
            i32::try_from(first + quote.chars().count()),
        ) else {
            self.detail("无法定位引用文本。");
            return;
        };
        self.selected_path.replace(Some(source_path));
        self.jump_source.set_visible(true);
        self.detail(&format!("{title} · {path} · 第 {} 行", context.line));
        let buffer = self.context.buffer();
        buffer.set_text(&context.text);
        let mut start = buffer.iter_at_offset(start);
        let end = buffer.iter_at_offset(end);
        buffer.apply_tag_by_name(QUOTE_TAG, &start, &end);
        self.context_scroll.set_visible(true);
        self.context
            .scroll_to_iter(&mut start, 0.1, false, 0.0, 0.0);
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl View {
    pub(super) fn set_backlink_scope(&self, state: &TabState) {
        let scope = self
            .displayed
            .get()
            .zip(state.space)
            .zip(state.document.as_deref())
            .filter(|(_, document)| self.document_path(document).is_some())
            .map(|((tab, space), document)| Scope {
                tab,
                space,
                document: document.to_owned(),
            });
        self.backlinks.set_scope(scope);
    }

    fn backlink_scope(&self) -> Option<Scope> {
        let scope = self.backlinks.scope.borrow().clone()?;
        self.current()
            .filter(|state| {
                self.displayed.get() == Some(scope.tab)
                    && state.space == Some(scope.space)
                    && state.document.as_deref() == Some(scope.document.as_str())
            })
            .map(|_| scope)
    }

    fn request_backlinks(self: &Rc<Self>) {
        let Some(scope) = self.backlink_scope() else {
            return;
        };
        let pane = &self.backlinks;
        pane.cancel();
        pane.clear_results();
        pane.body.set_visible(true);
        let catalog = self.catalog.borrow();
        let paths: Vec<_> = catalog
            .roots
            .iter()
            .map(|root| root.path.as_path())
            .collect();
        let hold = match device_release::hold_transfer(&paths) {
            Ok(held) => held,
            Err(message) => {
                pane.summary.set_text(message);
                return;
            }
        };
        drop(catalog);
        pane.summary.set_text("正在查找反向引用…");
        self.run_backlinks(
            scope,
            hold,
            |index, store, scope, cancel| {
                index
                    .backlinks(store, scope.space, &scope.document, cancel)
                    .map_err(index_error)
            },
            |pane, result| match result {
                Ok(page) => pane.show_results(page),
                Err(message) => pane.summary.set_text(&message),
            },
        );
    }

    fn request_backlink_context(self: &Rc<Self>, row: i32) {
        let Some(scope) = self.backlink_scope() else {
            return;
        };
        let pane = &self.backlinks;
        let Some(hit) = pane.hits.borrow().get(row as usize).cloned() else {
            return;
        };
        pane.cancel();
        pane.clear_context();
        let path = hit.path();
        let name = display_path(&path);
        let title = hit.title().to_owned();
        let hold = match device_release::hold_transfer(&[&path]) {
            Ok(held) => held,
            Err(message) => {
                pane.detail(message);
                return;
            }
        };
        pane.detail("正在核对引用笔记…");
        self.run_backlinks(
            scope,
            hold,
            move |index, store, scope, cancel| {
                index
                    .backlink_context(store, scope.space, &scope.document, &hit, cancel)
                    .map_err(index_error)
            },
            move |pane, result| match result {
                Ok(context) => pane.show_context(&title, &name, path, context),
                Err(message) => pane.detail(&message),
            },
        );
    }

    fn run_backlinks<T: Send + 'static>(
        self: &Rc<Self>,
        scope: Scope,
        hold: device_release::TransferGuard,
        work: impl FnOnce(&TextIndex, &Store, &Scope, &Cancellation) -> Result<T, String>
        + Send
        + 'static,
        done: impl FnOnce(&Pane, Result<T, String>) + 'static,
    ) {
        let epoch = self.backlinks.epoch.get();
        let cancel = Cancellation::default();
        self.backlinks.pending.replace(Some(cancel.clone()));
        let view = Rc::downgrade(self);
        let target = scope.clone();
        glib::spawn_future_local(async move {
            let _hold = hold;
            let result = gio::spawn_blocking(move || {
                cancel.check().map_err(error_text)?;
                let store = Store::from_environment().map_err(error_text)?;
                let index = TextIndex::from_environment().map_err(index_error)?;
                work(&index, &store, &target, &cancel)
            })
            .await;
            let Some(view) = view.upgrade().filter(|view| {
                view.backlinks.epoch.get() == epoch
                    && view.backlink_scope().as_ref() == Some(&scope)
            }) else {
                return;
            };
            view.backlinks.pending.take();
            done(
                &view.backlinks,
                result.unwrap_or_else(|_| Err("无法读取反向引用。".into())),
            );
        });
    }
}

fn index_error(error: TextIndexError) -> String {
    match error {
        TextIndexError::HitExpired => "引用已过期，请更新来源索引后重试。".into(),
        TextIndexError::CursorExpired => "反向引用结果已更新，请再次查看。".into(),
        TextIndexError::RootNotAuthorized => "引用笔记不在当前知识空间。".into(),
        TextIndexError::RootUnavailable => "引用笔记的来源目录不可用。".into(),
        TextIndexError::NotIndexed => "引用笔记的来源目录尚未建立索引。".into(),
        error => error_text(error),
    }
}
