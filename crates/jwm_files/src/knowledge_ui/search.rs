//! Explicit space-local search and collection from verified text and PDF index hits.

mod answers;
#[cfg(test)]
mod answers_tests;
mod index_refresh;
mod live_index;
#[cfg(test)]
mod paint_acceptance;
mod pdf_matches;
mod saved;
mod semantic;
#[cfg(test)]
mod semantic_tests;

use super::{
    Job, Pending, TabState, View, clear_rows, content_passage, display_path, error_text, pdf,
    scroll,
};
use crate::device_release;
use gtk4::{self as gtk, prelude::*};
use jwm_content_index::{QuestionTokenizer, english_question_evidence};
use jwm_content_ui::results::current_row_index;
use jwm_file_core::Cancellation;
use jwm_knowledge::{
    local_source::LocalSourceError,
    pdf_workspace::{self, OpenPdfPage, PdfWorkspaceError},
    semantic_index::{
        HybridRequest, SemanticEvidence, SemanticIndex, SemanticPart, SemanticStatus,
    },
    store::{Excerpt, ExcerptSearchHit, PdfExcerpt, Root, SpaceId},
    text_index::{
        MatchField, PdfCoverage, SavedExcerptPage, TEXT_BODY_INDEX_BYTES, TextHit, TextIndex,
        TextIndexError, TextPageRequest, TextSearchCursor, TextSearchPage,
    },
    text_workspace::{self, OpenText, TextWorkspaceError},
};
use std::{cell::RefCell, ops::Range, rc::Rc, sync::Arc};

#[derive(Clone, Default)]
pub(super) struct Query {
    draft: String,
    pub(super) submitted: bool,
    semantic: bool,
    session: Option<Arc<Session>>,
}

impl PartialEq for Query {
    fn eq(&self, other: &Self) -> bool {
        self.draft == other.draft
            && self.submitted == other.submitted
            && self.semantic == other.semantic
            && match (&self.session, &other.session) {
                (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                (None, None) => true,
                _ => false,
            }
    }
}

#[derive(Clone, Copy)]
enum Direction {
    Previous,
    Next,
}

#[derive(Clone, Copy)]
enum EvidenceAction {
    Answer,
    SelectedAnswer,
    Suggest,
}

#[derive(Clone)]
struct Session {
    space: SpaceId,
    roots: Arc<[Root]>,
    page: Arc<TextSearchPage>,
    /// Starting cursor for each page after the first, up to the displayed page.
    trail: Vec<TextSearchCursor>,
    expired: bool,
    semantic: Option<Arc<SemanticPage>>,
    saved: Option<Arc<SavedExcerptPage>>,
}

struct SemanticPage {
    status: SemanticStatus,
    evidence: Vec<SemanticEvidence>,
}

impl Query {
    pub(super) fn lexical(draft: String) -> Self {
        Self {
            draft,
            submitted: true,
            ..Self::default()
        }
    }

    pub(super) fn draft(&self) -> &str {
        self.draft.trim()
    }

    pub(super) fn clear_saved_metadata_search(&mut self) {
        if jwm_knowledge::text_index::uses_saved_search_metadata(&self.draft) {
            self.session = None;
        }
    }

