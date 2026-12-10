//! Explicit SFTP source browsing through Files' existing desktop connection.

mod media;
mod pdf;
mod search;
mod tracked;

use super::{
    View, clear_rows,
    source_browser::preview::{reports, web},
};
use crate::{
    remote_location::{RemoteEntry, RemoteEntryKind, RemoteLocation},
    remote_ssh,
};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::{Cancellation, ImagePreview, PreviewFormat, PreviewSize};
use jwm_knowledge::store::{SpaceId, Store};
use std::{
    cell::{Cell, RefCell},
    path::{Component, Path, PathBuf},
    rc::{Rc, Weak},
    time::Duration,
};

const PAGE_SIZE: usize = 80;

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
    address: gtk::Entry,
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
    search: gtk::Button,
    tracked: gtk::ToggleButton,
    git: RefCell<tracked::Classifier>,
    list: gtk::ListBox,
    status: gtk::Label,
    title: gtk::Label,
    preview: gtk::Stack,
    document: reports::Pane,
    picture: gtk::Picture,
    media: Rc<media::Pane>,
    pdf: Rc<pdf::Pane>,
    web: Rc<web::Pane>,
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
}

pub(super) fn reveal_recent(view: &Rc<View>, root: RemoteLocation, target: RemoteLocation) {
    if within(&root, &target)
        && let Some(session) = present(view)
    {
        session.reveal_search_hit(root, target);
    }
}

fn present(view: &Rc<View>) -> Option<Rc<Session>> {
    let Some(space) = view.current().and_then(|state| state.space) else {
        view.status.set_text("请先创建并选择一个知识空间。");
        return None;
    };
    let Some(parent) = view.reader.root().and_downcast::<gtk::ApplicationWindow>() else {
        return None;
    };
    let window = gtk::Window::builder()
        .title("JWM Files · 远程知识资料")
        .transient_for(&parent)
        .destroy_with_parent(true)
        .default_width(1060)
        .default_height(720)
        .build();
    window.set_application(parent.application().as_ref());
    window.set_widget_name("jwm-knowledge-remote-window");
    crate::browser_chrome::style(&window);
    let page = gtk::Box::new(gtk::Orientation::Vertical, 8);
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
    let navigation = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    navigation.append(&up);
    navigation.append(&refresh);
    navigation.append(&location);
    navigation.append(&cancel);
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
    let picture = gtk::Picture::builder()
        .can_shrink(true)
        .hexpand(true)
        .vexpand(true)
        .build();
    let preview = gtk::Stack::builder()
        .vexpand(true)
        .hhomogeneous(false)
        .vhomogeneous(false)
        .build();
    preview.add_named(document.widget(), Some("text"));
    preview.add_named(&super::scroll(&picture), Some("image"));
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
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .label("输入远程根目录地址后连接。认证由桌面 SSH / SFTP 服务处理。")
        .build();
    status.set_widget_name("jwm-knowledge-remote-status");
    page.append(&status);
    window.set_child(Some(&page));
    let session = Rc::new(Session {
        window: window.downgrade(),
        space,
        parent: parent.downgrade(),
        view: Rc::downgrade(view),
        address,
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
        search,
        tracked,
        git: RefCell::default(),
        list,
        status,
        title,
        preview,
        document,
        picture,
        media,
        pdf,
        web,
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
    });
    session.bind();
    session.load_saved(None);
    let shutdown = session.clone();
    window.connect_destroy(move |_| shutdown.stop());
    window.present();
    Some(session)
}

