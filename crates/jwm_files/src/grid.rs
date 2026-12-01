use crate::{
    drop_copy_ui::{FolderRowTargets, RowDragView},
    grid_thumbnails::{EDGE, Thumbnails},
    row_model::{FileRowModel, RowPresentation},
};
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4::{gio, glib};
use jwm_file_core::FileKind;
use std::{cell::Cell, rc::Rc};

#[derive(Clone, Copy)]
struct ZoomLevel {
    edge: i32,
    icon_px: i32,
    tile_height: i32,
    label_width: i32,
    label: &'static str,
}

const DEFAULT_ZOOM: u8 = 1;
const ZOOM_LEVELS: [ZoomLevel; 3] = [
    ZoomLevel {
        edge: 40,
        icon_px: 32,
        tile_height: 58,
        label_width: 12,
        label: "75%",
    },
    ZoomLevel {
        edge: EDGE,
        icon_px: 40,
        tile_height: 70,
        label_width: 14,
        label: "100%",
    },
    ZoomLevel {
        edge: 84,
        icon_px: 56,
        tile_height: 104,
        label_width: 16,
        label: "150%",
    },
];

fn spec(level: u8) -> ZoomLevel {
    ZOOM_LEVELS[usize::from(level.min(2))]
}

fn apply_tile_zoom(tile: &gtk::Box, level: u8) {
    let z = spec(level);
    tile.set_size_request(-1, z.tile_height);
    if let Some(image) = tile.first_child().and_downcast::<gtk::Image>() {
        image.set_pixel_size(z.icon_px);
        image.set_size_request(z.edge, z.edge);
    }
    if let Some(label) = tile.last_child().and_downcast::<gtk::Label>() {
        label.set_width_chars(z.label_width);
        label.set_max_width_chars(z.label_width + 2);
    }
}

#[derive(Clone)]
pub(crate) struct GridZoom {
    level: Rc<Cell<u8>>,
    view: glib::WeakRef<gtk::GridView>,
}

impl GridZoom {
    fn set(&self, level: u8, indicator: Option<&gtk::Button>) {
        let clamped = level.min((ZOOM_LEVELS.len() - 1) as u8);
        self.level.set(clamped);
        if let Some(button) = indicator {
            button.set_label(spec(clamped).label);
        }
        if let Some(view) = self.view.upgrade() {
            let mut child = view.first_child();
            while let Some(cell) = child {
                child = cell.next_sibling();
                if let Some(tile) = cell.first_child().and_downcast::<gtk::Box>()
                    && tile.has_css_class("jwm-file-tile")
                {
                    apply_tile_zoom(&tile, clamped);
                }
            }
            view.queue_resize();
        }
    }

    pub(crate) fn install_actions(
        &self,
        app: &gtk::Application,
        window: &gtk::ApplicationWindow,
        indicator: &gtk::Button,
    ) {
        indicator.set_label(spec(self.level.get()).label);
        for (name, delta, accels) in [
            (
                "zoom-in",
                1i8,
                &["<Control>equal", "<Control>plus", "<Control>KP_Add"][..],
            ),
            (
                "zoom-out",
                -1i8,
                &["<Control>minus", "<Control>KP_Subtract"][..],
            ),
            ("zoom-reset", 0i8, &["<Control>0", "<Control>KP_0"][..]),
        ] {
            let action = gio::SimpleAction::new(name, None);
            let zoom = self.clone();
            let indicator = indicator.downgrade();
            action.connect_activate(move |_, _| {
                let next = if delta == 0 {
                    DEFAULT_ZOOM
                } else {
                    (zoom.level.get() as i8 + delta).clamp(0, (ZOOM_LEVELS.len() - 1) as i8) as u8
                };
                zoom.set(next, indicator.upgrade().as_ref());
            });
            window.add_action(&action);
            app.set_accels_for_action(&format!("win.{name}"), accels);
        }
    }
}

pub(crate) fn new(
    window: &gtk::ApplicationWindow,
    selection: &gtk::MultiSelection,
    model: &FileRowModel,
    reveal: Rc<crate::RevealWidget>,
    browser: RowDragView,
    targets: Option<Rc<FolderRowTargets>>,
) -> (gtk::GridView, GridZoom) {
    let zoom_level = Rc::new(Cell::new(DEFAULT_ZOOM));
    let (thumbnails, receive) = Thumbnails::new(model, browser.clone());
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup({
        let targets = targets.clone();
        let model = model.downgrade();
        let browser = browser.clone();
        let zoom_level = zoom_level.clone();
        move |_, object| {
            let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let tile = gtk::Box::new(gtk::Orientation::Vertical, 6);
            tile.add_css_class("jwm-file-tile");
            tile.set_margin_top(6);
            tile.set_margin_bottom(6);
            let image = gtk::Image::new();
            image.set_widget_name("jwm-files-grid-icon");
            tile.append(&image);
            let label = gtk::Label::new(None);
            label.set_wrap(true);
            label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            label.set_lines(2);
            label.set_justify(gtk::Justification::Center);
            label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            tile.append(&label);
            apply_tile_zoom(&tile, zoom_level.get());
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
        let zoom_level = zoom_level.clone();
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
            apply_tile_zoom(&tile, zoom_level.get());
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
    let zoom = GridZoom {
        level: zoom_level,
        view: view.downgrade(),
    };
    (view, zoom)
}
