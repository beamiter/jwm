use super::render::transform_for_encoded_srgb;
use super::*;
use crate::backend::api::ExposeNavDirection;
use crate::backend::compositor_common::expose::{
    brightened_title_ink, expose_grid_cols, move_expose_selection,
};
use crate::backend::compositor_common::ui_theme;
use crate::backend::compositor_common::window_tabs;
use crate::backend::compositor_font;
use smithay::backend::renderer::gles::ffi;

/// The snap preview's fill and its brighter outline, as straight RGBA.
///
/// The outline is derived by boosting the configured colour, so every boosted
/// channel is clamped to 1.0: the border shader neither clamps its input nor
/// the premultiplied result, and on the FP16 linear target an alpha above 1
/// turns the `ONE_MINUS_SRC_ALPHA` destination term negative while an RGB
/// above 1 decodes far past white. X11 clamps the same boost.
fn snap_preview_colors(color: [f32; 4], opacity: f32) -> ([f32; 4], [f32; 4]) {
    let [r, g, b, a] = color;
    let alpha = a * opacity.clamp(0.0, 1.0);
    (
        [r, g, b, alpha],
        [
            (r * 1.5).min(1.0),
            (g * 1.5).min(1.0),
            (b * 1.5).min(1.0),
            (alpha * 2.0).min(1.0),
        ],
    )
}

/// The `u_opacity` the shared window shader needs for a client texture.
///
/// A positive value marks an RGB surface and forces its alpha to 1; only a
/// negative value makes the shader honour the texture's alpha. A client that
/// declared alpha must therefore be drawn with the negated opacity, exactly
/// as the main scene does, or its transparent (premultiplied zero) pixels —
/// rounded CSD corners, a translucent terminal background — come out opaque
/// black. Every thumbnail path shares it: the expose grid, the peek
/// spotlight and the tags-grid live cells (`render_tags_grid_live_cell`).
pub(super) fn window_shader_opacity(has_alpha: bool, opacity: f32) -> f32 {
    if has_alpha { -opacity } else { opacity }
}

/// A frame scene entry: window id, x, y, width, height.
type SceneEntry = (u64, i32, i32, u32, u32);

/// Whether two scene entries share any pixel; touching edges do not count.
fn scene_entries_overlap(a: SceneEntry, b: SceneEntry) -> bool {
    let span = |(_, x, y, w, h): SceneEntry| {
        let (x, y) = (i64::from(x), i64::from(y));
        (x, y, x + i64::from(w), y + i64::from(h))
    };
    let (ax0, ay0, ax1, ay1) = span(a);
    let (bx0, by0, bx1, by1) = span(b);
    ax0 < bx1 && bx0 < ax1 && ay0 < by1 && by0 < ay1
}

/// The scene indices peek redraws above its scrim, in stacking order.
///
/// The spotlight is the focused window plus the `peek_exclude` windows
/// (`is_spotlit`). An unmanaged overlay — an xdg or IME popup, an
/// override-redirect menu — has no focus or class of its own, so it joins the
/// spotlight when it is stacked above a spotlit entry and overlaps it:
/// otherwise the focused window, redrawn over the scrim, would paint over its
/// own menu or candidate list and leave the rest of it dimmed. Joining through
/// an already-spotlit overlay lets a cascading submenu follow its parent menu,
/// while a popup that only covers dimmed windows stays dimmed with them.
fn peek_spotlight_indices(
    scene: &[SceneEntry],
    is_spotlit: impl Fn(u64) -> bool,
    is_unmanaged_overlay: impl Fn(u64) -> bool,
) -> Vec<usize> {
    let mut spotlight: Vec<usize> = Vec::new();
    for (index, &entry) in scene.iter().enumerate() {
        let id = entry.0;
        let joins = is_spotlit(id)
            || (is_unmanaged_overlay(id)
                && spotlight
                    .iter()
                    .any(|&below| scene_entries_overlap(scene[below], entry)));
        if joins {
            spotlight.push(index);
        }
    }
    spotlight
}

/// Scale a fully-arrived hover gives an expose cell's thumbnail.
const EXPOSE_HOVER_SCALE: f32 = 1.05;

/// The rect an expose cell's thumbnail is drawn with this frame: the hovered
/// cell reads larger, centred on the cell, by the eased-in `hover_scale`
/// (1.0 while the cue is still arriving, [`EXPOSE_HOVER_SCALE`] once it has).
/// The hover ring and the title label must agree with the thumbnail on it, so
/// all three ask here. Hit-testing keeps using the unscaled entry geometry.
fn expose_thumb_rect(entry: &ExposeEntry, hover_scale: f32) -> (f32, f32, f32, f32) {
    if entry.is_hovered {
        let scale = hover_scale.clamp(1.0, EXPOSE_HOVER_SCALE);
        let sw = entry.current_w * scale;
        let sh = entry.current_h * scale;
        let sx = entry.current_x - (sw - entry.current_w) * 0.5;
        let sy = entry.current_y - (sh - entry.current_h) * 0.5;
        (sx, sy, sw, sh)
    } else {
        (
            entry.current_x,
            entry.current_y,
            entry.current_w,
            entry.current_h,
        )
    }
}

impl WaylandCompositor {
    /// Render the expose (mission control) mode overlay.
    /// Shows all windows arranged in a grid layout with animation.
    /// Includes dark backdrop, shadows, hover highlight with scale, and content_uv handling.
    ///
    /// `tail_scene_linear` is the frame-tail domain table's draw-domain bit:
    /// true when this overlay draws into the common linear-sRGB target
    /// (deferred routes), false when it draws into the encoded output target
    /// (legacy and early-fallback routes — the historical SDR draw).
    pub(crate) fn set_pair_palette(&mut self, palette: Option<crate::backend::api::PairPalette>) {
        if self.pair_divider.set_palette(palette) {
            self.needs_render = true;
        }
    }

    pub(crate) fn set_pair_divider(&mut self, state: Option<crate::backend::api::PairDivider>) {
        if self.pair_divider.set(state) {
            self.needs_render = true;
        }
    }

    pub(crate) fn pair_divider_state(&self) -> Option<crate::backend::api::PairDivider> {
        if self.system_ui.is_some()
            || self.expose_active
            || self.overview_active
            || self.annotation_active
            || self.capture_selection_active
            || !self.monitor_shades.is_empty()
        {
            None
        } else {
            self.pair_divider.state()
        }
    }

    pub(crate) fn render_pair_divider(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear: bool,
    ) {
        let Some(state) = self.pair_divider_state() else {
            self.pair_divider
                .release(|texture| unsafe { gl.DeleteTextures(1, &texture) });
            return;
        };
        self.pair_divider.refresh(
            |pixels, w, h| unsafe {
                super::render::upload_toast_texture(gl, pixels, w, h).map(|(t, _, _)| t)
            },
            |texture| unsafe { gl.DeleteTextures(1, &texture) },
        );
        unsafe {
            gl.UseProgram(self.border_program);
            self.set_projection_uniform(gl, self.border_uniforms.projection, projection);
            gl.BindVertexArray(self.quad_vao);
            for control in crate::backend::compositor_common::pair_divider::controls(&state) {
                self.paint_panel_control(gl, control);
            }
            if let Some((&texture, [x, y, w, h])) = self.pair_divider.badge() {
                self.use_sysui_text_program(gl, scene_linear);
                let p = self.sysui_text_program;
                self.set_projection_uniform(
                    gl,
                    super::get_uniform_loc(gl, p, "u_projection"),
                    projection,
                );
                gl.Uniform1i(super::get_uniform_loc(gl, p, "u_texture"), 0);
                gl.Uniform1f(super::get_uniform_loc(gl, p, "u_opacity"), 1.);
                self.set_rect_uniform(gl, super::get_uniform_loc(gl, p, "u_rect"), x, y, w, h);
                gl.ActiveTexture(ffi::TEXTURE0);
                gl.BindTexture(ffi::TEXTURE_2D, texture);
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            }
            gl.BindVertexArray(0);
            gl.UseProgram(0);
        }
    }

