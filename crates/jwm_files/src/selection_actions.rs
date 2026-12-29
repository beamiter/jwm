//! Shared selection commands for committed directory rows.
use crate::{
    Shared, context_scope::Scope, find_in_folder::Finder, primary_list, row_model::FileRowModel,
};
use gtk4::{self as gtk, gdk, gio, glib, prelude::*};
use jwm_file_core::{FileEntry, FileKind};
use std::{
    cell::{Cell, RefCell},
    ffi::OsStr,
    path::Path,
    rc::Rc,
};

struct Checkpoint {
    scope: Scope,
    before: gtk::Bitset,
    after: gtk::Bitset,
}

type PreviousSelection = Rc<RefCell<Option<Checkpoint>>>;

/// Restore only the changed positions, using owned masks. Callers bind the
/// two sets to their committed directory snapshot before entering this layer.
pub(super) fn restore_bulk_selection(
    selection: &gtk::MultiSelection,
    before: &gtk::Bitset,
    after: &gtk::Bitset,
) -> bool {
    if !after.equals(&selection.selection()) {
        return false;
    }
    let changed = before.copy();
    changed.difference(after);
    selection.set_selection(before, &changed);
    before.equals(&selection.selection())
}

pub(super) fn restore_key_latch(
    owner: &impl IsA<gtk::Widget>,
    keys: &gtk::EventControllerKey,
) -> Rc<Cell<Option<u32>>> {
    let held = Rc::new(Cell::new(None::<u32>));
    keys.connect_key_released({
        let held = held.clone();
        move |_, _, code, _| {
            if held.get() == Some(code) {
                held.set(None);
            }
        }
    });
    let focus = gtk::EventControllerFocus::new();
    focus.connect_leave({
        let held = held.clone();
        move |_| held.set(None)
    });
    owner.add_controller(focus);
    held
}

fn remember(
    previous: &PreviousSelection,
    action: &gio::SimpleAction,
    state: &Shared,
    model: &FileRowModel,
    selection: &gtk::MultiSelection,
    before: gtk::Bitset,
    scope: Scope,
) {
    let after = selection.selection().copy();
    if before.equals(&after) {
        return;
    }
    if Scope::observe(&state.borrow(), model).is_some_and(|current| scope.matches(&current)) {
        previous.replace(Some(Checkpoint {
            scope,
            before,
            after,
        }));
        action.set_enabled(true);
    }
}

fn extension_bytes(name: &OsStr) -> Option<&[u8]> {
    Path::new(name)
        .extension()
        .filter(|ext| !ext.is_empty())
        .map(OsStr::as_encoded_bytes)
}

/// Return every committed row position sharing the anchor entry's kind and,
/// for regular files, its ASCII-case-insensitive native extension (including
/// extensionless). An undecodable suffix is still an extension of its own.
pub(crate) fn same_kind_positions(entries: &[FileEntry], anchor: usize) -> Vec<u32> {
    let Some(target) = entries.get(anchor) else {
        return Vec::new();
    };
    let target_ext = extension_bytes(&target.name);
    entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            if entry.kind != target.kind {
                return false;
            }
            if target.kind != FileKind::Regular {
                return true;
            }
            match (target_ext, extension_bytes(&entry.name)) {
                (Some(wanted), Some(actual)) => wanted.eq_ignore_ascii_case(actual),
                (None, None) => true,
                _ => false,
            }
        })
        .filter_map(|(idx, _)| u32::try_from(idx).ok())
        .collect()
}

#[derive(Clone, Copy)]
pub(super) enum Change {
    All,
    Invert,
    Clear,
}

pub(super) const COMMANDS: [Change; 3] = [Change::All, Change::Invert, Change::Clear];

