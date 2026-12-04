//! Explicit space-local text search and collection from verified index hits.

use super::{Job, Pending, TabState, View, clear_rows, display_path, error_text, scroll};
use crate::device_release;
use gtk4::{self as gtk, prelude::*};
use jwm_knowledge::{
    local_source::LocalSourceError,
    text_index::{TEXT_BODY_INDEX_BYTES, TextHit, TextIndex, TextIndexError, TextSearch},
    text_workspace::{self, TextWorkspaceError},
};
use std::{cell::RefCell, rc::Rc};

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Query {
    draft: String,
    pub(super) submitted: bool,
}

pub(super) struct Pane {
    entry: gtk::Entry,
    submit: gtk::Button,
    display: gtk::Stack,
    results: gtk::ListBox,
    summary: gtk::Label,
    collect: gtk::Button,
    rebuild: gtk::Button,
    index_status: gtk::Label,
    hits: RefCell<Vec<TextHit>>,
}

impl Pane {
    pub(super) fn new(
        document_column: &gtk::Box,
        navigation: &gtk::Box,
        documents: &gtk::ListBox,
    ) -> Self {
        let entry = gtk::Entry::builder()
            .placeholder_text("搜索 Markdown 和文本")
            .hexpand(true)
            .width_chars(10)
            .build();
        entry.set_widget_name("jwm-knowledge-query");
        crate::browser_chrome::accessible_text(&entry, "搜索知识空间中的文本", None);
        let submit = gtk::Button::with_label("搜索");
        submit.set_widget_name("jwm-knowledge-search");
        let form = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        form.add_css_class("linked");
        form.append(&entry);
        form.append(&submit);
        document_column.append(&form);

        let results = gtk::ListBox::new();
        results.set_widget_name("jwm-knowledge-search-results");
        results.set_activate_on_single_click(false);
        let summary = gtk::Label::builder().wrap(true).xalign(0.0).build();
        summary.set_widget_name("jwm-knowledge-search-summary");
        let collect = gtk::Button::with_label("收藏并阅读");
        collect.set_widget_name("jwm-knowledge-search-collect");
        let search_page = gtk::Box::new(gtk::Orientation::Vertical, 6);
        search_page.append(&summary);
        search_page.append(&scroll(&results));
        search_page.append(&collect);
        let display = gtk::Stack::builder()
            .hhomogeneous(false)
            .vhomogeneous(false)
            .vexpand(true)
            .build();
        display.add_named(&scroll(documents), Some("documents"));
        display.add_named(&search_page, Some("results"));
        document_column.append(&display);

        let rebuild = gtk::Button::with_label("更新所选来源索引");
        rebuild.set_widget_name("jwm-knowledge-index-rebuild");
        rebuild.set_tooltip_text(Some("选择一个来源目录，再更新其中 Markdown 和文本的索引"));
        navigation.append(&rebuild);
        let index_status = gtk::Label::builder().wrap(true).xalign(0.0).build();
        index_status.set_widget_name("jwm-knowledge-index-status");
        navigation.append(&index_status);
        Self {
            entry,
            submit,
            display,
            results,
            summary,
            collect,
            rebuild,
            index_status,
            hits: RefCell::default(),
        }
    }

