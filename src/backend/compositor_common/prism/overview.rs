//! Motion in face units, independent of the API that draws the prism.
//! The workspace transition uses the same solid but drives its own camera.

use super::{MAX_PRISM_SIDES, MIN_PRISM_SIDES, PrismCamera};
use crate::backend::compositor_common::{
    effects::{finite_clamp, sanitize_animation_dt},
    math::{mat4_mul, rotate_y_matrix, scale_matrix, translate_matrix},
    ui_theme,
};
use std::f32::consts::{PI, TAU};

/// Clip a top-left-origin compositor rectangle to the global framebuffer and
/// return the matching bottom-left-origin GLES scissor rectangle.
pub(crate) fn overview_monitor_scissor(
    monitor: (i32, i32, u32, u32),
    screen_w: u32,
    screen_h: u32,
) -> Option<[i32; 4]> {
    let screen_w = i64::from(screen_w.min(i32::MAX as u32));
    let screen_h = i64::from(screen_h.min(i32::MAX as u32));
    let x0 = i64::from(monitor.0).clamp(0, screen_w);
    let y0 = i64::from(monitor.1).clamp(0, screen_h);
    let x1 = (i64::from(monitor.0) + i64::from(monitor.2)).clamp(0, screen_w);
    let y1 = (i64::from(monitor.1) + i64::from(monitor.3)).clamp(0, screen_h);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }

    Some([
        i32::try_from(x0).ok()?,
        i32::try_from(screen_h - y1).ok()?,
        i32::try_from(x1 - x0).ok()?,
        i32::try_from(y1 - y0).ok()?,
    ])
}

/// Only a fully open prism covering the entire target can hide all tab
/// strips and dwell tooltips. A neighbouring head may need its own strip.
pub(crate) fn overview_covers_frame(
    drawing: bool,
    opacity: f32,
    monitor: (i32, i32, u32, u32),
    frame: (u32, u32),
) -> bool {
    drawing && opacity == 1.0 && frame.0 != 0 && frame.1 != 0 && monitor == (0, 0, frame.0, frame.1)
}

/// Keep enough contrast for text while letting the backlit silhouette
/// show through a turning face. A stationary face remains fully opaque.
pub(crate) fn face_alpha(facing: f32, spin: f32) -> f32 {
    if facing > 0.0 {
        1.0 - 0.20 * spin
    } else {
        0.25 * spin
    }
}

pub(crate) fn cap_alpha(spin: f32) -> f32 {
    0.94 - 0.18 * spin
}

const TITLE_PAD_X: f32 = 14.0;
const TITLE_PAD_Y: f32 = 6.0;
const TITLE_MARGIN: f32 = 8.0;

pub(crate) fn max_title_texture_width(width: u32) -> u32 {
    let available = width.saturating_sub((2.0 * (TITLE_MARGIN + TITLE_PAD_X)) as u32);
    (width / 2).min(available).max(1)
}

pub(crate) struct OverviewTitle {
    pub(crate) chip: [f32; 4],
    pub(crate) text: [f32; 4],
    pub(crate) opacity: f32,
}

pub(crate) fn overview_accent() -> [f32; 3] {
    let [r, g, b, _] = ui_theme::palette().semantic_tokens().accent;
    [r, g, b]
}

#[derive(Debug, Copy, Clone, Default)]
pub(crate) struct OverviewMotion {
    selected: usize,
    /// Displacement from the selected face. Positive reveals the next window.
    offset: f32,
    velocity: f32,
    dragging: bool,
    /// The sky follows physical turns, including across a sliding subset.
    travel: f32,
}

impl OverviewMotion {
    pub(crate) fn at(selected: usize) -> Self {
        Self {
            selected,
            ..Self::default()
        }
    }

    /// The previous selection may have moved to another slot when the WM
    /// slid the six-window subset. Rebase on that window before turning so
    /// the surviving faces stay exactly where the user left them.
    pub(crate) fn select(&mut self, count: usize, selected: usize, previous_slot: Option<usize>) {
        let sides = count.clamp(MIN_PRISM_SIDES, MAX_PRISM_SIDES) as f32;
        let previous = previous_slot.unwrap_or(self.selected);
        self.selected = selected;
        // The drag supplies the actual signed distance. Two-window turns
        // and coalesced events cannot be reconstructed from indices alone.
        if self.dragging {
            return;
        }
        let mut delta = selected as f32 - previous as f32;
        if delta.abs() > sides * 0.5 {
            delta -= sides * delta.signum();
        }
        self.travel += delta;
        self.offset -= delta;
        // Don't queue revolutions if a repeat burst outruns the display.
        if self.offset.abs() >= sides {
            let turns = (self.offset / sides).trunc() * sides;
            self.offset -= turns;
            self.travel += turns;
        }
    }

