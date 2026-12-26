//! GTK controls shared by the content applications. Each host retains its
//! command catalog, action guards and ownership of work in progress.
pub mod accessibility;
pub mod forms;
pub mod menu;
pub mod results;
pub mod theme_bridge;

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
    pub clear: &'static str,
    pub close: &'static str,
    /// One-based selected position and filtered count, both zero when empty.
    pub count: fn(usize, usize) -> String,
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
        count.set_widget_name("jwm-palette-position");
        header.append(&count);
        root.append(&header);
        root.append(&search);

        let list = gtk::ListBox::new();
        list.add_css_class("jwm-palette-list");
        list.set_selection_mode(gtk::SelectionMode::Single);
        list.set_activate_on_single_click(true);
        let empty = gtk::Box::new(gtk::Orientation::Vertical, 10);
        empty.add_css_class("jwm-palette-empty");
        empty.set_valign(gtk::Align::Center);
        let message = gtk::Label::new(Some(labels.empty));
        message.set_wrap(true);
        message.set_justify(gtk::Justification::Center);
        empty.append(&message);
        let clear = gtk::Button::with_label(labels.clear);
        clear.set_widget_name("jwm-palette-clear");
        clear.add_css_class("jwm-palette-clear");
        clear.set_halign(gtk::Align::Center);
        clear.connect_clicked({
            let search = search.downgrade();
            move |_| {
                if let Some(search) = search.upgrade() {
                    clear_search(&search);
                }
            }
        });
        empty.append(&clear);

        let scroll = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&list)
            .build();
        root.append(&scroll);
        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        footer.add_css_class("jwm-palette-footer");
        let navigation = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let recovery = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        for &(key, action) in labels.hints {
            append_hint(&navigation, key, action);
        }
        append_hint(&recovery, "Ctrl+U", labels.clear);
        footer.append(&navigation);
        footer.append(&recovery);
        append_hint(&footer, "Esc", labels.close);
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
        list.connect_row_selected({
            let count = count.clone();
            let visible = visible.clone();
            move |_, row| {
                if let Some(index) = row.and_then(|row| usize::try_from(row.index()).ok()) {
                    let total = visible.borrow().len();
                    if index < total {
                        count.set_text(&(labels.count)(index + 1, total));
                    }
                }
            }
        });
        let refresh = {
            let clear = clear.clone();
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
                let can_clear = total == 0 && !query.is_empty() && !catalog.is_empty();
                navigation.set_visible(total != 0);
                recovery.set_visible(can_clear);
                clear.set_visible(can_clear);
                list.set_placeholder((total == 0).then_some(&empty));
                if total == 0 {
                    count.set_text(&(labels.count)(0, 0));
                } else {
                    list.select_row(list.row_at_index(0).as_ref());
                }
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
        bind_navigation(window, &search, &list, &clear, adjustment);
        Self { root, search, list }
    }
}

fn clear_search(search: &gtk::SearchEntry) {
    search.grab_focus();
    search.set_text("");
}

/// Arm the clear button only while its own empty state has keyboard focus.
fn bind_clear_release(
    keys: &gtk::EventControllerKey,
    window: &gtk::Window,
    clear: &gtk::Button,
) -> Rc<Cell<Option<u32>>> {
    // Keep the empty result in place until release so repeated Enter
    // cannot run the first command that a successful clear restores.
    let pending_clear = Rc::new(Cell::new(None::<u32>));
    keys.connect_key_released({
        let pending = pending_clear.clone();
        let clear = clear.downgrade();
        move |_, _, code, _| {
            if pending.get() == Some(code) {
                pending.set(None);
                if let Some(clear) = clear.upgrade()
                    && clear.is_mapped()
                    && clear.has_focus()
                {
                    clear.emit_clicked();
                }
            }
        }
    });
    window.connect_is_active_notify({
        let pending = pending_clear.clone();
        move |window| {
            if !window.is_active() {
                pending.set(None);
            }
        }
    });
    pending_clear
}

fn bind_navigation(
    window: &gtk::Window,
    search: &gtk::SearchEntry,
    list: &gtk::ListBox,
    clear: &gtk::Button,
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
    let pending_clear = bind_clear_release(&keys, window, clear);
    keys.connect_key_pressed({
        let window = window.downgrade();
        let search = search.downgrade();
        let list = list.downgrade();
        let clear = clear.downgrade();
        move |_, key, code, modifiers| {
            if pending_clear.get() == Some(code) {
                return glib::Propagation::Stop;
            }
            let Some(search) = search.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if composing.get() {
                return glib::Propagation::Proceed;
            }
            let mods = modifiers & gtk::accelerator_get_default_mod_mask();
            if key == gdk::Key::u && mods == gdk::ModifierType::CONTROL_MASK {
                clear_search(&search);
                return glib::Propagation::Stop;
            }
            if let Some(clear) = clear.upgrade().filter(|button| button.is_mapped()) {
                // Enter in the search field is deliberately inert with no
                // matches. Only an explicitly focused recovery button acts.
                if clear.has_focus()
                    && mods.is_empty()
                    && matches!(key, gdk::Key::Return | gdk::Key::KP_Enter)
                {
                    pending_clear.set(Some(code));
                    return glib::Propagation::Stop;
                }
                if key == gdk::Key::Tab && mods.is_empty() && search.focus_child().is_some() {
                    clear.grab_focus();
                    return glib::Propagation::Stop;
                }
                if matches!(key, gdk::Key::Tab | gdk::Key::ISO_Left_Tab)
                    && mods == gdk::ModifierType::SHIFT_MASK
                    && clear.has_focus()
                {
                    search.grab_focus();
                    search.set_position(-1);
                    return glib::Propagation::Stop;
                }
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
                // Home and End remain native caret keys while editing text.
                gdk::Key::Home | gdk::Key::End if search.text().is_empty() => {
                    if let Some(list) = list.upgrade() {
                        let row = if key == gdk::Key::Home {
                            list.row_at_index(0)
                        } else {
                            list.last_child().and_downcast::<gtk::ListBoxRow>()
                        };
                        if let Some(row) = row {
                            list.select_row(Some(&row));
                            reveal(&row, &list, &adjustment);
                            search.grab_focus();
                        }
                    }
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

fn append_hint(group: &gtk::Box, key: &str, action: &str) {
    group.append(&keycap(key));
    let label = gtk::Label::new(Some(action));
    label.set_margin_end(8);
    group.append(&label);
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
    theme_bridge::sync_display_from_jwm(widget);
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
            clear: "Clear search",
            close: "Close",
            count: |position, total| match total {
                0 => "0 results".into(),
                1 => "1 result".into(),
                _ => format!("{position} of {total}"),
            },
            hints: &[("↑ ↓", "Select"), ("Enter", "Run")],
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
