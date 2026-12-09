//! Browse supported files directly inside authorized Knowledge source roots.

use super::{
    Job, View, clear_rows, display_path, error_text, image, media, pdf, scroll, supports_source,
};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::{Cancellation, FileIdentity};
use jwm_knowledge::{
    code_workspace, image_workspace, media_workspace, pdf_workspace,
    store::{Document, Root},
    text_workspace,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    rc::Rc,
};

const MAX_DEPTH: usize = 12;
const MAX_FILES: usize = 2_000;
const SKIP_DIRS: &[&str] = &[
    "node_modules",
    "target",
    "__pycache__",
    "dist",
    "build",
    ".git",
    ".svn",
    ".hg",
];

#[derive(Clone)]
struct SourceFile {
    root: PathBuf,
    relative: PathBuf,
    full: PathBuf,
    identity: FileIdentity,
    kind: &'static str,
    collected_id: Option<String>,
}

struct ScanOutcome {
    files: Vec<SourceFile>,
    truncated: bool,
}

pub(super) struct Pane {
    page: gtk::Box,
    filter: gtk::Entry,
    summary: gtk::Label,
    list: gtk::ListBox,
    files: RefCell<Vec<SourceFile>>,
    visible: RefCell<Vec<usize>>,
    truncated: Cell<bool>,
    epoch: Cell<u64>,
    cancel: RefCell<Option<Cancellation>>,
}

impl Pane {
    pub(super) fn new() -> Self {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 6);
        page.set_widget_name("jwm-knowledge-source-browser");
        let filter = gtk::Entry::builder()
            .placeholder_text("筛选来源文件…")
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
        list.set_activate_on_single_click(true);
        let placeholder = gtk::Label::builder()
            .label("当前来源目录中没有可浏览的支持文件。")
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .margin_top(20)
            .margin_bottom(20)
            .margin_start(12)
            .margin_end(12)
            .build();
        placeholder.add_css_class("dim-label");
        list.set_placeholder(Some(&placeholder));
        page.append(&scroll(&list));

