//! Shared form layout and GTK response policy. The caller owns validation
//! and any filesystem or network work.
use gtk::{glib, prelude::*};
use std::{cell::Cell, rc::Rc};

/// Explicitly distinguish editing from confirmation. Return is safe when
/// focus first enters a confirmation, even if a theme swaps button order.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Submit,
    Confirm,
    Destructive,
}

/// Bind a freshly built child window to its owner before presenting it.
/// Keep the relation across hide/show. Once the native surface is torn down,
/// GTK 4.6 can otherwise keep a stale parent pointer on a retained child.
pub fn bind_transient_window(child: &impl IsA<gtk::Window>, parent: &impl IsA<gtk::Window>) {
    let child: &gtk::Window = child.as_ref();
    child.set_transient_for(Some(parent));
    child.set_destroy_with_parent(true);
    // On GTK 4.6 the owner can lose its native surface long before the
    // last Rust reference drops. Keep child cleanup tied to the surface.
    // The watch disconnects with the child and never keeps it alive.
    parent.connect_closure(
        "unrealize",
        false,
        glib::closure_local!(
            #[watch]
            child,
            move |owner: gtk::Window| {
                if child.must_destroy_with_parent()
                    && child.transient_for().as_ref() == Some(&owner)
                {
                    child.destroy();
                }
            }
        ),
    );
    child.connect_unrealize(|window| window.set_transient_for(gtk::Window::NONE));
}

pub fn dialog(
    parent: &impl IsA<gtk::Window>,
    title: &str,
    width: i32,
    cancel: &str,
    accept: &str,
    action: Action,
) -> gtk::Dialog {
    let dialog = gtk::Dialog::builder()
        .title(title)
        .modal(true)
        .default_width(width)
        .build();
    bind_transient_window(&dialog, parent);
    let cancel = dialog.add_button(cancel, gtk::ResponseType::Cancel);
    let primary = dialog.add_button(accept, gtk::ResponseType::Accept);
    // GTK can put responses in a header bar. Only space the bottom row.
    if let Some(row) = primary.parent().and_downcast::<gtk::Box>()
        && cancel.parent().as_ref() == Some(row.upcast_ref())
        && row.ancestor(gtk::HeaderBar::static_type()).is_none()
    {
        row.set_spacing(8);
        row.set_margin_start(18);
        row.set_margin_end(18);
        row.set_margin_bottom(16);
    }
    if action == Action::Submit {
        primary.add_css_class("suggested-action");
        dialog.set_default_response(gtk::ResponseType::Accept);
    } else {
        if action == Action::Destructive {
            primary.add_css_class("destructive-action");
        }
        dialog.set_default_response(gtk::ResponseType::Cancel);
        gtk::prelude::GtkWindowExt::set_focus(&dialog, Some(&cancel));
    }
    dialog
}

/// A single decision. Return starts on Cancel, even with selectable details.
/// The caller still verifies the exact target before carrying out the action.
pub fn present_confirmation(dialog: &gtk::Dialog, finish: impl FnOnce(bool) + 'static) {
    dialog.set_default_response(gtk::ResponseType::Cancel);
    let cancel = dialog.widget_for_response(gtk::ResponseType::Cancel);
    present_once(
        dialog,
        cancel.as_ref(),
        || Some(()),
        move |result| {
            finish(result.is_some());
        },
    );
}

/// Submit a validated value or cancel. A disabled response or a failed read
/// keeps the editor open. Initial focus belongs to the supplied field.
pub fn present_editor<T: 'static>(
    dialog: &gtk::Dialog,
    field: &impl IsA<gtk::Widget>,
    read: impl Fn() -> Option<T> + 'static,
    finish: impl FnOnce(Option<T>) + 'static,
) {
    present_once(dialog, Some(field.as_ref()), read, finish);
}

