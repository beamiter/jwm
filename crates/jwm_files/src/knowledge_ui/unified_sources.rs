//! In-window browsing and search across the space's local and SFTP grants.

mod batch;
pub(in crate::knowledge_ui) mod preferences;

use super::{
    TabState, View, asset_marks, clear_rows, federated_sources as model, remote_sources,
    source_browser::preview,
};
use crate::remote_location::RemoteLocation;
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::Cancellation;
use jwm_knowledge::store::{AssetLabel, Root, SpaceId};
use std::{
    cell::{Cell, OnceCell, RefCell},
    path::PathBuf,
    rc::{Rc, Weak},
};

const PAGE_SIZE: usize = 80;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) enum Location {
    #[default]
    Local,
    All,
    Sftp(String),
}

#[derive(Clone, Default, Eq, PartialEq)]
pub(super) struct Preferences {
    query: String,
    kind: String,
    scope: model::Scope,
    sort: model::Sort,
    mark: model::MarkFilter,
    content: bool,
    exact_case: bool,
    tracked: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum FileKey {
    Local(PathBuf),
    Sftp(String, String),
}

#[derive(Clone, Eq, PartialEq)]
struct Grants {
    space: SpaceId,
    local: Vec<Root>,
    sftp: Vec<String>,
}

pub(super) struct Pane {
    parent: glib::WeakRef<gtk::ApplicationWindow>,
    pages: gtk::Stack,
    locations: gtk::ComboBoxText,
    query: gtk::Entry,
    kind: gtk::ComboBoxText,
    mode: gtk::ComboBoxText,
    scope: gtk::ComboBoxText,
    sort: gtk::ComboBoxText,
    mark: gtk::ComboBoxText,
    exact_case: gtk::CheckButton,
    tracked: gtk::CheckButton,
    submit: gtk::Button,
    cancel: gtk::Button,
    rows: gtk::ListBox,
    summary: gtk::Label,
    coverage: gtk::Label,
    previous: gtk::Button,
    next: gtk::Button,
    page_number: gtk::Label,
    batch: Rc<batch::Batch>,
    details: gtk::Stack,
    local: preview::Pane,
    local_marks: Rc<asset_marks::Pane>,
    remote: OnceCell<Rc<remote_sources::Embedded>>,
    remote_preview: OnceCell<Rc<remote_sources::Embedded>>,
    view: RefCell<Weak<View>>,
    location: RefCell<Location>,
    displayed: RefCell<Option<Location>>,
    grants: RefCell<Option<Grants>>,
    cache: RefCell<model::Cache>,
    cached_space: Cell<Option<SpaceId>>,
    rebuilding: Cell<bool>,
    requested: RefCell<Option<Preferences>>,
    scan: RefCell<Option<gio::Cancellable>>,
    reading: RefCell<Option<Cancellation>>,
    hits: RefCell<Vec<model::Hit>>,
    offset: Cell<usize>,
    selected: RefCell<Option<FileKey>>,
}

impl Pane {
    pub(super) fn new(
        window: &gtk::ApplicationWindow,
        locations: gtk::ComboBoxText,
        pages: &gtk::Stack,
    ) -> Rc<Self> {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 8);
        page.set_widget_name("jwm-knowledge-unified");
        page.add_css_class("jwm-knowledge-doc-column");
        let search_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let query = gtk::Entry::builder()
            .placeholder_text("搜索文件名、路径或正文")
            .hexpand(true)
            .width_chars(12)
            .build();
        query.set_widget_name("jwm-knowledge-unified-query");
        crate::browser_chrome::accessible_text(&query, "全部位置查询", None);
        let submit = button("查询", "submit");
        submit.add_css_class("suggested-action");
        let cancel = button("停止", "cancel");
        cancel.set_visible(false);
        search_row.append(&query);
        search_row.append(&submit);
        search_row.append(&cancel);
        page.append(&search_row);

