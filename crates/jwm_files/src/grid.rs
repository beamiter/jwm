use crate::{
    drop_copy_ui::{FolderRowTargets, RowDragView},
    grid_thumbnails::{EDGE, Thumbnails},
    row_model::{FileRowModel, RowPresentation},
};
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4::glib;
use jwm_file_core::FileKind;
use std::rc::Rc;

pub(crate) fn new(
    window: &gtk::ApplicationWindow,
    selection: &gtk::MultiSelection,
    model: &FileRowModel,
    reveal: Rc<crate::RevealWidget>,
    browser: RowDragView,
    targets: Option<Rc<FolderRowTargets>>,
) -> gtk::GridView {
    let (thumbnails, receive) = Thumbnails::new(model, browser.clone());
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup({
        let targets = targets.clone();
        let model = model.downgrade();
        let browser = browser.clone();
        move |_, object| {
            let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let tile = gtk::Box::new(gtk::Orientation::Vertical, 6);
            tile.add_css_class("jwm-file-tile");
            tile.set_size_request(-1, 70);
            tile.set_margin_top(6);
            tile.set_margin_bottom(6);
            let image = gtk::Image::new();
            image.set_pixel_size(40);
            image.set_size_request(EDGE, EDGE);
            image.set_widget_name("jwm-files-grid-icon");
            tile.append(&image);
            let label = gtk::Label::new(None);
            label.set_width_chars(14);
            label.set_max_width_chars(16);
            label.set_wrap(true);
            label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            label.set_lines(2);
            label.set_justify(gtk::Justification::Center);
            label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            tile.append(&label);
            if let Some(targets) = &targets {
                targets.setup(item, &tile);
            }
            if let Some(model) = model.upgrade() {
                crate::row_context::install(tile.upcast_ref(), item, &model, browser.clone());
            }
            item.set_child(Some(&tile));
        }
    });
    factory.connect_unbind({
        let (targets, thumbnails) = (targets.clone(), thumbnails.clone());
        move |_, object| {
            if let Some(item) = object.downcast_ref::<gtk::ListItem>() {
                if let Some(child) = item.child() {
                    crate::row_model::unbind_cut_visual(&child);
                }
                thumbnails.unbind(item);
                if let Some(targets) = &targets {
                    targets.unbind(item);
                }
            }
        }
    });
    factory.connect_teardown({
        let targets = targets.clone();
        move |_, object| {
            if let Some(item) = object.downcast_ref::<gtk::ListItem>() {
                if let Some(child) = item.child() {
                    crate::row_model::unbind_cut_visual(&child);
                }
                if let Some(targets) = &targets {
                    targets.teardown(item);
                }
            }
        }
    });
    factory.connect_bind({
        let thumbnails = thumbnails.clone();
        move |_, object| {
            let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let Some(row) = item.item().and_downcast::<glib::BoxedAnyObject>() else {
                return;
            };
            let Some(tile) = item.child().and_downcast::<gtk::Box>() else {
                return;
            };
            let shown = row.borrow::<RowPresentation>();
            if shown.hidden {
                tile.add_css_class("jwm-entry-hidden");
            } else {
                tile.remove_css_class("jwm-entry-hidden");
            }
            if shown.kind == FileKind::Symlink {
                tile.add_css_class("jwm-entry-symlink");
            } else {
                tile.remove_css_class("jwm-entry-symlink");
            }
            crate::row_model::bind_cut_visual(tile.upcast_ref(), &shown.path);
            if let Some(image) = tile.first_child().and_downcast::<gtk::Image>() {
                shown.icon.apply(&image);
                if shown.kind == FileKind::Regular {
                    thumbnails.bind(item, &image, row.upcast_ref(), shown.icon.name);
                }
            }
            if let Some(text) = tile.last_child().and_downcast::<gtk::Label>() {
                text.set_text(&shown.name);
            }
            tile.set_tooltip_text(Some(&shown.name));
            if reveal.position.get() == Some(item.position()) {
                reveal.grid_item.set(Some(item));
            }
        }
    });
    let view = gtk::GridView::builder()
        .model(selection)
        .factory(&factory)
        .min_columns(1)
        .max_columns(12)
        .single_click_activate(false)
        .build();
    thumbnails.attach_action(window);
    thumbnails.attach_grid(&view, receive);
    view
}
