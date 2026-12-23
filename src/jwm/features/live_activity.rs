//! Bounded ambient state for the desktop activity surface.
#[cfg_attr(not(feature = "remote-x11"), allow(dead_code))]
pub(crate) mod presence;
use crate::{backend::api::Backend, jwm::Jwm};
use xbar_core::live_activity::{LiveActivityFeed, LiveActivityQueue, LiveActivitySnapshot};

impl Jwm {
    pub(crate) fn live_activity_snapshot(&self, backend: &dyn Backend) -> LiveActivitySnapshot {
        if self.features.system_ui.is_locked() || !self.features.monitor_lock.is_empty() {
            return LiveActivitySnapshot::default();
        }
        let agents = self.agent_summary();
        // This is the WM-owned aggregate, already filtered for session
        // leases and live window generations. No session text is inspected.
        let count = |key: &str| agents[key].as_u64().unwrap_or(0).min(u64::from(u32::MAX)) as u32;
        let recording_active = self.features.recording.active;
        LiveActivitySnapshot {
            recording_active,
            recording_elapsed_secs: recording_active
                .then(|| backend.compositor_recording_stats())
                .flatten()
                .and_then(|stats| {
                    let seconds = stats.elapsed_secs;
                    (seconds.is_finite() && seconds >= 0.).then_some(seconds.floor() as u64)
                }),
            agents_waiting: count("waiting"),
            agents_running: count("running"),
            dnd_enabled: self.do_not_disturb,
            caffeine_enabled: self.idle_inhibited,
            eva_listening: self.eva_is_listening(),
            remote_clients: presence::count(),
        }
    }

    pub(crate) fn live_activity_feed(&self, backend: &dyn Backend) -> LiveActivityFeed {
        let snapshot = self.live_activity_snapshot(backend);
        if self.features.system_ui.is_locked() || !self.features.monitor_lock.is_empty() {
            return LiveActivityFeed {
                snapshot,
                media: None,
            };
        }
        let media = self
            .features
            .media
            .get()
            .map(|state| xbar_core::model::MediaState {
                playback: match state.status {
                    super::media::PlaybackStatus::Playing => {
                        xbar_core::model::MediaPlayback::Playing
                    }
                    super::media::PlaybackStatus::Paused => xbar_core::model::MediaPlayback::Paused,
                    super::media::PlaybackStatus::Stopped => {
                        xbar_core::model::MediaPlayback::Stopped
                    }
                },
                title: Some(activity_text(&state.title)),
                artist: Some(activity_text(&state.artist)),
                player: Some(activity_text(&state.player)),
            });
        LiveActivityFeed { snapshot, media }
    }

    pub(crate) fn live_activity_queue(&self, backend: &dyn Backend) -> LiveActivityQueue {
        let feed = self.live_activity_feed(backend);
        feed.snapshot.panel_queue(feed.media.as_ref())
    }
}

/// Metadata is untrusted. Keep the wire response small and one line.
fn activity_text(value: &str) -> String {
    value
        .chars()
        .take(192)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn locked_outputs_hide_activity_and_media_metadata() {
        use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};
        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1920, 1080)]);
        let mut jwm = crate::Jwm::new_with_runtime_backend(&mut backend, "test").expect("test jwm");
        jwm.do_not_disturb = true;
        jwm.idle_inhibited = true;
        assert!(jwm.live_activity_snapshot(&backend).dnd_enabled);
        jwm.features
            .media
            .update(Some(crate::jwm::features::MediaState {
                status: crate::jwm::features::PlaybackStatus::Playing,
                title: "private track".into(),
                player: "test.player".into(),
                ..Default::default()
            }));
        assert!(jwm.live_activity_feed(&backend).media.is_some());
        let mon = jwm.state.sel_mon.unwrap();
        let number = jwm.state.monitors[mon].num;
        jwm.features.monitor_lock.lock(number, (0, 0, 1920, 1080));
        assert_eq!(
            jwm.live_activity_snapshot(&backend),
            LiveActivitySnapshot::default()
        );
        assert!(jwm.live_activity_feed(&backend).media.is_none());
        assert!(jwm.live_activity_queue(&backend).items().is_empty());
    }

    #[test]
    fn player_metadata_stays_bounded_and_cannot_add_rows() {
        assert_eq!(activity_text("Track\nArtist\t"), "Track Artist ");
        assert_eq!(activity_text(&"界".repeat(512)).chars().count(), 192);
    }
}
