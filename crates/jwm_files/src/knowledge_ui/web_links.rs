use super::{View, clear_rows, error_text};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_content_ui::forms;
use jwm_knowledge::store::{SpaceId, Store, StoreError, WebLink};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

const OPEN: gtk::ResponseType = gtk::ResponseType::Other(1);

struct DialogFields {
    url: gtk::Entry,
    description: gtk::Entry,
    list: gtk::ListBox,
    status: gtk::Label,
    links: RefCell<Vec<WebLink>>,
    busy: Cell<bool>,
}

pub(super) fn button() -> gtk::Button {
    let button = gtk::Button::from_icon_name("insert-link-symbolic");
    button.set_widget_name("jwm-knowledge-web-links");
    button.set_tooltip_text(Some("网页链接"));
    crate::browser_chrome::accessible_text(&button, "网页链接", None);
    button.set_sensitive(false);
    button
}

pub(super) fn connect(view: &Rc<View>) {
    let weak = Rc::downgrade(view);
    view.web_links.connect_clicked(move |_| {
        let Some(view) = weak
            .upgrade()
            .filter(|view| view.pending.borrow().is_none())
        else {
            return;
        };
        if let Some(space) = view.current().and_then(|state| state.space) {
            present(&view, space);
        }
    });
}

fn present(view: &Rc<View>, space: SpaceId) {
    let Some(parent) = view.reader.root().and_downcast::<gtk::Window>() else {
        return;
    };
    let tab = view.displayed.get();
    let title = view.spaces.active_text().unwrap_or_default();
    let dialog = gtk::Dialog::builder()
        .title(format!("网页链接 · {title}"))
        .transient_for(&parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(520)
        .build();
    dialog.set_widget_name("jwm-knowledge-web-links-dialog");
    crate::browser_chrome::style(&dialog);

    let form = forms::Form::new(
        &dialog,
        "web-browser-symbolic",
        &format!("网页链接 · {title}"),
        "保存与当前知识空间相关的参考网页，仅在显式点击时交给系统浏览器打开。",
    );
    let url = entry("jwm-knowledge-web-link-url", "HTTP 或 HTTPS 地址", 4096);
    let description = entry("jwm-knowledge-web-link-description", "说明（可选）", 2048);
    form.field("网址", &url);
    form.field("说明", &description);

    let list = gtk::ListBox::new();
    list.set_widget_name("jwm-knowledge-web-link-list");
    list.add_css_class("jwm-knowledge-list");
    list.set_activate_on_single_click(false);
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .min_content_height(156)
        .vexpand(true)
        .child(&list)
        .build();
    form.root.append(&scroll);
    let status = forms::feedback();
    status.set_widget_name("jwm-knowledge-web-link-status");
    form.root.append(&status);
    dialog.content_area().append(&form.root);
    dialog
        .add_button("保存链接", gtk::ResponseType::Accept)
        .set_widget_name("jwm-knowledge-web-link-save");
    dialog
        .add_button("在浏览器中打开", OPEN)
        .set_widget_name("jwm-knowledge-web-link-open");
    dialog.add_button("关闭", gtk::ResponseType::Close);
    dialog.set_default_response(gtk::ResponseType::Accept);

    let fields = Rc::new(DialogFields {
        url,
        description,
        list,
        status,
        links: RefCell::default(),
        busy: Cell::new(false),
    });
    {
        let dialog = dialog.downgrade();
        let weak = Rc::downgrade(&fields);
        fields.url.connect_changed(move |_| {
            if let (Some(dialog), Some(fields)) = (dialog.upgrade(), weak.upgrade()) {
                fields.sync(&dialog);
            }
        });
    }
    {
        let dialog = dialog.downgrade();
        let weak = Rc::downgrade(&fields);
        fields.list.connect_row_selected(move |_, _| {
            if let (Some(dialog), Some(fields)) = (dialog.upgrade(), weak.upgrade()) {
                fields.sync(&dialog);
            }
        });
    }
    {
        let fields = Rc::downgrade(&fields);
        dialog.connect_close_request(move |_| {
            if fields.upgrade().is_some_and(|fields| fields.busy.get()) {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
    }
    {
        let fields = Rc::clone(&fields);
        let view = Rc::downgrade(view);
        dialog.connect_response(move |dialog, response| {
            if fields.busy.get() {
                return;
            }
            if !matches!(response, gtk::ResponseType::Accept | OPEN) {
                dialog.destroy();
                return;
            }
            if !view.upgrade().is_some_and(|view| {
                view.displayed.get() == tab
                    && view.current().and_then(|state| state.space) == Some(space)
            }) {
                dialog.destroy();
                return;
            }
            if response == OPEN {
                fields.open_in_browser(dialog);
            } else {
                fields.save(dialog, space);
            }
        });
    }
    fields.status.set_text("正在读取网页链接…");
    fields.work(
        &dialog,
        move |store| store.web_links(space),
        |fields, links| {
            let empty = links.is_empty();
            fields.render(links, None);
            fields.status.set_text(if empty {
                "此空间暂无网页链接。"
            } else {
                ""
            });
            fields.url.grab_focus();
        },
    );
    dialog.present();
}

fn entry(name: &str, title: &str, limit: i32) -> gtk::Entry {
    let entry = gtk::Entry::builder()
        .placeholder_text(title)
        .max_length(limit)
        .activates_default(true)
        .build();
    entry.set_widget_name(name);
    crate::browser_chrome::accessible_text(&entry, title, None);
    entry
}

impl DialogFields {
    fn sync(&self, dialog: &gtk::Dialog) {
        let idle = !self.busy.get();
        self.url.set_editable(idle);
        self.description.set_editable(idle);
        self.list.set_sensitive(idle);
        dialog.set_response_sensitive(
            gtk::ResponseType::Accept,
            idle && !self.url.text().trim().is_empty(),
        );
        dialog.set_response_sensitive(gtk::ResponseType::Close, idle);
        dialog.set_response_sensitive(OPEN, idle && self.list.selected_row().is_some());
    }

    fn work<T: Send + 'static>(
        self: &Rc<Self>,
        dialog: &gtk::Dialog,
        operation: impl FnOnce(Store) -> Result<T, StoreError> + Send + 'static,
        done: impl FnOnce(&Self, T) + 'static,
    ) {
        self.busy.set(true);
        self.sync(dialog);
        let dialog = dialog.downgrade();
        let fields = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result =
                gio::spawn_blocking(move || Store::from_environment().and_then(operation)).await;
            let (Some(dialog), Some(fields)) = (dialog.upgrade(), fields.upgrade()) else {
                return;
            };
            fields.busy.set(false);
            fields.sync(&dialog);
            match result {
                Ok(Ok(value)) => done(&fields, value),
                Ok(Err(error)) => fields.status.set_text(&error_text(error)),
                Err(_) => fields.status.set_text("无法读取或保存网页链接。"),
            }
        });
    }

    fn save(self: &Rc<Self>, dialog: &gtk::Dialog, space: SpaceId) {
        let url = self.url.text().to_string();
        let description = self.description.text().to_string();
        self.status.set_text("正在保存网页链接…");
        self.work(
            dialog,
            move |store| store.save_web_link(space, &url, &description),
            |fields, saved| {
                let id = saved.id.clone();
                let mut links = fields.links.take();
                links.retain(|link| link.id != id);
                links.push(saved);
                links.sort_by(|first, second| first.url().cmp(second.url()));
                fields.render(links, Some(&id));
                fields.url.set_text("");
                fields.description.set_text("");
                fields.status.set_text("网页链接已保存。");
            },
        );
    }

    fn render(&self, links: Vec<WebLink>, select: Option<&str>) {
        clear_rows(&self.list);
        for link in &links {
            let row = gtk::ListBoxRow::new();
            let column = gtk::Box::new(gtk::Orientation::Vertical, 2);
            column.set_margin_top(5);
            column.set_margin_bottom(5);
            column.set_margin_start(6);
            column.set_margin_end(6);
            for text in [link.description.as_str(), link.url()] {
                if !text.is_empty() {
                    let label = gtk::Label::builder()
                        .label(text)
                        .xalign(0.0)
                        .ellipsize(gtk::pango::EllipsizeMode::End)
                        .tooltip_text(text)
                        .build();
                    column.append(&label);
                }
            }
            row.set_child(Some(&column));
            self.list.append(&row);
            if select == Some(link.id.as_str()) {
                self.list.select_row(Some(&row));
            }
        }
        self.links.replace(links);
    }

    fn open_in_browser(&self, dialog: &gtk::Dialog) {
        let Some(row) = self.list.selected_row() else {
            return;
        };
        let links = self.links.borrow();
        let Some(link) = links.get(row.index() as usize) else {
            return;
        };
        let context = gtk::prelude::WidgetExt::display(dialog).app_launch_context();
        let status = self.status.downgrade();
        gio::AppInfo::launch_default_for_uri_async(
            link.url(),
            Some(&context),
            gio::Cancellable::NONE,
            move |result| {
                if let Some(status) = status.upgrade() {
                    match result {
                        Ok(()) => status.set_text("已交给浏览器打开。"),
                        Err(error) => status.set_text(&format!("无法打开网页链接：{error}")),
                    }
                }
            },
        );
    }
}
