//! Window open/close animation styles shared by the X11 and Wayland
//! compositors.
//!
//! Both backends keep the historical per-window carriers (`anim_scale` for the
//! zoom, `fade_opacity` for alpha) and only differ in how far a frame has
//! progressed. This module owns the mapping from that normalized progress to
//! the concrete render transform so the two renderers cannot drift apart.

/// Vertical travel, in physical pixels, for the `slide` style: a window opens
/// from this far below its rest position and slides back down to it on close.
pub const SLIDE_OFFSET_PX: f32 = 24.0;

/// Style of the window open/close animation (`window_animation_style`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowAnimationStyle {
    /// Zoom from `window_animation_scale` to full size (historical behavior).
    Scale,
    /// Pure alpha fade, no geometry change.
    Fade,
    /// Alpha fade combined with a short vertical slide.
    Slide,
}

impl WindowAnimationStyle {
    /// Parse a configured style name.
    ///
    /// Configuration is intentionally forgiving about surrounding whitespace
    /// and ASCII case, mirroring `TransitionMode::from_name`. Unknown values
    /// fall back to `Scale`, the historical behavior.
    pub fn from_name(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "fade" => Self::Fade,
            "slide" => Self::Slide,
            _ => Self::Scale,
        }
    }

    pub const fn canonical_name(self) -> &'static str {
        match self {
            Self::Scale => "scale",
            Self::Fade => "fade",
            Self::Slide => "slide",
        }
    }

    /// Whether the style animates window alpha through the fade carrier
    /// (`fade_opacity`). Such styles need the open/close fade machinery even
    /// when the standalone `fading` feature is disabled.
    pub const fn uses_fade(self) -> bool {
        matches!(self, Self::Fade | Self::Slide)
    }

    /// Whether the style animates the scale carrier (`anim_scale`).
    pub const fn uses_scale(self) -> bool {
        matches!(self, Self::Scale)
    }
}

/// Per-frame render transform produced by a window open/close animation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowAnimationFrame {
    /// Scale factor applied around the window center (1.0 = unscaled).
    pub scale: f32,
    /// Alpha multiplier contributed by the animation (1.0 = fully opaque).
    ///
    /// Both backends route animation alpha through the existing
    /// `fade_opacity` carrier, which every opacity/shadow/glow computation
    /// already multiplies in; renderers must not apply this a second time.
    /// It is reported for tests and for callers that drive opacity directly.
    pub alpha: f32,
    /// Downward y offset in physical pixels (0.0 = rest position).
    pub dy: f32,
}

impl WindowAnimationFrame {
    /// Resolve the transform once for the client, shadow, glow and ring.
    /// A persistent per-application scale also applies with motion disabled.
    pub fn for_window(
        style: Option<WindowAnimationStyle>,
        scale_from: f32,
        anim_scale: f32,
        fade_opacity: f32,
        window_scale: f32,
    ) -> Self {
        let mut frame = style.map_or(Self::REST, |style| {
            let progress = if style.uses_fade() {
                fade_opacity
            } else {
                scale_carrier_progress(anim_scale, scale_from)
            };
            window_animation_frame(style, progress, scale_from)
        });
        if window_scale.is_finite() && window_scale > 0.0 {
            frame.scale *= window_scale;
        }
        frame
    }

    /// Transform a client rectangle about its center, then translate it.
    pub fn draw_rect(self, x: f32, y: f32, w: f32, h: f32) -> (f32, f32, f32, f32) {
        let width = w * self.scale;
        let height = h * self.scale;
        (
            x + (w - width) * 0.5,
            y + (h - height) * 0.5 + self.dy,
            width,
            height,
        )
    }

    /// A settled window renders with the identity transform.
    pub const REST: Self = Self {
        scale: 1.0,
        alpha: 1.0,
        dy: 0.0,
    };
}

