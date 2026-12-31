use crate::Engine;
use gstreamer::prelude::ElementExtManual;
use gtk::prelude::*;
use jwm_mpris::{Command, Controls, Snapshot};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

struct ActivePlayer {
    engine: Engine,
    window: gtk::glib::WeakRef<gtk::Window>,
    cancel_scrub: Box<dyn Fn()>,
    last_position: Cell<Option<(u64, i64)>>,
}

impl ActivePlayer {
    fn new(
        engine: &Engine,
        window: &impl IsA<gtk::Window>,
        cancel_scrub: impl Fn() + 'static,
    ) -> Rc<Self> {
        Rc::new(Self {
            engine: engine.clone(),
            window: window.as_ref().downgrade(),
            cancel_scrub: Box::new(cancel_scrub),
            last_position: Cell::default(),
        })
    }

    // Position reads can fall back during a flush. A publication must
    // still use only an observed clock value to confirm a pending seek.
    fn observed_position(&self, source: u64) -> Option<i64> {
        let position = self.engine.query_clock_position().map(position_us);
        if let Some(position) = position {
            self.last_position.set(Some((source, position)));
        } else if !self.engine.is_playing() && !self.engine.is_paused() {
            self.last_position.set(None);
        }
        position
    }
}

/// One service follows the active video window, avoiding duplicate object
/// registrations when the GTK application owns multiple independent players.
pub struct MediaControls {
    active: RefCell<Option<Rc<ActivePlayer>>>,
    quit: Box<dyn Fn()>,
}

impl MediaControls {
    pub fn new(quit: impl Fn() + 'static) -> Self {
        Self {
            active: RefCell::new(None),
            quit: Box::new(quit),
        }
    }

    pub fn is_active(&self, engine: &Engine) -> bool {
        self.active
            .borrow()
            .as_ref()
            .is_some_and(|player| std::sync::Arc::ptr_eq(&player.engine.inner, &engine.inner))
    }

    /// Keep the active window's committed pause ahead of older background
    /// changes. Focus notifications themselves do no file or database work.
    pub fn checkpoint_window(&self, engine: &Engine, closing: bool) -> Result<(), String> {
        let active = self.active.borrow().clone();
        if let Some(player) = active {
            if std::sync::Arc::ptr_eq(&player.engine.inner, &engine.inner) {
                if closing {
                    return engine.checkpoint();
                }
            } else {
                let foreground = player.engine.source_generation().and_then(|source| {
                    player
                        .engine
                        .inner
                        .resume
                        .lock()
                        .ok()?
                        .as_ref()?
                        .paused_at(source)
                        .cloned()
                });
                return engine.checkpoint_local(false, foreground.as_ref());
            }
        }
        engine.checkpoint_if_changed()
    }

    pub fn deactivate(&self, engine: &Engine) {
        if self.is_active(engine) {
            self.active.take();
        }
    }

    pub fn activate(&self, engine: &Engine, window: &impl IsA<gtk::Window>) {
        self.active
            .replace(Some(ActivePlayer::new(engine, window, || {})));
    }

    /// Bind one player per window. Returning focus during a flushing seek
    /// must retain that player's last observed position and scrub callback.
    pub fn window_activator(
        self: &Rc<Self>,
        engine: &Engine,
        window: &impl IsA<gtk::Window>,
        cancel_scrub: impl Fn() + 'static,
    ) -> impl Fn() + 'static {
        let controls = Rc::downgrade(self);
        let player = ActivePlayer::new(engine, window, cancel_scrub);
        move || {
            if let Some(controls) = controls.upgrade()
                && player.window.upgrade().is_some()
            {
                controls.active.replace(Some(player.clone()));
            }
        }
    }
}

fn position_us(position: gstreamer::ClockTime) -> i64 {
    // ClockTime is a u64 nanosecond count; its microsecond quotient fits i64.
    position.useconds() as i64
}

impl Controls for MediaControls {
    fn can_go_next(&self) -> bool {
        self.active.borrow().as_ref().is_some_and(|player| {
            player.window.upgrade().is_some()
                && !player.engine.is_remote()
                && player.engine.has_queued_paths()
        })
    }
    fn next(&self) -> Result<(), String> {
        self.active
            .borrow()
            .as_ref()
            .ok_or("No active video window")?
            .engine
            .play_next()
            .map(|_| ())
    }

    fn snapshot(&self) -> Snapshot {
        let active = self.active.borrow();
        let Some(player) = active
            .as_ref()
            .filter(|player| player.window.upgrade().is_some())
        else {
            return Snapshot::default();
        };
        let engine = &player.engine;
        let (source_id, track_id, uri, title) = {
            let source = engine.inner.source.lock().ok();
            let Some(source) = source.as_deref().and_then(Option::as_ref) else {
                return Snapshot::default();
            };
            let identity = source.mpris_identity();
            (
                source.id,
                identity.track_id.clone(),
                identity.uri.clone(),
                identity.title.clone(),
            )
        };
        let can_play = !engine.knowledge_media_pending();
        let mut seek = gstreamer::query::Seeking::new(gstreamer::Format::Time);
        let can_seek = can_play
            && engine.inner.pipeline.query(&mut seek)
            && seek.result().0
            && engine.timeline_capability().is_ok();
        let duration = engine.duration();
        Snapshot {
            status: if engine.is_playing() {
                "Playing"
            } else if engine.is_paused() {
                "Paused"
            } else {
                "Stopped"
            },
            track_id: Some(track_id),
            uri,
            title,
            length_us: (duration > 0.).then_some((duration * 1_000_000.) as i64),
            position_us: player
                .observed_position(source_id)
                .unwrap_or(Snapshot::UNKNOWN_POSITION),
            volume: engine.inner.pipeline.property("volume"),
            can_play,
            can_seek,
            ..Default::default()
        }
    }

