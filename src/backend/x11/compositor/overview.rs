use super::Compositor;
use super::CompositorConnection;
use super::OverviewEntry;
use super::math::mat4_mul;
use super::prism::{OverviewLighting, PrismFace, PrismPass, build_prism_pieces, mirror_matrix};
use super::{SnapshotDrawCoordinates, SnapshotTextureStorage, snapshot_texture_uv_rect};
use crate::backend::compositor_common::prism::{
    OverviewScene, max_title_texture_width, overview_accent,
};
use crate::backend::compositor_common::ui_theme;
use crate::backend::compositor_font;
use glow::HasContext;

impl<C: CompositorConnection> Compositor<C> {
    pub(super) fn clear_overview_snapshots(&mut self) {
        unsafe {
            for entry in &mut self.overview_windows {
                if let Some(texture) = entry.snapshot_texture.take() {
                    self.gl.delete_texture(texture);
                }
            }
        }
    }

    pub(super) fn clear_overview_title_textures(&mut self) {
        unsafe {
            for entry in &mut self.overview_windows {
                if let Some((texture, _, _)) = entry.title_texture.take() {
                    self.gl.delete_texture(texture);
                }
            }
        }
    }

    /// Drop every compositor-owned overview resource without playing the exit
    /// animation. Config hot-disable uses this path because no later frame may
    /// assume the disabled feature still owns snapshots or modal scene state.
    pub(super) fn clear_overview_mode_immediate(&mut self) {
        self.clear_overview_snapshots();
        self.clear_overview_title_textures();
        self.overview_windows.clear();
        self.overview_active = false;
        self.overview_closing = false;
        self.overview_opacity = 0.0;
        self.overview_motion = Default::default();
        self.needs_render = true;
    }

    pub(super) fn create_overview_title_textures(&mut self) {
        let max_w = max_title_texture_width(self.overview_mon_w);
        // The same face, size and ink the tab strip paints its titles with, so
        // an overview label reads as part of the same UI rather than a
        // separate overlay with its own typography.
        let ui = ui_theme::palette();
        let config = crate::config::CONFIG.load();
        let font = config.system_ui_font();
        let size = compositor_font::ui_font_pixel_size(font);

        let textures: Vec<Option<(glow::Texture, u32, u32)>> = self
            .overview_windows
            .iter()
            .map(|entry| {
                let text = compositor_font::fit_ui_text(&entry.title, font, size, max_w);
                if text.is_empty() {
                    return None;
                }
                let (pixels, w, h) =
                    compositor_font::render_ui_text_to_rgba(&text, font, size, ui.title_ink);
                if w == 0 || h == 0 {
                    return None;
                }
                unsafe {
                    let tex = self.gl.create_texture().ok()?;
                    self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                    // P6C: Allocate texture storage first
                    self.gl.tex_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        glow::RGBA8 as i32,
                        w as i32,
                        h as i32,
                        0,
                        glow::RGBA,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(None), // Allocate without data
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
                    self.gl.tex_parameter_i32(
                        glow::TEXTURE_2D,
                        glow::TEXTURE_WRAP_S,
                        glow::CLAMP_TO_EDGE as i32,
                    );
                    self.gl.tex_parameter_i32(
                        glow::TEXTURE_2D,
                        glow::TEXTURE_WRAP_T,
                        glow::CLAMP_TO_EDGE as i32,
                    );
                    self.gl.bind_texture(glow::TEXTURE_2D, None);

                    // P6C: Upload data via PBO (async, reduces CPU stall)
                    self.pbo_uploader
                        .upload_texture(&self.gl, tex, w, h, glow::RGBA, &pixels);

                    Some((tex, w, h))
                }
            })
            .collect();

        for (entry, title_tex) in self.overview_windows.iter_mut().zip(textures.into_iter()) {
            entry.title_texture = title_tex;
        }
    }

