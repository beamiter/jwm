//! Browse and preview files directly inside authorized Knowledge source roots.

mod catalog;
mod preview;

use super::{
    Job, TabState, View, clear_rows, display_path, error_text, image, media, pdf, scroll,
    supports_source,
};
use catalog::{FileCategory, SortOrder, SourceFile, scan_roots, sort_files};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::Cancellation;
use jwm_knowledge::{
    code_workspace, image_workspace, media_workspace, pdf_workspace,
    store::{Root, SpaceId},
    text_workspace,
};
use std::{
    cell::{Cell, RefCell},
    ffi::OsStr,
    path::{Path, PathBuf},
    rc::Rc,
};

const PAGE_SIZE: usize = 80;

#[derive(Clone)]
pub(super) struct Preferences {
    kind: FileCategory,
    order: SortOrder,
    filter: String,
    selected: Option<PathBuf>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            kind: FileCategory::All,
            order: SortOrder::RecentlyAdded,
            filter: String::new(),
            selected: None,
        }
    }
}

#[derive(PartialEq, Eq)]
struct Scope {
    space: SpaceId,
    roots: Vec<Root>,
}

pub(super) struct Pane {
    page: gtk::Box,
    kind: gtk::ComboBoxText,
    sort: gtk::ComboBoxText,
    filter: gtk::Entry,
    summary: gtk::Label,
    list: gtk::ListBox,
    pages: gtk::Box,
    page_label: gtk::Label,
    previous: gtk::Button,
    next: gtk::Button,
    offset: Cell<usize>,
    scope: RefCell<Option<Scope>>,
    files: RefCell<Vec<SourceFile>>,
    visible: RefCell<Vec<usize>>,
    truncated: Cell<bool>,
    rendered: Cell<bool>,
    updating: Cell<bool>,
    epoch: Cell<u64>,
    cancel: RefCell<Option<Cancellation>>,
    reader: gtk::Stack,
    preview: preview::Pane,
    collect: gtk::Button,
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
        page.append(&controls);

        let filter = gtk::Entry::builder()
            .placeholder_text("筛选文件名或路径…")
            .hexpand(true)
            .width_chars(6)
            .build();
        filter.set_widget_name("jwm-knowledge-source-filter");
        crate::browser_chrome::accessible_text(&filter, "按文件名筛选来源目录中的文件", None);
        page.append(&filter);

