//! The open activity list follows the same priority queue as the bar.
//! Text changes retain the selected activity. Commands recheck the live
//! identity so that a refresh cannot turn a click into another action.
use super::{ListKind, ListRow, RowData, ShellHubRoute, SystemUiState};
use crate::backend::api::{ActivityRow, Backend};
use crate::jwm::features::PlaybackStatus;
use crate::jwm::{Jwm, types::WMArgEnum};
use std::time::{Duration, Instant};
use xbar_core::{LiveActivityKind as Kind, LiveActivityTone as Tone};

const REFRESH: Duration = Duration::from_millis(500);
const CONFIRM: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActivityAction {
    Recording {
        started: Instant,
        confirm_until: Option<Instant>,
    },
    Agent,
    Remote,
    Voice,
    Media {
        player: String,
        paused: bool,
        previous: bool,
        next: bool,
    },
    Dnd,
    Awake,
}

fn row(key: &str, display: ActivityRow, action: ActivityAction) -> ListRow {
    ListRow {
        key: key.into(),
        text: format!(
            "{}   ·   {}    {}",
            display.title, display.detail, display.action
        ),
        data: RowData::Activity {
            display: Box::new(display),
            action,
        },
    }
}

impl ListRow {
    pub(super) fn cancel_recording_stop(&mut self) -> bool {
        let RowData::Activity {
            display,
            action: ActivityAction::Recording { confirm_until, .. },
        } = &mut self.data
        else {
            return false;
        };
        if confirm_until.take().is_none() {
            return false;
        }
        display.detail = "Recording in progress".into();
        display.action = "Stop…";
        self.text = format!(
            "{}   ·   {}    {}",
            display.title, display.detail, display.action
        );
        true
    }
}

impl SystemUiState {
    pub(crate) fn cancel_activity_confirmation(&mut self) -> bool {
        let Self::ListPanel {
            kind: ListKind::LiveActivities { .. },
            rows,
            selected,
            ..
        } = self
        else {
            return false;
        };
        rows.get_mut(*selected)
            .is_some_and(ListRow::cancel_recording_stop)
    }

    pub(crate) fn is_live_activities(&self) -> bool {
        matches!(
            self,
            Self::ListPanel {
                kind: ListKind::LiveActivities { .. },
                ..
            }
        )
    }

    pub(crate) fn activity_wakeup(&self, now: Instant) -> Option<Duration> {
        let (ListKind::LiveActivities { refresh }, _, _) = self.list_panel()? else {
            return None;
        };
        Some(refresh.saturating_duration_since(now))
    }

    pub(crate) fn activity_rows(&self) -> Vec<ActivityRow> {
        let Some((ListKind::LiveActivities { .. }, rows, _)) = self.list_panel() else {
            return Vec::new();
        };
        rows.iter()
            .filter_map(|r| match &r.data {
                RowData::Activity { display, .. } => Some(display.as_ref().clone()),
                _ => None,
            })
            .collect()
    }

    fn selected_activity(&self) -> Option<&ActivityAction> {
        let (ListKind::LiveActivities { .. }, rows, selected) = self.list_panel()? else {
            return None;
        };
        let RowData::Activity { action, .. } = &rows.get(selected)?.data else {
            return None;
        };
        Some(action)
    }

    pub(super) fn activity_hint(&self) -> &'static str {
        match self.selected_activity() {
            Some(ActivityAction::Media {
                previous: true,
                next: true,
                ..
            }) => "↑/↓  select    ←/→  change track    Enter  play/pause    Esc  close",
            Some(ActivityAction::Media { previous: true, .. }) => {
                "←  previous track    Enter  play/pause    Esc  close"
            }
            Some(ActivityAction::Media { next: true, .. }) => {
                "→  next track    Enter  play/pause    Esc  close"
            }
            Some(ActivityAction::Recording {
                confirm_until: Some(_),
                ..
            }) => "Enter  stop and save    Esc  cancel",
            None if self
                .list_panel()
                .is_some_and(|(_, rows, _)| !rows.is_empty()) =>
            {
                "↑/↓  choose an activity    Esc  close"
            }
            None => "Esc  close",
            _ => "↑/↓  select    Enter  activate    Esc  close",
        }
    }

    /// An external removal must not leave Enter aimed at a different
    /// activity. Retain the inert state until the user explicitly navigates.
    fn refresh_activities(&mut self, rows: Vec<ListRow>, now: Instant) -> bool {
        let Some((ListKind::LiveActivities { .. }, previous, selected)) = self.list_panel() else {
            return false;
        };
        let keep = previous.get(selected).is_some_and(|old| {
            rows.iter().any(|new| {
                if old.key != new.key {
                    return false;
                }
                match (&old.data, &new.data) {
                    (
                        RowData::Activity {
                            action: ActivityAction::Media { player: a, .. },
                            ..
                        },
                        RowData::Activity {
                            action: ActivityAction::Media { player: b, .. },
                            ..
                        },
                    ) => a == b,
                    _ => true,
                }
            })
        });
        let changed = self.set_activities(rows, now);
        if changed
            && !keep
            && let Self::ListPanel { selected, .. } = self
        {
            *selected = usize::MAX;
        }
        changed
    }

    fn set_activities(&mut self, rows: Vec<ListRow>, now: Instant) -> bool {
        let Some((kind @ ListKind::LiveActivities { .. }, old, _)) = self.list_panel() else {
            return false;
        };
        let changed = rows != old;
        if changed {
            self.set_rows(kind, rows);
        }
        if let Self::ListPanel { kind, .. } = self {
            *kind = ListKind::LiveActivities {
                refresh: now + REFRESH,
            };
        }
        changed
    }
}

