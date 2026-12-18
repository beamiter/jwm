//! Browse and preview files directly inside authorized Knowledge source roots.

mod batch;
pub(in crate::knowledge_ui) mod catalog;
pub(in crate::knowledge_ui) mod gallery;
mod navigation;
#[cfg(test)]
mod performance;
pub(in crate::knowledge_ui) mod preview;
mod projects;
pub(in crate::knowledge_ui) mod tools;
pub(in crate::knowledge_ui) mod tracked;

use super::{
    Job, TabState, View, asset_marks, clear_rows, display_path, error_text, image, media, pdf,
    scroll, supports_source,
};
use catalog::{
    BrowseScope, FileCategory, FilenameQuery, SortOrder, SourceFile, project_path, scan_roots,
    sort_files,
};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::Cancellation;
use jwm_knowledge::{
    code_workspace, image_workspace, media_workspace, pdf_workspace,
    store::{Root, SpaceId, Store},
    text_workspace,
};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    rc::Rc,
    time::SystemTime,
};

const PAGE_SIZE: usize = 80;
const DEFER_FILTER_AT: usize = 2_000;
const FILTER_DELAY: std::time::Duration = std::time::Duration::from_millis(80);

#[derive(Clone)]
pub(super) struct Preferences {
    kind: FileCategory,
    order: SortOrder,
    filter: String,
    selected: Option<PathBuf>,
    scope: BrowseScope,
    mark_filter: String,
    layout: String,
    gallery_large: bool,
    dismissed: bool,
    git_tracked: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            kind: FileCategory::All,
            order: SortOrder::RecentlyAdded,
            filter: String::new(),
            selected: None,
            scope: BrowseScope::default(),
            mark_filter: String::new(),
            layout: "list".into(),
            gallery_large: false,
            dismissed: false,
            git_tracked: false,
        }
    }
}

impl Preferences {
    pub(super) fn reset_location(&mut self) {
        self.kind = FileCategory::All;
        self.filter.clear();
        self.selected = None;
        self.scope = BrowseScope::default();
        self.mark_filter.clear();
        self.dismissed = false;
        self.git_tracked = false;
    }

    pub(super) fn focus_folder(&mut self, folder: Option<PathBuf>) {
        self.scope.folder = folder;
    }

    pub(super) fn active_filter_count(&self) -> usize {
        usize::from(self.kind != FileCategory::All)
            + usize::from(self.order != SortOrder::RecentlyAdded)
            + usize::from(self.scope.project.is_some())
            + usize::from(self.scope.direct_only)
            + usize::from(self.scope.age_days != 0)
            + usize::from(!self.mark_filter.is_empty())
            + usize::from(self.layout != "list")
    }

    pub(super) fn to_json(&self) -> serde_json::Value {
        let encode = |path: &Option<PathBuf>| {
            path.as_deref().map(|path| {
                path.as_os_str()
                    .as_bytes()
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>()
            })
        };
        serde_json::json!({
            "kind": self.kind.id(), "order": self.order.id(), "filter": self.filter,
            "project": encode(&self.scope.project), "folder": encode(&self.scope.folder),
            "direct_only": self.scope.direct_only, "age_days": self.scope.age_days,
            "mark": self.mark_filter, "layout": self.layout,
            "gallery_large": self.gallery_large,
            "git_tracked": self.git_tracked,
        })
    }

    pub(super) fn from_json(value: &serde_json::Value) -> Option<Self> {
        let decode = |name| -> Option<Option<PathBuf>> {
            let value = value.get(name)?;
            if value.is_null() {
                return Some(None);
            }
            let hex = value.as_str()?;
            if hex.len() % 2 != 0 || hex.len() > 8192 {
                return None;
            }
            let bytes = hex
                .as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
                .collect::<Option<Vec<_>>>()?;
            let path = PathBuf::from(OsString::from_vec(bytes));
            (path.is_absolute()
                && !path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir)))
            .then_some(Some(path))
        };
        let kind = FileCategory::ALL.into_iter().find(|kind| {
            value.get("kind").and_then(serde_json::Value::as_str) == Some(kind.id())
        })?;
        let order = SortOrder::ALL.into_iter().find(|order| {
            value.get("order").and_then(serde_json::Value::as_str) == Some(order.id())
        })?;
        let filter = value.get("filter")?.as_str()?.to_owned();
        if filter.len() > 4096 {
            return None;
        }
        let mark_filter = value.get("mark")?.as_str()?.to_owned();
        if !["", "starred", "important", "todo", "noted", "done"].contains(&mark_filter.as_str()) {
            return None;
        }
        let layout = value.get("layout")?.as_str()?.to_owned();
        if !["list", "compact", "grouped", "gallery"].contains(&layout.as_str()) {
            return None;
        }
        let age_days = u32::try_from(value.get("age_days")?.as_u64()?).ok()?;
        if ![0, 1, 7, 30].contains(&age_days) {
            return None;
        }
        Some(Self {
            kind,
            order,
            filter,
            mark_filter,
            layout,
            gallery_large: value
                .get("gallery_large")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            git_tracked: value
                .get("git_tracked")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            scope: BrowseScope {
                project: decode("project")?,
                folder: decode("folder")?,
                direct_only: value.get("direct_only")?.as_bool()?,
                age_days,
            },
            ..Self::default()
        })
    }
}

#[derive(PartialEq, Eq)]
struct Scope {
    space: SpaceId,
    roots: Vec<Root>,
}

#[derive(PartialEq, Eq)]
struct NavigationKey {
    epoch: u64,
    project: Option<PathBuf>,
    folder: Option<PathBuf>,
}

pub(super) struct Pane {
    page: gtk::Box,
    kind: gtk::ComboBoxText,
    sort: gtk::ComboBoxText,
    project: gtk::ComboBoxText,
    project_picker: gtk::Button,
    folder: gtk::ComboBoxText,
    folder_path: gtk::Entry,
    folder_completion: gtk::ListStore,
    up: gtk::Button,
    folder_mark: gtk::Button,
    direct_only: gtk::CheckButton,
    time: gtk::ComboBoxText,
    mark_filter: gtk::ComboBoxText,
    layout: gtk::ComboBoxText,
    gallery_large: gtk::CheckButton,
    filter: gtk::Entry,
    filter_drawer_toggle: gtk::ToggleButton,
    filter_timer: RefCell<Option<glib::SourceId>>,
    summary: gtk::Label,
    tracked: tracked::Pane,
    list: gtk::ListBox,
    presentation: gtk::Stack,
    gallery: Rc<gallery::Pane>,
    batch: Rc<batch::Pane>,
    pages: gtk::Box,
    page_label: gtk::Label,
    previous: gtk::Button,
    next: gtk::Button,
    offset: Cell<usize>,
    scope: RefCell<Option<Scope>>,
    files: RefCell<Vec<SourceFile>>,
    visible: RefCell<Vec<usize>>,
    filtered: RefCell<Vec<usize>>,
    projects: RefCell<Vec<PathBuf>>,
    folders: RefCell<Vec<PathBuf>>,
    navigation: RefCell<Option<NavigationKey>>,
    directories: RefCell<navigation::Directories>,
    truncated: Cell<bool>,
    git_partial: Cell<bool>,
    rendered: Cell<bool>,
    updating: Cell<bool>,
    epoch: Cell<u64>,
    cancel: RefCell<Option<Cancellation>>,
    reader: gtk::Stack,
    preview: preview::Pane,
    collect: gtk::Button,
    marks: Rc<asset_marks::Pane>,
    tools: tools::Pane,
    preview_epoch: Cell<u64>,
    preview_cancel: RefCell<Option<Cancellation>>,
}

impl Pane {
    pub(super) fn new() -> Self {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 6);
        page.set_widget_name("jwm-knowledge-source-browser");
        let kind = gtk::ComboBoxText::new();
        kind.set_widget_name("jwm-knowledge-source-kind");
        kind.set_hexpand(true);
        crate::browser_chrome::accessible_text(&kind, "文件类型", None);
        for category in FileCategory::ALL {
            kind.append(Some(category.id()), category.label());
        }
        kind.set_active_id(Some(FileCategory::All.id()));
        let sort = gtk::ComboBoxText::new();
        sort.set_widget_name("jwm-knowledge-source-sort");
        sort.set_hexpand(true);
        sort.set_tooltip_text(Some(
            "最近加入按文件创建时间排序，文件系统未提供创建时间时使用修改时间",
        ));
        crate::browser_chrome::accessible_text(&sort, "文件排序", None);
        for order in SortOrder::ALL {
            sort.append(Some(order.id()), order.label());
        }
        sort.set_active_id(Some("recently-added"));
        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        controls.append(&kind);
        controls.append(&sort);

        let project = gtk::ComboBoxText::new();
        project.set_widget_name("jwm-knowledge-source-project");
        project.set_hexpand(true);
        crate::browser_chrome::accessible_text(&project, "项目", None);
        project.append_text("全部项目");
        project.set_active(Some(0));
        let project_picker = projects::button();
        let project_controls = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        project_controls.append(&project);
        project_controls.append(&project_picker);

