use gtk::{glib, prelude::*};
use jwm_video::{Engine, thumbnail::Thumbnailer};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

type PreviewTarget = (u64, u64);

fn preview_target(
    source: Option<u64>,
    range_source: Option<u64>,
    x: f64,
    left: f64,
    width: f64,
    thumb: f64,
    duration: f64,
) -> Option<PreviewTarget> {
    let source = source?;
    if range_source != Some(source) || !duration.is_finite() || duration <= 0. {
        return None;
    }
    let width = (width - thumb).max(1.);
    let ratio = ((x - left - thumb / 2.) / width).clamp(0., 1.);
    let seconds = ((ratio * duration * 10.).round() / 10.).min((duration - 0.001).max(0.));
    Some((source, seconds.to_bits()))
}

pub struct Timeline {
    worker: RefCell<Thumbnailer>,
    engine: Engine,
    popover: gtk::Popover,
    picture: gtk::Picture,
    label: gtk::Label,
    hover: Cell<Option<f64>>,
    moved: Cell<Instant>,
    target: Cell<Option<PreviewTarget>>,
    requested: Cell<Option<PreviewTarget>>,
    retry_on_motion: Cell<bool>,
    range_source: Rc<Cell<Option<u64>>>,
    validated: Cell<Instant>,
}
impl Timeline {
    pub fn install(
        scale: &gtk::Scale,
        engine: &Engine,
        range_source: Rc<Cell<Option<u64>>>,
    ) -> Result<Rc<Self>, String> {
        let picture = gtk::Picture::builder()
            .width_request(160)
            .height_request(90)
            .can_shrink(false)
            .build();
        let label = gtk::Label::new(Some("Preview…"));
        label.set_wrap(true);
        label.set_max_width_chars(30);
        let content = gtk::Box::new(gtk::Orientation::Vertical, 4);
        content.append(&picture);
        content.append(&label);
        let popover = gtk::Popover::builder()
            .child(&content)
            .autohide(false)
            .position(gtk::PositionType::Top)
            .build();
        popover.set_can_target(false);
        popover.set_parent(scale);
        let state = Rc::new(Self {
            worker: RefCell::new(Thumbnailer::new()?),
            engine: engine.clone(),
            popover,
            picture,
            label,
            hover: Cell::new(None),
            moved: Cell::new(Instant::now()),
            target: Cell::new(None),
            requested: Cell::new(None),
            retry_on_motion: Cell::new(false),
            range_source,
            validated: Cell::new(Instant::now()),
        });
        let motion = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(&state);
        let motion_scale = scale.downgrade();
        motion.connect_motion(move |_, x, _| {
            if let (Some(state), Some(scale)) = (weak.upgrade(), motion_scale.upgrade()) {
                state.motion(&scale, x);
            }
        });
        let weak = Rc::downgrade(&state);
        let enter_scale = scale.downgrade();
        motion.connect_enter(move |_, x, _| {
            if let (Some(state), Some(scale)) = (weak.upgrade(), enter_scale.upgrade()) {
                state.motion(&scale, x);
            }
        });
        let weak = Rc::downgrade(&state);
        motion.connect_leave(move |_| {
            if let Some(state) = weak.upgrade() {
                state.hide();
            }
        });
        scale.add_controller(motion);
        let weak = Rc::downgrade(&state);
        let scale = scale.downgrade();
        glib::timeout_add_local(Duration::from_millis(40), move || {
            let (Some(state), Some(scale)) = (weak.upgrade(), scale.upgrade()) else {
                return glib::ControlFlow::Break;
            };
            state.tick(&scale);
            glib::ControlFlow::Continue
        });
        Ok(state)
    }
    fn target_at(&self, scale: &gtk::Scale, x: f64) -> Option<PreviewTarget> {
        let rect = scale.range_rect();
        let (start, end) = scale.slider_range();
        preview_target(
            self.engine.source_generation(),
            self.range_source.get(),
            x,
            rect.x() as f64,
            rect.width() as f64,
            (end - start).max(1) as f64,
            scale.adjustment().upper(),
        )
    }

    fn sync_target(&self, next: Option<PreviewTarget>) {
        if self.target.replace(next) == next {
            return;
        }
        self.worker.borrow().cancel();
        self.requested.set(None);
        self.retry_on_motion.set(false);
        self.moved.set(Instant::now());
        self.picture.set_paintable(gtk::gdk::Paintable::NONE);
        self.label.set_text("Preview…");
    }

