//! GTK controls shared by the content applications. Each host retains its
//! command catalog, action guards and ownership of work in progress.
pub mod forms;
pub mod menu;

use gtk::{gdk, glib, prelude::*};
pub use jwm_content_core::commands::Command;
use jwm_content_core::commands::matching;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

/// Text supplied by the host in its own language.
pub struct Labels {
    pub search: &'static str,
    pub placeholder: &'static str,
    pub empty: &'static str,
    pub count: fn(usize) -> String,
    pub hints: &'static [(&'static str, &'static str)],
}

/// Borrowed view of a catalog item. GTK receives plain text even for file
/// names and other user content. The optional badge includes its CSS class.
pub struct Row<'a> {
    pub title: &'a str,
    pub subtitle: Option<&'a str>,
    pub icon: Option<&'a str>,
    pub badge: Option<(&'a str, &'a str)>,
    pub shortcut: Option<&'a str>,
}

/// A palette can be hosted in either a nonmodal Files window or a modal
/// media dialog. The owner supplies window lifetime and widget names.
pub struct Palette {
    pub root: gtk::Box,
    pub search: gtk::SearchEntry,
    pub list: gtk::ListBox,
}

impl Palette {
    /// Bind one snapshot of typed items. The ranker returns distinct catalog
    /// indices in display order. The same mapping drives click and Return.
    pub fn new<T: 'static>(
        window: &impl IsA<gtk::Window>,
        labels: Labels,
        catalog: Vec<T>,
        rank: impl Fn(&[T], &str) -> Vec<usize> + 'static,
        describe: impl Fn(&T) -> Row<'_>,
        execute: impl Fn(&T) + 'static,
    ) -> Self {
        let window = window.as_ref();
        install_styles(window);
        window.add_css_class("jwm-command-palette");
        let root = gtk::Box::new(gtk::Orientation::Vertical, 10);
        root.add_css_class("jwm-palette-body");
        root.set_vexpand(true);

        let search = gtk::SearchEntry::builder()
            .placeholder_text(labels.placeholder)
            .hexpand(true)
            .build();
        search.add_css_class("jwm-palette-search");

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let title = gtk::Label::new(Some(labels.search));
        title.set_hexpand(true);
        title.set_xalign(0.);
        title.add_css_class("jwm-palette-title");
        // Label the public search control, which GTK exposes to AT-SPI.
        title.set_mnemonic_widget(Some(&search));
        header.append(&title);
        let count = gtk::Label::new(None);
        count.add_css_class("jwm-palette-count");
        header.append(&count);
        root.append(&header);
        root.append(&search);

        let list = gtk::ListBox::new();
        list.add_css_class("jwm-palette-list");
        list.set_selection_mode(gtk::SelectionMode::Single);
        list.set_activate_on_single_click(true);
        let empty = gtk::Label::new(Some(labels.empty));
        empty.add_css_class("jwm-palette-empty");

        let scroll = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&list)
            .build();
        root.append(&scroll);
        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        footer.add_css_class("jwm-palette-footer");
        for &(key, action) in labels.hints {
            footer.append(&keycap(key));
            let text = gtk::Label::new(Some(action));
            text.set_margin_end(8);
            footer.append(&text);
        }
        root.append(&footer);

        let catalog = Rc::new(catalog);
        // Build each widget once. A query only changes its position and
        // membership in the visible list.
        let rows: Vec<_> = catalog
            .iter()
            .map(|item| build_row(describe(item)))
            .collect();
        let visible = Rc::new(RefCell::new(Vec::<usize>::new()));
        let adjustment = scroll.vadjustment();
        let refresh = {
            let visible = visible.clone();
            let list = list.downgrade();
            let catalog = catalog.clone();
            let adjustment = adjustment.clone();
            move |query: &str| {
                let Some(list) = list.upgrade() else { return };
                let indices = rank(&catalog, query);
                if *visible.borrow() != indices {
                    // A detached GtkListBoxRow can keep its selected flag
                    // after the list forgets it. Clear both before reuse.
                    list.unselect_all();
                    while let Some(row) = list.row_at_index(0) {
                        list.remove(&row);
                    }
                    for &index in &indices {
                        list.append(&rows[index]);
                    }
                    visible.replace(indices);
                }
                let total = visible.borrow().len();
                // A permanently attached placeholder can appear in the AT-SPI
                // tree even when the list contains matches.
                list.set_placeholder((total == 0).then_some(&empty));
                count.set_text(&(labels.count)(total));
                list.select_row(list.row_at_index(0).as_ref());
                adjustment.set_value(adjustment.lower());
            }
        };
        refresh("");
        search.connect_changed(move |entry| refresh(&entry.text()));

        let activate = Rc::new({
            let window = window.downgrade();
            let fired = Cell::new(false);
            move |row: &gtk::ListBoxRow| {
                let Some(index) = usize::try_from(row.index())
                    .ok()
                    .and_then(|index| visible.borrow().get(index).copied())
                else {
                    return;
                };
                if let Some(window) = window.upgrade()
                    && window.is_visible()
                    && !fired.replace(true)
                {
                    window.destroy();
                    execute(&catalog[index]);
                }
            }
        });
        search.connect_activate({
            let list = list.downgrade();
            let activate = activate.clone();
            move |_| {
                if let Some(row) = list.upgrade().and_then(|list| list.selected_row()) {
                    activate(&row);
                }
            }
        });
        list.connect_row_activated(move |_, row| activate(row));
        bind_navigation(window, &search, &list, adjustment);
        Self { root, search, list }
    }
}