    pub(super) fn clear_session(&mut self) {
        self.session = None;
    }
}

enum OpenedHit {
    Text(OpenText, Vec<Excerpt>, Option<TextLocation>),
    Pdf(OpenPdfPage, Vec<PdfExcerpt>, Option<TextLocation>),
}

struct TextLocation {
    range: Range<usize>,
    status: &'static str,
}

enum ResultRow<'a> {
    Source(&'a TextHit),
    Excerpt(&'a ExcerptSearchHit),
}

impl Session {
    fn rows(&self) -> impl Iterator<Item = ResultRow<'_>> {
        let hits = &self.page.search.hits;
        let preferred = hits
            .iter()
            .take_while(|hit| hit.ranks_before_saved_excerpts())
            .count();
        let (preferred, body) = hits.split_at(preferred);
        preferred
            .iter()
            .map(ResultRow::Source)
            .chain(
                self.saved
                    .iter()
                    .flat_map(|page| &page.hits)
                    .map(ResultRow::Excerpt),
            )
            .chain(body.iter().map(ResultRow::Source))
    }

    fn evidence(&self, hit: &TextHit) -> Option<&SemanticEvidence> {
        self.semantic.as_ref()?.evidence.iter().find(|evidence| {
            evidence.hit().root() == hit.root()
                && evidence.hit().relative_path() == hit.relative_path()
        })
    }

    fn cursor(&self, direction: Direction) -> Option<TextSearchCursor> {
        if self.expired {
            return None;
        }
        match direction {
            Direction::Next => self.page.next_cursor.clone(),
            Direction::Previous => match self.trail.as_slice() {
                [] => None,
                [second] => Some(second.rewind()),
                [.., previous, _] => Some(previous.clone()),
            },
        }
    }
}

const SEARCH_FACETS: &[(&str, &str, &str)] = &[
    ("笔记", "type:note", "仅搜索 Markdown / 笔记"),
    ("PDF", "type:pdf", "仅搜索 PDF 文档"),
    ("代码", "type:code", "仅搜索源代码文件"),
    ("未读", "status:unread", "仅搜索未读 / 收件箱资料"),
    ("有摘录", "has:annotation", "仅搜索含摘录批注的资料"),
];

pub(super) struct Pane {
    entry: gtk::Entry,
    submit: gtk::Button,
    facet_chips: Vec<(gtk::ToggleButton, &'static str)>,
    syncing_facets: std::cell::Cell<bool>,
    mode_collected: gtk::ToggleButton,
    mode_browse: gtk::ToggleButton,
    display: gtk::Stack,
    results: gtk::ListBox,
    results_scroll: gtk::ScrolledWindow,
    summary: gtk::Label,
    pages: gtk::Box,
    previous: gtk::Button,
    page_label: gtk::Label,
    next: gtk::Button,
    refresh: gtk::Button,
    collect: gtk::Button,
    pdf_matches: gtk::Button,
    answer: gtk::Button,
    answer_options: gtk::MenuButton,
    answer_selected: gtk::Button,
    suggest: gtk::Button,
    saved_next: gtk::Button,
    rebuild: gtk::Button,
    index_status: gtk::Label,
    index_refreshes: index_refresh::RefreshJobs,
    live_index: live_index::Ticker,
    semantic: semantic::Controls,
    session: RefCell<Option<Arc<Session>>>,
}

impl Pane {
    pub(super) fn new(
        document_column: &gtk::Box,
        navigation: &gtk::Box,
        documents: &gtk::ListBox,
        source_browser: &gtk::Box,
    ) -> Self {
        let entry = gtk::Entry::builder()
            .placeholder_text("搜索笔记、PDF、代码和日志")
            .hexpand(true)
            .width_chars(6)
            .build();
        entry.set_widget_name("jwm-knowledge-query");
        crate::browser_chrome::accessible_text(&entry, "搜索知识空间中的资料", None);
        entry.set_tooltip_text(Some(
            "例如 type:code \"playlist-pos\"、tag:retarget type:pdf、collection:\"接触约束\" status:unread",
        ));
        let submit = gtk::Button::with_label("搜索");
        submit.set_widget_name("jwm-knowledge-search");
        let form = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        form.add_css_class("linked");
        form.append(&entry);
        form.append(&submit);
        document_column.append(&form);
        let facet_bar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        facet_bar.set_widget_name("jwm-knowledge-search-facets");
        facet_bar.add_css_class("jwm-knowledge-facet-bar");
        let mut facet_chips = Vec::with_capacity(SEARCH_FACETS.len());
        for &(label, token, tip) in SEARCH_FACETS {
            let chip = gtk::ToggleButton::with_label(label);
            chip.add_css_class("jwm-knowledge-facet-chip");
            chip.set_tooltip_text(Some(&format!("{tip}（{token}）")));
            chip.set_widget_name(&format!("jwm-knowledge-facet-{}", token.replace(':', "-")));
            facet_bar.append(&chip);
            facet_chips.push((chip, token));
        }
        let facet_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .child(&facet_bar)
            .build();
        document_column.append(&facet_scroll);
        let semantic = semantic::Controls::new();
        document_column.append(semantic.widget());

        let mode_bar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        mode_bar.add_css_class("linked");
        mode_bar.add_css_class("jwm-knowledge-mode-bar");
        let mode_collected = gtk::ToggleButton::with_label("已收藏");
        mode_collected.set_widget_name("jwm-knowledge-mode-collected");
        mode_collected.set_hexpand(true);
        let mode_browse = gtk::ToggleButton::with_label("来源文件");
        mode_browse.set_widget_name("jwm-knowledge-mode-browse");
        mode_browse.set_hexpand(true);
        mode_browse.set_group(Some(&mode_collected));
        mode_browse.set_active(true);
        mode_bar.append(&mode_collected);
        mode_bar.append(&mode_browse);
        document_column.append(&mode_bar);

        let results = gtk::ListBox::new();
        results.set_widget_name("jwm-knowledge-search-results");
        results.add_css_class("jwm-knowledge-list");
        results.set_activate_on_single_click(false);
        // The unallocated pane measures this column at the initial divider
        // width. Keep the summary's minimum height independent of width.
        let summary = gtk::Label::builder()
            .single_line_mode(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .xalign(0.0)
            .build();
        summary.set_widget_name("jwm-knowledge-search-summary");
        let results_scroll = scroll(&results);
        let previous = gtk::Button::with_label("上一页");
        previous.set_widget_name("jwm-knowledge-search-previous");
        let page_label = gtk::Label::builder().hexpand(true).build();
        page_label.set_widget_name("jwm-knowledge-search-page");
        let next = gtk::Button::with_label("下一页");
        next.set_widget_name("jwm-knowledge-search-next");
        let refresh = gtk::Button::with_label("刷新结果");
        refresh.set_widget_name("jwm-knowledge-search-refresh");
        let pages = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        pages.append(&previous);
        pages.append(&page_label);
        pages.append(&next);
        pages.append(&refresh);
        pages.set_visible(false);
        let collect = gtk::Button::with_label("收藏并阅读");
        collect.set_widget_name("jwm-knowledge-search-collect");
        let pdf_matches = gtk::Button::with_label("查看匹配页");
        pdf_matches.set_widget_name("jwm-knowledge-search-pdf-matches");
        pdf_matches.set_visible(false);
        let open_actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        collect.set_hexpand(true);
        open_actions.append(&collect);
        open_actions.append(&pdf_matches);
        let answer = gtk::Button::with_label("从资料回答");
        answer.set_widget_name("jwm-knowledge-search-answer");
        let answer_selected = gtk::Button::with_label("仅从所选资料回答");
        answer_selected.set_widget_name("jwm-knowledge-search-answer-selected");
        let answer_popover = gtk::Popover::builder().child(&answer_selected).build();
        let answer_options = gtk::MenuButton::builder()
            .icon_name("pan-down-symbolic")
            .popover(&answer_popover)
            .build();
        answer_options.set_widget_name("jwm-knowledge-search-answer-options");
        crate::browser_chrome::accessible_text(&answer_options, "选择回答来源", None);
        let answer_actions = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        answer_actions.add_css_class("linked");
        answer_actions.append(&answer);
        answer_actions.append(&answer_options);
        let suggest = gtk::Button::with_label("建议标签与摘要");
        suggest.set_widget_name("jwm-knowledge-search-suggest");
        let saved_next = gtk::Button::with_label("更多摘录");
        saved_next.set_widget_name("jwm-knowledge-search-more-excerpts");
        saved_next.set_visible(false);
        let evidence_actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        evidence_actions.append(&answer_actions);
        evidence_actions.append(&suggest);
        let search_page = gtk::Box::new(gtk::Orientation::Vertical, 6);
        search_page.append(&summary);
        search_page.append(&results_scroll);
        search_page.append(&pages);
        search_page.append(&saved_next);
        search_page.append(&open_actions);
        search_page.append(&evidence_actions);
        let display = gtk::Stack::builder()
            .hhomogeneous(false)
            .vhomogeneous(false)
            .vexpand(true)
            .build();
        display.add_named(&scroll(documents), Some("documents"));
        display.add_named(source_browser, Some("browse"));
        display.add_named(&search_page, Some("results"));
        document_column.append(&display);

        let rebuild = gtk::Button::with_label("更新所选来源索引");
        rebuild.set_widget_name("jwm-knowledge-index-rebuild");
        rebuild.set_tooltip_text(Some("选择来源目录，更新其中笔记、PDF、代码和日志的索引"));
        navigation.append(&rebuild);
        let index_status = gtk::Label::builder().wrap(true).xalign(0.0).build();
        index_status.set_widget_name("jwm-knowledge-index-status");
        index_status.add_css_class("dim-label");
        navigation.append(&index_status);
        Self {
            entry,
            submit,
            facet_chips,
            syncing_facets: std::cell::Cell::new(false),
            mode_collected,
            mode_browse,
            display,
            results,
            results_scroll,
            summary,
            pages,
            previous,
            page_label,
            next,
            refresh,
            collect,
            pdf_matches,
            answer,
            answer_options,
            answer_selected,
            suggest,
            saved_next,
            rebuild,
            index_status,
            index_refreshes: index_refresh::RefreshJobs::default(),
            live_index: live_index::Ticker::default(),
            semantic,
            session: RefCell::default(),
        }
    }

    pub(super) fn connect(&self, view: &Rc<View>) {
        self.semantic.connect(view);
        let weak = Rc::downgrade(view);
        self.entry.connect_changed(move |entry| {
            let text = entry.text();
            let has_text = !text.is_empty();
            entry.set_icon_from_icon_name(
                gtk::EntryIconPosition::Secondary,
                has_text.then_some("edit-clear-symbolic"),
            );
            if let Some(view) = weak.upgrade() {
                view.search.sync_facet_chips(&text);
                if !view.rebuilding.get()
                    && let Some(state) = view.update(|state| {
                        state.query.draft = text.to_string();
                        state.query.submitted = false;
                        state.query.session = None;
                    })
                {
                    let searching = matches!(*view.pending.borrow(), Some(Pending::Search(_)));
                    if searching {
                        view.cancel();
                    }
                    view.search.prepare(&state.query);
                    view.resume_source_preview(&state);
                    view.sync_controls();
                }
            }
        });
        for (chip, token) in &self.facet_chips {
            let weak = Rc::downgrade(view);
            let token = *token;
            chip.connect_toggled(move |_| {
                let Some(view) = weak
                    .upgrade()
                    .filter(|view| !view.search.syncing_facets.get())
                else {
                    return;
                };
                let next = toggle_facet_token(&view.search.entry.text(), token);
                view.search.entry.set_text(&next);
                view.search.entry.set_position(-1);
                if !next.trim().is_empty() && view.search.submit.is_sensitive() {
                    view.submit_search();
                }
            });
        }
        self.entry.connect_icon_release(|entry, pos| {
            if pos == gtk::EntryIconPosition::Secondary {
                entry.set_text("");
            }
        });
        let entry_keys = gtk::EventControllerKey::new();
        let entry_weak = self.entry.downgrade();
        entry_keys.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape
                && let Some(entry) = entry_weak.upgrade()
                && !entry.text().is_empty()
            {
                entry.set_text("");
                return gtk::glib::Propagation::Stop;
            }
            gtk::glib::Propagation::Proceed
        });
        self.entry.add_controller(entry_keys);

