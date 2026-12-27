//! Shader program compilation, uniform caches and disk binary persistence for
//! Astronomy globes and Milky Way deep-sky panoramas.
use super::{gl_shader_cache, sky_labels, sky_motion};
use crate::backend::compositor_common::animated_wallpaper::CelestialBody;
use glow::HasContext;

const VERTEX: &str = "#version 330 core\nvoid main(){vec2 p=vec2((gl_VertexID<<1)&2,gl_VertexID&2);gl_Position=vec4(p*2.0-1.0,0.0,1.0);}";
const FRAGMENT: &str = include_str!("shaders/animated_wallpaper.frag");

/// Uniform locations belong to one successfully linked program. Keeping them
/// with its handle prevents stale locations from surviving program recreation.
pub(super) struct AstronomyProgram {
    pub(super) label_program: Option<glow::Program>,
    pub(super) hide_figures: Option<glow::UniformLocation>,
    pub(super) omitted_fields: Option<glow::UniformLocation>,
    pub(super) sky_observer: Option<glow::UniformLocation>,
    pub(super) nebula_observer: Option<glow::UniformLocation>,
    pub(super) motion: sky_motion::Program,
    pub(super) program: glow::Program,
    pub(super) sun_direction: Option<glow::UniformLocation>,
    pub(super) view_to_body: Option<glow::UniformLocation>,
    pub(super) earth_map: Option<glow::UniformLocation>,
    pub(super) moon_material: Option<glow::UniformLocation>,
    pub(super) cloud_map: Option<glow::UniformLocation>,
    pub(super) clouds_enabled: Option<glow::UniformLocation>,
    pub(super) sky_map: Option<glow::UniformLocation>,
    pub(super) sky_enabled: Option<glow::UniformLocation>,
    pub(super) sky_rotation: Option<glow::UniformLocation>,
    pub(super) panorama_enabled: Option<glow::UniformLocation>,
    pub(super) panorama_view: Option<glow::UniformLocation>,
    pub(super) panorama_fov: Option<glow::UniformLocation>,
    pub(super) output_linear: Option<glow::UniformLocation>,
    pub(super) canvas_origin: Option<glow::UniformLocation>,
    pub(super) resolution: Option<glow::UniformLocation>,
    pub(super) sphere_radius: Option<glow::UniformLocation>,
    pub(super) surface_detail: Option<glow::UniformLocation>,
    pub(super) celestial_body: Option<glow::UniformLocation>,
    pub(super) surface_mapped: Option<glow::UniformLocation>,
    pub(super) cosmic_scientific: Option<glow::UniformLocation>,
    pub(super) cosmic_focus_target: Option<glow::UniformLocation>,
    pub(super) mars_height_map: Option<glow::UniformLocation>,
    pub(super) mars_height_enabled: Option<glow::UniformLocation>,
    pub(super) deep_sky_map: Option<glow::UniformLocation>,
    pub(super) deep_sky_mapped: Option<glow::UniformLocation>,
    pub(super) nebula_orbit: Option<glow::UniformLocation>,
    pub(super) nebula_distance: Option<glow::UniformLocation>,
    pub(super) nebula_blend: Option<glow::UniformLocation>,
    pub(super) deep_sky_locator_radius: Option<glow::UniformLocation>,
}

