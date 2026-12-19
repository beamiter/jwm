//! A bounded, identity-scoped chooser for this window's exact tabs.
use crate::{
    Shared,
    tab_switcher_data::Presentation,
    tabs::{TabId, Tabs},
};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};

struct Binding {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    state: Weak<RefCell<crate::Browser>>,
}
struct Inner {
    popup: gtk::Popover,
    entry: gtk::Entry,
    list: gtk::ListBox,
    scroll: gtk::ScrolledWindow,
    empty: gtk::Label,
    binding: Rc<RefCell<Option<Binding>>>,
    snapshot: RefCell<Option<Presentation>>,
    rows: RefCell<Vec<TabId>>,
    generation: Cell<u64>,
    composing: Cell<bool>,
    opened: Cell<bool>,
    origin_focus: RefCell<Option<glib::WeakRef<gtk::Widget>>>,
}

pub(super) struct Switcher {
    pub(super) button: gtk::MenuButton,
    action: gio::SimpleAction,
    cache: Rc<Cache>,
}

impl Inner {
    fn dismiss(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.opened.set(false);
        self.popup.popdown();
    }

    fn restore_origin_focus(self: &Rc<Self>) {
        let Some(focus) = self.origin_focus.take() else {
            return;
        };
        let generation = self.generation.get();
        let inner = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(inner) = inner.upgrade() else {
                return;
            };
            if generation != inner.generation.get() || inner.opened.get() {
                return;
            }
            if let Some(widget) = focus.upgrade().filter(|widget| widget.is_mapped()) {
                widget.grab_focus();
            }
        });
    }

    fn rebuild(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        if !self.opened.get() {
            return;
        }
        let previous = self
            .list
            .selected_row()
            .and_then(|row| self.rows.borrow().get(row.index() as usize).copied());
        while let Some(row) = self.list.first_child() {
            self.list.remove(&row);
        }
        self.rows.borrow_mut().clear();
        let snapshot = self.snapshot.borrow();
        let Some(snapshot) = snapshot.as_ref() else {
            self.empty.set_visible(true);
            return;
        };
        let mut wanted = None;
        for entry in snapshot.filtered(self.entry.text().as_str()) {
            let row = gtk::ListBoxRow::new();
            row.set_widget_name("jwm-files-tab-switcher-row");
            row.set_focusable(false);
            row.set_tooltip_text(Some(&entry.path));
            let column = gtk::Box::new(gtk::Orientation::Vertical, 2);
            column.set_margin_top(6);
            column.set_margin_bottom(6);
            column.set_margin_start(8);
            column.set_margin_end(8);
            let heading = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let title = gtk::Label::new(Some(&entry.label));
            title.set_xalign(0.0);
            title.set_hexpand(true);
            title.set_max_width_chars(52);
            title.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            heading.append(&title);
            if entry.pinned {
                let marker = gtk::Label::new(Some("固定"));
                marker.add_css_class("dim-label");
                heading.append(&marker);
            }
            if entry.id == snapshot.active {
                let marker = gtk::Label::new(Some("当前"));
                marker.add_css_class("dim-label");
                heading.append(&marker);
            }
            column.append(&heading);
            let path = gtk::Label::new(Some(&entry.path));
            path.set_xalign(0.0);
            path.set_max_width_chars(64);
            path.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            path.add_css_class("dim-label");
            column.append(&path);
            row.set_child(Some(&column));
            self.list.append(&row);
            self.rows.borrow_mut().push(entry.id);
            if previous == Some(entry.id) || (previous.is_none() && entry.id == snapshot.active) {
                wanted = Some(row);
            }
        }
        self.empty.set_visible(self.rows.borrow().is_empty());
        let selected = wanted.or_else(|| self.list.row_at_index(0));
        self.list.select_row(selected.as_ref());
        self.reveal_selected();
    }

    fn reveal_selected(&self) {
        crate::popup_list::reveal_selection(&self.popup, &self.list, &self.scroll);
    }

    fn step(&self, forward: bool) {
        let count = self.rows.borrow().len() as i32;
        if count == 0 {
            return;
        }
        let index = self
            .list
            .selected_row()
            .map_or(if forward { -1 } else { 0 }, |row| row.index());
        let next = if forward {
            (index + 1).rem_euclid(count)
        } else {
            (index - 1).rem_euclid(count)
        };
        self.list.select_row(self.list.row_at_index(next).as_ref());
        self.reveal_selected();
    }

    fn activate(self: &Rc<Self>, row: &gtk::ListBoxRow) {
        let position = row.index();
        if !self.opened.get()
            || !self.popup.is_mapped()
            || position < 0
            || self.list.row_at_index(position).as_ref() != Some(row)
        {
            return;
        }
        let Some(id) = self.rows.borrow().get(position as usize).copied() else {
            return;
        };
        let Some(expected) = self.snapshot.borrow().clone() else {
            return;
        };
        let generation = self.generation.get();
        self.opened.set(false);
        self.popup.popdown();
        let inner = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(inner) = inner.upgrade() else {
                return;
            };
            if generation != inner.generation.get() {
                return;
            }
            let binding = inner.binding.borrow();
            let Some(binding) = binding.as_ref() else {
                return;
            };
            let (Some(window), Some(state)) = (binding.window.upgrade(), binding.state.upgrade())
            else {
                return;
            };
            if !window.is_visible() || !window.is_mapped() {
                return;
            }
            {
                let browser = state.borrow();
                if browser.dialog_open || Presentation::from_tabs(&browser.tabs) != expected {
                    return;
                }
            }
            let _ = gtk::prelude::WidgetExt::activate_action(
                &window,
                "win.activate-tab",
                Some(&id.action_parameter().to_variant()),
            );
        });
    }
}