        let weak = Rc::downgrade(view);
        self.mode_collected.connect_toggled(move |toggle| {
            if toggle.is_active()
                && let Some(view) = weak.upgrade().filter(|view| !view.rebuilding.get())
            {
                view.set_browse_mode(false);
            }
        });
        let weak = Rc::downgrade(view);
        self.mode_browse.connect_toggled(move |toggle| {
            if toggle.is_active()
                && let Some(view) = weak.upgrade().filter(|view| !view.rebuilding.get())
            {
                view.set_browse_mode(true);
            }
        });
        // A result page keeps the underlying browsing choice. Clicking that
        // already-active toggle should still return to its page.
        for (toggle, browse) in [(&self.mode_browse, true), (&self.mode_collected, false)] {
            let weak = Rc::downgrade(view);
            toggle.connect_clicked(move |toggle| {
                if toggle.is_active()
                    && let Some(view) = weak.upgrade()
                    && view.current().is_some_and(|state| state.query.submitted)
                {
                    view.set_browse_mode(browse);
                }
            });
        }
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
        self.refresh.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.submit_search();
            }
        });
        for (button, direction) in [
            (&self.previous, Direction::Previous),
            (&self.next, Direction::Next),
        ] {
            let weak = Rc::downgrade(view);
            button.connect_clicked(move |_| {
                if let Some(view) = weak.upgrade() {
                    view.move_search_page(direction);
                }
            });
        }
        let weak = Rc::downgrade(view);
        self.results.connect_row_selected(move |_, _| {
            if let Some(view) = weak.upgrade() {
                view.sync_controls();
            }
        });
        let weak = Rc::downgrade(view);
        self.results.connect_row_activated(move |list, row| {
            if let Some(view) = weak.upgrade()
                && let Some(index) = current_row_index(list, row)
            {
                view.collect_search_hit(index);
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
        self.pdf_matches.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                pdf_matches::open(&view);
            }
        });
        for (button, action) in [
            (&self.answer, EvidenceAction::Answer),
            (&self.answer_selected, EvidenceAction::SelectedAnswer),
            (&self.suggest, EvidenceAction::Suggest),
        ] {
            let weak = Rc::downgrade(view);
            button.connect_clicked(move |_| {
                if let Some(view) = weak.upgrade() {
                    view.open_evidence_answer(action);
                }
            });
        }
        let weak = Rc::downgrade(view);
        self.saved_next.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.more_saved_excerpts();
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
        self.entry.set_icon_from_icon_name(
            gtk::EntryIconPosition::Secondary,
            (!query.draft.is_empty()).then_some("edit-clear-symbolic"),
        );
        self.sync_facet_chips(&query.draft);
        self.index_status.set_text("");
        self.prepare(query);
    }

    fn sync_facet_chips(&self, query: &str) {
        self.syncing_facets.set(true);
        for (chip, token) in &self.facet_chips {
            chip.set_active(query_has_facet(query, token));
        }
        self.syncing_facets.set(false);
    }

    pub(super) fn is_browse_active(&self) -> bool {
        self.mode_browse.is_active()
    }

    pub(super) fn trigger_answer(&self) {
        if self.answer.is_sensitive() {
            self.answer.emit_clicked();
        } else {
            self.focus_query();
        }
    }

    pub(super) fn set_busy(&self, busy: bool) {
        jwm_content_ui::accessibility::set_busy(&self.results, busy);
    }

    pub(super) fn prepare(&self, query: &Query) {
        self.session.take();
        clear_rows(&self.results);
        self.pages.set_visible(false);
        self.saved_next.set_visible(false);
        self.set_summary(if query.submitted {
            "正在搜索知识空间…"
        } else {
            ""
        });
        let target = if query.submitted {
            "results"
        } else if self.mode_browse.is_active() {
            "browse"
        } else {
            "documents"
        };
        self.display.set_visible_child_name(target);
    }

    pub(super) fn set_browse_active(&self, browse: bool, submitted: bool) {
        if browse {
            self.mode_browse.set_active(true);
        } else {
            self.mode_collected.set_active(true);
        }
        if !submitted {
            self.display
                .set_visible_child_name(if browse { "browse" } else { "documents" });
        }
    }

    pub(super) fn update_counts(&self, collected: usize) {
        self.mode_collected.set_label(&if collected > 0 {
            format!("已收藏 ({collected})")
        } else {
            "已收藏".to_owned()
        });
    }

    pub(super) fn focus_query(&self) {
        self.entry.grab_focus();
        self.entry.select_region(0, -1);
    }

    pub(super) fn set_query_text(&self, text: &str) {
        self.entry.set_text(text);
    }

    pub(super) fn sync_controls(&self, space: bool, has_roots: bool, selected_root: bool) {
        self.mode_collected.set_sensitive(space);
        self.mode_browse.set_sensitive(space);
        for (chip, _) in &self.facet_chips {
            chip.set_sensitive(space);
        }
        self.submit
            .set_sensitive(space && !self.entry.text().trim().is_empty());
        let selected = self.results.selected_row();
        let source = selected.as_ref().and_then(|row| self.hit(row.index()));
        let excerpt = selected
            .as_ref()
            .and_then(|row| self.saved_hit(row.index()));
        self.collect.set_label(if excerpt.is_some() {
            "打开摘录原文"
        } else {
            "收藏并阅读"
        });
        self.collect
            .set_sensitive(space && (source.is_some() || excerpt.is_some()));
        let pdf_has_text = source.as_ref().is_some_and(|hit| {
            matches!(hit.pdf_coverage(), Some(PdfCoverage::Extracted { text_pages, .. }) if text_pages > 0)
        });
        self.pdf_matches.set_visible(pdf_has_text);
        self.pdf_matches.set_sensitive(space && pdf_has_text);
        self.rebuild.set_label(if selected_root {
            "更新所选来源索引"
        } else {
            "更新全部来源索引"
        });
        self.rebuild
            .set_sensitive(space && has_roots && self.index_refreshes.idle());
        let session = self.session.borrow();
        let available = session
            .as_ref()
            .is_some_and(|session| !session.expired && !session.page.search.hits.is_empty());
        let has_question = jwm_knowledge::text_index::search_text(&self.entry.text())
            .is_ok_and(|text| !text.trim().is_empty());
        self.answer
            .set_sensitive(space && available && has_question);
        self.answer_options
            .set_sensitive(space && available && has_question && source.is_some());
        self.suggest
            .set_sensitive(space && available && source.is_some());
        self.saved_next.set_sensitive(space);
        self.previous.set_sensitive(
            space
                && session
                    .as_ref()
                    .is_some_and(|session| !session.expired && !session.trail.is_empty()),
        );
        self.next.set_sensitive(
            space
                && session
                    .as_ref()
                    .is_some_and(|session| !session.expired && session.page.next_cursor.is_some()),
        );
        self.refresh
            .set_sensitive(space && session.as_ref().is_some_and(|session| session.expired));
    }

    pub(super) fn index_idle(&self) -> bool {
        self.index_refreshes.idle()
    }

    pub(super) fn reset_index_attempt(&self) {
        self.index_refreshes.reset_attempt();
    }

    pub(super) fn clear_index_status(&self) {
        self.index_status.set_text("");
    }

    pub(super) fn sync_semantic_scope(&self, query: &Query, scope: Option<SpaceId>) {
        self.semantic.sync(query.semantic, scope);
    }

    pub(super) fn cancel_semantic_build(&self) {
        self.semantic.cancel();
    }

    fn set_summary(&self, message: &str) {
        self.summary.set_text(message);
        self.summary
            .set_tooltip_text((!message.is_empty()).then_some(message));
    }

    fn hit(&self, index: i32) -> Option<TextHit> {
        let session = self.session.borrow();
        let row = session
            .as_ref()
            .filter(|session| !session.expired)?
            .rows()
            .nth(usize::try_from(index).ok()?)?;
        match row {
            ResultRow::Source(hit) => Some(hit.clone()),
            ResultRow::Excerpt(_) => None,
        }
    }

    fn saved_hit(&self, index: i32) -> Option<String> {
        let session = self.session.borrow();
        let row = session
            .as_ref()
            .filter(|session| !session.expired)?
            .rows()
            .nth(usize::try_from(index).ok()?)?;
        match row {
            ResultRow::Excerpt(hit) => Some(hit.excerpt_id.clone()),
            ResultRow::Source(_) => None,
        }
    }

    fn publish(&self, session: &Arc<Session>) {
        let different_page = self.session.borrow().as_ref().is_none_or(|shown| {
            !Arc::ptr_eq(&shown.page, &session.page)
                || match (&shown.saved, &session.saved) {
                    (Some(shown), Some(next)) => !Arc::ptr_eq(shown, next),
                    (None, None) => false,
                    _ => true,
                }
        });
        self.session.replace(Some(session.clone()));
        let search = &session.page.search;
        if different_page {
            clear_rows(&self.results);
            for row in session.rows() {
                let row = match row {
                    ResultRow::Source(hit) => hit_row(hit, session.evidence(hit)),
                    ResultRow::Excerpt(hit) => saved::row(hit),
                };
                self.results.append(&row);
            }
            let adjustment = self.results_scroll.vadjustment();
            adjustment.set_value(adjustment.lower());
        }
        self.display.set_visible_child_name("results");
        self.pages.set_visible(
            session.expired || !session.trail.is_empty() || session.page.next_cursor.is_some(),
        );
        self.page_label
            .set_text(&format!("第 {} 页", session.trail.len() + 1));
        self.refresh.set_visible(session.expired);
        self.saved_next.set_visible(
            !session.expired
                && session
                    .saved
                    .as_ref()
                    .is_some_and(|page| page.next.is_some()),
        );

        if session.expired {
            self.set_summary("搜索结果已过期，请刷新后继续浏览。");
            return;
        }
        let coverage = format!(
            "文本索引前 {} KiB 正文。PDF 覆盖范围随结果显示",
            TEXT_BODY_INDEX_BYTES / 1024
        );
        let excluded = search.unindexed_roots.len() + search.unavailable_roots.len();
        let mut summary = if session.roots.is_empty() {
            "此空间尚无来源目录。".into()
        } else if excluded == session.roots.len() {
            format!("此空间暂无可搜索的索引。{coverage}。")
        } else if search.has_more || !session.trail.is_empty() {
            format!("本页 {} 个命中。{coverage}。", search.hits.len())
        } else if search.hits.is_empty() {
            if session
                .saved
                .as_ref()
                .is_some_and(|page| !page.hits.is_empty() || page.next.is_some())
            {
                format!("已索引来源没有命中。{coverage}。")
            } else {
                format!("没有命中。到「来源文件」打开原文。{coverage}。")
            }
        } else {
            format!("{} 个命中。{coverage}。", search.hits.len())
        };
        if let Some(saved) = &session.saved {
            if !saved.hits.is_empty() {
                summary = format!("{} 条摘录命中。{summary}", saved.hits.len());
            }
            if saved.skipped_oversized != 0 {
                summary.push_str(&format!(" {} 条过长摘录未搜索。", saved.skipped_oversized));
            }
        }
        if let Some(semantic) = &session.semantic {
            let note = match &semantic.status {
                SemanticStatus::Ready(coverage) => {
                    let partial = if coverage.partial {
                        "，覆盖部分资料"
                    } else {
                        ""
                    };
                    format!(
                        "混合检索 · {} · {} 份资料 / {} 个片段{partial}。",
                        coverage.model, coverage.embedded_documents, coverage.chunks
                    )
                }
                SemanticStatus::Retained { model } => {
                    format!("混合检索 · {model} · 已核对未变更的片段。语义索引待刷新。")
                }
                SemanticStatus::NeedsIndex => "语义索引待构建或刷新。已显示词法结果。".into(),
                SemanticStatus::Unavailable => "本机嵌入模型暂不可用。已显示词法结果。".into(),
                SemanticStatus::FilteredLexical => "已按词法条件列出资料。".into(),
                SemanticStatus::Disabled => String::new(),
            };
            if !note.is_empty() {
                summary = format!("{note} {summary}");
            }
        }
        let mut roots = Vec::new();
        for (excluded, reason) in [
            (&search.unindexed_roots, "尚未索引"),
            (&search.unavailable_roots, "暂不可用"),
            (&search.unindexed_tag_roots, "标签待更新索引"),
            (&search.unranked_roots, "排序待更新索引"),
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
        self.set_summary(&summary);
        if !roots.is_empty() {
            self.summary
                .set_tooltip_text(Some(&format!("{summary}\n{}", roots.join("\n"))));
        }
    }
}

