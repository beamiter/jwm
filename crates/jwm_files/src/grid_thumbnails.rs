//! Send mapped icon-grid rows to the thumbnail worker and paint on GTK.
use crate::{
    drop_copy_ui::RowDragView,
    row_model::FileRowModel,
    thumbnail_loader::{Loader, Request, VISIBLE_LIMIT},
    wake::Wake,
};
use futures_channel::mpsc::Receiver;
use gtk4::{self as gtk, gdk, glib, prelude::*};
use jwm_file_core::{FileKind, PreviewFormat};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::mpsc,
};

pub(super) const EDGE: i32 = 56;

struct Tile {
    item: glib::WeakRef<gtk::ListItem>,
    image: glib::WeakRef<gtk::Image>,
    row: glib::WeakRef<glib::Object>,
    fallback_icon: &'static str,
    format: PreviewFormat,
    token: u64,
    done: bool,
}

pub(super) struct Thumbnails {
    grid: glib::WeakRef<gtk::GridView>,
    model: glib::WeakRef<FileRowModel>,
    browser: RowDragView,
    enabled: Cell<bool>,
    edge: Cell<u32>,
    scheduled: Cell<bool>,
    next: Cell<u64>,
    tiles: RefCell<HashMap<usize, Tile>>,
    loader: RefCell<Option<Loader>>,
    adjustments: RefCell<
        Vec<(
            gtk::Adjustment,
            glib::SignalHandlerId,
            glib::SignalHandlerId,
        )>,
    >,
    wake: Wake,
}

