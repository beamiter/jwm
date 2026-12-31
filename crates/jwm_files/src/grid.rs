mod marquee;

use crate::{
    drop_copy_ui::{FolderRowTargets, RowDragView},
    grid_thumbnails::{EDGE, Thumbnails},
    row_model::{FileRowModel, MAX_COMBINED_CHANGE, RowPresentation},
};
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4::{gio, glib};
use jwm_file_core::FileKind;
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};

#[derive(Clone, Copy)]
struct ZoomLevel {
    edge: i32,
    icon_px: i32,
    tile_height: i32,
    label_width: i32,
    label: &'static str,
}

const DEFAULT_ZOOM: u8 = 1;
const ZOOM_LEVELS: [ZoomLevel; 4] = [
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
    ZoomLevel {
        edge: 120,
        icon_px: 72,
        tile_height: 142,
        label_width: 18,
        label: "200%",
    },
];
const _: () = assert!(
    ZOOM_LEVELS[0].tile_height != ZOOM_LEVELS[1].tile_height
        && ZOOM_LEVELS[0].tile_height != ZOOM_LEVELS[2].tile_height
        && ZOOM_LEVELS[0].tile_height != ZOOM_LEVELS[3].tile_height
        && ZOOM_LEVELS[1].tile_height != ZOOM_LEVELS[2].tile_height
        && ZOOM_LEVELS[1].tile_height != ZOOM_LEVELS[3].tile_height
        && ZOOM_LEVELS[2].tile_height != ZOOM_LEVELS[3].tile_height
);

fn spec(level: u8) -> ZoomLevel {
    ZOOM_LEVELS[usize::from(level.min((ZOOM_LEVELS.len() - 1) as u8))]
}

fn tile_label(tile: &gtk::Box) -> Option<gtk::Label> {
    // A row menu can be parented to the tile after the metadata row.
    tile.first_child()?.next_sibling().and_downcast()
}

fn tile_meta_parts(tile: &gtk::Box) -> Option<(gtk::Box, gtk::Label)> {
    let meta_row = tile_label(tile)?
        .next_sibling()?
        .downcast::<gtk::Box>()
        .ok()?;
    if !meta_row.has_css_class("jwm-tile-meta-row") {
        return None;
    }
    let tags = meta_row.first_child()?.downcast::<gtk::Box>().ok()?;
    let meta = tags.next_sibling()?.downcast::<gtk::Label>().ok()?;
    Some((tags, meta))
}

fn apply_tile_zoom(tile: &gtk::Box, level: u8) {
    let z = spec(level);
    // Each level has a distinct height. Setup and recycled binds share
    // this layout, so the height also records the last applied zoom.
    if tile.height_request() == z.tile_height {
        return;
    }
    if let Some(image) = tile.first_child().and_downcast::<gtk::Image>() {
        image.set_pixel_size(z.icon_px);
        image.set_size_request(z.edge, z.edge);
    }
    if let Some(label) = tile_label(tile) {
        label.set_width_chars(z.label_width);
        label.set_max_width_chars(z.label_width + 2);
    }
    if let Some((_, meta)) = tile_meta_parts(tile) {
        meta.set_visible(level >= 2);
    }
    tile.set_size_request(-1, z.tile_height);
}

#[derive(Clone)]
pub(crate) struct GridZoom {
    level: Rc<Cell<u8>>,
    view: glib::WeakRef<gtk::GridView>,
    thumbnails: Rc<RefCell<Weak<Thumbnails>>>,
}