impl View {
    fn open_evidence_answer(self: &Rc<Self>, action: EvidenceAction) {
        if self.pending.borrow().is_some() {
            return;
        }
        let Some(state) = self.current() else { return };
        let Some(session) = state.query.session.filter(|session| {
            state.space == Some(session.space)
                && !session.expired
                && !session.page.search.hits.is_empty()
        }) else {
            return;
        };
        let request = match action {
            EvidenceAction::Answer => answers::Request::Answer(None),
            EvidenceAction::SelectedAnswer | EvidenceAction::Suggest => {
                let Some(hit) = self
                    .search
                    .results
                    .selected_row()
                    .and_then(|row| self.search.hit(row.index()))
                else {
                    return;
                };
                if matches!(action, EvidenceAction::SelectedAnswer) {
                    self.search.answer_options.popdown();
                    answers::Request::Answer(Some(Box::new(hit)))
                } else {
                    answers::Request::Suggest(Box::new(hit))
                }
            }
        };
        if let Ok(question) = jwm_knowledge::text_index::search_text(&state.query.draft) {
            answers::open(self, session, question.trim().to_owned(), request);
        }
    }

    fn set_semantic_search(self: &Rc<Self>, active: bool) {
        let Some(current) = self.current() else {
            return;
        };
        let searching = matches!(*self.pending.borrow(), Some(Pending::Search(_)));
        if self.pending.borrow().is_some() && !searching {
            self.search
                .sync_semantic_scope(&current.query, current.space);
            return;
        }
        if searching {
            self.cancel();
        }
        if let Some(state) = self.update(|state| {
            state.query.semantic = active;
            state.query.session = None;
        }) {
            self.search.sync_semantic_scope(&state.query, state.space);
            if state.query.submitted {
                self.search_documents(state);
            } else {
                self.search.prepare(&state.query);
                self.sync_controls();
            }
        }
    }

    fn semantic_index_ready(self: &Rc<Self>, space: SpaceId, roots: &[Root]) {
        if self.pending.borrow().is_none()
            && self.catalog.borrow().roots.as_slice() == roots
            && self.current().is_some_and(|state| {
                state.space == Some(space) && state.query.semantic && state.query.submitted
            })
        {
            self.submit_search();
        }
    }

    pub(super) fn submit_search(self: &Rc<Self>) {
        if self.pending.borrow().is_some() {
            return;
        }
        let mut refresh_roots = false;
        let Some(state) = self.update(|state| {
            refresh_roots = state
                .query
                .session
                .take()
                .is_some_and(|session| session.expired);
            state.query.submitted = !state.query.draft.trim().is_empty();
        }) else {
            return;
        };
        if state.query.submitted {
            if refresh_roots {
                self.refresh(state);
            } else {
                self.search_documents(state);
            }
        }
    }

    pub(super) fn search_documents(self: &Rc<Self>, state: TabState) {
        self.leave_source_preview(&state);
        let Some(space) = state.space else {
            self.search.prepare(&state.query);
            self.search.set_summary("先选择一个知识空间。");
            return;
        };
        let roots: Arc<[Root]> = self.catalog.borrow().roots.clone().into();
        if let Some(session) = state
            .query
            .session
            .as_ref()
            .filter(|session| session.space == space)
        {
            if session.roots != roots && !session.expired {
                self.expire_search_page(session);
            } else {
                self.search.publish(session);
                self.sync_controls();
            }
            return;
        }
        self.search.prepare(&state.query);
        self.request_search_page(space, roots, state.query, None);
    }

    fn move_search_page(self: &Rc<Self>, direction: Direction) {
        if self.pending.borrow().is_some() {
            return;
        }
        let Some(state) = self.current().filter(|state| state.query.submitted) else {
            return;
        };
        let Some(session) = state
            .query
            .session
            .as_ref()
            .filter(|session| state.space == Some(session.space))
        else {
            return;
        };
        let Some(cursor) = session.cursor(direction) else {
            return;
        };
        self.request_search_page(
            session.space,
            session.roots.clone(),
            state.query,
            Some((direction, cursor)),
        );
    }

    fn more_saved_excerpts(self: &Rc<Self>) {
        if self.pending.borrow().is_some() {
            return;
        }
        let Some(state) = self.current() else {
            return;
        };
        let Some(session) = state
            .query
            .session
            .clone()
            .filter(|session| !session.expired)
        else {
            return;
        };
        let Some(cursor) = session.saved.as_ref().and_then(|page| page.next.clone()) else {
            return;
        };
        let query = state.query;
        let submitted = query.draft.trim().to_owned();
        let space = session.space;
        self.run(
            Job::Search,
            None,
            move |store, cancel| {
                Ok(jwm_knowledge::text_index::search_saved_excerpts(
                    &store,
                    space,
                    &submitted,
                    Some(&cursor),
                    saved::PAGE_SIZE,
                    &cancel,
                ))
            },
            move |view, result| {
                if !view.current().is_some_and(|state| state.query == query) {
                    return;
                }
                match result {
                    Ok(page) => {
                        let mut updated = (*session).clone();
                        updated.saved = page.map(Arc::new);
                        view.show_search_page(Arc::new(updated));
                    }
                    Err(TextIndexError::CursorExpired) => view.expire_search_page(&session),
                    Err(error) => view.search.set_summary(&index_error(error)),
                }
            },
        );
    }

    fn request_search_page(
        self: &Rc<Self>,
        space: SpaceId,
        roots: Arc<[Root]>,
        query: Query,
        movement: Option<(Direction, TextSearchCursor)>,
    ) {
        let paths = roots
            .iter()
            .map(|root| root.path.as_path())
            .collect::<Vec<_>>();
        let hold = match device_release::hold_transfer(&paths) {
            Ok(held) => held,
            Err(message) => {
                self.search.set_summary(message);
                return;
            }
        };
        if movement.is_some() {
            self.search.set_summary("正在加载搜索结果…");
        }
        let submitted = query.draft.trim().to_owned();
        let hybrid = query.semantic && movement.is_none();
        let include_saved = movement.is_none();
        let held_saved_revision = query
            .session
            .as_ref()
            .and_then(|session| session.saved.as_ref())
            .map(|page| page.revision);
        let cursor = movement.as_ref().map(|(_, cursor)| cursor.clone());
        let held_roots = roots.clone();
        self.run(
            Job::Search,
            Some(hold),
            move |store, cancel| {
                Ok(TextIndex::from_environment().and_then(|index| {
                    let limit = jwm_content_index::SEARCH_RESULT_LIMIT;
                    let saved = if include_saved {
                        jwm_knowledge::text_index::search_saved_excerpts(
                            &store,
                            space,
                            &submitted,
                            None,
                            saved::PAGE_SIZE,
                            &cancel,
                        )?
                        .map(Arc::new)
                    } else {
                        None
                    };
                    let saved_revision = saved
                        .as_ref()
                        .map(|page| page.revision)
                        .or(held_saved_revision);
                    let check_saved_revision = || {
                        if let Some(revision) = saved_revision
                            && store.search_metadata_revision(space)? != revision
                        {
                            return Err(TextIndexError::CursorExpired);
                        }
                        Ok(())
                    };
                    if hybrid {
                        let mut provider = semantic::provider();
                        let result = SemanticIndex::new(&index).search(
                            &store,
                            space,
                            HybridRequest {
                                query: &submitted,
                                roots: &held_roots,
                                limit,
                                provider: Some(&mut provider),
                            },
                            &cancel,
                        )?;
                        let info = SemanticPage {
                            status: result.status,
                            evidence: result.evidence,
                        };
                        check_saved_revision()?;
                        return Ok((result.page, Some(Arc::new(info)), saved));
                    }
                    let page = index.search_page_expected_roots(
                        &store,
                        space,
                        &held_roots,
                        TextPageRequest {
                            query: &submitted,
                            cursor: cursor.as_ref(),
                            limit,
                        },
                        &cancel,
                    )?;
                    check_saved_revision()?;
                    Ok((page, None, saved))
                }))
            },
            move |view, result| {
                if !view
                    .current()
                    .is_some_and(|state| state.query == query && state.space == Some(space))
                {
                    return;
                }
                match result {
                    Ok((page, semantic, saved)) => {
                        let page = Arc::new(page);
                        let session = if let Some((direction, cursor)) = movement {
                            let Some(existing) = query.session else {
                                return;
                            };
                            let mut session = (*existing).clone();
                            match direction {
                                Direction::Previous => {
                                    session.trail.pop();
                                }
                                Direction::Next => session.trail.push(cursor),
                            }
                            session.page = page;
                            session
                        } else {
                            Session {
                                space,
                                roots,
                                page,
                                trail: Vec::new(),
                                expired: false,
                                semantic,
                                saved,
                            }
                        };
                        view.show_search_page(Arc::new(session));
                    }
                    Err(TextIndexError::CursorExpired | TextIndexError::RootNotAuthorized)
                        if movement.is_some() =>
                    {
                        if let Some(session) = &query.session {
                            view.expire_search_page(session);
                        }
                    }
                    Err(error) => view.search.set_summary(&index_error(error)),
                }
            },
        );
    }

