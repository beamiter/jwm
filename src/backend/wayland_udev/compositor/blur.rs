use super::dirty_region::DirtyRect;
use super::*;
use smithay::backend::renderer::gles::ffi;

/// The projection flips Y on every pass. The same level has the same
/// orientation on the way up because those two visits are an even number
/// of passes apart. Round both edges outwards for odd-sized framebuffers.
fn blur_region_scissor(
    area: DirtyRect,
    (screen_w, screen_h): (u32, u32),
    level: &BlurFboLevel,
    index: usize,
) -> [i32; 4] {
    let span = |start: f32, length: f32, screen: u32, target: u32| {
        let scale = f64::from(target) / f64::from(screen.max(1));
        // Allow one more texel for bilinear taps at subpixel boundaries.
        let first = (f64::from(start) * scale).floor() - 1.;
        let end = ((f64::from(start) + f64::from(length)) * scale).ceil() + 1.;
        (
            first.clamp(0., f64::from(target)) as i32,
            end.clamp(0., f64::from(target)) as i32,
        )
    };
    let (left, right) = span(area.x, area.width, screen_w, level.width);
    let (top, bottom) = span(area.y, area.height, screen_h, level.height);
    let y = if index % 2 == 0 {
        top
    } else {
        level.height as i32 - bottom
    };
    [left, y, (right - left).max(0), (bottom - top).max(0)]
}

impl WaylandCompositor {
    /// Capture the scene as drawn so far, before compositing this client.
    /// The first pass binds a separate target, so the live color attachment
    /// is safe to sample directly, including FP16 scene-linear content.
    pub(super) fn blur_window_stack(
        &self,
        gl: &ffi::Gles2,
        footprint: DirtyRect,
        levels: usize,
        scissor: Option<[i32; 4]>,
    ) -> u32 {
        let (fbo, texture) = if self.linear_fbo != 0 {
            (self.linear_fbo, self.linear_texture)
        } else {
            (self.output_fbo, self.output_texture)
        };
        unsafe {
            self.run_blur_passes_levels(gl, texture, Some(footprint), levels);
            gl.BindFramebuffer(ffi::FRAMEBUFFER, fbo);
            gl.Viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
            gl.UseProgram(self.program);
            gl.BindVertexArray(self.quad_vao);
            if let Some([x, y, w, h]) = scissor {
                gl.Enable(ffi::SCISSOR_TEST);
                gl.Scissor(x, y, w, h);
            }
        }
        self.blur_fbos[0].texture
    }

    /// Downsample then upsample to the first half-size level. Window
    /// backdrops use the per-window depth. Panels use the theme's depth.
    pub(crate) fn run_blur_passes_levels(
        &self,
        gl: &ffi::Gles2,
        source_texture: u32,
        footprint: Option<DirtyRect>,
        levels: usize,
    ) {
        let levels = levels.min(self.blur_fbos.len());
        if levels == 0 {
            return;
        }

        unsafe {
            gl.Disable(ffi::BLEND);
            if footprint.is_some() {
                gl.Enable(ffi::SCISSOR_TEST);
            }
            let bind_level = |i: usize| {
                let level = &self.blur_fbos[i];
                gl.BindFramebuffer(ffi::FRAMEBUFFER, level.fbo);
                gl.Viewport(0, 0, level.width as i32, level.height as i32);
                if let Some(area) = footprint {
                    let [x, y, w, h] =
                        blur_region_scissor(area, (self.screen_w, self.screen_h), level, i);
                    gl.Scissor(x, y, w, h);
                }
                level
            };

            // --- Downsample pass ---
            gl.UseProgram(self.blur_down_program);
            let mut prev_tex = source_texture;
            // u_halfpixel is expressed in the sampled texture's UV space.
            // Odd dimensions and the last 1x1 levels need the actual source
            // size in both directions, just like the X11 renderer.
            let mut source_size = (self.screen_w, self.screen_h);

            for i in 0..levels {
                let level = bind_level(i);

                // Set uniforms
                gl.Uniform4f(
                    self.blur_uniforms.rect,
                    0.0,
                    0.0,
                    level.width as f32,
                    level.height as f32,
                );
                let blur_proj = ortho(0.0, level.width as f32, level.height as f32, 0.0);
                gl.UniformMatrix4fv(
                    self.blur_uniforms.projection,
                    1,
                    ffi::FALSE as u8,
                    blur_proj.as_ptr(),
                );
                gl.Uniform2f(
                    self.blur_uniforms.halfpixel,
                    0.5 / source_size.0 as f32,
                    0.5 / source_size.1 as f32,
                );

                gl.ActiveTexture(ffi::TEXTURE0);
                gl.BindTexture(ffi::TEXTURE_2D, prev_tex);
                gl.Uniform1i(self.blur_uniforms.texture, 0);

                gl.BindVertexArray(self.quad_vao);
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);

                prev_tex = level.texture;
                source_size = (level.width, level.height);
            }

            // --- Upsample pass ---
            gl.UseProgram(self.blur_up_program);

            for i in (0..levels - 1).rev() {
                let level = bind_level(i);

                gl.Uniform4f(
                    self.blur_up_uniforms.rect,
                    0.0,
                    0.0,
                    level.width as f32,
                    level.height as f32,
                );
                let blur_proj = ortho(0.0, level.width as f32, level.height as f32, 0.0);
                gl.UniformMatrix4fv(
                    self.blur_up_uniforms.projection,
                    1,
                    ffi::FALSE as u8,
                    blur_proj.as_ptr(),
                );
                gl.Uniform2f(
                    self.blur_up_uniforms.halfpixel,
                    0.5 / source_size.0 as f32,
                    0.5 / source_size.1 as f32,
                );

                gl.ActiveTexture(ffi::TEXTURE0);
                gl.BindTexture(ffi::TEXTURE_2D, prev_tex);
                gl.Uniform1i(self.blur_up_uniforms.texture, 0);

                gl.BindVertexArray(self.quad_vao);
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);

                prev_tex = level.texture;
                source_size = (level.width, level.height);
            }

            if footprint.is_some() {
                gl.Disable(ffi::SCISSOR_TEST);
            }
            gl.Enable(ffi::BLEND);
        }
    }

    /// Capture the current output FBO content into the scene FBO for blur source
    #[allow(dead_code)]
    pub(crate) fn capture_scene_for_blur(&self, gl: &ffi::Gles2) {
        unsafe {
            gl.BindFramebuffer(ffi::READ_FRAMEBUFFER, self.output_fbo);
            gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, self.scene_fbo);
            gl.BlitFramebuffer(
                0,
                0,
                self.screen_w as i32,
                self.screen_h as i32,
                0,
                0,
                self.screen_w as i32,
                self.screen_h as i32,
                ffi::COLOR_BUFFER_BIT,
                ffi::NEAREST,
            );
            gl.BindFramebuffer(ffi::FRAMEBUFFER, self.output_fbo);
        }
    }

    /// Get the blurred texture result (first blur level after passes)
    #[allow(dead_code)]
    pub(crate) fn blur_result_texture(&self) -> u32 {
        self.blur_fbos.first().map(|l| l.texture).unwrap_or(0)
    }
}
