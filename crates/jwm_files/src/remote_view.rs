use crate::remote_location::{RemoteEntry, RemoteEntryKind};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{cell::Cell, rc::Rc};

pub(super) struct RemoteView {
    pub(super) widget: gtk::Box,
    list: gtk::ListView,
    entries: gio::ListStore,
    visible_entries: gtk::FilterListModel,
    selection: gtk::SingleSelection,
    filter: gtk::CustomFilter,
    show_hidden: Rc<Cell<bool>>,
    has_listing: Cell<bool>,
    empty: gtk::Label,
    loading: gtk::Box,
    loading_message: gtk::Label,
    spinner: gtk::Spinner,
    cancel: gtk::Button,
}

impl RemoteView {
    pub(super) fn new() -> Rc<Self> {
        let entries = gio::ListStore::new::<glib::BoxedAnyObject>();
        let show_hidden = Rc::new(Cell::new(false));
        let filter = gtk::CustomFilter::new({
            let show_hidden = show_hidden.clone();
            move |object| {
                show_hidden.get()
                    || object
                        .downcast_ref::<glib::BoxedAnyObject>()
                        .is_some_and(|row| !is_hidden(&row.borrow::<RemoteEntry>()))
            }
        });
        let visible_entries =
            gtk::FilterListModel::new(Some(entries.clone()), Some(filter.clone()));
        let selection = gtk::SingleSelection::new(Some(visible_entries.clone()));
        selection.set_autoselect(false);
        selection.set_can_unselect(true);
        selection.set_selected(gtk::INVALID_LIST_POSITION);
        let list = gtk::ListView::new(Some(selection.clone()), Some(row_factory()));
        list.set_widget_name("jwm-files-remote-list");
        crate::browser_chrome::accessible_text(&list, "远程目录", None);

        let scroller = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&list)
            .build();
        let empty = gtk::Label::builder()
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .can_target(false)
            .visible(false)
            .build();
        empty.set_widget_name("jwm-files-remote-empty");
        empty.add_css_class("dim-label");
        let pane = gtk::Overlay::new();
        pane.set_child(Some(&scroller));
        pane.add_overlay(&empty);

        let loading = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        loading.set_widget_name("jwm-files-remote-loading");
        loading.set_margin_start(10);
        loading.set_margin_end(10);
        loading.set_margin_top(6);
        loading.set_margin_bottom(6);
        loading.set_visible(false);
        let spinner = gtk::Spinner::new();
        loading.append(&spinner);
        let notice = gtk::Label::builder()
            .label("正在读取远程目录…")
            .xalign(0.0)
            .hexpand(true)
            .build();
        loading.append(&notice);
        let cancel = gtk::Button::with_label("取消");
        cancel.set_widget_name("jwm-files-remote-cancel");
        loading.append(&cancel);

        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.set_widget_name("jwm-files-remote-view");
        widget.append(&loading);
        widget.append(&pane);

