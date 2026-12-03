//! Keep an accepted remote download alive while the browser changes directory.

use crate::{device_release, remote_docker, remote_location::RemoteLocation, remote_ssh};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{cell::RefCell, ffi::OsString, path::PathBuf, rc::Rc};

pub(super) struct Downloader {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    banner: gtk::Box,
    status: gtk::Label,
    cancel: gtk::Button,
    reveal: gtk::Button,
    dismiss: gtk::Button,
    pending: RefCell<Option<gio::Cancellable>>,
    chooser: RefCell<Option<gtk::FileChooserNative>>,
    folder: RefCell<Option<PathBuf>>,
}

impl Downloader {
    pub(super) fn install(window: &gtk::ApplicationWindow, footer: &gtk::Box) -> Rc<Self> {
        let banner = gtk::Box::builder().spacing(6).visible(false).build();
        banner.add_css_class("jwm-operation-banner");
        let status = gtk::Label::builder()
            .hexpand(true)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        status.set_widget_name("jwm-files-remote-download-status");
        let cancel = gtk::Button::with_label("取消下载");
        cancel.set_widget_name("jwm-files-remote-download-cancel");
        let reveal = gtk::Button::with_label("打开所在目录");
        let dismiss = gtk::Button::from_icon_name("window-close-symbolic");
        dismiss.add_css_class("flat");
        dismiss.set_tooltip_text(Some("关闭下载提示"));
        crate::browser_chrome::accessible_text(&dismiss, "关闭下载提示", None);
        banner.append(&status);
        banner.append(&cancel);
        banner.append(&reveal);
        banner.append(&dismiss);
        footer.append(&banner);
        let this = Rc::new(Self {
            window: window.downgrade(),
            banner,
            status,
            cancel,
            reveal,
            dismiss,
            pending: RefCell::new(None),
            chooser: RefCell::new(None),
            folder: RefCell::new(None),
        });
        this.cancel.connect_clicked({
            let weak = Rc::downgrade(&this);
            move |button| {
                if let Some(this) = weak.upgrade()
                    && let Some(cancel) = this.pending.borrow().as_ref()
                {
                    button.set_sensitive(false);
                    this.set_status("正在取消远程下载…");
                    cancel.cancel();
                }
            }
        });
        this.dismiss.connect_clicked({
            let banner = this.banner.downgrade();
            move |_| {
                if let Some(banner) = banner.upgrade() {
                    banner.set_visible(false);
                }
            }
        });
        window.connect_destroy({
            let weak = Rc::downgrade(&this);
            move |_| {
                if let Some(this) = weak.upgrade() {
                    if let Some(cancel) = this.pending.borrow().as_ref() {
                        cancel.cancel();
                    }
                    if let Some(chooser) = this.chooser.take() {
                        chooser.destroy();
                    }
                }
            }
        });
        this
    }

    pub(super) fn choose(
        self: &Rc<Self>,
        source: RemoteLocation,
        name: OsString,
        current: impl Fn() -> bool + 'static,
    ) {
        if self.pending.borrow().is_some() || self.chooser.borrow().is_some() {
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let chooser = gtk::FileChooserNative::builder()
            .transient_for(&window)
            .modal(true)
            .title("下载远程文件")
            .action(gtk::FileChooserAction::SelectFolder)
            .accept_label("下载到此文件夹")
            .build();
        let folder = self.folder.borrow().clone().unwrap_or_else(glib::home_dir);
        let _ = chooser.set_current_folder(Some(&gio::File::for_path(folder)));
        chooser.connect_response({
            let weak = Rc::downgrade(self);
            move |chooser, response| {
                if let Some(this) = weak.upgrade() {
                    this.chooser.take();
                    if response == gtk::ResponseType::Accept {
                        if !current() {
                            this.notice("远程位置已变化，请重新选择文件。");
                        } else if let Some(directory) = chooser.file().and_then(|file| file.path())
                        {
                            let path = directory.join(&name);
                            this.folder.replace(Some(directory));
                            this.download(source.clone(), path);
                        } else {
                            this.notice("请选择一个本地下载目录。");
                        }
                    }
                }
                chooser.destroy();
            }
        });
        self.chooser.replace(Some(chooser.clone()));
        chooser.show();
    }

    fn download(self: &Rc<Self>, source: RemoteLocation, path: PathBuf) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let hold = window.application().map(|app| app.hold());
        let lease = match device_release::hold_transfer(&[&path]) {
            Ok(lease) => lease,
            Err(error) => {
                self.notice(error);
                return;
            }
        };
        let cancel = gio::Cancellable::new();
        self.pending.replace(Some(cancel.clone()));
        self.cancel.set_sensitive(true);
        self.notice(&format!("正在下载 {}…", source.uri()));
        let this = self.clone();
        glib::spawn_future_local(async move {
            let result = match &source {
                RemoteLocation::Sftp { .. } => {
                    remote_ssh::download(&source.uri(), &path, &cancel).await
                }
                RemoteLocation::Docker(location) => {
                    remote_docker::download(location, &path, &cancel).await
                }
            };
            drop(lease);
            this.pending.take();
            match result {
                Ok(()) => {
                    this.notice(&format!(
                        "已下载到 {}",
                        jwm_file_core::display_native_name(path.as_os_str())
                    ));
                    if let Some(parent) = path.parent() {
                        let target = parent.as_os_str().as_encoded_bytes().to_vec().to_variant();
                        this.reveal.set_action_target_value(Some(&target));
                        this.reveal.set_action_name(Some("win.open-path-in-tab"));
                        this.reveal.set_visible(true);
                    }
                }
                Err(error) => this.notice(&format!("无法下载远程文件：{error}")),
            }
            drop(hold);
        });
    }

    fn set_status(&self, text: &str) {
        self.status.set_text(text);
        self.status.set_tooltip_text(Some(text));
    }

    fn notice(&self, text: &str) {
        let busy = self.pending.borrow().is_some();
        self.set_status(text);
        self.cancel.set_visible(busy);
        self.dismiss.set_visible(!busy);
        self.reveal.set_visible(false);
        self.banner.set_visible(true);
    }
}
