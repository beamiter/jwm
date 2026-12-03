use crate::{
    Shared, TabId, remote_docker,
    remote_location::{RemoteEntry, RemoteEntryKind, RemoteLocation},
    remote_row_model::Snapshot,
    remote_ssh,
    remote_view::RemoteView,
    selection::PrimarySelectionExt,
    tab_strip::TabStrip,
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    cell::RefCell,
    path::PathBuf,
    rc::{Rc, Weak},
};

pub(super) struct Workspace {
    state: Weak<RefCell<crate::Browser>>,
    window: glib::WeakRef<gtk::ApplicationWindow>,
    content: glib::WeakRef<gtk::Stack>,
    location_bar: glib::WeakRef<gtk::Stack>,
    address: glib::WeakRef<gtk::Entry>,
    status: glib::WeakRef<gtk::Label>,
    details: gtk::Label,
    tabs: Weak<TabStrip>,
    local_selection: glib::WeakRef<gtk::MultiSelection>,
    local_model: glib::WeakRef<crate::row_model::FileRowModel>,
    finder: glib::WeakRef<gtk::Revealer>,
    drop_strip: glib::WeakRef<gtk::Box>,
    view: Rc<RemoteView>,
    commands: gtk::Box,
    download_chooser: RefCell<Option<gtk::FileChooserNative>>,
}

pub(super) struct Widgets<'a> {
    pub(super) content: &'a gtk::Stack,
    pub(super) location_bar: &'a gtk::Stack,
    pub(super) address: &'a gtk::Entry,
    pub(super) status: &'a gtk::Label,
    pub(super) tabs: &'a Rc<TabStrip>,
    pub(super) local_selection: &'a gtk::MultiSelection,
    pub(super) local_model: &'a crate::row_model::FileRowModel,
    pub(super) finder: &'a gtk::Revealer,
    pub(super) drop_strip: &'a gtk::Box,
}

impl Workspace {
    pub(super) fn install(
        state: &Shared,
        window: &gtk::ApplicationWindow,
        Widgets {
            content,
            location_bar,
            address,
            status,
            tabs,
            local_selection,
            local_model,
            finder,
            drop_strip,
        }: Widgets<'_>,
    ) -> Rc<Self> {
        let details = gtk::Label::builder()
            .hexpand(true)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        let location = gtk::Button::builder()
            .child(&details)
            .has_frame(false)
            .action_name("win.location")
            .tooltip_text("编辑远程位置（Ctrl+L）")
            .build();
        location_bar.add_named(&location, Some("remote"));
        let commands = gtk::Box::builder().spacing(6).visible(false).build();
        commands.set_margin_start(8);
        commands.set_margin_end(8);
        commands.set_margin_top(6);
        let copy = gtk::Button::with_label("复制地址");
        let download = gtk::Button::with_label("下载选中文件…");
        let upload = gtk::Button::with_label("上传文件…");
        upload.set_action_name(Some("win.remote-upload"));
        let create = gtk::Button::with_label("新建文件夹…");
        create.set_action_name(Some("win.new-folder"));
        commands.append(&copy);
        commands.append(&download);
        commands.append(&upload);
        commands.append(&create);
        let view = state.borrow().remote_view.clone();
        view.widget.prepend(&commands);
        let this = Rc::new(Self {
            state: Rc::downgrade(state),
            window: window.downgrade(),
            content: content.downgrade(),
            location_bar: location_bar.downgrade(),
            address: address.downgrade(),
            status: status.downgrade(),
            details,
            tabs: Rc::downgrade(tabs),
            local_selection: local_selection.downgrade(),
            local_model: local_model.downgrade(),
            finder: finder.downgrade(),
            drop_strip: drop_strip.downgrade(),
            view,
            commands,
            download_chooser: RefCell::new(None),
        });
        window.connect_destroy({
            let weak = Rc::downgrade(&this);
            move |_| {
                if let Some(this) = weak.upgrade() {
                    let chooser = this.download_chooser.take();
                    if let Some(chooser) = chooser {
                        chooser.destroy();
                    }
                }
            }
        });
        this.view.connect_activate({
            let weak = Rc::downgrade(&this);
            move |entry| {
                if let Some(this) = weak.upgrade() {
                    this.activate(entry);
                }
            }
        });
        this.view.connect_cancel({
            let weak = Rc::downgrade(&this);
            move || {
                if let Some(this) = weak.upgrade() {
                    this.cancel();
                }
            }
        });
        copy.connect_clicked({
            let weak = Rc::downgrade(&this);
            move |button| {
                if let Some(this) = weak.upgrade()
                    && let Some(location) = this.location()
                {
                    let location = this
                        .view
                        .selected()
                        .and_then(|entry| location.child(&entry.name))
                        .unwrap_or(location);
                    button.clipboard().set_text(&location.uri());
                    this.notice("已复制远程地址。");
                }
            }
        });
        download.connect_clicked({
            let weak = Rc::downgrade(&this);
            move |_| {
                if let Some(this) = weak.upgrade() {
                    if let Some(entry) = this
                        .view
                        .selected()
                        .filter(|entry| entry.kind == RemoteEntryKind::File)
                    {
                        this.choose_download(entry);
                    } else {
                        this.notice("请选择一个要下载的普通文件。");
                    }
                }
            }
        });
        this
    }

