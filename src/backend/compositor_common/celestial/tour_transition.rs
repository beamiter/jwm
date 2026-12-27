//! Reuse the outgoing wallpaper-only framebuffer until the next material has
//! arrived. This never reads the composited desktop or any client pixels.
use super::super::{animated_wallpaper::AstronomyDraw, wallpaper::wallpaper_fade};
use super::{CelestialWallpapers, procedural_wallpaper_cache::ProceduralFrameCache};
use glow::HasContext;
use std::time::{Duration, Instant};

type Clip = (i32, i32, i32, i32);
const FRAME: Duration = Duration::from_millis(16);
const LOAD_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(super) struct Transition {
    old: ProceduralFrameCache,
    fade: Option<Fade>,
    program: Option<glow::Program>,
}

struct Fade {
    canvases: Vec<AstronomyDraw>,
    to_solar: bool,
    requested: Instant,
    started: Option<Instant>,
    duration: Duration,
    next: Instant,
    progress: f32,
}

impl Fade {
    fn tick(&mut self, now: Instant, ready: bool) {
        if now < self.next {
            return;
        }
        self.next = now + FRAME;
        if !ready && self.started.is_none() && now.duration_since(self.requested) < LOAD_TIMEOUT {
            return;
        }
        let start = *self.started.get_or_insert(now);
        self.progress = if self.duration.is_zero() {
            1.
        } else {
            wallpaper_fade(now.duration_since(start).as_secs_f32() / self.duration.as_secs_f32())
        };
    }
}

impl Transition {
    pub(super) fn active(&self) -> bool {
        self.fade.is_some()
    }

    /// Only the outgoing image can be seen until a full draw admits the
    /// incoming material. A partial client repair must not start a flight.
    pub(super) fn awaiting_material(&self) -> bool {
        self.fade.as_ref().is_some_and(|f| f.started.is_none())
    }

    pub(super) fn covers(&self, clip: Clip) -> bool {
        self.fade
            .as_ref()
            .is_some_and(|f| f.canvases.iter().any(|c| c.clip == clip))
    }

    pub(super) fn cancel(&mut self) {
        // No GL context in the input handler. Release the old cache at draw.
        self.fade = None;
    }

    pub(super) fn deadline(&self, now: Instant) -> Option<Duration> {
        self.fade
            .as_ref()
            .map(|fade| fade.next.saturating_duration_since(now))
    }

    pub(super) fn due(&self) -> bool {
        self.deadline(Instant::now()) == Some(Duration::ZERO)
    }

    pub(super) unsafe fn cleanup(&mut self, gl: &glow::Context) {
        self.cancel();
        unsafe {
            self.old.cleanup(gl);
            if let Some(program) = self.program.take() {
                gl.delete_program(program);
            }
        }
    }
}

impl CelestialWallpapers {
    pub(super) fn start_transition(
        &mut self,
        group: &str,
        solar: bool,
        to_solar: bool,
        duration: Duration,
    ) {
        let t = &mut self.transition;
        if t.old.valid() {
            return;
        }
        let canvases = self
            .astronomy_wallpaper
            .tour_canvases()
            .chain(self.solar_system_wallpaper.tour_canvases())
            .filter(|c| c.group_key == group)
            .map(|c| c.canvas.clone())
            .collect::<Vec<_>>();
        let source = if solar {
            &mut self.solar_system_wallpaper.cache
        } else {
            &mut self.astronomy_wallpaper.cache
        };
        if !source.valid() || canvases.is_empty() {
            return;
        }
        t.old = std::mem::take(source);
        let now = Instant::now();
        t.fade = Some(Fade {
            canvases,
            to_solar,
            requested: now,
            started: None,
            duration,
            next: now,
            progress: 0.,
        });
    }

    pub(super) fn prepare_transition(&mut self) {
        let Some(fade) = &mut self.transition.fade else {
            return;
        };
        // Occluders can change during a fade. Never sample newly hidden or
        // previously uninitialised regions, even on a shared scene.
        let visible = |clip| {
            if fade.to_solar {
                self.solar_system_wallpaper.tour_visible()
                    && self
                        .solar_system_wallpaper
                        .tour_canvases()
                        .any(|c| c.canvas.clip == clip)
            } else {
                self.astronomy_wallpaper.tour_visible()
                    && self
                        .astronomy_wallpaper
                        .tour_canvases()
                        .any(|c| c.canvas.clip == clip)
            }
        };
        fade.canvases.retain(|c| visible(c.clip));
        if fade.canvases.is_empty() {
            self.transition.cancel();
            self.needs_render = true;
        }
    }