    pub(super) fn upload_overview_snapshot_texture(
        &mut self, // P6C: mut needed for pbo_uploader
        pixels: &[u8],
        width: u32,
        height: u32,
    ) -> Option<glow::Texture> {
        unsafe {
            let texture = self.gl.create_texture().ok()?;
            self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            // P6C: Allocate texture storage first
            self.gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                width as i32,
                height as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None), // Allocate without data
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
            self.gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_S,
                glow::CLAMP_TO_EDGE as i32,
            );
            self.gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_T,
                glow::CLAMP_TO_EDGE as i32,
            );
            self.gl.bind_texture(glow::TEXTURE_2D, None);

            // P6C: Upload data via PBO (async, reduces CPU stall)
            self.pbo_uploader
                .upload_texture(&self.gl, texture, width, height, glow::RGBA, pixels);

            Some(texture)
        }
    }

    pub(super) fn create_overview_snapshot_texture(
        &mut self, // P6C: mut needed for pbo_uploader
        x11_win: u32,
        max_size: u32,
    ) -> Option<glow::Texture> {
        let (pixels, width, height) = self.capture_window_thumbnail(x11_win, max_size)?;
        // capture_window_thumbnail already returns the shared top-left RGBA8
        // contract. Upload row zero unchanged; the ordinary top-down quad UV
        // convention samples that OpenGL bottom storage row as the visual top.
        self.upload_overview_snapshot_texture(&pixels, width, height)
    }

    pub(super) fn refresh_overview_snapshots(&mut self) {
        for index in 0..self.overview_windows.len() {
            let entry = &self.overview_windows[index];
            if entry.snapshot_texture.is_none() {
                let desired = (entry.target_w.max(entry.target_h) * 2.0).ceil() as u32;
                let snapshot =
                    self.create_overview_snapshot_texture(entry.x11_win, desired.clamp(256, 1024));
                self.overview_windows[index].snapshot_texture = snapshot;
            }
        }
    }

    pub(super) fn tick_overview_prism(&mut self, dt: f32) {
        self.overview_motion
            .advance(!self.overview_closing, &mut self.overview_opacity, dt);
        if self.overview_closing && self.overview_opacity == 0.0 {
            self.clear_overview_mode_immediate();
        }
    }

    /// Render overview overlay (Alt+Ctrl+Tab) as a Compiz-style rotating prism.
    ///
    /// The scene is built in four layers: a skydome backdrop with a horizon and
    /// a light pool, the prism mirrored into that floor, the prism itself (lit
    /// faces with beveled edges plus polygon caps), and finally the flat title
    /// labels. Rendering is confined to the monitor that owns the overview.
    ///
    /// Takes `&mut self` for those title labels alone: under a glass theme the
    /// pill behind a label frosts, and the only backdrop that describes what it
    /// covers is one taken after the prism has been drawn.
    pub(super) fn render_overview(&mut self, proj: &[f32; 16], _focused: Option<u32>) {
        if self.overview_windows.is_empty() {
            return;
        }

        let mon_x = self.overview_mon_x;
        let mon_y = self.overview_mon_y;
        let mon_w = self.overview_mon_w;
        let mon_h = self.overview_mon_h;
        if mon_w == 0 || mon_h == 0 {
            return;
        }
        let mw = mon_w as f32;
        let mh = mon_h as f32;

        let anim = self.overview_opacity;
        let count = self.overview_windows.len();
        let OverviewScene {
            camera,
            model: base_model,
            floor_y,
            ground,
            sky_angle,
            spin,
        } = self.overview_motion.scene(mw / mh, count, anim);
        // Pan the shimmer with the turn, so unrelated client damage never
        // advances the stars or ripples under a stationary selection.
        let time = sky_angle * 0.75;
        let lighting = Some(OverviewLighting {
            spin,
            accent: overview_accent(),
        });
        let sides = camera.sides;

        // === 2. Assign windows to face slots ===
        // More windows than faces can only happen transiently while the visible
        // subset is being reshuffled; the selected window always wins its face.
        let mut faces = vec![PrismFace::default(); sides];
        let mut face_entries: Vec<Option<usize>> = vec![None; sides];
        for (idx, entry) in self.overview_windows.iter().enumerate() {
            let slot = self.overview_motion.slot(count, entry.face_index);
            if face_entries[slot].is_some() && !entry.is_selected {
                continue;
            }
            face_entries[slot] = Some(idx);
            faces[slot] = PrismFace {
                texture: self.entry_texture(entry),
                // Prism `v_uv.y == 0` is the geometric bottom, unlike the
                // compositor's screen-space quads. Both a top-left CPU upload
                // and the live X11 fallback expose the visual top at texture
                // v=0, so traverse them in reverse on the face.
                uv_rect: snapshot_texture_uv_rect(
                    SnapshotTextureStorage::CpuTopLeftUpload,
                    SnapshotDrawCoordinates::BottomUpFace,
                ),
                accent: if entry.is_selected { 1.0 } else { 0.15 },
                desat: if entry.is_selected { 0.0 } else { 0.30 },
                brightness: if entry.is_selected { 1.0 } else { 0.82 },
                edge: 1.0,
                // Overview snapshots are already downscaled to roughly the size
                // they are drawn at, so a mipmap chain would buy nothing.
                mipmapped: false,
            };
        }
        // Empty slots are drawn as glass, which still needs a bound texture.
        let filler = faces.iter().find_map(|face| face.texture);

        let scissor_gl_y = self.screen_h as i32 - (mon_y + mon_h as i32);
        unsafe {
            // === 3. Skydome backdrop ===
            // Clip to the owning monitor explicitly: earlier passes leave their
            // own damage rectangle in the scissor box.
            self.gl.enable(glow::SCISSOR_TEST);
            self.gl
                .scissor(mon_x, scissor_gl_y, mon_w as i32, mon_h as i32);
            self.gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
            self.draw_prism_skydome(
                proj,
                [mon_x as f32, mon_y as f32, mw, mh],
                &camera,
                ground,
                sky_angle,
                self.overview_opacity,
                time,
                lighting,
            );

            if anim <= 0.01 {
                self.gl.disable(glow::SCISSOR_TEST);
                self.gl.bind_vertex_array(None);
                self.gl.use_program(None);
                return;
            }

            // === 4. Viewport for the 3D passes ===
            self.gl
                .viewport(mon_x, scissor_gl_y, mon_w as i32, mon_h as i32);
            self.bind_prism_programs(&camera, time);

            // === 5. Mirrored prism, fading into the floor ===
            let mirrored = mat4_mul(&mirror_matrix(floor_y), &base_model);
            let reflection = build_prism_pieces(&camera, &mirrored);
            self.draw_prism_pass(
                &camera,
                &reflection,
                &faces,
                filler,
                &PrismPass {
                    overview: lighting,
                    fade: anim,
                    floor_y,
                    reflect: true,
                },
            );

            // === 6. The prism itself ===
            let solid = build_prism_pieces(&camera, &base_model);
            self.draw_prism_pass(
                &camera,
                &solid,
                &faces,
                filler,
                &PrismPass {
                    overview: lighting,
                    fade: anim,
                    floor_y,
                    reflect: false,
                },
            );

            // === 7. Restore viewport for the flat overlays ===
            self.gl.disable(glow::SCISSOR_TEST);
            self.gl
                .viewport(0, 0, self.screen_w as i32, self.screen_h as i32);

            // === 8. Selected title, above the reflection ===
            if let Some((tex, tw, th)) =
                self.overview_windows[self.overview_motion.selected()].title_texture
                && let Some(title) =
                    self.overview_motion
                        .title((mon_x, mon_y, mon_w, mon_h), (tw, th), anim)
            {
                let ui = ui_theme::palette();
                // Sample the newly drawn prism, never the old desktop.
                if ui.glass.is_some() {
                    self.capture_glass_backdrop(ui);
                    self.gl.bind_vertex_array(Some(self.quad_vao));
                }
                self.gl.use_program(Some(self.border_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.border_uniforms.projection.as_ref(),
                    false,
                    proj,
                );
                let [x, y, w, h] = title.chip;
                self.ui_fill_island(
                    proj,
                    ui,
                    x,
                    y,
                    w,
                    h,
                    h * 0.5,
                    h * 0.5,
                    ui.card,
                    title.opacity,
                );

                self.gl.use_program(Some(self.hud_text_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.hud_text_uniforms.projection.as_ref(),
                    false,
                    proj,
                );
                self.gl
                    .uniform_1_i32(self.hud_text_uniforms.texture.as_ref(), 0);
                let [x, y, w, h] = title.text;
                self.gl
                    .uniform_4_f32(self.hud_text_uniforms.rect.as_ref(), x, y, w, h);
                self.gl
                    .uniform_1_f32(self.hud_text_uniforms.opacity.as_ref(), title.opacity);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }

            self.gl.bind_texture(glow::TEXTURE_2D, None);
            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
    }

    /// Texture to sample for an overview entry: its snapshot if one was taken,
    /// otherwise the live window texture.
    fn entry_texture(&self, entry: &OverviewEntry) -> Option<glow::Texture> {
        entry
            .snapshot_texture
            .or_else(|| self.windows.get(&entry.x11_win).map(|wt| wt.gl_texture))
    }
}
