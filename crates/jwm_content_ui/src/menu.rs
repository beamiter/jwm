//! Shared context menus with typed actions and native GTK button navigation.
use gtk::{gdk, glib, prelude::*};
use std::{cell::Cell, rc::Rc};

/// Keep GTK's menu model, submenu navigation and action bindings. The
/// calling surface retains ownership of selection targets and dismissal.
pub fn from_model(model: Option<&impl IsA<gtk::gio::MenuModel>>) -> gtk::PopoverMenu {
    let popup = gtk::PopoverMenu::from_model(model);
    crate::install_styles(&popup);
    popup.add_css_class("jwm-model-menu");
    popup
}

pub struct Item<A> {
    pub action: A,
    pub label: &'static str,
    pub icon: &'static str,
    pub widget_name: &'static str,
    pub destructive: bool,
}

/// Attach a menu to its owner. Actions retain the application's own guards.
pub fn attach<A: Clone + 'static>(
    owner: &impl IsA<gtk::Widget>,
    items: impl IntoIterator<Item = Item<A>>,
    activate: impl Fn(A) + 'static,
) {
    let owner = owner.as_ref();
    let menu = gtk::Popover::new();
    crate::install_styles(&menu);
    menu.set_parent(owner);
    menu.set_has_arrow(false);
    menu.add_css_class("jwm-context-menu");
    let rows = gtk::Box::new(gtk::Orientation::Vertical, 2);
    rows.set_margin_top(6);
    rows.set_margin_bottom(6);
    rows.set_margin_start(6);
    rows.set_margin_end(6);
    let activate = Rc::new(activate);
    let dispatched = Rc::new(Cell::new(false));
    for item in items {
        let button = gtk::Button::with_label(item.label);
        button.set_widget_name(item.widget_name);
        decorate_button(&button, item.icon);
        if item.destructive {
            button.add_css_class("destructive-action");
        }
        let (menu, activate, dispatched) = (menu.downgrade(), activate.clone(), dispatched.clone());
        button.connect_clicked(move |button| {
            let Some(menu) = menu.upgrade() else { return };
            if !menu.is_visible() || !button.is_sensitive() || dispatched.replace(true) {
                return;
            }
            menu.popdown();
            activate(item.action.clone());
        });
        rows.append(&button);
    }
    menu.set_child(Some(&rows));
    let weak_rows = rows.downgrade();
    menu.connect_map(move |_| {
        dispatched.set(false);
        if let Some(rows) = weak_rows.upgrade()
            && let Some(first) = rows.first_child()
        {
            first.grab_focus();
        }
    });
    let weak_owner = owner.downgrade();
    menu.connect_closed(move |_| {
        if let Some(owner) = weak_owner.upgrade() {
            owner.grab_focus();
        }
    });
    let right = gtk::GestureClick::new();
    right.set_button(3);
    let weak_menu = menu.downgrade();
    right.connect_pressed(move |gesture, _, x, y| {
        if let Some(menu) = weak_menu.upgrade() {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            menu.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
            menu.popup();
        }
    });
    owner.add_controller(right);
    let keys = gtk::EventControllerKey::new();
    let weak_menu = menu.downgrade();
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        let modifiers = modifiers & gtk::accelerator_get_default_mod_mask();
        if (key == gdk::Key::Menu && modifiers.is_empty())
            || (key == gdk::Key::F10 && modifiers == gdk::ModifierType::SHIFT_MASK)
        {
            if let Some(menu) = weak_menu.upgrade() {
                menu.set_pointing_to(None);
                menu.popup();
            }
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    owner.add_controller(keys);
    owner.connect_destroy(move |_| menu.unparent());
}

/// Style an existing menu without replacing its guarded action connections.
pub fn style_existing(popover: &gtk::Popover, buttons: &[(&gtk::Button, &str)]) {
    crate::install_styles(popover);
    popover.add_css_class("jwm-context-menu");
    popover.set_has_arrow(false);
    for (button, icon) in buttons {
        decorate_button(button, icon);
    }
}

fn decorate_button(button: &gtk::Button, icon: &str) {
    let title = button.label().unwrap_or_default();
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    row.append(&gtk::Image::from_icon_name(icon));
    let label = gtk::Label::new(Some(&title));
    label.set_xalign(0.);
    label.set_hexpand(true);
    label.set_mnemonic_widget(Some(button));
    row.append(&label);
    button.set_child(Some(&row));
    button.add_css_class("flat");
    button.set_cursor_from_name(Some("pointer"));
}