impl GridZoom {
    fn set(&self, level: u8, indicator: Option<&gtk::Button>) {
        let clamped = level.min((ZOOM_LEVELS.len() - 1) as u8);
        let changed = self.level.replace(clamped) != clamped;
        if let Some(button) = indicator {
            button.set_label(spec(clamped).label);
        }
        if changed {
            let thumbnails = self.thumbnails.borrow().upgrade();
            if let Some(thumbnails) = thumbnails {
                thumbnails.set_edge(spec(clamped).edge as u32);
            }
        }
        if changed && let Some(view) = self.view.upgrade() {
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

    fn install_wheel(&self) {
        use gtk::gdk::ModifierType as Mod;

        let wheel = gtk::EventControllerScroll::new(
            gtk::EventControllerScrollFlags::BOTH_AXES | gtk::EventControllerScrollFlags::DISCRETE,
        );
        wheel.set_propagation_phase(gtk::PropagationPhase::Capture);
        let view_weak = self.view.clone();
        wheel.connect_scroll(move |controller, dx, dy| {
            let state = controller.current_event_state();
            if !state.contains(Mod::CONTROL_MASK)
                || state
                    .intersects(Mod::SHIFT_MASK | Mod::ALT_MASK | Mod::SUPER_MASK | Mod::META_MASK)
                || !dy.is_finite()
                || dy.abs() <= dx.abs()
            {
                return glib::Propagation::Proceed;
            }
            let action = if dy < 0.0 {
                "win.zoom-in"
            } else {
                "win.zoom-out"
            };
            if let Some(view) = view_weak.upgrade()
                && WidgetExt::activate_action(&view, action, None).is_ok()
            {
                // At the limits the modifier still means zoom, not scroll.
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        if let Some(view) = self.view.upgrade() {
            view.add_controller(wheel);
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
        self.install_wheel();
    }
}

struct PendingGrid {
    reveal: Rc<crate::RevealWidget>,
    browser: RowDragView,
    rows: Rc<FolderRowTargets>,
}

pub(crate) struct GridInitializer {
    view: glib::WeakRef<gtk::GridView>,
    window: glib::WeakRef<gtk::ApplicationWindow>,
    model: glib::WeakRef<FileRowModel>,
    zoom_level: Rc<Cell<u8>>,
    action: gio::SimpleAction,
    thumbnails: Rc<RefCell<Weak<Thumbnails>>>,
    pending: RefCell<Option<PendingGrid>>,
    parked: RefCell<Option<gtk::ListItemFactory>>,
}

impl GridInitializer {
    // After a visit to the grid GTK keeps binding its hidden factory on
    // every list refresh. Park it until the next explicit grid activation.
    pub(crate) fn prepare_snapshot(&self, views: &glib::WeakRef<gtk::Stack>, old: u32, new: usize) {
        if (old as usize).max(new) <= MAX_COMBINED_CHANGE
            || views
                .upgrade()
                .is_none_or(|views| views.visible_child_name().as_deref() != Some("list"))
        {
            return;
        }
        let Some(view) = self.view.upgrade() else {
            return;
        };
        if view.is_mapped() || self.parked.borrow().is_some() {
            return;
        }
        let Some(factory) = view.factory() else {
            return;
        };
        // Retain the controllers and factory but not their widgets.
        // Leave the shared model, selection and adjustment attached.
        *self.parked.borrow_mut() = Some(factory);
        view.set_factory(Option::<&gtk::ListItemFactory>::None);
    }

    pub(crate) fn initialize(&self) {
        let parked = self.parked.take();
        if let Some(factory) = parked {
            if let Some(view) = self.view.upgrade() {
                view.set_factory(Some(&factory));
            }
            return;
        }
        // Take the setup before GTK calls: synchronous factory/action
        // notifications may activate this same initializer again.
        let Some(pending) = self.pending.take() else {
            return;
        };
        let (Some(view), Some(_window), Some(model)) = (
            self.view.upgrade(),
            self.window.upgrade(),
            self.model.upgrade(),
        ) else {
            return;
        };
        let (thumbnails, receive) = Thumbnails::new(&model, pending.browser.clone());
        thumbnails.set_edge(spec(self.zoom_level.get()).edge as u32);
        thumbnails.set_enabled(
            self.action
                .state()
                .and_then(|value| value.get::<bool>())
                .unwrap_or(true),
        );
        *self.thumbnails.borrow_mut() = Rc::downgrade(&thumbnails);
        crate::row_context::install_grid(&view, &model, pending.browser, pending.rows.clone());
        crate::grid_tooltips::install(&view, pending.rows.clone());
        marquee::install(&view, &model, pending.rows.clone());
        let factory = row_factory(
            pending.reveal,
            pending.rows,
            self.zoom_level.clone(),
            thumbnails.clone(),
        );
        thumbnails.attach_grid(&view, receive);
        view.set_factory(Some(&factory));
    }
}

pub(crate) fn new(
    window: &gtk::ApplicationWindow,
    selection: &gtk::MultiSelection,
    model: &FileRowModel,
    reveal: Rc<crate::RevealWidget>,
    browser: RowDragView,
    rows: Rc<FolderRowTargets>,
) -> (gtk::GridView, GridZoom, GridInitializer) {
    let zoom_level = Rc::new(Cell::new(DEFAULT_ZOOM));
    let view = gtk::GridView::builder()
        .model(selection)
        .min_columns(1)
        .max_columns(24)
        .single_click_activate(false)
        .enable_rubberband(true)
        .build();
    let thumbnails = Rc::new(RefCell::new(Weak::<Thumbnails>::new()));
    let action = gio::SimpleAction::new_stateful("grid-thumbnails", None, &true.to_variant());
    action.connect_activate({
        let thumbnails = thumbnails.clone();
        move |action, _| {
            let enabled = !action
                .state()
                .and_then(|value| value.get::<bool>())
                .unwrap_or(true);
            action.set_state(&enabled.to_variant());
            // State observers may initialize the grid synchronously. Use the
            // current weak slot after the notification, without retaining a view.
            let enabled = action
                .state()
                .and_then(|value| value.get::<bool>())
                .unwrap_or(true);
            let controller = thumbnails.borrow().upgrade();
            if let Some(controller) = controller {
                controller.set_enabled(enabled);
            }
        }
    });
    window.add_action(&action);
    let initializer = GridInitializer {
        view: view.downgrade(),
        window: window.downgrade(),
        model: model.downgrade(),
        zoom_level: zoom_level.clone(),
        action,
        thumbnails: thumbnails.clone(),
        pending: RefCell::new(Some(PendingGrid {
            reveal,
            browser,
            rows,
        })),
        parked: RefCell::new(None),
    };
    let zoom = GridZoom {
        level: zoom_level,
        view: view.downgrade(),
        thumbnails,
    };
    (view, zoom, initializer)
}

fn row_factory(
    reveal: Rc<crate::RevealWidget>,
    rows: Rc<FolderRowTargets>,
    zoom_level: Rc<Cell<u8>>,
    thumbnails: Rc<Thumbnails>,
) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup({
        let rows = rows.clone();
        let zoom_level = zoom_level.clone();
        move |_, object| {
            let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let tile = gtk::Box::new(gtk::Orientation::Vertical, 4);
            tile.add_css_class("jwm-file-tile");
            // Only the painted tile is registered as a file drag source.
            // The rest of GTK's equal-sized cell is canvas for a marquee.
            tile.set_halign(gtk::Align::Center);
            tile.set_valign(gtk::Align::Start);
            let image = gtk::Image::new();
            image.set_widget_name("jwm-files-grid-icon");
            image.set_halign(gtk::Align::Center);
            tile.append(&image);
            let label = gtk::Label::new(None);
            label.set_wrap(true);
            label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            label.set_lines(2);
            label.set_justify(gtk::Justification::Center);
            label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            tile.append(&label);
            let meta_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            meta_row.add_css_class("jwm-tile-meta-row");
            meta_row.set_halign(gtk::Align::Center);
            let tags = gtk::Box::new(gtk::Orientation::Horizontal, 2);
            tags.add_css_class("jwm-tag-dots");
            tags.set_visible(false);
            let meta = gtk::Label::new(None);
            meta.add_css_class("dim-label");
            meta.add_css_class("jwm-tile-meta");
            meta.add_css_class("jwm-numeric");
            meta.set_visible(zoom_level.get() >= 2);
            meta_row.append(&tags);
            meta_row.append(&meta);
            tile.append(&meta_row);
            apply_tile_zoom(&tile, zoom_level.get());
            rows.setup(item, &tile);
            item.set_child(Some(&tile));
        }
    });
    factory.connect_unbind({
        let (rows, thumbnails) = (rows.clone(), thumbnails.clone());
        move |_, object| {
            if let Some(item) = object.downcast_ref::<gtk::ListItem>() {
                if let Some(child) = item.child() {
                    crate::row_model::unbind_cut_visual(&child);
                    if let Some(tile) = child.downcast_ref::<gtk::Box>()
                        && let Some((tags, _)) = tile_meta_parts(tile)
                    {
                        crate::file_tags::unbind_dots(&tags);
                    }
                }
                thumbnails.unbind(item);
                rows.unbind(item);
            }
        }
    });
    factory.connect_teardown({
        move |_, object| {
            if let Some(item) = object.downcast_ref::<gtk::ListItem>() {
                if let Some(child) = item.child() {
                    crate::row_model::unbind_cut_visual(&child);
                    if let Some(tile) = child.downcast_ref::<gtk::Box>()
                        && let Some((tags, _)) = tile_meta_parts(tile)
                    {
                        crate::file_tags::unbind_dots(&tags);
                    }
                }
                rows.teardown(item);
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
                if shown.kind == FileKind::Regular
                    && let Some(format) = crate::preview_ui::image_format(&shown.path)
                {
                    thumbnails.bind(item, &image, row.upcast_ref(), shown.icon.name, format);
                } else {
                    thumbnails.unbind(item);
                }
            }
            if let Some(text) = tile_label(&tile) {
                text.set_text(&shown.name);
            }
            if let Some((tags, meta)) = tile_meta_parts(&tile) {
                crate::file_tags::bind_dots(&tags, &shown.path);
                let subtitle = match (shown.kind, shown.bytes) {
                    (FileKind::Regular, Some(b)) => {
                        glib::format_size_full(b, glib::FormatSizeFlags::IEC_UNITS).to_string()
                    }
                    (FileKind::Directory, _) => "文件夹".into(),
                    (FileKind::Symlink, _) => "链接".into(),
                    _ => String::new(),
                };
                meta.set_text(&subtitle);
                meta.set_visible(zoom_level.get() >= 2 && !subtitle.is_empty());
            }
            if reveal.position.get() == Some(item.position()) {
                reveal.grid_item.set(Some(item));
            }
        }
    });
    factory
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a private GTK display and session bus"]
    fn deferred_grid_keeps_shared_model_action_state_zoom_and_reentrant_activation() {
        gtk::init().unwrap();
        let app = gtk::Application::builder()
            .application_id("org.jwm.Files.DeferredGridAcceptance")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let window = gtk::ApplicationWindow::new(&app);
        let model = FileRowModel::new();
        let selection = gtk::MultiSelection::new(Some(model.clone()));
        let (view, zoom, initializer) = new(
            &window,
            &selection,
            &model,
            Rc::new(crate::RevealWidget::default()),
            Rc::new(RefCell::new(Weak::new())),
            Rc::new(FolderRowTargets::default()),
        );
        let initializer = Rc::new(initializer);
        window.set_child(Some(&view));
        assert!(view.factory().is_none());
        assert_eq!(view.model().as_ref(), Some(selection.upcast_ref()));
        let action = window
            .lookup_action("grid-thumbnails")
            .unwrap()
            .downcast::<gio::SimpleAction>()
            .unwrap();
        action.activate(None);
        assert_eq!(
            action.state().and_then(|value| value.get::<bool>()),
            Some(false)
        );
        zoom.set(2, None);
        let notifications = Rc::new(Cell::new(0));
        let handler = view.connect_factory_notify({
            let initializer = initializer.clone();
            let action = action.clone();
            let notifications = notifications.clone();
            move |_| {
                notifications.set(notifications.get() + 1);
                initializer.initialize();
                action.activate(None);
            }
        });
        initializer.initialize();
        let factory = view.factory().unwrap();
        assert_eq!(notifications.get(), 1);
        assert_eq!(
            action.state().and_then(|value| value.get::<bool>()),
            Some(true)
        );
        assert_eq!(
            window.lookup_action("grid-thumbnails").as_ref(),
            Some(action.upcast_ref())
        );
        assert_eq!(view.model().as_ref(), Some(selection.upcast_ref()));
        assert_eq!(zoom.level.get(), 2);
        initializer.initialize();
        assert_eq!(view.factory().as_ref(), Some(&factory));
        assert_eq!(notifications.get(), 1);
        view.disconnect(handler);
        window.destroy();
    }
}