    fn show_search_page(&self, session: Arc<Session>) {
        if self
            .update(|state| state.query.session = Some(session.clone()))
            .is_some()
        {
            self.search.publish(&session);
            self.sync_controls();
        }
    }

    fn expire_search_page(&self, session: &Arc<Session>) {
        let mut expired = (**session).clone();
        expired.expired = true;
        self.show_search_page(Arc::new(expired));
    }

    pub(in crate::knowledge_ui) fn publish_live_index_changes(&self) {
        if self.pending.borrow().is_some() {
            return;
        }
        let changed = self.search.live_index.take_changes();
        let session = self.current().and_then(|state| {
            state
                .query
                .session
                .filter(|session| state.space == Some(session.space))
        });
        if !changed.is_empty()
            && let Some(session) = session
            && !session.expired
            && changed.iter().any(|root| session.roots.contains(root))
        {
            self.expire_search_page(&session);
        }
    }

    fn collect_search_hit(self: &Rc<Self>, row: i32) {
        self.collect_search_page(row, None);
    }

    fn collect_search_page(self: &Rc<Self>, row: i32, requested_page: Option<u32>) {
        if self.pending.borrow().is_some() {
            return;
        }
        let Some(state) = self.current().filter(|state| state.query.submitted) else {
            return;
        };
        if let Some(excerpt) = self.search.saved_hit(row) {
            self.open_incoming_excerpt(excerpt);
            return;
        }
        let (Some(space), Some(hit)) = (state.space, self.search.hit(row)) else {
            return;
        };
        let Some(hold) = self.hold(&hit.path()) else {
            return;
        };
        let evidence = self
            .search
            .session
            .borrow()
            .as_ref()
            .and_then(|session| session.evidence(&hit))
            .cloned();
        let collection = state.collection;
        let query = state.query.clone();
        let literal_query = query.draft.trim().to_owned();
        let body_match = hit.match_fields().contains(MatchField::Body);
        self.status.set_text("正在核对索引命中…");
        self.run(
            Job::Write,
            Some(hold),
            move |mut store, cancel| {
                Ok((|| -> Result<OpenedHit, String> {
                    let index = TextIndex::from_environment().map_err(index_error)?;
                    let passage = evidence
                        .as_ref()
                        .map(|evidence| {
                            let text = SemanticIndex::new(&index)
                                .read_evidence(&store, space, evidence, &cancel)?;
                            Ok((evidence.part().clone(), text))
                        })
                        .transpose()
                        .map_err(index_error)?;
                    let lexical =
                        body_match.then_some((literal_query.as_str(), hit.question_tokenizer()));
                    let required =
                        jwm_knowledge::text_index::search_required_phrases(&literal_query)
                            .map_err(index_error)?
                            .unwrap_or_default();
                    if hit.kind() == jwm_content_index::Kind::Pdf {
                        let semantic_page = passage.as_ref().and_then(|(part, _)| part.page());
                        let preferred =
                            requested_page.or(semantic_page.filter(|_| required.is_empty()));
                        let number = match preferred {
                            Some(number) => number,
                            None => index
                                .matching_pdf_page(&store, space, &hit, &literal_query, &cancel)
                                .map_err(index_error)?
                                .or(semantic_page)
                                .unwrap_or(1),
                        };
                        let document = pdf_workspace::register_indexed_pdf(
                            &index, &mut store, space, &hit, collection, &cancel,
                        )
                        .map_err(|error| match error {
                            PdfWorkspaceError::Index(error) => index_error(error),
                            error => pdf::error(error),
                        })?;
                        let page = pdf_workspace::read_page(
                            &mut store,
                            &document,
                            number,
                            pdf::RENDER_DIMENSION,
                            &cancel,
                        )
                        .map_err(pdf::error)?;
                        let excerpts = store
                            .pdf_excerpts(space, document.document_id())
                            .map_err(error_text)?;
                        let location = result_location(
                            page.text(),
                            Some(number),
                            passage.as_ref(),
                            &required,
                            lexical,
                            &cancel,
                        )
                        .map_err(index_error)?;
                        Ok(OpenedHit::Pdf(page, excerpts, location))
                    } else {
                        let document = text_workspace::register_indexed_text(
                            &index, &mut store, space, &hit, collection, &cancel,
                        )
                        .map_err(|error| match error {
                            TextWorkspaceError::Index(error) => index_error(error),
                            TextWorkspaceError::Source(LocalSourceError::Changed) => {
                                index_error(TextIndexError::HitExpired)
                            }
                            error => error_text(error),
                        })?;
                        let excerpts = store
                            .excerpts(space, document.document_id())
                            .map_err(error_text)?;
                        let location = result_location(
                            document.text(),
                            None,
                            passage.as_ref(),
                            &required,
                            lexical,
                            &cancel,
                        )
                        .map_err(index_error)?;
                        Ok(OpenedHit::Text(document, excerpts, location))
                    }
                })())
            },
            move |view, result| {
                if !view.current().is_some_and(|state| state.query == query) {
                    view.status.set_text("");
                    return;
                }
                match result {
                    Ok(open) => {
                        let (path, id, pdf_page) = match &open {
                            OpenedHit::Text(document, _, _) => {
                                (document.path(), document.document_id(), None)
                            }
                            OpenedHit::Pdf(page, _, _) => (
                                page.document().path(),
                                page.document().document_id(),
                                Some(page.page_number()),
                            ),
                        };
                        let Some(state) = view.update(|state| {
                            if state
                                .root
                                .as_ref()
                                .is_some_and(|root| !path.starts_with(root))
                            {
                                state.root = None;
                            }
                            state.document = Some(id.to_owned());
                            state.pdf_page = pdf_page;
                        }) else {
                            return;
                        };
                        view.clear_reader();
                        view.layout.set_document(true);
                        view.layout.show_reader(true);
                        let location = match open {
                            OpenedHit::Text(document, excerpts, location) => {
                                view.show_excerpts(excerpts);
                                view.display_document(document);
                                if let Some((source, location)) =
                                    view.open.borrow().as_ref().zip(location)
                                {
                                    view.highlight(
                                        source.text(),
                                        location.range.into(),
                                        location.status,
                                    );
                                    Some(location.status)
                                } else {
                                    None
                                }
                            }
                            OpenedHit::Pdf(page, excerpts, location) => {
                                view.show_pdf_excerpts(excerpts);
                                view.display_pdf_page(page);
                                location.and_then(|location| {
                                    view.highlight_pdf_evidence(location.range)
                                        .then_some(location.status)
                                })
                            }
                        };
                        view.status
                            .set_text(location.unwrap_or("已收藏并打开原文。"));
                        view.refresh(state);
                    }
                    Err(error) => view.status.set_text(&error),
                }
            },
        );
    }
}

fn lexical_body_range(
    text: &str,
    query: &str,
    tokenizer: Option<QuestionTokenizer>,
    cancel: &Cancellation,
) -> Result<Option<Range<usize>>, TextIndexError> {
    let prefix = &text[..text.floor_char_boundary(TEXT_BODY_INDEX_BYTES)];
    if let Some(terms) = jwm_knowledge::text_index::search_question_terms(query)? {
        return if tokenizer == Some(QuestionTokenizer::EnglishPorter) {
            closest_english_question_match(prefix, &terms, cancel)
        } else {
            Ok(closest_question_match(prefix, &terms))
        };
    }
    let query = jwm_knowledge::text_index::search_text(query)?;
    let terms = jwm_content_index::research_terms(&query);
    if terms.is_empty() {
        return Ok(None);
    }
    let folded = prefix.to_lowercase();
    let phrase = terms.join(" ");
    let range = std::iter::once(&phrase).chain(&terms).find_map(|term| {
        let start = folded.find(term)?;
        Some(start..start + term.len())
    });
    Ok(range.and_then(|range| content_passage::raw_range(prefix, range)))
}

fn closest_question_match(text: &str, terms: &[String]) -> Option<Range<usize>> {
    let mut best = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let folded = line.to_lowercase();
        if let Some(matched) = content_passage::question_line(&folded, terms, |_| {}) {
            let score = matched.score();
            if best.as_ref().is_none_or(|(previous, _)| score > *previous)
                && let Some(range) =
                    content_passage::raw_range(line, matched.range_with_context(2 * score.1))
            {
                best = Some((score, offset + range.start..offset + range.end));
            }
        }
        offset += line.len();
    }
    best.map(|(_, range)| range)
}

fn closest_english_question_match(
    text: &str,
    terms: &[String],
    cancel: &Cancellation,
) -> Result<Option<Range<usize>>, TextIndexError> {
    let matches = english_question_evidence(text, terms, cancel);
    cancel.check().map_err(|_| TextIndexError::Cancelled)?;
    let matches = matches?;
    let mut pending = matches.as_slice();
    let mut end = 0;
    let mut best = None;
    let mut covered = vec![false; terms.len()];
    for line in text.split_inclusive('\n') {
        if pending.is_empty() {
            break;
        }
        end += line.len();
        let count = pending.partition_point(|item| item.range.start < end);
        let line_matches = &pending[..count];
        pending = &pending[count..];
        let Some(first) = line_matches.first() else {
            continue;
        };
        covered.fill(false);
        let mut span = first.range.clone();
        let mut strongest = first.range.clone();
        for item in line_matches {
            if covered[item.term] {
                continue;
            }
            covered[item.term] = true;
            span.end = item.range.end;
            if item.range.len() > strongest.len() {
                strongest = item.range.clone();
            }
        }
        let score = (
            covered.iter().filter(|matched| **matched).count(),
            strongest.len(),
        );
        if best.as_ref().is_none_or(|(previous, _)| score > *previous) {
            let range = if span.len() <= 2 * score.1 {
                span
            } else {
                strongest
            };
            best = Some((score, range));
        }
    }
    cancel.check().map_err(|_| TextIndexError::Cancelled)?;
    Ok(best.map(|(_, range)| range))
}

