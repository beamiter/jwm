//! One current-model tooltip query for the primary icon grid.
use crate::{drop_copy_ui::FolderRowTargets, row_model::RowPresentation};
use gtk4::{self as gtk, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

struct ModelWatch {
    model: glib::WeakRef<gtk::SelectionModel>,
    items: glib::SignalHandlerId,
    selection: glib::SignalHandlerId,
}
impl ModelWatch {
    fn disconnect(self) {
        if let Some(model) = self.model.upgrade() {
            model.disconnect(self.items);
            model.disconnect(self.selection);
        }
    }
}
struct ItemWatch {
    item: glib::WeakRef<gtk::ListItem>,
    child: glib::WeakRef<gtk::Widget>,
    item_changed: glib::SignalHandlerId,
    position: glib::SignalHandlerId,
    unmap: glib::SignalHandlerId,
}
impl ItemWatch {
    fn disconnect(self) {
        if let Some(item) = self.item.upgrade() {
            item.disconnect(self.item_changed);
            item.disconnect(self.position);
        }
        if let Some(child) = self.child.upgrade() {
            child.disconnect(self.unmap);
        }
    }
}
struct Queries {
    view: glib::WeakRef<gtk::GridView>,
    model: RefCell<Option<ModelWatch>>,
    item: RefCell<Option<ItemWatch>>,
    queued: Cell<bool>,
}
impl Queries {
    fn clear_item(&self) -> bool {
        let previous = self.item.take();
        let watched = previous.is_some();
        if let Some(previous) = previous {
            previous.disconnect();
        }
        watched
    }
    fn clear_model(&self) {
        if let Some(previous) = self.model.take() {
            previous.disconnect();
        }
    }
    fn schedule(self: &Rc<Self>) {
        if self.queued.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(queries) = weak.upgrade() else {
                return;
            };
            queries.queued.set(false);
            if let Some(view) = queries.view.upgrade().filter(|view| view.is_mapped()) {
                view.trigger_tooltip_query();
            }
        });
    }
    fn watch_model(self: &Rc<Self>, view: &gtk::GridView) {
        let watched = self.clear_item();
        self.clear_model();
        if let Some(model) = view.model() {
            let items = model.connect_items_changed({
                let weak = Rc::downgrade(self);
                move |_, _, _, _| {
                    if let Some(queries) = weak.upgrade() {
                        let watched = queries.clear_item();
                        if watched || queries.queued.get() {
                            queries.schedule();
                        }
                    }
                }
            });
            let selection = model.connect_selection_changed({
                let weak = Rc::downgrade(self);
                move |_, _, _| {
                    if let Some(queries) = weak.upgrade()
                        && (queries.item.borrow().is_some() || queries.queued.get())
                    {
                        queries.schedule();
                    }
                }
            });
            self.model.replace(Some(ModelWatch {
                model: model.downgrade(),
                items,
                selection,
            }));
        }
        if watched || self.queued.get() {
            self.schedule();
        }
    }
    fn watch_item(self: &Rc<Self>, item: &gtk::ListItem, child: &gtk::Widget) {
        if self.item.borrow().as_ref().is_some_and(|current| {
            current.item.upgrade().as_ref() == Some(item)
                && current.child.upgrade().as_ref() == Some(child)
        }) {
            return;
        }
        self.clear_item();
        let requery = {
            let weak = Rc::downgrade(self);
            move || {
                if let Some(queries) = weak.upgrade() {
                    queries.schedule();
                }
            }
        };
        let item_changed = item.connect_item_notify({
            let requery = requery.clone();
            move |_| requery()
        });
        let position = item.connect_notify_local(Some("position"), {
            let requery = requery.clone();
            move |_, _| requery()
        });
        let unmap = child.connect_unmap(move |_| requery());
        self.item.replace(Some(ItemWatch {
            item: item.downgrade(),
            child: child.downgrade(),
            item_changed,
            position,
            unmap,
        }));
    }
}
impl Drop for Queries {
    fn drop(&mut self) {
        self.clear_item();
        self.clear_model();
    }
}

