//! Explicit remote writes run independently of directory navigation.

use crate::{
    device_release, remote_docker,
    remote_location::RemoteLocation,
    remote_ssh,
    remote_transfer::{Details, Progress, Report},
    remote_workspace,
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    cell::RefCell,
    ffi::OsStr,
    path::PathBuf,
    rc::{Rc, Weak},
};

struct Upload {
    source: PathBuf,
    target: RemoteLocation,
}

enum Write {
    Upload(Vec<Upload>),
    CreateDirectory(RemoteLocation),
}

struct Outcome {
    message: String,
    report: Option<Report>,
    changed: bool,
}

pub(super) struct Writer {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    remote: Weak<remote_workspace::Workspace>,
    banner: gtk::Box,
    status: gtk::Label,
    meter: gtk::ProgressBar,
    details: Details,
    cancel: gtk::Button,
    dismiss: gtk::Button,
    pending: RefCell<Option<gio::Cancellable>>,
    chooser: RefCell<Option<gtk::FileChooserNative>>,
    upload_folder: RefCell<Option<PathBuf>>,
}

impl Writer {
    pub(super) fn install(
        window: &gtk::ApplicationWindow,
        footer: &gtk::Box,
        remote: &Rc<remote_workspace::Workspace>,
    ) -> Rc<Self> {
        let banner = gtk::Box::builder().spacing(6).visible(false).build();
        banner.add_css_class("jwm-operation-banner");
        let status = gtk::Label::builder()
            .hexpand(true)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        status.set_widget_name("jwm-files-remote-write-status");
        let meter = gtk::ProgressBar::builder()
            .show_text(true)
            .visible(false)
            .build();
        meter.set_widget_name("jwm-files-remote-upload-progress");
        let details = Details::new();
        let cancel = gtk::Button::with_label("取消");
        cancel.set_widget_name("jwm-files-remote-write-cancel");
        let dismiss = gtk::Button::from_icon_name("window-close-symbolic");
        dismiss.add_css_class("flat");
        dismiss.set_tooltip_text(Some("关闭远程操作提示"));
        crate::browser_chrome::accessible_text(&dismiss, "关闭远程操作提示", None);
        banner.append(&status);
        banner.append(&meter);
        banner.append(&cancel);
        banner.append(&details.button);
        banner.append(&dismiss);
        footer.append(&banner);
        let writer = Rc::new(Self {
            window: window.downgrade(),
            remote: Rc::downgrade(remote),
            banner,
            status,
            meter,
            details,
            cancel,
            dismiss,
            pending: RefCell::new(None),
            chooser: RefCell::new(None),
            upload_folder: RefCell::new(None),
        });
        writer.cancel.connect_clicked({
            let weak = Rc::downgrade(&writer);
            move |button| {
                if let Some(writer) = weak.upgrade()
                    && let Some(cancel) = writer.pending.borrow().as_ref()
                {
                    button.set_sensitive(false);
                    writer.notice("正在取消远程写入…");
                    cancel.cancel();
                }
            }
        });
        writer.dismiss.connect_clicked({
            let banner = writer.banner.downgrade();
            move |_| {
                if let Some(banner) = banner.upgrade() {
                    banner.set_visible(false);
                }
            }
        });
        let upload = gio::SimpleAction::new("remote-upload", None);
        upload.connect_activate({
            let writer = writer.clone();
            move |_, _| writer.choose_upload()
        });
        window.add_action(&upload);
        window.connect_destroy({
            let weak = Rc::downgrade(&writer);
            move |_| {
                if let Some(writer) = weak.upgrade() {
                    if let Some(cancel) = writer.pending.borrow().as_ref() {
                        cancel.cancel();
                    }
                    if let Some(chooser) = writer.chooser.take() {
                        chooser.destroy();
                    }
                }
            }
        });
        writer
    }

