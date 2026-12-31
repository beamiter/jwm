use super::{Compositor, SnapPreview, class_matches_exclude};
use crate::backend::api::ExposeNavDirection;
use crate::backend::compositor_common::expose::brightened_title_ink;
use crate::backend::compositor_common::ui_theme;
use crate::backend::compositor_common::window_tabs::{self, TabGroup};
use crate::backend::compositor_font;
use crate::backend::x11::compositor_common::expose::{
    expose_grid_cols, move_expose_selection, tick_expose_entries,
};
use glow::HasContext;

use super::CompositorConnection;

impl<C: CompositorConnection> Compositor<C> {
    // =========================================================================
    // 5.1 Expose / Mission Control mode
    // =========================================================================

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

    pub(super) fn render_pair_divider(&mut self, proj: &[f32; 16]) {
        let state = self.pair_divider_state();
        if state.is_none() {
            unsafe {
                self.pair_divider
                    .release(|texture| self.gl.delete_texture(texture));
            }
            return;
        }
        let mut overlay = std::mem::take(&mut self.pair_divider);
        unsafe {
            overlay.refresh(
                |pixels, w, h| self.upload_text_texture(pixels, w, h),
                |texture| self.gl.delete_texture(texture),
            );
        }
        self.pair_divider = overlay;
        let Some(state) = state else {
            return;
        };
        unsafe {
            self.gl.use_program(Some(self.border_program));
            self.gl.uniform_matrix_4_f32_slice(
                self.border_uniforms.projection.as_ref(),
                false,
                proj,
            );
            self.gl.bind_vertex_array(Some(self.quad_vao));
            for control in crate::backend::compositor_common::pair_divider::controls(&state) {
                self.paint_panel_control(control);
            }
            if let Some((&texture, [x, y, w, h])) = self.pair_divider.badge() {
                self.gl.use_program(Some(self.hud_text_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.hud_text_uniforms.projection.as_ref(),
                    false,
                    proj,
                );
                self.gl
                    .uniform_1_i32(self.hud_text_uniforms.texture.as_ref(), 0);
                self.gl
                    .uniform_1_f32(self.hud_text_uniforms.opacity.as_ref(), 1.);
                self.gl
                    .uniform_4_f32(self.hud_text_uniforms.rect.as_ref(), x, y, w, h);
                self.gl.active_texture(glow::TEXTURE0);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                self.gl.bind_texture(glow::TEXTURE_2D, None);
            }
            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
    }

    pub(crate) fn set_expose_search(&mut self, search: Option<crate::backend::api::ExposeSearch>) {
        if self.expose_search != search {
            self.expose_search = search;
            self.refresh_expose_title_textures();
            self.needs_render = true;
        }
    }

    pub(crate) fn set_expose_shelf(
        &mut self,
        shelf: Option<std::sync::Arc<crate::backend::compositor_common::expose::shelf::Shelf>>,
    ) {
        self.expose_shelf = shelf;
        self.expose_transfer = None;
    }

    pub(crate) fn set_expose_transfer(
        &mut self,
        cue: Option<crate::backend::compositor_common::expose::TransferCue>,
    ) {
        if self.expose_active && self.expose_transfer != cue {
            self.expose_transfer = cue;
            self.needs_render = true;
        }
    }

    /// Activate or deactivate expose mode.
    /// `windows` contains (x11_win, x, y, w, h, title) for each window to
    /// arrange; the sanitized title labels the thumbnail, an empty one
    /// draws no label.
    pub(crate) fn set_expose_mode(
        &mut self,
        active: bool,
        windows: Vec<(u32, i32, i32, u32, u32, String)>,
    ) {
        if !self.expose_enabled {
            return;
        }

        if active {
            let motion = crate::config::CONFIG.load().motion_enabled();
            let previous = if self.expose_active {
                self.expose_entries.as_slice()
            } else {
                &[]
            };
            self.expose_opacity = if !motion || windows.is_empty() {
                1.
            } else if previous.is_empty() {
                0.
            } else {
                self.expose_opacity
            };
            self.expose_entries = crate::backend::compositor_common::expose::rebuild(
                [self.screen_w as f32, self.screen_h as f32],
                self.expose_gap,
                windows,
                previous,
                self.expose_shelf.as_deref(),
                motion,
            );
            // A new entry set is a new grid: the hover cue starts over from
            // nothing rather than resuming at full strength on a cell the
            // previous exposé left hovered.
            self.expose_hover_ease.clear();
            // The label textures derive from the entry set, so they rebuild
            // with it; the fly-in animation itself never invalidates them
            // (the raster is fitted to the settled cell width).
            self.refresh_expose_title_textures();

            self.expose_active = true;
            self.expose_start = Some(std::time::Instant::now());
        } else {
            // Deactivating - animate back to original positions
            self.expose_active = false;
            self.expose_search = None;
            self.expose_shelf = None;
            self.expose_transfer = None;
            if !crate::config::CONFIG.load().motion_enabled() {
                self.expose_entries.clear();
                self.expose_opacity = 0.;
            }
            self.expose_start = Some(std::time::Instant::now());
        }
        self.needs_render = true;
    }

    /// Tick expose animation. Called from render_frame.
    pub(super) fn tick_expose(&mut self) -> bool {
        if self.expose_entries.is_empty() {
            return false;
        }

        let result = tick_expose_entries(
            &mut self.expose_entries,
            self.expose_active,
            &mut self.expose_opacity,
            1.0 / 60.0_f32,
        );
        if result.clear_entries {
            self.expose_entries.clear();
        }

        result.keep_animating
    }

    /// Render expose overlay. Called from render_frame after borders, before post-process.
    pub(super) fn render_expose(&mut self, proj: &[f32; 16]) {
        if (!self.expose_active && self.expose_entries.is_empty()) || self.expose_opacity <= 0.0 {
            return;
        }

        // The hover ring eases in on the cell under the pointer rather than
        // snapping on; hover leaving snaps it off the same frame. Overlay
        // only — hit-testing keeps the unscaled entry geometry.
        let hovered_id = self.expose_selected();
        let hover_p = self.expose_hover_ease.advance_with_motion(
            std::time::Instant::now(),
            hovered_id,
            crate::config::CONFIG.load().motion_enabled(),
        );
        if self.expose_hover_ease.animating() {
            self.needs_render = true;
        }
        if let Some(id) = hovered_id {
            self.ensure_expose_bright_title(id);
        }

        unsafe {
            // Dark overlay background
            self.gl.use_program(Some(self.overview_bg_program));
            self.gl.uniform_matrix_4_f32_slice(
                self.overview_bg_uniforms.projection.as_ref(),
                false,
                proj,
            );
            self.gl.uniform_4_f32(
                self.overview_bg_uniforms.rect.as_ref(),
                0.0,
                0.0,
                self.screen_w as f32,
                self.screen_h as f32,
            );
            self.gl.uniform_1_f32(
                self.overview_bg_uniforms.opacity.as_ref(),
                self.expose_opacity,
            );
            self.gl.bind_vertex_array(Some(self.quad_vao));
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

            // Draw each window at its current animated position
            self.gl.use_program(Some(self.program));
            self.gl
                .uniform_matrix_4_f32_slice(self.win_uniforms.projection.as_ref(), false, proj);
            self.gl.uniform_1_i32(self.win_uniforms.texture.as_ref(), 0);
            self.gl
                .uniform_4_f32(self.win_uniforms.uv_rect.as_ref(), 0.0, 0.0, 1.0, 1.0);
            self.gl.active_texture(glow::TEXTURE0);
            // The window program's uniforms are sticky: the main pass leaves
            // the last window's `desat` (and any ripple) behind, so the
            // thumbnails would take on whatever was on top of the stack.
            self.gl.uniform_1_f32(self.win_uniforms.desat.as_ref(), 0.0);
            self.gl
                .uniform_1_f32(self.win_uniforms.ripple_progress.as_ref(), -1.0);
            self.gl
                .uniform_1_f32(self.win_uniforms.ripple_amplitude.as_ref(), 0.0);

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
                self.gl.use_program(Some(self.border_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.border_uniforms.projection.as_ref(),
                    false,
                    proj,
                );
                for control in shelf.controls(&style, self.expose_transfer.and_then(|c| c.target)) {
                    self.paint_panel_control(control);
                }
                self.gl.use_program(Some(self.program));
            }
            for (index, miniature) in crate::backend::compositor_common::expose::paint_order(
                &self.expose_entries,
                self.expose_transfer,
                self.expose_shelf.as_deref(),
                [self.screen_w as f32, self.screen_h as f32],
            ) {
                let entry = &self.expose_entries[index];
                let [x, y, w, h] = miniature.unwrap_or([
                    entry.current_x,
                    entry.current_y,
                    entry.current_w,
                    entry.current_h,
                ]);
                let anchor = miniature.is_none()
                    && self.expose_transfer.is_some_and(|cue| cue.source == index);
                let opacity = if anchor { opacity * 0.46 } else { opacity };
                let radius = if miniature.is_some() {
                    self.corner_radius.min(w.min(h) * 0.09)
                } else {
                    self.corner_radius
                };
                let wt = match self.windows.get(&entry.id) {
                    Some(wt) => wt,
                    None => continue,
                };

                self.gl
                    .uniform_1_f32(self.win_uniforms.opacity.as_ref(), opacity);
                self.gl
                    .uniform_1_f32(self.win_uniforms.radius.as_ref(), radius);
                self.gl.uniform_1_f32(self.win_uniforms.dim.as_ref(), 1.0);
                self.gl.uniform_2_f32(self.win_uniforms.size.as_ref(), w, h);
                self.gl
                    .uniform_4_f32(self.win_uniforms.rect.as_ref(), x, y, w, h);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(wt.gl_texture));
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

                // Highlight border while hovered, fading in with the ease
                // above and snapping off with it.
                if entry.is_hovered && hover_p > 0.0 && miniature.is_none() {
                    self.gl.use_program(Some(self.border_program));
                    self.gl.uniform_matrix_4_f32_slice(
                        self.border_uniforms.projection.as_ref(),
                        false,
                        proj,
                    );
                    self.gl
                        .uniform_1_f32(self.border_uniforms.border_width.as_ref(), 3.0);
                    self.gl.uniform_4_f32(
                        self.border_uniforms.border_color.as_ref(),
                        0.4,
                        0.6,
                        1.0,
                        opacity * hover_p,
                    );
                    self.set_border_radii(radius, radius);
                    self.gl
                        .uniform_2_f32(self.border_uniforms.size.as_ref(), w, h);
                    self.gl
                        .uniform_4_f32(self.border_uniforms.rect.as_ref(), x, y, w, h);
                    self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

                    // Restore window program
                    self.gl.use_program(Some(self.program));
                    self.gl.uniform_matrix_4_f32_slice(
                        self.win_uniforms.projection.as_ref(),
                        false,
                        proj,
                    );
                    self.gl.uniform_1_i32(self.win_uniforms.texture.as_ref(), 0);
                    self.gl
                        .uniform_4_f32(self.win_uniforms.uv_rect.as_ref(), 0.0, 0.0, 1.0, 1.0);
                }
            }

            // Title labels come last, under one text-program bind for the
            // whole grid: a label must never end up under a neighbour's
            // thumbnail or hover ring while cells are still flying in. A
            // label is pure overlay — hit-testing still sees only the entry
            // geometry — riding the expose fade exactly like the thumbnails.
            if !self.expose_title_textures.is_empty() {
                self.gl.use_program(Some(self.hud_text_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.hud_text_uniforms.projection.as_ref(),
                    false,
                    proj,
                );
                self.gl
                    .uniform_1_i32(self.hud_text_uniforms.texture.as_ref(), 0);
                self.gl
                    .uniform_1_f32(self.hud_text_uniforms.opacity.as_ref(), opacity);
                self.gl.active_texture(glow::TEXTURE0);
                for (index, (entry, slot)) in self
                    .expose_entries
                    .iter()
                    .zip(self.expose_title_textures.iter())
                    .enumerate()
                {
                    let Some((texture, tw, th)) = slot else {
                        continue;
                    };
                    let (tw, th) = (*tw as f32, *th as f32);
                    let Some([lx, ly, lw, lh]) = entry.caption(
                        [
                            entry.current_x,
                            entry.current_y,
                            entry.current_w,
                            entry.current_h,
                        ],
                        [tw, th],
                    ) else {
                        continue;
                    };
                    self.gl.uniform_4_f32(
                        self.hud_text_uniforms.rect.as_ref(),
                        lx.round(),
                        ly.round(),
                        lw,
                        lh,
                    );
                    self.gl.bind_texture(glow::TEXTURE_2D, Some(*texture));
                    self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

                    if entry.is_hovered
                        && hover_p > 0.0
                        && let Some(Some((bright, _, _))) =
                            self.expose_title_bright_textures.get(index)
                    {
                        self.gl.uniform_1_f32(
                            self.hud_text_uniforms.opacity.as_ref(),
                            opacity * hover_p,
                        );
                        self.gl.bind_texture(glow::TEXTURE_2D, Some(*bright));
                        self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                        self.gl
                            .uniform_1_f32(self.hud_text_uniforms.opacity.as_ref(), opacity);
                    }
                }
                if self.expose_active
                    && self.expose_search.is_some()
                    && let Some(Some((texture, w, h))) = self.expose_title_textures.last()
                {
                    let config = crate::config::CONFIG.load();
                    let size = compositor_font::ui_font_pixel_size(config.system_ui_font());
                    if let Some(bar) =
                        crate::backend::compositor_common::expose::search::SearchBar::new(
                            [0., 0., self.screen_w as f32, self.screen_h as f32],
                            size,
                        )
                    {
                        self.gl.uniform_4_f32(
                            self.hud_text_uniforms.rect.as_ref(),
                            bar.rect[0],
                            bar.rect[1],
                            *w as f32,
                            *h as f32,
                        );
                        self.gl.bind_texture(glow::TEXTURE_2D, Some(*texture));
                        self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                    }
                }
                if self.expose_active
                    && let Some(shelf) = &self.expose_shelf
                {
                    for (index, [cx, cy]) in shelf.label_positions(self.expose_transfer) {
                        let Some(&Some((tex, w, h))) = self
                            .expose_title_textures
                            .get(self.expose_entries.len() + index)
                        else {
                            continue;
                        };
                        let (w, h) = (w as f32, h as f32);
                        self.gl.uniform_4_f32(
                            self.hud_text_uniforms.rect.as_ref(),
                            (cx - w * 0.5).round(),
                            (cy - h * 0.5).round(),
                            w,
                            h,
                        );
                        self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                        self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                    }
                }
            }

            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
    }

    /// Rasterise and upload every expose entry's title, once per entry-set
    /// change rather than once per frame — the same bargain
    /// [`Self::refresh_tab_titles`] strikes.
    ///
    /// The raster is fitted against the cell the fly-in animation settles
    /// into (`target_w`), never the in-flight rect, so pure geometry motion
    /// cannot invalidate the cache. Labels use the configured system-UI font
    /// at the cube overview's window-title size and the theme's `title_ink`,
    /// so an expose label reads as the same text the other overviews draw.
    pub(super) fn refresh_expose_title_textures(&mut self) {
        let stale = std::mem::take(&mut self.expose_title_textures);
        let stale_bright = std::mem::take(&mut self.expose_title_bright_textures);
        unsafe {
            for (texture, _, _) in stale.into_iter().flatten() {
                self.gl.delete_texture(texture);
            }
            for (texture, _, _) in stale_bright.into_iter().flatten() {
                self.gl.delete_texture(texture);
            }
        }

        let ui = ui_theme::palette();
        let config = crate::config::CONFIG.load();
        let font = config.system_ui_font();
        let size = compositor_font::ui_font_pixel_size(font);

        let mut cache = Vec::with_capacity(self.expose_entries.len());
        for entry in &self.expose_entries {
            // A `None` slot is "no label": an empty title, a title too long
            // for even the ellipsis, or a failed upload all draw nothing
            // rather than an empty box.
            let budget = entry.title_budget();
            let text = &entry.title;
            let slot = if text.is_empty() {
                None
            } else {
                let (pixels, w, h) = crate::backend::compositor_common::expose::label::raster(
                    text,
                    font,
                    size,
                    ui.title_ink,
                    ui.panel,
                    budget,
                );
                if w == 0 || h == 0 {
                    None
                } else {
                    unsafe { self.upload_text_texture(&pixels, w, h) }
                        .map(|texture| (texture, w, h))
                }
            };
            cache.push(slot);
        }
        for (entry, slot) in self.expose_entries.iter_mut().zip(&cache) {
            entry.label_size = slot
                .as_ref()
                .map_or([0.; 2], |(_, w, h)| [*w as f32, *h as f32]);
        }
        self.expose_title_bright_textures = vec![None; cache.len()];
        if let Some(shelf) = &self.expose_shelf {
            for (pixels, w, h) in shelf.labels(font, size) {
                let texture = if w == 0 || h == 0 {
                    None
                } else {
                    unsafe { self.upload_text_texture(&pixels, w, h) }
                        .map(|texture| (texture, w, h))
                };
                cache.push(texture);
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
                unsafe { self.upload_text_texture(&pixels, w, h) }.map(|texture| (texture, w, h)),
            );
        }
        self.expose_title_textures = cache;
    }

    /// Rasterise the hovered entry's brighter title copy on first use.
    fn ensure_expose_bright_title(&mut self, hovered_id: u32) {
        let Some(index) = self
            .expose_entries
            .iter()
            .position(|entry| entry.id == hovered_id)
        else {
            return;
        };
        if self
            .expose_title_bright_textures
            .get(index)
            .is_some_and(Option::is_some)
        {
            return;
        }
        if self
            .expose_title_textures
            .get(index)
            .and_then(|slot| slot.as_ref())
            .is_none()
        {
            if let Some(slot) = self.expose_title_bright_textures.get_mut(index) {
                *slot = None;
            }
            return;
        }
        let entry = &self.expose_entries[index];
        let budget = entry.title_budget();
        let ui = ui_theme::palette();
        let config = crate::config::CONFIG.load();
        let font = config.system_ui_font();
        let size = compositor_font::ui_font_pixel_size(font);
        let text = &entry.title;
        let uploaded = if text.is_empty() {
            None
        } else {
            let (pixels, w, h) = crate::backend::compositor_common::expose::label::raster(
                text,
                font,
                size,
                brightened_title_ink(ui.title_ink),
                ui.panel,
                budget,
            );
            if w == 0 || h == 0 {
                None
            } else {
                unsafe { self.upload_text_texture(&pixels, w, h) }.map(|texture| (texture, w, h))
            }
        };
        if let Some(slot) = self.expose_title_bright_textures.get_mut(index) {
            *slot = uploaded;
        }
    }

    /// Handle mouse hover in expose mode.
    #[allow(dead_code)]
    pub(super) fn expose_set_hover(&mut self, x: f32, y: f32) {
        if self.expose_transfer.is_some() {
            return;
        }
        let hit_id = self.expose_click(x, y);
        self.expose_select_id(hit_id);
    }

    /// Highlight the expose entry for `id` (`None` clears the highlight).
    /// Mouse hover and keyboard selection share this single highlight.
    pub(crate) fn expose_select_id(&mut self, id: Option<u32>) {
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
    pub(crate) fn expose_selected(&self) -> Option<u32> {
        self.expose_entries
            .iter()
            .find(|entry| entry.is_hovered)
            .map(|entry| entry.id)
    }

    /// A hit is a probe. Only the WM can end a pending click or drag.
    pub(crate) fn expose_click(&self, x: f32, y: f32) -> Option<u32> {
        crate::backend::compositor_common::expose::hit(&self.expose_entries, x, y)
    }

    // =========================================================================
    // 5.2 Smart Snap Preview
    // =========================================================================

    pub(crate) fn reset_window_reflow(&mut self, xid: u32) {
        self.window_reflow.forget(xid);
    }

    pub(crate) fn set_layout_preview(&mut self, preview: crate::backend::api::LayoutPreview) {
        if self.capture_selection_active {
            return;
        }
        if !self.snap_preview_enabled
            || self.snap_preview_color[3] <= 0.
            || !self.monitor_shades.is_empty()
            || self.system_ui.is_some()
            || self.overview_active
            || self.expose_active
            || self.transition_active()
        {
            self.clear_snap_preview_immediate();
            return;
        }
        let flash = !matches!(
            preview.kind,
            crate::backend::api::LayoutPreviewKind::Insert { .. }
        );
        if self.layout_preview.reset_before(&preview) || preview.target.normalized().is_none() {
            self.clear_snap_preview_immediate();
        } else {
            self.layout_preview.clear();
        }
        let motion = crate::config::CONFIG.load().motion_enabled();
        if (flash && !motion) || preview.target.normalized().is_none() {
            return;
        }
        let target = preview.target;
        self.set_snap_preview(Some((target.x, target.y, target.width, target.height)));
        self.layout_preview.set(preview, std::time::Instant::now());
    }

    /// Instantly remove the snap preview (no fade-out animation).
    pub(crate) fn clear_snap_preview_immediate(&mut self) {
        self.layout_preview.clear();
        self.snap_hint.clear();
        self.snap_target = None;
        self.snap_preview_spring = None;
        self.snap_preview_spring_tick = None;
        self.needs_render = true;
    }

    pub(crate) fn set_snap_hint(&mut self, hint: Option<crate::backend::api::SnapHint>) {
        let hint = hint.filter(|_| {
            self.snap_preview_enabled
                && !self.capture_selection_active
                && !self.layout_preview.active()
                && self.snap_target.is_some()
        });
        if self.snap_hint.set(hint) {
            self.needs_render = true;
        }
    }

    pub(crate) fn set_snap_preview(&mut self, preview: Option<(f32, f32, f32, f32)>) {
        // A new geometric target is decorated only after policy validates it.
        self.snap_hint.clear();
        if self.layout_preview.active() {
            self.clear_snap_preview_immediate();
        }
        // Window snapping may be disabled independently of capture. The
        // live crop must still track the pointer and clear on exit.
        if !self.snap_preview_enabled && !self.capture_selection_active {
            if self.snap_target.is_some() {
                self.clear_snap_preview_immediate();
            }
            return;
        }

        let now = std::time::Instant::now();
        let first_or_snap = self.snap_target.is_none()
            || self.capture_selection_active
            || !crate::config::CONFIG.load().motion_enabled();
        if let Some((x, y, w, h)) = preview
            && first_or_snap
        {
            self.snap_preview_spring = Some(super::RectSpring::at([x, y, w, h]));
            self.snap_preview_spring_tick = Some(now);
        }
        // Do not charge idle time on a settled zone to the next zone.
        if let (Some(sp), Some(spring), Some(next)) =
            (&self.snap_target, &self.snap_preview_spring, preview)
            && next != (sp.x, sp.y, sp.w, sp.h)
            && !spring.is_animating([sp.x, sp.y, sp.w, sp.h])
        {
            self.snap_preview_spring_tick = Some(now);
        }
        update_snap_preview_state(
            &mut self.snap_target,
            preview,
            now,
            self.snap_animation_duration_ms.max(1) as f32,
        );
        self.needs_render = true;
    }

    /// Tick snap preview animation. Returns true if still animating.
    pub(super) fn tick_snap_preview(&mut self) -> bool {
        let duration_ms = self.snap_animation_duration_ms.max(1) as f32;
        if self.layout_preview.active() {
            let motion = crate::config::CONFIG.load().motion_enabled();
            if self.capture_selection_active
                || self.system_ui.is_some()
                || self.expose_active
                || self.overview_active
                || !self.monitor_shades.is_empty()
                || self.transition_active()
            {
                self.clear_snap_preview_immediate();
                return false;
            }
            if let Some(alpha) = self.layout_preview.flash_opacity(std::time::Instant::now()) {
                if alpha <= 0. || !motion {
                    self.clear_snap_preview_immediate();
                    return false;
                }
                if let Some(sp) = &mut self.snap_target {
                    sp.opacity = alpha;
                }
                return true;
            }
            if !motion && let Some(sp) = &mut self.snap_target {
                sp.opacity = 1.;
                self.snap_preview_spring = None;
                return false;
            }
        }
        if let Some(ref mut sp) = self.snap_target {
            let now = std::time::Instant::now();
            let elapsed = sp.start.elapsed().as_millis() as f32;
            let (opacity, mut still_animating) =
                snap_preview_animation_state(elapsed, duration_ms, sp.fading_out, sp.start_opacity);
            sp.opacity = opacity;
            let morph_enabled =
                !self.capture_selection_active && crate::config::CONFIG.load().motion_enabled();
            if let Some(spring) = self.snap_preview_spring.as_mut() {
                let dt = self
                    .snap_preview_spring_tick
                    .replace(now)
                    .map_or(0.0, |last| {
                        now.saturating_duration_since(last).as_secs_f32()
                    });
                let target = [sp.x, sp.y, sp.w, sp.h];
                spring.advance(target, dt, morph_enabled);
                if spring.is_animating(target) {
                    still_animating = true;
                }
            }
            if sp.fading_out && !still_animating {
                self.snap_target = None;
                self.snap_preview_spring = None;
                self.snap_preview_spring_tick = None;
                return false;
            }
            still_animating
        } else {
            self.snap_preview_spring = None;
            self.snap_preview_spring_tick = None;
            false
        }
    }

    /// Render snap preview rectangle. Called from render_frame.
    ///
    /// Tiling snap keeps the classic filled blue rect. Interactive screenshot
    /// selection (`capture_selection_active`) switches to the outside-dim
    /// veil so the pick matches recording's crop cue.
    pub(super) fn render_snap_preview(&mut self, proj: &[f32; 16]) {
        let mut overlay = std::mem::take(&mut self.layout_preview);
        unsafe {
            overlay.refresh_badge(
                |pixels, w, h| {
                    self.gl.active_texture(glow::TEXTURE0);
                    self.upload_text_texture(pixels, w, h)
                },
                |texture| self.gl.delete_texture(texture),
            );
        }
        self.layout_preview = overlay;
        let mut snap_badge = std::mem::take(&mut self.snap_hint);
        unsafe {
            snap_badge.refresh_badge(
                self.snap_preview_color,
                |pixels, w, h| {
                    self.gl.active_texture(glow::TEXTURE0);
                    self.upload_text_texture(pixels, w, h)
                },
                |texture| self.gl.delete_texture(texture),
            );
        }
        self.snap_hint = snap_badge;
        let sp = match &self.snap_target {
            Some(sp) if sp.opacity > 0.0 => sp,
            _ => return,
        };

        if self.capture_selection_active {
            let adjustable = self
                .screenshot_toolbar
                .as_ref()
                .and_then(|bar| bar.crop)
                .is_some_and(|crop| crop.adjustable);
            self.render_capture_veil(proj, sp.x, sp.y, sp.w, sp.h, sp.opacity, adjustable);
            return;
        }

        unsafe {
            // Use the border shader to draw a filled translucent rectangle
            self.gl.use_program(Some(self.border_program));
            self.gl.uniform_matrix_4_f32_slice(
                self.border_uniforms.projection.as_ref(),
                false,
                proj,
            );
            self.gl.bind_vertex_array(Some(self.quad_vao));

            let [r, g, b, a] = self.snap_preview_color;
            let alpha = a * sp.opacity;

            let (sx, sy, sw, sh) = if let Some(spring) = self.snap_preview_spring {
                let [rx, ry, rw, rh] = spring.current();
                (rx, ry, rw, rh)
            } else {
                (sp.x, sp.y, sp.w, sp.h)
            };

            if self.layout_preview.active() {
                let primary = [sx, sy, sw, sh];
                for control in self.layout_preview.controls(
                    primary,
                    self.snap_preview_color,
                    sp.opacity,
                    self.corner_radius,
                ) {
                    self.paint_panel_control(control);
                }
                if a > 0.
                    && let Some((texture, [x, y, w, h])) = self.layout_preview.badge(primary)
                {
                    self.gl.use_program(Some(self.hud_text_program));
                    self.gl.uniform_matrix_4_f32_slice(
                        self.hud_text_uniforms.projection.as_ref(),
                        false,
                        proj,
                    );
                    self.gl
                        .uniform_1_i32(self.hud_text_uniforms.texture.as_ref(), 0);
                    self.gl
                        .uniform_1_f32(self.hud_text_uniforms.opacity.as_ref(), sp.opacity);
                    self.gl
                        .uniform_4_f32(self.hud_text_uniforms.rect.as_ref(), x, y, w, h);
                    self.gl.active_texture(glow::TEXTURE0);
                    self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                    self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                    self.gl.bind_texture(glow::TEXTURE_2D, None);
                }
                self.gl.bind_vertex_array(None);
                self.gl.use_program(None);
                return;
            }

            // Draw a filled rectangle using a very large border width
            // (effectively fills the entire rect as a "border")
            let fill_size = sw.max(sh);
            self.gl
                .uniform_1_f32(self.border_uniforms.border_width.as_ref(), fill_size);
            self.gl
                .uniform_4_f32(self.border_uniforms.border_color.as_ref(), r, g, b, alpha);
            self.set_border_radii(self.corner_radius, self.corner_radius);
            self.gl
                .uniform_2_f32(self.border_uniforms.size.as_ref(), sw, sh);
            self.gl
                .uniform_4_f32(self.border_uniforms.rect.as_ref(), sx, sy, sw, sh);
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

            // Draw a brighter border outline on top
            self.gl
                .uniform_1_f32(self.border_uniforms.border_width.as_ref(), 2.0);
            self.gl.uniform_4_f32(
                self.border_uniforms.border_color.as_ref(),
                r * 1.5,
                g * 1.5,
                b * 1.5,
                alpha * 2.0,
            );
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

            if a > 0.
                && let Some((texture, [x, y, w, h])) = self.snap_hint.badge([sx, sy, sw, sh])
            {
                self.gl.use_program(Some(self.hud_text_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.hud_text_uniforms.projection.as_ref(),
                    false,
                    proj,
                );
                self.gl
                    .uniform_1_i32(self.hud_text_uniforms.texture.as_ref(), 0);
                self.gl
                    .uniform_1_f32(self.hud_text_uniforms.opacity.as_ref(), sp.opacity);
                self.gl
                    .uniform_4_f32(self.hud_text_uniforms.rect.as_ref(), x, y, w, h);
                self.gl.active_texture(glow::TEXTURE0);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                self.gl.bind_texture(glow::TEXTURE_2D, None);
            }
            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
    }

    /// Outside-dim veil + clear hole + blue outline shared by screenshot
    /// selection and the recording crop cue.
    fn render_capture_veil(
        &self,
        proj: &[f32; 16],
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
        let [pr, pg, pb, pa] = self.snap_preview_color;
        let outline_r = (pr * 1.5).min(1.0);
        let outline_g = (pg * 1.5).min(1.0);
        let outline_b = (pb * 1.5).min(1.0);
        let outline_a = (pa * 2.0 * opacity).min(1.0);
        let scrim_a = sa * opacity;
        let wash_a = wa * opacity;

        unsafe {
            self.gl.use_program(Some(self.border_program));
            self.gl.uniform_matrix_4_f32_slice(
                self.border_uniforms.projection.as_ref(),
                false,
                proj,
            );
            self.gl.bind_vertex_array(Some(self.quad_vao));
            self.set_border_radii(0.0, 0.0);

            // These non-overlapping tiles form one continuous veil. Only
            // their rasterized coverage may clip them, not per-tile SDF AA.
            self.gl
                .uniform_1_i32(self.border_uniforms.solid_fill.as_ref(), 1);
            for (rx, ry, rw, rh) in outside_dim_rects(screen_w, screen_h, (x, y, width, height)) {
                if rw <= 0.0 || rh <= 0.0 {
                    continue;
                }
                self.gl
                    .uniform_2_f32(self.border_uniforms.size.as_ref(), rw, rh);
                self.gl
                    .uniform_4_f32(self.border_uniforms.rect.as_ref(), rx, ry, rw, rh);
                self.gl
                    .uniform_1_f32(self.border_uniforms.border_width.as_ref(), rw.max(rh));
                self.gl.uniform_4_f32(
                    self.border_uniforms.border_color.as_ref(),
                    sr,
                    sg,
                    sb,
                    scrim_a,
                );
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }

            // Restore the normal AA path before the hole, outline and any
            // later border-program users. No early return crosses this scope.
            self.gl
                .uniform_1_i32(self.border_uniforms.solid_fill.as_ref(), 0);

            // Soft wash inside the pick so it still reads as selected.
            let hole_r =
                crate::backend::compositor_common::capture_veil::hole_radius(width, height);
            self.set_border_radii(hole_r, hole_r);
            self.gl
                .uniform_2_f32(self.border_uniforms.size.as_ref(), width, height);
            self.gl
                .uniform_4_f32(self.border_uniforms.rect.as_ref(), x, y, width, height);
            self.gl.uniform_1_f32(
                self.border_uniforms.border_width.as_ref(),
                width.max(height),
            );
            self.gl.uniform_4_f32(
                self.border_uniforms.border_color.as_ref(),
                wr,
                wg,
                wb,
                wash_a,
            );
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

            // Brighter outline.
            self.gl.uniform_1_f32(
                self.border_uniforms.border_width.as_ref(),
                crate::backend::compositor_common::capture_veil::outline_width(width, height),
            );
            self.gl.uniform_4_f32(
                self.border_uniforms.border_color.as_ref(),
                outline_r,
                outline_g,
                outline_b,
                outline_a,
            );
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

            if interactive {
                use crate::backend::compositor_common::capture_veil::handle_rects_on_output;
                for (hx, hy, hw, hh) in handle_rects_on_output(
                    (x, y, width, height),
                    self.screen_w as f32,
                    self.screen_h as f32,
                ) {
                    self.gl
                        .uniform_2_f32(self.border_uniforms.size.as_ref(), hw, hh);
                    self.gl
                        .uniform_4_f32(self.border_uniforms.rect.as_ref(), hx, hy, hw, hh);
                    self.gl
                        .uniform_1_f32(self.border_uniforms.border_width.as_ref(), hw.max(hh));
                    self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                }
            }

            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
    }

    /// Draw the interactive recording crop cue after frame capture so the
    /// highlight stays visible locally without being baked into the video.
    pub(super) fn render_recording_region_overlay(&self, proj: &[f32; 16]) {
        let Some((x, y, width, height)) = self.recording_region_overlay else {
            return;
        };
        self.render_capture_veil(
            proj,
            x as f32,
            y as f32,
            width as f32,
            height as f32,
            1.0,
            self.recording_region_interactive,
        );
    }

    // =========================================================================
    // 5.3 Window Peek (Boss Key)
    // =========================================================================

    /// Toggle peek mode. When active, all windows fade to transparent.
    pub(crate) fn set_peek_mode(&mut self, active: bool) {
        if !self.peek_enabled {
            return;
        }
        if active == self.peek_active {
            return;
        }
        self.peek_active = active;
        self.peek_start = Some(std::time::Instant::now());
        self.needs_render = true;
    }

    /// Tick peek animation. Returns true if still animating.
    pub(super) fn tick_peek(&mut self) -> bool {
        if self.peek_start.is_none() {
            return false;
        }
        let dt = 1.0 / 60.0_f32;
        let speed = 5.0_f32;

        if self.peek_active {
            // Fade out: 1.0 -> 0.0
            self.peek_opacity = (self.peek_opacity - dt * speed).max(0.0);
            if self.peek_opacity <= 0.0 {
                self.peek_opacity = 0.0;
                self.peek_start = None;
                return false;
            }
        } else {
            // Fade in: 0.0 -> 1.0
            self.peek_opacity = (self.peek_opacity + dt * speed).min(1.0);
            if self.peek_opacity >= 1.0 {
                self.peek_opacity = 1.0;
                self.peek_start = None;
                return false;
            }
        }
        true
    }

    /// Returns the peek opacity multiplier for a given window class.
    /// Excluded windows maintain full opacity.
    pub(super) fn peek_opacity_for(&self, class_name: &str) -> f32 {
        if !self.peek_active && self.peek_opacity >= 1.0 {
            return 1.0;
        }
        if class_matches_exclude(class_name, &self.peek_exclude) {
            return 1.0;
        }
        self.peek_opacity
    }

    // =========================================================================
    // 5.4 Window Tabs Rendering
    // =========================================================================

    /// Take the tab bars the window manager reserved. Each group carries the
    /// strip the layout made room for, so the compositor paints where there is
    /// space instead of deriving a position from a window's geometry — which
    /// is what used to put the bar on top of the status bar.
    pub(crate) fn set_window_groups(&mut self, groups: Vec<TabGroup>) {
        if self.window_groups == groups {
            return;
        }
        self.window_groups = groups;
        // Sync the appear envelopes against the new set the moment it
        // changes: when the last strip goes away the render loop gates the
        // per-frame advance off entirely, and without this a strip that
        // vanished behind that gate would hand its settled envelope to the
        // next strip reserving the same rectangle — the pop this mechanism
        // exists to prevent.
        self.tab_appears.advance(
            std::time::Instant::now(),
            &self.window_groups,
            crate::config::CONFIG.load().motion_enabled(),
        );
        // Re-derive the hovered cell against the new layout: the tab under
        // the pointer may sit at another index now, or be gone entirely.
        self.tab_hover = tab_hover_for_pointer(
            &self.window_groups,
            self.pointer_seen.then_some((self.mouse_x, self.mouse_y)),
        );
        // A group change is the only thing that can invalidate a title: the
        // text, the cell width and the focus flag all live in it.
        self.tab_titles_dirty = true;
        self.needs_render = true;
    }

    /// Rasterise and upload every tab title, once per change. Doing it per
    /// frame instead — a CPU text raster plus a texture create, upload and
    /// delete for every tab — is pure waste on a desktop that is not moving.
    ///
    /// Titles are drawn in the UI theme's ink with the configured system-UI
    /// font, the same as every other surface the compositor owns, so the ink
    /// is part of what a change invalidates: the focused cell reads in
    /// `title_ink` and the rest in the dimmer `label_ink`.
    pub(super) fn refresh_tab_titles(&mut self) {
        if !self.tab_titles_dirty {
            return;
        }
        self.tab_titles_dirty = false;

        let stale = std::mem::take(&mut self.tab_title_textures);
        unsafe {
            for (texture, _, _) in stale.into_iter().flatten().flatten() {
                self.gl.delete_texture(texture);
            }
            // The chip's cached line derives from the same titles (and the
            // same font and ink), so it goes with them and re-rasterises
            // lazily the next time the dwell shows it.
            if let Some((_, texture, _, _)) = self.tab_tooltip_texture.take() {
                self.gl.delete_texture(texture);
            }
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
                        let texture = unsafe { self.upload_text_texture(&pixels, w, h) }?;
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

    /// Upload rasterised UI text (tab titles, expose labels) as a texture.
    unsafe fn upload_text_texture(&self, pixels: &[u8], w: u32, h: u32) -> Option<glow::Texture> {
        unsafe {
            let texture = self.gl.create_texture().ok()?;
            self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            self.gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                w as i32,
                h as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(pixels)),
            );
            self.gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR as i32,
            );
            self.gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MAG_FILTER,
                glow::LINEAR as i32,
            );
            self.gl.bind_texture(glow::TEXTURE_2D, None);
            Some(texture)
        }
    }

    /// Paint every tab bar. Called from render_frame once the windows are down.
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
    pub(super) fn render_tab_bar(&mut self, proj: &[f32; 16]) {
        // The hover chip eases in under the pointer like the other cues and
        // snaps off the frame the hover leaves.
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
        // fade eases.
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
        // frames must keep coming while any of them is mid-flight.
        self.tab_appears.advance(
            std::time::Instant::now(),
            &self.window_groups,
            crate::config::CONFIG.load().motion_enabled(),
        );
        if self.tab_appears.animating() {
            self.needs_render = true;
        }
        // Keep the tab clocks above in sync. Avoid a full backdrop blur and
        // all cell draws underneath an opaque, framebuffer-sized sky. The
        // prism captures its own backdrop after drawing the visible faces.
        if crate::backend::compositor_common::prism::overview_covers_frame(
            self.overview_active && !self.overview_closing && !self.overview_windows.is_empty(),
            self.overview_opacity,
            (
                self.overview_mon_x,
                self.overview_mon_y,
                self.overview_mon_w,
                self.overview_mon_h,
            ),
            (self.screen_w, self.screen_h),
        ) {
            return;
        }
        let ui = ui_theme::palette();
        self.ensure_glass_backdrop(ui);
        let accent = self.border_gradient_color_a;
        let tab_hover = self.tab_hover;
        let hover_scale = ui_theme::TAB_HOVER_ALPHA_SCALE * hover_p;

        unsafe {
            self.gl.bind_vertex_array(Some(self.quad_vao));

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
                self.ui_fill_island(
                    proj,
                    ui,
                    tx,
                    ty,
                    tw,
                    th,
                    track_radius,
                    track_radius,
                    ui.card,
                    appear,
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
                    if tab.active {
                        self.sysui_fill_rounded(
                            x,
                            y,
                            w,
                            h,
                            radius,
                            [ui.chip[0], ui.chip[1], ui.chip[2], ui.chip[3] * cell_p],
                        );
                        self.sysui_fill_rounded(
                            x,
                            y,
                            w,
                            h,
                            radius,
                            [accent[0], accent[1], accent[2], ui.selection_alpha * cell_p],
                        );
                    } else {
                        self.sysui_fill_rounded(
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
                self.gl.use_program(Some(self.hud_text_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.hud_text_uniforms.projection.as_ref(),
                    false,
                    proj,
                );
                self.gl
                    .uniform_1_i32(self.hud_text_uniforms.texture.as_ref(), 0);
                self.gl.active_texture(glow::TEXTURE0);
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
                    self.gl
                        .uniform_1_f32(self.hud_text_uniforms.opacity.as_ref(), cell_p);
                    let (tw, th) = (*tw as f32, *th as f32);
                    self.gl.uniform_4_f32(
                        self.hud_text_uniforms.rect.as_ref(),
                        (x + (w - tw) * 0.5).round(),
                        (y + (h - th) * 0.5).round(),
                        tw,
                        th,
                    );
                    self.gl.bind_texture(glow::TEXTURE_2D, Some(*texture));
                    self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                }
            }

            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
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
            self.render_tab_tooltip(proj, group_index, index, tooltip_p);
        }
    }

    /// Float the full title of the truncated cell `(group_index, index)` in a
    /// chip off its strip, at `p` fade strength. Pure overlay: hit-testing is
    /// untouched, and [`window_tabs::tooltip_rect`] keeps the chip off the
    /// band and on the screen, so the pointer path and the click path are
    /// exactly as without it.
    fn render_tab_tooltip(&mut self, proj: &[f32; 16], group_index: usize, index: usize, p: f32) {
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
        self.update_tab_tooltip_texture(&text);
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
                self.monitor_rects
                    .iter()
                    .map(|&(_, x, y, w, h)| (x, y, w, h)),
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
                    .filter(|_| self.recording_active)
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
            self.gl.bind_vertex_array(Some(self.quad_vao));
            let radius = window_tabs::pill_radius(h);
            self.ui_fill_island(proj, ui, x, y, w, h, radius, radius, ui.osd, p);

            self.gl.use_program(Some(self.hud_text_program));
            self.gl.uniform_matrix_4_f32_slice(
                self.hud_text_uniforms.projection.as_ref(),
                false,
                proj,
            );
            self.gl
                .uniform_1_i32(self.hud_text_uniforms.texture.as_ref(), 0);
            self.gl
                .uniform_1_f32(self.hud_text_uniforms.opacity.as_ref(), p);
            self.gl.active_texture(glow::TEXTURE0);
            self.gl.uniform_4_f32(
                self.hud_text_uniforms.rect.as_ref(),
                (x + window_tabs::TOOLTIP_PAD_X).round(),
                (y + (h - th as f32) * 0.5).round(),
                tw as f32,
                th as f32,
            );
            self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
    }

    /// Rasterise the chip's one line, re-rendering only when the text
    /// changed — the same text-keyed bargain the OSD label strikes.
    /// [`Self::refresh_tab_titles`] frees the cache with the titles it
    /// derives from.
    fn update_tab_tooltip_texture(&mut self, text: &str) {
        if self
            .tab_tooltip_texture
            .as_ref()
            .is_some_and(|(cached, _, _, _)| cached == text)
        {
            return;
        }
        if let Some((_, texture, _, _)) = self.tab_tooltip_texture.take() {
            unsafe { self.gl.delete_texture(texture) };
        }
        let config = crate::config::CONFIG.load();
        let font = config.system_ui_font();
        let size = compositor_font::ui_font_pixel_size(font);
        let (pixels, w, h) =
            compositor_font::render_ui_text_to_rgba(text, font, size, ui_theme::palette().osd_ink);
        if w == 0 || h == 0 {
            return;
        }
        if let Some(texture) = unsafe { self.upload_text_texture(&pixels, w, h) } {
            self.tab_tooltip_texture = Some((text.to_string(), texture, w, h));
        }
    }

    // =========================================================================
    // 5.5 Live Window Thumbnail API
    // =========================================================================

    /// Request a live thumbnail for a window. Delegates to capture_window_thumbnail.
    /// Future: add caching logic.
    pub(crate) fn request_live_thumbnail(
        &self,
        x11_win: u32,
        max_size: u32,
    ) -> Option<(Vec<u8>, u32, u32)> {
        self.capture_window_thumbnail(x11_win, max_size)
    }
}

/// The tab cell to paint as hovered. `pointer` is `None` until a real pointer
/// position has been reported: `(0.0, 0.0)` is both the field's initial value
/// and a perfectly legal place for the pointer to be, so the coordinates alone
/// cannot tell "never saw the pointer" from "pointer at the origin". Without
/// the distinction, the first groups a freshly created compositor is handed
/// light the first cell of any strip that contains the origin — a hidden
/// status bar, or a bar that is not at the top — and the phantom hover sits
/// there until the user moves the mouse.
fn tab_hover_for_pointer(
    groups: &[TabGroup],
    pointer: Option<(f32, f32)>,
) -> Option<(usize, usize)> {
    let (x, y) = pointer?;
    window_tabs::tab_hover_at(groups, x, y)
}

/// Retarget only on a visibility change. Pointer motion can publish the same
/// request many times between frames; it must not restart the fade clock.
fn update_snap_preview_state(
    state: &mut Option<SnapPreview>,
    preview: Option<(f32, f32, f32, f32)>,
    now: std::time::Instant,
    duration_ms: f32,
) {
    let Some(sp) = state.as_mut() else {
        if let Some((x, y, w, h)) = preview {
            *state = Some(SnapPreview {
                x,
                y,
                w,
                h,
                opacity: 0.0,
                start_opacity: 0.0,
                start: now,
                fading_out: false,
            });
        }
        return;
    };
    if let Some((x, y, w, h)) = preview {
        (sp.x, sp.y, sp.w, sp.h) = (x, y, w, h);
    }
    let fading_out = preview.is_none();
    if sp.fading_out != fading_out {
        // Sample the old fade at the transition time, including time elapsed
        // since the last rendered frame, so reversing never jumps to 0 or 1.
        let elapsed = now.saturating_duration_since(sp.start).as_secs_f32() * 1000.0;
        sp.opacity =
            snap_preview_animation_state(elapsed, duration_ms, sp.fading_out, sp.start_opacity).0;
        sp.start_opacity = sp.opacity;
        sp.start = now;
        sp.fading_out = fading_out;
    }
}

fn snap_preview_animation_state(
    elapsed_ms: f32,
    duration_ms: f32,
    fading_out: bool,
    start_opacity: f32,
) -> (f32, bool) {
    let t = (elapsed_ms / duration_ms.max(1.0)).clamp(0.0, 1.0);
    let target = if fading_out { 0.0 } else { 1.0 };
    let opacity = start_opacity + (target - start_opacity) * t;
    (opacity, t < 1.0)
}

#[cfg(test)]
mod tests {
    use super::{
        TabGroup, snap_preview_animation_state, tab_hover_for_pointer, update_snap_preview_state,
    };
    use crate::backend::compositor_common::window_tabs::Tab;

    #[test]
    fn repeated_snap_preview_requests_do_not_restart_fades() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let rect = Some((0.0, 0.0, 100.0, 100.0));
        let mut state = None;
        update_snap_preview_state(&mut state, rect, now, 100.0);
        update_snap_preview_state(&mut state, rect, now + Duration::from_millis(50), 100.0);
        let sp = state.as_ref().unwrap();
        assert_eq!(
            sp.start, now,
            "motion must not restart an unpainted fade-in"
        );
        assert_eq!(
            snap_preview_animation_state(50.0, 100.0, false, sp.start_opacity),
            (0.5, true)
        );

        let hide = now + Duration::from_millis(100);
        update_snap_preview_state(&mut state, None, hide, 100.0);
        update_snap_preview_state(&mut state, None, hide + Duration::from_millis(150), 100.0);
        let sp = state.as_ref().unwrap();
        assert_eq!(
            sp.start, hide,
            "empty-hover motion must not restart fade-out"
        );
        assert_eq!(
            snap_preview_animation_state(150.0, 100.0, true, sp.start_opacity),
            (0.0, false)
        );
    }

    #[test]
    fn reversing_snap_preview_fade_preserves_current_opacity() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let rect = Some((0.0, 0.0, 100.0, 100.0));
        let mut state = None;
        update_snap_preview_state(&mut state, rect, now, 100.0);
        update_snap_preview_state(&mut state, None, now + Duration::from_millis(50), 100.0);
        assert_eq!(state.as_ref().unwrap().start_opacity, 0.5);
        let moved = Some((20.0, 30.0, 120.0, 130.0));
        update_snap_preview_state(&mut state, moved, now + Duration::from_millis(70), 100.0);
        let sp = state.as_ref().unwrap();
        assert!((sp.start_opacity - 0.4).abs() < 0.0001);
        assert_eq!((sp.x, sp.y, sp.w, sp.h), moved.unwrap());
        assert!(!sp.fading_out);
        let (opacity, animating) =
            snap_preview_animation_state(50.0, 100.0, false, sp.start_opacity);
        assert!((opacity - 0.7).abs() < 0.0001);
        assert!(animating);
    }

    fn strip_at(bar: [f32; 4]) -> Vec<TabGroup> {
        vec![TabGroup {
            bar,
            tabs: vec![
                Tab {
                    title: "left".to_string(),
                    active: true,
                    window: 1,
                },
                Tab {
                    title: "right".to_string(),
                    active: false,
                    window: 2,
                },
            ],
        }]
    }

    #[test]
    fn an_unseen_pointer_hovers_no_tab_even_when_the_strip_holds_the_origin() {
        // A hidden status bar (or one anchored anywhere but the top) puts the
        // strip over (0, 0), which is also the compositor's initial pointer
        // value. Until a real position arrives, no cell may light up.
        let groups = strip_at([0.0, 0.0, 800.0, 24.0]);
        assert_eq!(tab_hover_for_pointer(&groups, None), None);
        assert_eq!(
            tab_hover_for_pointer(&groups, Some((0.0, 0.0))),
            Some((0, 0))
        );
    }

    #[test]
    fn a_seen_pointer_still_reports_the_cell_it_is_over() {
        let groups = strip_at([100.0, 40.0, 800.0, 24.0]);
        assert_eq!(
            tab_hover_for_pointer(&groups, Some((700.0, 50.0))),
            Some((0, 1))
        );
        assert_eq!(tab_hover_for_pointer(&groups, Some((10.0, 10.0))), None);
        // A strip away from the origin cannot be hovered by the initial
        // value either, so the gate changes nothing for the common case.
        assert_eq!(tab_hover_for_pointer(&groups, None), None);
    }

    #[test]
    fn snap_preview_stops_animating_at_steady_state() {
        assert_eq!(
            snap_preview_animation_state(50.0, 100.0, false, 0.0),
            (0.5, true)
        );
        assert_eq!(
            snap_preview_animation_state(100.0, 100.0, false, 0.0),
            (1.0, false)
        );
        assert_eq!(
            snap_preview_animation_state(150.0, 100.0, false, 0.0),
            (1.0, false)
        );
    }

    #[test]
    fn snap_preview_fade_out_finishes_transparent() {
        assert_eq!(
            snap_preview_animation_state(50.0, 100.0, true, 1.0),
            (0.5, true)
        );
        assert_eq!(
            snap_preview_animation_state(100.0, 100.0, true, 1.0),
            (0.0, false)
        );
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

    /// A strip that gains its second window eases in on a clock, not on an
    /// event, so the strip's render path must keep the frame loop alive
    /// while an appear envelope is mid-flight — an idle screen would
    /// otherwise hang the strip half-faded. Pin the wiring: the live groups
    /// feed the envelopes every drawn frame, a flying envelope arms
    /// `needs_render`, the motion setting rides the same advance, and the
    /// strip's draws consume the envelopes as alpha multipliers only — the
    /// geometry calls keep their exact no-envelope shape. The membership
    /// sync inside `set_window_groups` is what keeps a strip that vanished
    /// behind the renderer's empty-set gate from handing its settled
    /// envelope to the next strip reserving the same rectangle.
    #[test]
    fn the_tab_bar_pumps_frames_while_an_appear_envelope_is_flying() {
        let compact: String = include_str!("expose.rs")
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();

        // One advance per drawn frame, fed the live groups and the motion
        // setting (the trailing comma is the multi-line call's own)...
        let frame_advance = "self.tab_appears.advance(std::time::Instant::now(),&self.window_groups,crate::config::CONFIG.load().motion_enabled(),);";
        assert!(compact.contains(frame_advance));
        // ...plus the membership sync the moment the set changes, so an
        // empty-set render gap cannot strand a settled envelope.
        let setter = compact
            .find("fnset_window_groups(")
            .expect("set_window_groups exists");
        let sync = compact[setter..]
            .find(frame_advance)
            .expect("set_window_groups syncs the appear envelopes");
        assert!(sync < 700, "the membership sync belongs to the set change");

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
