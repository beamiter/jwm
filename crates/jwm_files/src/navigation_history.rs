//! Searchable, tab-scoped visits retain their original history positions.
use crate::{
    Shared, TabId, navigation::Destination, path_query::PathQuery, remote_location::RemoteLocation,
    row_model::FileRowModel,
};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::{Rc, Weak},
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Scope {
    tab: TabId,
    scan_epoch: u64,
    history_revision: u64,
}
impl Scope {
    fn current(browser: &crate::Browser) -> Self {
        Self {
            tab: browser.tabs.active_id(),
            scan_epoch: browser.comparison_scan_epoch,
            history_revision: browser.tabs.active().navigation.revision(),
        }
    }
}
struct Record {
    row: gtk::ListBoxRow,
    visit: usize,
    path: String,
    current: bool,
}

pub(super) enum Target {
    Native(Destination),
    Remote(usize, RemoteLocation),
}

struct History {
    window: glib::WeakRef<gtk::ApplicationWindow>,
    state: Weak<RefCell<crate::Browser>>,
    popup: gtk::Popover,
    entry: gtk::SearchEntry,
    list: gtk::ListBox,
    scroll: gtk::ScrolledWindow,
    empty: gtk::Label,
    records: RefCell<Vec<Record>>,
    query: RefCell<PathQuery>,
    opened: Cell<Option<Scope>>,
    generation: Cell<u64>,
    composing: Cell<bool>,
    origin_focus: RefCell<Option<glib::WeakRef<gtk::Widget>>>,
    navigate: Box<dyn Fn(Target)>,
}