        let filters = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .column_spacing(6)
            .row_spacing(4)
            .max_children_per_line(4)
            .build();
        let mode = super::combo("jwm-knowledge-unified-mode", "查询方式");
        mode.append(Some("filename"), "文件名与路径");
        mode.append(Some("content"), "支持的正文");
        filters.insert(&mode, -1);
        let kind = super::combo("jwm-knowledge-unified-kind", "文件类型");
        for (id, label) in model::KINDS {
            kind.append(Some(id), label);
        }
        filters.insert(&kind, -1);
        let scope = super::combo("jwm-knowledge-unified-scope", "查询位置");
        limit_location_width(&locations);
        limit_location_width(&scope);
        filters.insert(&scope, -1);
        let sort = super::combo("jwm-knowledge-unified-sort", "结果排序");
        for (id, label) in [
            ("recent", "最新在前"),
            ("oldest", "最早在前"),
            ("name", "按文件名"),
            ("size", "按文件大小"),
            ("priority", "收藏与最新优先"),
        ] {
            sort.append(Some(id), label);
        }
        filters.insert(&sort, -1);
        let mark = super::combo("jwm-knowledge-unified-marks", "跟进状态筛选");
        for (id, label) in model::MARKS {
            mark.append(Some(id), label);
        }
        filters.insert(&mark, -1);
        let exact_case = gtk::CheckButton::with_label("区分大小写");
        let tracked = gtk::CheckButton::with_label("仅 Git 已跟踪");
        tracked.set_widget_name("jwm-knowledge-unified-tracked");
        filters.insert(&exact_case, -1);
        filters.insert(&tracked, -1);
        page.append(&filters);

        let summary = caption("jwm-knowledge-unified-summary");
        let coverage = caption("jwm-knowledge-unified-coverage");
        page.append(&summary);
        let scope_details = gtk::Expander::builder()
            .label("来源覆盖与状态")
            .child(&coverage)
            .build();
        page.append(&scope_details);
        let batch = batch::Batch::new();
        page.append(batch.widget());

        let rows = gtk::ListBox::new();
        rows.set_widget_name("jwm-knowledge-unified-list");
        rows.add_css_class("jwm-knowledge-list");
        rows.set_activate_on_single_click(false);
        let blank = gtk::Label::new(Some("没有可显示的资料。"));
        blank.add_css_class("dim-label");
        rows.set_placeholder(Some(&blank));
        let list = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let list_scroll = super::scroll(&rows);
        list_scroll.set_vexpand(true);
        list_scroll.set_hscrollbar_policy(gtk::PolicyType::Never);
        list_scroll.set_min_content_width(190);
        list.append(&list_scroll);
        let paging = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let previous = button("上一页", "previous");
        let next = button("下一页", "next");
        let page_number = caption("jwm-knowledge-unified-page");
        page_number.set_hexpand(true);
        paging.append(&previous);
        paging.append(&page_number);
        paging.append(&next);
        list.append(&paging);

        let details = gtk::Stack::builder()
            .hhomogeneous(false)
            .vhomogeneous(false)
            .hexpand(true)
            .vexpand(true)
            .build();
        let local = preview::Pane::new();
        let local_marks = asset_marks::Pane::new();
        let local_page = gtk::Box::new(gtk::Orientation::Vertical, 6);
        local_page.append(local_marks.widget());
        local_page.append(local.widget());
        details.add_named(&local_page, Some("local"));
        let split = gtk::Paned::builder()
            .orientation(gtk::Orientation::Horizontal)
            .start_child(&list)
            .end_child(&details)
            .position(310)
            .resize_start_child(false)
            .shrink_end_child(true)
            .vexpand(true)
            .build();
        page.append(&split);
        pages.add_named(&page, Some("all"));

        Rc::new(Self {
            parent: window.downgrade(),
            pages: pages.clone(),
            locations,
            query,
            kind,
            mode,
            scope,
            sort,
            mark,
            exact_case,
            tracked,
            submit,
            cancel,
            rows,
            summary,
            coverage,
            previous,
            next,
            page_number,
            batch,
            details,
            local,
            local_marks,
            remote: OnceCell::new(),
            remote_preview: OnceCell::new(),
            view: RefCell::default(),
            location: RefCell::default(),
            displayed: RefCell::default(),
            grants: RefCell::default(),
            cache: RefCell::default(),
            cached_space: Cell::default(),
            rebuilding: Cell::default(),
            requested: RefCell::default(),
            scan: RefCell::default(),
            reading: RefCell::default(),
            hits: RefCell::default(),
            offset: Cell::default(),
            selected: RefCell::default(),
        })
    }

