//! On-demand, cancellable usage summaries in the file properties window.
use crate::{device_release, wake::Completion};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{
    Cancellation, DirectoryUsage, DirectoryUsageError, FileIdentity, directory_usage,
};
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::mpsc,
};

/// Shared registration for local, read-only tree scans. Keep this alive
/// until the worker has dropped its descriptors, even if its window closed.
pub(super) struct Work {
    path: PathBuf,
    cancel: Cancellation,
    completion: Completion,
}

impl Work {
    pub(super) fn track(path: &Path, cancel: Cancellation) -> Rc<Self> {
        let work = Rc::new(Self {
            path: path.to_owned(),
            cancel,
            completion: Completion::default(),
        });
        ACTIVE.with_borrow_mut(|active| {
            active.retain(|work| work.strong_count() > 0);
            active.push(Rc::downgrade(&work));
        });
        work
    }

    pub(super) fn finish(&self) {
        self.completion.finish();
    }
}

thread_local! {
    static ACTIVE: RefCell<Vec<Weak<Work>>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn device_paths() -> Vec<PathBuf> {
    ACTIVE.with_borrow(|active| {
        active
            .iter()
            .filter_map(Weak::upgrade)
            .map(|work| work.path.clone())
            .collect()
    })
}

pub(super) fn release_on_mount(under: &dyn Fn(&Path) -> bool) -> Vec<mpsc::Receiver<()>> {
    ACTIVE.with_borrow(|active| {
        active
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|work| under(&work.path))
            .map(|work| {
                work.cancel.cancel();
                work.completion.wait()
            })
            .collect()
    })
}

fn display_bytes(bytes: u64) -> String {
    if bytes >= 1024 {
        let human = glib::format_size_full(bytes, glib::FormatSizeFlags::IEC_UNITS);
        format!("{bytes} 字节（{human}）")
    } else {
        format!("{bytes} 字节")
    }
}

fn summarize(usage: DirectoryUsage) -> String {
    let mut lines = Vec::new();
    if usage.incomplete || usage.skipped != 0 {
        lines.push("部分结果".to_owned());
    }
    lines.push(format!("文件大小：{}", display_bytes(usage.logical_bytes)));
    lines.push(format!(
        "文件占用空间：{}",
        display_bytes(usage.allocated_bytes)
    ));
    lines.push(format!(
        "{} 个文件 · {} 个子目录 · {} 个符号链接 · {} 个其他项目",
        usage.files, usage.directories, usage.symlinks, usage.other,
    ));
    if usage.skipped != 0 {
        lines.push(format!(
            "已跳过 {} 个未能完成核对的项目或目录。",
            usage.skipped
        ));
    }
    if usage.excluded_mounts != 0 {
        lines.push(format!("已跳过 {} 个挂载点。", usage.excluded_mounts));
    }
    if usage.incomplete && usage.skipped == 0 {
        lines.push("已达到统计范围上限。".into());
    }
    lines.join("\n")
}

pub(super) struct Section {
    path: PathBuf,
    identity: Cell<Option<FileIdentity>>,
    active: RefCell<Option<Rc<Work>>>,
    closed: Cell<bool>,
    container: gtk::Box,
    button: gtk::Button,
    status: gtk::Label,
}

impl Section {
    pub(super) fn attach(panel: &gtk::Window, layout: &gtk::Box, path: &Path) -> Rc<Self> {
        let container = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let button = gtk::Button::with_label("计算大小");
        button.set_widget_name("jwm-files-directory-usage-calculate");
        button.set_halign(gtk::Align::Start);
        container.append(&button);
        let status = gtk::Label::new(None);
        status.set_widget_name("jwm-files-directory-usage-status");
        status.set_xalign(0.0);
        status.set_wrap(true);
        status.set_selectable(true);
        status.set_visible(false);
        container.append(&status);
        container.set_visible(false);
        layout.append(&container);

        let section = Rc::new(Self {
            path: path.to_path_buf(),
            identity: Cell::new(None),
            active: RefCell::new(None),
            closed: Cell::new(false),
            container,
            button,
            status,
        });
        section.button.connect_clicked({
            let section = Rc::downgrade(&section);
            move |_| {
                if let Some(section) = section.upgrade() {
                    section.activate();
                }
            }
        });
        panel.connect_close_request({
            let section = Rc::downgrade(&section);
            move |_| {
                if let Some(section) = section.upgrade() {
                    section.close();
                }
                glib::Propagation::Proceed
            }
        });
        panel.connect_destroy({
            let section = section.clone();
            move |_| section.close()
        });
        section
    }

    pub(super) fn enable(&self, identity: FileIdentity) {
        if !self.closed.get() {
            self.identity.set(Some(identity));
            self.container.set_visible(true);
        }
    }

    fn close(&self) {
        self.closed.set(true);
        if let Some(work) = self.active.borrow().as_ref() {
            work.cancel.cancel();
        }
    }

    fn activate(self: &Rc<Self>) {
        if self.closed.get() {
            return;
        }
        if let Some(work) = self.active.borrow().as_ref() {
            work.cancel.cancel();
            self.button.set_sensitive(false);
            self.status.set_text("正在取消计算…");
            return;
        }
        let Some(identity) = self.identity.get() else {
            return;
        };
        if device_release::is_preparing(&self.path) {
            self.status.set_text(device_release::PREPARING);
            self.status.set_visible(true);
            return;
        }
        let work = Work::track(&self.path, Cancellation::default());
        self.active.replace(Some(work.clone()));
        self.button.set_label("取消计算");
        self.status.set_text("正在计算文件夹大小…");
        self.status.set_visible(true);
        let section = Rc::downgrade(self);
        let (path, cancel) = (work.path.clone(), work.cancel.clone());
        glib::spawn_future_local(async move {
            let result =
                gio::spawn_blocking(move || directory_usage(&path, identity, &cancel)).await;
            // The result carries counts only. The worker's root and open
            // directories have all dropped before a detach can continue.
            work.finish();
            let Some(section) = section.upgrade() else {
                return;
            };
            section.active.take();
            if section.closed.get() {
                return;
            }
            section.button.set_label("重新计算");
            section.button.set_sensitive(true);
            let text = if work.cancel.check().is_err() {
                "已取消计算。".into()
            } else {
                match result {
                    Ok(Ok(usage)) => summarize(usage),
                    Ok(Err(DirectoryUsageError::Cancelled)) => "已取消计算。".into(),
                    Ok(Err(DirectoryUsageError::RootChanged)) => {
                        "所选文件夹已变化，请重新打开属性。".into()
                    }
                    Ok(Err(error)) => format!("无法计算文件夹大小：{error}"),
                    Err(_) => "文件夹大小计算未返回结果。".into(),
                }
            };
            section.status.set_text(&text);
        });
    }
}
