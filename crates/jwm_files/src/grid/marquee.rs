//! Keep GTK's native rubber band and edge scrolling. GridView selects entire
//! slots, including the empty space around a compact tile. On release use
//! the actual painted bounds and the selection captured before the press.
use super::{FileRowModel, FolderRowTargets};
use gtk4::{self as gtk, gdk, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};

struct Band {
    start: (f32, f32),
    initial_scroll: f32,
    origin_on_tile: bool,
    dragging: bool,
    // None preserves GTK's normal replacement selection. Modified gestures
    // apply their exact hits to the original selection, not GTK's slot hits.
    initial: Option<(SelectionMode, gtk::Bitset)>,
    last_scroll: Option<f32>,
    // Positions are valid only until the next model change. Store geometry,
    // never widget references, so scrolling can recycle the opening rows.
    tiles: HashMap<u32, gtk::graphene::Rect>,
}

#[derive(Clone, Copy)]
enum SelectionMode {
    Add,
    Toggle,
}

impl SelectionMode {
    fn for_modifiers(modifiers: gdk::ModifierType) -> Option<Self> {
        if modifiers.contains(gdk::ModifierType::CONTROL_MASK) {
            Some(Self::Toggle)
        } else if modifiers.contains(gdk::ModifierType::SHIFT_MASK) {
            Some(Self::Add)
        } else {
            None
        }
    }
}

fn scroll_y(grid: &gtk::GridView) -> f32 {
    grid.vadjustment().map_or(0.0, |a| a.value() as f32)
}

impl Band {
    fn record(&mut self, grid: &gtk::GridView, rows: &FolderRowTargets) {
        let offset = scroll_y(grid);
        if self.last_scroll == Some(offset) {
            return;
        }
        self.last_scroll = Some(offset);
        rows.visit_mapped(grid.upcast_ref(), |index, b| {
            self.tiles.insert(
                index,
                gtk::graphene::Rect::new(b.x(), b.y() + offset, b.width(), b.height()),
            );
        });
    }

    fn excluded(&self, x: f32, y: f32) -> gtk::Bitset {
        self.visit_hits(x, y, false)
    }

    fn visit_hits(&self, x: f32, y: f32, inside: bool) -> gtk::Bitset {
        let (sx, sy) = self.start;
        let sy = sy + self.initial_scroll;
        let hits = gtk::Bitset::new_empty();
        for (&index, b) in &self.tiles {
            let outside = b.x() >= sx.max(x)
                || b.x() + b.width() <= sx.min(x)
                || b.y() >= sy.max(y)
                || b.y() + b.height() <= sy.min(y);
            if outside != inside {
                hits.add(index);
            }
        }
        hits
    }

    fn modified_selection(&mut self, x: f32, y: f32, dragging: bool) -> Option<gtk::Bitset> {
        let (mode, selected) = self.initial.take()?;
        if dragging {
            let hits = self.visit_hits(x, y, true);
            match mode {
                SelectionMode::Add => selected.union(&hits),
                SelectionMode::Toggle => selected.difference(&hits),
            }
        }
        Some(selected)
    }
}

fn point(grid: &gtk::GridView, event: &gdk::Event) -> Option<(f32, f32)> {
    let window = grid.root()?.downcast::<gtk::Window>().ok()?;
    let (x, y) = event.position()?;
    let (tx, ty) = window.surface_transform();
    let p = window.compute_point(
        grid,
        &gtk::graphene::Point::new((x + tx) as f32, (y + ty) as f32),
    )?;
    Some((p.x(), p.y()))
}

#[derive(Default)]
struct Gesture {
    band: RefCell<Option<Band>>,
    generation: Cell<u64>,
}

impl Gesture {
    fn cancel(&self) {
        self.band.take();
        self.generation.set(self.generation.get().wrapping_add(1));
    }
}

