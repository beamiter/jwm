//! Search only local roots the user has opted in to index.
use crate::{Shared, device_release, recent_content_ui::launch_document, trash_ui::display_path};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_content_index::{Hit, Kind, Root, Search, Store};
use jwm_file_core::Cancellation;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

const OPEN: gtk::ResponseType = gtk::ResponseType::Accept;

pub(super) fn install(window: &gtk::ApplicationWindow, state: &Shared) {
    let action = gio::SimpleAction::new("content-search", None);
    let (window_ref, state) = (window.downgrade(), Rc::downgrade(state));
    action.connect_activate(move |_, _| {
        if let (Some(window), Some(state)) = (window_ref.upgrade(), state.upgrade()) {
            show(&window, &state);
        }
    });
    window.add_action(&action);
}

struct Form {
    dialog: glib::WeakRef<gtk::Dialog>,
    query: glib::WeakRef<gtk::Entry>,
    kinds: glib::WeakRef<gtk::DropDown>,
    rows: glib::WeakRef<gtk::ListBox>,
    index: glib::WeakRef<gtk::Button>,
    revoke: glib::WeakRef<gtk::Button>,
    roots: glib::WeakRef<gtk::ComboBoxText>,
    state: glib::WeakRef<gtk::Label>,
    status: glib::WeakRef<gtk::Label>,
    open: glib::WeakRef<gtk::Widget>,
    root: Root,
    hits: RefCell<Vec<Hit>>,
    root_choices: RefCell<Vec<Root>>,
    busy: Cell<bool>,
    needs_query: Cell<bool>,
    enabled: Cell<bool>,
    cancel: Cancellation,
    gio_cancel: gio::Cancellable,
}

impl Form {
    fn say(&self, text: &str) {
        if let Some(label) = self.status.upgrade() {
            label.set_text(text);
        }
    }

    fn say_state(&self, text: &str) {
        if let Some(label) = self.state.upgrade() {
            label.set_text(text);
        }
    }

    fn sync(&self) {
        let idle = !self.busy.get();
        if let Some(button) = self.index.upgrade() {
            button.set_sensitive(idle);
            button.set_label(if self.enabled.get() {
                "更新当前文件夹索引"
            } else {
                "启用并索引当前文件夹"
            });
        }
        if let Some(button) = self.revoke.upgrade() {
            button.set_sensitive(idle && self.selected_root().is_some());
        }
        if let Some(control) = self.roots.upgrade() {
            control.set_sensitive(idle && !self.root_choices.borrow().is_empty());
            let tooltip = self
                .selected_root()
                .map(|root| display_path(root.path.as_os_str()));
            control.set_tooltip_text(tooltip.as_deref());
        }
        if let Some(button) = self.open.upgrade() {
            button.set_sensitive(idle && self.selected().is_some());
        }
    }

    fn selected(&self) -> Option<Hit> {
        let index = self.rows.upgrade()?.selected_row()?.index();
        self.hits
            .borrow()
            .get(usize::try_from(index).ok()?)
            .cloned()
    }

    fn selected_root(&self) -> Option<Root> {
        let index = self.roots.upgrade()?.active()? as usize;
        self.root_choices.borrow().get(index).cloned()
    }

    fn clear(&self) {
        if let Some(rows) = self.rows.upgrade() {
            while let Some(row) = rows.first_child() {
                rows.remove(&row);
            }
        }
        self.hits.borrow_mut().clear();
        self.sync();
    }

    fn show_hits(&self, answer: Search, enabled: bool) {
        self.enabled.set(enabled);
        if let Some(control) = self.roots.upgrade() {
            let previous = self.selected_root().unwrap_or_else(|| self.root.clone());
            let selected = answer
                .roots
                .iter()
                .position(|root| *root == previous)
                .unwrap_or(0);
            let available = !answer.roots.is_empty();
            control.remove_all();
            for root in &answer.roots {
                let path = display_path(root.path.as_os_str());
                let label = if path.chars().count() > 56 {
                    let tail = path.chars().rev().take(55).collect::<Vec<_>>();
                    format!("…{}", tail.into_iter().rev().collect::<String>())
                } else {
                    path
                };
                control.append_text(&label);
            }
            control.set_active(available.then_some(selected as u32));
        }
        if let Some(rows) = self.rows.upgrade() {
            for hit in &answer.hits {
                rows.append(&row(hit));
            }
        }
        if answer.roots.is_empty() {
            self.say("启用当前文件夹后可搜索其笔记正文、照片 EXIF 和媒体标签。");
        } else if answer.has_more {
            self.say("显示前 120 项。可缩小搜索条件。");
        } else {
            self.say(&format!(
                "{} 个已启用文件夹 · {} 项匹配",
                answer.roots.len(),
                answer.hits.len()
            ));
        }
        self.hits.replace(answer.hits);
        self.root_choices.replace(answer.roots);
    }

