use crate::{
    remote_location::{RemoteEntry, RemoteEntryKind},
    remote_row_model::{Projection, RemoteRowModel, Snapshot, is_hidden},
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

pub(super) struct RemoteView {
    pub(super) widget: gtk::Box,
    list: gtk::ListView,
    entries: RemoteRowModel,
    selection: gtk::SingleSelection,
    has_listing: Cell<bool>,
    search_bar: gtk::Box,
    search_entry: gtk::SearchEntry,
    search_pending: RefCell<Option<gio::Cancellable>>,
    empty: gtk::Label,
    loading: gtk::Box,
    loading_message: gtk::Label,
    spinner: gtk::Spinner,
    cancel: gtk::Button,
}

impl Drop for RemoteView {
    fn drop(&mut self) {
        self.cancel_search();
    }
}

impl RemoteView {
    pub(super) fn new() -> Rc<Self> {
        let entries = RemoteRowModel::new();
        let selection = gtk::SingleSelection::new(Some(entries.clone()));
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
        let search_entry = gtk::SearchEntry::builder()
            .hexpand(true)
            .placeholder_text("按名称筛选此远程目录")
            .build();
        search_entry.set_widget_name("jwm-files-remote-search");
        crate::browser_chrome::accessible_text(&search_entry, "筛选名称", Some("Esc 关闭"));
        let search_close = gtk::Button::from_icon_name("window-close-symbolic");
        search_close.set_tooltip_text(Some("关闭筛选（Esc）"));
        crate::browser_chrome::accessible_text(&search_close, "关闭筛选", Some("Esc"));
        let search_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        search_bar.set_margin_start(8);
        search_bar.set_margin_end(8);
        search_bar.set_margin_top(6);
        search_bar.set_margin_bottom(4);
        search_bar.set_visible(false);
        search_bar.append(&search_entry);
        search_bar.append(&search_close);
        widget.append(&search_bar);
        widget.append(&loading);
        widget.append(&pane);

        let this = Rc::new(Self {
            widget,
            list,
            entries,
            selection,
            has_listing: Cell::new(false),
            search_bar,
            search_entry,
            search_pending: RefCell::new(None),
            empty,
            loading,
            loading_message: notice,
            spinner,
            cancel,
        });
        this.install_search(&search_close);
        this
    }

    pub(super) fn set_entries(self: &Rc<Self>, snapshot: Snapshot, show_hidden: bool) {
        self.cancel_search();
        self.has_listing.set(true);
        self.selection.set_selected(gtk::INVALID_LIST_POSITION);
        self.entries.replace(snapshot, show_hidden);
        self.update_empty();
        if self.search_bar.is_visible() {
            self.search();
        }
    }

    pub(super) fn set_show_hidden(&self, show_hidden: bool) {
        if self.entries.show_hidden() != show_hidden {
            self.change_projection(|| self.entries.set_show_hidden(show_hidden));
        }
        self.update_empty();
    }

    pub(super) fn clear(&self) {
        self.cancel_search();
        self.search_bar.set_visible(false);
        self.search_entry.set_text("");
        self.has_listing.set(false);
        self.selection.set_selected(gtk::INVALID_LIST_POSITION);
        self.entries
            .replace(Snapshot::default(), self.entries.show_hidden());
        self.update_empty();
    }

    pub(super) fn has_listing(&self) -> bool {
        self.has_listing.get()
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
        let (entries, loading) = (self.entries.clone(), self.loading.downgrade());
        self.list.connect_activate(move |_, position| {
            if loading
                .upgrade()
                .is_some_and(|loading| !loading.is_visible())
                && let Some(entry) = entries.entry(position)
            {
                on_activate(entry);
            }
        });
    }

    pub(super) fn selected(&self) -> Option<RemoteEntry> {
        if self.loading.is_visible() {
            return None;
        }
        self.entries.entry(self.selection.selected())
    }

    pub(super) fn focus(&self) {
        self.list.grab_focus();
    }

    pub(super) fn open_search(self: &Rc<Self>) {
        self.search_bar.set_visible(true);
        self.search_entry.grab_focus();
    }

    fn install_search(self: &Rc<Self>, close: &gtk::Button) {
        let weak = Rc::downgrade(self);
        self.search_entry.connect_changed(move |_| {
            if let Some(this) = weak.upgrade() {
                this.cancel_search();
            }
        });
        let weak = Rc::downgrade(self);
        self.search_entry.connect_search_changed(move |_| {
            if let Some(this) = weak.upgrade() {
                this.search();
            }
        });
        let weak = Rc::downgrade(self);
        close.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.close_search();
            }
        });
        let escape = gtk::EventControllerKey::new();
        escape.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        escape.connect_key_pressed(move |_, key, _, _| {
            if key == gtk::gdk::Key::Escape
                && let Some(this) = weak.upgrade().filter(|this| this.search_bar.is_visible())
            {
                this.close_search();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        self.widget.add_controller(escape);
    }

    fn change_projection(&self, change: impl FnOnce()) {
        let selected = self.entries.source_position(self.selection.selected());
        // GtkSingleSelection can search replaced positions for its old object.
        // Remap the selected source index without constructing those rows.
        self.selection.set_selected(gtk::INVALID_LIST_POSITION);
        change();
        if let Some(position) = selected.and_then(|index| self.entries.display_position(index)) {
            self.selection.set_selected(position);
        }
    }

    fn apply_filter(&self, filter: Option<Projection>) {
        if filter.is_some() || self.entries.is_filtered() {
            self.change_projection(|| self.entries.set_filter(filter));
            self.update_empty();
        }
    }

    fn close_search(&self) {
        self.search_bar.set_visible(false);
        self.search_entry.set_text("");
        self.cancel_search();
        self.apply_filter(None);
        self.focus();
    }

    fn cancel_search(&self) {
        if let Some(cancel) = self.search_pending.take() {
            cancel.cancel();
        }
    }

    fn search(self: &Rc<Self>) {
        if !self.search_bar.is_visible() || !self.has_listing() {
            return;
        }
        self.cancel_search();
        let text = self.search_entry.text();
        if text.trim().is_empty() {
            self.apply_filter(None);
            return;
        }
        let source = self.entries.search_source();
        let cancel = gio::Cancellable::new();
        self.search_pending.replace(Some(cancel.clone()));
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let worker_cancel = cancel.clone();
            let result =
                gio::spawn_blocking(move || Projection::matching(&source, &text, &worker_cancel))
                    .await;
            let Some(this) = weak.upgrade() else {
                return;
            };
            if this.search_pending.borrow().as_ref() != Some(&cancel) {
                return;
            }
            this.search_pending.take();
            if let Ok(Some(filter)) = result {
                this.apply_filter(Some(filter));
            }
        });
    }

    fn update_empty(&self) {
        self.empty.set_text(if self.entries.is_empty() {
            "此文件夹为空"
        } else if self.entries.is_filtered() {
            "没有匹配的项目"
        } else {
            "没有可见项目"
        });
        self.empty.set_visible(
            self.has_listing.get() && !self.loading.is_visible() && self.entries.n_items() == 0,
        );
    }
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
