//! In-window browsing and search across the space's local and SFTP grants.

mod actions;
mod batch;
mod compare;
mod export;
mod gallery;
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
    collections::HashMap,
    ffi::OsString,
    path::PathBuf,
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

const PAGE_SIZE: usize = 80;
const REFRESH_AFTER: Duration = Duration::from_secs(60);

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
    layout: ResultLayout,
    browse: model::Browse,
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum ResultLayout {
    #[default]
    List,
    Compact,
    Grouped,
    Gallery,
}

impl ResultLayout {
    const OPTIONS: [(Self, &'static str); 4] = [
        (Self::List, "列表"),
        (Self::Compact, "紧凑"),
        (Self::Grouped, "按项目分组"),
        (Self::Gallery, "画廊"),
    ];

    fn id(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Compact => "compact",
            Self::Grouped => "grouped",
            Self::Gallery => "gallery",
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        Self::OPTIONS
            .into_iter()
            .map(|(layout, _)| layout)
            .find(|layout| layout.id() == id)
    }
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

struct SourceStatus {
    observed: usize,
    stale: bool,
    partial: bool,
    failed: bool,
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
    list_layout: gtk::ComboBoxText,
    projects: gtk::ComboBoxText,
    folders: gtk::ComboBoxText,
    direct: gtk::CheckButton,
    since: gtk::ComboBoxText,
    navigation: RefCell<Vec<model::DirectorySummary>>,
    exact_case: gtk::CheckButton,
    tracked: gtk::CheckButton,
    submit: gtk::Button,
    cancel: gtk::Button,
    rows: gtk::ListBox,
    results: gtk::Stack,
    gallery: Rc<gallery::Gallery>,
    summary: gtk::Label,
    export_current: gtk::Button,
    coverage: gtk::Label,
    source_status: RefCell<HashMap<String, SourceStatus>>,
    previous: gtk::Button,
    next: gtk::Button,
    page_number: gtk::Label,
    batch: Rc<batch::Batch>,
    preview_tools: gtk::Box,
    earlier: gtk::Button,
    later: gtk::Button,
    expand: gtk::ToggleButton,
    dismiss: gtk::Button,
    preview_link: gtk::Button,
    actions: actions::Actions,
    header: gtk::Box,
    browse_column: gtk::Box,
    dismissed: Cell<bool>,
    fullscreen_acquired: Cell<bool>,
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
    last_scan: Cell<Option<Instant>>,
    scan: RefCell<Option<gio::Cancellable>>,
    reading: RefCell<Option<Cancellation>>,
    hits: RefCell<Vec<model::Hit>>,
    offset: Cell<usize>,
    selected: RefCell<Option<FileKey>>,
    preview_hit: RefCell<Option<model::Hit>>,
}

fn active_grants(view: &View, state: &TabState) -> Option<Grants> {
    let catalog = view.catalog.borrow();
    state
        .space
        .filter(|space| catalog.spaces.iter().any(|(id, _)| id == space))
        .map(|space| Grants {
            space,
            local: catalog.roots.clone(),
            sftp: catalog.remote_roots.clone(),
        })
}

fn granted_location(grants: &Grants, location: &Location) -> bool {
    match location {
        Location::Local | Location::All => true,
        Location::Sftp(uri) => grants.sftp.contains(uri) && RemoteLocation::parse(uri).is_some_and(|result| result.is_ok()),
    }
}

// Keep Local and the visible location chooser available without eagerly
// constructing the All/SFTP views for windows that only browse local files.
pub(super) struct DeferredPane {
    parent: glib::WeakRef<gtk::ApplicationWindow>,
    pages: glib::WeakRef<gtk::Stack>,
    locations: gtk::ComboBoxText,
    rebuilding: Cell<bool>,
    pane: OnceCell<Rc<Pane>>,
}

impl DeferredPane {
    pub(super) fn new(
        window: &gtk::ApplicationWindow,
        locations: gtk::ComboBoxText,
        pages: &gtk::Stack,
    ) -> Rc<Self> {
        limit_location_width(&locations);
        Rc::new(Self {
            parent: window.downgrade(),
            pages: pages.downgrade(),
            locations,
            rebuilding: Cell::new(false),
            pane: OnceCell::new(),
        })
    }

    fn ensure(&self, view: &Rc<View>) -> Option<&Rc<Pane>> {
        if let Some(pane) = self.pane.get() {
            return Some(pane);
        }
        let parent = self.parent.upgrade()?;
        let pages = self.pages.upgrade()?;
        Some(self.pane.get_or_init(|| {
            let pane = Pane::new(&parent, self.locations.clone(), &pages);
            pane.connect(view);
            pane
        }))
    }

    pub(super) fn connect(self: &Rc<Self>, view: &Rc<View>) {
        let weak = Rc::downgrade(self);
        let view = Rc::downgrade(view);
        self.locations.connect_changed(move |control| {
            let (Some(deferred), Some(view)) = (weak.upgrade(), view.upgrade()) else {
                return;
            };
            if deferred.rebuilding.get() || deferred.pane.get().is_some_and(|pane| pane.rebuilding.get()) {
                return;
            }
            let Some(id) = control.active_id() else {
                return;
            };
            let location = match id.as_str() {
                "local" => Location::Local,
                "all" => Location::All,
                uri => Location::Sftp(uri.to_owned()),
            };
            let Some(current) = view.current() else {
                return;
            };
            if location != Location::Local
                && !active_grants(&view, &current)
                    .is_some_and(|grants| granted_location(&grants, &location))
            {
                return;
            }
            let was_built = deferred.pane.get().is_some();
            let pane = if was_built || location != Location::Local {
                deferred.ensure(&view)
            } else {
                None
            };
            let Some(state) = view.update(|state| {
                state.location = location;
                state.ssh_folder = None;
            }) else {
                return;
            };
            if let Some(pane) = pane {
                if was_built {
                    pane.apply_location(&view, &state);
                } else {
                    pane.render_locations(&view, &state);
                }
            } else {
                view.layout.show_sources_page("local");
            }
            view.layout.hide_source_sidebar();
            if state.location == Location::Local && state.shows_source_files() {
                view.refresh_source_browser();
            }
        });
    }

    pub(super) fn render_locations(&self, view: &Rc<View>, state: &TabState) {
        let existing = self.pane.get();
        if let Some(pane) = existing {
            pane.render_locations(view, state);
            return;
        }
        let grants = active_grants(view, state);
        if state.location != Location::Local
            && grants.as_ref().is_some_and(|g| granted_location(g, &state.location))
            && let Some(pane) = self.ensure(view)
        {
            pane.render_locations(view, state);
            return;
        }
        self.rebuilding.set(true);
        self.locations.remove_all();
        self.locations.append(Some("local"), "本地来源");
        self.locations.append(Some("all"), "全部位置");
        if let Some(grants) = grants.as_ref() {
            for uri in &grants.sftp {
                if let Some(Ok(root)) = RemoteLocation::parse(uri) {
                    self.locations.append(Some(uri), &model::Source::Sftp(root).label());
                }
            }
        }
        self.locations.set_sensitive(grants.is_some());
        self.locations.set_active_id(Some("local"));
        self.rebuilding.set(false);
        view.layout.show_sources_page("local");
    }

    pub(super) fn refresh(&self) {
        if let Some(pane) = self.pane.get() {
            pane.refresh();
        }
    }

    pub(super) fn invalidate(&self) {
        if let Some(pane) = self.pane.get() {
            pane.invalidate();
        }
    }

    pub(super) fn stop(&self) {
        if let Some(pane) = self.pane.get() {
            pane.stop();
        }
    }

    pub(super) fn focus_query(&self, page: Option<&str>) -> bool {
        self.pane.get().is_some_and(|pane| pane.focus_query(page))
    }

    pub(super) fn marks_changed(&self, space: Option<SpaceId>) {
        if let Some(pane) = self.pane.get() {
            pane.marks_changed(space);
        }
    }

    pub(super) fn saved_preferences(&self, stored: &Preferences) -> Preferences {
        self.pane
            .get()
            .map_or_else(|| stored.clone(), |pane| pane.saved_preferences())
    }

    pub(super) fn saved_ssh_directory(&self, location: &Location) -> Option<model::Directory> {
        self.pane.get()?.saved_ssh_directory(location)
    }

    pub(super) fn reveal_remote(
        &self,
        view: &Rc<View>,
        root: RemoteLocation,
        target: RemoteLocation,
    ) {
        let uri = root.uri();
        let Some(state) = view.current() else {
            return;
        };
        if !active_grants(view, &state).is_some_and(|grants| grants.sftp.contains(&uri)) {
            view.status.set_text("该 SSH 目录已从当前空间移除。");
            return;
        }
        if let Some(pane) = self.ensure(view) {
            pane.reveal_remote(view, root, target);
        }
    }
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
        let header = gtk::Box::new(gtk::Orientation::Vertical, 8);
        page.append(&header);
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
        header.append(&search_row);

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
        let list_layout = super::combo("jwm-knowledge-unified-layout", "资料视图");
        for (layout, label) in ResultLayout::OPTIONS {
            list_layout.append(Some(layout.id()), label);
        }
        list_layout.set_active_id(Some(ResultLayout::List.id()));
        filters.insert(&list_layout, -1);
        let projects = super::combo("jwm-knowledge-unified-project", "项目");
        let folders = super::combo("jwm-knowledge-unified-folder", "资料文件夹");
        let since = super::combo("jwm-knowledge-unified-period", "修改时间");
        for (id, label) in [
            ("0", "不限时间"),
            ("1", "近 24 小时"),
            ("7", "近 7 天"),
            ("30", "近 30 天"),
        ] {
            since.append(Some(id), label);
        }
        let direct = gtk::CheckButton::with_label("仅当前目录");
        direct.set_widget_name("jwm-knowledge-unified-direct");
        for picker in [&projects, &folders] {
            limit_location_width(picker);
            filters.insert(picker, -1);
        }
        filters.insert(&since, -1);
        filters.insert(&direct, -1);
        let exact_case = gtk::CheckButton::with_label("区分大小写");
        let tracked = gtk::CheckButton::with_label("仅 Git 已跟踪");
        tracked.set_widget_name("jwm-knowledge-unified-tracked");
        filters.insert(&exact_case, -1);
        filters.insert(&tracked, -1);
        header.append(&filters);

        let summary = caption("jwm-knowledge-unified-summary");
        summary.set_hexpand(true);
        let coverage = caption("jwm-knowledge-unified-coverage");
        let summary_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let export_current = button("导出列表摘要…", "export-review");
        export_current.set_sensitive(false);
        summary_bar.append(&summary);
        summary_bar.append(&export_current);
        header.append(&summary_bar);
        let scope_details = gtk::Expander::builder()
            .label("来源覆盖与状态")
            .child(&coverage)
            .build();
        header.append(&scope_details);
        let batch = batch::Batch::new();
        header.append(batch.widget());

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
        let gallery = gallery::Gallery::new();
        let results = gtk::Stack::builder()
            .hhomogeneous(false)
            .vhomogeneous(false)
            .vexpand(true)
            .build();
        results.add_named(&list_scroll, Some("list"));
        results.add_named(gallery.widget(), Some("gallery"));
        list.append(&results);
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
        let preview_tools = gtk::Box::new(gtk::Orientation::Horizontal, 5);
        preview_tools.set_widget_name("jwm-knowledge-unified-preview-tools");
        let earlier = button("上一项", "preview-previous");
        let later = button("下一项", "preview-next");
        let expand = gtk::ToggleButton::with_label("全屏阅读");
        expand.set_widget_name("jwm-knowledge-unified-fullscreen");
        let preview_link = button("复制引用", "preview-reference");
        let actions = actions::Actions::new();
        let dismiss = button("关闭预览", "preview-close");
        preview_tools.append(&earlier);
        preview_tools.append(&later);
        preview_tools.append(&expand);
        preview_tools.append(&preview_link);
        preview_tools.append(actions.widget());
        preview_tools.append(&dismiss);
        preview_tools.set_visible(false);
        let reading = gtk::Box::new(gtk::Orientation::Vertical, 6);
        reading.append(&preview_tools);
        reading.append(&details);
        let split = gtk::Paned::builder()
            .orientation(gtk::Orientation::Horizontal)
            .start_child(&list)
            .end_child(&reading)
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
            list_layout,
            projects,
            folders,
            direct,
            since,
            navigation: RefCell::default(),
            exact_case,
            tracked,
            submit,
            cancel,
            rows,
            results,
            gallery,
            summary,
            export_current,
            coverage,
            source_status: RefCell::default(),
            previous,
            next,
            page_number,
            batch,
            preview_tools,
            earlier,
            later,
            expand,
            dismiss,
            preview_link,
            actions,
            header,
            browse_column: list,
            dismissed: Cell::default(),
            fullscreen_acquired: Cell::default(),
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
            last_scan: Cell::default(),
            scan: RefCell::default(),
            reading: RefCell::default(),
            hits: RefCell::default(),
            offset: Cell::default(),
            selected: RefCell::default(),
            preview_hit: RefCell::default(),
        })
    }

    pub(super) fn connect(self: &Rc<Self>, view: &Rc<View>) {
        self.view.replace(Rc::downgrade(view));
        self.batch.connect(self);
        self.gallery.connect(self);
        self.connect_preview_tools();
        self.actions.connect(self);
        let weak = Rc::downgrade(self);
        self.export_current.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                export::current(&pane);
            }
        });
        if let Some(parent) = self.parent.upgrade() {
            let weak = Rc::downgrade(self);
            parent.connect_is_active_notify(move |window| {
                if window.is_active()
                    && let Some(pane) = weak.upgrade().filter(|pane| {
                        *pane.location.borrow() == Location::All && pane.results.is_mapped()
                    })
                {
                    pane.refresh_if_stale();
                }
            });
        }
        let remote = remote_sources::Embedded::new(view);
        self.pages.add_named(remote.widget(), Some("sftp"));
        let _ = self.remote.set(remote);
        let embedded_preview = remote_sources::Embedded::new(view);
        self.details
            .add_named(embedded_preview.widget(), Some("sftp"));
        let _ = self.remote_preview.set(embedded_preview);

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
        for control in [
            &self.kind,
            &self.mode,
            &self.sort,
            &self.mark,
            &self.since,
            &self.folders,
        ] {
            let weak = Rc::downgrade(self);
            control.connect_changed(move |_| {
                if let Some(pane) = weak.upgrade().filter(|pane| !pane.rebuilding.get()) {
                    pane.submit();
                }
            });
        }
        for control in [&self.exact_case, &self.tracked, &self.direct] {
            let weak = Rc::downgrade(self);
            control.connect_toggled(move |_| {
                if let Some(pane) = weak.upgrade().filter(|pane| !pane.rebuilding.get()) {
                    pane.submit();
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.scope.connect_changed(move |_| {
            if let Some(pane) = weak.upgrade().filter(|pane| !pane.rebuilding.get()) {
                pane.render_navigation(&model::Browse::default());
                pane.submit();
            }
        });
        let weak = Rc::downgrade(self);
        self.projects.connect_changed(move |_| {
            if let Some(pane) = weak.upgrade().filter(|pane| !pane.rebuilding.get()) {
                pane.render_navigation(&model::Browse {
                    project: pane.directory(&pane.projects),
                    ..model::Browse::default()
                });
                pane.submit();
            }
        });
        let weak = Rc::downgrade(self);
        self.list_layout.connect_changed(move |_| {
            if let Some(pane) = weak.upgrade().filter(|pane| !pane.rebuilding.get()) {
                pane.change_layout();
            }
        });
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
        let grants = active_grants(view, state);
        if self.grants.borrow().as_ref() != grants.as_ref() {
            self.invalidate();
            if let Some(grants) = &grants
                && self.cached_space.replace(Some(grants.space)) != Some(grants.space)
            {
                self.cache.replace(model::Cache::default());
            }
            self.grants.replace(grants.clone());
            self.render_scope_options();
            if let Some(remote) = self.remote.get() {
                remote.refresh_saved_sources();
            }
        }
        self.render_location_options(&state.location);
        self.apply_location(view, state);
    }

    fn render_location_options(&self, location: &Location) {
        let rebuilding = self.rebuilding.replace(true);
        let grants = self.grants.borrow();
        self.locations.remove_all();
        self.locations.append(Some("local"), "本地来源");
        self.locations.append(Some("all"), "全部位置");
        if let Some(grants) = grants.as_ref() {
            for uri in &grants.sftp {
                if let Some(Ok(root)) = RemoteLocation::parse(uri) {
                    self.locations
                        .append(Some(uri), &self.source_title(&model::Source::Sftp(root)));
                }
            }
        }
        self.locations.set_sensitive(grants.is_some());
        self.locations.set_active_id(Some(match location {
            Location::Local => "local",
            Location::All => "all",
            Location::Sftp(uri) if grants.is_some() => uri,
            Location::Sftp(_) => "local",
        }));
        self.rebuilding.set(rebuilding);
    }

    fn render_scope_options(&self) {
        let rebuilding = self.rebuilding.replace(true);
        let selection = self.scope.active_id();
        self.scope.remove_all();
        self.scope.append(Some("all"), "查询全部位置");
        self.scope.append(Some("local"), "仅本地");
        self.scope.append(Some("sftp"), "仅 SSH");
        for source in self.source_grants() {
            self.scope
                .append(Some(&source.key()), &self.source_title(&source));
        }
        self.scope.set_active_id(Some("all"));
        if let Some(selection) = selection.as_deref()
            && !self.scope.set_active_id(Some(selection))
        {
            self.scope.append(Some(selection), "已移除的来源");
            self.scope.set_active_id(Some(selection));
        }
        self.rebuilding.set(rebuilding);
    }

    fn source_title(&self, source: &model::Source) -> String {
        let label = source.label();
        let status = self.source_status.borrow();
        let Some(status) = status.get(&source.key()) else {
            return label;
        };
        if status.stale {
            format!("{label} · {} · 缓存", status.observed)
        } else if status.failed && status.observed == 0 {
            format!("{label} · 不可用")
        } else if status.partial {
            format!("{label} · {} · 部分", status.observed)
        } else {
            format!("{label} · {}", status.observed)
        }
    }

    fn source_grants(&self) -> Vec<model::Source> {
        self.grants
            .borrow()
            .as_ref()
            .map_or_else(Vec::new, |grants| {
                let local = grants.local.iter().cloned().map(model::Source::Local);
                let ssh = grants
                    .sftp
                    .iter()
                    .filter_map(|uri| RemoteLocation::parse(uri)?.ok().map(model::Source::Sftp));
                local.chain(ssh).collect()
            })
    }

    fn directory(&self, picker: &gtk::ComboBoxText) -> Option<model::Directory> {
        model::Directory::from_key(&picker.active_id()?, &self.source_grants())
    }

    fn render_navigation(&self, browse: &model::Browse) {
        let rebuilding = self.rebuilding.replace(true);
        self.projects.remove_all();
        self.folders.remove_all();
        self.projects.append(Some("all"), "全部项目");
        self.folders.append(Some("all"), "所有文件夹");
        let nav = self.navigation.borrow();
        for entry in nav.iter() {
            let directory = &entry.directory;
            let key = directory.key();
            if entry.project {
                self.projects.append(
                    Some(&key),
                    &format!("{} · {}", directory.label(), entry.files),
                );
            }
            if browse.project.as_ref().is_none_or(|project| {
                project.source == directory.source
                    && directory.relative.starts_with(&project.relative)
            }) {
                let count = if browse.direct_only {
                    entry.direct_files
                } else {
                    entry.files
                };
                self.folders
                    .append(Some(&key), &format!("{} · {count}", directory.label()));
            }
        }
        for (picker, directory) in [
            (&self.projects, &browse.project),
            (&self.folders, &browse.folder),
        ] {
            picker.set_active_id(Some("all"));
            if let Some(directory) = directory {
                let key = directory.key();
                if !picker.set_active_id(Some(&key)) {
                    picker.append(Some(&key), &directory.label());
                    picker.set_active_id(Some(&key));
                }
            }
        }
        self.rebuilding.set(rebuilding);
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
            self.gallery.clear();
            self.exit_fullscreen();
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
                } else if changed && !self.refresh_if_stale() {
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
                    if let Some(folder) = state.ssh_folder.as_deref() {
                        remote.open_saved_directory(root, folder);
                    } else {
                        remote.open_saved_root(root);
                    }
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
        self.list_layout
            .set_active_id(Some(preferences.layout.id()));
        self.mode.set_active_id(Some(if preferences.content {
            "content"
        } else {
            "filename"
        }));
        self.exact_case.set_active(preferences.exact_case);
        self.tracked.set_active(preferences.tracked);
        self.direct.set_active(preferences.browse.direct_only);
        self.since
            .set_active_id(Some(&preferences.browse.age_days.to_string()));
        self.render_navigation(&preferences.browse);
        self.rebuilding.set(false);
    }

    fn space(&self) -> Option<SpaceId> {
        self.grants.borrow().as_ref().map(|grants| grants.space)
    }

    fn submit(self: &Rc<Self>) {
        let Some(view) = self.view.borrow().upgrade() else {
            return;
        };
        let preferences = self.saved_preferences();
        if view
            .update(|state| state.unified_preferences = preferences.clone())
            .is_some()
        {
            self.scan(preferences, false);
        }
    }

    fn result_layout(&self) -> ResultLayout {
        self.list_layout
            .active_id()
            .and_then(|id| ResultLayout::from_id(&id))
            .unwrap_or_default()
    }

    fn connect_preview_tools(self: &Rc<Self>) {
        for (control, step) in [(&self.earlier, -1), (&self.later, 1)] {
            let weak = Rc::downgrade(self);
            control.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.step_preview(step);
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.dismiss.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.dismiss_preview();
            }
        });
        let weak = Rc::downgrade(self);
        self.expand.connect_toggled(move |button| {
            if let Some(pane) = weak.upgrade() {
                pane.expand_preview(button.is_active());
            }
        });
        let weak = Rc::downgrade(self);
        self.preview_link.connect_clicked(move |button| {
            if let Some(pane) = weak.upgrade()
                && let Some(index) = pane.preview_index()
                && let Some(hit) = pane.hits.borrow().get(index)
            {
                let name = hit
                    .name
                    .replace('\\', "\\\\")
                    .replace(['\r', '\n'], " ")
                    .replace('[', "\\[")
                    .replace(']', "\\]");
                button
                    .clipboard()
                    .set_text(&format!("[{name}](<{}>)", hit.target.key()));
            }
        });
        let weak = Rc::downgrade(self);
        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape
                && let Some(pane) = weak.upgrade()
                && pane.preview_index().is_some()
            {
                if pane.expand.is_active() {
                    pane.exit_fullscreen();
                } else {
                    pane.dismiss_preview();
                }
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        if let Some(reading) = self.details.parent() {
            reading.add_controller(keys);
        }
    }

    fn preview_index(&self) -> Option<usize> {
        let selected = self.selected.borrow();
        let key = selected.as_ref()?;
        self.hits
            .borrow()
            .iter()
            .position(|hit| key_of(&hit.target) == *key)
    }

    fn sync_preview_tools(&self) {
        let index = self.preview_index();
        self.preview_tools.set_visible(index.is_some());
        self.earlier
            .set_sensitive(index.is_some_and(|index| index > 0));
        self.later
            .set_sensitive(index.is_some_and(|index| index + 1 < self.hits.borrow().len()));
    }

    fn step_preview(self: &Rc<Self>, step: isize) {
        let Some(index) = self
            .preview_index()
            .and_then(|index| index.checked_add_signed(step))
            .filter(|&index| index < self.hits.borrow().len())
        else {
            return;
        };
        let offset = index / PAGE_SIZE * PAGE_SIZE;
        if self.offset.replace(offset) != offset {
            self.draw_hits(false, false);
        }
        if let Some(row) = self.rows.row_at_index((index - offset) as i32) {
            self.rows.select_row(Some(&row));
        }
    }

    fn dismiss_preview(&self) {
        self.exit_fullscreen();
        self.clear_preview();
        self.dismissed.set(true);
        self.selected.take();
        self.rows.unselect_all();
        self.gallery.select(None);
        self.sync_preview_tools();
    }

    fn expand_preview(&self, expand: bool) {
        self.header.set_visible(!expand);
        self.browse_column.set_visible(!expand);
        self.expand.set_label(if expand {
            "退出全屏"
        } else {
            "全屏阅读"
        });
        if let Some(parent) = self.parent.upgrade() {
            if expand && !parent.is_fullscreen() {
                self.fullscreen_acquired.set(true);
                parent.fullscreen();
            } else if !expand && self.fullscreen_acquired.replace(false) {
                parent.unfullscreen();
            }
        }
    }

    fn exit_fullscreen(&self) {
        if self.expand.is_active() {
            self.expand.set_active(false);
        }
    }

    fn change_layout(self: &Rc<Self>) {
        let layout = self.result_layout();
        if let Some(view) = self.view.borrow().upgrade() {
            view.update(|state| state.unified_preferences.layout = layout);
        }
        if let Some(requested) = self.requested.borrow_mut().as_mut() {
            requested.layout = layout;
        }
        self.order_hits(layout);
        self.draw_hits(true, false);
    }

    fn order_hits(&self, layout: ResultLayout) {
        let mut hits = self.hits.borrow_mut();
        let sort = self
            .requested
            .borrow()
            .as_ref()
            .map(|request| request.sort)
            .unwrap_or_default();
        model::sort_hits(&mut hits, sort);
        if layout == ResultLayout::Grouped {
            hits.sort_by_cached_key(project_key);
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

    fn refresh_if_stale(self: &Rc<Self>) -> bool {
        if self.scan.borrow().is_some()
            || self
                .last_scan
                .get()
                .is_some_and(|checked| checked.elapsed() < REFRESH_AFTER)
        {
            return false;
        }
        let Some(settings) = self.requested.borrow().clone() else {
            return false;
        };
        self.scan(settings, true);
        true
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
        if let Some(state) = view.update(|state| {
            state.location = Location::Sftp(uri);
            state.ssh_folder = None;
        }) {
            self.render_locations(view, &state);
            if let Some(remote) = self.remote.get() {
                remote.reveal_hit(root, target);
            }
        }
    }

    pub(super) fn saved_ssh_directory(&self, location: &Location) -> Option<model::Directory> {
        let Location::Sftp(expected) = location else {
            return None;
        };
        let (uri, relative) = self.remote.get()?.current_directory()?;
        if &uri != expected {
            return None;
        }
        Some(model::Directory {
            source: model::Source::Sftp(RemoteLocation::parse(&uri)?.ok()?),
            relative,
        })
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
        self.preview_hit.take();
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
        self.exit_fullscreen();
        self.cancel_scan();
        self.clear_preview();
        self.batch.reset();
        self.gallery.clear();
        self.navigation.borrow_mut().clear();
        self.source_status.borrow_mut().clear();
        self.dismissed.set(false);
        self.requested.take();
        self.last_scan.set(None);
        self.hits.borrow_mut().clear();
        self.export_current.set_sensitive(false);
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
        let preserve_selection =
            preserve_selection && self.requested.borrow().as_ref() == Some(&settings);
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
            browse: settings.browse,
        };
        let weak = Rc::downgrade(self);
        let cache = self.cache.borrow().clone();
        glib::spawn_future_local(async move {
            let result = model::scan_with_progress(
                space,
                &parent,
                &request,
                &cancel,
                &cache,
                |outcome, pending| {
                    if let Some(pane) = weak.upgrade().filter(|pane| {
                        !cancel.is_cancelled() && pane.scan.borrow().as_ref() == Some(&cancel)
                    }) {
                        pane.show_outcome(outcome, pending);
                    }
                },
            )
            .await;
            let Some(pane) = weak.upgrade().filter(|pane| {
                !cancel.is_cancelled() && pane.scan.borrow().as_ref() == Some(&cancel)
            }) else {
                return;
            };
            pane.scan.take();
            pane.cancel.set_visible(false);
            match result {
                Ok(outcome) => pane.show_outcome(outcome, 0),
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
        if !preserve_selection {
            self.clear_preview();
            self.selected.take();
            self.dismissed.set(false);
            self.offset.set(0);
            self.hits.borrow_mut().clear();
            self.render_hits(false);
        }
    }

    fn show_outcome(self: &Rc<Self>, outcome: model::Outcome, pending: usize) {
        if pending == 0 {
            self.last_scan.set(Some(Instant::now()));
        }
        let selected_present = self.selected.borrow().as_ref().is_some_and(|selected| {
            outcome
                .hits
                .iter()
                .any(|hit| key_of(&hit.target) == *selected)
        });
        let authorized_preview = self
            .preview_hit
            .borrow()
            .as_ref()
            .is_some_and(|previous| outcome.authorized.contains(&previous.source));
        let keep_preview = self.preview_hit.borrow().as_ref().is_some_and(|previous| {
            authorized_preview
                && match outcome
                    .hits
                    .iter()
                    .find(|hit| key_of(&hit.target) == key_of(&previous.target))
                {
                    Some(current) => same_source_version(previous, current),
                    None => pending != 0,
                }
        });
        if self.preview_hit.borrow().is_some() && !keep_preview {
            self.clear_preview();
            if !authorized_preview || (pending == 0 && !selected_present) {
                self.selected.take();
            }
        }
        if !self.dismissed.get()
            && self.selected.borrow().is_none()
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
        if pending != 0 {
            summary.push_str(&format!(" · 正在读取 {pending} 个位置"));
        }
        if partial != 0 {
            summary.push_str(&format!(" · {partial} 个位置覆盖不完整"));
        } else if outcome.truncated {
            summary.push_str(" · 结果已截断");
        }
        self.summary.set_text(&summary);
        {
            let mut status = self.source_status.borrow_mut();
            for entry in &outcome.coverage {
                status.insert(
                    entry.source.key(),
                    SourceStatus {
                        observed: entry.observed,
                        stale: entry.stale,
                        partial: entry.partial || entry.git_partial,
                        failed: !entry.errors.is_empty(),
                    },
                );
            }
        }
        self.render_location_options(&self.location.borrow());
        self.render_scope_options();
        self.coverage.set_text(
            &outcome
                .coverage
                .iter()
                .map(coverage_text)
                .collect::<Vec<_>>()
                .join("\n"),
        );
        self.navigation.replace(outcome.navigation);
        if let Some(settings) = self.requested.borrow().as_ref() {
            self.render_navigation(&settings.browse);
        }
        self.hits.replace(outcome.hits);
        if self.result_layout() == ResultLayout::Grouped {
            self.order_hits(ResultLayout::Grouped);
        }
        self.draw_hits(true, !keep_preview);
    }

    fn render_hits(self: &Rc<Self>, reselect: bool) {
        self.draw_hits(reselect, true);
    }

    fn draw_hits(self: &Rc<Self>, reselect: bool, open_preview: bool) {
        let layout = self.result_layout();
        self.rebuilding.set(true);
        clear_rows(&self.rows);
        let hits = self.hits.borrow();
        self.export_current.set_sensitive(!hits.is_empty());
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
        let page = &hits[offset..(offset + PAGE_SIZE).min(hits.len())];
        self.batch
            .set_page(page.iter().map(|hit| hit.target.clone()).collect());
        let mut row_to_select = None;
        let mut group = None;
        for (index, hit) in page.iter().enumerate() {
            let check = self.batch.check(hit.target.clone(), &hit.name);
            let row = hit_row(hit, &check, layout == ResultLayout::Compact);
            self.rows.append(&row);
            if layout == ResultLayout::Grouped {
                let key = project_key(hit);
                if group.as_ref() != Some(&key) {
                    let project = key
                        .2
                        .as_deref()
                        .map(jwm_file_core::display_native_name)
                        .unwrap_or_else(|| "来源根目录".into());
                    let header = super::section_heading(&format!("{project} · {}", key.0));
                    header.set_widget_name("jwm-knowledge-unified-project-header");
                    row.set_header(Some(&header));
                    group = Some(key);
                }
            }
            if reselect
                && selected
                    .as_ref()
                    .is_some_and(|key| key_of(&hit.target) == *key)
            {
                self.rows.select_row(Some(&row));
                row_to_select = Some(index);
            }
        }
        if layout == ResultLayout::Gallery
            && let Some(space) = self.space()
        {
            self.results.set_visible_child_name("gallery");
            self.gallery.render(space, page, &self.batch, row_to_select);
        } else {
            self.gallery.clear();
            self.results.set_visible_child_name("list");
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
        if open_preview && let Some(row) = row_to_select {
            self.select(row, false);
        }
        self.sync_preview_tools();
    }

    fn select(self: &Rc<Self>, row: usize, remember: bool) {
        let Some(hit) = self.hits.borrow().get(self.offset.get() + row).cloned() else {
            return;
        };
        let Some(space) = self.space() else { return };
        self.clear_preview();
        self.preview_hit.replace(Some(hit.clone()));
        self.dismissed.set(false);
        self.gallery.select(Some(row));
        self.selected.replace(Some(key_of(&hit.target)));
        self.sync_preview_tools();
        if hit.stale && !remember {
            self.local.show_loading(std::path::Path::new(&hit.name));
            self.local
                .show_error("此资料来自上次成功读取的离线索引。连接 SSH 后可以重新打开。");
            return;
        }
        let passage = hit.passage;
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
                    let result = gio::spawn_blocking(move || {
                        preview::load_with_passage(space, &file, passage.as_ref(), &job_cancel)
                    })
                    .await;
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
                    remote.preview_result(root, target, remember, passage);
                }
            }
        }
    }
}

fn same_source_version(previous: &model::Hit, current: &model::Hit) -> bool {
    if previous.source != current.source
        || previous.kind != current.kind
        || current.stale
        || previous.modified != current.modified
        || previous.bytes != current.bytes
    {
        return false;
    }
    match (&previous.target, &current.target) {
        (
            model::Target::Local { file: previous, .. },
            model::Target::Local { file: current, .. },
        ) => {
            previous.root_identity == current.root_identity
                && previous.parent_identity == current.parent_identity
                && previous.identity == current.identity
        }
        (
            model::Target::Sftp {
                target: previous, ..
            },
            model::Target::Sftp {
                target: current, ..
            },
        ) => previous == current,
        _ => false,
    }
}

fn key_of(target: &model::Target) -> FileKey {
    match target {
        model::Target::Local { file, .. } => FileKey::Local(file.full.clone()),
        model::Target::Sftp { root, target } => FileKey::Sftp(root.uri(), target.uri()),
    }
}

fn project_key(hit: &model::Hit) -> (String, String, Option<OsString>) {
    let relative = match &hit.target {
        model::Target::Local { file, .. } => Some(file.relative.as_path()),
        model::Target::Sftp {
            root: RemoteLocation::Sftp { path: root, .. },
            target: RemoteLocation::Sftp { path: target, .. },
        } => target.strip_prefix(root).ok(),
        _ => None,
    };
    let project = relative
        .and_then(std::path::Path::parent)
        .and_then(|parent| parent.components().next())
        .map(|component| component.as_os_str().to_os_string());
    (hit.source.label(), hit.source.key(), project)
}

fn hit_row(hit: &model::Hit, check: &gtk::CheckButton, compact: bool) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_widget_name("jwm-knowledge-unified-file");
    let body = gtk::Box::new(gtk::Orientation::Vertical, 3);
    body.set_hexpand(true);
    body.set_margin_start(8);
    body.set_margin_end(8);
    body.set_margin_top(if compact { 4 } else { 7 });
    body.set_margin_bottom(if compact { 4 } else { 7 });
    let title = caption("jwm-knowledge-unified-file-name");
    title.set_text(&if hit.mark.starred || hit.project_mark.starred {
        format!("★ {}", hit.name)
    } else {
        hit.name.clone()
    });
    title.remove_css_class("dim-label");
    title.add_css_class("jwm-knowledge-row-title");
    if compact {
        title.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        title.set_lines(1);
        title.set_tooltip_text(Some(&format!("{}\n{}", hit.source.label(), hit.relative)));
    }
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
    description.set_visible(!compact);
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
    if !compact && (label != AssetLabel::None || !note.is_empty()) {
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
    if !compact && let Some(passage) = &hit.passage {
        let snippet = caption("jwm-knowledge-unified-snippet");
        snippet.set_text(&format!("第 {} 行 · {}", passage.line, passage.snippet));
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
