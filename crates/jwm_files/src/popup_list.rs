//! Keep a popover's selected row in view while its filter input has focus.
use gtk4::{self as gtk, glib, prelude::*};
use std::cell::Cell;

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
