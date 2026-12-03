//! Keep accepted remote downloads alive while the browser changes directory.

use crate::{
    device_release, remote_docker,
    remote_download::Target,
    remote_location::RemoteLocation,
    remote_ssh,
    remote_transfer::{Details, Progress, Report},
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::FileIdentity;
use std::{cell::RefCell, ffi::OsString, path::PathBuf, rc::Rc};

pub(super) type DownloadSource = (RemoteLocation, OsString, Option<u64>);

pub(super) struct Downloader {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    banner: gtk::Box,
    status: gtk::Label,
    progress: gtk::ProgressBar,
    cancel: gtk::Button,
    reveal: gtk::Button,
    details: Details,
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
        let progress = gtk::ProgressBar::builder()
            .valign(gtk::Align::Center)
            .width_request(110)
            .show_text(true)
            .visible(false)
            .build();
        progress.set_widget_name("jwm-files-remote-download-progress");
        let cancel = gtk::Button::with_label("取消下载");
        cancel.set_widget_name("jwm-files-remote-download-cancel");
        let reveal = gtk::Button::with_label("打开所在目录");
        let details = Details::new();
        let dismiss = gtk::Button::from_icon_name("window-close-symbolic");
        dismiss.add_css_class("flat");
        dismiss.set_tooltip_text(Some("关闭下载提示"));
        crate::browser_chrome::accessible_text(&dismiss, "关闭下载提示", None);
        banner.append(&status);
        banner.append(&progress);
        banner.append(&cancel);
        banner.append(&reveal);
        banner.append(&details.button);
        banner.append(&dismiss);
        footer.append(&banner);
        let this = Rc::new(Self {
            window: window.downgrade(),
            banner,
            status,
            progress,
            cancel,
            reveal,
            details,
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
        sources: Vec<DownloadSource>,
        current: impl Fn() -> bool + 'static,
    ) {
        if sources.is_empty() || self.pending.borrow().is_some() || self.chooser.borrow().is_some()
        {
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
            let sources = RefCell::new(Some(sources));
            move |chooser, response| {
                if let Some(this) = weak.upgrade() {
                    this.chooser.take();
                    if response == gtk::ResponseType::Accept
                        && let Some(sources) = sources.take()
                    {
                        if !current() {
                            this.notice("远程位置已变化，请重新选择文件。");
                        } else if let Some(directory) = chooser.file().and_then(|file| file.path())
                        {
                            this.folder.replace(Some(directory.clone()));
                            this.download(sources, directory, None);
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

    pub(super) fn paste_into(
        self: &Rc<Self>,
        sources: Vec<DownloadSource>,
        directory: PathBuf,
        identity: FileIdentity,
    ) -> bool {
        if self.pending.borrow().is_some() || self.chooser.borrow().is_some() {
            self.notice("请等待此窗口的当前下载操作结束。");
            return false;
        }
        self.download(sources, directory, Some(identity))
    }

    fn download(
        self: &Rc<Self>,
        sources: Vec<DownloadSource>,
        directory: PathBuf,
        identity: Option<FileIdentity>,
    ) -> bool {
        if sources.is_empty() {
            return false;
        }
        let Some(window) = self.window.upgrade() else {
            return false;
        };
        let hold = window.application().map(|app| app.hold());
        let lease = match device_release::hold_transfer(&[&directory]) {
            Ok(lease) => lease,
            Err(error) => {
                self.notice(error);
                return false;
            }
        };
        let cancel = gio::Cancellable::new();
        self.pending.replace(Some(cancel.clone()));
        self.cancel.set_sensitive(true);
        self.notice("正在准备远程下载…");
        let this = self.clone();
        glib::spawn_future_local(async move {
            let total = sources.len();
            let mut report = Report::new(total);
            let mut single_status = None;
            for (index, (source, name, size)) in sources.into_iter().enumerate() {
                if cancel.is_cancelled() {
                    break;
                }
                let uri = source.uri();
                let path = directory.join(&name);
                let target = match identity {
                    Some(identity) => Target::observed(path, identity),
                    None => Target::new(path),
                };
                if total == 1 {
                    this.set_status(&format!("正在下载 {uri}…"));
                } else {
                    this.set_status(&format!("正在下载 {}/{total} · {uri}", index + 1));
                }
                let progress = Progress::new(size);
                let monitor = progress.monitor(&this.progress);
                let result = match &source {
                    RemoteLocation::Sftp { .. } => {
                        remote_ssh::download(&uri, &target, &cancel, &progress).await
                    }
                    RemoteLocation::Docker(location) => {
                        remote_docker::download(location, &target, &cancel, &progress).await
                    }
                };
                drop(monitor);
                if total == 1 {
                    single_status = Some(match &result {
                        Ok(()) => format!(
                            "已下载到 {}",
                            jwm_file_core::display_native_name(target.path().as_os_str())
                        ),
                        Err(error) => format!("无法下载远程文件：{error}"),
                    });
                }
                report.record(&name, result);
            }
            drop(lease);
            this.pending.take();
            if let Some(status) = single_status {
                this.notice(&status);
            } else {
                this.notice(&report.summary("下载"));
            }
            if total > 1 && report.succeeded() != total {
                this.details.set_report(&report, "下载");
            }
            if report.succeeded() != 0 {
                let target = directory
                    .as_os_str()
                    .as_encoded_bytes()
                    .to_vec()
                    .to_variant();
                this.reveal.set_action_target_value(Some(&target));
                this.reveal.set_action_name(Some("win.open-path-in-tab"));
                this.reveal.set_visible(true);
            }
            drop(hold);
        });
        true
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
        self.details.clear();
        self.banner.set_visible(true);
    }
}