/// Map normalized animation progress to the render transform for `style`.
///
/// `progress` is 0.0 at the "hidden" extreme (freshly opened, or fully
/// closed) and 1.0 once the window has settled; `scale_from` is the
/// configured `window_animation_scale` start factor. Displacement and alpha
/// share this single progress value, so they always run on the same easing.
pub fn window_animation_frame(
    style: WindowAnimationStyle,
    progress: f32,
    scale_from: f32,
) -> WindowAnimationFrame {
    let p = if progress.is_finite() {
        progress.clamp(0.0, 1.0)
    } else {
        0.0
    };
    match style {
        WindowAnimationStyle::Scale => WindowAnimationFrame {
            scale: scale_from + (1.0 - scale_from) * p,
            alpha: 1.0,
            dy: 0.0,
        },
        WindowAnimationStyle::Fade => WindowAnimationFrame {
            scale: 1.0,
            alpha: p,
            dy: 0.0,
        },
        WindowAnimationStyle::Slide => WindowAnimationFrame {
            scale: 1.0,
            alpha: p,
            dy: (1.0 - p) * SLIDE_OFFSET_PX,
        },
    }
}

/// Recover normalized progress from the scale carrier (`anim_scale`), which
/// runs from `scale_from` (hidden) to 1.0 (settled) on open and back on close.
///
/// A degenerate span (`scale_from == 1.0`) carries no animation at all, so the
/// window is reported settled; non-finite carriers are treated the same.
pub fn scale_carrier_progress(anim_scale: f32, scale_from: f32) -> f32 {
    let span = 1.0 - scale_from;
    if !anim_scale.is_finite() || span.abs() < 1.0e-6 {
        return 1.0;
    }
    ((anim_scale - scale_from) / span).clamp(0.0, 1.0)
}

/// Critically damped 4-axis rectangle spring (`[x, y, w, h]`) for smooth
/// tiled layout reflow, window swap, snap, and maximize transitions.
///
/// Uses critical damping (`2 * sqrt(k)`) so tiled windows glide swiftly into
/// their new slots without overshooting into neighboring tiles. Interactive
/// pointer drags and reduced-motion (`motion_enabled == false`) snap directly.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RectSpring {
    pos: [f32; 4],
    vel: [f32; 4],
}

impl RectSpring {
    /// Square root of the existing 420 px/s² spring stiffness.
    const RATE: f64 = 20.493_901_531_919_196;
    const SETTLE_PX: f32 = 0.35;
    const SETTLE_VEL: f32 = 2.0;

    /// Construct a settled spring at `rect`.
    #[must_use]
    pub fn at(rect: [f32; 4]) -> Self {
        Self {
            pos: Self::sanitize_rect(rect),
            vel: [0.0; 4],
        }
    }

    /// Snap immediately to `rect` with zero velocity (for drags, fullscreen,
    /// or disabled animations).
    pub fn snap(&mut self, rect: [f32; 4]) {
        self.pos = Self::sanitize_rect(rect);
        self.vel = [0.0; 4];
    }

    /// Current interpolated rectangle `[x, y, w, h]`.
    #[must_use]
    pub const fn current(&self) -> [f32; 4] {
        self.pos
    }

    /// Advance the spring toward `target` over `dt` seconds.
    pub fn advance(&mut self, target: [f32; 4], dt: f32, motion_enabled: bool) -> [f32; 4] {
        let target = Self::sanitize_rect(target);
        if !motion_enabled {
            self.snap(target);
            return self.pos;
        }
        if !dt.is_finite() || dt <= 0.0 {
            return self.pos;
        }
        // Exact critically damped solution. Low refresh rates consume the
        // same wall time as high refresh rates without accumulating Euler error.
        let dt = f64::from(dt).min(10.);
        let decay = (-Self::RATE * dt).exp();
        for (i, target) in target.iter().copied().enumerate() {
            let old = self.pos[i];
            let offset = f64::from(old) - f64::from(target);
            let c = f64::from(self.vel[i]) + Self::RATE * offset;
            let value = f64::from(target) + (offset + c * dt) * decay;
            let velocity = (f64::from(self.vel[i]) - Self::RATE * c * dt) * decay;
            // Retargeting can leave momentum pointing past the new goal.
            // Keep every axis within the current-to-target interval.
            self.pos[i] = (value as f32).clamp(old.min(target), old.max(target));
            self.vel[i] = if self.pos[i] == target {
                0.
            } else {
                velocity as f32
            };
        }
        // Keep dimensions strictly non-negative and clamp any numeric edge.
        self.pos[2] = self.pos[2].max(1.0);
        self.pos[3] = self.pos[3].max(1.0);
        if !self.is_animating(target) {
            self.snap(target);
        }
        self.pos
    }

