//! Open a verified remote document through a private local copy.

use crate::{
    remote_download,
    remote_download_ui::DownloadSource,
    remote_location::RemoteLocation,
    remote_open_storage::Snapshot,
    remote_transfer::{Monitor, Progress},
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    cell::RefCell, fs::OpenOptions, io::Read, os::unix::fs::OpenOptionsExt, path::Path, rc::Rc,
    time::Duration,
};

const MAX_BYTES: u64 = 64 * 1024 * 1024;
const OPEN_TIMEOUT: Duration = Duration::from_secs(45);
const DOCUMENT_REQUIRED: &str = "此远程项目无法作为普通文档打开。";

struct Active {
    source: RemoteLocation,
    cancel: gio::Cancellable,
    monitor: Option<Monitor>,
}

pub(super) struct Opener {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    status: glib::WeakRef<gtk::Label>,
    banner: gtk::Box,
    label: gtk::Label,
    progress: gtk::ProgressBar,
    active: RefCell<Option<Active>>,
}

impl Opener {
    pub(super) fn install(
        window: &gtk::ApplicationWindow,
        footer: &gtk::Box,
        status: &gtk::Label,
    ) -> Rc<Self> {
        let banner = gtk::Box::builder().spacing(6).visible(false).build();
        banner.add_css_class("jwm-operation-banner");
        let label = gtk::Label::builder()
            .hexpand(true)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        let progress = gtk::ProgressBar::builder()
            .valign(gtk::Align::Center)
            .width_request(110)
            .show_text(true)
            .build();
        let cancel = gtk::Button::with_label("取消打开");
        banner.append(&label);
        banner.append(&progress);
        banner.append(&cancel);
        footer.append(&banner);
        let this = Rc::new(Self {
            window: window.downgrade(),
            status: status.downgrade(),
            banner,
            label,
            progress,
            active: RefCell::new(None),
        });
        let weak = Rc::downgrade(&this);
        cancel.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.cancel();
                this.notice("已取消打开远程文件。");
            }
        });
        let weak = Rc::downgrade(&this);
        window.connect_destroy(move |_| {
            if let Some(this) = weak.upgrade() {
                this.cancel();
            }
        });
        this
    }

    pub(super) fn cancel(&self) {
        if let Some(active) = self.active.take() {
            active.cancel.cancel();
            self.banner.set_visible(false);
        }
    }

    pub(super) fn start(
        self: &Rc<Self>,
        (source, name, size): DownloadSource,
        current: impl Fn() -> bool + 'static,
    ) {
        if self
            .active
            .borrow()
            .as_ref()
            .is_some_and(|active| active.source == source)
        {
            return;
        }
        self.cancel();
        if Path::new(&name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("desktop"))
        {
            self.notice(DOCUMENT_REQUIRED);
            return;
        }
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let hold = window.application().map(|app| app.hold());
        let cancel = gio::Cancellable::new();
        let progress = Progress::new(size);
        self.label.set_text(&format!(
            "正在准备打开 {}…",
            jwm_file_core::display_native_name(&name),
        ));
        self.label.set_tooltip_text(Some(&source.uri()));
        self.active.replace(Some(Active {
            source: source.clone(),
            cancel: cancel.clone(),
            monitor: Some(progress.monitor(&self.progress, &cancel)),
        }));
        self.banner.set_visible(true);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let _hold = hold;
            let deadline = glib::timeout_source_new(OPEN_TIMEOUT, None, glib::Priority::DEFAULT, {
                let cancel = cancel.clone();
                move || {
                    cancel.cancel();
                    glib::ControlFlow::Break
                }
            });
            deadline.attach(Some(&glib::MainContext::default()));
            let result = prepare(source, name, &cancel, &progress).await;
            deadline.destroy();
            let Some(this) = weak.upgrade().filter(|this| this.matches(&cancel)) else {
                return;
            };
            let Some(window) = this.window.upgrade().filter(|_| current()) else {
                this.finish(&cancel);
                return;
            };
            if cancel.is_cancelled() {
                this.finish(&cancel);
                this.notice("打开远程文件超时，请重试或使用下载。");
                return;
            }
            match result {
                Ok(snapshot) => this.handoff(&window, snapshot, cancel, current).await,
                Err(error) => {
                    this.finish(&cancel);
                    this.notice(&format!("无法打开远程文件：{error}"));
                }
            }
        });
    }

    async fn handoff(
        &self,
        window: &gtk::ApplicationWindow,
        snapshot: Snapshot,
        cancel: gio::Cancellable,
        current: impl Fn() -> bool + 'static,
    ) {
        if let Some(active) = self.active.borrow_mut().as_mut() {
            active.monitor.take();
        }
        self.banner.set_visible(false);
        let uri = gio::File::for_path(snapshot.path()).uri();
        let context = gtk::prelude::WidgetExt::display(window).app_launch_context();
        // After handing off the URI, the default app may open it after acknowledgement or
        // after the Files window was closed. Retain an accepted copy in the runtime dir.
        let result = gio::AppInfo::launch_default_for_uri_future(&uri, Some(&context)).await;
        if result.is_ok() {
            snapshot.keep();
        }
        if self.matches(&cancel) {
            self.finish(&cancel);
            if current() {
                match result {
                    Ok(()) => self.notice("已将本地只读副本交给默认应用。"),
                    Err(error) => self.notice(&format!("无法打开远程文件：{error}")),
                }
            }
        }
    }

    fn matches(&self, cancel: &gio::Cancellable) -> bool {
        self.active
            .borrow()
            .as_ref()
            .is_some_and(|active| &active.cancel == cancel)
    }

    fn finish(&self, cancel: &gio::Cancellable) {
        if self.matches(cancel) {
            self.active.take();
            self.banner.set_visible(false);
        }
    }

    fn notice(&self, text: &str) {
        if let Some(status) = self.status.upgrade() {
            status.set_text(text);
            status.set_tooltip_text(Some(text));
        }
    }
}

