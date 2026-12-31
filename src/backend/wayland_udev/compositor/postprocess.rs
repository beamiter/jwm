use super::*;
use smithay::backend::renderer::gles::ffi;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PostprocessPass {
    Combined,
    LensOnly,
    ColorsOnly,
}

impl WaylandCompositor {
    /// Compositor chrome must pass through accessibility filters before we
    /// derive the screen capture. Keep the original single pass for a bare
    /// scene, including when the magnifier and color filters are both on.
    pub(super) fn filter_after_chrome(&self) -> bool {
        if !self.invert_colors && !self.grayscale && self.colorblind_mode == 0 {
            return false;
        }
        let tail = self.tail_overlay_visibility();
        tail.waterlily
            || tail.debug_hud
            || tail.toast
            || tail.osd
            || tail.system_ui
            || self.pair_divider.palette_open()
            || self.eva_overlay.visible()
            || self.companion_node.is_some()
            || self
                .desktop_visual
                .as_ref()
                .is_some_and(|layer| layer.visible())
    }

    /// Reuse the frame's postprocess copy for the selected effects. User
    /// brightness has its own final pass, after external elements.
    pub(super) fn render_postprocess(
        &self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear: bool,
        pass: PostprocessPass,
    ) {
        let colors = pass != PostprocessPass::LensOnly;
        let magnifier = self.magnifier_enabled && pass != PostprocessPass::ColorsOnly;
        // Common-linear-aware: the filters are authored on encoded sRGB, so
        // the source copy is always encoded. On deferred routes the linear
        // target is encoded into the (8-bit) postprocess copy — a raw blit
        // would store linear light in 8 bits, which bands in the shadows —
        // and the result is decoded back into the linear target, which stays
        // bound for later passes.
        debug_assert_eq!(
            tail_domain::TailOverlayClass::Postprocess.domain(),
            tail_domain::TailOverlayDomain::CommonLinearAware
        );
        let postprocess_target = if scene_linear {
            use crate::backend::wayland_udev::color_pipeline::{IDENTITY_CTM, TransferKind};
            let srgb = TransferKind::Srgb;
            self.dispatch_scene_linear_encode_pass(
                gl,
                projection,
                self.postprocess_fbo,
                srgb.shader_id(),
                srgb.gamma_for_shader(),
                IDENTITY_CTM,
                crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY,
                None,
            );
            self.linear_fbo
        } else {
            self.blit_fbo(
                gl,
                self.output_fbo,
                self.postprocess_fbo,
                self.screen_w,
                self.screen_h,
            );
            self.output_fbo
        };

        unsafe {
            // Bind the frame's current target for the post-processed result
            gl.BindFramebuffer(ffi::FRAMEBUFFER, postprocess_target);
            gl.Viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
            if colors {
                gl.Clear(ffi::COLOR_BUFFER_BIT);
            } else {
                // The composited desktop is already opaque. The separate
                // lens emits transparent black outside its disk so the usual
                // premultiplied blend preserves the corners of the scissor.
                self.enable_premultiplied_blend(gl);
            }

            gl.UseProgram(self.postprocess_program);
            self.set_projection_uniform(gl, self.postprocess_uniforms.projection, projection);
            self.set_rect_uniform(
                gl,
                self.postprocess_uniforms.rect,
                0.0,
                0.0,
                self.screen_w as f32,
                self.screen_h as f32,
            );
            gl.Uniform1i(self.postprocess_uniforms.texture, 0);
            gl.Uniform1f(
                self.postprocess_uniforms.color_temp,
                if colors { self.color_temperature } else { 0.0 },
            );
            gl.Uniform1f(
                self.postprocess_uniforms.saturation,
                if colors { self.saturation } else { 1.0 },
            );
            // Idle dim / user brightness is applied after toast/OSD/system UI.
            gl.Uniform1f(self.postprocess_uniforms.brightness, 1.0);
            gl.Uniform1f(
                self.postprocess_uniforms.contrast,
                if colors { self.contrast } else { 1.0 },
            );
            gl.Uniform1i(
                self.postprocess_uniforms.invert,
                i32::from(self.invert_colors),
            );
            gl.Uniform1i(
                self.postprocess_uniforms.grayscale,
                i32::from(colors && self.grayscale),
            );
            gl.Uniform1i(
                self.postprocess_uniforms.magnifier_enabled,
                if colors { i32::from(magnifier) } else { 2 },
            );
            if magnifier {
                let cx = self.mouse_x / self.screen_w as f32;
                let cy = self.mouse_y / self.screen_h as f32;
                gl.Uniform2f(self.postprocess_uniforms.magnifier_center, cx, 1.0 - cy);
                gl.Uniform1f(
                    self.postprocess_uniforms.magnifier_radius,
                    self.magnifier_radius,
                );
                gl.Uniform1f(
                    self.postprocess_uniforms.magnifier_zoom,
                    self.magnifier_zoom,
                );
            }
            gl.Uniform1i(
                self.postprocess_uniforms.colorblind_mode,
                if colors { self.colorblind_mode } else { 0 },
            );
            gl.Uniform1i(
                self.postprocess_uniforms.hdr_enabled,
                i32::from(colors && self.hdr_enabled),
            );
            gl.Uniform1f(self.postprocess_uniforms.hdr_peak_nits, self.hdr_peak_nits);
            gl.Uniform1i(
                self.postprocess_uniforms.tone_mapping_method,
                self.tone_mapping_method,
            );
            gl.Uniform1i(
                self.postprocess_uniforms.scene_linear,
                i32::from(scene_linear),
            );

            gl.ActiveTexture(ffi::TEXTURE0);
            gl.BindTexture(ffi::TEXTURE_2D, self.postprocess_texture);
            gl.BindVertexArray(self.quad_vao);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);

            gl.BindVertexArray(0);
            gl.UseProgram(0);
        }
    }

    /// Capture screenshot of the composited output to a PNG file.
    #[allow(dead_code)]
    pub(crate) fn capture_screenshot(&self, gl: &ffi::Gles2, path: &std::path::Path) -> bool {
        unsafe {
            let w = self.screen_w;
            let h = self.screen_h;
            let mut pixels = vec![0u8; (w * h * 4) as usize];

            gl.BindFramebuffer(ffi::FRAMEBUFFER, self.output_fbo);
            gl.ReadPixels(
                0,
                0,
                w as i32,
                h as i32,
                ffi::RGBA,
                ffi::UNSIGNED_BYTE,
                pixels.as_mut_ptr() as *mut _,
            );

            // Flip vertically (OpenGL has origin at bottom-left)
            let row_size = (w * 4) as usize;
            let mut flipped = vec![0u8; pixels.len()];
            for y in 0..h as usize {
                let src_row = (h as usize - 1 - y) * row_size;
                let dst_row = y * row_size;
                flipped[dst_row..dst_row + row_size]
                    .copy_from_slice(&pixels[src_row..src_row + row_size]);
            }

            // Save as PNG
            if let Ok(file) = std::fs::File::create(path) {
                let writer = std::io::BufWriter::new(file);
                let mut encoder = png::Encoder::new(writer, w, h);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                if let Ok(mut writer) = encoder.write_header() {
                    let _ = writer.write_image_data(&flipped);
                    return true;
                }
            }
        }
        false
    }

    /// Capture a region screenshot
    #[allow(dead_code)]
    pub(crate) fn capture_screenshot_region(
        &self,
        gl: &ffi::Gles2,
        path: &std::path::Path,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
    ) -> bool {
        unsafe {
            let mut pixels = vec![0u8; (w * h * 4) as usize];

            gl.BindFramebuffer(ffi::FRAMEBUFFER, self.output_fbo);
            // Convert top-left origin y to OpenGL bottom-left origin
            let gl_y = self.screen_h as i32 - y - h as i32;
            gl.ReadPixels(
                x,
                gl_y,
                w as i32,
                h as i32,
                ffi::RGBA,
                ffi::UNSIGNED_BYTE,
                pixels.as_mut_ptr() as *mut _,
            );

            // Flip vertically
            let row_size = (w * 4) as usize;
            let mut flipped = vec![0u8; pixels.len()];
            for row in 0..h as usize {
                let src_row = (h as usize - 1 - row) * row_size;
                let dst_row = row * row_size;
                flipped[dst_row..dst_row + row_size]
                    .copy_from_slice(&pixels[src_row..src_row + row_size]);
            }

            if let Ok(file) = std::fs::File::create(path) {
                let writer = std::io::BufWriter::new(file);
                let mut encoder = png::Encoder::new(writer, w, h);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                if let Ok(mut writer) = encoder.write_header() {
                    let _ = writer.write_image_data(&flipped);
                    return true;
                }
            }
        }
        false
    }

    /// Capture a window thumbnail (downsized to max_size)
    #[allow(dead_code)]
    pub(crate) fn capture_window_thumbnail(
        &self,
        gl: &ffi::Gles2,
        window: u64,
        max_size: u32,
    ) -> Option<(Vec<u8>, u32, u32)> {
        let win = self.windows.get(&window)?;
        let tex = win.gl_texture?;
        let w = win.width;
        let h = win.height;
        if w == 0 || h == 0 {
            return None;
        }

        // Calculate thumbnail size maintaining aspect ratio
        let (thumb_w, thumb_h) = if w > h {
            let tw = max_size.min(w);
            let th = (tw as f32 * h as f32 / w as f32) as u32;
            (tw, th.max(1))
        } else {
            let th = max_size.min(h);
            let tw = (th as f32 * w as f32 / h as f32) as u32;
            (tw.max(1), th)
        };

        unsafe {
            // Create temporary FBO for thumbnail
            let mut tmp_fbo = 0u32;
            let mut tmp_tex = 0u32;
            gl.GenTextures(1, &mut tmp_tex);
            gl.BindTexture(ffi::TEXTURE_2D, tmp_tex);
            gl.TexImage2D(
                ffi::TEXTURE_2D,
                0,
                ffi::RGBA8 as i32,
                thumb_w as i32,
                thumb_h as i32,
                0,
                ffi::RGBA,
                ffi::UNSIGNED_BYTE,
                std::ptr::null(),
            );
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);

            gl.GenFramebuffers(1, &mut tmp_fbo);
            gl.BindFramebuffer(ffi::FRAMEBUFFER, tmp_fbo);
            gl.FramebufferTexture2D(
                ffi::FRAMEBUFFER,
                ffi::COLOR_ATTACHMENT0,
                ffi::TEXTURE_2D,
                tmp_tex,
                0,
            );

            // Render window texture to thumbnail FBO
            gl.Viewport(0, 0, thumb_w as i32, thumb_h as i32);
            gl.ClearColor(0.0, 0.0, 0.0, 0.0);
            gl.Clear(ffi::COLOR_BUFFER_BIT);

            gl.UseProgram(self.program);
            let proj = ortho(0.0, thumb_w as f32, thumb_h as f32, 0.0);
            gl.UniformMatrix4fv(
                self.win_uniforms.projection,
                1,
                ffi::FALSE as u8,
                proj.as_ptr(),
            );
            gl.Uniform4f(
                self.win_uniforms.rect,
                0.0,
                0.0,
                thumb_w as f32,
                thumb_h as f32,
            );
            gl.Uniform1f(self.win_uniforms.opacity, 1.0);
            gl.Uniform1f(self.win_uniforms.radius, 0.0);
            gl.Uniform2f(self.win_uniforms.size, thumb_w as f32, thumb_h as f32);
            gl.Uniform1f(self.win_uniforms.dim, 1.0);
            gl.Uniform4f(self.win_uniforms.uv_rect, 0.0, 0.0, 1.0, 1.0);
            gl.Uniform1f(self.win_uniforms.ripple_progress, -1.0);
            gl.Uniform1f(self.win_uniforms.ripple_amplitude, 0.0);

            gl.ActiveTexture(ffi::TEXTURE0);
            gl.BindTexture(ffi::TEXTURE_2D, tex);
            gl.Uniform1i(self.win_uniforms.texture, 0);

            gl.BindVertexArray(self.quad_vao);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);

            // Read pixels
            let mut pixels = vec![0u8; (thumb_w * thumb_h * 4) as usize];
            gl.ReadPixels(
                0,
                0,
                thumb_w as i32,
                thumb_h as i32,
                ffi::RGBA,
                ffi::UNSIGNED_BYTE,
                pixels.as_mut_ptr() as *mut _,
            );

            // Cleanup temp resources
            gl.DeleteFramebuffers(1, &tmp_fbo);
            gl.DeleteTextures(1, &tmp_tex);

            // Restore output FBO
            gl.BindFramebuffer(ffi::FRAMEBUFFER, self.output_fbo);
            gl.Viewport(0, 0, self.screen_w as i32, self.screen_h as i32);

            // Flip Y
            let row_size = (thumb_w * 4) as usize;
            let mut flipped = vec![0u8; pixels.len()];
            for row in 0..thumb_h as usize {
                let src = (thumb_h as usize - 1 - row) * row_size;
                let dst = row * row_size;
                flipped[dst..dst + row_size].copy_from_slice(&pixels[src..src + row_size]);
            }

            Some((flipped, thumb_w, thumb_h))
        }
    }
}
