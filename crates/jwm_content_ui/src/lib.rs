//! Common GTK presentation for typed native content commands.
use gtk::{gdk, glib, prelude::*};
pub use jwm_content_core::commands::Command;
use jwm_content_core::commands::matching;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

/// Open a modal command palette over its owning window.
/// The application dispatches the typed ID through its normal action guards.
pub fn present<Id: Copy + 'static>(
    parent: &impl IsA<gtk::Window>,
    commands: Vec<Command<Id>>,
    execute: impl Fn(Id) + 'static,
) {
    let dialog = gtk::Dialog::builder()
        .title("Command palette")
        .transient_for(parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(490)
        .default_height(320)
        .build();
    dialog.set_widget_name("jwm-command-palette");
    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);

    let search = gtk::Entry::builder().max_length(256).hexpand(true).build();
    search.set_widget_name("jwm-command-search");
    let label = gtk::Label::new(Some("Search commands"));
    label.set_xalign(0.);
    label.set_mnemonic_widget(Some(&search));
    content.append(&label);
    content.append(&search);

    let results = gtk::ListBox::new();
    results.set_widget_name("jwm-command-results");
    results.set_selection_mode(gtk::SelectionMode::Single);
    results.set_activate_on_single_click(true);
    let empty = gtk::Label::new(Some("No matching commands"));
    empty.set_margin_top(12);
    empty.add_css_class("dim-label");
    results.set_placeholder(Some(&empty));
    let scroll = gtk::ScrolledWindow::builder()
        .child(&results)
        .vexpand(true)
        .build();
    content.append(&scroll);

    let visible = Rc::new(RefCell::new(Vec::new()));
    populate(&results, &commands, "", &mut visible.borrow_mut());
    search.connect_changed({
        let visible = visible.clone();
        let results = results.downgrade();
        let scroll = scroll.downgrade();
        move |entry| {
            if let Some(results) = results.upgrade() {
                populate(
                    &results,
                    &commands,
                    &entry.text(),
                    &mut visible.borrow_mut(),
                );
            }
            if let Some(scroll) = scroll.upgrade() {
                scroll.vadjustment().set_value(0.);
            }
        }
    });

    let selected = Rc::new({
        let dialog = dialog.downgrade();
        let fired = Cell::new(false);
        move |index: i32| {
            let Some(id) = usize::try_from(index)
                .ok()
                .and_then(|index| visible.borrow().get(index).copied())
            else {
                return;
            };
            if let Some(dialog) = dialog.upgrade()
                && !fired.replace(true)
            {
                dialog.destroy();
                execute(id);
            }
        }
    });
    search.connect_activate({
        let results = results.downgrade();
        let selected = selected.clone();
        move |_| {
            if let Some(row) = results.upgrade().and_then(|list| list.selected_row()) {
                selected(row.index());
            }
        }
    });
    results.connect_row_activated(move |_, row| selected(row.index()));

    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed({
        let dialog = dialog.downgrade();
        let results = results.downgrade();
        let scroll = scroll.downgrade();
        move |_, key, _, modifiers| {
            if modifiers.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK) {
                return glib::Propagation::Proceed;
            }
            if key == gdk::Key::Escape {
                if let Some(dialog) = dialog.upgrade() {
                    dialog.destroy();
                }
                return glib::Propagation::Stop;
            }
            let delta = match key {
                gdk::Key::Up => -1,
                gdk::Key::Down => 1,
                _ => return glib::Propagation::Proceed,
            };
            if let Some(list) = results.upgrade() {
                let index = list
                    .selected_row()
                    .map_or(0, |row| row.index() + delta)
                    .max(0);
                if let Some(row) = list.row_at_index(index) {
                    list.select_row(Some(&row));
                    if let Some(scroll) = scroll.upgrade()
                        && let Some(bounds) = row.compute_bounds(&list)
                    {
                        let y = f64::from(bounds.y());
                        scroll
                            .vadjustment()
                            .clamp_page(y, y + f64::from(bounds.height()));
                    }
                }
            }
            glib::Propagation::Stop
        }
    });
    dialog.add_controller(keys);
    dialog.connect_response(|dialog, _| dialog.destroy());
    dialog.present();
    search.grab_focus();
}

fn populate<Id: Copy>(
    list: &gtk::ListBox,
    commands: &[Command<Id>],
    query: &str,
    visible: &mut Vec<Id>,
) {
    while let Some(row) = list.row_at_index(0) {
        list.remove(&row);
    }
    visible.clear();
    for index in matching(commands, query) {
        let command = &commands[index];
        visible.push(command.id);
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        row.set_margin_top(8);
        row.set_margin_bottom(8);
        row.set_margin_start(8);
        row.set_margin_end(8);
        let title = gtk::Label::builder()
            .label(command.title)
            .hexpand(true)
            .xalign(0.)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        row.append(&title);
        if let Some(shortcut) = command.shortcut {
            let hint = gtk::Label::new(Some(shortcut));
            hint.add_css_class("dim-label");
            row.append(&hint);
        }
        list.append(&row);
    }
    list.select_row(list.row_at_index(0).as_ref());
}