        Self {
            page,
            filter,
            summary,
            list,
            files: RefCell::default(),
            visible: RefCell::default(),
            truncated: Cell::new(false),
            epoch: Cell::new(0),
            cancel: RefCell::default(),
        }
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.page
    }

    pub(super) fn connect(&self, view: &Rc<View>) {
        let weak = Rc::downgrade(view);
        self.filter.connect_changed(move |entry| {
            let has_text = !entry.text().is_empty();
            entry.set_icon_from_icon_name(
                gtk::EntryIconPosition::Secondary,
                has_text.then_some("edit-clear-symbolic"),
            );
            if let Some(view) = weak.upgrade() {
                view.source_browser.render_filtered();
            }
        });
        self.filter.connect_icon_release(|entry, pos| {
            if pos == gtk::EntryIconPosition::Secondary {
                entry.set_text("");
            }
        });
        let keys = gtk::EventControllerKey::new();
        let entry_weak = self.filter.downgrade();
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape
                && let Some(entry) = entry_weak.upgrade()
                && !entry.text().is_empty()
            {
                entry.set_text("");
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        self.filter.add_controller(keys);

        let weak = Rc::downgrade(view);
        self.list.connect_row_activated(move |_, row| {
            if let Some(view) = weak.upgrade() {
                view.open_source_browser_row(row.index());
            }
        });
    }

    pub(super) fn cancel(&self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.epoch.set(self.epoch.get().wrapping_add(1));
    }

    pub(super) fn clear(&self) {
        self.cancel();
        self.files.borrow_mut().clear();
        self.visible.borrow_mut().clear();
        self.truncated.set(false);
        clear_rows(&self.list);
        self.summary.set_text("");
    }

    pub(super) fn sync_collected(&self, documents: &[Document]) {
        let mut files = self.files.borrow_mut();
        if files.is_empty() {
            return;
        }
        let mut changed = false;
        for file in files.iter_mut() {
            let next = documents
                .iter()
                .find(|doc| doc.path == file.full)
                .map(|doc| doc.id.clone());
            if file.collected_id != next {
                file.collected_id = next;
                changed = true;
            }
        }
        drop(files);
        if changed {
            self.render_filtered();
        }
    }

    fn render_filtered(&self) {
        clear_rows(&self.list);
        let needle = self.filter.text().trim().to_lowercase();
        let files = self.files.borrow();
        let mut visible = self.visible.borrow_mut();
        visible.clear();
        for (index, file) in files.iter().enumerate() {
            let rel_text = display_path(&file.relative);
            if !needle.is_empty() && !rel_text.to_lowercase().contains(&needle) {
                continue;
            }
            visible.push(index);
            self.list.append(&file_row(file, &rel_text));
        }
        let total = files.len();
        let shown = visible.len();
        let truncated = self.truncated.get();
        let text = if total == 0 {
            "来源目录中暂无支持的文件。".to_owned()
        } else if !needle.is_empty() {
            format!("筛选显示 {shown} / {total} 个文件")
        } else if truncated {
            format!("已列出前 {total} 个支持的文件（点击即可阅读并收藏）")
        } else {
            format!("共 {total} 个支持的文件（点击即可阅读并收藏）")
        };
        self.summary.set_text(&text);
        self.summary.set_tooltip_text(Some(&text));
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl View {
    pub(super) fn refresh_source_browser(self: &Rc<Self>) {
        let pane = &self.source_browser;
        pane.cancel();
        let Some(state) = self.current() else {
            pane.clear();
            return;
        };
        let Some(space) = state.space else {
            pane.clear();
            pane.summary.set_text("请先创建并选择知识空间。");
            return;
        };
        let (roots, docs): (Vec<Root>, Vec<(PathBuf, String)>) = {
            let catalog = self.catalog.borrow();
            let roots = catalog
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
            let docs = catalog
                .documents
                .iter()
                .map(|doc| (doc.path.clone(), doc.id.clone()))
                .collect();
            (roots, docs)
        };
        if roots.is_empty() {
            pane.clear();
            pane.summary
                .set_text("尚未添加来源目录。请在左侧选择本地目录加入空间。");
            return;
        }
        let epoch = pane.epoch.get().wrapping_add(1);
        pane.epoch.set(epoch);
        let cancel = Cancellation::default();
        pane.cancel.replace(Some(cancel.clone()));
        pane.summary.set_text("正在扫描来源目录…");
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || scan_roots(&roots, &docs, &cancel)).await;
            let Some(view) = weak.upgrade() else {
                return;
            };
            if view.source_browser.epoch.get() != epoch
                || view.current().and_then(|s| s.space) != Some(space)
            {
                return;
            }
            view.source_browser.cancel.take();
            match result {
                Ok(Ok(outcome)) => {
                    view.source_browser.files.replace(outcome.files);
                    view.source_browser.truncated.set(outcome.truncated);
                    view.source_browser.render_filtered();
                }
                Ok(Err(_)) | Err(_) => {
                    view.source_browser
                        .summary
                        .set_text("无法读取部分来源目录。");
                }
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
        let file = {
            let visible = self.source_browser.visible.borrow();
            let files = self.source_browser.files.borrow();
            usize::try_from(row)
                .ok()
                .and_then(|idx| visible.get(idx).copied())
                .and_then(|file_idx| files.get(file_idx).cloned())
        };
        let Some(file) = file else {
            return;
        };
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

fn scan_roots(
    roots: &[Root],
    collected: &[(PathBuf, String)],
    cancel: &Cancellation,
) -> Result<ScanOutcome, ()> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    let mut truncated = false;
    for root in roots {
        if cancel.check().is_err() {
            return Err(());
        }
        let mut stack = vec![(root.path.clone(), PathBuf::new(), 0usize)];
        while let Some((dir, rel_dir, depth)) = stack.pop() {
            if cancel.check().is_err() {
                return Err(());
            }
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            let mut subdirs = Vec::new();
            for entry in entries.flatten() {
                if cancel.check().is_err() {
                    return Err(());
                }
                let name = entry.file_name();
                if let Some(text) = name.to_str()
                    && (text.starts_with('.') || SKIP_DIRS.contains(&text))
                {
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    continue;
                }
                let rel = rel_dir.join(&name);
                if meta.is_dir() {
                    if depth + 1 < MAX_DEPTH {
                        subdirs.push((entry.path(), rel, depth + 1));
                    }
                    continue;
                }
                if !meta.is_file() || !supports_source(&name) {
                    continue;
                }
                let full = root.path.join(&rel);
                if !seen.insert(full.clone()) {
                    continue;
                }
                let collected_id = collected
                    .iter()
                    .find(|(path, _)| path == &full)
                    .map(|(_, id)| id.clone());
                files.push(SourceFile {
                    root: root.path.clone(),
                    relative: rel,
                    full,
                    identity: FileIdentity {
                        device: meta.dev(),
                        inode: meta.ino(),
                    },
                    kind: file_kind_badge(&name),
                    collected_id,
                });
                if files.len() >= MAX_FILES {
                    truncated = true;
                    break;
                }
            }
            if truncated {
                break;
            }
            subdirs.reverse();
            stack.extend(subdirs);
        }
        if truncated {
            break;
        }
    }
    files.sort_by(|a, b| {
        a.relative
            .to_string_lossy()
            .to_lowercase()
            .cmp(&b.relative.to_string_lossy().to_lowercase())
    });
    Ok(ScanOutcome { files, truncated })
}

pub(super) fn file_kind_badge(name: &std::ffi::OsStr) -> &'static str {
    let path = Path::new(name);
    if pdf::supports(path) {
        "PDF"
    } else if image_workspace::supports_image(path) {
        "图片"
    } else if media_workspace::supports_media(path) {
        "媒体"
    } else if code_workspace::supports_code(path) {
        "代码"
    } else if text_workspace::supports_log(path) {
        "日志"
    } else if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"))
    {
        "MD"
    } else {
        "文本"
    }
}

fn file_row(file: &SourceFile, rel_text: &str) -> gtk::ListBoxRow {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 2);
    body.set_margin_top(5);
    body.set_margin_bottom(5);
    body.set_margin_start(8);
    body.set_margin_end(8);

    let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let badge = gtk::Label::new(Some(file.kind));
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