    pub(crate) fn render_expose(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        tail_scene_linear: bool,
    ) {
        // The draw domain below is only correct while the domain table keeps
        // this class common-linear-aware; flipping it back to encoded-only
        // must revisit this draw path (the gate then keeps it off deferred
        // routes anyway).
        debug_assert_eq!(
            tail_domain::TailOverlayClass::Expose.domain(),
            tail_domain::TailOverlayDomain::CommonLinearAware
        );
        if (!self.expose_active && self.expose_entries.is_empty()) || self.expose_opacity <= 0.0 {
            return;
        }
        // Entry changes arrive without GL access (`set_expose_mode` only
        // records them and marks the labels dirty), so the first frame that
        // actually draws the grid rebuilds the title textures while the
        // context is current — the same bargain the tab titles strike.
        self.refresh_expose_title_textures(gl);

        // The hover cue eases in on the cell under the pointer rather than
        // snapping to full scale; hover leaving snaps it off the same frame.
        // Only the drawn scale eases — hit-testing keeps the base geometry.
        let hovered_id = self.expose_selected();
        let hover_p = self.expose_hover_ease.advance_with_motion(
            std::time::Instant::now(),
            hovered_id,
            crate::config::CONFIG.load().motion_enabled(),
        );
        if self.expose_hover_ease.animating() {
            self.needs_render = true;
        }
        let hover_scale = 1.0 + (EXPOSE_HOVER_SCALE - 1.0) * hover_p;

        // The title brighten rides the same envelope: the hovered cell's
        // brighter copy is rasterised on first use, here on the draw path
        // where the GL context is current.
        self.ensure_expose_bright_title(gl, hovered_id, hover_p);

        unsafe {
            // Dark backdrop
            gl.UseProgram(self.overview_bg_program);
            let rect_loc =
                gl.GetUniformLocation(self.overview_bg_program, b"u_rect\0".as_ptr() as *const _);
            let proj_loc = gl.GetUniformLocation(
                self.overview_bg_program,
                b"u_projection\0".as_ptr() as *const _,
            );
            let opacity_loc = gl.GetUniformLocation(
                self.overview_bg_program,
                b"u_opacity\0".as_ptr() as *const _,
            );
            let scene_linear_loc = gl.GetUniformLocation(
                self.overview_bg_program,
                b"u_scene_linear\0".as_ptr() as *const _,
            );

            if rect_loc >= 0 {
                gl.Uniform4f(
                    rect_loc,
                    0.0,
                    0.0,
                    self.screen_w as f32,
                    self.screen_h as f32,
                );
            }
            if proj_loc >= 0 {
                gl.UniformMatrix4fv(proj_loc, 1, ffi::FALSE as u8, projection.as_ptr());
            }
            if opacity_loc >= 0 {
                gl.Uniform1f(opacity_loc, self.expose_opacity * 0.85);
            }
            if scene_linear_loc >= 0 {
                gl.Uniform1i(scene_linear_loc, i32::from(tail_scene_linear));
            }

            gl.BindVertexArray(self.quad_vao);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);

            // Draw each expose window at its current animated position
            gl.UseProgram(self.program);
            gl.UniformMatrix4fv(
                self.win_uniforms.projection,
                1,
                ffi::FALSE as u8,
                projection.as_ptr(),
            );

            // When exiting (expose_active=false), keep windows fully opaque
            // so only the dark overlay fades — avoids a dim flash at the end.
            // The title labels take the same scalar.
            let opacity = if self.expose_active {
                self.expose_opacity
            } else {
                1.0
            };

            if self.expose_active
                && let Some(shelf) = &self.expose_shelf
            {
                let ui = ui_theme::palette();
                let style = crate::backend::compositor_common::system_ui_panel::ControlStyle {
                    ui,
                    accent: ui.panel_accent(self.border_gradient_color_a),
                    opacity: self.expose_opacity,
                };
                gl.UseProgram(self.border_program);
                self.set_projection_uniform(gl, self.border_uniforms.projection, projection);
                gl.Uniform1i(
                    self.border_uniforms.scene_linear,
                    i32::from(tail_scene_linear),
                );
                for control in shelf.controls(&style, self.expose_transfer.and_then(|c| c.target)) {
                    self.paint_panel_control(gl, control);
                }
                gl.UseProgram(self.program);
            }
            for (index, miniature) in crate::backend::compositor_common::expose::paint_order(
                &self.expose_entries,
                self.expose_transfer,
                self.expose_shelf.as_deref(),
                [self.screen_w as f32, self.screen_h as f32],
            ) {
                let entry = &self.expose_entries[index];
                let win = match self.windows.get(&entry.id) {
                    Some(w) => w,
                    None => continue,
                };
                let tex = match win.gl_texture {
                    Some(t) => t,
                    None => continue,
                };

                // Apply the eased hover scale: the hovered window grows
                // toward 1.05x, centred, as its cue arrives.
                let (x, y, w, h) = miniature
                    .map(|[x, y, w, h]| (x, y, w, h))
                    .unwrap_or_else(|| expose_thumb_rect(entry, hover_scale));
                let anchor = miniature.is_none()
                    && self.expose_transfer.is_some_and(|cue| cue.source == index);
                let opacity = if anchor { opacity * 0.46 } else { opacity };
                let radius = if miniature.is_some() {
                    6.0_f32.min(w.min(h) * 0.09)
                } else {
                    6.
                };
                if miniature.is_none() {
                    // Draw shadow behind each window. The shadow color is fixed
                    // black, whose RGB is identical in the encoded and linear
                    // domains; only the blend follows the bound target's domain,
                    // which is the pipeline's defined linear-blend semantic.
                    gl.UseProgram(self.shadow_program);
                    gl.UniformMatrix4fv(
                        self.shadow_uniforms.projection,
                        1,
                        ffi::FALSE as u8,
                        projection.as_ptr(),
                    );
                    let spread = 15.0f32;
                    gl.Uniform4f(
                        self.shadow_uniforms.rect,
                        x - spread,
                        y - spread,
                        w + spread * 2.0,
                        h + spread * 2.0,
                    );
                    gl.Uniform4f(
                        self.shadow_uniforms.shadow_color,
                        0.0,
                        0.0,
                        0.0,
                        0.5 * self.expose_opacity,
                    );
                    gl.Uniform2f(self.shadow_uniforms.size, w, h);
                    gl.Uniform1f(self.shadow_uniforms.radius, 6.0);
                    gl.Uniform1f(self.shadow_uniforms.spread, spread);
                    self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                }
                // Draw window content
                gl.UseProgram(self.program);
                gl.UniformMatrix4fv(
                    self.win_uniforms.projection,
                    1,
                    ffi::FALSE as u8,
                    projection.as_ptr(),
                );
                gl.Uniform4f(self.win_uniforms.rect, x, y, w, h);

                gl.Uniform1f(
                    self.win_uniforms.opacity,
                    window_shader_opacity(win.has_alpha, opacity),
                );
                gl.Uniform1f(self.win_uniforms.radius, radius);
                gl.Uniform2f(self.win_uniforms.size, w, h);
                gl.Uniform1f(self.win_uniforms.dim, 1.0);

                // Use content_uv to crop out CSD shadows/decorations
                let [cu, cv, cw, ch] = win.content_uv;
                let (uv_x, uv_y, uv_w, uv_h) = if win.y_inverted {
                    (cu, cv + ch, cw, -ch)
                } else {
                    (cu, cv, cw, ch)
                };
                gl.Uniform4f(self.win_uniforms.uv_rect, uv_x, uv_y, uv_w, uv_h);
                gl.Uniform1f(self.win_uniforms.ripple_progress, -1.0);
                gl.Uniform1f(self.win_uniforms.ripple_amplitude, 0.0);

                // The transform's forward stage is ignored by the shader when
                // drawing into the linear target, so only the encoded draw
                // (legacy/early-fallback routes on an active scene-linear
                // pipeline) needs the sRGB re-encode override.
                let color_transform = win.color_transform.map(|transform| {
                    if tail_scene_linear || !self.scene_linear_color_path_active() {
                        transform
                    } else {
                        transform_for_encoded_srgb(transform)
                    }
                });
                self.upload_window_color_transform(gl, color_transform, tail_scene_linear);

                gl.ActiveTexture(ffi::TEXTURE0);
                self.bind_window_texture(gl, tex);
                gl.Uniform1i(self.win_uniforms.texture, 0);

                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                self.reset_window_color_transform(gl);

                // Highlight border while hovered (blue, 3px), fading in with
                // the same envelope as the scale and snapping off with it.
                if entry.is_hovered && hover_p > 0.0 && miniature.is_none() {
                    gl.UseProgram(self.border_program);
                    gl.UniformMatrix4fv(
                        self.border_uniforms.projection,
                        1,
                        ffi::FALSE as u8,
                        projection.as_ptr(),
                    );
                    gl.Uniform1f(self.border_uniforms.border_width, 3.0);
                    gl.Uniform4f(
                        self.border_uniforms.border_color,
                        0.4,
                        0.6,
                        1.0,
                        opacity * hover_p,
                    );
                    gl.Uniform1f(self.border_uniforms.radius, 6.0);
                    gl.Uniform1f(self.border_uniforms.radius_top, 6.0);
                    gl.Uniform2f(self.border_uniforms.size, w, h);
                    gl.Uniform4f(self.border_uniforms.rect, x, y, w, h);
                    self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);

                    // Restore window program for next iteration
                    gl.UseProgram(self.program);
                    gl.UniformMatrix4fv(
                        self.win_uniforms.projection,
                        1,
                        ffi::FALSE as u8,
                        projection.as_ptr(),
                    );
                }
            }

