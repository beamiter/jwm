//! Window placement feedback for the two nested hosts. The desktop scene
//! owns input and client callbacks. These layers carry no hit targets.
use super::{Builder, Canvas, Image, Rect, panel};
use crate::{
    backend::{
        api::{CompositorRect, SnapHint},
        compositor_common::{snap_preview, window_animation::RectSpring},
    },
    config::CONFIG,
};
use std::time::Instant;

struct Outline {
    color: Rect,
    radius: f32,
    size: [f32; 2],
    image: Image,
}

struct Placement {
    target: Rect,
    spring: RectSpring,
    last: Instant,
    entered: Instant,
    animating: bool,
}

impl Placement {
    fn new(target: Rect, now: Instant) -> Self {
        Self {
            target,
            spring: RectSpring::at(target),
            last: now,
            entered: now,
            animating: true,
        }
    }

    fn retarget(&mut self, target: Rect, now: Instant) {
        if self.target == target {
            return;
        }
        // Retain the in-flight velocity but discard time spent at rest.
        if !self.animating {
            self.last = now;
        }
        self.target = target;
        self.animating = true;
    }

    fn frame(&mut self, now: Instant, motion: bool, duration_ms: u64) -> (Rect, f32) {
        let dt = now.saturating_duration_since(self.last).as_secs_f32();
        self.last = now;
        let rect = self.spring.advance(self.target, dt, motion);
        let opacity = if motion && duration_ms > 0 {
            (now.saturating_duration_since(self.entered).as_secs_f32() * 1000. / duration_ms as f32)
                .min(1.)
        } else {
            1.
        };
        self.animating = opacity < 1. || self.spring.is_animating(self.target);
        (rect, opacity)
    }
}

#[derive(Default)]
pub(crate) struct Snap {
    placement: Option<Placement>,
    outline: Option<Outline>,
    hint: snap_preview::Overlay<Image>,
}

impl Snap {
    pub(crate) fn clear(&mut self) -> bool {
        let changed = self.placement.is_some();
        *self = Self::default();
        changed
    }

    pub(crate) fn animating(&self) -> bool {
        self.placement.as_ref().is_some_and(|p| p.animating)
    }

    pub(crate) fn set(&mut self, target: Option<(f32, f32, f32, f32)>) -> bool {
        let Some((x, y, w, h)) = target else {
            return self.clear();
        };
        if CompositorRect::new(x, y, w, h).normalized().is_none()
            || !CONFIG.load().behavior().snap_preview
        {
            return self.clear();
        }
        // Geometry is also used for layout outlines. Only a subsequent
        // matching floating placement can opt into a dimension badge.
        self.hint.clear();
        let now = Instant::now();
        let rect = [x, y, w, h];
        if let Some(placement) = &mut self.placement {
            placement.retarget(rect, now);
        } else {
            self.placement = Some(Placement::new(rect, now));
        }
        true
    }

    pub(crate) fn hint(&mut self, hint: Option<SnapHint>) -> bool {
        let target = self.placement.as_ref().map(|p| p.target);
        self.hint.set(hint.filter(|h| {
            let r = h.target;
            target == Some([r.x, r.y, r.width, r.height])
        }))
    }

    pub(in super::super) fn append(&mut self, b: &mut Builder<'_>, size: (i32, i32)) {
        let Some(placement) = &mut self.placement else {
            return;
        };
        let config = CONFIG.load();
        let settings = config.behavior();
        let color = settings.snap_preview_color;
        if !settings.snap_preview || color[3] <= 0. {
            self.clear();
            return;
        }
        let (rect, alpha) = placement.frame(
            Instant::now(),
            config.motion_enabled(),
            settings.snap_animation_duration_ms,
        );
        let viewport = [0., 0., size.0 as f32, size.1 as f32];
        let Some(target) = panel::clip_rect(placement.target, viewport) else {
            return;
        };
        let Some(frame) = panel::clip_rect(rect, viewport) else {
            return;
        };
        let [_, _, w, h] = target;
        let radius = settings.corner_radius.clamp(0., 64.);
        // Upload the target once, including when the pointer moves within
        // a single zone. The shared spring only changes destination geometry.
        if self
            .outline
            .as_ref()
            .is_none_or(|o| o.size != [w, h] || o.color != color || o.radius != radius)
        {
            let local = [0., 0., w, h];
            let labels = Default::default();
            let Some(mut canvas) = Canvas::new(local, 1., &labels) else {
                return;
            };
            for control in snap_preview::controls(local, color, 1., radius) {
                canvas.control(control);
            }
            self.outline = Some(Outline {
                color,
                radius,
                size: [w, h],
                image: Image::new(&canvas.pixels),
            });
        }
        self.hint.refresh_badge(
            color,
            |data, w, h| Image::from_rgba((data.to_vec(), w, h)),
            drop,
        );
        if let Some((image, bounds)) = self.hint.badge_ref(frame) {
            image.draw(b, bounds, alpha);
        }
        if let Some(outline) = &self.outline {
            outline.image.draw(b, frame, alpha);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn stationary_repeats_do_not_replay_entry_and_retarget_respects_reduced_motion() {
        let start = Instant::now();
        let left = [0., 24., 401., 620.];
        let middle = [401., 24., 400., 620.];
        let mut p = Placement::new(left, start);
        let later = start + Duration::from_millis(350);
        assert_eq!(p.frame(later, true, 200), (left, 1.));
        assert!(!p.animating);
        p.retarget(left, later);
        assert!(!p.animating);
        let now = later + Duration::from_secs(5);
        p.retarget(middle, now);
        let frame = p.frame(now + Duration::from_millis(16), true, 200);
        assert!(frame.0[0] > 0. && frame.0[0] < middle[0]);
        assert_eq!(frame.1, 1.);
        assert_eq!(
            p.frame(now + Duration::from_millis(32), false, 200),
            (middle, 1.)
        );
        assert!(!p.animating);
    }

    #[test]
    fn stale_badges_and_invalid_targets_do_not_survive_a_drag() {
        let mut snap = Snap::default();
        let target = CompositorRect::new(0., 20., 300., 600.);
        let hint = SnapHint {
            target,
            work_area: CompositorRect::new(0., 20., 900., 600.),
        };
        assert!(!snap.hint(Some(hint)));
        snap.placement = Some(Placement::new([0., 20., 300., 600.], Instant::now()));
        assert!(snap.hint(Some(hint)));
        assert!(snap.set(Some((f32::NAN, 0., 0., 0.))));
        assert!(!snap.animating());
        assert!(!snap.hint(Some(hint)));
        assert!(!snap.clear());
    }
}