        let folder = gtk::ComboBoxText::new();
        folder.set_widget_name("jwm-knowledge-source-folder");
        folder.set_hexpand(true);
        crate::browser_chrome::accessible_text(&folder, "浏览文件夹", None);
        let up = gtk::Button::from_icon_name("go-up-symbolic");
        up.set_widget_name("jwm-knowledge-source-up");
        up.set_tooltip_text(Some("返回上一级文件夹"));
        crate::browser_chrome::accessible_text(&up, "上一级文件夹", None);
        let folders = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let folder_mark = gtk::Button::from_icon_name("document-properties-symbolic");
        folder_mark.set_widget_name("jwm-knowledge-source-folder-mark");
        folder_mark.set_tooltip_text(Some("当前项目或目录的标记与备注"));
        crate::browser_chrome::accessible_text(&folder_mark, "目录标记与备注", None);
        folders.append(&up);
        folders.append(&folder);
        folders.append(&folder_mark);

        let folder_path = gtk::Entry::builder()
            .placeholder_text("输入目录路径，按 Enter 打开…")
            .width_chars(6)
            .hexpand(true)
            .build();
        folder_path.set_widget_name("jwm-knowledge-source-folder-path");
        crate::browser_chrome::accessible_text(&folder_path, "知识库文件夹路径", None);
        let folder_completion = gtk::ListStore::new(&[String::static_type()]);
        let completion = gtk::EntryCompletion::builder()
            .model(&folder_completion)
            .text_column(0)
            .minimum_key_length(1)
            .inline_completion(false)
            .popup_completion(true)
            .build();
        folder_path.set_completion(Some(&completion));

        let direct_only = gtk::CheckButton::with_label("仅当前目录");
        direct_only.set_widget_name("jwm-knowledge-source-direct-only");
        let time = gtk::ComboBoxText::new();
        time.set_widget_name("jwm-knowledge-source-time");
        crate::browser_chrome::accessible_text(&time, "修改时间范围", None);
        for (id, label) in [
            ("0", "全部时间"),
            ("1", "24 小时内"),
            ("7", "近 7 天"),
            ("30", "近 30 天"),
        ] {
            time.append(Some(id), label);
        }
        time.set_active_id(Some("0"));
        time.set_hexpand(true);
        let filters = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        filters.append(&direct_only);
        filters.append(&time);

        let mark_filter = gtk::ComboBoxText::new();
        mark_filter.set_widget_name("jwm-knowledge-source-mark");
        crate::browser_chrome::accessible_text(&mark_filter, "收藏与标记筛选", None);
        for (id, name) in [
            ("", "全部标记"),
            ("starred", "仅看收藏"),
            ("important", "重点跟进"),
            ("todo", "待复盘"),
            ("noted", "有备注"),
            ("done", "已归档"),
        ] {
            mark_filter.append(Some(id), name);
        }
        mark_filter.set_active(Some(0));
        let layout = gtk::ComboBoxText::new();
        layout.set_widget_name("jwm-knowledge-source-layout");
        crate::browser_chrome::accessible_text(&layout, "资料视图", None);
        for (id, name) in [
            ("list", "详细列表"),
            ("compact", "紧凑列表"),
            ("grouped", "按项目分组"),
            ("gallery", "缩略图画廊"),
        ] {
            layout.append(Some(id), name);
        }
        layout.set_active_id(Some("list"));
        mark_filter.set_hexpand(true);
        layout.set_hexpand(true);
        let view_controls = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        view_controls.append(&mark_filter);
        view_controls.append(&layout);
        let gallery_large = gtk::CheckButton::with_label("大图");
        gallery_large.set_widget_name("jwm-knowledge-gallery-large");
        gallery_large.set_visible(false);
        view_controls.append(&gallery_large);

        let filter = gtk::Entry::builder()
            .placeholder_text("搜索文件名或路径，可用 dir:reports…")
            .hexpand(true)
            .width_chars(6)
            .build();
        filter.set_widget_name("jwm-knowledge-source-filter");
        crate::browser_chrome::accessible_text(&filter, "按文件名筛选来源目录中的文件", None);

        let filter_drawer_toggle = gtk::ToggleButton::with_label("筛选");
        filter_drawer_toggle.set_widget_name("jwm-knowledge-source-filters-toggle");
        filter_drawer_toggle.set_tooltip_text(Some("展开或收起类型、排序、项目、时间与标记筛选"));
        crate::browser_chrome::accessible_text(&filter_drawer_toggle, "展开或收起高级筛选", None);

        let search_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        search_row.append(&filter);
        search_row.append(&filter_drawer_toggle);
        page.append(&search_row);
        page.append(&folders);

        let filter_drawer = gtk::Box::new(gtk::Orientation::Vertical, 6);
        filter_drawer.add_css_class("jwm-knowledge-filter-drawer");
        filter_drawer.append(&controls);
        filter_drawer.append(&project_controls);
        filter_drawer.append(&folder_path);
        filter_drawer.append(&filters);
        filter_drawer.append(&view_controls);

