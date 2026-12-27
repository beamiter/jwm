//! Transient software-rasterizer path. The native frame cache always owns
//! the composited result, including names and source credits at device scale.
use super::procedural_wallpaper_cache::ProceduralFrameCache;
use crate::backend::compositor_common::animated_wallpaper::CelestialBody;
use glow::HasContext;
use std::time::{Duration, Instant};

type Clip = (i32, i32, i32, i32);
const REFINE_AFTER: Duration = Duration::from_millis(120);

#[derive(Default)]
pub(super) struct Refinement {
    pending: Option<(String, CelestialBody, Instant)>,
}

impl Refinement {
    pub(super) fn gesture(&mut self, now: Instant, target: Option<(&str, CelestialBody)>) {
        if let Some((group, body)) = target {
            let (name, material, last) = self
                .pending
                .get_or_insert_with(|| (String::new(), body, now));
            *material = body;
            if name != group {
                name.clear();
                name.push_str(group);
            }
            *last = now;
        } else {
            self.pending = None;
        }
    }

    pub(super) fn moving(&self, group: &str, body: CelestialBody) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|(name, material, _)| name == group && *material == body)
    }

    pub(super) fn deadline(&self, now: Instant) -> Option<Duration> {
        self.pending
            .as_ref()
            .map(|(_, _, last)| REFINE_AFTER.saturating_sub(now.saturating_duration_since(*last)))
    }

    pub(super) fn take_due(&mut self, now: Instant) -> bool {
        if self.deadline(now) != Some(Duration::ZERO) {
            return false;
        }
        self.pending = None;
        true
    }
}

/// Bound motion work independently of aspect, with at most five native
/// pixels per sample along each axis. Small canvases draw directly.
pub(super) fn grid(clip: Clip, volume: bool) -> Option<[u32; 2]> {
    observer_grid(clip, volume, [0.; 2])
}

pub(super) fn observer_grid(
    (_, _, w, h): Clip,
    volume: bool,
    observer: [f32; 2],
) -> Option<[u32; 2]> {
    let area = f64::from(w) * f64::from(h);
    let budget = if volume { 105_000. } else { 220_000. };
    // Keep eligibility independent of the eye. A drag must never need a
    // scratch buffer or refinement tick the neutral view did not reserve.
    if w < 2 || h < 2 || area < budget * 1.25 * 1.25 {
        return None;
    }
    // Offset the two extra shell intersections during direct manipulation.
    // Use one fixed density throughout the pull and return, so the sampling
    // lattice does not breathe with each change in pointer speed.
    let samples = if !volume && observer != [0.; 2] {
        144_000.
    } else {
        budget
    };
    let pitch = (area / samples).sqrt().min(5.);
    Some([w, h].map(|v| (f64::from(v) / pitch).ceil() as u32))
}

/// Globes have sharper silhouettes than diffuse sky fields. Keep at least
/// one sample per three screen pixels in both axes even on very large panels.
pub(super) fn globe_grid((_, _, w, h): Clip) -> Option<[u32; 2]> {
    let pitch = ((f64::from(w) * f64::from(h)) / 518_400.).sqrt().min(3.);
    if w < 2 || h < 2 || pitch < 1.25 {
        return None;
    }
    Some([w, h].map(|v| (f64::from(v) / pitch).ceil() as u32))
}

/// Hardware GPUs stay native on normal desktops, and only use a gentle
/// adaptive scale (at most 1.5× pitch, ≥67% linear detail) during active
/// motion on >6 MP (4K+ / multi-4K) volumetric nebula canvases. Stationary
/// frames always settle back to 100% native resolution after 120 ms.
pub(super) fn hardware_volume_grid((_, _, w, h): Clip, volume: bool) -> Option<[u32; 2]> {
    if !volume || w < 2 || h < 2 {
        return None;
    }
    let area = f64::from(w) * f64::from(h);
    const ULTRA_HD_AREA: f64 = 6_000_000.0;
    if area < ULTRA_HD_AREA {
        return None;
    }
    let pitch = (area / 3_686_400.0).sqrt().clamp(1.25, 1.5);
    Some([w, h].map(|v| (f64::from(v) / pitch).ceil() as u32))
}

pub(super) fn capacity(clips: impl Iterator<Item = (Clip, CelestialBody)>) -> [u32; 2] {
    clips
        .filter_map(|(clip, body)| match body {
            CelestialBody::Galaxy => grid(clip, false).or_else(|| grid(clip, true)),
            CelestialBody::Earth | CelestialBody::Moon => globe_grid(clip),
            _ => None,
        })
        .fold([0, 0], |[x, y], [w, h]| [x.max(w), y.max(h)])
}

pub(super) struct Program {
    pub(super) software: bool,
    pass: Option<glow::UniformLocation>,
    rect: Option<glow::UniformLocation>,
    grid: Option<glow::UniformLocation>,
}