        let summary = gtk::Label::builder()
            .single_line_mode(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .xalign(0.0)
            .build();
        summary.set_widget_name("jwm-knowledge-source-summary");
        summary.add_css_class("dim-label");
        page.append(&summary);

        let list = gtk::ListBox::new();
        list.set_widget_name("jwm-knowledge-source-files");
        list.add_css_class("jwm-knowledge-list");
        list.set_activate_on_single_click(false);
        page.append(&scroll(&list));

        let previous = gtk::Button::from_icon_name("go-previous-symbolic");
        let next = gtk::Button::from_icon_name("go-next-symbolic");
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
        preview_column.append(preview.widget());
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
            filter,
            summary,
            list,
            pages,
            page_label,
            previous,
            next,
            offset: Cell::default(),
            scope: RefCell::default(),
            files: RefCell::default(),
            visible: RefCell::default(),
            truncated: Cell::default(),
            rendered: Cell::default(),
            updating: Cell::default(),
            epoch: Cell::default(),
            cancel: RefCell::default(),
            reader,
            preview,
            collect,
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
        self.filter.connect_changed(move |entry| {
            entry.set_icon_from_icon_name(
                gtk::EntryIconPosition::Secondary,
                (!entry.text().is_empty()).then_some("edit-clear-symbolic"),
            );
            if let Some(view) = weak.upgrade() {
                view.adapt_source_filters(false);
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
        for (button, back) in [(&self.previous, true), (&self.next, false)] {
            let weak = Rc::downgrade(view);
            button.connect_clicked(move |_| {
                let Some(view) = weak.upgrade() else { return };
                let offset = &view.source_browser.offset;
                offset.set(if back {
                    offset.get().saturating_sub(PAGE_SIZE)
                } else {
                    offset.get() + PAGE_SIZE
                });
                view.render_source_files(false, true);
            });
        }

        let weak = Rc::downgrade(view);
        self.list.connect_row_selected(move |_, row| {
            if let Some(view) = weak
                .upgrade()
                .filter(|view| !view.source_browser.updating.get())
                && let Some(row) = row
            {
                view.preview_source_row(row.index());
            }
        });
        let weak = Rc::downgrade(view);
        self.list.connect_row_activated(move |_, row| {
            if let Some(view) = weak.upgrade() {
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
        self.updating.set(true);
        self.kind.set_active_id(Some(settings.kind.id()));
        self.sort.set_active_id(Some(settings.order.id()));
        self.filter.set_text(&settings.filter);
        self.updating.set(false);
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
        self.collect.set_visible(false);
        self.reader.set_visible_child_name("reader");
    }

    pub(super) fn showing_preview(&self) -> bool {
        self.reader.visible_child_name().as_deref() == Some("preview")
    }

    pub(super) fn cancel(&self) {
        self.cancel_scan();
        self.cancel_preview();
        self.preview.clear_media();
    }

    pub(super) fn clear(&self) {
        self.cancel_scan();
        self.scope.take();
        self.files.borrow_mut().clear();
        self.visible.borrow_mut().clear();
        self.truncated.set(false);
        self.rendered.set(false);
        self.offset.set(0);
        self.updating.set(true);
        clear_rows(&self.list);
        self.updating.set(false);
        self.pages.set_visible(false);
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
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl View {
    pub(crate) fn preview_media_path(&self) -> Option<PathBuf> {
        self.source_browser.preview.media_path()
    }

    pub(crate) fn release_media_preview(&self, under: &dyn Fn(&Path) -> bool) {
        let pane = &self.source_browser;
        if pane.preview.media_path().as_deref().is_some_and(under) {
            pane.preview.show_error(crate::device_release::PREPARING);
        }
    }

    pub(super) fn leave_source_preview(&self, state: &TabState) {
        if self.source_browser.showing_preview() {
            self.source_browser.show_reader();
            self.layout.set_document(state.document.is_some());
        }
    }

    pub(super) fn resume_source_preview(self: &Rc<Self>, state: &TabState) {
        if state.shows_source_files() && !self.source_browser.showing_preview() {
            if self.source_browser.rendered.get() {
                self.render_source_files(false, false);
            } else if self.source_browser.cancel.borrow().is_none() {
                self.refresh_source_browser();
            }
        }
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
            state.source_preferences.selected = None;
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
        let Some(space) = state.space else {
            pane.clear();
            pane.set_summary("请先创建知识空间。");
            return;
        };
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
            let result = gio::spawn_blocking(move || scan_roots(&roots, &docs, &cancel)).await;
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
                Ok(Ok(mut outcome)) => {
                    if state.source_preferences.order != SortOrder::RecentlyAdded {
                        sort_files(&mut outcome.files, state.source_preferences.order);
                    }
                    let first_render = !pane.rendered.replace(true);
                    pane.files.replace(outcome.files);
                    pane.truncated.set(outcome.truncated);
                    view.render_source_files(first_render, false);
                }
                _ => pane.set_summary("无法读取来源目录。"),
            }
        });
    }

    fn render_source_files(self: &Rc<Self>, restore_page: bool, preview_selection: bool) {
        let pane = &self.source_browser;
        if !pane.rendered.get() {
            return;
        }
        let Some(state) = self.current().filter(|state| state.shows_source_files()) else {
            return;
        };
        let settings = state.source_preferences;
        let auto_preview = preview_selection || state.document.is_none() || pane.showing_preview();
        let needle = settings.filter.trim().to_lowercase();
        pane.updating.set(true);
        clear_rows(&pane.list);
        let files = pane.files.borrow();
        let matches: Vec<usize> = files
            .iter()
            .enumerate()
            .filter(|(_, file)| settings.kind.matches(file) && file.search_key.contains(&needle))
            .map(|(index, _)| index)
            .collect();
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
        pane.offset.set(offset);
        let end = (offset + PAGE_SIZE).min(matches.len());
        pane.visible.replace(matches[offset..end].to_vec());
        for &index in &matches[offset..end] {
            let file = &files[index];
            pane.list
                .append(&file_row(file, &display_path(&file.relative)));
        }
        let row = selected
            .filter(|&index| (offset..end).contains(&index))
            .map_or(0, |index| index - offset);
        let selected_row = pane.list.row_at_index(row as i32);
        pane.list.select_row(selected_row.as_ref());
        pane.updating.set(false);
        pane.pages.set_visible(matches.len() > PAGE_SIZE);
        pane.previous.set_sensitive(offset > 0);
        pane.next.set_sensitive(end < matches.len());
        pane.page_label.set_text(&format!(
            "{} / {}",
            offset / PAGE_SIZE + 1,
            matches.len().div_ceil(PAGE_SIZE).max(1)
        ));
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
        self.update(|state| state.source_preferences.selected = Some(file.full.clone()));
        pane.cancel_preview();
        pane.reader.set_visible_child_name("preview");
        pane.collect
            .set_visible(supports_source(file.full.as_os_str()));
        pane.collect.set_label(if file.collected_id.is_some() {
            "阅读原文"
        } else {
            "收藏并阅读"
        });
        pane.preview.show_loading(&file.full);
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

fn file_row(file: &SourceFile, rel_text: &str) -> gtk::ListBoxRow {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 2);
    body.set_margin_top(5);
    body.set_margin_bottom(5);
    body.set_margin_start(8);
    body.set_margin_end(8);

    let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let badge = gtk::Label::new(Some(file.category.label()));
    badge.add_css_class("jwm-knowledge-badge");
    top.append(&badge);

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
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        let sub = gtk::Label::builder()
            .label(display_path(parent))
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        sub.add_css_class("dim-label");
        sub.add_css_class("jwm-knowledge-row-path");
        body.append(&sub);
    }

    gtk::ListBoxRow::builder()
        .child(&body)
        .tooltip_text(display_path(&file.full))
        .build()
}