impl Inner {
    fn create(
        button: &gtk::MenuButton,
        binding: Rc<RefCell<Option<Binding>>>,
        snapshot: Presentation,
    ) -> Rc<Self> {
        let popup = gtk::Popover::new();
        popup.set_widget_name("jwm-files-tab-switcher-popup");
        let entry = gtk::Entry::new();
        entry.set_widget_name("jwm-files-tab-switcher-entry");
        entry.set_placeholder_text(Some("查找标签页 · is:pinned  is:remote"));
        entry.set_tooltip_text(Some(
            "按名称、路径或状态查找，可组合多个条件。\n状态：固定 / 未固定 / 当前 / 本地 / 远程\n用 -- is:pinned 查找含有 is:pinned 的路径。",
        ));
        entry.set_hexpand(true);
        let list = gtk::ListBox::new();
        list.set_widget_name("jwm-files-tab-switcher-list");
        list.set_selection_mode(gtk::SelectionMode::Single);
        list.set_activate_on_single_click(true);
        list.set_focusable(false);
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .min_content_width(340)
            .max_content_width(560)
            .max_content_height(320)
            .propagate_natural_width(true)
            .propagate_natural_height(true)
            .child(&list)
            .build();
        list.set_adjustment(Some(&scroll.vadjustment()));
        let empty = gtk::Label::new(Some("没有匹配的标签页"));
        empty.set_widget_name("jwm-files-tab-switcher-empty");
        empty.set_visible(false);
        let column = gtk::Box::new(gtk::Orientation::Vertical, 8);
        column.set_margin_top(8);
        column.set_margin_bottom(8);
        column.set_margin_start(8);
        column.set_margin_end(8);
        column.append(&entry);
        column.append(&scroll);
        column.append(&empty);
        popup.set_child(Some(&column));
        let inner = Rc::new(Inner {
            popup: popup.clone(),
            entry: entry.clone(),
            list: list.clone(),
            scroll,
            empty,
            binding,
            snapshot: RefCell::new(Some(snapshot)),
            rows: RefCell::new(Vec::new()),
            generation: Cell::new(0),
            composing: Cell::new(false),
            opened: Cell::new(false),
            origin_focus: RefCell::new(None),
        });
        popup.connect_show({
            let inner = Rc::downgrade(&inner);
            move |_| {
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                let focus = inner
                    .binding
                    .borrow()
                    .as_ref()
                    .and_then(|binding| binding.window.upgrade())
                    .and_then(|window| gtk::prelude::GtkWindowExt::focus(&window))
                    .filter(|widget| !widget.is_ancestor(&inner.popup));
                inner
                    .origin_focus
                    .replace(focus.as_ref().map(ObjectExt::downgrade));
                let blocked = inner
                    .binding
                    .borrow()
                    .as_ref()
                    .and_then(|binding| binding.state.upgrade())
                    .is_some_and(|state| state.borrow().dialog_open);
                if blocked {
                    inner.dismiss();
                    return;
                }
                inner.generation.set(inner.generation.get().wrapping_add(1));
                inner.composing.set(false);
                inner.opened.set(false);
                inner.list.unselect_all();
                inner.entry.set_text("");
                inner.opened.set(true);
                inner.rebuild();
            }
        });
        popup.connect_closed({
            let inner = Rc::downgrade(&inner);
            move |popup| {
                if !popup.is_visible()
                    && let Some(inner) = inner.upgrade()
                {
                    inner.opened.set(false);
                }
            }
        });
        popup.connect_map({
            let inner = Rc::downgrade(&inner);
            move |_| {
                if let Some(inner) = inner.upgrade().filter(|inner| inner.opened.get()) {
                    inner.entry.grab_focus();
                    inner.reveal_selected();
                }
            }
        });
        entry.connect_changed({
            let inner = Rc::downgrade(&inner);
            move |_| {
                if let Some(inner) = inner.upgrade() {
                    inner.rebuild();
                }
            }
        });
        list.connect_row_activated({
            let inner = Rc::downgrade(&inner);
            move |_, row| {
                if let Some(inner) = inner.upgrade() {
                    inner.activate(row);
                }
            }
        });
        entry.connect_activate({
            let inner = Rc::downgrade(&inner);
            move |_| {
                if let Some(inner) = inner
                    .upgrade()
                    .filter(|inner| inner.opened.get() && !inner.composing.get())
                    && let Some(row) = inner.list.selected_row()
                {
                    inner.activate(&row);
                }
            }
        });
        if let Some(text) = entry.delegate().and_downcast::<gtk::Text>() {
            text.connect_preedit_changed({
                let inner = Rc::downgrade(&inner);
                move |_, preedit| {
                    if let Some(inner) = inner.upgrade() {
                        inner.composing.set(!preedit.is_empty());
                    }
                }
            });
        }
        let keys = gtk::EventControllerKey::new();
        keys.set_name(Some("jwm-files-tab-switcher-keys"));
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed({
            let inner = Rc::downgrade(&inner);
            move |_, key, _, modifiers| {
                if !(modifiers & gtk::accelerator_get_default_mod_mask()).is_empty() {
                    return glib::Propagation::Proceed;
                }
                let Some(inner) = inner.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                if !inner.opened.get() || inner.composing.get() {
                    return glib::Propagation::Proceed;
                }
                match key {
                    gdk::Key::Down | gdk::Key::KP_Down => inner.step(true),
                    gdk::Key::Up | gdk::Key::KP_Up => inner.step(false),
                    gdk::Key::Escape => {
                        inner.dismiss();
                        inner.restore_origin_focus();
                    }
                    _ => return glib::Propagation::Proceed,
                }
                glib::Propagation::Stop
            }
        });
        entry.add_controller(keys);
        button.set_popover(Some(&popup));
        inner
    }
}

