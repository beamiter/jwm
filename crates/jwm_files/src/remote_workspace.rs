use crate::{
    Shared, TabId,
    folder_terminal_handoff::{self, RemoteTerminal},
    remote_docker,
    remote_download_ui::DownloadSource,
    remote_location::{RemoteEntry, RemoteEntryKind, RemoteLocation},
    remote_open::Opener,
    remote_preview_ui::Preview,
    remote_row_model::Snapshot,
    remote_ssh,
    remote_view::{ActionState, RemoteView, ViewState},
    remote_view_cache::ViewCache,
    selection::PrimarySelectionExt,
    tab_strip::TabStrip,
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    ffi::OsString,
    rc::{Rc, Weak},
};

#[derive(Clone, PartialEq, Eq)]
struct ViewKey {
    tab: TabId,
    location: RemoteLocation,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct VerifiedDirectory {
    key: ViewKey,
    epoch: u64,
}

impl VerifiedDirectory {
    pub(super) fn location(&self) -> &RemoteLocation {
        &self.key.location
    }
}

#[derive(Clone)]
pub(super) struct RenameSelection {
    directory: VerifiedDirectory,
    pub(super) entry: RemoteEntry,
}

impl RenameSelection {
    pub(super) fn parent(&self) -> &RemoteLocation {
        self.directory.location()
    }
}

#[derive(Clone)]
struct LoadTarget {
    location: RemoteLocation,
    history: Option<usize>,
}

enum ListedRows {
    Sftp(Vec<RemoteEntry>),
    Docker(remote_docker::DockerListing),
}

// While a different directory's cached rows are visible, the tab still
// owns its last committed address and view until enumeration succeeds.
struct PreviousDirectory {
    key: ViewKey,
    view: Option<ViewState>,
    invalidated: bool,
}

impl ViewKey {
    fn active(browser: &crate::Browser) -> Option<Self> {
        Some(Self {
            tab: browser.tabs.active_id(),
            location: browser.tabs.active().remote.as_ref()?.location().clone(),
        })
    }
}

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
    vim_button: gtk::Button,
    downloader: Rc<crate::remote_download_ui::Downloader>,
    opener: Rc<Opener>,
    preview: RefCell<Option<Preview>>,
    terminal_launching: Cell<bool>,
    displayed: RefCell<Option<ViewKey>>,
    requested: RefCell<Option<LoadTarget>>,
    previous_directory: RefCell<Option<PreviousDirectory>>,
    showing_cache: Cell<bool>,
    cache: RefCell<ViewCache<ViewKey, ViewState>>,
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
    pub(super) downloader: &'a Rc<crate::remote_download_ui::Downloader>,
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
            downloader,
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
        let preview = gtk::Button::with_label("预览");
        preview.set_widget_name("jwm-files-remote-preview-action");
        connect_toolbar_action(&preview, "win.quick-preview");
        let download = gtk::Button::with_label("下载选中文件…");
        download.set_widget_name("jwm-files-remote-download-action");
        connect_toolbar_action(&download, "win.remote-download-selection");
        let upload = gtk::Button::with_label("上传文件…");
        upload.set_widget_name("jwm-files-remote-upload-action");
        connect_toolbar_action(&upload, "win.remote-upload");
        let create = gtk::Button::with_label("新建文件夹…");
        connect_toolbar_action(&create, "win.new-folder");
        let terminal = gtk::Button::with_label("打开终端");
        terminal.set_widget_name("jwm-files-remote-terminal-action");
        connect_toolbar_action(&terminal, "win.remote-folder-terminal");
        let vim = gtk::Button::with_label("用 Vim 打开");
        vim.set_visible(false);
        vim.set_widget_name("jwm-files-remote-vim-action");
        connect_toolbar_action(&vim, "win.remote-docker-vim");
        commands.append(&copy);
        commands.append(&preview);
        commands.append(&download);
        commands.append(&upload);
        commands.append(&create);
        commands.append(&terminal);
        commands.append(&vim);
        let view = state.borrow().remote_view.clone();
        let vim_button = vim.clone();
        view.connect_action_state(move |state| {
            let directory = match state {
                ActionState::Unavailable => Some("请先打开远程目录。"),
                ActionState::Loading => Some("正在读取远程目录。"),
                ActionState::Cached => Some("正在显示上次的列表。刷新后可操作。"),
                ActionState::Ready(_) => None,
            };
            let (previewable, downloadable, count, can_vim) = match state {
                ActionState::Ready(selection) => (
                    selection.single == Some(RemoteEntryKind::File),
                    selection.download,
                    selection.count,
                    selection.vim,
                ),
                _ => (false, false, 0, false),
            };
            configure_action(
                &preview,
                "预览",
                previewable,
                directory.unwrap_or(if previewable {
                    "快速预览（空格）"
                } else {
                    "请选择一个普通文件。"
                }),
            );
            configure_action(
                &download,
                "下载选中文件…",
                downloadable,
                directory.unwrap_or(if downloadable {
                    "选择本地保存位置。"
                } else if count == 0 {
                    "请选择要下载的文件。"
                } else {
                    "请选择普通文件。"
                }),
            );
            configure_action(
                &upload,
                "上传文件…",
                directory.is_none(),
                directory.unwrap_or("选择本地文件，也可拖入文件或按 Ctrl+V 粘贴。"),
            );
            configure_action(
                &create,
                "新建文件夹…",
                directory.is_none(),
                directory.unwrap_or("在当前远程目录中新建文件夹。"),
            );
            configure_action(
                &terminal,
                "打开终端",
                directory.is_none(),
                directory.unwrap_or("在当前远程目录打开 SSH 或 Docker 终端。"),
            );
            configure_action(
                &vim,
                "用 Vim 打开",
                can_vim,
                directory.unwrap_or(if can_vim {
                    "在容器终端中用 Vim 编辑所选文件。"
                } else {
                    "请选择一个具有身份记录的普通文件。"
                }),
            );
        });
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
            vim_button,
            downloader: downloader.clone(),
            opener: state.borrow().remote_opener.clone(),
            preview: RefCell::new(None),
            terminal_launching: Cell::new(false),
            displayed: RefCell::new(None),
            requested: RefCell::new(None),
            previous_directory: RefCell::new(None),
            showing_cache: Cell::new(false),
            cache: RefCell::new(ViewCache::default()),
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
                if let Some(this) = weak.upgrade() {
                    this.copy_address(&button.clipboard());
                }
            }
        });
        let download_selection = gio::SimpleAction::new("remote-download-selection", None);
        download_selection.connect_activate({
            let weak = Rc::downgrade(&this);
            move |_, _| {
                if let Some(this) = weak.upgrade() {
                    this.choose_download(this.view.selected_entries());
                }
            }
        });
        window.add_action(&download_selection);
        let terminal_action = gio::SimpleAction::new("remote-folder-terminal", None);
        terminal_action.connect_activate({
            let weak = Rc::downgrade(&this);
            move |_, _| {
                if let Some(this) = weak.upgrade() {
                    this.open_terminal();
                }
            }
        });
        window.add_action(&terminal_action);
        let vim_action = gio::SimpleAction::new("remote-docker-vim", None);
        vim_action.connect_activate({
            let weak = Rc::downgrade(&this);
            move |_, _| {
                if let Some(this) = weak.upgrade() {
                    this.open_vim();
                }
            }
        });
        window.add_action(&vim_action);
        window.connect_destroy({
            let weak = Rc::downgrade(&this);
            move |_| {
                if let Some(this) = weak.upgrade() {
                    this.preview.take();
                }
            }
        });
        this
    }

    pub(super) fn location(&self) -> Option<RemoteLocation> {
        Some(self.active_key()?.location)
    }

    fn active_key(&self) -> Option<ViewKey> {
        let state = self.state.upgrade()?;
        ViewKey::active(&state.borrow())
    }

    pub(super) fn displayed_location(&self) -> Option<RemoteLocation> {
        let active = self.active_key()?;
        let displayed = self.displayed.borrow();
        Some(match displayed.as_ref() {
            Some(key) if key.tab == active.tab => key.location.clone(),
            _ => active.location,
        })
    }

    fn verified_key(&self) -> Option<ViewKey> {
        let state = self.state.upgrade()?;
        let browser = state.borrow();
        if browser.dialog_open
            || browser.pending.is_some()
            || browser.remote_pending.is_some()
            || !self.view.has_listing()
        {
            return None;
        }
        let key = ViewKey::active(&browser)?;
        (self.displayed.borrow().as_ref() == Some(&key)).then_some(key)
    }

    pub(super) fn verified_location(&self) -> Option<RemoteLocation> {
        Some(self.verified_key()?.location)
    }

    fn open_terminal(self: &Rc<Self>) {
        let Some(directory) = self.capture_directory() else {
            return;
        };
        let terminal = RemoteTerminal::Directory(directory.location().clone());
        self.launch_terminal(directory, terminal);
    }

    fn open_vim(self: &Rc<Self>) {
        let Some(directory) = self.capture_directory() else {
            return;
        };
        let Some((entry, container, witness)) = self.view.vim_selection() else {
            return;
        };
        let Some(RemoteLocation::Docker(mut file)) = directory.location().child(&entry.name) else {
            return;
        };
        file.container = container.to_string();
        self.launch_terminal(directory, RemoteTerminal::DockerVim(file, witness));
    }

    fn launch_terminal(self: &Rc<Self>, directory: VerifiedDirectory, terminal: RemoteTerminal) {
        if self.terminal_launching.replace(true) {
            return;
        }
        self.notice("正在请求打开远程终端…");
        let vim = matches!(terminal, RemoteTerminal::DockerVim(..));
        let (send, receive) = futures_channel::oneshot::channel();
        let worker = std::thread::Builder::new()
            .name("jwm-files-remote-terminal".into())
            .spawn(
                move || match folder_terminal_handoff::spawn_remote(terminal) {
                    Ok(mut child) => {
                        let _ = send.send(Ok(()));
                        let _ = child.wait();
                    }
                    Err(error) => {
                        let _ = send.send(Err(error));
                    }
                },
            );
        if let Err(error) = worker {
            self.terminal_launching.set(false);
            self.notice(&format!("无法打开远程终端：{error}"));
            return;
        }
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = receive.await;
            let Some(this) = weak.upgrade() else {
                return;
            };
            this.terminal_launching.set(false);
            if this.capture_directory().as_ref() != Some(&directory) {
                return;
            }
            match result {
                Ok(Ok(())) if vim => this.notice("已请求用 Vim 打开，请在容器终端确认。"),
                Ok(Ok(())) => this.notice("已请求打开远程终端，请在终端查看连接状态。"),
                Ok(Err(error)) => this.notice(&format!("无法打开远程终端：{error}")),
                Err(_) => this.notice("远程终端启动程序未返回结果。"),
            }
        });
    }

    pub(super) fn pane(&self) -> &gtk::Box {
        &self.view.widget
    }

    pub(super) fn capture_directory(&self) -> Option<VerifiedDirectory> {
        let key = self.verified_key()?;
        let epoch = self.state.upgrade()?.borrow().comparison_scan_epoch;
        Some(VerifiedDirectory { key, epoch })
    }

    pub(super) fn rename_selection(&self) -> Option<RenameSelection> {
        let (key, entry) = self.single_selection()?;
        let epoch = self.state.upgrade()?.borrow().comparison_scan_epoch;
        Some(RenameSelection {
            directory: VerifiedDirectory { key, epoch },
            entry,
        })
    }

    pub(super) fn still_rename_selection(&self, selection: &RenameSelection) -> bool {
        self.capture_directory().as_ref() == Some(&selection.directory)
            && self.view.selected_count() == 1
            && self.view.selected().as_ref() == Some(&selection.entry)
    }

    pub(super) fn copy_address(&self, clipboard: &gtk::gdk::Clipboard) {
        let Some(location) = self.displayed_location() else {
            return;
        };
        let selected = self
            .verified_key()
            .map(|_| self.view.selected_entries())
            .unwrap_or_default();
        let addresses = selected
            .iter()
            .map(|entry| location.child(&entry.name).map(|child| child.uri()))
            .collect::<Option<Vec<_>>>();
        match addresses.as_deref() {
            Some([]) => {
                clipboard.set_text(&location.uri());
                self.notice("已复制远程地址。");
            }
            Some([address]) => {
                clipboard.set_text(address);
                self.notice("已复制远程地址。");
            }
            Some(addresses) => {
                clipboard.set_text(&addresses.join("\n"));
                self.notice(&format!("已复制 {} 个远程地址。", addresses.len()));
            }
            None => self.notice("选区中含有无法表示的远程地址。"),
        }
    }

    pub(super) fn copy_files(&self, clipboard: &gtk::gdk::Clipboard) -> bool {
        let Some(key) = self.verified_key() else {
            self.notice("请等待远程目录加载完成。");
            return false;
        };
        if self.view.selected_count() > jwm_file_core::COPY_BATCH_LIMIT as u64 {
            self.notice(&format!(
                "每次最多复制 {} 个项目。",
                jwm_file_core::COPY_BATCH_LIMIT
            ));
            return false;
        }
        let sources = match download_sources(&key, self.view.selected_entries()) {
            Ok(sources) => sources,
            Err(message) => {
                self.notice(message);
                return false;
            }
        };
        let count = sources.len();
        match crate::remote_clipboard::publish(clipboard, sources) {
            Ok(()) => {
                self.notice(&format!("已复制 {count} 个远程文件，可粘贴到其他目录。"));
                true
            }
            Err(message) => {
                self.notice(message);
                false
            }
        }
    }

    pub(super) fn refresh_after_write(self: &Rc<Self>, parent: RemoteLocation) {
        self.refresh_written_directory(parent, None);
    }

    pub(super) fn refresh_after_rename(
        self: &Rc<Self>,
        selection: RenameSelection,
        name: OsString,
    ) {
        let reveal = self
            .still_rename_selection(&selection)
            .then_some((name, selection.entry.kind));
        self.refresh_written_directory(selection.directory.key.location, reveal);
    }

    fn refresh_written_directory(
        self: &Rc<Self>,
        parent: RemoteLocation,
        reveal: Option<(OsString, RemoteEntryKind)>,
    ) {
        if let Some(requested) = self.pending_request() {
            if requested.location == parent {
                self.visit_and_select(parent, requested.history, None);
            } else if self.location().as_ref() == Some(&parent) {
                if let Some(previous) = self.previous_directory.borrow_mut().as_mut() {
                    previous.invalidated = true;
                } else if self.view.has_listing() {
                    self.view.mark_stale();
                    self.showing_cache.set(true);
                }
            }
        } else if self.location().as_ref() == Some(&parent) {
            self.visit_and_select(parent, None, reveal);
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
        if let Some(key) = self.active_key() {
            self.requested.take();
            self.remember_displayed(None);
            if let Some(selection) = self.local_selection.upgrade() {
                selection.set_selected(gtk::INVALID_LIST_POSITION);
            }
            if let Some(model) = self.local_model.upgrade() {
                model.replace(Default::default());
            }
            self.view.clear();
            if let Some(state) = self.state.upgrade() {
                self.view.set_order(state.borrow().order);
            }
            self.show_address();
            self.sync(&key.location);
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
            self.displayed.replace(Some(key.clone()));
            let cached = self.cache.borrow_mut().cached(&key);
            self.showing_cache.set(cached.is_some());
            if let Some(cached) = cached
                && let Some(state) = self.state.upgrade()
            {
                let show_hidden = state.borrow().show_hidden;
                self.view.show_cached(&cached, show_hidden);
            }
            self.view.focus();
            self.visit(key.location, None);
        }
    }

    fn remember_displayed(&self, except: Option<&ViewKey>) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let browser = state.borrow();
        let is_open = |key: &ViewKey| {
            browser
                .tabs
                .tab(key.tab)
                .is_some_and(|tab| tab.remote.is_some())
        };
        let mut cache = self.cache.borrow_mut();
        cache.retain(is_open);
        if let Some(previous) = self.previous_directory.take() {
            if except != Some(&previous.key)
                && is_open(&previous.key)
                && let Some(view) = previous.view
            {
                let weight = view.weight_bytes();
                cache.remember(previous.key, view, weight);
            }
        } else if let Some(key) = self.displayed.borrow().as_ref()
            && except != Some(key)
            && is_open(key)
            && let Some(view) = self.view.capture_displayed()
        {
            let weight = view.weight_bytes();
            cache.remember(key.clone(), view, weight);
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
        self.preview.take();
        self.requested.take();
        self.remember_displayed(None);
        self.displayed.take();
        self.showing_cache.set(false);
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
                "batch-rename",
                "volume-trash",
                "move-to-home-trash",
                "cut-file",
                "duplicate-file",
                "paste-as-copy",
                "paste-with-record",
            ] {
                set_enabled(&window, action, enabled);
            }
        }
    }

    pub(super) fn restore_address(&self) -> bool {
        if self.pending_request().is_none() {
            self.requested.take();
            self.restore_previous();
        }
        let Some(location) = self.displayed_location() else {
            return false;
        };
        self.show_address();
        self.sync_address(&location);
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

    fn sync_address(&self, location: &RemoteLocation) {
        let uri = location.uri();
        let editing = self
            .location_bar
            .upgrade()
            .is_some_and(|bar| bar.visible_child_name().as_deref() == Some("entry"));
        if !editing {
            if let Some(address) = self.address.upgrade() {
                address.set_text(&uri);
            }
            self.show_address();
        }
        self.details.set_text(&uri);
        if let Some(window) = self.window.upgrade() {
            set_enabled(&window, "up", location.parent().is_some());
        }
    }

    fn sync(&self, location: &RemoteLocation) {
        self.vim_button
            .set_visible(matches!(location, RemoteLocation::Docker(_)));
        self.sync_address(location);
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
        if self
            .pending_request()
            .is_some_and(|target| target.location == location && target.history == history)
        {
            self.show_address();
            return;
        }
        if self.visit_and_select(location, history, None) {
            self.show_address();
        }
    }

    pub(super) fn refresh(self: &Rc<Self>) -> bool {
        if let Some(requested) = self.pending_request() {
            self.visit_and_select(requested.location, requested.history, None);
        } else if let Some(location) = self.location() {
            self.visit(location, None);
        } else {
            return false;
        }
        true
    }

    fn pending_request(&self) -> Option<LoadTarget> {
        let state = self.state.upgrade()?;
        state.borrow().remote_pending.as_ref()?;
        self.requested.borrow().clone()
    }

    fn show_recent(&self, origin: &ViewKey, location: &RemoteLocation) {
        let key = ViewKey {
            tab: origin.tab,
            location: location.clone(),
        };
        if self.displayed.borrow().as_ref() == Some(&key) {
            return;
        }
        if &key == origin {
            self.restore_previous();
            return;
        }
        let cached = self.cache.borrow_mut().cached(&key);
        let (Some(view), Some(state)) = (cached, self.state.upgrade()) else {
            self.restore_previous();
            return;
        };
        if self.previous_directory.borrow().is_none() {
            let view = (self.displayed.borrow().as_ref() == Some(origin))
                .then(|| self.view.capture_displayed())
                .flatten();
            self.previous_directory.replace(Some(PreviousDirectory {
                key: origin.clone(),
                view,
                invalidated: false,
            }));
        }
        let show_hidden = state.borrow().show_hidden;
        self.displayed.replace(Some(key));
        self.showing_cache.set(true);
        self.view.show_cached(&view, show_hidden);
        self.sync_address(location);
    }

    fn restore_previous(&self) -> bool {
        let Some(previous) = self.previous_directory.take() else {
            return false;
        };
        let Some(state) = self.state.upgrade() else {
            return false;
        };
        let show_hidden = {
            let browser = state.borrow();
            if ViewKey::active(&browser).as_ref() != Some(&previous.key) {
                return false;
            }
            browser.show_hidden
        };
        self.sync_address(&previous.key.location);
        self.displayed.replace(Some(previous.key));
        if let Some(view) = previous.view {
            self.view.restore_displayed(&view, show_hidden);
            if previous.invalidated {
                self.view.mark_stale();
            }
            self.showing_cache.set(!self.view.has_listing());
        } else {
            self.view.clear();
            self.showing_cache.set(false);
        }
        true
    }

    fn visit_and_select(
        self: &Rc<Self>,
        location: RemoteLocation,
        history: Option<usize>,
        reveal: Option<(OsString, RemoteEntryKind)>,
    ) -> bool {
        let Some(window) = self.window.upgrade() else {
            return false;
        };
        let Some((key, cancel)) = self.begin() else {
            return false;
        };
        let tab = key.tab;
        self.requested.replace(Some(LoadTarget {
            location: location.clone(),
            history,
        }));
        self.show_recent(&key, &location);
        let message =
            if self.showing_cache.get() && self.displayed_location().as_ref() == Some(&location) {
                "正在核对远程目录，暂时显示缓存…"
            } else {
                "正在读取远程目录…"
            };
        self.view.set_loading_message(message);
        self.notice(&format!("{} {}", message, location.uri()));
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = match &location {
                RemoteLocation::Sftp { .. } => remote_ssh::list(&location.uri(), &window, &cancel)
                    .await
                    .map(ListedRows::Sftp),
                RemoteLocation::Docker(location) => remote_docker::list(location, &cancel)
                    .await
                    .map(ListedRows::Docker),
            };
            let result = match result {
                Ok(entries) if !cancel.is_cancelled() => {
                    let Some(order) = weak.upgrade().map(|this| this.view.order()) else {
                        return;
                    };
                    let worker_cancel = cancel.clone();
                    match gio::spawn_blocking(move || {
                        let snapshot = match entries {
                            ListedRows::Sftp(entries) => Snapshot::new(entries),
                            ListedRows::Docker(entries) => Snapshot::from_docker(entries),
                        };
                        let order = snapshot.prepare_order(order, &worker_cancel)?;
                        Some((snapshot, order))
                    })
                    .await
                    {
                        Ok(Some(rows)) => Ok(rows),
                        Ok(None) => return,
                        Err(_) => Err("无法处理远程目录列表。".to_owned()),
                    }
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
                Ok((listing, order)) => {
                    let key = ViewKey {
                        tab,
                        location: location.clone(),
                    };
                    this.remember_displayed(Some(&key));
                    let show_hidden = {
                        let mut browser = state.borrow_mut();
                        if let Some(remote) = &mut browser.tabs.active_mut().remote {
                            remote.accept(location.clone(), history);
                        }
                        browser.show_hidden
                    };
                    let count = listing.len();
                    if this.displayed.borrow().as_ref() == Some(&key) {
                        this.view.refresh_entries(listing, order, show_hidden);
                    } else {
                        this.view.set_entries(listing, order, show_hidden);
                    }
                    this.cache.borrow_mut().forget(&key);
                    this.displayed.replace(Some(key));
                    this.showing_cache.set(false);
                    this.view.set_loading(false);
                    if let Some((name, kind)) = reveal {
                        this.view.select_named(&name, kind);
                    }
                    this.sync(&location);
                    this.notice(&format!("共 {count} 项"));
                }
                Err(error) => {
                    let requested = ViewKey { tab, location };
                    let restored = this.restore_previous();
                    if !restored
                        && this.displayed.borrow().as_ref() == Some(&requested)
                        && let Some(view) = this.view.capture()
                    {
                        let weight = view.weight_bytes();
                        this.cache.borrow_mut().remember(requested, view, weight);
                        this.view.mark_stale();
                        this.showing_cache.set(true);
                    }
                    this.view.set_loading(false);
                    if let Some(current) = this.location() {
                        this.sync(&current);
                    }
                    if this.showing_cache.get() {
                        this.notice(&format!("显示上次的列表。无法读取远程目录：{error}"));
                    } else {
                        this.notice(&format!("无法读取远程目录：{error}"));
                    }
                }
            }
        });
        true
    }

    fn begin(&self) -> Option<(ViewKey, gio::Cancellable)> {
        let state = self.state.upgrade()?;
        let mut browser = state.borrow_mut();
        if browser.dialog_open {
            return None;
        }
        let key = ViewKey::active(&browser)?;
        // A replacement request keeps the loading gate closed throughout.
        if let Some(cancel) = browser.remote_pending.take() {
            cancel.cancel();
        }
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
        drop(browser);
        self.opener.cancel();
        self.preview.take();
        self.view.set_loading(true);
        Some((key, cancel))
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
        self.requested.take();
        Some(state)
    }

    fn cancel(&self) {
        if let Some(state) = self.state.upgrade() {
            let pending = state.borrow_mut().remote_pending.take();
            if let Some(cancel) = pending {
                cancel.cancel();
            }
            self.requested.take();
            self.restore_previous();
            self.view.set_loading(false);
            if let Some(location) = self.location() {
                self.sync(&location);
            }
            self.notice(if self.showing_cache.get() {
                "已取消刷新，当前显示上次的远程目录列表。"
            } else {
                "已取消远程操作。"
            });
        }
    }

    pub(super) fn activate(self: &Rc<Self>, entry: RemoteEntry) {
        let Some(directory) = self.capture_directory() else {
            return;
        };
        let Some(location) = directory.location().child(&entry.name) else {
            self.notice("无法表示所选项目的远程地址。");
            return;
        };
        match entry.kind {
            RemoteEntryKind::Directory | RemoteEntryKind::Symlink => self.visit(location, None),
            RemoteEntryKind::File => {
                let weak = Rc::downgrade(self);
                self.opener
                    .start((location, entry.name, entry.size), move || {
                        weak.upgrade().is_some_and(|this| {
                            this.capture_directory().as_ref() == Some(&directory)
                        })
                    });
            }
            RemoteEntryKind::Other => self.notice("此类型的远程项目无法打开。"),
        }
    }

    fn choose_download(self: &Rc<Self>, entries: Vec<RemoteEntry>) {
        let Some(key) = self.verified_key() else {
            return;
        };
        let sources = match download_sources(&key, entries) {
            Ok(sources) => sources,
            Err(message) => {
                self.notice(message);
                return;
            }
        };
        self.choose_sources(key, sources);
    }

    fn choose_sources(self: &Rc<Self>, key: ViewKey, sources: Vec<DownloadSource>) {
        let weak = Rc::downgrade(self);
        self.downloader.choose(sources, move || {
            weak.upgrade()
                .is_some_and(|this| this.verified_key().as_ref() == Some(&key))
        });
    }

    fn single_selection(&self) -> Option<(ViewKey, RemoteEntry)> {
        let Some(key) = self.verified_key() else {
            self.notice("请等待远程目录加载完成。");
            return None;
        };
        if self.view.selected_count() == 1
            && let Some(entry) = self.view.selected()
        {
            return Some((key, entry));
        }
        self.notice("请选择一个远程项目。");
        None
    }

    pub(super) fn preview_selection(self: &Rc<Self>) {
        let (Some((key, entry)), Some(window)) = (self.single_selection(), self.window.upgrade())
        else {
            return;
        };
        if entry.kind != RemoteEntryKind::File {
            self.notice("请选择一个可预览的远程普通文件。");
            return;
        }
        let Some(location) = key.location.child(&entry.name) else {
            self.notice("无法表示所选项目的远程地址。");
            return;
        };
        let source = (location, entry.name, entry.size);
        self.preview.take();
        let download = {
            let weak = Rc::downgrade(self);
            let source = source.clone();
            move || {
                if let Some(this) = weak.upgrade()
                    && this.verified_key().as_ref() == Some(&key)
                {
                    this.choose_sources(key.clone(), vec![source.clone()]);
                }
            }
        };
        self.preview
            .replace(Some(Preview::open(&window, source, download)));
    }

    pub(super) fn selected_properties(&self) {
        let (Some((key, entry)), Some(window)) = (self.single_selection(), self.window.upgrade())
        else {
            return;
        };
        let Some(location) = key.location.child(&entry.name) else {
            self.notice("无法表示所选项目的远程地址。");
            return;
        };
        if !crate::properties_ui::show_remote(&window, &location, &entry) {
            self.notice("最多同时打开四个属性窗口。");
        }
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
        let workspace = self.clone();
        crate::remote_connect_ui::show(&window, move |location| workspace.open(location));
    }
}