fn bind_navigation(
    window: &gtk::Window,
    search: &gtk::SearchEntry,
    list: &gtk::ListBox,
    adjustment: gtk::Adjustment,
) {
    // The input method owns candidate navigation and confirmation.
    let composing = Rc::new(Cell::new(false));
    if let Some(text) = search.delegate().and_downcast::<gtk::Text>() {
        text.set_max_length(256);
        text.connect_preedit_changed({
            let composing = composing.clone();
            move |_, value| composing.set(!value.is_empty())
        });
    }
    // Let GTK forward text and input-method events if a row received focus.
    search.set_key_capture_widget(Some(list));
    // Reused rows retain the prior allocation until GTK lays out the
    // filtered list. Recheck after a range or viewport change, never on a
    // value-only change from the user's scroll wheel.
    adjustment.connect_changed({
        let list = list.downgrade();
        move |adjustment| {
            let list = list.clone();
            let adjustment = adjustment.downgrade();
            glib::idle_add_local_once(move || {
                if let (Some(list), Some(adjustment)) = (list.upgrade(), adjustment.upgrade())
                    && let Some(row) = list.selected_row()
                {
                    reveal(&row, &list, &adjustment);
                }
            });
        }
    });
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let window = window.downgrade();
        let search = search.downgrade();
        let list = list.downgrade();
        move |_, key, _, modifiers| {
            let Some(search) = search.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if composing.get() {
                return glib::Propagation::Proceed;
            }
            let mods = modifiers & gtk::accelerator_get_default_mod_mask();
            if key == gdk::Key::u && mods == gdk::ModifierType::CONTROL_MASK {
                search.set_text("");
                search.grab_focus();
                return glib::Propagation::Stop;
            }
            if !mods.is_empty() {
                return glib::Propagation::Proceed;
            }
            if key == gdk::Key::Escape {
                if let Some(window) = window.upgrade() {
                    window.destroy();
                }
                return glib::Propagation::Stop;
            }
            let delta = match key {
                gdk::Key::Return | gdk::Key::KP_Enter => {
                    search.emit_activate();
                    return glib::Propagation::Stop;
                }
                gdk::Key::Up | gdk::Key::Page_Up => -1,
                gdk::Key::Down | gdk::Key::Page_Down => 1,
                _ => return glib::Propagation::Proceed,
            };
            if let Some(list) = list.upgrade() {
                let page = matches!(key, gdk::Key::Page_Up | gdk::Key::Page_Down);
                navigate(&list, &adjustment, delta, page);
                if list.focus_child().is_some() {
                    search.grab_focus();
                    search.set_position(-1);
                }
            }
            glib::Propagation::Stop
        }
    });
    window.add_controller(keys);
}

fn navigate(list: &gtk::ListBox, adjustment: &gtk::Adjustment, delta: i32, page: bool) {
    let Some(current) = list.selected_row().or_else(|| list.row_at_index(0)) else {
        return;
    };
    let mut next = current;
    // Page movement uses the actual allocation, including two-line path
    // rows. At either end clamp to the last reachable item.
    let page_height = adjustment.page_size();
    let mut distance = 0.0;
    while let Some(candidate) = list.row_at_index(next.index() + delta) {
        distance += f64::from(if delta > 0 {
            next.allocated_height()
        } else {
            candidate.allocated_height()
        });
        next = candidate;
        if !page || distance >= page_height || distance <= 0. {
            break;
        }
    }
    list.select_row(Some(&next));
    reveal(&next, list, adjustment);
}

