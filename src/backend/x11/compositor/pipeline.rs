use super::*;

/// Match the final drawable, after color processing. GLX/EGL selection
/// requests minimum component sizes and an HDR setting can change without
/// replacing the drawable. Query the actual attachment only on allocation.
pub(super) unsafe fn create_presented_scene_target(
    gl: &glow::Context,
    w: u32,
    h: u32,
) -> Result<(glow::Framebuffer, glow::Texture), String> {
    unsafe {
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        let back = if gl.version().is_embedded {
            glow::BACK
        } else if gl.get_parameter_bool(glow::DOUBLEBUFFER) {
            glow::BACK_LEFT
        } else {
            glow::FRONT_LEFT
        };
        let ten_bit = requires_ten_bit(gl, back);
        log::debug!("compositor: presented scene {w}x{h} ten_bit={ten_bit}");
        allocate_capture_target(gl, w, h, "presented_scene", ten_bit)
    }
}

/// Keep the wide target if any channel is wide or precision is unknown.
unsafe fn requires_ten_bit(gl: &glow::Context, attachment: u32) -> bool {
    [
        glow::FRAMEBUFFER_ATTACHMENT_RED_SIZE,
        glow::FRAMEBUFFER_ATTACHMENT_GREEN_SIZE,
        glow::FRAMEBUFFER_ATTACHMENT_BLUE_SIZE,
    ]
    .into_iter()
    .any(|component| unsafe {
        gl.get_framebuffer_attachment_parameter_i32(glow::FRAMEBUFFER, attachment, component) != 8
    })
}

/// A presented image never depends on back buffer contents after a swap.
/// Preserve the caller's scissor enable and box across both full and partial copies.
pub(super) unsafe fn copy_presented_scene(
    gl: &glow::Context,
    destination: glow::Framebuffer,
    (x, y, width, height): (i32, i32, i32, i32),
) {
    unsafe {
        let scissor_enabled = gl.is_enabled(glow::SCISSOR_TEST);
        if scissor_enabled {
            gl.disable(glow::SCISSOR_TEST);
        }
        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(destination));
        gl.blit_framebuffer(
            x,
            y,
            x + width,
            y + height,
            x,
            y,
            x + width,
            y + height,
            glow::COLOR_BUFFER_BIT,
            glow::NEAREST,
        );
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        if scissor_enabled {
            gl.enable(glow::SCISSOR_TEST);
        }
    }
}

unsafe fn allocate_capture_target(
    gl: &glow::Context,
    w: u32,
    h: u32,
    label: &str,
    ten_bit: bool,
) -> Result<(glow::Framebuffer, glow::Texture), String> {
    let (internal_format, data_type) = if ten_bit {
        (glow::RGB10_A2, glow::UNSIGNED_INT_2_10_10_10_REV)
    } else {
        (glow::RGBA8, glow::UNSIGNED_BYTE)
    };
    unsafe {
        let tex = gl
            .create_texture()
            .map_err(|e| format!("{label} tex: {e}"))?;
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            internal_format as i32,
            w as i32,
            h as i32,
            0,
            glow::RGBA,
            data_type,
            glow::PixelUnpackData::Slice(None),
        );
        for (name, value) in [
            (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
            (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
            (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, name, value as i32);
        }

        let fbo = match gl.create_framebuffer() {
            Ok(fbo) => fbo,
            Err(error) => {
                gl.bind_texture(glow::TEXTURE_2D, None);
                gl.delete_texture(tex);
                return Err(format!("{label}: {error}"));
            }
        };
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(tex),
            0,
        );
        let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
        if status != glow::FRAMEBUFFER_COMPLETE {
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.delete_framebuffer(fbo);
            gl.delete_texture(tex);
            return Err(format!(
                "{label} incomplete (format=0x{internal_format:04x}, status=0x{status:04x})"
            ));
        }
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        gl.bind_texture(glow::TEXTURE_2D, None);
        Ok((fbo, tex))
    }
}