impl Jwm {
    fn current_activities(&self, backend: &dyn Backend, now: Instant) -> Vec<ListRow> {
        let mut rows = Vec::new();
        let queue = self.live_activity_queue(backend);
        for activity in queue.items() {
            let kind = activity.kind;
            let mut display = ActivityRow {
                kind,
                tone: activity.tone,
                title: activity.label.clone(),
                detail: activity.detail.clone().unwrap_or_default(),
                action: "Open",
            };
            let (key, action) = match kind {
                Kind::Recording => {
                    let Some(started) = self.features.recording.activity_started else {
                        continue;
                    };
                    let confirm_until = match self.features.system_ui.selected_activity() {
                        Some(ActivityAction::Recording {
                            started: previous,
                            confirm_until: Some(until),
                        }) if started == *previous && *until > now => Some(*until),
                        _ => None,
                    };
                    display.title = "Screen recording".into();
                    if confirm_until.is_some() {
                        display.detail = "Stop this recording and save the file?".into();
                        display.action = "Stop and save";
                    } else {
                        display.detail = activity.detail.as_ref().map_or_else(
                            || "Recording in progress".into(),
                            |t| format!("Recording  ·  {t}"),
                        );
                        display.action = "Stop…";
                    }
                    (
                        "recording",
                        ActivityAction::Recording {
                            started,
                            confirm_until,
                        },
                    )
                }
                Kind::RemoteControl => {
                    display.title = "Remote sharing".into();
                    display.detail = activity.label.clone();
                    display.action = "Remote Control";
                    ("remote", ActivityAction::Remote)
                }
                Kind::AgentWaiting | Kind::AgentRunning => {
                    display.title = if kind == Kind::AgentWaiting {
                        "Agent needs input"
                    } else {
                        "Agent sessions"
                    }
                    .into();
                    display.detail = activity.label.trim_start_matches("Agent · ").to_owned();
                    if let Some(detail) = &activity.detail {
                        display.detail.push_str(&format!("  ·  {detail}"));
                    }
                    display.action = "View sessions";
                    ("agents", ActivityAction::Agent)
                }
                Kind::EvaVoice => {
                    display.title = "Eva is listening".into();
                    display.detail = "Microphone active".into();
                    display.action = "Cancel";
                    ("voice", ActivityAction::Voice)
                }
                Kind::MediaPlaying => {
                    if let Some(media) = self.media_activity() {
                        rows.push(media);
                    }
                    continue;
                }
                Kind::FocusMode => {
                    display.detail = "Non-urgent notifications are silenced".into();
                    display.action = "Turn off";
                    ("dnd", ActivityAction::Dnd)
                }
                Kind::KeepAwake => {
                    display.detail = "Automatic idle actions are on hold".into();
                    display.action = "Turn off";
                    ("awake", ActivityAction::Awake)
                }
            };
            rows.push(row(key, display, action));
        }
        rows
    }

    fn media_activity(&self) -> Option<ListRow> {
        let state = self.features.media.get()?;
        let paused = state.status == PlaybackStatus::Paused;
        let title = if state.title.trim().is_empty() {
            &state.player
        } else {
            &state.title
        };
        let status = if paused { "Paused" } else { "Now playing" };
        let artist = super::launcher_results::detail_line(&state.artist, 96);
        Some(row(
            "media",
            ActivityRow {
                kind: Kind::MediaPlaying,
                tone: Tone::Active,
                title: super::launcher_results::detail_line(title, 120),
                detail: if artist.is_empty() {
                    status.into()
                } else {
                    format!("{status}  ·  {artist}")
                },
                action: if paused { "Resume" } else { "Pause" },
            },
            ActivityAction::Media {
                player: state.player.clone(),
                paused,
                previous: state.can_go_previous,
                next: state.can_go_next,
            },
        ))
    }

