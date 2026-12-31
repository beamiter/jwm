use super::*;
use crate::backend::compositor_common::math::mat4_mul;
use crate::backend::compositor_common::prism::{
    MAX_PRISM_SIDES, OverviewScene, PrismCamera, PrismKind, PrismPiece, build_prism_pieces,
    cap_alpha, face_alpha, max_title_texture_width, mirror_matrix, overview_accent,
};
use crate::backend::compositor_common::ui_theme;
use crate::backend::compositor_font;
use crate::backend::wayland_udev::color_pipeline::ColorTransform;
use smithay::backend::renderer::gles::ffi;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrismEntryAvailability {
    Live,
    MissingWindow,
    MissingTexture,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrismFillerReason {
    Unoccupied,
    MissingWindow,
    MissingTexture,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrismFaceSource {
    Live {
        entry_index: usize,
    },
    Filler {
        entry_index: Option<usize>,
        reason: PrismFillerReason,
    },
}

#[derive(Clone, Copy)]
struct OverviewPrismPass {
    accent: [f32; 3],
    spin: f32,
    reflection: bool,
    floor_y: f32,
}

#[derive(Default)]
struct OverviewPrismDrawStats {
    live_faces: usize,
    filler_faces: usize,
    caps: usize,
    missing_windows: usize,
    missing_textures: usize,
    unoccupied: usize,
}

/// Resolve every geometric face slot to either live window content or an
/// explicit filler. The returned vector is always exactly `sides` long, so a
/// transiently missing surface can never turn the solid back into an open fan.
fn prism_face_plan(sides: usize, availability: &[PrismEntryAvailability]) -> Vec<PrismFaceSource> {
    (0..sides)
        .map(|slot| match availability.get(slot).copied() {
            Some(PrismEntryAvailability::Live) => PrismFaceSource::Live { entry_index: slot },
            Some(PrismEntryAvailability::MissingWindow) => PrismFaceSource::Filler {
                entry_index: Some(slot),
                reason: PrismFillerReason::MissingWindow,
            },
            Some(PrismEntryAvailability::MissingTexture) => PrismFaceSource::Filler {
                entry_index: Some(slot),
                reason: PrismFillerReason::MissingTexture,
            },
            None => PrismFaceSource::Filler {
                entry_index: None,
                reason: PrismFillerReason::Unoccupied,
            },
        })
        .collect()
}

/// Defensive renderer-side bound for callers that have not already applied
/// the overview policy's six-window sliding subset.
pub(super) fn prism_entry_range(
    entry_count: usize,
    selected_index: usize,
) -> std::ops::Range<usize> {
    if entry_count <= MAX_PRISM_SIDES {
        return 0..entry_count;
    }

    let selected_index = selected_index.min(entry_count - 1);
    let start = selected_index
        .saturating_sub(MAX_PRISM_SIDES / 2)
        .min(entry_count - MAX_PRISM_SIDES);
    start..start + MAX_PRISM_SIDES
}

#[derive(Debug, Clone, PartialEq)]
struct OverviewStripWindowSegment {
    y_ratio: f32,
    height_ratio: f32,
    focused: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct OverviewStripSegment {
    x_ratio: f32,
    width_ratio: f32,
    focused: bool,
    windows: Vec<OverviewStripWindowSegment>,
}

fn overview_strip_segments(entries: &[OverviewEntry]) -> Vec<OverviewStripSegment> {
    let mut segments: Vec<OverviewStripSegment> = Vec::new();

    for entry in entries {
        let x_ratio = entry.x.clamp(0.0, 1.0);
        let width_ratio = entry.w.clamp(0.0, 1.0 - x_ratio);
        if width_ratio <= 0.0001 {
            continue;
        }

        let window = OverviewStripWindowSegment {
            y_ratio: entry.y.clamp(0.0, 1.0),
            height_ratio: entry.h.clamp(0.0, 1.0).max(0.0001),
            focused: entry.focused,
        };

        if let Some(segment) = segments.iter_mut().find(|segment| {
            (segment.x_ratio - x_ratio).abs() < 0.0005
                && (segment.width_ratio - width_ratio).abs() < 0.0005
        }) {
            segment.focused |= entry.focused;
            segment.windows.push(window);
        } else {
            segments.push(OverviewStripSegment {
                x_ratio,
                width_ratio,
                focused: entry.focused,
                windows: vec![window],
            });
        }
    }

    segments.sort_by(|a, b| {
        a.x_ratio
            .partial_cmp(&b.x_ratio)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    segments
}

// ---------------------------------------------------------------------------
// Implementation
// ---------------------------------------------------------------------------

impl WaylandCompositor {
    /// Create GL textures for overview entry titles.
    /// Stores (texture, width, height) triples in `self.overview_title_textures`.
    ///
    /// Titles use the same face, size and ink as the tab strip's titles, so an
    /// overview label reads as part of the same UI rather than a separate
    /// overlay with its own typography.
    pub(crate) fn create_overview_title_textures(&mut self, gl: &ffi::Gles2) {
        self.clear_overview_textures(gl);

        let ui = ui_theme::palette();
        let config = crate::config::CONFIG.load();
        let font = config.system_ui_font();
        let size = compositor_font::ui_font_pixel_size(font);
        let max_label_width = max_title_texture_width(self.overview_monitor.2.max(1));
        let mut textures = Vec::with_capacity(self.overview_entries.len());

        for entry in &self.overview_entries {
            let text = compositor_font::fit_ui_text(&entry.title, font, size, max_label_width);
            let mut uploaded = (0u32, 0u32, 0u32);
            if !text.is_empty() {
                let (pixels, w, h) =
                    compositor_font::render_ui_text_to_rgba(&text, font, size, ui.title_ink);
                if w != 0 && h != 0 {
                    let mut tex = 0u32;
                    unsafe {
                        gl.GenTextures(1, &mut tex);
                        gl.BindTexture(ffi::TEXTURE_2D, tex);
                        gl.TexParameteri(
                            ffi::TEXTURE_2D,
                            ffi::TEXTURE_MIN_FILTER,
                            ffi::LINEAR as i32,
                        );
                        gl.TexParameteri(
                            ffi::TEXTURE_2D,
                            ffi::TEXTURE_MAG_FILTER,
                            ffi::LINEAR as i32,
                        );
                        gl.TexParameteri(
                            ffi::TEXTURE_2D,
                            ffi::TEXTURE_WRAP_S,
                            ffi::CLAMP_TO_EDGE as i32,
                        );
                        gl.TexParameteri(
                            ffi::TEXTURE_2D,
                            ffi::TEXTURE_WRAP_T,
                            ffi::CLAMP_TO_EDGE as i32,
                        );
                        gl.TexImage2D(
                            ffi::TEXTURE_2D,
                            0,
                            ffi::RGBA as i32,
                            w as i32,
                            h as i32,
                            0,
                            ffi::RGBA,
                            ffi::UNSIGNED_BYTE,
                            pixels.as_ptr() as *const _,
                        );
                    }
                    uploaded = (tex, w, h);
                }
            }
            textures.push(uploaded);
        }

        self.overview_title_textures = textures;
        self.overview_titles_dirty = false;
    }

    fn render_overview_scroll_strip(
        &self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        segments: &[OverviewStripSegment],
        scene_linear_output: bool,
    ) {
        if segments.is_empty() {
            return;
        }

        let (mon_x, mon_y, mon_w, mon_h) = self.overview_monitor;
        let mw = mon_w.max(1) as f32;
        let mh = mon_h.max(1) as f32;
        let margin = if mw < 8.0 * 24.0 {
            (mw * 0.055).clamp(1.0, (mw * 0.12).max(1.0))
        } else {
            (mw * 0.055).clamp(24.0, 72.0)
        };
        let strip_x = mon_x as f32 + margin;
        let strip_w = (mw - margin * 2.0).max(1.0);
        let strip_h = if mh < 8.0 * 12.0 {
            12.0_f32.min(mh * 0.08).max(2.0)
        } else {
            12.0
        };
        let strip_y = mon_y as f32
            + if mh < 34.0 + strip_h {
                (mh - strip_h - margin).max(0.0)
            } else {
                (mh - 34.0).max(0.0)
            };
        let opacity = self.overview_opacity.clamp(0.0, 1.0);
        let [r, g, b] = overview_accent();

        unsafe {
            gl.Disable(ffi::SCISSOR_TEST);
            gl.Viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
            gl.UseProgram(self.border_program);
            gl.Uniform1i(
                self.border_uniforms.scene_linear,
                i32::from(scene_linear_output),
            );
            gl.UniformMatrix4fv(
                self.border_uniforms.projection,
                1,
                ffi::FALSE as u8,
                projection.as_ptr(),
            );
            gl.BindVertexArray(self.quad_vao);

            self.draw_overview_strip_rect(
                gl,
                strip_x,
                strip_y,
                strip_w,
                strip_h,
                6.0,
                [0.02, 0.025, 0.035, 0.48 * opacity],
            );

            let gap = 3.0f32.min(strip_w / 80.0);
            for segment in segments {
                let x = strip_x + segment.x_ratio * strip_w + gap * 0.5;
                let w = (segment.width_ratio * strip_w - gap).max(1.0);
                if w <= 1.0 {
                    continue;
                }

                let color = if segment.focused {
                    [r, g, b, 0.88 * opacity]
                } else {
                    [0.30, 0.36, 0.46, 0.72 * opacity]
                };
                self.draw_overview_strip_rect(gl, x, strip_y + 2.0, w, strip_h - 4.0, 4.0, color);

                if segment.windows.len() > 1 {
                    for window in &segment.windows {
                        let wx = x + window.y_ratio * w + 0.75;
                        let ww = (window.height_ratio * w - 1.5).max(1.0);
                        let tick_color = if window.focused {
                            [0.92, 0.97, 1.0, 0.95 * opacity]
                        } else {
                            [0.78, 0.84, 0.92, 0.62 * opacity]
                        };
                        self.draw_overview_strip_rect(
                            gl,
                            wx,
                            strip_y + 4.0,
                            ww,
                            strip_h - 8.0,
                            2.0,
                            tick_color,
                        );
                    }
                }
            }
        }
    }

    fn draw_overview_strip_rect(
        &self,
        gl: &ffi::Gles2,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        color: [f32; 4],
    ) {
        if w <= 0.0 || h <= 0.0 || color[3] <= 0.0 {
            return;
        }

        unsafe {
            gl.Uniform4f(self.border_uniforms.rect, x, y, w, h);
            gl.Uniform4f(
                self.border_uniforms.border_color,
                color[0],
                color[1],
                color[2],
                color[3],
            );
            gl.Uniform2f(self.border_uniforms.size, w, h);
            let radius = radius.min(w * 0.5).min(h * 0.5);
            gl.Uniform1f(self.border_uniforms.radius, radius);
            gl.Uniform1f(self.border_uniforms.radius_top, radius);
            gl.Uniform1f(self.border_uniforms.border_width, w.max(h));
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
        }
    }

    pub(super) fn upload_overview_color_transform(
        &self,
        gl: &ffi::Gles2,
        transform: Option<&ColorTransform>,
    ) {
        unsafe {
            if let Some(transform) = transform {
                let matrix = transform.matrix_column_major();
                gl.Uniform1i(self.cube_uniforms.color_managed, 1);
                gl.UniformMatrix3fv(
                    self.cube_uniforms.color_matrix,
                    1,
                    ffi::FALSE,
                    matrix.as_ptr(),
                );
                gl.Uniform1i(
                    self.cube_uniforms.decode_tf,
                    transform.inverse_eotf.shader_id(),
                );
                gl.Uniform1f(
                    self.cube_uniforms.decode_gamma,
                    transform.inverse_eotf.gamma_for_shader(),
                );
                gl.Uniform1i(
                    self.cube_uniforms.encode_tf,
                    transform.forward_eotf.shader_id(),
                );
                gl.Uniform1f(
                    self.cube_uniforms.encode_gamma,
                    transform.forward_eotf.gamma_for_shader(),
                );
            } else {
                gl.Uniform1i(self.cube_uniforms.color_managed, 0);
            }
        }
    }

    /// Draw one independently depth-sorted prism pass. The reflection and the
    /// solid each call this with pieces built from their own model transform;
    /// faces and caps remain interleaved in the shared painter order.
    #[allow(clippy::too_many_arguments)]
    fn draw_overview_prism_pass(
        &self,
        gl: &ffi::Gles2,
        camera: &PrismCamera,
        pieces: &[PrismPiece],
        face_plan: &[PrismFaceSource],
        selected_idx: usize,
        anim_scale: f32,
        scene_linear_output: bool,
        pass: OverviewPrismPass,
    ) -> OverviewPrismDrawStats {
        let mut stats = OverviewPrismDrawStats::default();
        // The reflection is a floor hint, not an independently entering
        // object. Suppressing the tiny early/late copy also saves both passes'
        // worth of texture binds during the least visible animation frames.
        if pass.reflection && anim_scale < 0.35 {
            return stats;
        }

        unsafe {
            gl.UseProgram(self.cube_program);
            gl.Uniform1f(self.cube_uniforms.aspect, camera.face_aspect);
            gl.Uniform3f(
                self.cube_uniforms.camera,
                camera.eye[0],
                camera.eye[1],
                camera.eye[2],
            );
            gl.Uniform1f(self.cube_uniforms.edge, 1.0);
            gl.Uniform1f(self.cube_uniforms.lit, 1.0);
            gl.Uniform1i(
                self.cube_uniforms.scene_linear,
                i32::from(scene_linear_output),
            );
            gl.Uniform1i(self.cube_uniforms.texture, 0);
            gl.Uniform1i(self.cube_uniforms.reflection, i32::from(pass.reflection));
            gl.Uniform1f(self.cube_uniforms.floor_y, pass.floor_y);

            gl.UseProgram(self.overview_cap_program);
            gl.Uniform1f(self.overview_cap_uniforms.radius, camera.circumradius);
            gl.Uniform1f(self.overview_cap_uniforms.sides, camera.sides as f32);
            gl.Uniform3f(
                self.overview_cap_uniforms.camera,
                camera.eye[0],
                camera.eye[1],
                camera.eye[2],
            );
            let [red, green, blue] = pass.accent;
            gl.Uniform3f(self.overview_cap_uniforms.accent, red, green, blue);
            gl.Uniform1i(
                self.overview_cap_uniforms.scene_linear,
                i32::from(scene_linear_output),
            );
            gl.Uniform1i(
                self.overview_cap_uniforms.reflection,
                i32::from(pass.reflection),
            );
            gl.Uniform1f(self.overview_cap_uniforms.floor_y, pass.floor_y);

            gl.ActiveTexture(ffi::TEXTURE0);
            gl.BindVertexArray(self.quad_vao);

            for piece in pieces {
                match piece.kind {
                    PrismKind::Face { slot } => {
                        // The reflection is a floor hint rather than a second
                        // translucent solid. Keep only surfaces presented to
                        // the camera, in their original sorted positions.
                        if pass.reflection && piece.facing <= 0.0 {
                            continue;
                        }

                        let alpha = face_alpha(piece.facing, pass.spin);
                        if alpha < 0.015 {
                            continue;
                        }
                        let source = face_plan[slot];
                        let entry_index = match source {
                            PrismFaceSource::Live { entry_index } => Some(entry_index),
                            PrismFaceSource::Filler { entry_index, .. } => entry_index,
                        };
                        let selected = entry_index == Some(selected_idx);
                        let brightness = if piece.facing > 0.0 {
                            0.70 + 0.30 * piece.facing
                        } else {
                            0.42
                        } * if pass.reflection { 0.90 } else { 1.0 };

                        gl.UseProgram(self.cube_program);
                        gl.UniformMatrix4fv(
                            self.cube_uniforms.mvp,
                            1,
                            ffi::FALSE as u8,
                            piece.mvp.as_ptr(),
                        );
                        gl.UniformMatrix4fv(
                            self.cube_uniforms.model,
                            1,
                            ffi::FALSE as u8,
                            piece.model.as_ptr(),
                        );
                        gl.Uniform1f(self.cube_uniforms.alpha, anim_scale * alpha);
                        gl.Uniform1f(self.cube_uniforms.brightness, brightness);
                        gl.Uniform4f(
                            self.cube_uniforms.accent,
                            red,
                            green,
                            blue,
                            if selected { 1.0 } else { 0.15 },
                        );
                        let mut desat: f32 = if selected {
                            0.0
                        } else if piece.facing > 0.0 {
                            0.30
                        } else {
                            0.65
                        };
                        if pass.reflection {
                            desat = (desat + 0.18).min(1.0);
                        }
                        gl.Uniform1f(self.cube_uniforms.desat, desat);

                        match source {
                            PrismFaceSource::Live { entry_index } => {
                                let entry = &self.overview_entries[entry_index];
                                let win = self
                                    .windows
                                    .get(&entry.window_id)
                                    .expect("live overview face must retain its window");
                                let texture = win
                                    .gl_texture
                                    .expect("live overview face must retain its texture");
                                let [cu, cv, cw, ch] = win.content_uv;
                                let (uv_x, uv_y, uv_w, uv_h) = if win.y_inverted {
                                    (cu, cv, cw, ch)
                                } else {
                                    (cu, cv + ch, cw, -ch)
                                };
                                gl.Uniform1i(self.cube_uniforms.filler, 0);
                                gl.Uniform1i(
                                    self.cube_uniforms.has_alpha,
                                    i32::from(win.has_alpha),
                                );
                                gl.Uniform4f(self.cube_uniforms.uv_rect, uv_x, uv_y, uv_w, uv_h);
                                self.upload_overview_color_transform(
                                    gl,
                                    win.color_transform.as_ref(),
                                );
                                self.bind_window_texture(gl, texture);
                                stats.live_faces += 1;
                            }
                            PrismFaceSource::Filler { reason, .. } => {
                                gl.Uniform1i(self.cube_uniforms.filler, 1);
                                gl.Uniform1i(self.cube_uniforms.has_alpha, 0);
                                gl.Uniform4f(self.cube_uniforms.uv_rect, 0.0, 0.0, 1.0, 1.0);
                                self.upload_overview_color_transform(gl, None);
                                gl.BindTexture(ffi::TEXTURE_2D, 0);
                                stats.filler_faces += 1;
                                match reason {
                                    PrismFillerReason::Unoccupied => stats.unoccupied += 1,
                                    PrismFillerReason::MissingWindow => stats.missing_windows += 1,
                                    PrismFillerReason::MissingTexture => {
                                        stats.missing_textures += 1
                                    }
                                }
                            }
                        }

                        self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                    }
                    PrismKind::Cap { top } => {
                        if piece.facing <= 0.02 {
                            continue;
                        }
                        gl.UseProgram(self.overview_cap_program);
                        gl.UniformMatrix4fv(
                            self.overview_cap_uniforms.mvp,
                            1,
                            ffi::FALSE as u8,
                            piece.mvp.as_ptr(),
                        );
                        gl.UniformMatrix4fv(
                            self.overview_cap_uniforms.model,
                            1,
                            ffi::FALSE as u8,
                            piece.model.as_ptr(),
                        );
                        gl.Uniform1f(self.overview_cap_uniforms.y, if top { 1.0 } else { -1.0 });
                        let (r, g, b) = if top {
                            (0.085, 0.105, 0.155)
                        } else {
                            (0.055, 0.065, 0.095)
                        };
                        gl.Uniform4f(
                            self.overview_cap_uniforms.color,
                            r,
                            g,
                            b,
                            cap_alpha(pass.spin) * anim_scale,
                        );
                        let vertices = i32::try_from(camera.sides).unwrap_or(6) + 2;
                        self.draw_arrays(gl, ffi::TRIANGLE_FAN, 0, vertices);
                        stats.caps += 1;
                    }
                }
            }
        }

        stats
    }

    /// Render the 3D prism carousel overview.
    ///
    /// Three through six windows form the matching regular solid (four is a
    /// real cube); one or two windows occupy the readable faces of a triangle.
    /// The selected face rotates to the front.
    pub(crate) fn render_overview(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear_output: bool,
    ) {
        if self.overview_opacity <= 0.0 {
            return;
        }

        let n = self.overview_entries.len();
        if n == 0 {
            return;
        }
        if self.overview_titles_dirty || self.overview_title_textures.len() != n {
            self.create_overview_title_textures(gl);
        }
        let strip_segments = overview_strip_segments(&self.overview_entries);

        unsafe {
            self.enable_premultiplied_blend(gl);
            // The shared `PrismPiece` order is the depth contract. Keep the
            // overlay independent of state left by a previous renderer pass.
            gl.Disable(ffi::DEPTH_TEST);
            gl.Disable(ffi::CULL_FACE);

            let (mon_x, mon_y, mon_w, mon_h) = self.overview_monitor;
            let mw = mon_w.max(1) as f32;
            let mh = mon_h.max(1) as f32;

            // ------------------------------------------------------------------
            // 1. Compute the shared solid and mirrored geometry
            // ------------------------------------------------------------------
            let anim_scale = self.overview_opacity.clamp(0.0, 1.0);
            let OverviewScene {
                camera,
                model: base_model,
                floor_y,
                ground,
                sky_angle,
                spin,
            } = self.overview_motion.scene(mw / mh, n, anim_scale);
            let sides = camera.sides;
            let mirrored_model = mat4_mul(&mirror_matrix(floor_y), &base_model);
            let accent = overview_accent();

            let selected_idx = self.overview_motion.selected();

            // Resolve every slot once; both passes reuse the same live/filler
            // decision while sorting their geometry independently.
            let availability: Vec<PrismEntryAvailability> = self
                .overview_entries
                .iter()
                .map(|entry| match self.windows.get(&entry.window_id) {
                    Some(window) if window.gl_texture.is_some() => PrismEntryAvailability::Live,
                    Some(_) => PrismEntryAvailability::MissingTexture,
                    None => PrismEntryAvailability::MissingWindow,
                })
                .collect();
            let mut face_plan = prism_face_plan(sides, &availability);
            if n == 2 {
                let other = 1 - selected_idx;
                face_plan.swap(other, self.overview_motion.slot(n, other));
            }
            let reflected_pieces = build_prism_pieces(&camera, &mirrored_model);
            let solid_pieces = build_prism_pieces(&camera, &base_model);

            // ------------------------------------------------------------------
            // 2. Static skydome, clipped to this monitor in output coordinates
            // ------------------------------------------------------------------
            let scissor_y = self.screen_h as i32 - (mon_y + mon_h as i32);
            gl.Enable(ffi::SCISSOR_TEST);
            gl.Scissor(mon_x, scissor_y, mon_w as i32, mon_h as i32);
            // VERTEX_SHADER consumes output-pixel rectangles and the full-output
            // projection, so a damage rectangle or 3D monitor viewport inherited
            // from an earlier pass would distort the skydome.
            gl.Viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
            gl.UseProgram(self.overview_skydome_program);
            gl.Uniform4f(
                self.overview_skydome_uniforms.rect,
                mon_x as f32,
                mon_y as f32,
                mw,
                mh,
            );
            gl.UniformMatrix4fv(
                self.overview_skydome_uniforms.projection,
                1,
                ffi::FALSE as u8,
                projection.as_ptr(),
            );
            gl.Uniform1f(
                self.overview_skydome_uniforms.opacity,
                self.overview_opacity,
            );
            gl.Uniform1f(self.overview_skydome_uniforms.angle, sky_angle);
            gl.Uniform1f(self.overview_skydome_uniforms.spin, spin);
            gl.Uniform2f(
                self.overview_skydome_uniforms.ground,
                camera.horizon,
                ground,
            );
            gl.Uniform3f(
                self.overview_skydome_uniforms.accent,
                accent[0],
                accent[1],
                accent[2],
            );
            gl.Uniform1i(
                self.overview_skydome_uniforms.scene_linear,
                i32::from(scene_linear_output),
            );
            gl.BindVertexArray(self.quad_vao);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);

            // ------------------------------------------------------------------
            // 3. Mirrored prism, then the solid; each pass owns painter order
            // ------------------------------------------------------------------
            gl.Viewport(mon_x, scissor_y, mon_w as i32, mon_h as i32);
            let _reflection_stats = self.draw_overview_prism_pass(
                gl,
                &camera,
                &reflected_pieces,
                &face_plan,
                selected_idx,
                anim_scale,
                scene_linear_output,
                OverviewPrismPass {
                    spin,
                    accent,
                    reflection: true,
                    floor_y,
                },
            );
            let solid_stats = self.draw_overview_prism_pass(
                gl,
                &camera,
                &solid_pieces,
                &face_plan,
                selected_idx,
                anim_scale,
                scene_linear_output,
                OverviewPrismPass {
                    spin,
                    accent,
                    reflection: false,
                    floor_y,
                },
            );

            gl.Disable(ffi::SCISSOR_TEST);
            gl.Viewport(0, 0, self.screen_w as i32, self.screen_h as i32);

            if solid_stats.live_faces == 0
                || solid_stats.missing_windows > 0
                || solid_stats.missing_textures > 0
            {
                static LAST_OVERVIEW_LOG: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let prev = LAST_OVERVIEW_LOG.load(std::sync::atomic::Ordering::Relaxed);
                if now > prev {
                    LAST_OVERVIEW_LOG.store(now, std::sync::atomic::Ordering::Relaxed);
                    log::info!(
                        "[overview] entries={} sides={} live={} filler={} unoccupied={} caps={} missing_window={} missing_texture={}",
                        self.overview_entries.len(),
                        sides,
                        solid_stats.live_faces,
                        solid_stats.filler_faces,
                        solid_stats.unoccupied,
                        solid_stats.caps,
                        solid_stats.missing_windows,
                        solid_stats.missing_textures
                    );
                }
            }

            // ------------------------------------------------------------------
            // 4. Selected title above the reflection
            // ------------------------------------------------------------------
            if let Some(&(title_tex, tex_w, tex_h)) = self.overview_title_textures.get(selected_idx)
                && title_tex != 0
                && let Some(title) =
                    self.overview_motion
                        .title(self.overview_monitor, (tex_w, tex_h), anim_scale)
            {
                let [chip_x, chip_y, chip_w, chip_h] = title.chip;
                let [label_x, label_y, label_w, label_h] = title.text;
                let ui = ui_theme::palette();
                // Sample the newly drawn prism, never the old desktop.
                if ui.glass.is_some() {
                    self.capture_glass_backdrop(gl, ui, projection, scene_linear_output);
                }
                gl.BindVertexArray(self.quad_vao);
                gl.UseProgram(self.border_program);
                gl.Uniform1i(
                    self.border_uniforms.scene_linear,
                    i32::from(scene_linear_output),
                );
                gl.UniformMatrix4fv(
                    self.border_uniforms.projection,
                    1,
                    ffi::FALSE as u8,
                    projection.as_ptr(),
                );
                // Leaves the border program bound, as
                // `draw_overview_strip_rect` needed it to be.
                self.ui_fill_island(
                    gl,
                    projection,
                    ui,
                    chip_x,
                    chip_y,
                    chip_w,
                    chip_h,
                    chip_h * 0.5,
                    chip_h * 0.5,
                    ui.card,
                    title.opacity,
                    scene_linear_output,
                );

                // The title raster is straight alpha — full ink in RGB,
                // glyph coverage in A — which is what the shared UI text
                // program expects: it premultiplies the ink by coverage
                // and decodes it for a linear target, like every other
                // label JWM draws. The window program would read the
                // raster as premultiplied and put full ink on every
                // antialiased edge, haloing each glyph. The quad stays
                // rectangular; the pill behind it owns the rounding.
                let text_rect = super::get_uniform_loc(gl, self.sysui_text_program, "u_rect");
                let text_proj = super::get_uniform_loc(gl, self.sysui_text_program, "u_projection");
                let text_tex = super::get_uniform_loc(gl, self.sysui_text_program, "u_texture");
                let text_opacity = super::get_uniform_loc(gl, self.sysui_text_program, "u_opacity");
                self.use_sysui_text_program(gl, scene_linear_output);
                self.set_projection_uniform(gl, text_proj, projection);
                self.set_rect_uniform(gl, text_rect, label_x, label_y, label_w, label_h);
                gl.Uniform1i(text_tex, 0);
                gl.Uniform1f(text_opacity, title.opacity);

                gl.ActiveTexture(ffi::TEXTURE0);
                gl.BindTexture(ffi::TEXTURE_2D, title_tex);

                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            }

            self.render_overview_scroll_strip(gl, projection, &strip_segments, scene_linear_output);
        }
    }

    /// Delete overview title textures to free GPU memory.
    #[allow(dead_code)]
    pub(crate) fn clear_overview_textures(&mut self, gl: &ffi::Gles2) {
        if self.overview_title_textures.is_empty() {
            return;
        }
        unsafe {
            for &(tex, _, _) in &self.overview_title_textures {
                if tex != 0 {
                    gl.DeleteTextures(1, &tex);
                }
            }
        }
        self.overview_title_textures.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(window_id: u64, x: f32, y: f32, w: f32, h: f32, focused: bool) -> OverviewEntry {
        OverviewEntry {
            window_id,
            x,
            y,
            w,
            h,
            focused,
            title: format!("win-{window_id}"),
        }
    }

    #[test]
    fn overview_strip_segments_group_windows_by_column_geometry() {
        let segments = overview_strip_segments(&[
            entry(1, 0.5, 0.0, 0.25, 1.0, true),
            entry(2, 0.0, 0.0, 0.5, 0.5, false),
            entry(3, 0.0, 0.5, 0.5, 0.5, false),
            entry(4, 0.0, 0.0, 0.0, 0.0, false),
        ]);

        assert_eq!(segments.len(), 2);
        assert!((segments[0].x_ratio - 0.0).abs() < 0.0001);
        assert!((segments[0].width_ratio - 0.5).abs() < 0.0001);
        assert_eq!(segments[0].windows.len(), 2);
        assert!(!segments[0].focused);
        assert!((segments[1].x_ratio - 0.5).abs() < 0.0001);
        assert_eq!(segments[1].windows.len(), 1);
        assert!(segments[1].focused);
        assert!(segments[1].windows[0].focused);
    }

    #[test]
    fn prism_face_plan_closes_one_and_two_entry_prisms_with_fillers() {
        let one = prism_face_plan(3, &[PrismEntryAvailability::Live]);
        assert_eq!(
            one,
            vec![
                PrismFaceSource::Live { entry_index: 0 },
                PrismFaceSource::Filler {
                    entry_index: None,
                    reason: PrismFillerReason::Unoccupied,
                },
                PrismFaceSource::Filler {
                    entry_index: None,
                    reason: PrismFillerReason::Unoccupied,
                },
            ]
        );

        let two = prism_face_plan(
            3,
            &[PrismEntryAvailability::Live, PrismEntryAvailability::Live],
        );
        assert_eq!(two.len(), 3);
        assert_eq!(
            two[2],
            PrismFaceSource::Filler {
                entry_index: None,
                reason: PrismFillerReason::Unoccupied,
            }
        );
    }

    #[test]
    fn prism_face_plan_degrades_missing_live_resources_without_losing_entries() {
        let plan = prism_face_plan(
            4,
            &[
                PrismEntryAvailability::Live,
                PrismEntryAvailability::MissingWindow,
                PrismEntryAvailability::MissingTexture,
            ],
        );

        assert_eq!(plan.len(), 4);
        assert_eq!(plan[0], PrismFaceSource::Live { entry_index: 0 });
        assert_eq!(
            plan[1],
            PrismFaceSource::Filler {
                entry_index: Some(1),
                reason: PrismFillerReason::MissingWindow,
            }
        );
        assert_eq!(
            plan[2],
            PrismFaceSource::Filler {
                entry_index: Some(2),
                reason: PrismFillerReason::MissingTexture,
            }
        );
        assert_eq!(
            plan[3],
            PrismFaceSource::Filler {
                entry_index: None,
                reason: PrismFillerReason::Unoccupied,
            }
        );
    }

    #[test]
    fn prism_face_plan_keeps_all_six_live_slots() {
        let plan = prism_face_plan(6, &[PrismEntryAvailability::Live; 6]);
        assert_eq!(plan.len(), 6);
        assert!(
            plan.iter()
                .enumerate()
                .all(|(entry_index, source)| { *source == PrismFaceSource::Live { entry_index } })
        );
    }

    #[test]
    fn prism_entry_range_bounds_rogue_backend_payloads_around_focus() {
        assert_eq!(prism_entry_range(0, 0), 0..0);
        assert_eq!(prism_entry_range(4, 2), 0..4);
        assert_eq!(prism_entry_range(10, 0), 0..6);
        assert_eq!(prism_entry_range(10, 7), 4..10);
        assert_eq!(prism_entry_range(10, 99), 4..10);
    }

    /// The whitespace-free body of the first item whose header matches
    /// `needle`, by brace walk, so a needle cannot match another function.
    fn compact_body(source: &str, needle: &str) -> String {
        let start = source
            .find(needle)
            .unwrap_or_else(|| panic!("missing `{needle}`"));
        let body_start = source[start..]
            .find('{')
            .map(|offset| start + offset + 1)
            .unwrap_or_else(|| panic!("missing body for `{needle}`"));
        let mut depth = 1usize;
        for (offset, ch) in source[body_start..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return source[body_start..body_start + offset]
                            .chars()
                            .filter(|character| !character.is_whitespace())
                            .collect();
                    }
                }
                _ => {}
            }
        }
        panic!("unterminated body for `{needle}`");
    }

    /// The selected title's raster is straight alpha: full ink in RGB, glyph
    /// coverage in A. Only the shared UI text program premultiplies that ink
    /// by coverage; the window program reads its input as premultiplied and
    /// puts full ink on every antialiased edge, so the label must be bound
    /// to the text program — never back to the window program — before its
    /// texture is drawn.
    #[test]
    fn the_overview_title_draws_its_straight_alpha_raster_as_ui_text() {
        let body = compact_body(
            include_str!("overview.rs"),
            &format!("pub(crate) fn {}(", "render_overview"),
        );
        let title = body
            .find(&format!("gl.BindTexture(ffi::TEXTURE_2D,{});", "title_tex"))
            .expect("the title draw");
        let text_program = body[..title]
            .rfind(&format!(
                "self.{}(gl,scene_linear_output);",
                "use_sysui_text_program"
            ))
            .expect("the title must bind the UI text program");
        let window_program = body[..title].rfind(&format!("gl.UseProgram(self.{});", "program"));
        assert!(
            window_program.is_none_or(|at| at < text_program),
            "the window program must not be rebound for the straight-alpha title"
        );
        assert!(
            !body.contains(&format!("-self.{}*0.95", "overview_opacity")),
            "the negative-opacity window-shader path must not return"
        );
    }
}