impl Session {
    fn bind(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.saved.connect_changed(move |saved| {
            if let Some(session) = weak.upgrade().filter(|session| !session.rendering.get()) {
                let uri = saved.active_id();
                session.remove.set_sensitive(uri.is_some());
                if let Some(uri) = uri {
                    session.address.set_text(&uri);
                    session.submit();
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
                    let result = gio::spawn_blocking(move || {
                        Store::from_environment()?.remove_remote_source(space, &uri)
                    })
                    .await;
                    if let Some(session) = weak.upgrade() {
                        match result {
                            Ok(Ok(())) => session.load_saved(None),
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
                session
                    .status
                    .set_text("已取消读取。可重新连接或刷新目录。");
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
        self.list.connect_row_selected(move |_, row| {
            if let Some(session) = weak.upgrade().filter(|session| !session.rendering.get())
                && let Some(row) = row
            {
                session.select(row.index());
                session.remember_recent(row.index());
            }
        });
        let weak = Rc::downgrade(self);
        self.list.connect_row_activated(move |_, row| {
            if let Some(session) = weak.upgrade()
                && let Some(entry) = session.entry(row.index())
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
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result =
                gio::spawn_blocking(move || Store::from_environment()?.remote_sources(space)).await;
            let Some(session) = weak.upgrade() else {
                return;
            };
            match result {
                Ok(Ok(roots)) => {
                    session.rendering.set(true);
                    session.saved.remove_all();
                    for root in roots {
                        session.saved.append(Some(&root), &root);
                    }
                    session.saved.set_active_id(selected.as_deref());
                    session.remove.set_sensitive(selected.is_some());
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
                    Ok(Ok(())) => session.load_saved(Some(selected)),
                    Ok(Err(error)) => session
                        .status
                        .set_text(&format!("远程目录已连接，无法保存来源。{error}")),
                    Err(_) => session.status.set_text("远程目录已连接，无法保存来源。"),
                }
            }
        });
    }

    fn stop(&self) {
        self.media.clear();
        self.pdf.clear();
        self.web.set_source(None);
        if let Some(cancel) = self.pending.take() {
            cancel.cancel();
        }
        self.epoch.set(self.epoch.get().wrapping_add(1));
        self.cancel.set_sensitive(false);
    }

    fn submit(self: &Rc<Self>) {
        match parse_root(self.address.text().trim()) {
            Ok(root) => self.load(root, true),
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
        self.selected.take();
        self.open_file.set_sensitive(false);
        self.picture.set_paintable(None::<&gdk::Paintable>);
        self.preview.set_visible_child_name("text");
        self.document.show(
            "正在读取远程目录…",
            "正在读取远程目录…",
            reports::Format::Plain,
        );
        self.status.set_text("正在连接并读取远程目录…");
        self.cancel.set_sensitive(true);
        let epoch = self.epoch.get();
        let cancel = gio::Cancellable::new();
        self.pending.replace(Some(cancel.clone()));
        let weak = Rc::downgrade(self);
        let space = self.space;
        glib::spawn_future_local(async move {
            let result = glib::future_with_timeout(Duration::from_secs(30), async {
                if let Some((root, _)) = reveal
                    .as_ref()
                    .filter(|(root, _)| Some(root) != current_root.as_ref())
                {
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
                        return Err("搜索结果所属的远程来源已移除。".into());
                    }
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
            session.pending.take();
            session.cancel.set_sensitive(false);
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
                    entries.sort_by(|left, right| {
                        (left.kind != RemoteEntryKind::Directory)
                            .cmp(&(right.kind != RemoteEntryKind::Directory))
                            .then_with(|| {
                                left.name
                                    .to_ascii_lowercase()
                                    .cmp(&right.name.to_ascii_lowercase())
                            })
                            .then_with(|| left.name.cmp(&right.name))
                    });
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
                    session.entries.replace(entries);
                    session.offset.set(0);
                    session.location.set_text(&target.uri());
                    session.location.set_tooltip_text(Some(&target.uri()));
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
                    session
                        .status
                        .set_text(&format!("无法读取远程目录。{error}"));
                }
            }
        });
    }

    fn render(self: &Rc<Self>) {
        self.render_select(None);
    }

    fn render_select(self: &Rc<Self>, target: Option<&std::ffi::OsStr>) {
        self.rendering.set(true);
        clear_rows(&self.list);
        self.selected.take();
        self.open_file.set_sensitive(false);
        let needle = self.filter.text().trim().to_lowercase();
        let entries = self.entries.borrow();
        let matches: Vec<_> = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                let tracked = self
                    .current
                    .borrow()
                    .as_ref()
                    .and_then(|dir| dir.child(&entry.name))
                    .is_some_and(|file| self.git.borrow().contains(&file));
                let allowed = if entry.kind == RemoteEntryKind::Directory {
                    !entry.name.as_encoded_bytes().starts_with(b".") || self.tracked.is_active()
                } else {
                    tracked == self.tracked.is_active()
                        && (!entry.name.as_encoded_bytes().starts_with(b".") || tracked)
                };
                allowed
                    && entry
                        .name
                        .to_string_lossy()
                        .to_lowercase()
                        .contains(&needle)
            })
            .map(|(index, _)| index)
            .collect();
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
            self.list
                .append(&gtk::ListBoxRow::builder().child(&body).build());
        }
        self.previous.set_sensitive(offset > 0);
        self.next.set_sensitive(end < matches.len());
        self.page.set_text(&format!(
            "{} / {}",
            offset / PAGE_SIZE + 1,
            matches.len().div_ceil(PAGE_SIZE).max(1)
        ));
        self.status.set_text(&format!(
            "{} 项 · {}{} · 双击文件夹进入，单击文件预览",
            matches.len(),
            if self.tracked.is_active() {
                "Git 跟踪文件"
            } else {
                "资料产物"
            },
            if self.git.borrow().partial {
                " · Git 分类不完整"
            } else {
                ""
            }
        ));
        drop(entries);
        self.rendering.set(false);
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
            self.preview.set_visible_child_name("text");
            self.picture.set_paintable(None::<&gdk::Paintable>);
            self.document.show(
                "当前目录没有匹配的文件。",
                "当前目录没有匹配的文件。",
                reports::Format::Plain,
            );
        }
    }

    fn entry(&self, row: i32) -> Option<RemoteEntry> {
        let index = *self.visible.borrow().get(usize::try_from(row).ok()?)?;
        self.entries.borrow().get(index).cloned()
    }

    fn remember_recent(&self, row: i32) {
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
        let Some(entry) = self.entry(row) else { return };
        self.stop();
        self.selected.replace(Some(entry.clone()));
        self.title
            .set_text(&jwm_file_core::display_native_name(&entry.name));
        self.picture.set_paintable(None::<&gdk::Paintable>);
        self.preview.set_visible_child_name("text");
        if entry.kind == RemoteEntryKind::Directory {
            self.document.show(
                "双击此文件夹以浏览其中的资料。",
                "双击此文件夹以浏览其中的资料。",
                reports::Format::Plain,
            );
            return;
        }
        self.open_file.set_sensitive(true);
        let Some(target) = self
            .current
            .borrow()
            .as_ref()
            .and_then(|current| current.child(&entry.name))
        else {
            return;
        };
        let format = crate::preview_ui::image_format(Path::new(&entry.name));
        if is_media(Path::new(&entry.name)) {
            let Some(root) = self.root.borrow().clone() else {
                return;
            };
            self.preview.set_visible_child_name("media");
            self.media
                .open(root, target, is_video(Path::new(&entry.name)));
            return;
        }
        if Path::new(&entry.name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
        {
            let Some(root) = self.root.borrow().clone() else {
                return;
            };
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
            self.status
                .set_text("图片超过远程预览大小上限，可使用系统应用打开。");
            return;
        }
        self.document.show(
            "正在读取远程预览…",
            "正在读取远程预览…",
            reports::Format::Plain,
        );
        let epoch = self.epoch.get();
        let cancel = gio::Cancellable::new();
        self.pending.replace(Some(cancel.clone()));
        self.cancel.set_sensitive(true);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = glib::future_with_timeout(
                Duration::from_secs(40),
                read(&target, limit, format, &cancel),
            )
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
            session.pending.take();
            session.cancel.set_sensitive(false);
            match result {
                Ok(Content::Image(image)) => {
                    let texture = gdk::MemoryTexture::new(
                        image.width as i32,
                        image.height as i32,
                        gdk::MemoryFormat::R8g8b8a8,
                        &glib::Bytes::from_owned(image.rgba),
                        image.width as usize * 4,
                    );
                    session.picture.set_paintable(Some(&texture));
                    session.preview.set_visible_child_name("image");
                    session.status.set_text("远程图片预览已就绪。");
                }
                Ok(Content::Text(text)) => {
                    let extension = Path::new(&entry.name)
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let format = match extension.as_str() {
                        "md" | "markdown" => reports::Format::Markdown,
                        "htm" | "html" => reports::Format::Html,
                        "txt" => reports::Format::Plain,
                        _ => reports::Format::Code,
                    };
                    session.document.show(&text.text, &text.text, format);
                    session.preview.set_visible_child_name("text");
                    let source = session
                        .root
                        .borrow()
                        .clone()
                        .and_then(|root| web::Source::from_remote(root, target));
                    session.web.set_source(source);
                    session.status.set_text(if text.truncated {
                        "远程预览已就绪 · 前 128 KiB"
                    } else {
                        "远程全文预览已就绪。"
                    });
                }
                Err(error) => session
                    .status
                    .set_text(&format!("无法预览远程文件。{error}")),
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
    Text(jwm_file_core::TextPreview),
    Image(ImagePreview),
}

pub(in crate::knowledge_ui) async fn verify_route(
    location: &RemoteLocation,
    cancel: &gio::Cancellable,
) -> Result<(), String> {
    let location = location.clone();
    let cancel = cancel.clone();
    gio::spawn_blocking(move || {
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

async fn read(
    target: &RemoteLocation,
    limit: usize,
    format: Option<PreviewFormat>,
    cancel: &gio::Cancellable,
) -> Result<Content, String> {
    let parent = target.parent().ok_or("远程文件地址无效。")?;
    verify_route(&parent, cancel).await?;
    let bytes = remote_ssh::read_preview(&target.uri(), limit + 1, cancel).await?;
    verify_route(&parent, cancel).await?;
    gio::spawn_blocking(move || match format {
        Some(format) => jwm_file_core::decode_preview_image(
            &bytes,
            format,
            PreviewSize::Fit {
                width: 1200,
                height: 1200,
            },
            &Cancellation::default(),
        )
        .map(|image| Content::Image(image.image))
        .map_err(|error| error.to_string()),
        None => jwm_file_core::decode_preview_text(bytes)
            .map(Content::Text)
            .map_err(|error| error.to_string()),
    })
    .await
    .map_err(|_| "无法解码远程预览。".to_owned())?
}

#[cfg(test)]
mod tests {
    use super::*;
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
            let Content::Text(text) =
                read(&markdown, jwm_file_core::TEXT_PREVIEW_LIMIT, None, &cancel)
                    .await
                    .unwrap()
            else {
                panic!("Markdown expected")
            };
            assert!(text.text.contains("Loopback knowledge report"));
            let html = root.child(std::ffi::OsStr::new("report.html")).unwrap();
            let Content::Text(text) = read(&html, jwm_file_core::TEXT_PREVIEW_LIMIT, None, &cancel)
                .await
                .unwrap()
            else {
                panic!("HTML source expected")
            };
            assert!(text.text.contains("<h1>Remote report</h1>"));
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
