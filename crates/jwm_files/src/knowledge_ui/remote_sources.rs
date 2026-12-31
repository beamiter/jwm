//! Explicit SFTP source browsing through Files' existing desktop connection.

mod browser_controls;
mod command_profile;
pub(in crate::knowledge_ui) mod history;
pub(in crate::knowledge_ui) mod marks;
pub(in crate::knowledge_ui) mod media;
mod pdf;
pub(in crate::knowledge_ui) mod search;
#[cfg(test)]
mod subroot_tests;
mod tracked;

use super::{
    View, clear_rows,
    source_browser::preview::{reports, web},
};
use crate::{
    profile_route,
    remote_location::{RemoteEntry, RemoteEntryKind, RemoteLocation},
    remote_ssh,
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_content_ui::results::{connect_single_selection, current_row_index};
use jwm_file_core::{ImagePreview, PreviewFormat, PreviewSize};
use jwm_knowledge::{
    ssh_profile::Profile,
    store::{SpaceId, Store},
};
use std::{
    cell::{Cell, RefCell},
    path::{Component, Path, PathBuf},
    rc::{Rc, Weak},
    time::Duration,
};

const PAGE_SIZE: usize = 80;

/// The same authenticated browser and preview used by the standalone window,
/// mounted under the owning Files window for shared-source workflows.
pub(super) struct Embedded {
    page: gtk::Box,
    view: Weak<View>,
    space: Cell<Option<SpaceId>>,
    session: RefCell<Option<Rc<Session>>>,
}

impl Embedded {
    pub(super) fn new(view: &Rc<View>) -> Rc<Self> {
        let page = gtk::Box::new(gtk::Orientation::Vertical, 0);
        page.set_widget_name("jwm-knowledge-embedded-remote");
        page.set_hexpand(true);
        page.set_vexpand(true);
        Rc::new(Self {
            page,
            view: Rc::downgrade(view),
            space: Cell::new(None),
            session: RefCell::default(),
        })
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.page
    }

    pub(super) fn set_space(&self, space: Option<SpaceId>) {
        if self.space.get() == space && (space.is_none() || self.session.borrow().is_some()) {
            return;
        }
        self.stop();
        self.space.set(space);
        if let Some(previous) = self.session.take() {
            self.page.remove(&previous.page_widget);
        }
        let (Some(space), Some(view)) = (space, self.view.upgrade()) else {
            return;
        };
        let Some(parent) = view.reader.root().and_downcast::<gtk::ApplicationWindow>() else {
            return;
        };
        let session = create_session(Rc::downgrade(&view), &parent, space, parent.upcast_ref());
        session
            .page_widget
            .set_widget_name("jwm-knowledge-embedded-remote-session");
        self.page.append(&session.page_widget);
        self.session.replace(Some(session));
    }

    pub(super) fn is_configured(&self) -> bool {
        self.session.borrow().is_some()
    }

    pub(super) fn current_directory(&self) -> Option<(String, std::path::PathBuf)> {
        let session = self.session.borrow();
        let session = session.as_ref()?;
        let root = session.root.borrow().clone()?;
        let current = session.current.borrow().clone()?;
        Some((root.uri(), browser_controls::relative(&current, &root)?))
    }

    pub(super) fn focus_filter(&self) {
        if let Some(session) = self.session.borrow().as_ref() {
            session.filter.grab_focus();
            session.filter.select_region(0, -1);
        }
    }

    pub(super) fn refresh_saved_sources(&self) {
        if let Some(session) = self.session.borrow().clone() {
            let root = session.root.borrow().as_ref().map(RemoteLocation::uri);
            session.load_saved(root);
        }
    }

    pub(super) fn open_saved_root(&self, root: RemoteLocation) {
        self.open_saved_directory(root, Path::new(""));
    }

    pub(super) fn open_saved_directory(&self, root: RemoteLocation, relative: &Path) {
        if let Some(session) = self.session.borrow().clone() {
            let mut target = root.clone();
            for component in relative.components() {
                let Component::Normal(name) = component else {
                    session.status.set_text("保存的 SSH 文件夹路径无效。");
                    return;
                };
                let Some(child) = target.child(name) else {
                    session.status.set_text("保存的 SSH 文件夹路径无效。");
                    return;
                };
                target = child;
            }
            session.show_embedded_navigation();
            session.open_saved_directory(root, target);
        }
    }

    pub(super) fn reveal_hit(&self, root: RemoteLocation, target: RemoteLocation) {
        if let Some(session) = self.session.borrow().clone() {
            session.show_embedded_navigation();
            session.reveal_search_hit(root, target);
        }
    }

    pub(super) fn preview_result(
        &self,
        root: RemoteLocation,
        target: RemoteLocation,
        remember: bool,
        passage: Option<super::content_passage::Match>,
    ) {
        if let Some(session) = self.session.borrow().clone() {
            session.set_browser_visible(false);
            session.preview_result(root, target, remember, passage);
        }
    }

    pub(super) fn open_selected_file(&self, root: RemoteLocation, target: RemoteLocation) -> bool {
        let Some(session) = self.session.borrow().clone() else {
            return false;
        };
        let matches = |session: &Session, root: &RemoteLocation, target: &RemoteLocation| {
            !session.stale_listing.get()
                && session.root.borrow().as_ref() == Some(root)
                && session.selected.borrow().as_ref().is_some_and(|entry| {
                    entry.kind == RemoteEntryKind::File
                        && session
                            .current
                            .borrow()
                            .as_ref()
                            .and_then(|current| current.child(&entry.name))
                            .as_ref()
                            == Some(target)
                })
        };
        if !matches(&session, &root, &target) {
            return false;
        }
        let space = session.space;
        let epoch = session.epoch.get();
        let weak = Rc::downgrade(&session);
        glib::spawn_future_local(async move {
            let cancel = gio::Cancellable::new();
            let checked = glib::future_with_timeout(Duration::from_secs(30), async {
                verify_saved_root(space, &root).await?;
                marks::verify(
                    &marks::Target {
                        root: root.clone(),
                        location: target.clone(),
                        kind: RemoteEntryKind::File,
                    },
                    &cancel,
                )
                .await?;
                verify_saved_root(space, &root).await
            })
            .await;
            let Some(session) = weak
                .upgrade()
                .filter(|session| session.epoch.get() == epoch && matches(session, &root, &target))
            else {
                return;
            };
            match checked {
                Ok(Ok(())) => session.open_selected(),
                Ok(Err(error)) => session.status.set_text(&error),
                Err(_) => {
                    cancel.cancel();
                    session.status.set_text("核对远程文件超时。");
                }
            }
        });
        true
    }

    pub(super) fn stop(&self) {
        if let Some(session) = self.session.borrow().as_ref() {
            session.stop();
        }
    }

    pub(super) fn refresh(&self) {
        if let Some(session) = self.session.borrow().clone() {
            session.load_saved(session.root.borrow().as_ref().map(RemoteLocation::uri));
            let current = session.current.borrow().clone();
            if let Some(current) = current {
                session.load(current, false);
            }
        }
    }
}

impl Drop for Embedded {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(super) fn button() -> gtk::Button {
    let button = gtk::Button::with_label("远程资料…");
    button.set_widget_name("jwm-knowledge-remote-sources");
    button.set_tooltip_text(Some("通过 SSH / SFTP 浏览远程目录和预览资料"));
    button
}

pub(super) fn connect(view: &Rc<View>, button: &gtk::Button) {
    let view = Rc::downgrade(view);
    button.connect_clicked(move |_| {
        if let Some(view) = view.upgrade() {
            let _ = present(&view);
        }
    });
}

struct Session {
    window: glib::WeakRef<gtk::Window>,
    space: SpaceId,
    parent: glib::WeakRef<gtk::ApplicationWindow>,
    view: Weak<View>,
    page_widget: gtk::Box,
    connection_bar: gtk::Box,
    source_bar: gtk::Box,
    navigation_bar: gtk::Box,
    file_column: gtk::Box,
    address: gtk::Entry,
    ssh_command: gtk::Button,
    ssh_profiles: RefCell<std::collections::HashMap<String, Profile>>,
    saved_epoch: Cell<u64>,
    saved: gtk::ComboBoxText,
    remove: gtk::Button,
    location: gtk::Label,
    connect: gtk::Button,
    up: gtk::Button,
    refresh: gtk::Button,
    cancel: gtk::Button,
    open_directory: gtk::Button,
    open_file: gtk::Button,
    filter: gtk::Entry,
    browser_controls: browser_controls::Controls,
    search: gtk::Button,
    tracked: gtk::ToggleButton,
    git: RefCell<tracked::Classifier>,
    list: gtk::ListBox,
    status: gtk::Label,
    title: gtk::Label,
    preview: gtk::Stack,
    document: reports::Pane,
    image: Rc<super::source_browser::preview::image_tools::Pane>,
    media: Rc<media::Pane>,
    pdf: Rc<pdf::Pane>,
    web: Rc<web::Pane>,
    marks: Rc<marks::Pane>,
    batch: Rc<marks::Batch>,
    previous: gtk::Button,
    next: gtk::Button,
    page: gtk::Label,
    offset: Cell<usize>,
    root: RefCell<Option<RemoteLocation>>,
    current: RefCell<Option<RemoteLocation>>,
    selected: RefCell<Option<RemoteEntry>>,
    entries: RefCell<Vec<RemoteEntry>>,
    visible: RefCell<Vec<usize>>,
    rendering: Cell<bool>,
    epoch: Cell<u64>,
    pending: RefCell<Option<gio::Cancellable>>,
    saved_scope: Cell<bool>,
    directory_cache: RefCell<browser_controls::Cache>,
    stale_listing: Cell<bool>,
    stale_tracked: RefCell<std::collections::BTreeSet<std::ffi::OsString>>,
    stale_git_partial: Cell<bool>,
    listing_error: RefCell<Option<String>>,
}

pub(super) fn reveal_recent(view: &Rc<View>, root: RemoteLocation, target: RemoteLocation) {
    if within(&root, &target) {
        view.unified_sources.reveal_remote(view, root, target);
    }
}

fn present(view: &Rc<View>) -> Option<Rc<Session>> {
    let Some(space) = view.current().and_then(|state| state.space) else {
        view.status.set_text("请先创建并选择一个知识空间。");
        return None;
    };
    let parent = view
        .reader
        .root()
        .and_downcast::<gtk::ApplicationWindow>()?;
    let window = gtk::Window::builder()
        .title("JWM Files · 远程知识资料")
        .default_width(1060)
        .default_height(720)
        .build();
    jwm_content_ui::forms::bind_transient_window(&window, &parent);
    window.set_application(parent.application().as_ref());
    window.set_widget_name("jwm-knowledge-remote-window");
    crate::browser_chrome::style(&window);
    let session = create_session(Rc::downgrade(view), &parent, space, window.upcast_ref());
    window.set_child(Some(&session.page_widget));
    let shutdown = session.clone();
    window.connect_unrealize(move |_| shutdown.stop());
    window.present();
    Some(session)
}

fn create_session(
    view: Weak<View>,
    parent: &gtk::ApplicationWindow,
    space: SpaceId,
    owner: &gtk::Window,
) -> Rc<Session> {
    let page = gtk::Box::new(gtk::Orientation::Vertical, 8);
    page.set_vexpand(true);
    page.set_margin_top(12);
    page.set_margin_bottom(12);
    page.set_margin_start(12);
    page.set_margin_end(12);
    let address = gtk::Entry::builder()
        .placeholder_text("sftp://user@host:22/absolute/path")
        .hexpand(true)
        .build();
    address.set_widget_name("jwm-knowledge-remote-address");
    let connect = gtk::Button::with_label("连接目录");
    connect.set_widget_name("jwm-knowledge-remote-connect");
    let connection = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    connection.append(&address);
    connection.append(&connect);
    let ssh_command = command_profile::button();
    connection.append(&ssh_command);
    page.append(&connection);
    let saved = gtk::ComboBoxText::new();
    saved.set_widget_name("jwm-knowledge-remote-saved");
    saved.set_hexpand(true);
    crate::browser_chrome::accessible_text(&saved, "已保存的远程来源", None);
    let remove = gtk::Button::with_label("移除已保存来源");
    remove.set_widget_name("jwm-knowledge-remote-remove");
    remove.set_sensitive(false);
    let sources = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    sources.append(&saved);
    sources.append(&remove);
    page.append(&sources);
    let location = gtk::Label::builder()
        .xalign(0.0)
        .selectable(true)
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .build();
    location.set_widget_name("jwm-knowledge-remote-location");
    let up = gtk::Button::from_icon_name("go-up-symbolic");
    up.set_widget_name("jwm-knowledge-remote-up");
    up.set_tooltip_text(Some("返回上级目录"));
    up.set_sensitive(false);
    let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
    refresh.set_widget_name("jwm-knowledge-remote-refresh");
    refresh.set_tooltip_text(Some("重新读取当前目录"));
    refresh.set_sensitive(false);
    let cancel = gtk::Button::with_label("取消读取");
    cancel.set_sensitive(false);
    cancel.set_valign(gtk::Align::Center);
    let navigation = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    navigation.append(&up);
    navigation.append(&refresh);
    navigation.append(&location);
    location.set_hexpand(true);
    page.append(&navigation);
    let filter = gtk::Entry::builder()
        .placeholder_text("筛选当前目录文件名…")
        .build();
    let search = gtk::Button::with_label("远程全库检索…");
    search.set_widget_name("jwm-knowledge-remote-search");
    filter.set_widget_name("jwm-knowledge-remote-filter");
    let list = gtk::ListBox::new();
    list.set_widget_name("jwm-knowledge-remote-files");
    list.set_activate_on_single_click(false);
    let left = gtk::Box::new(gtk::Orientation::Vertical, 6);
    left.append(&search);
    let tracked = gtk::ToggleButton::with_label("查看 Git 跟踪文件");
    tracked.set_widget_name("jwm-knowledge-remote-tracked-toggle");
    left.append(&tracked);
    left.append(&filter);
    let browser_controls = browser_controls::Controls::new();
    left.append(browser_controls.widget());
    let batch = marks::Batch::new();
    batch.set_space(Some(space));
    left.append(batch.widget());
    left.append(&super::scroll(&list));
    let previous = gtk::Button::with_label("上一页");
    let next = gtk::Button::with_label("下一页");
    let page_number = gtk::Label::builder().hexpand(true).build();
    let pagination = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    pagination.append(&previous);
    pagination.append(&page_number);
    pagination.append(&next);
    left.append(&pagination);
    let title = gtk::Label::builder()
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .selectable(true)
        .build();
    title.set_widget_name("jwm-knowledge-remote-preview-title");
    let text = gtk::TextView::builder()
        .editable(false)
        .cursor_visible(false)
        .left_margin(10)
        .right_margin(10)
        .top_margin(8)
        .bottom_margin(8)
        .build();
    text.set_widget_name("jwm-knowledge-remote-preview-text");
    let document = reports::Pane::new(&text);
    let image = super::source_browser::preview::image_tools::Pane::new();
    let preview = gtk::Stack::builder()
        .vexpand(true)
        .hhomogeneous(false)
        .vhomogeneous(false)
        .build();
    preview.add_named(document.widget(), Some("text"));
    preview.add_named(image.widget(), Some("image"));
    let media = media::Pane::new();
    preview.add_named(media.widget(), Some("media"));
    let pdf = pdf::Pane::new();
    preview.add_named(pdf.widget(), Some("pdf"));
    let web = web::Pane::new(&preview);
    preview.add_named(web.widget(), Some("interactive"));
    let open_directory = gtk::Button::with_label("在 Files 中打开目录");
    open_directory.set_sensitive(false);
    open_directory.set_widget_name("jwm-knowledge-remote-open-directory");
    let open_file = gtk::Button::with_label("用系统应用打开所选文件…");
    open_file.set_sensitive(false);
    open_file.set_widget_name("jwm-knowledge-remote-open-file");
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    actions.append(&open_directory);
    actions.append(&open_file);
    let right = gtk::Box::new(gtk::Orientation::Vertical, 8);
    right.append(&title);
    right.append(web.button());
    right.append(&preview);
    let marks = marks::Pane::new();
    right.append(marks.widget());
    right.append(&actions);
    let split = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .start_child(&left)
        .end_child(&right)
        .position(330)
        .shrink_start_child(false)
        .shrink_end_child(false)
        .vexpand(true)
        .build();
    page.append(&split);
    let status = gtk::Label::builder()
        .accessible_role(gtk::AccessibleRole::Status)
        .xalign(0.0)
        .hexpand(true)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .label("输入远程根目录地址后连接。认证由桌面 SSH / SFTP 服务处理。")
        .build();
    status.set_widget_name("jwm-knowledge-remote-status");
    // The embedded result hides directory navigation, but still reads files.
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    footer.append(&status);
    footer.append(&cancel);
    page.append(&footer);
    let session = Rc::new(Session {
        window: owner.downgrade(),
        space,
        parent: parent.downgrade(),
        view,
        page_widget: page,
        connection_bar: connection,
        source_bar: sources,
        navigation_bar: navigation,
        file_column: left,
        address,
        ssh_command,
        ssh_profiles: RefCell::default(),
        saved_epoch: Cell::default(),
        saved,
        remove,
        location,
        connect,
        up,
        refresh,
        cancel,
        open_directory,
        open_file,
        filter,
        browser_controls,
        search,
        tracked,
        git: RefCell::default(),
        list,
        status,
        title,
        preview,
        document,
        image,
        media,
        pdf,
        web,
        marks,
        batch,
        previous,
        next,
        page: page_number,
        offset: Cell::default(),
        root: RefCell::default(),
        current: RefCell::default(),
        selected: RefCell::default(),
        entries: RefCell::default(),
        visible: RefCell::default(),
        rendering: Cell::default(),
        epoch: Cell::default(),
        pending: RefCell::default(),
        saved_scope: Cell::new(false),
        directory_cache: RefCell::default(),
        stale_listing: Cell::default(),
        stale_tracked: RefCell::default(),
        stale_git_partial: Cell::default(),
        listing_error: RefCell::default(),
    });
    session.bind();
    session.load_saved(None);
    let weak = Rc::downgrade(&session);
    session.page_widget.connect_unmap(move |_| {
        if let Some(session) = weak.upgrade() {
            session.stop();
        }
    });
    session
}

impl Session {
    fn show_embedded_navigation(&self) {
        self.set_browser_visible(true);
        self.connection_bar.set_visible(false);
        self.source_bar.set_visible(false);
    }

    fn set_browser_visible(&self, visible: bool) {
        self.connection_bar.set_visible(visible);
        self.source_bar.set_visible(visible);
        self.navigation_bar.set_visible(visible);
        self.file_column.set_visible(visible);
        self.open_directory.set_visible(visible);
    }

    fn open_saved_root(self: &Rc<Self>, root: RemoteLocation) {
        self.open_saved_directory(root.clone(), root);
    }

    fn open_saved_directory(self: &Rc<Self>, root: RemoteLocation, target: RemoteLocation) {
        if !within(&root, &target) {
            return;
        }
        self.stop();
        self.saved_scope.set(true);
        self.root.replace(Some(root.clone()));
        self.address.set_text(&root.uri());
        self.load(target, false);
    }

    fn preview_result(
        self: &Rc<Self>,
        root: RemoteLocation,
        target: RemoteLocation,
        remember: bool,
        passage: Option<super::content_passage::Match>,
    ) {
        self.stop();
        self.clear_listing();
        self.saved_scope.set(true);
        let Some(parent) = self.parent.upgrade() else {
            return;
        };
        let Some(directory) = target
            .parent()
            .filter(|directory| within(&root, &target) && within(&root, directory))
        else {
            self.preview_error("远程文件不在当前来源中。");
            return;
        };
        let Some(name) = target.path().file_name().map(|name| name.to_os_string()) else {
            self.preview_error("远程文件地址无效。");
            return;
        };
        self.title
            .set_text(&jwm_file_core::display_native_name(&name));
        self.status.set_text("正在核对远程资料…");
        let cancel = self.begin_read("正在读取预览…");
        let epoch = self.epoch.get();
        let space = self.space;
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = glib::future_with_timeout(Duration::from_secs(30), async {
                verify_saved_root(space, &root).await?;
                let entries = remote_ssh::list(&directory.uri(), &parent, &cancel).await?;
                verify_route(&directory, &cancel).await?;
                let entry = entries
                    .into_iter()
                    .find(|entry| entry.name == name && entry.kind == RemoteEntryKind::File)
                    .ok_or_else(|| "此远程资料已移除或不再是普通文件。".to_owned())?;
                verify_saved_root(space, &root).await?;
                Ok::<_, String>(entry)
            })
            .await;
            let Some(session) = weak
                .upgrade()
                .filter(|session| session.epoch.get() == epoch && !cancel.is_cancelled())
            else {
                return;
            };
            session.finish_read();
            match result {
                Ok(Ok(entry)) => {
                    session.root.replace(Some(root));
                    session.current.replace(Some(directory));
                    session.entries.replace(vec![entry]);
                    session.visible.replace(vec![0]);
                    session.select_passage(0, passage);
                    if remember {
                        session.remember_recent(0);
                    }
                }
                Ok(Err(error)) => session.preview_error(&format!("无法打开远程资料。{error}")),
                Err(_) => {
                    cancel.cancel();
                    session.preview_error("读取远程资料超时。可重新选择后再试。");
                }
            }
        });
    }

    fn bind(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.browser_controls.path.connect_activate(move |entry| {
            let Some(session) = weak.upgrade() else {
                return;
            };
            let (Some(root), Some(current)) = (
                session.root.borrow().clone(),
                session.current.borrow().clone(),
            ) else {
                return;
            };
            match browser_controls::resolve(&current, &root, &entry.text()) {
                Ok(target) => session.load(target, false),
                Err(error) => session.status.set_text(error),
            }
        });
        for control in [
            &self.browser_controls.kind,
            &self.browser_controls.order,
            &self.browser_controls.age,
        ] {
            let weak = Rc::downgrade(self);
            control.connect_changed(move |_| {
                if let Some(session) = weak.upgrade().filter(|session| !session.rendering.get()) {
                    let name = session
                        .selected
                        .borrow()
                        .as_ref()
                        .map(|entry| entry.name.clone());
                    session.offset.set(0);
                    session.render_select(name.as_deref());
                }
            });
        }
        for marker in [false, true] {
            let weak = Rc::downgrade(self);
            let changed = move |_: &[jwm_knowledge::store::RemoteMark]| {
                if let Some(session) = weak.upgrade() {
                    let name = session
                        .selected
                        .borrow()
                        .as_ref()
                        .map(|entry| entry.name.clone());
                    session.render_select(name.as_deref());
                    if let Some(view) = session.view.upgrade() {
                        view.unified_sources.marks_changed(Some(session.space));
                    }
                }
            };
            if marker {
                self.batch.connect_changed(changed);
            } else {
                self.marks.connect_changed(changed);
            }
        }
        let weak = Rc::downgrade(self);
        self.saved.connect_changed(move |saved| {
            if let Some(session) = weak.upgrade().filter(|session| !session.rendering.get()) {
                let uri = saved.active_id();
                session.remove.set_sensitive(uri.is_some());
                if let Some(Ok(root)) = uri.as_deref().map(parse_root) {
                    session.open_saved_root(root);
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.remove.connect_clicked(move |_| {
            if let Some(session) = weak.upgrade()
                && let Some(uri) = session.saved.active_id()
            {
                let space = session.space;
                let weak = Rc::downgrade(&session);
                glib::spawn_future_local(async move {
                    let removed = uri.clone();
                    let result = gio::spawn_blocking(move || {
                        Store::from_environment()?.remove_remote_source(space, &uri)?;
                        let _ = profile_route::forget_if_removed(&uri);
                        Ok::<_, jwm_knowledge::store::StoreError>(())
                    })
                    .await;
                    if let Some(session) = weak.upgrade() {
                        match result {
                            Ok(Ok(())) => {
                                if session
                                    .root
                                    .borrow()
                                    .as_ref()
                                    .is_some_and(|root| root.uri() == removed)
                                {
                                    session.stop();
                                    session.clear_listing();
                                    session.preview_error("此远程来源已从当前空间移除。");
                                }
                                session.load_saved(None);
                                if let Some(view) = session.view.upgrade() {
                                    view.remote_sources_changed(space);
                                }
                            }
                            Ok(Err(error)) => session
                                .status
                                .set_text(&format!("无法移除远程来源。{error}")),
                            Err(_) => session.status.set_text("无法移除远程来源。"),
                        }
                    }
                });
            }
        });
        let weak = Rc::downgrade(self);
        self.connect.connect_clicked(move |_| {
            if let Some(session) = weak.upgrade() {
                session.submit();
            }
        });
        let weak = Rc::downgrade(self);
        self.ssh_command.connect_clicked(move |_| {
            if let Some(session) = weak.upgrade() {
                command_profile::present(&session);
            }
        });
        let weak = Rc::downgrade(self);
        self.address.connect_activate(move |_| {
            if let Some(session) = weak.upgrade() {
                session.submit();
            }
        });
        let weak = Rc::downgrade(self);
        self.up.connect_clicked(move |_| {
            if let Some(session) = weak.upgrade() {
                let current = session.current.borrow().clone();
                let root = session.root.borrow().clone();
                if let (Some(current), Some(root)) = (current, root)
                    && let Some(parent) = current.parent().filter(|parent| within(&root, parent))
                {
                    session.load(parent, false);
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.refresh.connect_clicked(move |_| {
            if let Some(session) = weak.upgrade() {
                let current = session.current.borrow().clone();
                if let Some(current) = current {
                    session.load(current, false);
                }
            }
        });
        let weak = Rc::downgrade(self);
        self.cancel.connect_clicked(move |_| {
            if let Some(session) = weak.upgrade() {
                session.stop();
                session.preview_error("已取消读取。可重新连接或刷新目录。");
            }
        });
        let weak = Rc::downgrade(self);
        self.search.connect_clicked(move |_| {
            if let Some(session) = weak.upgrade() {
                search::present(&session);
            }
        });
        let weak = Rc::downgrade(self);
        self.tracked.connect_toggled(move |_| {
            if let Some(session) = weak.upgrade().filter(|session| !session.rendering.get()) {
                session.offset.set(0);
                session.render();
            }
        });
        let weak = Rc::downgrade(self);
        self.filter.connect_changed(move |_| {
            if let Some(session) = weak.upgrade().filter(|session| !session.rendering.get()) {
                session.offset.set(0);
                session.render();
            }
        });
        let weak = Rc::downgrade(self);
        connect_single_selection(&self.list, move |index| {
            let Some(session) = weak.upgrade().filter(|session| !session.rendering.get()) else {
                return;
            };
            if let Some(index) = index {
                session.select(index);
                session.remember_recent(index);
            } else if session.selected.borrow().is_some() {
                session.clear_selection();
                session.stop();
                session.title.set_text("");
                session.preview_message("选择一个文件以预览内容。");
                session.status.set_text("未选择远程资料。");
            }
        });
        let weak = Rc::downgrade(self);
        self.list.connect_row_activated(move |list, row| {
            if let Some(session) = weak.upgrade()
                && let Some(index) = current_row_index(list, row)
                && let Some(entry) = session.entry(index)
                && entry.kind == RemoteEntryKind::Directory
                && let Some(current) = session
                    .current
                    .borrow()
                    .as_ref()
                    .and_then(|current| current.child(&entry.name))
            {
                session.load(current, false);
            }
        });
        for (button, back) in [(&self.previous, true), (&self.next, false)] {
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(session) = weak.upgrade() {
                    session.offset.set(if back {
                        session.offset.get().saturating_sub(PAGE_SIZE)
                    } else {
                        session.offset.get() + PAGE_SIZE
                    });
                    session.render();
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.open_directory.connect_clicked(move |_| {
            if let Some(session) = weak.upgrade() {
                session.open_in_files();
            }
        });
        let weak = Rc::downgrade(self);
        self.open_file.connect_clicked(move |_| {
            if let Some(session) = weak.upgrade() {
                session.open_selected();
            }
        });
    }

    fn load_saved(self: &Rc<Self>, selected: Option<String>) {
        let space = self.space;
        let epoch = self.saved_epoch.get().wrapping_add(1);
        self.saved_epoch.set(epoch);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let store = Store::from_environment()?;
                Ok::<_, jwm_knowledge::store::StoreError>((
                    store.remote_sources(space)?,
                    store.ssh_profiles(space)?,
                ))
            })
            .await;
            let Some(session) = weak
                .upgrade()
                .filter(|session| session.saved_epoch.get() == epoch)
            else {
                return;
            };
            match result {
                Ok(Ok((roots, profiles))) => {
                    for (_, profile) in &profiles {
                        profile_route::remember_label(profile);
                    }
                    session.ssh_profiles.replace(profiles.into_iter().collect());
                    session.directory_cache.borrow_mut().retain_roots(&roots);
                    let attached = session
                        .root
                        .borrow()
                        .as_ref()
                        .is_none_or(|root| roots.contains(&root.uri()));
                    if session.saved_scope.get() && !attached {
                        session.stop();
                        session.clear_listing();
                        session.preview_error("此远程来源已从当前空间移除。");
                    }
                    session.rendering.set(true);
                    session.saved.remove_all();
                    for root in &roots {
                        let profiles = session.ssh_profiles.borrow();
                        let label = profiles
                            .get(root)
                            .map_or_else(|| root.clone(), Profile::display);
                        session.saved.append(Some(root), &label);
                    }
                    session.saved.set_active_id(
                        selected
                            .as_deref()
                            .filter(|uri| roots.iter().any(|root| root == uri)),
                    );
                    session
                        .remove
                        .set_sensitive(session.saved.active_id().is_some());
                    session.rendering.set(false);
                }
                Ok(Err(error)) => session
                    .status
                    .set_text(&format!("无法读取已保存来源。{error}")),
                Err(_) => session.status.set_text("无法读取已保存来源。"),
            }
        });
    }

    fn save_root(self: &Rc<Self>, uri: String) {
        let space = self.space;
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let selected = uri.clone();
            let result = gio::spawn_blocking(move || {
                Store::from_environment()?.add_remote_source(space, &uri)
            })
            .await;
            if let Some(session) = weak.upgrade() {
                match result {
                    Ok(Ok(())) => {
                        session.load_saved(Some(selected));
                        if let Some(view) = session.view.upgrade() {
                            view.remote_sources_changed(space);
                        }
                    }
                    Ok(Err(error)) => session
                        .status
                        .set_text(&format!("远程目录已连接，无法保存来源。{error}")),
                    Err(_) => session.status.set_text("远程目录已连接，无法保存来源。"),
                }
            }
        });
    }

    fn clear_selection(&self) {
        self.selected.take();
        self.open_file.set_sensitive(false);
    }

    fn clear_listing(&self) {
        self.clear_selection();
        self.stale_listing.set(false);
        self.listing_error.take();
        self.stale_tracked.borrow_mut().clear();
        self.stale_git_partial.set(false);
        self.root.take();
        self.current.take();
        self.entries.borrow_mut().clear();
        self.visible.borrow_mut().clear();
        clear_rows(&self.list);
        self.offset.set(0);
        self.previous.set_sensitive(false);
        self.next.set_sensitive(false);
        self.page.set_text("");
        self.title.set_text("");
        self.location.set_text("");
        self.refresh.set_sensitive(false);
        self.up.set_sensitive(false);
        self.open_directory.set_sensitive(false);
        self.batch.widget().set_sensitive(false);
    }

    fn preview_message(&self, message: &str) {
        self.document.show_message(message);
        self.preview.set_visible_child_name("text");
    }

    fn preview_error(&self, message: &str) {
        self.preview_message(message);
        self.status.set_text(message);
    }

    fn begin_read(&self, message: &str) -> gio::Cancellable {
        let cancel = gio::Cancellable::new();
        self.pending.replace(Some(cancel.clone()));
        jwm_content_ui::accessibility::set_busy(&self.preview, true);
        self.preview_message(message);
        self.cancel.set_sensitive(true);
        cancel
    }

    fn finish_read(&self) -> Option<gio::Cancellable> {
        let cancel = self.pending.take()?;
        self.cancel.set_sensitive(false);
        jwm_content_ui::accessibility::set_busy(&self.preview, false);
        Some(cancel)
    }

    fn stop(&self) {
        self.epoch.set(self.epoch.get().wrapping_add(1));
        if let Some(cancel) = self.finish_read() {
            cancel.cancel();
            self.preview_message("");
        }
        self.image.clear();
        self.marks.clear();
        self.media.clear();
        self.pdf.clear();
        self.web.set_source(None);
    }

    fn submit(self: &Rc<Self>) {
        match parse_root(self.address.text().trim()) {
            Ok(root) if profile_route::alias(&root).is_some() => self.open_saved_root(root),
            Ok(root) => {
                self.saved_scope.set(false);
                self.load(root, true);
            }
            Err(error) => self.status.set_text(error),
        }
    }

    fn load(self: &Rc<Self>, target: RemoteLocation, new_root: bool) {
        self.load_target(target, new_root, None);
    }

    fn reveal_search_hit(self: &Rc<Self>, root: RemoteLocation, target: RemoteLocation) {
        let RemoteLocation::Sftp { path, .. } = &target else {
            return;
        };
        let Some((parent, name)) = target
            .parent()
            .zip(path.file_name().map(|name| name.to_os_string()))
        else {
            return;
        };
        if within(&root, &parent) {
            self.saved_scope.set(true);
            self.load_target(parent, false, Some((root, name)));
        }
    }

    fn load_target(
        self: &Rc<Self>,
        target: RemoteLocation,
        new_root: bool,
        reveal: Option<(RemoteLocation, std::ffi::OsString)>,
    ) {
        let current_root = self.root.borrow().clone();
        let requested_root = reveal
            .as_ref()
            .map(|(root, _)| root.clone())
            .or(current_root.clone());
        if !new_root
            && !requested_root
                .as_ref()
                .is_some_and(|root| within(root, &target))
        {
            return;
        }
        let Some(parent) = self.parent.upgrade() else {
            return;
        };
        self.stop();
        self.clear_selection();
        self.stale_listing.set(true);
        self.listing_error.take();
        self.batch.widget().set_sensitive(false);
        self.open_directory.set_sensitive(false);
        if self.current.borrow().as_ref() != Some(&target) {
            clear_rows(&self.list);
            self.entries.borrow_mut().clear();
            self.visible.borrow_mut().clear();
        } else {
            let tracked = self
                .entries
                .borrow()
                .iter()
                .filter(|entry| {
                    target
                        .child(&entry.name)
                        .is_some_and(|file| self.git.borrow().contains(&file))
                })
                .map(|entry| entry.name.clone())
                .collect();
            self.stale_tracked.replace(tracked);
            self.stale_git_partial.set(self.git.borrow().partial);
        }
        self.title.set_text("");
        self.status.set_text("正在连接并读取远程目录…");
        let epoch = self.epoch.get();
        let cancel = self.begin_read("正在读取远程目录…");
        let weak = Rc::downgrade(self);
        let space = self.space;
        let saved_scope = self.saved_scope.get();
        glib::spawn_future_local(async move {
            let result = glib::future_with_timeout(Duration::from_secs(30), async {
                if saved_scope && let Some(root) = requested_root.as_ref() {
                    verify_saved_root(space, root).await?;
                }
                let entries = remote_ssh::list(&target.uri(), &parent, &cancel).await?;
                verify_route(&target, &cancel).await?;
                let scope = if new_root {
                    target.clone()
                } else {
                    requested_root.clone().unwrap_or(target.clone())
                };
                let mut git = tracked::Classifier::new(&scope, &cancel).await;
                if entries.iter().any(|entry| entry.name == ".git") {
                    git.inspect(&target, &cancel).await;
                }
                if saved_scope && let Some(root) = requested_root.as_ref() {
                    verify_saved_root(space, root).await?;
                }
                Ok::<_, String>((entries, git))
            })
            .await;
            let result = match result {
                Ok(result) => result,
                Err(_) => {
                    cancel.cancel();
                    Err("连接远程目录超时，请检查 SSH 连接后重试。".into())
                }
            };
            let Some(session) = weak
                .upgrade()
                .filter(|session| session.epoch.get() == epoch)
            else {
                return;
            };
            session.finish_read();
            match result {
                Ok((mut entries, git)) => {
                    session.git.replace(git);
                    entries.retain(|entry| {
                        entry.name != ".git"
                            && matches!(
                                entry.kind,
                                RemoteEntryKind::Directory | RemoteEntryKind::File
                            )
                    });
                    session.stale_listing.set(false);
                    session.listing_error.take();
                    session.batch.widget().set_sensitive(true);
                    if new_root {
                        session.root.replace(Some(target.clone()));
                        session.address.set_text(&target.uri());
                        session.filter.set_text("");
                        session.save_root(target.uri());
                    }
                    let revealed_name = reveal.as_ref().map(|(root, name)| {
                        session.root.replace(Some(root.clone()));
                        session.address.set_text(&root.uri());
                        session.rendering.set(true);
                        session.filter.set_text("");
                        session.rendering.set(false);
                        let tracked = target
                            .child(name)
                            .is_some_and(|file| session.git.borrow().contains(&file));
                        session.rendering.set(true);
                        session.tracked.set_active(tracked);
                        session.rendering.set(false);
                        name.as_os_str()
                    });
                    session.current.replace(Some(target.clone()));
                    if let Some(root) = session.root.borrow().clone() {
                        let tracked = entries
                            .iter()
                            .filter(|entry| {
                                target
                                    .child(&entry.name)
                                    .is_some_and(|file| session.git.borrow().contains(&file))
                            })
                            .map(|entry| entry.name.clone())
                            .collect();
                        session
                            .directory_cache
                            .borrow_mut()
                            .insert(browser_controls::Listing {
                                root,
                                directory: target.clone(),
                                entries: entries.clone(),
                                tracked,
                                git_partial: session.git.borrow().partial,
                                partial: false,
                            });
                    }
                    session.entries.replace(entries);
                    session.offset.set(0);
                    session.location.set_text(&target.uri());
                    session.location.set_tooltip_text(Some(&target.uri()));
                    session.browser_controls.location(&target);
                    session.refresh.set_sensitive(true);
                    session.open_directory.set_sensitive(true);
                    session.up.set_sensitive(
                        session
                            .root
                            .borrow()
                            .as_ref()
                            .is_some_and(|root| root != &target),
                    );
                    session.render_select(revealed_name);
                }
                Err(error) => {
                    if let Some(root) = requested_root.or_else(|| session.root.borrow().clone()) {
                        session.restore_cached_directory(root, target, error);
                    } else {
                        session.preview_error(&format!("无法读取远程目录。{error}"));
                    }
                }
            }
        });
    }

    fn restore_cached_directory(
        self: &Rc<Self>,
        root: RemoteLocation,
        target: RemoteLocation,
        error: String,
    ) {
        let cached = self
            .directory_cache
            .borrow()
            .get(&root, &target)
            .or_else(|| {
                self.current
                    .borrow()
                    .as_ref()
                    .filter(|current| within(&root, current))
                    .and_then(|current| self.directory_cache.borrow().get(&root, current))
            });
        let Some(cached) = cached else {
            self.entries.borrow_mut().clear();
            self.visible.borrow_mut().clear();
            clear_rows(&self.list);
            self.status.set_text(&format!("无法读取远程目录。{error}"));
            self.preview_message("当前目录未读取成功。");
            return;
        };
        let epoch = self.epoch.get();
        let space = self.space;
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let authorized = verify_saved_root(space, &root).await;
            let Some(session) = weak
                .upgrade()
                .filter(|session| session.epoch.get() == epoch)
            else {
                return;
            };
            if let Err(reason) = authorized {
                session.entries.borrow_mut().clear();
                session.visible.borrow_mut().clear();
                clear_rows(&session.list);
                session.preview_error(&reason);
                return;
            }
            session.stop();
            session.root.replace(Some(cached.root));
            session.current.replace(Some(cached.directory.clone()));
            session.entries.replace(cached.entries);
            session.stale_tracked.replace(cached.tracked);
            session.stale_git_partial.set(cached.git_partial);
            session.stale_listing.set(true);
            session.listing_error.replace(Some(format!(
                "{}读取 {} 失败。{error}",
                if cached.partial {
                    "缓存保留前 20000 项。"
                } else {
                    ""
                },
                target.uri()
            )));
            session
                .location
                .set_text(&format!("{} · 缓存目录", cached.directory.uri()));
            session.browser_controls.location(&cached.directory);
            session.title.set_text("");
            session.preview_message("目录来自上次成功读取。恢复连接并刷新后可预览文件。");
            session.refresh.set_sensitive(true);
            session.render_select(None);
        });
    }

    fn render(self: &Rc<Self>) {
        self.render_select(None);
    }

    fn render_select(self: &Rc<Self>, target: Option<&std::ffi::OsStr>) {
        self.rendering.set(true);
        clear_rows(&self.list);
        self.clear_selection();
        let needle = self.filter.text().trim().to_lowercase();
        let entries = self.entries.borrow();
        let now = std::time::SystemTime::now();
        let mut matches: Vec<_> = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                let tracked = if self.stale_listing.get() {
                    self.stale_tracked.borrow().contains(&entry.name)
                } else {
                    self.current
                        .borrow()
                        .as_ref()
                        .and_then(|dir| dir.child(&entry.name))
                        .is_some_and(|file| self.git.borrow().contains(&file))
                };
                let allowed = if entry.kind == RemoteEntryKind::Directory {
                    !entry.name.as_encoded_bytes().starts_with(b".") || self.tracked.is_active()
                } else {
                    tracked == self.tracked.is_active()
                        && (!entry.name.as_encoded_bytes().starts_with(b".") || tracked)
                };
                allowed
                    && self.browser_controls.matches(entry, now)
                    && entry
                        .name
                        .to_string_lossy()
                        .to_lowercase()
                        .contains(&needle)
            })
            .map(|(index, _)| index)
            .collect();
        self.browser_controls.sort(&entries, &mut matches);
        let target = target.and_then(|name| {
            matches
                .iter()
                .position(|&index| entries[index].name == name)
        });
        if let Some(target) = target {
            self.offset.set(target / PAGE_SIZE * PAGE_SIZE);
        }
        let offset = self
            .offset
            .get()
            .min(matches.len().saturating_sub(1) / PAGE_SIZE * PAGE_SIZE);
        self.offset.set(offset);
        let end = (offset + PAGE_SIZE).min(matches.len());
        self.visible.replace(matches[offset..end].to_vec());
        let root = self.root.borrow().clone();
        let current = self.current.borrow().clone();
        let mark_target = |entry: &RemoteEntry| {
            root.clone()
                .zip(
                    current
                        .as_ref()
                        .and_then(|current| current.child(&entry.name)),
                )
                .map(|(root, location)| marks::Target {
                    root,
                    location,
                    kind: entry.kind,
                })
        };
        self.batch.set_page(
            matches[offset..end]
                .iter()
                .filter_map(|&index| mark_target(&entries[index]))
                .collect(),
        );
        for &index in &matches[offset..end] {
            let entry = &entries[index];
            let name = jwm_file_core::display_native_name(&entry.name);
            let title = gtk::Label::builder()
                .label(if entry.kind == RemoteEntryKind::Directory {
                    format!("▸ {name}")
                } else {
                    name
                })
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::Middle)
                .build();
            let body = gtk::Box::new(gtk::Orientation::Vertical, 3);
            body.set_margin_top(6);
            body.set_margin_bottom(6);
            body.set_margin_start(8);
            body.set_margin_end(8);
            body.append(&title);
            if let Some(size) = entry.size {
                let size = gtk::Label::builder()
                    .label(format!("{} KiB", size.div_ceil(1024)))
                    .xalign(0.0)
                    .build();
                size.add_css_class("dim-label");
                body.append(&size);
            }
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            if let Some(target) = mark_target(entry) {
                row.append(&self.batch.check(target));
            }
            body.set_hexpand(true);
            row.append(&body);
            self.list
                .append(&gtk::ListBoxRow::builder().child(&row).build());
        }
        self.previous.set_sensitive(offset > 0);
        self.next.set_sensitive(end < matches.len());
        self.page.set_text(&format!(
            "{} / {}",
            offset / PAGE_SIZE + 1,
            matches.len().div_ceil(PAGE_SIZE).max(1)
        ));
        self.status.set_text(&format!(
            "{} 项 · {}{} · {}",
            matches.len(),
            if self.tracked.is_active() {
                "Git 跟踪文件"
            } else {
                "资料产物"
            },
            if if self.stale_listing.get() {
                self.stale_git_partial.get()
            } else {
                self.git.borrow().partial
            } {
                " · Git 分类不完整"
            } else {
                ""
            },
            if self.stale_listing.get() {
                format!(
                    "缓存目录未验证，恢复连接后可预览。{}",
                    self.listing_error
                        .borrow()
                        .as_deref()
                        .unwrap_or("正在重新读取目录。")
                )
            } else {
                "当前目录直接项目 · 双击文件夹进入，单击文件预览".into()
            }
        ));
        drop(entries);
        self.rendering.set(false);
        if self.stale_listing.get() {
            self.batch.widget().set_sensitive(false);
            return;
        }
        if let Some(row) = self
            .list
            .row_at_index(target.map_or(0, |target| (target - offset) as i32))
        {
            self.rendering.set(true);
            self.list.select_row(Some(&row));
            self.rendering.set(false);
            self.select(row.index());
            if target.is_some() {
                self.remember_recent(row.index());
            }
        } else {
            self.stop();
            self.title.set_text("");
            self.preview_message("当前目录没有匹配的文件。");
        }
    }

    fn entry(&self, row: i32) -> Option<RemoteEntry> {
        let index = *self.visible.borrow().get(usize::try_from(row).ok()?)?;
        self.entries.borrow().get(index).cloned()
    }

    fn remember_recent(&self, row: i32) {
        if self.stale_listing.get() {
            return;
        }
        let (Some(view), Some(root), Some(entry)) = (
            self.view.upgrade(),
            self.root.borrow().clone(),
            self.entry(row),
        ) else {
            return;
        };
        if entry.kind != RemoteEntryKind::File {
            return;
        }
        let Some(target) = self
            .current
            .borrow()
            .as_ref()
            .and_then(|current| current.child(&entry.name))
        else {
            return;
        };
        if within(&root, &target) {
            view.remember_recent_remote(self.space, root.uri(), target.uri());
        }
    }

    fn select(self: &Rc<Self>, row: i32) {
        self.select_passage(row, None);
    }

    fn select_passage(self: &Rc<Self>, row: i32, passage: Option<super::content_passage::Match>) {
        let Some(entry) = self.entry(row) else { return };
        if self.stale_listing.get() {
            self.status
                .set_text("当前显示的是上次成功读取的缓存目录。恢复连接并刷新后可预览或标记。");
            return;
        }
        self.stop();
        let replacing_file = self.open_file.is_sensitive();
        self.clear_selection();
        self.title
            .set_text(&jwm_file_core::display_native_name(&entry.name));
        let Some(target) = self
            .current
            .borrow()
            .as_ref()
            .and_then(|current| current.child(&entry.name))
        else {
            self.preview_error("远程文件地址无效。");
            return;
        };
        self.selected.replace(Some(entry.clone()));
        if let Some(root) = self.root.borrow().clone() {
            self.marks
                .select(self.space, root, target.clone(), entry.kind);
        }
        if entry.kind == RemoteEntryKind::Directory {
            if replacing_file {
                self.status.set_text("已选择远程文件夹。");
            }
            self.preview_message("双击此文件夹以浏览其中的资料。");
            return;
        }
        self.open_file.set_sensitive(true);
        let format = crate::preview_ui::image_format(Path::new(&entry.name));
        if is_media(Path::new(&entry.name)) {
            let Some(root) = self.root.borrow().clone() else {
                self.preview_error("请重新选择远程来源。");
                return;
            };
            self.document.show_message("");
            self.preview.set_visible_child_name("media");
            self.media
                .open(self.space, root, target, is_video(Path::new(&entry.name)));
            return;
        }
        if Path::new(&entry.name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
        {
            let Some(root) = self.root.borrow().clone() else {
                self.preview_error("请重新选择远程来源。");
                return;
            };
            self.document.show_message("");
            self.preview.set_visible_child_name("pdf");
            self.pdf.open(root, target);
            return;
        }
        let limit = if format.is_some() {
            jwm_file_core::IMAGE_PREVIEW_BYTE_LIMIT
        } else {
            jwm_file_core::TEXT_PREVIEW_LIMIT
        };
        if format.is_some() && entry.size.is_some_and(|bytes| bytes > limit as u64) {
            self.preview_error("图片超过远程预览大小上限，可使用系统应用打开。");
            return;
        }
        let epoch = self.epoch.get();
        self.status.set_text("正在读取远程预览…");
        let cancel = self.begin_read("正在读取远程预览…");
        let saved_root = self
            .root
            .borrow()
            .clone()
            .filter(|_| self.saved_scope.get());
        let space = self.space;
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = glib::future_with_timeout(Duration::from_secs(40), async {
                let result = read_with_passage(&target, limit, format, passage, &cancel).await?;
                if let Some(root) = saved_root {
                    verify_saved_root(space, &root).await?;
                }
                Ok::<_, String>(result)
            })
            .await;
            let result = match result {
                Ok(result) => result,
                Err(_) => {
                    cancel.cancel();
                    Err("读取远程预览超时，请检查连接后重试。".into())
                }
            };
            let Some(session) = weak
                .upgrade()
                .filter(|session| session.epoch.get() == epoch)
            else {
                return;
            };
            session.finish_read();
            match result {
                Ok((Content::Image(image), _)) => {
                    session.image.show(image);
                    session.preview.set_visible_child_name("image");
                    session.status.set_text("远程图片预览已就绪。");
                }
                Ok((
                    Content::Text {
                        document,
                        truncated,
                    },
                    passage,
                )) => {
                    session.document.show_document(document);
                    session.preview.set_visible_child_name("text");
                    if let Some(passage) = passage {
                        session.document.reveal_passage(passage);
                    }
                    let source = session
                        .root
                        .borrow()
                        .clone()
                        .and_then(|root| web::Source::from_remote(root, target));
                    session.web.set_source(source);
                    session.status.set_text(if truncated {
                        "远程预览已就绪 · 前 128 KiB"
                    } else {
                        "远程全文预览已就绪。"
                    });
                }
                Err(error) => session.preview_error(&format!("无法预览远程文件。{error}")),
            }
        });
    }

    fn open_in_files(&self) {
        let Some(location) = self.current.borrow().clone() else {
            return;
        };
        let Some(parent) = self.parent.upgrade() else {
            return;
        };
        let Some(app) = parent.application() else {
            return;
        };
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        crate::browser_launch::LaunchLocation::Remote(location).open(
            &app,
            &home,
            &[],
            &crate::copy_ui::CopyBuffer::default(),
        );
    }

    fn open_selected(self: &Rc<Self>) {
        if self.stale_listing.get() {
            return;
        }
        let Some(entry) = self
            .selected
            .borrow()
            .clone()
            .filter(|entry| entry.kind == RemoteEntryKind::File)
        else {
            return;
        };
        let Some(target) = self
            .current
            .borrow()
            .as_ref()
            .and_then(|current| current.child(&entry.name))
        else {
            return;
        };
        let Some(view) = self.view.upgrade() else {
            return;
        };
        let Some(browser) = view.browser.upgrade() else {
            return;
        };
        let opener = browser.borrow().remote_opener.clone();
        let weak = Rc::downgrade(self);
        let expected = target.clone();
        opener.start((target, entry.name, entry.size), move || {
            weak.upgrade().is_some_and(|session| {
                session
                    .window
                    .upgrade()
                    .is_some_and(|window| window.is_visible())
                    && session
                        .current
                        .borrow()
                        .as_ref()
                        .is_some_and(|current| within(current, &expected))
            })
        });
        self.status
            .set_text("Files 正在准备所选远程文件，可在主窗口查看下载进度。");
    }
}

