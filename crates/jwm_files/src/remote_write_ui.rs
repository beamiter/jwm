//! Explicit remote writes run independently of directory navigation.

use crate::{
    device_release, remote_docker, remote_location::RemoteLocation, remote_ssh, remote_workspace,
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    cell::RefCell,
    ffi::OsStr,
    path::PathBuf,
    rc::{Rc, Weak},
};

enum Write {
    Upload(PathBuf),
    CreateDirectory,
}

impl Write {
    fn label(&self) -> &'static str {
        match self {
            Self::Upload(_) => "上传文件",
            Self::CreateDirectory => "新建文件夹",
        }
    }

    async fn apply(self, target: &RemoteLocation, cancel: &gio::Cancellable) -> Result<(), String> {
        match (self, target) {
            (Self::Upload(source), RemoteLocation::Sftp { .. }) => {
                remote_ssh::upload(&source, &target.uri(), cancel).await
            }
            (Self::Upload(source), RemoteLocation::Docker(location)) => {
                remote_docker::upload(&source, location, cancel).await
            }
            (Self::CreateDirectory, RemoteLocation::Sftp { .. }) => {
                remote_ssh::make_directory(&target.uri(), cancel).await
            }
            (Self::CreateDirectory, RemoteLocation::Docker(location)) => {
                remote_docker::make_directory(location, cancel).await
            }
        }
    }
}

pub(super) struct Writer {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    remote: Weak<remote_workspace::Workspace>,
    banner: gtk::Box,
    status: gtk::Label,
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
        let cancel = gtk::Button::with_label("取消");
        cancel.set_widget_name("jwm-files-remote-write-cancel");
        let dismiss = gtk::Button::from_icon_name("window-close-symbolic");
        dismiss.add_css_class("flat");
        dismiss.set_tooltip_text(Some("关闭远程操作提示"));
        crate::browser_chrome::accessible_text(&dismiss, "关闭远程操作提示", None);
        banner.append(&status);
        banner.append(&cancel);
        banner.append(&dismiss);
        footer.append(&banner);
        let writer = Rc::new(Self {
            window: window.downgrade(),
            remote: Rc::downgrade(remote),
            banner,
            status,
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
                    writer.status.set_text("正在取消远程写入…");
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
            self.notice("此窗口正在执行远程写入。");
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
                        if let Some(path) = chooser.file().and_then(|file| file.path())
                            && let Some(target) =
                                path.file_name().and_then(|name| parent.child(name))
                        {
                            writer
                                .upload_folder
                                .replace(path.parent().map(PathBuf::from));
                            writer.submit(parent.clone(), target, Write::Upload(path));
                        } else {
                            writer.notice("请选择一个名称有效的本地文件。");
                        }
                    }
                }
                chooser.destroy();
            }
        });
        self.chooser.replace(Some(chooser.clone()));
        chooser.show();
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
                    writer.submit(parent.clone(), target, Write::CreateDirectory);
                }
                dialog.destroy();
            }
        });
        dialog.present();
        entry.grab_focus();
    }

    fn submit(self: &Rc<Self>, parent: RemoteLocation, target: RemoteLocation, operation: Write) {
        let Some((window, current)) = self.ready() else {
            return;
        };
        if current != parent {
            self.notice("远程目录已变化，请重新选择目标。");
            return;
        }
        let lease = match &operation {
            Write::Upload(path) => match device_release::hold_transfer(&[path]) {
                Ok(lease) => Some(lease),
                Err(error) => {
                    self.notice(error);
                    return;
                }
            },
            Write::CreateDirectory => None,
        };
        let hold = window.application().map(|app| app.hold());
        let cancel = gio::Cancellable::new();
        self.pending.replace(Some(cancel.clone()));
        self.cancel.set_sensitive(true);
        let label = operation.label();
        self.notice(&format!("正在{label}… {}", target.uri()));
        let writer = self.clone();
        glib::spawn_future_local(async move {
            let result = operation.apply(&target, &cancel).await;
            drop(lease);
            writer.pending.take();
            match result {
                Ok(()) => {
                    writer.notice(&format!("{label}完成。{}", target.uri()));
                    if let Some(remote) = writer.remote.upgrade() {
                        remote.refresh_after_write(parent);
                    }
                }
                Err(error) => writer.notice(&format!("{label}：{error}")),
            }
            drop(hold);
        });
    }
}