#[cfg(all(test, feature = "wayland-backends"))]
pub(crate) fn check_presented_scene_for_test(gl: &glow::Context) {
    // The test pbuffer has 8-bit RGBA channels. Choose an alpha that cannot
    // survive RGB10_A2 and distinct red/blue values to catch a BGRA swap.
    unsafe {
        let (snapshot, texture) = create_presented_scene_target(gl, 8, 4).unwrap();
        gl.disable(glow::DITHER);
        gl.clear_color(17. / 255., 68. / 255., 239. / 255., 119. / 255.);
        gl.clear(glow::COLOR_BUFFER_BIT);
        gl.scissor(1, 0, 1, 1);
        gl.enable(glow::SCISSOR_TEST);
        copy_presented_scene(gl, snapshot, (0, 0, 8, 4));
        assert!(gl.is_enabled(glow::SCISSOR_TEST));
        gl.disable(glow::SCISSOR_TEST);
        gl.clear_color(1., 0., 0., 1.);
        gl.clear(glow::COLOR_BUFFER_BIT);
        copy_presented_scene(gl, snapshot, (2, 1, 4, 2));
        assert!(!gl.is_enabled(glow::SCISSOR_TEST));
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(snapshot));
        assert!(!requires_ten_bit(gl, glow::COLOR_ATTACHMENT0));
        let mut pixels = [0; 8 * 4 * 4];
        gl.read_pixels(
            0,
            0,
            8,
            4,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelPackData::Slice(Some(&mut pixels)),
        );
        for (i, got) in pixels.chunks_exact(4).enumerate() {
            let (x, y) = (i % 8, i / 8);
            let want = if (2..6).contains(&x) && (1..3).contains(&y) {
                [255, 0, 0, 255]
            } else {
                [17, 68, 239, 119]
            };
            assert_eq!(got, want, "snapshot pixel ({x}, {y})");
        }
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        gl.delete_framebuffer(snapshot);
        gl.delete_texture(texture);

        // A wide source must keep the original 10-bit allocation path.
        let (hdr, texture) = allocate_capture_target(gl, 8, 4, "test_hdr", true).unwrap();
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(hdr));
        assert!(requires_ten_bit(gl, glow::COLOR_ATTACHMENT0));
        assert_eq!(
            gl.get_framebuffer_attachment_parameter_i32(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::FRAMEBUFFER_ATTACHMENT_RED_SIZE
            ),
            10
        );
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        gl.delete_framebuffer(hdr);
        gl.delete_texture(texture);
        assert_eq!(gl.get_error(), glow::NO_ERROR);
    }
}

impl<C: CompositorConnection> Compositor<C> {
    /// Create the dual Kawase blur FBO mipmap chain.
    /// Each level is half the size of the previous.
    pub(super) unsafe fn create_blur_fbos(
        gl: &glow::Context,
        w: u32,
        h: u32,
        levels: u32,
    ) -> Vec<BlurFboLevel> {
        let levels = levels.clamp(1, 6);
        let mut fbos = Vec::new();
        let mut cur_w = w / 2;
        let mut cur_h = h / 2;
        unsafe {
            for _ in 0..levels {
                if cur_w == 0 {
                    cur_w = 1;
                }
                if cur_h == 0 {
                    cur_h = 1;
                }
                let tex = match gl.create_texture() {
                    Ok(t) => t,
                    Err(_) => break,
                };
                gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                // Use 10-bit internal format for reduced banding (HDR-ready pipeline)
                // GL_RGB10_A2 = 10 bits per RGB channel + 2 bits alpha = 32 bits total
                const GL_RGB10_A2: u32 = 0x8059;
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    GL_RGB10_A2 as i32,
                    cur_w as i32,
                    cur_h as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_INT_2_10_10_10_REV,
                    glow::PixelUnpackData::Slice(None),
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_MIN_FILTER,
                    glow::LINEAR as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_MAG_FILTER,
                    glow::LINEAR as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_WRAP_S,
                    glow::CLAMP_TO_EDGE as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_WRAP_T,
                    glow::CLAMP_TO_EDGE as i32,
                );

                let fbo = match gl.create_framebuffer() {
                    Ok(f) => f,
                    Err(_) => {
                        gl.delete_texture(tex);
                        break;
                    }
                };
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
                gl.framebuffer_texture_2d(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(tex),
                    0,
                );

                fbos.push(BlurFboLevel {
                    fbo,
                    texture: tex,
                    w: cur_w,
                    h: cur_h,
                });
                cur_w /= 2;
                cur_h /= 2;
            }
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
        log::info!("compositor: created {} blur FBO levels", fbos.len());
        fbos
    }

