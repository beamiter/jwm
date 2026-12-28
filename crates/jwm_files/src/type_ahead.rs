//! Quick navigation within the visible, immutable directory snapshot.
use crate::{
    drop_copy_ui::FolderRowTargets, language::Language, row_model::FileRowModel,
    selection::PrimarySelectionExt,
};
use gtk4::{self as gtk, gdk, glib, prelude::*};
use jwm_file_core::{FileEntry, NameMatch, NameQuery};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

const CLEAR_DELAY: Duration = Duration::from_millis(1200);
const MAX_QUERY_CHARS: usize = 48;
const SLICE: Duration = Duration::from_millis(2);
const BATCH_ROWS: usize = 128;
const MAX_SLICE_ROWS: usize = 8192;

struct Search {
    text: String,
    query: NameQuery,
    entries: Arc<Vec<FileEntry>>,
    scanned: usize,
    prefixes: bool,
    rows: Vec<u32>,
    offset: i64,
}

impl Search {
    fn new(text: String, entries: Arc<Vec<FileEntry>>) -> Option<Self> {
        Some(Self {
            query: NameQuery::parse(&text)?,
            text,
            entries,
            scanned: 0,
            prefixes: false,
            rows: Vec::new(),
            offset: 0,
        })
    }

    // Keep only indices, never GTK objects. A late prefix outranks all
    // substring hits, even those seen in earlier dispatches.
    fn advance(&mut self) {
        let deadline = Instant::now() + SLICE;
        let stop = (self.scanned + MAX_SLICE_ROWS).min(self.entries.len());
        while self.scanned < stop {
            let end = (self.scanned + BATCH_ROWS).min(stop);
            for i in self.scanned..end {
                match self.query.classify_name(&self.entries[i].name) {
                    Some(NameMatch::Prefix) => {
                        if !self.prefixes {
                            self.rows.clear();
                            self.prefixes = true;
                        }
                        self.rows.push(i as u32);
                    }
                    Some(NameMatch::Substring) if !self.prefixes => self.rows.push(i as u32),
                    _ => {}
                }
            }
            self.scanned = end;
            if Instant::now() >= deadline {
                break;
            }
        }
    }

    fn pending(&self) -> bool {
        self.scanned < self.entries.len()
    }

    fn hit(&self) -> Option<(u32, usize, usize)> {
        if self.pending() || self.rows.is_empty() {
            return None;
        }
        let index = self.offset.rem_euclid(self.rows.len() as i64) as usize;
        Some((self.rows[index], index + 1, self.rows.len()))
    }

    fn repeats(&self, ch: char) -> bool {
        let mut chars = self.text.chars();
        chars
            .next()
            .is_some_and(|first| first.to_lowercase().eq(ch.to_lowercase()))
            && chars.next().is_none()
    }
}

struct Jump {
    search: RefCell<Option<Search>>,
    // Only one GLib source is live, either the next slice or the hide timer.
    source: Cell<Option<glib::SourceId>>,
    model: glib::WeakRef<FileRowModel>,
    selection: glib::WeakRef<gtk::MultiSelection>,
    targets: Vec<(glib::WeakRef<gtk::Widget>, Rc<FolderRowTargets>)>,
    pill: gtk::Box,
    label: gtk::Label,
    count: gtk::Label,
    language: Language,
}

impl Jump {
    fn cancel_source(&self) {
        if let Some(id) = self.source.take() {
            id.remove();
        }
    }

    fn clear(&self) {
        self.cancel_source();
        if self.search.take().is_some() {
            self.pill.set_visible(false);
            self.label.set_text("");
            self.count.set_text("");
            self.count.set_visible(false);
            self.pill.remove_css_class("jwm-type-ahead-miss");
        }
    }

    fn show_count(&self, text: &str) {
        self.count.set_text(text);
        self.count.set_visible(!text.is_empty());
    }

    fn focused(&self) -> Option<(gtk::Widget, &FolderRowTargets)> {
        let window = self.pill.root().and_downcast::<gtk::Window>()?;
        let focus = gtk::prelude::GtkWindowExt::focus(&window)?;
        if focus.ancestor(gtk::Popover::static_type()).is_some() {
            return None;
        }
        self.targets.iter().find_map(|(weak, rows)| {
            let view = weak.upgrade()?;
            (view.is_mapped()
                && (focus == view
                    || focus.is_ancestor(&view)
                    || (focus.is::<gtk::Stack>() && view.is_ancestor(&focus))))
            .then_some((view, rows.as_ref()))
        })
    }