    /// True while the spring still needs follow-up frames to settle at `target`.
    #[must_use]
    pub fn is_animating(&self, target: [f32; 4]) -> bool {
        let target = Self::sanitize_rect(target);
        (0..4).any(|i| {
            (self.pos[i] - target[i]).abs() > Self::SETTLE_PX
                || self.vel[i].abs() > Self::SETTLE_VEL
        })
    }

    fn sanitize_rect(rect: [f32; 4]) -> [f32; 4] {
        [
            if rect[0].is_finite() { rect[0] } else { 0.0 },
            if rect[1].is_finite() { rect[1] } else { 0.0 },
            if rect[2].is_finite() {
                rect[2].max(1.0)
            } else {
                1.0
            },
            if rect[3].is_finite() {
                rect[3].max(1.0)
            } else {
                1.0
            },
        ]
    }
}

/// Per-scene critically damped tiled-reflow tracker shared by X11 and Wayland
/// compositors.
///
/// Newly appearing windows snap to their target rectangle; already-visible
/// windows whose target rectangle changes (tiled reflow, master resize, snap,
/// maximize) glide smoothly into place without overshooting. Windows excluded
/// by `should_snap` (interactive drags, fullscreen, wobbly, status bars) and
/// disabled-motion sessions snap directly with zero lingering frames.
#[derive(Clone, Debug)]
pub struct WindowReflowTracker<Id: Copy + Eq + std::hash::Hash> {
    springs: std::collections::HashMap<Id, (RectSpring, [f32; 4])>,
    last_tick: Option<std::time::Instant>,
    present: std::collections::HashSet<Id>,
}

impl<Id: Copy + Eq + std::hash::Hash> Default for WindowReflowTracker<Id> {
    fn default() -> Self {
        Self {
            springs: std::collections::HashMap::new(),
            last_tick: None,
            present: std::collections::HashSet::new(),
        }
    }
}

type SceneWindow<Id> = (Id, i32, i32, u32, u32);

impl<Id: Copy + Eq + std::hash::Hash> WindowReflowTracker<Id> {
    /// Resolve animated window rectangles for `scene` at `now`.
    /// Returns `(animated_scene, any_animating)`.
    pub fn resolve_scene(
        &mut self,
        scene: &[(Id, i32, i32, u32, u32)],
        now: std::time::Instant,
        motion_enabled: bool,
        should_snap: impl FnMut(Id) -> bool,
    ) -> (Vec<SceneWindow<Id>>, bool) {
        let (resolved, active) = self.scene_for_draw(scene, now, motion_enabled, should_snap);
        (resolved.into_owned(), active)
    }