    pub(crate) fn drag(&mut self, drag: Option<(isize, f32)>) {
        self.dragging = drag.is_some();
        if let Some((steps, offset)) = drag {
            self.travel += steps as f32;
            self.offset = finite_clamp(offset, -1.0, 1.0, 0.0);
            self.velocity = 0.0;
        }
    }

    /// With two windows the third side is glass. Always put the other
    /// window on the side being pulled into view, in either direction.
    pub(crate) fn slot(&self, count: usize, index: usize) -> usize {
        if count == 2 && index != self.selected && self.offset != 0.0 {
            return (self.selected + if self.offset > 0.0 { 1 } else { 2 }) % 3;
        }
        index
    }

    pub(crate) fn pending(&self, visible: bool, opacity: f32) -> bool {
        let target = if visible { 1.0 } else { 0.0 };
        opacity != target
            || (visible && !self.dragging && (self.offset != 0.0 || self.velocity != 0.0))
    }

    pub(crate) fn advance(&mut self, visible: bool, opacity: &mut f32, dt: f32) {
        let config = crate::config::CONFIG.load();
        let duration = if config.motion_enabled() {
            config.animation_duration().as_secs_f32()
        } else {
            0.0
        };
        self.step(visible, opacity, dt, duration);
    }

    fn step(&mut self, visible: bool, opacity: &mut f32, dt: f32, duration: f32) {
        if duration <= 0.0 {
            *opacity = if visible { 1.0 } else { 0.0 };
            self.offset = 0.0;
            self.velocity = 0.0;
            return;
        }

        let t = (sanitize_animation_dt(dt) / duration).min(2.0);
        *opacity = if visible {
            (*opacity + t).min(1.0)
        } else {
            (*opacity - 1.6 * t).max(0.0)
        };
        if self.dragging || (self.offset == 0.0 && self.velocity == 0.0) {
            return;
        }

        // Exact damped oscillator in units of the configured duration.
        // Damping ratio 0.8 gives a small (1.5%) catch at the detent. Keeping
        // velocity when retargeting lets repeated keys build momentum.
        let (sin, cos) = (4.5 * t).sin_cos();
        let decay = (-6.0 * t).exp();
        let x = self.offset;
        let v = self.velocity;
        self.offset = decay * (x * cos + (v + 6.0 * x) * sin / 4.5);
        self.velocity = decay * (v * cos - (56.25 * x + 6.0 * v) * sin / 4.5);
        if self.offset.abs() < 0.0004 && self.velocity.abs() < 0.005 {
            self.offset = 0.0;
            self.velocity = 0.0;
        }
    }

    pub(crate) fn selected(&self) -> usize {
        self.selected
    }

    /// One stable caption below the nearest edge. Fade the outgoing label
    /// before its replacement arrives, including during a slow manual turn.
    pub(crate) fn title(
        &self,
        monitor: (i32, i32, u32, u32),
        size: (u32, u32),
        opacity: f32,
    ) -> Option<OverviewTitle> {
        let (mx, my, width, height) = monitor;
        let (w, h) = (width as f32, height as f32);
        let (tw, th) = (size.0 as f32, size.1 as f32);
        let cw = tw + 2.0 * TITLE_PAD_X;
        let ch = th + 2.0 * TITLE_PAD_Y;
        let visibility = ((0.48 - self.offset.abs()) / 0.25).clamp(0.0, 1.0);
        let alpha = opacity * visibility * visibility * (3.0 - 2.0 * visibility);
        if alpha < 0.02 || cw > w || ch > h {
            return None;
        }
        let x = mx as f32 + ((w - cw) * 0.5).round();
        let y = my as f32
            + (0.88 * h - ch * 0.5)
                .min(h - ch - TITLE_MARGIN)
                .max(0.0)
                .round();
        Some(OverviewTitle {
            chip: [x, y, cw, ch],
            text: [x + TITLE_PAD_X, y + TITLE_PAD_Y, tw, th],
            opacity: alpha,
        })
    }