        Rc::new(Self {
            widget,
            list,
            entries,
            visible_entries,
            selection,
            filter,
            show_hidden,
            has_listing: Cell::new(false),
            empty,
            loading,
            loading_message: notice,
            spinner,
            cancel,
        })
    }

    pub(super) fn set_entries(&self, mut entries: Vec<RemoteEntry>, show_hidden: bool) {
        entries.sort_unstable_by(|left, right| {
            (left.kind != RemoteEntryKind::Directory)
                .cmp(&(right.kind != RemoteEntryKind::Directory))
                .then_with(|| {
                    left.name
                        .as_encoded_bytes()
                        .cmp(right.name.as_encoded_bytes())
                })
        });
        let rows = entries
            .into_iter()
            .map(glib::BoxedAnyObject::new)
            .collect::<Vec<_>>();
        self.has_listing.set(true);
        self.selection.set_selected(gtk::INVALID_LIST_POSITION);
        self.entries.splice(0, self.entries.n_items(), &rows);
        self.set_show_hidden(show_hidden);
    }

    pub(super) fn set_show_hidden(&self, show_hidden: bool) {
        if self.show_hidden.replace(show_hidden) != show_hidden {
            self.filter.changed(if show_hidden {
                gtk::FilterChange::LessStrict
            } else {
                gtk::FilterChange::MoreStrict
            });
        }
        self.update_empty();
    }

    pub(super) fn clear(&self) {
        self.has_listing.set(false);
        self.entries.remove_all();
        self.update_empty();
    }

    pub(super) fn set_loading(&self, loading: bool) {
        self.loading.set_visible(loading);
        self.spinner.set_spinning(loading);
        self.update_empty();
    }

    pub(super) fn set_loading_message(&self, message: &str) {
        self.loading_message.set_text(message);
    }

    pub(super) fn connect_cancel(&self, cancel: impl Fn() + 'static) {
        self.cancel.connect_clicked(move |_| cancel());
    }

    pub(super) fn connect_activate(&self, on_activate: impl Fn(RemoteEntry) + 'static) {
        let (entries, loading) = (self.visible_entries.clone(), self.loading.downgrade());
        self.list.connect_activate(move |_, position| {
            if loading
                .upgrade()
                .is_some_and(|loading| !loading.is_visible())
                && let Some(entry) = entry_from_item(entries.item(position))
            {
                on_activate(entry);
            }
        });
    }

    pub(super) fn selected(&self) -> Option<RemoteEntry> {
        if self.loading.is_visible() {
            return None;
        }
        entry_from_item(self.selection.selected_item())
    }

    pub(super) fn focus(&self) {
        self.list.grab_focus();
    }

    fn update_empty(&self) {
        self.empty.set_text(if self.entries.n_items() == 0 {
            "此文件夹为空"
        } else {
            "没有可见项目"
        });
        self.empty.set_visible(
            self.has_listing.get()
                && !self.loading.is_visible()
                && self.visible_entries.n_items() == 0,
        );
    }
}

fn is_hidden(entry: &RemoteEntry) -> bool {
    entry.name.as_encoded_bytes().first() == Some(&b'.')
}

fn entry_from_item(item: Option<glib::Object>) -> Option<RemoteEntry> {
    item.and_downcast::<glib::BoxedAnyObject>()
        .map(|row| row.borrow::<RemoteEntry>().clone())
}

fn row_factory() -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, object| {
        let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        row.add_css_class("jwm-file-row");
        let icon = gtk::Image::new();
        icon.set_pixel_size(20);
        icon.set_margin_start(10);
        row.append(&icon);
        let name = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .margin_top(5)
            .margin_bottom(5)
            .build();
        row.append(&name);
        let size = gtk::Label::builder()
            .xalign(1.0)
            .width_chars(12)
            .margin_end(10)
            .build();
        size.add_css_class("dim-label");
        size.add_css_class("jwm-numeric");
        row.append(&size);
        item.set_child(Some(&row));
    });
    factory.connect_bind(|_, object| {
        if let Some(item) = object.downcast_ref::<gtk::ListItem>()
            && let (Some(entry), Some(row)) = (
                item.item().and_downcast::<glib::BoxedAnyObject>(),
                item.child(),
            )
        {
            bind_row(&row, &entry.borrow::<RemoteEntry>());
        }
    });
    factory
}

fn bind_row(row: &gtk::Widget, entry: &RemoteEntry) {
    let Some(icon) = row.first_child().and_downcast::<gtk::Image>() else {
        return;
    };
    let Some(name) = icon.next_sibling().and_downcast::<gtk::Label>() else {
        return;
    };
    let Some(size) = name.next_sibling().and_downcast::<gtk::Label>() else {
        return;
    };
    let icon_name = match entry.kind {
        RemoteEntryKind::Directory => "folder-symbolic",
        RemoteEntryKind::File => "text-x-generic-symbolic",
        RemoteEntryKind::Symlink => "emblem-symbolic-link-symbolic",
        RemoteEntryKind::Other => "unknown-symbolic",
    };
    icon.set_icon_name(Some(icon_name));
    let display_name = jwm_file_core::display_native_name(&entry.name);
    name.set_text(&display_name);
    name.set_tooltip_text(Some(&display_name));
    let formatted_size = entry
        .size
        .filter(|_| entry.kind == RemoteEntryKind::File)
        .map(|bytes| glib::format_size_full(bytes, glib::FormatSizeFlags::IEC_UNITS));
    size.set_text(formatted_size.as_deref().unwrap_or_default());
    for (active, class) in [
        (is_hidden(entry), "jwm-entry-hidden"),
        (entry.kind == RemoteEntryKind::Symlink, "jwm-entry-symlink"),
    ] {
        if active {
            row.add_css_class(class);
        } else {
            row.remove_css_class(class);
        }
    }
}