pub(super) fn install(grid: &gtk::GridView, model: &FileRowModel, rows: Rc<FolderRowTargets>) {
    let gesture = Rc::new(Gesture::default());
    grid.connect_unmap({
        let gesture = gesture.clone();
        move |_| gesture.cancel()
    });
    grid.connect_model_notify({
        let gesture = gesture.clone();
        move |_| gesture.cancel()
    });
    model.connect_items_changed({
        let gesture = Rc::downgrade(&gesture);
        move |_, _, _, _| {
            if let Some(gesture) = gesture.upgrade() {
                gesture.cancel();
            }
        }
    });

    let observer = gtk::EventControllerLegacy::new();
    observer.set_propagation_phase(gtk::PropagationPhase::Capture);
    let model = model.downgrade();
    observer.connect_event(move |observer, event| {
        use glib::Propagation::Proceed;
        let Some(button) = event.downcast_ref::<gdk::ButtonEvent>() else {
            if event.event_type() == gdk::EventType::MotionNotify
                && let Some(grid) = observer.widget().and_downcast::<gtk::GridView>()
                && let Some((x, y)) = point(&grid, event)
                && let Some(band) = gesture.band.borrow_mut().as_mut()
            {
                let (sx, sy) = band.start;
                band.dragging |=
                    grid.drag_check_threshold(sx as i32, sy as i32, x as i32, y as i32);
                if band.dragging {
                    band.record(&grid, &rows);
                }
            }
            // The press fixes the selection mode. Releasing or adding a
            // modifier during the drag must not reinterpret the same band.
            let modifier = event.downcast_ref::<gdk::KeyEvent>().is_some_and(|key| {
                matches!(
                    key.keyval(),
                    gdk::Key::Control_L
                        | gdk::Key::Control_R
                        | gdk::Key::Shift_L
                        | gdk::Key::Shift_R
                )
            });
            if matches!(
                event.event_type(),
                gdk::EventType::KeyPress | gdk::EventType::GrabBroken
            ) && !modifier
            {
                gesture.cancel();
            }
            return Proceed;
        };
        if button.button() != gdk::BUTTON_PRIMARY {
            gesture.cancel();
            return Proceed;
        }
        let Some(grid) = observer.widget().and_downcast::<gtk::GridView>() else {
            return Proceed;
        };
        let Some((x, y)) = point(&grid, event) else {
            gesture.cancel();
            return Proceed;
        };
        if event.event_type() == gdk::EventType::ButtonPress {
            gesture.cancel();
            let mode = SelectionMode::for_modifiers(event.modifier_state());
            let origin_on_tile = rows.at(grid.upcast_ref(), x.into(), y.into()).is_some();
            if mode.is_none() && origin_on_tile {
                return Proceed;
            }
            let Some(selection) = grid.model().and_downcast::<gtk::MultiSelection>() else {
                return Proceed;
            };
            let initial = mode.map(|mode| (mode, selection.selection().copy()));
            let band = Band {
                start: (x, y),
                initial_scroll: scroll_y(&grid),
                origin_on_tile,
                dragging: false,
                initial,
                last_scroll: None,
                tiles: HashMap::new(),
            };
            gesture.band.replace(Some(band));
            let gesture = gesture.clone();
            let generation = gesture.generation.get();
            let rows = rows.clone();
            // Autoscroll can continue with a stationary pointer. Sample once
            // per changed viewport instead of walking the directory model.
            grid.add_tick_callback(move |grid, _| {
                if generation == gesture.generation.get()
                    && let Some(band) = gesture.band.borrow_mut().as_mut()
                {
                    if band.dragging {
                        band.record(grid, &rows);
                    }
                    return glib::ControlFlow::Continue;
                }
                glib::ControlFlow::Break
            });
        } else if let Some(mut band) = gesture.band.take()
            && let Some(selection) = grid.model().and_downcast::<gtk::MultiSelection>()
            && let Some(model) = model.upgrade()
            && selection.model().as_ref() == Some(model.upcast_ref())
        {
            let (sx, sy) = band.start;
            let dragging = band.dragging
                || grid.drag_check_threshold(sx as i32, sy as i32, x as i32, y as i32);
            // Ctrl/Shift clicks on actual file content retain GTK's anchor,
            // range and toggling rules. A canvas click preserves the old set.
            if !dragging && band.origin_on_tile {
                return Proceed;
            }
            if dragging {
                band.record(&grid, &rows);
            }
            let modified = band.modified_selection(x, y + scroll_y(&grid), dragging);
            let mask =
                (dragging && modified.is_none()).then(|| band.excluded(x, y + scroll_y(&grid)));
            // GTK commits the native selection after capture. Finish before
            // dispatching another input event, unless the view was replaced.
            let gesture = gesture.clone();
            let generation = gesture.generation.get();
            glib::idle_add_local_full(glib::Priority::HIGH, move || {
                if generation == gesture.generation.get()
                    && grid.is_mapped()
                    && grid.model().as_ref() == Some(selection.upcast_ref())
                    && selection.model().as_ref() == Some(model.upcast_ref())
                {
                    if let Some(selected) = &modified {
                        // GTK can share its selection bitset. Only mutate an
                        // owned copy when deriving the changed positions.
                        let changed = selected.copy();
                        changed.difference(&selection.selection());
                        if !changed.is_empty() {
                            selection.set_selection(selected, &changed);
                        }
                    } else if let Some(outside) = &mask {
                        selection.set_selection(&gtk::Bitset::new_empty(), outside);
                    } else {
                        selection.unselect_all();
                    }
                }
                glib::ControlFlow::Break
            });
        }
        Proceed
    });
    grid.add_controller(observer);
}
