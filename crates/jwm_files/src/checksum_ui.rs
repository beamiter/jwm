//! On-demand, cancellable SHA-256 digest in the file properties window.
use crate::{device_release, wake::Completion};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::{Cancellation, ChecksumError, FileIdentity, file_sha256};
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::mpsc,
};

struct Work {
    path: PathBuf,
    cancel: Cancellation,
    completion: Completion,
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

pub(super) struct Section {
    path: PathBuf,
    identity: Cell<Option<FileIdentity>>,
    active: RefCell<Option<Rc<Work>>>,
    digest: RefCell<Option<String>>,
    closed: Cell<bool>,
    container: gtk::Box,
    button: gtk::Button,
    copy: gtk::Button,
    status: gtk::Label,
}

impl Section {
    pub(super) fn attach(panel: &gtk::Window, layout: &gtk::Box, path: &Path) -> Rc<Self> {
        let container = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let button = gtk::Button::with_label("计算 SHA-256");
        button.set_widget_name("jwm-files-checksum-calculate");
        button.set_halign(gtk::Align::Start);
        controls.append(&button);
        let copy = gtk::Button::with_label("复制摘要");
        copy.set_widget_name("jwm-files-checksum-copy");
        copy.set_visible(false);
        controls.append(&copy);
        container.append(&controls);

        let status = gtk::Label::new(None);
        status.set_widget_name("jwm-files-checksum-value");
        status.add_css_class("monospace");
        status.add_css_class("jwm-checksum-value");
        status.set_xalign(0.0);
        status.set_wrap(true);
        status.set_wrap_mode(gtk::pango::WrapMode::Char);
        status.set_selectable(true);
        status.set_visible(false);
        container.append(&status);
        container.set_visible(false);
        layout.append(&container);

        let section = Rc::new(Self {
            path: path.to_path_buf(),
            identity: Cell::new(None),
            active: RefCell::new(None),
            digest: RefCell::new(None),
            closed: Cell::new(false),
            container,
            button,
            copy,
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
        section.copy.connect_clicked({
            let section = Rc::downgrade(&section);
            move |button| {
                if let Some(section) = section.upgrade()
                    && let Some(hex) = section.digest.borrow().as_deref()
                {
                    gtk::prelude::WidgetExt::display(button)
                        .clipboard()
                        .set_text(hex);
                    button.set_label("已复制");
                    let weak = button.downgrade();
                    glib::timeout_add_local_once(std::time::Duration::from_secs(2), move || {
                        if let Some(button) = weak.upgrade() {
                            button.set_label("复制摘要");
                        }
                    });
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
        let work = Rc::new(Work {
            path: self.path.clone(),
            cancel: Cancellation::default(),
            completion: Completion::default(),
        });
        ACTIVE.with_borrow_mut(|active| {
            active.retain(|work| work.strong_count() > 0);
            active.push(Rc::downgrade(&work));
        });
        self.active.replace(Some(work.clone()));
        self.digest.take();
        self.copy.set_visible(false);
        self.button.set_label("取消计算");
        self.status.set_text("正在计算 SHA-256…");
        self.status.set_visible(true);
        let section = Rc::downgrade(self);
        let (path, cancel) = (work.path.clone(), work.cancel.clone());
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || file_sha256(&path, identity, &cancel)).await;
            work.completion.finish();
            let Some(section) = section.upgrade() else {
                return;
            };
            section.active.take();
            if section.closed.get() {
                return;
            }
            section.button.set_label("重新计算");
            section.button.set_sensitive(true);
            if work.cancel.check().is_err() {
                section.status.set_text("已取消计算。");
                return;
            }
            match result {
                Ok(Ok(digest)) => {
                    let hex = digest.hex();
                    section.status.set_text(&format!("SHA-256：{hex}"));
                    section.digest.replace(Some(hex));
                    section.copy.set_label("复制摘要");
                    section.copy.set_visible(true);
                }
                Ok(Err(ChecksumError::Cancelled)) => section.status.set_text("已取消计算。"),
                Ok(Err(ChecksumError::Changed)) => {
                    section.status.set_text("所选文件已变化，请重新打开属性。");
                }
                Ok(Err(ChecksumError::NotRegular)) => {
                    section.status.set_text("仅支持为普通文件计算校验和。");
                }
                Ok(Err(ChecksumError::Io(error))) => {
                    section.status.set_text(&format!("无法计算校验和：{error}"));
                }
                Err(_) => section.status.set_text("校验和计算未返回结果。"),
            }
        });
    }
}