    pub(super) fn connect(&self, view: &Rc<View>) {
        let weak = Rc::downgrade(view);
        self.entry.connect_changed(move |entry| {
            if let Some(view) = weak.upgrade().filter(|view| !view.rebuilding.get())
                && let Some(state) = view.update(|state| {
                    state.query = Query {
                        draft: entry.text().to_string(),
                        submitted: false,
                    };
                })
            {
                let searching = matches!(*view.pending.borrow(), Some(Pending::Search(_)));
                if searching {
                    view.cancel();
                }
                view.search.prepare(&state.query);
                view.sync_controls();
            }
        });
        let weak = Rc::downgrade(view);
        self.entry.connect_activate(move |_| {
            if let Some(view) = weak.upgrade() {
                view.submit_search();
            }
        });
        let weak = Rc::downgrade(view);
        self.submit.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.submit_search();
            }
        });
        let weak = Rc::downgrade(view);
        self.results.connect_row_selected(move |_, _| {
            if let Some(view) = weak.upgrade() {
                view.sync_controls();
            }
        });
        let weak = Rc::downgrade(view);
        self.results.connect_row_activated(move |_, row| {
            if let Some(view) = weak.upgrade() {
                view.collect_search_hit(row.index());
            }
        });
        let weak = Rc::downgrade(view);
        self.collect.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade()
                && let Some(row) = view.search.results.selected_row()
            {
                view.collect_search_hit(row.index());
            }
        });
        let weak = Rc::downgrade(view);
        self.rebuild.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.rebuild_search_index();
            }
        });
    }

    pub(super) fn restore(&self, query: &Query) {
        self.entry.set_text(&query.draft);
        self.index_status.set_text("");
        self.prepare(query);
    }

    pub(super) fn prepare(&self, query: &Query) {
        self.hits.borrow_mut().clear();
        clear_rows(&self.results);
        self.summary.set_tooltip_text(None);
        self.summary.set_text(if query.submitted {
            "正在搜索知识空间…"
        } else {
            ""
        });
        self.display.set_visible_child_name(if query.submitted {
            "results"
        } else {
            "documents"
        });
    }

    pub(super) fn sync_controls(&self, space: bool, selected_root: bool) {
        self.submit
            .set_sensitive(space && !self.entry.text().trim().is_empty());
        self.collect.set_sensitive(
            space
                && self
                    .results
                    .selected_row()
                    .is_some_and(|row| self.hit(row.index()).is_some()),
        );
        self.rebuild.set_sensitive(space && selected_root);
    }

    pub(super) fn clear_index_status(&self) {
        self.index_status.set_text("");
    }

    fn hit(&self, index: i32) -> Option<TextHit> {
        self.hits
            .borrow()
            .get(usize::try_from(index).ok()?)
            .cloned()
    }

    fn publish(&self, search: TextSearch, roots_count: usize) {
        let coverage = format!("每份资料索引前 {} KiB 正文", TEXT_BODY_INDEX_BYTES / 1024);
        let excluded = search.unindexed_roots.len() + search.unavailable_roots.len();
        let mut summary = if excluded == roots_count {
            format!("此空间暂无可搜索的索引。{coverage}。")
        } else if search.has_more {
            format!("已显示前 {} 个命中。{coverage}。", search.hits.len())
        } else if search.hits.is_empty() {
            format!("已索引来源没有命中。{coverage}。")
        } else {
            format!("{} 个命中。{coverage}。", search.hits.len())
        };
        let mut roots = Vec::new();
        for (excluded, reason) in [
            (&search.unindexed_roots, "尚未索引"),
            (&search.unavailable_roots, "暂不可用"),
        ] {
            if !excluded.is_empty() {
                summary.push_str(&format!(" {} 个来源{reason}。", excluded.len()));
                roots.extend(
                    excluded
                        .iter()
                        .map(|root| format!("{reason} · {}", display_path(&root.path))),
                );
            }
        }
        self.summary.set_text(&summary);
        self.summary
            .set_tooltip_text((!roots.is_empty()).then(|| roots.join("\n")).as_deref());
        self.hits.replace(search.hits);
        for hit in self.hits.borrow().iter() {
            self.results.append(&hit_row(hit));
        }
    }
}

impl View {
    fn submit_search(self: &Rc<Self>) {
        if self.pending.borrow().is_some() {
            return;
        }
        let Some(state) =
            self.update(|state| state.query.submitted = !state.query.draft.trim().is_empty())
        else {
            return;
        };
        if state.query.submitted {
            self.search_documents(state);
        }
    }

    pub(super) fn search_documents(self: &Rc<Self>, state: TabState) {
        self.search.prepare(&state.query);
        let Some(space) = state.space else {
            self.search.summary.set_text("先选择一个知识空间。");
            return;
        };
        let roots = self.catalog.borrow().roots.clone();
        if roots.is_empty() {
            self.search.summary.set_text("此空间尚无来源目录。");
            return;
        }
        let roots_count = roots.len();
        let paths = roots
            .iter()
            .map(|root| root.path.as_path())
            .collect::<Vec<_>>();
        let hold = match device_release::hold_transfer(&paths) {
            Ok(held) => held,
            Err(message) => {
                self.search.summary.set_text(message);
                return;
            }
        };
        let query = state.query.clone();
        self.run(
            Job::Search,
            Some(hold),
            move |store, cancel| {
                let index_query = state.query.draft.trim();
                Ok(TextIndex::from_environment().and_then(|index| {
                    index.search_expected_roots(&store, space, &roots, index_query, &cancel)
                }))
            },
            move |view, result| {
                if view
                    .current()
                    .is_some_and(|state| state.query == query && state.space == Some(space))
                {
                    match result {
                        Ok(result) => view.search.publish(result, roots_count),
                        Err(error) => view.search.summary.set_text(&index_error(error)),
                    }
                }
            },
        );
    }