struct Cache {
    binding: Rc<RefCell<Option<Binding>>>,
    popup: RefCell<Option<Rc<Inner>>>,
}

impl Cache {
    fn ensure_popup(&self, button: &gtk::MenuButton) {
        if self.popup.borrow().is_some() {
            return;
        }
        let Some(state) = self
            .binding
            .borrow()
            .as_ref()
            .and_then(|binding| binding.state.upgrade())
        else {
            return;
        };
        let snapshot = {
            let browser = state.borrow();
            if browser.dialog_open || browser.tabs.iter().len() < 2 {
                return;
            }
            Presentation::from_tabs(&browser.tabs)
        };
        let popup = Inner::create(button, self.binding.clone(), snapshot);
        self.popup.replace(Some(popup));
    }
}

impl Switcher {
    pub(super) fn new() -> Self {
        let button = gtk::MenuButton::builder()
            .label("切换标签页")
            .tooltip_text("切换标签页（Ctrl+Shift+L）")
            .build();
        button.set_widget_name("jwm-files-tab-switcher-button");
        button.set_visible(false);
        let action = gio::SimpleAction::new("switch-tabs", None);
        action.set_enabled(false);
        let cache = Rc::new(Cache {
            binding: Rc::new(RefCell::new(None)),
            popup: RefCell::new(None),
        });
        // This baseline GTK API keeps the normal MenuButton mouse, keyboard,
        // and popup() paths while constructing the controls only on first use.
        button.set_create_popup_func({
            let cache = Rc::downgrade(&cache);
            move |button| {
                if let Some(cache) = cache.upgrade() {
                    cache.ensure_popup(button);
                }
            }
        });
        Self {
            button,
            action,
            cache,
        }
    }

    pub(super) fn update(&self, tabs: &Tabs) {
        let available = tabs.iter().len() > 1;
        self.button.set_visible(available);
        self.action.set_enabled(available);
        // Until first opening there are no controls or rendered-name snapshot.
        let Some(inner) = self.cache.popup.borrow().clone() else {
            return;
        };
        let next = Presentation::from_tabs(tabs);
        if inner.snapshot.borrow().as_ref() == Some(&next) {
            return;
        }
        inner.dismiss();
        inner.snapshot.replace(Some(next));
    }

    pub(super) fn install(
        &self,
        app: &gtk::Application,
        window: &gtk::ApplicationWindow,
        state: &Shared,
    ) {
        self.cache.binding.replace(Some(Binding {
            window: window.downgrade(),
            state: Rc::downgrade(state),
        }));
        self.action.connect_activate({
            let (cache, button) = (Rc::downgrade(&self.cache), self.button.downgrade());
            move |_, _| {
                let (Some(cache), Some(button)) = (
                    cache.upgrade(),
                    button
                        .upgrade()
                        .filter(|button| button.is_mapped() && button.is_visible()),
                ) else {
                    return;
                };
                if cache
                    .binding
                    .borrow()
                    .as_ref()
                    .and_then(|binding| binding.state.upgrade())
                    .is_some_and(|state| state.borrow().dialog_open)
                {
                    return;
                }
                button.popup();
            }
        });
        window.add_action(&self.action);
        app.set_accels_for_action("win.switch-tabs", &["<Control><Shift>l"]);
        window.connect_unmap({
            let cache = Rc::downgrade(&self.cache);
            move |_| {
                if let Some(cache) = cache.upgrade()
                    && let Some(inner) = cache.popup.borrow().as_ref()
                {
                    inner.dismiss();
                }
            }
        });
    }
}