            // Title labels come last, under one text-program bind for the
            // whole grid: a label must never end up under a neighbour's
            // thumbnail or hover ring while cells are still flying in.
            self.render_expose_titles(
                gl,
                projection,
                opacity,
                hover_scale,
                hover_p,
                tail_scene_linear,
            );
        }
    }

    /// Draw every expose cell's title label from the cached textures.
    ///
    /// A label is pure overlay: it rides the thumbnail's drawn rect (hover
    /// scale included, via [`expose_thumb_rect`]) and the expose fade, and
    /// hit-testing is untouched — the click path still sees only the entry
    /// geometry. Cells whose in-flight thumbnail is still narrower than the
    /// rasterised label draw nothing until they settle
    /// (including a narrow client’s caption).
    ///
    /// The hovered cell's label draws twice: the normal ink first, then its
    /// brighter copy (rasterised lazily by [`Self::ensure_expose_bright_title`]
    /// with [`brightened_title_ink`]) over the same rect at
    /// `opacity * hover_p`, so the cue eases in on the exact envelope the
    /// scale and the ring already ride. The text shader clamps `u_opacity`
    /// to 1.0, so no boost uniform could ever brighten — the second texture
    /// is the brighten.
    fn render_expose_titles(
        &self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        opacity: f32,
        hover_scale: f32,
        hover_p: f32,
        scene_linear: bool,
    ) {
        if self.expose_title_textures.is_empty() {
            return;
        }
        let (text_rect, text_proj, text_tex, text_opacity) = unsafe {
            (
                super::get_uniform_loc(gl, self.sysui_text_program, "u_rect"),
                super::get_uniform_loc(gl, self.sysui_text_program, "u_projection"),
                super::get_uniform_loc(gl, self.sysui_text_program, "u_texture"),
                super::get_uniform_loc(gl, self.sysui_text_program, "u_opacity"),
            )
        };

        unsafe {
            self.use_sysui_text_program(gl, scene_linear);
            self.set_projection_uniform(gl, text_proj, projection);
            gl.Uniform1i(text_tex, 0);
            gl.Uniform1f(text_opacity, opacity);
            gl.ActiveTexture(ffi::TEXTURE0);
            for (index, (entry, &(texture, tw, th))) in self
                .expose_entries
                .iter()
                .zip(self.expose_title_textures.iter())
                .enumerate()
            {
                if texture == 0 {
                    continue;
                }
                let (x, y, w, h) = expose_thumb_rect(entry, hover_scale);
                let Some([lx, ly, lw, lh]) = entry.caption([x, y, w, h], [tw as f32, th as f32])
                else {
                    continue;
                };
                self.set_rect_uniform(gl, text_rect, lx.round(), ly.round(), lw, lh);
                gl.BindTexture(ffi::TEXTURE_2D, texture);
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);

                // The hovered cell re-draws its label from the brightened
                // copy, faded in with the hover envelope over the normal
                // ink — the same rect, so the two pixel-aligned rasters read
                // as one label brightening rather than two texts.
                if entry.is_hovered
                    && hover_p > 0.0
                    && let Some(&Some((bright, _, _))) =
                        self.expose_title_bright_textures.get(index)
                    && bright != 0
                {
                    gl.Uniform1f(text_opacity, opacity * hover_p);
                    self.set_rect_uniform(gl, text_rect, lx.round(), ly.round(), lw, lh);
                    gl.BindTexture(ffi::TEXTURE_2D, bright);
                    self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                    gl.Uniform1f(text_opacity, opacity);
                }
            }
            if self.expose_active
                && self.expose_search.is_some()
                && let Some(&(texture, w, h)) = self.expose_title_textures.last()
                && texture != 0
            {
                let config = crate::config::CONFIG.load();
                let size = compositor_font::ui_font_pixel_size(config.system_ui_font());
                if let Some(bar) = crate::backend::compositor_common::expose::search::SearchBar::new(
                    [0., 0., self.screen_w as f32, self.screen_h as f32],
                    size,
                ) {
                    self.set_rect_uniform(
                        gl,
                        text_rect,
                        bar.rect[0],
                        bar.rect[1],
                        w as f32,
                        h as f32,
                    );
                    gl.BindTexture(ffi::TEXTURE_2D, texture);
                    self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                }
            }
            if self.expose_active
                && let Some(shelf) = &self.expose_shelf
            {
                gl.Uniform1f(text_opacity, self.expose_opacity);
                for (index, [cx, cy]) in shelf.label_positions(self.expose_transfer) {
                    let Some(&(texture, w, h)) = self
                        .expose_title_textures
                        .get(self.expose_entries.len() + index)
                    else {
                        continue;
                    };
                    if texture == 0 {
                        continue;
                    }
                    self.set_rect_uniform(
                        gl,
                        text_rect,
                        (cx - w as f32 * 0.5).round(),
                        (cy - h as f32 * 0.5).round(),
                        w as f32,
                        h as f32,
                    );
                    gl.BindTexture(ffi::TEXTURE_2D, texture);
                    self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                }
            }
        }
    }

    /// Rasterise the hovered entry's brighter title copy on first use.
    ///
    /// Only the hovered entry ever draws one, so the copy is built lazily
    /// here — on the draw path, where the GL context is current, the same
    /// bargain [`Self::refresh_expose_title_textures`] strikes — rather than
    /// doubling the eager rebuild for a texture most frames never draw. The
    /// raster reuses the normal label's exact fit inputs (the settled cell
    /// width's budget, the configured font and size, the fitted text), so
    /// the two textures are pixel-aligned and the copy can draw over the
    /// same rect. A `None` slot is un-attempted; an attempt that yields no
    /// texture records the normal cache's 0-slot "no label" convention so a
    /// GL hiccup does not retry every frame.
    fn ensure_expose_bright_title(
        &mut self,
        gl: &ffi::Gles2,
        hovered_id: Option<u64>,
        hover_p: f32,
    ) {
        let Some(hovered_id) = hovered_id else {
            return;
        };
        if hover_p <= 0.0 {
            return;
        }
        let Some(index) = self
            .expose_entries
            .iter()
            .position(|entry| entry.id == hovered_id)
        else {
            return;
        };
        // The bright cache is reset alongside the normal one
        // (`refresh_expose_title_textures`), so a length mismatch can only
        // come from a probe poking entries directly; drawing no brighten
        // beats guessing at an alignment.
        let Some(slot) = self.expose_title_bright_textures.get_mut(index) else {
            return;
        };
        if slot.is_some() {
            return;
        }
        // Only mirror a label the normal cache actually produced.
        let normal_texture = self
            .expose_title_textures
            .get(index)
            .map_or(0, |&(texture, _, _)| texture);
        if normal_texture == 0 {
            *slot = Some((0, 0, 0));
            return;
        }
        let entry = &self.expose_entries[index];
        let budget = entry.title_budget();
        let ui = ui_theme::palette();
        let config = crate::config::CONFIG.load();
        let font = config.system_ui_font();
        let size = compositor_font::ui_font_pixel_size(font);
        let text = &entry.title;
        let mut bright_slot = (0u32, 0u32, 0u32);
        if !text.is_empty() {
            let (pixels, w, h) = crate::backend::compositor_common::expose::label::raster(
                text,
                font,
                size,
                brightened_title_ink(ui.title_ink),
                ui.panel,
                budget,
            );
            if w != 0 && h != 0 {
                let mut texture = 0u32;
                unsafe {
                    gl.GenTextures(1, &mut texture);
                    if texture != 0 {
                        gl.BindTexture(ffi::TEXTURE_2D, texture);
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
                        gl.BindTexture(ffi::TEXTURE_2D, 0);
                    }
                }
                if texture != 0 {
                    bright_slot = (texture, w, h);
                }
            }
        }
        *slot = Some(bright_slot);
    }

    /// Rasterise and upload every expose entry's title, once per entry-set
    /// change rather than once per frame — the same bargain
    /// [`Self::refresh_tab_titles`] strikes.
    ///
    /// The raster is fitted against the cell the fly-in animation settles
    /// into (`target_w`), never the in-flight rect, so pure geometry motion
    /// cannot invalidate the cache; only a new entry set sets the dirty
    /// flag. Labels use the configured system-UI font at the cube overview's
    /// window-title size and the theme's `title_ink`, so an expose label
    /// reads as the same text the other overviews draw. The rebuild also
    /// drops the brighten copies (`expose_title_bright_textures`), which
    /// re-derive from these rasters lazily on the next hovered frame.
    pub(crate) fn refresh_expose_title_textures(&mut self, gl: &ffi::Gles2) {
        if !self.expose_titles_dirty {
            return;
        }
        self.expose_titles_dirty = false;
        // The dirty flag is the one place a new entry set announces itself on
        // the draw path, so the hover cue's envelope resets with it: a cell
        // the previous exposé left hovered must not resume at full strength
        // under a re-entered grid, easing in from nothing instead.
        self.expose_hover_ease.clear();

        let stale = std::mem::take(&mut self.expose_title_textures);
        unsafe {
            for (texture, _, _) in stale {
                if texture != 0 {
                    gl.DeleteTextures(1, &texture);
                }
            }
        }
        // The brighten copies derive from the same rasters, so they go with
        // them and rebuild lazily on the next hovered frame.
        let stale_bright = std::mem::take(&mut self.expose_title_bright_textures);
        unsafe {
            for (texture, _, _) in stale_bright.into_iter().flatten() {
                if texture != 0 {
                    gl.DeleteTextures(1, &texture);
                }
            }
        }

        let ui = ui_theme::palette();
        let config = crate::config::CONFIG.load();
        let font = config.system_ui_font();
        let size = compositor_font::ui_font_pixel_size(font);

        let mut cache = Vec::with_capacity(self.expose_entries.len());
        for entry in &self.expose_entries {
            // A 0 texture is the "no label" slot: empty title, a title too
            // long for even the ellipsis, or a failed upload all draw
            // nothing rather than an empty box.
            let mut slot = (0u32, 0u32, 0u32);
            let budget = entry.title_budget();
            let text = &entry.title;
            if !text.is_empty() {
                let (pixels, w, h) = crate::backend::compositor_common::expose::label::raster(
                    text,
                    font,
                    size,
                    ui.title_ink,
                    ui.panel,
                    budget,
                );
                if w != 0 && h != 0 {
                    let mut texture = 0u32;
                    unsafe {
                        gl.GenTextures(1, &mut texture);
                        if texture != 0 {
                            gl.BindTexture(ffi::TEXTURE_2D, texture);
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
                            gl.BindTexture(ffi::TEXTURE_2D, 0);
                        }
                    }
                    if texture != 0 {
                        slot = (texture, w, h);
                    }
                }
            }
            cache.push(slot);
        }
        for (entry, &(_, w, h)) in self.expose_entries.iter_mut().zip(&cache) {
            entry.label_size = [w as f32, h as f32];
        }
        self.expose_title_bright_textures = vec![None; cache.len()];
        if let Some(shelf) = &self.expose_shelf {
            for (pixels, w, h) in shelf.labels(font, size) {
                cache.push(
                    unsafe { super::render::upload_toast_texture(gl, &pixels, w, h) }
                        .unwrap_or((0, 0, 0)),
                );
            }
        }
        if let Some(search) = &self.expose_search
            && let Some(bar) = crate::backend::compositor_common::expose::search::SearchBar::new(
                [0., 0., self.screen_w as f32, self.screen_h as f32],
                size,
            )
        {
            let (pixels, w, h) = bar.raster(search, font);
            cache.push(
                unsafe { super::render::upload_toast_texture(gl, &pixels, w, h) }
                    .unwrap_or((0, 0, 0)),
            );
        }
        self.expose_title_textures = cache;
    }

    /// Render the snap preview highlight rectangle.
    ///
    /// Tiling snap keeps the classic filled blue rect. Interactive screenshot
    /// selection (`capture_selection_active`) switches to the outside-dim
    /// veil so the pick matches recording's crop cue.
    ///
    /// The border program's `u_scene_linear` tracks the bound target via
    /// `sync_overlay_color_domain`, so this draw needs no per-route branch;
    /// the domain table pins the class as common-linear-aware.
    pub(crate) fn render_snap_preview(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear: bool,
    ) {
        if self.layout_preview.active() && self.layout_preview_blocked() {
            self.clear_snap_preview_immediate();
        }
        // The cache is retired on the first GL frame after clearing intent.
        self.layout_preview.refresh_badge(
            |pixels, w, h| unsafe {
                let mut texture = 0;
                gl.GenTextures(1, &mut texture);
                if texture == 0 {
                    return None;
                }
                gl.ActiveTexture(ffi::TEXTURE0);
                gl.BindTexture(ffi::TEXTURE_2D, texture);
                gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
                gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);
                gl.TexImage2D(
                    ffi::TEXTURE_2D,
                    0,
                    ffi::RGBA as i32,
                    w as i32,
                    h as i32,
                    0,
                    ffi::RGBA,
                    ffi::UNSIGNED_BYTE,
                    pixels.as_ptr().cast(),
                );
                Some(texture)
            },
            |texture| unsafe { gl.DeleteTextures(1, &texture) },
        );
        self.snap_hint.refresh_badge(
            self.snap_preview_color,
            |pixels, w, h| unsafe {
                super::render::upload_toast_texture(gl, pixels, w, h).map(|(texture, _, _)| texture)
            },
            |texture| unsafe { gl.DeleteTextures(1, &texture) },
        );
        debug_assert_eq!(
            tail_domain::TailOverlayClass::SnapPreview.domain(),
            tail_domain::TailOverlayDomain::CommonLinearAware
        );
        let (x, y, w, h) = match self.snap_preview {
            Some(rect) => {
                if !self.capture_selection_active
                    && let Some(spring) = self.snap_preview_spring
                {
                    let [sx, sy, sw, sh] = spring.current();
                    (sx, sy, sw, sh)
                } else {
                    rect
                }
            }
            None => return,
        };
        if self.snap_preview_opacity <= 0.0 {
            return;
        }

        if self.capture_selection_active {
            let adjustable = self
                .screenshot_toolbar
                .as_ref()
                .and_then(|bar| bar.crop)
                .is_some_and(|crop| crop.adjustable);
            self.render_capture_veil(
                gl,
                projection,
                x,
                y,
                w,
                h,
                self.snap_preview_opacity,
                adjustable,
            );
            return;
        }

        if self.layout_preview.active() {
            unsafe {
                self.bind_quad_vao(gl);
                gl.UseProgram(self.border_program);
                self.set_projection_uniform(gl, self.border_uniforms.projection, projection);
                for control in self.layout_preview.controls(
                    [x, y, w, h],
                    self.snap_preview_color,
                    self.snap_preview_opacity,
                    self.corner_radius,
                ) {
                    self.paint_panel_control(gl, control);
                }
                if let Some((texture, rect)) = self.layout_preview.badge([x, y, w, h]) {
                    self.use_sysui_text_program(gl, scene_linear);
                    let p = self.sysui_text_program;
                    self.set_projection_uniform(
                        gl,
                        super::get_uniform_loc(gl, p, "u_projection"),
                        projection,
                    );
                    gl.Uniform1i(super::get_uniform_loc(gl, p, "u_texture"), 0);
                    gl.Uniform1f(
                        super::get_uniform_loc(gl, p, "u_opacity"),
                        self.snap_preview_opacity,
                    );
                    self.set_rect_uniform(
                        gl,
                        super::get_uniform_loc(gl, p, "u_rect"),
                        rect[0],
                        rect[1],
                        rect[2],
                        rect[3],
                    );
                    gl.ActiveTexture(ffi::TEXTURE0);
                    gl.BindTexture(ffi::TEXTURE_2D, texture);
                    self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                }
                gl.BindVertexArray(0);
                gl.UseProgram(0);
            }
            return;
        }

        let (fill_color, outline_color) =
            snap_preview_colors(self.snap_preview_color, self.snap_preview_opacity);

        unsafe {
            self.bind_quad_vao(gl);

            // Draw filled semi-transparent background
            gl.UseProgram(self.border_program);
            gl.UniformMatrix4fv(
                self.border_uniforms.projection,
                1,
                ffi::FALSE as u8,
                projection.as_ptr(),
            );
            gl.Uniform4f(self.border_uniforms.rect, x, y, w, h);
            gl.Uniform4f(
                self.border_uniforms.border_color,
                fill_color[0],
                fill_color[1],
                fill_color[2],
                fill_color[3],
            );
            gl.Uniform2f(self.border_uniforms.size, w, h);
            gl.Uniform1f(self.border_uniforms.radius, 8.0);
            gl.Uniform1f(self.border_uniforms.radius_top, 8.0);
            // Use a very large border_width to fill the entire rect
            gl.Uniform1f(self.border_uniforms.border_width, w.max(h));
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);

            // Draw border outline (2px solid)
            gl.Uniform4f(
                self.border_uniforms.border_color,
                outline_color[0],
                outline_color[1],
                outline_color[2],
                outline_color[3],
            );
            gl.Uniform1f(self.border_uniforms.border_width, 2.0);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            if self.snap_preview_color[3] > 0.
                && let Some((texture, [bx, by, bw, bh])) = self.snap_hint.badge([x, y, w, h])
            {
                self.use_sysui_text_program(gl, scene_linear);
                let p = self.sysui_text_program;
                self.set_projection_uniform(
                    gl,
                    super::get_uniform_loc(gl, p, "u_projection"),
                    projection,
                );
                gl.Uniform1i(super::get_uniform_loc(gl, p, "u_texture"), 0);
                gl.Uniform1f(
                    super::get_uniform_loc(gl, p, "u_opacity"),
                    self.snap_preview_opacity,
                );
                self.set_rect_uniform(gl, super::get_uniform_loc(gl, p, "u_rect"), bx, by, bw, bh);
                gl.ActiveTexture(ffi::TEXTURE0);
                gl.BindTexture(ffi::TEXTURE_2D, texture);
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            }
            gl.BindVertexArray(0);
            gl.UseProgram(0);
        }
    }

    /// Outside-dim veil + clear hole + blue outline shared by screenshot
    /// selection and the recording crop cue.
    fn render_capture_veil(
        &self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        opacity: f32,
        interactive: bool,
    ) {
        use crate::backend::compositor_common::capture_veil::{
            capture_hole_wash, capture_scrim, outside_dim_rects,
        };

        if width <= 0.0 || height <= 0.0 || opacity <= 0.0 {
            return;
        }

        let screen_w = self.screen_w as f32;
        let screen_h = self.screen_h as f32;
        let [sr, sg, sb, sa] = capture_scrim();
        let [wr, wg, wb, wa] = capture_hole_wash();
        let (_, outline_color) = snap_preview_colors(self.snap_preview_color, opacity);
        let scrim_a = sa * opacity;
        let wash_a = wa * opacity;

        unsafe {
            self.bind_quad_vao(gl);
            gl.UseProgram(self.border_program);
            gl.UniformMatrix4fv(
                self.border_uniforms.projection,
                1,
                ffi::FALSE as u8,
                projection.as_ptr(),
            );
            gl.Uniform1f(self.border_uniforms.radius, 0.0);
            gl.Uniform1f(self.border_uniforms.radius_top, 0.0);

            // These non-overlapping tiles form one continuous veil. Only
            // their rasterized coverage may clip them, not per-tile SDF AA.
            gl.Uniform1i(self.border_uniforms.solid_fill, 1);
            for (rx, ry, rw, rh) in outside_dim_rects(screen_w, screen_h, (x, y, width, height)) {
                if rw <= 0.0 || rh <= 0.0 {
                    continue;
                }
                gl.Uniform4f(self.border_uniforms.rect, rx, ry, rw, rh);
                gl.Uniform2f(self.border_uniforms.size, rw, rh);
                gl.Uniform1f(self.border_uniforms.border_width, rw.max(rh));
                gl.Uniform4f(self.border_uniforms.border_color, sr, sg, sb, scrim_a);
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            }

            // Restore the normal AA path before the hole, outline and any
            // later border-program users. No early return crosses this scope.
            gl.Uniform1i(self.border_uniforms.solid_fill, 0);
            gl.Uniform1f(
                self.border_uniforms.radius,
                crate::backend::compositor_common::capture_veil::hole_radius(width, height),
            );
            gl.Uniform1f(
                self.border_uniforms.radius_top,
                crate::backend::compositor_common::capture_veil::hole_radius(width, height),
            );
            gl.Uniform4f(self.border_uniforms.rect, x, y, width, height);
            gl.Uniform2f(self.border_uniforms.size, width, height);
            gl.Uniform1f(self.border_uniforms.border_width, width.max(height));
            gl.Uniform4f(self.border_uniforms.border_color, wr, wg, wb, wash_a);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);

            gl.Uniform4f(
                self.border_uniforms.border_color,
                outline_color[0],
                outline_color[1],
                outline_color[2],
                outline_color[3],
            );
            gl.Uniform1f(
                self.border_uniforms.border_width,
                crate::backend::compositor_common::capture_veil::outline_width(width, height),
            );
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);

            if interactive {
                use crate::backend::compositor_common::capture_veil::handle_rects_on_output;
                for (hx, hy, hw, hh) in
                    handle_rects_on_output((x, y, width, height), screen_w, screen_h)
                {
                    gl.Uniform2f(self.border_uniforms.size, hw, hh);
                    gl.Uniform4f(self.border_uniforms.rect, hx, hy, hw, hh);
                    gl.Uniform1f(self.border_uniforms.border_width, hw.max(hh));
                    self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                }
            }
        }
    }

    /// Render the interactive recording crop cue after the recorder has copied
    /// the frame, keeping this overlay out of the encoded stream.
    ///
    /// The draw owns its GL state instead of inheriting it: on a frame the
    /// recorder captured, `capture_frame` leaves blending *disabled*, and an
    /// unblended scrim writes its near-black premultiplied colour straight
    /// over the local screen. The target is the post-delivery encoded output,
    /// so the border program's domain is pinned to encoded too — a
    /// scene-linear frame leaves it set for the linear target.
    pub(crate) fn render_recording_region_overlay(
        &self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear: bool,
    ) {
        let Some((x, y, width, height)) = self.recording_region_overlay else {
            return;
        };
        unsafe {
            self.enable_premultiplied_blend(gl);
            gl.UseProgram(self.border_program);
            gl.Uniform1i(self.border_uniforms.scene_linear, i32::from(scene_linear));
        }
        self.render_capture_veil(
            gl,
            projection,
            x as f32,
            y as f32,
            width as f32,
            height as f32,
            1.0,
            self.recording_region_interactive,
        );
    }

    /// Render peek mode ("boss key") overlay.
    /// Draws a dark overlay over everything, then redraws only the focused window
    /// at full opacity on top, creating a spotlight effect.
    ///
    /// `tail_scene_linear` follows the frame-tail domain table: true when this
    /// overlay draws into the common linear-sRGB target (deferred routes).
    pub(crate) fn render_peek_mode(
        &self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        focused: Option<u64>,
        scene: &[(u64, i32, i32, u32, u32)],
        tail_scene_linear: bool,
    ) {
        debug_assert_eq!(
            tail_domain::TailOverlayClass::Peek.domain(),
            tail_domain::TailOverlayDomain::CommonLinearAware
        );
        if self.peek_opacity <= 0.0 {
            return;
        }

        unsafe {
            gl.BindVertexArray(self.quad_vao);

            // Draw dark semi-transparent overlay over the entire screen
            gl.UseProgram(self.overview_bg_program);
            let rect_loc =
                gl.GetUniformLocation(self.overview_bg_program, b"u_rect\0".as_ptr() as *const _);
            let proj_loc = gl.GetUniformLocation(
                self.overview_bg_program,
                b"u_projection\0".as_ptr() as *const _,
            );
            let opacity_loc = gl.GetUniformLocation(
                self.overview_bg_program,
                b"u_opacity\0".as_ptr() as *const _,
            );
            let scene_linear_loc = gl.GetUniformLocation(
                self.overview_bg_program,
                b"u_scene_linear\0".as_ptr() as *const _,
            );

            if rect_loc >= 0 {
                gl.Uniform4f(
                    rect_loc,
                    0.0,
                    0.0,
                    self.screen_w as f32,
                    self.screen_h as f32,
                );
            }
            if proj_loc >= 0 {
                gl.UniformMatrix4fv(proj_loc, 1, ffi::FALSE as u8, projection.as_ptr());
            }
            if opacity_loc >= 0 {
                gl.Uniform1f(opacity_loc, 0.7 * self.peek_opacity.clamp(0.0, 1.0));
            }
            if scene_linear_loc >= 0 {
                gl.Uniform1i(scene_linear_loc, i32::from(tail_scene_linear));
            }
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);

            // Redraw the focused window plus any peek-excluded windows (e.g. the
            // status bar) on top at full opacity, mirroring the X11 backend where
            // `peek_exclude` classes keep full opacity during peek.
            gl.UseProgram(self.program);
            gl.UniformMatrix4fv(
                self.win_uniforms.projection,
                1,
                ffi::FALSE as u8,
                projection.as_ptr(),
            );

            // Popups and IME candidates stacked over the spotlight ride with
            // it (see `peek_spotlight_indices`).
            let spotlight = peek_spotlight_indices(
                scene,
                |id| {
                    focused == Some(id)
                        || self.windows.get(&id).is_some_and(|win| {
                            !win.class_name.is_empty()
                                && Self::class_matches_exclude(&win.class_name, &self.peek_exclude)
                        })
                },
                |id| self.is_unmanaged_overlay(id),
            );
            for &(id, x, y, w, h) in spotlight.iter().filter_map(|&index| scene.get(index)) {
                let win = match self.windows.get(&id) {
                    Some(w) => w,
                    None => continue,
                };

                let tex = match win.gl_texture {
                    Some(t) => t,
                    None => continue,
                };

                let (wx, wy, ww, wh) = (x as f32, y as f32, w as f32, h as f32);
                gl.Uniform4f(self.win_uniforms.rect, wx, wy, ww, wh);
                gl.Uniform1f(
                    self.win_uniforms.opacity,
                    window_shader_opacity(win.has_alpha, 1.0),
                );
                gl.Uniform1f(self.win_uniforms.radius, 6.0);
                gl.Uniform2f(self.win_uniforms.size, ww, wh);
                gl.Uniform1f(self.win_uniforms.dim, 1.0);

                let [cu, cv, cw, ch] = win.content_uv;
                let (uv_x, uv_y, uv_w, uv_h) = if win.y_inverted {
                    (cu, cv + ch, cw, -ch)
                } else {
                    (cu, cv, cw, ch)
                };
                gl.Uniform4f(self.win_uniforms.uv_rect, uv_x, uv_y, uv_w, uv_h);
                gl.Uniform1f(self.win_uniforms.ripple_progress, -1.0);
                gl.Uniform1f(self.win_uniforms.ripple_amplitude, 0.0);

                // The transform's forward stage is ignored by the shader when
                // drawing into the linear target, so only the encoded draw
                // (legacy/early-fallback routes on an active scene-linear
                // pipeline) needs the sRGB re-encode override.
                let color_transform = win.color_transform.map(|transform| {
                    if tail_scene_linear || !self.scene_linear_color_path_active() {
                        transform
                    } else {
                        transform_for_encoded_srgb(transform)
                    }
                });
                self.upload_window_color_transform(gl, color_transform, tail_scene_linear);

                gl.ActiveTexture(ffi::TEXTURE0);
                self.bind_window_texture(gl, tex);
                gl.Uniform1i(self.win_uniforms.texture, 0);

                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                self.reset_window_color_transform(gl);
            }
        }
    }

    /// Rasterise and upload every tab title, once per change rather than once
    /// per frame.
    ///
    /// Titles are drawn in the UI theme's ink with the configured system-UI
    /// font, the same as every other surface the compositor owns, so the ink
    /// is part of what a change invalidates: the focused cell reads in
    /// `title_ink` and the rest in the dimmer `label_ink`.
    pub(crate) fn refresh_tab_titles(&mut self, gl: &ffi::Gles2) {
        if !self.tab_titles_dirty {
            return;
        }
        self.tab_titles_dirty = false;

        let stale = std::mem::take(&mut self.tab_title_textures);
        unsafe {
            for (texture, _, _) in stale.into_iter().flatten().flatten() {
                gl.DeleteTextures(1, &texture);
            }
        }
        // The chip's cached line derives from the same titles (and the same
        // font and ink), so it goes with them and re-rasterises lazily the
        // next time the dwell shows it.
        if let Some((_, texture, _, _)) = self.tab_tooltip_texture.take()
            && texture != 0
        {
            unsafe { gl.DeleteTextures(1, &texture) };
        }

        let ui = ui_theme::palette();
        let config = crate::config::CONFIG.load();
        let font = config.system_ui_font();

        let mut cache = Vec::with_capacity(self.window_groups.len());
        let mut truncated = Vec::with_capacity(self.window_groups.len());
        for group in &self.window_groups {
            let count = group.tabs.len();
            let mut row = Vec::with_capacity(count);
            let mut truncated_row = Vec::with_capacity(count);
            for (index, tab) in group.tabs.iter().enumerate() {
                let mut cell_truncated = false;
                row.push(window_tabs::cell_rect(group.bar, count, index).and_then(
                    |[_, _, cell_w, cell_h]| {
                        // The strip's height is configurable, so the type is
                        // sized from the cell rather than from the system-UI
                        // font's own size, which would overflow it.
                        let size = window_tabs::title_font_size(cell_h);
                        let budget = window_tabs::title_budget(cell_w);
                        let text = compositor_font::fit_ui_text(&tab.title, font, size, budget);
                        // A cell whose raster differs from the whole line was
                        // cut — exactly the set that earns a dwell tooltip.
                        // The uncut reference costs one extra fit per title,
                        // paid once per refresh rather than per frame.
                        cell_truncated =
                            text != compositor_font::fit_ui_text(&tab.title, font, size, u32::MAX);
                        if text.is_empty() {
                            return None;
                        }
                        let ink = if tab.active {
                            ui.title_ink
                        } else {
                            ui.label_ink
                        };
                        let (pixels, w, h) =
                            compositor_font::render_ui_text_to_rgba(&text, font, size, ink);
                        if w == 0 || h == 0 {
                            return None;
                        }
                        let mut texture = 0u32;
                        unsafe {
                            gl.GenTextures(1, &mut texture);
                            if texture == 0 {
                                return None;
                            }
                            gl.BindTexture(ffi::TEXTURE_2D, texture);
                            gl.TexParameteri(
                                ffi::TEXTURE_2D,
                                ffi::TEXTURE_MIN_FILTER,
                                ffi::NEAREST as i32,
                            );
                            gl.TexParameteri(
                                ffi::TEXTURE_2D,
                                ffi::TEXTURE_MAG_FILTER,
                                ffi::NEAREST as i32,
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
                            gl.BindTexture(ffi::TEXTURE_2D, 0);
                        }
                        Some((texture, w, h))
                    },
                ));
                truncated_row.push(cell_truncated);
            }
            cache.push(row);
            truncated.push(truncated_row);
        }
        self.tab_title_textures = cache;
        self.tab_titles_truncated = truncated;
    }

    /// Paint every tab bar into the strip the window manager reserved for it.
    ///
    /// The strip is one of JWM's own surfaces, so it is drawn like the rest of
    /// them: a rounded track in the theme's card tone — frosted over a blurred
    /// backdrop under the glass themes, flat under Material — carrying one
    /// pill per window, the focused one raised as a chip and washed with the
    /// same accent the launcher marks its selected row with.
    ///
    /// Taking `&mut self` is what the frosted themes cost: the track samples
    /// the blurred scene, and that capture has to happen before the first
    /// cell is filled.
    pub(crate) fn render_tab_bar(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear: bool,
        protected_interior: Option<(i32, i32, u32, u32)>,
    ) -> bool {
        debug_assert_eq!(
            tail_domain::TailOverlayClass::TabBar.domain(),
            tail_domain::TailOverlayDomain::CommonLinearAware
        );
        // The hover chip eases in under the pointer like the other cues and
        // snaps off the frame the hover leaves. Advanced ahead of the empty
        // early-return so a cleared strip still releases the envelope.
        let hover_p = self.tab_hover_ease.advance_with_motion(
            std::time::Instant::now(),
            self.tab_hover,
            crate::config::CONFIG.load().motion_enabled(),
        );
        if self.tab_hover_ease.animating() {
            self.needs_render = true;
        }
        // The dwell tooltip rides the same channel: rest the pointer on a
        // truncated cell for `window_tabs::TOOLTIP_DWELL` and its full title
        // floats up in a chip off the strip. The dwell is policy, not motion,
        // so it advances regardless of the motion setting; only the chip's
        // fade eases. Both advance ahead of the empty early-return so a
        // cleared strip releases them the same frame.
        let tooltip_eligible = self.tab_hover.is_some_and(|(group_index, index)| {
            self.tab_titles_truncated
                .get(group_index)
                .and_then(|row| row.get(index))
                .copied()
                == Some(true)
        });
        // The dwell keys on the window, not the cell: the hover stays
        // positional (it is re-derived from the pointer on every relayout),
        // and the id is resolved from it here each frame. The same window
        // sliding to another index then keeps its rest, while a different
        // window landing under the resting pointer honestly restarts.
        let tooltip_window = self
            .tab_hover
            .and_then(|(group_index, index)| {
                self.window_groups
                    .get(group_index)
                    .and_then(|group| group.tabs.get(index))
            })
            .map(|tab| tab.window);
        self.tab_tooltip_dwell
            .advance(std::time::Instant::now(), tooltip_window, tooltip_eligible);
        if self.tab_tooltip_dwell.needs_frame() {
            // The dwell lapses on a clock, not on an event: frames must keep
            // coming or an idle screen sleeps through the chip's due moment.
            self.needs_render = true;
        }
        let tooltip_key = self.tab_tooltip_dwell.visible_key();
        let tooltip_p = self.tab_tooltip_ease.advance_with_motion(
            std::time::Instant::now(),
            tooltip_key,
            crate::config::CONFIG.load().motion_enabled(),
        );
        if self.tab_tooltip_ease.animating() {
            self.needs_render = true;
        }
        // A strip that just gained its second window eases in over
        // `window_tabs::APPEAR_DURATION` instead of popping at full alpha,
        // and a cell joining an already-shown strip does the same. The
        // envelopes run on a clock like the dwell's, so the pump mirrors it:
        // frames must keep coming while any of them is mid-flight. Advanced
        // ahead of the empty early-return like the envelopes above.
        self.tab_appears.advance(
            std::time::Instant::now(),
            &self.window_groups,
            crate::config::CONFIG.load().motion_enabled(),
        );
        if self.tab_appears.animating() {
            self.needs_render = true;
        }
        if self.window_groups.is_empty() {
            return true;
        }
        // Keep the tab clocks above in sync. Avoid a full backdrop blur and
        // all cell draws underneath an opaque, framebuffer-sized sky. The
        // prism captures its own backdrop after drawing the visible faces.
        if crate::backend::compositor_common::prism::overview_covers_frame(
            self.overview_active && !self.overview_entries.is_empty(),
            self.overview_opacity,
            self.overview_monitor,
            (self.screen_w, self.screen_h),
        ) {
            return true;
        }
        let mut preserved = true;
        let mut account_draw = |quad| {
            if let Some(interior) = protected_interior {
                preserved &= super::fbo_provenance::tab_quad_leaves_rect_visible(interior, quad);
            }
        };
        let ui = ui_theme::palette();
        self.ensure_glass_backdrop(gl, ui, projection, scene_linear);
        let accent = self.border_gradient_color_a;
        let tab_hover = self.tab_hover;
        let hover_scale = ui_theme::TAB_HOVER_ALPHA_SCALE * hover_p;

        let (text_rect, text_proj, text_tex, text_opacity) = unsafe {
            (
                super::get_uniform_loc(gl, self.sysui_text_program, "u_rect"),
                super::get_uniform_loc(gl, self.sysui_text_program, "u_projection"),
                super::get_uniform_loc(gl, self.sysui_text_program, "u_texture"),
                super::get_uniform_loc(gl, self.sysui_text_program, "u_opacity"),
            )
        };

        unsafe {
            gl.BindVertexArray(self.quad_vao);

            for (group_index, group) in self.window_groups.iter().enumerate() {
                let count = group.tabs.len();
                if !window_tabs::wants_bar(count) {
                    continue;
                }
                let Some([tx, ty, tw, th]) = window_tabs::track_rect(group.bar) else {
                    continue;
                };
                // The strip's appear envelope multiplies everything this bar
                // draws — track, raised cells and titles — as alpha only:
                // geometry and hit-testing keep the exact rectangles. Its
                // first frame draws nothing at all.
                let appear = self.tab_appears.bar_alpha(group.bar);
                if appear <= 0.0 {
                    continue;
                }

                // Track first, then every cell: a title must never end up
                // under the neighbouring cell's fill. `ui_fill_island` leaves
                // the border program bound for the pills that follow.
                let track_radius = window_tabs::pill_radius(th);
                account_draw([tx, ty, tw, th]);
                self.ui_fill_island(
                    gl,
                    projection,
                    ui,
                    tx,
                    ty,
                    tw,
                    th,
                    track_radius,
                    track_radius,
                    ui.card,
                    appear,
                    scene_linear,
                );

                for (index, tab) in group.tabs.iter().enumerate() {
                    // The focused cell is drawn raised; the hovered one takes
                    // the same chip at half strength so the pointer's target
                    // shows without competing with the focus, easing in with
                    // the envelope above. Anything else is the track showing
                    // through, which is what makes the raised cells read as
                    // lifted out of it. A hover index that outlived its group
                    // simply matches nothing here.
                    let hovered = tab_hover == Some((group_index, index)) && hover_p > 0.0;
                    if !tab.active && !hovered {
                        continue;
                    }
                    let Some([x, y, w, h]) = window_tabs::cell_rect(group.bar, count, index) else {
                        continue;
                    };
                    // The cell's own appear envelope (a window joining an
                    // already-shown strip) multiplies its pill as alpha only.
                    let cell_p = self.tab_appears.cell_alpha(group.bar, tab.window);
                    let radius = window_tabs::pill_radius(h);
                    account_draw([x, y, w, h]);
                    if tab.active {
                        self.sysui_fill_rounded(
                            gl,
                            x,
                            y,
                            w,
                            h,
                            radius,
                            [ui.chip[0], ui.chip[1], ui.chip[2], ui.chip[3] * cell_p],
                        );
                        self.sysui_fill_rounded(
                            gl,
                            x,
                            y,
                            w,
                            h,
                            radius,
                            [accent[0], accent[1], accent[2], ui.selection_alpha * cell_p],
                        );
                    } else {
                        self.sysui_fill_rounded(
                            gl,
                            x,
                            y,
                            w,
                            h,
                            radius,
                            [
                                ui.chip[0],
                                ui.chip[1],
                                ui.chip[2],
                                ui.chip[3] * hover_scale * cell_p,
                            ],
                        );
                        self.sysui_fill_rounded(
                            gl,
                            x,
                            y,
                            w,
                            h,
                            radius,
                            [
                                accent[0],
                                accent[1],
                                accent[2],
                                ui.selection_alpha * hover_scale * cell_p,
                            ],
                        );
                    }
                }

                let Some(titles) = self.tab_title_textures.get(group_index) else {
                    continue;
                };
                self.use_sysui_text_program(gl, scene_linear);
                self.set_projection_uniform(gl, text_proj, projection);
                gl.Uniform1i(text_tex, 0);
                gl.ActiveTexture(ffi::TEXTURE0);
                for (index, slot) in titles.iter().enumerate() {
                    let Some((texture, tw, th)) = slot else {
                        continue;
                    };
                    let Some([x, y, w, h]) = window_tabs::cell_rect(group.bar, count, index) else {
                        continue;
                    };
                    // The title fades with its cell's appear envelope, so a
                    // window joining an already-shown strip eases in whole
                    // rather than pill-first, text-first.
                    let cell_p = group.tabs.get(index).map_or(1.0, |tab| {
                        self.tab_appears.cell_alpha(group.bar, tab.window)
                    });
                    gl.Uniform1f(text_opacity, cell_p);
                    let (tw, th) = (*tw as f32, *th as f32);
                    let title_x = (x + (w - tw) * 0.5).round();
                    let title_y = (y + (h - th) * 0.5).round();
                    account_draw([title_x, title_y, tw, th]);
                    self.set_rect_uniform(gl, text_rect, title_x, title_y, tw, th);
                    gl.BindTexture(ffi::TEXTURE_2D, *texture);
                    self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                }
            }
        }

        // The chip draws over every strip and under nothing: placed off the
        // band, it can never cover the cell whose clicks must still land.
        // The dwell and the fade key on the window, so the cell is
        // re-resolved here: a relayout that slid it moves the chip along,
        // and a window that left the groups simply draws nothing.
        if let Some(window) = tooltip_key
            && tooltip_p > 0.0
            && let Some((group_index, index)) = window_tabs::find_tab(&self.window_groups, window)
        {
            self.render_tab_tooltip(gl, projection, group_index, index, tooltip_p, scene_linear);
            // The tooltip is outside the measured strip and can cover it.
            return protected_interior.is_none();
        }
        preserved
    }

    /// Float the full title of the truncated cell `(group_index, index)` in a
    /// chip off its strip, at `p` fade strength. Pure overlay: hit-testing is
    /// untouched, and [`window_tabs::tooltip_rect`] keeps the chip off the
    /// band and on the screen, so the pointer path and the click path are
    /// exactly as without it.
    fn render_tab_tooltip(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        group_index: usize,
        index: usize,
        p: f32,
        scene_linear: bool,
    ) {
        let Some((bar, cell, title)) = self.window_groups.get(group_index).and_then(|group| {
            let cell = window_tabs::cell_rect(group.bar, group.tabs.len(), index)?;
            Some((group.bar, cell, group.tabs.get(index)?.title.clone()))
        }) else {
            return;
        };
        let config = crate::config::CONFIG.load();
        let font = config.system_ui_font();
        let size = compositor_font::ui_font_pixel_size(font);
        // The chip re-ellipsizes against its own budget: a title that would
        // run off the screen is still cut, just against the screen instead
        // of the cell. On an output narrower than the full budget the line
        // ellipsizes harder, so the texture and the chip around it genuinely
        // fit.
        let text = compositor_font::fit_ui_text(
            &title,
            font,
            size,
            window_tabs::tooltip_text_budget(self.screen_w as f32),
        );
        if text.is_empty() {
            return;
        }
        self.update_tab_tooltip_texture(gl, &text);
        let Some((texture, tw, th)) = self
            .tab_tooltip_texture
            .as_ref()
            .map(|&(_, texture, tw, th)| (texture, tw, th))
        else {
            return;
        };

        let chip_w = tw as f32 + 2.0 * window_tabs::TOOLTIP_PAD_X;
        let chip_h = th as f32 + 2.0 * window_tabs::TOOLTIP_PAD_Y;
        let indicator_viewports =
            crate::backend::compositor_common::recording_indicator::recording_indicator_viewports(
                (self.screen_w, self.screen_h),
                self.monitors.iter().map(|&(_, x, y, w, h, _)| (x, y, w, h)),
            );
        // Tab chrome precedes the post-capture indicator texture update.
        // Use the cached label sizes here; first appearance or a wider clock
        // can change them later in this frame. Do not reorder GPU work for
        // tooltip avoidance.
        let placements =
            crate::backend::compositor_common::recording_indicator::recording_indicator_placements(
                &indicator_viewports,
                self.recording_indicator_texture
                    .as_ref()
                    .filter(|_| self.recording.is_active())
                    .map(|(_, _, w, h)| (*w as f32, *h as f32)),
                self.mic_indicator_texture
                    .as_ref()
                    .filter(|_| self.mic_indicator_active)
                    .map(|(_, _, w, h)| (*w as f32, *h as f32)),
            );
        let Some([x, y, w, h]) = crate::backend::compositor_common::recording_indicator::tooltip_avoiding_recording_chips(
            &placements,
            |avoid| window_tabs::tooltip_rect_avoiding(
                bar, cell, chip_w, chip_h,
                self.screen_w as f32, self.screen_h as f32, avoid,
            ),
        ) else {
            return;
        };

        let ui = ui_theme::palette();
        unsafe {
            gl.BindVertexArray(self.quad_vao);
            let radius = window_tabs::pill_radius(h);
            self.ui_fill_island(
                gl,
                projection,
                ui,
                x,
                y,
                w,
                h,
                radius,
                radius,
                ui.osd,
                p,
                scene_linear,
            );

            self.use_sysui_text_program(gl, scene_linear);
            let text_rect = super::get_uniform_loc(gl, self.sysui_text_program, "u_rect");
            let text_proj = super::get_uniform_loc(gl, self.sysui_text_program, "u_projection");
            let text_tex = super::get_uniform_loc(gl, self.sysui_text_program, "u_texture");
            let text_opacity = super::get_uniform_loc(gl, self.sysui_text_program, "u_opacity");
            self.set_projection_uniform(gl, text_proj, projection);
            gl.Uniform1i(text_tex, 0);
            gl.Uniform1f(text_opacity, p);
            gl.ActiveTexture(ffi::TEXTURE0);
            self.set_rect_uniform(
                gl,
                text_rect,
                (x + window_tabs::TOOLTIP_PAD_X).round(),
                (y + (h - th as f32) * 0.5).round(),
                tw as f32,
                th as f32,
            );
            gl.BindTexture(ffi::TEXTURE_2D, texture);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            gl.BindTexture(ffi::TEXTURE_2D, 0);
        }
    }

    /// Rasterise the chip's one line, re-rendering only when the text
    /// changed — the same text-keyed bargain `update_osd_texture` strikes.
    /// The cell's own title textures use NEAREST (they never scale); the
    /// chip matches the exposé labels' LINEAR instead, the family it reads
    /// as. [`Self::refresh_tab_titles`] frees the cache with the titles it
    /// derives from.
    fn update_tab_tooltip_texture(&mut self, gl: &ffi::Gles2, text: &str) {
        if self
            .tab_tooltip_texture
            .as_ref()
            .is_some_and(|(cached, _, _, _)| cached == text)
        {
            return;
        }
        if let Some((_, texture, _, _)) = self.tab_tooltip_texture.take()
            && texture != 0
        {
            unsafe { gl.DeleteTextures(1, &texture) };
        }
        let config = crate::config::CONFIG.load();
        let font = config.system_ui_font();
        let size = compositor_font::ui_font_pixel_size(font);
        let (pixels, w, h) =
            compositor_font::render_ui_text_to_rgba(text, font, size, ui_theme::palette().osd_ink);
        if w == 0 || h == 0 {
            return;
        }
        let mut texture = 0u32;
        unsafe {
            gl.GenTextures(1, &mut texture);
            if texture == 0 {
                return;
            }
            gl.BindTexture(ffi::TEXTURE_2D, texture);
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);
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
            gl.BindTexture(ffi::TEXTURE_2D, 0);
        }
        self.tab_tooltip_texture = Some((text.to_string(), texture, w, h));
    }

    #[allow(dead_code)]
    pub(crate) fn expose_hit_test(&self, x: f32, y: f32) -> Option<u64> {
        crate::backend::compositor_common::expose::hit(&self.expose_entries, x, y)
    }

    pub(crate) fn set_expose_hover(&mut self, x: f32, y: f32) {
        if self.expose_transfer.is_some() {
            return;
        }
        let hit_id = self.expose_hit_test(x, y);
        self.expose_select_id(hit_id);
    }

    /// Highlight the expose entry for `id` (`None` clears the highlight).
    /// Mouse hover and keyboard selection share this single highlight.
    pub(crate) fn expose_select_id(&mut self, id: Option<u64>) {
        let mut changed = false;

        for entry in &mut self.expose_entries {
            let should_hover = Some(entry.id) == id;
            if entry.is_hovered != should_hover {
                entry.is_hovered = should_hover;
                changed = true;
            }
        }

        if changed {
            self.needs_render = true;
        }
    }

    /// Move the expose highlight one grid step in `dir`.
    pub(crate) fn expose_move_selection(&mut self, dir: ExposeNavDirection) {
        let current = self
            .expose_entries
            .iter()
            .position(|entry| entry.is_hovered);
        let len = self.expose_entries.len();
        let cols = expose_grid_cols(len, self.screen_w as f32, self.screen_h as f32);
        let selected = move_expose_selection(current, dir, len, cols)
            .map(|index| self.expose_entries[index].id);
        self.expose_select_id(selected);
    }

    /// The currently highlighted expose entry's window, if any.
    pub(crate) fn expose_selected(&self) -> Option<u64> {
        self.expose_entries
            .iter()
            .find(|entry| entry.is_hovered)
            .map(|entry| entry.id)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        IME_POPUP_WINDOW_ID_PREFIX, SceneEntry, XDG_POPUP_WINDOW_ID_PREFIX, is_auxiliary_window_id,
        peek_spotlight_indices, snap_preview_colors, window_shader_opacity,
    };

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

    #[test]
    fn snap_preview_outline_stays_in_range_for_bright_or_opaque_colours() {
        // A 0.7 alpha doubles past 1 and a full blue channel boosts past 1;
        // unclamped, the FP16 linear target would blend a negative
        // destination term and decode the blue far past white.
        let (fill, outline) = snap_preview_colors([0.3, 0.6, 1.0, 0.7], 1.0);
        assert_eq!(fill, [0.3, 0.6, 1.0, 0.7]);
        assert!(
            outline.iter().all(|channel| (0.0..=1.0).contains(channel)),
            "outline out of range: {outline:?}"
        );
        assert_eq!(outline[2], 1.0);
        assert_eq!(outline[3], 1.0);

        // The shipped default colour already has a full blue channel.
        let (_, default_outline) = snap_preview_colors([0.3, 0.5, 1.0, 0.3], 1.0);
        assert_eq!(default_outline[2], 1.0);
        assert_eq!(default_outline[3], 0.6);
    }

    #[test]
    fn alpha_windows_are_drawn_with_the_texture_alpha_opacity() {
        // Negative honours the texture's alpha; positive forces RGB opaque.
        assert_eq!(window_shader_opacity(true, 0.9), -0.9);
        assert_eq!(window_shader_opacity(false, 0.9), 0.9);
        assert_eq!(window_shader_opacity(true, 1.0), -1.0);
        assert_eq!(window_shader_opacity(false, 1.0), 1.0);

        // Every thumbnail draw must sign the opacity by the client's alpha
        // the way the main scene does, or rounded CSD corners and translucent
        // backgrounds turn opaque black in expose, under the peek scrim and
        // in the tags-grid live cells.
        let expose = include_str!("expose.rs");
        let render = include_str!("render.rs");
        for (source, item, opacity) in [
            (expose, "pub(crate) fn render_expose", "opacity"),
            (expose, "pub(crate) fn render_peek_mode", "1.0"),
            (render, "unsafe fn render_tags_grid_live_cell", "1.0"),
        ] {
            let body = compact_body(source, &format!("{item}("));
            let signed = format!(
                "gl.Uniform1f(self.win_uniforms.opacity,{}(win.has_alpha,{opacity})",
                "window_shader_opacity"
            );
            assert!(
                body.contains(&signed),
                "{item} must sign its window opacity by has_alpha"
            );
            let unsigned = format!("gl.Uniform1f(self.win_uniforms.opacity,{opacity});");
            assert!(
                !body.contains(&unsigned),
                "{item} still forces alpha windows opaque"
            );
        }
    }

    fn entry(id: u64, x: i32, y: i32, w: u32, h: u32) -> SceneEntry {
        (id, x, y, w, h)
    }

    #[test]
    fn peek_spotlight_keeps_the_focused_windows_popups_above_it() {
        let focused = 1;
        let dimmed = 2;
        let menu = XDG_POPUP_WINDOW_ID_PREFIX | 7;
        let submenu = XDG_POPUP_WINDOW_ID_PREFIX | 8;
        let candidates = IME_POPUP_WINDOW_ID_PREFIX | 9;
        let foreign_menu = XDG_POPUP_WINDOW_ID_PREFIX | 10;
        let scene = [
            entry(focused, 0, 0, 800, 600),
            entry(dimmed, 1000, 0, 400, 400),
            // A menu opened inside the focused window...
            entry(menu, 700, 100, 200, 300),
            // ...its submenu, which overlaps the menu but not the window...
            entry(submenu, 880, 120, 100, 80),
            // ...an IME candidate list straddling the window's bottom edge...
            entry(candidates, 100, 580, 300, 40),
            // ...and a popup of the dimmed window, clear of the spotlight.
            entry(foreign_menu, 1100, 100, 100, 100),
        ];
        let spotlight = peek_spotlight_indices(&scene, |id| id == focused, is_auxiliary_window_id);
        let ids: Vec<u64> = spotlight.iter().map(|&index| scene[index].0).collect();
        assert_eq!(ids, vec![focused, menu, submenu, candidates]);
    }

    #[test]
    fn peek_spotlight_only_lifts_overlays_stacked_above_it() {
        let focused = 1;
        let excluded_bar = 3;
        let popup_below = XDG_POPUP_WINDOW_ID_PREFIX | 5;
        let bar_tooltip = XDG_POPUP_WINDOW_ID_PREFIX | 6;
        let touching = XDG_POPUP_WINDOW_ID_PREFIX | 7;
        let scene = [
            // An overlay stacked under the focused window stays dimmed: the
            // window covered it before peek, so it keeps covering it.
            entry(popup_below, 10, 10, 50, 50),
            entry(focused, 0, 0, 400, 300),
            entry(excluded_bar, 0, 1000, 1920, 30),
            // An excluded window's own popup rides with it too.
            entry(bar_tooltip, 20, 980, 100, 30),
            // Sharing an edge is not an overlap.
            entry(touching, 400, 0, 50, 50),
        ];
        let spotlight = peek_spotlight_indices(
            &scene,
            |id| id == focused || id == excluded_bar,
            is_auxiliary_window_id,
        );
        let ids: Vec<u64> = spotlight.iter().map(|&index| scene[index].0).collect();
        assert_eq!(ids, vec![focused, excluded_bar, bar_tooltip]);

        // No focus and nothing excluded: the scrim covers everything.
        assert!(peek_spotlight_indices(&scene, |_| false, is_auxiliary_window_id).is_empty());
    }

    #[test]
    fn the_recording_crop_veil_owns_its_blend_and_domain_state() {
        // On a frame the recorder captured, `capture_frame` leaves blending
        // disabled and the post-delivery target is the encoded output; the
        // crop cue must restore premultiplied blending and pin the border
        // program to the encoded domain before the veil draws, or its scrim
        // replaces the local screen with near-black.
        let body = compact_body(
            include_str!("expose.rs"),
            &format!("pub(crate) fn {}(", "render_recording_region_overlay"),
        );
        let veil = body
            .find(&format!("self.{}(", "render_capture_veil"))
            .expect("the crop cue draws the veil");
        let blend = body
            .find(&format!("self.{}(gl);", "enable_premultiplied_blend"))
            .expect("the crop cue must re-enable premultiplied blending");
        let domain = body
            .find(&format!(
                "gl.Uniform1i(self.border_uniforms.{},i32::from(scene_linear));",
                "scene_linear"
            ))
            .expect("the crop cue must select the bound target color domain");
        let program = body
            .find(&format!("gl.UseProgram(self.{});", "border_program"))
            .expect("the domain uniform needs the border program bound");
        assert!(blend < veil && program < domain && domain < veil);
    }

    #[test]
    fn snap_preview_uses_configured_rgba_and_derives_a_brighter_outline() {
        let (fill, outline) = snap_preview_colors([0.2, 0.4, 0.6, 0.3], 0.5);
        assert_eq!(fill, [0.2, 0.4, 0.6, 0.15]);
        assert_eq!(outline, [0.3, 0.6, 0.90000004, 0.3]);

        let (hidden, hidden_outline) = snap_preview_colors([0.2, 0.4, 0.6, 0.3], -1.0);
        assert_eq!(hidden[3], 0.0);
        assert_eq!(hidden_outline[3], 0.0);
    }

    /// The dwell chip appears on a clock, not on an event, so the strip's
    /// render path must keep the frame loop alive while a rest is pending —
    /// an idle screen would otherwise sleep through the moment the chip is
    /// due. Pin the wiring: the truncation set is recorded at title refresh,
    /// the live hover's window id feeds the dwell every drawn frame, a
    /// pending dwell arms `needs_render`, the fade follows the motion
    /// setting, and only the dwell's visible window is ever chipped — with
    /// its cell re-resolved at draw time so a relayout moves the chip with
    /// the window instead of restarting the rest.
    #[test]
    fn the_tab_bar_pumps_frames_while_a_tooltip_dwell_is_pending() {
        let compact: String = include_str!("expose.rs")
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();

        // Eligibility is the per-(group, index) truncation recorded when the
        // titles were last rasterised: a cell cut against its budget earns a
        // chip, one drawn whole never does.
        assert!(compact.contains(
            "cell_truncated=text!=compositor_font::fit_ui_text(&tab.title,font,size,u32::MAX);"
        ));
        assert!(compact.contains("self.tab_titles_truncated=truncated;"));

        // Every drawn frame feeds the live hover into the dwell.
        assert!(compact.contains("self.tab_tooltip_dwell.advance("));
        // While a chip is due but not up yet the pump stays armed: the
        // `needs_render = true` lands inside the `needs_frame` guard, behind
        // only its explaining comment.
        let guard = compact
            .find("ifself.tab_tooltip_dwell.needs_frame(){")
            .expect("the dwell pump guards on needs_frame");
        let armed = compact[guard..]
            .find("self.needs_render=true;")
            .expect("the dwell pump arms needs_render");
        assert!(
            armed < 400,
            "needs_render must be armed by the needs_frame guard"
        );

        // The fade takes the dwell's visible window and the motion setting,
        // so reduced motion snaps the chip but never skips the dwell.
        assert!(compact.contains("self.tab_tooltip_ease.advance_with_motion("));
        assert!(compact.contains("tooltip_key,crate::config::CONFIG.load().motion_enabled()"));
        // The chip draws for that visible window only, and only at a
        // strength above zero; the cell is re-resolved from the id so a
        // relayout cannot strand the chip where the window used to sit.
        assert!(compact.contains(
            "ifletSome(window)=tooltip_key&&tooltip_p>0.0&&letSome((group_index,index))=window_tabs::find_tab(&self.window_groups,window){self.render_tab_tooltip("
        ));
    }

    /// The exposé title hover-brighten rides the exact channel the scale and
    /// the ring already ride: the same hover id, the same eased envelope, the
    /// same existing frame pump — only the texture is a second, brighter
    /// copy, because the text shader clamps `u_opacity` to 1.0 and the theme
    /// ink is baked into the raster. Pin the wiring so a future refactor
    /// cannot silently drop the cue or grow a second frame source: the
    /// hovered cell re-draws its label from the bright cache at
    /// `opacity * hover_p` over the same rect, the copy is rasterised lazily
    /// on the draw path (GL is current there), and the brighten cache dies
    /// with the normal one.
    #[test]
    fn the_hovered_expose_cell_overlays_its_brightened_title_at_opacity_times_hover_p() {
        let compact: String = include_str!("expose.rs")
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();

        // The copy is built on the draw path from the same hover id and
        // envelope the scale and ring consume, rasterised from the theme's
        // title ink mixed toward white.
        assert!(compact.contains("self.ensure_expose_bright_title(gl,hovered_id,hover_p);"));
        assert!(compact.contains("brightened_title_ink(ui.title_ink)"));

        // The hovered cell — and only it — draws the bright texture over the
        // normal label at `opacity * hover_p`...
        assert!(compact.contains("ifentry.is_hovered&&hover_p>0.0"));
        assert!(compact.contains("gl.Uniform1f(text_opacity,opacity*hover_p);"));
        assert!(compact.contains("gl.BindTexture(ffi::TEXTURE_2D,bright);"));
        // ...and the grid-wide scalar is restored for the cells after it:
        // the plain fade is set again right after the overlay draw. (A bare
        // count would trip on this test's own string literals — the
        // positional window mirrors the dwell pump pin above.)
        let overlay = compact
            .find("gl.Uniform1f(text_opacity,opacity*hover_p);")
            .expect("the hovered cell draws its brighten at opacity * hover_p");
        let restore = compact[overlay..]
            .find("gl.Uniform1f(text_opacity,opacity);")
            .expect("the plain fade scalar is restored after the overlay");
        assert!(
            restore < 240,
            "the fade scalar must be restored right after the overlay draw"
        );

        // The brighten cache shares the normal cache's lifecycle: rebuilt
        // entry sets drop the copies so they re-derive lazily.
        assert!(compact.contains("self.expose_title_bright_textures=vec![None;cache.len()];"));

        // The frame pump is the hover ease's existing one — the brighten
        // adds no new frame source.
        assert!(compact.contains("ifself.expose_hover_ease.animating(){self.needs_render=true;}"));
    }

    /// A strip that gains its second window eases in on a clock, not on an
    /// event, so the strip's render path must keep the frame loop alive
    /// while an appear envelope is mid-flight — an idle screen would
    /// otherwise hang the strip half-faded. Pin the wiring: the live groups
    /// feed the envelopes every drawn frame, ahead of the empty early-return
    /// like the dwell's, a flying envelope arms `needs_render`, the motion
    /// setting rides the same advance, and the strip's draws consume the
    /// envelopes as alpha multipliers only — the geometry calls keep their
    /// exact no-envelope shape.
    #[test]
    fn the_tab_bar_pumps_frames_while_an_appear_envelope_is_flying() {
        let compact: String = include_str!("expose.rs")
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();

        // One advance per drawn frame, fed the live groups and the motion
        // setting (the trailing comma is the multi-line call's own).
        assert!(compact.contains(
            "self.tab_appears.advance(std::time::Instant::now(),&self.window_groups,crate::config::CONFIG.load().motion_enabled(),);"
        ));

        // While any envelope is mid-flight the pump stays armed: the
        // `needs_render = true` lands inside the `animating` guard, behind
        // only its explaining comment.
        let guard = compact
            .find("ifself.tab_appears.animating(){")
            .expect("the appear pump guards on animating");
        let armed = compact[guard..]
            .find("self.needs_render=true;")
            .expect("the appear pump arms needs_render");
        assert!(
            armed < 400,
            "needs_render must be armed by the animating guard"
        );

        // Consumed as alpha multipliers on the strip's own draws — the
        // track, the raised cells and their titles...
        assert!(compact.contains("self.tab_appears.bar_alpha(group.bar)"));
        assert!(compact.contains("self.tab_appears.cell_alpha(group.bar,tab.window)"));
        // ...while the geometry the hit test reproduces keeps its exact
        // envelope-free shape: appear is alpha-only. (The needle is joined
        // at runtime so this test's own source cannot match it.)
        assert!(compact.contains("window_tabs::cell_rect(group.bar,count,index)"));
        let scaled = ["window_tabs::cell_rect(group.bar,count,index)", "*appear"].concat();
        assert!(!compact.contains(&scaled));
    }
}