    fn request_search(self: &Rc<Self>) {
        self.clear();
        if self.busy.replace(true) {
            self.needs_query.set(true);
            return;
        }
        self.needs_query.set(false);
        let Some(entry) = self.query.upgrade() else {
            return;
        };
        let query = entry.text().to_string();
        let kind = match self.kinds.upgrade().map(|list| list.selected()) {
            Some(1) => Some(Kind::Image),
            Some(2) => Some(Kind::Music),
            Some(3) => Some(Kind::Note),
            Some(4) => Some(Kind::Video),
            _ => None,
        };
        self.sync();
        self.say("正在搜索内容…");
        let form = self.clone();
        let root = self.root.clone();
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let store = Store::from_environment()?;
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>((
                    store.search(&query, kind)?,
                    store.enabled(&root)?,
                ))
            })
            .await;
            if form.cancel.check().is_err() {
                return;
            }
            form.busy.set(false);
            if form.needs_query.get() {
                form.request_search();
                return;
            }
            match result {
                Ok(Ok((answer, enabled))) => form.show_hits(answer, enabled),
                Ok(Err(error)) => form.say(&format!("无法搜索内容：{error}")),
                Err(_) => form.say("无法读取内容索引。"),
            }
            form.sync();
        });
    }

    fn manage(self: &Rc<Self>, revoke: bool) {
        let root = if revoke {
            let Some(root) = self.selected_root() else {
                return;
            };
            root
        } else {
            self.root.clone()
        };
        if self.busy.replace(true) {
            return;
        }
        self.clear();
        self.say_state(if revoke {
            "正在撤销所选文件夹索引…"
        } else {
            "正在后台读取当前文件夹的内容…"
        });
        let (cancel, form) = (self.cancel.clone(), self.clone());
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let mut store = Store::from_environment()?;
                if revoke {
                    store.revoke(&root)?;
                    return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                        "已移除所选文件夹的内容索引。".to_owned(),
                    );
                }
                cancel.check()?;
                store.enable(&root)?;
                let scan = store.rebuild(&root, &cancel)?;
                Ok(format!(
                    "已索引 {} 项 · 复用 {} 项 · 无法读取 {} 项",
                    scan.indexed, scan.reused, scan.skipped
                ))
            })
            .await;
            if form.cancel.check().is_err() {
                return;
            }
            form.busy.set(false);
            match result {
                Ok(Ok(message)) => {
                    form.say_state(&message);
                    if !revoke && let Some(roots) = form.roots.upgrade() {
                        roots.set_active(None);
                    }
                }
                Ok(Err(error)) => form.say_state(&format!("无法更新索引：{error}")),
                Err(_) => form.say_state("无法更新内容索引。"),
            }
            form.request_search();
        });
    }

    fn activate(self: &Rc<Self>) {
        let Some(hit) = self.selected() else { return };
        if device_release::is_preparing(&hit.path()) {
            self.say(device_release::PREPARING);
            return;
        }
        if self.busy.replace(true) {
            return;
        }
        self.sync();
        self.say("正在核对所选内容…");
        let (cancel, gio_cancel, form) =
            (self.cancel.clone(), self.gio_cancel.clone(), self.clone());
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let store = Store::from_environment().map_err(|error| error.to_string())?;
                let pin = store
                    .confirm(&hit, &cancel)
                    .map_err(|error| error.to_string())?;
                let input = pin.clone_input().map_err(|error| error.to_string())?;
                launch_document(&hit.path(), &input, &gio_cancel, || {
                    store.confirm(&hit, &cancel).is_ok()
                })
            })
            .await;
            if form.cancel.check().is_err() {
                return;
            }
            form.busy.set(false);
            match result {
                Ok(Ok(())) => {
                    if let Some(dialog) = form.dialog.upgrade() {
                        dialog.destroy();
                    }
                    return;
                }
                Ok(Err(error)) => form.say(&format!("无法打开结果：{error}")),
                Err(_) => form.say("无法核对所选内容。"),
            }
            if form.needs_query.get() {
                form.request_search();
            } else {
                form.sync();
            }
        });
    }
}

fn row(hit: &Hit) -> gtk::ListBoxRow {
    let kind = match hit.kind {
        Kind::Image => "图片",
        Kind::Music => "音乐",
        Kind::Note => "笔记",
        Kind::Video => "视频",
        Kind::Pdf => "PDF",
        Kind::Code => "代码",
        Kind::Log => "日志",
    };
    let description = format!(
        "{kind} · {} · {}",
        display_path(hit.path().as_os_str()),
        hit.detail
    );
    let body = gtk::Box::new(gtk::Orientation::Vertical, 3);
    body.set_margin_start(10);
    body.set_margin_end(10);
    body.set_margin_top(5);
    body.set_margin_bottom(5);
    let label = |text: &str| {
        gtk::Label::builder()
            .label(text)
            .xalign(0.)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build()
    };
    let detail = label(&description);
    detail.add_css_class("dim-label");
    body.append(&label(&hit.title));
    body.append(&detail);
    gtk::ListBoxRow::builder()
        .child(&body)
        .tooltip_text(&description)
        .build()
}