        let filter_revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideDown)
            .transition_duration(160)
            .reveal_child(false)
            .child(&filter_drawer)
            .build();
        {
            let revealer = filter_revealer.clone();
            filter_drawer_toggle.connect_toggled(move |btn| {
                revealer.set_reveal_child(btn.is_active());
            });
        }
        page.append(&filter_revealer);

        let summary = gtk::Label::builder()
            .single_line_mode(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .xalign(0.0)
            .build();
        summary.set_widget_name("jwm-knowledge-source-summary");
        summary.add_css_class("dim-label");
        page.append(&summary);
        let tracked = tracked::Pane::new();
        page.append(tracked.widget());
        let batch = batch::Pane::new();
        page.append(batch.widget());

        let list = gtk::ListBox::new();
        list.set_widget_name("jwm-knowledge-source-files");
        list.add_css_class("jwm-knowledge-list");
        list.set_activate_on_single_click(false);
        let gallery = gallery::Pane::new();
        let presentation = gtk::Stack::builder()
            .vexpand(true)
            .hhomogeneous(false)
            .vhomogeneous(false)
            .build();
        presentation.add_named(&scroll(&list), Some("list"));
        presentation.add_named(gallery.widget(), Some("gallery"));
        page.append(&presentation);

        let previous = gtk::Button::from_icon_name("go-previous-symbolic");
        previous.set_widget_name("jwm-knowledge-source-previous-page");
        let next = gtk::Button::from_icon_name("go-next-symbolic");
        next.set_widget_name("jwm-knowledge-source-next-page");
        for (button, label) in [(&previous, "上一页来源文件"), (&next, "下一页来源文件")]
        {
            crate::browser_chrome::accessible_text(button, label, None);
            button.set_tooltip_text(Some(label));
        }
        let page_label = gtk::Label::builder().hexpand(true).build();
        let pages = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        pages.append(&previous);
        pages.append(&page_label);
        pages.append(&next);
        pages.set_visible(false);
        page.append(&pages);

        let preview = preview::Pane::new();
        let collect = gtk::Button::with_label("收藏并阅读");
        collect.set_widget_name("jwm-knowledge-source-collect");
        collect.set_halign(gtk::Align::End);
        collect.set_visible(false);
        let preview_column = gtk::Box::new(gtk::Orientation::Vertical, 8);
        preview_column.add_css_class("jwm-knowledge-reader-column");
        let marks = asset_marks::Pane::new();
        let tools = tools::Pane::new();
        page.append(tools.basket_widget());
        preview_column.append(tools.widget());
        preview_column.append(preview.widget());
        preview_column.append(marks.widget());
        preview_column.append(&collect);
        let reader = gtk::Stack::builder()
            .hhomogeneous(false)
            .vhomogeneous(false)
            .vexpand(true)
            .build();
        reader.add_named(&preview_column, Some("preview"));

        Self {
            page,
            kind,
            sort,
            project,
            project_picker,
            folder,
            folder_path,
            folder_completion,
            up,
            folder_mark,
            direct_only,
            time,
            mark_filter,
            layout,
            gallery_large,
            filter,
            filter_drawer_toggle,
            filter_timer: RefCell::default(),
            summary,
            tracked,
            list,
            presentation,
            gallery,
            batch,
            pages,
            page_label,
            previous,
            next,
            offset: Cell::default(),
            scope: RefCell::default(),
            files: RefCell::default(),
            visible: RefCell::default(),
            filtered: RefCell::default(),
            projects: RefCell::default(),
            folders: RefCell::default(),
            navigation: RefCell::default(),
            directories: RefCell::default(),
            truncated: Cell::default(),
            git_partial: Cell::default(),
            rendered: Cell::default(),
            updating: Cell::default(),
            epoch: Cell::default(),
            cancel: RefCell::default(),
            reader,
            preview,
            collect,
            marks,
            tools,
            preview_epoch: Cell::default(),
            preview_cancel: RefCell::default(),
        }
    }

    pub(super) fn mount_reader(&self, reader: &gtk::Box) -> gtk::Box {
        self.reader.add_named(reader, Some("reader"));
        self.reader.set_visible_child_name("reader");
        let area = gtk::Box::new(gtk::Orientation::Vertical, 0);
        area.append(&self.reader);
        area
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.page
    }

    pub(super) fn connect(&self, view: &Rc<View>) {
        let weak = Rc::downgrade(view);
        self.preview
            .connect_source_saved(move |space, path, identity| {
                if let Some(view) = weak.upgrade() {
                    view.apply_source_replacement(space, &path, identity);
                }
            });
        self.tools.connect(view);
        projects::connect(view, &self.project_picker);
        self.batch.connect(view);
        self.gallery.connect(view);
        let weak = Rc::downgrade(view);
        self.gallery_large.connect_toggled(move |control| {
            let Some(view) = weak
                .upgrade()
                .filter(|view| !view.source_browser.updating.get())
            else {
                return;
            };
            let enabled = control.is_active();
            view.update(|state| state.source_preferences.gallery_large = enabled);
            view.source_browser.gallery.set_large(enabled);
        });
        let weak = Rc::downgrade(view);
        self.tracked.toggle.connect_toggled(move |toggle| {
            let Some(view) = weak
                .upgrade()
                .filter(|view| !view.source_browser.updating.get())
            else {
                return;
            };
            view.update(|state| {
                state.source_preferences.git_tracked = toggle.is_active();
                state.source_preferences.selected = None;
                state.source_preferences.dismissed = false;
            });
            view.source_browser.offset.set(0);
            view.render_source_files(false, true);
        });
        let weak = Rc::downgrade(view);
        self.filter.connect_changed(move |entry| {
            entry.set_icon_from_icon_name(
                gtk::EntryIconPosition::Secondary,
                (!entry.text().is_empty()).then_some("edit-clear-symbolic"),
            );
            if let Some(view) = weak.upgrade() {
                view.source_filter_changed(entry);
            }
        });
        self.filter.connect_icon_release(|entry, pos| {
            if pos == gtk::EntryIconPosition::Secondary {
                entry.set_text("");
            }
        });
        let keys = gtk::EventControllerKey::new();
        let entry = self.filter.downgrade();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape
                && let Some(entry) = entry.upgrade()
                && !entry.text().is_empty()
            {
                entry.set_text("");
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        self.filter.add_controller(keys);
        for (combo, sort) in [(&self.kind, false), (&self.sort, true)] {
            let weak = Rc::downgrade(view);
            combo.connect_changed(move |_| {
                if let Some(view) = weak.upgrade() {
                    view.adapt_source_filters(sort);
                }
            });
        }
        let weak = Rc::downgrade(view);
        self.project.connect_changed(move |combo| {
            let Some(view) = weak
                .upgrade()
                .filter(|view| !view.source_browser.updating.get())
            else {
                return;
            };
            let project = combo
                .active()
                .and_then(|index| index.checked_sub(1))
                .and_then(|index| {
                    view.source_browser
                        .projects
                        .borrow()
                        .get(index as usize)
                        .cloned()
                });
            view.change_source_folder(project.clone(), project);
        });
        let weak = Rc::downgrade(view);
        self.folder.connect_changed(move |combo| {
            let Some(view) = weak
                .upgrade()
                .filter(|view| !view.source_browser.updating.get())
            else {
                return;
            };
            let folder = combo
                .active()
                .and_then(|index| index.checked_sub(1))
                .and_then(|index| {
                    view.source_browser
                        .folders
                        .borrow()
                        .get(index as usize)
                        .cloned()
                });
            if let Some(folder) = folder {
                let project = view
                    .current()
                    .and_then(|state| state.source_preferences.scope.project);
                view.change_source_folder(project, Some(folder));
            }
        });
        let weak = Rc::downgrade(view);
        self.folder_path.connect_changed(move |entry| {
            let Some(view) = weak.upgrade() else { return };
            let pane = &view.source_browser;
            if pane.updating.get()
                || entry.text().is_empty()
                || pane.folder_completion.iter_first().is_some()
            {
                return;
            }
            // Most users navigate via the dropdown. Materialize GTK rows
            // only once someone actually types a path.
            for path in pane.directories.borrow().completions() {
                pane.folder_completion
                    .insert_with_values(None, &[(0, &display_path(path))]);
            }
        });
        let weak = Rc::downgrade(view);
        self.folder_path.connect_activate(move |entry| {
            let Some(view) = weak.upgrade() else { return };
            let requested = entry.text().trim().to_owned();
            let pane = &view.source_browser;
            let roots = pane
                .scope
                .borrow()
                .as_ref()
                .map(|scope| scope.roots.clone())
                .unwrap_or_default();
            let candidates: Vec<_> = roots
                .iter()
                .map(|root| {
                    if Path::new(&requested).is_absolute() {
                        PathBuf::from(&requested)
                    } else {
                        root.path.join(&requested)
                    }
                })
                .collect();
            let folder = candidates.into_iter().find(|candidate| {
                roots.iter().any(|root| &root.path == candidate)
                    || pane
                        .files
                        .borrow()
                        .iter()
                        .any(|file| file.full.starts_with(candidate) && &file.full != candidate)
            });
            if let Some(folder) = folder {
                view.change_source_folder(None, Some(folder));
            } else {
                pane.set_summary("此目录未包含可浏览资料，请检查目录路径。");
            }
        });
        let weak = Rc::downgrade(view);
        self.up.connect_clicked(move |_| {
            let Some(view) = weak.upgrade() else { return };
            let Some(state) = view.current() else { return };
            let scope = state.source_preferences.scope;
            let folder = scope
                .folder
                .and_then(|folder| folder.parent().map(Path::to_path_buf));
            let valid = folder.filter(|folder| {
                view.source_browser
                    .scope
                    .borrow()
                    .as_ref()
                    .is_some_and(|scope| {
                        scope
                            .roots
                            .iter()
                            .any(|root| folder.starts_with(&root.path))
                    })
            });
            let project = scope.project.filter(|project| {
                valid
                    .as_ref()
                    .is_some_and(|folder| folder.starts_with(project))
            });
            view.change_source_folder(project, valid);
        });
        let weak = Rc::downgrade(view);
        self.folder_mark.connect_clicked(move |_| {
            let Some(view) = weak.upgrade() else { return };
            let Some(state) = view.current() else { return };
            let Some(space) = state.space else { return };
            let pane = &view.source_browser;
            let roots = pane
                .scope
                .borrow()
                .as_ref()
                .map(|scope| scope.roots.clone())
                .unwrap_or_default();
            let path = state
                .source_preferences
                .scope
                .folder
                .or_else(|| (roots.len() == 1).then(|| roots[0].path.clone()));
            let Some(path) = path else { return };
            let Some(root) = roots.into_iter().find(|root| path.starts_with(&root.path)) else {
                return;
            };
            let Some(parent) = pane.page.root().and_downcast::<gtk::Window>() else {
                return;
            };
            let marks = asset_marks::Pane::new();
            let dialog = gtk::Window::builder()
                .title("目录标记与备注")
                .transient_for(&parent)
                .destroy_with_parent(true)
                .modal(true)
                .default_width(450)
                .build();
            crate::browser_chrome::style(&dialog);
            let body = gtk::Box::new(gtk::Orientation::Vertical, 8);
            body.set_margin_top(12);
            body.set_margin_bottom(12);
            body.set_margin_start(12);
            body.set_margin_end(12);
            let title = gtk::Label::builder()
                .label(display_path(&path))
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .xalign(0.0)
                .build();
            body.append(&title);
            body.append(marks.widget());
            dialog.set_child(Some(&body));
            let weak = Rc::downgrade(&view);
            marks.connect_changed(move |_| {
                if let Some(view) = weak.upgrade() {
                    view.refresh_source_browser();
                }
            });
            marks.select(space, root, path);
            dialog.connect_destroy(move |_| marks.clear());
            dialog.present();
        });
        let weak = Rc::downgrade(view);
        self.direct_only.connect_toggled(move |_| {
            if let Some(view) = weak.upgrade() {
                view.adapt_source_filters(false);
            }
        });
        let weak = Rc::downgrade(view);
        self.time.connect_changed(move |_| {
            if let Some(view) = weak.upgrade() {
                view.adapt_source_filters(false);
            }
        });
        let weak = Rc::downgrade(view);
        self.mark_filter.connect_changed(move |_| {
            if let Some(view) = weak.upgrade() {
                view.adapt_source_filters(false);
            }
        });
        let weak = Rc::downgrade(view);
        self.layout.connect_changed(move |_| {
            if let Some(view) = weak.upgrade() {
                view.adapt_source_filters(false);
            }
        });
        let weak = Rc::downgrade(view);
        self.marks.connect_changed(move |mark| {
            let mark = std::sync::Arc::new(mark.clone());
            let Some(view) = weak.upgrade() else { return };
            let pane = &view.source_browser;
            pane.cancel_scan();
            for file in pane
                .files
                .borrow_mut()
                .iter_mut()
                .filter(|file| file.full == mark.path)
            {
                file.mark = mark.clone();
            }
            for file in pane
                .files
                .borrow_mut()
                .iter_mut()
                .filter(|file| project_path(file) == Some(mark.path.as_path()))
            {
                file.project_mark = mark.clone();
            }
            if let Some(state) = view.current() {
                sort_files(&mut pane.files.borrow_mut(), state.source_preferences.order);
            }
            pane.batch.reconcile(&pane.files.borrow());
            view.render_source_files(true, false);
        });
        for (button, back) in [(&self.previous, true), (&self.next, false)] {
            let weak = Rc::downgrade(view);
            button.connect_clicked(move |_| {
                let Some(view) = weak.upgrade() else { return };
                let pane = &view.source_browser;
                let Some(state) = view.current().filter(TabState::shows_source_files) else {
                    return;
                };
                let offset = if back {
                    pane.offset.get().saturating_sub(PAGE_SIZE)
                } else {
                    pane.offset.get() + PAGE_SIZE
                };
                if offset < pane.filtered.borrow().len() {
                    view.render_source_page(&state, offset, 0, !state.source_preferences.dismissed);
                }
            });
        }

        let weak = Rc::downgrade(view);
        self.list.connect_row_selected(move |_, row| {
            if let Some(view) = weak
                .upgrade()
                .filter(|view| !view.source_browser.updating.get())
                && let Some(row) = row
            {
                view.source_browser.gallery.select(row.index());
                view.remember_source_row(row.index());
                view.preview_source_row(row.index());
            }
        });
        let weak = Rc::downgrade(view);
        self.list.connect_row_activated(move |_, row| {
            if let Some(view) = weak.upgrade() {
                view.remember_source_row(row.index());
                if view
                    .source_browser
                    .file_at(row.index())
                    .is_some_and(|file| {
                        matches!(file.category, FileCategory::Audio | FileCategory::Video)
                    })
                {
                    if !view.source_browser.showing_preview() {
                        view.preview_source_row(row.index());
                    }
                    view.layout.show_reader(true);
                } else {
                    view.open_source_browser_row(row.index());
                }
            }
        });
        let weak = Rc::downgrade(view);
        self.collect.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade()
                && let Some(row) = view.source_browser.list.selected_row()
            {
                view.open_source_browser_row(row.index());
            }
        });
    }

    pub(super) fn restore(&self, settings: &Preferences) {
        self.cancel_filter();
        self.updating.set(true);
        self.kind.set_active_id(Some(settings.kind.id()));
        self.sort.set_active_id(Some(settings.order.id()));
        self.filter.set_text(&settings.filter);
        self.direct_only.set_active(settings.scope.direct_only);
        self.time
            .set_active_id(Some(&settings.scope.age_days.to_string()));
        self.mark_filter.set_active_id(Some(&settings.mark_filter));
        self.layout.set_active_id(Some(&settings.layout));
        self.gallery_large.set_active(settings.gallery_large);
        self.gallery_large.set_visible(settings.layout == "gallery");
        self.gallery.set_large(settings.gallery_large);
        self.tracked.toggle.set_active(settings.git_tracked);
        self.updating.set(false);
        self.sync_filter_badge(settings);
    }

    pub(super) fn sync_filter_badge(&self, settings: &Preferences) {
        let active = settings.active_filter_count();
        if active == 0 {
            self.filter_drawer_toggle.set_label("筛选");
            self.filter_drawer_toggle
                .remove_css_class("jwm-knowledge-filter-active");
        } else {
            self.filter_drawer_toggle
                .set_label(&format!("筛选 · {active}"));
            self.filter_drawer_toggle
                .add_css_class("jwm-knowledge-filter-active");
        }
    }

    fn cancel_filter(&self) {
        if let Some(timer) = self.filter_timer.take() {
            timer.remove();
            self.pages.set_sensitive(true);
        }
    }

    fn cancel_scan(&self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.epoch.set(self.epoch.get().wrapping_add(1));
    }

    fn cancel_preview(&self) {
        if let Some(cancel) = self.preview_cancel.take() {
            cancel.cancel();
        }
        self.preview_epoch
            .set(self.preview_epoch.get().wrapping_add(1));
    }

    pub(super) fn show_reader(&self) {
        self.cancel_preview();
        self.preview.clear();
        self.marks.clear();
        self.tools.set_active(false);
        self.collect.set_visible(false);
        self.reader.set_visible_child_name("reader");
        self.reader.set_visible(true);
    }

    pub(super) fn showing_preview(&self) -> bool {
        self.reader.visible_child_name().as_deref() == Some("preview")
    }

    pub(super) fn cancel(&self) {
        self.cancel_filter();
        self.cancel_scan();
        self.cancel_preview();
        self.gallery.cancel();
        self.preview.clear_media();
    }

    pub(super) fn clear(&self) {
        self.cancel_filter();
        self.cancel_scan();
        self.gallery.clear();
        self.scope.take();
        self.files.take();
        self.visible.borrow_mut().clear();
        self.filtered.take();
        self.navigation.take();
        self.directories.take();
        self.updating.set(true);
        self.folder_completion.clear();
        self.project.remove_all();
        self.folder.remove_all();
        self.projects.take();
        self.folders.take();
        self.truncated.set(false);
        self.git_partial.set(false);
        self.rendered.set(false);
        self.offset.set(0);
        self.batch.clear_checks();
        clear_rows(&self.list);
        self.updating.set(false);
        self.pages.set_visible(false);
        self.tracked.clear();
        self.set_summary("");
        self.show_reader();
    }

    fn set_summary(&self, text: &str) {
        self.summary.set_text(text);
        self.summary
            .set_tooltip_text((!text.is_empty()).then_some(text));
    }

    fn file_at(&self, row: i32) -> Option<SourceFile> {
        let index = *self.visible.borrow().get(usize::try_from(row).ok()?)?;
        self.files.borrow().get(index).cloned()
    }

    fn install_directories(&self, directories: navigation::Directories) {
        self.updating.set(true);
        self.navigation.take();
        self.folder_completion.clear();
        self.project.remove_all();
        self.project.append_text("全部项目");
        for (project, count) in &directories.projects {
            let name = project
                .file_name()
                .map(jwm_file_core::display_native_name)
                .unwrap_or_default();
            self.project.append_text(&format!("{name} · {count}"));
        }
        self.projects
            .replace(directories.projects.keys().cloned().collect());
        self.directories.replace(directories);
        self.updating.set(false);
    }

    fn render_navigation(&self, settings: &Preferences) {
        let navigation = NavigationKey {
            epoch: self.epoch.get(),
            project: settings.scope.project.clone(),
            folder: settings.scope.folder.clone(),
        };
        if self.navigation.borrow().as_ref() == Some(&navigation) {
            return;
        }
        self.navigation.replace(Some(navigation));
        let active = settings
            .scope
            .project
            .as_ref()
            .and_then(|path| {
                self.projects
                    .borrow()
                    .iter()
                    .position(|project| project == path)
            })
            .map_or(0, |index| index as u32 + 1);
        self.project.set_active(Some(active));
        let folders = self.directories.borrow().children(&settings.scope);
        self.folder.remove_all();
        self.folder.append_text(
            &settings
                .scope
                .folder
                .as_deref()
                .and_then(Path::file_name)
                .map(jwm_file_core::display_native_name)
                .unwrap_or_else(|| "全部文件夹".into()),
        );
        for (folder, count) in &folders {
            let name = folder
                .file_name()
                .map(jwm_file_core::display_native_name)
                .unwrap_or_default();
            self.folder.append_text(&format!("{name} · {count}"));
        }
        self.folders.replace(folders.into_keys().collect());
        self.folder.set_active(Some(0));
        self.folder_path.set_text(
            &settings
                .scope
                .folder
                .as_deref()
                .map(display_path)
                .unwrap_or_default(),
        );
        self.up.set_sensitive(settings.scope.folder.is_some());
        self.folder_mark.set_sensitive(
            settings.scope.folder.is_some()
                || self
                    .scope
                    .borrow()
                    .as_ref()
                    .is_some_and(|scope| scope.roots.len() == 1),
        );
        self.direct_only.set_active(settings.scope.direct_only);
        self.time
            .set_active_id(Some(&settings.scope.age_days.to_string()));
    }

    fn selected_file(&self) -> Option<SourceFile> {
        self.file_at(self.list.selected_row()?.index())
    }

    fn filtered_files(&self) -> Vec<SourceFile> {
        let files = self.files.borrow();
        self.filtered
            .borrow()
            .iter()
            .filter_map(|&index| files.get(index).cloned())
            .collect()
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl View {
    pub(super) fn locate_unified_local(self: &Rc<Self>, space: SpaceId, file: SourceFile) {
        if self.current().and_then(|state| state.space) != Some(space) {
            return;
        }
        let Some(hold) = self.hold(&file.full) else {
            return;
        };
        self.run(
            Job::Read,
            Some(hold),
            move |_, cancel| {
                cancel.check().map_err(error_text)?;
                preview::verify_original(space, &file)?;
                Ok(file)
            },
            move |view, file| {
                let Some(state) = view.update(|state| {
                    state.location = super::unified_sources::Location::Local;
                    state.root = Some(file.root);
                    state.show_collected = false;
                    state.document = None;
                    state.pdf_page = None;
                    state.query = super::search::Query::default();
                    let preferences = &mut state.source_preferences;
                    preferences.scope = BrowseScope {
                        folder: file.full.parent().map(Path::to_path_buf),
                        direct_only: true,
                        ..BrowseScope::default()
                    };
                    preferences.selected = Some(file.full);
                    preferences.dismissed = false;
                    preferences.filter.clear();
                    preferences.mark_filter.clear();
                    preferences.kind = FileCategory::All;
                    preferences.git_tracked = file.git_tracked;
                }) else {
                    return;
                };
                view.rebuilding.set(true);
                view.search.restore(&state.query);
                view.source_browser.restore(&state.source_preferences);
                view.rebuilding.set(false);
                view.refresh(state);
            },
        );
    }

    fn apply_source_replacement(
        &self,
        space: SpaceId,
        path: &Path,
        identity: jwm_file_core::FileIdentity,
    ) {
        let pane = &self.source_browser;
        if pane
            .scope
            .borrow()
            .as_ref()
            .is_none_or(|scope| scope.space != space)
        {
            return;
        }
        pane.cancel_scan();
        for file in pane
            .files
            .borrow_mut()
            .iter_mut()
            .filter(|file| file.full == path)
        {
            file.identity = identity;
        }
        pane.batch.replace_identity(path, identity);
        pane.tools.basket_update_identity(path, identity);
    }

    fn remember_source_row(self: &Rc<Self>, row: i32) {
        let pane = &self.source_browser;
        let Some(space) = self.current().and_then(|state| state.space) else {
            return;
        };
        let Some(file) = pane.file_at(row) else {
            return;
        };
        let root = pane.scope.borrow().as_ref().and_then(|scope| {
            scope
                .roots
                .iter()
                .find(|root| root.path == file.root)
                .cloned()
        });
        if let Some(root) = root {
            self.remember_recent_local(space, root, file.full, file.identity);
        }
    }

    pub(super) fn reveal_source_path(
        self: &Rc<Self>,
        root: PathBuf,
        target: PathBuf,
        expected: jwm_file_core::FileIdentity,
    ) {
        let Some(space) = self.current().and_then(|state| state.space) else {
            return;
        };
        let Some(grant) = self
            .catalog
            .borrow()
            .roots
            .iter()
            .find(|entry| entry.path == root)
            .cloned()
        else {
            return;
        };
        if !target.starts_with(&root) {
            return;
        }
        let cached = self
            .source_browser
            .files
            .borrow()
            .iter()
            .find(|file| file.full == target && file.identity == expected)
            .cloned();
        if let Some(file) = cached {
            tools::preview_file(self, space, file);
            return;
        }
        let Some(hold) = self.hold(&target) else {
            return;
        };
        self.run(
            Job::Read,
            Some(hold),
            move |store, cancel| {
                if !store.roots(space).map_err(error_text)?.contains(&grant) {
                    return Err("来源已从当前空间移除。".into());
                }
                let collected = store
                    .documents(space, None)
                    .map_err(error_text)?
                    .into_iter()
                    .find(|document| document.path == target)
                    .map(|document| document.id);
                catalog::observe_path(&grant, &target, expected, collected, &cancel)
                    .ok_or_else(|| "最近打开的文件已被替换或移除。".to_owned())
            },
            move |view, file| tools::preview_file(view, space, file),
        );
    }

    pub(super) fn step_source_preview(self: &Rc<Self>, forward: bool) {
        let pane = &self.source_browser;
        if pane.filter_timer.borrow().is_some() {
            return;
        }
        let Some(row) = pane.list.selected_row() else {
            return;
        };
        let position = pane.offset.get() + row.index() as usize;
        let next = if forward {
            position.checked_add(1)
        } else {
            position.checked_sub(1)
        };
        let Some(next) = next.filter(|&i| i < pane.filtered.borrow().len()) else {
            return;
        };
        let offset = next / PAGE_SIZE * PAGE_SIZE;
        let row = next - offset;
        if offset == pane.offset.get() {
            // Keep the existing rows, gallery thumbnails and scroll position.
            if let Some(item) = pane.list.row_at_index(row as i32) {
                pane.updating.set(true);
                pane.list.select_row(Some(&item));
                pane.gallery.select(item.index());
                pane.updating.set(false);
                self.preview_source_row(item.index());
            }
        } else if let Some(state) = self.current().filter(TabState::shows_source_files) {
            self.render_source_page(&state, offset, row, true);
        }
    }

    pub(super) fn dismiss_source_preview(&self) {
        let pane = &self.source_browser;
        self.update(|state| state.source_preferences.dismissed = true);
        pane.updating.set(true);
        pane.list.unselect_all();
        pane.updating.set(false);
        pane.show_reader();
        pane.reader.set_visible(false);
        self.layout.set_document(false);
    }

    fn change_source_folder(self: &Rc<Self>, project: Option<PathBuf>, folder: Option<PathBuf>) {
        self.update(|state| {
            state.source_preferences.scope.project = project;
            state.source_preferences.scope.folder = folder;
            state.source_preferences.selected = None;
            state.source_preferences.dismissed = false;
        });
        self.source_browser.offset.set(0);
        self.render_source_files(false, true);
    }

    pub(crate) fn preview_media_paths(&self) -> Vec<PathBuf> {
        let pane = &self.source_browser;
        let mut paths = pane.preview.media_path().into_iter().collect::<Vec<_>>();
        paths.extend(pane.tools.media_paths());
        paths
    }

    pub(crate) fn release_media_preview(&self, under: &dyn Fn(&Path) -> bool) {
        let pane = &self.source_browser;
        if pane.preview.media_path().as_deref().is_some_and(under) {
            pane.preview.show_error(crate::device_release::PREPARING);
        }
        pane.tools.release_media(under);
    }

    pub(super) fn leave_source_preview(&self, state: &TabState) {
        if self.source_browser.showing_preview() {
            self.source_browser.show_reader();
            self.layout.set_document(state.document.is_some());
        }
    }

    pub(super) fn resume_source_preview(self: &Rc<Self>, state: &TabState) {
        let pane = &self.source_browser;
        if !state.shows_source_files() || pane.showing_preview() {
            return;
        }
        if !pane.rendered.get() {
            if pane.cancel.borrow().is_none() {
                self.refresh_source_browser();
            }
            return;
        }
        if state.source_preferences.dismissed || state.document.is_some() {
            return;
        }
        if let Some(row) = pane.list.selected_row() {
            self.preview_source_row(row.index());
        }
    }

    fn source_filter_changed(self: &Rc<Self>, entry: &gtk::Entry) {
        let pane = &self.source_browser;
        if pane.updating.get() {
            return;
        }
        // Save text immediately so a tab switch or a completing scan sees
        // the latest query. Only coalesce expensive list and preview work.
        if self
            .update(|state| {
                state.source_preferences.filter = entry.text().to_string();
                state.source_preferences.selected = None;
                state.source_preferences.dismissed = false;
            })
            .is_none()
        {
            return;
        }
        pane.offset.set(0);
        pane.cancel_filter();
        if pane.files.borrow().len() < DEFER_FILTER_AT {
            self.render_source_files(false, true);
            return;
        }
        pane.pages.set_sensitive(false);
        let weak = Rc::downgrade(self);
        pane.filter_timer.replace(Some(glib::timeout_add_local_once(
            FILTER_DELAY,
            move || {
                if let Some(view) = weak.upgrade() {
                    let pane = &view.source_browser;
                    pane.filter_timer.take();
                    pane.pages.set_sensitive(true);
                    view.render_source_files(false, true);
                }
            },
        )));
    }

    fn adapt_source_filters(self: &Rc<Self>, resort: bool) {
        let pane = &self.source_browser;
        if pane.updating.get() {
            return;
        }
        let Some(state) = self.update(|state| {
            state.source_preferences.kind = FileCategory::ALL
                .into_iter()
                .find(|kind| pane.kind.active_id().as_deref() == Some(kind.id()))
                .unwrap_or(FileCategory::All);
            state.source_preferences.order = SortOrder::ALL
                .into_iter()
                .find(|order| pane.sort.active_id().as_deref() == Some(order.id()))
                .unwrap_or(SortOrder::RecentlyAdded);
            state.source_preferences.filter = pane.filter.text().to_string();
            state.source_preferences.scope.direct_only = pane.direct_only.is_active();
            state.source_preferences.scope.age_days = pane
                .time
                .active_id()
                .and_then(|id| id.parse().ok())
                .unwrap_or_default();
            state.source_preferences.mark_filter = pane
                .mark_filter
                .active_id()
                .map(|id| id.to_string())
                .unwrap_or_default();
            state.source_preferences.layout = pane
                .layout
                .active_id()
                .map(|id| id.to_string())
                .unwrap_or_else(|| "list".into());
            state.source_preferences.selected = None;
            state.source_preferences.dismissed = false;
        }) else {
            return;
        };
        pane.offset.set(0);
        if resort {
            sort_files(&mut pane.files.borrow_mut(), state.source_preferences.order);
        }
        self.render_source_files(false, true);
    }

    pub(super) fn refresh_source_browser(self: &Rc<Self>) {
        let pane = &self.source_browser;
        let Some(state) = self.current().filter(|state| state.shows_source_files()) else {
            return;
        };
        pane.tools.basket_set_space(state.space);
        let Some(space) = state.space else {
            pane.batch.set_scope(None);
            pane.clear();
            pane.set_summary("请先创建知识空间。");
            return;
        };
        pane.batch.set_scope(Some(space));
        let (roots, docs) = {
            let catalog = self.catalog.borrow();
            let roots: Vec<Root> = catalog
                .roots
                .iter()
                .filter(|root| {
                    state
                        .root
                        .as_ref()
                        .is_none_or(|selected| &root.path == selected)
                })
                .cloned()
                .collect();
            let docs: Vec<_> = catalog
                .documents
                .iter()
                .map(|doc| (doc.path.clone(), doc.id.clone()))
                .collect();
            (roots, docs)
        };
        let scope = Scope { space, roots };
        if pane.scope.borrow().as_ref() != Some(&scope) {
            pane.clear();
        } else {
            pane.cancel_scan();
        }
        if scope.roots.is_empty() {
            pane.set_summary("添加来源目录后即可浏览和预览文件。");
            return;
        }
        let roots = scope.roots.clone();
        pane.scope.replace(Some(scope));
        let epoch = pane.epoch.get();
        let cancel = Cancellation::default();
        pane.cancel.replace(Some(cancel.clone()));
        if !pane.rendered.get() {
            pane.set_summary("正在读取来源文件…");
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let mut outcome = scan_roots(&roots, &docs, &cancel)?;
                let marks = Store::from_environment()
                    .and_then(|store| store.source_marks(space))
                    .map_err(|_| ())?;
                let marks = marks
                    .into_iter()
                    .map(|mark| (mark.path.clone(), std::sync::Arc::new(mark)))
                    .collect::<BTreeMap<_, _>>();
                if !marks.is_empty() {
                    for file in &mut outcome.files {
                        if let Some(mark) = marks.get(&file.full) {
                            file.mark = mark.clone();
                        }
                        if let Some(mark) =
                            project_path(file).and_then(|project| marks.get(project))
                        {
                            file.project_mark = mark.clone();
                        }
                    }
                }
                let directories = navigation::Directories::build(&outcome.files, &cancel)?;
                Ok::<_, ()>((outcome, directories))
            })
            .await;
            let Some(view) = weak
                .upgrade()
                .filter(|view| view.source_browser.epoch.get() == epoch)
            else {
                return;
            };
            let pane = &view.source_browser;
            pane.cancel.take();
            let Some(state) = view
                .current()
                .filter(|state| state.space == Some(space) && state.shows_source_files())
            else {
                return;
            };
            match result {
                Ok(Ok((mut outcome, directories))) => {
                    pane.install_directories(directories);
                    if state.source_preferences.order != SortOrder::RecentlyAdded {
                        sort_files(&mut outcome.files, state.source_preferences.order);
                    }
                    let first_render = !pane.rendered.replace(true);
                    pane.batch.reconcile(&outcome.files);
                    pane.files.replace(outcome.files);
                    pane.truncated.set(outcome.truncated);
                    pane.git_partial.set(outcome.git_partial);
                    view.render_source_files_with(first_render, false, first_render);
                }
                _ => pane.set_summary("无法读取来源目录。"),
            }
        });
    }

    fn render_source_files(self: &Rc<Self>, restore_page: bool, preview_selection: bool) {
        self.render_source_files_with(restore_page, preview_selection, false);
    }

    fn render_source_files_with(
        self: &Rc<Self>,
        restore_page: bool,
        preview_selection: bool,
        auto_select_tracked: bool,
    ) {
        let pane = &self.source_browser;
        pane.cancel_filter();
        if !pane.rendered.get() {
            return;
        }
        let Some(mut state) = self.current().filter(|state| state.shows_source_files()) else {
            return;
        };
        let settings = &mut state.source_preferences;
        let roots = pane
            .scope
            .borrow()
            .as_ref()
            .map(|scope| scope.roots.clone())
            .unwrap_or_default();
        for path in [&mut settings.scope.project, &mut settings.scope.folder] {
            if path
                .as_ref()
                .is_some_and(|path| !roots.iter().any(|root| path.starts_with(&root.path)))
            {
                *path = None;
            }
        }
        self.update(|state| state.source_preferences.scope = settings.scope.clone());
        let auto_preview = !settings.dismissed
            && (preview_selection || state.document.is_none() || pane.showing_preview());
        let query = FilenameQuery::new(&settings.filter);
        let now = SystemTime::now();
        pane.updating.set(true);
        let files = pane.files.borrow();
        pane.render_navigation(settings);
        let mut counts = [[0usize; FileCategory::ALL.len()]; 2];
        let mut tracked_total = 0;
        let mut matches = Vec::new();
        for (index, file) in files.iter().enumerate() {
            tracked_total += usize::from(file.git_tracked);
            if !settings.scope.matches(file, now) || !query.matches(file) {
                continue;
            }
            let marked = match settings.mark_filter.as_str() {
                "starred" => file.mark.starred || file.project_mark.starred,
                "noted" => !file.mark.note.is_empty() || !file.project_mark.note.is_empty(),
                "important" | "todo" | "done" => {
                    file.mark.label.id() == settings.mark_filter
                        || file.project_mark.label.id() == settings.mark_filter
                }
                _ => true,
            };
            if marked {
                let group = &mut counts[usize::from(file.git_tracked)];
                group[FileCategory::All as usize] += 1;
                group[file.category as usize] += 1;
                if settings.kind.matches(file) {
                    matches.push(index);
                }
            }
        }
        let tracked_matches = counts[1][FileCategory::All as usize];
        let untracked_matches = counts[0][FileCategory::All as usize];
        if auto_select_tracked
            && !settings.git_tracked
            && untracked_matches == 0
            && tracked_matches > 0
            && settings.filter.is_empty()
            && settings.mark_filter.is_empty()
            && settings.kind == FileCategory::All
        {
            settings.git_tracked = true;
            self.update(|state| state.source_preferences.git_tracked = true);
        }
        pane.tracked.render(
            tracked_matches,
            tracked_total,
            pane.git_partial.get(),
            settings.git_tracked,
        );
        let counts = &counts[usize::from(settings.git_tracked)];
        pane.kind.remove_all();
        for category in FileCategory::ALL {
            let count = counts[category as usize];
            pane.kind.append(
                Some(category.id()),
                &format!("{} · {count}", category.label()),
            );
        }
        pane.kind.set_active_id(Some(settings.kind.id()));
        matches.retain(|&index| files[index].git_tracked == settings.git_tracked);
        if settings.layout == "grouped" {
            matches.sort_by_cached_key(|&index| {
                project_path(&files[index]).unwrap_or(&files[index].root)
            });
        }

        let selected = settings
            .selected
            .as_ref()
            .and_then(|path| matches.iter().position(|&index| &files[index].full == path));
        let offset = if restore_page {
            selected.map_or(0, |index| index / PAGE_SIZE * PAGE_SIZE)
        } else {
            pane.offset
                .get()
                .min(matches.len().saturating_sub(1) / PAGE_SIZE * PAGE_SIZE)
        };
        let row = selected
            .and_then(|index| index.checked_sub(offset))
            .filter(|&i| i < PAGE_SIZE)
            .unwrap_or(0);
        let source = pane.scope.borrow().as_ref().and_then(|scope| {
            let [root] = scope.roots.as_slice() else {
                return None;
            };
            root.path
                .file_name()
                .map(jwm_file_core::display_native_name)
        });
        let count = if matches.is_empty() {
            if files.is_empty() {
                "暂无支持预览的文件".into()
            } else {
                "没有符合筛选条件的文件".into()
            }
        } else {
            format!("{} 个文件", matches.len())
        };
        let summary = match source {
            Some(source) => format!("{source} · {count}"),
            None => count,
        };
        let summary = if pane.truncated.get() {
            format!("{summary} · 部分目录未列出")
        } else {
            summary
        };
        pane.set_summary(&summary);
        pane.sync_filter_badge(&settings);
        pane.filtered.replace(matches);
        drop(files);
        self.render_source_page(&state, offset, row, auto_preview);
    }

    // Navigation operates on the already sorted, filtered snapshot. Only
    // changes to the inventory or filters rebuild the matching index list.
    fn render_source_page(
        self: &Rc<Self>,
        state: &TabState,
        offset: usize,
        row: usize,
        auto_preview: bool,
    ) {
        let pane = &self.source_browser;
        let settings = &state.source_preferences;
        let matches = pane.filtered.borrow();
        let files = pane.files.borrow();
        pane.updating.set(true);
        pane.batch.clear_checks();
        clear_rows(&pane.list);
        pane.offset.set(offset);
        let end = (offset + PAGE_SIZE).min(matches.len());
        pane.visible.replace(matches[offset..end].to_vec());
        let mut previous_project = None;
        for &index in &matches[offset..end] {
            let file = &files[index];
            let row = file_row(
                file,
                &display_path(&file.relative),
                settings.layout != "compact",
            );
            if let Some(content) = row.child() {
                row.set_child(None::<&gtk::Widget>);
                let body = gtk::Box::new(gtk::Orientation::Horizontal, 4);
                body.append(&pane.batch.check(file));
                content.set_hexpand(true);
                body.append(&content);
                row.set_child(Some(&body));
            }
            if settings.layout == "grouped" {
                let project = project_path(file).unwrap_or(&file.root);
                if previous_project != Some(project) {
                    let label = gtk::Label::builder()
                        .label(
                            project
                                .file_name()
                                .map(jwm_file_core::display_native_name)
                                .unwrap_or_default(),
                        )
                        .xalign(0.0)
                        .margin_top(10)
                        .margin_bottom(4)
                        .build();
                    label.add_css_class("heading");
                    row.set_header(Some(&label));
                    previous_project = Some(project);
                }
            }
            pane.list.append(&row);
        }
        let selected_row = pane.list.row_at_index(row as i32);
        pane.list.select_row(selected_row.as_ref());
        pane.gallery_large.set_visible(settings.layout == "gallery");
        if settings.layout == "gallery" {
            let page_files = matches[offset..end]
                .iter()
                .map(|&index| files[index].clone())
                .collect();
            if let Some(space) = state.space {
                pane.gallery
                    .render(space, page_files, row as i32, &pane.batch);
            }
            pane.presentation.set_visible_child_name("gallery");
        } else {
            pane.gallery.clear();
            pane.presentation.set_visible_child_name("list");
        }
        pane.updating.set(false);
        pane.pages.set_visible(matches.len() > PAGE_SIZE);
        pane.previous.set_sensitive(offset > 0);
        pane.next.set_sensitive(end < matches.len());
        pane.page_label.set_text(&format!(
            "{} / {}",
            offset / PAGE_SIZE + 1,
            matches.len().div_ceil(PAGE_SIZE).max(1)
        ));
        drop(matches);
        drop(files);
        if auto_preview {
            if let Some(row) = selected_row {
                self.preview_source_row(row.index());
            } else {
                pane.show_reader();
                self.layout.set_document(state.document.is_some());
            }
        }
    }

    fn preview_source_row(self: &Rc<Self>, row: i32) {
        let pane = &self.source_browser;
        let Some(state) = self.current().filter(|state| state.shows_source_files()) else {
            return;
        };
        let Some(space) = state.space else { return };
        let Some(file) = pane.file_at(row) else {
            return;
        };
        self.update(|state| {
            state.source_preferences.selected = Some(file.full.clone());
            state.source_preferences.dismissed = false;
        });
        pane.cancel_preview();
        pane.reader.set_visible_child_name("preview");
        pane.reader.set_visible(true);
        pane.tools.set_active(true);
        pane.collect
            .set_visible(supports_source(file.full.as_os_str()));
        pane.collect.set_label(if file.collected_id.is_some() {
            "阅读原文"
        } else {
            "收藏并阅读"
        });
        pane.preview.show_loading(&file.full);
        if let Some(root) = pane.scope.borrow().as_ref().and_then(|scope| {
            scope
                .roots
                .iter()
                .find(|root| root.path == file.root)
                .cloned()
        }) {
            pane.marks.select(space, root, file.full.clone());
        }
        self.layout.set_document(true);
        let Some(hold) = self.hold(&file.full) else {
            pane.preview.show_error("来源暂不可用。");
            return;
        };
        let epoch = pane.preview_epoch.get();
        let cancel = Cancellation::default();
        pane.preview_cancel.replace(Some(cancel.clone()));
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let _hold = hold;
            let result = gio::spawn_blocking(move || preview::load(space, &file, &cancel)).await;
            let Some(view) = weak
                .upgrade()
                .filter(|view| view.source_browser.preview_epoch.get() == epoch)
            else {
                return;
            };
            let pane = &view.source_browser;
            pane.preview_cancel.take();
            match result {
                Ok(Ok(loaded)) => pane.preview.show(loaded),
                Ok(Err(message)) => pane.preview.show_error(&message),
                Err(_) => pane.preview.show_error("无法预览文件。"),
            }
        });
    }

    fn open_source_browser_row(self: &Rc<Self>, row: i32) {
        if self.pending.borrow().is_some() {
            return;
        }
        let Some(state) = self.current() else {
            return;
        };
        let Some(space) = state.space else {
            return;
        };
        let Some(file) = self.source_browser.file_at(row) else {
            return;
        };
        if !supports_source(file.full.as_os_str()) {
            self.layout.show_reader(true);
            return;
        }
        self.source_browser.show_reader();
        if let Some(doc_id) = file.collected_id {
            self.open_document(Some(doc_id), false);
            self.layout.show_reader(true);
            return;
        }
        let Some(hold) = self.hold(&file.full) else {
            return;
        };
        let collection = state.collection;
        let root_path = file.root.clone();
        let relative = file.relative.clone();
        let identity = file.identity;
        self.status.set_text("正在打开并收藏文件…");
        self.run(
            Job::Write,
            Some(hold),
            move |mut store, cancel| {
                let id = if pdf::supports(&relative) {
                    pdf_workspace::register_expected_pdf(
                        &mut store, space, &root_path, &relative, identity, collection, &cancel,
                    )
                    .map_err(pdf::error)?
                    .document_id()
                    .to_owned()
                } else if image_workspace::supports_image(&relative) {
                    image_workspace::register_expected_image(
                        &mut store,
                        space,
                        &root_path,
                        &relative,
                        identity,
                        image_workspace::CollectImage {
                            collection,
                            size: image::SIZE,
                        },
                        &cancel,
                    )
                    .map_err(image::error)?
                    .document_id()
                    .to_owned()
                } else if media_workspace::supports_media(&relative) {
                    media_workspace::register_expected_media(
                        &mut store, space, &root_path, &relative, identity, collection, &cancel,
                    )
                    .map_err(media::error)?
                    .document_id()
                    .to_owned()
                } else if code_workspace::supports_code(&relative) {
                    code_workspace::register_expected_code(
                        &mut store, space, &root_path, &relative, identity, collection, &cancel,
                    )
                    .map_err(error_text)?
                    .document_id()
                    .to_owned()
                } else {
                    text_workspace::register_expected_text(
                        &mut store, space, &root_path, &relative, identity, collection, &cancel,
                    )
                    .map_err(error_text)?
                    .document_id()
                    .to_owned()
                };
                Ok(id)
            },
            move |view, document_id| {
                view.status.set_text("已收藏并打开文件。");
                if let Some(state) = view.update(|state| {
                    state.document = Some(document_id);
                    state.pdf_page = None;
                }) {
                    view.layout.show_reader(true);
                    view.refresh(state);
                }
            },
        );
    }
}