    /// Create the scene capture FBO used as blur source.
    pub(super) unsafe fn create_scene_fbo(
        gl: &glow::Context,
        w: u32,
        h: u32,
    ) -> Result<(glow::Framebuffer, glow::Texture), String> {
        unsafe { allocate_capture_target(gl, w, h, "scene_fbo", true) }
    }

    /// Create the recording capture FBO.
    ///
    /// Deliberately 8-bit RGBA rather than the scene FBO's 10-bit format. The
    /// recording reads this target back as `RGBA`/`UNSIGNED_BYTE`, and asking a
    /// driver to read 8-bit bytes out of an `RGB10_A2` attachment takes it off
    /// the fast path: the readback stops being a straight DMA of the
    /// attachment's own layout and becomes a per-pixel format conversion,
    /// measured at roughly four times the cost of a matching-format read. The
    /// output is an 8-bit H.264 stream, so the extra two bits per channel were
    /// being paid for and then discarded.
    pub(super) unsafe fn create_recording_fbo(
        gl: &glow::Context,
        w: u32,
        h: u32,
    ) -> Result<(glow::Framebuffer, glow::Texture), String> {
        unsafe { allocate_capture_target(gl, w, h, "recording_fbo", false) }
    }

    /// Capture the current framebuffer into scene_fbo, then run dual Kawase blur passes.
    /// `source_fbo` specifies which FBO to read from (None = default back buffer).
    pub(super) fn run_blur_passes_from_fbo(
        &self,
        source_fbo: Option<glow::Framebuffer>,
        max_levels: usize,
    ) -> Option<glow::Texture> {
        self.diag_blur_passes_from_fbo(source_fbo, max_levels, None)
    }