    fn motion(&self, scale: &gtk::Scale, x: f64) {
        if !self.engine.is_local_source() {
            self.hide();
            return;
        }
        // Pointer motion inside the same quantized timestamp must not
        // restart debounce, cancel a valid decode, or blank a matching tile.
        self.hover.set(Some(x));
        let target = self.target_at(scale, x);
        if target.is_some() && self.target.get() == target && self.retry_on_motion.replace(false) {
            // Preserve the old explicit retry after a failed preview, without
            // retrying continuously when the pointer is still.
            self.target.set(None);
        }
        self.sync_target(target);
        self.popover
            .set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, 0, 1, 1)));
        self.popover.popup();
    }
    fn hide(&self) {
        self.hover.set(None);
        self.target.set(None);
        self.requested.set(None);
        self.retry_on_motion.set(false);
        self.worker.borrow().cancel();
        self.picture.set_paintable(gtk::gdk::Paintable::NONE);
        self.label.set_text("Preview…");
        self.popover.popdown();
    }
    fn tick(self: &Rc<Self>, scale: &gtk::Scale) {
        if !self.engine.is_local_source() {
            self.hide();
            return;
        }
        let Some(x) = self.hover.get() else { return };
        // Recompute even without motion: source, range ownership, duration
        // and slider geometry can change independently of the pointer.
        let target = self.target_at(scale, x);
        self.sync_target(target);
        if self.picture.paintable().is_some()
            && self.validated.get().elapsed() > Duration::from_millis(300)
        {
            self.validated.set(Instant::now());
            let _ = self.worker.borrow().revalidate(&self.engine);
        }
        if self.moved.get().elapsed() >= Duration::from_millis(120)
            && self.requested.get().is_none()
            && let Some((_, seconds)) = target
        {
            match self
                .worker
                .borrow()
                .request(&self.engine, f64::from_bits(seconds))
            {
                Ok(_) => self.requested.set(target),
                Err(error) => {
                    self.label.set_text(&error);
                    if !error.starts_with("Wait for a displayed video") {
                        self.requested.set(target);
                        self.retry_on_motion.set(true);
                    }
                }
            }
        }
        if let Some(result) = self.worker.borrow().poll(&self.engine) {
            match result {
                Ok(frame) => {
                    if Some((frame.source_id, frame.requested_seconds.to_bits())) != target {
                        self.worker.borrow().cancel();
                        self.requested.set(None);
                        return;
                    }
                    let seconds = frame.actual_seconds;
                    let texture = gtk::gdk::MemoryTexture::new(
                        frame.width as i32,
                        frame.height as i32,
                        gtk::gdk::MemoryFormat::R8g8b8a8,
                        &glib::Bytes::from_owned(frame.rgba),
                        frame.width as usize * 4,
                    );
                    let caption = format!(
                        "Preview {:02}:{:04.1}",
                        (seconds / 60.).floor() as u64,
                        seconds % 60.
                    );
                    self.show_preview(texture, caption);
                }
                Err(error) => {
                    self.worker.borrow().cancel();
                    self.picture.set_paintable(gtk::gdk::Paintable::NONE);
                    self.label.set_text(&error);
                    self.retry_on_motion.set(true);
                }
            }
        }
    }
    fn show_preview(self: &Rc<Self>, texture: gtk::gdk::MemoryTexture, caption: String) {
        self.picture.set_paintable(Some(&texture));
        let Some(clock) = self.picture.frame_clock() else {
            self.label.set_text(&caption);
            return;
        };
        // AT-SPI publishes label changes immediately. Announce the timestamp
        // after the matching tile has painted, unless a newer hover replaced it.
        let weak = Rc::downgrade(self);
        crate::after_paint(&clock, move || {
            if let Some(state) = weak.upgrade()
                && state.picture.paintable().as_ref() == Some(texture.upcast_ref())
            {
                state.label.set_text(&caption);
            }
            glib::ControlFlow::Break
        });
    }

    pub fn shutdown(&self) {
        self.hide();
        self.worker.borrow_mut().shutdown();
        if self.popover.parent().is_some() {
            self.popover.unparent();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_key_tracks_quantized_time_source_and_range() {
        let key = |source, range, x, width, duration| {
            preview_target(source, range, x, 0., width, 20., duration)
        };
        let first = key(Some(1), Some(1), 400., 800., 30.);
        assert_eq!(first, Some((1, 15f64.to_bits())));
        for x in [399.2, 399.8, 400.2, 400.8] {
            assert_eq!(key(Some(1), Some(1), x, 800., 30.), first);
        }
        assert_ne!(key(Some(1), Some(1), 405., 800., 30.), first);
        assert_ne!(key(Some(2), Some(2), 400., 800., 30.), first);
        assert_eq!(key(Some(2), Some(1), 400., 800., 30.), None);
        assert_ne!(key(Some(1), Some(1), 400., 900., 30.), first);
        assert_ne!(key(Some(1), Some(1), 400., 800., 60.), first);
        assert_eq!(key(None, None, 400., 800., 30.), None);
        assert_eq!(key(Some(1), Some(1), 400., 800., 0.), None);
    }
}