    fn rebuild_search_index(self: &Rc<Self>) {
        if self.pending.borrow().is_some() {
            return;
        }
        let Some(state) = self.current() else { return };
        let (Some(space), Some(path)) = (state.space, state.root.as_ref()) else {
            return;
        };
        let Some(root) = self
            .catalog
            .borrow()
            .roots
            .iter()
            .find(|root| &root.path == path)
            .cloned()
        else {
            return;
        };
        let Some(hold) = self.hold(&root.path) else {
            return;
        };
        self.search.index_status.set_text("正在更新来源索引…");
        if state.query.submitted {
            self.search.prepare(&state.query);
            self.search
                .summary
                .set_text("正在更新索引，完成后会重新搜索。");
        }
        self.run(
            Job::Read,
            Some(hold),
            move |store, cancel| {
                Ok(TextIndex::from_environment()
                    .and_then(|index| index.rebuild(&store, space, &root, &cancel)))
            },
            |view, result| match result {
                Ok(scan) => {
                    view.search.index_status.set_text(&format!(
                        "已索引 {} 项，复用 {} 项，跳过 {} 项。",
                        scan.indexed, scan.reused, scan.skipped,
                    ));
                    if let Some(state) = view.current().filter(|state| state.query.submitted) {
                        view.search_documents(state);
                    }
                }
                Err(error) => {
                    let message = index_error(error);
                    view.search.index_status.set_text(&message);
                    if view.current().is_some_and(|state| state.query.submitted) {
                        view.search
                            .summary
                            .set_text("索引更新失败，可重新搜索上一次已发布的索引。");
                    }
                }
            },
        );
    }

    fn collect_search_hit(self: &Rc<Self>, row: i32) {
        if self.pending.borrow().is_some() {
            return;
        }
        let Some(state) = self.current().filter(|state| state.query.submitted) else {
            return;
        };
        let (Some(space), Some(hit)) = (state.space, self.search.hit(row)) else {
            return;
        };
        let Some(hold) = self.hold(&hit.path()) else {
            return;
        };
        let collection = state.collection;
        let query = state.query.clone();
        self.status.set_text("正在核对索引命中…");
        self.run(
            Job::Write,
            Some(hold),
            move |mut store, cancel| {
                let opened = TextIndex::from_environment()
                    .map_err(TextWorkspaceError::Index)
                    .and_then(|index| {
                        text_workspace::register_indexed_text(
                            &index, &mut store, space, &hit, collection, &cancel,
                        )
                    });
                let open = match opened {
                    Ok(open) => open,
                    Err(error) => return Ok(Err(error)),
                };
                let excerpts = store
                    .excerpts(space, open.document_id())
                    .map_err(error_text)?;
                Ok(Ok((open, excerpts)))
            },
            move |view, result| {
                if !view.current().is_some_and(|state| state.query == query) {
                    view.status.set_text("");
                    return;
                }
                match result {
                    Ok((open, excerpts)) => {
                        let Some(state) = view.update(|state| {
                            if state
                                .root
                                .as_ref()
                                .is_some_and(|root| !open.path().starts_with(root))
                            {
                                state.root = None;
                            }
                            state.document = Some(open.document_id().to_owned());
                            state.pdf_page = None;
                        }) else {
                            return;
                        };
                        view.clear_reader();
                        view.show_excerpts(excerpts);
                        view.display_document(open);
                        view.status.set_text("已收藏并打开原文。");
                        view.refresh(state);
                    }
                    Err(TextWorkspaceError::Index(error)) => {
                        view.status.set_text(&index_error(error))
                    }
                    Err(TextWorkspaceError::Source(LocalSourceError::Changed)) => view
                        .status
                        .set_text(&index_error(TextIndexError::HitExpired)),
                    Err(error) => view.status.set_text(&error_text(error)),
                }
            },
        );
    }
}

fn index_error(error: TextIndexError) -> String {
    match error {
        TextIndexError::HitExpired => "搜索命中已过期，请更新来源索引后重试。".into(),
        TextIndexError::RootNotAuthorized => "来源授权已变更，请刷新知识空间后重试。".into(),
        TextIndexError::RootUnavailable => "来源目录已变化或暂不可用。".into(),
        TextIndexError::NotIndexed => "此来源尚无可用索引，请更新来源索引。".into(),
        TextIndexError::Cancelled => "已取消本次索引操作。".into(),
        TextIndexError::QueryTooLong => format!(
            "搜索词最多 {} 字节。",
            jwm_content_index::SEARCH_QUERY_MAX_BYTES
        ),
        error => error_text(error),
    }
}

fn hit_row(hit: &TextHit) -> gtk::ListBoxRow {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 3);
    body.set_margin_top(5);
    body.set_margin_bottom(5);
    body.set_margin_start(6);
    body.set_margin_end(6);
    let label = |text: &str| {
        gtk::Label::builder()
            .label(text)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build()
    };
    let path = hit.path();
    body.append(&label(hit.title()));
    let detail = label(hit.detail());
    detail.add_css_class("dim-label");
    body.append(&detail);
    let route = label(&display_path(&path));
    route.add_css_class("dim-label");
    body.append(&route);
    gtk::ListBoxRow::builder()
        .child(&body)
        .tooltip_text(display_path(&path))
        .build()
}
