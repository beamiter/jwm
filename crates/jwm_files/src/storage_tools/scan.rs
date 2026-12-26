//! Worker registration, scan status and progress shared by both storage tools.
use super::{Language, Panel, Tool};
use crate::{
    directory_usage_ui, duplicate_finder_ui as duplicates, space_analyzer_ui as space,
    transfer_progress::format_bytes,
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{Cancellation, DirectoryUsageError, ListError, display_native_name};
use std::{
    io,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

enum Report {
    Space(space::SpaceReport),
    Duplicates(duplicates::DuplicateReport),
}

fn changed(lang: Language) -> &'static str {
    lang.text(
        "文件夹已移动、替换或删除。请返回文件浏览器重新打开。",
        "This folder changed or moved. Open it again in Files.",
    )
}

fn read_failure(lang: Language, error: io::Error) -> &'static str {
    match error.raw_os_error() {
        Some(libc::ENOENT | libc::ENOTDIR | libc::ESTALE) => changed(lang),
        Some(libc::ELOOP) => lang.text(
            "此路径包含符号链接，请直接打开目标文件夹。",
            "This path contains a symbolic link. Open the destination folder directly.",
        ),
        Some(libc::EPERM | libc::EACCES) => lang.text(
            "没有读取此目录的权限。请检查文件夹权限。",
            "Access denied. Check the folder permissions.",
        ),
        _ => lang.text(
            "无法读取此目录。请检查存储设备后重试。",
            "Cannot read this folder. Check the storage device and try again.",
        ),
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Progress {
    Entries(usize),
    Samples(usize, usize),
    Digest { file: usize, done: u64, bytes: u64 },
}

pub(crate) type ProgressSlot = Arc<Mutex<Progress>>;

impl Progress {
    pub(crate) fn publish(self, slot: &ProgressSlot) {
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = self;
    }

    fn label(self, language: Language) -> String {
        match (self, language) {
            (Self::Entries(n), Language::Chinese) => format!("正在扫描 · {n} 项"),
            (Self::Entries(1), Language::English) => "Scanning · 1 entry".into(),
            (Self::Entries(n), Language::English) => format!("Scanning · {n} entries"),
            (Self::Samples(n, total), Language::Chinese) => format!("比对文件 · {n} / {total}"),
            (Self::Samples(n, total), Language::English) => format!("Comparing · {n} / {total}"),
            (Self::Digest { file, done, bytes }, _) => {
                let stage = language.text("完整校验", "Verifying file");
                format!(
                    "{stage} #{file} · {} / {}",
                    format_bytes(done),
                    format_bytes(bytes)
                )
            }
        }
    }
}

#[derive(Clone)]
struct ScanView {
    container: gtk::Box,
    title: gtk::Label,
    progress: gtk::ProgressBar,
    detail: gtk::Label,
}

impl ScanView {
    fn new(tool: Tool, lang: Language) -> Self {
        let container = gtk::Box::new(gtk::Orientation::Vertical, 10);
        container.set_valign(gtk::Align::Center);
        container.set_halign(gtk::Align::Center);
        container.set_vexpand(true);
        let (icon, heading) = match tool {
            Tool::Space => (
                "drive-harddisk-symbolic",
                lang.text("统计各文件夹的大小", "Measuring files and folders"),
            ),
            Tool::Duplicates => (
                "edit-find-replace-symbolic",
                lang.text("查找内容相同的文件", "Looking for identical files"),
            ),
        };
        let icon = gtk::Image::from_icon_name(icon);
        icon.set_pixel_size(36);
        icon.add_css_class("dim-label");
        let title = gtk::Label::new(Some(heading));
        title.add_css_class("heading");
        let detail = gtk::Label::builder()
            .wrap(true)
            .max_width_chars(40)
            .justify(gtk::Justification::Center)
            .build();
        detail.add_css_class("dim-label");
        detail.set_text(lang.text("正在扫描…", "Scanning…"));
        let progress = gtk::ProgressBar::new();
        progress.set_visible(false);
        progress.set_size_request(240, -1);
        container.append(&icon);
        container.append(&title);
        container.append(&detail);
        container.append(&progress);
        Self {
            container,
            title,
            progress,
            detail,
        }
    }

    fn update(&self, value: Progress, lang: Language) {
        self.detail.set_text(&value.label(lang));
        let fraction = match value {
            Progress::Entries(_) => None,
            Progress::Samples(n, total) => Some(n as f64 / total.max(1) as f64),
            Progress::Digest { done, bytes, .. } => Some(done as f64 / bytes.max(1) as f64),
        };
        self.progress.set_visible(fraction.is_some());
        if let Some(fraction) = fraction {
            self.progress.set_fraction(fraction);
        }
    }

    fn stopped(&self, panel: &Panel, message: &str) {
        self.progress.set_visible(false);
        self.title
            .set_text(panel.lang.text("未生成报告", "No report available"));
        self.detail.set_text(message);
        panel.message(panel.lang.text("重新扫描 (Ctrl+R)", "Refresh (Ctrl+R)"));
    }
}

impl Panel {
    pub(super) fn start(self: &Rc<Self>, query: Option<&str>) {
        if self.scan.borrow().is_some() {
            return;
        }
        let root = self.root.borrow().clone();
        if self.preparing(&root) {
            return;
        }
        // Move focus before disabling GtkSearchEntry or dismantling the
        // rows so GTK can finish editing and dismiss the input method.
        self.refresh.grab_focus();
        self.clear_filter();
        if let Some(query) = query {
            self.search.set_text(query);
        }
        self.search.set_sensitive(false);
        self.count.set_text("");
        self.partial.set_visible(false);
        self.up.set_sensitive(false);
        while let Some(widget) = self.body.first_child() {
            self.body.remove(&widget);
        }
        for value in &self.metrics {
            value.set_label("—");
        }
        let title = display_native_name(root.path.as_os_str());
        self.path.set_text(&title);
        self.path.set_tooltip_text(Some(&title));
        self.refresh
            .set_label(self.lang.text("取消扫描", "Cancel scan"));
        self.activity.start();
        self.message(self.lang.text(
            "只读扫描，可随时取消。",
            "Read only. You can cancel at any time.",
        ));
        let loading = ScanView::new(self.tool, self.lang);
        self.body.append(&loading.container);
        let progress_view = loading.clone();
        let slot = Arc::new(Mutex::new(Progress::Entries(0)));
        let cancel = Cancellation::default();
        let work = directory_usage_ui::Work::track(&root.path, cancel.clone());
        self.scan.replace(Some(cancel.clone()));
        let weak = Rc::downgrade(self);
        let progress = slot.clone();
        let ticket = cancel.clone();
        glib::timeout_add_local(Duration::from_millis(120), move || {
            let Some(panel) = weak.upgrade().filter(|_| ticket.check().is_ok()) else {
                return glib::ControlFlow::Break;
            };
            let update = *progress.lock().unwrap_or_else(|e| e.into_inner());
            progress_view.update(update, panel.lang);
            glib::ControlFlow::Continue
        });
        let tool = self.tool;
        let worker = cancel.clone();
        let lang = self.lang;
        let stopped = lang.text("扫描已取消。", "Scan cancelled.");
        let request = gio::spawn_blocking(move || match tool {
            Tool::Space => space::analyze_directory(root, &worker, &slot)
                .map(Report::Space)
                .map_err(|error| match error {
                    DirectoryUsageError::Cancelled => stopped,
                    DirectoryUsageError::RootChanged => changed(lang),
                    DirectoryUsageError::Io(error) => read_failure(lang, error),
                }),
            Tool::Duplicates => duplicates::find_duplicates(root, &worker, &slot)
                .map(Report::Duplicates)
                .map_err(|error| match error {
                    ListError::Cancelled => stopped,
                    ListError::ReadDirectory { source, .. } => read_failure(lang, source),
                }),
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = request.await;
            work.finish();
            let cancelled = cancel.check().is_err();
            cancel.cancel(); // retire the progress subscription
            let Some(panel) = weak.upgrade().filter(|panel| panel.scan.take().is_some()) else {
                return;
            };
            panel.up.set_sensitive(!panel.ancestors.borrow().is_empty());
            panel.activity.stop();
            panel
                .refresh
                .set_label(panel.lang.text("重新扫描", "Refresh"));
            panel.refresh.set_sensitive(true);
            if cancelled {
                loading.stopped(&panel, stopped);
                return;
            }
            match result {
                Ok(Ok(report)) => {
                    panel.body.remove(&loading.container);
                    let summary = match &report {
                        Report::Space(data) => &data.summary,
                        Report::Duplicates(data) => &data.summary,
                    };
                    panel.message(&summary.label(panel.lang));
                    if summary.incomplete {
                        panel
                            .partial
                            .set_tooltip_text(Some(&summary.label(panel.lang)));
                        panel.partial.set_visible(true);
                    }
                    panel.search.set_sensitive(true);
                    if panel.refresh.has_focus()
                        || panel.window.upgrade().is_some_and(|window| {
                            gtk::prelude::GtkWindowExt::focus(&window).is_none()
                        })
                    {
                        panel.search.grab_focus();
                    }
                    match report {
                        Report::Space(data) => space::present(&panel, data),
                        Report::Duplicates(data) => duplicates::present(&panel, data),
                    }
                }
                Ok(Err(reason)) => loading.stopped(&panel, reason),
                Err(_) => loading.stopped(
                    &panel,
                    panel
                        .lang
                        .text("扫描失败，请重试。", "Scan failed. Please try again."),
                ),
            }
        });
    }
}