impl Program {
    pub(super) unsafe fn new(gl: &glow::Context, shader: glow::Program) -> Self {
        unsafe {
            let renderer = gl.get_parameter_string(glow::RENDERER).to_ascii_lowercase();
            let software = [
                "llvmpipe",
                "softpipe",
                "swrast",
                "swiftshader",
                "software rasterizer",
            ]
            .iter()
            .any(|name| renderer.contains(name));
            Self {
                software,
                pass: gl.get_uniform_location(shader, "motion_pass"),
                rect: gl.get_uniform_location(shader, "motion_rect"),
                grid: gl.get_uniform_location(shader, "motion_grid"),
            }
        }
    }

    /// Called inside the native cache, after scissor and canvas uniforms have
    /// been set. The scratch FBO must be detached before sampling its texture.
    pub(super) unsafe fn draw(
        &self,
        gl: &glow::Context,
        buffer: &ProceduralFrameCache,
        texture: glow::Texture,
        (x, y, w, h): Clip,
        [cols, rows]: [u32; 2],
    ) {
        unsafe {
            gl.uniform_4_f32(self.rect.as_ref(), x as f32, y as f32, w as f32, h as f32);
            gl.uniform_2_f32(self.grid.as_ref(), cols as f32, rows as f32);
            {
                let _state = buffer.begin(gl);
                gl.viewport(0, 0, cols as i32, rows as i32);
                gl.uniform_1_i32(self.pass.as_ref(), 1);
                gl.draw_arrays(glow::TRIANGLES, 0, 3);
            }
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            gl.uniform_1_i32(self.pass.as_ref(), 2);
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            gl.uniform_1_i32(self.pass.as_ref(), 0);
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gesture_refines_once_then_sleeps_even_with_a_held_pointer() {
        let mut r = Refinement::default();
        let t = Instant::now();
        assert!(r.deadline(t).is_none());
        r.gesture(t, Some(("east", CelestialBody::Galaxy)));
        assert!(
            r.moving("east", CelestialBody::Galaxy) && !r.moving("west", CelestialBody::Galaxy)
        );
        r.gesture(
            t + Duration::from_millis(90),
            Some(("east", CelestialBody::Galaxy)),
        );
        assert!(!r.take_due(t + REFINE_AFTER));
        assert!(r.take_due(t + REFINE_AFTER * 2));
        assert!(!r.moving("east", CelestialBody::Galaxy));
        assert!(r.deadline(t + REFINE_AFTER * 2).is_none());
        r.gesture(t, Some(("west", CelestialBody::Galaxy)));
        r.gesture(t, None);
        assert!(!r.take_due(t + REFINE_AFTER));
    }

    #[test]
    fn lateral_sky_motion_reuses_the_same_buffer_and_keeps_nearby_views_intact() {
        let clip = (0, 0, 1280, 800);
        let pull = [0.6, -0.4];
        let normal = grid(clip, false).unwrap();
        let shifted = observer_grid(clip, false, pull).unwrap();
        assert!(shifted[0] < normal[0] && shifted[1] < normal[1]);
        assert_eq!(observer_grid(clip, false, [-0.01, 0.]), Some(shifted));
        assert_eq!(observer_grid(clip, true, pull), grid(clip, true));
        assert_eq!(observer_grid((0, 0, 640, 480), false, pull), None);
        let wide = (0, 0, 3840, 2160);
        assert_eq!(observer_grid(wide, false, pull), grid(wide, false));
    }

    #[test]
    fn globe_motion_bounds_both_aspects_and_preserves_small_views() {
        let full = (0, 0, 1920, 1080);
        let portrait = (1920, 0, 2160, 3840);
        assert_eq!(globe_grid(full), Some([960, 540]));
        assert_eq!(globe_grid(portrait), Some([720, 1280]));
        assert_eq!(globe_grid((0, 0, 1024, 768)), None);
        assert_eq!(
            capacity(
                [
                    (full, CelestialBody::Earth),
                    (portrait, CelestialBody::Moon)
                ]
                .into_iter()
            ),
            [960, 1280]
        );
    }

    #[test]
    fn hardware_volume_grid_activates_only_for_4k_plus_volumetric_motion() {
        assert_eq!(hardware_volume_grid((0, 0, 1920, 1080), true), None);
        assert_eq!(hardware_volume_grid((0, 0, 2560, 1440), true), None);
        assert_eq!(hardware_volume_grid((0, 0, 3840, 2160), false), None);
        let uhd = hardware_volume_grid((0, 0, 3840, 2160), true).unwrap();
        assert!(uhd[0] >= 2560 && uhd[0] < 3840);
        assert!(uhd[1] >= 1440 && uhd[1] < 2160);
    }

    #[test]
    fn mixed_output_grids_fit_one_target_without_upscaling_small_views() {
        let clips = [
            (0, 0, 5120, 1440),
            (5120, 0, 1080, 1920),
            (0, 1440, 641, 479),
            (0, 0, 420, 420),
        ];
        let [max_w, max_h] = capacity(clips.into_iter().map(|clip| (clip, CelestialBody::Galaxy)));
        for clip in clips {
            for volume in [false, true] {
                if let Some([cols, rows]) = grid(clip, volume) {
                    assert!(cols <= max_w && rows <= max_h);
                    assert!(cols * 5 >= clip.2 as u32 && rows * 5 >= clip.3 as u32);
                }
            }
        }
        assert!(grid((0, 0, 320, 240), true).is_none());
    }
}
