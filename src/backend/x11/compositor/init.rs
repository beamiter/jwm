// Compositor::new() constructor
use super::*;
use crate::backend::compositor_common::effects::finite_clamp;
use glow::HasContext;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Vertex stage of the stand-in bound in place of an effect whose shader would
/// not compile. Every vertex lands on the same clip-space point, so whatever
/// primitive the draw site asked for has zero area and never reaches the
/// rasteriser. It declares no attributes; the ones the call site enabled are
/// simply left unread.
pub(crate) const DISABLED_EFFECT_VERTEX: &str = r#"#version 330 core
void main() {
    gl_Position = vec4(0.0, 0.0, 0.0, 1.0);
}
"#;

/// Fragment stage of that stand-in — unreachable given the degenerate geometry
/// above, and a discard if some driver shades it anyway.
pub(crate) const DISABLED_EFFECT_FRAGMENT: &str = r#"#version 330 core
out vec4 frag_color;
void main() {
    discard;
}
"#;

/// Prefer the current root extent; the startup size is only an error fallback.
fn initial_root_size(live: Option<(u32, u32)>, startup: (u32, u32)) -> (u32, u32) {
    live.filter(|&(width, height)| width != 0 && height != 0)
        .unwrap_or(startup)
}

impl<C: CompositorConnection> Compositor<C> {
    pub(crate) fn new(
        conn: Arc<C>,
        root: u32,
        screen_w: u32,
        screen_h: u32,
        primary_refresh_hz: u32,
    ) -> Result<Self, String> {
        // The X11 setup screen is a connection-time snapshot. RandR may have
        // resized the root while compositing was disabled, so initialize every
        // viewport and render target from the live root before the first frame.
        let (screen_w, screen_h) =
            initial_root_size(conn.query_window_size(root), (screen_w, screen_h));

        // 1. Check composite extension
        conn.query_composite_version()?;

        // 2. Redirect subwindows
        conn.redirect_subwindows_manual(root)?;

        // RAII guard: if we return Err after the redirect, undo it so the screen
        // doesn't go permanently black.
        struct RedirectGuard<C: CompositorConnection> {
            conn: Arc<C>,
            root: u32,
            overlay: Option<u32>,
            selection_owner: Option<u32>,
            active: bool,
        }
        impl<C: CompositorConnection> Drop for RedirectGuard<C> {
            fn drop(&mut self) {
                if self.active {
                    if let Some(owner) = self.selection_owner {
                        let _ = self.conn.destroy_window_resource(owner);
                    }
                    let _ = self.conn.unredirect_subwindows_manual(self.root);
                    if self.overlay.is_some() {
                        let _ = self.conn.release_overlay_window(self.root);
                    }
                    let _ = self.conn.flush_x11();
                }
            }
        }
        let mut guard = RedirectGuard::<C> {
            conn: conn.clone(),
            root,
            overlay: None,
            selection_owner: None,
            active: true,
        };

        // Acquire in stages so every fallible operation after obtaining the
        // overlay is covered by the rollback guard, including shape setup.
        let damage_event_base = conn.query_damage_event_base()?;
        let overlay_window = conn.get_overlay_window(root)?;
        guard.overlay = Some(overlay_window);
        conn.set_overlay_input_passthrough(overlay_window)?;
        conn.set_overlay_window_type_notification(overlay_window)?;

        // Select the shared X11 graphics platform. JWM_COMPOSITOR_API
        // overrides config for diagnostics and recovery without editing files.
        let (hdr_enabled, configured_api) = {
            let cfg = crate::config::CONFIG.load();
            let behavior = cfg.behavior();
            (behavior.hdr_enabled, behavior.compositor_api.clone())
        };
        let requested_api = std::env::var("JWM_COMPOSITOR_API").unwrap_or(configured_api);
        let graphics_preference = GraphicsApiPreference::parse(&requested_api)?;
        let graphics = GraphicsPlatform::new(
            overlay_window,
            conn.get_window_visual(overlay_window)?,
            hdr_enabled,
            graphics_preference,
        )?;
        let cm_selection_owner =
            conn.claim_compositor_selection_owner(root, graphics.screen_num())?;
        guard.selection_owner = Some(cm_selection_owner);
        graphics.make_current()?;

        log::info!(
            "compositor: creating glow context through {}",
            graphics.api_name()
        );
        let gl =
            unsafe { glow::Context::from_loader_function(|name| graphics.get_proc_address(name)) };
        // Captured while the fresh context is current; the benchmark report
        // and metrics label hardware/driver from these later, off-thread.
        let gl_renderer = unsafe { gl.get_parameter_string(glow::RENDERER) };
        let gl_version = unsafe { gl.get_parameter_string(glow::VERSION) };
        log::info!("compositor: GL renderer '{gl_renderer}' version '{gl_version}'");
        let oml_loaded = graphics.load_oml();

        // P5D: Create shader cache
        let cache_dir = dirs::cache_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
            .join("jwm")
            .join("shaders");
        let shader_cache = ShaderCache::new(cache_dir);

        log::info!("compositor: glow GL context created, compiling shaders...");
        // 14. Compile shaders with caching
        let program = shader_cache.get_or_compile(
            &gl,
            "main",
            shaders::VERTEX_SHADER,
            shaders::FRAGMENT_SHADER,
        )?;
        let thumbnail_downsample_fragment =
            crate::backend::compositor_common::minimized_thumbnail::thumbnail_downsample_fragment_shader(
                crate::backend::compositor_common::minimized_thumbnail::ThumbnailShaderDialect::Gl330,
            );
        let thumbnail_downsample_program = shader_cache.get_or_compile(
            &gl,
            "minimized-thumbnail-downsample",
            super::postprocess::THUMBNAIL_DOWNSAMPLE_VERTEX_SHADER,
            thumbnail_downsample_fragment.as_ref(),
        )?;
        let thumbnail_downsample_uniforms = unsafe {
            ThumbnailDownsampleUniforms {
                texture: gl.get_uniform_location(thumbnail_downsample_program, "u_texture"),
                uv_rect: gl.get_uniform_location(thumbnail_downsample_program, "u_uv_rect"),
                output_size: gl.get_uniform_location(thumbnail_downsample_program, "u_output_size"),
                has_alpha: gl.get_uniform_location(thumbnail_downsample_program, "u_has_alpha"),
            }
        };
        let shadow_program = shader_cache.get_or_compile(
            &gl,
            "shadow",
            shaders::SHADOW_VERTEX_SHADER,
            shaders::SHADOW_FRAGMENT_SHADER,
        )?;

        // Cache uniform locations (avoids per-frame string lookups)
        let win_uniforms = unsafe {
            WindowUniforms {
                projection: gl.get_uniform_location(program, "u_projection"),
                rect: gl.get_uniform_location(program, "u_rect"),
                texture: gl.get_uniform_location(program, "u_texture"),
                opacity: gl.get_uniform_location(program, "u_opacity"),
                radius: gl.get_uniform_location(program, "u_radius"),
                size: gl.get_uniform_location(program, "u_size"),
                dim: gl.get_uniform_location(program, "u_dim"),
                desat: gl.get_uniform_location(program, "u_desat"),
                uv_rect: gl.get_uniform_location(program, "u_uv_rect"),
                ripple_progress: gl.get_uniform_location(program, "u_ripple_progress"),
                ripple_amplitude: gl.get_uniform_location(program, "u_ripple_amplitude"),
            }
        };
        let shadow_uniforms = unsafe {
            ShadowUniforms {
                projection: gl.get_uniform_location(shadow_program, "u_projection"),
                rect: gl.get_uniform_location(shadow_program, "u_rect"),
                shadow_color: gl.get_uniform_location(shadow_program, "u_shadow_color"),
                size: gl.get_uniform_location(shadow_program, "u_size"),
                radius: gl.get_uniform_location(shadow_program, "u_radius"),
                spread: gl.get_uniform_location(shadow_program, "u_spread"),
            }
        };

        // Compile blur shaders
        let blur_down_program = shader_cache.get_or_compile(
            &gl,
            "blur_down",
            shaders::BLUR_DOWN_VERTEX,
            shaders::BLUR_DOWN_FRAGMENT,
        )?;
        let blur_up_program = shader_cache.get_or_compile(
            &gl,
            "blur_up",
            shaders::BLUR_DOWN_VERTEX,
            shaders::BLUR_UP_FRAGMENT,
        )?;
        let blur_down_uniforms = unsafe {
            BlurUniforms {
                projection: gl.get_uniform_location(blur_down_program, "u_projection"),
                rect: gl.get_uniform_location(blur_down_program, "u_rect"),
                texture: gl.get_uniform_location(blur_down_program, "u_texture"),
                halfpixel: gl.get_uniform_location(blur_down_program, "u_halfpixel"),
            }
        };
        let blur_up_uniforms = unsafe {
            BlurUniforms {
                projection: gl.get_uniform_location(blur_up_program, "u_projection"),
                rect: gl.get_uniform_location(blur_up_program, "u_rect"),
                texture: gl.get_uniform_location(blur_up_program, "u_texture"),
                halfpixel: gl.get_uniform_location(blur_up_program, "u_halfpixel"),
            }
        };

        // P4: Compile temporal blur mix shader
        let temporal_blur_mix_program = shader_cache.get_or_compile(
            &gl,
            "temporal_mix",
            shaders::TEMPORAL_BLUR_MIX_VERTEX,
            shaders::TEMPORAL_BLUR_MIX_FRAGMENT,
        )?;
        let temporal_blur_mix_uniforms = unsafe {
            BlurUniforms {
                projection: gl.get_uniform_location(temporal_blur_mix_program, "u_projection"),
                rect: gl.get_uniform_location(temporal_blur_mix_program, "u_rect"),
                texture: gl.get_uniform_location(temporal_blur_mix_program, "u_texture"),
                halfpixel: gl.get_uniform_location(temporal_blur_mix_program, "u_halfpixel"),
            }
        };

        // Compile border shader (feature 1)
        let border_program = shader_cache.get_or_compile(
            &gl,
            "border",
            shaders::BORDER_VERTEX_SHADER,
            shaders::BORDER_FRAGMENT_SHADER,
        )?;
        let border_uniforms = unsafe {
            BorderUniforms {
                projection: gl.get_uniform_location(border_program, "u_projection"),
                rect: gl.get_uniform_location(border_program, "u_rect"),
                border_color: gl.get_uniform_location(border_program, "u_border_color"),
                solid_fill: gl.get_uniform_location(border_program, "u_solid_fill"),
                size: gl.get_uniform_location(border_program, "u_size"),
                radius: gl.get_uniform_location(border_program, "u_radius"),
                radius_top: gl.get_uniform_location(border_program, "u_radius_top"),
                border_width: gl.get_uniform_location(border_program, "u_border_width"),
            }
        };

        // Compile gradient border shader (focused-window gradient ring)
        let gradient_border_program = shader_cache.get_or_compile(
            &gl,
            "gradient_border",
            shaders::BORDER_VERTEX_SHADER,
            shaders::GRADIENT_BORDER_FRAGMENT_SHADER,
        )?;
        let gradient_border_uniforms = unsafe {
            GradientBorderUniforms {
                projection: gl.get_uniform_location(gradient_border_program, "u_projection"),
                rect: gl.get_uniform_location(gradient_border_program, "u_rect"),
                color_a: gl.get_uniform_location(gradient_border_program, "u_color_a"),
                color_b: gl.get_uniform_location(gradient_border_program, "u_color_b"),
                gradient_angle: gl
                    .get_uniform_location(gradient_border_program, "u_gradient_angle"),
                size: gl.get_uniform_location(gradient_border_program, "u_size"),
                radius: gl.get_uniform_location(gradient_border_program, "u_radius"),
                radius_top: gl.get_uniform_location(gradient_border_program, "u_radius_top"),
                border_width: gl.get_uniform_location(gradient_border_program, "u_border_width"),
            }
        };

        // Compile post-process shader (features 8/9/10 + magnifier)
        let postprocess_program = shader_cache.get_or_compile(
            &gl,
            "advanced_postprocess",
            shaders::BLUR_DOWN_VERTEX,
            shaders::ADVANCED_POSTPROCESS_FRAGMENT_SHADER,
        )?;
        let postprocess_uniforms = unsafe {
            PostprocessUniforms {
                projection: gl.get_uniform_location(postprocess_program, "u_projection"), // P5F.1
                rect: gl.get_uniform_location(postprocess_program, "u_rect"),             // P5F.1
                texture: gl.get_uniform_location(postprocess_program, "u_texture"),
                color_temp: gl.get_uniform_location(postprocess_program, "u_color_temp"),
                saturation: gl.get_uniform_location(postprocess_program, "u_saturation"),
                brightness: gl.get_uniform_location(postprocess_program, "u_brightness"),
                contrast: gl.get_uniform_location(postprocess_program, "u_contrast"),
                invert: gl.get_uniform_location(postprocess_program, "u_invert"),
                grayscale: gl.get_uniform_location(postprocess_program, "u_grayscale"),
                hdr_enabled: gl.get_uniform_location(postprocess_program, "u_hdr_enabled"),
                hdr_peak_nits: gl.get_uniform_location(postprocess_program, "u_hdr_peak_nits"),
                tone_mapping_method: gl
                    .get_uniform_location(postprocess_program, "u_tone_mapping_method"),
                eotf_mode: gl.get_uniform_location(postprocess_program, "u_eotf_mode"),
                output_colorspace: gl
                    .get_uniform_location(postprocess_program, "u_output_colorspace"),
            }
        };

        let magnifier_uniforms = unsafe {
            MagnifierUniforms {
                magnifier_enabled: gl
                    .get_uniform_location(postprocess_program, "u_magnifier_enabled"),
                magnifier_center: gl
                    .get_uniform_location(postprocess_program, "u_magnifier_center"),
                magnifier_radius: gl
                    .get_uniform_location(postprocess_program, "u_magnifier_radius"),
                magnifier_zoom: gl.get_uniform_location(postprocess_program, "u_magnifier_zoom"),
                colorblind_mode: gl.get_uniform_location(postprocess_program, "u_colorblind_mode"),
            }
        };

        let desktop_visual = if desktop_visual::DesktopVisualLayer::enabled() {
            match desktop_visual::DesktopVisualLayer::new::<C>(&gl, screen_w, screen_h) {
                Ok(layer) => Some(layer),
                Err(error) => {
                    log::warn!("compositor: desktop visual extension disabled: {error}");
                    None
                }
            }
        } else {
            None
        };

        // WaterLily is a separate, input-transparent compositor layer. Keeping
        // it out of the post-process shader prevents its dimensions and updates
        // from changing how client windows are sampled or color processed.
        let waterlily_program = Self::optional_program(
            &shader_cache,
            &gl,
            "waterlily_layer",
            shaders::VERTEX_SHADER,
            shaders::WATERLILY_FRAGMENT_SHADER,
        )?;
        let waterlily_uniforms = unsafe {
            WaterlilyUniforms {
                projection: gl.get_uniform_location(waterlily_program, "u_projection"),
                rect: gl.get_uniform_location(waterlily_program, "u_rect"),
                texture: gl.get_uniform_location(waterlily_program, "u_texture"),
                scene_texture: gl.get_uniform_location(waterlily_program, "u_scene_texture"),
                scene_available: gl.get_uniform_location(waterlily_program, "u_scene_available"),
                screen_size: gl.get_uniform_location(waterlily_program, "u_screen_size"),
                opacity: gl.get_uniform_location(waterlily_program, "u_opacity"),
            }
        };

        // Volumetric WaterLily frames (true 3D solves such as jellyfish and
        // turbulence) ray-march through a perspective camera instead of
        // stretching a pre-projected quad.
        let waterlily_volume_program = Self::optional_program(
            &shader_cache,
            &gl,
            "waterlily_volume",
            shaders::VERTEX_SHADER,
            shaders::WATERLILY_VOLUME_FRAGMENT_SHADER,
        )?;
        let waterlily_volume_uniforms = unsafe {
            WaterlilyVolumeUniforms {
                projection: gl.get_uniform_location(waterlily_volume_program, "u_projection"),
                rect: gl.get_uniform_location(waterlily_volume_program, "u_rect"),
                volume: gl.get_uniform_location(waterlily_volume_program, "u_volume"),
                occupancy: gl.get_uniform_location(waterlily_volume_program, "u_occupancy"),
                material: gl.get_uniform_location(waterlily_volume_program, "u_material"),
                material_available: gl
                    .get_uniform_location(waterlily_volume_program, "u_material_available"),
                jelly_geometry: gl
                    .get_uniform_location(waterlily_volume_program, "u_jelly_geometry"),
                scene_texture: gl.get_uniform_location(waterlily_volume_program, "u_scene_texture"),
                scene_available: gl
                    .get_uniform_location(waterlily_volume_program, "u_scene_available"),
                screen_size: gl.get_uniform_location(waterlily_volume_program, "u_screen_size"),
                opacity: gl.get_uniform_location(waterlily_volume_program, "u_opacity"),
                camera_position: gl
                    .get_uniform_location(waterlily_volume_program, "u_camera_position"),
                camera_right: gl.get_uniform_location(waterlily_volume_program, "u_camera_right"),
                camera_up: gl.get_uniform_location(waterlily_volume_program, "u_camera_up"),
                camera_forward: gl
                    .get_uniform_location(waterlily_volume_program, "u_camera_forward"),
                tan_half_fov: gl.get_uniform_location(waterlily_volume_program, "u_tan_half_fov"),
                box_half_extents: gl
                    .get_uniform_location(waterlily_volume_program, "u_box_half_extents"),
                time: gl.get_uniform_location(waterlily_volume_program, "u_time"),
            }
        };

        // Compile the frosted-glass surface shader used by the self-drawn
        // panels under `appearance.ui_theme = "glass"`. Compiled unconditionally
        // so switching themes at runtime never has to touch the GL context.
        let glass_program = Self::optional_program(
            &shader_cache,
            &gl,
            "glass_surface",
            shaders::VERTEX_SHADER,
            shaders::GLASS_FRAGMENT_SHADER,
        )?;
        let glass_uniforms = unsafe {
            GlassUniforms {
                projection: gl.get_uniform_location(glass_program, "u_projection"),
                rect: gl.get_uniform_location(glass_program, "u_rect"),
                backdrop: gl.get_uniform_location(glass_program, "u_backdrop"),
                screen_size: gl.get_uniform_location(glass_program, "u_screen_size"),
                tint: gl.get_uniform_location(glass_program, "u_tint"),
                size: gl.get_uniform_location(glass_program, "u_size"),
                radius: gl.get_uniform_location(glass_program, "u_radius"),
                radius_top: gl.get_uniform_location(glass_program, "u_radius_top"),
                corner_exp: gl.get_uniform_location(glass_program, "u_corner_exp"),
                saturation: gl.get_uniform_location(glass_program, "u_saturation"),
                luminance: gl.get_uniform_location(glass_program, "u_luminance"),
                bevel_width: gl.get_uniform_location(glass_program, "u_bevel_width"),
                refraction: gl.get_uniform_location(glass_program, "u_refraction"),
                rim_width: gl.get_uniform_location(glass_program, "u_rim_width"),
                rim_intensity: gl.get_uniform_location(glass_program, "u_rim_intensity"),
                rim_tint: gl.get_uniform_location(glass_program, "u_rim_tint"),
                sheen: gl.get_uniform_location(glass_program, "u_sheen"),
                edge_shade: gl.get_uniform_location(glass_program, "u_edge_shade"),
                bar_frost: gl.get_uniform_location(glass_program, "u_bar_frost"),
                grain: gl.get_uniform_location(glass_program, "u_grain"),
                alpha: gl.get_uniform_location(glass_program, "u_alpha"),
            }
        };

        // Compile HUD shader (feature 11)
        let hud_program = Self::optional_program(
            &shader_cache,
            &gl,
            "hud",
            shaders::VERTEX_SHADER,
            shaders::HUD_FRAGMENT_SHADER,
        )?;
        let hud_uniforms = unsafe {
            HudUniforms {
                projection: gl.get_uniform_location(hud_program, "u_projection"),
                rect: gl.get_uniform_location(hud_program, "u_rect"),
                bg_color: gl.get_uniform_location(hud_program, "u_bg_color"),
                size: gl.get_uniform_location(hud_program, "u_size"),
            }
        };

        // Compile HUD text shader (feature 11b)
        let hud_text_program = Self::optional_program(
            &shader_cache,
            &gl,
            "hud_text",
            shaders::VERTEX_SHADER,
            shaders::HUD_TEXT_FRAGMENT_SHADER,
        )?;
        let hud_text_uniforms = unsafe {
            HudTextUniforms {
                projection: gl.get_uniform_location(hud_text_program, "u_projection"),
                rect: gl.get_uniform_location(hud_text_program, "u_rect"),
                texture: gl.get_uniform_location(hud_text_program, "u_texture"),
                opacity: gl.get_uniform_location(hud_text_program, "u_opacity"),
            }
        };

        let annotation_line_program = Self::optional_program(
            &shader_cache,
            &gl,
            "annotation_line",
            shaders::LINE_VERTEX_SHADER,
            shaders::LINE_FRAGMENT_SHADER,
        )?;
        let annotation_line_uniforms = unsafe {
            LineUniforms {
                projection: gl.get_uniform_location(annotation_line_program, "u_projection"),
                color: gl.get_uniform_location(annotation_line_program, "u_color"),
            }
        };

        // Compile tag-switch transition shader
        let transition_program = Self::optional_program(
            &shader_cache,
            &gl,
            "transition",
            shaders::BLUR_DOWN_VERTEX,
            shaders::TRANSITION_FRAGMENT_SHADER,
        )?;
        let transition_uniforms = unsafe {
            TransitionUniforms {
                projection: gl.get_uniform_location(transition_program, "u_projection"),
                rect: gl.get_uniform_location(transition_program, "u_rect"),
                texture: gl.get_uniform_location(transition_program, "u_texture"),
                opacity: gl.get_uniform_location(transition_program, "u_opacity"),
                uv_rect: gl.get_uniform_location(transition_program, "u_uv_rect"),
            }
        };

        // Compile portal transition shader
        let portal_program = Self::optional_program(
            &shader_cache,
            &gl,
            "portal",
            shaders::BLUR_DOWN_VERTEX,
            shaders::PORTAL_FRAGMENT_SHADER,
        )?;
        let portal_uniforms = unsafe {
            PortalUniforms {
                projection: gl.get_uniform_location(portal_program, "u_projection"),
                rect: gl.get_uniform_location(portal_program, "u_rect"),
                texture: gl.get_uniform_location(portal_program, "u_texture"),
                progress: gl.get_uniform_location(portal_program, "u_progress"),
                glow: gl.get_uniform_location(portal_program, "u_glow"),
                center: gl.get_uniform_location(portal_program, "u_center"),
                uv_rect: gl.get_uniform_location(portal_program, "u_uv_rect"),
            }
        };

        // Compile edge glow shader
        let edge_glow_program = Self::optional_program(
            &shader_cache,
            &gl,
            "edge_glow",
            shaders::VERTEX_SHADER,
            shaders::EDGE_GLOW_FRAGMENT_SHADER,
        )?;
        let edge_glow_uniforms = unsafe {
            EdgeGlowUniforms {
                projection: gl.get_uniform_location(edge_glow_program, "u_projection"),
                rect: gl.get_uniform_location(edge_glow_program, "u_rect"),
                glow_color: gl.get_uniform_location(edge_glow_program, "u_glow_color"),
                glow_width: gl.get_uniform_location(edge_glow_program, "u_glow_width"),
                mouse: gl.get_uniform_location(edge_glow_program, "u_mouse"),
                screen_size: gl.get_uniform_location(edge_glow_program, "u_screen_size"),
                time: gl.get_uniform_location(edge_glow_program, "u_time"),
            }
        };

        // Compile tilt shader (uses tilt vertex + tilt fragment)
        let tilt_program = Self::optional_program(
            &shader_cache,
            &gl,
            "tilt",
            shaders::TILT_VERTEX_SHADER,
            shaders::TILT_FRAGMENT_SHADER,
        )?;
        let tilt_uniforms = unsafe {
            TiltUniforms {
                projection: gl.get_uniform_location(tilt_program, "u_projection"),
                rect: gl.get_uniform_location(tilt_program, "u_rect"),
                texture: gl.get_uniform_location(tilt_program, "u_texture"),
                opacity: gl.get_uniform_location(tilt_program, "u_opacity"),
                radius: gl.get_uniform_location(tilt_program, "u_radius"),
                size: gl.get_uniform_location(tilt_program, "u_size"),
                dim: gl.get_uniform_location(tilt_program, "u_dim"),
                uv_rect: gl.get_uniform_location(tilt_program, "u_uv_rect"),
                tilt: gl.get_uniform_location(tilt_program, "u_tilt"),
                perspective: gl.get_uniform_location(tilt_program, "u_perspective"),
                grid_size: gl.get_uniform_location(tilt_program, "u_grid_size"),
                light_dir: gl.get_uniform_location(tilt_program, "u_light_dir"),
            }
        };

        // Compile wobbly shader (uses wobbly vertex + standard fragment)
        let wobbly_program = Self::optional_program(
            &shader_cache,
            &gl,
            "wobbly",
            shaders::WOBBLY_VERTEX_SHADER,
            shaders::FRAGMENT_SHADER,
        )?;
        let wobbly_uniforms = unsafe {
            WobblyUniforms {
                projection: gl.get_uniform_location(wobbly_program, "u_projection"),
                rect: gl.get_uniform_location(wobbly_program, "u_rect"),
                texture: gl.get_uniform_location(wobbly_program, "u_texture"),
                opacity: gl.get_uniform_location(wobbly_program, "u_opacity"),
                radius: gl.get_uniform_location(wobbly_program, "u_radius"),
                size: gl.get_uniform_location(wobbly_program, "u_size"),
                dim: gl.get_uniform_location(wobbly_program, "u_dim"),
                uv_rect: gl.get_uniform_location(wobbly_program, "u_uv_rect"),
                grid_offsets: gl.get_uniform_location(wobbly_program, "u_grid_offsets"),
                grid_n: gl.get_uniform_location(wobbly_program, "u_grid_n"),
            }
        };

        // Compile overview background shader
        let overview_bg_program = Self::optional_program(
            &shader_cache,
            &gl,
            "overview_bg",
            shaders::VERTEX_SHADER,
            shaders::OVERVIEW_BG_FRAGMENT_SHADER,
        )?;
        let overview_bg_uniforms = unsafe {
            OverviewBgUniforms {
                projection: gl.get_uniform_location(overview_bg_program, "u_projection"),
                rect: gl.get_uniform_location(overview_bg_program, "u_rect"),
                opacity: gl.get_uniform_location(overview_bg_program, "u_opacity"),
                angle: gl.get_uniform_location(overview_bg_program, "u_angle"),
                time: gl.get_uniform_location(overview_bg_program, "u_time"),
                ground: gl.get_uniform_location(overview_bg_program, "u_ground"),
                accent: gl.get_uniform_location(overview_bg_program, "u_accent"),
            }
        };

        // Compile the prism shaders shared by the overview and the cube
        // transition: lit faces and polygon caps.
        let overview_face_program = Self::optional_program(
            &shader_cache,
            &gl,
            "overview_face",
            shaders::OVERVIEW_FACE_VERTEX_SHADER,
            shaders::OVERVIEW_FACE_FRAGMENT_SHADER,
        )?;
        let overview_face_uniforms = unsafe {
            OverviewFaceUniforms {
                mvp: gl.get_uniform_location(overview_face_program, "u_mvp"),
                model: gl.get_uniform_location(overview_face_program, "u_model"),
                aspect: gl.get_uniform_location(overview_face_program, "u_aspect"),
                texture: gl.get_uniform_location(overview_face_program, "u_texture"),
                uv_rect: gl.get_uniform_location(overview_face_program, "u_uv_rect"),
                camera: gl.get_uniform_location(overview_face_program, "u_camera"),
                accent: gl.get_uniform_location(overview_face_program, "u_accent"),
                brightness: gl.get_uniform_location(overview_face_program, "u_brightness"),
                alpha: gl.get_uniform_location(overview_face_program, "u_alpha"),
                desat: gl.get_uniform_location(overview_face_program, "u_desat"),
                reflect: gl.get_uniform_location(overview_face_program, "u_reflect"),
                glass: gl.get_uniform_location(overview_face_program, "u_glass"),
                edge: gl.get_uniform_location(overview_face_program, "u_edge"),
                time: gl.get_uniform_location(overview_face_program, "u_time"),
            }
        };

        let overview_cap_program = Self::optional_program(
            &shader_cache,
            &gl,
            "overview_cap",
            shaders::OVERVIEW_CAP_VERTEX_SHADER,
            shaders::OVERVIEW_CAP_FRAGMENT_SHADER,
        )?;
        let overview_cap_uniforms = unsafe {
            OverviewCapUniforms {
                mvp: gl.get_uniform_location(overview_cap_program, "u_mvp"),
                radius: gl.get_uniform_location(overview_cap_program, "u_radius"),
                y: gl.get_uniform_location(overview_cap_program, "u_y"),
                sides: gl.get_uniform_location(overview_cap_program, "u_sides"),
                color: gl.get_uniform_location(overview_cap_program, "u_color"),
                accent: gl.get_uniform_location(overview_cap_program, "u_accent"),
                time: gl.get_uniform_location(overview_cap_program, "u_time"),
                reflect: gl.get_uniform_location(overview_cap_program, "u_reflect"),
            }
        };

        // Compile particle shader
        let particle_program = Self::optional_program(
            &shader_cache,
            &gl,
            "particle",
            shaders::PARTICLE_VERTEX_SHADER,
            shaders::PARTICLE_FRAGMENT_SHADER,
        )?;
        let particle_uniforms = unsafe {
            ParticleUniforms {
                projection: gl.get_uniform_location(particle_program, "u_projection"),
                point_size: gl.get_uniform_location(particle_program, "u_point_size"),
            }
        };

        // Create particle VAO/VBO
        let (particle_vao, particle_vbo) = unsafe {
            let vao = gl
                .create_vertex_array()
                .map_err(|e| format!("particle vao: {e}"))?;
            let vbo = gl
                .create_buffer()
                .map_err(|e| format!("particle vbo: {e}"))?;
            gl.bind_vertex_array(Some(vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
            // Layout: vec2 position, vec4 color, float life = 7 floats per vertex
            let stride = 7 * 4; // 7 floats * 4 bytes
            gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, stride, 0);
            gl.enable_vertex_attrib_array(0);
            gl.vertex_attrib_pointer_f32(1, 4, glow::FLOAT, false, stride, 2 * 4);
            gl.enable_vertex_attrib_array(1);
            gl.vertex_attrib_pointer_f32(2, 1, glow::FLOAT, false, stride, 6 * 4);
            gl.enable_vertex_attrib_array(2);
            gl.bind_vertex_array(None);
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
            (vao, vbo)
        };

        // 15. Create VAO (empty — vertex shader generates quad from gl_VertexID)
        let quad_vao = unsafe {
            let vao = gl
                .create_vertex_array()
                .map_err(|e| format!("create vao: {e}"))?;
            gl.bind_vertex_array(Some(vao));
            gl.bind_vertex_array(None);
            vao
        };

        // Phase 3.2: Compile genie minimize shader
        let genie_program = Self::optional_program(
            &shader_cache,
            &gl,
            "genie",
            shaders::GENIE_VERTEX_SHADER,
            shaders::FRAGMENT_SHADER,
        )?;
        let genie_uniforms = unsafe {
            GenieUniforms {
                projection: gl.get_uniform_location(genie_program, "u_projection"),
                rect: gl.get_uniform_location(genie_program, "u_rect"),
                texture: gl.get_uniform_location(genie_program, "u_texture"),
                opacity: gl.get_uniform_location(genie_program, "u_opacity"),
                radius: gl.get_uniform_location(genie_program, "u_radius"),
                size: gl.get_uniform_location(genie_program, "u_size"),
                dim: gl.get_uniform_location(genie_program, "u_dim"),
                uv_rect: gl.get_uniform_location(genie_program, "u_uv_rect"),
                progress: gl.get_uniform_location(genie_program, "u_progress"),
                dock_pos: gl.get_uniform_location(genie_program, "u_dock_pos"),
                dock_size: gl.get_uniform_location(genie_program, "u_dock_size"),
                grid_size: gl.get_uniform_location(genie_program, "u_grid_size"),
            }
        };

        // 16. Setup GL state
        unsafe {
            gl.viewport(0, 0, screen_w as i32, screen_h as i32);
            gl.enable(glow::BLEND);
            gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
            gl.clear_color(0.0, 0.0, 0.0, 0.0);
        }

        log::info!(
            "Compositor initialized: {}x{}, overlay=0x{:x}, damage_event_base={}",
            screen_w,
            screen_h,
            overlay_window,
            damage_event_base
        );

        // Success — defuse the guard so it doesn't undo our redirect
        guard.active = false;

        // Read compositor visual settings from config
        let cfg = crate::config::CONFIG.load();
        let behavior = cfg.behavior();
        let anim_speed = cfg.animation_speed();

        // Load Present extension (always try to load even if not the selected vsync method,
        // since it may be used for per-window presentation alongside other methods)
        let present_loaded = present::load_present_manager(conn.clone());

        // Determine which VSync method to use based on config and availability
        let (oml, vsync_method, present_mgr) = match behavior.vsync_method.as_str() {
            "oml_sync_control" => {
                if let Some(oml_ctrl) = oml_loaded {
                    log::info!(
                        "compositor: using GLX_OML_sync_control for per-window vblank timing"
                    );
                    (Some(oml_ctrl), VsyncMethod::OmlSyncControl, present_loaded)
                } else {
                    log::warn!(
                        "compositor: GLX_OML_sync_control requested but unavailable, falling back to global vsync"
                    );
                    (None, VsyncMethod::Global, present_loaded)
                }
            }
            "present" => {
                if present_loaded.is_some() {
                    log::info!(
                        "compositor: using Present extension for per-window independent presentation"
                    );
                    (oml_loaded, VsyncMethod::Present, present_loaded)
                } else {
                    // Fallback chain: Present unavailable → try OML → Global
                    if let Some(oml_ctrl) = oml_loaded {
                        log::warn!(
                            "compositor: Present unavailable, falling back to OML_sync_control"
                        );
                        (Some(oml_ctrl), VsyncMethod::OmlSyncControl, None)
                    } else {
                        log::warn!(
                            "compositor: Present and OML both unavailable, using global vsync"
                        );
                        (None, VsyncMethod::Global, None)
                    }
                }
            }
            _ => {
                log::info!("compositor: using graphics-platform global vsync");
                (oml_loaded, VsyncMethod::Global, present_loaded)
            }
        };

        // Parse per-window rules.
        let opacity_rules = parse_opacity_rules(&behavior.opacity_rules);
        let corner_radius_rules = parse_corner_radius_rules(&behavior.corner_radius_rules);
        let scale_rules = parse_scale_rules(&behavior.scale_rules);

        // Blur FBOs serve two consumers: per-window frost, and the frosted-glass
        // UI theme, whose panels sample a blurred backdrop. The chain therefore
        // has to exist when either one asks for it.
        let ui_theme = crate::backend::compositor_common::ui_theme::theme();
        let wants_blur_chain = behavior.blur_enabled || ui_theme.needs_backdrop();
        let blur_fbos = if wants_blur_chain {
            unsafe { Self::create_blur_fbos(&gl, screen_w, screen_h, behavior.blur_strength) }
        } else {
            Vec::new()
        };

        // Create scene capture FBO for blur source
        let scene_fbo = if wants_blur_chain {
            unsafe { Self::create_scene_fbo(&gl, screen_w, screen_h).ok() }
        } else {
            None
        };

        // Load wallpaper asynchronously — decode on background thread so the
        // desktop appears immediately and the wallpaper fades in once ready.
        let wallpaper_mode = parse_wallpaper_mode(&behavior.wallpaper_mode);
        let pending_wallpaper = if !behavior.wallpaper.is_empty() {
            Some(Self::load_wallpaper_async(
                &behavior.wallpaper,
                screen_w,
                screen_h,
                wallpaper_mode,
            ))
        } else {
            None
        };

        // Create post-process FBO (features 8/9/10) — needed if any post-processing is active
        let needs_postprocess = behavior.color_temperature != 0.0
            || behavior.saturation != 1.0
            || behavior.brightness != 1.0
            || behavior.contrast != 1.0
            || behavior.invert_colors
            || behavior.grayscale;
        let postprocess_fbo = if needs_postprocess {
            unsafe { Self::create_scene_fbo(&gl, screen_w, screen_h).ok() }
        } else {
            None
        };

        // The external simulation worker is optional: compositor startup must
        // not fail when its private wake socket cannot be created.
        // Advertise independent poses only after all real geometry, MSAA and
        // bloom resources exist. Failure leaves the negotiated v3 fallback.
        let jelly_renderer =
            match jelly_renderer::JellyRenderer::new(&gl, &shader_cache, screen_w, screen_h) {
                Ok(renderer) => Some(renderer),
                Err(error) => {
                    log::warn!("compositor: fine jelly anatomy unavailable: {error}");
                    None
                }
            };
        let waterlily_ipc = match WaterlilyIpc::bind_default(jelly_renderer.is_some()) {
            Ok(ipc) => Some(ipc),
            Err(err) => {
                log::warn!("compositor: WaterLily frame IPC disabled: {err}");
                None
            }
        };
        let waterlily_frame_reader =
            crate::backend::compositor_common::waterlily::WaterlilyFrameReader::new(
                waterlily::default_frame_path(),
            );

        // Parse P4: blur_strength_by_hz configuration
        let blur_strength_by_hz = parse_blur_strength_by_hz(&behavior.blur_strength_by_hz);

        // Parse P4: blur_quality_by_monitor configuration
        let blur_quality_by_monitor =
            parse_blur_quality_by_monitor(&behavior.blur_quality_by_monitor);

        // P5: Apply dynamic blur strength based on Hz
        // Use actual primary monitor refresh rate (now queried from RandR)
        let mut dynamic_blur_strength = behavior.blur_strength;
        if !blur_strength_by_hz.is_empty() {
            // Use actual primary monitor refresh rate from RandR
            if let Some(hz_strength) =
                blur_strength_for_hz(&blur_strength_by_hz, primary_refresh_hz)
            {
                dynamic_blur_strength = hz_strength;
                log::info!(
                    "compositor: dynamic blur strength at {}Hz: {} (config: {})",
                    primary_refresh_hz,
                    hz_strength,
                    behavior.blur_strength
                );
            }
        }

        // P5B Phase 1: Build monitor rectangles from RandR (must do before consuming conn)
        let monitor_rects = Self::build_monitor_rects(&conn, root);
        // P5B Phase 2: Build monitor refresh rates from RandR.
        let mut monitor_refresh_rates = Self::build_monitor_refresh_rates(&conn, root);
        if let [single_monitor] = monitor_rects.as_slice() {
            let monitor_id = single_monitor.0;
            let queried_hz = monitor_refresh_rates.get(&monitor_id).copied();
            if queried_hz != Some(primary_refresh_hz) {
                log::debug!(
                    "compositor: replacing single-monitor RandR refresh {:?}Hz with primary {}Hz",
                    queried_hz,
                    primary_refresh_hz
                );
                monitor_refresh_rates.insert(monitor_id, primary_refresh_hz);
            }
        }

        // P5B: Log detected monitor configuration
        log::info!("compositor: P5B detected {} monitors", monitor_rects.len());
        for (id, x, y, w, h) in &monitor_rects {
            let hz = monitor_refresh_rates.get(id).copied().unwrap_or(60);
            log::info!(
                "  Monitor {}: rect=({},{} {}x{}) refresh={}Hz",
                id,
                x,
                y,
                w,
                h,
                hz
            );
        }

        crate::backend::compositor_common::companion_scene::presentation_route(
            vec!["x11-root".into()],
            oml.as_ref()
                .is_some_and(|oml| oml.get_sync_values().is_some()),
        );
        let hdr_output_10bit = graphics.output_is_10bit();

        Ok(Self {
            conn,
            graphics,
            overlay_window,
            // `bootstrap_state` just set the empty INPUT region, so the
            // recorded shape starts as the server's.
            overlay_input_shape: Vec::new(),
            cm_selection_owner,
            gl,
            gl_renderer,
            gl_version,
            shader_cache,
            program,
            thumbnail_downsample_program,
            thumbnail_downsample_uniforms,
            shadow_program,
            blur_down_program,
            blur_up_program,
            temporal_blur_mix_program,
            temporal_blur_mix_uniforms,
            win_uniforms,
            shadow_uniforms,
            blur_down_uniforms,
            blur_up_uniforms,
            quad_vao,
            windows: HashMap::new(),
            screen_w,
            screen_h,
            root,
            needs_render: true,
            damage_render_pending: false,
            context_current: true,
            last_scene_hash: 0,
            corner_radius: behavior.corner_radius,
            shadow_enabled: behavior.shadow_enabled,
            shadow_radius: behavior.shadow_radius,
            shadow_offset: behavior.shadow_offset,
            shadow_color: behavior.shadow_color,
            shadow_inactive_opacity: finite_clamp(behavior.shadow_inactive_opacity, 0.0, 1.0, 1.0),
            inactive_opacity: behavior.inactive_opacity,
            active_opacity: behavior.active_opacity,
            blur_enabled: behavior.blur_enabled,
            blur_strength: dynamic_blur_strength,
            blur_fbos,
            scene_fbo,
            fading: behavior.fading,
            fade_in_step: finite_clamp(
                anim_speed.apply_fade_step(behavior.fade_in_step),
                0.0001,
                1.0,
                0.03,
            ),
            fade_out_step: finite_clamp(
                anim_speed.apply_fade_step(behavior.fade_out_step),
                0.0001,
                1.0,
                0.03,
            ),
            effect_tick_clock: effects::EffectTickClock::default(),
            shadow_exclude: behavior.shadow_exclude.clone(),
            opacity_rules,
            blur_exclude: behavior.blur_exclude.clone(),
            fade_exclude: behavior.fade_exclude.clone(),
            blur_status_bar: behavior.blur_status_bar,
            rounded_corners_exclude: behavior.rounded_corners_exclude.clone(),
            detect_client_opacity: behavior.detect_client_opacity,
            fullscreen_unredirect: behavior.fullscreen_unredirect,
            unredirected_window: None,
            remote_capture_active: false,
            vsync_method,
            oml,
            audio_sync: audio_sync::AudioSyncManager::new(),
            present_mgr,
            // Feature 1: borders
            border_program,
            border_uniforms,
            border_enabled: behavior.border_enabled,
            border_width: behavior.border_width,
            border_color_focused: behavior.border_color_focused,
            border_color_unfocused: behavior.border_color_unfocused,
            gradient_border_program,
            gradient_border_uniforms,
            border_gradient_enabled: behavior.border_gradient_enabled,
            border_gradient_color_a: behavior.border_gradient_color_a,
            border_gradient_color_b: behavior.border_gradient_color_b,
            border_gradient_angle: behavior.border_gradient_angle,
            border_gradient_speed: behavior.border_gradient_speed,
            // Feature 3: per-window corner radius
            corner_radius_rules,
            // Feature 4: scale
            scale_rules,
            // Feature 6: damage tracking (tile-based, Phase 2.1)
            //
            // Partial (buffer-age scissor) redraw is experimental and stays
            // OFF by default, matching the `togglepartialdamage` docs. On
            // NVIDIA's X11 EGL path the driver-reported buffer age does not
            // always match its actual swap behaviour: on a quiet desktop,
            // scissored repairs that were correctly drawn and submitted via
            // eglSwapBuffersWithDamageKHR never reached the screen (windows
            // froze at their import-time content), and under damage bursts the
            // two recycled back buffers could alternate two stale frames
            // ("crazy flicker" when dragging a terminal scrollbar). Disabling
            // partial redraw restores correctness immediately; the IPC toggle
            // remains for experiments.
            partial_damage_enabled: false,
            damage_tracker: DamageTracker::new(screen_w, screen_h),
            // P5C: Rectangle-level dirty tracking
            dirty_region_tracker: DirtyRegionTracker::new(screen_w, screen_h),
            buffer_age_damage_history: BufferAgeDamageHistory::new(),
            // Phase 2.2: Blur quality auto-downgrade
            blur_quality: BlurQuality::Full,
            blur_quality_auto: behavior.blur_quality_auto,
            // Feature 8: color management
            postprocess_program,
            postprocess_uniforms,
            postprocess_fbo,
            color_temperature: behavior.color_temperature,
            saturation: behavior.saturation,
            brightness: behavior.brightness,
            contrast: behavior.contrast,
            // Feature 10: invert / accessibility
            invert_colors: behavior.invert_colors,
            grayscale: behavior.grayscale,
            // P3: HDR / 10-bit output
            hdr_enabled: behavior.hdr_enabled,
            hdr_peak_nits: behavior.hdr_peak_nits,
            tone_mapping_method: match behavior.tone_mapping_method.as_str() {
                "reinhard" => 1,
                "aces" => 2,
                _ => 0, // "none" or unknown
            },
            // Feature 11: debug HUD
            glass_program,
            glass_uniforms,
            glass_backdrop: None,
            glass_backdrop_cache: None,
            hud_program,
            hud_uniforms,
            hud_text_program,
            hud_text_uniforms,
            annotation_line_program,
            annotation_line_uniforms,
            hud_textures: [None; 4],
            sysui_textures: [None; crate::backend::compositor_common::panel_text::SLOTS],
            sysui_text_dirty: true,
            sysui_detail_dirty: false,
            toast_stack: Default::default(),
            toast_textures: HashMap::new(),
            toast_rects: Vec::new(),
            toast_hover: None,
            toast_button_hover: None,
            osd_slot: Default::default(),
            eva_overlay: Default::default(),
            frame_sync: None,
            companion_node: None,
            companion_drawn_this_frame: false,
            companion_pending_presentation: None,
            native_loss_guard: None,
            companion_texture: None,
            eva_texture: None,
            eva_output_probe: crate::backend::eva_x11_output::EvaX11OutputProbe::new(),
            osd_texture: None,
            recording_indicator_texture: None,
            mic_indicator_active: false,
            mic_indicator_status: crate::backend::api::AudioRecordingIndicator::Hidden,
            mic_indicator_texture: None,
            hud_text_cache: String::new(),
            monitor_shades: Vec::new(),
            system_ui: None,
            system_ui_island: Default::default(),
            system_ui_dismiss: None,
            system_ui_highlight: Default::default(),
            system_ui_switches: Default::default(),
            system_ui_rail_springs: Default::default(),
            system_ui_hover_ease: Default::default(),
            system_ui_width_floor: 0.0,
            system_ui_identity: String::new(),
            system_ui_hit_geometry: None,
            system_ui_hovered: None,
            system_ui_buttons: Default::default(),
            system_ui_preview: None,
            system_ui_preview_path: String::new(),
            pending_system_ui_preview: None,
            system_ui_row_icons: None,
            system_ui_row_icon_cache:
                crate::backend::compositor_common::row_icons::RowIconCache::new(),
            hud_island: Default::default(),
            debug_hud: behavior.debug_hud,
            sys_stats: crate::backend::sys_stats::SysStatsSampler::new(),
            frame_stats: FrameStats::new(),
            // Feature 12: screenshot
            screenshot_requests: Default::default(),
            // Feature 13: blur mask
            blur_use_frame_extents: behavior.blur_use_frame_extents,
            // Feature 14: shadow shape
            shadow_bottom_extra: behavior.shadow_bottom_extra,
            // Tag-switch crossfade transition
            transition_program,
            transition_uniforms,
            transition_fbo: None,
            // Allocated lazily after the first complete frame. Until a swap
            // succeeds there is deliberately no scene eligible for a
            // workspace-transition snapshot.
            presented_scene_fbo: None,
            presented_scene_status: PresentedSceneStatus::default(),
            transition_start: None,
            workspace_swipe: None,
            transition_duration: std::time::Duration::from_millis(anim_speed.apply_duration(150)),
            transition_direction: 1.0,
            transition_exclude_top: 0,
            transition_mon_x: 0,
            transition_mon_y: 0,
            transition_mon_w: screen_w,
            transition_mon_h: screen_h,
            transition_mode: TransitionMode::from_name_or_none(behavior.transition_mode.as_str()),
            transition_new_ready: false,
            transition_new_fbo: None,
            // Portal transition
            portal_program,
            portal_uniforms,
            // Window scale animation
            window_animation: behavior.window_animation,
            window_animation_scale: finite_clamp(behavior.window_animation_scale, 0.1, 2.0, 0.92),
            window_animation_style: WindowAnimationStyle::from_name(
                &behavior.window_animation_style,
            ),
            window_reflow: WindowReflowTracker::default(),
            // Dim inactive
            inactive_dim: finite_clamp(behavior.inactive_dim, 0.0, 1.0, 1.0),
            inactive_desaturate: finite_clamp(behavior.inactive_desaturate, 0.0, 1.0, 0.0),
            // Mouse position. `pointer_seen` stays false until a real
            // position arrives, so the origin is not mistaken for one.
            mouse_x: 0.0,
            mouse_y: 0.0,
            pointer_seen: false,
            // Edge glow
            edge_glow_program,
            edge_glow_uniforms,
            edge_glow: behavior.edge_glow,
            edge_glow_active: false,
            edge_glow_suppressed: false,
            edge_glow_color: behavior.edge_glow_color,
            edge_glow_width: finite_clamp(behavior.edge_glow_width, 0.0, 512.0, 8.0),
            // Attention animation
            attention_animation: behavior.attention_animation,
            attention_color: behavior.attention_color,
            compositor_start_time: std::time::Instant::now(),
            // PiP visual
            pip_border_color: behavior.pip_border_color,
            pip_border_width: behavior.pip_border_width,
            // Magnifier
            magnifier_enabled: behavior.magnifier_enabled,
            magnifier_radius: finite_clamp(behavior.magnifier_radius, 1.0, 4096.0, 200.0),
            magnifier_zoom: finite_clamp(behavior.magnifier_zoom, 1.0, 32.0, 2.0),
            magnifier_uniforms,
            desktop_visual,
            // External WaterLily simulation layer
            waterlily_program,
            waterlily_uniforms,
            waterlily_volume_program,
            waterlily_volume_uniforms,
            jelly_renderer,
            waterlily_scene_fbo: None,
            waterlily_ipc,
            waterlily_loop_signal: None,
            waterlily_frame_reader,
            waterlily_texture: None,
            waterlily_effect_enabled: std::env::var("JWM_WATERLILY_ENABLED")
                .map(|value| value != "0" && !value.eq_ignore_ascii_case("false"))
                .unwrap_or(false),
            waterlily_active: false,
            waterlily_requested_case: None,
            waterlily_requested_palette: None,
            waterlily_layer_dirty: false,
            waterlily_opacity: std::env::var("JWM_WATERLILY_OPACITY")
                .ok()
                .and_then(|value| value.parse::<f32>().ok())
                .filter(|value| value.is_finite())
                .unwrap_or(1.0)
                .clamp(0.0, 1.0),
            waterlily_pointer_sent: None,
            // Window tilt
            tilt_program,
            tilt_uniforms,
            window_tilt: behavior.window_tilt,
            tilt_amount: finite_clamp(behavior.tilt_amount, 0.0, 0.35, 0.08),
            tilt_perspective: finite_clamp(behavior.tilt_perspective, 100.0, 10_000.0, 1_000.0),
            tilt_speed: finite_clamp(behavior.tilt_speed, 0.1, 100.0, 8.0),
            tilt_grid: behavior.tilt_grid.clamp(1, 64),
            tilt_current_x: 0.0,
            tilt_current_y: 0.0,
            tilt_target_x: 0.0,
            tilt_target_y: 0.0,
            // Frosted glass
            frosted_glass_rules: behavior.frosted_glass_rules.clone(),
            frosted_glass_strength: behavior.frosted_glass_strength,
            // Overview
            overview_enabled: behavior.overview_enabled,
            overview_active: false,
            overview_windows: Vec::new(),
            overview_opacity: 0.0,
            overview_bg_program,
            overview_bg_uniforms,
            overview_face_program,
            overview_face_uniforms,
            overview_cap_program,
            overview_cap_uniforms,
            // Overview prism state
            overview_prism_target_angle: 0.0,
            overview_prism_current_angle: 0.0,
            overview_prism_last_tick: None,
            overview_prism_sides: 4,
            overview_prism_spin: 0.0,
            overview_slide_offset: 0,
            overview_total_clients: 0,
            overview_mon_x: 0,
            overview_mon_y: 0,
            overview_mon_w: screen_w,
            overview_mon_h: screen_h,
            overview_entry_progress: 1.0,
            overview_closing: false,
            overview_exit_progress: 1.0,
            // Wobbly windows
            wobbly_program,
            wobbly_uniforms,
            wobbly_windows: behavior.wobbly_windows,
            wobbly_stiffness: finite_clamp(behavior.wobbly_stiffness, 0.1, 10_000.0, 600.0),
            wobbly_damping: finite_clamp(behavior.wobbly_damping, 0.1, 1_000.0, 30.0),
            wobbly_restore_stiffness: finite_clamp(
                behavior.wobbly_restore_stiffness,
                0.1,
                10_000.0,
                200.0,
            ),
            wobbly_grid_size: behavior
                .wobbly_grid_size
                .min(crate::backend::compositor_common::effects::MAX_WOBBLY_SUBDIVISIONS),
            // Phase 5: Expose/Mission Control
            expose_active: false,
            expose_search: None,
            expose_shelf: None,
            expose_transfer: None,
            expose_enabled: behavior.expose_enabled,
            expose_gap: finite_clamp(behavior.expose_gap, 0.0, 512.0, 20.0),
            expose_entries: Vec::new(),
            expose_opacity: 0.0,
            expose_start: None,
            expose_title_textures: Vec::new(),
            expose_title_bright_textures: Vec::new(),
            expose_hover_ease: Default::default(),
            // Phase 5: Smart Snap Preview
            snap_preview_enabled: behavior.snap_preview,
            snap_preview_color: behavior.snap_preview_color,
            snap_animation_duration_ms: behavior.snap_animation_duration_ms,
            snap_target: None,
            layout_preview: Default::default(),
            pair_divider: Default::default(),
            snap_hint: Default::default(),
            snap_preview_spring: None,
            snap_preview_spring_tick: None,
            screenshot_freeze_pending: false,
            screenshot_freeze_fbo: None,
            screenshot_freeze_size: None,
            // Phase 5: Window Peek
            peek_active: false,
            peek_enabled: behavior.peek_enabled,
            peek_exclude: behavior.peek_exclude.clone(),
            peek_opacity: 1.0,
            peek_start: None,
            // Phase 5: Window Tabs
            window_tabs_enabled: behavior.window_tabs,
            window_groups: Vec::new(),
            tab_title_textures: Vec::new(),
            tab_titles_dirty: false,
            tags_grid_label_textures: Vec::new(),
            tags_grid_labels_key: None,
            tab_hover: None,
            tab_hover_ease: Default::default(),
            tab_titles_truncated: Vec::new(),
            tab_tooltip_dwell: Default::default(),
            tab_tooltip_ease: Default::default(),
            tab_tooltip_texture: None,
            tab_appears: Default::default(),
            // Particle effects
            particle_program,
            particle_uniforms,
            particle_effects: behavior.particle_effects,
            particle_count: behavior
                .particle_count
                .min(crate::backend::compositor_common::effects::MAX_PARTICLES_PER_BURST),
            particle_lifetime: finite_clamp(behavior.particle_lifetime, 0.001, 30.0, 1.0),
            particle_gravity: finite_clamp(behavior.particle_gravity, -10_000.0, 10_000.0, 300.0),
            particle_systems: Vec::new(),
            particle_vao,
            particle_vbo,
            scratch_particle_data: Vec::new(),
            scratch_wobbly_flat: Vec::new(),
            // Wallpaper (texture loaded asynchronously)
            astronomy_wallpaper: astronomy_wallpaper::AstronomyWallpaper::default(),
            solar_system_wallpaper: solar_system_wallpaper::SolarSystemWallpaper::default(),
            wallpaper_texture: None,
            wallpaper_mode,
            wallpaper_requested_mode: wallpaper_mode,
            wallpaper_path: behavior.wallpaper.clone(),
            wallpaper_load_failed: false,
            wallpaper_img_w: 0,
            wallpaper_img_h: 0,
            monitor_wallpapers: Vec::new(),
            monitor_identities: Vec::new(),
            // Phase 6.1: Colorblind correction
            colorblind_mode: match behavior.colorblind_mode.as_str() {
                "deuteranopia" => 1,
                "protanopia" => 2,
                "tritanopia" => 3,
                _ => 0,
            },
            // Phase 6.2: Annotations
            annotation_active: false,
            annotation_strokes: Vec::new(),
            annotation_quads: Vec::new(),
            annotation_labels: Vec::new(),
            annotation_label_textures: Vec::new(),
            annotation_labels_dirty: false,
            annotation_color: behavior.annotation_color,
            annotation_line_width: behavior.annotation_line_width,
            screenshot_toolbar: None,
            screenshot_toolbar_icons: Vec::new(),
            screenshot_toolbar_dirty: false,
            screenshot_toolbar_appear: Default::default(),
            // Phase 6.3: Zoom to fit
            zoom_to_fit_window: None,
            zoom_to_fit_scale: 1.0,
            zoom_to_fit_target: 1.0,
            // Phase 7.2: Extended debug HUD
            debug_hud_extended: behavior.debug_hud_extended,
            // Phase 7.3: Screen recording
            recording_active: false,
            recording_microphone_omitted: false,
            recording_fps: behavior.recording_fps,
            recording_bitrate: behavior.recording_bitrate.clone(),
            recording_quality: behavior.recording_quality,
            recording_encoder: behavior.recording_encoder.clone(),
            recording_output_dir: behavior.recording_output_dir.clone(),
            recording_max_height: behavior.recording_max_height,
            recording_sink: None,
            recording_last_frame: None,
            recording_pbo: [None, None],
            recording_cursor_sampler: None,
            recording_last_cursor: None,
            recording_cursor_program: None,
            recording_cursor_rect: None,
            recording_cursor_target: None,
            recording_cursor_sampler_loc: None,
            recording_cursor_texture: None,
            recording_cursor_texture_serial: None,
            recording_pack_program: None,
            recording_pack_source: None,
            recording_pack_video_size: None,
            recording_pack_luma_rows: None,
            recording_nv12_fbo: None,
            recording_nv12: false,
            recording_started_at: None,
            recording_region: (0, 0, screen_w, screen_h),
            recording_output_size: (screen_w, screen_h),
            recording_fbo: None,
            recording_region_overlay: None,
            recording_region_interactive: false,
            capture_selection_active: false,
            capture_hint: None,
            capture_hint_texture: None,
            recording_current_pbo: 0,
            recording_captured_frames: 0,
            // Phase 3.1: Motion trail
            motion_trail_enabled: behavior.motion_trail,
            motion_trail_frames: behavior
                .motion_trail_frames
                .min(crate::backend::compositor_common::effects::MAX_MOTION_TRAIL_SAMPLES),
            motion_trail_opacity: finite_clamp(behavior.motion_trail_opacity, 0.0, 1.0, 0.3),
            // Phase 3.2: Genie minimize
            genie_program,
            genie_uniforms,
            genie_minimize: behavior.genie_minimize,
            genie_duration_ms: behavior.genie_duration_ms.clamp(1, 30_000),
            genie_active: Vec::new(),
            genie_targets: HashMap::new(),
            minimized_windows: HashSet::new(),
            minimized_window_intents: HashMap::new(),
            pending_static_minimized_captures: HashSet::new(),
            pending_minimized_gpu_uploads: HashSet::new(),
            minimized_visuals: HashMap::new(),
            minimized_snapshots:
                crate::backend::compositor_common::minimized_thumbnail::MinimizedSnapshotCache::new(
                ),
            minimized_gpu_snapshots: HashMap::new(),
            minimized_snapshot_generation_clock: 0,
            minimized_snapshot_generations: HashMap::new(),
            iconic_snapshot_recapture_gates: HashMap::new(),
            minimized_gpu_use_clock: 0,
            minimized_window_metadata: HashMap::new(),
            dock_preview: None,
            dock_group: None,
            dock_group_labels: Vec::new(),
            dock_group_label_style: None,
            dock_preview_edge: xbar_core::placement::BarEdge::Top,
            dock_position: (0.5 * screen_w as f32, screen_h as f32),
            // Phase 3.3: Ripple on open
            ripple_on_open: behavior.ripple_on_open,
            ripple_duration: finite_clamp(behavior.ripple_duration, 0.001, 30.0, 0.4),
            ripple_amplitude: finite_clamp(behavior.ripple_amplitude, 0.0, 0.1, 0.015),
            ripple_active: Vec::new(),
            // Phase 3.4: Focus highlight
            focus_highlight: behavior.focus_highlight,
            focus_highlight_color: behavior.focus_highlight_color,
            focus_highlight_duration_ms: behavior.focus_highlight_duration_ms.clamp(1, 30_000),
            focus_highlight_start: None,
            last_focused_window: None,
            // Phase 3.5: Wallpaper crossfade
            wallpaper_crossfade: behavior.wallpaper_crossfade,
            wallpaper_crossfade_duration_ms: behavior
                .wallpaper_crossfade_duration_ms
                .clamp(1, 30_000),
            old_wallpaper_texture: None,
            old_wallpaper_mode: wallpaper_mode,
            old_wallpaper_img_w: 0,
            old_wallpaper_img_h: 0,
            wallpaper_transition_start: None,
            // Async wallpaper loading
            pending_wallpaper,
            pending_monitor_wallpapers: Vec::new(),
            // Shader hot-reload
            shader_hot_reload_enabled: false,
            shader_dir: String::new(),
            shader_file_mtimes: std::collections::HashMap::new(),
            is_game_window: HashMap::new(),
            vrr_active: false,
            vrr_last_check: std::time::Instant::now(),
            blur_budget: Default::default(),
            frame_draw_calls: Cell::new(0),
            terminal_slide_clip: None,
            last_draw_calls: 0,
            last_gl_state_changes_avoided: 0,
            // P4: Per-monitor and temporal blur
            blur_strength_by_hz,
            blur_quality_by_monitor,
            monitor_rects, // P5B Phase 1: Real monitor geometry
            frame_clock: crate::backend::compositor_common::frame_clock::FrameClock::from_rates(
                monitor_refresh_rates.values().copied(),
            ),
            monitor_refresh_rates, // P5B Phase 2: Per-monitor refresh rates
            window_blur_caches: HashMap::new(),
            temporal_blur_fbo: None,
            temporal_blur_mix_ratio: behavior.blur_temporal_mix_ratio,
            temporal_blur_enabled: behavior.blur_temporal_enabled,
            temporal_blur_reuse_count: 0,
            temporal_blur_total_count: 0,
            // P6C: PBO uploader (4MB PBOs, pool of 4)
            pbo_uploader: PBOUploader::new(4 * 1024 * 1024, 4),
            // P6A: Async X11 communication
            deferred_ops_queue: DeferredOpQueue::new(256),

            // Phase 2 Optimizations
            direct_scanout_mgr: {
                let mut mgr = DirectScanoutManager::new(screen_w, screen_h);
                mgr.set_enabled(behavior.direct_scanout_enabled);
                mgr
            },
            frame_profiler: {
                let mut profiler = FrameProfiler::new();
                profiler.set_enabled(behavior.profiling_enabled);
                profiler
            },
            gl_state_tracker: GLStateTracker::new(),

            // Benchmark harness
            benchmark: benchmark::BenchmarkHarness::new(),
            benchmark_enabled_profiler: false,

            // HDR output control
            eotf_mode: 0,
            output_colorspace: 0,
            hdr_output_10bit,
            scratch_scene_info: Vec::new(),
            scratch_blur_dirty: Vec::new(),
            scratch_blur_damage: Vec::new(),
            scratch_tfp_order: Vec::new(),
            tfp_last_served: None,
            scratch_refresh_wins: Vec::new(),
            scratch_new_pixmaps: Vec::new(),
            scratch_swap_damage: Vec::with_capacity(16 * 4),
        })
    }

    /// Compile one effect's program, degrading to a stand-in that draws nothing
    /// rather than failing compositor start-up.
    ///
    /// The base composite pass — window, shadow, blur, border, post-process —
    /// is load-bearing: if one of those will not compile there is nothing to
    /// fall back to and `new` returns `Err`. Everything after it is a single
    /// effect, and losing one should cost that effect, not the desktop. That
    /// distinction is not hypothetical: a `sampler3D` precision error in the
    /// volumetric WaterLily shader, reachable only on EGL/GLES3, used to take
    /// the whole compositor down to non-composited mode — no rounded corners,
    /// no shadows, no blur — over a jellyfish.
    ///
    /// The stand-in collapses every vertex onto a single point, so its
    /// primitives have no area and nothing rasterises; the fragment stage
    /// discards as a second guard. Draw sites therefore need no special
    /// handling: they bind it, write uniforms into absent locations (a no-op in
    /// glow), issue their draw, and leave GL state as balanced as always. Each
    /// disabled effect gets its own stand-in rather than sharing one, so live
    /// shader reload and `Drop` can delete a program without touching another
    /// effect's.
    fn optional_program(
        shader_cache: &ShaderCache,
        gl: &glow::Context,
        name: &str,
        vert: &str,
        frag: &str,
    ) -> Result<glow::Program, String> {
        match shader_cache.get_or_compile(gl, name, vert, frag) {
            Ok(program) => Ok(program),
            Err(e) => {
                log::warn!("compositor: effect '{name}' disabled, shader failed to compile: {e}");
                unsafe {
                    Self::create_program(gl, DISABLED_EFFECT_VERTEX, DISABLED_EFFECT_FRAGMENT)
                }
                .map_err(|e| format!("stand-in program for disabled effect '{name}': {e}"))
            }
        }
    }

    pub(crate) unsafe fn create_program(
        gl: &glow::Context,
        vs_src: &str,
        fs_src: &str,
    ) -> Result<glow::Program, String> {
        unsafe {
            // The shader set is authored as desktop `#version 330 core`, but the
            // compositor also runs on EGL/GLES3. Apply the same ESSL rewrite
            // `ShaderCache` does, so this path (live shader reload) is not the
            // one place that hands raw desktop GLSL to a GLES driver.
            let is_gles = gl.get_parameter_string(glow::VERSION).contains("OpenGL ES");
            let vs_src = ShaderCache::prepare_source(vs_src, is_gles);
            let fs_src = ShaderCache::prepare_source(fs_src, is_gles);
            let (vs_src, fs_src) = (vs_src.as_ref(), fs_src.as_ref());

            let vs = gl
                .create_shader(glow::VERTEX_SHADER)
                .map_err(|e| format!("create vs: {e}"))?;
            gl.shader_source(vs, vs_src);
            gl.compile_shader(vs);
            if !gl.get_shader_compile_status(vs) {
                let info = gl.get_shader_info_log(vs);
                gl.delete_shader(vs);
                return Err(format!("vertex shader: {info}"));
            }

            let fs = gl.create_shader(glow::FRAGMENT_SHADER).map_err(|e| {
                gl.delete_shader(vs);
                format!("create fs: {e}")
            })?;
            gl.shader_source(fs, fs_src);
            gl.compile_shader(fs);
            if !gl.get_shader_compile_status(fs) {
                let info = gl.get_shader_info_log(fs);
                gl.delete_shader(vs);
                gl.delete_shader(fs);
                return Err(format!("fragment shader: {info}"));
            }

            let program = gl.create_program().map_err(|e| {
                gl.delete_shader(vs);
                gl.delete_shader(fs);
                format!("create program: {e}")
            })?;
            gl.attach_shader(program, vs);
            gl.attach_shader(program, fs);
            gl.link_program(program);
            if !gl.get_program_link_status(program) {
                let info = gl.get_program_info_log(program);
                gl.delete_program(program);
                gl.delete_shader(vs);
                gl.delete_shader(fs);
                return Err(format!("link program: {info}"));
            }
            gl.delete_shader(vs);
            gl.delete_shader(fs);
            Ok(program)
        }
    }
}

#[cfg(test)]
mod root_size_tests {
    use super::initial_root_size;

    #[test]
    fn a_reenabled_compositor_uses_current_root_geometry() {
        assert_eq!(initial_root_size(Some((800, 600)), (1280, 720)), (800, 600));
        assert_eq!(
            initial_root_size(Some((1920, 1080)), (1280, 720)),
            (1920, 1080)
        );
    }

    #[test]
    fn unavailable_root_geometry_uses_the_startup_fallback() {
        assert_eq!(initial_root_size(None, (1280, 720)), (1280, 720));
        assert_eq!(initial_root_size(Some((0, 720)), (1280, 720)), (1280, 720));
        assert_eq!(initial_root_size(Some((1280, 0)), (1280, 720)), (1280, 720));
    }
}