fn result_location(
    text: &str,
    page: Option<u32>,
    passage: Option<&(SemanticPart, String)>,
    required: &[String],
    lexical: Option<(&str, Option<QuestionTokenizer>)>,
    cancel: &Cancellation,
) -> Result<Option<TextLocation>, TextIndexError> {
    if !required.is_empty() {
        let prefix = &text[..text.floor_char_boundary(TEXT_BODY_INDEX_BYTES)];
        let folded = prefix.to_lowercase();
        if let Some(range) = required.iter().find_map(|phrase| {
            let start = folded.find(phrase)?;
            content_passage::raw_range(prefix, start..start + phrase.len())
        }) {
            return Ok(Some(TextLocation {
                range,
                status: "已定位核对后的引号短语。",
            }));
        }
    }
    if let Some(range) = passage_range(text, page, passage) {
        return Ok(Some(TextLocation {
            range,
            status: "已定位核对后的语义片段。",
        }));
    }
    let Some((query, tokenizer)) = lexical else {
        return Ok(None);
    };
    Ok(
        lexical_body_range(text, query, tokenizer, cancel)?.map(|range| TextLocation {
            range,
            status: "已收藏并定位正文匹配。",
        }),
    )
}

fn passage_range(
    text: &str,
    page: Option<u32>,
    passage: Option<&(SemanticPart, String)>,
) -> Option<Range<usize>> {
    let (part, quote) = passage?;
    let range = part.byte_range();
    (part.page() == page && text.get(range.clone()) == Some(quote.as_str())).then_some(range)
}

fn index_error(error: TextIndexError) -> String {
    match error {
        TextIndexError::Catalog(cause) if cause.is::<jwm_content_index::ResearchLimit>() => {
            "此来源超过全文索引上限。仍可浏览和预览文件。要搜索正文，请单独添加较小的子目录作为来源。".into()
        }
        TextIndexError::HitExpired => "搜索命中已过期，请更新来源索引后重试。".into(),
        TextIndexError::CursorExpired => "搜索结果已过期，请刷新后继续浏览。".into(),
        TextIndexError::RootNotAuthorized => "来源授权已变更，请刷新知识空间后重试。".into(),
        TextIndexError::RootUnavailable => "来源目录已变化或暂不可用。".into(),
        TextIndexError::NotIndexed => "此来源尚无可用索引，请更新来源索引。".into(),
        TextIndexError::Cancelled => "已取消本次索引操作。".into(),
        TextIndexError::QueryTooLong => format!(
            "搜索词最多 {} 字节。",
            jwm_content_index::SEARCH_QUERY_MAX_BYTES
        ),
        TextIndexError::InvalidFilter(message) => message.into(),
        error => error_text(error),
    }
}