    pub(crate) fn scene(&self, aspect: f32, count: usize, opacity: f32) -> OverviewScene {
        let sides = count.clamp(MIN_PRISM_SIDES, MAX_PRISM_SIDES);
        let step = TAU / sides as f32;
        let entry = (1.0 - opacity.clamp(0.0, 1.0)).powi(3);
        let swing = 0.68 * step * entry;
        let angle = -(self.selected as f32 + self.offset) * step + swing;
        // At a corner the nearest vertex is closer than a face center.
        // Keep that clearance even during a stationary half-turn drag.
        let turn = self.offset - swing / step;
        let corner = (PI * turn).sin().abs();
        let speed = (self.velocity.abs() / 3.0).min(1.0);
        let spin = (0.72 * corner + 0.50 * speed).min(1.0);
        let pitch = 0.29 + 0.105 * spin + 0.10 * entry;
        let dolly = 0.14 * spin + 0.22 * entry + 0.11 * corner * (aspect / 1.78).min(2.0);
        // A hexagon is much wider than its front face in portrait.
        let fill = 0.59 - 0.09 * (1.0 - aspect).max(0.0) * sides.saturating_sub(4) as f32;
        let camera = PrismCamera::frame(aspect, sides, fill, pitch, dolly);
        let scale = 1.0 - 0.36 * entry;
        // Project the nearest bottom vertex, which reaches the full
        // circumradius mid-turn. Using the apothem here clips wide triangles.
        let depth = camera.circumradius * ((turn.rem_euclid(1.0) - 0.5) * step).cos();
        let lift = camera.lift_at_depth(0.815 + 0.01 * spin, depth) * scale;
        let model = mat4_mul(
            &translate_matrix(0.0, lift, 0.0),
            &mat4_mul(&rotate_y_matrix(angle), &scale_matrix(scale, scale, scale)),
        );
        let floor_y = lift - scale;
        let ground = camera.project(&model, [0.0, -1.0, 0.0]).1;
        OverviewScene {
            camera,
            model,
            floor_y,
            ground,
            sky_angle: -(self.travel + self.offset) * step + swing,
            spin,
        }
    }
}

pub(crate) struct OverviewScene {
    pub(crate) camera: PrismCamera,
    pub(crate) model: [f32; 16],
    pub(crate) floor_y: f32,
    pub(crate) ground: f32,
    pub(crate) sky_angle: f32,
    pub(crate) spin: f32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::compositor_common::prism::{PrismKind, build_prism_pieces};

    #[test]
    fn overview_tab_occlusion_requires_an_opaque_full_frame() {
        let area = (0, 0, 1920, 1080);
        let covered = |drawing, opacity, monitor| {
            overview_covers_frame(drawing, opacity, monitor, (1920, 1080))
        };
        assert!(covered(true, 1., area));
        assert!(!covered(false, 1., area));
        assert!(!covered(true, 0.99999, area));
        assert!(!covered(true, f32::NAN, area));
        for rect in [
            (0, 0, 960, 1080),
            (960, 0, 960, 1080),
            (0, 1, 1920, 1079),
            (-1, 0, 1920, 1080),
        ] {
            assert!(!covered(true, 1., rect));
        }
        assert!(!overview_covers_frame(true, 1., (0, 0, 0, 0), (0, 0)));
    }

    #[test]
    fn title_stays_on_its_output_and_fades_at_the_corner() {
        let mut motion = OverviewMotion::at(0);
        for width in [64, 80, 200, 256, 1920, 7680] {
            let monitor = (-800, 40, width, 240);
            let size = (max_title_texture_width(width), 23);
            let label = motion.title(monitor, size, 1.0).unwrap();
            let [x, y, w, h] = label.chip;
            assert!(x >= -800.0 + TITLE_MARGIN && x + w <= -800.0 + width as f32 - TITLE_MARGIN);
            assert!(y > 40.0 && y + h <= 280.0 - TITLE_MARGIN);
            assert_eq!(label.opacity, 1.0);
        }
        motion.drag(Some((0, 0.5)));
        assert!(motion.title((0, 0, 640, 480), (150, 16), 1.0).is_none());
    }

    #[test]
    fn settled_overview_does_not_request_continuous_frames() {
        let mut motion = OverviewMotion::at(0);
        assert!(!motion.pending(false, 0.0));
        assert!(!motion.pending(true, 1.0));
        assert!(motion.pending(true, 0.9));
        assert!(motion.pending(false, 0.1));
        motion.select(4, 3, None);
        assert!(motion.pending(true, 1.0));
        assert_eq!(motion.offset, 1.0, "wrap via the adjacent face");
        motion.drag(Some((0, -0.4)));
        assert!(!motion.pending(true, 1.0), "stationary drag");
        motion.drag(None);
        assert!(motion.pending(true, 1.0));
        let mut opacity = 1.0;
        for _ in 0..32 {
            motion.step(true, &mut opacity, 1.0 / 60.0, 0.25);
        }
        assert!(!motion.pending(true, opacity));
        assert_eq!(motion.scene(1.6, 4, opacity).spin, 0.0);
    }