    fn position_us(&self) -> Option<i64> {
        let active = self.active.borrow();
        let player = active.as_ref().filter(|p| p.window.upgrade().is_some())?;
        let source = player.engine.source_generation()?;
        player.observed_position(source).or_else(|| {
            player
                .last_position
                .get()
                .filter(|&(id, _)| id == source)
                .map(|(_, position)| position)
        })
    }

    fn rate(&self) -> f64 {
        self.active
            .borrow()
            .as_ref()
            .map(|player| player.engine.playback_speed())
            .unwrap_or(1.)
    }
    fn rate_limits(&self) -> (f64, f64) {
        if self
            .active
            .borrow()
            .as_ref()
            .is_some_and(|player| player.engine.timeline_capability().is_err())
        {
            (1., 1.)
        } else {
            (0.25, 4.)
        }
    }
    fn set_rate(&self, rate: f64) -> Result<(), String> {
        self.active
            .borrow()
            .as_ref()
            .ok_or("No active video window")?
            .engine
            .set_playback_speed(rate)
    }
    fn command(&self, command: Command) -> Result<(), String> {
        if matches!(command, Command::Quit) {
            (self.quit)();
            return Ok(());
        }
        let player = self
            .active
            .borrow()
            .clone()
            .ok_or("No active video window")?;
        let window = player.window.upgrade().ok_or("Video window was closed")?;
        let engine = &player.engine;
        match command {
            Command::Play => engine.play(),
            Command::Pause => {
                if engine.is_playing() || engine.playback_requested() {
                    engine.pause()
                } else {
                    Ok(())
                }
            }
            Command::Toggle => engine.toggle_playback(),
            Command::Stop => {
                engine.stop()?;
                player.last_position.set(None);
                (player.cancel_scrub)();
                Ok(())
            }
            Command::SeekTo(position) => {
                engine.seek(position as f64 / 1_000_000.)?;
                (player.cancel_scrub)();
                Ok(())
            }
            Command::Volume(volume) => {
                if !volume.is_finite() || !(0. ..=1.).contains(&volume) {
                    return Err("Invalid volume".into());
                }
                engine.inner.pipeline.set_property("volume", volume);
                Ok(())
            }
            Command::Raise => {
                window.present();
                Ok(())
            }
            Command::Quit => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::position_us;
    use gstreamer::ClockTime;

    #[test]
    #[ignore = "requires a private GTK display"]
    fn focus_restores_only_the_selected_window_position() {
        use super::*;
        gtk::init().unwrap();
        let controls = Rc::new(MediaControls::new(|| {}));
        let first = gtk::Window::new();
        let second = gtk::Window::new();
        let cancelled = Rc::new(Cell::new(0));
        let activate_first = controls.window_activator(&Engine::new(true).unwrap(), &first, {
            let cancelled = cancelled.clone();
            move || cancelled.set(cancelled.get() + 1)
        });
        let activate_second =
            controls.window_activator(&Engine::new(true).unwrap(), &second, || {});
        let active = || controls.active.borrow().clone().unwrap();
        activate_first();
        active().last_position.set(Some((1, 2_000_000)));
        activate_first();
        assert_eq!(active().last_position.get(), Some((1, 2_000_000)));
        activate_second();
        assert_eq!(active().last_position.get(), None);
        active().last_position.set(Some((2, 4_000_000)));
        activate_first();
        assert_eq!(active().last_position.get(), Some((1, 2_000_000)));
        controls.command(Command::Stop).unwrap();
        assert_eq!(active().last_position.get(), None);
        assert_eq!(cancelled.get(), 1);
        activate_second();
        assert_eq!(active().last_position.get(), Some((2, 4_000_000)));
        first.destroy();
        drop(first);
        activate_first();
        assert_eq!(active().last_position.get(), Some((2, 4_000_000)));
        second.destroy();
    }

    #[test]
    fn mpris_position_uses_exact_integer_microseconds() {
        for (nanoseconds, microseconds) in [
            (0, 0),
            (999, 0),
            (1_200_000_000, 1_200_000),
            (1_000_001_000, 1_000_001),
            (1_000_001_999, 1_000_001),
            (u64::MAX - 1, 18_446_744_073_709_551),
        ] {
            assert_eq!(
                position_us(ClockTime::from_nseconds(nanoseconds)),
                microseconds
            );
        }
    }
}