    pub(super) fn location(&self) -> Option<RemoteLocation> {
        Some(
            self.state
                .upgrade()?
                .borrow()
                .tabs
                .active()
                .remote
                .as_ref()?
                .location()
                .clone(),
        )
    }

    pub(super) fn write_target(&self) -> Option<RemoteLocation> {
        let state = self.state.upgrade()?;
        let browser = state.borrow();
        if browser.dialog_open
            || browser.pending.is_some()
            || browser.remote_pending.is_some()
            || !self.view.has_listing()
        {
            return None;
        }
        Some(browser.tabs.active().remote.as_ref()?.location().clone())
    }

    pub(super) fn refresh_after_write(self: &Rc<Self>, parent: RemoteLocation) {
        if self.write_target().as_ref() == Some(&parent) {
            self.visit(parent, None);
        }
    }

    pub(super) fn open(self: &Rc<Self>, location: RemoteLocation) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let new_tab = {
            let mut browser = state.borrow_mut();
            if browser.dialog_open {
                return;
            }
            if browser.tabs.active().remote.is_some() {
                false
            } else {
                if let Some(selection) = self.local_selection.upgrade() {
                    browser.remember_view(&selection.selection());
                }
                if !browser.tabs.new_next_remote(location.clone()) {
                    self.notice("最多可打开 16 个标签页。");
                    return;
                }
                browser.pending = None;
                drop(browser.worker.release_directory());
                browser.entries = Default::default();
                browser.invalidate_directory();
                true
            }
        };
        if new_tab {
            self.show_active();
        } else {
            self.visit(location, None);
        }
    }

    pub(super) fn show_active(self: &Rc<Self>) {
        if let Some(location) = self.location() {
            if let Some(selection) = self.local_selection.upgrade() {
                selection.set_selected(gtk::INVALID_LIST_POSITION);
            }
            if let Some(model) = self.local_model.upgrade() {
                model.replace(Default::default());
            }
            self.view.clear();
            self.sync(&location);
            if let Some(content) = self.content.upgrade() {
                content.set_visible_child_name("remote");
            }
            if let Some(finder) = self.finder.upgrade() {
                finder.set_reveal_child(false);
            }
            if let Some(drop_strip) = self.drop_strip.upgrade() {
                drop_strip.set_visible(false);
            }
            self.set_local_actions(false);
            self.commands.set_visible(true);
            self.view.focus();
            self.visit(location, None);
        }
    }

    pub(super) fn show_local(&self) {
        if self
            .content
            .upgrade()
            .is_some_and(|content| content.visible_child_name().as_deref() == Some("local"))
        {
            return;
        }
        self.view.clear();
        self.commands.set_visible(false);
        if let Some(content) = self.content.upgrade() {
            content.set_visible_child_name("local");
        }
        if let Some(drop_strip) = self.drop_strip.upgrade() {
            drop_strip.set_visible(true);
        }
        self.set_local_actions(true);
        if let Some(window) = self.window.upgrade() {
            set_enabled(&window, "up", true);
        }
        self.show_address();
    }

    fn set_local_actions(&self, enabled: bool) {
        if let Some(window) = self.window.upgrade() {
            for action in [
                "new-file",
                "new-symlink",
                "search-subdirectories",
                "show-list",
                "show-grid",
                "comparison-pane",
                "open-with",
                "folder-terminal",
                "rename",
                "batch-rename",
                "item-properties",
                "quick-preview",
                "volume-trash",
                "move-to-home-trash",
                "paste-file",
                "paste-as-copy",
                "paste-with-record",
            ] {
                set_enabled(&window, action, enabled);
            }
        }
    }

    pub(super) fn restore_address(&self) -> bool {
        let Some(location) = self.location() else {
            return false;
        };
        self.sync(&location);
        self.view.focus();
        true
    }

    pub(super) fn open_selection(self: &Rc<Self>) -> bool {
        if self.location().is_none() {
            return false;
        }
        if let Some(entry) = self.view.selected() {
            self.activate(entry);
        }
        true
    }

    pub(super) fn show_address(&self) {
        if let Some(bar) = self.location_bar.upgrade() {
            bar.set_visible_child_name(if self.location().is_some() {
                "remote"
            } else {
                "path"
            });
        }
    }

    fn sync(&self, location: &RemoteLocation) {
        let uri = location.uri();
        if let Some(address) = self.address.upgrade() {
            address.set_text(&uri);
        }
        self.details.set_text(&uri);
        self.show_address();
        if let Some(state) = self.state.upgrade() {
            let browser = state.borrow();
            if let Some(tabs) = self.tabs.upgrade() {
                tabs.sync(&browser.tabs);
            }
            if let Some(window) = self.window.upgrade()
                && let Some(remote) = &browser.tabs.active().remote
            {
                window.set_title(Some(&format!("JWM Files · {}", location.label())));
                set_enabled(&window, "back", remote.history(true).is_some());
                set_enabled(&window, "forward", remote.history(false).is_some());
                set_enabled(&window, "up", location.parent().is_some());
            }
        }
    }

    pub(super) fn history(self: &Rc<Self>, back: bool) -> bool {
        let Some(state) = self.state.upgrade() else {
            return false;
        };
        let step = {
            let browser = state.borrow();
            let Some(remote) = &browser.tabs.active().remote else {
                return false;
            };
            remote.history(back)
        };
        if let Some((index, location)) = step {
            self.visit(location, Some(index));
        }
        true
    }

    pub(super) fn visit(self: &Rc<Self>, location: RemoteLocation, history: Option<usize>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let Some((tab, cancel)) = self.begin("正在读取远程目录…") else {
            return;
        };
        self.show_address();
        self.notice(&format!("正在读取 {}…", location.uri()));
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = match &location {
                RemoteLocation::Sftp { .. } => {
                    remote_ssh::list(&location.uri(), &window, &cancel).await
                }
                RemoteLocation::Docker(location) => remote_docker::list(location, &cancel).await,
            };
            let result = match result {
                Ok(entries) if !cancel.is_cancelled() => {
                    gio::spawn_blocking(move || Snapshot::new(entries))
                        .await
                        .map_err(|_| "无法处理远程目录列表。".to_owned())
                }
                Ok(_) => return,
                Err(error) => Err(error),
            };
            let Some(this) = weak.upgrade() else {
                return;
            };
            let Some(state) = this.finish(tab, &cancel) else {
                return;
            };
            match result {
                Ok(listing) => {
                    let show_hidden = {
                        let mut browser = state.borrow_mut();
                        if let Some(remote) = &mut browser.tabs.active_mut().remote {
                            remote.accept(location.clone(), history);
                        }
                        browser.show_hidden
                    };
                    let count = listing.len();
                    this.view.set_entries(listing, show_hidden);
                    this.sync(&location);
                    this.notice(&format!("共 {count} 项"));
                }
                Err(error) => {
                    if let Some(current) = this.location() {
                        this.sync(&current);
                    }
                    this.notice(&format!("无法读取远程目录：{error}"));
                }
            }
        });
    }

    fn begin(&self, message: &str) -> Option<(TabId, gio::Cancellable)> {
        let state = self.state.upgrade()?;
        let mut browser = state.borrow_mut();
        if browser.dialog_open || browser.tabs.active().remote.is_none() {
            return None;
        }
        browser.cancel_remote();
        if browser.pending.take().is_some() || browser.active_scan.is_some() {
            drop(browser.worker.release_directory());
        }
        if let Some(activation) = browser.activation.take() {
            activation.cancel.cancel();
        }
        browser.comparison_scan_epoch = browser.comparison_scan_epoch.wrapping_add(1);
        browser.automatic_scan = None;
        let cancel = gio::Cancellable::new();
        browser.remote_pending = Some(cancel.clone());
        browser.remote_view.set_loading_message(message);
        browser.remote_view.set_loading(true);
        Some((browser.tabs.active_id(), cancel))
    }

    fn finish(&self, tab: TabId, cancel: &gio::Cancellable) -> Option<Shared> {
        let state = self.state.upgrade()?;
        {
            let mut browser = state.borrow_mut();
            if browser.tabs.active_id() != tab || browser.remote_pending.as_ref() != Some(cancel) {
                return None;
            }
            browser.remote_pending.take();
        }
        self.view.set_loading(false);
        Some(state)
    }

    fn cancel(&self) {
        if let Some(state) = self.state.upgrade() {
            state.borrow_mut().cancel_remote();
            if let Some(location) = self.location() {
                self.sync(&location);
            }
            self.notice("已取消远程操作。");
        }
    }

    pub(super) fn activate(self: &Rc<Self>, entry: RemoteEntry) {
        match entry.kind {
            RemoteEntryKind::Directory | RemoteEntryKind::Symlink => {
                if let Some(child) = self
                    .location()
                    .and_then(|location| location.child(&entry.name))
                {
                    self.visit(child, None);
                }
            }
            RemoteEntryKind::File => self.choose_download(entry),
            RemoteEntryKind::Other => self.notice("此类型的远程项目无法打开。"),
        }
    }

    fn choose_download(self: &Rc<Self>, entry: RemoteEntry) {
        let (Some(window), Some(state), Some(location)) =
            (self.window.upgrade(), self.state.upgrade(), self.location())
        else {
            return;
        };
        let Some(source) = location.child(&entry.name) else {
            return;
        };
        let tab = state.borrow().tabs.active_id();
        let chooser = gtk::FileChooserNative::builder()
            .transient_for(&window)
            .modal(true)
            .title("下载远程文件")
            .action(gtk::FileChooserAction::SelectFolder)
            .accept_label("下载到此文件夹")
            .build();
        chooser.connect_response({
            let weak = Rc::downgrade(self);
            move |chooser, response| {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                this.download_chooser.take();
                if response == gtk::ResponseType::Accept
                    && this
                        .state
                        .upgrade()
                        .is_some_and(|state| state.borrow().tabs.active_id() == tab)
                {
                    if let Some(dir) = chooser.file().and_then(|file| file.path()) {
                        this.download(source.clone(), dir.join(&entry.name));
                    } else {
                        this.notice("请选择一个本地下载目录。");
                    }
                }
                chooser.destroy();
            }
        });
        self.download_chooser.replace(Some(chooser.clone()));
        chooser.show();
    }

    fn download(self: &Rc<Self>, source: RemoteLocation, path: PathBuf) {
        let lease = match crate::device_release::hold_transfer(&[&path]) {
            Ok(lease) => lease,
            Err(error) => {
                self.notice(error);
                return;
            }
        };
        let Some((tab, cancel)) = self.begin("正在下载远程文件…") else {
            return;
        };
        self.notice("正在下载远程文件…");
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let _lease = lease;
            let result = match &source {
                RemoteLocation::Sftp { .. } => {
                    remote_ssh::download(&source.uri(), &path, &cancel).await
                }
                RemoteLocation::Docker(location) => {
                    remote_docker::download(location, &path, &cancel).await
                }
            };
            if let Some(this) = weak.upgrade()
                && this.finish(tab, &cancel).is_some()
            {
                match result {
                    Ok(()) => this.notice(&format!(
                        "已下载到 {}",
                        jwm_file_core::display_native_name(path.as_os_str())
                    )),
                    Err(error) => this.notice(&format!("无法下载远程文件：{error}")),
                }
            }
        });
    }

    fn notice(&self, message: &str) {
        if let Some(status) = self.status.upgrade() {
            status.set_text(message);
            status.set_tooltip_text(Some(message));
        }
    }

    pub(super) fn connection_button(self: &Rc<Self>) -> gtk::Button {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        row.append(&gtk::Image::from_icon_name("network-server-symbolic"));
        row.append(&gtk::Label::new(Some("连接远程目录…")));
        let button = gtk::Button::builder().child(&row).has_frame(false).build();
        button.add_css_class("jwm-sidebar-action");
        button.set_widget_name("jwm-files-connect-remote");
        button.connect_clicked({
            let this = self.clone();
            move |_| this.connect_dialog()
        });
        button
    }

    fn connect_dialog(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let dialog = gtk::Dialog::builder()
            .title("连接远程目录")
            .transient_for(&window)
            .modal(true)
            .destroy_with_parent(true)
            .default_width(480)
            .build();
        dialog.add_button("取消", gtk::ResponseType::Cancel);
        dialog.add_button("连接", gtk::ResponseType::Accept);
        dialog.set_default_response(gtk::ResponseType::Accept);
        let panel = dialog.content_area();
        panel.set_spacing(8);
        panel.set_margin_start(12);
        panel.set_margin_end(12);
        panel.set_margin_top(12);
        panel.set_margin_bottom(12);
        let entry = gtk::Entry::builder()
            .placeholder_text("ssh://user@host/path 或 docker://container/path")
            .activates_default(true)
            .build();
        entry.set_widget_name("jwm-files-remote-address");
        panel.append(&entry);
        let list_button = gtk::Button::with_label("查找运行中的 Docker 容器");
        list_button.set_halign(gtk::Align::Start);
        panel.append(&list_button);
        let feedback = gtk::Label::builder().wrap(true).xalign(0.0).build();
        panel.append(&feedback);
        let results = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let scroller = gtk::ScrolledWindow::builder()
            .visible(false)
            .min_content_height(130)
            .child(&results)
            .build();
        panel.append(&scroller);
        let discovery = gio::Cancellable::new();
        list_button.connect_clicked({
            let (results, entry, feedback, scroller, discovery) = (results.downgrade(), entry.downgrade(), feedback.downgrade(), scroller.downgrade(), discovery.clone());
            move |button| {
                let (Some(feedback), Some(results)) = (feedback.upgrade(), results.upgrade()) else { return; };
                button.set_sensitive(false);
                feedback.set_text("正在查找 Docker 容器…");
                while let Some(row) = results.first_child() {
                    results.remove(&row);
                }
                let (discovery, button, entry, feedback, results, scroller) = (discovery.clone(), button.downgrade(), entry.clone(), feedback.downgrade(), results.downgrade(), scroller.clone());
                glib::spawn_future_local(async move {
                    let found = remote_docker::containers(&discovery).await;
                    if discovery.is_cancelled() { return; }
                    let (Some(button), Some(entry), Some(feedback), Some(results), Some(scroller)) = (button.upgrade(), entry.upgrade(), feedback.upgrade(), results.upgrade(), scroller.upgrade()) else { return; };
                    button.set_sensitive(true);
                    match found {
                        Ok(names) => {
                            feedback.set_text(if names.is_empty() { "当前 Docker 环境没有运行中的容器。" } else { "选择要浏览的容器" });
                            scroller.set_visible(!names.is_empty());
                            for name in names {
                                let row = gtk::Button::with_label(&name);
                                row.set_has_frame(false);
                                row.connect_clicked({
                                    let entry = entry.downgrade();
                                    move |_| {
                                        if let Some(entry) = entry.upgrade() {
                                            entry.set_text(&format!("docker://{name}/"));
                                            entry.grab_focus();
                                        }
                                    }
                                });
                                results.append(&row);
                            }
                        }
                        Err(error) => feedback.set_text(&format!("无法查找 Docker 容器：{error}")),
                    }
                });
            }
        });
        dialog.connect_destroy(move |_| discovery.cancel());
        dialog.connect_response({
            let this = self.clone();
            move |dialog, response| {
                if response == gtk::ResponseType::Accept {
                    match RemoteLocation::parse(entry.text().trim()) {
                        Some(Ok(location)) => this.open(location),
                        Some(Err(error)) => {
                            feedback.set_text(error);
                            return;
                        }
                        None => {
                            feedback.set_text("请输入 ssh://、sftp:// 或 docker:// 地址。");
                            return;
                        }
                    }
                }
                dialog.destroy();
            }
        });
        dialog.present();
    }
}

fn set_enabled(window: &gtk::ApplicationWindow, name: &str, enabled: bool) {
    if let Some(action) = window
        .lookup_action(name)
        .and_downcast::<gio::SimpleAction>()
    {
        action.set_enabled(enabled);
    }
}
