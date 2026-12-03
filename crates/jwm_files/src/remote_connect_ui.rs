use crate::{remote_docker, remote_location::RemoteLocation};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

struct Discovery {
    entry: gtk::Entry,
    names: gtk::StringList,
    context: gtk::DropDown,
    feedback: gtk::Label,
    results: gtk::Box,
    scroller: gtk::ScrolledWindow,
    dialog_lifetime: gio::Cancellable,
    query: RefCell<Option<gio::Cancellable>>,
    querying_contexts: Cell<bool>,
    suggested: RefCell<Option<String>>,
}

impl Discovery {
    fn context(&self) -> Option<String> {
        let selected = self.context.selected();
        (selected != 0)
            .then(|| self.names.string(selected))
            .flatten()
            .map(|name| name.to_string())
    }

    fn load_contexts(self: &Rc<Self>) {
        if self.names.n_items() > 1 || self.querying_contexts.replace(true) {
            return;
        }
        let (weak, cancel) = (Rc::downgrade(self), self.dialog_lifetime.clone());
        glib::spawn_future_local(async move {
            let result = remote_docker::contexts(&cancel).await;
            if let Some(this) = weak.upgrade().filter(|_| !cancel.is_cancelled()) {
                this.querying_contexts.set(false);
                if let Ok(names) = result {
                    for name in names {
                        this.names.append(&name);
                    }
                }
            }
        });
    }

    fn lookup(self: &Rc<Self>) {
        if let Some(previous) = self.query.take() {
            previous.cancel();
        }
        if let Some(suggested) = self.suggested.take()
            && self.entry.text() == suggested
        {
            self.entry.set_text("");
        }
        self.scroller.set_visible(false);
        while let Some(child) = self.results.first_child() {
            self.results.remove(&child);
        }
        self.feedback.set_text("正在查找 Docker 容器…");
        let context = self.context();
        let cancel = gio::Cancellable::new();
        self.query.replace(Some(cancel.clone()));
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = remote_docker::containers(context.as_deref(), &cancel).await;
            let Some(this) = weak.upgrade().filter(|this| {
                !cancel.is_cancelled() && this.query.borrow().as_ref() == Some(&cancel)
            }) else {
                return;
            };
            this.query.take();
            match result {
                Ok(containers) => this.show_containers(context.as_deref(), containers),
                Err(error) => this
                    .feedback
                    .set_text(&format!("无法查找 Docker 容器：{error}")),
            }
        });
    }

    fn show_containers(self: &Rc<Self>, context: Option<&str>, containers: Vec<String>) {
        self.feedback.set_text(if containers.is_empty() {
            "所选 Docker 环境没有运行中的容器。"
        } else {
            "选择要浏览的容器"
        });
        self.scroller.set_visible(!containers.is_empty());
        let base = context.map_or_else(String::new, |name| format!("{name}@"));
        for name in containers {
            let uri = format!("docker://{base}{name}/");
            let row = gtk::Button::with_label(&name);
            row.set_has_frame(false);
            row.set_tooltip_text(Some(&uri));
            row.connect_clicked({
                let weak = Rc::downgrade(self);
                move |_| {
                    if let Some(this) = weak.upgrade() {
                        this.entry.set_text(&uri);
                        this.entry.grab_focus();
                        this.suggested.replace(Some(uri.clone()));
                    }
                }
            });
            self.results.append(&row);
        }
    }
}

pub(super) fn show(window: &gtk::ApplicationWindow, open: impl Fn(RemoteLocation) + 'static) {
    let dialog = gtk::Dialog::builder()
        .title("连接远程目录")
        .transient_for(window)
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
        .placeholder_text("SSH/SFTP 或 Docker 地址")
        .tooltip_text("ssh://user@host/path 或 docker://context@container/path")
        .activates_default(true)
        .build();
    entry.set_widget_name("jwm-files-remote-address");
    panel.append(&entry);
    let choices = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let names = gtk::StringList::new(&["当前 Docker 设置"]);
    let context = gtk::DropDown::new(Some(names.clone()), gtk::Expression::NONE);
    context.set_hexpand(true);
    context.set_widget_name("jwm-files-docker-context");
    crate::browser_chrome::accessible_text(&context, "Docker 环境", None);
    let list_button = gtk::Button::with_label("查找运行中的 Docker 容器");
    choices.append(&context);
    choices.append(&list_button);
    panel.append(&choices);
    let feedback = gtk::Label::builder().wrap(true).xalign(0.0).build();
    panel.append(&feedback);
    let results = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let scroller = gtk::ScrolledWindow::builder()
        .visible(false)
        .min_content_height(130)
        .child(&results)
        .build();
    panel.append(&scroller);
    let discovery = Rc::new(Discovery {
        entry: entry.clone(),
        names,
        context: context.clone(),
        feedback,
        results,
        scroller,
        dialog_lifetime: gio::Cancellable::new(),
        query: RefCell::new(None),
        querying_contexts: Cell::new(false),
        suggested: RefCell::new(None),
    });
    list_button.connect_clicked({
        let weak = Rc::downgrade(&discovery);
        move |_| {
            if let Some(discovery) = weak.upgrade() {
                discovery.load_contexts();
                discovery.lookup();
            }
        }
    });
    context.connect_selected_notify({
        let weak = Rc::downgrade(&discovery);
        move |_| {
            if let Some(discovery) = weak.upgrade() {
                discovery.lookup();
            }
        }
    });
    discovery.load_contexts();
    dialog.connect_destroy({
        let weak = Rc::downgrade(&discovery);
        move |_| {
            if let Some(discovery) = weak.upgrade() {
                discovery.dialog_lifetime.cancel();
                if let Some(cancel) = discovery.query.take() {
                    cancel.cancel();
                }
            }
        }
    });
    dialog.connect_response(move |dialog, response| {
        if response == gtk::ResponseType::Accept {
            match RemoteLocation::parse(discovery.entry.text().trim()) {
                Some(Ok(location)) => open(location),
                Some(Err(error)) => {
                    discovery.feedback.set_text(error);
                    return;
                }
                None => {
                    discovery
                        .feedback
                        .set_text("请输入 ssh://、sftp:// 或 docker:// 地址。");
                    return;
                }
            }
        }
        dialog.destroy();
    });
    dialog.present();
    entry.grab_focus();
}