pub(super) fn file_kind_badge(name: &OsStr) -> &'static str {
    match FileCategory::of_path(Path::new(name)) {
        Some(FileCategory::Markdown) => "MD",
        Some(FileCategory::Code) => "代码",
        Some(FileCategory::Video | FileCategory::Audio) => "媒体",
        Some(kind) => kind.label(),
        None => "文本",
    }
}

fn file_category_icon(category: FileCategory) -> (&'static str, &'static str) {
    match category {
        FileCategory::Markdown => ("text-x-generic-symbolic", "jwm-knowledge-file-icon-md"),
        FileCategory::Pdf => ("x-office-document-symbolic", "jwm-knowledge-file-icon-pdf"),
        FileCategory::Code => (
            "utilities-terminal-symbolic",
            "jwm-knowledge-file-icon-code",
        ),
        FileCategory::Image => ("image-x-generic-symbolic", "jwm-knowledge-file-icon-image"),
        FileCategory::Audio | FileCategory::Video => (
            "media-playback-start-symbolic",
            "jwm-knowledge-file-icon-media",
        ),
        _ => ("text-x-generic-symbolic", "jwm-knowledge-file-icon-md"),
    }
}

fn file_row(file: &SourceFile, rel_text: &str, details: bool) -> gtk::ListBoxRow {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 2);
    body.set_margin_top(5);
    body.set_margin_bottom(5);
    body.set_margin_start(8);
    body.set_margin_end(8);

    let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let (icon_name, icon_tint) = file_category_icon(file.category);
    let icon = gtk::Image::from_icon_name(icon_name);
    icon.set_pixel_size(14);
    icon.add_css_class("jwm-knowledge-file-icon");
    icon.add_css_class(icon_tint);
    icon.set_valign(gtk::Align::Center);
    top.append(&icon);
    let badge = gtk::Label::new(Some(file.category.label()));
    badge.add_css_class("jwm-knowledge-badge");
    top.append(&badge);
    if file.git_tracked {
        let label = gtk::Label::new(Some("Git 跟踪"));
        label.add_css_class("jwm-knowledge-badge");
        top.append(&label);
    }
    if file.mark.starred {
        let star = gtk::Label::new(Some("★"));
        star.add_css_class("jwm-knowledge-badge");
        top.append(&star);
    }
    if !file.mark.label.id().is_empty() {
        let label = gtk::Label::new(Some(file.mark.label.label()));
        label.add_css_class("jwm-knowledge-badge");
        top.append(&label);
    }

    let file_name = file
        .relative
        .file_name()
        .map(jwm_file_core::display_native_name)
        .unwrap_or_else(|| rel_text.to_owned());
    let name_label = gtk::Label::builder()
        .label(&file_name)
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    name_label.add_css_class("jwm-knowledge-row-title");
    top.append(&name_label);

    if file.collected_id.is_some() {
        let collected = gtk::Label::new(Some("已收藏"));
        collected.add_css_class("jwm-knowledge-badge-collected");
        top.append(&collected);
    }
    body.append(&top);

    if let Some(parent) = file
        .relative
        .parent()
        .filter(|parent| details && !parent.as_os_str().is_empty())
    {
        let sub = gtk::Label::builder()
            .label(format!(
                "{} · {}",
                display_path(parent),
                file_size(file.bytes)
            ))
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        sub.add_css_class("dim-label");
        sub.add_css_class("jwm-knowledge-row-path");
        body.append(&sub);
    }
    if details && !file.mark.note.is_empty() {
        let note = gtk::Label::builder()
            .label(file.mark.note.lines().next().unwrap_or_default())
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        note.add_css_class("dim-label");
        body.append(&note);
    }

    gtk::ListBoxRow::builder()
        .child(&body)
        .tooltip_text(display_path(&file.full))
        .build()
}

