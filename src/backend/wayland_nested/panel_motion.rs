//! Presentation motion for nested system panels. A close retains geometry
//! and material flags only. Client pixels, text and input targets belong to
//! the active sheet and are retired by its renderer.
use crate::backend::{
    api::{SystemUiOverlay, SystemUiPicker},
    compositor_common::{
        dynamic_island::{IslandDismiss, IslandMotion, open_envelope},
        system_ui_panel::{self as panel, Rect},
    },
};
use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    time::{Duration, Instant},
};

const ENVELOPE_WIDTH: f32 = 320.;
const ENVELOPE_HEIGHT: f32 = 160.;
const ENTER_DISTANCE: f32 = 12.;
const ENTER_BUDGET: Duration = Duration::from_millis(200);
const SWITCH_BUDGET: Duration = Duration::from_millis(150);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Identity {
    Search,
    Prompt(&'static str),
    Switcher,
    Clipboard,
    ControlCenter,
    Layouts,
    Workspaces,
    Lock,
    Card(u64),
}

impl Identity {
    fn of(overlay: &SystemUiOverlay) -> Self {
        if overlay.locked {
            return Self::Lock;
        }
        if overlay.filmstrip.is_some() {
            return Self::Layouts;
        }
        if overlay.tags_grid.is_some() {
            return Self::Workspaces;
        }
        if overlay.control_center {
            return Self::ControlCenter;
        }
        // The WM preserves this static prompt while the launcher changes
        // providers, shows a calculation or has no matching rows. The picker
        // flag is only present when its numbered result actions are available.
        if let Some(prompt) = overlay.query_prompt {
            return Self::Prompt(prompt);
        }
        match overlay.picker {
            Some(SystemUiPicker::Launcher | SystemUiPicker::Calculator) => return Self::Search,
            Some(SystemUiPicker::Switcher) => return Self::Switcher,
            Some(SystemUiPicker::Clipboard) => return Self::Clipboard,
            None => {}
        }
        // Cards without a writable query use their title family. Count and
        // status suffixes do not change that family. Stream the normalized
        // letters into a key so static frames allocate no title copies.
        let mut title = DefaultHasher::new();
        let mut word = false;
        let mut gap = false;
        for ch in overlay.title.split('·').next().unwrap_or_default().chars() {
            if ch.is_alphabetic() {
                if gap && word {
                    ' '.hash(&mut title);
                }
                for lower in ch.to_lowercase() {
                    lower.hash(&mut title);
                }
                word = true;
                gap = false;
            } else if ch.is_whitespace() {
                gap = true;
            }
        }
        Self::Card(title.finish())
    }
}

struct Dismissal {
    envelope: IslandDismiss,
    card: Rect,
    viewport: Rect,
    opacity: f32,
}

#[derive(Default)]
pub(super) struct Motion {
    identity: Option<Identity>,
    entrance: IslandMotion,
    dismissal: Option<Dismissal>,
    may_dismiss: bool,
    switching: bool,
    last_alpha: f32,
    started_at: Option<Instant>,
}

pub(super) struct MotionFrame {
    pub(super) alpha: f32,
    /// Physical translation. The renderer applies the same offset to its
    /// committed hit space and live preview placement.
    pub(super) offset_y: f32,
    /// Geometry, shell opacity and scrim opacity. No content is retained.
    pub(super) dismiss: Option<(Rect, f32, f32)>,
    pub(super) animating: bool,
}

impl Motion {
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(super) fn dismiss(
        &mut self,
        now: Instant,
        motion_enabled: bool,
        card: Rect,
        viewport: Rect,
        solid: bool,
    ) -> MotionFrame {
        if self.identity.take().is_some() {
            self.dismissal = if self.may_dismiss && valid_rect(card) && valid_rect(viewport) {
                IslandDismiss::begin(now, viewport, None, card[2], card[3], solid, motion_enabled)
                    .map(|envelope| Dismissal {
                        envelope,
                        card,
                        viewport,
                        opacity: self.last_alpha,
                    })
            } else {
                None
            };
            self.entrance.close();
            self.started_at = None;
            self.may_dismiss = false;
        }
        let dismiss = self.dismissal.as_ref().and_then(|dismissal| {
            let frame = dismissal.envelope.sample(now, motion_enabled)?;
            let [x, y, w, _] = dismissal.card;
            let rect = [x + (w - frame.width) * 0.5, y, frame.width, frame.height];
            let rect = panel::clip_rect(rect, dismissal.viewport)?;
            Some((
                rect,
                frame.alpha * dismissal.opacity,
                frame.scrim_alpha * dismissal.opacity,
            ))
        });
        if dismiss.is_none() {
            self.dismissal = None;
        }
        MotionFrame {
            alpha: 0.,
            offset_y: 0.,
            animating: dismiss.is_some(),
            dismiss,
        }
    }

    // A cold shader compile, icon decode or text layout can take longer
    // than the entrance itself. Seed the spring at the start of the frame
    // and sample at submission time so a delayed first frame stays readable.
    pub(super) fn show(
        &mut self,
        frame_start: Instant,
        now: Instant,
        overlay: &SystemUiOverlay,
        motion_enabled: bool,
    ) -> MotionFrame {
        let identity = Identity::of(overlay);
        if self.identity.as_ref() != Some(&identity) {
            self.switching = self.identity.is_some();
            self.identity = Some(identity);
            self.started_at = Some(frame_start);
            self.entrance.close();
            self.entrance.advance_with_motion(
                frame_start,
                ENVELOPE_WIDTH,
                ENVELOPE_HEIGHT,
                motion_enabled && !overlay.locked,
            );
        }
        self.dismissal = None;
        self.may_dismiss = !overlay.locked;
        let budget = if self.switching {
            SWITCH_BUDGET
        } else {
            ENTER_BUDGET
        };
        // A busy software renderer may present only a few frames. Finish by
        // wall time so clamped spring steps cannot leave text faint for seconds.
        let within_budget = self
            .started_at
            .is_some_and(|started| now.saturating_duration_since(started) < budget);
        let animate = motion_enabled && !overlay.locked && within_budget;
        let (width, _) =
            self.entrance
                .advance_with_motion(now, ENVELOPE_WIDTH, ENVELOPE_HEIGHT, animate);
        let animating = self.entrance.animating(ENVELOPE_WIDTH, ENVELOPE_HEIGHT);
        let progress = if animating {
            open_envelope(width, ENVELOPE_WIDTH)
        } else {
            1.
        };
        // A handover keeps the incoming panel readable from its first frame.
        // There is no outgoing content beneath it and no second input owner.
        let progress = if self.switching {
            0.72 + 0.28 * progress
        } else {
            0.55 + 0.45 * progress
        };
        self.last_alpha = progress;
        MotionFrame {
            alpha: progress,
            // Grid and filmstrip policy hit tests use their shared absolute
            // geometry directly. Fade those surfaces without translation.
            offset_y: if overlay.filmstrip.is_some() || overlay.tags_grid.is_some() {
                0.
            } else {
                -ENTER_DISTANCE * (1. - progress)
            },
            dismiss: None,
            animating,
        }
    }
}

fn valid_rect(rect: Rect) -> bool {
    rect.iter().all(|v| v.is_finite())
        && rect[2] > 0.
        && rect[3] > 0.
        && (rect[0] + rect[2]).is_finite()
        && (rect[1] + rect[3]).is_finite()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::api::SystemUiControlRail;
    use std::time::Duration;

    const CARD: Rect = [100., 42., 600., 400.];
    const VIEWPORT: Rect = [0., 0., 800., 600.];

    fn show(motion: &mut Motion, now: Instant, overlay: &SystemUiOverlay) -> MotionFrame {
        motion.show(now, now, overlay, true)
    }

    fn settled(motion: &mut Motion, now: Instant, overlay: &SystemUiOverlay) {
        show(motion, now, overlay);
        // The shared spring deliberately clamps a stalled frame. Advance
        // normal display ticks before checking that the timeline is idle.
        for tick in 1..=125 {
            show(motion, now + Duration::from_millis(tick * 16), overlay);
        }
        let frame = show(motion, now + Duration::from_secs(2), overlay);
        assert_eq!(frame.alpha, 1.);
        assert_eq!(frame.offset_y, 0.);
        assert!(!frame.animating);
    }

    #[test]
    fn nested_panel_motion_content_updates_keep_settled_input_position() {
        let now = Instant::now();
        let mut overlay = SystemUiOverlay {
            title: "Applications".into(),
            picker: Some(SystemUiPicker::Launcher),
            query: Some(String::new()),
            ..Default::default()
        };
        let mut motion = Motion::default();
        settled(&mut motion, now, &overlay);
        overlay.title = "Calculator".into();
        overlay.picker = Some(SystemUiPicker::Calculator);
        overlay.query = Some("24 * 25".into());
        overlay.selected = Some(1);
        overlay.scroll_drag_t = Some(0.75);
        overlay.preview_focus = Some(crate::backend::api::PreviewAction::Keep);
        overlay.volume_rail = Some(SystemUiControlRail {
            row: 0,
            span: [20., 200.],
            percent: 63,
            pressed: true,
        });
        let frame = show(&mut motion, now + Duration::from_secs(3), &overlay);
        assert_eq!(frame.alpha, 1.);
        assert_eq!(frame.offset_y, 0.);
        assert!(!frame.animating);
    }

    #[test]
    fn nested_panel_motion_wall_time_finishes_a_stalled_entrance_and_switch() {
        let now = Instant::now();
        let overlay = SystemUiOverlay::default();
        let mut motion = Motion::default();
        let first = show(&mut motion, now, &overlay);
        assert!(first.alpha >= 0.55 && first.alpha < 1. && first.animating);
        let after_stall = show(&mut motion, now + Duration::from_millis(500), &overlay);
        assert_eq!(
            (
                after_stall.alpha,
                after_stall.offset_y,
                after_stall.animating
            ),
            (1., 0., false)
        );
        let hub = SystemUiOverlay {
            control_center: true,
            ..Default::default()
        };
        let switch = now + Duration::from_secs(1);
        assert!(show(&mut motion, switch, &hub).animating);
        let finished = show(&mut motion, switch + SWITCH_BUDGET, &hub);
        assert_eq!(
            (finished.alpha, finished.offset_y, finished.animating),
            (1., 0., false)
        );
        let later = show(&mut motion, switch + Duration::from_secs(2), &hub);
        assert!(!later.animating);
    }

    #[test]
    fn slow_first_paint_consumes_the_motion_budget_before_the_first_submit() {
        let mut motion = Motion::default();
        let start = Instant::now();
        let overlay = SystemUiOverlay::default();
        let first = motion.show(start, start + Duration::from_millis(240), &overlay, true);
        assert_eq!(
            (first.alpha, first.offset_y, first.animating),
            (1., 0., false)
        );
        let next = SystemUiOverlay {
            control_center: true,
            ..Default::default()
        };
        let start = start + Duration::from_secs(1);
        let switch = motion.show(start, start + SWITCH_BUDGET, &next, true);
        assert_eq!(
            (switch.alpha, switch.offset_y, switch.animating),
            (1., 0., false)
        );
    }

    #[test]
    fn nested_panel_motion_empty_query_results_and_provider_changes_keep_identity() {
        let now = Instant::now();
        let prompt = "Search apps, windows and settings";
        let mut overlay = SystemUiOverlay {
            title: "Applications".into(),
            query_prompt: Some(prompt),
            picker: Some(SystemUiPicker::Launcher),
            items: vec!["A matching application".into()],
            ..Default::default()
        };
        let mut motion = Motion::default();
        settled(&mut motion, now, &overlay);
        for (picker, title, query) in [
            (None, "Applications", "unmatched-application"),
            (Some(SystemUiPicker::Calculator), "Calculator", "24*25"),
            (Some(SystemUiPicker::Launcher), "Windows", "windows: report"),
            (None, "Commands", "> a-command"),
        ] {
            overlay.picker = picker;
            overlay.title = title.into();
            overlay.query = Some(query.into());
            overlay.items.clear();
            let frame = show(&mut motion, now + Duration::from_secs(3), &overlay);
            assert_eq!(
                (frame.alpha, frame.offset_y, frame.animating),
                (1., 0., false)
            );
        }
        overlay.query_prompt = Some("Find themes, density, fonts or motion");
        assert!(show(&mut motion, now + Duration::from_secs(3), &overlay).animating);
    }

    #[test]
    fn nested_panel_motion_switches_once_and_ignores_notification_counts() {
        let now = Instant::now();
        let hub = SystemUiOverlay {
            title: "Control Center".into(),
            control_center: true,
            ..Default::default()
        };
        let mut motion = Motion::default();
        settled(&mut motion, now, &hub);
        let appearance = SystemUiOverlay {
            title: "APPEARANCE".into(),
            ..Default::default()
        };
        let at = now + Duration::from_secs(3);
        let frame = show(&mut motion, at, &appearance);
        assert!(frame.alpha >= 0.72 && frame.alpha < 1.);
        assert!(frame.animating);
        let mut notifications = SystemUiOverlay {
            title: "Notifications · 3".into(),
            ..Default::default()
        };
        settled(&mut motion, at, &notifications);
        notifications.title = "Notifications · 2".into();
        notifications.items = vec!["Different notification".into()];
        let frame = show(&mut motion, at + Duration::from_secs(3), &notifications);
        assert_eq!(frame.alpha, 1.);
        assert!(!frame.animating);
    }

    #[test]
    fn nested_panel_motion_dismissal_retains_only_bounded_shell_geometry() {
        let now = Instant::now();
        let overlay = SystemUiOverlay {
            title: "Private client title".into(),
            query: Some("Private query".into()),
            items: vec!["Private application content".into()],
            ..Default::default()
        };
        let mut motion = Motion::default();
        settled(&mut motion, now, &overlay);
        let at = now + Duration::from_secs(3);
        let start = motion.dismiss(at, true, CARD, VIEWPORT, false);
        assert_eq!(start.alpha, 0.);
        assert_eq!(start.dismiss.unwrap().0, CARD);
        assert!(motion.identity.is_none());
        assert!(start.animating);
        let middle = motion.dismiss(at + Duration::from_millis(60), true, CARD, VIEWPORT, false);
        let (rect, alpha, scrim) = middle.dismiss.unwrap();
        assert!(rect[2] < CARD[2] && rect[3] < CARD[3]);
        assert!(alpha > 0. && alpha < 1. && scrim == alpha);
        assert!(rect[0] >= VIEWPORT[0] && rect[1] >= VIEWPORT[1]);
        let end = motion.dismiss(at + Duration::from_secs(1), true, CARD, VIEWPORT, false);
        assert!(end.dismiss.is_none());
        assert!(!end.animating);
    }

    #[test]
    fn nested_panel_motion_lock_and_reduced_motion_clear_outgoing_content() {
        let now = Instant::now();
        let overlay = SystemUiOverlay::default();
        let mut motion = Motion::default();
        show(&mut motion, now, &overlay);
        let frame = motion.show(now, now, &overlay, false);
        assert_eq!(
            (frame.alpha, frame.offset_y, frame.animating),
            (1., 0., false)
        );
        let close = motion.dismiss(now, false, CARD, VIEWPORT, false);
        assert!(close.dismiss.is_none() && !close.animating);
        let lock = SystemUiOverlay {
            locked: true,
            ..overlay
        };
        let frame = show(&mut motion, now, &lock);
        assert_eq!(
            (frame.alpha, frame.offset_y, frame.animating),
            (1., 0., false)
        );
        let close = motion.dismiss(now, true, CARD, VIEWPORT, false);
        assert!(close.dismiss.is_none() && !close.animating);
        show(&mut motion, now, &SystemUiOverlay::default());
        motion.clear();
        assert!(
            motion
                .dismiss(now, true, CARD, VIEWPORT, false)
                .dismiss
                .is_none()
        );
    }

    #[test]
    fn nested_panel_motion_close_during_entrance_keeps_visible_opacity_and_position() {
        let now = Instant::now();
        let overlay = SystemUiOverlay::default();
        let mut motion = Motion::default();
        let open = show(&mut motion, now, &overlay);
        let mut displayed = CARD;
        displayed[1] += open.offset_y;
        let close = motion.dismiss(now, true, displayed, VIEWPORT, false);
        let (rect, alpha, scrim) = close.dismiss.unwrap();
        assert_eq!(rect, displayed);
        assert_eq!(alpha, open.alpha);
        assert_eq!(scrim, open.alpha);
    }

    #[test]
    fn nested_panel_motion_absolute_grid_targets_stay_in_place() {
        let now = Instant::now();
        for overlay in [
            SystemUiOverlay {
                filmstrip: Some(Default::default()),
                ..Default::default()
            },
            SystemUiOverlay {
                tags_grid: Some(Default::default()),
                ..Default::default()
            },
        ] {
            let mut motion = Motion::default();
            let frame = show(&mut motion, now, &overlay);
            assert!(frame.animating && frame.alpha < 1.);
            assert_eq!(frame.offset_y, 0.);
        }
    }

    #[test]
    fn nested_panel_motion_reopen_retires_old_shell_and_rejects_invalid_geometry() {
        let now = Instant::now();
        let overlay = SystemUiOverlay::default();
        let mut motion = Motion::default();
        settled(&mut motion, now, &overlay);
        let at = now + Duration::from_secs(3);
        assert!(
            motion
                .dismiss(at, true, CARD, VIEWPORT, false)
                .dismiss
                .is_some()
        );
        assert!(show(&mut motion, at, &overlay).dismiss.is_none());
        let invalid = [f32::NAN, 0., 600., 400.];
        assert!(
            motion
                .dismiss(at, true, invalid, VIEWPORT, false)
                .dismiss
                .is_none()
        );
    }
}
