//! One physical pointer timeline for both panel hosts. The animation
//! follows continuous coordinates. Only a dwell on a real task sends IPC.
use super::{Action, Hit};
use std::time::{Duration, Instant};
use xbar_core::{
    BarPlacement, DockItemGeometry,
    components::{DockMotion, DockTaskPage},
    shell_palette::SemanticTokens,
};

const FRAME: Duration = Duration::from_millis(16);
pub(super) const DWELL: Duration = Duration::from_millis(240);
const RENEW: Duration = Duration::from_millis(700);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Task {
    id: u64,
    incarnation: u64,
    geometry: DockItemGeometry,
}

impl Task {
    fn action(self, visible: bool) -> Action {
        Action::PreviewTask {
            id: self.id,
            incarnation: self.incarnation,
            geometry: self.geometry,
            visible,
        }
    }
}

#[derive(Default)]
pub(crate) struct DockHover {
    pub(crate) motion: DockMotion,
    // Session, window ID and incarnation all participate in task identity.
    pub(crate) page: DockTaskPage<(u64, u64, u64)>,
    pointer: Option<(f64, f64)>,
    frame: Option<Instant>,
    pending: Option<(Task, Instant)>,
    displayed: Option<Task>,
}

impl DockHover {
    pub(crate) fn pointer(&mut self, position: Option<(f64, f64)>, now: Instant) {
        if self.pointer != position {
            self.pointer = position;
            self.frame.get_or_insert(now);
        }
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.frame
            .into_iter()
            .chain(self.pending.map(|(_, at)| at))
            .min()
    }

    pub(crate) fn reset(&mut self) -> Option<Action> {
        let old = self.displayed;
        // Browsing resets previews and hover motion, not the task page.
        *self = Self {
            page: self.page,
            ..Self::default()
        };
        old.map(|task| task.action(false))
    }

    pub(crate) fn advance(
        &mut self,
        now: Instant,
        tokens: Option<SemanticTokens>,
        placement: BarPlacement,
        hits: &[Hit],
        managed: bool,
    ) -> (bool, Option<Action>) {
        let mut axis = None;
        let mut task = None;
        if let Some((x, y)) = self.pointer {
            let density = tokens.map_or(1., |tokens| tokens.density.clamp(0.8, 1.25));
            for hit in hits {
                if !hit.enabled
                    || !matches!(
                        hit.action,
                        Action::FocusWindow { .. }
                            | Action::Model(xbar_core::UserAction::RestoreWindow { .. })
                    )
                {
                    continue;
                }
                let [left, top, w, h] = hit.rect;
                // Bridge half a slot gap on either side. It stays non-clickable.
                let margin = 6. * f64::from(density);
                if x >= left - margin && x < left + w + margin && y >= top && y < top + h {
                    axis = Some(x as f32 / density);
                }
                if managed
                    && hit.contains(x, y)
                    && let Action::FocusWindow { id, incarnation } = hit.action
                    && incarnation != 0
                {
                    task = Some(Task {
                        id,
                        incarnation,
                        geometry: DockItemGeometry::new(
                            placement.x.saturating_add(left.round() as i32),
                            placement.y.saturating_add(top.round() as i32),
                            w.round().max(1.) as u32,
                            h.round().max(1.) as u32,
                        ),
                    });
                }
            }
        }
        let motion = tokens.is_none_or(|tokens| tokens.motion_ms > 0);
        let mut changed = false;
        if self.frame.is_none_or(|at| now >= at) || !motion {
            changed = self.motion.update(axis, motion, now);
            self.frame = self.motion.animating().then_some(now + FRAME);
        }

        if task != self.pending.map(|(current, _)| current) {
            self.pending = task.map(|target| (target, now + DWELL));
            return (changed, self.displayed.take().map(|old| old.action(false)));
        }
        if let Some((target, at)) = &mut self.pending
            && now >= *at
        {
            self.displayed = Some(*target);
            *at = now + RENEW;
            return (changed, Some(target.action(true)));
        }
        (changed, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn task(id: u64, left: f64) -> Hit {
        Hit {
            rect: [left, 10., 142., 42.],
            action: Action::FocusWindow {
                id,
                incarnation: id + 10,
            },
            slider: None,
            enabled: true,
            slider_value: None,
        }
    }

    #[test]
    fn motion_inside_a_task_preserves_dwell_and_the_fixed_anchor() {
        let mut hover = DockHover::default();
        let hits = [task(1, 10.), task(2, 164.)];
        let placement = BarPlacement {
            x: -1210,
            y: 700,
            width: 1024,
            height: 76,
        };
        let t = Instant::now();
        let step = |hover: &mut DockHover, millis, x| {
            let now = t + Duration::from_millis(millis);
            hover.pointer(Some((x, 25.)), now);
            hover.advance(now, None, placement, &hits, true).1
        };
        assert_eq!(step(&mut hover, 0, 11.), None);
        assert_eq!(step(&mut hover, 230, 81.), None);
        assert!(matches!(
            step(&mut hover, 240, 120.),
            Some(Action::PreviewTask {
                id: 1,
                geometry: DockItemGeometry {
                    x: -1200,
                    y: 710,
                    width: 142,
                    height: 42
                },
                visible: true,
                ..
            })
        ));
        assert!(matches!(
            step(&mut hover, 940, 95.),
            Some(Action::PreviewTask {
                id: 1,
                visible: true,
                ..
            })
        ));
        assert!(matches!(
            step(&mut hover, 960, 158.),
            Some(Action::PreviewTask {
                id: 1,
                visible: false,
                ..
            })
        ));
        assert!(step(&mut hover, 1500, 158.).is_none());
        assert!(step(&mut hover, 1550, 201.).is_none());
        assert!(matches!(
            step(&mut hover, 1800, 201.),
            Some(Action::PreviewTask {
                id: 2,
                visible: true,
                ..
            })
        ));
        assert!(matches!(
            hover.reset(),
            Some(Action::PreviewTask {
                id: 2,
                visible: false,
                ..
            })
        ));
        assert!(hover.deadline().is_none());
    }

    #[test]
    fn reduced_motion_shows_a_preview_without_animation_or_frame_polling() {
        let mut hover = DockHover::default();
        let hits = [task(1, 10.)];
        let p = BarPlacement {
            x: 0,
            y: 0,
            width: 800,
            height: 76,
        };
        let mut tokens = xbar_core::shell_palette::ShellPalette::for_dark(true).tokens();
        tokens.motion_ms = 0;
        let t = Instant::now();
        hover.pointer(Some((60., 20.)), t);
        assert_eq!(
            hover.advance(t, Some(tokens), p, &hits, true),
            (false, None)
        );
        assert_eq!(hover.deadline(), Some(t + DWELL));
        let (changed, action) = hover.advance(t + DWELL, Some(tokens), p, &hits, true);
        assert!(!changed && action.is_some());
        assert_eq!(hover.motion.scale_for_item(60.), 1.);
        hover.pointer(None, t + DWELL);
        assert!(
            hover
                .advance(t + DWELL, Some(tokens), p, &hits, true)
                .1
                .is_some()
        );
        assert_eq!(hover.deadline(), None);
    }
}
