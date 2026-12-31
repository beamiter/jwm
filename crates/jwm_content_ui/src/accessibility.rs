//! Small GTK 4.0 compatibility layer. The gtk-rs convenience methods for
//! these stable C functions require opting into GTK 4.10.
use gtk::{ffi, glib, prelude::*};

#[link(name = "gtk-4")]
unsafe extern "C" {
    fn gtk_accessible_update_property_value(
        accessible: *mut ffi::GtkAccessible,
        number: std::ffi::c_int,
        properties: *mut ffi::GtkAccessibleProperty,
        values: *const glib::gobject_ffi::GValue,
    );
    fn gtk_accessible_update_state_value(
        accessible: *mut ffi::GtkAccessible,
        number: std::ffi::c_int,
        states: *mut ffi::GtkAccessibleState,
        values: *const glib::gobject_ffi::GValue,
    );
    fn gtk_accessible_update_state(
        widget: *mut ffi::GtkAccessible,
        state: ffi::GtkAccessibleState,
        ...
    );
    fn gtk_accessible_update_relation(
        widget: *mut ffi::GtkAccessible,
        relation: ffi::GtkAccessibleRelation,
        ...
    );
    fn gtk_accessible_reset_relation(
        widget: *mut ffi::GtkAccessible,
        relation: ffi::GtkAccessibleRelation,
    );
}

pub(crate) fn field_feedback(entry: &gtk::Entry, label: &gtk::Label, invalid: bool) {
    let target = entry.as_ptr().cast();
    let state = if invalid {
        ffi::GTK_ACCESSIBLE_INVALID_TRUE
    } else {
        ffi::GTK_ACCESSIBLE_INVALID_FALSE
    };
    // SAFETY: both GTK widgets implement GtkAccessible. The state is an
    // integer enum. DescribedBy takes a NULL-terminated list of references.
    // Both variadic calls end with GTK's required -1 sentinel.
    unsafe {
        gtk_accessible_update_state(target, ffi::GTK_ACCESSIBLE_STATE_INVALID, state, -1_i32);
        if label.get_visible() {
            gtk_accessible_update_relation(
                target,
                ffi::GTK_ACCESSIBLE_RELATION_DESCRIBED_BY,
                label.as_ptr().cast::<ffi::GtkAccessible>(),
                std::ptr::null_mut::<ffi::GtkAccessible>(),
                -1_i32,
            );
        } else {
            gtk_accessible_reset_relation(target, ffi::GTK_ACCESSIBLE_RELATION_DESCRIBED_BY);
        }
    }
}

/// Assign a plain-text name and an optional description to a GTK widget.
pub fn set_text(widget: &impl IsA<gtk::Widget>, label: &str, description: Option<&str>) {
    use glib::translate::ToGlibPtr;

    for (mut property, text) in [
        (ffi::GTK_ACCESSIBLE_PROPERTY_LABEL, Some(label)),
        (ffi::GTK_ACCESSIBLE_PROPERTY_DESCRIPTION, description),
    ] {
        let Some(text) = text else { continue };
        let value = text.to_value();
        // SAFETY: widget implements GtkAccessible; GTK borrows exactly one
        // typed string GValue and the matching property for the call.
        unsafe {
            gtk_accessible_update_property_value(
                widget.as_ref().as_ptr().cast(),
                1,
                &mut property,
                value.to_glib_none().0,
            );
        }
    }
}

/// Mark a selectable control (such as an active tab button) as selected in
/// GTK 4.0+ AT-SPI trees without requiring the GTK 4.10 wrapper API.
pub fn set_selected(widget: &impl IsA<gtk::Widget>, selected: bool) {
    // GTK encodes optional booleans as gint: -1 undefined, 0 false, 1 true.
    set_state(
        widget,
        ffi::GTK_ACCESSIBLE_STATE_SELECTED,
        i32::from(selected).to_value(),
    );
}

/// Announce whether this region is still computing its displayed contents.
/// Busy uses a regular gboolean, unlike GTK's optional Selected state.
pub fn set_busy(widget: &impl IsA<gtk::Widget>, busy: bool) {
    set_state(widget, ffi::GTK_ACCESSIBLE_STATE_BUSY, busy.to_value());
}

fn set_state(
    widget: &impl IsA<gtk::Widget>,
    mut state: ffi::GtkAccessibleState,
    value: glib::Value,
) {
    use glib::translate::ToGlibPtr;

    // SAFETY: widget implements GtkAccessible and stays live. Both arrays
    // have exactly one valid value; GTK borrows them for the call only.
    unsafe {
        gtk_accessible_update_state_value(
            widget.as_ref().as_ptr().cast(),
            1,
            &mut state,
            value.to_glib_none().0,
        );
    }
}