    pub(crate) fn activity_panel(&self, backend: &dyn Backend) -> SystemUiState {
        let now = Instant::now();
        let kind = ListKind::LiveActivities {
            refresh: now + REFRESH,
        };
        let mut panel = SystemUiState::open_list(kind, "", "No live activities");
        panel.set_rows(kind, self.current_activities(backend, now));
        panel
    }

    pub(crate) fn tick_live_activities(&mut self, backend: &dyn Backend, now: Instant) {
        if self.features.system_ui.activity_wakeup(now) != Some(Duration::ZERO) {
            return;
        }
        let rows = self.current_activities(backend, now);
        if self.features.system_ui.refresh_activities(rows, now) {
            self.mark_system_ui_dirty();
        }
    }

    pub(crate) fn activate_activity(&mut self, backend: &mut dyn Backend, skip: i32) {
        let Some(action) = self.features.system_ui.selected_activity().cloned() else {
            return;
        };
        let now = Instant::now();
        let rows = self.current_activities(backend, now);
        // Do not dispatch an action that disappeared or changed while the
        // selected row was on screen, including a replacement MPRIS player.
        let changed = self.features.system_ui.refresh_activities(rows, now);
        if Some(&action) != self.features.system_ui.selected_activity() {
            self.sync_system_ui(backend);
            return;
        }
        let arg = &WMArgEnum::Int(0);
        let result = match action {
            ActivityAction::Media { next, previous, .. } => match skip {
                0 => self.media_play_pause(backend, arg),
                1 if next => self.media_next(backend, arg),
                -1 if previous => self.media_previous(backend, arg),
                _ => {
                    if changed {
                        self.sync_system_ui(backend);
                    }
                    return;
                }
            },
            _ if skip != 0 => {
                if changed {
                    self.sync_system_ui(backend);
                }
                return;
            }
            ActivityAction::Agent => {
                self.open_shell_hub_route(backend, ShellHubRoute::AgentSessions, false)
            }
            ActivityAction::Remote => {
                self.open_shell_hub_route(backend, ShellHubRoute::RemoteControl, false)
            }
            ActivityAction::Dnd => self.toggle_dnd(backend, arg),
            ActivityAction::Awake => self.toggle_idle_inhibit(backend, arg),
            ActivityAction::Voice => {
                self.eva_cancel("activity panel");
                Ok(())
            }
            ActivityAction::Recording {
                confirm_until: Some(_),
                ..
            } => self.stop_recording(backend),
            ActivityAction::Recording { .. } => {
                if let SystemUiState::ListPanel { rows, selected, .. } =
                    &mut self.features.system_ui
                    && let RowData::Activity {
                        action: ActivityAction::Recording { confirm_until, .. },
                        ..
                    } = &mut rows[*selected].data
                {
                    *confirm_until = Some(now + CONFIRM);
                }
                Ok(())
            }
        };
        if let Err(error) = result {
            log::warn!("live activity action failed: {error}");
        }
        if self.features.system_ui.is_live_activities() {
            let rows = self.current_activities(backend, now);
            self.features.system_ui.set_activities(rows, now);
            self.sync_system_ui(backend);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwm::features::media::MediaState;
    use crate::jwm::monitor::test_support::{DisplaySpyBackend, output};

    fn fixture() -> (Jwm, DisplaySpyBackend) {
        let mut backend = DisplaySpyBackend::new(vec![output(1, 0, 0, 1280, 800)]);
        let jwm = Jwm::new_with_runtime_backend(&mut backend, "test").unwrap();
        (jwm, backend)
    }

    #[test]
    fn focus_modes_have_independent_rows_and_disabling_one_keeps_the_other() {
        let (mut jwm, mut backend) = fixture();
        jwm.do_not_disturb = true;
        jwm.idle_inhibited = true;
        jwm.features.system_ui = jwm.activity_panel(&backend);
        assert_eq!(jwm.features.system_ui.activity_rows().len(), 2);
        assert_eq!(
            jwm.features.system_ui.selected_activity(),
            Some(&ActivityAction::Dnd)
        );
        jwm.activate_activity(&mut backend, 0);
        assert!(!jwm.do_not_disturb);
        assert!(jwm.idle_inhibited);
        assert_eq!(
            jwm.features.system_ui.selected_activity(),
            Some(&ActivityAction::Awake)
        );
    }

    #[test]
    fn paused_player_remains_resumable_and_replacement_cannot_inherit_activation() {
        let (mut jwm, mut backend) = fixture();
        let mut media = MediaState {
            player: "first".into(),
            title: "A track".into(),
            status: PlaybackStatus::Playing,
            can_go_next: true,
            ..Default::default()
        };
        jwm.features.media.update(Some(media.clone()));
        jwm.features.system_ui = jwm.activity_panel(&backend);
        assert_eq!(jwm.features.system_ui.activity_rows()[0].action, "Pause");
        media.status = PlaybackStatus::Paused;
        jwm.features.media.update(Some(media.clone()));
        let rows = jwm.current_activities(&backend, Instant::now());
        jwm.features.system_ui.set_activities(rows, Instant::now());
        assert_eq!(jwm.features.system_ui.activity_rows()[0].action, "Resume");
        media.player = "replacement".into();
        jwm.features.media.update(Some(media));
        jwm.activate_activity(&mut backend, 0);
        assert!(jwm.features.system_ui.selected_activity().is_none());
        jwm.features.system_ui.move_selection(1);
        assert!(matches!(jwm.features.system_ui.selected_activity(),
            Some(ActivityAction::Media {player, paused:true, ..}) if player == "replacement"));
        assert_eq!(
            jwm.features.media.get().unwrap().status,
            PlaybackStatus::Paused
        );
    }

    #[test]
    fn expired_activity_cannot_retarget_enter_to_its_neighbour() {
        let (mut jwm, mut backend) = fixture();
        jwm.do_not_disturb = true;
        jwm.idle_inhibited = true;
        jwm.features.system_ui = jwm.activity_panel(&backend);
        jwm.do_not_disturb = false;
        jwm.tick_live_activities(&backend, Instant::now() + REFRESH);
        assert_eq!(jwm.features.system_ui.overlay_parts().selected, None);
        jwm.activate_activity(&mut backend, 0);
        assert!(jwm.idle_inhibited);
        jwm.features.system_ui.move_selection(1);
        jwm.activate_activity(&mut backend, 0);
        assert!(!jwm.idle_inhibited);
    }

    #[test]
    fn leaving_a_recording_confirmation_disarms_it_even_before_the_next_refresh() {
        let (mut jwm, mut backend) = fixture();
        jwm.do_not_disturb = true;
        jwm.features.recording.start("test.mp4".into());
        jwm.features.system_ui = jwm.activity_panel(&backend);
        jwm.activate_activity(&mut backend, 0);
        jwm.features.system_ui.move_selection(1);
        jwm.features.system_ui.move_selection(-1);
        assert_eq!(jwm.features.system_ui.activity_rows()[0].action, "Stop…");
        jwm.activate_activity(&mut backend, 0);
        assert!(jwm.features.recording.active);
        assert!(jwm.features.system_ui.cancel_activity_confirmation());
        assert!(!jwm.features.system_ui.cancel_activity_confirmation());
    }

    #[test]
    fn refresh_keeps_selected_identity_when_a_higher_priority_row_arrives() {
        let (mut jwm, backend) = fixture();
        jwm.do_not_disturb = true;
        jwm.features.system_ui = jwm.activity_panel(&backend);
        jwm.features
            .recording
            .start("/tmp/unused-activity-test.mp4".into());
        let rows = jwm.current_activities(&backend, Instant::now());
        jwm.features.system_ui.set_activities(rows, Instant::now());
        assert_eq!(
            jwm.features.system_ui.selected_activity(),
            Some(&ActivityAction::Dnd)
        );
        assert_eq!(
            jwm.features.system_ui.activity_rows()[0].kind,
            Kind::Recording
        );
    }

    #[test]
    fn recording_first_activation_confirms_and_a_new_recording_retires_confirmation() {
        let (mut jwm, mut backend) = fixture();
        jwm.features
            .recording
            .start("/tmp/unused-activity-test.mp4".into());
        jwm.features.system_ui = jwm.activity_panel(&backend);
        jwm.activate_activity(&mut backend, 0);
        assert!(jwm.features.recording.active);
        assert!(matches!(
            jwm.features.system_ui.selected_activity(),
            Some(ActivityAction::Recording {
                confirm_until: Some(_),
                ..
            })
        ));
        assert_eq!(
            jwm.features.system_ui.activity_rows()[0].action,
            "Stop and save"
        );
        let old = jwm.features.recording.activity_started.unwrap();
        jwm.features.recording.activity_started = Some(old + Duration::from_secs(1));
        jwm.activate_activity(&mut backend, 0);
        assert!(jwm.features.recording.active);
        assert!(matches!(
            jwm.features.system_ui.selected_activity(),
            Some(ActivityAction::Recording {
                confirm_until: None,
                ..
            })
        ));
        let mon = jwm.state.sel_mon.unwrap();
        let number = jwm.state.monitors[mon].num;
        jwm.features.monitor_lock.lock(number, (0, 0, 1280, 800));
        assert!(jwm.current_activities(&backend, Instant::now()).is_empty());
    }
}