fn file_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        time::{Duration, Instant},
    };

    #[test]
    fn active_filter_count_tracks_drawer_filters_only() {
        let mut settings = Preferences::default();
        assert_eq!(settings.active_filter_count(), 0);
        // Filter text and folder are outside the drawer, so they do not inflate the drawer badge.
        settings.filter = "notes".into();
        settings.scope.folder = Some(PathBuf::from("/tmp/docs"));
        assert_eq!(settings.active_filter_count(), 0);

        settings.kind = FileCategory::Pdf;
        settings.order = SortOrder::Size;
        settings.scope.project = Some(PathBuf::from("/tmp/project"));
        settings.scope.direct_only = true;
        settings.scope.age_days = 7;
        settings.mark_filter = "starred".into();
        settings.layout = "gallery".into();
        assert_eq!(settings.active_filter_count(), 7);
    }

    #[test]
    fn saved_browse_preferences_keep_raw_folders_and_clear_selection() {
        let settings = Preferences {
            kind: FileCategory::Html,
            order: SortOrder::Size,
            filter: "dir:reports robot".into(),
            scope: BrowseScope {
                project: Some(PathBuf::from("/tmp/project")),
                folder: Some(PathBuf::from(OsString::from_vec(
                    b"/tmp/project/reports-\xff".to_vec(),
                ))),
                direct_only: true,
                age_days: 7,
            },
            mark_filter: "important".into(),
            layout: "grouped".into(),
            selected: Some(PathBuf::from("/tmp/previous.html")),
            ..Preferences::default()
        };
        let saved = settings.to_json();
        let restored = Preferences::from_json(&saved).unwrap();
        assert_eq!(restored.to_json(), saved);
        assert!(restored.selected.is_none());
        let mut invalid = saved;
        invalid["age_days"] = serde_json::json!(1000);
        assert!(Preferences::from_json(&invalid).is_none());
    }

    pub(super) fn named(widget: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
        if widget.widget_name() == name {
            return Some(widget.clone());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            if let Some(found) = named(&current, name) {
                return Some(found);
            }
            child = current.next_sibling();
        }
        None
    }

    pub(super) fn wait(mut ready: impl FnMut() -> bool) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(12);
        while !ready() {
            assert!(
                Instant::now() < deadline,
                "Knowledge navigation did not reach the expected state"
            );
            while context.pending() {
                context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    #[ignore = "requires an isolated XDG profile and native GTK display"]
    fn native_project_folder_scope_preserves_filters_and_preview() {
        let data =
            PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG_DATA_HOME"));
        assert!(data.starts_with(std::env::temp_dir()));
        let source = data.join("navigation-fixture");
        fs::create_dir_all(source.join("project-a/eval/plots")).unwrap();
        fs::create_dir_all(source.join("project-b")).unwrap();
        fs::write(source.join("project-a/overview.txt"), "Overview").unwrap();
        fs::write(
            source.join("project-a/eval/metrics.csv"),
            "step,score\n1,2\n",
        )
        .unwrap();
        fs::write(source.join("project-a/eval/plots/curve.txt"), "Curve").unwrap();
        fs::write(source.join("project-b/other.txt"), "Other").unwrap();
        gtk::init().unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Navigation parity").unwrap();
        let identity = jwm_knowledge::local_source::root_identity(&source).unwrap();
        store
            .allow_root(space, &source, &identity.key_bytes())
            .unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.KnowledgeNavigationAcceptance")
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
        gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
        let project: gtk::ComboBoxText = named(window.upcast_ref(), "jwm-knowledge-source-project")
            .unwrap()
            .downcast()
            .unwrap();
        let folder: gtk::ComboBoxText = named(window.upcast_ref(), "jwm-knowledge-source-folder")
            .unwrap()
            .downcast()
            .unwrap();
        let direct: gtk::CheckButton =
            named(window.upcast_ref(), "jwm-knowledge-source-direct-only")
                .unwrap()
                .downcast()
                .unwrap();
        let list: gtk::ListBox = named(window.upcast_ref(), "jwm-knowledge-source-files")
            .unwrap()
            .downcast()
            .unwrap();
        let query: gtk::Entry = named(window.upcast_ref(), "jwm-knowledge-source-filter")
            .unwrap()
            .downcast()
            .unwrap();
        wait(|| list.row_at_index(3).is_some());
        project.set_active(Some(1));
        wait(|| list.row_at_index(2).is_some() && list.row_at_index(3).is_none());
        direct.set_active(true);
        wait(|| list.row_at_index(0).is_some() && list.row_at_index(1).is_none());
        folder.set_active(Some(1));
        wait(|| {
            folder.active_text().is_some_and(|name| name == "eval")
                && list.row_at_index(0).is_some()
                && list.row_at_index(1).is_none()
        });
        direct.set_active(false);
        query.set_text("dir:plots curve");
        wait(|| list.row_at_index(0).is_some() && list.row_at_index(1).is_none());
        assert!(store.documents(space, None).unwrap().is_empty());
        gtk::prelude::WidgetExt::activate_action(&window, "win.files-mode", None).unwrap();
        gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
        wait(|| {
            query.text() == "dir:plots curve"
                && folder.active_text().is_some_and(|name| name == "eval")
                && list.row_at_index(0).is_some()
        });
        window.close();
    }

    #[test]
    #[ignore = "requires an isolated XDG profile and native GTK display"]
    fn native_gallery_loads_verified_thumbnails_and_mirrors_selection() {
        let data =
            PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG_DATA_HOME"));
        assert!(data.starts_with(std::env::temp_dir()));
        let source = data.join("gallery-fixture");
        fs::create_dir_all(&source).unwrap();
        gtk::init().unwrap();
        let image =
            gtk::gdk_pixbuf::Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, false, 8, 32, 24)
                .unwrap();
        image.fill(0x2244ccff);
        image.savev(source.join("first.png"), "png", &[]).unwrap();
        image.fill(0xcc4422ff);
        image.savev(source.join("second.png"), "png", &[]).unwrap();
        fs::write(
            source.join("note.txt"),
            "Gallery selection follows source preview.",
        )
        .unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Gallery parity").unwrap();
        let identity = jwm_knowledge::local_source::root_identity(&source).unwrap();
        store
            .allow_root(space, &source, &identity.key_bytes())
            .unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.KnowledgeGalleryAcceptance")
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
        gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
        let kind: gtk::ComboBoxText = named(window.upcast_ref(), "jwm-knowledge-source-kind")
            .unwrap()
            .downcast()
            .unwrap();
        let layout: gtk::ComboBoxText = named(window.upcast_ref(), "jwm-knowledge-source-layout")
            .unwrap()
            .downcast()
            .unwrap();
        let list: gtk::ListBox = named(window.upcast_ref(), "jwm-knowledge-source-files")
            .unwrap()
            .downcast()
            .unwrap();
        let gallery: gtk::FlowBox = named(window.upcast_ref(), "jwm-knowledge-source-gallery")
            .unwrap()
            .downcast()
            .unwrap();
        wait(|| list.row_at_index(2).is_some());
        kind.set_active_id(Some("image"));
        layout.set_active_id(Some("gallery"));
        wait(|| gallery.child_at_index(1).is_some() && gallery.is_mapped());
        let thumbnail: gtk::Picture = named(
            gallery.upcast_ref(),
            "jwm-knowledge-source-gallery-thumbnail",
        )
        .unwrap()
        .downcast()
        .unwrap();
        wait(|| thumbnail.paintable().is_some());
        gallery.select_child(&gallery.child_at_index(1).unwrap());
        wait(|| list.selected_row().is_some_and(|row| row.index() == 1));
        assert!(store.documents(space, None).unwrap().is_empty());
        kind.set_active_id(Some("text"));
        wait(|| gallery.child_at_index(0).is_some() && gallery.child_at_index(1).is_none());
        layout.set_active_id(Some("list"));
        wait(|| gallery.child_at_index(0).is_none() && list.is_mapped());
        window.close();
    }
}