fn download_sources(
    key: &ViewKey,
    entries: Vec<RemoteEntry>,
) -> Result<Vec<DownloadSource>, &'static str> {
    if entries.is_empty()
        || entries
            .iter()
            .any(|entry| entry.kind != RemoteEntryKind::File)
    {
        return Err("请选择要传输的远程普通文件。");
    }
    entries
        .into_iter()
        .map(|entry| {
            let location = key
                .location
                .child(&entry.name)
                .ok_or("选区中含有无法表示的远程地址。")?;
            Ok((location, entry.name, entry.size))
        })
        .collect()
}

fn set_enabled(window: &gtk::ApplicationWindow, name: &str, enabled: bool) {
    if let Some(action) = window
        .lookup_action(name)
        .and_downcast::<gio::SimpleAction>()
    {
        action.set_enabled(enabled);
    }
}

fn configure_action(button: &gtk::Button, label: &str, enabled: bool, description: &str) {
    button.set_sensitive(enabled);
    button.set_tooltip_text(Some(description));
    crate::browser_chrome::accessible_text(button, label, Some(description));
}

fn connect_toolbar_action(button: &gtk::Button, action: &'static str) {
    // The view owns sensitivity. GtkActionable would also set it from the
    // window action, which remains available for guarded shortcut dispatch.
    button.connect_clicked(move |button| {
        let _ = button.activate_action(action, None);
    });
}