    fn resume(self: &Rc<Self>) {
        let (Some((view, rows)), Some(selection), Some(model)) = (
            self.focused(),
            self.selection.upgrade(),
            self.model.upgrade(),
        ) else {
            self.clear();
            return;
        };
        let mut state = self.search.borrow_mut();
        let Some(search) = state.as_mut() else { return };
        if selection.model().as_ref() != Some(model.upcast_ref())
            || !model.represents(&search.entries)
        {
            drop(state);
            self.clear();
            return;
        }
        search.advance();
        let pending = search.pending();
        let hit = search.hit();
        drop(state);

        let weak = Rc::downgrade(self);
        if pending {
            self.source.set(Some(glib::idle_add_local_once(move || {
                if let Some(jump) = weak.upgrade() {
                    jump.source.take();
                    jump.resume();
                }
            })));
            self.show_count("…");
            return;
        }

        self.source
            .set(Some(glib::timeout_add_local_once(CLEAR_DELAY, move || {
                if let Some(jump) = weak.upgrade() {
                    jump.source.take();
                    jump.clear();
                }
            })));
        if let Some((row, rank, total)) = hit {
            if total > 1 {
                self.show_count(&format!("{rank}/{total}"));
            } else {
                self.show_count("");
            }
            // Selection notifications can synchronously replace the snapshot.
            // Never hold the mutable search borrow across a GTK callback.
            selection.set_selected(row);
            if self.search.borrow().is_some() {
                focus_row(&view, rows, &model, row);
            }
        } else {
            self.pill.add_css_class("jwm-type-ahead-miss");
            self.show_count(self.language.text("无匹配", "No matches"));
        }
    }

    fn key(self: &Rc<Self>, key: gdk::Key, modifiers: gdk::ModifierType) -> glib::Propagation {
        use gdk::{Key, ModifierType};
        use glib::Propagation::{Proceed, Stop};
        let mods = modifiers & gtk::accelerator_get_default_mod_mask();
        if !(mods - ModifierType::SHIFT_MASK).is_empty() {
            return Proceed;
        }
        let (Some((view, _)), Some(model), Some(selection)) = (
            self.focused(),
            self.model.upgrade(),
            self.selection.upgrade(),
        ) else {
            return Proceed;
        };
        if selection.model().as_ref() != Some(model.upcast_ref()) || model.n_items() == 0 {
            return Proceed;
        }
        let mut state = self.search.borrow_mut();
        let ch = key
            .to_unicode()
            .filter(|c| !c.is_control() && !c.is_whitespace());
        let mut text = String::new();
        if let Some(search) = state.as_mut() {
            if key == Key::Escape {
                drop(state);
                self.clear();
                return Stop;
            }
            if mods.is_empty() && matches!(key, Key::Return | Key::KP_Enter | Key::space) {
                // A miss or an unfinished lookup must not open the old selection.
                let Some((row, _, _)) = search.hit() else {
                    return Stop;
                };
                drop(state);
                self.clear();
                if key == Key::space {
                    return Proceed;
                }
                if selection.selected() == row {
                    view.emit_by_name::<()>("activate", &[&row]);
                }
                return Stop;
            }
            if ch.is_some_and(|c| search.repeats(c))
                || (mods.is_empty() && matches!(key, Key::Up | Key::Down))
            {
                search.offset += if key == Key::Up { -1 } else { 1 };
                if !search.pending() {
                    drop(state);
                    self.cancel_source();
                    self.resume();
                }
                return Stop;
            }
            if key == Key::BackSpace {
                text.clone_from(&search.text);
                text.pop();
            } else if ch.is_some() {
                if search.text.chars().count() >= MAX_QUERY_CHARS {
                    return Stop;
                }
                text.clone_from(&search.text);
            } else {
                return Proceed;
            }
        } else if ch.is_none() {
            return Proceed;
        }
        if let Some(ch) = ch {
            text.push(ch);
        }
        if text.is_empty() {
            drop(state);
            self.clear();
            return Stop;
        }
        self.cancel_source();
        *state = Search::new(text.clone(), model.snapshot());
        drop(state);
        self.pill.remove_css_class("jwm-type-ahead-miss");
        self.label.set_text(&text);
        self.pill.set_visible(true);
        self.resume();
        Stop
    }
}

impl Drop for Jump {
    fn drop(&mut self) {
        self.cancel_source();
    }
}

// GTK 4.0's scroll action moves the viewport but may leave the keyboard
// cursor behind. Resolve a realized cell through the factory's row map.
pub(super) fn focus_row(
    view: &gtk::Widget,
    rows: &FolderRowTargets,
    model: &FileRowModel,
    row: u32,
) {
    let _ = view.activate_action("list.scroll-to-item", Some(&row.to_variant()));
    if let Some(item) = rows.realized_position(view, row)
        && item
            .item()
            .is_some_and(|object| Some(object) == model.item(row))
        && let Some(cell) = item.child().and_then(|child| child.parent())
    {
        cell.grab_focus();
    }
}