    fn notice(&self, text: &str) {
        let busy = self.pending.borrow().is_some();
        self.status.set_text(text);
        self.status.set_tooltip_text(Some(text));
        self.cancel.set_visible(busy);
        self.dismiss.set_visible(!busy);
        self.banner.set_visible(true);
    }

    fn ready(&self) -> Option<(gtk::ApplicationWindow, RemoteLocation)> {
        if self.pending.borrow().is_some() {
            self.banner.set_visible(true);
            return None;
        }
        let window = self.window.upgrade()?;
        let Some(parent) = self.remote.upgrade()?.verified_location() else {
            self.notice("请先打开远程目标文件夹。");
            return None;
        };
        Some((window, parent))
    }

    fn choose_upload(self: &Rc<Self>) {
        let Some((window, parent)) = self.ready() else {
            return;
        };
        if self.chooser.borrow().is_some() {
            return;
        }
        let chooser = gtk::FileChooserNative::builder()
            .transient_for(&window)
            .modal(true)
            .title("上传本地文件")
            .action(gtk::FileChooserAction::Open)
            .accept_label("上传")
            .build();
        chooser.set_select_multiple(true);
        let folder = self
            .upload_folder
            .borrow()
            .clone()
            .unwrap_or_else(glib::home_dir);
        let _ = chooser.set_current_folder(Some(&gio::File::for_path(folder)));
        chooser.connect_response({
            let weak = Rc::downgrade(self);
            move |chooser, response| {
                if let Some(writer) = weak.upgrade() {
                    writer.chooser.take();
                    if response == gtk::ResponseType::Accept {
                        writer.submit_selection(parent.clone(), &chooser.files());
                    }
                }
                chooser.destroy();
            }
        });
        self.chooser.replace(Some(chooser.clone()));
        chooser.show();
    }

    fn submit_selection(self: &Rc<Self>, parent: RemoteLocation, files: &gio::ListModel) {
        let uploads = (0..files.n_items())
            .map(|index| {
                let source = files.item(index)?.downcast::<gio::File>().ok()?.path()?;
                let target = parent.child(source.file_name()?)?;
                Some(Upload { source, target })
            })
            .collect::<Option<Vec<_>>>();
        let Some(uploads) = uploads.filter(|files| !files.is_empty()) else {
            self.notice("请选择名称有效的本地文件。");
            return;
        };
        self.upload_folder
            .replace(uploads[0].source.parent().map(PathBuf::from));
        self.submit(parent, Write::Upload(uploads));
    }

    pub(super) fn create_directory(self: &Rc<Self>) {
        let Some((window, parent)) = self.ready() else {
            return;
        };
        let dialog = gtk::Dialog::builder()
            .transient_for(&window)
            .title("新建远程文件夹")
            .modal(true)
            .destroy_with_parent(true)
            .default_width(450)
            .build();
        dialog.add_button("取消", gtk::ResponseType::Cancel);
        dialog.add_button("创建", gtk::ResponseType::Accept);
        dialog.set_default_response(gtk::ResponseType::Accept);
        let panel = dialog.content_area();
        panel.set_spacing(8);
        panel.set_margin_start(12);
        panel.set_margin_end(12);
        panel.set_margin_top(12);
        panel.set_margin_bottom(12);
        let location = parent.uri();
        let destination = gtk::Label::builder()
            .label(&location)
            .tooltip_text(&location)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        let entry = gtk::Entry::builder()
            .placeholder_text("文件夹名称")
            .activates_default(true)
            .build();
        entry.set_widget_name("jwm-files-remote-directory-name");
        let feedback = gtk::Label::builder().xalign(0.0).visible(false).build();
        panel.append(&destination);
        panel.append(&entry);
        panel.append(&feedback);
        dialog.connect_response({
            let weak = Rc::downgrade(self);
            let entry = entry.clone();
            move |dialog, response| {
                if response == gtk::ResponseType::Accept
                    && let Some(writer) = weak.upgrade()
                {
                    let name = entry.text();
                    let Some(target) = parent.child(OsStr::new(name.as_str())) else {
                        feedback.set_text("请输入有效的文件夹名称。");
                        feedback.set_visible(true);
                        return;
                    };
                    writer.submit(parent.clone(), Write::CreateDirectory(target));
                }
                dialog.destroy();
            }
        });
        dialog.present();
        entry.grab_focus();
    }