thread_local! {
    static CONTROLLERS: RefCell<Vec<std::rc::Weak<Thumbnails>>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn paths(window: &gtk::ApplicationWindow) -> Vec<PathBuf> {
    CONTROLLERS.with_borrow_mut(|controllers| {
        controllers.retain(|controller| controller.strong_count() != 0);
        controllers
            .iter()
            .filter_map(std::rc::Weak::upgrade)
            .filter(|controller| {
                controller
                    .grid
                    .upgrade()
                    .and_then(|grid| grid.root())
                    .as_ref()
                    == Some(window.upcast_ref::<gtk::Root>())
            })
            .flat_map(|controller| controller.paths())
            .collect()
    })
}

pub(crate) fn release_for_mount(
    window: &gtk::ApplicationWindow,
    under: &dyn Fn(&Path) -> bool,
) -> Vec<mpsc::Receiver<()>> {
    CONTROLLERS.with_borrow_mut(|controllers| {
        controllers.retain(|controller| controller.strong_count() != 0);
        controllers
            .iter()
            .filter_map(std::rc::Weak::upgrade)
            .filter_map(|controller| {
                let grid = controller.grid.upgrade()?;
                if grid.root().as_ref() != Some(window.upcast_ref::<gtk::Root>())
                    || !controller.paths().iter().any(|path| under(path))
                {
                    return None;
                }
                controller.reset();
                let acknowledgement = controller
                    .loader
                    .borrow()
                    .as_ref()
                    .map(Loader::release_directory);
                if controller
                    .browser
                    .borrow()
                    .upgrade()
                    .is_some_and(|browser| !under(browser.borrow().path()))
                {
                    controller.schedule();
                }
                acknowledgement
            })
            .collect()
    })
}

impl Thumbnails {
    fn paths(&self) -> Vec<PathBuf> {
        let mut paths = self
            .loader
            .borrow()
            .as_ref()
            .map(Loader::paths)
            .unwrap_or_default();
        if let Some(browser) = self.browser.borrow().upgrade() {
            paths.push(browser.borrow().path().clone());
        }
        paths
    }

    pub(super) fn new(model: &FileRowModel, browser: RowDragView) -> (Rc<Self>, Receiver<()>) {
        let (wake, receive) = Wake::channel();
        let controller = Rc::new(Self {
            grid: glib::WeakRef::new(),
            model: model.downgrade(),
            browser,
            enabled: Cell::new(true),
            edge: Cell::new(EDGE as u32),
            scheduled: Cell::new(false),
            next: Cell::new(0),
            tiles: RefCell::default(),
            loader: RefCell::default(),
            adjustments: RefCell::default(),
            wake,
        });
        CONTROLLERS.with_borrow_mut(|controllers| controllers.push(Rc::downgrade(&controller)));
        // A splice retains unaffected bindings. Even if inode, size and
        // mtime agree, an in-place write can have changed the image bytes.
        // Retire old requests and revalidate through the visible-only loader.
        model.connect_items_changed({
            let controller = Rc::downgrade(&controller);
            move |model, _, _, added| {
                if added < model.n_items()
                    && let Some(controller) = controller.upgrade()
                    && controller.enabled.get()
                {
                    controller.reset();
                    controller.schedule();
                }
            }
        });
        (controller, receive)
    }

    pub(super) fn attach_grid(self: &Rc<Self>, grid: &gtk::GridView, mut receive: Receiver<()>) {
        self.grid.set(Some(grid));
        let weak = Rc::downgrade(self);
        let receiver = glib::MainContext::default().spawn_local(async move {
            while receive.recv().await.is_ok() {
                let Some(controller) = weak.upgrade() else {
                    break;
                };
                controller.present();
            }
        });
        grid.connect_destroy(move |_| receiver.abort());
        grid.connect_map({
            let controller = Rc::downgrade(self);
            move |_| {
                if let Some(controller) = controller.upgrade() {
                    controller.schedule();
                }
            }
        });
        grid.connect_unmap({
            let controller = Rc::downgrade(self);
            move |_| {
                if let Some(controller) = controller.upgrade() {
                    controller.scheduled.set(false);
                    controller.reset();
                }
            }
        });
        for property in ["hadjustment", "vadjustment"] {
            let controller = Rc::downgrade(self);
            grid.connect_notify_local(Some(property), move |_, _| {
                if let Some(controller) = controller.upgrade() {
                    controller.watch_adjustments();
                    controller.schedule();
                }
            });
        }
        self.watch_adjustments();
    }

    fn watch_adjustments(self: &Rc<Self>) {
        let Some(grid) = self.grid.upgrade() else {
            return;
        };
        for (old, value, size) in self.adjustments.take() {
            old.disconnect(value);
            old.disconnect(size);
        }
        let weak = Rc::downgrade(self);
        let refresh = move |_: &gtk::Adjustment| {
            if let Some(controller) = weak.upgrade() {
                controller.schedule();
            }
        };
        let mut adjustments = self.adjustments.borrow_mut();
        for adjustment in [grid.hadjustment(), grid.vadjustment()]
            .into_iter()
            .flatten()
        {
            let value = adjustment.connect_value_changed(refresh.clone());
            let size = adjustment.connect_changed(refresh.clone());
            adjustments.push((adjustment, value, size));
        }
    }

    pub(super) fn set_enabled(self: &Rc<Self>, enabled: bool) {
        if self.enabled.replace(enabled) == enabled {
            return;
        }
        if enabled {
            self.schedule();
        } else {
            self.reset();
        }
    }

    pub(super) fn set_edge(self: &Rc<Self>, edge: u32) {
        if self.edge.replace(edge) == edge {
            return;
        }
        // Keep the existing picture during a size-only transition, but
        // retire all replies queued for the old request generation.
        for tile in self.tiles.borrow_mut().values_mut() {
            let token = self.next.get() + 1;
            self.next.set(token);
            tile.token = token;
            tile.done = false;
        }
        if let Some(loader) = self.loader.borrow().as_ref() {
            loader.clear();
        }
        self.schedule();
    }

    pub(super) fn bind(
        self: &Rc<Self>,
        item: &gtk::ListItem,
        image: &gtk::Image,
        row: &glib::Object,
        fallback_icon: &'static str,
        format: PreviewFormat,
    ) {
        let key = item.as_ptr() as usize;
        let token = self.next.get() + 1;
        self.next.set(token);
        self.tiles.borrow_mut().insert(
            key,
            Tile {
                item: item.downgrade(),
                image: image.downgrade(),
                row: row.downgrade(),
                fallback_icon,
                format,
                token,
                done: false,
            },
        );
        self.schedule();
    }

    pub(super) fn unbind(self: &Rc<Self>, item: &gtk::ListItem) {
        let (removed, empty) = {
            let mut tiles = self.tiles.borrow_mut();
            let removed = tiles.remove(&(item.as_ptr() as usize)).is_some();
            (removed, tiles.is_empty())
        };
        if !removed {
            return;
        }
        if empty {
            // No row remains eligible. Retire wanted work immediately so later
            // non-image scrolling needs no thumbnail tick or queued draw.
            if let Some(loader) = self.loader.borrow().as_ref() {
                loader.clear();
            }
        } else {
            self.schedule();
        }
    }

    fn reset(&self) {
        if let Some(loader) = self.loader.borrow().as_ref() {
            loader.clear();
        }
        let images: Vec<_> = self
            .tiles
            .borrow_mut()
            .values_mut()
            .filter_map(|tile| {
                tile.done = false;
                Some((tile.image.upgrade()?, tile.fallback_icon))
            })
            .collect();
        for (image, icon) in images {
            image.remove_css_class("jwm-has-thumbnail");
            image.set_icon_name(Some(icon));
        }
    }

    fn schedule(self: &Rc<Self>) {
        if !self.enabled.get() || self.tiles.try_borrow().is_ok_and(|tiles| tiles.is_empty()) {
            return;
        }
        let Some(grid) = self.grid.upgrade().filter(|grid| grid.is_mapped()) else {
            return;
        };
        if self.scheduled.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        grid.add_tick_callback(move |grid, clock| {
            // A bind may precede allocation and leave the new row's bounds
            // empty for the update phase. Read the viewport after layout.
            let handler = Rc::new(Cell::new(None));
            let remove = handler.clone();
            let controller = weak.clone();
            handler.set(Some(clock.connect_after_paint(move |clock| {
                if let Some(id) = remove.take() {
                    clock.disconnect(id);
                }
                if let Some(controller) = controller.upgrade() {
                    controller.scheduled.set(false);
                    controller.reconcile();
                }
            })));
            grid.queue_draw();
            glib::ControlFlow::Break
        });
    }

    fn context(&self) -> Option<(gtk::GridView, FileRowModel, crate::Shared)> {
        let grid = self.grid.upgrade()?;
        if !self.enabled.get() || !grid.is_mapped() {
            return None;
        }
        let model = self.model.upgrade()?;
        let browser = self.browser.borrow().upgrade()?;
        Some((grid, model, browser))
    }

    fn reconcile(&self) {
        let mut pending =
            self.context()
                .map(|(grid, model, browser)| {
                    let Ok(browser) = browser.try_borrow() else {
                        return Vec::new();
                    };
                    let Some(parent) = browser.parent.as_ref().filter(|_| {
                        browser.pending.is_none() && model.represents(&browser.entries)
                    }) else {
                        return Vec::new();
                    };
                    self.tiles
                        .borrow()
                        .values()
                        .filter(|tile| !tile.done)
                        .filter_map(|tile| {
                            let (entry, bounds, _) =
                                tile.visible(&grid, &model, &browser.entries)?;
                            Some((
                                bounds.y(),
                                bounds.x(),
                                Request {
                                    token: tile.token,
                                    parent: parent.clone(),
                                    path: browser.path().clone(),
                                    name: entry.name.clone(),
                                    identity: entry.identity?,
                                    format: tile.format,
                                    size: self.edge.get(),
                                },
                            ))
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
        let mut loader = self.loader.borrow_mut();
        if pending.is_empty() {
            if let Some(loader) = loader.as_ref() {
                loader.clear();
            }
            return;
        }
        if loader.is_none() {
            let wake = self.wake.clone();
            *loader = Loader::start(move || wake.signal()).ok();
        }
        if let Some(loader) = loader.as_ref() {
            pending.sort_unstable_by(|left, right| {
                left.0
                    .total_cmp(&right.0)
                    .then_with(|| left.1.total_cmp(&right.1))
                    .then_with(|| left.2.token.cmp(&right.2.token))
            });
            loader.replace_visible(
                pending
                    .into_iter()
                    .take(VISIBLE_LIMIT)
                    .map(|(_, _, request)| request)
                    .collect(),
            );
        }
    }

    fn present(self: &Rc<Self>) {
        let replies = self
            .loader
            .borrow()
            .as_ref()
            .map(Loader::take_ready)
            .unwrap_or_default();
        let Some((_, model, browser)) = self.context() else {
            return;
        };
        let accepted = {
            let Ok(browser) = browser.try_borrow() else {
                if let Some(loader) = self.loader.borrow().as_ref() {
                    loader.clear();
                }
                self.schedule();
                return;
            };
            if browser.pending.is_some() || !model.represents(&browser.entries) {
                if let Some(loader) = self.loader.borrow().as_ref() {
                    loader.clear();
                }
                self.schedule();
                return;
            }
            let mut tiles = self.tiles.borrow_mut();
            replies
                .into_iter()
                .filter_map(|reply| {
                    let tile = tiles.values_mut().find(|tile| tile.token == reply.token)?;
                    let (_, image) = tile.bound(&model, &browser.entries)?;
                    tile.done = true;
                    Some((image, tile.fallback_icon, reply.result))
                })
                .collect::<Vec<_>>()
        };
        for (image, icon, raster) in accepted {
            let Ok(raster) = raster else {
                image.remove_css_class("jwm-has-thumbnail");
                image.set_icon_name(Some(icon));
                continue;
            };
            let bytes = glib::Bytes::from_owned(raster.rgba);
            let texture = gdk::MemoryTexture::new(
                raster.width as i32,
                raster.height as i32,
                gdk::MemoryFormat::R8g8b8a8,
                &bytes,
                raster.width as usize * 4,
            );
            image.add_css_class("jwm-has-thumbnail");
            image.set_paintable(Some(&texture));
        }
        if self.tiles.borrow().values().any(|tile| !tile.done) {
            self.schedule();
        }
    }
}

impl Tile {
    fn bound<'a>(
        &self,
        model: &FileRowModel,
        entries: &'a [jwm_file_core::FileEntry],
    ) -> Option<(&'a jwm_file_core::FileEntry, gtk::Image)> {
        let (item, image, row) = (
            self.item.upgrade()?,
            self.image.upgrade()?,
            self.row.upgrade()?,
        );
        let position = item.position();
        if item.item().as_ref() != Some(&row) || model.item(position).as_ref() != Some(&row) {
            return None;
        }
        let entry = entries.get(position as usize)?;
        (entry.kind == FileKind::Regular).then_some((entry, image))
    }

    fn visible<'a>(
        &self,
        grid: &gtk::GridView,
        model: &FileRowModel,
        entries: &'a [jwm_file_core::FileEntry],
    ) -> Option<(
        &'a jwm_file_core::FileEntry,
        gtk::graphene::Rect,
        gtk::Image,
    )> {
        let (entry, image) = self.bound(model, entries)?;
        let bounds = image.compute_bounds(grid)?;
        if !image.is_mapped()
            || bounds.width() <= 0.0
            || bounds.height() <= 0.0
            || bounds.x() + bounds.width() <= 0.0
            || bounds.y() + bounds.height() <= 0.0
            || bounds.x() >= grid.width() as f32
            || bounds.y() >= grid.height() as f32
        {
            return None;
        }
        Some((entry, bounds, image))
    }
}
