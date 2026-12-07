use crate::Engine;
use gstreamer::prelude::ElementExtManual;
use gtk::prelude::*;
use jwm_mpris::{Command, Controls, Snapshot};
use std::cell::RefCell;

/// One service follows the active video window, avoiding duplicate object
/// registrations when the GTK application owns multiple independent players.
pub struct MediaControls {
    active: RefCell<Option<(Engine, gtk::glib::WeakRef<gtk::Window>)>>,
    quit: Box<dyn Fn()>,
}

impl MediaControls {
    pub fn new(quit: impl Fn() + 'static) -> Self {
        Self {
            active: RefCell::new(None),
            quit: Box::new(quit),
        }
    }

    pub fn deactivate(&self, engine: &Engine) {
        let mut active = self.active.borrow_mut();
        if active
            .as_ref()
            .is_some_and(|(current, _)| std::sync::Arc::ptr_eq(&current.inner, &engine.inner))
        {
            *active = None;
        }
    }

    pub fn activate(&self, engine: &Engine, window: &impl IsA<gtk::Window>) {
        *self.active.borrow_mut() = Some((engine.clone(), window.as_ref().downgrade()));
    }
}

fn position_us(position: gstreamer::ClockTime) -> i64 {
    // ClockTime is a u64 nanosecond count; its microsecond quotient fits i64.
    position.useconds() as i64
}

impl Controls for MediaControls {
    fn can_go_next(&self) -> bool {
        self.active
            .borrow()
            .as_ref()
            .is_some_and(|(engine, window)| {
                window.upgrade().is_some()
                    && !engine.is_remote()
                    && !engine.queued_paths().is_empty()
            })
    }
    fn next(&self) -> Result<(), String> {
        self.active
            .borrow()
            .as_ref()
            .ok_or("No active video window")?
            .0
            .play_next()
            .map(|_| ())
    }

    fn snapshot(&self) -> Snapshot {
        let active = self.active.borrow();
        let Some((engine, _window)) = active
            .as_ref()
            .filter(|(_, window)| window.upgrade().is_some())
        else {
            return Snapshot::default();
        };
        let (source_id, uri, title) = {
            let source = engine.inner.source.lock().ok();
            let Some(source) = source.as_deref().and_then(Option::as_ref) else {
                return Snapshot::default();
            };
            (source.id, source.uri(), source.title())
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
            track_id: Some(format!(
                "/org/jwm/Video/process_{}/track_{}",
                std::process::id(),
                source_id
            )),
            uri,
            title,
            length_us: (duration > 0.).then_some((duration * 1_000_000.) as i64),
            position_us: position_us(engine.clock_position()),
            volume: engine.inner.pipeline.property("volume"),
            can_play,
            can_seek,
            ..Default::default()
        }
    }

    fn rate(&self) -> f64 {
        self.active
            .borrow()
            .as_ref()
            .map(|(engine, _)| engine.playback_speed())
            .unwrap_or(1.)
    }
    fn rate_limits(&self) -> (f64, f64) {
        if self
            .active
            .borrow()
            .as_ref()
            .is_some_and(|(engine, _)| engine.timeline_capability().is_err())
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
            .0
            .set_playback_speed(rate)
    }
    fn command(&self, command: Command) -> Result<(), String> {
        if matches!(command, Command::Quit) {
            (self.quit)();
            return Ok(());
        }
        let active = self.active.borrow();
        let (engine, window) = active.as_ref().ok_or("No active video window")?;
        if window.upgrade().is_none() {
            return Err("Video window was closed".into());
        }
        match command {
            Command::Play => engine.play(),
            Command::Pause => {
                if engine.is_playing()
                    || engine
                        .inner
                        .target_playing
                        .load(std::sync::atomic::Ordering::Relaxed)
                {
                    engine.pause()
                } else {
                    Ok(())
                }
            }
            Command::Toggle => {
                if engine.is_playing() {
                    engine.pause()
                } else {
                    engine.play()
                }
            }
            Command::Stop => engine.stop(),
            Command::SeekTo(position) => engine.seek(position as f64 / 1_000_000.),
            Command::Volume(volume) => {
                if !volume.is_finite() || !(0. ..=1.).contains(&volume) {
                    return Err("Invalid volume".into());
                }
                engine.inner.pipeline.set_property("volume", volume);
                Ok(())
            }
            Command::Raise => {
                if let Some(window) = window.upgrade() {
                    window.present();
                }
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