    fn submit(self: &Rc<Self>, parent: RemoteLocation, operation: Write) {
        let Some((window, current)) = self.ready() else {
            return;
        };
        if current != parent {
            self.notice("远程目录已变化，请重新选择目标。");
            return;
        }
        let lease = match &operation {
            Write::Upload(uploads) => {
                let paths: Vec<_> = uploads
                    .iter()
                    .map(|upload| upload.source.as_path())
                    .collect();
                match device_release::hold_transfer(&paths) {
                    Ok(lease) => Some(lease),
                    Err(error) => {
                        self.notice(error);
                        return;
                    }
                }
            }
            Write::CreateDirectory(_) => None,
        };
        let hold = window.application().map(|app| app.hold());
        let cancel = gio::Cancellable::new();
        self.pending.replace(Some(cancel.clone()));
        self.cancel.set_sensitive(true);
        self.details.clear();
        let writer = self.clone();
        glib::spawn_future_local(async move {
            let outcome = match operation {
                Write::Upload(uploads) => writer.upload(uploads, &cancel).await,
                Write::CreateDirectory(target) => writer.mkdir(&target, &cancel).await,
            };
            drop(lease);
            writer.pending.take();
            writer.notice(&outcome.message);
            if let Some(report) = outcome.report {
                writer.details.set_report(&report, "上传");
            }
            if outcome.changed
                && let Some(remote) = writer.remote.upgrade()
            {
                remote.refresh_after_write(parent);
            }
            drop(hold);
        });
    }

    async fn upload(&self, uploads: Vec<Upload>, cancel: &gio::Cancellable) -> Outcome {
        let total = uploads.len();
        let mut report = Report::new(total);
        for (index, Upload { source, target }) in uploads.into_iter().enumerate() {
            if cancel.is_cancelled() {
                break;
            }
            let name = source.file_name().expect("validated upload source");
            let address = target.uri();
            if total == 1 {
                self.notice(&format!("正在上传文件… {address}"));
            } else {
                self.notice(&format!(
                    "正在上传 {}/{} · {}",
                    index + 1,
                    total,
                    jwm_file_core::display_native_name(name)
                ));
            }
            let progress = Progress::new(None);
            let result = {
                let _monitor = progress.monitor(&self.meter);
                match &target {
                    RemoteLocation::Sftp { .. } => {
                        remote_ssh::upload(&source, &address, cancel, &progress).await
                    }
                    RemoteLocation::Docker(location) => {
                        remote_docker::upload(&source, location, cancel, &progress).await
                    }
                }
            };
            if total == 1 {
                return Outcome {
                    changed: result.is_ok(),
                    message: match result {
                        Ok(()) => format!("上传文件完成。{address}"),
                        Err(error) => format!("上传文件：{error}"),
                    },
                    report: None,
                };
            }
            report.record(name, result);
        }
        Outcome {
            message: report.summary("上传"),
            changed: report.succeeded() != 0,
            report: Some(report),
        }
    }

    async fn mkdir(&self, target: &RemoteLocation, cancel: &gio::Cancellable) -> Outcome {
        let address = target.uri();
        self.notice(&format!("正在新建文件夹… {address}"));
        let result = match target {
            RemoteLocation::Sftp { .. } => remote_ssh::make_directory(&address, cancel).await,
            RemoteLocation::Docker(location) => {
                remote_docker::make_directory(location, cancel).await
            }
        };
        Outcome {
            changed: result.is_ok(),
            message: match result {
                Ok(()) => format!("新建文件夹完成。{address}"),
                Err(error) => format!("新建文件夹：{error}"),
            },
            report: None,
        }
    }
}
