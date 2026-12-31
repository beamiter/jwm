//! A page reuses only the passive labels and icons. Each binding gets a
//! fresh activatable row and checkbox so input queued for a previous file
//! cannot act on a new one.
use super::{FileCategory, SourceFile, batch, display_path, file_size};
use gtk4::{self as gtk, prelude::*};
use jwm_knowledge::store::AssetLabel;
use std::rc::Rc;

#[derive(Eq, PartialEq)]
struct Appearance {
    category: FileCategory,
    tracked: bool,
    starred: bool,
    label: AssetLabel,
    collected: bool,
    path: bool,
    note: bool,
}

pub(super) struct Description {
    appearance: Appearance,
    body: gtk::Box,
    title: gtk::Label,
    path: Option<gtk::Label>,
    note: Option<gtk::Label>,
}

pub(super) fn bind(
    file: &SourceFile,
    batch: &Rc<batch::Pane>,
    details: bool,
    old: Option<Description>,
) -> (gtk::ListBoxRow, Description) {
    let parent = file
        .relative
        .parent()
        .filter(|parent| details && !parent.as_os_str().is_empty());
    let appearance = Appearance {
        category: file.category,
        tracked: file.git_tracked,
        starred: file.mark.starred,
        label: file.mark.label,
        collected: file.collected_id.is_some(),
        path: parent.is_some(),
        note: details && !file.mark.note.is_empty(),
    };
    // An accessibility client or a gesture may still hold the previous
    // row. Leave its child tree intact until GTK releases it.
    let description = old
        .filter(|old| old.appearance == appearance && old.body.parent().is_none())
        .unwrap_or_else(|| build(appearance));
    let title = file
        .relative
        .file_name()
        .map(jwm_file_core::display_native_name)
        .unwrap_or_else(|| display_path(&file.relative));
    description.title.set_text(&title);
    if let (Some(path), Some(parent)) = (&description.path, parent) {
        path.set_text(&format!(
            "{} · {}",
            display_path(parent),
            file_size(file.bytes)
        ));
    }
    if let Some(note) = &description.note {
        note.set_text(file.mark.note.lines().next().unwrap_or_default());
    }
    let outer = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    batch.bind_check(&outer, file);
    outer.append(&description.body);
    let row = gtk::ListBoxRow::builder()
        .child(&outer)
        .tooltip_text(display_path(&file.full))
        .build();
    (row, description)
}

fn build(appearance: Appearance) -> Description {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 2);
    body.set_hexpand(true);
    body.set_margin_top(5);
    body.set_margin_bottom(5);
    body.set_margin_start(8);
    body.set_margin_end(8);

    let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let (icon_name, icon_tint) = file_category_icon(appearance.category);
    let icon = gtk::Image::from_icon_name(icon_name);
    icon.set_pixel_size(14);
    icon.add_css_class("jwm-knowledge-file-icon");
    icon.add_css_class(icon_tint);
    icon.set_valign(gtk::Align::Center);
    top.append(&icon);
    let badge = gtk::Label::new(Some(appearance.category.label()));
    badge.add_css_class("jwm-knowledge-badge");
    top.append(&badge);
    if appearance.tracked {
        let label = gtk::Label::new(Some("Git 跟踪"));
        label.add_css_class("jwm-knowledge-badge");
        top.append(&label);
    }
    if appearance.starred {
        let star = gtk::Label::new(Some("★"));
        star.add_css_class("jwm-knowledge-badge");
        top.append(&star);
    }
    if appearance.label != AssetLabel::None {
        let label = gtk::Label::new(Some(appearance.label.label()));
        label.add_css_class("jwm-knowledge-badge");
        top.append(&label);
    }

    let title = gtk::Label::builder()
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    title.add_css_class("jwm-knowledge-row-title");
    top.append(&title);

    if appearance.collected {
        let collected = gtk::Label::new(Some("已收藏"));
        collected.add_css_class("jwm-knowledge-badge-collected");
        top.append(&collected);
    }
    body.append(&top);

    let path = appearance.path.then(|| {
        let path = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        path.add_css_class("dim-label");
        path.add_css_class("jwm-knowledge-row-path");
        body.append(&path);
        path
    });
    let note = appearance.note.then(|| {
        let note = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        note.add_css_class("dim-label");
        body.append(&note);
        note
    });
    Description {
        appearance,
        body,
        title,
        path,
        note,
    }
}

fn file_category_icon(category: FileCategory) -> (&'static str, &'static str) {
    match category {
        FileCategory::Markdown => ("text-x-generic-symbolic", "jwm-knowledge-file-icon-md"),
        FileCategory::Pdf => ("x-office-document-symbolic", "jwm-knowledge-file-icon-pdf"),
        FileCategory::Code => (
            "utilities-terminal-symbolic",
            "jwm-knowledge-file-icon-code",
        ),
        FileCategory::Image => ("image-x-generic-symbolic", "jwm-knowledge-file-icon-image"),
        FileCategory::Audio | FileCategory::Video => (
            "media-playback-start-symbolic",
            "jwm-knowledge-file-icon-media",
        ),
        _ => ("text-x-generic-symbolic", "jwm-knowledge-file-icon-md"),
    }
}
