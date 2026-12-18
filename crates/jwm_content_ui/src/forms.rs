//! Shared form layout and GTK response policy. The caller owns validation,
//! any filesystem or network work, and the decision to close on response.
use gtk::prelude::*;

/// Explicitly distinguish editing from confirmation. Return is safe when
/// focus first enters a confirmation, even if a theme swaps button order.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Submit,
    Confirm,
    Destructive,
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
        .transient_for(parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(width)
        .build();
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
    pub fn details(&self, text: &str) {
        let label = caption(text);
        label.set_selectable(true);
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(240)
            .child(&label)
            .build();
        self.root.append(&scroll);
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