fn keyboard_item(view: &gtk::GridView, rows: &FolderRowTargets) -> Option<gtk::ListItem> {
    let focus = view.root()?.focus()?;
    if focus != *view.upcast_ref::<gtk::Widget>() && !focus.is_ancestor(view) {
        return None;
    }
    // A known focus row that later fails binding checks must not silently turn
    // into a tooltip for another selected row.
    if let Some(item) = rows.for_widget(view.upcast_ref(), &focus) {
        return Some(item);
    }
    let selected = view.model()?.selection();
    if selected.is_empty() {
        return None;
    }
    rows.realized_position(view.upcast_ref(), selected.minimum())
}

fn resolve(
    view: &gtk::GridView,
    rows: &FolderRowTargets,
    x: i32,
    y: i32,
    keyboard: bool,
) -> Option<(gtk::ListItem, gtk::Widget, String, gtk::gdk::Rectangle)> {
    if !view.is_mapped() {
        return None;
    }
    let model = view.model()?;
    let item = if keyboard {
        keyboard_item(view, rows)?
    } else {
        rows.at(view.upcast_ref(), f64::from(x), f64::from(y))?
    };
    let position = item.position();
    let child = item.child()?;
    let bound = item.item()?;
    if position >= model.n_items()
        || !child.is_mapped()
        || !child.is_ancestor(view)
        || model.item(position).as_ref() != Some(&bound)
    {
        return None;
    }
    let row = bound.downcast_ref::<glib::BoxedAnyObject>()?;
    let name = row.try_borrow::<RowPresentation>().ok()?.name.clone();
    let bounds = child.compute_bounds(view)?;
    let (left, top, width, height) = (bounds.x(), bounds.y(), bounds.width(), bounds.height());
    if [left, top, width, height]
        .iter()
        .any(|value| !value.is_finite())
        || width <= 0.0
        || height <= 0.0
        || left + width <= 0.0
        || top + height <= 0.0
        || left >= view.width() as f32
        || top >= view.height() as f32
    {
        return None;
    }
    // Geometry and focus lookup may traverse GTK state. Recheck the same
    // current model, position, child and object before exposing the name.
    if !view.is_mapped()
        || !child.is_mapped()
        || view.model().as_ref() != Some(&model)
        || item.position() != position
        || item.child().as_ref() != Some(&child)
        || item.item().as_ref() != Some(&bound)
        || model.item(position).as_ref() != Some(&bound)
    {
        return None;
    }
    let x = left.floor() as i32;
    let y = top.floor() as i32;
    let width = ((left + width).ceil() as i32).checked_sub(x)?;
    let height = ((top + height).ceil() as i32).checked_sub(y)?;
    if width <= 0 || height <= 0 {
        return None;
    }
    let area = gtk::gdk::Rectangle::new(x, y, width, height);
    Some((item, child, name, area))
}

pub(super) fn install(view: &gtk::GridView, rows: Rc<FolderRowTargets>) {
    let queries = Rc::new(Queries {
        view: view.downgrade(),
        model: RefCell::new(None),
        item: RefCell::new(None),
        queued: Cell::new(false),
    });
    view.set_has_tooltip(true);
    view.connect_query_tooltip({
        let queries = queries.clone();
        move |view, x, y, keyboard, tooltip| {
            let Some((item, child, name, area)) = resolve(view, &rows, x, y, keyboard) else {
                queries.clear_item();
                return false;
            };
            queries.watch_item(&item, &child);
            tooltip.set_text(Some(&name));
            tooltip.set_tip_area(&area);
            true
        }
    });
    view.connect_model_notify({
        let queries = queries.clone();
        move |view| queries.watch_model(view)
    });
    view.connect_unmap({
        let queries = queries.clone();
        move |_| {
            queries.clear_item();
        }
    });
    view.connect_destroy({
        let queries = queries.clone();
        move |_| {
            queries.clear_item();
            queries.clear_model();
        }
    });
    queries.watch_model(view);
}