    #[test]
    fn rotation_preserves_velocity_and_timing_across_frame_rates() {
        let mut motion = OverviewMotion::at(0);
        motion.select(4, 1, None);
        let mut fast_display = motion;
        let mut opacity = 1.0;
        motion.step(true, &mut opacity, 0.08, 0.25);
        for _ in 0..12 {
            fast_display.step(true, &mut opacity, 0.08 / 12.0, 0.25);
        }
        assert!((motion.offset - fast_display.offset).abs() < 1e-5);
        assert!((motion.velocity - fast_display.velocity).abs() < 1e-5);
        let velocity = motion.velocity;
        assert!(velocity > 0.0);
        let before = motion.scene(1.6, 4, opacity);
        motion.select(4, 2, None);
        assert_eq!(motion.velocity, velocity);
        let after = motion.scene(1.6, 4, opacity);
        assert!((before.sky_angle - after.sky_angle).abs() < 1e-5);
        for (a, b) in before.model.into_iter().zip(after.model) {
            assert!((a - b).abs() < 1e-5);
        }
    }

    #[test]
    fn reduced_motion_snaps_and_reversing_a_fade_does_not_flash() {
        let mut motion = OverviewMotion::at(2);
        let mut opacity = 0.0;
        motion.step(true, &mut opacity, 0.05, 0.25);
        assert_eq!(opacity, 0.2);
        motion.step(false, &mut opacity, 0.01, 0.25);
        assert!(opacity > 0.0 && opacity < 0.2);
        motion.select(6, 3, None);
        motion.drag(Some((0, -0.35)));
        motion.step(true, &mut opacity, 0.0, 0.0);
        assert_eq!(opacity, 1.0);
        assert_eq!(motion.scene(1.0, 6, opacity).spin, 0.0);
        motion.drag(None);
        assert!(!motion.pending(true, opacity));
        motion.step(false, &mut opacity, 0.0, 0.0);
        assert_eq!(opacity, 0.0);
    }

    #[test]
    fn sliding_the_window_and_republishing_selection_do_not_restart_the_turn() {
        let mut motion = OverviewMotion::at(3);
        motion.select(6, 3, Some(2));
        motion.select(6, 3, None);
        assert_eq!(motion.offset, -1.0);
        assert_eq!(motion.scene(1.0, 6, 1.0).sky_angle, 0.0);
        motion.drag(Some((0, 0.4)));
        let before = motion.scene(1.0, 6, 1.0);
        motion.select(6, 3, Some(2));
        motion.drag(Some((1, -0.6)));
        let after = motion.scene(1.0, 6, 1.0);
        assert!((before.sky_angle - after.sky_angle).abs() < 1e-5);
        assert!((before.floor_y - after.floor_y).abs() < 1e-5);
    }

    #[test]
    fn a_coalesced_reverse_drag_keeps_the_sky_moving_with_the_pointer() {
        let mut motion = OverviewMotion::at(0);
        motion.drag(Some((0, 0.0)));
        motion.select(2, 1, None);
        motion.drag(Some((-3, 0.25)));
        let scene = motion.scene(1.6, 2, 1.0);
        assert!((scene.sky_angle - 2.75 * TAU / 3.0).abs() < 1e-5);
    }

    #[test]
    fn two_windows_expose_a_real_neighbour_on_either_side() {
        for direction in [-1.0, 1.0] {
            let mut motion = OverviewMotion::at(0);
            motion.drag(Some((0, 0.5 * direction)));
            assert_eq!(motion.slot(2, 1), if direction > 0.0 { 1 } else { 2 });
            let before = motion.scene(1.6, 2, 1.0);
            motion.select(2, 1, None);
            motion.drag(Some((direction as isize, -0.5 * direction)));
            assert_eq!(motion.slot(2, 0), if direction > 0.0 { 0 } else { 2 });
            let after = motion.scene(1.6, 2, 1.0);
            assert_eq!(before.sky_angle, after.sky_angle);
        }
    }

    #[test]
    fn prism_and_title_space_fit_from_portrait_to_ultrawide_during_a_turn() {
        for aspect in [9.0 / 16.0, 1.0, 16.0 / 9.0, 32.0 / 9.0] {
            for sides in 3..=6 {
                let mut motion = OverviewMotion::at(sides - 1);
                for i in 0..=20 {
                    motion.drag(Some((0, i as f32 / 20.0 - 0.5)));
                    for opacity in [0.25, 0.6, 1.0] {
                        let scene = motion.scene(aspect, sides, opacity);
                        let cam = &scene.camera;
                        for piece in build_prism_pieces(cam, &scene.model) {
                            let PrismKind::Face { .. } = piece.kind else {
                                continue;
                            };
                            for x in [-aspect, aspect] {
                                for y in [-1.0, 1.0] {
                                    let (u, v) = cam.project(&piece.model, [x, y, 0.0]);
                                    assert!(
                                        (0.01..0.99).contains(&u) && (0.01..0.85).contains(&v),
                                        "{sides} sides on {aspect} screen at {i}: {u},{v}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