fn hit_row(hit: &TextHit, evidence: Option<&SemanticEvidence>) -> gtk::ListBoxRow {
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
    let coverage = match hit.pdf_coverage() {
        Some(PdfCoverage::Unavailable) => Some("PDF · 暂无可检索正文".into()),
        Some(PdfCoverage::Extracted {
            page_count,
            examined_pages,
            text_pages,
            truncated,
        }) => Some(if truncated || examined_pages < page_count {
            format!("PDF · 已核对 {examined_pages}/{page_count} 页，{text_pages} 页有可检索正文")
        } else if text_pages == 0 {
            format!("PDF · {page_count} 页均无可提取正文")
        } else {
            format!("PDF · {page_count} 页已核对，{text_pages} 页有可检索正文")
        }),
        None => hit.text_body_is_truncated().map(|truncated| {
            let detail = match hit.kind() {
                jwm_content_index::Kind::Code => format!("代码 · {}", hit.detail()),
                jwm_content_index::Kind::Log => format!("日志 · {}", hit.detail()),
                _ => hit.detail().into(),
            };
            let coverage = if truncated {
                format!("正文前缀 {} KiB", TEXT_BODY_INDEX_BYTES / 1024)
            } else {
                "正文已索引全文".into()
            };
            if detail.is_empty() {
                coverage
            } else {
                format!("{coverage} · {detail}")
            }
        }),
    };
    let detail = coverage.as_deref().unwrap_or_else(|| hit.detail());
    let fields = hit
        .match_fields()
        .iter()
        .map(|field| match field {
            MatchField::Title => "标题",
            MatchField::Filename => "文件名",
            MatchField::Path => "路径",
            MatchField::Body => "正文",
            MatchField::Tag => "标签",
            MatchField::Detail => "预览",
        })
        .collect::<Vec<_>>();
    let explanation =
        (!fields.is_empty()).then(|| format!("命中 {} · {detail}", fields.join("、")));
    let detail = explanation.as_deref().unwrap_or(detail);
    let detail = match evidence {
        Some(evidence) => {
            let position = evidence
                .part()
                .page()
                .map_or_else(|| "语义命中".into(), |page| format!("语义命中第 {page} 页"));
            label(&format!("{position} · {detail}"))
        }
        None => label(detail),
    };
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

fn query_has_facet(query: &str, token: &str) -> bool {
    query
        .split_whitespace()
        .any(|word| word.eq_ignore_ascii_case(token))
}

fn toggle_facet_token(query: &str, token: &str) -> String {
    let mut parts: Vec<&str> = query.split_whitespace().collect();
    if let Some(index) = parts
        .iter()
        .position(|word| word.eq_ignore_ascii_case(token))
    {
        parts.remove(index);
        return parts.join(" ");
    }
    if token.starts_with("type:") {
        parts.retain(|word| {
            !word
                .get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("type:"))
        });
    }
    parts.insert(0, token);
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk::{gio, glib};
    use jwm_file_core::Cancellation;
    use jwm_knowledge::store::Store;
    use std::{
        fs,
        path::PathBuf,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    fn named(widget: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
        if widget.widget_name() == name {
            return Some(widget.clone());
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if let Some(found) = named(&widget, name) {
                return Some(found);
            }
            child = widget.next_sibling();
        }
        None
    }

    fn until(mut ready: impl FnMut() -> bool, reason: &str) {
        let deadline = Instant::now() + Duration::from_secs(12);
        while !ready() {
            assert!(Instant::now() < deadline, "search test timed out: {reason}");
            for _ in 0..16 {
                if !glib::MainContext::default().iteration(false) {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(4));
        }
    }

    #[test]
    fn english_question_location_highlights_an_original_inflected_token() {
        let text = "研究 notes\nOther teams studied.\nLeena studied and reconciled.\n";
        let query = "Who studies and reconciles?";
        let cancel = Cancellation::default();
        let range =
            lexical_body_range(text, query, Some(QuestionTokenizer::EnglishPorter), &cancel)
                .unwrap()
                .unwrap();
        assert_eq!(&text[range], "reconciled");
        assert_eq!(
            lexical_body_range(text, query, None, &cancel).unwrap(),
            None
        );
    }

    #[test]
    fn quoted_question_location_prefers_the_exact_original_phrase() {
        let text = "前言\nThe semester has ended.\nThe Epoch Ready notice is shown here.\n";
        let semantic = "The semester has ended.";
        let start = text.find(semantic).unwrap();
        let passage = (
            SemanticPart::Text {
                byte_range: start..start + semantic.len(),
            },
            semantic.to_owned(),
        );
        let location = result_location(
            text,
            None,
            Some(&passage),
            &["epoch ready".into()],
            None,
            &Cancellation::default(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(&text[location.range], "Epoch Ready");
    }

    #[test]
    #[ignore = "requires an isolated native display and XDG data and state directories"]
    fn native_knowledge_follows_watched_edits_and_reconciles_a_window_gap() {
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
        let state = PathBuf::from(std::env::var_os("XDG_STATE_HOME").unwrap());
        assert!(data.starts_with(std::env::temp_dir()) && state.starts_with(std::env::temp_dir()));
        gtk::init().unwrap();
        gtk::Settings::default()
            .unwrap()
            .set_property("gtk-enable-animations", false);
        let source = data.join("watched-source");
        let unindexed = data.join("unindexed-source");
        for path in [&source, &unindexed] {
            fs::create_dir_all(path).unwrap();
        }
        let note = source.join("entry.md");
        fs::write(&note, "# Saved entry\nbefore-watcher-anchor\n").unwrap();
        fs::write(unindexed.join("private.md"), "not-indexed-anchor\n").unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Watched source acceptance").unwrap();
        text_workspace::attach_root(&mut store, space, &source).unwrap();
        text_workspace::attach_root(&mut store, space, &unindexed).unwrap();
        let root = store
            .roots(space)
            .unwrap()
            .into_iter()
            .find(|root| root.path == source)
            .unwrap();
        let index = TextIndex::from_environment().unwrap();
        let cancel = Cancellation::default();
        index.rebuild(&store, space, &root, &cancel).unwrap();

        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.LiveIndexAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let open = || {
            crate::open_window(
                &app,
                &source,
                &source,
                &[],
                &crate::copy_ui::CopyBuffer::default(),
            );
            let window = app.active_window().unwrap();
            gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
            window
        };
        let window = open();
        let find = |name| named(window.upcast_ref::<gtk::Widget>(), name).unwrap();
        let entry: gtk::Entry = find("jwm-knowledge-query").downcast().unwrap();
        let status: gtk::Label = find("jwm-knowledge-index-status").downcast().unwrap();
        let refresh: gtk::Button = find("jwm-knowledge-search-refresh").downcast().unwrap();
        let results: gtk::ListBox = find("jwm-knowledge-search-results").downcast().unwrap();
        until(
            || status.text().contains("已索引 1 项"),
            "initial watch catch-up published",
        );
        entry.set_text("before-watcher-anchor");
        entry.emit_activate();
        until(|| results.row_at_index(0).is_some(), "old visible result");

        fs::write(&note, "discarded-intermediate-anchor\n").unwrap();
        fs::write(&note, "after-watcher-anchor\n").unwrap();
        let has_hit = |query| {
            index
                .search(&store, space, query, &cancel)
                .is_ok_and(|search| search.hits.len() == 1)
        };
        until(
            || has_hit("after-watcher-anchor"),
            "in-place edit published by watcher",
        );
        until(
            || refresh.is_visible() && refresh.is_sensitive(),
            "visible page marked expired",
        );
        assert!(results.row_at_index(0).is_some());
        assert!(!has_hit("discarded-intermediate-anchor"));
        assert!(!has_hit("not-indexed-anchor"));
        entry.set_text("after-watcher-anchor");
        entry.emit_activate();
        until(
            || results.row_at_index(0).is_some(),
            "refreshed content visible",
        );

        let added = source.join("new-folder");
        fs::create_dir(&added).unwrap();
        fs::write(added.join("added.md"), "directory-topology-anchor\n").unwrap();
        until(
            || has_hit("directory-topology-anchor"),
            "topology event reconciled",
        );

        window.destroy();
        drop(window);
        fs::write(&note, "changed-during-window-gap\n").unwrap();
        let reopened = open();
        until(
            || has_hit("changed-during-window-gap"),
            "window gap reconciled after reopening",
        );
        assert!(!has_hit("after-watcher-anchor"));
        reopened.destroy();
    }

    #[test]
    #[ignore = "requires an isolated native display and XDG directories"]
    fn native_knowledge_restarts_a_queued_index_refresh() {
        use std::os::unix::fs::OpenOptionsExt;

        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
        let state = PathBuf::from(std::env::var_os("XDG_STATE_HOME").unwrap());
        assert!(data.starts_with(std::env::temp_dir()) && state.starts_with(std::env::temp_dir()));
        gtk::init().unwrap();
        gtk::Settings::default()
            .unwrap()
            .set_property("gtk-enable-animations", false);
        let source = data.join("queued-source");
        fs::create_dir_all(&source).unwrap();
        let note = source.join("entry.md");
        fs::write(&note, "# Saved entry\nmarker-before-restart\n").unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Durable refresh acceptance").unwrap();
        text_workspace::attach_root(&mut store, space, &source).unwrap();
        let root = store.roots(space).unwrap().remove(0);
        TextIndex::from_environment()
            .unwrap()
            .rebuild(&store, space, &root, &Cancellation::default())
            .unwrap();
        fs::write(&note, "# Saved entry\nmarker-after-restart\n").unwrap();
        store.request_index_refresh(space, &root).unwrap();
        drop(store);

        let writer = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(state.join("jwm/knowledge-content-index/refresh-writer.lock"))
            .unwrap();
        writer.try_lock().unwrap();

        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.DurableRefreshAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        crate::open_window(
            &app,
            &source,
            &source,
            &[],
            &crate::copy_ui::CopyBuffer::default(),
        );
        let window = app.active_window().unwrap();
        let widget = window.upcast_ref::<gtk::Widget>();
        let find = |name| named(widget, name).unwrap();
        let entry: gtk::Entry = find("jwm-knowledge-query").downcast().unwrap();
        let status: gtk::Label = find("jwm-knowledge-index-status").downcast().unwrap();
        let summary: gtk::Label = find("jwm-knowledge-search-summary").downcast().unwrap();
        let results: gtk::ListBox = find("jwm-knowledge-search-results").downcast().unwrap();
        gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
        until(
            || status.text().contains("继续未完成"),
            "started the saved request",
        );

        entry.set_text("marker-before-restart");
        entry.emit_activate();
        until(
            || results.row_at_index(0).is_some(),
            "previous results during reconciliation",
        );
        drop(writer);
        until(
            || status.text().contains("已索引 1 项"),
            "reconciliation published",
        );
        until(
            || summary.text().contains("没有命中"),
            "refreshed previous query",
        );
        assert!(summary.text().contains("到「来源文件」打开原文"));
        assert!(results.row_at_index(0).is_none());

        entry.set_text("marker-after-restart");
        entry.emit_activate();
        until(
            || results.row_at_index(0).is_some(),
            "updated content is searchable",
        );
        let store = Store::from_environment().unwrap();
        assert!(store.pending_index_refreshes(space).unwrap().is_empty());
        window.destroy();
    }

    #[test]
    #[ignore = "requires an isolated native display and XDG directories"]
    fn native_knowledge_search_retains_a_page_until_explicit_refresh() {
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
        let state = PathBuf::from(std::env::var_os("XDG_STATE_HOME").unwrap());
        assert!(data.starts_with(std::env::temp_dir()) && state.starts_with(std::env::temp_dir()));
        gtk::init().unwrap();
        gtk::Settings::default()
            .unwrap()
            .set_property("gtk-enable-animations", false);

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let source = data.join(format!("jwm-paged-knowledge-{nonce}"));
        fs::create_dir_all(&source).unwrap();
        let limit = jwm_content_index::SEARCH_RESULT_LIMIT;
        for number in 0..limit + 2 {
            fs::write(
                source.join(format!("document-{number:03}.md")),
                "# Pager evidence\nShared phrase\n",
            )
            .unwrap();
        }
        let mut store = Store::from_environment().unwrap();
        let space_name = format!("Paged research {nonce}");
        let space = store.create_space(&space_name).unwrap();
        text_workspace::attach_root(&mut store, space, &source).unwrap();
        let root = store.roots(space).unwrap().remove(0);
        let index = TextIndex::from_environment().unwrap();
        let cancel = Cancellation::default();
        assert_eq!(
            index
                .rebuild(&store, space, &root, &cancel)
                .unwrap()
                .indexed,
            limit + 2
        );

        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.KnowledgePagingAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        crate::open_window(
            &app,
            &source,
            &source,
            &[],
            &crate::copy_ui::CopyBuffer::default(),
        );
        let window = app.active_window().unwrap();
        let widget = window.upcast_ref::<gtk::Widget>();
        let action = |name| gtk::prelude::WidgetExt::activate_action(&window, name, None).unwrap();
        let find = |name| named(widget, name).unwrap();
        let panel = find("jwm-files-knowledge");
        let spaces: gtk::ComboBoxText = find("jwm-knowledge-spaces").downcast().unwrap();
        let entry: gtk::Entry = find("jwm-knowledge-query").downcast().unwrap();
        let summary: gtk::Label = find("jwm-knowledge-search-summary").downcast().unwrap();
        let results: gtk::ListBox = find("jwm-knowledge-search-results").downcast().unwrap();
        let previous: gtk::Button = find("jwm-knowledge-search-previous").downcast().unwrap();
        let next: gtk::Button = find("jwm-knowledge-search-next").downcast().unwrap();
        let refresh: gtk::Button = find("jwm-knowledge-search-refresh").downcast().unwrap();
        let page: gtk::Label = find("jwm-knowledge-search-page").downcast().unwrap();
        let collect: gtk::Button = find("jwm-knowledge-search-collect").downcast().unwrap();

        action("win.knowledge");
        until(
            || spaces.active_text().as_deref() == Some(space_name.as_str()),
            "workspace ready",
        );
        entry.set_text("shared phrase");
        entry.emit_activate();
        until(
            || page.text() == "第 1 页" && next.is_sensitive(),
            "first search page",
        );
        assert_eq!(
            summary.measure(gtk::Orientation::Vertical, -1).0,
            summary.measure(gtk::Orientation::Vertical, 170).0,
        );
        assert_eq!(
            summary.tooltip_text().as_deref(),
            Some(summary.text().as_str()),
        );
        assert!(results.row_at_index((limit - 1) as i32).is_some());
        assert!(results.row_at_index(limit as i32).is_none());
        assert!(!previous.is_sensitive());
        next.emit_clicked();
        next.emit_clicked();
        until(
            || page.text() == "第 2 页" && previous.is_sensitive(),
            "second search page",
        );
        assert!(!next.is_sensitive());
        assert!(results.row_at_index(2).is_none());
        assert!(
            results
                .row_at_index(0)
                .unwrap()
                .tooltip_text()
                .unwrap()
                .ends_with(&format!("document-{limit:03}.md"))
        );
        previous.emit_clicked();
        until(
            || page.text() == "第 1 页" && next.is_sensitive(),
            "validated previous page",
        );
        assert!(
            results
                .row_at_index(0)
                .unwrap()
                .tooltip_text()
                .unwrap()
                .ends_with("document-000.md")
        );
        next.emit_clicked();
        until(
            || page.text() == "第 2 页" && previous.is_sensitive(),
            "return to second page",
        );

        action("win.new-tab");
        until(|| !panel.is_mapped(), "new tab uses file mode");
        action("win.previous-tab");
        until(
            || panel.is_mapped() && page.text() == "第 2 页" && previous.is_sensitive(),
            "original tab retains its page",
        );

        let selected = results.row_at_index(0).unwrap();
        results.select_row(Some(&selected));
        assert!(collect.is_sensitive());
        index.rebuild(&store, space, &root, &cancel).unwrap();
        previous.emit_clicked();
        until(
            || {
                refresh.is_visible()
                    && refresh.is_sensitive()
                    && summary.text().contains("结果已过期")
            },
            "stale cursor needs refresh",
        );
        assert_eq!(page.text(), "第 2 页");
        assert_eq!(results.row_at_index(0).as_ref(), Some(&selected));
        assert_eq!(results.selected_row().as_ref(), Some(&selected));
        assert!(!previous.is_sensitive() && !next.is_sensitive() && !collect.is_sensitive());
        collect.emit_clicked();
        assert!(store.documents(space, None).unwrap().is_empty());

        refresh.emit_clicked();
        until(
            || page.text() == "第 1 页" && next.is_sensitive() && !refresh.is_visible(),
            "explicit refresh restarts paging",
        );
        window.destroy();
    }

    #[test]
    #[ignore = "requires Poppler and an isolated native display and XDG directories"]
    fn native_knowledge_pdf_search_reaches_the_verified_matching_page() {
        const PDF: &[u8] = include_bytes!("../../../jwm_pdf/tests/fixtures/layout.pdf");
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
        let state = PathBuf::from(std::env::var_os("XDG_STATE_HOME").unwrap());
        assert!(data.starts_with(std::env::temp_dir()) && state.starts_with(std::env::temp_dir()));
        gtk::init().unwrap();
        gtk::Settings::default()
            .unwrap()
            .set_property("gtk-enable-animations", false);

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let source = data.join(format!("jwm-pdf-search-{nonce}"));
        fs::create_dir_all(&source).unwrap();
        let paper = source.join("paper.pdf");
        fs::write(&paper, PDF).unwrap();
        fs::write(
            source.join("notes.md"),
            "Rotated geometry is separate evidence.",
        )
        .unwrap();
        let mut store = Store::from_environment().unwrap();
        let name = format!("PDF search {nonce}");
        let space = store.create_space(&name).unwrap();
        text_workspace::attach_root(&mut store, space, &source).unwrap();
        let root = store.roots(space).unwrap().remove(0);
        let index = TextIndex::from_environment().unwrap();
        let cancel = Cancellation::default();
        assert_eq!(
            index
                .rebuild(&store, space, &root, &cancel)
                .unwrap()
                .pdf_text_pages,
            2
        );

        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.KnowledgePdfSearchAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        crate::open_window(
            &app,
            &source,
            &source,
            &[],
            &crate::copy_ui::CopyBuffer::default(),
        );
        let window = app.active_window().unwrap();
        let widget = window.upcast_ref::<gtk::Widget>();
        let find = |name| named(widget, name).unwrap();
        let spaces: gtk::ComboBoxText = find("jwm-knowledge-spaces").downcast().unwrap();
        let entry: gtk::Entry = find("jwm-knowledge-query").downcast().unwrap();
        let submit: gtk::Button = find("jwm-knowledge-search").downcast().unwrap();
        let results: gtk::ListBox = find("jwm-knowledge-search-results").downcast().unwrap();
        let collect: gtk::Button = find("jwm-knowledge-search-collect").downcast().unwrap();
        let status: gtk::Label = find("jwm-knowledge-status").downcast().unwrap();
        let page: gtk::Label = find("jwm-knowledge-pdf-page").downcast().unwrap();
        let paragraph: gtk::TextView = find("jwm-knowledge-pdf-text").downcast().unwrap();

        gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
        until(
            || spaces.active_text().as_deref() == Some(name.as_str()),
            "PDF search workspace ready",
        );
        entry.set_text("\"Rotated evidence\"");
        let select = |phase: &str| {
            // Signal emission bypasses GTK sensitivity. Wait for the same
            // readiness that lets the user submit from the search form.
            until(
                || submit.is_visible() && submit.is_sensitive(),
                &format!("{phase}: search form ready"),
            );
            entry.emit_activate();
            until(
                || results.row_at_index(0).is_some() && results.is_sensitive(),
                &format!("{phase}: one PDF hit displayed"),
            );
            let hit = results.row_at_index(0).unwrap();
            assert!(hit.tooltip_text().unwrap().ends_with("paper.pdf"));
            assert!(results.row_at_index(1).is_none());
            results.select_row(Some(&hit));
            assert!(collect.is_sensitive());
        };
        select("initial phrase");
        assert!(store.documents(space, None).unwrap().is_empty());
        let mut changed = PDF.to_vec();
        changed.extend_from_slice(b"\n% newer revision\n");
        fs::write(&paper, changed).unwrap();
        collect.emit_clicked();
        until(
            || status.text().contains("命中已过期"),
            "changed PDF hit refused",
        );
        assert!(store.documents(space, None).unwrap().is_empty());

        index.rebuild(&store, space, &root, &cancel).unwrap();
        select("phrase after source mutation and reindex");
        collect.emit_clicked();
        until(
            || page.text() == "2 / 3",
            "PDF search opens page with the verified match",
        );
        let buffer = paragraph.buffer();
        assert_eq!(
            buffer.text(&buffer.start_iter(), &buffer.end_iter(), false),
            "Rotated evidence"
        );
        assert_eq!(store.documents(space, None).unwrap()[0].path, paper);

        entry.set_text("type:pdf evidence");
        select("type-filtered query after collection");
        let matches: gtk::Button = find("jwm-knowledge-search-pdf-matches").downcast().unwrap();
        assert!(matches.is_visible() && matches.is_sensitive());
        matches.emit_clicked();
        let match_dialog = || {
            gtk::Window::list_toplevels()
                .into_iter()
                .find_map(|widget| {
                    (widget.widget_name() == "jwm-knowledge-search-pdf-matches-dialog")
                        .then(|| widget.downcast::<gtk::Dialog>().unwrap())
                })
        };
        until(
            || match_dialog().is_some(),
            "matching pages are listed for the one PDF",
        );
        let dialog = match_dialog().unwrap();
        let matching_pages: gtk::ListBox = named(
            dialog.upcast_ref(),
            "jwm-knowledge-search-pdf-matching-pages",
        )
        .unwrap()
        .downcast()
        .unwrap();
        let text = |index| {
            matching_pages
                .row_at_index(index)
                .unwrap()
                .child()
                .unwrap()
                .last_child()
                .and_downcast::<gtk::Label>()
                .unwrap()
                .text()
        };
        assert!(text(0).contains("Café evidence"));
        assert!(text(1).contains("Rotated evidence"));
        assert!(matching_pages.row_at_index(2).is_none());
        matching_pages.select_row(matching_pages.row_at_index(0).as_ref());
        dialog.response(gtk::ResponseType::Accept);
        until(
            || page.text() == "1 / 3",
            "selecting another context opens its exact physical page",
        );
        entry.set_text("type:pdf Where is the rotated evidence printed in this report?");
        select("natural question with a PDF filter");
        collect.emit_clicked();
        until(
            || page.text() == "2 / 3" && status.text() == "已收藏并定位正文匹配。",
            "the question opens the page with the most query terms",
        );
        let tag = buffer.tag_table().lookup(super::super::QUOTE_TAG).unwrap();
        assert!(buffer.start_iter().starts_tag(Some(&tag)));
        assert!(buffer.end_iter().ends_tag(Some(&tag)));
        entry.set_text("type:pdf Where does \"Rotated evidence\" appear?");
        select("natural question with an exact quoted phrase");
        collect.emit_clicked();
        until(
            || page.text() == "2 / 3" && status.text() == "已定位核对后的引号短语。",
            "the quoted question opens and highlights its literal phrase",
        );
        let tag = buffer.tag_table().lookup(super::super::QUOTE_TAG).unwrap();
        assert!(buffer.start_iter().starts_tag(Some(&tag)));
        assert!(buffer.end_iter().ends_tag(Some(&tag)));
        assert_eq!(store.documents(space, None).unwrap().len(), 1);
        window.destroy();
    }

    #[test]
    fn facet_chip_toggles_preserve_user_query_and_swap_mutually_exclusive_types() {
        assert_eq!(toggle_facet_token("", "type:pdf"), "type:pdf");
        assert_eq!(
            toggle_facet_token("latency budget", "type:pdf"),
            "type:pdf latency budget"
        );
        assert_eq!(
            toggle_facet_token("type:pdf latency budget", "type:code"),
            "type:code latency budget"
        );
        assert_eq!(
            toggle_facet_token("type:code latency budget", "type:code"),
            "latency budget"
        );
        assert_eq!(
            toggle_facet_token("type:note latency", "has:annotation"),
            "has:annotation type:note latency"
        );
        assert!(query_has_facet("type:PDF latency", "type:pdf"));
        assert!(!query_has_facet("type:note latency", "type:pdf"));
    }
}