pub(super) fn button() -> gtk::MenuButton {
    let button = gtk::MenuButton::builder()
        .label("历史")
        .tooltip_text("目录历史（Alt+↓）")
        .build();
    button.set_widget_name("jwm-files-history-button");
    button
}
fn path_row(path: &str, current: bool, ordinal: Option<usize>) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_widget_name("jwm-files-history-row");
    row.set_selectable(!current);
    row.set_activatable(!current);
    row.set_focusable(false);
    row.set_tooltip_text(Some(path));
    let line = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    line.set_margin_top(6);
    line.set_margin_bottom(6);
    line.set_margin_start(8);
    line.set_margin_end(8);
    let label = gtk::Label::new(Some(path));
    label.set_xalign(0.0);
    label.set_hexpand(true);
    label.set_max_width_chars(52);
    label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    line.append(&label);
    if let Some(ordinal) = ordinal {
        let label = gtk::Label::new(Some(&format!("〔{ordinal}〕")));
        label.set_widget_name("jwm-files-history-ordinal");
        label.add_css_class("dim-label");
        line.append(&label);
    }
    if current {
        let label = gtk::Label::new(Some("当前"));
        label.add_css_class("dim-label");
        line.append(&label);
    }
    row.set_child(Some(&line));
    row
}
impl History {
    fn dismiss(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.opened.take();
        self.popup.popdown();
    }
    fn restore_origin_focus(self: &Rc<Self>) {
        let Some(focus) = self.origin_focus.take() else {
            return;
        };
        let generation = self.generation.get();
        let history = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(history) = history.upgrade() else {
                return;
            };
            if history.generation.get() != generation || history.opened.get().is_some() {
                return;
            }
            if let Some(widget) = focus.upgrade().filter(|widget| widget.is_mapped()) {
                widget.grab_focus();
            }
        });
    }
    fn show(&self) {
        let Some(state) = self.state.upgrade() else {
            self.dismiss();
            return;
        };
        let (scope, visits) = {
            let browser = state.borrow();
            if browser.dialog_open || browser.remote_pending.is_some() {
                self.dismiss();
                return;
            }
            let tab = browser.tabs.active();
            let visits: Vec<_> = if let Some(remote) = &tab.remote {
                remote
                    .visits()
                    .map(|(index, location, current)| (index, location.uri(), current))
                    .collect()
            } else {
                tab.navigation
                    .visits()
                    .map(|(index, path, current)| {
                        (
                            index,
                            jwm_file_core::display_native_name(path.as_os_str()),
                            current,
                        )
                    })
                    .collect()
            };
            (Scope::current(&browser), visits)
        };
        let focus = self
            .window
            .upgrade()
            .and_then(|window| gtk::prelude::GtkWindowExt::focus(&window))
            .filter(|widget| !widget.is_ancestor(&self.popup));
        self.origin_focus
            .replace(focus.as_ref().map(ObjectExt::downgrade));
        self.opened.take();
        self.composing.set(false);
        self.entry.set_text("");
        while let Some(row) = self.list.first_child() {
            self.list.remove(&row);
        }
        self.records.borrow_mut().clear();
        let mut counts = HashMap::new();
        for (_, path, _) in &visits {
            *counts.entry(path.as_str()).or_insert(0usize) += 1;
        }
        let mut occurrences = HashMap::new();
        for (visit, path, current) in &visits {
            let occurrence = occurrences.entry(path.as_str()).or_insert(0usize);
            *occurrence += 1;
            let ordinal = (counts[path.as_str()] > 1).then_some(*occurrence);
            let row = path_row(path, *current, ordinal);
            self.records.borrow_mut().push(Record {
                row: row.clone(),
                visit: *visit,
                path: path.clone(),
                current: *current,
            });
            self.list.append(&row);
        }
        self.opened.set(Some(scope));
        self.apply_filter();
    }
    fn apply_filter(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        if self.opened.get().is_none() {
            return;
        }
        self.query
            .replace(PathQuery::new(self.entry.text().as_str()));
        self.list.invalidate_filter();
        let records = self.records.borrow();
        self.empty.set_text(if records.is_empty() {
            "暂无访问记录"
        } else {
            "没有匹配的访问记录"
        });
        let current = records
            .iter()
            .find(|record| record.current)
            .map_or(0, |record| record.visit);
        let previous = self.list.selected_row();
        let selectable = |record: &&Record| {
            record.row.is_child_visible()
                && record.row.is_selectable()
                && record.row.is_activatable()
        };
        let wanted = records
            .iter()
            .filter(selectable)
            .find(|record| previous.as_ref() == Some(&record.row))
            .or_else(|| {
                records.iter().filter(selectable).min_by_key(|record| {
                    (
                        record.visit.abs_diff(current),
                        record.visit > current,
                        record.visit,
                    )
                })
            });
        self.list.select_row(wanted.map(|record| &record.row));
        self.empty
            .set_visible(!records.iter().any(|record| record.row.is_child_visible()));
        drop(records);
        self.reveal_selected();
    }
    fn reveal_selected(&self) {
        crate::popup_list::reveal_selection(&self.popup, &self.list, &self.scroll);
    }
    fn step(&self, forward: bool) {
        let records = self.records.borrow();
        let available = records
            .iter()
            .filter(|record| {
                record.row.is_child_visible()
                    && record.row.is_selectable()
                    && record.row.is_activatable()
            })
            .collect::<Vec<_>>();
        if available.is_empty() {
            return;
        }
        let selected = self.list.selected_row();
        let index = available
            .iter()
            .position(|record| selected.as_ref() == Some(&record.row));
        let next = match (index, forward) {
            (Some(index), true) => (index + 1) % available.len(),
            (Some(index), false) => (index + available.len() - 1) % available.len(),
            (None, true) => 0,
            (None, false) => available.len() - 1,
        };
        self.list.select_row(Some(&available[next].row));
        drop(records);
        self.reveal_selected();
    }
    fn activate(self: &Rc<Self>, row: &gtk::ListBoxRow) {
        let position = row.index();
        if position < 0
            || !self.popup.is_mapped()
            || !row.is_child_visible()
            || !row.is_activatable()
            || self.list.row_at_index(position).as_ref() != Some(row)
        {
            return;
        }
        let visit = {
            let records = self.records.borrow();
            let Some(record) = records.iter().find(|record| &record.row == row) else {
                return;
            };
            if record.current || !self.query.borrow().matches(&[record.path.as_str()]) {
                return;
            }
            record.visit
        };
        let Some(expected) = self.opened.take() else {
            return;
        };
        let generation = self.generation.get();
        self.popup.popdown();
        let history = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(history) = history.upgrade() else {
                return;
            };
            if generation != history.generation.get() {
                return;
            }
            let (Some(_window), Some(state)) = (
                history
                    .window
                    .upgrade()
                    .filter(|window| window.is_visible() && window.is_mapped()),
                history.state.upgrade(),
            ) else {
                return;
            };
            let target = {
                let browser = state.borrow();
                if Scope::current(&browser) != expected || browser.dialog_open {
                    return;
                }
                let tab = browser.tabs.active();
                if let Some(remote) = &tab.remote {
                    remote
                        .history_target(visit)
                        .map(|location| Target::Remote(visit, location))
                } else {
                    tab.navigation
                        .history_destination(visit)
                        .map(Target::Native)
                }
            };
            if let Some(target) = target {
                (history.navigate)(target);
            }
        });
    }
}