fn parse_root(input: &str) -> Result<RemoteLocation, &'static str> {
    let root =
        RemoteLocation::parse(input).ok_or("请输入有效的 sftp:// 或 ssh:// 目录地址。")??;
    match root {
        RemoteLocation::Sftp { .. } => Ok(root),
        _ => Err("远程知识资料使用 SSH / SFTP 目录地址。"),
    }
}

pub(in crate::knowledge_ui) async fn verify_saved_root(
    space: SpaceId,
    root: &RemoteLocation,
) -> Result<(), String> {
    let uri = root.uri();
    let authorized = gio::spawn_blocking(move || {
        Store::from_environment()?
            .remote_sources(space)
            .map(|roots| roots.contains(&uri))
    })
    .await
    .map_err(|_| "无法核对远程来源。".to_owned())?
    .map_err(|error| error.to_string())?;
    if !authorized {
        return Err("此远程来源已从当前知识空间移除。".into());
    }
    Ok(())
}

pub(in crate::knowledge_ui) fn within(root: &RemoteLocation, target: &RemoteLocation) -> bool {
    matches!((root, target), (RemoteLocation::Sftp { server: root_server, path: root_path }, RemoteLocation::Sftp { server, path }) if server == root_server && path.starts_with(root_path))
}

fn is_media(path: &Path) -> bool {
    jwm_knowledge::media_workspace::supports_media(path)
}

