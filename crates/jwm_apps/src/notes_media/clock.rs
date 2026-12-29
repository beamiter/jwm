//! Monotonic playback position owned by Notes, including pause and seek.
use std::time::Instant;

#[derive(Default)]
pub(super) struct PlaybackClock {
    position: f64,
    started: Option<Instant>,
    duration: Option<f64>,
}

impl PlaybackClock {
    pub(super) fn duration(&self) -> Option<f64> {
        self.duration
    }

    pub(super) fn set_duration(&mut self, duration: Option<f64>) {
        self.duration = duration.filter(|value| value.is_finite() && *value > 0.);
        self.seek(self.position());
    }

    pub(super) fn position(&self) -> f64 {
        let elapsed = self
            .started
            .map_or(0., |started| started.elapsed().as_secs_f64());
        self.clamp(self.position + elapsed)
    }

    pub(super) fn start(&mut self) {
        self.started = Some(Instant::now());
    }

    pub(super) fn pause(&mut self) {
        self.position = self.position();
        self.started = None;
    }

    pub(super) fn seek(&mut self, position: f64) {
        if position.is_finite() {
            self.position = self.clamp(position);
            if self.started.is_some() {
                self.started = Some(Instant::now());
            }
        }
    }

    pub(super) fn stop(&mut self) {
        self.position = 0.;
        self.started = None;
    }

    pub(super) fn finish(&mut self) {
        self.pause();
        if let Some(duration) = self.duration
            && duration - self.position <= 0.75
        {
            self.position = duration;
        }
    }

    fn clamp(&self, position: f64) -> f64 {
        position.max(0.).min(self.duration.unwrap_or(f64::MAX))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn pause_seek_and_finish_keep_a_bounded_monotonic_position() {
        let mut clock = PlaybackClock::default();
        clock.set_duration(Some(80.));
        clock.seek(12.);
        clock.started = Some(Instant::now() - Duration::from_secs(3));
        assert!((15. ..15.1).contains(&clock.position()));
        clock.pause();
        assert!(clock.started.is_none());
        let paused = clock.position();
        assert_eq!(paused, clock.position());
        clock.seek(-10.);
        assert_eq!(clock.position(), 0.);
        clock.seek(999.);
        assert_eq!(clock.position(), 80.);
        clock.seek(f64::NAN);
        assert_eq!(clock.position(), 80.);
        clock.stop();
        assert_eq!(clock.position(), 0.);
        clock.finish();
        assert_eq!(
            clock.position(),
            0.,
            "closing a player early must not jump to the end"
        );
        clock.seek(79.8);
        clock.finish();
        assert_eq!(clock.position(), 80.);
        clock.set_duration(Some(f64::INFINITY));
        assert_eq!(clock.duration(), None);
    }
}
