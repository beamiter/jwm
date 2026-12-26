//! Keep a popover's selected row in view while its filter input has focus.
use gtk4::{self as gtk, gdk, glib, prelude::*};
use std::cell::Cell;

pub(super) fn selectable(row: &gtk::ListBoxRow) -> bool {
    row.is_child_visible() && row.is_selectable() && row.is_activatable()
}

fn candidates(
    list: &gtk::ListBox,
    selected: Option<&gtk::ListBoxRow>,
    forward: bool,
) -> impl Iterator<Item = gtk::ListBoxRow> {
    let adjacent = move |widget: &gtk::Widget| {
        if forward {
            widget.next_sibling()
        } else {
            widget.prev_sibling()
        }
    };
    let first = match selected {
        Some(row) => adjacent(row.upcast_ref()),
        None if forward => list.first_child(),
        None => list.last_child(),
    };
    std::iter::successors(first, adjacent)
        .filter_map(|widget| widget.downcast::<gtk::ListBoxRow>().ok())
        .filter(selectable)
}

// Walk actual row positions, so variable heights and the disabled current
// visit take up their share of the page. Before layout, move one row.
fn page_target<T>(
    mut rows: impl Iterator<Item = T>,
    origin: Option<f64>,
    page: f64,
    top: impl Fn(&T) -> Option<f64>,
) -> Option<T> {
    let mut target = rows.next()?;
    if let Some(origin) = origin.filter(|_| page > 0.0) {
        for row in rows {
            if !top(&row).is_some_and(|y| (y - origin).abs() <= page) {
                break;
            }
            target = row;
        }
    }
    Some(target)
}

pub(super) fn handle_key(
    key: gdk::Key,
    modifiers: gdk::ModifierType,
    popup: &gtk::Popover,
    list: &gtk::ListBox,
    scroller: &gtk::ScrolledWindow,
    dismiss: impl FnOnce(),
) -> glib::Propagation {
    let modifiers = modifiers & gtk::accelerator_get_default_mod_mask();
    let next = if modifiers == gdk::ModifierType::ALT_MASK {
        // Plain and Ctrl+Home/End both move the caret in GTK text fields.
        let from_start = match key {
            gdk::Key::Home | gdk::Key::KP_Home => true,
            gdk::Key::End | gdk::Key::KP_End => false,
            _ => return glib::Propagation::Proceed,
        };
        if let Some(app) = popup
            .root()
            .and_downcast::<gtk::Window>()
            .and_then(|window| window.application())
            && !app
                .actions_for_accel(&gtk::accelerator_name(key, modifiers))
                .is_empty()
        {
            return glib::Propagation::Proceed;
        }
        candidates(list, None, from_start).next()
    } else if modifiers.is_empty() {
        let (forward, by_page) = match key {
            gdk::Key::Down | gdk::Key::KP_Down => (true, false),
            gdk::Key::Up | gdk::Key::KP_Up => (false, false),
            gdk::Key::Page_Down | gdk::Key::KP_Page_Down => (true, true),
            gdk::Key::Page_Up | gdk::Key::KP_Page_Up => (false, true),
            gdk::Key::Escape => {
                dismiss();
                return glib::Propagation::Stop;
            }
            _ => return glib::Propagation::Proceed,
        };
        relative_target(list, scroller, forward, by_page)
    } else {
        return glib::Propagation::Proceed;
    };
    if let Some(row) = next {
        list.select_row(Some(&row));
    }
    reveal_selection(popup, list, scroller);
    glib::Propagation::Stop
}

fn relative_target(
    list: &gtk::ListBox,
    scroller: &gtk::ScrolledWindow,
    forward: bool,
    by_page: bool,
) -> Option<gtk::ListBoxRow> {
    let selected = list.selected_row().filter(selectable);
    let mut rows = candidates(list, selected.as_ref(), forward);
    if by_page {
        let top = |row: &gtk::ListBoxRow| {
            row.compute_bounds(list)
                .filter(|bounds| bounds.height() > 0.0)
                .map(|bounds| f64::from(bounds.y()))
        };
        page_target(
            rows,
            selected.as_ref().and_then(top),
            scroller.vadjustment().page_size(),
            top,
        )
    } else {
        // Arrow keys wrap. Repeated page keys stop at either end.
        rows.next()
            .or_else(|| candidates(list, None, forward).next())
    }
}

pub(super) fn reveal_selection(
    popup: &gtk::Popover,
    list: &gtk::ListBox,
    scroller: &gtk::ScrolledWindow,
) {
    let Some(row) = list.selected_row() else {
        return;
    };
    let (row, list, scroller) = (row.downgrade(), list.downgrade(), scroller.downgrade());
    let first_frame = Cell::new(true);
    let remaining = Cell::new(24);
    popup.add_tick_callback(move |popup, _| {
        let (Some(row), Some(list), Some(scroller)) =
            (row.upgrade(), list.upgrade(), scroller.upgrade())
        else {
            return glib::ControlFlow::Break;
        };
        if remaining.get() == 0
            || !popup.is_visible()
            || !row.is_child_visible()
            || row.parent().as_ref() != Some(list.upcast_ref())
            || list.selected_row().as_ref() != Some(&row)
        {
            return glib::ControlFlow::Break;
        }
        remaining.set(remaining.get() - 1);
        if first_frame.replace(false) {
            return glib::ControlFlow::Continue;
        }
        let Some(bounds) = row.compute_bounds(&list) else {
            return glib::ControlFlow::Continue;
        };
        let height = f64::from(bounds.height());
        let adjustment = scroller.vadjustment();
        let page = adjustment.page_size();
        if height <= 0.0 || page <= 0.0 {
            return glib::ControlFlow::Continue;
        }
        let top = f64::from(bounds.y());
        let bottom = top + height;
        let current = adjustment.value();
        let target = if height > page || top < current {
            top
        } else if bottom > current + page {
            bottom - page
        } else {
            current
        };
        let maximum = (adjustment.upper() - page).max(adjustment.lower());
        // A new result list can still have the old scroll range until GTK
        // lays out its rows. Wait before clamping away the chosen row.
        if bottom > adjustment.upper() + 1.0 || target > maximum + 1.0 {
            return glib::ControlFlow::Continue;
        }
        adjustment.set_value(target.clamp(adjustment.lower(), maximum));
        glib::ControlFlow::Break
    });
}

#[cfg(test)]
mod tests {
    use super::page_target;

    #[test]
    fn paging_uses_the_viewport_and_actual_row_positions_in_both_directions() {
        let rows = [23., 49., 121., 174., 197.];
        let top = |&y: &f64| Some(y);
        assert_eq!(
            page_target(rows.into_iter(), Some(0.), 121., top),
            Some(121.)
        );
        assert_eq!(
            page_target(rows.into_iter().rev(), Some(210.), 90., top),
            Some(121.)
        );
        assert_eq!(
            page_target(rows.into_iter(), Some(0.), 320., top),
            Some(197.)
        );
        assert_eq!(page_target([].into_iter(), Some(0.), 320., top), None);
    }

    #[test]
    fn paging_always_moves_one_available_row_before_layout_or_in_a_short_viewport() {
        let rows = [12., 34., 56.];
        let top = |&y: &f64| Some(y);
        assert_eq!(page_target(rows.into_iter(), Some(0.), 4., top), Some(12.));
        assert_eq!(page_target(rows.into_iter(), None, 320., top), Some(12.));
        assert_eq!(
            page_target(rows.into_iter(), Some(0.), 320., |_| None),
            Some(12.)
        );
    }
}