fn is_video(path: &Path) -> bool {
    !path.extension().is_some_and(|extension| {
        ["aac", "flac", "m4a", "mp3", "ogg", "opus", "wav"]
            .iter()
            .any(|audio| extension.eq_ignore_ascii_case(audio))
    })
}

enum Content {
    Text {
        document: reports::Document,
        truncated: bool,
    },
    Image(ImagePreview),
}

pub(in crate::knowledge_ui) async fn verify_route(
    location: &RemoteLocation,
    cancel: &gio::Cancellable,
) -> Result<(), String> {
    let location = location.clone();
    let cancel = cancel.clone();
    gio::spawn_blocking(move || {
        let uri = location.uri();
        if profile_route::is_profile_uri(&uri) {
            return profile_route::verify_directory(&uri, &cancel);
        }
        let RemoteLocation::Sftp { server, path } = location else {
            return Err("远程来源类型无效。".into());
        };
        let mut current = RemoteLocation::Sftp {
            server,
            path: PathBuf::from("/"),
        };
        for component in path.components() {
            let Component::Normal(name) = component else {
                continue;
            };
            current = current.child(name).ok_or("远程目录地址无效。")?;
            let info = gio::File::for_uri(&current.uri())
                .query_info(
                    "standard::type,standard::is-symlink",
                    gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                    Some(&cancel),
                )
                .map_err(|error| error.to_string())?;
            if info.file_type() != gio::FileType::Directory || info.is_symlink() {
                return Err("远程来源路径包含符号链接或非目录项目，请使用实际目录地址。".into());
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| "无法验证远程目录。".to_owned())?
}

#[cfg(test)]
async fn read(
    target: &RemoteLocation,
    limit: usize,
    format: Option<PreviewFormat>,
    cancel: &gio::Cancellable,
) -> Result<Content, String> {
    read_with_passage(target, limit, format, None, cancel)
        .await
        .map(|(content, _)| content)
}

async fn read_with_passage(
    target: &RemoteLocation,
    limit: usize,
    format: Option<PreviewFormat>,
    passage: Option<super::content_passage::Match>,
    cancel: &gio::Cancellable,
) -> Result<(Content, Option<super::content_passage::Preview>), String> {
    let parent = target.parent().ok_or("远程文件地址无效。")?;
    verify_route(&parent, cancel).await?;
    let limit = if passage.is_some() {
        super::content_passage::MAX_BYTES
    } else {
        limit
    };
    let bytes = remote_ssh::read_preview(&target.uri(), limit + 1, cancel).await?;
    verify_route(&parent, cancel).await?;
    let extension = target
        .path()
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    let report_format = reports::Format::for_extension(extension);
    let cancellation = crate::local_cancellation::LocalCancellation::new(cancel);
    let local = cancellation.token();
    gio::spawn_blocking(move || {
        local.check().map_err(|error| error.to_string())?;
        let result = match format {
            Some(format) => jwm_file_core::decode_preview_image(
                &bytes,
                format,
                PreviewSize::Fit {
                    width: 1200,
                    height: 1200,
                },
                &local,
            )
            .map(|image| (Content::Image(image.image), None))
            .map_err(|error| error.to_string()),
            None => prepare_text(bytes, report_format, passage),
        };
        local.check().map_err(|error| error.to_string())?;
        result
    })
    .await
    .map_err(|_| "无法解码远程预览。".to_owned())?
}

fn prepare_text(
    bytes: Vec<u8>,
    format: reports::Format,
    passage: Option<super::content_passage::Match>,
) -> Result<(Content, Option<super::content_passage::Preview>), String> {
    // Validate the hit in the entire permitted search prefix before clipping
    // the regular preview to its smaller display limit.
    let passage = passage.map(|hit| hit.preview(&bytes));
    let text = jwm_file_core::decode_preview_text(bytes).map_err(|error| error.to_string())?;
    let document = reports::Document::prepare(text.text, None, format);
    Ok((
        Content::Text {
            document,
            truncated: text.truncated,
        },
        passage,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepared_remote_text_verifies_passages_before_clipping_utf8() {
        use crate::knowledge_ui::content_passage::{Match, Preview};
        let prefix = "x".repeat(jwm_file_core::TEXT_PREVIEW_LIMIT - 1);
        let text = format!("{prefix}文\n目标位置");
        let hit = Match::find(&text, "目标", true).unwrap();
        let (content, passage) =
            prepare_text(text.into_bytes(), reports::Format::Plain, Some(hit.clone())).unwrap();
        let Content::Text {
            document,
            truncated,
        } = content
        else {
            panic!("text expected")
        };
        assert!(truncated);
        assert_eq!(document.source.as_ref(), prefix);
        let Some(Preview::Verified(excerpt)) = passage else {
            panic!("verified hit expected")
        };
        assert_eq!(excerpt.line, 2);
        assert!(excerpt.context.contains("目标位置"));
        let (_, changed) =
            prepare_text(b"replaced".to_vec(), reports::Format::Code, Some(hit)).unwrap();
        assert!(matches!(changed, Some(Preview::Changed)));
        assert!(prepare_text(vec![0], reports::Format::Code, None).is_err());
    }

    #[test]
    #[ignore = "isolated XDG and GTK display"]
    fn native_remote_preview_retires_stale_content_before_reading() {
        use crate::find_selection_acceptance::assert_filter_busy as assert_busy;

        gtk::init().unwrap();
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG data"));
        assert!(data.starts_with(std::env::temp_dir()));
        let store = Store::from_environment().unwrap();
        let space = store.create_space("Offline preview").unwrap();
        let owner = gtk::ApplicationWindow::builder().build();
        let session = create_session(Weak::new(), &owner, space, owner.upcast_ref());
        owner.set_child(Some(&session.page_widget));
        let text = find_named::<gtk::TextView>(
            session.page_widget.upcast_ref(),
            "jwm-knowledge-remote-preview-text",
        )
        .unwrap();
        let copy = find_named::<gtk::Button>(
            session.document.widget().upcast_ref(),
            "jwm-knowledge-source-preview-copy",
        )
        .unwrap();
        let contents = || {
            let buffer = text.buffer();
            buffer.text(&buffer.start_iter(), &buffer.end_iter(), true)
        };
        // Both synthetic rows stop before any I/O. The root is deliberately
        // absent from this space, so result verification below is local too.
        let root = parse_root("sftp://example.invalid/fixtures").unwrap();
        session.current.replace(Some(root.clone()));
        session.entries.replace(vec![
            RemoteEntry {
                name: "large.png".into(),
                kind: RemoteEntryKind::File,
                size: Some(jwm_file_core::IMAGE_PREVIEW_BYTE_LIMIT as u64 + 1),
                modified: None,
            },
            RemoteEntry {
                name: "folder".into(),
                kind: RemoteEntryKind::Directory,
                size: None,
                modified: None,
            },
        ]);
        session.visible.replace(vec![0, 1]);
        let html = b"<h1>old</h1><script>hidden()</script>";
        let (Content::Text { document, .. }, _) =
            prepare_text(html.to_vec(), reports::Format::for_extension("HtML"), None).unwrap()
        else {
            panic!("HTML report expected")
        };
        session.document.show_document(document);
        assert!(contents().contains("old"));
        assert!(!contents().contains("hidden"));
        assert_eq!(session.document.comparison_text().unwrap().as_bytes(), html);
        assert!(copy.is_sensitive());
        session.select(0);
        assert!(contents().contains("上限"), "{}", contents());
        assert!(session.open_file.is_sensitive());
        assert!(session.document.comparison_text().is_none());
        assert!(!copy.is_sensitive());
        session.select(1);
        assert!(contents().contains("文件夹"));
        assert!(!session.open_file.is_sensitive());
        assert!(session.document.comparison_text().is_none());

        let row = gtk::ListBoxRow::new();
        session.list.append(&row);
        session.list.select_row(Some(&row));
        assert!(session.open_file.is_sensitive());
        let reading = session.begin_read("正在读取预览…");
        assert_busy(&session.preview, true);
        session.list.unselect_all();
        assert!(session.list.selected_row().is_none());
        assert!(session.selected.borrow().is_none());
        assert!(!session.open_file.is_sensitive());
        assert!(reading.is_cancelled());
        assert_busy(&session.preview, false);
        assert!(session.title.text().is_empty());
        assert!(session.document.comparison_text().is_none());
        // A delayed signal can still refer to a live but unselected row.
        session.list.emit_by_name::<()>("row-selected", &[&row]);
        assert!(!session.open_file.is_sensitive());
        session.list.select_row(Some(&row));
        assert!(session.open_file.is_sensitive());
        session.set_browser_visible(false);
        assert!(!session.cancel.is_ancestor(&session.navigation_bar));
        let target = root.child(std::ffi::OsStr::new("second.md")).unwrap();
        session.preview_result(root.clone(), target.clone(), false, None);
        assert!(session.selected.borrow().is_none());
        assert!(!session.open_file.is_sensitive());
        assert_busy(&session.preview, true);
        assert!(session.cancel.is_sensitive());
        let stale = session.pending.borrow().clone().unwrap();
        session.cancel.emit_clicked();
        assert!(stale.is_cancelled());
        assert_busy(&session.preview, false);
        assert!(contents().contains("取消"));
        assert!(session.document.comparison_text().is_none());
        session.preview_result(root, target, false, None);
        wait_embedded(
            || session.pending.borrow().is_none(),
            "unattached source must fail local verification",
        );
        assert!(contents().contains("移除"), "{}", contents());
        assert_busy(&session.preview, false);
        assert!(!session.cancel.is_sensitive());
        assert!(!copy.is_sensitive());
        assert!(session.document.comparison_text().is_none());
        session.document.show("new", "new", reports::Format::Plain);
        assert!(copy.is_sensitive());
        assert_eq!(session.document.comparison_text().as_deref(), Some("new"));
        session
            .root
            .replace(Some(parse_root("sftp://example.invalid/fixtures").unwrap()));
        session.open_file.set_sensitive(true);
        session.load_saved(None);
        wait_embedded(
            || session.root.borrow().is_none(),
            "removed source should detach",
        );
        assert!(!session.open_file.is_sensitive());
        assert!(session.document.comparison_text().is_none());
        assert!(!copy.is_sensitive());
        assert!(!session.previous.is_sensitive());
        assert!(!session.next.is_sensitive());
        session.document.show("old", "old", reports::Format::Plain);
        let root = parse_root("sftp://example.invalid/fixtures").unwrap();
        session.preview_result(root.clone(), root, false, None);
        assert!(contents().contains("不在当前来源"));
        assert!(session.document.comparison_text().is_none());
        assert!(!copy.is_sensitive());
        owner.destroy();
    }

    #[test]
    #[ignore = "requires private SFTP browser-controls fixture with disconnect/reconnect signals"]
    fn native_sftp_directory_controls_preserve_filters_and_mark_offline_cache() {
        use std::fs;
        let root = parse_root(&std::env::var("JWM_KNOWLEDGE_SFTP_FIXTURE").unwrap()).unwrap();
        assert!(
            matches!(&root,RemoteLocation::Sftp{server,path} if server.contains("@127.0.0.1:")&&path.starts_with("/tmp"))
        );
        let signal = PathBuf::from(std::env::var_os("JWM_NATIVE_BROWSER_CONTROL_SIGNAL").unwrap());
        assert!(signal.starts_with("/tmp"));
        gtk::init().unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Remote directory controls").unwrap();
        store.add_remote_source(space, &root.uri()).unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.RemoteDirectoryControlsAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let window = gtk::ApplicationWindow::builder()
            .application(&app)
            .default_width(1100)
            .default_height(760)
            .build();
        let session = create_session(Weak::new(), &window, space, window.upcast_ref());
        window.set_child(Some(&session.page_widget));
        window.present();
        session.open_saved_root(root.clone());
        wait_browser(
            || {
                !session.stale_listing.get()
                    && session.pending.borrow().is_none()
                    && session.list.row_at_index(3).is_some()
            },
            "fresh saved root directory loaded",
        );
        session
            .browser_controls
            .kind
            .set_active_id(Some("markdown"));
        session.browser_controls.order.set_active_id(Some("name"));
        let names = || {
            session
                .visible
                .borrow()
                .iter()
                .map(|&index| {
                    session.entries.borrow()[index]
                        .name
                        .to_string_lossy()
                        .to_string()
                })
                .collect::<Vec<_>>()
        };
        wait_browser(
            || names() == ["nested", "alpha.md", "zeta.md"],
            "type filter keeps directory navigation and name order",
        );
        session.browser_controls.order.set_active_id(Some("size"));
        wait_browser(
            || names() == ["nested", "zeta.md", "alpha.md"],
            "file-size sort uses remote metadata",
        );
        session.browser_controls.age.set_active_id(Some("1"));
        wait_browser(
            || names() == ["nested", "alpha.md"],
            "age filter applies to files and retains directories",
        );
        session.browser_controls.path.set_text("nested");
        session.browser_controls.path.emit_activate();
        let nested = root.child(std::ffi::OsStr::new("nested")).unwrap();
        wait_browser(
            || {
                session.current.borrow().as_ref() == Some(&nested)
                    && !session.stale_listing.get()
                    && session.pending.borrow().is_none()
            },
            "relative folder entry navigates within the root",
        );
        assert_eq!(
            session.browser_controls.kind.active_id().as_deref(),
            Some("markdown")
        );
        assert_eq!(
            session.browser_controls.order.active_id().as_deref(),
            Some("size")
        );
        session.browser_controls.path.set_text("..");
        session.browser_controls.path.emit_activate();
        wait_browser(
            || {
                session.current.borrow().as_ref() == Some(&root)
                    && !session.stale_listing.get()
                    && session.pending.borrow().is_none()
            },
            "parent folder entry returns to saved root",
        );
        session.browser_controls.path.set_text("..");
        session.browser_controls.path.emit_activate();
        assert!(session.status.text().contains("不在当前"));
        assert_eq!(session.current.borrow().as_ref(), Some(&root));
        fs::write(signal.join("disconnect.request"), b"disconnect").unwrap();
        wait_browser(
            || signal.join("disconnect.ack").exists(),
            "private SFTP server disconnected",
        );
        session.load(root.clone(), false);
        wait_browser(
            || {
                session.stale_listing.get()
                    && session.pending.borrow().is_none()
                    && session.status.text().contains("缓存目录未验证")
            },
            "failed connection restores the last successful directory as stale",
        );
        assert_eq!(names(), ["nested", "alpha.md"]);
        assert!(!session.batch.widget().is_sensitive());
        assert!(!session.open_file.is_sensitive());
        assert!(!find_text(&session.page_widget, "ALPHA_BODY"));
        session.select(1);
        assert!(!find_text(&session.page_widget, "ALPHA_BODY"));
        fs::write(signal.join("reconnect.request"), b"reconnect").unwrap();
        wait_browser(
            || signal.join("reconnect.ack").exists(),
            "private SFTP server restored",
        );
        session.load(root.clone(), false);
        wait_browser(
            || {
                !session.stale_listing.get()
                    && session.pending.borrow().is_none()
                    && session.batch.widget().is_sensitive()
            },
            "fresh reconnect replaces stale inventory",
        );
        session.select(1);
        wait_browser(
            || find_text(&session.page_widget, "ALPHA_BODY"),
            "freshly verified file can be previewed again",
        );
        store.remove_remote_source(space, &root.uri()).unwrap();
        session.restore_cached_directory(root.clone(), root, "fixture denied".into());
        wait_browser(
            || session.status.text().contains("移除"),
            "cached inventory checks the exact saved grant again",
        );
        assert!(session.entries.borrow().is_empty());
        window.close();
    }

    fn wait_browser(check: impl Fn() -> bool, message: &str) {
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + Duration::from_secs(45);
        loop {
            while context.pending() {
                context.iteration(false);
            }
            if check() {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "{message}");
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    #[test]
    #[ignore = "requires private loopback PNG and isolated GTK display"]
    fn native_remote_png_inspector_controls_preserve_original() {
        let root = parse_root(&std::env::var("JWM_KNOWLEDGE_SFTP_FIXTURE").unwrap()).unwrap();
        assert!(
            matches!(&root, RemoteLocation::Sftp { server, path } if server.contains("@127.0.0.1:") && path.starts_with("/tmp"))
        );
        gtk::init().unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Embedded SFTP").unwrap();
        store.add_remote_source(space, &root.uri()).unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.EmbeddedSftpAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let window = gtk::ApplicationWindow::builder()
            .application(&app)
            .default_width(1080)
            .default_height(720)
            .build();
        let session = create_session(Weak::new(), &window, space, window.upcast_ref());
        let query = gtk::Entry::builder()
            .text("host unified search stays here")
            .build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 6);
        body.append(&query);
        body.append(&session.page_widget);
        window.set_child(Some(&body));
        window.present();
        session.set_browser_visible(false);
        session.preview_result(
            root.clone(),
            root.child(std::ffi::OsStr::new("image.png")).unwrap(),
            false,
            None,
        );
        wait_embedded(
            || {
                session.image.comparison_texture().is_some()
                    && session.preview.visible_child_name().as_deref() == Some("image")
            },
            "verified PNG inspector loads inline",
        );
        let original = session.image.comparison_texture().unwrap();
        assert_eq!((original.width(), original.height()), (640, 360));
        let widget = session.image.widget().upcast_ref::<gtk::Widget>();
        let canvas =
            find_named::<gtk::DrawingArea>(widget, "jwm-knowledge-source-preview-image").unwrap();
        let zoom = find_named::<gtk::ComboBoxText>(widget, "jwm-knowledge-image-zoom").unwrap();
        let rotate = find_named::<gtk::Button>(widget, "jwm-knowledge-image-rotate").unwrap();
        let grid = find_named::<gtk::CheckButton>(widget, "jwm-knowledge-image-grid").unwrap();
        let background =
            find_named::<gtk::ComboBoxText>(widget, "jwm-knowledge-image-background").unwrap();
        zoom.set_active_id(Some("200"));
        wait_embedded(
            || {
                canvas.content_width() == 1280
                    && canvas.content_height() == 720
                    && canvas.is_mapped()
            },
            "remote PNG zooms to200percent",
        );
        let scroll = canvas
            .ancestor(gtk::ScrolledWindow::static_type())
            .unwrap()
            .downcast::<gtk::ScrolledWindow>()
            .unwrap();
        wait_embedded(
            || scroll.hadjustment().upper() > scroll.hadjustment().page_size(),
            "zoomed remote image scrolls",
        );
        let controllers = canvas.observe_controllers();
        let drag = (0..controllers.n_items())
            .find_map(|i| controllers.item(i)?.downcast::<gtk::GestureDrag>().ok())
            .unwrap();
        drag.emit_by_name::<()>("drag-begin", &[&0.0f64, &0.0f64]);
        drag.emit_by_name::<()>("drag-update", &[&-100.0f64, &-40.0f64]);
        assert!(scroll.hadjustment().value() > 0.0);
        drag.emit_by_name::<()>("drag-end", &[&-100.0f64, &-40.0f64]);
        rotate.emit_clicked();
        wait_embedded(
            || canvas.content_width() == 720 && canvas.content_height() == 1280,
            "remote PNG rotates without modifying source",
        );
        grid.set_active(true);
        background.set_active_id(Some("dark"));
        assert!(grid.is_active());
        assert_eq!(background.active_id().as_deref(), Some("dark"));
        let original = session.image.comparison_texture().unwrap();
        assert_eq!((original.width(), original.height()), (640, 360));
        zoom.set_active_id(Some("fit"));
        wait_embedded(
            || canvas.content_width() == 1 && canvas.content_height() == 1,
            "remote PNG fits window",
        );
        assert_eq!(query.text(), "host unified search stays here");
        session.preview_result(
            root.clone(),
            root.child(std::ffi::OsStr::new("report.md")).unwrap(),
            false,
            None,
        );
        wait_embedded(
            || find_text(&session.page_widget, "Loopback knowledge report"),
            "changing files replaces image preview",
        );
        assert!(session.image.comparison_texture().is_none());
        window.close();
    }

    #[test]
    #[ignore = "requires a private loopback SFTP fixture and isolated GTK display"]
    fn native_embedded_sftp_preview_keeps_host_query_and_releases_when_hidden() {
        let root = parse_root(&std::env::var("JWM_KNOWLEDGE_SFTP_FIXTURE").unwrap()).unwrap();
        assert!(
            matches!(&root, RemoteLocation::Sftp { server, path } if server.contains("@127.0.0.1:") && path.starts_with("/tmp"))
        );
        gtk::init().unwrap();
        let mut store = Store::from_environment().unwrap();
        let space = store.create_space("Embedded SFTP").unwrap();
        store.add_remote_source(space, &root.uri()).unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.EmbeddedSftpAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let window = gtk::ApplicationWindow::builder()
            .application(&app)
            .default_width(1080)
            .default_height(720)
            .build();
        let session = create_session(Weak::new(), &window, space, window.upcast_ref());
        let query = gtk::Entry::builder()
            .text("host unified search stays here")
            .build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 6);
        body.append(&query);
        body.append(&session.page_widget);
        window.set_child(Some(&body));
        window.present();
        let before = gtk::Window::list_toplevels().len();
        session.set_browser_visible(false);
        session.preview_result(
            root.clone(),
            root.child(std::ffi::OsStr::new("report.md")).unwrap(),
            true,
            None,
        );
        wait_embedded(
            || find_text(&session.page_widget, "Loopback knowledge report"),
            "remote Markdown appears inline",
        );
        assert_eq!(query.text(), "host unified search stays here");
        assert!(!session.file_column.is_visible());
        assert!(!session.connection_bar.is_visible());
        assert_eq!(gtk::Window::list_toplevels().len(), before);
        assert_eq!(session.title.text(), "report.md");
        assert!(store.documents(space, None).unwrap().is_empty());
        let star = find_named::<gtk::ToggleButton>(
            session.marks.widget().upcast_ref(),
            "jwm-knowledge-remote-mark-star",
        )
        .unwrap();
        wait_embedded(|| star.is_sensitive(), "embedded file mark loaded");
        star.set_active(true);
        let target = jwm_knowledge::store::RemoteMarkTarget {
            root: root.uri(),
            uri: root.child(std::ffi::OsStr::new("report.md")).unwrap().uri(),
        };
        wait_embedded(
            || {
                store
                    .remote_mark(space, &target)
                    .is_ok_and(|value| value.is_some_and(|mark| mark.starred))
            },
            "embedded preview saves its current file mark",
        );
        assert_eq!(query.text(), "host unified search stays here");
        session.set_browser_visible(true);
        session.open_saved_root(root.clone());
        wait_embedded(
            || session.list.row_at_index(0).is_some() && session.pending.borrow().is_none(),
            "same embedded widget opens root navigation",
        );
        assert!(session.file_column.is_visible());
        store.remove_remote_source(space, &root.uri()).unwrap();
        session.set_browser_visible(false);
        session.preview_result(
            root.clone(),
            root.child(std::ffi::OsStr::new("report.md")).unwrap(),
            false,
            None,
        );
        wait_embedded(
            || session.status.text().contains("移除"),
            "revoked root cannot reopen through cached preview",
        );
        session.page_widget.set_visible(false);
        wait_embedded(
            || session.pending.borrow().is_none(),
            "hidden embedded widget cancels its read",
        );
        window.close();
    }

    fn find_text(root: &gtk::Box, needle: &str) -> bool {
        let mut pending = vec![root.clone().upcast::<gtk::Widget>()];
        while let Some(widget) = pending.pop() {
            if let Some(text) = widget.downcast_ref::<gtk::TextView>() {
                let buffer = text.buffer();
                if buffer
                    .text(&buffer.start_iter(), &buffer.end_iter(), false)
                    .contains(needle)
                {
                    return true;
                }
            }
            let mut child = widget.first_child();
            while let Some(widget) = child {
                child = widget.next_sibling();
                pending.push(widget);
            }
        }
        false
    }

    fn find_named<T: IsA<gtk::Widget> + Clone + 'static>(
        root: &gtk::Widget,
        name: &str,
    ) -> Option<T> {
        let mut pending = vec![root.clone()];
        while let Some(widget) = pending.pop() {
            if widget.widget_name() == name
                && let Ok(value) = widget.clone().downcast::<T>()
            {
                return Some(value);
            }
            let mut child = widget.first_child();
            while let Some(widget) = child {
                child = widget.next_sibling();
                pending.push(widget);
            }
        }
        None
    }

    fn wait_embedded(check: impl Fn() -> bool, message: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let context = glib::MainContext::default();
        loop {
            while context.pending() {
                context.iteration(false);
            }
            if check() {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "{message}");
            std::thread::sleep(Duration::from_millis(15));
        }
    }
    #[test]
    fn explicit_sftp_roots_reject_credentials_and_keep_navigation_in_scope() {
        let root = parse_root("ssh://alice@host.example:2222/reports").unwrap();
        assert_eq!(root.uri(), "sftp://alice@host.example:2222/reports");
        assert!(within(
            &root,
            &root.child(std::ffi::OsStr::new("nested")).unwrap()
        ));
        assert!(!within(&root, &root.parent().unwrap()));
        assert!(!within(
            &root,
            &parse_root("sftp://alice@other.example/reports").unwrap()
        ));
        assert!(!within(
            &root,
            &parse_root("sftp://alice@host.example:2222/reports-old").unwrap()
        ));
        assert!(parse_root("sftp://alice:password@host.example/reports").is_err());
        assert!(parse_root("file:///home/user/reports").is_err());
        assert!(parse_root("docker://container/reports").is_err());
    }

    #[test]
    #[ignore = "requires a private loopback SSH fixture, native display, and GIO SFTP backend"]
    fn native_sftp_source_reads_loopback_reports_and_rejects_symlinks() {
        let root = parse_root(&std::env::var("JWM_KNOWLEDGE_SFTP_FIXTURE").unwrap()).unwrap();
        assert!(
            matches!(&root, RemoteLocation::Sftp {server,path} if server.contains("@127.0.0.1:") && path.starts_with("/tmp"))
        );
        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.KnowledgeSftpFixture")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let window = gtk::ApplicationWindow::builder().application(&app).build();
        let cancel = gio::Cancellable::new();
        glib::MainContext::default().block_on(async {
            let entries = remote_ssh::list(&root.uri(), &window, &cancel)
                .await
                .unwrap();
            verify_route(&root, &cancel).await.unwrap();
            assert!(
                entries
                    .iter()
                    .any(|entry| entry.name == "report.md" && entry.kind == RemoteEntryKind::File)
            );
            assert!(
                entries.iter().any(
                    |entry| entry.name == "linked.md" && entry.kind == RemoteEntryKind::Symlink
                )
            );
            let markdown = root.child(std::ffi::OsStr::new("report.md")).unwrap();
            let Content::Text { document, .. } =
                read(&markdown, jwm_file_core::TEXT_PREVIEW_LIMIT, None, &cancel)
                    .await
                    .unwrap()
            else {
                panic!("Markdown expected")
            };
            assert!(document.source.contains("Loopback knowledge report"));
            let html = root.child(std::ffi::OsStr::new("report.html")).unwrap();
            let Content::Text { document, .. } =
                read(&html, jwm_file_core::TEXT_PREVIEW_LIMIT, None, &cancel)
                    .await
                    .unwrap()
            else {
                panic!("HTML source expected")
            };
            assert!(document.source.contains("<h1>Remote report</h1>"));
            let image = root.child(std::ffi::OsStr::new("image.png")).unwrap();
            let Content::Image(image) = read(
                &image,
                jwm_file_core::IMAGE_PREVIEW_BYTE_LIMIT,
                Some(PreviewFormat::Png),
                &cancel,
            )
            .await
            .unwrap() else {
                panic!("PNG image expected")
            };
            assert_eq!((image.width, image.height), (2, 2));
            let link = root.child(std::ffi::OsStr::new("linked.md")).unwrap();
            assert!(
                read(&link, jwm_file_core::TEXT_PREVIEW_LIMIT, None, &cancel)
                    .await
                    .is_err()
            );
            let directory_link = root
                .child(std::ffi::OsStr::new("linked-directory"))
                .unwrap();
            assert!(verify_route(&directory_link, &cancel).await.is_err());
        });
        window.close();
    }
}