    pub(super) fn draw_transition(
        &mut self,
        gl: &glow::Context,
        quad: glow::VertexArray,
        repair: Option<Clip>,
    ) {
        let t = &mut self.transition;
        let Some(fade) = &mut t.fade else {
            if t.old.valid() {
                unsafe { t.old.cleanup(gl) };
            }
            return;
        };
        let (ready, new) = if fade.to_solar {
            let solar = &self.solar_system_wallpaper;
            (solar.tour_ready(), solar.cache.texture())
        } else {
            let sky = &self.astronomy_wallpaper;
            (sky.tour_ready(), sky.cache.texture())
        };
        // Partial client repairs use the last presented mix. Only an admitted
        // full wallpaper frame advances it, so there are no seams in repairs.
        if repair.is_none() {
            let now = Instant::now();
            let waiting = fade.started.is_none();
            fade.tick(now, ready);
            // Include the first draw itself. A cold shader or atlas upload
            // can take longer than the entire approach on a software GPU.
            if waiting
                && fade.started.is_some()
                && !fade.to_solar
                && let Some(tour) = self.tour.as_mut()
                && self
                    .astronomy_wallpaper
                    .defer_field_launch(&tour.connector, now)
            {
                tour.field_revealed(now);
            }
        }
        if fade.progress == 0. {
            unsafe {
                t.old.present(
                    gl,
                    fade.canvases.iter().filter_map(|c| c.repair_clip(repair)),
                )
            };
            return;
        }
        if fade.progress < 1.
            && let (Some(old), Some(new)) = (t.old.texture(), new)
        {
            if t.program.is_none() {
                match unsafe {
                    super::gl_shader_cache::create_or_load_program(
                        gl,
                        "celestial_tour_transition",
                        VERTEX,
                        FRAGMENT,
                    )
                } {
                    Ok(program) => t.program = Some(program),
                    Err(error) => log::warn!("celestial transition unavailable: {error}"),
                }
            }
            if let Some(program) = t.program {
                unsafe { fade.draw(gl, quad, program, [old, new], repair) };
                return;
            }
        }
        t.cancel();
        unsafe { t.old.cleanup(gl) };
    }
}

impl Fade {
    unsafe fn draw(
        &self,
        gl: &glow::Context,
        quad: glow::VertexArray,
        program: glow::Program,
        textures: [glow::Texture; 2],
        repair: Option<Clip>,
    ) {
        unsafe {
            let blend = gl.is_enabled(glow::BLEND);
            gl.disable(glow::BLEND);
            gl.enable(glow::SCISSOR_TEST);
            gl.use_program(Some(program));
            gl.bind_vertex_array(Some(quad));
            for (index, name) in ["outgoing", "incoming"].iter().enumerate() {
                gl.active_texture(glow::TEXTURE0 + index as u32);
                gl.bind_texture(glow::TEXTURE_2D, Some(textures[index]));
                gl.uniform_1_i32(
                    gl.get_uniform_location(program, name).as_ref(),
                    index as i32,
                );
            }
            gl.uniform_1_f32(
                gl.get_uniform_location(program, "amount").as_ref(),
                self.progress,
            );
            for (x, y, w, h) in self.canvases.iter().filter_map(|c| c.repair_clip(repair)) {
                gl.scissor(x, y, w, h);
                gl.draw_arrays(glow::TRIANGLES, 0, 3);
            }
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.bind_vertex_array(None);
            gl.use_program(None);
            if let Some((x, y, w, h)) = repair {
                gl.scissor(x, y, w, h);
            } else {
                gl.disable(glow::SCISSOR_TEST);
            }
            if blend {
                gl.enable(glow::BLEND);
            }
        }
    }
}

const VERTEX: &str = "#version 330 core
void main() {
    vec2 p = vec2((gl_VertexID << 1) & 2, gl_VertexID & 2);
    gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}";
const FRAGMENT: &str = "#version 330 core
uniform sampler2D outgoing, incoming;
uniform float amount;
out vec4 color;
void main() {
    ivec2 pixel = ivec2(gl_FragCoord.xy);
    vec3 a = texelFetch(outgoing, pixel, 0).rgb;
    vec3 b = texelFetch(incoming, pixel, 0).rgb;
    color = vec4(sqrt(mix(a*a, b*b, amount)), 1.0);
}";

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tour_waits_for_material_and_finishes_even_if_a_loader_stalls() {
        let now = Instant::now();
        let mut fade = Fade {
            canvases: vec![],
            to_solar: false,
            requested: now,
            started: None,
            duration: Duration::from_millis(500),
            next: now,
            progress: 0.,
        };
        fade.tick(now, false);
        assert!(fade.started.is_none());
        let start = now + LOAD_TIMEOUT;
        fade.tick(start, false);
        assert_eq!(fade.started, Some(start));
        fade.tick(start + Duration::from_millis(250), true);
        assert!((fade.progress - 0.5).abs() < 1e-5);
        fade.tick(start + fade.duration, true);
        assert_eq!(fade.progress, 1.);
        fade.started = None;
        fade.duration = Duration::ZERO;
        fade.tick(start + Duration::from_secs(1), true);
        assert_eq!(fade.progress, 1.);
    }
}