/// Present a single-selection native chooser until its owner goes away or
/// the user responds. Preserve the native GFile, including non-UTF-8 paths.
/// The caller configures the action, filters and labels before presenting.
pub fn present_file_chooser(
    chooser: &gtk::FileChooserNative,
    finish: impl FnOnce(Option<gtk::gio::File>) + 'static,
) {
    let Some(parent) = chooser
        .transient_for()
        .filter(|parent| parent.is_mapped() && !parent.in_destruction())
    else {
        chooser.destroy();
        finish(None);
        return;
    };
    let owner = parent.downgrade();
    let previous = gtk::prelude::GtkWindowExt::focus(&parent).map(|w| w.downgrade());
    let pending = Cell::new(Some(finish));
    let unmap = Rc::new(Cell::new(None));
    let complete = Rc::new({
        let unmap = unmap.clone();
        move |chooser: &gtk::FileChooserNative, accept: bool| {
            let Some(finish) = pending.take() else { return };
            let parent = owner.upgrade();
            if let Some(parent) = &parent
                && let Some(id) = unmap.take()
            {
                parent.disconnect(id);
            }
            // Native dialogs can already be hidden during a normal response.
            let file = if accept && parent.is_some() && chooser.transient_for() == parent {
                chooser.file()
            } else {
                None
            };
            chooser.destroy();
            finish(file.filter(|_| {
                parent
                    .as_ref()
                    .is_some_and(|p| p.is_mapped() && !p.in_destruction())
            }));
            restore_focus(parent, previous.as_ref());
        }
    });
    // show() does not hold a GtkFileChooserNative alive. Keep the strong
    // reference on the owner and disconnect it before invoking user code.
    unmap.set(Some(parent.connect_unmap({
        let complete = complete.clone();
        let chooser = chooser.clone();
        move |_| complete(&chooser, false)
    })));
    chooser.connect_response(move |chooser, response| {
        complete(chooser, response == gtk::ResponseType::Accept);
    });
    chooser.show();
}

fn restore_focus(parent: Option<gtk::Window>, previous: Option<&gtk::glib::WeakRef<gtk::Widget>>) {
    if let Some(parent) = parent
        && parent.is_visible()
        && !parent.in_destruction()
        && gtk::prelude::GtkWindowExt::focus(&parent).is_none()
        && let Some(field) = previous.and_then(|weak| weak.upgrade())
        && field.is_ancestor(&parent)
        && field.is_visible()
        && field.is_sensitive()
    {
        field.grab_focus();
    }
}

fn present_once<T: 'static>(
    dialog: &gtk::Dialog,
    initial: Option<&gtk::Widget>,
    read: impl Fn() -> Option<T> + 'static,
    finish: impl FnOnce(Option<T>) + 'static,
) {
    let Some(parent) = dialog.transient_for().filter(|p| p.is_visible()) else {
        dialog.destroy();
        finish(None);
        return;
    };
    let previous = gtk::prelude::GtkWindowExt::focus(&parent).map(|w| w.downgrade());
    let parent = parent.downgrade();
    let pending = Rc::new(Cell::new(Some(finish)));
    dialog.connect_response({
        let pending = pending.clone();
        move |dialog, response| {
            let Some(finish) = pending.take() else { return };
            let owner = parent.upgrade();
            let attached = || {
                dialog.is_visible()
                    && owner.as_ref().is_some_and(|parent| {
                        parent.is_visible()
                            && !parent.in_destruction()
                            && dialog.transient_for().as_ref() == Some(parent)
                    })
            };
            let mut value = None;
            if response == gtk::ResponseType::Accept && attached() {
                if dialog
                    .widget_for_response(response)
                    .is_some_and(|button| button.is_sensitive() && button.is_visible())
                {
                    value = read();
                }
                // Validation can emit signals. Never rearm a torn-down
                // editor or commit a value for a replaced owner.
                if !attached() {
                    value = None;
                } else if value.is_none() {
                    pending.set(Some(finish));
                    return;
                }
            }
            // Release the dialog before invoking code that might open another
            // one. Re-entrant GTK notifications already see an empty slot.
            dialog.destroy();
            finish(value.filter(|_| {
                owner
                    .as_ref()
                    .is_some_and(|p| p.is_visible() && !p.in_destruction())
            }));
            restore_focus(owner, previous.as_ref());
        }
    });
    // A retained GtkWindow can outlive its native surface. Release a caller's
    // busy guard on teardown, without waiting for the final object reference.
    dialog.connect_unrealize(move |_| {
        if let Some(finish) = pending.take() {
            finish(None);
        }
    });
    gtk::prelude::GtkWindowExt::set_focus(dialog, initial);
    dialog.present();
}

pub struct Form {
    pub root: gtk::Box,
}