    pub(super) fn connect(self: &Rc<Self>, view: &Rc<View>) {
        self.view.replace(Rc::downgrade(view));
        self.batch.connect(self);
        let remote = remote_sources::Embedded::new(view);
        self.pages.add_named(remote.widget(), Some("sftp"));
        let _ = self.remote.set(remote);
        let embedded_preview = remote_sources::Embedded::new(view);
        self.details
            .add_named(embedded_preview.widget(), Some("sftp"));
        let _ = self.remote_preview.set(embedded_preview);

        let weak = Rc::downgrade(self);
        self.locations.connect_changed(move |control| {
            let Some(pane) = weak.upgrade().filter(|pane| !pane.rebuilding.get()) else {
                return;
            };
            let Some(view) = pane.view.borrow().upgrade() else {
                return;
            };
            let Some(id) = control.active_id() else {
                return;
            };
            let location = match id.as_str() {
                "local" => Location::Local,
                "all" => Location::All,
                uri => Location::Sftp(uri.to_owned()),
            };
            let Some(state) = view.update(|state| state.location = location) else {
                return;
            };
            pane.apply_location(&view, &state);
            view.layout.hide_source_sidebar();
            if state.location == Location::Local && state.shows_source_files() {
                view.refresh_source_browser();
            }
        });
        let weak = Rc::downgrade(self);
        self.submit.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.submit();
            }
        });
        let weak = Rc::downgrade(self);
        self.query.connect_activate(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.submit();
            }
        });
        for control in [&self.kind, &self.mode, &self.scope, &self.sort, &self.mark] {
            let weak = Rc::downgrade(self);
            control.connect_changed(move |_| {
                if let Some(pane) = weak.upgrade().filter(|pane| !pane.rebuilding.get()) {
                    pane.submit();
                }
            });
        }
        for control in [&self.exact_case, &self.tracked] {
            let weak = Rc::downgrade(self);
            control.connect_toggled(move |_| {
                if let Some(pane) = weak.upgrade().filter(|pane| !pane.rebuilding.get()) {
                    pane.submit();
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.cancel.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.cancel_scan();
                pane.requested.take();
                pane.summary.set_text("已停止查询。");
            }
        });
        for (control, forward) in [(&self.previous, false), (&self.next, true)] {
            let weak = Rc::downgrade(self);
            control.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    let offset = pane.offset.get();
                    pane.offset.set(if forward {
                        offset + PAGE_SIZE
                    } else {
                        offset.saturating_sub(PAGE_SIZE)
                    });
                    pane.clear_preview();
                    pane.render_hits(false);
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.rows.connect_row_selected(move |_, row| {
            if let Some(pane) = weak.upgrade().filter(|pane| !pane.rebuilding.get())
                && let Some(row) = row
            {
                pane.select(row.index() as usize, true);
            }
        });
        let weak = Rc::downgrade(self);
        self.local.connect_source_saved(move |space, _, _| {
            if let Some(pane) = weak.upgrade().filter(|pane| pane.space() == Some(space)) {
                pane.refresh();
            }
        });
        let weak = Rc::downgrade(self);
        self.local_marks.connect_changed(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.marks_changed(pane.space());
            }
        });
    }

    pub(super) fn render_locations(self: &Rc<Self>, view: &Rc<View>, state: &TabState) {
        let catalog = view.catalog.borrow();
        let grants = state
            .space
            .filter(|space| catalog.spaces.iter().any(|(id, _)| id == space))
            .map(|space| Grants {
                space,
                local: catalog.roots.clone(),
                sftp: catalog.remote_roots.clone(),
            });
        drop(catalog);
        if self.grants.borrow().as_ref() != grants.as_ref() {
            self.invalidate();
            if let Some(grants) = &grants
                && self.cached_space.replace(Some(grants.space)) != Some(grants.space)
            {
                self.cache.replace(model::Cache::default());
            }
            self.grants.replace(grants.clone());
            self.render_scope_options(grants.as_ref());
            if let Some(remote) = self.remote.get() {
                remote.refresh_saved_sources();
            }
        }
        self.rebuilding.set(true);
        self.locations.remove_all();
        self.locations.append(Some("local"), "本地来源");
        self.locations.append(Some("all"), "全部位置");
        if let Some(grants) = &grants {
            for uri in &grants.sftp {
                if let Some(Ok(root)) = RemoteLocation::parse(uri) {
                    self.locations
                        .append(Some(uri), &model::Source::Sftp(root).label());
                }
            }
        }
        self.locations.set_sensitive(grants.is_some());
        self.locations.set_active_id(Some(match &state.location {
            Location::Local => "local",
            Location::All => "all",
            Location::Sftp(uri) if grants.is_some() => uri,
            Location::Sftp(_) => "local",
        }));
        self.rebuilding.set(false);
        self.apply_location(view, state);
    }

    fn render_scope_options(&self, grants: Option<&Grants>) {
        self.rebuilding.set(true);
        self.scope.remove_all();
        self.scope.append(Some("all"), "查询全部位置");
        self.scope.append(Some("local"), "仅本地");
        self.scope.append(Some("sftp"), "仅 SSH");
        if let Some(grants) = grants {
            let local = grants.local.iter().cloned().map(model::Source::Local);
            let sftp = grants
                .sftp
                .iter()
                .filter_map(|uri| RemoteLocation::parse(uri)?.ok().map(model::Source::Sftp));
            for source in local.chain(sftp) {
                self.scope.append(Some(&source.key()), &source.label());
            }
        }
        self.scope.set_active_id(Some("all"));
        self.rebuilding.set(false);
    }

    fn apply_location(self: &Rc<Self>, view: &Rc<View>, state: &TabState) {
        let space = self.space();
        let location = if space.is_some() {
            state.location.clone()
        } else {
            Location::Local
        };
        self.location.replace(location.clone());
        let changed = self.displayed.borrow().as_ref() != Some(&location);
        if changed {
            self.displayed.replace(Some(location.clone()));
        }
        if let Some(remote) = self.remote.get() {
            remote.set_space(space);
        }
        if let Some(remote) = self.remote_preview.get() {
            remote.set_space(space);
        }
        if changed {
            if self.scan.borrow().is_some() {
                self.requested.take();
            }
            self.cancel_scan();
            self.clear_preview();
            if let Some(remote) = self.remote.get() {
                remote.stop();
            }
        }
        match location {
            Location::Local => view.layout.show_sources_page("local"),
            Location::All => {
                view.source_browser.cancel();
                view.layout.show_sources_page("all");
                if self.requested.borrow().as_ref() != Some(&state.unified_preferences) {
                    self.restore(&state.unified_preferences);
                    self.scan(state.unified_preferences.clone(), true);
                } else if changed {
                    self.render_hits(true);
                }
            }
            Location::Sftp(uri) => {
                view.source_browser.cancel();
                view.layout.show_sources_page("sftp");
                if (changed
                    || !self
                        .remote
                        .get()
                        .is_some_and(|remote| remote.is_configured()))
                    && let Some(remote) = self.remote.get()
                    && let Some(Ok(root @ RemoteLocation::Sftp { .. })) =
                        RemoteLocation::parse(&uri)
                {
                    remote.open_saved_root(root);
                }
            }
        }
    }

    fn restore(&self, preferences: &Preferences) {
        self.rebuilding.set(true);
        self.query.set_text(&preferences.query);
        self.kind
            .set_active_id(Some(if preferences.kind.is_empty() {
                "all"
            } else {
                &preferences.kind
            }));
        let scope = match &preferences.scope {
            model::Scope::All => "all",
            model::Scope::Local => "local",
            model::Scope::Sftp => "sftp",
            model::Scope::Source(key) => key,
        };
        if !self.scope.set_active_id(Some(scope)) {
            self.scope.append(Some(scope), "已移除的来源");
            self.scope.set_active_id(Some(scope));
        }
        self.sort.set_active_id(Some(match preferences.sort {
            model::Sort::Recent => "recent",
            model::Sort::Oldest => "oldest",
            model::Sort::Name => "name",
            model::Sort::Size => "size",
            model::Sort::Priority => "priority",
        }));
        self.mark.set_active_id(Some(preferences.mark.id()));
        self.mode.set_active_id(Some(if preferences.content {
            "content"
        } else {
            "filename"
        }));
        self.exact_case.set_active(preferences.exact_case);
        self.tracked.set_active(preferences.tracked);
        self.rebuilding.set(false);
    }

    fn space(&self) -> Option<SpaceId> {
        self.grants.borrow().as_ref().map(|grants| grants.space)
    }

    fn submit(self: &Rc<Self>) {
        let Some(view) = self.view.borrow().upgrade() else {
            return;
        };
        let preferences = Preferences {
            query: self.query.text().trim().to_owned(),
            kind: self
                .kind
                .active_id()
                .map_or_else(|| "all".into(), |kind| kind.to_string()),
            scope: match self.scope.active_id().as_deref() {
                None | Some("all") => model::Scope::All,
                Some("local") => model::Scope::Local,
                Some("sftp") => model::Scope::Sftp,
                Some(key) => model::Scope::Source(key.to_owned()),
            },
            sort: match self.sort.active_id().as_deref() {
                Some("oldest") => model::Sort::Oldest,
                Some("name") => model::Sort::Name,
                Some("size") => model::Sort::Size,
                Some("priority") => model::Sort::Priority,
                _ => model::Sort::Recent,
            },
            mark: model::MarkFilter::from_id(self.mark.active_id().as_deref().unwrap_or("all")),
            content: self.mode.active_id().as_deref() == Some("content"),
            exact_case: self.exact_case.is_active(),
            tracked: self.tracked.is_active(),
        };
        if view
            .update(|state| state.unified_preferences = preferences.clone())
            .is_some()
        {
            self.scan(preferences, false);
        }
    }

    pub(super) fn refresh(self: &Rc<Self>) {
        match self.location.borrow().clone() {
            Location::All => {
                let requested = self.requested.borrow().clone();
                if let Some(settings) = requested {
                    self.scan(settings, true);
                } else {
                    self.submit();
                }
            }
            Location::Sftp(_) => {
                if let Some(remote) = self.remote.get() {
                    remote.refresh();
                }
            }
            Location::Local => {}
        }
    }

    pub(super) fn marks_changed(self: &Rc<Self>, space: Option<SpaceId>) {
        if space.is_some() && self.space() == space && *self.location.borrow() == Location::All {
            let weak = Rc::downgrade(self);
            glib::idle_add_local_once(move || {
                if let Some(pane) = weak.upgrade().filter(|pane| {
                    pane.space() == space && *pane.location.borrow() == Location::All
                }) {
                    pane.refresh();
                }
            });
        }
    }

    pub(super) fn reveal_remote(
        self: &Rc<Self>,
        view: &Rc<View>,
        root: RemoteLocation,
        target: RemoteLocation,
    ) {
        let uri = root.uri();
        if !view.catalog.borrow().remote_roots.contains(&uri) {
            view.status.set_text("该 SSH 目录已从当前空间移除。");
            return;
        }
        if let Some(state) = view.update(|state| state.location = Location::Sftp(uri)) {
            self.render_locations(view, &state);
            if let Some(remote) = self.remote.get() {
                remote.reveal_hit(root, target);
            }
        }
    }

    pub(super) fn focus_query(&self, page: Option<&str>) -> bool {
        match page {
            Some("all") => self.query.grab_focus(),
            Some("sftp") => {
                if let Some(remote) = self.remote.get() {
                    remote.focus_filter();
                }
                true
            }
            _ => false,
        }
    }

    fn cancel_scan(&self) {
        if let Some(cancel) = self.scan.take() {
            cancel.cancel();
        }
        self.cancel.set_visible(false);
    }

    fn clear_preview(&self) {
        if let Some(cancel) = self.reading.take() {
            cancel.cancel();
        }
        self.local.clear();
        self.local_marks.clear();
        if let Some(remote) = self.remote_preview.get() {
            remote.stop();
        }
        self.details.set_visible_child_name("local");
    }

    pub(super) fn invalidate(&self) {
        self.cancel_scan();
        self.clear_preview();
        self.batch.reset();
        self.requested.take();
        self.hits.borrow_mut().clear();
        self.selected.take();
        self.offset.set(0);
        self.rebuilding.set(true);
        clear_rows(&self.rows);
        self.rebuilding.set(false);
    }

    pub(super) fn stop(&self) {
        self.invalidate();
        self.displayed.take();
        self.grants.take();
        for remote in [self.remote.get(), self.remote_preview.get()]
            .into_iter()
            .flatten()
        {
            remote.set_space(None);
        }
    }

    fn scan(self: &Rc<Self>, settings: Preferences, preserve_selection: bool) {
        let (Some(space), Some(parent)) = (self.space(), self.parent.upgrade()) else {
            return;
        };
        self.invalidate_scan_results(preserve_selection);
        let cancel = gio::Cancellable::new();
        self.scan.replace(Some(cancel.clone()));
        self.requested.replace(Some(settings.clone()));
        self.cancel.set_visible(true);
        self.summary.set_text("正在读取已保存的资料位置…");
        self.coverage.set_text("");
        let search_content = settings.content && !settings.query.is_empty();
        let request = model::Request {
            scope: settings.scope,
            query: settings.query,
            mode: if search_content {
                model::Mode::Content
            } else {
                model::Mode::Filename
            },
            case_sensitive: settings.exact_case,
            kind: if settings.kind.is_empty() {
                "all".into()
            } else {
                settings.kind
            },
            tracked: settings.tracked,
            sort: settings.sort,
            mark: settings.mark,
        };
        let weak = Rc::downgrade(self);
        let cache = self.cache.borrow().clone();
        glib::spawn_future_local(async move {
            let result = model::scan_with_cache(space, &parent, &request, &cancel, &cache).await;
            let Some(pane) = weak.upgrade().filter(|pane| {
                !cancel.is_cancelled() && pane.scan.borrow().as_ref() == Some(&cancel)
            }) else {
                return;
            };
            pane.scan.take();
            pane.cancel.set_visible(false);
            match result {
                Ok(outcome) => pane.show_outcome(outcome),
                Err(message) => {
                    pane.requested.take();
                    pane.summary.set_text(&message);
                    pane.render_hits(false);
                }
            }
        });
    }

    fn invalidate_scan_results(self: &Rc<Self>, preserve_selection: bool) {
        self.cancel_scan();
        self.clear_preview();
        if !preserve_selection {
            self.selected.take();
            self.offset.set(0);
        }
        self.hits.borrow_mut().clear();
        self.render_hits(false);
    }

    fn show_outcome(self: &Rc<Self>, outcome: model::Outcome) {
        if self.selected.borrow().is_none()
            && self
                .requested
                .borrow()
                .as_ref()
                .is_some_and(|settings| settings.query.is_empty())
            && let Some(hit) = outcome.hits.iter().find(|hit| {
                !hit.stale
                    && outcome
                        .coverage
                        .iter()
                        .any(|entry| entry.source == hit.source && entry.errors.is_empty())
            })
        {
            self.selected.replace(Some(key_of(&hit.target)));
        }
        let partial = outcome
            .coverage
            .iter()
            .filter(|entry| entry.partial || entry.git_partial || !entry.errors.is_empty())
            .count();
        let mut summary = format!(
            "{} 项资料 · {} 个位置",
            outcome.hits.len(),
            outcome.coverage.len(),
        );
        if partial != 0 {
            summary.push_str(&format!(" · {partial} 个位置覆盖不完整"));
        } else if outcome.truncated {
            summary.push_str(" · 结果已截断");
        }
        self.summary.set_text(&summary);
        self.coverage.set_text(
            &outcome
                .coverage
                .iter()
                .map(coverage_text)
                .collect::<Vec<_>>()
                .join("\n"),
        );
        self.hits.replace(outcome.hits);
        self.render_hits(true);
    }

    fn render_hits(self: &Rc<Self>, reselect: bool) {
        self.rebuilding.set(true);
        clear_rows(&self.rows);
        let hits = self.hits.borrow();
        let selected = self.selected.borrow();
        if reselect
            && let Some(key) = selected.as_ref()
            && let Some(index) = hits.iter().position(|hit| key_of(&hit.target) == *key)
        {
            self.offset.set(index / PAGE_SIZE * PAGE_SIZE);
        }
        let offset = self
            .offset
            .get()
            .min(hits.len().saturating_sub(1) / PAGE_SIZE * PAGE_SIZE);
        self.offset.set(offset);
        self.batch.set_page(
            hits.iter()
                .skip(offset)
                .take(PAGE_SIZE)
                .map(|hit| hit.target.clone())
                .collect(),
        );
        let mut row_to_select = None;
        for (index, hit) in hits.iter().skip(offset).take(PAGE_SIZE).enumerate() {
            let check = self.batch.check(hit.target.clone(), &hit.name);
            let row = hit_row(hit, &check);
            self.rows.append(&row);
            if reselect
                && selected
                    .as_ref()
                    .is_some_and(|key| key_of(&hit.target) == *key)
            {
                self.rows.select_row(Some(&row));
                row_to_select = Some(index);
            }
        }
        self.previous.set_sensitive(offset > 0);
        self.next.set_sensitive(offset + PAGE_SIZE < hits.len());
        self.page_number.set_text(&format!(
            "{} / {}",
            offset / PAGE_SIZE + 1,
            hits.len().div_ceil(PAGE_SIZE).max(1)
        ));
        drop(selected);
        drop(hits);
        self.rebuilding.set(false);
        if let Some(row) = row_to_select {
            self.select(row, false);
        }
    }

    fn select(self: &Rc<Self>, row: usize, remember: bool) {
        let Some(hit) = self.hits.borrow().get(self.offset.get() + row).cloned() else {
            return;
        };
        let Some(space) = self.space() else { return };
        self.clear_preview();
        self.selected.replace(Some(key_of(&hit.target)));
        if hit.stale && !remember {
            self.local.show_loading(std::path::Path::new(&hit.name));
            self.local
                .show_error("此资料来自上次成功读取的离线索引。连接 SSH 后可以重新打开。");
            return;
        }
        match hit.target {
            model::Target::Local { root, file } => {
                let Some(view) = self.view.borrow().upgrade() else {
                    return;
                };
                let Some(hold) = view.hold(&file.full) else {
                    return;
                };
                self.local.show_loading(&file.full);
                self.local_marks
                    .select(space, root.clone(), file.full.clone());
                if remember {
                    view.remember_recent_local(space, root, file.full.clone(), file.identity);
                }
                let cancel = Cancellation::default();
                self.reading.replace(Some(cancel.clone()));
                let weak = Rc::downgrade(self);
                glib::spawn_future_local(async move {
                    let _hold = hold;
                    let job_cancel = cancel.clone();
                    let result =
                        gio::spawn_blocking(move || preview::load(space, &file, &job_cancel)).await;
                    let Some(pane) = weak.upgrade().filter(|_| cancel.check().is_ok()) else {
                        return;
                    };
                    pane.reading.take();
                    match result {
                        Ok(Ok(loaded)) => pane.local.show(loaded),
                        Ok(Err(message)) => pane.local.show_error(&message),
                        Err(_) => pane.local.show_error("无法读取本地文件。"),
                    }
                });
            }
            model::Target::Sftp { root, target } => {
                if let Some(remote) = self.remote_preview.get() {
                    self.details.set_visible_child_name("sftp");
                    remote.preview_result(root, target, remember);
                }
            }
        }
    }
}