impl Change {
    pub(super) fn action(self) -> &'static str {
        match self {
            Self::All => "select-all",
            Self::Invert => "invert-selection",
            Self::Clear => "clear-selection",
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::All => "全选（Ctrl+A）",
            Self::Invert => "反选（Ctrl+I）",
            Self::Clear => "清除选区（Ctrl+Shift+A）",
        }
    }

    pub(super) fn shortcut(key: gdk::Key, modifiers: gdk::ModifierType) -> Option<Self> {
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

    pub(super) fn apply(self, selection: &gtk::MultiSelection, count: u32) {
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
        Some("恢复上次批量选区（Ctrl+Alt+Z）"),
        Some("win.restore-selection"),
    );
    selection.append(
        Some("按通配符选择…（Ctrl+M）"),
        Some("win.select-by-pattern"),
    );
    selection.append(
        Some("选择同类型/扩展名（Ctrl+Shift+M）"),
        Some("win.select-same-kind"),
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
    let previous: PreviousSelection = Rc::new(RefCell::new(None));
    let restore = gio::SimpleAction::new("restore-selection", None);
    restore.set_enabled(false);
    let invalidate = {
        let previous = previous.clone();
        let restore = restore.downgrade();
        move || {
            previous.take();
            if let Some(restore) = restore.upgrade() {
                restore.set_enabled(false);
            }
        }
    };
    selection.connect_selection_changed({
        let invalidate = invalidate.clone();
        move |_, _, _| invalidate()
    });
    selection.connect_model_notify({
        let invalidate = invalidate.clone();
        move |_| invalidate()
    });
    model.connect_items_changed(move |_, _, _, _| invalidate());
    restore.connect_activate({
        let (state, model, selection, views, window, finder, previous) = (
            Rc::downgrade(state),
            model.downgrade(),
            selection.downgrade(),
            views.downgrade(),
            window.downgrade(),
            Rc::downgrade(finder),
            previous.clone(),
        );
        move |action, _| {
            let (Some(state), Some(model), Some(selection), Some(window)) = (
                state.upgrade(),
                model.upgrade(),
                selection.upgrade(),
                window.upgrade(),
            ) else {
                return;
            };
            if crate::comparison::has_focus(&window) {
                return;
            }
            let Some(mut saved) = previous.take() else {
                return;
            };
            action.set_enabled(false);
            if selection.model().as_ref() != Some(model.upcast_ref())
                || !saved.after.equals(&selection.selection())
                || !Scope::observe(&state.borrow(), &model)
                    .is_some_and(|scope| saved.scope.matches(&scope))
            {
                return;
            }
            if let Some(finder) = finder.upgrade() {
                finder.cancel_pending_selection();
            }
            let restored = restore_bulk_selection(&selection, &saved.before, &saved.after);
            if Scope::observe(&state.borrow(), &model)
                .is_some_and(|scope| saved.scope.matches(&scope))
                && restored
            {
                std::mem::swap(&mut saved.before, &mut saved.after);
                previous.replace(Some(saved));
                action.set_enabled(true);
            }
            crate::focus_current_view(&views);
        }
    });
    window.add_action(&restore);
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
        let previous = previous.clone();
        let restore = restore.clone();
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
            {
                return;
            }
            let Some(scope) = Scope::observe(&state.borrow(), &model) else {
                return;
            };
            if let Some(finder) = finder.upgrade() {
                finder.cancel_pending_selection();
            }
            let before = selection.selection().copy();
            change.apply(&selection, model.n_items());
            remember(
                &previous, &restore, &state, &model, &selection, before, scope,
            );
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
    {
        let same_kind = gio::SimpleAction::new("select-same-kind", None);
        let previous = previous.clone();
        let restore = restore.clone();
        let (window_ref, state, selection, model, views, finder) = (
            window.downgrade(),
            Rc::downgrade(state),
            selection.downgrade(),
            model.downgrade(),
            views.downgrade(),
            Rc::downgrade(finder),
        );
        same_kind.connect_activate(move |_, _| {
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
            {
                return;
            }
            let current = selection.selection().copy();
            if current.is_empty() {
                return;
            }
            let anchor = current.minimum() as usize;
            let (matches, scope) = {
                let browser = state.borrow();
                let Some(scope) = Scope::observe(&browser, &model) else {
                    return;
                };
                (same_kind_positions(&browser.entries, anchor), scope)
            };
            if matches.is_empty() {
                return;
            }
            if let Some(finder) = finder.upgrade() {
                finder.cancel_pending_selection();
            }
            let target = gtk::Bitset::new_empty();
            for pos in matches {
                target.add(pos);
            }
            let all = gtk::Bitset::new_range(0, model.n_items());
            if !current.equals(&target) {
                selection.set_selection(&target, &all);
                remember(
                    &previous, &restore, &state, &model, &selection, current, scope,
                );
            }
            if views
                .upgrade()
                .as_ref()
                .and_then(primary_list::focused_view)
                .is_none()
            {
                crate::focus_current_view(&views);
            }
        });
        window.add_action(&same_kind);
    }
    let keys = gtk::EventControllerKey::new();
    #[cfg(test)]
    keys.set_property("name", "jwm-files-selection-shortcuts");
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    // Restoring twice returns to the original selection. Consume repeats
    // until release, including when the modifier keys are released first.
    let held = restore_key_latch(views, &keys);
    let stack = views.downgrade();
    keys.connect_key_pressed(move |_, key, code, modifiers| {
        if held.get() == Some(code) {
            return glib::Propagation::Stop;
        }
        let masked = modifiers & gtk::accelerator_get_default_mod_mask();
        if matches!(key, gdk::Key::z | gdk::Key::Z)
            && masked == (gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK)
            && let Some(view) = stack
                .upgrade()
                .as_ref()
                .and_then(primary_list::focused_view)
        {
            held.set(Some(code));
            let _ = view.activate_action("win.restore-selection", None);
            return glib::Propagation::Stop;
        }
        if matches!(key, gdk::Key::m | gdk::Key::M)
            && masked == (gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK)
            && let Some(view) = stack
                .upgrade()
                .as_ref()
                .and_then(primary_list::focused_view)
        {
            let _ = view.activate_action("win.select-same-kind", None);
            return glib::Propagation::Stop;
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_file_core::Location;

    fn entry(name: &str, kind: FileKind) -> FileEntry {
        native_entry(OsStr::new(name), kind)
    }

    fn native_entry(name: &OsStr, kind: FileKind) -> FileEntry {
        FileEntry {
            location: Location::Local(name.into()),
            name: name.into(),
            kind,
            identity: None,
            bytes: None,
            modified: None,
        }
    }

    #[test]
    fn same_kind_groups_case_folded_extensions_folders_and_extensionless_files() {
        let entries = [
            entry("dir-a", FileKind::Directory),
            entry("dir-b", FileKind::Directory),
            entry("Makefile", FileKind::Regular),
            entry("LICENSE", FileKind::Regular),
            entry("photo.png", FileKind::Regular),
            entry("banner.PNG", FileKind::Regular),
            entry("main.rs", FileKind::Regular),
            entry("link-a", FileKind::Symlink),
            entry("link-b", FileKind::Symlink),
        ];
        assert_eq!(same_kind_positions(&entries, 0), vec![0, 1]);
        assert_eq!(same_kind_positions(&entries, 2), vec![2, 3]);
        assert_eq!(same_kind_positions(&entries, 4), vec![4, 5]);
        assert_eq!(same_kind_positions(&entries, 6), vec![6]);
        assert_eq!(same_kind_positions(&entries, 7), vec![7, 8]);
        assert!(same_kind_positions(&entries, 99).is_empty());
    }

    #[test]
    fn same_kind_keeps_native_extensions_distinct_from_extensionless_and_lookalike_names() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};

        let raw = [
            b"a.\x80PNG".as_slice(),
            b"b.\x80png".as_slice(),
            b"c.\x81png".as_slice(),
        ]
        .map(|bytes| OsString::from_vec(bytes.to_vec()));
        let entries = [
            native_entry(&raw[0], FileKind::Regular),
            native_entry(&raw[1], FileKind::Regular),
            native_entry(&raw[2], FileKind::Regular),
            entry("README", FileKind::Regular),
            entry("trailing.", FileKind::Regular),
            entry(".profile", FileKind::Regular),
            entry("lookalike.�png", FileKind::Regular),
            native_entry(&raw[0], FileKind::Directory),
            native_entry(&raw[1], FileKind::Directory),
            native_entry(&raw[0], FileKind::Symlink),
            native_entry(&raw[2], FileKind::Symlink),
        ];
        assert_eq!(same_kind_positions(&entries, 0), [0, 1]);
        assert_eq!(same_kind_positions(&entries, 1), [0, 1]);
        assert_eq!(same_kind_positions(&entries, 2), [2]);
        assert_eq!(same_kind_positions(&entries, 3), [3, 4, 5]);
        assert_eq!(same_kind_positions(&entries, 6), [6]);
        assert_eq!(same_kind_positions(&entries, 7), [7, 8]);
        assert_eq!(same_kind_positions(&entries, 9), [9, 10]);
    }

    #[test]
    fn same_kind_preserves_ascii_only_case_folding_for_unicode_extensions() {
        let entries = [
            entry("first.ÉXT", FileKind::Regular),
            entry("second.Éxt", FileKind::Regular),
            entry("third.éxt", FileKind::Regular),
            entry("fourth.ǅ", FileKind::Regular),
            entry("fifth.ǆ", FileKind::Regular),
        ];
        assert_eq!(same_kind_positions(&entries, 0), [0, 1]);
        assert_eq!(same_kind_positions(&entries, 2), [2]);
        assert_eq!(same_kind_positions(&entries, 3), [3]);
        assert_eq!(same_kind_positions(&entries, 4), [4]);
    }
}
