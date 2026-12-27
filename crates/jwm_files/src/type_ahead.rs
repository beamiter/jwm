//! Unobtrusive type-ahead quick jump for the primary ListView and GridView.
use crate::{primary_list, row_model::FileRowModel, selection::PrimarySelectionExt};
use gtk4::{self as gtk, gdk, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

const CLEAR_DELAY: Duration = Duration::from_millis(1200);
const MAX_QUERY_CHARS: usize = 48;
const MAX_SCAN_ROWS: u32 = 20_000;

struct State {
    query: String,
    epoch: u64,
    timer: Option<glib::SourceId>,
}

impl State {
    fn new() -> Self {
        Self {
            query: String::new(),
            epoch: 0,
            timer: None,
        }
    }

    fn clear(&mut self, pill: &gtk::Box, label: &gtk::Label) {
        self.query.clear();
        self.epoch = self.epoch.wrapping_add(1);
        if let Some(id) = self.timer.take() {
            id.remove();
        }
        label.set_text("");
        pill.set_visible(false);
        pill.remove_css_class("jwm-type-ahead-miss");
    }
}

/// Find the next matching row index for `query` using case-insensitive prefix
/// matching. When `cycle_from` is `Some(current)` (repeated single-character
/// press), search starts after `current` and wraps around.
pub(crate) fn find_prefix_match<F>(
    count: u32,
    mut name_at: F,
    query: &str,
    cycle_from: Option<u32>,
) -> Option<u32>
where
    F: FnMut(u32) -> Option<String>,
{
    if count == 0 || query.is_empty() {
        return None;
    }
    let limit = count.min(MAX_SCAN_ROWS);
    let needle = query.to_lowercase();
    let start = cycle_from.map_or(0, |pos| (pos.saturating_add(1)) % limit);
    for offset in 0..limit {
        let index = (start + offset) % limit;
        if let Some(name) = name_at(index)
            && name.to_lowercase().starts_with(&needle)
        {
            return Some(index);
        }
    }
    None
}

fn printable_char(key: gdk::Key) -> Option<char> {
    let ch = key.to_unicode()?;
    if ch.is_control() || ch == ' ' {
        return None;
    }
    Some(ch)
}

pub(super) fn install(
    overlay: &gtk::Overlay,
    views: &gtk::Stack,
    list: &gtk::ListView,
    grid: &gtk::GridView,
    selection: &gtk::MultiSelection,
    model: &FileRowModel,
) {
    let pill = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    pill.set_widget_name("jwm-files-type-ahead-pill");
    pill.add_css_class("jwm-type-ahead-pill");
    pill.set_halign(gtk::Align::End);
    pill.set_valign(gtk::Align::End);
    pill.set_margin_end(16);
    pill.set_margin_bottom(14);
    pill.set_can_target(false);
    pill.set_visible(false);

    let icon = gtk::Image::from_icon_name("system-search-symbolic");
    icon.set_pixel_size(14);
    let label = gtk::Label::new(None);
    label.set_widget_name("jwm-files-type-ahead-label");
    label.set_max_width_chars(24);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    pill.append(&icon);
    pill.append(&label);
    overlay.add_overlay(&pill);
    overlay.set_measure_overlay(&pill, false);

    let state = Rc::new(RefCell::new(State::new()));
    let active_flag = Rc::new(Cell::new(false));

    // Clear query whenever directory entries change.
    model.connect_items_changed({
        let (state, active_flag, pill, label) = (
            state.clone(),
            active_flag.clone(),
            pill.downgrade(),
            label.downgrade(),
        );
        move |_, _, _, _| {
            if active_flag.replace(false)
                && let (Some(pill), Some(label)) = (pill.upgrade(), label.upgrade())
            {
                state.borrow_mut().clear(&pill, &label);
            }
        }
    });

    for view in [list.upcast_ref::<gtk::Widget>(), grid.upcast_ref()] {
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let (views_ref, selection_ref, model_ref, state, active_flag, pill_ref, label_ref) = (
            views.downgrade(),
            selection.downgrade(),
            model.downgrade(),
            state.clone(),
            active_flag.clone(),
            pill.downgrade(),
            label.downgrade(),
        );
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            let forbidden = gdk::ModifierType::CONTROL_MASK
                | gdk::ModifierType::ALT_MASK
                | gdk::ModifierType::SUPER_MASK
                | gdk::ModifierType::META_MASK;
            if modifiers.intersects(forbidden) {
                return glib::Propagation::Proceed;
            }
            let (Some(views), Some(selection), Some(model), Some(pill), Some(label)) = (
                views_ref.upgrade(),
                selection_ref.upgrade(),
                model_ref.upgrade(),
                pill_ref.upgrade(),
                label_ref.upgrade(),
            ) else {
                return glib::Propagation::Proceed;
            };
            let Some(active_view) = primary_list::focused_view(&views) else {
                return glib::Propagation::Proceed;
            };
            if selection.model().as_ref() != Some(model.upcast_ref()) || model.n_items() == 0 {
                return glib::Propagation::Proceed;
            }

            if key == gdk::Key::Escape {
                if active_flag.replace(false) {
                    state.borrow_mut().clear(&pill, &label);
                    return glib::Propagation::Stop;
                }
                return glib::Propagation::Proceed;
            }

            if key == gdk::Key::BackSpace {
                if !active_flag.get() {
                    return glib::Propagation::Proceed;
                }
                let mut st = state.borrow_mut();
                st.query.pop();
                if st.query.is_empty() {
                    active_flag.set(false);
                    st.clear(&pill, &label);
                    return glib::Propagation::Stop;
                }
                let query = st.query.clone();
                let matched = find_prefix_match(
                    model.n_items(),
                    |idx| {
                        model
                            .native_name_at(idx)
                            .map(|n| jwm_file_core::display_native_name(&n))
                    },
                    &query,
                    None,
                );
                apply_feedback(
                    &mut st,
                    &state,
                    &active_flag,
                    &pill,
                    &label,
                    &active_view,
                    &selection,
                    &query,
                    matched,
                );
                return glib::Propagation::Stop;
            }

            let Some(ch) = printable_char(key) else {
                return glib::Propagation::Proceed;
            };

            let mut st = state.borrow_mut();
            let repeating_single = st.query.chars().count() == 1
                && st
                    .query
                    .chars()
                    .next()
                    .is_some_and(|prev| prev.to_lowercase().eq(ch.to_lowercase()));
            let cycle_from = if repeating_single {
                let current = selection.selected();
                (current != gtk::INVALID_LIST_POSITION).then_some(current)
            } else {
                if st.query.chars().count() < MAX_QUERY_CHARS {
                    st.query.push(ch);
                }
                None
            };
            let query = st.query.clone();
            let matched = find_prefix_match(
                model.n_items(),
                |idx| {
                    model
                        .native_name_at(idx)
                        .map(|n| jwm_file_core::display_native_name(&n))
                },
                &query,
                cycle_from,
            );
            active_flag.set(true);
            apply_feedback(
                &mut st,
                &state,
                &active_flag,
                &pill,
                &label,
                &active_view,
                &selection,
                &query,
                matched,
            );
            glib::Propagation::Stop
        });
        view.add_controller(keys);
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_feedback(
    st: &mut State,
    state_rc: &Rc<RefCell<State>>,
    active_flag: &Rc<Cell<bool>>,
    pill: &gtk::Box,
    label: &gtk::Label,
    view: &gtk::Widget,
    selection: &gtk::MultiSelection,
    query: &str,
    matched: Option<u32>,
) {
    label.set_text(query);
    pill.set_visible(true);
    if let Some(row) = matched {
        pill.remove_css_class("jwm-type-ahead-miss");
        selection.set_selected(row);
        let _ = view.activate_action("list.scroll-to-item", Some(&row.to_variant()));
    } else {
        pill.add_css_class("jwm-type-ahead-miss");
    }
    st.epoch = st.epoch.wrapping_add(1);
    let ticket = st.epoch;
    if let Some(old) = st.timer.take() {
        old.remove();
    }
    let (state_weak, active_flag, pill_weak, label_weak) = (
        Rc::downgrade(state_rc),
        active_flag.clone(),
        pill.downgrade(),
        label.downgrade(),
    );
    st.timer = Some(glib::timeout_add_local_once(CLEAR_DELAY, move || {
        let Some(state_rc) = state_weak.upgrade() else {
            return;
        };
        let mut st = state_rc.borrow_mut();
        if st.epoch != ticket {
            return;
        }
        st.timer = None;
        active_flag.set(false);
        if let (Some(pill), Some(label)) = (pill_weak.upgrade(), label_weak.upgrade()) {
            st.clear(&pill, &label);
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_match_folds_case_cycles_repeats_and_handles_unicode() {
        let names = ["alpha.txt", "Beta.rs", "beta-2.rs", "报告.pdf", "zebra.png"];
        let lookup = |idx: u32| names.get(idx as usize).map(|s| (*s).to_owned());

        assert_eq!(
            find_prefix_match(names.len() as u32, lookup, "b", None),
            Some(1)
        );
        assert_eq!(
            find_prefix_match(names.len() as u32, lookup, "b", Some(1)),
            Some(2)
        );
        assert_eq!(
            find_prefix_match(names.len() as u32, lookup, "b", Some(2)),
            Some(1),
            "cycling wraps back to the first matching row"
        );
        assert_eq!(
            find_prefix_match(names.len() as u32, lookup, "beta-2", None),
            Some(2)
        );
        assert_eq!(
            find_prefix_match(names.len() as u32, lookup, "报", None),
            Some(3)
        );
        assert_eq!(
            find_prefix_match(names.len() as u32, lookup, "missing", None),
            None
        );
    }
}