impl Form {
    pub fn new(host: &impl IsA<gtk::Widget>, icon: &str, title: &str, description: &str) -> Self {
        crate::install_styles(host);
        host.add_css_class("jwm-form");
        let root = gtk::Box::new(gtk::Orientation::Vertical, 12);
        root.add_css_class("jwm-form-body");
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        let image = gtk::Image::from_icon_name(icon);
        image.set_pixel_size(22);
        image.set_valign(gtk::Align::Start);
        image.add_css_class("jwm-form-icon");
        header.append(&image);
        let text = gtk::Box::new(gtk::Orientation::Vertical, 4);
        text.set_hexpand(true);
        text.set_valign(gtk::Align::Center);
        let heading = caption(title);
        heading.add_css_class("jwm-form-heading");
        text.append(&heading);
        if !description.is_empty() {
            let detail = caption(description);
            detail.add_css_class("jwm-form-detail");
            text.append(&detail);
        }
        header.append(&text);
        root.append(&header);
        Self { root }
    }

    pub fn in_dialog(dialog: &gtk::Dialog, icon: &str, title: &str, description: &str) -> Self {
        let form = Self::new(dialog, icon, title, description);
        dialog.content_area().append(&form.root);
        form
    }

    /// A real label remains visible when a placeholder is replaced by input.
    pub fn field(&self, label: &str, control: &impl IsA<gtk::Widget>) {
        self.field_row(label, control, control);
    }

    /// For a composite row, label the actual focus target, not the container.
    pub fn field_row(
        &self,
        label: &str,
        row: &impl IsA<gtk::Widget>,
        control: &impl IsA<gtk::Widget>,
    ) {
        let group = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let title = gtk::Label::with_mnemonic(label);
        title.set_xalign(0.);
        title.set_mnemonic_widget(Some(control));
        title.add_css_class("jwm-form-caption");
        group.append(&title);
        group.append(row);
        self.root.append(&group);
    }

    /// Confirmation details must remain readable even with very long paths.
    pub fn details(&self, text: &str) -> gtk::Label {
        let label = caption(text);
        label.set_selectable(true);
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(240)
            .child(&label)
            .build();
        self.root.append(&scroll);
        label
    }

    /// Compact path for editors. The entire text is selectable and in the tooltip.
    pub fn location(&self, path: &str) {
        let text = caption(path);
        text.set_wrap(false);
        text.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        text.set_selectable(true);
        text.set_tooltip_text(Some(path));
        text.add_css_class("jwm-form-location");
        self.root.append(&text);
    }
}

fn caption(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .xalign(0.)
        .build()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Info,
    Warning,
    Error,
}

pub fn feedback() -> gtk::Label {
    let label = caption("");
    label.add_css_class("jwm-form-feedback");
    label.set_visible(false);
    label
}

pub fn set_feedback(label: &gtk::Label, tone: Tone, message: &str) {
    label.remove_css_class("jwm-hint-error");
    label.remove_css_class("jwm-hint-warning");
    match tone {
        Tone::Info => {}
        Tone::Warning => label.add_css_class("jwm-hint-warning"),
        Tone::Error => label.add_css_class("jwm-hint-error"),
    }
    label.set_text(message);
    label.set_visible(!message.is_empty());
}

/// Keep the field, visible feedback and assistive technology in sync.
/// The caller owns submission policy. A warning can still allow submission.
pub fn set_field_feedback(entry: &gtk::Entry, label: &gtk::Label, tone: Tone, message: &str) {
    set_feedback(label, tone, message);
    let invalid = tone == Tone::Error && !message.is_empty();
    entry.remove_css_class("error");
    entry.remove_css_class("warning");
    if invalid {
        entry.add_css_class("error");
    } else if tone == Tone::Warning && !message.is_empty() {
        entry.add_css_class("warning");
    }
    crate::accessibility::field_feedback(entry, label, invalid);
}

/// The host chooses the initial active option before wiring callbacks.
pub fn segments(buttons: &[&gtk::ToggleButton]) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    crate::install_styles(&row);
    row.add_css_class("jwm-form-segments");
    row.set_homogeneous(true);
    for (index, &button) in buttons.iter().enumerate() {
        if index > 0 {
            button.set_group(Some(buttons[0]));
        }
        row.append(button);
    }
    row
}

pub fn actions(buttons: &[&gtk::Button]) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.add_css_class("jwm-form-actions");
    row.set_halign(gtk::Align::End);
    for &button in buttons {
        row.append(button);
    }
    row
}