async fn prepare(
    source: RemoteLocation,
    name: std::ffi::OsString,
    cancel: &gio::Cancellable,
    progress: &Progress,
) -> Result<Snapshot, String> {
    let snapshot = gio::spawn_blocking(move || Snapshot::create(&name))
        .await
        .map_err(|_| "无法准备本地副本。")??;
    let target = snapshot.target(MAX_BYTES);
    remote_download::download(&source, &target, cancel, progress).await?;
    let cancel = cancel.clone();
    gio::spawn_blocking(move || {
        snapshot.seal()?;
        validate_document(snapshot.path(), &cancel)?;
        Ok(snapshot)
    })
    .await
    .map_err(|_| "无法检查远程文档。")?
}

fn validate_document(path: &Path, cancel: &gio::Cancellable) -> Result<(), String> {
    let info = gio::File::for_path(path)
        .query_info(
            "standard::type,standard::content-type",
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            Some(cancel),
        )
        .map_err(|error| error.to_string())?;
    if info.file_type() != gio::FileType::Regular
        || !crate::safe_document(path, info.content_type().as_deref(), false)
    {
        return Err(DOCUMENT_REQUIRED.into());
    }
    // Filename-based MIME detection can call a renamed launcher ordinary text.
    let mut prefix = Vec::new();
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .and_then(|file| file.take(4096).read_to_end(&mut prefix))
        .map_err(|error| error.to_string())?;
    let (kind, _) = gio::content_type_guess(None::<&Path>, prefix.as_slice());
    if matches!(
        kind.as_str(),
        "application/x-desktop"
            | "application/x-pie-executable"
            | "application/x-ms-dos-executable"
            | "application/x-sharedlib"
    ) || gio::content_type_is_a(&kind, "application/x-executable")
    {
        return Err(DOCUMENT_REQUIRED.into());
    }
    Ok(())
}
