//! Selection commands for the primary view's committed rows.
use crate::{
    Shared, context_scope::Scope, find_in_folder::Finder, primary_list, row_model::FileRowModel,
};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use std::rc::Rc;

#[derive(Clone, Copy)]
enum Change {
    All,
    Invert,
    Clear,
}

const COMMANDS: [Change; 3] = [Change::All, Change::Invert, Change::Clear];

impl Change {
    fn action(self) -> &'static str {
        match self {
            Self::All => "select-all",
            Self::Invert => "invert-selection",
            Self::Clear => "clear-selection",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::All => "全选（Ctrl+A）",
            Self::Invert => "反选（Ctrl+I）",
            Self::Clear => "清除选区（Ctrl+Shift+A）",
        }
    }

    fn shortcut(key: gdk::Key, modifiers: gdk::ModifierType) -> Option<Self> {
        use gdk::{Key, ModifierType};
        let modifiers = modifiers & gtk::accelerator_get_default_mod_mask();
        let control = ModifierType::CONTROL_MASK;
        match key {
            Key::a | Key::A if modifiers == control => Some(Self::All),
            Key::i | Key::I if modifiers == control => Some(Self::Invert),
            Key::a | Key::A if modifiers == (control | ModifierType::SHIFT_MASK) => {
                Some(Self::Clear)
            }
            _ => None,
        }
    }

    fn apply(self, selection: &gtk::MultiSelection, count: u32) {
        let current = selection.selection();
        let all = gtk::Bitset::new_range(0, count);
        let target = match self {
            Self::All => all.clone(),
            Self::Invert => {
                let complement = all.copy();
                complement.subtract(&current);
                complement
            }
            Self::Clear => gtk::Bitset::new_empty(),
        };
        if !current.equals(&target) {
            selection.set_selection(&target, &all);
        }
    }
}

pub(super) fn append_menu(menu: &gio::Menu) {
    let selection = gio::Menu::new();
    for change in COMMANDS {
        selection.append(
            Some(change.label()),
            Some(&format!("win.{}", change.action())),
        );
    }
    selection.append(
        Some("按通配符选择…（Ctrl+M）"),
        Some("win.select-by-pattern"),
    );
    menu.append_submenu(Some("选择"), &selection);
}

pub(super) fn install(
    window: &gtk::ApplicationWindow,
    state: &Shared,
    selection: &gtk::MultiSelection,
    model: &FileRowModel,
    views: &gtk::Stack,
    finder: &Rc<Finder>,
) {
    for change in COMMANDS {
        let action = gio::SimpleAction::new(change.action(), None);
        let (window_ref, state, selection, model, views, finder) = (
            window.downgrade(),
            Rc::downgrade(state),
            selection.downgrade(),
            model.downgrade(),
            views.downgrade(),
            Rc::downgrade(finder),
        );
        action.connect_activate(move |_, _| {
            let (Some(window), Some(state), Some(selection), Some(model)) = (
                window_ref.upgrade(),
                state.upgrade(),
                selection.upgrade(),
                model.upgrade(),
            ) else {
                return;
            };
            if crate::comparison::has_focus(&window)
                || selection.model().as_ref() != Some(model.upcast_ref())
                || Scope::observe(&state.borrow(), &model).is_none()
            {
                return;
            }
            if let Some(finder) = finder.upgrade() {
                finder.cancel_pending_selection();
            }
            change.apply(&selection, model.n_items());
            if views
                .upgrade()
                .as_ref()
                .and_then(primary_list::focused_view)
                .is_none()
            {
                crate::focus_current_view(&views);
            }
        });
        window.add_action(&action);
    }
    let keys = gtk::EventControllerKey::new();
    #[cfg(test)]
    keys.set_property("name", "jwm-files-selection-shortcuts");
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let stack = views.downgrade();
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        if let Some(change) = Change::shortcut(key, modifiers)
            && let Some(view) = stack
                .upgrade()
                .as_ref()
                .and_then(primary_list::focused_view)
        {
            let _ = view.activate_action(&format!("win.{}", change.action()), None);
            // A loading view must not fall back to GTK's unguarded Select All.
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    views.add_controller(keys);
}
