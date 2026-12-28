//! Keep GTK's native rubber band and edge scrolling. GridView selects entire
//! slots, including the empty space around a compact tile. On release remove
//! gutter-only hits using the actual painted bounds of the visited tiles.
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
    last_scroll: Option<f32>,
    // Positions are valid only until the next model change. Store geometry,
    // never widget references, so scrolling can recycle the opening rows.
    tiles: HashMap<u32, gtk::graphene::Rect>,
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
        let (sx, sy) = self.start;
        let sy = sy + self.initial_scroll;
        let outside = gtk::Bitset::new_empty();
        for (&index, b) in &self.tiles {
            if b.x() >= sx.max(x)
                || b.x() + b.width() <= sx.min(x)
                || b.y() >= sy.max(y)
                || b.y() + b.height() <= sy.min(y)
            {
                outside.add(index);
            }
        }
        outside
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
            if matches!(
                event.event_type(),
                gdk::EventType::KeyPress | gdk::EventType::GrabBroken
            ) {
                gesture.cancel();
            }
            return Proceed;
        };
        if button.button() != gdk::BUTTON_PRIMARY
            || event
                .modifier_state()
                .intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK)
        {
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
            if rows.at(grid.upcast_ref(), x.into(), y.into()).is_some() {
                return Proceed;
            }
            gesture.band.replace(Some(Band {
                start: (x, y),
                initial_scroll: scroll_y(&grid),
                last_scroll: None,
                tiles: HashMap::new(),
            }));
            let gesture = gesture.clone();
            let generation = gesture.generation.get();
            let rows = rows.clone();
            // Autoscroll can continue with a stationary pointer. Sample once
            // per changed viewport instead of walking the directory model.
            grid.add_tick_callback(move |grid, _| {
                if generation == gesture.generation.get()
                    && let Some(band) = gesture.band.borrow_mut().as_mut()
                {
                    band.record(grid, &rows);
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
            let dragging = grid.drag_check_threshold(sx as i32, sy as i32, x as i32, y as i32);
            let mask = dragging.then(|| {
                band.record(&grid, &rows);
                band.excluded(x, y + scroll_y(&grid))
            });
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
                    if let Some(outside) = &mask {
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
