//! Explicit remote writes run independently of directory navigation.

use crate::{
    device_release, remote_copy, remote_docker,
    remote_download_ui::DownloadSource,
    remote_location::{RemoteEntryKind, RemoteLocation},
    remote_rename, remote_ssh,
    remote_transfer::{Details, Progress, Report},
    remote_upload::SelectedSource,
    remote_workspace::{self, RenameSelection, VerifiedDirectory},
    system_transfer, transfer_progress,
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_content_ui::forms::{self, Form, Tone};
use std::{
    cell::{Cell, RefCell},
    ffi::{OsStr, OsString},
    path::PathBuf,
    rc::{Rc, Weak},
};

pub(super) const COPY_BEFORE_UPLOAD: &str = "请先复制要上传的本地文件（Ctrl+C）。";

struct Upload {
    source: TransferSource,
    target: RemoteLocation,
}

enum TransferSource {
    Local(SelectedSource),
    Remote(DownloadSource),
}

impl TransferSource {
    fn name(&self) -> &OsStr {
        match self {
            Self::Local(source) => source.path().file_name().expect("validated upload source"),
            Self::Remote((_, name, _)) => name,
        }
    }
}

enum Write {
    Transfer(Vec<Upload>, &'static str),
    CreateDirectory(RemoteLocation),
    Rename(Rename),
}

struct Rename {
    selection: RenameSelection,
    name: OsString,
}

struct Outcome {
    message: String,
    report: Option<(Report, &'static str)>,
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
    reveal: gtk::Button,
    result_parent: RefCell<Option<RemoteLocation>>,
    dismiss: gtk::Button,
    pending: RefCell<Option<gio::Cancellable>>,
    chooser: RefCell<Option<gtk::FileChooserNative>>,
    reading_clipboard: Cell<bool>,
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
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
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
        let reveal = gtk::Button::with_label("打开目标目录");
        reveal.set_visible(false);
        let dismiss = gtk::Button::from_icon_name("window-close-symbolic");
        dismiss.add_css_class("flat");
        dismiss.set_tooltip_text(Some("关闭远程操作提示"));
        crate::browser_chrome::accessible_text(&dismiss, "关闭远程操作提示", None);
        banner.append(&status);
        banner.append(&meter);
        banner.append(&cancel);
        banner.append(&reveal);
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
            reveal,
            result_parent: RefCell::new(None),
            dismiss,
            pending: RefCell::new(None),
            chooser: RefCell::new(None),
            reading_clipboard: Cell::new(false),
            upload_folder: RefCell::new(None),
        });
        writer.cancel.connect_clicked({
            let weak = Rc::downgrade(&writer);
            move |button| {
                if let Some(writer) = weak.upgrade()
                    && let Some(cancel) = writer.pending.borrow().as_ref()
                {
                    button.set_sensitive(false);
                    if !writer.meter.is_visible() {
                        writer.notice("正在取消远程写入…");
                    }
                    cancel.cancel();
                }
            }
        });
        writer.reveal.connect_clicked({
            let weak = Rc::downgrade(&writer);
            move |_| {
                if let Some(writer) = weak.upgrade()
                    && let Some(remote) = writer.remote.upgrade()
                    && let Some(parent) = writer.result_parent.borrow().clone()
                {
                    remote.open(parent);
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
        if crate::drop_copy_ui::available() {
            system_transfer::install_upload_drop(
                remote.pane(),
                {
                    let writer = Rc::downgrade(&writer);
                    move || writer.upgrade()?.capture_upload()
                },
                {
                    let writer = Rc::downgrade(&writer);
                    move |target, sources| {
                        writer
                            .upgrade()
                            .is_some_and(|writer| writer.upload_into(target, sources))
                    }
                },
                {
                    let writer = Rc::downgrade(&writer);
                    move |target, error| {
                        if let Some(writer) = writer.upgrade() {
                            writer.upload_error(&target, error);
                        }
                    }
                },
            );
        }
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

    fn upload_busy(&self) -> bool {
        self.pending.borrow().is_some()
            || self.chooser.borrow().is_some()
            || self.reading_clipboard.get()
    }

    fn capture_upload(&self) -> Option<VerifiedDirectory> {
        if self.upload_busy() {
            return None;
        }
        self.remote.upgrade()?.capture_directory()
    }

    fn upload_error(&self, target: &VerifiedDirectory, message: &str) {
        if self
            .remote
            .upgrade()
            .and_then(|view| view.capture_directory())
            .as_ref()
            == Some(target)
        {
            self.notice(message);
        }
    }

    pub(super) fn paste_upload(
        self: &Rc<Self>,
        clipboard: &gtk::gdk::Clipboard,
        native: Option<Result<Vec<SelectedSource>, &'static str>>,
    ) {
        if self.upload_busy() {
            self.notice("请等待当前远程操作完成。");
            return;
        }
        let Some(target) = self.capture_upload() else {
            self.notice("请等待远程目标文件夹加载完成。");
            return;
        };
        if let Some(native) = native {
            match native {
                Ok(sources) => {
                    self.upload_into(target, sources);
                }
                Err(error) => self.notice(error),
            }
            return;
        }
        if !system_transfer::has_files(clipboard) {
            self.notice("请先复制要上传的本地文件。");
            return;
        }
        self.reading_clipboard.set(true);
        let read = system_transfer::read(clipboard);
        let writer = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = read.await;
            let Some(writer) = writer.upgrade() else {
                return;
            };
            writer.reading_clipboard.set(false);
            match result {
                Ok(transfer) if transfer.cut => writer.upload_error(&target, COPY_BEFORE_UPLOAD),
                Ok(transfer) => {
                    writer.upload_into(
                        target,
                        transfer
                            .paths
                            .into_iter()
                            .map(SelectedSource::new)
                            .collect(),
                    );
                }
                Err(error) => writer.upload_error(&target, &error),
            }
        });
    }

    fn upload_into(
        self: &Rc<Self>,
        target: VerifiedDirectory,
        sources: Vec<SelectedSource>,
    ) -> bool {
        if self.capture_upload().as_ref() != Some(&target) {
            return false;
        }
        self.submit_uploads(target.location().clone(), sources)
    }

    fn choose_upload(self: &Rc<Self>) {
        let Some((window, parent)) = self.ready() else {
            return;
        };
        if self.upload_busy() {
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
        let sources = (0..files.n_items())
            .map(|index| {
                let source = files.item(index)?.downcast::<gio::File>().ok()?.path()?;
                Some(SelectedSource::new(source))
            })
            .collect::<Option<Vec<_>>>();
        let Some(sources) = sources.filter(|files| !files.is_empty()) else {
            self.notice("请选择名称有效的本地文件。");
            return;
        };
        let folder = sources[0].path().parent().map(PathBuf::from);
        if self.submit_uploads(parent, sources) {
            self.upload_folder.replace(folder);
        }
    }

    fn submit_uploads(
        self: &Rc<Self>,
        parent: RemoteLocation,
        sources: Vec<SelectedSource>,
    ) -> bool {
        let uploads = sources
            .into_iter()
            .map(|source| {
                let target = parent.child(source.path().file_name()?)?;
                Some(Upload {
                    source: TransferSource::Local(source),
                    target,
                })
            })
            .collect::<Option<Vec<_>>>();
        let Some(uploads) = uploads.filter(|files| !files.is_empty()) else {
            self.notice("请选择名称有效的本地文件。");
            return false;
        };
        self.submit(parent, Write::Transfer(uploads, "上传"))
    }

    pub(super) fn paste_remote(self: &Rc<Self>, sources: &[DownloadSource]) {
        if self.upload_busy() {
            self.notice("请等待当前远程操作完成。");
            return;
        }
        let Some((_, parent)) = self.ready() else {
            return;
        };
        let transfers = sources
            .iter()
            .map(|source| {
                let target = parent.child(&source.1)?;
                Some(Upload {
                    source: TransferSource::Remote(source.clone()),
                    target,
                })
            })
            .collect::<Option<Vec<_>>>();
        let Some(transfers) = transfers.filter(|items| !items.is_empty()) else {
            self.notice("目标目录无法表示剪贴板中选中的远程文件名。");
            return;
        };
        if transfers.iter().all(|transfer| {
            matches!(&transfer.source, TransferSource::Remote((location, _, _)) if location == &transfer.target)
        }) {
            self.notice("所选文件已在当前远程目录。请选择其他目录。");
            return;
        }
        self.submit(parent, Write::Transfer(transfers, "远程复制"));
    }

    pub(super) fn create_directory(self: &Rc<Self>) {
        let Some((window, parent)) = self.ready() else {
            return;
        };
        let (dialog, entry, feedback) = name_prompt(
            &window,
            "新建远程文件夹",
            "创建",
            &parent.uri(),
            "文件夹名称",
            "jwm-files-remote-directory-name",
        );
        bind_name_validation(&dialog, &entry, &feedback, parent.clone(), None);
        let weak = Rc::downgrade(self);
        let read_entry = entry.clone();
        let read_parent = parent.clone();
        forms::present_editor(
            &dialog,
            &entry,
            move || read_parent.child(OsStr::new(read_entry.text().as_str())),
            move |target| {
                if let Some(target) = target
                    && let Some(writer) = weak.upgrade()
                {
                    writer.submit(parent, Write::CreateDirectory(target));
                }
            },
        );
    }

    pub(super) fn rename_selection(self: &Rc<Self>) {
        if self.upload_busy() {
            self.notice("请等待当前远程操作完成。");
            return;
        }
        let (Some(window), Some(remote)) = (self.window.upgrade(), self.remote.upgrade()) else {
            return;
        };
        let Some(selection) = remote.rename_selection() else {
            return;
        };
        let Some(source) = selection.parent().child(&selection.entry.name) else {
            self.notice("无法表示所选项目的远程地址。");
            return;
        };
        let (dialog, entry, feedback) = name_prompt(
            &window,
            "重命名远程项目",
            "重命名",
            &source.uri(),
            "新名称",
            "jwm-files-remote-rename-name",
        );
        let end = if let Some(initial) = selection.entry.name.to_str() {
            entry.set_text(initial);
            let kind = if selection.entry.kind == RemoteEntryKind::Directory {
                jwm_file_core::FileKind::Directory
            } else {
                jwm_file_core::FileKind::Regular
            };
            crate::rename_selection_end(initial, kind)
        } else {
            let display = jwm_file_core::display_native_name(&selection.entry.name);
            let original = gtk::Label::builder()
                .label(format!("原名：{display}"))
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::Middle)
                .build();
            let panel = dialog.content_area();
            panel.insert_child_after(&original, panel.first_child().as_ref());
            -1
        };
        bind_name_validation(
            &dialog,
            &entry,
            &feedback,
            selection.parent().clone(),
            Some(selection.entry.name.clone()),
        );
        let weak = Rc::downgrade(self);
        let read_entry = entry.clone();
        let read_selection = selection.clone();
        forms::present_editor(
            &dialog,
            &entry,
            move || {
                let name = OsString::from(read_entry.text().as_str());
                (name != read_selection.entry.name
                    && read_selection.parent().child(&name).is_some())
                .then_some(name)
            },
            move |name| {
                if let Some(name) = name
                    && let Some(writer) = weak.upgrade()
                {
                    writer.submit(
                        selection.parent().clone(),
                        Write::Rename(Rename { selection, name }),
                    );
                }
            },
        );
        entry.select_region(0, end);
    }

    fn submit(self: &Rc<Self>, parent: RemoteLocation, operation: Write) -> bool {
        let Some((window, current)) = self.ready() else {
            return false;
        };
        if current != parent {
            self.notice("远程目录已变化，请重新选择目标。");
            return false;
        }
        if let Write::Rename(rename) = &operation
            && !self
                .remote
                .upgrade()
                .is_some_and(|view| view.still_rename_selection(&rename.selection))
        {
            self.notice("远程目录或所选项目已变化，请重新选择。");
            return false;
        }
        let lease = match &operation {
            Write::Transfer(uploads, _) => {
                let paths = uploads
                    .iter()
                    .filter_map(|upload| match &upload.source {
                        TransferSource::Local(source) => Some(source.path()),
                        TransferSource::Remote(_) => None,
                    })
                    .collect::<Vec<_>>();
                if paths.is_empty() {
                    None
                } else {
                    match device_release::hold_transfer(&paths) {
                        Ok(lease) => Some(lease),
                        Err(error) => {
                            self.notice(error);
                            return false;
                        }
                    }
                }
            }
            Write::CreateDirectory(_) | Write::Rename(_) => None,
        };
        let hold = window.application().map(|app| app.hold());
        let cancel = gio::Cancellable::new();
        self.pending.replace(Some(cancel.clone()));
        self.cancel.set_sensitive(true);
        self.details.clear();
        self.reveal.set_visible(false);
        self.result_parent.take();
        let writer = self.clone();
        glib::spawn_future_local(async move {
            let (outcome, renamed) = match operation {
                Write::Transfer(uploads, verb) => {
                    (writer.transfer(uploads, verb, &parent, &cancel).await, None)
                }
                Write::CreateDirectory(target) => (writer.mkdir(&target, &cancel).await, None),
                Write::Rename(rename) => writer.rename(rename, &cancel).await,
            };
            drop(lease);
            writer.pending.take();
            writer.notice(&outcome.message);
            if let Some((report, verb)) = outcome.report {
                writer.details.set_report(&report, verb);
                if report.destination_may_have_changed() {
                    writer.result_parent.replace(Some(parent.clone()));
                    writer.reveal.set_visible(true);
                }
            }
            if outcome.changed
                && let Some(remote) = writer.remote.upgrade()
            {
                if let Some((selection, name)) = renamed {
                    remote.refresh_after_rename(selection, name);
                } else {
                    remote.refresh_after_write(parent);
                }
            }
            drop(hold);
        });
        true
    }

    async fn transfer(
        &self,
        uploads: Vec<Upload>,
        verb: &'static str,
        parent: &RemoteLocation,
        cancel: &gio::Cancellable,
    ) -> Outcome {
        let total = uploads.len();
        let mut report = Report::new(total);
        for (index, Upload { source, target }) in uploads.into_iter().enumerate() {
            if cancel.is_cancelled() {
                break;
            }
            let name = source.name();
            let address = target.uri();
            let source_address = match &source {
                TransferSource::Local(source) => {
                    jwm_file_core::display_native_name(source.path().as_os_str())
                }
                TransferSource::Remote((location, _, _)) => location.uri(),
            };
            let route = transfer_progress::route(&source_address, &address);
            self.notice(&format!("{verb} {}/{total} · {route}", index + 1));
            let expected = match &source {
                TransferSource::Local(_) => None,
                TransferSource::Remote((_, _, size)) => *size,
            };
            let progress = Progress::new(expected);
            let result = {
                let _monitor = progress.monitor(&self.meter, cancel);
                match (&source, &target) {
                    (TransferSource::Local(source), RemoteLocation::Sftp { .. }) => {
                        remote_ssh::upload(source, &address, cancel, &progress).await
                    }
                    (TransferSource::Local(source), RemoteLocation::Docker(location)) => {
                        remote_docker::upload(source, location, cancel, &progress).await
                    }
                    (TransferSource::Remote((location, _, size)), target) => {
                        remote_copy::copy(location, target, *size, cancel, &progress).await
                    }
                }
            };
            report.record(name, route, progress.finish(result, cancel));
        }
        Outcome {
            message: report.summary(verb, &parent.uri()),
            changed: report.destination_may_have_changed(),
            report: Some((report, verb)),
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

    async fn rename(
        &self,
        rename: Rename,
        cancel: &gio::Cancellable,
    ) -> (Outcome, Option<(RenameSelection, OsString)>) {
        let name = jwm_file_core::display_native_name(&rename.name);
        self.notice(&format!("正在重命名远程项目… {name}"));
        let expected = &rename.selection.entry;
        let parent = rename.selection.parent();
        let receipt = match (parent.child(&expected.name), parent.child(&rename.name)) {
            (
                Some(source @ RemoteLocation::Sftp { .. }),
                Some(target @ RemoteLocation::Sftp { .. }),
            ) => remote_ssh::rename(&source.uri(), &target.uri(), expected, cancel).await,
            (Some(RemoteLocation::Docker(source)), Some(RemoteLocation::Docker(target))) => {
                remote_docker::rename(&source, &target, expected, cancel).await
            }
            _ => remote_rename::Outcome::Rejected("请选择同一远程目录中的有效新名称。".into()),
        };
        let (message, changed, confirmed) = match receipt {
            remote_rename::Outcome::Renamed => (format!("已重命名为 {name}。"), true, true),
            remote_rename::Outcome::RenamedWithWarning(warning) => {
                (format!("已重命名为 {name}。{warning}"), true, true)
            }
            remote_rename::Outcome::Rejected(error) => (format!("重命名：{error}"), false, false),
            remote_rename::Outcome::Uncertain(error) => (
                format!("无法确认远程重命名结果，请核对目录。{error}"),
                true,
                false,
            ),
        };
        (
            Outcome {
                message,
                changed,
                report: None,
            },
            confirmed.then_some((rename.selection, rename.name)),
        )
    }
}

fn name_prompt(
    window: &gtk::ApplicationWindow,
    title: &str,
    accept: &str,
    location: &str,
    placeholder: &str,
    widget_name: &str,
) -> (gtk::Dialog, gtk::Entry, gtk::Label) {
    let dialog = forms::dialog(window, title, 450, "取消", accept, forms::Action::Submit);
    let form = Form::in_dialog(&dialog, "document-edit-symbolic", title, "");
    form.location(location);
    let entry = gtk::Entry::builder()
        .placeholder_text(placeholder)
        .activates_default(true)
        .build();
    entry.set_widget_name(widget_name);
    form.field(placeholder, &entry);
    let feedback = forms::feedback();
    form.root.append(&feedback);
    (dialog, entry, feedback)
}

fn bind_name_validation(
    dialog: &gtk::Dialog,
    entry: &gtk::Entry,
    feedback: &gtk::Label,
    parent: RemoteLocation,
    original: Option<OsString>,
) {
    let update = {
        let dialog = dialog.downgrade();
        let feedback = feedback.downgrade();
        move |entry: &gtk::Entry| {
            let Some((dialog, feedback)) = dialog.upgrade().zip(feedback.upgrade()) else {
                return;
            };
            let name = entry.text();
            let component = OsStr::new(name.as_str());
            let unchanged = original.as_deref() == Some(component);
            let valid = !unchanged && parent.child(component).is_some();
            dialog.set_response_sensitive(gtk::ResponseType::Accept, valid);
            // An untouched field is neutral, just like a local name editor.
            if valid || unchanged || name.is_empty() {
                forms::set_field_feedback(entry, &feedback, Tone::Info, "");
            } else {
                forms::set_field_feedback(
                    entry,
                    &feedback,
                    Tone::Error,
                    "请输入有效的名称，不能包含 /，也不能为 . 或 ..",
                );
            }
        }
    };
    update(entry);
    entry.connect_changed(update);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gtk::test]
    #[ignore = "requires an isolated GTK display"]
    fn native_remote_name_forms_validate_and_cancel_without_remote_access() {
        let app = gtk::Application::new(
            Some("org.jwm.Files.RemoteNameFixture"),
            gio::ApplicationFlags::NON_UNIQUE,
        );
        app.register(gio::Cancellable::NONE).unwrap();
        let parent = gtk::ApplicationWindow::new(&app);
        parent.present();
        let location = RemoteLocation::parse("sftp://example.invalid/folder")
            .unwrap()
            .unwrap();
        for original in [None, Some(OsString::from("original.txt"))] {
            let (dialog, entry, feedback) = name_prompt(
                &parent,
                "Remote name fixture",
                "Save",
                &location.uri(),
                "Name",
                "remote-name-fixture",
            );
            bind_name_validation(
                &dialog,
                &entry,
                &feedback,
                location.clone(),
                original.clone(),
            );
            let accept = dialog
                .widget_for_response(gtk::ResponseType::Accept)
                .unwrap();
            for text in ["", ".", "..", "a/b"] {
                entry.set_text(text);
                assert!(!accept.is_sensitive(), "{text:?}");
                assert_eq!(entry.has_css_class("error"), !text.is_empty());
            }
            entry.set_text("original.txt");
            assert_eq!(accept.is_sensitive(), original.is_none());
            assert!(!entry.has_css_class("error"));
            entry.set_text("renamed.txt");
            assert!(accept.is_sensitive());
            assert!(!feedback.is_visible());
            let calls = Rc::new(Cell::new(0));
            let count = calls.clone();
            forms::present_editor(
                &dialog,
                &entry,
                || Some(()),
                move |value| {
                    assert!(value.is_none());
                    count.set(count.get() + 1);
                },
            );
            dialog.response(gtk::ResponseType::Cancel);
            dialog.response(gtk::ResponseType::Accept);
            assert_eq!(calls.get(), 1);
        }
        parent.destroy();
    }
}
