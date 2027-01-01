use gtk::{glib, prelude::*};
use jwm_video::{Engine, thumbnail::Thumbnailer};
use std::{
    cell::{Cell, RefCell},
    os::unix::net::UnixDatagram,
    rc::Rc,
    time::{Duration, Instant},
};

type PreviewTarget = (u64, u64);
const HOVER_DEBOUNCE: Duration = Duration::from_millis(120);

// Only one quantized target owns a deadline. Keep the existing periodic
// tick as the source/range/revalidation and retry fallback.
#[derive(Default)]
struct HoverDeadline {
    pending: Rc<RefCell<Option<glib::SourceId>>>,
}

impl HoverDeadline {
    fn cancel(&self) {
        if let Some(source) = self.pending.take() {
            source.remove();
        }
    }

    fn arm(&self, run: impl FnOnce() + 'static) {
        self.cancel();
        let pending = Rc::downgrade(&self.pending);
        let source = glib::timeout_add_local_once(HOVER_DEBOUNCE, move || {
            if let Some(pending) = pending.upgrade() {
                // Retire the handle before invoking code that may rearm.
                pending.take();
                run();
            }
        });
        self.pending.replace(Some(source));
    }
}

impl Drop for HoverDeadline {
    fn drop(&mut self) {
        self.cancel();
    }
}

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
    watching: Cell<bool>,
    moved: Cell<Instant>,
    deadline: HoverDeadline,
    target: Cell<Option<PreviewTarget>>,
    requested: Cell<Option<PreviewTarget>>,
    retry_on_motion: Cell<bool>,
    range_source: Rc<Cell<Option<u64>>>,
    validated: Cell<Instant>,
    result_wake: RefCell<Option<glib::Source>>,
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
        // Socket creation is optional: retain the original timer if no
        // private notification channel is available.
        let (worker, receiver) = match wake_pair() {
            Ok((sender, receiver)) => (
                Thumbnailer::with_executable_and_wake("/proc/self/exe".into(), Some(sender))?,
                Some(receiver),
            ),
            Err(_) => (Thumbnailer::new()?, None),
        };
        let state = Rc::new(Self {
            worker: RefCell::new(worker),
            engine: engine.clone(),
            popover,
            picture,
            label,
            hover: Cell::new(None),
            watching: Cell::new(false),
            moved: Cell::new(Instant::now()),
            deadline: HoverDeadline::default(),
            target: Cell::new(None),
            requested: Cell::new(None),
            retry_on_motion: Cell::new(false),
            range_source,
            validated: Cell::new(Instant::now()),
            result_wake: RefCell::new(None),
        });
        if let Some(receiver) = receiver {
            let weak = Rc::downgrade(&state);
            let wake_scale = scale.downgrade();
            if let Ok(source) =
                watch_result(receiver, &glib::MainContext::default(), move |healthy| {
                    let Some(state) = weak.upgrade() else {
                        return glib::ControlFlow::Break;
                    };
                    if healthy && let Some(scale) = wake_scale.upgrade() {
                        state.result_ready(&scale);
                        return glib::ControlFlow::Continue;
                    }
                    glib::ControlFlow::Break
                })
            {
                state.result_wake.replace(Some(source));
            }
        }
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
        Ok(state)
    }
    // A leave and immediate re-entry share the existing timer. Stop on
    // the first idle interval without disturbing the precise debounce.
    fn watch_hover(self: &Rc<Self>, scale: &gtk::Scale) {
        if self.watching.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        let scale = scale.downgrade();
        glib::timeout_add_local(Duration::from_millis(40), move || {
            let (Some(state), Some(scale)) = (weak.upgrade(), scale.upgrade()) else {
                return glib::ControlFlow::Break;
            };
            if state.hover.get().is_none() {
                state.watching.set(false);
                return glib::ControlFlow::Break;
            }
            state.tick(&scale);
            glib::ControlFlow::Continue
        });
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

    fn sync_target(self: &Rc<Self>, scale: &gtk::Scale, next: Option<PreviewTarget>) {
        let previous = self.target.replace(next);
        if previous == next {
            return;
        }
        self.deadline.cancel();
        self.worker.borrow().cancel();
        self.requested.set(None);
        self.retry_on_motion.set(false);
        self.moved.set(Instant::now());
        self.picture.set_paintable(gtk::gdk::Paintable::NONE);
        self.label.set_text("Preview…");
        if let Some((_, seconds)) = next {
            // On re-entry, a known exact revisit can validate immediately.
            // In-range motion and misses retain the cold debounce, so rapid
            // crossing of remembered buckets cannot launch a child each time.
            if previous.is_none() {
                let _ = self
                    .worker
                    .borrow()
                    .request_cached(&self.engine, f64::from_bits(seconds));
            }
            let weak = Rc::downgrade(self);
            let scale = scale.downgrade();
            self.deadline.arm(move || {
                if let (Some(state), Some(scale)) = (weak.upgrade(), scale.upgrade()) {
                    // Same admission, ownership and source checks as the tick.
                    state.tick(&scale);
                }
            });
        }
    }

    fn motion(self: &Rc<Self>, scale: &gtk::Scale, x: f64) {
        if !self.engine.is_local_source() {
            self.hide();
            return;
        }
        // Pointer motion inside the same quantized timestamp must not
        // restart debounce, cancel a valid decode, or blank a matching tile.
        self.hover.set(Some(x));
        self.watch_hover(scale);
        let target = self.target_at(scale, x);
        if target.is_some() && self.target.get() == target && self.retry_on_motion.replace(false) {
            // Preserve the old explicit retry after a failed preview, without
            // retrying continuously when the pointer is still.
            self.target.set(None);
        }
        self.sync_target(scale, target);
        self.popover
            .set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, 0, 1, 1)));
        self.popover.popup();
    }
    fn hide(&self) {
        self.deadline.cancel();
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
        self.sync_target(scale, target);
        if self.picture.paintable().is_some()
            && self.validated.get().elapsed() > Duration::from_millis(300)
        {
            self.validated.set(Instant::now());
            let _ = self.worker.borrow().revalidate(&self.engine);
        }
        self.consume_result(target);
        if self.moved.get().elapsed() >= HOVER_DEBOUNCE
            && self.requested.get().is_none()
            && let Some((_, seconds)) = target
        {
            match self
                .worker
                .borrow()
                .request(&self.engine, f64::from_bits(seconds))
            {
                Ok(_) => {
                    self.deadline.cancel();
                    self.requested.set(target);
                }
                Err(error) => {
                    self.label.set_text(&error);
                    if !error.starts_with("Wait for a displayed video") {
                        self.deadline.cancel();
                        self.requested.set(target);
                        self.retry_on_motion.set(true);
                    }
                }
            }
        }
    }

    fn result_ready(self: &Rc<Self>, scale: &gtk::Scale) {
        if !self.engine.is_local_source() {
            self.hide();
            return;
        }
        let Some(x) = self.hover.get() else { return };
        // A notification is never authority to show a frame. Re-check range
        // ownership and geometry just as the periodic path does, without
        // changing the debounce or validation timers.
        let target = self.target_at(scale, x);
        self.sync_target(scale, target);
        self.consume_result(target);
    }

    fn consume_result(self: &Rc<Self>, target: Option<PreviewTarget>) {
        if let Some(result) = self.worker.borrow().poll(&self.engine) {
            match result {
                Ok(frame) => {
                    if Some((frame.source_id, frame.requested_seconds.to_bits())) != target {
                        self.worker.borrow().cancel();
                        self.requested.set(None);
                        return;
                    }
                    self.requested.set(target);
                    self.deadline.cancel();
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
                    self.requested.set(target);
                    self.deadline.cancel();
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
        if let Some(source) = self.result_wake.take() {
            source.destroy();
        }
        self.hide();
        self.worker.borrow_mut().shutdown();
        if self.popover.parent().is_some() {
            self.popover.unparent();
        }
    }
}

impl Drop for Timeline {
    fn drop(&mut self) {
        if let Some(source) = self.result_wake.take() {
            source.destroy();
        }
    }
}

fn wake_pair() -> std::io::Result<(UnixDatagram, UnixDatagram)> {
    let (sender, receiver) = UnixDatagram::pair()?;
    sender.set_nonblocking(true)?;
    receiver.set_nonblocking(true)?;
    Ok((sender, receiver))
}

fn watch_result(
    receiver: UnixDatagram,
    context: &glib::MainContext,
    ready: impl Fn(bool) -> glib::ControlFlow + 'static,
) -> Result<glib::Source, glib::Error> {
    use glib::IOCondition as IO;
    use gtk::gio;
    let socket = gio::Socket::from_fd(receiver.into())?;
    socket.set_blocking(false);
    let source = gio::prelude::SocketExtManual::create_source(
        &socket,
        IO::IN | IO::HUP | IO::ERR | IO::NVAL,
        gio::Cancellable::NONE,
        Some("video-thumbnail-result"),
        glib::Priority::DEFAULT,
        move |socket, condition| {
            if condition.intersects(IO::HUP | IO::ERR | IO::NVAL) {
                return ready(false);
            }
            // Limit work per dispatch even if a producer is unexpectedly fast.
            // Drain before polling: a concurrent publication is either visible
            // in the mailbox or leaves its own hint for the next iteration.
            let mut byte = [0; 1];
            for _ in 0..64 {
                match socket.receive(&mut byte, gio::Cancellable::NONE) {
                    Ok(_) => {}
                    Err(error) if error.matches(gio::IOErrorEnum::WouldBlock) => break,
                    Err(_) => return ready(false),
                }
            }
            ready(true)
        },
    );
    source.attach(Some(context));
    Ok(source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_hint_is_bounded_coalesced_and_removable() {
        let context = glib::MainContext::new();
        let _guard = context.acquire().expect("own test GLib context");
        let (sender, receiver) = wake_pair().unwrap();
        let calls = Rc::new(Cell::new(0));
        let sink = calls.clone();
        let source = watch_result(receiver, &context, move |healthy| {
            assert!(healthy);
            sink.set(sink.get() + 1);
            glib::ControlFlow::Continue
        })
        .unwrap();
        for _ in 0..64 {
            assert_eq!(sender.send(&[1]).unwrap(), 1);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while calls.get() == 0 {
            assert!(Instant::now() < deadline);
            context.iteration(false);
        }
        assert_eq!(calls.get(), 1);
        for _ in 0..4 {
            context.iteration(false);
        }
        assert_eq!(calls.get(), 1);
        sender.send(&[1]).unwrap();
        while calls.get() == 1 {
            assert!(Instant::now() < deadline);
            context.iteration(false);
        }
        assert_eq!(calls.get(), 2);
        source.destroy();
        drop(source);
        assert!(sender.send(&[1]).is_err());
        for _ in 0..4 {
            context.iteration(false);
        }
        assert_eq!(calls.get(), 2);
    }

    #[test]
    #[ignore = "wall-clock paired GLib result-delivery diagnostic, not full preview latency"]
    fn compare_result_delivery_latency() {
        use std::sync::{Arc, Mutex};
        let _serial = crate::DEFAULT_CONTEXT_TEST_LOCK.lock().unwrap();
        let context = glib::MainContext::default();
        let _guard = context.acquire().expect("own test GLib context");
        let measure = |phase: u64, active: bool| {
            let (sender, receiver) = wake_pair().unwrap();
            let mailbox = Arc::new(Mutex::new(None::<Instant>));
            let observed = Rc::new(Cell::new(None::<Duration>));
            let consume = {
                let mailbox = mailbox.clone();
                let observed = observed.clone();
                Rc::new(move || {
                    if let Some(published) = mailbox.lock().unwrap().take() {
                        assert!(observed.get().is_none());
                        observed.set(Some(published.elapsed()));
                    }
                })
            };
            let periodic = {
                let consume = consume.clone();
                glib::timeout_add_local(Duration::from_millis(40), move || {
                    consume();
                    glib::ControlFlow::Continue
                })
            };
            let mut receiver = Some(receiver);
            let source = active.then(|| {
                let consume = consume.clone();
                watch_result(receiver.take().unwrap(), &context, move |healthy| {
                    assert!(healthy);
                    consume();
                    glib::ControlFlow::Continue
                })
                .unwrap()
            });
            let worker = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(phase));
                *mailbox.lock().unwrap() = Some(Instant::now());
                assert_eq!(sender.send(&[1]).unwrap(), 1);
                sender
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while observed.get().is_none() {
                assert!(Instant::now() < deadline);
                // The existing 40-ms periodic source also bounds the wait.
                context.iteration(true);
            }
            drop(worker.join().unwrap());
            drop(receiver);
            periodic.remove();
            if let Some(source) = source {
                source.destroy();
            }
            observed.get().unwrap().as_secs_f64() * 1000.
        };
        for rep in 0..12 {
            for phase in [1, 8, 16, 24, 32, 39] {
                let (before, after) = if rep % 2 == 0 {
                    (measure(phase, false), measure(phase, true))
                } else {
                    let after = measure(phase, true);
                    (measure(phase, false), after)
                };
                println!(
                    "VIDEO_RESULT_WAKE rep={rep} phase={phase} baseline={before:.6} candidate={after:.6}"
                );
                if rep < 4 {
                    let a = measure(phase, false);
                    let b = measure(phase, false);
                    println!("VIDEO_RESULT_WAKE_AA rep={rep} phase={phase} a={a:.6} b={b:.6}");
                }
            }
        }
    }

    #[test]
    fn hover_deadline_replaces_cancels_and_rearms() {
        let _serial = crate::DEFAULT_CONTEXT_TEST_LOCK.lock().unwrap();
        let context = glib::MainContext::default();
        let _guard = context.acquire().unwrap();
        let deadline = Rc::new(HoverDeadline::default());
        let calls = Rc::new(RefCell::new(Vec::new()));
        let sink = calls.clone();
        deadline.arm(move || sink.borrow_mut().push(1));
        let sink = calls.clone();
        let start = Instant::now();
        let rearm = deadline.clone();
        deadline.arm(move || {
            assert!(start.elapsed() >= HOVER_DEBOUNCE);
            sink.borrow_mut().push(2);
            let next = sink.clone();
            rearm.arm(move || next.borrow_mut().push(3));
        });
        let limit = Instant::now() + Duration::from_secs(3);
        while calls.borrow().len() != 2 {
            assert!(Instant::now() < limit);
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(*calls.borrow(), [2, 3]);
        assert!(deadline.pending.borrow().is_none());
        deadline.arm(|| panic!("cancelled deadline ran"));
        deadline.cancel();
        deadline.arm(|| panic!("dropped deadline ran"));
        drop(deadline);
        let limit = Instant::now() + HOVER_DEBOUNCE + Duration::from_millis(20);
        while Instant::now() < limit {
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    #[ignore = "paired GLib request-admission stage only, not visible preview latency"]
    fn compare_hover_admission_latency() {
        let _serial = crate::DEFAULT_CONTEXT_TEST_LOCK.lock().unwrap();
        let context = glib::MainContext::default();
        let _guard = context.acquire().unwrap();
        let measure = |phase: u64, active: bool| {
            let start = Rc::new(Cell::new(None::<Instant>));
            let result = Rc::new(Cell::new(None::<Duration>));
            let deadline = Rc::new(HoverDeadline::default());
            let check = {
                let start = start.clone();
                let result = result.clone();
                Rc::new(move || {
                    if let Some(start) = start.get()
                        && start.elapsed() >= HOVER_DEBOUNCE
                        && result.get().is_none()
                    {
                        result.set(Some(start.elapsed()));
                    }
                })
            };
            let periodic = {
                let check = check.clone();
                glib::timeout_add_local(Duration::from_millis(40), move || {
                    check();
                    glib::ControlFlow::Continue
                })
            };
            let began = start.clone();
            let one_shot = deadline.clone();
            let check_once = check.clone();
            glib::timeout_add_local_once(Duration::from_millis(phase), move || {
                began.set(Some(Instant::now()));
                if active {
                    one_shot.arm(move || check_once());
                }
            });
            let limit = Instant::now() + Duration::from_secs(2);
            while result.get().is_none() {
                assert!(Instant::now() < limit);
                context.iteration(true);
            }
            deadline.cancel();
            periodic.remove();
            result.get().unwrap().as_secs_f64() * 1000.
        };
        for rep in 0..14 {
            for phase in [3, 12, 21, 30, 37] {
                let (baseline, candidate) = if rep % 2 == 0 {
                    (measure(phase, false), measure(phase, true))
                } else {
                    let candidate = measure(phase, true);
                    (measure(phase, false), candidate)
                };
                assert!(baseline >= 120. && candidate >= 120.);
                println!(
                    "VIDEO_HOVER_ADMISSION rep={rep} phase={phase} baseline={baseline:.6} candidate={candidate:.6}"
                );
                if rep < 6 {
                    let a = measure(phase, false);
                    let b = measure(phase, false);
                    println!("VIDEO_HOVER_ADMISSION_AA rep={rep} phase={phase} a={a:.6} b={b:.6}");
                }
            }
        }
    }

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
