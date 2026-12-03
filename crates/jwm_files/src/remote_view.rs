use crate::{
    remote_location::{RemoteEntry, RemoteEntryKind},
    remote_row_model::{Projection, RemoteRowModel, Snapshot, is_hidden},
    selection::positions,
};
use gtk4::{self as gtk, gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

#[derive(Clone)]
pub(super) struct ViewState {
    snapshot: Snapshot,
    position: Position,
    search: Option<SearchState>,
}

impl ViewState {
    pub(super) fn weight_bytes(&self) -> usize {
        let selected = self
            .position
            .selected
            .len()
            .saturating_mul(size_of::<u32>());
        let search = self.search.as_ref().map_or(0, |search| {
            search.text.capacity().saturating_add(
                search
                    .projection
                    .as_ref()
                    .map_or(0, |rows| rows.weight_bytes()),
            )
        });
        size_of::<Self>()
            .saturating_add(self.snapshot.weight_bytes())
            .saturating_add(selected)
            .saturating_add(search)
    }
}

#[derive(Clone, Default)]
struct Position {
    // Source indices belong to the matching immutable snapshot.
    selected: Arc<[u32]>,
    scroll: f64,
}

#[derive(Clone)]
struct SearchState {
    text: String,
    projection: Option<Arc<Projection>>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Listing {
    Unavailable,
    Cached,
    Verified,
}

pub(super) struct RemoteView {
    pub(super) widget: gtk::Box,
    list: gtk::ListView,
    entries: RemoteRowModel,
    selection: gtk::MultiSelection,
    listing: Cell<Listing>,
    scroll: gtk::Adjustment,
    scroll_target: Cell<Option<f64>>,
    scroll_tick: RefCell<Option<gtk::TickCallbackId>>,
    search_bar: gtk::Box,
    search_entry: gtk::SearchEntry,
    search_pending: RefCell<Option<gio::Cancellable>>,
    applied_search: RefCell<Option<String>>,
    empty: gtk::Label,
    loading: gtk::Box,
    loading_message: gtk::Label,
    spinner: gtk::Spinner,
    cancel: gtk::Button,
}

impl Drop for RemoteView {
    fn drop(&mut self) {
        self.cancel_search();
        self.cancel_scroll();
    }
}

impl RemoteView {
    pub(super) fn new() -> Rc<Self> {
        let entries = RemoteRowModel::new();
        let selection = gtk::MultiSelection::new(Some(entries.clone()));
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
            listing: Cell::new(Listing::Unavailable),
            scroll: scroller.vadjustment(),
            scroll_target: Cell::new(None),
            scroll_tick: RefCell::new(None),
            search_bar,
            search_entry,
            search_pending: RefCell::new(None),
            applied_search: RefCell::new(None),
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
        self.reset_requests();
        self.replace_entries(snapshot, show_hidden, Listing::Verified, None);
        self.restore_position(&Position::default(), None);
    }

    pub(super) fn refresh_entries(self: &Rc<Self>, snapshot: Snapshot, show_hidden: bool) {
        let previous = self.entries.snapshot();
        let position = self.position();
        self.reset_requests();
        self.replace_entries(snapshot, show_hidden, Listing::Verified, None);
        self.restore_position(&position, Some(&previous));
    }

    pub(super) fn capture(&self) -> Option<ViewState> {
        self.has_listing().then(|| {
            let search = self.search_bar.is_visible().then(|| {
                let text = self.search_entry.text().to_string();
                let projection = (self.applied_search.borrow().as_ref() == Some(&text))
                    .then(|| self.entries.projection())
                    .flatten();
                SearchState { text, projection }
            });
            ViewState {
                snapshot: self.entries.snapshot(),
                position: self.position(),
                search,
            }
        })
    }

    pub(super) fn show_cached(self: &Rc<Self>, view: &ViewState, show_hidden: bool) {
        self.reset_requests();
        self.listing.set(Listing::Unavailable);
        self.search_bar.set_visible(view.search.is_some());
        self.search_entry
            .set_text(view.search.as_ref().map_or("", |search| &search.text));
        let projection = view.search.as_ref().and_then(|search| {
            let projection = search.projection.clone()?;
            self.applied_search.replace(Some(search.text.clone()));
            Some(projection)
        });
        self.replace_entries(
            view.snapshot.clone(),
            show_hidden,
            Listing::Cached,
            projection,
        );
        self.restore_position(&view.position, None);
    }

    fn replace_entries(
        &self,
        snapshot: Snapshot,
        show_hidden: bool,
        listing: Listing,
        projection: Option<Arc<Projection>>,
    ) {
        self.listing.set(listing);
        self.selection.unselect_all();
        self.entries.replace(snapshot, show_hidden, projection);
        self.update_empty();
    }

    pub(super) fn set_show_hidden(&self, show_hidden: bool) {
        if self.entries.show_hidden() != show_hidden {
            self.change_projection(|| self.entries.set_show_hidden(show_hidden));
        }
        self.update_empty();
    }

    pub(super) fn clear(&self) {
        self.reset_requests();
        self.search_bar.set_visible(false);
        self.search_entry.set_text("");
        self.replace_entries(
            Snapshot::default(),
            self.entries.show_hidden(),
            Listing::Unavailable,
            None,
        );
    }

    pub(super) fn has_listing(&self) -> bool {
        self.listing.get() == Listing::Verified
    }

    pub(super) fn mark_stale(&self) {
        if self.has_listing() {
            self.listing.set(Listing::Cached);
        }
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

    pub(super) fn connect_activate(self: &Rc<Self>, on_activate: impl Fn(RemoteEntry) + 'static) {
        let weak = Rc::downgrade(self);
        self.list.connect_activate(move |_, position| {
            if let Some(this) = weak.upgrade()
                && this.can_activate()
                && let Some(entry) = this.entries.entry(position)
            {
                on_activate(entry);
            }
        });
    }

    pub(super) fn selected(&self) -> Option<RemoteEntry> {
        if !self.can_activate() {
            return None;
        }
        self.entries.entry(self.selection.selection().minimum())
    }

    pub(super) fn selected_entries(&self) -> Vec<RemoteEntry> {
        if !self.can_activate() {
            return Vec::new();
        }
        self.entries
            .entries_at(positions(&self.selection.selection()))
    }

    pub(super) fn selected_count(&self) -> u64 {
        self.selection.selection().size()
    }

    fn can_activate(&self) -> bool {
        self.has_listing() && !self.loading.is_visible()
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
                this.cancel_scroll();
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
        let selected = self.selected_sources();
        self.selection.unselect_all();
        change();
        self.select_projected(
            selected
                .into_iter()
                .filter_map(|index| self.entries.display_position(index)),
        );
    }

    fn selected_sources(&self) -> Vec<u32> {
        positions(&self.selection.selection())
            .filter_map(|position| self.entries.source_position(position))
            .collect()
    }

    fn select_projected(&self, positions: impl Iterator<Item = u32>) {
        let selected = gtk::Bitset::new_empty();
        for position in positions {
            selected.add(position);
        }
        if !selected.is_empty() {
            self.selection.set_selection(&selected, &selected);
        }
    }

    fn position(&self) -> Position {
        Position {
            selected: self.selected_sources().into(),
            scroll: self
                .scroll_target
                .get()
                .unwrap_or_else(|| self.scroll.value()),
        }
    }

    fn restore_position(self: &Rc<Self>, position: &Position, previous: Option<&Snapshot>) {
        self.select_projected(position.selected.iter().filter_map(|&source| {
            if let Some(previous) = previous {
                let entry = previous.entry(source)?;
                self.entries.matching_position(&entry.name, entry.kind)
            } else {
                self.entries.display_position(source)
            }
        }));
        self.scroll_target.set(Some(position.scroll));
        if !self.search() {
            self.schedule_scroll();
        }
    }

    fn schedule_scroll(self: &Rc<Self>) {
        if self.scroll_target.get().is_none() || self.scroll_tick.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let first_tick = Cell::new(true);
        let tick = self.list.add_tick_callback(move |_, _| {
            let Some(this) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            // Wait through an allocation so the adjustment uses the new model range.
            if first_tick.replace(false) {
                return glib::ControlFlow::Continue;
            }
            this.scroll_tick.take();
            if let Some(target) = this.scroll_target.take() {
                this.scroll.set_value(target);
            }
            glib::ControlFlow::Break
        });
        self.scroll_tick.replace(Some(tick));
    }

    fn cancel_scroll(&self) {
        self.scroll_target.set(None);
        if let Some(tick) = self.scroll_tick.take() {
            tick.remove();
        }
    }

    fn reset_requests(&self) {
        self.cancel_scroll();
        self.cancel_search();
        self.applied_search.take();
    }

    fn apply_filter(&self, filter: Option<Arc<Projection>>) {
        if filter.is_some() || self.entries.is_filtered() {
            self.change_projection(|| self.entries.set_filter(filter));
            self.update_empty();
        }
    }

    fn close_search(&self) {
        self.search_bar.set_visible(false);
        self.search_entry.set_text("");
        self.reset_requests();
        self.apply_filter(None);
        self.focus();
    }

    fn cancel_search(&self) {
        if let Some(cancel) = self.search_pending.take() {
            cancel.cancel();
        }
    }

    fn search(self: &Rc<Self>) -> bool {
        if !self.search_bar.is_visible() || self.listing.get() == Listing::Unavailable {
            return false;
        }
        let text = self.search_entry.text().to_string();
        if text.trim().is_empty() {
            self.applied_search.take();
            self.apply_filter(None);
            return false;
        }
        if self.applied_search.borrow().as_ref() == Some(&text) {
            return false;
        }
        if self.search_pending.borrow().is_some() {
            return true;
        }
        let source = self.entries.search_source();
        let cancel = gio::Cancellable::new();
        self.search_pending.replace(Some(cancel.clone()));
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let worker_cancel = cancel.clone();
            let result = gio::spawn_blocking(move || {
                let matching = Projection::matching(&source, &text, &worker_cancel);
                (text, matching)
            })
            .await;
            let Some(this) = weak.upgrade() else {
                return;
            };
            if this.search_pending.borrow().as_ref() != Some(&cancel) {
                return;
            }
            this.search_pending.take();
            if let Ok((text, Some(filter))) = result {
                this.applied_search.replace(Some(text));
                this.apply_filter(Some(Arc::new(filter)));
            }
            this.schedule_scroll();
        });
        true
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
            self.listing.get() != Listing::Unavailable
                && !self.loading.is_visible()
                && self.entries.n_items() == 0,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        ffi::OsString,
        os::unix::ffi::OsStringExt,
        time::{Duration, Instant},
    };

    fn until(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready() {
            assert!(Instant::now() < deadline, "remote view did not settle");
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn listing(selected: &OsString, insert: bool) -> Snapshot {
        let entry = |name, kind| RemoteEntry {
            name,
            kind,
            size: None,
        };
        let mut entries: Vec<_> = (0..120)
            .map(|index| {
                let kind = if insert && index == 73 {
                    RemoteEntryKind::Symlink
                } else {
                    RemoteEntryKind::File
                };
                entry(format!("target-row-{index:03}").into(), kind)
            })
            .collect();
        entries.push(entry(selected.clone(), RemoteEntryKind::File));
        entries.push(entry("other-name".into(), RemoteEntryKind::File));
        entries.push(entry(".target-hidden".into(), RemoteEntryKind::File));
        if insert {
            entries.push(entry("earlier-target-row".into(), RemoteEntryKind::File));
        }
        Snapshot::new(entries)
    }

    #[test]
    #[ignore = "requires a private GTK display"]
    fn cached_view_restores_filter_selection_and_scroll_after_verification() {
        gtk::init().unwrap();
        let view = RemoteView::new();
        let window = gtk::Window::builder()
            .default_width(500)
            .default_height(280)
            .child(&view.widget)
            .build();
        let wanted = OsString::from_vec(b"target-row-040-\xff\n".to_vec());
        view.set_entries(listing(&wanted, false), false);
        window.present();
        view.open_search();
        view.search_entry.set_text("target");
        until(|| {
            view.entries.n_items() == 121
                && view.scroll_target.get().is_none()
                && view.scroll.upper() > 1000.0
        });
        let find_row = |name: &OsString| {
            view.entries
                .matching_position(name, RemoteEntryKind::File)
                .unwrap()
        };
        let retained = OsString::from("target-row-051");
        let changed_kind = OsString::from("target-row-073");
        let hidden = OsString::from(".target-hidden");
        let selected_names = || {
            view.selected_entries()
                .into_iter()
                .map(|entry| entry.name)
                .collect::<Vec<_>>()
        };
        let row = find_row(&wanted);
        view.selection.select_item(row, true);
        view.selection.select_item(find_row(&retained), false);
        view.selection.select_item(find_row(&changed_kind), false);
        view.set_show_hidden(true);
        view.selection.select_item(find_row(&hidden), false);
        assert_eq!(view.selected_entries().len(), 4);
        view.set_show_hidden(false);
        assert_eq!(
            selected_names(),
            [wanted.clone(), retained.clone(), changed_kind.clone()]
        );
        view.scroll.set_value(600.0);
        let offset = view.scroll.value();
        assert!(offset > 0.0);
        let cached = view.capture().unwrap();
        assert!(cached.weight_bytes() > 100 * size_of::<RemoteEntry>());
        assert!(cached.search.as_ref().unwrap().projection.is_some());

        view.clear();
        view.show_cached(&cached, false);
        assert_eq!(view.entries.n_items(), 121);
        assert!(view.search_bar.is_visible());
        assert_eq!(view.search_entry.text(), "target");
        assert_eq!(view.selection.selection().size(), 3);
        assert!(view.selection.is_selected(row));
        assert!(!view.has_listing());
        assert!(view.capture().is_none());
        assert!(view.selected().is_none());
        assert!(view.selected_entries().is_empty());
        let activated = Rc::new(Cell::new(false));
        view.connect_activate({
            let activated = activated.clone();
            move |_| activated.set(true)
        });
        view.list.emit_by_name::<()>("activate", &[&row]);
        assert!(!activated.get());

        // Verification may complete before the cached list allocates.
        view.refresh_entries(listing(&wanted, true), false);
        until(|| {
            view.entries.n_items() == 122
                && view.scroll_target.get().is_none()
                && (view.scroll.value() - offset).abs() <= 1.0
        });
        assert!(view.has_listing());
        assert_eq!(view.selected().unwrap().name, wanted);
        assert_eq!(selected_names(), [wanted.clone(), retained.clone()]);
        assert!(view.selection.is_selected(row + 1));
        view.list.emit_by_name::<()>("activate", &[&(row + 1)]);
        assert!(activated.get());

        // Filtering retained rows does not redirect selection to a different row.
        view.search_entry.set_text("target-row-051");
        until(|| view.entries.n_items() == 1);
        assert_eq!(selected_names(), [retained]);
        view.search_entry.set_text("target");
        until(|| view.entries.n_items() == 122);
        assert_eq!(view.selected_entries().len(), 1);

        // An old tab's pending scroll restore must not affect a later listing.
        view.show_cached(&cached, false);
        assert!(view.scroll_tick.borrow().is_some());
        view.clear();
        assert!(view.scroll_tick.borrow().is_none());
        view.set_entries(listing(&wanted, true), true);
        until(|| view.scroll_target.get().is_none() && view.scroll.value() == 0.0);
        assert!(view.selected().is_none());
        assert!(!view.search_bar.is_visible());
        window.close();
    }
}