fn reveal(row: &gtk::ListBoxRow, list: &gtk::ListBox, adjustment: &gtk::Adjustment) {
    if let Some(bounds) = row.compute_bounds(list) {
        let top = f64::from(bounds.y());
        adjustment.clamp_page(top, top + f64::from(bounds.height()));
    }
}

fn keycap(key: &str) -> gtk::Label {
    let keycap = gtk::Label::new(Some(key));
    keycap.add_css_class("jwm-keycap");
    keycap.set_valign(gtk::Align::Center);
    keycap
}

fn build_row(item: Row<'_>) -> gtk::ListBoxRow {
    let row = gtk::ListBoxRow::new();
    row.set_cursor_from_name(Some("pointer"));
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    if let Some(name) = item.icon {
        let icon = gtk::Image::from_icon_name(name);
        icon.set_pixel_size(18);
        icon.add_css_class("jwm-palette-icon");
        content.append(&icon);
    }
    let texts = gtk::Box::new(gtk::Orientation::Vertical, 2);
    texts.set_hexpand(true);
    texts.set_valign(gtk::Align::Center);
    let title = gtk::Label::new(Some(item.title));
    title.set_xalign(0.);
    title.set_ellipsize(gtk::pango::EllipsizeMode::End);
    texts.append(&title);
    if let Some(sub) = item.subtitle {
        let subtitle = gtk::Label::new(Some(sub));
        subtitle.add_css_class("jwm-palette-subtitle");
        subtitle.set_xalign(0.);
        subtitle.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        texts.append(&subtitle);
    }
    content.append(&texts);
    if let Some((label, class)) = item.badge {
        let badge = gtk::Label::new(Some(label));
        badge.add_css_class("jwm-palette-badge");
        badge.add_css_class(class);
        badge.set_valign(gtk::Align::Center);
        content.append(&badge);
    }
    if let Some(shortcut) = item.shortcut {
        content.append(&keycap(shortcut));
    }
    row.set_child(Some(&content));
    row
}

const STYLES: &str = concat!(
    include_str!("palette.css"),
    "\n",
    include_str!("forms.css"),
    "\n",
    include_str!("menu.css"),
);

fn install_styles(widget: &impl IsA<gtk::Widget>) {
    thread_local! {
        static STYLED: glib::WeakRef<gdk::Display> = glib::WeakRef::new();
    }
    let display = widget.display();
    STYLED.with(|styled| {
        if styled.upgrade().as_ref() == Some(&display) {
            return;
        }
        let provider = gtk::CssProvider::new();
        provider.load_from_data(STYLES);
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        styled.set(Some(&display));
    });
}

/// Open a modal command palette over its owning window.
pub fn present<Id: Copy + 'static>(
    parent: &impl IsA<gtk::Window>,
    commands: Vec<Command<Id>>,
    execute: impl Fn(Id) + 'static,
) {
    present_with_icons(parent, commands, |_| "", execute);
}

/// Use the same presentation and guards with application-specific symbolic icons.
pub fn present_with_icons<Id: Copy + 'static>(
    parent: &impl IsA<gtk::Window>,
    commands: Vec<Command<Id>>,
    icon: impl Fn(Id) -> &'static str,
    execute: impl Fn(Id) + 'static,
) {
    let dialog = gtk::Dialog::builder()
        .title("Command palette")
        .transient_for(parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(520)
        // Size from the initial catalog only. A short set of available
        // actions needs less empty space, and typing never resizes the dialog.
        .default_height(148 + 42 * commands.len().clamp(3, 7) as i32)
        .build();
    dialog.set_widget_name("jwm-command-palette");
    let palette = Palette::new(
        &dialog,
        Labels {
            search: "Search commands",
            placeholder: "Type a command or shortcut…",
            empty: "No matching commands",
            count: |n| {
                if n == 1 {
                    "1 result".into()
                } else {
                    format!("{n} results")
                }
            },
            hints: &[("↑ ↓", "Select"), ("Enter", "Run"), ("Esc", "Close")],
        },
        commands,
        matching,
        |command| {
            let name = icon(command.id);
            Row {
                title: command.title,
                icon: (!name.is_empty()).then_some(name),
                subtitle: None,
                badge: None,
                shortcut: command.shortcut,
            }
        },
        move |command| execute(command.id),
    );
    palette.search.set_widget_name("jwm-command-search");
    palette.list.set_widget_name("jwm-command-results");
    dialog.content_area().append(&palette.root);
    dialog.connect_response(|dialog, _| dialog.destroy());
    dialog.present();
    palette.search.grab_focus();
}

#[cfg(test)]
mod tests;