pub(super) fn install(
    overlay: &gtk::Overlay,
    targets: &[(&gtk::Widget, &Rc<FolderRowTargets>)],
    selection: &gtk::MultiSelection,
    model: &FileRowModel,
    prefix: &str,
) {
    let pill = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .halign(gtk::Align::End)
        .valign(gtk::Align::End)
        .margin_end(16)
        .margin_bottom(14)
        .can_target(false)
        .visible(false)
        .accessible_role(gtk::AccessibleRole::Status)
        .build();
    pill.set_widget_name(&format!("{prefix}-pill"));
    pill.add_css_class("jwm-type-ahead-pill");
    let icon = gtk::Image::from_icon_name("system-search-symbolic");
    icon.set_pixel_size(14);
    let label = gtk::Label::new(None);
    label.set_widget_name(&format!("{prefix}-label"));
    label.set_max_width_chars(24);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    let count = gtk::Label::new(None);
    count.set_widget_name(&format!("{prefix}-count"));
    count.add_css_class("jwm-numeric");
    count.set_visible(false);
    pill.append(&icon);
    pill.append(&label);
    pill.append(&count);
    overlay.add_overlay(&pill);
    overlay.set_measure_overlay(&pill, false);

    let jump = Rc::new(Jump {
        search: RefCell::default(),
        source: Cell::default(),
        model: model.downgrade(),
        selection: selection.downgrade(),
        targets: targets
            .iter()
            .map(|(view, rows)| (view.downgrade(), Rc::clone(rows)))
            .collect(),
        pill,
        label,
        count,
        language: Language::current(),
    });
    model.connect_items_changed({
        let weak = Rc::downgrade(&jump);
        move |_, _, _, _| {
            if let Some(jump) = weak.upgrade() {
                jump.clear();
            }
        }
    });
    selection.connect_selection_changed({
        let weak = Rc::downgrade(&jump);
        move |selection, _, _| {
            if let Some(jump) = weak.upgrade() {
                let changed = jump.search.borrow().as_ref().is_some_and(|search| {
                    search
                        .hit()
                        .is_none_or(|(row, _, _)| row != selection.selected())
                });
                if changed {
                    jump.clear();
                }
            }
        }
    });
    for (view, _) in targets {
        let focus = gtk::EventControllerFocus::new();
        let weak = Rc::downgrade(&jump);
        focus.connect_leave(move |_| {
            if let Some(jump) = weak.upgrade() {
                jump.clear();
            }
        });
        view.add_controller(focus);
    }
    // Capture on the common parent so Backspace precedes both views'
    // navigation handlers regardless of controller installation order.
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed(move |_, key, _, modifiers| jump.key(key, modifiers));
    overlay.add_controller(keys);
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_file_core::{FileKind, Location};

    fn entry(name: &str) -> FileEntry {
        FileEntry {
            name: name.into(),
            location: Location::Local(name.into()),
            kind: FileKind::Regular,
            bytes: None,
            modified: None,
            identity: None,
        }
    }

    fn find(names: &[&str], text: &str) -> Search {
        let mut search = Search::new(
            text.into(),
            Arc::new(names.iter().map(|s| entry(s)).collect()),
        )
        .unwrap();
        while search.pending() {
            search.advance();
        }
        search
    }

    #[test]
    fn prefix_priority_substring_fallback_and_bidirectional_cycles_share_the_live_matcher() {
        let names = [
            "zebra",
            "Beta.rs",
            "beta-2.rs",
            "my_config.toml",
            "报告.pdf",
        ];
        let mut search = find(&names, "b");
        assert!(search.repeats('B'));
        assert_eq!(search.hit(), Some((1, 1, 2)));
        search.offset = -1;
        assert_eq!(search.hit(), Some((2, 2, 2)));
        search.offset = 2;
        assert_eq!(search.hit(), Some((1, 1, 2)));
        assert_eq!(find(&names, "beta-2").hit(), Some((2, 1, 1)));
        assert_eq!(find(&names, "config").hit(), Some((3, 1, 1)));
        assert_eq!(find(&names, "报").hit(), Some((4, 1, 1)));
        assert_eq!(find(&names, "missing").hit(), None);
        assert!(Search::new(String::new(), Arc::default()).is_none());
    }

    #[test]
    fn late_prefix_replaces_substrings_and_counts_the_whole_snapshot() {
        let mut entries = vec![entry("first-target"); 20_001];
        entries.extend([entry("TARGET-1"), entry("target-2")]);
        let mut search = Search::new("target".into(), Arc::new(entries)).unwrap();
        search.advance();
        assert!(search.pending());
        assert_eq!(
            search.hit(),
            None,
            "a partial result cannot move the selection"
        );
        search.offset += 1;
        while search.pending() {
            search.advance();
        }
        assert_eq!(search.hit(), Some((20_002, 2, 2)));
        assert_eq!(search.rows, [20_001, 20_002]);
    }
}