fn key_of(target: &model::Target) -> FileKey {
    match target {
        model::Target::Local { file, .. } => FileKey::Local(file.full.clone()),
        model::Target::Sftp { root, target } => FileKey::Sftp(root.uri(), target.uri()),
    }
}

fn hit_row(hit: &model::Hit, check: &gtk::CheckButton) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_widget_name("jwm-knowledge-unified-file");
    let body = gtk::Box::new(gtk::Orientation::Vertical, 3);
    body.set_hexpand(true);
    body.set_margin_start(8);
    body.set_margin_end(8);
    body.set_margin_top(7);
    body.set_margin_bottom(7);
    let title = caption("jwm-knowledge-unified-file-name");
    title.set_text(&if hit.mark.starred || hit.project_mark.starred {
        format!("★ {}", hit.name)
    } else {
        hit.name.clone()
    });
    title.remove_css_class("dim-label");
    title.add_css_class("jwm-knowledge-row-title");
    body.append(&title);
    let origin = hit.source.label();
    let git = if hit.git_tracked {
        " · Git 已跟踪"
    } else {
        ""
    };
    let availability = if hit.stale { " · 离线索引" } else { "" };
    let description = caption("jwm-knowledge-unified-origin");
    description.set_text(&format!(
        "{origin}\n{} · {}{git}{availability}",
        hit.relative,
        hit.kind.label()
    ));
    description.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    description.set_lines(2);
    description.set_tooltip_text(Some(&format!("{origin}\n{}", hit.relative)));
    body.append(&description);
    let label = if hit.mark.label != AssetLabel::None {
        hit.mark.label
    } else {
        hit.project_mark.label
    };
    let note = if hit.mark.note.is_empty() {
        &hit.project_mark.note
    } else {
        &hit.mark.note
    };
    if label != AssetLabel::None || !note.is_empty() {
        let annotation = caption("jwm-knowledge-unified-annotation");
        annotation.set_text(&match (label, note.is_empty()) {
            (AssetLabel::None, _) => note.clone(),
            (_, true) => label.label().to_owned(),
            (_, false) => format!("{} · {note}", label.label()),
        });
        annotation.set_ellipsize(gtk::pango::EllipsizeMode::End);
        annotation.set_lines(2);
        body.append(&annotation);
    }
    if let Some(line) = hit.line {
        let snippet = caption("jwm-knowledge-unified-snippet");
        snippet.set_text(&format!("第 {line} 行  {}", hit.detail));
        snippet.set_ellipsize(gtk::pango::EllipsizeMode::End);
        snippet.set_lines(3);
        body.append(&snippet);
    }
    let contents = gtk::Box::new(gtk::Orientation::Horizontal, 3);
    contents.append(check);
    contents.append(&body);
    row.set_child(Some(&contents));
    row
}

fn coverage_text(entry: &model::Coverage) -> String {
    let mut text = format!("{} · 已浏览 {} 项", entry.source.label(), entry.observed);
    if entry.content_files != 0 {
        text.push_str(&format!(" · 已检查 {} 份正文", entry.content_files));
    }
    if entry.partial {
        text.push_str(" · 部分结果");
    }
    if entry.stale {
        text.push_str(" · 离线索引");
    }
    if entry.git_partial {
        text.push_str(" · Git 跟踪状态部分可用");
    }
    for error in &entry.errors {
        text.push_str("\n  ");
        text.push_str(error);
    }
    text
}

fn button(label: &str, name: &str) -> gtk::Button {
    let button = gtk::Button::with_label(label);
    button.set_widget_name(&format!("jwm-knowledge-unified-{name}"));
    button
}

fn limit_location_width(combo: &gtk::ComboBoxText) {
    for renderer in combo.cells() {
        if let Ok(text) = renderer.downcast::<gtk::CellRendererText>() {
            text.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            text.set_max_width_chars(28);
        }
    }
}

fn caption(name: &str) -> gtk::Label {
    let label = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .build();
    label.set_widget_name(name);
    label.add_css_class("dim-label");
    label
}

#[cfg(test)]
mod tests;