    /// The compositor already owns a scene in stacking order. Borrow it
    /// through idle wallpaper repaints and direct manipulation. Only the
    /// first interpolated rectangle requires a private copy for this draw.
    pub(crate) fn scene_for_draw<'a>(
        &mut self,
        scene: &'a [SceneWindow<Id>],
        now: std::time::Instant,
        motion_enabled: bool,
        mut should_snap: impl FnMut(Id) -> bool,
    ) -> (std::borrow::Cow<'a, [SceneWindow<Id>]>, bool) {
        let running = self.is_animating();
        let dt = self.last_tick.replace(now).map_or(0.0, |last| {
            let elapsed = now.saturating_duration_since(last).as_secs_f32();
            if running {
                elapsed
            } else {
                elapsed.min(1. / 60.)
            }
        });

        // Prune windows that left the scene so hidden/destroyed windows never
        // retain stale spring coordinates across workspaces.
        self.present.clear();
        self.present.extend(scene.iter().map(|entry| entry.0));
        self.springs.retain(|id, _| self.present.contains(id));

        let mut out = std::borrow::Cow::Borrowed(scene);
        let mut any_animating = false;

        for (i, &(id, x, y, w, h)) in scene.iter().enumerate() {
            let target = [x as f32, y as f32, w.max(1) as f32, h.max(1) as f32];
            if !motion_enabled || should_snap(id) {
                self.springs.insert(id, (RectSpring::at(target), target));
                continue;
            }
            match self.springs.get_mut(&id) {
                Some((spring, last_target)) => {
                    *last_target = target;
                    let cur = spring.advance(target, dt, true);
                    let active = spring.is_animating(target);
                    any_animating |= active;
                    if active {
                        out.to_mut()[i] = (
                            id,
                            cur[0].round() as i32,
                            cur[1].round() as i32,
                            cur[2].round().max(1.0) as u32,
                            cur[3].round().max(1.0) as u32,
                        );
                    }
                }
                None => {
                    self.springs.insert(id, (RectSpring::at(target), target));
                }
            }
        }

        if !any_animating && scene.is_empty() {
            self.last_tick = None;
        }
        (out, any_animating)
    }

    /// True if any tracked window is still gliding toward its last target.
    #[must_use]
    pub fn is_animating(&self) -> bool {
        self.springs
            .values()
            .any(|(spring, target)| spring.is_animating(*target))
    }

    /// A WM-owned trajectory or direct pointer manipulation supersedes this
    /// window's compositor interpolation, including reused numeric handles.
    pub fn forget(&mut self, id: Id) {
        self.springs.remove(&id);
        self.present.remove(&id);
    }

    /// Forget all tracked spring states (for workspace switches or resets).
    pub fn clear(&mut self) {
        self.springs.clear();
        self.present.clear();
        self.last_tick = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_scale_survives_reduced_motion_and_combines_with_animation_once() {
        let plain = WindowAnimationFrame::for_window(None, 0.8, 0.8, 0.4, 0.75);
        assert_eq!(plain.draw_rect(10., -10., 80., 40.), (20., -5., 60., 30.));
        let zoom =
            WindowAnimationFrame::for_window(Some(WindowAnimationStyle::Scale), 0.8, 0.8, 1., 0.75);
        assert!((zoom.scale - 0.6).abs() < 1e-6);
        let slide =
            WindowAnimationFrame::for_window(Some(WindowAnimationStyle::Slide), 0.8, 1., 0., 0.75);
        assert_eq!(
            slide.draw_rect(10., -10., 80., 40.),
            (20., -5. + SLIDE_OFFSET_PX, 60., 30.)
        );
    }

    const STYLES: [WindowAnimationStyle; 3] = [
        WindowAnimationStyle::Scale,
        WindowAnimationStyle::Fade,
        WindowAnimationStyle::Slide,
    ];

    #[test]
    fn style_from_name_defaults_to_scale() {
        assert_eq!(
            WindowAnimationStyle::from_name("scale"),
            WindowAnimationStyle::Scale
        );
        assert_eq!(
            WindowAnimationStyle::from_name(" Fade "),
            WindowAnimationStyle::Fade
        );
        assert_eq!(
            WindowAnimationStyle::from_name("SLIDE"),
            WindowAnimationStyle::Slide
        );
        assert_eq!(
            WindowAnimationStyle::from_name("unknown"),
            WindowAnimationStyle::Scale
        );
        assert_eq!(
            WindowAnimationStyle::from_name(""),
            WindowAnimationStyle::Scale
        );
    }

    #[test]
    fn style_canonical_names_round_trip() {
        for style in STYLES {
            assert_eq!(
                WindowAnimationStyle::from_name(style.canonical_name()),
                style
            );
        }
    }

    #[test]
    fn style_carriers_match_the_mapping() {
        assert!(WindowAnimationStyle::Scale.uses_scale());
        assert!(!WindowAnimationStyle::Scale.uses_fade());
        for style in [WindowAnimationStyle::Fade, WindowAnimationStyle::Slide] {
            assert!(style.uses_fade(), "{}", style.canonical_name());
            assert!(!style.uses_scale(), "{}", style.canonical_name());
        }
    }

    #[test]
    fn scale_style_zooms_in_without_alpha_or_offset() {
        let frame = window_animation_frame(WindowAnimationStyle::Scale, 0.0, 0.85);
        assert_eq!(
            frame,
            WindowAnimationFrame {
                scale: 0.85,
                alpha: 1.0,
                dy: 0.0,
            }
        );
        let half = window_animation_frame(WindowAnimationStyle::Scale, 0.5, 0.85);
        assert!((half.scale - 0.925).abs() < 1.0e-6);
        assert_eq!(half.alpha, 1.0);
        assert_eq!(half.dy, 0.0);
        assert_eq!(
            window_animation_frame(WindowAnimationStyle::Scale, 1.0, 0.85),
            WindowAnimationFrame::REST
        );
    }

    #[test]
    fn fade_style_only_animates_alpha() {
        let frame = window_animation_frame(WindowAnimationStyle::Fade, 0.0, 0.85);
        assert_eq!(
            frame,
            WindowAnimationFrame {
                scale: 1.0,
                alpha: 0.0,
                dy: 0.0
            }
        );
        let half = window_animation_frame(WindowAnimationStyle::Fade, 0.5, 0.85);
        assert_eq!(
            half,
            WindowAnimationFrame {
                scale: 1.0,
                alpha: 0.5,
                dy: 0.0
            }
        );
        assert_eq!(
            window_animation_frame(WindowAnimationStyle::Fade, 1.0, 0.85),
            WindowAnimationFrame::REST
        );
        // Fade never scales, whatever the progress or configured zoom factor.
        for step in 0..=100 {
            let frame =
                window_animation_frame(WindowAnimationStyle::Fade, step as f32 / 100.0, 1.5);
            assert_eq!(frame.scale, 1.0);
            assert_eq!(frame.dy, 0.0);
        }
    }

    #[test]
    fn slide_style_pairs_alpha_with_a_bounded_vertical_slide() {
        let frame = window_animation_frame(WindowAnimationStyle::Slide, 0.0, 0.85);
        assert_eq!(
            frame,
            WindowAnimationFrame {
                scale: 1.0,
                alpha: 0.0,
                dy: SLIDE_OFFSET_PX,
            }
        );
        let half = window_animation_frame(WindowAnimationStyle::Slide, 0.5, 0.85);
        assert!((half.dy - SLIDE_OFFSET_PX * 0.5).abs() < 1.0e-6);
        assert!((half.alpha - 0.5).abs() < 1.0e-6);
        assert_eq!(
            window_animation_frame(WindowAnimationStyle::Slide, 1.0, 0.85),
            WindowAnimationFrame::REST
        );
        // Opening runs the offset monotonically down to zero as alpha rises.
        let mut previous = SLIDE_OFFSET_PX;
        for step in 0..=100 {
            let frame =
                window_animation_frame(WindowAnimationStyle::Slide, step as f32 / 100.0, 0.85);
            assert!(frame.dy <= previous + 1.0e-6);
            assert!((0.0..=SLIDE_OFFSET_PX).contains(&frame.dy));
            previous = frame.dy;
        }
    }

    #[test]
    fn progress_is_clamped_and_non_finite_progress_hides() {
        for style in STYLES {
            assert_eq!(
                window_animation_frame(style, f32::NAN, 0.85),
                window_animation_frame(style, 0.0, 0.85),
                "{}",
                style.canonical_name()
            );
            assert_eq!(
                window_animation_frame(style, 2.0, 0.85),
                window_animation_frame(style, 1.0, 0.85),
                "{}",
                style.canonical_name()
            );
            assert_eq!(
                window_animation_frame(style, -1.0, 0.85),
                window_animation_frame(style, 0.0, 0.85),
                "{}",
                style.canonical_name()
            );
        }
    }

    #[test]
    fn scale_carrier_progress_inverts_the_zoom() {
        assert_eq!(scale_carrier_progress(0.85, 0.85), 0.0);
        assert_eq!(scale_carrier_progress(1.0, 0.85), 1.0);
        assert!((scale_carrier_progress(0.925, 0.85) - 0.5).abs() < 1.0e-6);
        // Zoom-out factors above 1.0 run the carrier downwards.
        assert_eq!(scale_carrier_progress(1.5, 1.5), 0.0);
        assert_eq!(scale_carrier_progress(1.0, 1.5), 1.0);
        // A degenerate or broken carrier reports a settled window.
        assert_eq!(scale_carrier_progress(1.0, 1.0), 1.0);
        assert_eq!(scale_carrier_progress(f32::NAN, 0.85), 1.0);
        // Out-of-range carriers clamp instead of extrapolating.
        assert_eq!(scale_carrier_progress(0.5, 0.85), 0.0);
        assert_eq!(scale_carrier_progress(1.2, 0.85), 1.0);
    }

    #[test]
    fn scale_frame_matches_the_carrier_it_was_derived_from() {
        // Feeding the recovered progress back through the mapping must return
        // the carrier itself, keeping the scale style bit-identical to the
        // historical direct use of `anim_scale`.
        for scale_from in [0.5, 0.85, 1.5] {
            for step in 0..=100 {
                let carrier = scale_from + (1.0 - scale_from) * step as f32 / 100.0;
                let frame = window_animation_frame(
                    WindowAnimationStyle::Scale,
                    scale_carrier_progress(carrier, scale_from),
                    scale_from,
                );
                assert!((frame.scale - carrier).abs() < 1.0e-5);
            }
        }
    }

    #[test]
    fn rect_spring_glides_critically_damped_without_overshoot_and_snaps_on_reduced_motion() {
        let start = [0.0, 42.0, 1920.0, 1038.0];
        let target = [964.0, 42.0, 956.0, 1038.0];
        let mut spring = RectSpring::at(start);
        assert!(!spring.is_animating(start));
        assert!(spring.is_animating(target));

        let mut prev_x = start[0];
        for _ in 0..40 {
            let cur = spring.advance(target, 1.0 / 60.0, true);
            assert!(
                cur[0] >= prev_x - 1e-3,
                "must move monotonically toward target"
            );
            assert!(
                cur[0] <= target[0] + 1.0,
                "critically damped must not overshoot: {}",
                cur[0]
            );
            assert!(cur[2] >= target[2] - 1.0);
            prev_x = cur[0];
        }
        assert!(!spring.is_animating(target));
        assert_eq!(spring.current(), target);

        // Reduced motion snaps immediately and clears velocity.
        let mut instant = RectSpring::at(start);
        assert_eq!(instant.advance(target, 1.0 / 60.0, false), target);
        assert!(!instant.is_animating(target));

        // Non-finite inputs never poison state.
        let mut guarded = RectSpring::at([f32::NAN, 0.0, -10.0, f32::INFINITY]);
        let next = guarded.advance([100.0, 50.0, 800.0, 600.0], f32::NAN, true);
        assert!(next.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn reflow_borrows_settled_frames_and_only_writes_the_interpolated_window() {
        use std::{
            borrow::Cow,
            time::{Duration, Instant},
        };
        let mut tracker = WindowReflowTracker::<u64>::default();
        let now = Instant::now();
        let step = Duration::from_millis(16);
        let mut scene = [
            (1, 0, 0, 0, 28),
            (2, 0, 28, 640, 480),
            (3, 640, 28, 640, 480),
        ];
        for tick in 0..3 {
            let (out, active) =
                tracker.scene_for_draw(&scene, now + step * tick, true, |id| id == 1);
            assert!(!active);
            assert!(matches!(out, Cow::Borrowed(_)));
            assert_eq!(&*out, &scene);
        }
        scene[1].3 = 320;
        let (out, active) = tracker.scene_for_draw(&scene, now + step * 3, true, |id| id == 1);
        assert!(active);
        assert!(matches!(out, Cow::Owned(_)));
        assert_eq!(out[0], scene[0]);
        assert!(out[1].3 > scene[1].3 && out[1].3 < 640);
        assert_eq!(out[2], scene[2]);
        let (out, active) = tracker.scene_for_draw(&scene, now + step * 4, false, |_| false);
        assert!(!active);
        assert!(matches!(out, Cow::Borrowed(_)));
        assert_eq!(&*out, &scene);
    }

    #[test]
    fn reflow_tracker_glides_existing_windows_snaps_new_and_dragged_and_prunes_closed() {
        let mut tracker = WindowReflowTracker::<u32>::default();
        let t0 = std::time::Instant::now();
        let frame = std::time::Duration::from_millis(16);

        // First appearance snaps directly with zero animation.
        let (s0, anim0) = tracker.resolve_scene(&[(1, 0, 42, 1920, 1038)], t0, true, |_| false);
        assert_eq!(s0, vec![(1, 0, 42, 1920, 1038)]);
        assert!(!anim0);
        assert!(!tracker.is_animating());

        // Second tiled window opens: window 1 reflows smoothly, window 2 snaps.
        let target_scene = [(1, 0, 42, 956, 1038), (2, 964, 42, 956, 1038)];
        let (s1, anim1) = tracker.resolve_scene(&target_scene, t0 + frame, true, |_| false);
        assert!(anim1);
        assert!(tracker.is_animating());
        assert!(s1[0].3 < 1920 && s1[0].3 > 956, "window 1 smoothly shrinks");
        assert_eq!(s1[1], (2, 964, 42, 956, 1038), "new window 2 snaps");

        // Dragged window snaps immediately.
        let (s_drag, _) = tracker.resolve_scene(&target_scene, t0 + frame * 2, true, |id| id == 1);
        assert_eq!(s_drag[0], (1, 0, 42, 956, 1038));

        // Closed windows are pruned cleanly.
        let (s_empty, anim_empty) = tracker.resolve_scene(&[], t0 + frame * 3, true, |_| false);
        assert!(s_empty.is_empty());
        assert!(!anim_empty);
        assert!(!tracker.is_animating());
    }
}

#[cfg(test)]
mod exact_reflow_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn refresh_rates_agree_and_retargeting_stays_between_endpoints() {
        let target = [900., -200., 100., 300.];
        let mut coarse = RectSpring::at([0., 0., 700., 500.]);
        let mut fine = coarse;
        coarse.advance(target, 0.1, true);
        for _ in 0..10 {
            fine.advance(target, 0.01, true);
        }
        for (a, b) in coarse.current().iter().zip(fine.current()) {
            assert!((a - b).abs() < 0.002, "{a} {b}");
        }
        let old = fine.current();
        let next = [10., 10., 300., 200.];
        let value = fine.advance(next, 0.016, true);
        for i in 0..4 {
            assert!((old[i].min(next[i])..=old[i].max(next[i])).contains(&value[i]));
        }
        fine.advance(next, 2., true);
        assert_eq!(fine.current(), next);
        assert!(!fine.is_animating(next));
    }

    #[test]
    fn idle_retarget_and_forgotten_handles_do_not_jump_or_resurrect_old_pixels() {
        let t = Instant::now();
        let mut tracker = WindowReflowTracker::default();
        tracker.resolve_scene(&[(1u32, 0, 0, 400, 300)], t, true, |_| false);
        let (frame, active) = tracker.resolve_scene(
            &[(1, 1000, 0, 400, 300)],
            t + Duration::from_secs(5),
            true,
            |_| false,
        );
        assert!(active && frame[0].1 > 0 && frame[0].1 < 100);
        tracker.forget(1);
        let (frame, active) = tracker.resolve_scene(
            &[(1, -900, 0, 400, 300)],
            t + Duration::from_secs(6),
            true,
            |_| false,
        );
        assert!(!active);
        assert_eq!(frame[0].1, -900);
        let (_, active) = tracker.resolve_scene(
            &[(1, 0, 0, 400, 300)],
            t + Duration::from_secs(7),
            true,
            |_| false,
        );
        assert!(active);
        let (_, active) = tracker.resolve_scene(&[], t + Duration::from_secs(8), true, |_| false);
        assert!(!active && tracker.springs.is_empty());
    }
}
