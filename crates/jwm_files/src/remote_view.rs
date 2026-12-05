use crate::{
    drop_copy_ui::FolderRowTargets,
    primary_list,
    remote_location::{RemoteEntry, RemoteEntryKind},
    remote_row_model::{OrderProjection, Projection, RemoteRowModel, Snapshot, is_hidden},
    selection::positions,
};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::DirectoryOrder;
use std::{
    cell::{Cell, RefCell},
    ffi::{OsStr, OsString},
    rc::{Rc, Weak},
    sync::Arc,
};

#[derive(Clone)]
pub(super) struct ViewState {
    snapshot: Snapshot,
    order: OrderProjection,
    position: Position,
    search: Option<SearchState>,
    listing: Listing,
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
            .saturating_add(self.order.weight_bytes())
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ActionState {
    Unavailable,
    Loading,
    Cached,
    Ready(SelectionActions),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct SelectionActions {
    pub(super) count: u64,
    pub(super) single: Option<RemoteEntryKind>,
    pub(super) download: bool,
}

struct ActionObserver {
    notify: Rc<dyn Fn(ActionState)>,
    last: Cell<ActionState>,
}

#[derive(Clone, Copy)]
enum ScrollTarget {
    Offset(f64),
    Row(u32),
}

struct ContextRow {
    item: glib::WeakRef<gtk::ListItem>,
    bound: glib::Object,
    position: u32,
}

impl ContextRow {
    fn matches(&self, view: &RemoteView) -> bool {
        self.item.upgrade().is_some_and(|item| {
            item.position() == self.position
                && item.item().as_ref() == Some(&self.bound)
                && item
                    .child()
                    .is_some_and(|child| child.is_mapped() && child.is_ancestor(&view.list))
                && view.entries.item(self.position).as_ref() == Some(&self.bound)
        })
    }
}

#[derive(Default)]
struct ContextMenu {
    popup: Option<gtk::PopoverMenu>,
    row: Option<ContextRow>,
    generation: u64,
}

pub(super) struct RemoteView {
    pub(super) widget: gtk::Box,
    list: gtk::ListView,
    headings: primary_list::Headings,
    pane: gtk::Overlay,
    rows: Rc<FolderRowTargets>,
    context: RefCell<ContextMenu>,
    entries: RemoteRowModel,
    desired_order: Cell<DirectoryOrder>,
    selection: gtk::MultiSelection,
    listing: Cell<Listing>,
    action_observer: RefCell<Option<ActionObserver>>,
    updating_actions: Cell<bool>,
    scroll: gtk::Adjustment,
    scroll_target: Cell<Option<ScrollTarget>>,
    scroll_tick: RefCell<Option<gtk::TickCallbackId>>,
    named_selection: RefCell<Option<(OsString, RemoteEntryKind)>>,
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
        self.cancel_projection();
        self.cancel_scroll();
        if let Some(popup) = self.context.get_mut().popup.take()
            && popup.parent().is_some()
        {
            popup.unparent();
        }
    }
}

impl RemoteView {
    pub(super) fn new() -> Rc<Self> {
        let entries = RemoteRowModel::new();
        let selection = gtk::MultiSelection::new(Some(entries.clone()));
        let list = gtk::ListView::new(Some(selection.clone()), None::<gtk::ListItemFactory>);
        list.set_widget_name("jwm-files-remote-list");
        crate::browser_chrome::accessible_text(&list, "远程目录", None);

        let scroller = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .child(&list)
            .build();
        let headings = primary_list::headings();
        headings.align_with(&scroller);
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
        widget.append(&headings.widget);
        widget.append(&pane);

        let this = Rc::new(Self {
            widget,
            list,
            headings,
            pane,
            rows: Rc::new(FolderRowTargets::default()),
            context: RefCell::new(ContextMenu::default()),
            entries,
            desired_order: Cell::new(DirectoryOrder::default()),
            selection,
            listing: Cell::new(Listing::Unavailable),
            action_observer: RefCell::new(None),
            updating_actions: Cell::new(false),
            scroll: scroller.vadjustment(),
            scroll_target: Cell::new(None),
            scroll_tick: RefCell::new(None),
            named_selection: RefCell::new(None),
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
        this.list
            .set_factory(Some(&row_factory(this.rows.clone(), Rc::downgrade(&this))));
        this.install_search(&search_close);
        this.install_context();
        this
    }

    pub(super) fn set_details(&self, details: bool) {
        if self.headings.widget.get_visible() != details {
            self.close_context();
            self.headings.widget.set_visible(details);
        }
    }

    pub(super) fn bind_order(&self, action: &gio::SimpleAction) {
        self.headings.bind_order(action);
    }

    pub(super) fn order(&self) -> DirectoryOrder {
        self.desired_order.get()
    }

    pub(super) fn set_order(self: &Rc<Self>, order: DirectoryOrder) {
        if self.desired_order.replace(order) != order {
            self.cancel_projection();
            self.update_projection();
        }
    }

    pub(super) fn set_entries(
        self: &Rc<Self>,
        snapshot: Snapshot,
        order: OrderProjection,
        show_hidden: bool,
    ) {
        self.update_actions_after(|| {
            self.reset_requests();
            self.search_bar.set_visible(false);
            self.search_entry.set_text("");
            self.replace_entries(snapshot, show_hidden, Listing::Verified, order, None);
            self.restore_position(&Position::default(), None);
        });
    }

    pub(super) fn refresh_entries(
        self: &Rc<Self>,
        snapshot: Snapshot,
        order: OrderProjection,
        show_hidden: bool,
    ) {
        self.update_actions_after(|| {
            let previous = self.entries.snapshot();
            let position = self.position();
            self.reset_requests();
            self.replace_entries(snapshot, show_hidden, Listing::Verified, order, None);
            self.restore_position(&position, Some(&previous));
        });
    }

    pub(super) fn capture(&self) -> Option<ViewState> {
        if self.has_listing() {
            self.capture_displayed()
        } else {
            None
        }
    }

    pub(super) fn capture_displayed(&self) -> Option<ViewState> {
        let listing = self.listing.get();
        if listing == Listing::Unavailable {
            return None;
        }
        let search = self.search_bar.is_visible().then(|| {
            let text = self.search_entry.text().to_string();
            let projection = (self.applied_search.borrow().as_ref() == Some(&text))
                .then(|| self.entries.projection())
                .flatten();
            SearchState { text, projection }
        });
        Some(ViewState {
            snapshot: self.entries.snapshot(),
            order: self.entries.ordering(),
            position: self.position(),
            search,
            listing,
        })
    }

    pub(super) fn show_cached(self: &Rc<Self>, view: &ViewState, show_hidden: bool) {
        self.restore_state(view, show_hidden, Listing::Cached);
    }

    pub(super) fn restore_displayed(self: &Rc<Self>, view: &ViewState, show_hidden: bool) {
        self.restore_state(view, show_hidden, view.listing);
    }

    fn restore_state(self: &Rc<Self>, view: &ViewState, show_hidden: bool, listing: Listing) {
        self.update_actions_after(|| {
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
                listing,
                view.order.clone(),
                projection,
            );
            self.restore_position(&view.position, None);
        });
    }

    fn replace_entries(
        &self,
        snapshot: Snapshot,
        show_hidden: bool,
        listing: Listing,
        order: OrderProjection,
        projection: Option<Arc<Projection>>,
    ) {
        self.close_context();
        self.listing.set(listing);
        self.selection.unselect_all();
        self.entries
            .replace(snapshot, show_hidden, order, projection);
        self.update_empty();
    }

    pub(super) fn set_show_hidden(&self, show_hidden: bool) {
        if self.entries.show_hidden() != show_hidden {
            self.change_projection(|| self.entries.set_show_hidden(show_hidden));
        }
        self.update_empty();
    }

    pub(super) fn clear(&self) {
        self.update_actions_after(|| {
            self.reset_requests();
            self.search_bar.set_visible(false);
            self.search_entry.set_text("");
            self.replace_entries(
                Snapshot::default(),
                self.entries.show_hidden(),
                Listing::Unavailable,
                OrderProjection::default(),
                None,
            );
        });
    }

    pub(super) fn has_listing(&self) -> bool {
        self.listing.get() == Listing::Verified
    }

    pub(super) fn mark_stale(&self) {
        if self.has_listing() {
            self.listing.set(Listing::Cached);
            self.cancel_named_selection();
            self.close_context();
            self.notify_action_state();
        }
    }

    pub(super) fn set_loading(&self, loading: bool) {
        self.loading.set_visible(loading);
        if loading {
            self.cancel_named_selection();
            self.close_context();
        }
        self.spinner.set_spinning(loading);
        self.update_empty();
        self.notify_action_state();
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

    pub(super) fn connect_action_state(&self, notify: impl Fn(ActionState) + 'static) {
        let state = self.action_state();
        let notify = Rc::new(notify);
        self.action_observer.replace(Some(ActionObserver {
            notify: notify.clone(),
            last: Cell::new(state),
        }));
        notify(state);
    }

    fn update_actions_after(&self, update: impl FnOnce()) {
        let updating = self.updating_actions.replace(true);
        update();
        self.updating_actions.set(updating);
        self.notify_action_state();
    }

    fn notify_action_state(&self) {
        if self.updating_actions.get() {
            return;
        }
        let (notify, state) = {
            let observer = self.action_observer.borrow();
            let Some(observer) = observer.as_ref() else {
                return;
            };
            let state = self.action_state();
            if observer.last.replace(state) == state {
                return;
            }
            (observer.notify.clone(), state)
        };
        notify(state);
    }

    fn action_state(&self) -> ActionState {
        if self.loading.get_visible() {
            return ActionState::Loading;
        }
        match self.listing.get() {
            Listing::Unavailable => ActionState::Unavailable,
            Listing::Cached => ActionState::Cached,
            Listing::Verified => {
                ActionState::Ready(self.selection_actions(&self.selection.selection()))
            }
        }
    }

    fn selection_actions(&self, selected: &gtk::Bitset) -> SelectionActions {
        let count = selected.size();
        let single = (count == 1)
            .then(|| {
                self.entries
                    .entry(selected.minimum())
                    .map(|entry| entry.kind)
            })
            .flatten();
        // Workspace validates large sets on submission. Inspecting every
        // selected row here would block keyboard selection in big folders.
        let download = match count {
            0 => false,
            1 => single == Some(RemoteEntryKind::File),
            n if n > jwm_file_core::COPY_BATCH_LIMIT as u64 => true,
            _ => positions(selected).all(|position| {
                self.entries
                    .entry(position)
                    .is_some_and(|entry| entry.kind == RemoteEntryKind::File)
            }),
        };
        SelectionActions {
            count,
            single,
            download,
        }
    }

    pub(super) fn select_named(self: &Rc<Self>, name: &OsStr, kind: RemoteEntryKind) {
        if !self.can_activate() {
            return;
        }
        // A refresh rebuilds the name projection in the background.
        if self.update_projection() {
            self.named_selection.replace(Some((name.to_owned(), kind)));
        } else {
            self.select_visible_name(name, kind);
        }
    }

    fn select_visible_name(self: &Rc<Self>, name: &OsStr, kind: RemoteEntryKind) {
        if let Some(row) = self.entries.matching_position(name, kind) {
            self.selection.select_item(row, true);
            self.scroll_target.set(Some(ScrollTarget::Row(row)));
            self.schedule_scroll();
        }
    }

    fn can_activate(&self) -> bool {
        self.has_listing() && !self.loading.get_visible()
    }

    pub(super) fn focus(&self) {
        self.list.grab_focus();
    }

    pub(super) fn open_search(self: &Rc<Self>) {
        self.search_bar.set_visible(true);
        self.search_entry.grab_focus();
    }

    fn install_context(self: &Rc<Self>) {
        let click = gtk::GestureClick::new();
        click.set_button(gdk::BUTTON_SECONDARY);
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        click.connect_pressed(move |gesture, _, x, y| {
            let Some(view) = weak.upgrade().filter(|view| view.can_activate()) else {
                return;
            };
            let list = view.list.upcast_ref::<gtk::Widget>();
            let item = view
                .pane
                .compute_point(list, &gtk::graphene::Point::new(x as f32, y as f32))
                .and_then(|point| {
                    list.pick(point.x() as f64, point.y() as f64, gtk::PickFlags::DEFAULT)
                })
                .and_then(|hit| view.rows.for_widget(list, &hit));
            let row = match item {
                Some(ref item) => {
                    let Some(row) = view.context_row(item) else {
                        return;
                    };
                    if !view.selection.is_selected(row.position) {
                        view.selection.select_item(row.position, true);
                    }
                    Some(row)
                }
                None => None,
            };
            gesture.set_state(gtk::EventSequenceState::Claimed);
            view.focus();
            view.show_context(
                row.is_some(),
                row,
                gdk::Rectangle::new(x as i32, y as i32, 1, 1),
            );
        });
        self.pane.add_controller(click);

        let keys = gtk::EventControllerKey::new();
        #[cfg(test)]
        keys.set_property("name", "jwm-files-remote-keys");
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            let Some(view) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let modifiers = modifiers & gtk::accelerator_get_default_mod_mask();
            if key == gdk::Key::space && modifiers.is_empty() {
                if view.can_activate() {
                    let _ = view.list.activate_action("win.quick-preview", None);
                }
                return glib::Propagation::Stop;
            }
            if view.can_activate()
                && ((key == gdk::Key::Menu && modifiers.is_empty())
                    || (key == gdk::Key::F10 && modifiers == gdk::ModifierType::SHIFT_MASK))
            {
                view.keyboard_context();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        self.list.add_controller(keys);

        self.pane.connect_unmap({
            let weak = Rc::downgrade(self);
            move |_| {
                if let Some(view) = weak.upgrade() {
                    view.cancel_named_selection();
                    view.close_context();
                }
            }
        });
        self.selection.connect_selection_changed({
            let weak = Rc::downgrade(self);
            move |_, _, _| {
                if let Some(view) = weak.upgrade() {
                    view.cancel_named_selection();
                    view.close_context();
                    view.notify_action_state();
                }
            }
        });
        self.scroll.connect_value_changed({
            let weak = Rc::downgrade(self);
            move |_| {
                if let Some(view) = weak.upgrade() {
                    view.close_context();
                }
            }
        });
    }

    fn context_row(&self, item: &gtk::ListItem) -> Option<ContextRow> {
        let row = ContextRow {
            item: item.downgrade(),
            bound: item.item()?,
            position: item.position(),
        };
        row.matches(self).then_some(row)
    }

    fn keyboard_context(self: &Rc<Self>) {
        let list = self.list.upcast_ref::<gtk::Widget>();
        let selection = self.selection.selection();
        let item = self
            .list
            .root()
            .and_then(|root| root.focus())
            .and_then(|focus| self.rows.for_widget(list, &focus))
            .filter(|item| selection.is_empty() || selection.contains(item.position()))
            .or_else(|| self.rows.realized_position(list, selection.minimum()));
        let row = item.as_ref().and_then(|item| self.context_row(item));
        if selection.is_empty()
            && let Some(row) = &row
        {
            self.selection.select_item(row.position, true);
        }
        let anchor = item
            .and_then(|item| item.child()?.compute_bounds(&self.pane))
            .map_or_else(
                || gdk::Rectangle::new(8, 8, 1, 1),
                |bounds| gdk::Rectangle::new(bounds.x() as i32, bounds.y() as i32, 1, 1),
            );
        self.show_context(!self.selection.selection().is_empty(), row, anchor);
    }

    fn show_context(self: &Rc<Self>, rows: bool, row: Option<ContextRow>, anchor: gdk::Rectangle) {
        self.close_context();
        if !self.can_activate()
            || !self.list.is_mapped()
            || row.as_ref().is_some_and(|row| !row.matches(self))
        {
            return;
        }
        let selected = self.selection.selection().copy();
        let commands = if rows {
            let SelectionActions {
                count,
                single,
                download,
            } = self.selection_actions(&selected);
            row_commands(
                single,
                download,
                download && count <= jwm_file_core::COPY_BATCH_LIMIT as u64,
            )
        } else {
            folder_commands()
        };
        let popup = self.context_popup();
        let generation = {
            let mut context = self.context.borrow_mut();
            context.row = row;
            context.generation
        };
        let menu = gio::Menu::new();
        let actions = gio::SimpleActionGroup::new();
        for section in commands {
            let items = gio::Menu::new();
            for (name, label) in section {
                items.append(Some(label), Some(&format!("remote-menu.{name}")));
                let action = gio::SimpleAction::new(name, None);
                let (weak, selected) = (Rc::downgrade(self), selected.clone());
                action.connect_activate(move |_, _| {
                    let Some(view) = weak.upgrade() else {
                        return;
                    };
                    let valid = {
                        let context = view.context.borrow();
                        context.generation == generation
                            && context.row.as_ref().is_none_or(|row| row.matches(&view))
                    };
                    if !valid || !view.context_is_current(&selected) {
                        return;
                    }
                    view.close_context();
                    view.focus();
                    if view.context.borrow().generation == generation.wrapping_add(1)
                        && view.context_is_current(&selected)
                    {
                        let _ = view.list.activate_action(&format!("win.{name}"), None);
                    }
                });
                actions.add_action(&action);
            }
            menu.append_section(None, &items);
        }
        popup.insert_action_group("remote-menu", Some(&actions));
        popup.set_menu_model(Some(&menu));
        popup.set_pointing_to(Some(&anchor));
        popup.popup();
    }

    fn context_is_current(&self, selected: &gtk::Bitset) -> bool {
        self.can_activate() && self.list.is_mapped() && selected.equals(&self.selection.selection())
    }

    fn context_popup(self: &Rc<Self>) -> gtk::PopoverMenu {
        if let Some(popup) = self.context.borrow().popup.as_ref() {
            return popup.clone();
        }
        let popup = gtk::PopoverMenu::from_model(None::<&gio::Menu>);
        popup.set_widget_name("jwm-files-remote-context-menu");
        popup.set_parent(&self.pane);
        let weak = Rc::downgrade(self);
        popup.connect_closed(move |_| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            let generation = view.context.borrow().generation;
            let weak = weak.clone();
            // GTK can close the menu before it dispatches the clicked action.
            glib::idle_add_local_once(move || {
                if let Some(view) = weak.upgrade() {
                    let context = view.context.borrow();
                    let cleared = context.generation == generation
                        && context
                            .popup
                            .as_ref()
                            .is_some_and(|popup| !popup.is_visible());
                    drop(context);
                    if cleared {
                        view.close_context();
                    }
                }
            });
        });
        self.context.borrow_mut().popup = Some(popup.clone());
        popup
    }

    fn close_context(&self) {
        let popup = {
            let mut context = self.context.borrow_mut();
            context.generation = context.generation.wrapping_add(1);
            context.row = None;
            context.popup.clone()
        };
        if let Some(popup) = popup.filter(|popup| popup.menu_model().is_some()) {
            popup.popdown();
            popup.set_menu_model(None::<&gio::Menu>);
            popup.insert_action_group("remote-menu", None::<&gio::SimpleActionGroup>);
        }
    }

    fn row_unbound(&self, item: &gtk::ListItem) {
        let anchored = self
            .context
            .borrow()
            .row
            .as_ref()
            .is_some_and(|row| row.item.upgrade().as_ref() == Some(item));
        if anchored {
            self.close_context();
        }
    }

    fn install_search(self: &Rc<Self>, close: &gtk::Button) {
        let weak = Rc::downgrade(self);
        self.search_entry.connect_changed(move |_| {
            if let Some(this) = weak.upgrade() {
                this.cancel_projection();
                this.cancel_scroll();
                this.named_selection.take();
            }
        });
        let weak = Rc::downgrade(self);
        self.search_entry.connect_search_changed(move |_| {
            if let Some(this) = weak.upgrade() {
                this.update_projection();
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
        self.update_actions_after(|| {
            self.close_context();
            let selected = self.selected_sources();
            self.selection.unselect_all();
            change();
            self.select_projected(
                selected
                    .into_iter()
                    .filter_map(|index| self.entries.display_position(index)),
            );
        });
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
            scroll: match self.scroll_target.get() {
                Some(ScrollTarget::Offset(offset)) => offset,
                _ => self.scroll.value(),
            },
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
        self.scroll_target
            .set(Some(ScrollTarget::Offset(position.scroll)));
        if !self.update_projection() {
            self.schedule_scroll();
        }
    }

    fn schedule_scroll(self: &Rc<Self>) {
        if self.scroll_target.get().is_none() || self.scroll_tick.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let layouts = Cell::new(2);
        let tick = self.list.add_tick_callback(move |_, _| {
            let Some(this) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            // Tick callbacks precede allocation. Let GTK allocate the new model
            // and settle the old list anchor before applying the saved position.
            if layouts.get() > 0 {
                layouts.set(layouts.get() - 1);
                return glib::ControlFlow::Continue;
            }
            this.scroll_tick.take();
            match this.scroll_target.take() {
                Some(ScrollTarget::Offset(offset)) => this.scroll.set_value(offset),
                Some(ScrollTarget::Row(row))
                    if this.can_activate()
                        && this.selection.is_selected(row)
                        && this.selected_count() == 1 =>
                {
                    let _ = this
                        .list
                        .activate_action("list.scroll-to-item", Some(&row.to_variant()));
                }
                _ => {}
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

    fn cancel_named_selection(&self) {
        self.named_selection.take();
        if matches!(self.scroll_target.get(), Some(ScrollTarget::Row(_))) {
            self.cancel_scroll();
        }
    }

    fn reset_requests(&self) {
        self.cancel_scroll();
        self.cancel_projection();
        self.named_selection.take();
        self.applied_search.take();
    }

    fn apply_projection(self: &Rc<Self>, order: OrderProjection, filter: Option<Arc<Projection>>) {
        let reordered = self.entries.ordering().order() != order.order();
        if reordered || filter.is_some() || self.entries.is_filtered() {
            self.change_projection(|| self.entries.set_projection(order, filter));
            self.update_empty();
        }
        if reordered && self.scroll_target.get().is_none() && self.selected_count() == 1 {
            self.scroll_target.set(Some(ScrollTarget::Row(
                self.selection.selection().minimum(),
            )));
            self.schedule_scroll();
        }
    }

    fn close_search(self: &Rc<Self>) {
        self.search_bar.set_visible(false);
        self.search_entry.set_text("");
        self.reset_requests();
        self.update_projection();
        self.focus();
    }

    fn cancel_projection(&self) {
        if let Some(cancel) = self.search_pending.take() {
            cancel.cancel();
        }
    }

    fn update_projection(self: &Rc<Self>) -> bool {
        if self.listing.get() == Listing::Unavailable {
            return false;
        }
        let text = self
            .search_bar
            .is_visible()
            .then(|| self.search_entry.text().to_string())
            .filter(|text| !text.trim().is_empty());
        let order = self.entries.ordering();
        let desired = self.order();
        if order.order() == desired {
            if text.is_none() {
                self.applied_search.take();
                self.apply_projection(order, None);
                return false;
            }
            if self.applied_search.borrow().as_ref() == text.as_ref() {
                return false;
            }
        }
        if self.search_pending.borrow().is_some() {
            return true;
        }
        let snapshot = self.entries.snapshot();
        let cancel = gio::Cancellable::new();
        self.search_pending.replace(Some(cancel.clone()));
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let worker_cancel = cancel.clone();
            let result = gio::spawn_blocking(move || {
                let order = if order.order() == desired {
                    order
                } else {
                    snapshot.prepare_order(desired, &worker_cancel)?
                };
                let filter = match &text {
                    Some(text) => Some(Arc::new(Projection::matching(
                        &snapshot,
                        &order,
                        text,
                        &worker_cancel,
                    )?)),
                    None => None,
                };
                Some((order, text, filter))
            })
            .await;
            let Some(this) = weak.upgrade() else {
                return;
            };
            if this.search_pending.borrow().as_ref() != Some(&cancel) {
                return;
            }
            this.search_pending.take();
            let named = this.named_selection.take();
            if let Ok(Some((order, text, filter))) = result {
                this.applied_search.replace(text);
                this.apply_projection(order, filter);
                if let Some((name, kind)) = named {
                    this.select_visible_name(&name, kind);
                }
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
                && !self.loading.get_visible()
                && self.entries.n_items() == 0,
        );
    }
}

type ContextCommand = (&'static str, &'static str);

fn row_commands(
    single: Option<RemoteEntryKind>,
    download: bool,
    copy: bool,
) -> Vec<Vec<ContextCommand>> {
    let mut sections = Vec::new();
    let mut transfer = Vec::new();
    if matches!(
        single,
        Some(RemoteEntryKind::Directory | RemoteEntryKind::File | RemoteEntryKind::Symlink)
    ) {
        transfer.push(("open-selection", "打开"));
    }
    if single == Some(RemoteEntryKind::File) {
        transfer.push(("quick-preview", "快速预览"));
    }
    if download {
        transfer.push(("remote-download-selection", "下载到…"));
    }
    if copy {
        transfer.push(("copy-file", "复制文件"));
    }
    if !transfer.is_empty() {
        sections.push(transfer);
    }
    let mut info = vec![("copy-item-path", "复制远程地址")];
    if single.is_some() {
        info.push(("rename", "重命名…"));
        info.push(("item-properties", "属性"));
    }
    sections.push(info);
    sections
}

fn folder_commands() -> Vec<Vec<ContextCommand>> {
    vec![
        vec![
            ("remote-upload", "上传文件…"),
            ("new-folder", "新建文件夹…"),
        ],
        vec![("refresh", "刷新")],
    ]
}

fn row_factory(rows: Rc<FolderRowTargets>, view: Weak<RemoteView>) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup({
        let (rows, view) = (rows.clone(), view.clone());
        move |_, object| {
            let (Some(item), Some(view)) = (object.downcast_ref::<gtk::ListItem>(), view.upgrade())
            else {
                return;
            };
            let name = gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::Middle)
                .margin_end(8)
                .margin_top(5)
                .margin_bottom(5)
                .build();
            let row = primary_list::detail_row(&name);
            row.add_css_class("jwm-file-row");
            let icon = gtk::Image::new();
            icon.set_pixel_size(20);
            icon.set_margin_start(10);
            row.prepend(&icon);
            for column in std::iter::successors(name.next_sibling(), |column| column.next_sibling())
            {
                view.headings
                    .widget
                    .bind_property("visible", &column, "visible")
                    .sync_create()
                    .build();
            }
            item.set_child(Some(&row));
            rows.setup(item, &row);
        }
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
    factory.connect_unbind(move |_, object| {
        if let (Some(view), Some(item)) = (view.upgrade(), object.downcast_ref::<gtk::ListItem>()) {
            view.row_unbound(item);
        }
    });
    factory.connect_teardown(move |_, object| {
        if let Some(item) = object.downcast_ref::<gtk::ListItem>() {
            rows.teardown(item);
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
    primary_list::bind_details(
        &name,
        entry.size.filter(|_| entry.kind == RemoteEntryKind::File),
        entry.modified,
    );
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
        time::{Duration, Instant, UNIX_EPOCH},
    };

    #[track_caller]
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
            modified: None,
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
    fn context_commands_distinguish_folders_and_transferable_file_sets() {
        let names = |sections: Vec<Vec<ContextCommand>>| {
            sections
                .into_iter()
                .flatten()
                .map(|(name, _)| name)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(row_commands(Some(RemoteEntryKind::Directory), false, false)),
            [
                "open-selection",
                "copy-item-path",
                "rename",
                "item-properties"
            ]
        );
        assert_eq!(
            names(row_commands(Some(RemoteEntryKind::File), true, true)),
            [
                "open-selection",
                "quick-preview",
                "remote-download-selection",
                "copy-file",
                "copy-item-path",
                "rename",
                "item-properties"
            ]
        );
        assert_eq!(
            names(row_commands(Some(RemoteEntryKind::Symlink), false, false)),
            [
                "open-selection",
                "copy-item-path",
                "rename",
                "item-properties"
            ]
        );
        assert_eq!(
            names(row_commands(Some(RemoteEntryKind::Other), false, false)),
            ["copy-item-path", "rename", "item-properties"]
        );
        assert_eq!(
            names(row_commands(None, true, true)),
            ["remote-download-selection", "copy-file", "copy-item-path"]
        );
        assert_eq!(
            names(row_commands(None, true, false)),
            ["remote-download-selection", "copy-item-path"]
        );
        assert_eq!(names(row_commands(None, false, false)), ["copy-item-path"]);
        assert_eq!(
            names(folder_commands()),
            ["remote-upload", "new-folder", "refresh"]
        );
    }

    #[test]
    #[ignore = "requires a private GTK display"]
    fn details_keep_the_realized_rows_and_use_the_shared_sort_action() {
        gtk::init().unwrap();
        let view = RemoteView::new();
        let window = gtk::Window::builder()
            .default_width(740)
            .default_height(280)
            .child(&view.widget)
            .build();
        let order = gio::SimpleAction::new_stateful(
            "listing-order",
            Some(glib::VariantTy::STRING),
            &"name-asc".to_variant(),
        );
        order.connect_activate(|action, value| action.set_state(value.unwrap()));
        view.bind_order(&order);
        let seconds = 1_700_000_123;
        view.set_entries(
            Snapshot::new(vec![RemoteEntry {
                name: OsString::from_vec(b"detail-\xff.txt".to_vec()),
                kind: RemoteEntryKind::File,
                size: Some(42),
                modified: Some(UNIX_EPOCH + Duration::from_secs(seconds as u64)),
            }]),
            OrderProjection::default(),
            false,
        );
        window.present();
        let list = view.list.upcast_ref::<gtk::Widget>();
        until(|| {
            view.rows
                .realized_position(list, 0)
                .and_then(|item| item.child())
                .is_some()
        });
        view.selection.select_item(0, true);
        let item = view.rows.realized_position(list, 0).unwrap();
        let row = item.child().unwrap();
        let name = row.first_child().unwrap().next_sibling().unwrap();
        let size = name.next_sibling().and_downcast::<gtk::Label>().unwrap();
        let time = size.next_sibling().and_downcast::<gtk::Label>().unwrap();
        assert!(!view.headings.widget.get_visible());
        assert!(!size.get_visible() && !time.get_visible());

        view.set_details(true);
        assert!(view.headings.widget.get_visible());
        assert!(size.get_visible() && time.get_visible());
        assert_eq!(size.tooltip_text().as_deref(), Some("42 字节"));
        let expected = glib::DateTime::from_unix_local(seconds).unwrap();
        assert_eq!(time.text(), expected.format("%Y-%m-%d %H:%M").unwrap());
        assert_eq!(
            time.tooltip_text(),
            Some(expected.format("%Y-%m-%d %H:%M:%S").unwrap())
        );

        let name_heading = view
            .headings
            .widget
            .first_child()
            .and_downcast::<gtk::Button>()
            .unwrap();
        let size_slot = name_heading.next_sibling().unwrap();
        let size_heading = size_slot
            .last_child()
            .and_downcast::<gtk::Button>()
            .unwrap();
        let time_heading = size_slot
            .next_sibling()
            .unwrap()
            .last_child()
            .and_downcast::<gtk::Button>()
            .unwrap();
        for (heading, state) in [
            (&name_heading, "name-desc"),
            (&size_heading, "size-desc"),
            (&size_heading, "size-asc"),
            (&time_heading, "modified-desc"),
        ] {
            heading.emit_clicked();
            assert_eq!(
                order.state().as_ref().and_then(glib::Variant::str),
                Some(state)
            );
        }

        view.set_details(false);
        assert!(!size.get_visible() && !time.get_visible());
        assert_eq!(item.child().as_ref(), Some(&row));
        assert_eq!(
            view.selected().unwrap().name.as_encoded_bytes(),
            b"detail-\xff.txt"
        );
        window.close();
    }

    #[test]
    #[ignore = "requires a private GTK display"]
    fn action_state_tracks_only_verified_projected_selection() {
        gtk::init().unwrap();
        let view = RemoteView::new();
        let _window = gtk::Window::builder().child(&view.widget).build();
        let snapshot = Snapshot::new(
            [
                ("folder", RemoteEntryKind::Directory),
                ("file-one", RemoteEntryKind::File),
                ("file-two", RemoteEntryKind::File),
                (".hidden", RemoteEntryKind::File),
            ]
            .into_iter()
            .map(|(name, kind)| RemoteEntry {
                name: name.into(),
                kind,
                size: None,
                modified: None,
            })
            .collect(),
        );
        let events = Rc::new(RefCell::new(Vec::new()));
        view.connect_action_state({
            let events = events.clone();
            move |state| events.borrow_mut().push(state)
        });
        let pull = || events.take();
        let ready = |count, single, download| {
            ActionState::Ready(SelectionActions {
                count,
                single,
                download,
            })
        };
        assert_eq!(pull(), [ActionState::Unavailable]);
        assert!(view.capture_displayed().is_none());
        view.set_loading(true);
        view.set_loading(true);
        view.set_entries(snapshot.clone(), OrderProjection::default(), false);
        assert_eq!(pull(), [ActionState::Loading]);
        view.set_loading(false);
        assert_eq!(pull(), [ready(0, None, false)]);

        view.selection.select_item(1, true);
        assert_eq!(pull(), [ready(1, Some(RemoteEntryKind::File), true)]);
        view.selection.select_item(2, false);
        assert_eq!(pull(), [ready(2, None, true)]);
        view.selection.select_item(0, false);
        assert_eq!(pull(), [ready(3, None, false)]);
        view.set_show_hidden(true);
        view.refresh_entries(snapshot, OrderProjection::default(), true);
        assert!(pull().is_empty());

        view.selection.select_item(1, true);
        assert_eq!(pull(), [ready(1, Some(RemoteEntryKind::File), true)]);
        view.set_show_hidden(false);
        assert_eq!(pull(), [ready(0, None, false)]);
        view.selection.select_item(0, true);
        assert_eq!(pull(), [ready(1, Some(RemoteEntryKind::Directory), false)]);
        let verified = view.capture_displayed().unwrap();
        view.mark_stale();
        view.show_cached(&verified, false);
        assert_eq!(pull(), [ActionState::Cached]);
        assert_eq!(view.selected_count(), 1);
        assert!(view.selected().is_none());
        assert!(view.capture().is_none());
        let cached = view.capture_displayed().unwrap();

        view.set_loading(true);
        view.restore_displayed(&verified, false);
        assert!(view.has_listing());
        assert!(view.selected().is_none());
        assert_eq!(pull(), [ActionState::Loading]);
        view.set_loading(false);
        assert_eq!(pull(), [ready(1, Some(RemoteEntryKind::Directory), false)]);
        assert_eq!(view.selected().unwrap().name, "folder");

        view.set_loading(true);
        view.restore_displayed(&cached, false);
        view.set_loading(false);
        assert_eq!(pull(), [ActionState::Loading, ActionState::Cached]);
        assert_eq!(view.selected_count(), 1);
        assert!(view.selected().is_none());
        assert!(view.capture().is_none());
        view.clear();
        assert_eq!(pull(), [ActionState::Unavailable]);
    }

    #[test]
    #[ignore = "requires a private GTK display"]
    fn context_menu_dispatches_only_for_the_current_realized_row() {
        use glib::translate::IntoGlib;

        gtk::init().unwrap();
        let view = RemoteView::new();
        let window = gtk::Window::builder()
            .default_width(500)
            .default_height(280)
            .child(&view.widget)
            .build();
        let copied = Rc::new(Cell::new(0_u32));
        let copy = gio::SimpleAction::new("copy-item-path", None);
        copy.connect_activate({
            let copied = copied.clone();
            move |_, _| copied.set(copied.get() + 1)
        });
        let renamed = Rc::new(Cell::new(0_u32));
        let rename = gio::SimpleAction::new("rename", None);
        rename.connect_activate({
            let renamed = renamed.clone();
            move |_, _| renamed.set(renamed.get() + 1)
        });
        let previewed = Rc::new(Cell::new(0_u32));
        let preview = gio::SimpleAction::new("quick-preview", None);
        preview.connect_activate({
            let previewed = previewed.clone();
            move |_, _| previewed.set(previewed.get() + 1)
        });
        let opened = Rc::new(RefCell::new(None));
        let open = gio::SimpleAction::new("open-selection", None);
        open.connect_activate({
            let (view, opened) = (Rc::downgrade(&view), opened.clone());
            move |_, _| {
                opened.replace(
                    view.upgrade()
                        .and_then(|view| view.selected().map(|entry| entry.name)),
                );
            }
        });
        let actions = gio::SimpleActionGroup::new();
        actions.add_action(&copy);
        actions.add_action(&rename);
        actions.add_action(&preview);
        actions.add_action(&open);
        window.insert_action_group("win", Some(&actions));
        let wanted = OsString::from_vec(b"first-row-\xff\n".to_vec());
        view.set_entries(listing(&wanted, false), OrderProjection::default(), false);
        window.present();
        view.focus();
        let list = view.list.upcast_ref::<gtk::Widget>();
        let item = || view.rows.realized_position(list, 0);
        until(|| {
            view.scroll_target.get().is_none()
                && item().and_then(|item| view.context_row(&item)).is_some()
        });
        view.selection.select_item(0, true);
        let controllers = view.list.observe_controllers();
        let keys = (0..controllers.n_items())
            .find_map(|index| {
                let keys = controllers
                    .item(index)
                    .and_downcast::<gtk::EventControllerKey>()?;
                (keys.name().as_deref() == Some("jwm-files-remote-keys")).then_some(keys)
            })
            .unwrap();
        let space = || {
            keys.emit_by_name::<bool>(
                "key-pressed",
                &[
                    &gdk::Key::space.into_glib(),
                    &0_u32,
                    &gdk::ModifierType::empty(),
                ],
            )
        };
        assert!(space());
        assert_eq!(previewed.get(), 1);
        let show = || {
            let row = view.context_row(&item().unwrap()).unwrap();
            view.show_context(true, Some(row), gdk::Rectangle::new(40, 40, 1, 1));
            let popup = view.context.borrow().popup.clone().unwrap();
            assert!(popup.is_visible());
            popup
        };
        let popup = show();
        popup
            .activate_action("remote-menu.copy-item-path", None)
            .unwrap();
        assert_eq!(copied.get(), 1);
        assert!(!popup.is_visible());
        let popup = show();
        popup.activate_action("remote-menu.rename", None).unwrap();
        assert_eq!(renamed.get(), 1);
        assert!(!popup.is_visible());
        let popup = show();
        popup
            .activate_action("remote-menu.open-selection", None)
            .unwrap();
        assert_eq!(opened.borrow().as_deref(), Some(wanted.as_os_str()));
        assert!(!popup.is_visible());
        let popup = show();
        view.set_show_hidden(true);
        assert!(!popup.is_visible());
        assert!(popup.menu_model().is_none());
        assert!(
            popup
                .activate_action("remote-menu.copy-item-path", None)
                .is_err()
        );
        assert_eq!(copied.get(), 1);
        assert!(popup.activate_action("remote-menu.rename", None).is_err());
        assert!(
            popup
                .activate_action("remote-menu.open-selection", None)
                .is_err()
        );
        assert_eq!(renamed.get(), 1);

        until(|| item().and_then(|item| view.context_row(&item)).is_some());
        view.selection.select_item(0, true);
        let popup = show();
        view.set_loading(true);
        assert!(!popup.is_visible());
        assert!(popup.menu_model().is_none());
        assert_eq!(copied.get(), 1);
        assert!(space());
        view.mark_stale();
        view.set_loading(false);
        assert!(space());
        assert_eq!(previewed.get(), 1);
        assert!(view.selection.is_selected(0));
        window.close();
    }

    #[test]
    #[ignore = "requires a private GTK display"]
    fn renamed_item_is_revealed_by_exact_name_after_projection() {
        gtk::init().unwrap();
        let view = RemoteView::new();
        let window = gtk::Window::builder()
            .default_width(500)
            .default_height(280)
            .child(&view.widget)
            .build();
        let old_name = OsString::from_vec(b"target-row-110-\xfe\n".to_vec());
        let renamed = OsString::from_vec(b"target-row-110-\xff\n".to_vec());
        assert_eq!(old_name.to_string_lossy(), renamed.to_string_lossy());
        view.set_entries(listing(&old_name, false), OrderProjection::default(), false);
        window.present();
        view.open_search();
        view.search_entry.set_text("target");
        until(|| view.entries.n_items() == 121 && view.scroll_target.get().is_none());
        view.select_named(&old_name, RemoteEntryKind::File);
        assert_eq!(view.selected().unwrap().name, old_name);

        view.refresh_entries(listing(&renamed, true), OrderProjection::default(), false);
        view.select_named(&renamed, RemoteEntryKind::File);
        assert!(view.named_selection.borrow().is_some());
        let list = view.list.upcast_ref::<gtk::Widget>();
        until(|| {
            view.scroll_target.get().is_none()
                && view.selected().is_some_and(|entry| entry.name == renamed)
                && view
                    .rows
                    .realized_position(list, view.selection.selection().minimum())
                    .and_then(|item| item.child())
                    .is_some_and(|child| crate::visible_in_file_view(&child, list))
        });
        assert!(view.scroll.value() > 2000.0);
        assert_eq!(view.search_entry.text(), "target");

        view.selection.unselect_all();
        view.select_named(&old_name, RemoteEntryKind::File);
        view.select_named(&renamed, RemoteEntryKind::Directory);
        view.select_named(OsStr::new(".target-hidden"), RemoteEntryKind::File);
        view.select_named(OsStr::new("other-name"), RemoteEntryKind::File);
        assert!(view.selected().is_none());
        assert!(view.scroll_target.get().is_none());

        view.select_named(&renamed, RemoteEntryKind::File);
        assert!(view.scroll_tick.borrow().is_some());
        view.set_entries(listing(&old_name, false), OrderProjection::default(), false);
        until(|| view.entries.n_items() == 122 && view.scroll_target.get().is_none());
        assert!(!view.entries.is_filtered());
        assert!(view.selected().is_none());
        assert_eq!(view.scroll.value(), 0.0);
        window.close();
    }

    #[test]
    #[ignore = "requires the private JWM/Fcitx native Wayland driver"]
    fn native_remote_filter_escape_preserves_active_pinyin_until_composition_cancels() {
        let receipt = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap())
            .join("files-pinyin-acceptance");
        assert!(receipt.is_dir());
        gtk::init().unwrap();
        let view = RemoteView::new();
        let window = gtk::Window::builder()
            .default_width(620)
            .default_height(330)
            .title("JWM Files · 远程名称筛选")
            .child(&view.widget)
            .build();
        let wanted = OsString::from_vec(b"target-row-040-\xff\n".to_vec());
        view.set_entries(listing(&wanted, false), OrderProjection::default(), false);
        window.present();
        view.open_search();
        view.search_entry.set_text("target");
        view.search_entry.set_position(-1);
        let mut children = vec![view.search_entry.clone().upcast::<gtk::Widget>()];
        let input = loop {
            let widget = children.pop().expect("GtkSearchEntry editable child");
            if let Ok(text) = widget.clone().downcast::<gtk::Text>() {
                break text;
            }
            let mut child = widget.first_child();
            while let Some(widget) = child {
                child = widget.next_sibling();
                children.push(widget);
            }
        };
        let composition = Rc::new(RefCell::new(Vec::new()));
        let observations = composition.clone();
        input.connect_preedit_changed(move |_, s| {
            observations.borrow_mut().push(s.to_owned());
        });
        let search_has_focus = || {
            gtk::prelude::GtkWindowExt::focus(&window).is_some_and(|widget| {
                widget == *view.search_entry.upcast_ref::<gtk::Widget>()
                    || widget.is_ancestor(&view.search_entry)
            })
        };
        until(|| window.is_mapped() && view.entries.n_items() == 121 && search_has_focus());
        std::fs::write(receipt.join("ready"), b"").unwrap();
        let native_wait = |label, predicate: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !predicate() {
                assert!(Instant::now() < deadline, "{label}");
                glib::MainContext::default().iteration(false);
                std::thread::sleep(Duration::from_millis(3));
            }
        };
        native_wait("Pinyin first Escape did not cancel", &|| {
            receipt.join("escape-delivered").is_file()
                && composition.borrow().iter().any(|s| s == "ni hao")
                && composition.borrow().last().is_some_and(String::is_empty)
        });
        assert!(
            view.search_bar.is_visible(),
            "preedit Escape closed the remote filter"
        );
        assert!(
            search_has_focus(),
            "preedit Escape moved away from the remote filter"
        );
        assert_eq!(view.search_entry.text(), "target");
        assert_eq!(view.entries.n_items(), 121);
        std::fs::write(receipt.join("escape-checked"), b"").unwrap();
        native_wait("plain Escape did not close the remote filter", &|| {
            !view.search_bar.is_visible() && view.entries.n_items() == 122 && !search_has_focus()
        });
        assert!(view.search_entry.text().is_empty());
        assert!(window.is_mapped());
        println!(
            "files-remote-pinyin-escape-v1 preedit_cancelled=true filter_retained=true plain_escape_closed=true"
        );
        window.close();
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
        view.set_entries(listing(&wanted, false), OrderProjection::default(), false);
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

        view.set_loading(true);
        view.clear();
        view.restore_displayed(&cached, false);
        assert!(view.selected().is_none());
        view.set_loading(false);
        until(|| view.scroll_target.get().is_none() && (view.scroll.value() - offset).abs() <= 1.0);
        assert_eq!(view.search_entry.text(), "target");
        assert_eq!(view.entries.n_items(), 121);
        assert_eq!(
            selected_names(),
            [wanted.clone(), retained.clone(), changed_kind.clone()]
        );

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
        view.refresh_entries(listing(&wanted, true), OrderProjection::default(), false);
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

        view.set_entries(listing(&wanted, true), OrderProjection::default(), true);
        assert!(!view.search_bar.is_visible());
        assert!(view.search_entry.text().is_empty());
        assert!(!view.entries.is_filtered());

        // An old tab's pending scroll restore must not affect a later listing.
        view.show_cached(&cached, false);
        assert!(view.scroll_tick.borrow().is_some());
        view.clear();
        assert!(view.scroll_tick.borrow().is_none());
        view.set_entries(listing(&wanted, true), OrderProjection::default(), true);
        until(|| view.scroll_target.get().is_none() && view.scroll.value() == 0.0);
        assert!(view.selected().is_none());
        assert!(!view.search_bar.is_visible());
        window.close();
    }
}