pub(super) fn install(
    window: &gtk::ApplicationWindow,
    button: &gtk::MenuButton,
    views: &gtk::Stack,
    state: &Shared,
    model: &FileRowModel,
    navigate: impl Fn(Target) + 'static,
) {
    let popup = gtk::Popover::new();
    popup.set_widget_name("jwm-files-history-popup");
    let entry = gtk::SearchEntry::new();
    entry.set_widget_name("jwm-files-history-entry");
    entry.set_placeholder_text(Some("查找访问记录…"));
    entry.set_hexpand(true);
    let list = gtk::ListBox::new();
    list.set_widget_name("jwm-files-history-list");
    list.add_css_class("navigation-sidebar");
    list.set_activate_on_single_click(true);
    list.set_selection_mode(gtk::SelectionMode::Single);
    list.set_focusable(false);
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .min_content_width(300)
        .max_content_width(480)
        .max_content_height(320)
        .propagate_natural_width(true)
        .propagate_natural_height(true)
        .child(&list)
        .build();
    list.set_adjustment(Some(&scroll.vadjustment()));
    let empty = gtk::Label::new(Some("没有匹配的访问记录"));
    empty.set_widget_name("jwm-files-history-empty");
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
    button.set_popover(Some(&popup));
    let history = Rc::new(History {
        window: window.downgrade(),
        state: Rc::downgrade(state),
        popup: popup.clone(),
        entry: entry.clone(),
        list: list.clone(),
        scroll,
        empty,
        records: RefCell::new(Vec::new()),
        query: RefCell::new(PathQuery::new("")),
        opened: Cell::new(None),
        generation: Cell::new(0),
        composing: Cell::new(false),
        origin_focus: RefCell::new(None),
        navigate: Box::new(navigate),
    });
    list.set_filter_func({
        let history = Rc::downgrade(&history);
        move |row| {
            history.upgrade().is_some_and(|history| {
                history
                    .records
                    .borrow()
                    .get(row.index() as usize)
                    .filter(|record| &record.row == row)
                    .is_some_and(|record| history.query.borrow().matches(&[record.path.as_str()]))
            })
        }
    });
    popup.connect_show({
        let history = Rc::downgrade(&history);
        move |_| {
            if let Some(history) = history.upgrade() {
                history.show();
            }
        }
    });
    popup.connect_map({
        let history = Rc::downgrade(&history);
        move |_| {
            if let Some(history) = history
                .upgrade()
                .filter(|history| history.opened.get().is_some())
            {
                history.entry.grab_focus();
                history.reveal_selected();
            }
        }
    });
    popup.connect_closed({
        let history = Rc::downgrade(&history);
        move |popup| {
            if !popup.is_visible()
                && let Some(history) = history.upgrade()
            {
                history.opened.take();
            }
        }
    });
    entry.connect_changed({
        let history = Rc::downgrade(&history);
        move |_| {
            if let Some(history) = history.upgrade() {
                history.apply_filter();
            }
        }
    });
    entry.connect_activate({
        let history = Rc::downgrade(&history);
        move |_| {
            if let Some(history) = history.upgrade().filter(|history| !history.composing.get())
                && let Some(row) = history.list.selected_row()
            {
                history.activate(&row);
            }
        }
    });
    if let Some(text) = entry.delegate().and_downcast::<gtk::Text>() {
        text.connect_preedit_changed({
            let history = Rc::downgrade(&history);
            move |_, preedit| {
                if let Some(history) = history.upgrade() {
                    history.composing.set(!preedit.is_empty());
                }
            }
        });
    }
    list.connect_row_activated({
        let history = Rc::downgrade(&history);
        move |_, row| {
            if let Some(history) = history.upgrade() {
                history.activate(row);
            }
        }
    });
    let keys = gtk::EventControllerKey::new();
    keys.set_name(Some("jwm-files-history-keys"));
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let history = Rc::downgrade(&history);
        move |_, key, _, modifiers| {
            if !(modifiers & gtk::accelerator_get_default_mod_mask()).is_empty() {
                return glib::Propagation::Proceed;
            }
            let Some(history) = history
                .upgrade()
                .filter(|history| history.opened.get().is_some() && !history.composing.get())
            else {
                return glib::Propagation::Proceed;
            };
            match key {
                gdk::Key::Down | gdk::Key::KP_Down => history.step(true),
                gdk::Key::Up | gdk::Key::KP_Up => history.step(false),
                gdk::Key::Escape => {
                    history.dismiss();
                    history.restore_origin_focus();
                }
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        }
    });
    entry.add_controller(keys);
    model.connect_items_changed({
        let history = Rc::downgrade(&history);
        move |_, _, _, _| {
            if let Some(history) = history.upgrade() {
                history.dismiss();
            }
        }
    });
    window.connect_unmap({
        let history = Rc::downgrade(&history);
        move |_| {
            if let Some(history) = history.upgrade() {
                history.dismiss();
            }
        }
    });
    let action = gio::SimpleAction::new("navigation-history", None);
    action.connect_activate({
        let button = button.downgrade();
        move |_, _| {
            if history
                .state
                .upgrade()
                .is_some_and(|state| !state.borrow().dialog_open)
                && let Some(button) = button.upgrade().filter(WidgetExt::is_mapped)
            {
                button.popup();
            }
        }
    });
    window.add_action(&action);
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let (weak_window, view, weak_state) =
        (window.downgrade(), views.downgrade(), Rc::downgrade(state));
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        if key == gdk::Key::Down
            && modifiers & gtk::accelerator_get_default_mod_mask() == gdk::ModifierType::ALT_MASK
            && let (Some(window), Some(view)) = (weak_window.upgrade(), view.upgrade())
            && (crate::primary_has_focus(&window, &view)
                || weak_state.upgrade().is_some_and(|state| {
                    let browser = state.borrow();
                    browser.tabs.active().remote.is_some()
                        && gtk::prelude::GtkWindowExt::focus(&window)
                            .is_some_and(|focus| focus.is_ancestor(&browser.remote_view.widget))
                }))
            && view.activate_action("win.navigation-history", None).is_ok()
        {
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    window.add_controller(keys);
}