impl AstronomyProgram {
    unsafe fn new(gl: &glow::Context, program: glow::Program, catalogue: bool) -> Self {
        unsafe {
            Self {
                program,
                label_program: if catalogue {
                    sky_labels::program(gl)
                } else {
                    None
                },
                hide_figures: gl.get_uniform_location(program, "hide_figures"),
                omitted_fields: gl.get_uniform_location(program, "omitted_fields"),
                sky_observer: gl.get_uniform_location(program, "sky_observer"),
                nebula_observer: gl.get_uniform_location(program, "nebula_observer"),
                motion: sky_motion::Program::new(gl, program),
                sun_direction: gl.get_uniform_location(program, "sun_direction"),
                view_to_body: gl.get_uniform_location(program, "view_to_body"),
                earth_map: gl.get_uniform_location(program, "earth_map"),
                moon_material: gl.get_uniform_location(program, "moon_material"),
                cloud_map: gl.get_uniform_location(program, "cloud_map"),
                clouds_enabled: gl.get_uniform_location(program, "clouds_enabled"),
                sky_map: gl.get_uniform_location(program, "sky_map"),
                sky_enabled: gl.get_uniform_location(program, "sky_enabled"),
                sky_rotation: gl.get_uniform_location(program, "sky_rotation"),
                panorama_enabled: gl.get_uniform_location(program, "panorama_enabled"),
                panorama_view: gl.get_uniform_location(program, "panorama_view"),
                panorama_fov: gl.get_uniform_location(program, "panorama_fov"),
                output_linear: gl.get_uniform_location(program, "output_linear"),
                canvas_origin: gl.get_uniform_location(program, "canvas_origin"),
                resolution: gl.get_uniform_location(program, "resolution"),
                sphere_radius: gl.get_uniform_location(program, "sphere_radius"),
                surface_detail: gl.get_uniform_location(program, "surface_detail"),
                celestial_body: gl.get_uniform_location(program, "celestial_body"),
                surface_mapped: gl.get_uniform_location(program, "surface_mapped"),
                cosmic_scientific: gl.get_uniform_location(program, "cosmic_scientific"),
                cosmic_focus_target: gl.get_uniform_location(program, "cosmic_focus_target"),
                mars_height_map: gl.get_uniform_location(program, "mars_height_map"),
                mars_height_enabled: gl.get_uniform_location(program, "mars_height_enabled"),
                deep_sky_map: gl.get_uniform_location(program, "deep_sky_map"),
                deep_sky_mapped: gl.get_uniform_location(program, "deep_sky_mapped"),
                nebula_orbit: gl.get_uniform_location(program, "nebula_orbit"),
                nebula_distance: gl.get_uniform_location(program, "nebula_distance"),
                nebula_blend: gl.get_uniform_location(program, "nebula_blend"),
                deep_sky_locator_radius: gl
                    .get_uniform_location(program, "deep_sky_locator_radius"),
            }
        }
    }
}

/// Compile only programs used by visible canvases. Slot zero is also
/// the fallback for drivers that reject a constant-input globe shader.
#[derive(Default)]
pub(super) struct AstronomyPrograms {
    pub(super) slots: [Option<Box<AstronomyProgram>>; 3],
    pub(super) fallback: [bool; 3],
}

impl AstronomyPrograms {
    pub(super) fn slot(&self, body: CelestialBody) -> usize {
        let index = match body {
            CelestialBody::Earth => 1,
            CelestialBody::Moon => 2,
            _ => 0,
        };
        if self.fallback[index] { 0 } else { index }
    }

    pub(super) fn source(globe: Option<CelestialBody>) -> String {
        let mut source =
            crate::backend::compositor_common::panorama::cosmic_shader_source(FRAGMENT);
        if let Some(body) = globe {
            let after_version = source.find('\n').expect("GLSL version line") + 1;
            source.insert_str(
                after_version,
                &format!("#define JWM_GLOBE {}\n", body.shader_id() + 1),
            );
        }
        source
    }

    fn cache_name(index: usize) -> &'static str {
        match index {
            1 => "astronomy_earth",
            2 => "astronomy_moon",
            _ => "astronomy_catalogue",
        }
    }

    pub(super) unsafe fn ensure(
        &mut self,
        gl: &glow::Context,
        body: CelestialBody,
    ) -> Result<(), String> {
        let mut index = self.slot(body);
        while self.slots[index].is_none() {
            let source = Self::source((index != 0).then_some(body));
            let name = Self::cache_name(index);
            match unsafe { gl_shader_cache::create_or_load_program(gl, name, VERTEX, &source) } {
                Ok(program) => {
                    self.slots[index] = Some(Box::new(unsafe {
                        AstronomyProgram::new(gl, program, index == 0)
                    }));
                }
                Err(error) if index != 0 => {
                    log::warn!(
                        "astronomy wallpaper: using catalogue program for {body:?} after shader failure: {error}"
                    );
                    self.fallback[index] = true;
                    index = 0;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub(super) fn software(&self) -> bool {
        self.slots.iter().flatten().any(|p| p.motion.software)
    }

    pub(super) unsafe fn cleanup(&mut self, gl: &glow::Context) {
        for p in std::mem::take(self).slots.into_iter().flatten() {
            unsafe {
                if let Some(labels) = p.label_program {
                    gl.delete_program(labels);
                }
                gl.delete_program(p.program);
            }
        }
    }
}