    pub(super) fn diag_blur_passes_from_fbo(
        &self,
        source_fbo: Option<glow::Framebuffer>,
        max_levels: usize,
        roi: Option<&super::diag_frame_glass_roi::Plan>,
    ) -> Option<glow::Texture> {
        let (scene_fbo, scene_tex) = self.scene_fbo.as_ref()?;
        if self.blur_fbos.is_empty() {
            return None;
        }
        let levels = max_levels.min(self.blur_fbos.len()).max(1);

        unsafe {
            // Offscreen filter passes replace every destination pixel.  Leaving
            // premultiplied-alpha blending enabled can retain stale FBO content
            // when the captured scene contains transparency.
            let blend_enabled = self.gl.is_enabled(glow::BLEND);
            if blend_enabled {
                self.gl.disable(glow::BLEND);
            }

            let previous_scissor = self.gl.is_enabled(glow::SCISSOR_TEST);
            let mut scissor_box = [0; 4];
            if roi.is_some() {
                self.gl.get_parameter_i32_slice(glow::SCISSOR_BOX, &mut scissor_box);
                self.gl.enable(glow::SCISSOR_TEST);
            }
            let clip = |rect: super::diag_frame_glass_roi::Rect| {
                let [x, y, right, top] = rect.0.map(|n| n as i32);
                self.gl.scissor(x, y, right - x, top - y);
            };
            if let Some(roi) = roi {
                clip(roi.down[0]);
            }

            // Copy current framebuffer to scene FBO
            self.gl.bind_framebuffer(glow::READ_FRAMEBUFFER, source_fbo);
            self.gl
                .bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(*scene_fbo));
            self.gl.blit_framebuffer(
                0,
                0,
                self.screen_w as i32,
                self.screen_h as i32,
                0,
                0,
                self.screen_w as i32,
                self.screen_h as i32,
                glow::COLOR_BUFFER_BIT,
                glow::LINEAR,
            );

            // === Downsample passes ===
            self.gl.use_program(Some(self.blur_down_program));
            self.gl
                .uniform_1_i32(self.blur_down_uniforms.texture.as_ref(), 0);
            self.gl.bind_vertex_array(Some(self.quad_vao));

            let mut src_tex = *scene_tex;
            let mut src_w = self.screen_w;
            let mut src_h = self.screen_h;

            for (index, level) in self.blur_fbos[..levels].iter().enumerate() {
                if let Some(roi) = roi {
                    clip(roi.down[index + 1]);
                }
                self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(level.fbo));
                self.gl.viewport(0, 0, level.w as i32, level.h as i32);

                let hp_proj = ortho(0.0, level.w as f32, level.h as f32, 0.0, -1.0, 1.0);
                self.gl.uniform_matrix_4_f32_slice(
                    self.blur_down_uniforms.projection.as_ref(),
                    false,
                    &hp_proj,
                );
                self.gl.uniform_4_f32(
                    self.blur_down_uniforms.rect.as_ref(),
                    0.0,
                    0.0,
                    level.w as f32,
                    level.h as f32,
                );
                self.gl.uniform_2_f32(
                    self.blur_down_uniforms.halfpixel.as_ref(),
                    0.5 / src_w as f32,
                    0.5 / src_h as f32,
                );

                self.gl.active_texture(glow::TEXTURE0);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(src_tex));
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

                src_tex = level.texture;
                src_w = level.w;
                src_h = level.h;
            }

            // === Upsample passes ===
            self.gl.use_program(Some(self.blur_up_program));
            self.gl
                .uniform_1_i32(self.blur_up_uniforms.texture.as_ref(), 0);

            // Upsample from smallest to largest (reverse order, stopping before the last)
            for i in (0..levels - 1).rev() {
                if let Some(roi) = roi {
                    clip(roi.up[i + 1].expect("validated ROI includes all upsample passes"));
                }
                let target = &self.blur_fbos[i];
                let source_tex = if i + 1 < self.blur_fbos.len() {
                    self.blur_fbos[i + 1].texture
                } else {
                    src_tex
                };

                self.gl
                    .bind_framebuffer(glow::FRAMEBUFFER, Some(target.fbo));
                self.gl.viewport(0, 0, target.w as i32, target.h as i32);

                let hp_proj = ortho(0.0, target.w as f32, target.h as f32, 0.0, -1.0, 1.0);
                self.gl.uniform_matrix_4_f32_slice(
                    self.blur_up_uniforms.projection.as_ref(),
                    false,
                    &hp_proj,
                );
                self.gl.uniform_4_f32(
                    self.blur_up_uniforms.rect.as_ref(),
                    0.0,
                    0.0,
                    target.w as f32,
                    target.h as f32,
                );

                let src_level = &self.blur_fbos[i + 1];
                self.gl.uniform_2_f32(
                    self.blur_up_uniforms.halfpixel.as_ref(),
                    0.5 / src_level.w as f32,
                    0.5 / src_level.h as f32,
                );

                self.gl.active_texture(glow::TEXTURE0);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(source_tex));
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }

            if roi.is_some() {
                let [x, y, width, height] = scissor_box;
                self.gl.scissor(x, y, width, height);
                if !previous_scissor {
                    self.gl.disable(glow::SCISSOR_TEST);
                }
            }

            // Bind back to default framebuffer
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            self.gl
                .viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
            if blend_enabled {
                self.gl.enable(glow::BLEND);
            }
        }

        // Return the first (largest) blur level texture as the blurred result
        Some(self.blur_fbos[0].texture)
    }
}