fn show(window: &gtk::ApplicationWindow, state: &Shared) {
    let root = {
        let mut browser = state.borrow_mut();
        if browser.dialog_open || browser.pending.is_some() || browser.mutation.is_some() {
            return;
        }
        let Some(parent) = &browser.parent else {
            return;
        };
        let root = Root {
            path: browser.path().clone(),
            identity: parent.identity(),
        };
        browser.dialog_open = true;
        root
    };
    let dialog = gtk::Dialog::builder()
        .title("JWM Files · 搜索内容")
        .transient_for(window)
        .modal(true)
        .destroy_with_parent(true)
        .default_width(650)
        .default_height(460)
        .build();
    dialog.set_widget_name("jwm-files-content-search");
    let content = dialog.content_area();
    content.set_margin_top(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    content.set_spacing(9);
    let scope = gtk::Label::builder()
        .label(format!(
            "当前文件夹 · {}",
            display_path(root.path.as_os_str())
        ))
        .xalign(0.)
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .build();
    content.append(&scope);
    let controls = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let index = gtk::Button::with_label("启用并索引当前文件夹");
    controls.append(&index);
    content.append(&controls);
    let authorization = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    authorization.append(&gtk::Label::new(Some("已启用文件夹")));
    let roots = gtk::ComboBoxText::new();
    roots.set_hexpand(true);
    authorization.append(&roots);
    let revoke = gtk::Button::with_label("撤销所选文件夹索引");
    authorization.append(&revoke);
    content.append(&authorization);
    let notice = gtk::Label::builder()
        .label("本机索引会保存可搜索的正文和元数据。")
        .wrap(true)
        .xalign(0.)
        .build();
    notice.add_css_class("dim-label");
    content.append(&notice);
    let filters = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let query = gtk::Entry::new();
    query.set_placeholder_text(Some("搜索文件名、正文和元数据"));
    query.set_hexpand(true);
    let kinds = gtk::DropDown::from_strings(&["全部", "图片", "音乐", "笔记", "视频"]);
    filters.append(&query);
    filters.append(&kinds);
    content.append(&filters);
    let status = gtk::Label::builder().wrap(true).xalign(0.).build();
    content.append(&status);
    let rows = gtk::ListBox::new();
    rows.set_selection_mode(gtk::SelectionMode::Single);
    rows.set_activate_on_single_click(false);
    rows.set_widget_name("jwm-files-content-search-results");
    content.append(
        &gtk::ScrolledWindow::builder()
            .child(&rows)
            .vexpand(true)
            .build(),
    );
    dialog.add_button("关闭", gtk::ResponseType::Close);
    let open = dialog.add_button("打开", OPEN);
    let form = Rc::new(Form {
        dialog: dialog.downgrade(),
        query: query.downgrade(),
        kinds: kinds.downgrade(),
        rows: rows.downgrade(),
        index: index.downgrade(),
        revoke: revoke.downgrade(),
        roots: roots.downgrade(),
        state: notice.downgrade(),
        status: status.downgrade(),
        open: open.downgrade(),
        root,
        hits: RefCell::default(),
        root_choices: RefCell::default(),
        busy: Cell::new(false),
        needs_query: Cell::new(false),
        enabled: Cell::new(false),
        cancel: Cancellation::default(),
        gio_cancel: gio::Cancellable::new(),
    });
    query.connect_changed({
        let form = form.clone();
        move |_| form.request_search()
    });
    kinds.connect_selected_notify({
        let form = form.clone();
        move |_| form.request_search()
    });
    index.connect_clicked({
        let form = form.clone();
        move |_| form.manage(false)
    });
    revoke.connect_clicked({
        let form = form.clone();
        move |_| form.manage(true)
    });
    roots.connect_changed({
        let form = form.clone();
        move |_| form.sync()
    });
    rows.connect_row_selected({
        let form = form.clone();
        move |_, _| form.sync()
    });
    rows.connect_row_activated({
        let form = form.clone();
        move |_, _| form.activate()
    });
    dialog.connect_response({
        let form = form.clone();
        move |dialog, response| {
            if response == OPEN {
                form.activate();
            } else {
                dialog.destroy();
            }
        }
    });
    dialog.connect_destroy({
        let (cancel, gio_cancel, state) = (
            form.cancel.clone(),
            form.gio_cancel.clone(),
            Rc::downgrade(state),
        );
        move |_| {
            cancel.cancel();
            gio_cancel.cancel();
            if let Some(state) = state.upgrade() {
                let mut browser = state.borrow_mut();
                browser.dialog_open = false;
                browser.wake.signal();
            }
        }
    });
    dialog.present();
    query.grab_focus();
    form.request_search();
}
