// render_frame and rendering helpers for the Wayland udev compositor
use super::expose::window_shader_opacity;
use super::minimized_thumbnail::MinimizedRenderSource;
#[allow(unused_imports)]
use super::*;
use crate::backend::compositor_common::attention::{
    attention_border_style, attention_signal_active,
};
use crate::backend::compositor_common::border_style::{
    WindowBorderInputs, counts_for_smart_borders, is_status_bar_class, window_border_style,
};
use crate::backend::compositor_common::capture::clip_region;
use crate::backend::compositor_common::client_edges::{CLIENT_RING, ShadowCaster};
use crate::backend::compositor_common::debug_hud as hud;
use crate::backend::compositor_common::dynamic_island::{
    IslandDock, clip_bar_to_viewport, open_envelope,
};
use crate::backend::compositor_common::effects::MotionTrailParams;
use crate::backend::compositor_common::genie::{
    dock_item_preview_target, genie_progress, output_bounds_for_anchor, preview_rect_at_edge,
};
use crate::backend::compositor_common::minimized_thumbnail::ThumbnailPurpose;
use crate::backend::compositor_common::panel_text;
use crate::backend::compositor_common::rules::{
    blur_draw_rect, blur_sampling_margin, use_client_alpha,
};
use crate::backend::compositor_common::system_ui_panel as panel;
use crate::backend::compositor_common::ui_theme::{self, UiPalette};
use crate::backend::compositor_common::window_glow::{WindowGlowSettings, WindowGlowTarget};
use smithay::backend::renderer::gles::ffi;

#[derive(Clone, Copy)]
enum ChromeBackdrop {
    CachedGlass,
    /// Filtered lower windows in the current render target's color domain.
    WindowStack(u32),
    /// The encoded, upright scene copy made by this panel immediately before blur.
    FreshEncodedScene(std::num::NonZeroU32),
}

fn oriented_content_uv(content_uv: [f32; 4], y_inverted: bool) -> [f32; 4] {
    let [u, v, w, h] = content_uv;
    if y_inverted {
        [u, v + h, w, -h]
    } else {
        content_uv
    }
}

fn premultiplied_blend_factors() -> (u32, u32) {
    (ffi::ONE, ffi::ONE_MINUS_SRC_ALPHA)
}

/// Upload one line of toast text as a texture; `None` for empty text.
unsafe fn rasterize_toast_text(
    gl: &ffi::Gles2,
    text: &str,
    description: &str,
    size: f32,
    color: [u8; 4],
) -> Option<(u32, u32, u32)> {
    if text.is_empty() {
        return None;
    }
    let (pixels, w, h) =
        crate::backend::compositor_font::render_ui_text_to_rgba(text, description, size, color);
    unsafe { upload_toast_texture(gl, &pixels, w, h) }
}

/// The title texture of a card with a known sender: the dim attribution
/// line baked directly above the bright title, so both lines share one
/// upload and the card layout reads their combined height from it.
unsafe fn rasterize_toast_title_with_sender(
    gl: &ffi::Gles2,
    sender: &str,
    title: &str,
    description: &str,
    size: f32,
    ui: &UiPalette,
) -> Option<(u32, u32, u32)> {
    use crate::backend::compositor_common::toast;
    let sender_px = crate::backend::compositor_font::render_ui_text_to_rgba(
        sender,
        description,
        size,
        toast::sender_ink(ui.label_ink),
    );
    let title_px = crate::backend::compositor_font::render_ui_text_to_rgba(
        title,
        description,
        size,
        ui.value_ink,
    );
    let mut bands: Vec<(&[u8], u32, u32)> = Vec::with_capacity(2);
    for (pixels, w, h) in [&sender_px, &title_px] {
        if *w > 0 && *h > 0 {
            bands.push((pixels.as_slice(), *w, *h));
        }
    }
    let (pixels, w, h) = toast::merge_text_bands(&bands, toast::SENDER_TITLE_GAP_PX);
    unsafe { upload_toast_texture(gl, &pixels, w, h) }
}

/// Upload an already-rasterized toast text buffer; `None` for a degenerate
/// one.
pub(super) unsafe fn upload_toast_texture(
    gl: &ffi::Gles2,
    pixels: &[u8],
    w: u32,
    h: u32,
) -> Option<(u32, u32, u32)> {
    if w == 0 || h == 0 {
        return None;
    }
    unsafe {
        let mut tex = 0;
        gl.GenTextures(1, &mut tex);
        gl.BindTexture(ffi::TEXTURE_2D, tex);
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
        gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
        gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);
        Some((tex, w, h))
    }
}

/// Shadow quad for a window at scene rect `(x, y, w, h)` in animation frame
/// `anim`: the animated window rect (centre-scaled by `anim.scale`, shifted
/// down by `anim.dy` — exactly the rect the window quad draws) moved by the
/// configured `offset` and expanded by the blur `spread` on every side.
/// `bottom_extra` (X11's heavier-bottom shadow) drops the quad by that many
/// pixels and stretches it by the same amount, so the penumbra reads deeper
/// below the window than above it — the same geometry the X11 pass draws.
/// Returns the quad `[x, y, w, h]` and the unexpanded window size the SDF
/// shader measures its penumbra against.
fn shadow_quad(
    rect: (i32, i32, u32, u32),
    anim: WindowAnimationFrame,
    offset: [f32; 2],
    spread: f32,
    bottom_extra: f32,
) -> ([f32; 4], [f32; 2]) {
    let bottom_extra = bottom_extra.max(0.0);
    let (x, y, w, h) = rect;
    let (draw_x, draw_y, draw_w, draw_h) = anim.draw_rect(x as f32, y as f32, w as f32, h as f32);
    (
        [
            draw_x + offset[0] - spread,
            draw_y + offset[1] + bottom_extra - spread,
            draw_w + 2.0 * spread,
            draw_h + 2.0 * spread + bottom_extra,
        ],
        [draw_w, draw_h],
    )
}

/// Whether section 18c derives the encoded capture view this frame. A
/// recording reads the view only on the frames its encoder consumes
/// (`recording_frame_due`), so an active recorder between two captures must
/// not pay a full-screen OETF pass per rendered frame. The frame that starts
/// a recording still derives one, but not because that frame is captured —
/// `Recording::start` anchors the capture clock at `now`, so the first frame
/// the encoder takes is a whole interval later and derives its own view. The
/// term stays because it is the frame that sizes and allocates the capture
/// target, keeping that allocation off the first captured frame.
const fn capture_view_needed(
    kms_capture_pending: bool,
    screenshot_pending: bool,
    recording_frame_due: bool,
    recording_start_pending: bool,
) -> bool {
    kms_capture_pending || screenshot_pending || recording_frame_due || recording_start_pending
}

/// The destination a queued screenshot request will be written to.
fn screenshot_request_destination(
    request: &crate::backend::compositor_common::screenshot::ScreenshotRequest,
) -> &crate::backend::compositor_common::screenshot::ScreenshotDestination {
    use crate::backend::compositor_common::screenshot::ScreenshotRequest;
    match request {
        ScreenshotRequest::Full { path, .. } | ScreenshotRequest::Region { path, .. } => path,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OverviewRenderRoute {
    LegacyEncoded,
    DirectLinear,
    SoftwareReentry,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FrameOutputRoute {
    LegacyEncoded,
    EarlySrgbFallback,
    DeferredHardware,
    DeferredRegions,
}

const fn frame_output_route(
    scene_linear_active: bool,
    linear_tail_safe: bool,
    hw_encode_active: bool,
    hw_ctm_active: bool,
    software_regions_available: bool,
) -> FrameOutputRoute {
    if !scene_linear_active {
        return FrameOutputRoute::LegacyEncoded;
    }
    if !linear_tail_safe {
        return FrameOutputRoute::EarlySrgbFallback;
    }
    if hw_encode_active && hw_ctm_active {
        return FrameOutputRoute::DeferredHardware;
    }
    if software_regions_available {
        return FrameOutputRoute::DeferredRegions;
    }
    FrameOutputRoute::EarlySrgbFallback
}

/// Where a frame draws the staged KMS external elements (cursor above drag
/// icon above overlay/top layer trees). They are the top-most content of the
/// scene, so they must land above every common-linear-aware overlay:
///
/// - the deferred routes keep the linear target bound through those overlays
///   and draw the elements at the delivery point (section 18b), so the single
///   per-output matrix + OETF applies to them exactly once;
/// - the early-sRGB fallback route encodes at the section 11/12 boundary,
///   *before* the workspace transition, snap preview, overview, expose, peek,
///   tab bar, particles, edge glow and postprocess; drawing the elements
///   ahead of that encode would bury the cursor under those overlays, so the
///   route blits the (already encoded) textures after the last linear-aware
///   class instead (the 18/18b boundary, the same point the deferred routes
///   use — every later class is post-delivery);
/// - the legacy route never stages elements.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ExternalElementPass {
    Skipped,
    EncodedAfterLinearAwareOverlays,
    LinearAtDelivery,
}

const fn external_element_pass(output_route: FrameOutputRoute) -> ExternalElementPass {
    match output_route {
        FrameOutputRoute::LegacyEncoded => ExternalElementPass::Skipped,
        FrameOutputRoute::EarlySrgbFallback => ExternalElementPass::EncodedAfterLinearAwareOverlays,
        FrameOutputRoute::DeferredHardware | FrameOutputRoute::DeferredRegions => {
            ExternalElementPass::LinearAtDelivery
        }
    }
}

const fn overview_render_route(output_route: FrameOutputRoute) -> OverviewRenderRoute {
    match output_route {
        FrameOutputRoute::LegacyEncoded => OverviewRenderRoute::LegacyEncoded,
        FrameOutputRoute::EarlySrgbFallback => OverviewRenderRoute::SoftwareReentry,
        FrameOutputRoute::DeferredHardware | FrameOutputRoute::DeferredRegions => {
            OverviewRenderRoute::DirectLinear
        }
    }
}

fn previous_frame_requires_srgb_transition_snapshot(state: Option<&OutputColorFrameState>) -> bool {
    state.is_some_and(|state| {
        state.linear_tail_safe
            && ((state.hw_encode_active && state.hw_ctm_active) || state.software_regions.is_some())
    })
}

/// Clip a top-left-origin compositor rectangle to the global framebuffer and
/// return the matching bottom-left-origin GLES scissor rectangle.
fn overview_monitor_scissor(
    monitor: (i32, i32, u32, u32),
    screen_w: u32,
    screen_h: u32,
) -> Option<[i32; 4]> {
    let screen_w = i64::from(screen_w.min(i32::MAX as u32));
    let screen_h = i64::from(screen_h.min(i32::MAX as u32));
    let x0 = i64::from(monitor.0).clamp(0, screen_w);
    let y0 = i64::from(monitor.1).clamp(0, screen_h);
    let x1 = (i64::from(monitor.0) + i64::from(monitor.2)).clamp(0, screen_w);
    let y1 = (i64::from(monitor.1) + i64::from(monitor.3)).clamp(0, screen_h);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }

    Some([
        i32::try_from(x0).ok()?,
        i32::try_from(screen_h - y1).ok()?,
        i32::try_from(x1 - x0).ok()?,
        i32::try_from(y1 - y0).ok()?,
    ])
}

fn intersect_scissors(a: [i32; 4], b: [i32; 4]) -> Option<[i32; 4]> {
    let ax1 = i64::from(a[0]) + i64::from(a[2].max(0));
    let ay1 = i64::from(a[1]) + i64::from(a[3].max(0));
    let bx1 = i64::from(b[0]) + i64::from(b[2].max(0));
    let by1 = i64::from(b[1]) + i64::from(b[3].max(0));
    let x0 = i64::from(a[0]).max(i64::from(b[0]));
    let y0 = i64::from(a[1]).max(i64::from(b[1]));
    let x1 = ax1.min(bx1);
    let y1 = ay1.min(by1);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some([
        i32::try_from(x0).ok()?,
        i32::try_from(y0).ok()?,
        i32::try_from(x1 - x0).ok()?,
        i32::try_from(y1 - y0).ok()?,
    ])
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RetainedTexturePass {
    CloseFade,
    Genie,
    StaticDockItem,
    DockPreview,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RetainedTextureProgram {
    Window,
    Genie,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct RetainedColorPlan {
    program: RetainedTextureProgram,
    transform: Option<crate::backend::wayland_udev::color_pipeline::ColorTransform>,
    scene_linear: bool,
}

/// Produce the exact same color-management policy for every path that samples
/// a retained minimized-window texture. Keeping pass selection in this pure
/// plan prevents Genie, the static Dock item and hover preview from silently
/// drifting apart as their draw loops evolve.
fn retained_color_plan(
    pass: RetainedTexturePass,
    transform: Option<crate::backend::wayland_udev::color_pipeline::ColorTransform>,
    scene_linear: bool,
) -> RetainedColorPlan {
    RetainedColorPlan {
        program: match pass {
            RetainedTexturePass::Genie => RetainedTextureProgram::Genie,
            RetainedTexturePass::CloseFade
            | RetainedTexturePass::StaticDockItem
            | RetainedTexturePass::DockPreview => RetainedTextureProgram::Window,
        },
        transform,
        scene_linear,
    }
}

pub(super) fn transform_for_encoded_srgb(
    mut transform: crate::backend::wayland_udev::color_pipeline::ColorTransform,
) -> crate::backend::wayland_udev::color_pipeline::ColorTransform {
    transform.forward_eotf = crate::backend::wayland_udev::color_pipeline::TransferKind::Srgb;
    transform
}

#[derive(Clone, Copy)]
struct ColorUniformLocations {
    managed: i32,
    matrix: i32,
    decode_tf: i32,
    decode_gamma: i32,
    encode_tf: i32,
    encode_gamma: i32,
    scene_linear: i32,
}

fn postprocess_requires_continuous_frames(
    postprocess_active: bool,
    has_time_varying_input: bool,
) -> bool {
    postprocess_active && has_time_varying_input
}

fn attention_requires_continuous_frames(animation_enabled: bool, has_urgent_window: bool) -> bool {
    attention_signal_active(animation_enabled, has_urgent_window)
}

fn snap_preview_allows_partial_damage(preview_present: bool, opacity: f32) -> bool {
    !preview_present && opacity <= 0.0001
}

pub(super) fn edge_glow_requires_continuous_frames(
    enabled: bool,
    width: f32,
    active: bool,
    suppressed: bool,
) -> bool {
    enabled && width > 0.0 && active && !suppressed
}

#[derive(Clone, Copy, Debug)]
struct OcclusionCandidate {
    rect: (i32, i32, u32, u32),
    screen_size: (u32, u32),
    has_alpha: bool,
    fade_opacity: f32,
    effective_opacity: f32,
    anim_scale: f32,
    window_scale: f32,
    corner_radius: f32,
    is_shaped: bool,
    has_wobbly_deformation: bool,
    ripple_active: bool,
    focused_tilt_active: bool,
    samples_background: bool,
}

/// Occlusion culling is valid only when the candidate provably overwrites
/// every output pixel with alpha one. Any deformation or rounded/shaped mask
/// can expose the scene below even when the undeformed window rectangle covers
/// the output.
fn is_opaque_output_occluder(candidate: OcclusionCandidate) -> bool {
    let (x, y, width, height) = candidate.rect;
    let (screen_width, screen_height) = candidate.screen_size;

    is_opaque_occluder(candidate)
        && x <= 0
        && y <= 0
        && i64::from(x) + i64::from(width) >= i64::from(screen_width)
        && i64::from(y) + i64::from(height) >= i64::from(screen_height)
}

fn is_opaque_occluder(candidate: OcclusionCandidate) -> bool {
    !candidate.has_alpha
        && candidate.fade_opacity >= 1.0
        && candidate.effective_opacity >= 1.0
        && (candidate.anim_scale - 1.0).abs() <= f32::EPSILON
        && (candidate.window_scale - 1.0).abs() <= f32::EPSILON
        && candidate.corner_radius.is_finite()
        && candidate.corner_radius <= 0.0
        && !candidate.is_shaped
        && !candidate.has_wobbly_deformation
        && !candidate.ripple_active
        && !candidate.focused_tilt_active
        && !candidate.samples_background
}

/// Restore the parent scissor on all exits. The terminal slide nests in
/// frame damage, and nonrectangular backdrops may nest inside both.
struct WindowClip<'a> {
    gl: &'a ffi::Gles2,
    applied: [i32; 4],
    parent: Option<[i32; 4]>,
}

impl<'a> WindowClip<'a> {
    fn enter(gl: &'a ffi::Gles2, rect: [i32; 4], damage: Option<[i32; 4]>) -> Self {
        let [x, y, w, h] = damage.map_or(rect, |area| {
            intersect_scissors(rect, area).unwrap_or([0; 4])
        });
        unsafe {
            gl.Enable(ffi::SCISSOR_TEST);
            gl.Scissor(x, y, w, h);
        }
        Self {
            gl,
            applied: [x, y, w, h],
            parent: damage,
        }
    }
}

impl Drop for WindowClip<'_> {
    fn drop(&mut self) {
        unsafe {
            if let Some([x, y, w, h]) = self.parent {
                self.gl.Scissor(x, y, w, h);
            } else {
                self.gl.Disable(ffi::SCISSOR_TEST);
            }
        }
    }
}

impl WaylandCompositor {
    pub(crate) fn set_terminal_slide_clip(
        &mut self,
        clip: Option<(u64, crate::core::types::Rect)>,
    ) {
        if self.terminal_slide_clip != clip {
            self.terminal_slide_clip = clip;
            self.needs_render = true;
            self.force_full_damage_next = true;
            self.invalidate_glass_backdrop();
        }
    }

    fn occlusion_candidate(
        &self,
        (win, x, y, w, h): (u64, i32, i32, u32, u32),
        focused: Option<u64>,
    ) -> Option<OcclusionCandidate> {
        if self.terminal_slide_clip.is_some_and(|(id, _)| id == win) {
            return None;
        }
        let ws = self.windows.get(&win)?;
        // Policy geometry alone is insufficient until a real import succeeded.
        ws.gl_texture.as_ref()?;
        let is_focused = focused == Some(win);
        Some(OcclusionCandidate {
            rect: (x, y, w, h),
            screen_size: (self.screen_w, self.screen_h),
            has_alpha: ws.has_alpha,
            fade_opacity: ws.fade_opacity,
            effective_opacity: self.window_rule_opacity(ws, is_focused) * ws.fade_opacity,
            anim_scale: ws.anim_scale,
            window_scale: ws.scale,
            corner_radius: self.window_draw_radius(ws),
            is_shaped: ws.bounding_shape.is_some(),
            has_wobbly_deformation: ws.wobbly.is_some(),
            ripple_active: ws.ripple_active,
            focused_tilt_active: is_focused
                && (self.tilt_x.abs() > 0.001 || self.tilt_y.abs() > 0.001),
            samples_background: self.blur_enabled && ws.is_frosted,
        })
    }

    fn celestial_scene_stable(&self) -> bool {
        !self.overview_active
            && self.overview_opacity <= 0.0001
            && !self.expose_active
            && self.expose_entries.is_empty()
            && self.genie_active.is_empty()
            && !self.transition_active
            && !self.peek_active
            && self.peek_opacity <= 0.0001
    }

    pub(crate) fn celestial_input_ready(&self) -> bool {
        self.celestial.configured()
            && self.celestial_scene_stable()
            && self.celestial.matches_layout(
                (self.screen_w, self.screen_h),
                self.monitor_wallpapers
                    .iter()
                    .map(|m| (m.mon_x, m.mon_y, m.mon_w, m.mon_h)),
            )
    }

    pub(super) fn prepare_celestial_wallpaper(
        &mut self,
        behavior: &crate::config::BehaviorConfig,
        scene: &[(u64, i32, i32, u32, u32)],
        focused: Option<u64>,
    ) -> bool {
        use crate::backend::compositor_common::{
            animated_wallpaper::occluder_stable_before_effects, celestial::CelestialWallpapers,
        };
        let enabled = CelestialWallpapers::enabled(behavior);
        if !enabled
            && self.celestial.configured()
            && let Some(context) = self.material_gl.as_ref()
        {
            unsafe { self.celestial.cleanup(context) };
            if !self.waterlily.gpu_ready() {
                self.material_gl = None;
            }
        }
        let occluders = if enabled
            && self.celestial_scene_stable()
            && !self.window_reflow.is_animating()
            && (!self.window_animation_enabled || self.prev_scene.as_slice() == scene)
        {
            scene
                .iter()
                .filter_map(|&entry| {
                    let ws = self.windows.get(&entry.0)?;
                    if ws.is_moving
                        || !occluder_stable_before_effects(
                            ws.fading_out,
                            ws.anim_scale,
                            ws.anim_scale_target,
                            self.peek_start.is_some(),
                        )
                    {
                        return None;
                    }
                    let candidate = self.occlusion_candidate(entry, focused)?;
                    is_opaque_occluder(candidate).then_some(candidate.rect)
                })
                .take(129)
                .collect::<smallvec::SmallVec<[_; 16]>>()
        } else {
            smallvec::SmallVec::new()
        };
        let outputs = self
            .monitor_wallpapers
            .iter()
            .map(|m| (m.mon_x, m.mon_y, m.mon_w, m.mon_h));
        // The KMS loop only presents while the output is powered and the
        // session is active. No X11 DPMS query is needed for this route.
        self.celestial.prepare(
            behavior,
            (self.screen_w, self.screen_h),
            outputs,
            &occluders,
            || Some(true),
        )
    }

    /// Load GL functions for the current Smithay EGL context. The dispatch
    /// table is shared by optional materials and never creates a new context.
    fn material_context() -> glow::Context {
        unsafe {
            glow::Context::from_loader_function(|symbol| {
                egl::get_proc_address(symbol) as *const std::ffi::c_void
            })
        }
    }

    pub(super) fn waterlily_suppressed(&self) -> bool {
        self.external_session_locked
            || !self.monitor_shades.is_empty()
            || self.system_ui.as_deref().is_some_and(|ui| ui.locked)
    }

    fn poll_waterlily(&mut self) {
        if self.waterlily_suppressed() || !self.waterlily.pending() {
            return;
        }
        if self.waterlily.needs_gpu() {
            let context = self.material_gl.get_or_insert_with(Self::material_context);
            if let Err(error) =
                self.waterlily
                    .initialize_gpu(context, shaders::VERTEX_SHADER, |_, vs, fs| unsafe {
                        crate::backend::compositor_common::gl_material::create_program(
                            context, vs, fs,
                        )
                    })
            {
                log::warn!("[wayland] disabling WaterLily: {error}");
                self.waterlily.toggle_waterlily_effect();
            }
        }
        if let Some(context) = self.material_gl.as_ref() {
            let pointer = self.pointer_seen.then_some((self.mouse_x, self.mouse_y));
            self.waterlily.poll(context, || pointer);
            if !self.waterlily.enabled() {
                self.waterlily.release(context);
                if !self.celestial.configured() {
                    self.material_gl = None;
                }
            }
        }
        if self.waterlily.dirty() {
            self.force_full_redraw();
            self.force_full_damage_next = true;
            self.invalidate_glass_backdrop();
        }
    }

    fn render_waterlily(&mut self, gl: &ffi::Gles2, projection: &[f32; 16], scene_linear: bool) {
        use crate::backend::wayland_udev::color_pipeline::{
            IDENTITY_CTM, OutputToneMapPlan, TransferKind,
        };
        if !self.waterlily.visible() || self.waterlily_suppressed() {
            return;
        }
        let (Some(context), Some(quad)) = (
            self.material_gl.as_ref(),
            std::num::NonZeroU32::new(self.quad_vao),
        ) else {
            return;
        };
        debug_assert_eq!(
            tail_domain::TailOverlayClass::Waterlily.domain(),
            tail_domain::TailOverlayDomain::CommonLinearAware
        );
        // Only the backdrop is copied to sRGB. Blend the overlay into the
        // original scene so translucent regions keep their HDR headroom.
        let (source, target) = if scene_linear {
            let srgb = TransferKind::Srgb;
            self.dispatch_scene_linear_encode_pass(
                gl,
                projection,
                self.postprocess_fbo,
                srgb.shader_id(),
                srgb.gamma_for_shader(),
                IDENTITY_CTM,
                OutputToneMapPlan::IDENTITY,
                None,
            );
            (self.postprocess_fbo, self.linear_fbo)
        } else {
            (self.output_fbo, self.output_fbo)
        };
        unsafe {
            gl.BindFramebuffer(ffi::FRAMEBUFFER, target);
            gl.ActiveTexture(ffi::TEXTURE0);
            gl.Enable(ffi::BLEND);
            gl.BlendFunc(ffi::ONE, ffi::ONE_MINUS_SRC_ALPHA);
        }
        let source = std::num::NonZeroU32::new(source).map(glow::NativeFramebuffer);
        if self.waterlily.draw(
            context,
            glow::NativeVertexArray(quad),
            projection,
            source,
            scene_linear,
        ) {
            self.gl_state_tracker.reset();
            self.frame_draw_calls
                .set(self.frame_draw_calls.get().saturating_add(1));
        }
    }

    pub(super) fn draw_celestial_wallpaper(&mut self, damage: Option<[i32; 4]>) {
        if !self.celestial.configured() {
            return;
        }
        let Some(quad) = std::num::NonZeroU32::new(self.quad_vao) else {
            return;
        };
        let context = self.material_gl.get_or_insert_with(Self::material_context);
        self.celestial.draw(
            context,
            glow::NativeVertexArray(quad),
            self.output_internal_format == GL_RGB10_A2,
            damage.map(|[x, y, w, h]| (x, y, w, h)),
        );
    }

    /// Draw celestial scenes directly into the bound FP16 scene-linear target
    /// when no windows sit above the wallpaper, keeping >1.0 HDR highlights.
    pub(super) fn draw_celestial_wallpaper_linear(&mut self, damage: Option<[i32; 4]>) {
        if !self.celestial.configured() {
            return;
        }
        let Some(quad) = std::num::NonZeroU32::new(self.quad_vao) else {
            return;
        };
        let context = self.material_gl.get_or_insert_with(Self::material_context);
        self.celestial.draw_linear(
            context,
            glow::NativeVertexArray(quad),
            damage.map(|[x, y, w, h]| (x, y, w, h)),
        );
    }
}

/// One frame's partial-damage verdict, plus what it obliges the next frame
/// to do.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PartialDamagePlan {
    /// Scissor this frame's scene passes to the damage box.
    allow_partial: bool,
    /// The next frame must rebuild the whole target.
    force_full_next: bool,
}

/// `frame_is_calm` collects every section 2b condition that means "this frame
/// draws nothing the damage box does not describe". A frame that is not calm
/// draws over pixels that no later damage box covers: frame-tail overlays,
/// idle dim, postprocess filters, animation frames. The setter that removes
/// such a layer may only set `needs_render`. So the first calm frame after
/// one must be full as well. Otherwise every pixel outside its box keeps the
/// removed layer, for example a closed launcher's scrim or a lifted lock
/// shade.
const fn partial_damage_plan(
    enabled: bool,
    force_full: bool,
    frame_is_calm: bool,
) -> PartialDamagePlan {
    PartialDamagePlan {
        allow_partial: enabled && !force_full && frame_is_calm,
        force_full_next: !frame_is_calm,
    }
}

/// The inclusive index span, counted over the current frame's surviving
/// windows (present in both frames, bottom-to-top), whose relative stacking
/// changed since the previous frame. `None` when the survivors kept their
/// order. Windows below the span and above it keep both their position and
/// their order relative to every other survivor. Only overlaps inside the
/// span change which window is on top, so damaging the span's rects covers
/// every overlap a restack changes. The geometry diff cannot see such a
/// change: a raise moves no window.
fn restacked_span(
    previous: &[(u64, i32, i32, u32, u32)],
    current: &[(u64, i32, i32, u32, u32)],
    in_previous: impl Fn(u64) -> bool,
    in_current: impl Fn(u64) -> bool,
) -> Option<(usize, usize)> {
    let previous_order = || {
        previous
            .iter()
            .map(|&(id, ..)| id)
            .filter(|&id| in_current(id))
    };
    let current_order = || {
        current
            .iter()
            .map(|&(id, ..)| id)
            .filter(|&id| in_previous(id))
    };
    let first = previous_order()
        .zip(current_order())
        .position(|(before, now)| before != now)?;
    let from_top = previous_order()
        .rev()
        .zip(current_order().rev())
        .position(|(before, now)| before != now)?;
    let last = current_order().count().checked_sub(from_top + 1)?;
    Some((first.min(last), first.max(last)))
}

/// Pass every staged external element footprint whose pixels may differ
/// from what the previous frame drew to `mark`. The two draw lists are
/// compared slot by slot: a slot whose rect or content key changed, or that
/// exists on one side only, yields its old and its new rect. A slot equal on
/// both sides yields nothing. Its element is redrawn scissored to the damage
/// box (`render_external_elements_into_linear`), and outside the box the
/// retained target already holds it composited exactly once, so a resting
/// cursor or top-layer bar never stretches a partial box. The comparison is
/// sound even when an element is inserted or removed mid-list: at a pixel
/// outside every yielded rect, each slot either matches or covers the pixel
/// on neither side, so the ordered stack of elements over it is unchanged.
/// Empty rects draw nothing and are skipped. A missing previous key counts
/// as changed.
fn for_each_changed_external_element_footprint(
    previous_rects: &[[i32; 4]],
    previous_keys: &[u64],
    current: &[super::ExternalElementVisual],
    mut mark: impl FnMut([i32; 4]),
) {
    for slot in 0..previous_rects.len().max(current.len()) {
        let before = previous_rects
            .get(slot)
            .map(|&rect| (rect, previous_keys.get(slot).copied()));
        let now = current
            .get(slot)
            .map(|element| (element.rect, Some(element.content_key)));
        if before == now {
            continue;
        }
        for rect in [before, now].into_iter().flatten().map(|(rect, _)| rect) {
            if rect[2] > 0 && rect[3] > 0 {
                mark(rect);
            }
        }
    }
}

/// Whether the status bar may draw its glass sheet over this frame's
/// backdrop. The client-blur seed is encoded sRGB; drawn into the linear
/// target, the glass program decodes it (`u_backdrop_encoded`, set by
/// `glass_fill_rounded`) before the saturation/luminance mix, so an encoded
/// backdrop suits either target. A linear capture is linear light, which the
/// program has no way to re-encode for an encoded target: that one mismatch
/// keeps the flat blurred quad, which draws through the window shader.
const fn status_bar_glass_backdrop_usable(
    backdrop_present: bool,
    backdrop_linear: bool,
    target_linear: bool,
) -> bool {
    backdrop_present && (!backdrop_linear || target_linear)
}

/// Where a frame applies the idle-dim / user-brightness multiply.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FinalBrightnessStage {
    /// Multiply the encoded output target after the frame-tail chrome: on
    /// these routes it holds canonical encoded sRGB.
    EncodedOutput,
    /// Multiply the common linear target just before delivery, through an
    /// encoded-sRGB round trip. The deferred routes leave output_fbo
    /// output-referred: linear light for a CRTC LUT, or per-output PQ/HLG/gamma
    /// codes for region delivery. A multiply there would scale a different
    /// quantity on every route, and none of them would match the encoded dim
    /// that screenshots show.
    LinearBeforeDelivery,
}

const fn final_brightness_stage(output_route: FrameOutputRoute) -> FinalBrightnessStage {
    match output_route {
        FrameOutputRoute::LegacyEncoded | FrameOutputRoute::EarlySrgbFallback => {
            FinalBrightnessStage::EncodedOutput
        }
        FrameOutputRoute::DeferredHardware | FrameOutputRoute::DeferredRegions => {
            FinalBrightnessStage::LinearBeforeDelivery
        }
    }
}

/// The shadow flag and corner radius the scene pass actually draws for a
/// window. Shaped, fullscreen and shell-layer windows get no shadow (section 7) and
/// no rounded corners (section 9), whatever the configured defaults are. The
/// direct-scanout diagnostics must report what is drawn. Otherwise every
/// fullscreen client is rejected for a shadow it never had, even while KMS is
/// scanning it out.
fn drawn_window_decorations(
    skip_frame_effects: bool,
    shadow_enabled: bool,
    corner_radius: f32,
) -> (bool, f32) {
    if skip_frame_effects {
        (false, 0.0)
    } else {
        (shadow_enabled, corner_radius)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ExternalElementPass, FinalBrightnessStage, FrameOutputRoute, OcclusionCandidate,
        OutputColorFrameState, OverviewRenderRoute, PartialDamagePlan, RetainedTexturePass,
        RetainedTextureProgram, WindowAnimationFrame, attention_requires_continuous_frames,
        capture_view_needed, drawn_window_decorations, edge_glow_requires_continuous_frames,
        external_element_pass, final_brightness_stage, for_each_changed_external_element_footprint,
        frame_output_route, intersect_scissors, is_opaque_output_occluder, oriented_content_uv,
        overview_monitor_scissor, overview_render_route, partial_damage_plan,
        postprocess_requires_continuous_frames, premultiplied_blend_factors,
        previous_frame_requires_srgb_transition_snapshot, restacked_span, retained_color_plan,
        shadow_quad, snap_preview_allows_partial_damage, status_bar_glass_backdrop_usable,
        transform_for_encoded_srgb,
    };
    use crate::backend::wayland_udev::color_pipeline::{ColorTransform, TransferKind};
    use smithay::backend::renderer::gles::ffi;

    #[test]
    fn content_uv_preserves_non_inverted_subrect() {
        assert_eq!(
            oriented_content_uv([0.1, 0.2, 0.6, 0.5], false),
            [0.1, 0.2, 0.6, 0.5]
        );
    }

    #[test]
    fn content_uv_flips_only_the_selected_subrect() {
        assert_eq!(
            oriented_content_uv([0.1, 0.2, 0.6, 0.5], true),
            [0.1, 0.7, 0.6, -0.5]
        );
    }

    #[test]
    fn premultiplied_passes_use_one_source_blending() {
        assert_eq!(
            premultiplied_blend_factors(),
            (ffi::ONE, ffi::ONE_MINUS_SRC_ALPHA)
        );
        assert_ne!(premultiplied_blend_factors().0, ffi::SRC_ALPHA);
    }

    #[test]
    fn output_route_covers_legacy_fallback_hardware_and_region_delivery() {
        assert_eq!(
            frame_output_route(false, true, true, true, true),
            FrameOutputRoute::LegacyEncoded
        );
        assert_eq!(
            frame_output_route(true, false, false, false, true),
            FrameOutputRoute::EarlySrgbFallback
        );
        assert_eq!(
            frame_output_route(true, true, true, true, false),
            FrameOutputRoute::DeferredHardware
        );
        assert_eq!(
            frame_output_route(true, true, false, false, true),
            FrameOutputRoute::DeferredRegions
        );
        assert_eq!(
            frame_output_route(true, true, true, false, true),
            FrameOutputRoute::DeferredRegions
        );
        assert_eq!(
            frame_output_route(true, true, false, false, false),
            FrameOutputRoute::EarlySrgbFallback
        );

        assert_eq!(
            overview_render_route(FrameOutputRoute::LegacyEncoded),
            OverviewRenderRoute::LegacyEncoded
        );
        assert_eq!(
            overview_render_route(FrameOutputRoute::EarlySrgbFallback),
            OverviewRenderRoute::SoftwareReentry
        );
        assert_eq!(
            overview_render_route(FrameOutputRoute::DeferredHardware),
            OverviewRenderRoute::DirectLinear
        );
        assert_eq!(
            overview_render_route(FrameOutputRoute::DeferredRegions),
            OverviewRenderRoute::DirectLinear
        );
    }

    #[test]
    fn staged_external_elements_land_above_every_linear_aware_overlay() {
        // The deferred routes hold the linear target open through snap
        // preview, overview, expose and peek, so the elements go in at the
        // delivery point. The early-sRGB fallback encodes *before* those
        // classes, so drawing there would bury the cursor under them: that
        // route blits the already-encoded textures after the last of them
        // (postprocess) instead. The legacy route never receives staged elements.
        assert_eq!(
            external_element_pass(FrameOutputRoute::LegacyEncoded),
            ExternalElementPass::Skipped
        );
        assert_eq!(
            external_element_pass(FrameOutputRoute::EarlySrgbFallback),
            ExternalElementPass::EncodedAfterLinearAwareOverlays
        );
        for route in [
            FrameOutputRoute::DeferredHardware,
            FrameOutputRoute::DeferredRegions,
        ] {
            assert_eq!(
                external_element_pass(route),
                ExternalElementPass::LinearAtDelivery
            );
        }
    }

    #[test]
    fn the_early_srgb_fallback_draws_its_elements_after_the_encode_not_before() {
        // Source parity with the frame body: on the fallback route the call
        // must sit below the linear-aware overlays. The needles are assembled
        // at runtime and matched against the production half of the file only,
        // so this test cannot satisfy itself with its own text.
        let source = include_str!("render.rs");
        let encode = format!(
            "if output_route == {}::EarlySrgbFallback",
            "FrameOutputRoute"
        );
        let peek = format!(
            "self.render_{}(gl, &projection, focused, scene",
            "peek_mode"
        );
        let postprocess = format!("// 18. {}", "Post-processing");
        let delivery = format!("// 18b. {} delivery", "Output");
        let blit = format!(
            "self.render_external_elements_{}(gl, &projection)",
            "encoded"
        );
        let at = |needle: &str| {
            source
                .find(needle)
                .unwrap_or_else(|| panic!("the frame body must contain `{needle}`"))
        };
        assert!(
            at(&encode) < at(&peek)
                && at(&peek) < at(&postprocess)
                && at(&postprocess) < at(&delivery)
                && at(&delivery) < at(&blit),
            "the cursor blit must follow the encode and every linear-aware overlay, \
             including the postprocess filter"
        );
    }

    #[test]
    fn the_shadow_quad_travels_with_the_window_it_belongs_to() {
        let rect = (100, 200, 40u32, 20u32);
        let offset = [2.0, 4.0];
        let spread = 5.0;

        // A settled window keeps the historical quad: rect + offset, grown by
        // the spread on every side, measured against its unscaled size.
        assert_eq!(
            shadow_quad(rect, WindowAnimationFrame::REST, offset, spread, 0.0),
            ([97.0, 199.0, 50.0, 30.0], [40.0, 20.0])
        );

        // Slide: the shadow drops by exactly the window's own dy, so no band
        // is left behind above the travelling body.
        let slide = WindowAnimationFrame {
            scale: 1.0,
            alpha: 0.0,
            dy: 24.0,
        };
        let ([sx, sy, sw, sh], size) = shadow_quad(rect, slide, offset, spread, 0.0);
        assert_eq!(
            ([sx, sy, sw, sh], size),
            ([97.0, 223.0, 50.0, 30.0], [40.0, 20.0])
        );

        // Scale: the quad shrinks around the same centre the window quad uses
        // and the SDF measures the penumbra against the drawn size.
        let zoom = WindowAnimationFrame {
            scale: 0.5,
            alpha: 1.0,
            dy: 0.0,
        };
        let ([zx, zy, zw, zh], zsize) = shadow_quad(rect, zoom, offset, spread, 0.0);
        assert_eq!(
            ([zx, zy, zw, zh], zsize),
            ([107.0, 204.0, 30.0, 20.0], [20.0, 10.0])
        );

        // Heavier bottom: dropped and stretched by the extra, measured
        // against the same window size; a negative extra is ignored.
        assert_eq!(
            shadow_quad(rect, WindowAnimationFrame::REST, offset, spread, 4.0),
            ([97.0, 203.0, 50.0, 34.0], [40.0, 20.0])
        );
        assert_eq!(
            shadow_quad(rect, WindowAnimationFrame::REST, offset, spread, -3.0),
            shadow_quad(rect, WindowAnimationFrame::REST, offset, spread, 0.0)
        );
    }

    #[test]
    fn capture_view_derivation_skips_frames_the_recorder_will_not_read() {
        // An active recorder between two captures reads nothing, so the
        // full-screen OETF pass must not run for it.
        assert!(!capture_view_needed(false, false, false, false));
        assert!(capture_view_needed(false, false, true, false));
        // The frame that starts a recording still derives one — it allocates
        // the capture target ahead of the first captured frame — and the
        // other two consumers are unchanged.
        assert!(capture_view_needed(false, false, false, true));
        assert!(capture_view_needed(true, false, false, false));
        assert!(capture_view_needed(false, true, false, false));
    }

    /// The source text of one item's body: everything between the `{` that
    /// opens it and the `}` that closes it. Used to narrow a source scan to a
    /// single function so a needle cannot match an unrelated site.
    fn body_of<'a>(source: &'a str, needle: &str) -> &'a str {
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
                        return &source[body_start..body_start + offset];
                    }
                }
                _ => {}
            }
        }
        panic!("unterminated body for `{needle}`");
    }

    /// `text` without whitespace, so a source needle survives reformatting.
    fn compact(text: &str) -> String {
        text.chars().filter(|ch| !ch.is_whitespace()).collect()
    }

    #[test]
    fn the_toast_pass_re_derives_hover_from_the_geometry_it_just_recorded() {
        // Hover used to be derived from motion events alone, so a card that
        // slid under — or out from under — a motionless pointer kept the
        // wrong paused state, and a paused card never expires. The pass that
        // rebuilds the geometry must re-ask: on the emptied-stack path, which
        // has to release the hover its last geometry implied, and again after
        // the drawn cards are recorded. Every needle is assembled at runtime
        // and the haystack is narrowed to the `render_toasts` body, so this
        // test cannot satisfy itself with its own text.
        let source = include_str!("render.rs");
        let body = body_of(source, &format!("unsafe fn render_{}(", "toasts"));
        let refresh = format!("self.{}(now)", "refresh_toast_hover");
        let record = format!("self.{}.push(toast::ToastRects", "toast_rects");
        let recorded = body
            .find(&record)
            .expect("render_toasts records each drawn card's hit geometry");
        assert!(
            body[..recorded].contains(&refresh),
            "an emptied stack must release the hover its last geometry implied"
        );
        assert!(
            body[recorded..].contains(&refresh),
            "the drawn stack must re-derive hover from the geometry it just recorded"
        );
    }

    #[test]
    fn a_screenshot_step_never_cancels_the_next_frame_others_asked_for() {
        // Overlay springs and eases set `needs_render` while drawing; the
        // screenshot step that runs after them used to overwrite it with
        // "readbacks pending", freezing those animations whenever a capture
        // queued nothing. Needles are assembled at runtime.
        let source = include_str!("render.rs");
        let body = body_of(
            source,
            &format!("unsafe fn capture_pending_{}(", "screenshots"),
        );
        let readback = "self.screenshot_readback.has_pending();";
        assert!(body.contains(&format!("self.needs_render {} {readback}", "|=")));
        assert!(!body.contains(&format!("self.needs_render {} {readback}", "=")));
    }

    #[test]
    fn the_sender_line_is_baked_into_the_title_texture() {
        // The attribution rides the title texture: one upload holds the dim
        // sender band over the bright title band, so the draw pass and the
        // card layout read everything from the texture's dimensions and need
        // no sender case — and a card without a sender keeps the exact
        // pixels, and geometry, it has always had.
        let source = include_str!("render.rs");
        let raster = body_of(source, &format!("unsafe fn update_toast_{}(", "textures"));
        assert!(
            raster.contains(&format!("toast.{}", "app")),
            "the raster pass must read the sender"
        );
        assert!(
            raster.contains(&format!("{}(", "rasterize_toast_title_with_sender")),
            "a known sender takes the merged-texture path"
        );
        let draw = body_of(source, &format!("unsafe fn render_{}(", "toasts"));
        assert!(
            !draw.contains(&format!("notification.{}", "app")),
            "the draw pass must not grow a sender case: it reads the merged texture"
        );
    }

    #[test]
    fn every_pass_that_stops_drawing_the_tags_grid_frees_its_baked_labels() {
        // The tag-number labels are cached across frames now, and both the
        // panel closing (`set_system_ui(None)`) and a panel swap happen
        // without a current GL context. Deleting them is therefore the render
        // pass's job: the frame body's *no overlay* branch, plus the two
        // `render_system_ui` branches that draw something other than a grid.
        // Needles are assembled at runtime and the haystacks are narrowed to
        // the two production bodies, so this test cannot match its own text.
        let source = include_str!("render.rs");
        let free = format!("self.{}(gl)", "clear_tags_grid_labels");

        let frame = body_of(source, &format!("pub(crate) fn render_{}(", "frame"));
        let freed_at = frame
            .find(&free)
            .expect("a frame with no system UI overlay must free the baked labels");
        let guard = format!("if self.{}.is_some() {{", "system_ui");
        let guard_at = frame[..freed_at]
            .rfind(&guard)
            .expect("the free belongs under the system-UI branch");
        assert!(
            frame[guard_at..freed_at].contains("} else {"),
            "the labels must be freed where no overlay draws, not beside the one that does"
        );

        let panel = body_of(source, &format!("unsafe fn render_system_{}(", "ui"));
        assert_eq!(
            panel.matches(&free).count(),
            2,
            "the filmstrip branch and the non-grid fall-through each free the cache"
        );
    }

    #[test]
    fn encoded_srgb_overlay_plan_preserves_source_decode_and_gamut() {
        let transform = ColorTransform {
            inverse_eotf: TransferKind::St2084Pq,
            matrix_row_major: [0.8, 0.1, 0.1, 0.2, 0.7, 0.1, 0.0, 0.2, 0.8],
            forward_eotf: TransferKind::Linear,
        };
        let encoded = transform_for_encoded_srgb(transform);
        assert_eq!(encoded.inverse_eotf, transform.inverse_eotf);
        assert_eq!(encoded.matrix_row_major, transform.matrix_row_major);
        assert_eq!(encoded.forward_eotf, TransferKind::Srgb);
    }

    #[test]
    fn deferred_previous_frame_normalizes_transition_snapshot_to_srgb() {
        let software = OutputColorFrameState {
            linear_tail_safe: true,
            hw_encode_active: false,
            hw_ctm_active: false,
            software_regions: Some(Vec::new()),
        };
        let hardware = OutputColorFrameState {
            linear_tail_safe: true,
            hw_encode_active: true,
            hw_ctm_active: true,
            software_regions: None,
        };
        let fallback = OutputColorFrameState {
            linear_tail_safe: false,
            hw_encode_active: false,
            hw_ctm_active: false,
            software_regions: Some(Vec::new()),
        };

        assert!(previous_frame_requires_srgb_transition_snapshot(Some(
            &software
        )));
        assert!(previous_frame_requires_srgb_transition_snapshot(Some(
            &hardware
        )));
        assert!(!previous_frame_requires_srgb_transition_snapshot(Some(
            &fallback
        )));
        assert!(!previous_frame_requires_srgb_transition_snapshot(None));
    }

    #[test]
    fn overview_monitor_scissor_clips_and_flips_to_gles_coordinates() {
        assert_eq!(
            overview_monitor_scissor((0, 0, 1920, 1080), 1920, 1080),
            Some([0, 0, 1920, 1080])
        );
        assert_eq!(
            overview_monitor_scissor((1920, 0, 1920, 1080), 3840, 1080),
            Some([1920, 0, 1920, 1080])
        );
        assert_eq!(
            overview_monitor_scissor((100, 200, 800, 600), 1920, 1080),
            Some([100, 280, 800, 600])
        );
        assert_eq!(
            overview_monitor_scissor((-100, -50, 400, 300), 1920, 1080),
            Some([0, 830, 300, 250])
        );
        assert_eq!(
            overview_monitor_scissor((1800, 1000, 500, 500), 1920, 1080),
            Some([1800, 0, 120, 80])
        );
        assert_eq!(overview_monitor_scissor((0, 0, 0, 100), 1920, 1080), None);
        assert_eq!(
            overview_monitor_scissor((-500, 0, 100, 100), 1920, 1080),
            None
        );
        assert_eq!(
            overview_monitor_scissor((0, 1200, 100, 100), 1920, 1080),
            None
        );
    }

    #[test]
    fn output_region_scissors_intersect_damage_without_overflow() {
        assert_eq!(
            intersect_scissors([100, 50, 400, 300], [250, 0, 400, 200]),
            Some([250, 50, 250, 150])
        );
        assert_eq!(
            intersect_scissors([0, 0, 100, 100], [100, 0, 100, 100]),
            None
        );
        assert_eq!(
            intersect_scissors([0, 0, i32::MAX, i32::MAX], [1, 2, 3, 4]),
            Some([1, 2, 3, 4])
        );
        assert_eq!(intersect_scissors([0, 0, -1, 20], [0, 0, 10, 10]), None);
    }

    #[test]
    fn every_retained_dock_texture_path_consumes_nonidentity_color_transform() {
        let transform = ColorTransform {
            inverse_eotf: TransferKind::St2084Pq,
            matrix_row_major: [0.63, 0.29, 0.08, 0.07, 0.92, 0.01, 0.02, 0.08, 0.90],
            forward_eotf: TransferKind::Srgb,
        };

        for (pass, expected_program) in [
            (RetainedTexturePass::Genie, RetainedTextureProgram::Genie),
            (
                RetainedTexturePass::StaticDockItem,
                RetainedTextureProgram::Window,
            ),
            (
                RetainedTexturePass::DockPreview,
                RetainedTextureProgram::Window,
            ),
        ] {
            let plan = retained_color_plan(pass, Some(transform), true);
            assert_eq!(plan.program, expected_program);
            assert_eq!(plan.transform, Some(transform));
            assert!(plan.scene_linear);
        }
    }

    #[test]
    fn static_postprocess_does_not_request_continuous_frames() {
        assert!(!postprocess_requires_continuous_frames(false, false));
        assert!(!postprocess_requires_continuous_frames(true, false));
        assert!(!postprocess_requires_continuous_frames(false, true));
        assert!(postprocess_requires_continuous_frames(true, true));
    }

    #[test]
    fn urgent_attention_keeps_the_frame_scheduler_live_only_while_visible() {
        assert!(attention_requires_continuous_frames(true, true));
        assert!(!attention_requires_continuous_frames(false, true));
        assert!(!attention_requires_continuous_frames(true, false));
    }

    #[test]
    fn snap_preview_blocks_partial_damage_until_its_overlay_is_fully_gone() {
        assert!(snap_preview_allows_partial_damage(false, 0.0));
        assert!(!snap_preview_allows_partial_damage(true, 0.0));
        assert!(!snap_preview_allows_partial_damage(true, 1.0));
        assert!(!snap_preview_allows_partial_damage(false, 0.25));
    }

    #[test]
    fn edge_glow_ticks_only_while_it_is_actually_drawn() {
        assert!(edge_glow_requires_continuous_frames(true, 8.0, true, false));
        assert!(!edge_glow_requires_continuous_frames(
            false, 8.0, true, false
        ));
        assert!(!edge_glow_requires_continuous_frames(
            true, 0.0, true, false
        ));
        assert!(!edge_glow_requires_continuous_frames(
            true, 8.0, false, false
        ));
        assert!(!edge_glow_requires_continuous_frames(true, 8.0, true, true));
        assert!(!edge_glow_requires_continuous_frames(
            true,
            f32::NAN,
            true,
            false
        ));
    }

    #[test]
    fn final_brightness_runs_after_system_ui_and_before_recording_chrome() {
        // Needles are assembled at runtime so this cannot match its own text.
        // Avoid `body_of(render_frame)`: the signature's type path contains `{`.
        let source = include_str!("render.rs");
        let system_ui = format!(
            "self.{}(gl, &projection, tail_draws_linear);",
            "render_system_ui"
        );
        let final_brightness = format!("self.{}(gl, &projection);", "apply_final_brightness");
        let screenshot = format!("// 19. {} capture", "Screenshot");
        let recording = format!("// 21. {} capture", "Recording");
        let mid = format!(
            "// Idle dim / user brightness is applied after toast/OSD/{}.",
            "system UI"
        );
        let at = |needle: &str| {
            source
                .find(needle)
                .unwrap_or_else(|| panic!("render.rs must contain `{needle}`"))
        };
        let system_ui_at = at(&system_ui);
        let final_at = at(&final_brightness);
        let screenshot_at = at(&screenshot);
        let recording_at = at(&recording);
        assert!(
            system_ui_at < final_at && final_at < screenshot_at && screenshot_at < recording_at,
            "idle dim must cover system UI; screenshots must read after dim and before REC chrome"
        );
        assert!(
            at(&mid) < final_at,
            "mid-frame brightness=1.0 comment must precede the final multiply"
        );
    }

    #[test]
    fn final_brightness_dims_each_route_in_the_encoded_domain_exactly_once() {
        // The encoded routes dim their canonical encoded output target. The
        // deferred routes leave that target output-referred (linear light
        // for a CRTC LUT, PQ/HLG codes per region), so they dim the linear
        // target before delivery instead.
        for route in [
            FrameOutputRoute::LegacyEncoded,
            FrameOutputRoute::EarlySrgbFallback,
        ] {
            assert_eq!(
                final_brightness_stage(route),
                FinalBrightnessStage::EncodedOutput
            );
        }
        for route in [
            FrameOutputRoute::DeferredHardware,
            FrameOutputRoute::DeferredRegions,
        ] {
            assert_eq!(
                final_brightness_stage(route),
                FinalBrightnessStage::LinearBeforeDelivery
            );
        }

        // Source order: the linear dim follows the cursor staging and
        // precedes delivery and the capture view, and the capture view does
        // not dim a second time. Needles are assembled at runtime and the
        // haystacks are narrowed to production bodies, so this test cannot
        // match its own text.
        let source = include_str!("render.rs");
        let frame = body_of(source, &format!("pub(crate) fn render_{}(", "frame"));
        let at = |needle: &str| {
            frame
                .find(needle)
                .unwrap_or_else(|| panic!("render_frame must contain `{needle}`"))
        };
        let elements = at(&format!(
            "self.render_external_elements_{}(gl, &projection, damage_scissor)",
            "into_linear"
        ));
        let linear_dim = at(&format!(
            "self.apply_final_brightness_{}(gl, &projection)",
            "linear"
        ));
        let delivery = at(&format!("{}::DeferredHardware => {{", "FrameOutputRoute"));
        let capture = at(&format!("self.{}(gl, &projection)", "encode_capture_view"));
        assert!(
            elements < linear_dim && linear_dim < delivery && delivery < capture,
            "the deferred routes must dim the complete linear frame before delivery"
        );
        assert!(
            frame.contains(&format!(
                "if brightness_stage == {}::EncodedOutput {{",
                "FinalBrightnessStage"
            )),
            "the output-target multiply must be limited to the encoded routes"
        );
        let view = body_of(source, &format!("fn encode_{}(", "capture_view"));
        assert!(
            !view.contains(&format!("{}(", "apply_brightness_multiply")),
            "the capture view is derived from the already dimmed linear target"
        );
    }

    #[test]
    fn a_removed_frame_tail_layer_forces_one_full_frame() {
        // Frame N: the launcher is up, so the frame is not calm. It is drawn
        // full and obliges the next frame to be full too.
        let open = partial_damage_plan(true, false, false);
        assert_eq!(
            open,
            PartialDamagePlan {
                allow_partial: false,
                force_full_next: true,
            }
        );
        // Frame N+1: Esc closed it, and `set_system_ui(None)` armed nothing
        // but `needs_render`. A video commit elsewhere makes the frame calm
        // with a small damage box. It still has to be full, or the scrim
        // stays everywhere outside that box.
        let closed = partial_damage_plan(true, open.force_full_next, true);
        assert!(!closed.allow_partial);
        assert!(!closed.force_full_next);
        // Frame N+2: partial repair resumes.
        let settled = partial_damage_plan(true, closed.force_full_next, true);
        assert!(settled.allow_partial);
        assert!(!settled.force_full_next);
        // A setter's explicit request and the global switch still win.
        assert!(!partial_damage_plan(true, true, true).allow_partial);
        assert!(!partial_damage_plan(false, false, true).allow_partial);

        // The frame must carry the obligation over instead of clearing it.
        let source = include_str!("render.rs");
        let frame = compact(body_of(
            source,
            &format!("pub(crate) fn render_{}(", "frame"),
        ));
        assert!(frame.contains(&format!(
            "self.force_full_damage_next={}.force_full_next;",
            "partial_plan"
        )));
        assert!(!frame.contains(&format!("self.force_full_damage_next={};", "false")));
    }

    #[test]
    fn tags_grid_live_cells_keep_the_alpha_of_translucent_clients() {
        // The live cell draws through the shared window shader, where a
        // positive opacity forces the texture opaque. Like the expose and
        // peek thumbnails, it has to negate the opacity for a client that
        // declared alpha, through the same helper (whose own test in
        // expose.rs covers all three paths).
        let source = include_str!("render.rs");
        let cell = compact(body_of(
            source,
            &format!("fn render_tags_grid_{}(", "live_cell"),
        ));
        assert!(cell.contains(&format!(
            "gl.Uniform1f(self.win_uniforms.opacity,{}(win.has_alpha,1.0)",
            "window_shader_opacity"
        )));
        assert!(
            !cell.contains(&format!(
                "gl.Uniform1f(self.win_uniforms.opacity,{});",
                "1.0"
            )),
            "the live cell still forces alpha clients opaque"
        );
    }

    #[test]
    fn only_changed_external_elements_damage_their_footprints() {
        let element = |rect, content_key| super::super::ExternalElementVisual {
            texture: 0,
            owner: None,
            rect,
            content_key,
        };
        fn marked(
            previous: &[([i32; 4], u64)],
            current: &[super::super::ExternalElementVisual],
        ) -> Vec<[i32; 4]> {
            let rects: Vec<[i32; 4]> = previous.iter().map(|&(rect, _)| rect).collect();
            let keys: Vec<u64> = previous.iter().map(|&(_, key)| key).collect();
            let mut marked = Vec::new();
            for_each_changed_external_element_footprint(&rects, &keys, current, |rect| {
                marked.push(rect)
            });
            marked
        }
        let bar = [0, 0, 1920, 30];
        let cursor = [1800, 1000, 24, 24];
        let moved = [40, 260, 24, 24];

        // A resting cursor and a still bar damage nothing. Before, both
        // joined every partial box, which then spanned the screen.
        assert!(
            marked(
                &[(bar, 7), (cursor, 1)],
                &[element(bar, 7), element(cursor, 1)]
            )
            .is_empty()
        );
        // A move damages both rects of the moved element, and only those.
        assert_eq!(
            marked(
                &[(bar, 7), (cursor, 1)],
                &[element(bar, 7), element(moved, 1)]
            ),
            [cursor, moved]
        );
        // New pixels at the same rect (the bar's clock ticked, the cursor
        // changed shape) damage the footprint.
        assert_eq!(
            marked(
                &[(bar, 7), (cursor, 1)],
                &[element(bar, 8), element(cursor, 1)]
            ),
            [bar, bar]
        );
        // An element that appears or leaves damages its rect and those of
        // the slots it shifts.
        assert_eq!(
            marked(&[(cursor, 1)], &[element(bar, 7), element(cursor, 1)]),
            [cursor, bar, cursor]
        );
        assert_eq!(
            marked(&[(bar, 7), (cursor, 1)], &[element(cursor, 1)]),
            [bar, cursor, cursor]
        );
        // A missing previous key counts as changed; empty rects draw nothing.
        let mut unkeyed = Vec::new();
        for_each_changed_external_element_footprint(
            &[cursor],
            &[],
            &[element(cursor, 1)],
            |rect| unkeyed.push(rect),
        );
        assert_eq!(unkeyed, [cursor, cursor]);
        assert!(marked(&[([900, 900, 0, 8], 1)], &[element([900, 900, 8, 0], 2)]).is_empty());

        // The damage box takes no footprint of its own any more, and only
        // the retained linear target scissors the element redraw to it: the
        // early-sRGB fallback re-encodes the whole output target without
        // the elements every frame, so its blit must stay unscissored.
        let source = include_str!("render.rs");
        let damage = compact(body_of(
            source,
            &format!("fn compute_partial_{}(", "damage_box"),
        ));
        assert!(damage.contains("self.dirty_region_tracker.partial_damage_box("));
        assert!(!damage.contains(&format!("self.{}", "external_elements")));
        let linear = compact(body_of(
            source,
            &format!("fn render_external_elements_{}(", "into_linear"),
        ));
        assert!(linear.contains(&format!("self.linear_fbo,true,{})", "damage_scissor")));
        let encoded = compact(body_of(
            source,
            &format!("fn render_external_elements_{}(", "encoded"),
        ));
        assert!(encoded.contains(&format!("self.output_fbo,false,{})", "None")));
        let into = compact(body_of(
            source,
            &format!("fn render_external_elements_{}(", "into"),
        ));
        assert!(into.contains(&format!("gl.{}(x,y,w,h);", "Scissor")));
    }

    #[test]
    fn a_restack_damages_every_window_whose_order_changed() {
        let a = (1, 100, 100, 400, 300);
        let b = (2, 300, 200, 400, 300);
        let c = (3, 1400, 800, 200, 100);
        let d = (4, 0, 0, 50, 50);
        type Entry = (u64, i32, i32, u32, u32);
        let span = |previous: &[Entry], current: &[Entry]| {
            restacked_span(
                previous,
                current,
                |id| previous.iter().any(|&(other, ..)| other == id),
                |id| current.iter().any(|&(other, ..)| other == id),
            )
        };
        // Raising the lower of two overlapping windows without a move.
        assert_eq!(span(&[a, b, c], &[b, a, c]), Some((0, 1)));
        // Lowering the top window below everything reorders the whole stack.
        assert_eq!(span(&[a, b, c], &[c, a, b]), Some((0, 2)));
        // One window lifted over two others: only that span changed.
        assert_eq!(span(&[a, b, c, d], &[a, d, b, c]), Some((1, 3)));
        // Maps and unmaps that keep the survivors' order are geometry damage
        // already, not a restack.
        assert_eq!(span(&[a, b, c], &[a, b, c]), None);
        assert_eq!(span(&[a, b, c], &[a, d, c]), None);
        assert_eq!(span(&[a, b], &[a, b, d]), None);
        assert_eq!(span(&[], &[a]), None);

        // The frame marks the span before the previous scene is replaced.
        let source = include_str!("render.rs");
        let frame = compact(body_of(
            source,
            &format!("pub(crate) fn render_{}(", "frame"),
        ));
        let marked = frame
            .find(&format!("{}(&self.prev_scene,scene,", "restacked_span"))
            .expect("section 1b must diff the stacking order");
        let replaced = frame
            .find(&format!("self.prev_scene.{}();", "clear"))
            .expect("section 1b replaces the previous scene");
        assert!(marked < replaced);
    }

    #[test]
    fn the_status_bar_glass_needs_a_backdrop_in_the_target_domain() {
        assert!(status_bar_glass_backdrop_usable(true, false, false));
        assert!(status_bar_glass_backdrop_usable(true, true, true));
        // The client-blur seed is encoded: on the linear target the glass
        // program decodes it, so the bar keeps its sheet on linear frames.
        assert!(status_bar_glass_backdrop_usable(true, false, true));
        // Linear light cannot be re-encoded by the program.
        assert!(!status_bar_glass_backdrop_usable(true, true, false));
        assert!(!status_bar_glass_backdrop_usable(false, false, false));
        assert!(!status_bar_glass_backdrop_usable(false, false, true));

        // The decode is keyed on the backdrop's own domain, for every sheet.
        let fill = compact(body_of(
            include_str!("render.rs"),
            &format!("unsafe fn {}(", "glass_fill_rounded"),
        ));
        assert!(
            fill.contains("(texture,false,!self.glass_backdrop_linear)")
                && fill.contains("gl.Uniform1i(u.backdrop_encoded,i32::from(encoded));")
                && fill.contains("gl.Uniform1i(u.backdrop_upright,i32::from(upright));"),
            "cached glass must still derive encoding from its captured domain"
        );
        assert!(
            fill.contains("ChromeBackdrop::FreshEncodedScene(texture)if!scene_linear")
                && fill.contains("(texture.get(),true,true)")
                && fill.contains("ChromeBackdrop::FreshEncodedScene(_)=>return"),
            "only encoded output can reuse the upright unfiltered scene copy"
        );

        let source = include_str!("render.rs");
        let frame = compact(body_of(
            source,
            &format!("pub(crate) fn render_{}(", "frame"),
        ));
        let gate = format!(
            "if{}(blur_tex!=0,backdrop_linear,scene_linear_active",
            "status_bar_glass_backdrop_usable"
        );
        assert!(
            frame.contains(&gate),
            "the status bar must check the backdrop domain before the glass sheet"
        );
        assert!(
            frame.contains("&sheet.params,scene_linear_active,glass,sheet.bar_frost,")
                && frame.contains("ChromeBackdrop::CachedGlass")
                && frame.contains("ChromeBackdrop::WindowStack(tex)"),
            "the status bar must use the same backdrop as the flat blur path"
        );
    }

    #[test]
    fn scanout_diagnostics_report_the_decorations_the_scene_actually_draws() {
        use super::direct_scanout::{DirectScanoutManager, WindowScanoutInfo};
        // Fullscreen and shaped windows are drawn with no shadow and no
        // rounding, whatever the defaults say.
        assert_eq!(drawn_window_decorations(true, true, 8.0), (false, 0.0));
        assert_eq!(drawn_window_decorations(false, true, 8.0), (true, 8.0));
        assert_eq!(drawn_window_decorations(false, false, 0.0), (false, 0.0));

        // With the default shadow and corner radius, the lone opaque
        // fullscreen client KMS scans out is eligible here too.
        let (has_shadow, corner_radius) = drawn_window_decorations(true, true, 8.0);
        let mut manager = DirectScanoutManager::new(1920, 1080);
        let verdict = manager.check_scene(
            &[(
                7,
                WindowScanoutInfo {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    is_fullscreen: true,
                    has_alpha: false,
                    has_blur: false,
                    has_shadow,
                    corner_radius,
                    opacity: 1.0,
                },
            )],
            Some(7),
        );
        assert_eq!(verdict, (true, Some(7)));
        assert_eq!(manager.last_reason(), "eligible");

        let source = include_str!("render.rs");
        let diagnostics = compact(body_of(
            source,
            &format!("fn update_direct_scanout_{}(", "diagnostics"),
        ));
        assert!(diagnostics.contains(&format!("{}(", "drawn_window_decorations")));
        assert!(
            !diagnostics.contains(&format!("has_shadow:self.{},", "shadow_enabled")),
            "the configured shadow flag must not reach fullscreen windows"
        );
    }

    fn opaque_fullscreen_candidate() -> OcclusionCandidate {
        OcclusionCandidate {
            rect: (0, 0, 1920, 1080),
            screen_size: (1920, 1080),
            has_alpha: false,
            fade_opacity: 1.0,
            effective_opacity: 1.0,
            anim_scale: 1.0,
            window_scale: 1.0,
            corner_radius: 0.0,
            is_shaped: false,
            has_wobbly_deformation: false,
            ripple_active: false,
            focused_tilt_active: false,
            samples_background: false,
        }
    }

    #[test]
    fn only_provably_opaque_fullscreen_window_culls_lower_layers() {
        assert!(is_opaque_output_occluder(opaque_fullscreen_candidate()));

        for mutate in [
            |c: &mut OcclusionCandidate| c.has_alpha = true,
            |c: &mut OcclusionCandidate| c.fade_opacity = 0.9,
            |c: &mut OcclusionCandidate| c.effective_opacity = 0.9,
            |c: &mut OcclusionCandidate| c.anim_scale = 0.95,
            |c: &mut OcclusionCandidate| c.window_scale = 0.9,
            |c: &mut OcclusionCandidate| c.corner_radius = 8.0,
            |c: &mut OcclusionCandidate| c.is_shaped = true,
            |c: &mut OcclusionCandidate| c.has_wobbly_deformation = true,
            |c: &mut OcclusionCandidate| c.ripple_active = true,
            |c: &mut OcclusionCandidate| c.focused_tilt_active = true,
            |c: &mut OcclusionCandidate| c.samples_background = true,
        ] {
            let mut candidate = opaque_fullscreen_candidate();
            mutate(&mut candidate);
            assert!(!is_opaque_output_occluder(candidate));
        }
    }

    #[test]
    fn occluder_must_cover_the_entire_output() {
        let mut candidate = opaque_fullscreen_candidate();
        candidate.rect = (1, 0, 1920, 1080);
        assert!(!is_opaque_output_occluder(candidate));

        candidate = opaque_fullscreen_candidate();
        candidate.rect = (0, 0, 1919, 1080);
        assert!(!is_opaque_output_occluder(candidate));
    }

    #[test]
    fn non_finite_occluder_properties_never_cull_lower_layers() {
        for mutate in [
            |c: &mut OcclusionCandidate| c.fade_opacity = f32::NAN,
            |c: &mut OcclusionCandidate| c.effective_opacity = f32::NAN,
            |c: &mut OcclusionCandidate| c.anim_scale = f32::NAN,
            |c: &mut OcclusionCandidate| c.window_scale = f32::NAN,
            |c: &mut OcclusionCandidate| c.corner_radius = f32::NAN,
        ] {
            let mut candidate = opaque_fullscreen_candidate();
            mutate(&mut candidate);
            assert!(!is_opaque_output_occluder(candidate));
        }
    }

    /// The MIC chip mirrors the REC chip's discipline: it draws in the merged
    /// post-delivery chrome block after the recording readback (so it can
    /// never leak into the encoded video or a screenshot), reads its geometry
    /// and label from the shared `recording_indicator` module, and frees the
    /// label texture the frame the state clears. Needles are assembled at
    /// runtime so this cannot match its own source.
    #[test]
    fn the_mic_chip_shares_the_rec_chips_post_delivery_slot() {
        let source = include_str!("render.rs");
        let readback = format!("self.recording.{}(", "capture_frame");
        let rec = format!(
            "self.{}(gl, &projection, tail_draws_linear);",
            "render_recording_indicator"
        );
        let mic = format!(
            "self.{}(gl, &projection, tail_draws_linear, rec_chip_h);",
            "render_mic_indicator"
        );
        let at = |needle: &str| {
            source
                .find(needle)
                .unwrap_or_else(|| panic!("render.rs must contain `{needle}`"))
        };
        assert!(
            at(&readback) < at(&rec) && at(&rec) < at(&mic),
            "the MIC chip must draw after the recording readback, in the REC chip's slot"
        );

        let frame = body_of(source, &format!("pub(crate) fn render_{}(", "frame"));
        assert!(
            frame.contains(&format!("|| self.{}", "mic_indicator_active")),
            "the merged post-delivery block must stay open while the MIC chip is up"
        );
        assert!(
            frame.contains(&format!("self.{}.is_some()", "mic_indicator_texture")),
            "the block must survive one frame past the MIC state clearing, so the label texture is freed while GL is current"
        );
        assert!(
            frame.contains(&format!(
                "self.render_{}(gl, &projection, tail_draws_linear);",
                "recording_region_overlay"
            )),
            "the crop outline's own draw must remain"
        );

        let draw = body_of(source, &format!("unsafe fn render_{}(", "mic_indicator"));
        assert!(
            draw.contains(&format!("indicator::{}(", "mic_indicator_label")),
            "the MIC label must come from the shared module"
        );
        assert!(
            draw.contains(&format!("indicator::{}(", "recording_indicator_placements")),
            "the MIC geometry must come from the shared module"
        );
        assert!(
            draw.contains(&format!("self.{}.take()", "mic_indicator_texture")),
            "the label texture must go with the chip when the state clears"
        );
        assert!(
            draw.contains(&format!("ui.{}", "osd")),
            "the MIC chip keeps the REC chip's flat ui.osd pill (no glass)"
        );
    }

    /// A fullscreen client presented directly to the scanout would bury the
    /// MIC chip for the whole standalone audio recording — the same reason
    /// the REC chip's `recording_requires_composition` blocks direct scanout.
    /// The diagnostics take the chip from the one predicate the KMS gate
    /// also consults, ahead of every other arm, instead of keeping an arm
    /// of their own that could drift from it.
    #[test]
    fn the_mic_indicator_blocks_direct_scanout_while_it_is_up() {
        let diagnostics = compact(body_of(
            include_str!("render.rs"),
            &format!("fn {}(", "update_direct_scanout_diagnostics"),
        ));
        let shared = diagnostics
            .find(&format!("self.{}(", "direct_scanout_block_reason"))
            .expect("the diagnostics must consult the shared scanout predicate");
        let first_own_arm = diagnostics
            .find(&format!("{}(\"", "block_for_composition"))
            .expect("the diagnostics keep their own system-UI/recording arms");
        assert!(
            shared < first_own_arm,
            "the shared predicate (privacy cues first) must run before any other arm"
        );
        assert!(
            !diagnostics.contains(&format!("self.{}", "mic_indicator_active")),
            "the MIC chip must come from the shared predicate, not a second arm"
        );

        // Diagnostics and both KMS routes share the same live cues.
        let diagnostic_gate = compact(body_of(
            include_str!("damage.rs"),
            &format!("pub(crate) fn {}(", "direct_scanout_block_reason"),
        ));
        let output_gate = compact(body_of(
            include_str!("damage.rs"),
            &format!("pub(crate) fn {}(", "output_scanout_with_profile"),
        ));
        let shared_gate = "scanout_effect_block_reason";
        for route in [diagnostic_gate, output_gate] {
            assert!(route.contains(&format!("self.{shared_gate}(")));
        }
        let gate = compact(body_of(
            include_str!("damage.rs"),
            &format!("fn {shared_gate}("),
        ));
        assert!(gate.contains(&format!("self.{},", "mic_indicator_active")));
        let cues = compact(body_of(
            include_str!("damage.rs"),
            &format!("fn {}(", "privacy_cue_block_reason"),
        ));
        let mic_reason = compact(&format!(
            "return Some(\"{} requires composition\");",
            "mic indicator"
        ));
        assert!(
            cues.contains(&mic_reason),
            "the privacy cues must name the MIC chip as a composition blocker"
        );
    }
}

impl WaylandCompositor {
    // =========================================================================
    // Helper: draw a fullscreen quad
    // =========================================================================

    pub(crate) unsafe fn bind_quad_vao(&self, gl: &ffi::Gles2) {
        unsafe {
            gl.BindVertexArray(self.quad_vao);
            gl.BindBuffer(ffi::ARRAY_BUFFER, self.quad_vbo);
            gl.EnableVertexAttribArray(0);
            gl.VertexAttribPointer(0, 2, ffi::FLOAT, ffi::FALSE as u8, 8, std::ptr::null());
            gl.BindBuffer(ffi::ARRAY_BUFFER, 0);
        }
    }

    /// Restore the compositor's canonical premultiplied-alpha blend state.
    ///
    /// Every overlay shader that emits RGB multiplied by alpha shares this
    /// contract. Keeping the state identical across passes also prevents an
    /// overlay from silently changing how the following pass is composited.
    pub(crate) unsafe fn enable_premultiplied_blend(&self, gl: &ffi::Gles2) {
        let (src, dst) = premultiplied_blend_factors();
        unsafe {
            gl.Enable(ffi::BLEND);
            gl.BlendFunc(src, dst);
        }
    }

    pub(super) unsafe fn upload_window_color_transform(
        &self,
        gl: &ffi::Gles2,
        transform: Option<crate::backend::wayland_udev::color_pipeline::ColorTransform>,
        scene_linear: bool,
    ) {
        unsafe {
            gl.Uniform1i(self.win_uniforms.scene_linear, i32::from(scene_linear));
            if let Some(transform) = transform {
                let matrix = transform.matrix_column_major();
                gl.Uniform1i(self.win_uniforms.color_managed, 1);
                gl.UniformMatrix3fv(
                    self.win_uniforms.color_matrix,
                    1,
                    ffi::FALSE,
                    matrix.as_ptr(),
                );
                gl.Uniform1i(
                    self.win_uniforms.decode_tf,
                    transform.inverse_eotf.shader_id(),
                );
                gl.Uniform1f(
                    self.win_uniforms.decode_gamma,
                    transform.inverse_eotf.gamma_for_shader(),
                );
                gl.Uniform1i(
                    self.win_uniforms.encode_tf,
                    transform.forward_eotf.shader_id(),
                );
                gl.Uniform1f(
                    self.win_uniforms.encode_gamma,
                    transform.forward_eotf.gamma_for_shader(),
                );
            } else {
                gl.Uniform1i(self.win_uniforms.color_managed, 0);
            }
        }
    }

    pub(super) unsafe fn reset_window_color_transform(&self, gl: &ffi::Gles2) {
        unsafe {
            gl.Uniform1i(self.win_uniforms.color_managed, 0);
        }
    }

    unsafe fn upload_retained_color_plan(&self, gl: &ffi::Gles2, plan: RetainedColorPlan) {
        let locations = match plan.program {
            RetainedTextureProgram::Window => ColorUniformLocations {
                managed: self.win_uniforms.color_managed,
                matrix: self.win_uniforms.color_matrix,
                decode_tf: self.win_uniforms.decode_tf,
                decode_gamma: self.win_uniforms.decode_gamma,
                encode_tf: self.win_uniforms.encode_tf,
                encode_gamma: self.win_uniforms.encode_gamma,
                scene_linear: self.win_uniforms.scene_linear,
            },
            RetainedTextureProgram::Genie => ColorUniformLocations {
                managed: self.genie_uniforms.color_managed,
                matrix: self.genie_uniforms.color_matrix,
                decode_tf: self.genie_uniforms.decode_tf,
                decode_gamma: self.genie_uniforms.decode_gamma,
                encode_tf: self.genie_uniforms.encode_tf,
                encode_gamma: self.genie_uniforms.encode_gamma,
                scene_linear: self.genie_uniforms.scene_linear,
            },
        };

        unsafe {
            gl.Uniform1i(locations.scene_linear, i32::from(plan.scene_linear));
            if let Some(transform) = plan.transform {
                let matrix = transform.matrix_column_major();
                gl.Uniform1i(locations.managed, 1);
                gl.UniformMatrix3fv(locations.matrix, 1, ffi::FALSE, matrix.as_ptr());
                gl.Uniform1i(locations.decode_tf, transform.inverse_eotf.shader_id());
                gl.Uniform1f(
                    locations.decode_gamma,
                    transform.inverse_eotf.gamma_for_shader(),
                );
                gl.Uniform1i(locations.encode_tf, transform.forward_eotf.shader_id());
                gl.Uniform1f(
                    locations.encode_gamma,
                    transform.forward_eotf.gamma_for_shader(),
                );
            } else {
                gl.Uniform1i(locations.managed, 0);
            }
        }
    }

    unsafe fn reset_retained_color_plan(&self, gl: &ffi::Gles2, plan: RetainedColorPlan) {
        let managed = match plan.program {
            RetainedTextureProgram::Window => self.win_uniforms.color_managed,
            RetainedTextureProgram::Genie => self.genie_uniforms.color_managed,
        };
        unsafe {
            // Reset after every retained item, including identity items. This
            // makes the loop robust against reordering and early additions.
            gl.Uniform1i(managed, 0);
        }
    }

    /// Set the persistent window/border shader uniforms for passes rendered
    /// after the scene-linear FBO has been copied or encoded into output_fbo.
    ///
    /// The output remains linear only when KMS performs the final OETF. In all
    /// other cases output_fbo is already encoded and legacy overlay textures
    /// must not be decoded a second time.
    pub(super) unsafe fn sync_overlay_color_domain(
        &self,
        gl: &ffi::Gles2,
        scene_linear_output: bool,
    ) {
        unsafe {
            gl.UseProgram(self.program);
            gl.Uniform1i(self.win_uniforms.color_managed, 0);
            gl.Uniform1i(
                self.win_uniforms.scene_linear,
                i32::from(scene_linear_output),
            );
            gl.Uniform1f(self.win_uniforms.ripple_progress, 0.0);
            gl.Uniform1f(self.win_uniforms.ripple_amplitude, 0.0);

            // Snap, expose, overview and recording overlays reuse the border
            // program even when ordinary window borders are disabled.
            gl.UseProgram(self.border_program);
            gl.Uniform1i(
                self.border_uniforms.scene_linear,
                i32::from(scene_linear_output),
            );
            gl.UseProgram(0);
        }
    }

    /// Issue one GLES draw and count it for the last-frame `draw_calls` metric.
    pub(crate) unsafe fn draw_arrays(&self, gl: &ffi::Gles2, mode: u32, first: i32, count: i32) {
        unsafe {
            gl.DrawArrays(mode, first, count);
        }
        self.frame_draw_calls
            .set(self.frame_draw_calls.get().saturating_add(1));
    }

    unsafe fn reset_external_gl_state(&self, gl: &ffi::Gles2) {
        unsafe {
            gl.UseProgram(0);
            gl.BindFramebuffer(ffi::FRAMEBUFFER, 0);
            gl.BindVertexArray(0);
            gl.BindBuffer(ffi::ARRAY_BUFFER, 0);
            gl.BindBuffer(ffi::ELEMENT_ARRAY_BUFFER, 0);
            for attr in 0..8 {
                gl.DisableVertexAttribArray(attr);
            }
        }
    }

    pub(super) fn bind_window_texture(&self, gl: &ffi::Gles2, texture: u32) {
        unsafe {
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
        }
    }

    // =========================================================================
    // Helper: set a vec4 uniform (u_rect, etc.)
    // =========================================================================

    pub(super) fn set_rect_uniform(
        &self,
        gl: &ffi::Gles2,
        loc: i32,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
    ) {
        unsafe {
            gl.Uniform4f(loc, x, y, w, h);
        }
    }

    // =========================================================================
    // Helper: set a mat4 uniform (u_projection, etc.)
    // =========================================================================

    pub(super) fn set_projection_uniform(&self, gl: &ffi::Gles2, loc: i32, proj: &[f32; 16]) {
        unsafe {
            gl.UniformMatrix4fv(loc, 1, ffi::FALSE as u8, proj.as_ptr());
        }
    }

    /// Draw windows that have left the live scene but are still fading out.
    ///
    /// Their `WindowState` owns a strong `GlesTexture`, so sampling remains
    /// valid after the Wayland surface and backend offscreen cache are gone.
    /// This is deliberately a separate overlay pass: retired windows no longer
    /// occur in `visible_scene` and therefore cannot use the main window loop.
    fn render_close_fades(
        &self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear_output: bool,
    ) {
        unsafe {
            gl.UseProgram(self.program);
            self.set_projection_uniform(gl, self.win_uniforms.projection, projection);
            gl.Uniform1i(self.win_uniforms.texture, 0);
            // Retired surfaces share the active scene domain. In a common
            // linear frame their retained source plan decodes/maps before
            // blending; the legacy encoded path keeps its direct target plan.
            gl.Uniform1i(
                self.win_uniforms.scene_linear,
                if scene_linear_output { 1 } else { 0 },
            );
            gl.Uniform1f(self.win_uniforms.ripple_progress, 0.0);
            gl.Uniform1f(self.win_uniforms.ripple_amplitude, 0.0);
            gl.BindVertexArray(self.quad_vao);

            for win in self.windows.values() {
                if !win.fading_out || win.is_genie_minimizing || win.fade_opacity <= 0.0 {
                    continue;
                }
                let Some(texture_owner) = win.texture_owner.as_ref() else {
                    continue;
                };
                let Some((x, y, w, h)) = win.closing_rect else {
                    continue;
                };
                if w <= 0.0 || h <= 0.0 {
                    continue;
                }

                let layer_opacity = win
                    .opacity_override
                    .or_else(|| self.lookup_opacity_rule(&win.class_name))
                    .unwrap_or(self.active_opacity)
                    * win.fade_opacity;
                let layer_opacity = layer_opacity.clamp(0.0, 1.0);
                if layer_opacity <= 0.0 {
                    continue;
                }
                // Negative opacity tells the shared fragment shader to honor
                // texture alpha. RGB and alpha are both scaled by layer
                // opacity, matching GL_ONE/ONE_MINUS_SRC_ALPHA blending.
                let opacity = if win.has_alpha {
                    -layer_opacity
                } else {
                    layer_opacity
                };

                let anim = self.window_animation_frame_for(win);
                let (draw_x, draw_y, draw_w, draw_h) = anim.draw_rect(x, y, w, h);
                let radius = self.window_draw_radius(win);
                let [uv_x, uv_y, uv_w, uv_h] = oriented_content_uv(win.content_uv, win.y_inverted);

                self.set_rect_uniform(gl, self.win_uniforms.rect, draw_x, draw_y, draw_w, draw_h);
                gl.Uniform2f(self.win_uniforms.size, draw_w, draw_h);
                gl.Uniform1f(self.win_uniforms.opacity, opacity);
                gl.Uniform1f(self.win_uniforms.dim, 1.0);
                gl.Uniform1f(self.win_uniforms.desat, 0.0);
                gl.Uniform1f(self.win_uniforms.radius, radius);
                gl.Uniform4f(self.win_uniforms.uv_rect, uv_x, uv_y, uv_w, uv_h);
                let color_plan = retained_color_plan(
                    RetainedTexturePass::CloseFade,
                    win.color_transform,
                    scene_linear_output,
                );
                self.upload_retained_color_plan(gl, color_plan);
                gl.ActiveTexture(ffi::TEXTURE0);
                self.bind_window_texture(gl, texture_owner.tex_id());
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                self.reset_retained_color_plan(gl, color_plan);
            }

            gl.BindVertexArray(0);
            gl.UseProgram(0);
        }
    }

    /// Draw the KMS external elements staged this frame into the common
    /// linear-sRGB target, back-to-front, above every compositor pass that ran
    /// before — the same relative z position the KMS element assembly gives
    /// them above the compositor texture (cursor top-most; layer top below
    /// overlay, drag icon, and cursor). The textures are premultiplied
    /// encoded sRGB produced by Smithay's normal import/composite paths;
    /// undescribed content enters linear light through the shared window
    /// shader's legacy sRGB ingress (`u_color_managed = 0` +
    /// `u_scene_linear = 1`), so no second transfer-function copy exists and
    /// the frame's per-output matrix + OETF applies to them exactly once.
    /// Blending stays the canonical premultiplied state.
    ///
    /// On a partial frame the draw is scissored to `damage_scissor` (GL
    /// bottom-left origin). The linear target is retained: outside the box it
    /// already holds every element that did not change composited exactly
    /// once, and blending it again there would darken its translucent
    /// pixels frame after frame. Elements that moved or changed had both
    /// footprints put in the box by section 1c.
    fn render_external_elements_into_linear(
        &self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        damage_scissor: Option<[i32; 4]>,
    ) {
        if self.linear_fbo == 0 {
            return;
        }
        self.render_external_elements_into(gl, projection, self.linear_fbo, true, damage_scissor);
    }

    /// Draw the staged external elements onto the already-encoded output
    /// target. The early-sRGB fallback route runs its encode pass before the
    /// common-linear-aware overlays (snap preview, overview, expose, peek),
    /// so on that route the elements are drawn after those overlays instead
    /// of before the encode: the cursor stays top-most exactly as it does at
    /// the deferred routes' delivery point. The staged textures are
    /// premultiplied encoded sRGB, so with `u_scene_linear = 0` this is a
    /// plain blit — no transfer is applied a second time. The blit is never
    /// scissored: this route re-encodes the whole output target from the
    /// linear one (which holds no elements) every frame, so each element
    /// must be drawn in full.
    fn render_external_elements_encoded(&self, gl: &ffi::Gles2, projection: &[f32; 16]) {
        self.render_external_elements_into(gl, projection, self.output_fbo, false, None);
    }

    fn render_external_elements_into(
        &self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        target_fbo: u32,
        scene_linear: bool,
        scissor: Option<[i32; 4]>,
    ) {
        if self.external_elements.is_empty() {
            return;
        }
        unsafe {
            gl.BindFramebuffer(ffi::FRAMEBUFFER, target_fbo);
            gl.Viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
            match scissor {
                Some([x, y, w, h]) => {
                    gl.Enable(ffi::SCISSOR_TEST);
                    gl.Scissor(x, y, w, h);
                }
                None => gl.Disable(ffi::SCISSOR_TEST),
            }
            self.enable_premultiplied_blend(gl);
            gl.UseProgram(self.program);
            self.set_projection_uniform(gl, self.win_uniforms.projection, projection);
            gl.Uniform1i(self.win_uniforms.texture, 0);
            gl.Uniform1i(self.win_uniforms.color_managed, 0);
            gl.Uniform1i(self.win_uniforms.scene_linear, i32::from(scene_linear));
            gl.Uniform1f(self.win_uniforms.dim, 1.0);
            gl.Uniform1f(self.win_uniforms.desat, 0.0);
            gl.Uniform1f(self.win_uniforms.radius, 0.0);
            gl.Uniform1f(self.win_uniforms.ripple_progress, 0.0);
            gl.Uniform1f(self.win_uniforms.ripple_amplitude, 0.0);
            gl.BindVertexArray(self.quad_vao);
            gl.ActiveTexture(ffi::TEXTURE0);

            for element in &self.external_elements {
                let [x, y, w, h] = element.rect;
                if w <= 0 || h <= 0 {
                    continue;
                }
                self.set_rect_uniform(
                    gl,
                    self.win_uniforms.rect,
                    x as f32,
                    y as f32,
                    w as f32,
                    h as f32,
                );
                gl.Uniform2f(self.win_uniforms.size, w as f32, h as f32);
                // Negative opacity: the shared shader treats the texture as
                // premultiplied RGBA and honors its alpha (window convention).
                gl.Uniform1f(self.win_uniforms.opacity, -1.0);
                gl.Uniform4f(self.win_uniforms.uv_rect, 0.0, 0.0, 1.0, 1.0);
                self.bind_window_texture(gl, element.texture);
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            }

            gl.BindVertexArray(0);
            gl.UseProgram(0);
            gl.Disable(ffi::SCISSOR_TEST);
        }
    }

    fn render_minimized_dock_items(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear_output: bool,
    ) {
        let preview = self
            .dock_preview
            .as_ref()
            .map(|preview| (preview.window_id, preview.anchor, preview.opacity));
        let targets = self
            .genie_targets
            .iter()
            .filter(|(window_id, _)| {
                self.minimized_windows.contains(window_id)
                    && !self
                        .genie_active
                        .iter()
                        .any(|animation| animation.window_id == **window_id)
                    && self.minimized_static_source_available(**window_id)
            })
            .map(|(&window_id, &target)| (window_id, target))
            .collect::<Vec<_>>();
        if targets.is_empty() {
            return;
        }
        unsafe {
            gl.UseProgram(self.program);
            self.set_projection_uniform(gl, self.win_uniforms.projection, projection);
            gl.Uniform1i(self.win_uniforms.texture, 0);
            gl.Uniform1i(self.win_uniforms.color_managed, 0);
            gl.Uniform1i(
                self.win_uniforms.scene_linear,
                i32::from(scene_linear_output),
            );
            gl.Uniform1f(self.win_uniforms.dim, 1.0);
            gl.Uniform1f(self.win_uniforms.desat, 0.0);
            gl.Uniform1f(self.win_uniforms.ripple_progress, 0.0);
            gl.Uniform1f(self.win_uniforms.ripple_amplitude, 0.0);
            gl.BindVertexArray(self.quad_vao);
            gl.ActiveTexture(ffi::TEXTURE0);

            for (window_id, stable_target) in targets {
                let Some(target) = dock_item_preview_target(window_id, stable_target, preview)
                else {
                    continue;
                };
                // Resolve and draw one item before resolving the next. A lazy
                // CPU upload may evict another raw GPU snapshot; retaining a
                // batch of bare GLuints across that eviction would make an
                // earlier item stale before its draw call.
                let Some(source) =
                    self.minimized_render_source(gl, window_id, ThumbnailPurpose::StaticDockCard)
                else {
                    continue;
                };
                if source.width <= 0.0 || source.height <= 0.0 {
                    continue;
                }
                let fit = (target.width / source.width).min(target.height / source.height);
                let width = (source.width * fit).max(1.0);
                let height = (source.height * fit).max(1.0);
                let x = target.x + (target.width - width) * 0.5;
                let y = target.y + (target.height - height) * 0.5;
                self.set_rect_uniform(gl, self.win_uniforms.rect, x, y, width, height);
                gl.Uniform2f(self.win_uniforms.size, width, height);
                gl.Uniform1f(
                    self.win_uniforms.opacity,
                    if source.has_alpha { -1.0 } else { 1.0 },
                );
                gl.Uniform1f(self.win_uniforms.radius, 5.0_f32.min(height * 0.5));
                gl.Uniform4f(
                    self.win_uniforms.uv_rect,
                    source.uv_rect[0],
                    source.uv_rect[1],
                    source.uv_rect[2],
                    source.uv_rect[3],
                );
                let color_plan = retained_color_plan(
                    RetainedTexturePass::StaticDockItem,
                    source.color_transform,
                    scene_linear_output,
                );
                self.upload_retained_color_plan(gl, color_plan);
                self.bind_window_texture(gl, source.texture);
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                self.reset_retained_color_plan(gl, color_plan);
            }

            gl.BindVertexArray(0);
            gl.UseProgram(0);
        }
    }

    fn render_dock_group(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear_output: bool,
    ) {
        if self.dock_group.is_none() {
            for (_, texture, _, _) in self.dock_group_labels.drain(..) {
                unsafe {
                    gl.DeleteTextures(1, &texture);
                }
            }
        }
        if self.system_ui.is_some() {
            return;
        }
        let Some(group) = self.dock_group.take() else {
            return;
        };
        let Some((frame, cards)) = crate::backend::compositor_common::dock_group::frames(&group)
        else {
            self.dock_group = Some(group);
            return;
        };
        let ui = ui_theme::palette();
        let config = crate::config::CONFIG.load();
        let font = config.system_ui_font();
        let width = cards.first().map_or(160, |r| (r[2] - 12.).max(1.) as u32);
        use crate::backend::compositor_common::dock_group;
        let label_px = dock_group::label_size(font);
        if dock_group::labels_changed(
            self.dock_group_label_style.as_ref(),
            width,
            font,
            &ui,
            self.dock_group_labels.iter().map(|item| item.0.as_str()),
            &group,
        ) {
            self.dock_group_label_style = Some(dock_group::LabelStyle::new(width, font, &ui));
            for (_, texture, _, _) in self.dock_group_labels.drain(..) {
                unsafe {
                    gl.DeleteTextures(1, &texture);
                }
            }
            for item in &group.windows {
                let (pixels, w, h) = dock_group::raster_label(&item.title, font, width, &ui);
                unsafe {
                    let mut texture = 0;
                    gl.GenTextures(1, &mut texture);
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
                    self.dock_group_labels
                        .push((item.title.clone(), texture, w, h));
                }
            }
        }
        let mut backing = ui.panel;
        backing[3] = 0.96;
        let mut inner = ui.field;
        inner[3] = 0.98;
        let accent = ui.panel_accent(UiPalette::configured_accent(&config));
        unsafe {
            // The prior Dock pass releases the quad, including on frames
            // where no regular window geometry was submitted.
            gl.BindVertexArray(self.quad_vao);
            self.ui_fill_island(
                gl,
                projection,
                &ui,
                frame[0],
                frame[1],
                frame[2],
                frame[3],
                16.,
                16.,
                backing,
                1.,
                scene_linear_output,
            );
            for (i, (item, rect)) in group.windows.iter().zip(cards).enumerate() {
                if i == group.selected {
                    self.ui_fill_island(
                        gl,
                        projection,
                        &ui,
                        rect[0] - 2.,
                        rect[1] - 2.,
                        rect[2] + 4.,
                        rect[3] + 4.,
                        10.,
                        10.,
                        accent,
                        1.,
                        scene_linear_output,
                    );
                }
                self.ui_fill_island(
                    gl,
                    projection,
                    &ui,
                    rect[0],
                    rect[1],
                    rect[2],
                    rect[3],
                    8.,
                    8.,
                    inner,
                    1.,
                    scene_linear_output,
                );
                let source = self.minimized_render_source(
                    gl,
                    item.window.raw(),
                    ThumbnailPurpose::HoverPreview,
                );
                let label_h = self
                    .dock_group_labels
                    .get(i)
                    .map_or(label_px + 12., |x| x.3 as f32);
                let image_frame = dock_group::image_frame(rect, label_h);
                if let Some(source) = source
                    && let Some(image) = panel::letterbox(image_frame, source.width, source.height)
                {
                    self.paint_system_ui_preview(
                        gl,
                        projection,
                        source,
                        image,
                        1.,
                        scene_linear_output,
                    );
                }
                if let Some((texture, w, h)) = self
                    .dock_group_labels
                    .get(i)
                    .map(|(_, texture, w, h)| (*texture, *w, *h))
                {
                    let label = MinimizedRenderSource {
                        texture,
                        width: w as f32,
                        height: h as f32,
                        has_alpha: true,
                        uv_rect: [0., 0., 1., 1.],
                        color_transform: None,
                    };
                    let Some(label_rect) = dock_group::label_frame(rect, w, h) else {
                        continue;
                    };
                    self.paint_system_ui_preview(
                        gl,
                        projection,
                        label,
                        label_rect,
                        1.,
                        scene_linear_output,
                    );
                }
            }
            gl.BindVertexArray(0);
            gl.UseProgram(0);
        }
        self.dock_group = Some(group);
    }

    fn render_dock_preview(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear_output: bool,
    ) {
        let Some(preview) = self.dock_preview.clone() else {
            return;
        };
        if preview.opacity <= 0.001 {
            return;
        }
        let Some(source) =
            self.minimized_render_source(gl, preview.window_id, ThumbnailPurpose::HoverPreview)
        else {
            return;
        };
        let output_bounds = output_bounds_for_anchor(
            preview.anchor,
            self.monitors.iter().map(|&(_, x, y, w, h, _)| {
                crate::backend::api::CompositorRect::new(x as f32, y as f32, w as f32, h as f32)
            }),
            crate::backend::api::CompositorRect::new(
                0.0,
                0.0,
                self.screen_w as f32,
                self.screen_h as f32,
            ),
        );
        let Some(rect) = preview_rect_at_edge(
            preview.anchor,
            source.width,
            source.height,
            output_bounds,
            preview.scale,
            self.dock_preview_edge,
        ) else {
            return;
        };
        unsafe {
            let spread = 16.0;
            gl.UseProgram(self.shadow_program);
            self.set_projection_uniform(gl, self.shadow_uniforms.projection, projection);
            gl.Uniform1f(self.shadow_uniforms.spread, spread);
            gl.Uniform4f(
                self.shadow_uniforms.shadow_color,
                0.0,
                0.0,
                0.0,
                0.32 * preview.opacity,
            );
            gl.Uniform1f(self.shadow_uniforms.radius, 14.0);
            gl.Uniform2f(self.shadow_uniforms.size, rect.width, rect.height);
            self.set_rect_uniform(
                gl,
                self.shadow_uniforms.rect,
                rect.x - spread,
                rect.y - spread,
                rect.width + spread * 2.0,
                rect.height + spread * 2.0,
            );
            gl.BindVertexArray(self.quad_vao);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);

            gl.UseProgram(self.program);
            self.set_projection_uniform(gl, self.win_uniforms.projection, projection);
            gl.Uniform1i(self.win_uniforms.texture, 0);
            let color_plan = retained_color_plan(
                RetainedTexturePass::DockPreview,
                source.color_transform,
                scene_linear_output,
            );
            self.upload_retained_color_plan(gl, color_plan);
            self.set_rect_uniform(
                gl,
                self.win_uniforms.rect,
                rect.x,
                rect.y,
                rect.width,
                rect.height,
            );
            gl.Uniform2f(self.win_uniforms.size, rect.width, rect.height);
            gl.Uniform1f(
                self.win_uniforms.opacity,
                if source.has_alpha {
                    -preview.opacity
                } else {
                    preview.opacity
                },
            );
            gl.Uniform1f(self.win_uniforms.radius, 14.0);
            gl.Uniform1f(self.win_uniforms.dim, 1.0);
            gl.Uniform1f(self.win_uniforms.desat, 0.0);
            gl.Uniform4f(
                self.win_uniforms.uv_rect,
                source.uv_rect[0],
                source.uv_rect[1],
                source.uv_rect[2],
                source.uv_rect[3],
            );
            gl.Uniform1f(self.win_uniforms.ripple_progress, 0.0);
            gl.Uniform1f(self.win_uniforms.ripple_amplitude, 0.0);
            gl.ActiveTexture(ffi::TEXTURE0);
            self.bind_window_texture(gl, source.texture);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            self.reset_retained_color_plan(gl, color_plan);
            gl.BindVertexArray(0);
            gl.UseProgram(0);
        }
    }

    // =========================================================================
    // Helper: blit one FBO into another
    // =========================================================================

    pub(super) fn blit_fbo(&self, gl: &ffi::Gles2, src_fbo: u32, dst_fbo: u32, w: u32, h: u32) {
        unsafe {
            gl.BindFramebuffer(ffi::READ_FRAMEBUFFER, src_fbo);
            gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, dst_fbo);
            gl.BlitFramebuffer(
                0,
                0,
                w as i32,
                h as i32,
                0,
                0,
                w as i32,
                h as i32,
                ffi::COLOR_BUFFER_BIT,
                ffi::NEAREST,
            );
        }
    }

    /// Fullscreen brightness multiply after toast/OSD/system UI, on the
    /// routes whose output target is canonical encoded sRGB
    /// (`FinalBrightnessStage::EncodedOutput`).
    ///
    /// Reuses `postprocess_program` with identity filters so idle dim covers
    /// compositor chrome without double-dimming glass (mid-frame brightness
    /// stays 1.0). REC/MIC chips are drawn after this on purpose.
    fn apply_final_brightness(&self, gl: &ffi::Gles2, projection: &[f32; 16]) {
        self.apply_brightness_multiply(gl, projection, self.output_fbo);
    }

    /// The same idle dim on the deferred routes
    /// (`FinalBrightnessStage::LinearBeforeDelivery`). It runs after the
    /// frame-tail chrome and the staged external elements and before
    /// delivery. The linear target is encoded into the postprocess copy,
    /// multiplied there exactly as the encoded routes multiply, and decoded
    /// back. Every output transfer then carries the same dim that the capture
    /// view, derived from this target, shows. Values above SDR white are
    /// clamped by the round trip, as they are under the postprocess filters.
    fn apply_final_brightness_linear(&self, gl: &ffi::Gles2, projection: &[f32; 16]) {
        use crate::backend::wayland_udev::color_pipeline::{IDENTITY_CTM, TransferKind};
        if !super::config::final_brightness_is_active(self.brightness) {
            return;
        }
        if self.linear_fbo == 0 || self.postprocess_fbo == 0 || self.postprocess_texture == 0 {
            return;
        }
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
        self.draw_brightness_multiply(gl, projection, self.linear_fbo, true);
    }

    /// Multiply `target_fbo`'s contents by `self.brightness` in place.
    ///
    /// `target_fbo` must hold encoded sRGB (the scanout target on the encoded
    /// routes).
    fn apply_brightness_multiply(&self, gl: &ffi::Gles2, projection: &[f32; 16], target_fbo: u32) {
        if !super::config::final_brightness_is_active(self.brightness) {
            return;
        }
        if target_fbo == 0 || self.postprocess_fbo == 0 || self.postprocess_texture == 0 {
            return;
        }
        self.blit_fbo(
            gl,
            target_fbo,
            self.postprocess_fbo,
            self.screen_w,
            self.screen_h,
        );
        self.draw_brightness_multiply(gl, projection, target_fbo, false);
    }

    /// Draw the encoded-sRGB copy in `postprocess_texture`, multiplied by
    /// `self.brightness`, over `target_fbo`. With `scene_linear` the result
    /// is decoded for the common linear target.
    fn draw_brightness_multiply(
        &self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        target_fbo: u32,
        scene_linear: bool,
    ) {
        unsafe {
            gl.Disable(ffi::SCISSOR_TEST);
            gl.BindFramebuffer(ffi::FRAMEBUFFER, target_fbo);
            gl.Viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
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
            gl.Uniform1f(self.postprocess_uniforms.color_temp, 0.0);
            gl.Uniform1f(self.postprocess_uniforms.saturation, 1.0);
            gl.Uniform1f(self.postprocess_uniforms.brightness, self.brightness);
            gl.Uniform1f(self.postprocess_uniforms.contrast, 1.0);
            gl.Uniform1i(self.postprocess_uniforms.invert, 0);
            gl.Uniform1i(self.postprocess_uniforms.grayscale, 0);
            gl.Uniform1i(self.postprocess_uniforms.magnifier_enabled, 0);
            gl.Uniform1i(self.postprocess_uniforms.colorblind_mode, 0);
            gl.Uniform1i(self.postprocess_uniforms.hdr_enabled, 0);
            // Idle dim always multiplies encoded values. The flag only
            // selects whether the result is decoded for a linear target.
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

    // Linearize selected encoded output_fbo storage into the common working
    // target so subsequent u_scene_linear draws blend correctly. Initial scene
    // ingress uses the legacy sRGB default; fallback overview re-entry uses the
    // preceding conservative encode. Blending is disabled because every
    // selected pixel is a full overwrite.
    fn dispatch_scene_linear_decode_pass(
        &self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        decode_tf: i32,
        decode_gamma: f32,
        scissor: Option<[i32; 4]>,
    ) {
        unsafe {
            gl.BindFramebuffer(ffi::FRAMEBUFFER, self.linear_fbo);
            gl.Viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
            if let Some([x, y, width, height]) = scissor {
                gl.Enable(ffi::SCISSOR_TEST);
                gl.Scissor(x, y, width, height);
            }
            gl.Disable(ffi::BLEND);
            gl.UseProgram(self.scene_linear_decode_program);
            self.set_projection_uniform(
                gl,
                self.scene_linear_decode_uniforms.projection,
                projection,
            );
            self.set_rect_uniform(
                gl,
                self.scene_linear_decode_uniforms.rect,
                0.0,
                0.0,
                self.screen_w as f32,
                self.screen_h as f32,
            );
            gl.Uniform1i(self.scene_linear_decode_uniforms.texture, 0);
            gl.Uniform1i(self.scene_linear_decode_uniforms.decode_tf, decode_tf);
            gl.Uniform1f(self.scene_linear_decode_uniforms.decode_gamma, decode_gamma);
            gl.ActiveTexture(ffi::TEXTURE0);
            gl.BindTexture(ffi::TEXTURE_2D, self.output_texture);
            gl.BindVertexArray(self.quad_vao);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            gl.BindVertexArray(0);
            gl.UseProgram(0);
            gl.Enable(ffi::BLEND);
            if scissor.is_some() {
                gl.Disable(ffi::SCISSOR_TEST);
            }
        }
    }

    // Finalize common linear-sRGB into `target_fbo` with the supplied gamut
    // matrix and forward transfer. This serves a physical output region, the
    // whole-frame sRGB fallback, or the dedicated capture view (an explicitly
    // encoded sRGB view for screenshots/recording). encode_tf < 0 means "sRGB
    // default"; encode_gamma is consulted only for TF_POWER. `tone_map` is the
    // delivery tone-map plan applied between the gamut matrix and the OETF;
    // `OutputToneMapPlan::IDENTITY` reproduces the legacy encode bit for bit.
    // Blending is disabled.
    fn dispatch_scene_linear_encode_pass(
        &self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        target_fbo: u32,
        encode_tf: i32,
        encode_gamma: f32,
        color_matrix_row_major: [f32; 9],
        tone_map: crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan,
        scissor: Option<[i32; 4]>,
    ) {
        unsafe {
            gl.BindFramebuffer(ffi::FRAMEBUFFER, target_fbo);
            gl.Viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
            if let Some([x, y, width, height]) = scissor {
                gl.Enable(ffi::SCISSOR_TEST);
                gl.Scissor(x, y, width, height);
            }
            gl.Disable(ffi::BLEND);
            gl.UseProgram(self.scene_linear_encode_program);
            self.set_projection_uniform(
                gl,
                self.scene_linear_encode_uniforms.projection,
                projection,
            );
            self.set_rect_uniform(
                gl,
                self.scene_linear_encode_uniforms.rect,
                0.0,
                0.0,
                self.screen_w as f32,
                self.screen_h as f32,
            );
            gl.Uniform1i(self.scene_linear_encode_uniforms.texture, 0);
            gl.Uniform1i(self.scene_linear_encode_uniforms.encode_tf, encode_tf);
            gl.Uniform1f(self.scene_linear_encode_uniforms.encode_gamma, encode_gamma);
            gl.Uniform1i(
                self.scene_linear_encode_uniforms.tone_map,
                tone_map.policy.shader_id(),
            );
            gl.Uniform1f(
                self.scene_linear_encode_uniforms.source_peak,
                tone_map.source_peak_working,
            );
            gl.Uniform1f(
                self.scene_linear_encode_uniforms.target_peak,
                tone_map.target_peak_working,
            );
            gl.Uniform2f(
                self.scene_linear_encode_uniforms.hdr_scale,
                tone_map.transfer_scale_working,
                tone_map.hlg_inverse_ootf_exponent(),
            );
            let color_matrix = crate::backend::wayland_udev::color_pipeline::matrix_to_column_major(
                color_matrix_row_major,
            );
            gl.UniformMatrix3fv(
                self.scene_linear_encode_uniforms.color_matrix,
                1,
                ffi::FALSE as u8,
                color_matrix.as_ptr(),
            );
            gl.ActiveTexture(ffi::TEXTURE0);
            gl.BindTexture(ffi::TEXTURE_2D, self.linear_texture);
            gl.BindVertexArray(self.quad_vao);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            gl.BindVertexArray(0);
            gl.UseProgram(0);
            gl.Enable(ffi::BLEND);
            if scissor.is_some() {
                gl.Disable(ffi::SCISSOR_TEST);
            }
        }
    }

    /// Finalize a common linear-sRGB frame into independently described output
    /// regions. The full-frame path clears layout gaps to opaque black; partial
    /// repair touches only damage intersections and preserves prior encoded
    /// pixels elsewhere. KMS owns the final OETF/CTM stages when their flags
    /// are active, so the corresponding shader operation becomes identity.
    fn dispatch_output_color_regions(
        &self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        regions: &[crate::backend::wayland_udev::color_pipeline::OutputColorRegion],
        hw_encode_active: bool,
        hw_ctm_active: bool,
        damage_scissor: Option<[i32; 4]>,
    ) {
        use crate::backend::wayland_udev::color_pipeline::{IDENTITY_CTM, TransferKind};

        unsafe {
            gl.BindFramebuffer(ffi::FRAMEBUFFER, self.output_fbo);
            gl.Viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
            gl.Disable(ffi::SCISSOR_TEST);
            if damage_scissor.is_none() {
                gl.Disable(ffi::BLEND);
                gl.ClearColor(0.0, 0.0, 0.0, 1.0);
                gl.Clear(ffi::COLOR_BUFFER_BIT);
                gl.Enable(ffi::BLEND);
            }
        }

        for region in regions {
            let [x, y, width, height] = region.rect;
            let Some(mut scissor) = overview_monitor_scissor(
                (x, y, width.max(0) as u32, height.max(0) as u32),
                self.screen_w,
                self.screen_h,
            ) else {
                continue;
            };
            if let Some(damage) = damage_scissor {
                let Some(intersection) = intersect_scissors(scissor, damage) else {
                    continue;
                };
                scissor = intersection;
            }

            let transfer = if hw_encode_active {
                TransferKind::Linear
            } else {
                region.output_tf
            };
            let matrix = if hw_ctm_active {
                IDENTITY_CTM
            } else {
                region.working_to_output_row_major
            };
            // When the CRTC pair owns delivery, its GAMMA_LUT already carries
            // the tone-map and rescale bake; the shader must stay a no-op
            // instead of applying the plan a second time.
            let tone_map = if hw_encode_active {
                crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY
            } else {
                region.tone_map
            };
            self.dispatch_scene_linear_encode_pass(
                gl,
                projection,
                self.output_fbo,
                transfer.shader_id(),
                transfer.gamma_for_shader(),
                matrix,
                tone_map,
                Some(scissor),
            );
        }

        unsafe {
            gl.BindFramebuffer(ffi::FRAMEBUFFER, self.output_fbo);
            gl.Viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
            gl.Disable(ffi::SCISSOR_TEST);
            self.enable_premultiplied_blend(gl);
        }
    }

    pub(super) fn window_decoration_margin(&self) -> f32 {
        // Expand each window rect to cover every compositor decoration.
        // Every ring a calm frame can hold: ordinary, PiP and the attention
        // pulse's two-pixel floor (the focus pulse animates, so it never
        // reaches a partial frame).
        let border_and_shadow_margin = self.border_width.max(self.pip_border_width).max(2.0)
            + if self.shadow_enabled && self.shadow_radius > 0.0 {
                self.shadow_spread
                    + self.shadow_radius
                    + self.shadow_offset[0].abs().max(self.shadow_offset[1].abs())
                    + 2.0 * self.shadow_bottom_extra.max(0.0)
            } else {
                0.0
            };
        let glow_margin = {
            let config = crate::config::CONFIG.load();
            WindowGlowSettings::from_behavior(config.behavior()).damage_margin() as f32
        };
        border_and_shadow_margin.max(glow_margin)
    }

    /// Bounding box (top-left logical px) of everything that changed since the
    /// previous frame, or `None` to request a full redraw.
    ///
    /// SAFETY INVARIANT: the returned box must be a *superset* of every pixel of
    /// `output_fbo` that differs from the previous frame. Pixels outside it are
    /// left persisted from prior frames, so under-reporting shows stale content.
    /// Callers only invoke this on provably "calm" frames (no animation, blur,
    /// or effect overlays); here we additionally cover window geometry changes,
    /// content updates, and focus-driven border/opacity changes.
    fn compute_partial_damage_box(
        &self,
        scene: &[(u64, i32, i32, u32, u32)],
        focused: Option<u64>,
    ) -> Option<dirty_region::DirtyRect> {
        use dirty_region::DirtyRect;

        // Check content and both ends of a focus change in one scene pass.
        // An active attention pulse sets any_animating, which forces this
        // frame and the first frame after it ends to redraw in full. No
        // per-window urgency lookup is needed on this calm path.
        let focus_changed = focused != self.prev_focused;
        // A single client updating (e.g. video) needs only an ID comparison.
        let only_dirty = if self.content_dirty_ids.len() == 1 {
            self.content_dirty_ids.iter().next().copied()
        } else {
            None
        };
        let changed_windows = scene.iter().filter_map(|&(id, x, y, w, h)| {
            let content_changed = match only_dirty {
                Some(dirty) => id == dirty,
                None => self.content_dirty_ids.contains(&id),
            };
            let changed = content_changed
                || (focus_changed && (Some(id) == focused || Some(id) == self.prev_focused));
            changed.then(|| DirtyRect::new(x as f32, y as f32, w as f32, h as f32))
        });
        self.dirty_region_tracker
            .partial_damage_box(self.window_decoration_margin(), changed_windows)
    }

    pub(crate) fn sync_scene_linear_target(&mut self, gl: &ffi::Gles2) {
        let allocated = self.linear_fbo != 0;
        if allocated == self.scene_linear_requested {
            return;
        }

        unsafe {
            if allocated {
                gl.DeleteFramebuffers(1, &self.linear_fbo);
                gl.DeleteTextures(1, &self.linear_texture);
                self.linear_fbo = 0;
                self.linear_texture = 0;
            } else {
                match create_fbo_texture_fp16(gl, self.screen_w.max(1), self.screen_h.max(1)) {
                    Ok((fbo, texture)) => {
                        match create_fbo_texture_fp16(
                            gl,
                            self.screen_w.max(1),
                            self.screen_h.max(1),
                        ) {
                            Ok((scratch_fbo, scratch_texture)) => {
                                gl.DeleteFramebuffers(1, &self.postprocess_fbo);
                                gl.DeleteTextures(1, &self.postprocess_texture);
                                self.postprocess_fbo = scratch_fbo;
                                self.postprocess_texture = scratch_texture;
                                self.linear_fbo = fbo;
                                self.linear_texture = texture;
                            }
                            Err(status) => {
                                gl.DeleteFramebuffers(1, &fbo);
                                gl.DeleteTextures(1, &texture);
                                self.scene_linear_requested = false;
                                log::warn!(
                                    "[udev/compositor] FP16 scratch target unavailable ({status:x}); keeping encoded-space pipeline"
                                );
                            }
                        }
                    }
                    Err(status) => {
                        // Do not retry every frame, and more importantly do not
                        // let damage/KMS color-offload code mistake an
                        // incomplete target for an active linear pipeline.
                        self.scene_linear_requested = false;
                        log::warn!(
                            "[udev/compositor] scene-linear hot-enable failed \
                             (RGBA16F FBO status=0x{status:x}); keeping encoded-space pipeline"
                        );
                    }
                }
            }
        }
        // The storage and color domain changed, so no previous partial-damage
        // contents can be reused across this boundary.
        self.force_full_damage_next = true;
        self.needs_render = true;
    }

    /// Refresh compositor-side direct-scanout eligibility diagnostics after
    /// effect ticks have committed their state for this frame.
    fn update_direct_scanout_diagnostics(
        &mut self,
        scene: &[(u64, i32, i32, u32, u32)],
        focused: Option<u64>,
    ) {
        let diagnostic_output_rect = crate::backend::api::CompositorRect::new(
            0.0,
            0.0,
            self.screen_w as f32,
            self.screen_h as f32,
        );
        let candidate = match scene {
            [(id, ..)] => Some(*id),
            _ => None,
        };
        if let Some(reason) =
            self.direct_scanout_block_reason(diagnostic_output_rect, candidate, focused)
        {
            self.direct_scanout_mgr.block_for_composition(reason);
            return;
        }
        if self.has_system_ui() {
            self.direct_scanout_mgr
                .block_for_composition("JWM system UI requires composition");
            return;
        }
        if self.recording_requires_composition() {
            self.direct_scanout_mgr
                .block_for_composition("screen recording requires composition");
            return;
        }
        // The MIC chip, the monitor lock shade and the capture hint hold
        // composition through `direct_scanout_block_reason` above, the same
        // predicate the KMS zero-copy gate consults, so the diagnostics
        // cannot drift from the real gate on a privacy cue.

        let mut scanout_windows = std::mem::take(&mut self.scratch_scanout);
        scanout_windows.clear();
        for &(win_id, x, y, w, h) in scene {
            if let Some(ws) = self.windows.get(&win_id) {
                // Report what the scene pass draws, not the configured
                // defaults. The shadow and radius exemptions come from
                // sections 7 and 9. The opacity is the window pass's rule,
                // focus and fade product.
                let (has_shadow, corner_radius) = drawn_window_decorations(
                    ws.skips_frame_effects(),
                    self.shadow_enabled && self.shadow_radius > 0.0,
                    self.window_draw_radius(ws),
                );
                let opacity =
                    self.window_rule_opacity(ws, focused == Some(win_id)) * ws.fade_opacity;
                scanout_windows.push((
                    win_id,
                    direct_scanout::WindowScanoutInfo {
                        x,
                        y,
                        width: w,
                        height: h,
                        is_fullscreen: ws.is_fullscreen,
                        has_alpha: ws.has_alpha,
                        has_blur: ws.is_frosted,
                        has_shadow,
                        corner_radius,
                        opacity,
                    },
                ));
            }
        }
        let _ = self
            .direct_scanout_mgr
            .check_scene(&scanout_windows, focused);
        self.scratch_scanout = scanout_windows;
    }

    /// Main rendering function. Composites the entire scene into the output FBO.
    /// `scene` is a list of (window_id, x, y, w, h) in bottom-to-top order.
    /// `focused` is the currently focused window.
    /// `linear_tail_safe` means every visible late overlay can consume the
    /// common linear-sRGB working domain. Such frames defer output conversion
    /// until immediately before capture/scanout. Unsafe frames explicitly fall
    /// back to the historical global sRGB domain.
    ///
    /// `hw_encode_active` / `hw_ctm_active` identify output stages owned by KMS.
    /// `software_output_regions` supplies the physical framebuffer partitions
    /// and remaining gamut/transfer work for shader delivery.
    /// `capture_view_required` reports KMS-side capture consumers (screenshot,
    /// screencopy, image-capture) waiting on this frame. On deferred routes the
    /// compositor then derives an explicitly encoded sRGB capture view (section
    /// 18c); capture never feeds back into the route decision.
    /// Returns true if a frame was rendered (false if skipped due to no changes).
    pub(crate) fn render_frame(
        &mut self,
        gl: &ffi::Gles2,
        scene: &[(u64, i32, i32, u32, u32)],
        focused: Option<u64>,
        linear_tail_safe: bool,
        hw_encode_active: bool,
        hw_ctm_active: bool,
        software_output_regions: Option<
            &[crate::backend::wayland_udev::color_pipeline::OutputColorRegion],
        >,
        capture_view_required: bool,
    ) -> bool {
        // No cached receipt survives even a skipped or failed render attempt.
        let presentation_candidate = self.fbo_provenance.begin();
        let presentation_gl_clean =
            presentation_candidate.is_some() && unsafe { gl.GetError() == ffi::NO_ERROR };
        let mut presentation_drawn = None;
        if presentation_candidate.is_some() {
            self.needs_render = true;
        }
        self.companion_drawn_this_frame = false;
        let mut companion_frame_evidence =
            crate::backend::compositor_common::companion_scene::FrameEvidence::capture(
                self.companion_node.as_ref(),
            );
        unsafe { self.poll_desktop_visual(gl) };
        self.poll_waterlily();
        // Evaluate wall-clock and visibility changes before the unchanged-frame
        // gate. A material change invalidates the entire wallpaper and any
        // frosted backdrop sampled from it, even on a client-only wakeup.
        let celestial_changed = self.prepare_celestial_wallpaper(
            crate::config::CONFIG.load().behavior(),
            scene,
            focused,
        );
        if celestial_changed {
            self.needs_render = true;
            self.force_full_damage_next = true;
            self.invalidate_glass_backdrop();
        }
        let bar_wallpaper_probe = crate::backend::compositor_common::bar_wallpaper::begin_frame();
        if bar_wallpaper_probe {
            self.needs_render = true;
            self.force_full_damage_next = true;
        }
        let previous_frame_was_deferred = previous_frame_requires_srgb_transition_snapshot(
            self.last_output_color_frame_state.as_ref(),
        );
        let output_color_state = OutputColorFrameState {
            linear_tail_safe,
            hw_encode_active,
            hw_ctm_active,
            software_regions: software_output_regions.map(|regions| regions.to_vec()),
        };
        if self.last_output_color_frame_state.as_ref() != Some(&output_color_state) {
            self.last_output_color_frame_state = Some(output_color_state);
            self.force_full_damage_next = true;
            self.needs_render = true;
        }

        // Hidden imports arrive as ordinary WindowState owners. Capture the
        // bounded tier before full-retained admission can evict an older
        // source, then run once more for any fallback armed while settling.
        self.capture_pending_minimized_snapshots(gl);
        self.settle_pending_minimized_visuals();
        self.capture_pending_minimized_snapshots(gl);
        self.start_pending_genie_restores(scene);
        // Last frame's frosted-glass backdrop is reusable exactly as long as
        // the desktop under the panels is unchanged. Dropping it every frame
        // charged a full-screen Kawase to frames that redraw an identical
        // desktop for an unrelated reason — a hovered toast, a blinking
        // caret — which is what made the frost shimmer while nothing moved.
        // `prev_scene` is still last frame's layout here; it is refreshed with
        // the damage bookkeeping further down.
        let scene_changed = self.prev_scene.as_slice() != scene;
        if super::damage::glass_backdrop_needs_invalidate(
            !self.content_dirty_ids.is_empty(),
            scene_changed,
            self.transition_active,
            self.overview_active,
            self.wallpaper_transition_start.is_some(),
            self.has_active_animations(),
        ) {
            self.invalidate_glass_backdrop();
        }
        // A calm desktop must be cheap even when the backend asks us to check
        // for a frame.  Do this before profiler/fence/hot-reload bookkeeping:
        // those are useful only when a frame can actually be produced.  The
        // animation check keeps time-based effects live without relying on a
        // separate caller to keep `needs_render` armed.
        let recording_transition_pending = self.pending_recording.has_pending();
        // Static post-processing is damage-driven. Magnifier pointer changes
        // explicitly dirty the compositor in set_mouse_position, so no current
        // post-process input advances merely because time passes.
        let postprocess_continuous =
            postprocess_requires_continuous_frames(self.postprocess_active, false);
        // Edge glow is genuinely time-based (`u_time`) and therefore keeps
        // ticking, but only while the draw pass can produce visible pixels.
        let edge_glow_continuous = edge_glow_requires_continuous_frames(
            self.edge_glow_enabled,
            self.edge_glow_width,
            self.edge_glow_active,
            self.edge_glow_suppressed,
        );
        let attention_active = attention_requires_continuous_frames(
            self.attention_animation_enabled,
            self.windows.iter().any(|(id, window)| {
                window.is_urgent
                    && window.width > 0
                    && window.height > 0
                    && !self.minimized_windows.contains(id)
            }),
        );
        // A caret transition owes one frame. It must pass both unchanged
        // frame gates without making the animation pump run between blinks.
        let caret_due = self.sysui_caret.due(std::time::Instant::now());
        if !self.needs_render
            && !caret_due
            && !self.screenshot_requests.has_pending()
            && !self.screenshot_readback.has_pending()
            && !self.recording.is_active()
            && !recording_transition_pending
            && !postprocess_continuous
            && !edge_glow_continuous
            && !attention_active
            && !self.has_active_animations()
        {
            return false;
        }

        self.sync_scene_linear_target(gl);
        // A rendering pass may touch the linear target, so any capture view
        // derived earlier no longer describes its contents. Section 18c
        // re-derives the view when this frame needs one.
        self.capture_view_fresh = false;

        // output_fbo still contains the previous workspace at this point. Take
        // the transition snapshot before any clear or scene pass overwrites it;
        // deferring this to the transition overlay would capture the new
        // workspace and make every transition sample an uninitialized/stale FBO.
        if self.transition_snapshot_pending {
            if previous_frame_was_deferred && self.linear_fbo != 0 {
                use crate::backend::wayland_udev::color_pipeline::{IDENTITY_CTM, TransferKind};
                // Deferred delivery leaves the canonical previous workspace
                // intact in linear_fbo while output_fbo may hold linear KMS
                // pixels or independently encoded output regions. Normalize a
                // temporary global-sRGB copy before the legacy transition
                // shader captures it.
                let projection = ortho(0.0, self.screen_w as f32, self.screen_h as f32, 0.0);
                let fallback = TransferKind::Srgb;
                self.dispatch_scene_linear_encode_pass(
                    gl,
                    &projection,
                    self.output_fbo,
                    fallback.shader_id(),
                    fallback.gamma_for_shader(),
                    IDENTITY_CTM,
                    crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY,
                    None,
                );
            }
            self.capture_transition_snapshot(gl);
            self.transition_snapshot_pending = false;
        }

        // =================================================================
        // 0. Performance infrastructure - frame start
        // =================================================================
        // The benchmark wants the zone breakdown too, so it turns the
        // profiler on while it samples; its frame clock is its own, since a
        // disabled profiler reports zero.
        if self.benchmark.is_running() && !self.frame_profiler.is_enabled() {
            self.frame_profiler.set_enabled(true);
            self.benchmark_enabled_profiler = true;
        } else if self.benchmark_enabled_profiler && !self.benchmark.is_running() {
            // Finished or stopped: profiling overhead goes with the run.
            self.frame_profiler.set_enabled(false);
            self.benchmark_enabled_profiler = false;
        }
        let frame_start = Instant::now();
        self.frame_profiler.begin_frame();
        self.gl_state_tracker.reset();
        self.gl_state_tracker.reset_stats();
        self.frame_draw_calls.set(0);

        // GPU fence sync: poll pending fences, cleanup old ones
        unsafe {
            self.gpu_fence_sync_mgr.update_fence_states(gl);
            self.gpu_fence_sync_mgr.cleanup_old_fences(gl);
        }

        // Power saving: periodic update (every 5s)
        if self.power_saving_mgr.update() {
            let recs = self.power_saving_mgr.get_recommendations();
            self.adaptive_frame_rate
                .limiter_mut()
                .set_target_fps(recs.fps_limit);
        }

        // Shader hot-reload: check for modified shader files
        let reloaded_shaders = self.shader_hot_reload.poll();
        if !reloaded_shaders.is_empty() {
            log::info!(
                "[compositor] Shader hot-reload: {} shaders changed",
                reloaded_shaders.len()
            );
        }

        // =================================================================
        // 1. Frame timing
        // =================================================================
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_frame_time);
        let dt = elapsed.as_secs_f32();
        self.last_frame_time = now;
        let effect_dt = crate::backend::compositor_common::effects::continuing_effect_dt(
            self.effect_clock_active,
            dt,
        );

        // The first frame has no predecessor. Do not mix initialization
        // time into the rolling cadence or sample one arbitrary interval
        // every 60 frames. These are render starts, distinct from DRM flips.
        if self.frame_count != 0 && !elapsed.is_zero() {
            self.perf_metrics.record_frame(elapsed);
            self.fps = self.perf_metrics.recent_fps();
        }
        self.frame_count += 1;
        self.blur_budget
            .update(self.perf_metrics.work_percent(self.frame_clock.period));

        // =================================================================
        // 1b. Dirty region tracking: compare current scene vs previous frame
        // =================================================================
        // The slice comparison above includes stacking order. Content-only
        // commits need neither the geometry maps nor a fresh scene copy.
        if scene_changed {
            // Reuse persistent scratch buffers: current-frame id set + previous
            // geometry-by-id map. Avoids two per-frame HashSet allocations and
            // turns the move/resize lookup from O(N^2) linear scan into O(N).
            self.scratch_curr_ids.clear();
            self.scratch_curr_ids
                .extend(scene.iter().map(|&(id, _, _, _, _)| id));

            self.scratch_prev_geom.clear();
            for &(id, x, y, w, h) in &self.prev_scene {
                self.scratch_prev_geom.insert(id, (x, y, w, h));
            }

            // Windows that disappeared — mark their old rect dirty
            for &(id, x, y, w, h) in &self.prev_scene {
                if !self.scratch_curr_ids.contains(&id) {
                    self.dirty_region_tracker
                        .mark_dirty(dirty_region::DirtyRect::new(
                            x as f32, y as f32, w as f32, h as f32,
                        ));
                }
            }

            // Windows that appeared or moved/resized
            for &(id, x, y, w, h) in scene {
                match self.scratch_prev_geom.get(&id) {
                    None => {
                        // New window
                        self.dirty_region_tracker
                            .mark_dirty(dirty_region::DirtyRect::new(
                                x as f32, y as f32, w as f32, h as f32,
                            ));
                    }
                    Some(&(px, py, pw, ph)) => {
                        if x != px || y != py || w != pw || h != ph {
                            // Moved or resized — mark both old and new rects
                            self.dirty_region_tracker
                                .mark_dirty(dirty_region::DirtyRect::new(
                                    px as f32, py as f32, pw as f32, ph as f32,
                                ));
                            self.dirty_region_tracker
                                .mark_dirty(dirty_region::DirtyRect::new(
                                    x as f32, y as f32, w as f32, h as f32,
                                ));
                        }
                    }
                }
            }

            // Restacks without moves (an Above/Below request, a raise that
            // leaves focus alone) change which window wins every overlap
            // among the reordered windows. The geometry diff above sees
            // nothing, so damage the reordered span. Otherwise a partial
            // frame driven by an unrelated commit keeps the old z-order.
            if let Some((first, last)) = restacked_span(
                &self.prev_scene,
                scene,
                |id| self.scratch_prev_geom.contains_key(&id),
                |id| self.scratch_curr_ids.contains(&id),
            ) {
                for &(_, x, y, w, h) in scene
                    .iter()
                    .filter(|&&(id, ..)| self.scratch_prev_geom.contains_key(&id))
                    .skip(first)
                    .take(last - first + 1)
                {
                    self.dirty_region_tracker
                        .mark_dirty(dirty_region::DirtyRect::new(
                            x as f32, y as f32, w as f32, h as f32,
                        ));
                }
            }

            self.prev_scene.clear();
            self.prev_scene.extend_from_slice(scene);
        }

        // =================================================================
        // 1c. Internalized KMS external elements: damage both footprints
        // =================================================================
        // External elements move independently of the window scene (pointer
        // motion does not dirty any window). Their previous rectangles are
        // baked into the persistent output FBO, and the new ones land in the
        // linear FBO this frame, so a partial-damage box computed without
        // them would either strand the old element or skip the new one.
        // Marking them here also makes element-only motion count as damage.
        // An element whose pixels changed at the same rect (a new content
        // key: a bar's clock tick, another cursor shape) is marked the same
        // way. Unchanged elements stay out of the box: their redraw is
        // scissored to it instead.
        {
            let tracker = &mut self.dirty_region_tracker;
            for_each_changed_external_element_footprint(
                &self.external_elements_prev_rects,
                &self.external_elements_prev_keys,
                &self.external_elements,
                |[x, y, w, h]| {
                    tracker.mark_dirty(dirty_region::DirtyRect::new(
                        x as f32, y as f32, w as f32, h as f32,
                    ));
                },
            );
        }

        // Feed dirty regions to per-monitor renderer
        {
            // Borrow the tracker's deque directly instead of collecting into a
            // fresh Vec every frame. VecDeque exposes its (up to two) contiguous
            // slices; marking from each is equivalent to one combined call.
            let regions = self.dirty_region_tracker.regions();
            if regions.is_empty() {
                // No tracked dirty regions yet — mark all monitors dirty (full redraw)
                self.per_monitor_renderer.mark_all_dirty();
            } else {
                let (front, back) = regions.as_slices();
                self.per_monitor_renderer.mark_dirty_from_regions(front);
                if !back.is_empty() {
                    self.per_monitor_renderer.mark_dirty_from_regions(back);
                }
            }
            self.per_monitor_renderer.next_frame();
        }

        // =================================================================
        // 2. Animation ticks
        // =================================================================
        self.tick_fades(effect_dt);
        self.tick_genie();
        // Tick first so a restore that reaches progress zero can return to the
        // ordinary scene in this same frame. Filtering before the tick would
        // otherwise leave a one-frame hole between mesh retirement and the
        // live window draw.
        let filtered_scene;
        let scene = if self.genie_active.iter().any(|animation| {
            animation.direction == crate::backend::compositor_common::genie::GenieDirection::Restore
        }) {
            filtered_scene = scene
                .iter()
                .copied()
                .filter(|(window_id, ..)| {
                    !self.genie_active.iter().any(|animation| {
                        animation.window_id == *window_id
                            && animation.direction
                                == crate::backend::compositor_common::genie::GenieDirection::Restore
                    })
                })
                .collect::<Vec<_>>();
            filtered_scene.as_slice()
        } else {
            scene
        };
        self.tick_wobbly(effect_dt);
        self.tick_particles(effect_dt);
        self.tick_motion_trails();
        self.tick_snap_preview(effect_dt);
        self.tick_overview(effect_dt);
        self.tick_overview_prism(effect_dt);
        self.tick_peek(effect_dt);
        self.tilt_target_x = 0.0;
        self.tilt_target_y = 0.0;
        if self.window_tilt_enabled
            && let Some(focused_id) = focused
            && let Some(&(_, x, y, w, h)) = scene.iter().find(|&&(id, _, _, _, _)| id == focused_id)
        {
            let draw_w = w.max(1) as f32;
            let draw_h = h.max(1) as f32;
            let inside = self.mouse_x >= x as f32
                && self.mouse_x <= x as f32 + draw_w
                && self.mouse_y >= y as f32
                && self.mouse_y <= y as f32 + draw_h;
            if inside {
                let cx = x as f32 + draw_w * 0.5;
                let cy = y as f32 + draw_h * 0.5;
                let rel_x = ((self.mouse_x - cx) / (draw_w * 0.5)).clamp(-1.0, 1.0);
                let rel_y = ((self.mouse_y - cy) / (draw_h * 0.5)).clamp(-1.0, 1.0);
                self.tilt_target_x = (-rel_y * self.tilt_amount).clamp(-0.35, 0.35);
                self.tilt_target_y = (rel_x * self.tilt_amount).clamp(-0.35, 0.35);
            }
        }
        self.tick_tilt(effect_dt);
        self.tick_expose(effect_dt);
        self.effect_clock_active = self.has_active_animations();

        // Focus highlight: arm a one-shot pulse on the new focus.
        // Done before any_animating so the highlight keeps the loop ticking
        // until the duration expires, instead of stalling on the first frame.
        if self.focus_highlight_enabled && focused != self.prev_focused {
            if let Some(fw) = focused {
                self.focus_highlight_start = Some((fw, Instant::now()));
            }
        }
        let focus_highlight_active = self.focus_highlight_enabled
            && self
                .focus_highlight_start
                .map(|(_, start)| {
                    (start.elapsed().as_millis() as u64) < self.focus_highlight_duration_ms
                })
                .unwrap_or(false);

        // Direct scanout eligibility is diagnostics only; the actual zero-copy
        // decision lives in udev_kms.rs. Evaluate it after terminal animation
        // cleanup and one-shot activation so this frame's telemetry describes
        // exactly the visual state that is about to be drawn.
        self.update_direct_scanout_diagnostics(scene, focused);

        // Motion trail keeps the loop ticking until trails drain to empty,
        // even if the user has stopped moving the window.
        let motion_trail_active =
            self.motion_trail_enabled && self.windows.values().any(|w| !w.motion_trail.is_empty());

        // Determine if anything needs rendering
        let any_animating = self.has_active_animations()
            || (self.transition_active
                && self
                    .workspace_swipe
                    .as_ref()
                    .is_none_or(|swipe| swipe.is_settling()))
            || focus_highlight_active
            || motion_trail_active
            || attention_active
            || !self.genie_active.is_empty();

        // These operations need a frame even on an otherwise static desktop.
        // Keep the demand calculation next to the other compositor work so
        // KMS scheduling, screenshots, and recording all agree on liveness.
        let screenshot_pending =
            self.screenshot_requests.has_pending() || self.screenshot_readback.has_pending();
        // Not "recording is on" but "a recording frame is due": the encoder
        // consumes `recording_fps` frames a second, and compositing the whole
        // screen more often than that is work no one ever reads.
        let recording_frame_due = self.recording.frame_due();

        let force_render = any_animating
            || caret_due
            || postprocess_continuous
            || self.debug_hud_enabled
            || edge_glow_continuous
            || screenshot_pending
            || recording_frame_due;

        // Texture existence is stable after a window's first frame and must
        // not keep the render loop alive. Only content committed since the
        // previous frame is dirty here; geometry damage is tracked above.
        let has_dirty =
            !self.content_dirty_ids.is_empty() || !self.dirty_region_tracker.regions().is_empty();

        // Skip frame if nothing changed
        if !self.needs_render && !force_render && !has_dirty {
            return false;
        }

        // One ArcSwap load for the whole frame; helpers below borrow this guard.
        let frame_config = crate::config::CONFIG.load();
        let frame_status_bar_name = frame_config.status_bar_name();
        let frame_behavior = frame_config.behavior();

        // If animations are still running, keep the flag set so the next
        // tick_animations call re-invokes compositor_render_frame automatically.
        // Recording deliberately does not re-arm the flag: `next_wakeup` carries
        // its deadline to the event loop, which sleeps until the next capture
        // instead of re-rendering the screen at display rate in between.
        self.needs_render = any_animating
            || self.has_active_animations()
            || postprocess_continuous
            || edge_glow_continuous
            || self.screenshot_readback.has_pending();

        // Rate-limited diagnostic logging (once per second when scene is non-empty)
        static LAST_RF_LOG: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let rf_log_this = log::log_enabled!(log::Level::Debug) && !scene.is_empty() && {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let prev = LAST_RF_LOG.load(std::sync::atomic::Ordering::Relaxed);
            if now > prev {
                LAST_RF_LOG.store(now, std::sync::atomic::Ordering::Relaxed);
                true
            } else {
                false
            }
        };
        if rf_log_this {
            log::debug!(
                "[rf] windows={} scene={} force={force_render} dirty={has_dirty}",
                self.windows.len(),
                scene.len()
            );
            for &(win_id, x, y, w, h) in scene {
                if let Some(ws) = self.windows.get(&win_id) {
                    log::debug!(
                        "[rf] win={win_id:#x} tex={:?} fade={:.3} pos=({x},{y}) size={w}x{h} y_inv={}",
                        ws.gl_texture,
                        ws.fade_opacity,
                        ws.y_inverted
                    );
                } else {
                    log::debug!(
                        "[rf] win={win_id:#x} NOT in compositor.windows pos=({x},{y}) size={w}x{h}"
                    );
                }
            }
        }

        // =================================================================
        // 2b. Partial-damage decision
        // =================================================================
        // Only scissor on provably "calm" frames: no animation, no blur, no
        // effect overlays, no tilt. Everything excluded here either redraws the
        // whole screen continuously or samples regions outside any damage box.
        // Opacity rules also sample the backdrop, even without a frost
        // rule. Partial damage would scissor the lower-resolution passes.
        let blur_would_run = self.blur_enabled
            && scene.iter().any(|&(id, _, _, w, h)| {
                self.windows
                    .get(&id)
                    .is_some_and(|ws| self.window_backdrop_blur_strength(id, ws, w, h).is_some())
            });
        // Ordinary borders whenever they are enabled and at least one counted
        // client is on screen — a lone tiled window still gets all four sides.
        // A flip changes the ring of windows no damage box covers, so the
        // frame that flips is never a partial one.
        let ordinary_borders = {
            self.border_enabled
                && scene
                    .iter()
                    .filter(|&&(id, ..)| {
                        self.windows.get(&id).is_some_and(|ws| {
                            counts_for_smart_borders(
                                &ws.class_name,
                                frame_status_bar_name,
                                self.is_unmanaged_overlay(id),
                            )
                        })
                    })
                    .count()
                    > 0
        };
        let smart_borders_flipped = ordinary_borders != self.prev_ordinary_borders;
        self.prev_ordinary_borders = ordinary_borders;
        let tabs_visible = self.window_tabs_enabled && !self.window_groups.is_empty();
        // Ordinary damage and color delivery still classify the complete
        // tail. Presentation can exclude the measured tab and toast draws.
        let other_tail_visible = |compositor: &Self| {
            tail_domain::TailOverlayVisibility {
                tab_bar: false,
                toast: false,
                ..compositor.tail_overlay_visibility()
            }
            .any()
        };
        let frame_is_calm_outside_tabs_and_toasts = !smart_borders_flipped
            && !any_animating
            && !force_render
            && !self.peek_active
            && self.peek_opacity <= 0.0001
            // Snap preview is drawn after the scene scissor is released. A
            // stable visible preview must therefore keep the whole frame out
            // of partial repair, or unchanged pixels would be alpha-blended a
            // second time and the previous rectangle could survive a move.
            && snap_preview_allows_partial_damage(
                self.snap_preview.is_some(),
                self.snap_preview_opacity,
            )
            && !self.postprocess_active
            && !super::config::final_brightness_is_active(self.brightness)
            && self.overview_opacity <= 0.0001
            && self.expose_opacity <= 0.0001
            && self.expose_entries.is_empty()
            && !self.annotation_active
            && !self.screenshot_freeze.active()
            // Toasts, OSD, system UI, HUD, REC/MIC chips, ...: every tail
            // class redraws over its own retained pixels, so a settled card
            // would thicken with each partial frame.
            && !other_tail_visible(self)
            // Companion alpha must not be blended again over retained pixels.
            && self.companion_node.is_none()
            && self.tilt_x.abs() <= 0.001
            && self.tilt_y.abs() <= 0.001
            && !blur_would_run
            // The ordinary damage box is based on the policy rectangle.
            // A scale above 1 can paint beyond it, even without animation.
            && !scene.iter().any(|(id, ..)| self.windows.get(id).is_some_and(|win| win.scale > 1.0));
        let frame_is_calm =
            frame_is_calm_outside_tabs_and_toasts && !tabs_visible && self.toast_stack.is_empty();
        // A presentation receipt requires an unscissored draw. This alone
        // doesn't change the pixels of clients on the other heads.
        let stable_client_draw = self.partial_damage_enabled
            && !self.force_full_damage_next
            && frame_is_calm
            && !scene_changed
            && focused == self.prev_focused
            && self.dirty_region_tracker.regions().is_empty();
        let partial_plan = partial_damage_plan(
            self.partial_damage_enabled,
            self.force_full_damage_next || presentation_candidate.is_some(),
            frame_is_calm,
        );
        let partial_box = if partial_plan.allow_partial {
            self.compute_partial_damage_box(scene, focused)
        } else {
            None
        };
        // Consumed for this frame. The next frame may go partial again only
        // if this one drew nothing outside a damage box: a layer removed
        // after a non-calm frame leaves pixels that no box reports.
        self.force_full_damage_next = partial_plan.force_full_next;

        // =================================================================
        // 3. Setup projection matrix
        // =================================================================
        let projection = ortho(0.0, self.screen_w as f32, self.screen_h as f32, 0.0);

        // =================================================================
        // 4. Bind output FBO and clear
        // =================================================================
        unsafe {
            gl.BindFramebuffer(ffi::FRAMEBUFFER, self.output_fbo);
            gl.Viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
            self.enable_premultiplied_blend(gl);
        }

        // Restrict all output_fbo passes (clear, wallpaper, shadows, windows,
        // borders) to the damage box. Regions outside persist from prior frames.
        // GL scissor uses a bottom-left origin; our draw coords are top-left.
        let damage_scissor = partial_box.map(|b| {
            let bottom = (b.y + b.height) as i32;
            [
                b.x as i32,
                self.screen_h as i32 - bottom,
                b.width as i32,
                b.height as i32,
            ]
        });
        let scissor_active = if let Some(scissor) = damage_scissor {
            unsafe {
                gl.Enable(ffi::SCISSOR_TEST);
                gl.Scissor(scissor[0], scissor[1], scissor[2], scissor[3]);
            }
            true
        } else {
            false
        };

        // =================================================================
        // 5. Draw background (dark blue-grey) + wallpaper
        // =================================================================
        unsafe {
            gl.ClearColor(0.1, 0.15, 0.25, 1.0);
            gl.Clear(ffi::COLOR_BUFFER_BIT);
        }

        // Poll pending wallpaper loads and render wallpaper if set
        unsafe {
            self.poll_pending_wallpapers(gl);
        }
        // Row icons ride the same channel pattern: upload what the decode
        // workers delivered since the last frame.
        unsafe {
            self.poll_system_ui_row_icons(gl);
        }
        if self.wallpaper_texture.is_some() || !self.monitor_wallpapers.is_empty() {
            unsafe {
                self.render_wallpaper(gl, &projection, damage_scissor);
            }
        }

        self.draw_celestial_wallpaper(damage_scissor);

        // output_fbo is a global logical-pixel canvas, not a scaled output
        // target. Sample here, before clients and KMS external elements exist.
        {
            use std::hash::{Hash, Hasher};
            let mut key = std::collections::hash_map::DefaultHasher::new();
            (
                self.screen_w,
                self.screen_h,
                self.wallpaper_texture,
                self.wallpaper_mode as u8,
                self.wallpaper_img_w,
                self.wallpaper_img_h,
                self.old_wallpaper_texture,
            )
                .hash(&mut key);
            for m in &self.monitor_wallpapers {
                (
                    m.mon_x,
                    m.mon_y,
                    m.mon_w,
                    m.mon_h,
                    m.texture,
                    m.mode as u8,
                    m.img_w,
                    m.img_h,
                    m.previous.as_ref().map(|previous| previous.texture),
                )
                    .hash(&mut key);
            }
            let (celestial_key, live) = self.celestial.bar_metric_source();
            celestial_key.hash(&mut key);
            let wallpaper_dynamic = live
                || self.wallpaper_transition_start.is_some()
                || self
                    .monitor_wallpapers
                    .iter()
                    .any(|wallpaper| wallpaper.previous.is_some());
            let pack_safe = self.celestial.can_sample_wallpaper()
                && crate::backend::compositor_common::bar_wallpaper::sample_due(
                    key.finish(),
                    wallpaper_dynamic,
                )
                && unsafe {
                    [
                        ffi::PIXEL_PACK_BUFFER_BINDING,
                        ffi::PACK_ROW_LENGTH,
                        ffi::PACK_SKIP_PIXELS,
                        ffi::PACK_SKIP_ROWS,
                    ]
                    .iter()
                    .all(|&p| {
                        let mut value = 0;
                        gl.GetIntegerv(p, &mut value);
                        value == 0
                    })
                };
            crate::backend::compositor_common::bar_wallpaper::sample_frame(
                key.finish(),
                wallpaper_dynamic,
                (self.screen_w, self.screen_h),
                damage_scissor.map(|s| (s[0], s[1], s[2], s[3])),
                pack_safe,
                |x, y, width| unsafe {
                    let mut pixel = vec![0u8; width as usize * 4];
                    gl.ReadPixels(
                        x,
                        y,
                        width,
                        1,
                        ffi::RGBA,
                        ffi::UNSIGNED_BYTE,
                        pixel.as_mut_ptr().cast(),
                    );
                    (gl.GetError() == ffi::NO_ERROR).then_some(pixel)
                },
            );
        }

        // =================================================================
        // 6. Occlusion culling - find lowest fully-opaque window covering screen
        // =================================================================
        let mut first_visible = 0usize;
        {
            for i in (0..scene.len()).rev() {
                let (win_id, x, y, w, h) = scene[i];
                if self
                    .occlusion_candidate((win_id, x, y, w, h), focused)
                    .is_some_and(is_opaque_output_occluder)
                {
                    first_visible = i;
                    break;
                }
            }
        }

        let reflow_enabled = self.window_animation_enabled
            && crate::config::CONFIG.load().motion_enabled()
            && !self.transition_active
            && !self.overview_active
            && !self.expose_active;
        let (scene_for_draw, reflow_animating) = if reflow_enabled {
            let windows = &self.windows;
            let unmanaged = &self.unmanaged_windows;
            self.window_reflow
                .scene_for_draw(scene, std::time::Instant::now(), true, |win_id| {
                    is_auxiliary_window_id(win_id)
                        || unmanaged.contains(&win_id)
                        || windows.get(&win_id).is_none_or(|wt| {
                            wt.skips_frame_effects()
                                || wt.is_moving
                                || wt.wobbly.is_some()
                                || wt.is_genie_minimizing
                                || wt.is_genie_restoring
                                || wt.scale != 1.0
                        })
                })
        } else {
            self.window_reflow.clear();
            (std::borrow::Cow::Borrowed(scene), false)
        };
        if reflow_animating {
            self.needs_render = true;
            self.force_full_damage_next = true;
        }
        let visible_scene = &scene_for_draw[first_visible..];
        // As on X11, the skydome blends with the wallpaper. Keep the client
        // textures for the live faces, but don't draw a second copy through
        // the sky, shadows or blur. Only the visible part of a window counts:
        // a client's minimum size can push its right/bottom edge off screen.
        // Preserve clients with visible pixels on another output.
        let other_outputs;
        let visible_scene = if self.overview_active
            && !self.overview_entries.is_empty()
            && let Some(area) =
                overview_monitor_scissor(self.overview_monitor, self.screen_w, self.screen_h)
        {
            if area == [0, 0, self.screen_w as i32, self.screen_h as i32] {
                &[][..]
            } else {
                other_outputs = visible_scene
                    .iter()
                    .copied()
                    .filter(|&(_, x, y, w, h)| {
                        overview_monitor_scissor((x, y, w, h), self.screen_w, self.screen_h)
                            .is_some_and(|rect| intersect_scissors(area, rect) != Some(rect))
                    })
                    .collect::<Vec<_>>();
                other_outputs.as_slice()
            }
        } else {
            visible_scene
        };
        let terminal_clip = self.terminal_slide_clip.map(|(id, rect)| {
            let (x, y, w, h) = crate::backend::compositor_common::math::gl_scissor(
                rect,
                self.screen_w,
                self.screen_h,
            );
            (id, [x, y, w, h])
        });
        let clip_window = |win| {
            terminal_clip
                .filter(|(id, _)| *id == win)
                .map(|(_, rect)| WindowClip::enter(gl, rect, damage_scissor))
        };
        let glow_settings = WindowGlowSettings::from_behavior(frame_behavior);

        // =================================================================
        // 7. Draw shadows
        // =================================================================
        // Test the same blur consumers that will sample the shadow pass.
        // The cached desktop is useful only for consumers that can see it
        // directly. Recheck against the actual animated bounds at draw time.
        let mut has_frosted = false;
        let mut desktop_levels = None;
        if blur_would_run && !self.blur_fbos.is_empty() {
            for (index, &(id, x, y, w, h)) in visible_scene.iter().enumerate() {
                let Some(window) = self.windows.get(&id) else {
                    continue;
                };
                if self
                    .window_backdrop_blur_strength(id, window, w, h)
                    .is_none()
                {
                    continue;
                }
                has_frosted = true;
                let levels = self.window_blur_levels(
                    window,
                    (x, y, w, h),
                    focused == Some(id),
                    is_status_bar_class(&window.class_name, frame_status_bar_name),
                );
                let footprint =
                    dirty_region::DirtyRect::new(x as f32, y as f32, w as f32, h as f32)
                        .expand(blur_sampling_margin(levels) as f32);
                if !visible_scene[..index].iter().any(|&(_, x, y, w, h)| {
                    footprint.intersects(&dirty_region::DirtyRect::new(
                        x as f32, y as f32, w as f32, h as f32,
                    ))
                }) {
                    desktop_levels = Some(levels);
                    break;
                }
            }
        }

        self.frame_profiler.zone_start("shadows");
        if self.shadow_enabled && self.shadow_radius > 0.0 {
            unsafe {
                gl.UseProgram(self.shadow_program);
                self.set_projection_uniform(gl, self.shadow_uniforms.projection, &projection);
                gl.BindVertexArray(self.quad_vao);

                let spread = self.shadow_spread;
                let [ox, oy] = self.shadow_offset;
                let [sr, sg, sb, sa] = self.shadow_color;

                gl.Uniform1f(self.shadow_uniforms.spread, spread);

                for &(win_id, x, y, w, h) in visible_scene {
                    let _slide = clip_window(win_id);
                    let wt = match self.windows.get(&win_id) {
                        Some(wt) => wt,
                        None => continue,
                    };

                    // A hidden panel still has a full-size transparent surface.
                    // A rectangular shadow here would darken the entire edge.
                    if wt.skips_frame_effects() {
                        continue;
                    }

                    // Skip windows in shadow_exclude list
                    if !wt.class_name.is_empty()
                        && Self::class_matches_exclude(&wt.class_name, &self.shadow_exclude)
                    {
                        continue;
                    }

                    // Modulate shadow alpha by fade; unfocused windows can
                    // cast a weaker shadow so the focused one reads deeper.
                    let fade = wt.fade_opacity;
                    let focus_scale = if focused == Some(win_id) {
                        1.0
                    } else {
                        self.shadow_inactive_opacity
                    };
                    let sa_faded = sa * fade * focus_scale;
                    if sa_faded <= 0.0 {
                        continue;
                    }

                    gl.Uniform4f(self.shadow_uniforms.shadow_color, sr, sg, sb, sa_faded);

                    // Per-window corner radius
                    let win_radius = wt.corner_radius_override.unwrap_or(self.corner_radius);
                    gl.Uniform1f(self.shadow_uniforms.radius, win_radius);

                    // Shadow rect: the animated window rect (open/close zoom
                    // and slide — the same frame the window quad draws with)
                    // shifted by the offset and expanded by the spread, so the
                    // shadow travels with the window instead of staying at
                    // its rest position while the body slides or zooms.
                    let anim = self.window_animation_frame_for(wt);
                    let ([sx, sy, sw, sh], [size_w, size_h]) = shadow_quad(
                        (x, y, w, h),
                        anim,
                        [ox, oy],
                        spread,
                        self.shadow_bottom_extra,
                    );

                    self.set_rect_uniform(gl, self.shadow_uniforms.rect, sx, sy, sw, sh);
                    gl.Uniform2f(self.shadow_uniforms.size, size_w, size_h);

                    let caster = ShadowCaster {
                        opaque_buffer: wt.gl_texture.is_some() && !wt.has_alpha,
                        opacity: self.window_rule_opacity(wt, focused == Some(win_id)) * fade,
                        animation: anim,
                        transformed: wt.scale != 1.0
                            || wt.wobbly.is_some()
                            || wt.ripple_active
                            || wt.is_genie_minimizing
                            || wt.is_genie_restoring
                            || (focused == Some(win_id)
                                && (self.tilt_x != 0.0 || self.tilt_y != 0.0)),
                        backdrop_sampled: self.blur_enabled && has_frosted,
                        corner_radius: self.window_draw_radius(wt),
                        shadow_radius: win_radius,
                        spread,
                        offset: [ox, oy],
                        bottom_extra: self.shadow_bottom_extra,
                    };
                    let (first, count) = caster.vertices();
                    self.draw_arrays(gl, ffi::TRIANGLE_STRIP, first, count);
                }

                gl.BindVertexArray(0);
                gl.UseProgram(0);
            }
        }

        self.frame_profiler.zone_end();

        // =================================================================
        // 7b. Directional client-window glow underlay
        // =================================================================
        self.frame_profiler.zone_start("window_glow");
        if glow_settings.damage_margin() > 0 {
            unsafe {
                gl.UseProgram(self.border_program);
                self.set_projection_uniform(gl, self.border_uniforms.projection, &projection);
                // This pass is written into the encoded output FBO before the
                // optional scene-linear decode, matching wallpaper and shadows.
                gl.Uniform1i(self.border_uniforms.scene_linear, 0);
                gl.BindVertexArray(self.quad_vao);

                for &(win_id, x, y, w, h) in visible_scene {
                    let _slide = clip_window(win_id);
                    let Some(wt) = self.windows.get(&win_id) else {
                        continue;
                    };
                    if wt.gl_texture.is_none() {
                        continue;
                    }
                    let Some(style) = glow_settings.style_for_client(
                        WindowGlowTarget {
                            focused: focused == Some(win_id),
                            fullscreen: wt.is_fullscreen,
                            override_redirect: self.is_unmanaged_overlay(win_id),
                            shaped: wt.bounding_shape.is_some(),
                            class_name: &wt.class_name,
                            fade: wt.fade_opacity,
                        },
                        frame_status_bar_name,
                    ) else {
                        continue;
                    };

                    let radius = if !wt.class_name.is_empty()
                        && Self::class_matches_exclude(
                            &wt.class_name,
                            &self.rounded_corners_exclude,
                        ) {
                        0.0
                    } else {
                        wt.corner_radius_override
                            .or_else(|| self.lookup_corner_radius_rule(&wt.class_name))
                            .unwrap_or(self.corner_radius)
                    };
                    let anim = self.window_animation_frame_for(wt);
                    let (draw_x, draw_y, draw_w, draw_h) =
                        anim.draw_rect(x as f32, y as f32, w as f32, h as f32);
                    if draw_w <= 0.0 || draw_h <= 0.0 {
                        continue;
                    }

                    gl.Uniform4f(
                        self.border_uniforms.border_color,
                        style.color[0],
                        style.color[1],
                        style.color[2],
                        style.color[3],
                    );
                    gl.Uniform1f(self.border_uniforms.border_width, -style.radius);
                    gl.Uniform1f(self.border_uniforms.radius, radius.max(0.0));
                    gl.Uniform1f(self.border_uniforms.radius_top, radius.max(0.0));
                    // In glow mode u_size is the unexpanded client rectangle.
                    gl.Uniform2f(self.border_uniforms.size, draw_w, draw_h);
                    self.set_rect_uniform(
                        gl,
                        self.border_uniforms.rect,
                        draw_x - style.radius,
                        draw_y - style.radius,
                        draw_w + 2.0 * style.radius,
                        draw_h + 2.0 * style.radius,
                    );
                    self.draw_arrays(gl, ffi::TRIANGLE_STRIP, CLIENT_RING.0, CLIENT_RING.1);
                }

                // Avoid leaking the negative glow-mode sentinel into later
                // border-program users that do not otherwise need an outline.
                gl.Uniform1f(self.border_uniforms.border_width, 0.0);
                gl.BindVertexArray(0);
                gl.UseProgram(0);
            }
        }
        self.frame_profiler.zone_end();

        // =================================================================
        // 8. Blur pass (for frosted/translucent windows)
        // =================================================================
        self.frame_profiler.zone_start("blur");
        let blur_result_tex = if let Some(levels) = desktop_levels {
            self.temporal_blur_total_count += 1;

            const FNV_PRIME: u64 = 0x100000001b3;
            let glow_hash = {
                let mut hash = 0xcbf29ce484222325u64;
                let mut any_visible = false;
                for &(win_id, _, _, _, _) in visible_scene {
                    let Some(wt) = self.windows.get(&win_id) else {
                        continue;
                    };
                    if wt.gl_texture.is_none() {
                        continue;
                    }
                    let Some(style) = glow_settings.style_for_client(
                        WindowGlowTarget {
                            focused: focused == Some(win_id),
                            fullscreen: wt.is_fullscreen,
                            override_redirect: self.is_unmanaged_overlay(win_id),
                            shaped: wt.bounding_shape.is_some(),
                            class_name: &wt.class_name,
                            fade: wt.fade_opacity,
                        },
                        frame_status_bar_name,
                    ) else {
                        continue;
                    };
                    any_visible = true;
                    hash ^= win_id;
                    hash = hash.wrapping_mul(FNV_PRIME);
                    for word in style.hash_words() {
                        hash ^= word;
                        hash = hash.wrapping_mul(FNV_PRIME);
                    }
                }
                if any_visible { hash } else { 0 }
            };
            // The chosen depth can change on focus, a mode change, config
            // reload or a change in work pressure without moving any window.
            let current_hash = [
                glow_hash,
                levels as u64,
                u64::from(self.blur_strength),
                u64::from(self.frosted_glass_strength),
                u64::from(self.status_bar_frosted()),
            ]
            .into_iter()
            .fold(self.compute_window_positions_hash(), |hash, word| {
                (hash ^ word).wrapping_mul(FNV_PRIME)
            });
            let can_reuse = self.temporal_blur_enabled
                && !celestial_changed
                && self.terminal_slide_clip.is_none()
                && current_hash == self.prev_window_positions_hash
                && self.prev_blur_fbo.is_some()
                // Position hash alone misses in-place texture updates (video,
                // animated wallpaper under a frosted bar). Content damage must
                // force a fresh blur or the frost freezes / ghosts.
                && self.content_dirty_ids.is_empty();

            let tex = if can_reuse {
                self.temporal_blur_reuse_count += 1;
                self.prev_blur_fbo.unwrap().1
            } else {
                // Capture current scene to scene_fbo
                self.blit_fbo(
                    gl,
                    self.output_fbo,
                    self.scene_fbo,
                    self.screen_w,
                    self.screen_h,
                );

                // Clients at the same depth can share this desktop sample.
                // A different head or an overlapping client can still request
                // a fresh result from the window stack below.
                self.run_blur_passes_levels(gl, self.scene_texture, None, levels);

                // Record blur operation for cache warmup statistics
                self.cache_warmup_mgr
                    .record_blur_operation(self.screen_w, self.screen_h);

                let result = self.blur_fbos[0].texture;

                // Temporal mix: blend a motion-scaled amount of the previous
                // blur into the fresh result to reduce frame-to-frame shimmer.
                // On large motion the ratio decays to ~0 (pure current) to avoid
                // ghosting. The displayed result is fed back as the new history
                // (exponential moving average).
                let display_tex = if self.temporal_blur_enabled {
                    // In-place content damage is the motion the displacement
                    // sum cannot see — a video wallpaper, a player under the
                    // bar — and it is what a frosted bar ghosts on.
                    let content_dirty = celestial_changed || !self.content_dirty_ids.is_empty();
                    let ratio = self.temporal_mix_ratio_for_motion(visible_scene, content_dirty);
                    let mixed = match self.prev_blur_fbo {
                        Some((_, prev_tex)) if ratio > 0.001 => unsafe {
                            self.run_temporal_mix(gl, result, prev_tex, ratio)
                        },
                        _ => result,
                    };
                    unsafe {
                        self.copy_blur_to_prev_fbo(gl, mixed);
                    }
                    mixed
                } else {
                    result
                };

                self.prev_window_positions_hash = current_hash;
                display_tex
            };

            Some(tex)
        } else {
            None
        };

        // Seed chrome glass from the client blur result. The window blur pass
        // already filtered the encoded desktop; toast/OSD/system UI in that
        // domain can reuse it and skip a second full-screen Kawase. Linear
        // overlays (tab bar when `tail_draws_linear`) still recapture via
        // `ensure_glass_backdrop` when the domain flag mismatches — and taking
        // an owned copy here is what keeps the seed intact when they do. The
        // status bar draws mid window pass, where a recapture would read a
        // half-drawn target, so on a linear frame it samples this encoded
        // seed and the glass program decodes it (`u_backdrop_encoded`, see
        // `status_bar_glass_backdrop_usable`).
        let desktop_blur = blur_result_tex.and_then(|tex| {
            self.glass_backdrop = self.store_glass_backdrop(gl, tex, false);
            // Both the blur passes and the owned copy change the draw FBO.
            // Restore it *after* the blit so neither windows nor the glass
            // shader draw into the half-size texture they are sampling.
            unsafe {
                gl.BindFramebuffer(ffi::FRAMEBUFFER, self.output_fbo);
                gl.Viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
            }
            self.glass_backdrop_linear = false;
            self.glass_backdrop
        });

        self.frame_profiler.zone_end();

        // Motion trail: sample per-window position into a ring buffer.
        // Pre-pass before the immutable draw loop so we can take &mut on the
        // window state. Unlike X11 there is no per-delta move hook here, so the
        // scene position of the previous frame is what gets recorded; the
        // shared ring buffer applies the same distance spacing either way.
        if self.motion_trail_enabled && self.motion_trail_frames > 0 {
            let frames = self.motion_trail_frames;
            let opacity = self.motion_trail_opacity;
            for &(win_id, x, y, w, h) in visible_scene {
                if let Some(wt) = self.windows.get_mut(&win_id) {
                    if wt.is_moving {
                        let params = MotionTrailParams::new(frames, opacity, w as f32, h as f32);
                        wt.motion_trail.record_position(x as f32, y as f32, &params);
                    } else {
                        wt.motion_trail.sync_position(x as f32, y as f32);
                    }
                }
            }
        }

        // Border rings draw per window inside the scene pass below.
        let any_pip = visible_scene
            .iter()
            .any(|&(id, ..)| self.windows.get(&id).is_some_and(|ws| ws.is_pip));
        let draw_rings = ordinary_borders || attention_active || any_pip;
        // An actual quad records evidence only if the complete render pass
        // later leaves the sampled region visible.
        let presentation_route = presentation_gl_clean
            && self.terminal_slide_clip.is_none()
            && !self.screenshot_freeze.active()
            && presentation_candidate
                .is_some_and(|c| c.covers_scene(scene, (self.screen_w, self.screen_h)))
            && damage_scissor.is_none()
            && frame_is_calm_outside_tabs_and_toasts
            && self.external_elements.is_empty()
            && self.desktop_visual.is_none()
            && !self.eva_overlay.visible()
            && self.dock_preview.is_none()
            && self.dock_group.is_none()
            && self.minimized_windows.is_empty()
            && !self.transition_active
            && self.workspace_swipe.is_none()
            && !self.postprocess_active
            && self.wallpaper_transition_start.is_none()
            && !other_tail_visible(self);

        // =================================================================
        // 9. Draw windows (back-to-front)
        // =================================================================
        // When scene-linear compositing is active, decode the currently
        // encoded output_fbo (wallpaper + shadows + blur) into linear_fbo,
        // then route the window-draw pass there. The frame boundary either
        // runs the output encode shader or leaves the scene linear for a CRTC
        // OETF; linear-aware overlays bind the resulting domain explicitly.
        let scene_linear_active = self.linear_fbo != 0;
        if scene_linear_active {
            // Wallpaper, shadows and the other pre-window producers are legacy
            // sRGB. A negative discriminant deliberately selects the decoder's
            // sRGB fallback while preserving any active damage scissor.
            self.dispatch_scene_linear_decode_pass(gl, &projection, -1, 1.0, None);
            if visible_scene.is_empty() && self.celestial.configured() {
                unsafe {
                    gl.BindFramebuffer(ffi::FRAMEBUFFER, self.linear_fbo);
                    gl.Viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
                }
                self.draw_celestial_wallpaper_linear(damage_scissor);
            }
        }
        self.frame_profiler.zone_start("windows");
        self.composited_window_bounds.clear();
        let ui_palette = crate::backend::compositor_common::ui_theme::palette();
        let status_bar_name = frame_status_bar_name;
        unsafe {
            gl.UseProgram(self.program);
            if scene_linear_active {
                gl.BindFramebuffer(ffi::FRAMEBUFFER, self.linear_fbo);
                gl.Viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
            }
            self.set_projection_uniform(gl, self.win_uniforms.projection, &projection);
            gl.Uniform1i(self.win_uniforms.texture, 0);
            gl.Uniform4f(self.win_uniforms.uv_rect, 0.0, 0.0, 1.0, 1.0);
            gl.Uniform1f(self.win_uniforms.ripple_amplitude, 0.0);
            // Default off — only the per-window standard draw path conditionally
            // enables color management. Ancillary draws (blur/ghost) share this
            // program and must not inherit a stale transform.
            gl.Uniform1i(self.win_uniforms.color_managed, 0);
            gl.Uniform1i(
                self.win_uniforms.scene_linear,
                if scene_linear_active { 1 } else { 0 },
            );
            gl.BindVertexArray(self.quad_vao);

            for &(win_id, x, y, w, h) in visible_scene {
                let slide = clip_window(win_id);
                let wt = match self.windows.get(&win_id) {
                    Some(wt) => wt,
                    None => continue,
                };

                let texture = match wt.gl_texture {
                    Some(tex) => tex,
                    None => continue,
                };
                let mut sampled = None;

                let is_focused = focused == Some(win_id);
                let fade = wt.fade_opacity;
                if fade <= 0.0 {
                    continue;
                }

                // --- Compute effective opacity (per-window rules override) ---
                let rule_opacity = self.window_rule_opacity(wt, is_focused);
                let has_explicit_transparency = rule_opacity < 1.0;
                let is_status_bar = is_status_bar_class(&wt.class_name, status_bar_name);
                let overlay = is_status_bar || self.is_unmanaged_overlay(win_id);
                // During an interactive resize, intermediate buffers may be
                // incomplete. Never fill the holes of a shaped client or menu.
                let use_texture_alpha = use_client_alpha(
                    wt.has_alpha,
                    self.detect_client_opacity && (!wt.is_moving || has_explicit_transparency),
                    wt.bounding_shape.is_some() || overlay,
                );

                let dim = if is_focused || overlay {
                    1.0
                } else {
                    self.inactive_dim
                };
                let desat = if is_focused || overlay {
                    0.0
                } else {
                    self.inactive_desaturate
                };
                let layer_opacity = (rule_opacity * fade).clamp(0.0, 1.0);
                let opacity = if use_texture_alpha {
                    -layer_opacity
                } else {
                    layer_opacity
                };

                // --- Compute corner radius (per-window rules override) ---
                let radius = self.window_draw_radius(wt);

                // --- Compute scale from animation ---
                let anim = self.window_animation_frame_for(wt);
                let (draw_x, draw_y, draw_w, draw_h) =
                    anim.draw_rect(x as f32, y as f32, w as f32, h as f32);

                // Only a standard unchanged quad has exact draw bounds. An
                // unbounded later draw invalidates an earlier candidate even
                // if their nominal scene rectangles do not intersect.
                let unchanged_quad = presentation_route
                    && wt.bounding_shape.is_none()
                    && !wt.is_moving
                    && !wt.is_frosted
                    && !wt.fading_out
                    && !wt.ripple_active
                    && wt.wobbly.is_none()
                    && wt.motion_trail.is_empty()
                    && !wt.is_genie_minimizing
                    && !wt.is_genie_restoring
                    && anim.scale == 1.0
                    && wt.scale == 1.0
                    && anim.dy == 0.0
                    && x >= 0
                    && y >= 0
                    && w > 0
                    && h > 0
                    && u64::from(x as u32) + u64::from(w) <= u64::from(self.screen_w)
                    && u64::from(y as u32) + u64::from(h) <= u64::from(self.screen_h)
                    && (draw_x, draw_y, draw_w, draw_h) == (x as f32, y as f32, w as f32, h as f32);

                // --- UV rect: use content_uv (accounts for CSD geometry offset) ---
                let [uv_x, uv_y, uv_w, uv_h] = oriented_content_uv(wt.content_uv, wt.y_inverted);

                // --- Draw frost behind translucent / frosted windows ---
                // The status bar is always-on chrome: under a glass theme it
                // gets the solid-glass sheet (thickness, Fresnel rim, specular)
                // instead of a flat blurred quad. The bar pixmap still carries
                // its own veil by design — that is what holds the bar's text at
                // contrast over an arbitrary wallpaper — so the sheet only
                // contributes a hue here, at
                // `ui_theme::STATUS_BAR_GLASS_TINT_ALPHA`. The sheet needs a
                // backdrop it can bring into the bound target's domain;
                // without one the bar keeps the flat quad.
                if has_frosted
                    && let Some(frosted_strength) =
                        self.window_backdrop_blur_strength(win_id, wt, w, h)
                    && let Some((bx, by, bw, bh)) = blur_draw_rect(
                        (draw_x, draw_y, draw_w, draw_h),
                        self.blur_use_frame_extents,
                        wt.has_alpha,
                        wt.frame_extents,
                    )
                {
                    let parent = slide.as_ref().map(|clip| clip.applied).or(damage_scissor);
                    let levels =
                        self.window_blur_levels(wt, (x, y, w, h), is_focused, is_status_bar);
                    let sheet = if wt.bounding_shape.is_none() {
                        ui_palette.window_glass(
                            &wt.class_name,
                            wt.has_alpha,
                            is_status_bar,
                            radius,
                            (bw, bh),
                        )
                    } else {
                        None
                    };
                    // Include the furthest refracted edge tap as well as
                    // the filter kernel. The same bounds govern both reuse
                    // of the desktop and partial evaluation of a live stack.
                    let refraction = sheet.map_or(0., |s| s.params.refraction.abs() + 1.);
                    let footprint = dirty_region::DirtyRect::new(bx, by, bw, bh)
                        .expand(blur_sampling_margin(levels) as f32 + refraction);
                    let cached = desktop_blur.filter(|_| {
                        desktop_levels == Some(levels)
                            && !self.composited_window_bounds.values().any(|r| {
                                footprint.intersects(&dirty_region::DirtyRect::new(
                                    r.x, r.y, r.width, r.height,
                                ))
                            })
                    });
                    let (blur_tex, backdrop_linear, glass) = if let Some(tex) = cached {
                        (tex, self.glass_backdrop_linear, ChromeBackdrop::CachedGlass)
                    } else {
                        let tex = self.blur_window_stack(gl, footprint, levels, parent);
                        (tex, scene_linear_active, ChromeBackdrop::WindowStack(tex))
                    };
                    if status_bar_glass_backdrop_usable(
                        blur_tex != 0,
                        backdrop_linear,
                        scene_linear_active,
                    ) && let Some(sheet) = sheet
                    {
                        self.glass_fill_rounded(
                            gl,
                            &projection,
                            bx,
                            by,
                            bw,
                            bh,
                            sheet.radius,
                            sheet.radius,
                            sheet.tint,
                            fade,
                            &sheet.params,
                            scene_linear_active,
                            glass,
                            sheet.bar_frost,
                        );
                        // glass_fill_rounded binds its own program; restore the
                        // window path before the bar texture / trail draws.
                        gl.UseProgram(self.program);
                        self.set_projection_uniform(gl, self.win_uniforms.projection, &projection);
                        gl.Uniform1i(self.win_uniforms.texture, 0);
                        gl.Uniform1i(self.win_uniforms.color_managed, 0);
                        gl.Uniform1i(
                            self.win_uniforms.scene_linear,
                            if scene_linear_active { 1 } else { 0 },
                        );
                        gl.BindVertexArray(self.quad_vao);
                        gl.Uniform4f(self.win_uniforms.uv_rect, uv_x, uv_y, uv_w, uv_h);
                    } else {
                        gl.ActiveTexture(ffi::TEXTURE0);
                        gl.BindTexture(ffi::TEXTURE_2D, blur_tex);
                        // The lower stack may already be in linear light.
                        // Decode only an encoded desktop on a linear target.
                        gl.Uniform1i(
                            self.win_uniforms.scene_linear,
                            i32::from(scene_linear_active && !backdrop_linear),
                        );

                        let uv_sx = bx / self.screen_w as f32;
                        let uv_sy = by / self.screen_h as f32;
                        let uv_sw = bw / self.screen_w as f32;
                        let uv_sh = bh / self.screen_h as f32;

                        let blur_opacity = fade * frosted_strength.max(0.1);

                        gl.Uniform4f(self.win_uniforms.uv_rect, uv_sx, uv_sy, uv_sw, uv_sh);
                        gl.Uniform1f(self.win_uniforms.opacity, blur_opacity);
                        gl.Uniform1f(self.win_uniforms.dim, 1.0);
                        gl.Uniform1f(self.win_uniforms.desat, 0.0);
                        gl.Uniform1f(self.win_uniforms.radius, radius);
                        gl.Uniform2f(self.win_uniforms.size, bw, bh);
                        self.set_rect_uniform(gl, self.win_uniforms.rect, bx, by, bw, bh);
                        if let Some(shape) = &wt.bounding_shape {
                            for rect in shape.projected_rects(
                                (draw_x, draw_y, draw_w, draw_h),
                                (wt.width, wt.height),
                            ) {
                                let clip = crate::backend::compositor_common::math::gl_scissor(
                                    rect,
                                    self.screen_w,
                                    self.screen_h,
                                );
                                let region = WindowClip::enter(gl, clip.into(), parent);
                                if region.applied[2] > 0 && region.applied[3] > 0 {
                                    self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                                }
                            }
                        } else {
                            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                        }

                        gl.Uniform1i(
                            self.win_uniforms.scene_linear,
                            i32::from(scene_linear_active),
                        );
                        gl.Uniform4f(self.win_uniforms.uv_rect, uv_x, uv_y, uv_w, uv_h);
                    }
                }

                // --- Motion trail ghost copies (Phase 3.1, mirrors X11) ---
                // Draw historical positions with decreasing opacity *before* the
                // main texture so the live window paints on top of its trail.
                if self.motion_trail_enabled && !wt.motion_trail.is_empty() {
                    let trail_params = MotionTrailParams::new(
                        self.motion_trail_frames,
                        self.motion_trail_opacity,
                        draw_w,
                        draw_h,
                    );
                    gl.Uniform4f(self.win_uniforms.uv_rect, uv_x, uv_y, uv_w, uv_h);
                    gl.ActiveTexture(ffi::TEXTURE0);
                    gl.BindTexture(ffi::TEXTURE_2D, texture);
                    gl.Uniform1f(self.win_uniforms.radius, radius);
                    gl.Uniform1f(self.win_uniforms.dim, 0.7);
                    gl.Uniform1f(self.win_uniforms.desat, 0.0);
                    self.upload_window_color_transform(gl, wt.color_transform, scene_linear_active);
                    for ghost in wt.motion_trail.ghosts(
                        std::time::Instant::now(),
                        &trail_params,
                        draw_w,
                        draw_h,
                    ) {
                        let ghost_layer = (ghost.opacity * layer_opacity).clamp(0.0, 1.0);
                        gl.Uniform1f(
                            self.win_uniforms.opacity,
                            if use_texture_alpha {
                                -ghost_layer
                            } else {
                                ghost_layer
                            },
                        );
                        gl.Uniform2f(self.win_uniforms.size, ghost.width, ghost.height);
                        self.set_rect_uniform(
                            gl,
                            self.win_uniforms.rect,
                            ghost.x,
                            ghost.y,
                            ghost.width,
                            ghost.height,
                        );
                        self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                    }
                    self.reset_window_color_transform(gl);
                    // Restore main-pass uniforms; opacity/dim are written below
                    // anyway, but keep the texture bound for the standard draw.
                }

                // --- Choose shader: wobbly, tilt, or standard ---
                if wt.wobbly.is_some() && !wt.ripple_active && wt.color_transform.is_none() {
                    // Wobbly windows: switch to wobbly program
                    let wobbly = wt.wobbly.as_ref().unwrap();
                    gl.UseProgram(self.wobbly_program);
                    self.set_projection_uniform(gl, self.wobbly_uniforms.projection, &projection);
                    self.set_rect_uniform(
                        gl,
                        self.wobbly_uniforms.rect,
                        draw_x,
                        draw_y,
                        draw_w,
                        draw_h,
                    );
                    gl.Uniform1i(self.wobbly_uniforms.texture, 0);
                    gl.Uniform1f(self.wobbly_uniforms.opacity, opacity);
                    gl.Uniform1f(self.wobbly_uniforms.radius, radius);
                    gl.Uniform2f(self.wobbly_uniforms.size, draw_w, draw_h);
                    gl.Uniform1f(self.wobbly_uniforms.dim, dim);
                    gl.Uniform4f(self.wobbly_uniforms.uv_rect, uv_x, uv_y, uv_w, uv_h);
                    gl.Uniform1i(self.wobbly_uniforms.color_managed, 0);
                    gl.Uniform1i(
                        self.wobbly_uniforms.scene_linear,
                        if scene_linear_active { 1 } else { 0 },
                    );

                    // Upload grid offsets as flat vec2 array, reusing a
                    // persistent scratch buffer instead of allocating per frame.
                    let flat = &mut self.scratch_wobbly_flat;
                    flat.clear();
                    flat.reserve(wobbly.offsets.len() * 2);
                    for o in &wobbly.offsets {
                        flat.push(o[0]);
                        flat.push(o[1]);
                    }
                    gl.Uniform2fv(
                        self.wobbly_uniforms.grid_offsets,
                        flat.len() as i32 / 2,
                        flat.as_ptr(),
                    );
                    let grid_n = wobbly.grid_n as i32;
                    gl.Uniform1i(self.wobbly_uniforms.grid_n, grid_n);

                    gl.ActiveTexture(ffi::TEXTURE0);
                    self.bind_window_texture(gl, texture);
                    // Grid: (grid_n-1)^2 quads, 6 verts each
                    let quads = grid_n - 1;
                    self.draw_arrays(gl, ffi::TRIANGLES, 0, quads * quads * 6);

                    // Restore standard program
                    gl.UseProgram(self.program);
                    self.set_projection_uniform(gl, self.win_uniforms.projection, &projection);
                    gl.Uniform1i(self.win_uniforms.texture, 0);
                    gl.Uniform4f(self.win_uniforms.uv_rect, 0.0, 0.0, 1.0, 1.0);
                    gl.Uniform1f(self.win_uniforms.ripple_amplitude, 0.0);
                } else if is_focused
                    && !wt.ripple_active
                    && wt.color_transform.is_none()
                    && (self.tilt_x.abs() > 0.001 || self.tilt_y.abs() > 0.001)
                {
                    // Tilt: switch to tilt program for focused window
                    gl.UseProgram(self.tilt_program);
                    self.set_projection_uniform(gl, self.tilt_uniforms.projection, &projection);
                    self.set_rect_uniform(
                        gl,
                        self.tilt_uniforms.rect,
                        draw_x,
                        draw_y,
                        draw_w,
                        draw_h,
                    );
                    gl.Uniform1i(self.tilt_uniforms.texture, 0);
                    gl.Uniform1f(self.tilt_uniforms.opacity, opacity);
                    gl.Uniform1f(self.tilt_uniforms.radius, radius);
                    gl.Uniform2f(self.tilt_uniforms.size, draw_w, draw_h);
                    gl.Uniform1f(self.tilt_uniforms.dim, dim);
                    gl.Uniform4f(self.tilt_uniforms.uv_rect, uv_x, uv_y, uv_w, uv_h);
                    gl.Uniform2f(self.tilt_uniforms.tilt, self.tilt_x, self.tilt_y);
                    gl.Uniform1f(self.tilt_uniforms.perspective, self.tilt_perspective);
                    let grid = self.tilt_grid.clamp(1, 64) as i32;
                    gl.Uniform1i(self.tilt_uniforms.grid_size, grid);
                    gl.Uniform2f(self.tilt_uniforms.light_dir, 0.0, -1.0);
                    gl.Uniform1i(
                        self.tilt_uniforms.scene_linear,
                        if scene_linear_active { 1 } else { 0 },
                    );

                    gl.ActiveTexture(ffi::TEXTURE0);
                    self.bind_window_texture(gl, texture);
                    // Grid: grid^2 quads, 6 verts each
                    self.draw_arrays(gl, ffi::TRIANGLES, 0, grid * grid * 6);

                    // Restore standard program
                    gl.UseProgram(self.program);
                    self.set_projection_uniform(gl, self.win_uniforms.projection, &projection);
                    gl.Uniform1i(self.win_uniforms.texture, 0);
                    gl.Uniform4f(self.win_uniforms.uv_rect, 0.0, 0.0, 1.0, 1.0);
                    gl.Uniform1f(self.win_uniforms.ripple_amplitude, 0.0);
                } else {
                    // Standard window draw
                    gl.Uniform1f(self.win_uniforms.opacity, opacity);
                    gl.Uniform1f(self.win_uniforms.dim, dim);
                    gl.Uniform1f(self.win_uniforms.desat, desat);
                    gl.Uniform1f(self.win_uniforms.radius, radius);
                    gl.Uniform2f(self.win_uniforms.size, draw_w, draw_h);
                    self.set_rect_uniform(
                        gl,
                        self.win_uniforms.rect,
                        draw_x,
                        draw_y,
                        draw_w,
                        draw_h,
                    );
                    gl.Uniform4f(self.win_uniforms.uv_rect, uv_x, uv_y, uv_w, uv_h);

                    // Ripple animation
                    if wt.ripple_active {
                        gl.Uniform1f(self.win_uniforms.ripple_progress, wt.ripple_progress);
                        gl.Uniform1f(self.win_uniforms.ripple_amplitude, self.ripple_amplitude);
                    }

                    // wp-color-management transform for this surface, if any.
                    // Normalize runtime uploads to the same column-major/FALSE
                    // layout used by uniform capture and restore.
                    if let Some(t) = wt.color_transform.as_ref() {
                        let matrix = t.matrix_column_major();
                        gl.Uniform1i(self.win_uniforms.color_managed, 1);
                        gl.UniformMatrix3fv(
                            self.win_uniforms.color_matrix,
                            1,
                            ffi::FALSE,
                            matrix.as_ptr(),
                        );
                        gl.Uniform1i(self.win_uniforms.decode_tf, t.inverse_eotf.shader_id());
                        gl.Uniform1f(
                            self.win_uniforms.decode_gamma,
                            t.inverse_eotf.gamma_for_shader(),
                        );
                        gl.Uniform1i(self.win_uniforms.encode_tf, t.forward_eotf.shader_id());
                        gl.Uniform1f(
                            self.win_uniforms.encode_gamma,
                            t.forward_eotf.gamma_for_shader(),
                        );
                    }

                    gl.ActiveTexture(ffi::TEXTURE0);
                    self.bind_window_texture(gl, texture);
                    self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                    // A fully redrawn background and standard opaque-source
                    // quad capture the exact commit even with stable inactive
                    // dimming, desaturation and layer opacity.
                    if presentation_route
                        && let Some(candidate) = presentation_candidate
                        && candidate.window == win_id
                        && candidate.texture == texture
                        && candidate.rect == (x, y, w, h)
                        && (wt.width, wt.height) == candidate.texture_size
                        && unchanged_quad
                        && !wt.has_alpha
                        && wt.color_transform.is_none()
                        && wt.content_uv == candidate.content_uv
                        && fade == 1.0
                        // Keep an ordinary visible contribution through the
                        // final output's quantization, including the default
                        // inactive window. Near-transparent or black layers
                        // cannot certify a presentation.
                        && (0.5..=1.0).contains(&opacity)
                        && (0.5..=1.0).contains(&dim)
                        && (0.0..=1.0).contains(&desat)
                    {
                        sampled = Some((candidate, radius));
                    }

                    // Reset to default off so the next iteration's blur/ghost
                    // draws don't inherit this window's transform.
                    if wt.color_transform.is_some() {
                        gl.Uniform1i(self.win_uniforms.color_managed, 0);
                    }

                    // Reset ripple
                    if wt.ripple_active {
                        gl.Uniform1f(self.win_uniforms.ripple_amplitude, 0.0);
                    }
                }

                if layer_opacity > 0.0 {
                    self.composited_window_bounds.insert(
                        win_id,
                        crate::backend::api::CompositorRect::new(draw_x, draw_y, draw_w, draw_h),
                    );
                }

                let ring_extent = if draw_rings {
                    self.draw_window_ring(
                        gl,
                        &projection,
                        (win_id, x, y, w, h),
                        focused,
                        ordinary_borders,
                        focus_highlight_active,
                        scene_linear_active,
                        &status_bar_name,
                    )
                } else {
                    None
                };
                if let Some((candidate, interior)) = presentation_drawn {
                    if !unchanged_quad {
                        presentation_drawn = None;
                    } else if !super::fbo_provenance::standard_quad_leaves_rect_visible(
                        interior,
                        (x, y, w, h),
                        ring_extent,
                    ) {
                        // Menus and input-method candidates have independent
                        // quads. Only certify a strip completely outside their
                        // draw bounds, including a guard pixel at both edges.
                        presentation_drawn =
                            if is_auxiliary_window_id(win_id) && ring_extent.is_none() {
                                let mut covered = super::fbo_provenance::OccludedRows::default();
                                covered.include(draw_y, draw_h);
                                covered.remaining(interior).map(|rect| (candidate, rect))
                            } else {
                                None
                            };
                    }
                }
                if let Some((candidate, radius)) = sampled {
                    presentation_drawn = candidate
                        .visible_interior(radius, ring_extent)
                        .map(|rect| (candidate, rect));
                }
            }

            // The per-window dim/desat writes above must not outlive the
            // scene: every later pass that reuses this program (expose, peek,
            // tags-grid live cells) draws its windows at full saturation, and
            // whichever window happened to be front-most must not decide it.
            gl.Uniform1f(self.win_uniforms.dim, 1.0);
            gl.Uniform1f(self.win_uniforms.desat, 0.0);
            gl.BindVertexArray(0);
            gl.UseProgram(0);
        }

        let output_route = frame_output_route(
            scene_linear_active,
            linear_tail_safe,
            hw_encode_active,
            hw_ctm_active,
            software_output_regions.is_some(),
        );
        // Frame-tail domain table: sections 12-18 draw into whichever target
        // the route leaves bound. On the two deferred routes no encode pass
        // runs before them, so the common-linear-aware tail overlays (snap
        // preview, overview, expose, peek) draw into the linear target and the
        // per-output matrix + OETF at section 18b applies to them exactly
        // once. On legacy and early-fallback routes the bound target is
        // already encoded and those same draws keep their historical domain.
        let tail_draws_linear = matches!(
            output_route,
            FrameOutputRoute::DeferredHardware | FrameOutputRoute::DeferredRegions
        );
        // The staged external elements only land in the persistent FBO chain
        // when this frame's route still flows through the linear target.
        // `LegacyEncoded` never touches it; the deferred routes draw them into
        // the linear target at the delivery point and the early-sRGB fallback
        // blits them encoded after the last linear-aware overlay
        // (`external_element_pass`).
        let external_elements_pass = external_element_pass(output_route);
        let drew_external_elements = !self.external_elements.is_empty()
            && scene_linear_active
            && external_elements_pass != ExternalElementPass::Skipped;
        // Retained-window and border passes are color-domain aware, so keep
        // them in the common FP16 target even when a later encoded-only effect
        // will force the global-sRGB fallback. Encoding at the old main-window
        // boundary made Genie/Dock transforms write linear RGB into an encoded
        // target because their canonical surface plans intentionally end in
        // the common working space.
        let overlay_scene_linear = scene_linear_active;
        unsafe {
            self.sync_overlay_color_domain(gl, overlay_scene_linear);
        }

        self.frame_profiler.zone_end();

        // =================================================================
        // 9b. Close fade overlay for windows retired from visible_scene
        // =================================================================
        if self.windows.values().any(|win| {
            win.fading_out
                && !win.is_genie_minimizing
                && win.fade_opacity > 0.0
                && win.closing_rect.is_some()
                && win.texture_owner.is_some()
        }) {
            self.frame_profiler.zone_start("close_fade");
            self.render_close_fades(gl, &projection, overlay_scene_linear);
            self.frame_profiler.zone_end();
        }

        // =================================================================
        // 9c. Genie minimize animations (mirror X11 pass 2b)
        // =================================================================
        if !self.genie_active.is_empty() {
            self.frame_profiler.zone_start("genie");
            let genie_duration_secs = self.genie_duration_ms.max(1) as f32 / 1000.0;
            unsafe {
                gl.UseProgram(self.genie_program);
                self.set_projection_uniform(gl, self.genie_uniforms.projection, &projection);
                gl.Uniform1i(self.genie_uniforms.texture, 0);
                gl.Uniform1f(self.genie_uniforms.radius, 0.0);
                gl.Uniform1i(self.genie_uniforms.color_managed, 0);
                gl.Uniform1i(
                    self.genie_uniforms.scene_linear,
                    i32::from(overlay_scene_linear),
                );
                gl.Uniform1f(self.genie_uniforms.ripple_progress, 0.0);
                gl.Uniform1f(self.genie_uniforms.ripple_amplitude, 0.0);
                let grid = 12i32;
                gl.Uniform1i(self.genie_uniforms.grid_size, grid);
                gl.BindVertexArray(self.quad_vao);

                for ga in &self.genie_active {
                    let color_plan = retained_color_plan(
                        RetainedTexturePass::Genie,
                        ga.color_transform,
                        overlay_scene_linear,
                    );
                    self.upload_retained_color_plan(gl, color_plan);
                    let (progress, _) = genie_progress(
                        ga.start_progress,
                        ga.direction,
                        ga.start.elapsed().as_secs_f32(),
                        genie_duration_secs,
                    );
                    let opacity = 1.0 - progress;
                    self.set_rect_uniform(gl, self.genie_uniforms.rect, ga.x, ga.y, ga.w, ga.h);
                    gl.Uniform2f(self.genie_uniforms.size, ga.w, ga.h);
                    gl.Uniform1f(self.genie_uniforms.progress, progress);
                    let (dock_x, dock_y) = ga.target.center();
                    gl.Uniform2f(self.genie_uniforms.dock_pos, dock_x, dock_y);
                    gl.Uniform2f(
                        self.genie_uniforms.dock_size,
                        ga.target.width,
                        ga.target.height,
                    );
                    let [uv_x, uv_y, uv_w, uv_h] =
                        oriented_content_uv(ga.content_uv, ga.y_inverted);
                    gl.Uniform4f(self.genie_uniforms.uv_rect, uv_x, uv_y, uv_w, uv_h);
                    // Sign of opacity encodes "premultiplied alpha" path in shader
                    // (matches X11 convention: negative for RGBA buffers).
                    gl.Uniform1f(
                        self.genie_uniforms.opacity,
                        if ga.has_alpha { -opacity } else { opacity },
                    );
                    gl.Uniform1f(self.genie_uniforms.dim, 1.0);
                    gl.ActiveTexture(ffi::TEXTURE0);
                    self.bind_window_texture(gl, ga.texture_owner.tex_id());
                    self.draw_arrays(gl, ffi::TRIANGLES, 0, grid * grid * 6);
                    self.reset_retained_color_plan(gl, color_plan);
                }

                gl.BindVertexArray(0);
                gl.UseProgram(0);
            }
            self.frame_profiler.zone_end();
        }

        self.render_minimized_dock_items(gl, &projection, overlay_scene_linear);
        self.render_dock_preview(gl, &projection, overlay_scene_linear);
        self.render_dock_group(gl, &projection, overlay_scene_linear);

        // End of scissored output_fbo passes. Effect overlays below always run
        // full-screen, and allow_partial already excludes every one of them, so
        // disabling here keeps the scissor strictly around the calm-frame draws.
        if scissor_active {
            unsafe {
                gl.Disable(ffi::SCISSOR_TEST);
            }
        }

        // =================================================================
        // 11. Genie animations
        // =================================================================
        self.frame_profiler.zone_start("effects");
        // Genie minimize/unminimize animations are rendered by the effects
        // module via render_genie_animations() if any are active. That method
        // is defined in effects.rs.
        self.render_genie_animations(gl, &projection);

        if output_route == FrameOutputRoute::EarlySrgbFallback {
            use crate::backend::wayland_udev::color_pipeline::{IDENTITY_CTM, TransferKind};
            // Internalized external elements are not drawn here: the
            // linear-aware overlays below (13–15b) draw after this encode, and
            // the cursor belongs above them. They are blitted encoded at the
            // 15b/15c boundary instead (`external_element_pass`). This route
            // only coexists with staged elements on topologies where neither
            // hardware nor region delivery exists.
            //
            // The passes above are linear-aware. Convert only at the first
            // encoded-only layer so their existing z-order remains intact and
            // all following effects see the historical global-sRGB domain.
            let fallback = TransferKind::Srgb;
            self.dispatch_scene_linear_encode_pass(
                gl,
                &projection,
                self.output_fbo,
                fallback.shader_id(),
                fallback.gamma_for_shader(),
                IDENTITY_CTM,
                crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY,
                None,
            );
            unsafe {
                self.sync_overlay_color_domain(gl, false);
            }
        }

        // =================================================================
        // 12. Workspace transitions (common-linear-aware)
        // =================================================================
        // The snapshot is always encoded sRGB (section 0 normalizes a
        // deferred previous frame before capturing it); the transition
        // shaders decode it when the bound target is the linear FBO.
        if self.transition_active {
            debug_assert_eq!(
                tail_domain::TailOverlayClass::WorkspaceTransition.domain(),
                tail_domain::TailOverlayDomain::CommonLinearAware
            );
            self.render_transition(gl, &projection, tail_draws_linear);
        }

        // Freeze only the composed desktop. Selection, annotations, the
        // pointer and lock shields remain live above it on both color routes.
        self.apply_screenshot_freeze(gl, tail_draws_linear);

        // =================================================================
        // 13. Snap preview overlay
        // =================================================================
        // Common-linear-aware (frame-tail domain table): the border program's
        // u_scene_linear already tracks the bound target via
        // `sync_overlay_color_domain`, so this draw needs no per-route branch.
        self.render_snap_preview(gl, &projection, tail_draws_linear);
        if !self.pair_divider.palette_open() {
            self.render_pair_divider(gl, &projection, tail_draws_linear);
        }

        // =================================================================
        // 13b. Window tabs are desktop chrome. Draw them below the window
        // overviews, including their tooltips, as on the X11 compositors.
        // The overview scissor leaves other outputs' strips undisturbed.
        // =================================================================
        if tabs_visible {
            self.refresh_tab_titles(gl);
            let protected_interior = presentation_drawn.map(|(_, interior)| interior);
            if !self.render_tab_bar(gl, &projection, tail_draws_linear, protected_interior) {
                presentation_drawn = None;
            }
        }

        // =================================================================
        // 14. Overview overlay
        // =================================================================
        if self.overview_entries.is_empty() {
            if !self.overview_title_textures.is_empty() {
                self.clear_overview_textures(gl);
            }
        } else if self.overview_opacity > 0.0 {
            match overview_render_route(output_route) {
                OverviewRenderRoute::LegacyEncoded => {
                    self.render_overview(gl, &projection, false);
                }
                OverviewRenderRoute::DirectLinear => {
                    self.render_overview(gl, &projection, true);
                }
                OverviewRenderRoute::SoftwareReentry => {
                    use crate::backend::wayland_udev::color_pipeline::{
                        IDENTITY_CTM, TransferKind,
                    };
                    // An incompatible late overlay selected the explicit global
                    // sRGB fallback. Re-enter common linear light only over the
                    // overview monitor, then restore that same sRGB region.
                    if let Some(scissor) = overview_monitor_scissor(
                        self.overview_monitor,
                        self.screen_w,
                        self.screen_h,
                    ) {
                        let fallback = TransferKind::Srgb;
                        self.dispatch_scene_linear_decode_pass(
                            gl,
                            &projection,
                            fallback.shader_id(),
                            fallback.gamma_for_shader(),
                            Some(scissor),
                        );
                        self.render_overview(gl, &projection, true);
                        self.dispatch_scene_linear_encode_pass(
                            gl,
                            &projection,
                            self.output_fbo,
                            fallback.shader_id(),
                            fallback.gamma_for_shader(),
                            IDENTITY_CTM,
                            crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY,
                            Some(scissor),
                        );
                        unsafe {
                            // The title and strip deliberately selected the
                            // temporary linear domain. Restore the persistent
                            // shared programs before Expose/Peek/system UI draw
                            // into the now target-encoded output FBO.
                            self.sync_overlay_color_domain(gl, false);
                        }
                    }
                }
            }
        }

        // =================================================================
        // 15. Expose overlay
        // =================================================================
        // Common-linear-aware (frame-tail domain table): on deferred routes
        // this draws into the still-bound linear target.
        if (self.expose_active || !self.expose_entries.is_empty()) && self.expose_opacity > 0.0 {
            self.render_expose(gl, &projection, tail_draws_linear);
        }

        // =================================================================
        // 15b. Peek mode (fade out non-focused windows)
        // =================================================================
        // Common-linear-aware (frame-tail domain table), same target rule as
        // the expose overlay above.
        if self.peek_opacity > 0.0 {
            self.render_peek_mode(gl, &projection, focused, scene, tail_draws_linear);
        }

        // =================================================================
        // 16. Particles (common-linear-aware)
        // =================================================================
        if !self.particle_systems.is_empty() {
            self.render_particles(gl, &projection, tail_draws_linear);
        }

        // =================================================================
        // 17. Edge glow (common-linear-aware: honors the bound target domain)
        // =================================================================
        if edge_glow_continuous {
            debug_assert_eq!(
                tail_domain::TailOverlayClass::EdgeGlow.domain(),
                tail_domain::TailOverlayDomain::CommonLinearAware
            );
            unsafe {
                gl.UseProgram(self.edge_glow_program);
                self.set_projection_uniform(gl, self.edge_glow_uniforms.projection, &projection);
                self.set_rect_uniform(
                    gl,
                    self.edge_glow_uniforms.rect,
                    0.0,
                    0.0,
                    self.screen_w as f32,
                    self.screen_h as f32,
                );
                let egc = self.edge_glow_color;
                gl.Uniform4f(
                    self.edge_glow_uniforms.glow_color,
                    egc[0],
                    egc[1],
                    egc[2],
                    egc[3],
                );
                gl.Uniform1f(self.edge_glow_uniforms.glow_width, self.edge_glow_width);
                gl.Uniform2f(self.edge_glow_uniforms.mouse, self.mouse_x, self.mouse_y);
                gl.Uniform2f(
                    self.edge_glow_uniforms.screen_size,
                    self.screen_w as f32,
                    self.screen_h as f32,
                );
                gl.Uniform1f(
                    self.edge_glow_uniforms.time,
                    now.duration_since(self.compositor_start_time).as_secs_f32(),
                );
                gl.Uniform1i(
                    self.edge_glow_uniforms.scene_linear,
                    i32::from(tail_draws_linear),
                );
                gl.BindVertexArray(self.quad_vao);
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                gl.BindVertexArray(0);
                gl.UseProgram(0);
            }
        }

        // =================================================================
        // 18. Post-processing
        // =================================================================
        // Common-linear-aware: the filters are authored on encoded sRGB, so
        // the source copy is always encoded. On deferred routes the linear
        // target is encoded into the (8-bit) postprocess copy — a raw blit
        // would store linear light in 8 bits, which bands in the shadows —
        // and the result is decoded back into the linear target, which stays
        // bound for later passes.
        if self.postprocess_active {
            debug_assert_eq!(
                tail_domain::TailOverlayClass::Postprocess.domain(),
                tail_domain::TailOverlayDomain::CommonLinearAware
            );
            let postprocess_target = if tail_draws_linear {
                use crate::backend::wayland_udev::color_pipeline::{IDENTITY_CTM, TransferKind};
                let srgb = TransferKind::Srgb;
                self.dispatch_scene_linear_encode_pass(
                    gl,
                    &projection,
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
                gl.Clear(ffi::COLOR_BUFFER_BIT);

                gl.UseProgram(self.postprocess_program);
                self.set_projection_uniform(gl, self.postprocess_uniforms.projection, &projection);
                self.set_rect_uniform(
                    gl,
                    self.postprocess_uniforms.rect,
                    0.0,
                    0.0,
                    self.screen_w as f32,
                    self.screen_h as f32,
                );
                gl.Uniform1i(self.postprocess_uniforms.texture, 0);
                gl.Uniform1f(self.postprocess_uniforms.color_temp, self.color_temperature);
                gl.Uniform1f(self.postprocess_uniforms.saturation, self.saturation);
                // Idle dim / user brightness is applied after toast/OSD/system UI.
                gl.Uniform1f(self.postprocess_uniforms.brightness, 1.0);
                gl.Uniform1f(self.postprocess_uniforms.contrast, self.contrast);
                gl.Uniform1i(
                    self.postprocess_uniforms.invert,
                    if self.invert_colors { 1 } else { 0 },
                );
                gl.Uniform1i(
                    self.postprocess_uniforms.grayscale,
                    if self.grayscale { 1 } else { 0 },
                );
                gl.Uniform1i(
                    self.postprocess_uniforms.magnifier_enabled,
                    if self.magnifier_enabled { 1 } else { 0 },
                );
                if self.magnifier_enabled {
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
                    self.colorblind_mode,
                );
                gl.Uniform1i(
                    self.postprocess_uniforms.hdr_enabled,
                    if self.hdr_enabled { 1 } else { 0 },
                );
                gl.Uniform1f(self.postprocess_uniforms.hdr_peak_nits, self.hdr_peak_nits);
                gl.Uniform1i(
                    self.postprocess_uniforms.tone_mapping_method,
                    self.tone_mapping_method,
                );
                gl.Uniform1i(
                    self.postprocess_uniforms.scene_linear,
                    i32::from(tail_draws_linear),
                );

                gl.ActiveTexture(ffi::TEXTURE0);
                gl.BindTexture(ffi::TEXTURE_2D, self.postprocess_texture);
                gl.BindVertexArray(self.quad_vao);
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);

                gl.BindVertexArray(0);
                gl.UseProgram(0);
            }
        }

        self.render_waterlily(gl, &projection, tail_draws_linear);

        // =================================================================
        // 18a. Debug HUD, toasts, OSD and system UI (common-linear-aware)
        // =================================================================
        // Toast cards sit above clients and the postprocess filters but under
        // the cursor and the modal system UI (its scrim dims them; the lock
        // screen hides them). They draw into the frame's current target, so a
        // volume key or a notification no longer drops an HDR frame onto the
        // exact-sRGB fallback. `render_toasts` also prunes expired cards
        // every frame, so it runs unconditionally.
        debug_assert_eq!(
            tail_domain::TailOverlayClass::Toast.domain(),
            tail_domain::TailOverlayDomain::CommonLinearAware
        );
        debug_assert_eq!(
            tail_domain::TailOverlayClass::Osd.domain(),
            tail_domain::TailOverlayDomain::CommonLinearAware
        );
        let chrome_target = if tail_draws_linear {
            self.linear_fbo
        } else {
            self.output_fbo
        };
        unsafe {
            // Debug HUD — `debug_hud_extended` only adds sections to the
            // card, so the basic HUD draws on its own like it does on X11.
            // It reports the HDR route, so it must not change it by being up.
            debug_assert_eq!(
                tail_domain::TailOverlayClass::DebugHud.domain(),
                tail_domain::TailOverlayDomain::CommonLinearAware
            );
            if self.debug_hud_enabled {
                gl.BindFramebuffer(ffi::FRAMEBUFFER, chrome_target);
                self.render_debug_hud(gl, &projection, tail_draws_linear);
            }
            gl.BindFramebuffer(ffi::FRAMEBUFFER, chrome_target);
            self.render_desktop_visual(gl, &projection, tail_draws_linear);
            let covered = self.render_toasts(gl, &projection, tail_draws_linear);
            if let Some((candidate, interior)) = presentation_drawn {
                presentation_drawn = covered.remaining(interior).map(|rect| (candidate, rect));
            }
            gl.BindFramebuffer(ffi::FRAMEBUFFER, chrome_target);
            self.render_osd(gl, &projection, tail_draws_linear);
            self.render_companion_node(gl, &projection, tail_draws_linear);
            self.render_eva_overlay(gl, &projection, tail_draws_linear);
            if self.pair_divider.palette_open() {
                gl.BindFramebuffer(ffi::FRAMEBUFFER, chrome_target);
                self.render_pair_divider(gl, &projection, tail_draws_linear);
            }

            // Modal system UI (launcher, prompts, tags grid, control center,
            // lock shield) over the toasts — its scrim dims them — and under
            // the cursor. Drawn before the capture view is derived, so a
            // locked session's screenshots and recordings show the shield.
            debug_assert_eq!(
                tail_domain::TailOverlayClass::SystemUi.domain(),
                tail_domain::TailOverlayDomain::CommonLinearAware
            );
            // Per-monitor lock shades, above the clients and the chrome
            // drawn so far and under the modal card — which may be the very
            // prompt asking for the password that lifts one. They draw in
            // the system UI's slot and share its domain and stage, which is
            // also how the tail-overlay gate counts them.
            if !self.monitor_shades.is_empty() {
                gl.BindFramebuffer(ffi::FRAMEBUFFER, chrome_target);
                self.render_monitor_shades(gl, &projection, tail_draws_linear);
            }
            if self.system_ui.is_some() {
                gl.BindFramebuffer(ffi::FRAMEBUFFER, chrome_target);
                self.render_system_ui(gl, &projection, tail_draws_linear);
            } else {
                // The overlay is gone: `set_system_ui(None)` runs without a GL
                // context, so the labels it baked are freed on the first
                // frame that has one. The wallpaper picker's side-preview
                // texture follows the same rule.
                self.clear_tags_grid_labels(gl);
                self.clear_system_ui_preview(gl);
                if self.system_ui_dismiss.is_some() {
                    gl.BindFramebuffer(ffi::FRAMEBUFFER, chrome_target);
                    self.render_system_ui_dismiss(gl, &projection, tail_draws_linear);
                }
            }
        }

        self.frame_profiler.zone_end();

        // =================================================================
        // 18b. Output delivery
        // =================================================================
        // Internalized KMS external elements are the top-most content of the
        // scene (cursor above drag icon above overlay above top-layer), above
        // every linear-aware class including the postprocess filter, on both
        // routes that stage them. Deferred routes draw them at the end of the
        // linear passes so the final per-output matrix + OETF below applies
        // to them exactly once; the early-sRGB fallback has already encoded
        // and blits the (encoded) textures into the output target instead.
        match external_elements_pass {
            ExternalElementPass::LinearAtDelivery => {
                self.render_external_elements_into_linear(gl, &projection, damage_scissor);
            }
            ExternalElementPass::EncodedAfterLinearAwareOverlays => {
                self.render_external_elements_encoded(gl, &projection);
            }
            ExternalElementPass::Skipped => {}
        }
        // The lock shield (section 18a) is the top of the scene while locked:
        // nothing the screenshot editor draws may land on it.
        let locked = self
            .system_ui
            .as_ref()
            .is_some_and(|overlay| overlay.locked);

        // =================================================================
        // 19c. Annotations overlay
        // =================================================================
        // Shapes first, then strokes over them: a redaction bar must not land
        // on top of the arrow that points at it. The screenshot toolbar comes
        // last of all, since it floats above everything it edits.
        if self.annotation_active && !locked {
            unsafe {
                gl.BindFramebuffer(ffi::FRAMEBUFFER, chrome_target);
                self.sync_overlay_color_domain(gl, tail_draws_linear);
            }
            self.refresh_annotation_labels(gl);
            // The tail runs after the main damage scissor is closed. Keep
            // marks outside the crop in the model for subsequent resizes.
            let _clip = self
                .screenshot_toolbar
                .as_ref()
                .and_then(|bar| bar.crop)
                .map(|crop| {
                    let (x, y, w, h) = crate::backend::compositor_common::math::gl_scissor(
                        crop.rect,
                        self.screen_w,
                        self.screen_h,
                    );
                    WindowClip::enter(gl, [x, y, w, h], None)
                });
            self.render_annotation_shapes(gl, &projection, tail_draws_linear);
            if !self.annotation_strokes.is_empty() {
                unsafe {
                    self.render_annotations(gl, &projection, tail_draws_linear);
                }
            }
        }
        // A modal panel (drawn at 18a, before this) covers the editor's
        // toolbar too: a panel opened over IPC while the editor is armed must
        // not have the toolbar painted across its card.
        if self.screenshot_toolbar.is_some() && !locked && self.system_ui.is_none() {
            unsafe {
                gl.BindFramebuffer(ffi::FRAMEBUFFER, chrome_target);
                self.sync_overlay_color_domain(gl, tail_draws_linear);
            }
            self.refresh_screenshot_toolbar(gl);
            self.render_screenshot_toolbar(gl, &projection, tail_draws_linear);
        }

        // Idle dim / user brightness on the deferred routes: after every
        // linear-target layer, cursor included, and before delivery gives
        // output_fbo its output-referred domain.
        let brightness_stage = final_brightness_stage(output_route);
        if brightness_stage == FinalBrightnessStage::LinearBeforeDelivery {
            self.apply_final_brightness_linear(gl, &projection);
        }
        // Linear-tail-safe frames remain in the common FP16 target through
        // every compatible late overlay. Convert only now, immediately before
        // screenshots/recording and KMS consume output_texture.
        match output_route {
            FrameOutputRoute::DeferredHardware => {
                self.blit_fbo(
                    gl,
                    self.linear_fbo,
                    self.output_fbo,
                    self.screen_w,
                    self.screen_h,
                );
                unsafe {
                    gl.BindFramebuffer(ffi::FRAMEBUFFER, self.output_fbo);
                    gl.Viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
                    gl.Disable(ffi::SCISSOR_TEST);
                    self.enable_premultiplied_blend(gl);
                }
            }
            FrameOutputRoute::DeferredRegions => {
                if let Some(regions) = software_output_regions {
                    self.dispatch_output_color_regions(
                        gl,
                        &projection,
                        regions,
                        hw_encode_active,
                        hw_ctm_active,
                        damage_scissor,
                    );
                } else {
                    debug_assert!(false, "deferred output route requires software regions");
                }
            }
            FrameOutputRoute::LegacyEncoded | FrameOutputRoute::EarlySrgbFallback => {}
        }

        // =================================================================
        // 18c. Capture view derivation
        // =================================================================
        // Screenshots, screencopy and recording read an explicitly encoded
        // sRGB view of the frame. On the legacy/early-fallback routes
        // output_fbo already is that view. On the deferred routes the scanout
        // texture stays output-referred (linear for CRTC CTM/LUT delivery,
        // per-output encoded for region delivery), which is not screenshot
        // semantics, so derive the canonical view with one identity-matrix
        // sRGB OETF pass into the dedicated capture target. The derivation is
        // downstream of the route decision and never feeds back into it.
        let derive_capture_view = capture_view_needed(
            capture_view_required,
            self.screenshot_requests.has_pending(),
            recording_frame_due,
            self.pending_recording.has_start(),
        );
        if tail_draws_linear && derive_capture_view {
            self.encode_capture_view(gl, &projection);
        }
        self.capture_view = if !tail_draws_linear {
            CompositorCaptureView::EncodedOutput
        } else if self.capture_view_fresh && self.capture_view_fbo != 0 {
            CompositorCaptureView::Dedicated {
                texture: self.capture_view_texture,
                internal_format: ffi::RGBA8,
                generation: self.capture_view_texture_generation,
            }
        } else {
            CompositorCaptureView::Unavailable
        };

        // Final brightness multiply after toast/OSD/system UI so idle dim
        // covers compositor chrome. Mid-frame postprocess keeps u_brightness=1.
        // The deferred routes dimmed their linear target at 18b instead.
        if brightness_stage == FinalBrightnessStage::EncodedOutput {
            self.apply_final_brightness(gl, &projection);
        }

        // =================================================================
        // 19. Screenshot capture (region or full)
        // =================================================================
        // After final brightness so EncodedOutput readbacks match the dimmed
        // session. Dedicated capture views are derived (18c) from the linear
        // target that 18b already dimmed.
        if self.screenshot_requests.has_pending() {
            match self.capture_readback_fbo() {
                Some(fbo) => unsafe {
                    gl.BindFramebuffer(ffi::FRAMEBUFFER, fbo);
                    self.capture_pending_screenshots(gl);
                },
                // A deferred route without a fresh capture view (allocation
                // failure) must not read output-referred pixels. Retrying on
                // every frame would repeat the same allocation failure while
                // keeping an otherwise static desktop rendering forever, so
                // the queued requests fail now, loudly, instead of silently
                // never completing.
                None => {
                    for request in self.screenshot_requests.take_all() {
                        log::error!(
                            "[compositor] screenshot {} dropped: encoded capture view unavailable",
                            screenshot_request_destination(&request).display()
                        );
                    }
                }
            }
        }
        unsafe {
            self.screenshot_readback.drain_ready(gl);
        }

        // =================================================================
        // 20. Finalize - unbind FBO
        // =================================================================
        unsafe {
            gl.BindFramebuffer(ffi::FRAMEBUFFER, 0);
        }

        // =================================================================
        // 21. Recording capture (async PBO readback to ffmpeg)
        // =================================================================
        // Gated on the same `recording_frame_due` snapshot that decided
        // whether section 18c derived the capture view: a deadline that
        // expires mid-frame waits for the next frame (`needs_render` keeps
        // reporting it due) instead of reading a view this frame never made.
        if self.recording.is_active() && recording_frame_due {
            // When the cursor class was internalized this frame, the capture
            // source already carries the real pointer image; the recorder's
            // synthesised arrow would draw a second cursor on top of it.
            let cursor_already_present =
                drew_external_elements && self.external_elements_include_cursor;
            match self.capture_readback_fbo() {
                Some(fbo) => unsafe {
                    self.recording.capture_frame(
                        gl,
                        fbo,
                        (self.mouse_x, self.mouse_y),
                        cursor_already_present,
                    );
                },
                // Deferring delivery left the scanout texture output-referred
                // and the capture view allocation failed: drop this recording
                // frame rather than encode pixels in the wrong color domain.
                // The dropped frame is still retired against the capture
                // clock — an allocation failure repeats, and a due frame that
                // never advances holds the compositor at a full-screen
                // recomposite (and one log line) per loop iteration for the
                // rest of the recording.
                None => {
                    if self.recording.skip_frame() {
                        log::warn!(
                            "[compositor] recording frame skipped: encoded capture view unavailable"
                        );
                    }
                }
            }
        }
        // This frame's capture view and deadline belong to the old pipeline.
        // Finish its capture before applying a stop/start barrier; a new
        // pipeline gets its own snapshot on the next frame.
        for ready in self.pending_recording.take().into_iter().flatten() {
            match ready.command {
                super::recording_commands::RecordingCommand::Stop => {
                    let writer = unsafe { self.recording.stop_tracked(gl) };
                    if let Some(reporter) = ready.stop_reporter {
                        if writer.is_none() && ready.cancelled_tracked_start {
                            reporter.complete_without_encoder();
                        } else {
                            reporter.complete(writer);
                        }
                    }
                    // Retire the old session's cue before a new session starts.
                    if let Some((_, texture, _, _)) = self.recording_indicator_texture.take()
                        && texture != 0
                    {
                        unsafe { gl.DeleteTextures(1, &texture) };
                    }
                }
                super::recording_commands::RecordingCommand::Start {
                    path,
                    region,
                    audio,
                } => unsafe {
                    let result = self.recording.start(
                        gl,
                        self.screen_w,
                        self.screen_h,
                        &path,
                        frame_behavior.recording_fps.clamp(1, 240),
                        &frame_behavior.recording_bitrate,
                        frame_behavior.recording_quality,
                        &frame_behavior.recording_encoder,
                        region,
                        &audio,
                    );
                    if let Err(e) = &result {
                        log::error!("[compositor] Failed to start recording: {}", e);
                    }
                    if let Some(reporter) = ready.start_reporter {
                        reporter.complete(result.is_ok());
                    }
                },
            }
        }

        // The crop outline and the REC chip are deliberately rendered after
        // the recording readback: they are visible on the local output but
        // never encoded into the video. The MIC chip shares the slot (and the
        // rule): standalone audio recording owns no capture pipeline, but its
        // cue must not leak into a screen recording's frames either. The
        // texture arm keeps the block alive for the one frame after the MIC
        // state clears, so the label texture is freed while GL is current.
        let local_only_cues = self.recording_region_overlay.is_some()
            || self.recording.is_active()
            || self.mic_indicator_active
            || self.mic_indicator_texture.is_some()
            || self.capture_hint.is_some()
            || self.capture_hint_texture.is_some();
        if local_only_cues {
            // Reuse the completed FP16 postprocess scratch target for local-only
            // chrome. Never contaminate the persistent linear scene: a later
            // partial-damage capture must not inherit last frame's REC cue.
            if tail_draws_linear {
                self.blit_fbo(
                    gl,
                    self.linear_fbo,
                    self.postprocess_fbo,
                    self.screen_w,
                    self.screen_h,
                );
                std::mem::swap(&mut self.linear_fbo, &mut self.postprocess_fbo);
                std::mem::swap(&mut self.linear_texture, &mut self.postprocess_texture);
            }
            self.bind_post_delivery_overlay_target(
                gl,
                tail_domain::TailOverlayClass::RecordingRegionOverlay,
                tail_draws_linear,
            );
            unsafe {
                if self.recording_region_overlay.is_some() {
                    self.render_recording_region_overlay(gl, &projection, tail_draws_linear);
                }
                let rec_chip_h =
                    self.render_recording_indicator(gl, &projection, tail_draws_linear);
                let mic_chip_h =
                    self.render_mic_indicator(gl, &projection, tail_draws_linear, rec_chip_h);
                let hint_lift =
                    crate::backend::compositor_common::capture_hint::capture_hint_bottom_lift(
                        rec_chip_h, mic_chip_h,
                    );
                self.render_capture_hint(gl, &projection, tail_draws_linear, hint_lift);
                gl.BindFramebuffer(ffi::FRAMEBUFFER, 0);
            }
        }

        if tail_draws_linear && local_only_cues {
            match output_route {
                FrameOutputRoute::DeferredHardware => {
                    self.blit_fbo(
                        gl,
                        self.linear_fbo,
                        self.output_fbo,
                        self.screen_w,
                        self.screen_h,
                    );
                    unsafe {
                        gl.BindFramebuffer(ffi::FRAMEBUFFER, self.output_fbo);
                        gl.Viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
                        gl.Disable(ffi::SCISSOR_TEST);
                        self.enable_premultiplied_blend(gl);
                    }
                }
                FrameOutputRoute::DeferredRegions => {
                    if let Some(regions) = software_output_regions {
                        self.dispatch_output_color_regions(
                            gl,
                            &projection,
                            regions,
                            hw_encode_active,
                            hw_ctm_active,
                            None,
                        );
                    } else {
                        debug_assert!(false, "deferred output route requires software regions");
                    }
                }
                FrameOutputRoute::LegacyEncoded | FrameOutputRoute::EarlySrgbFallback => {}
            }
            std::mem::swap(&mut self.linear_fbo, &mut self.postprocess_fbo);
            std::mem::swap(&mut self.linear_texture, &mut self.postprocess_texture);
        }

        // =================================================================
        // 22. Performance infrastructure - frame end
        // =================================================================
        self.frame_profiler.end_frame();
        // Keep this independent of optional profiling. Idle time between
        // frames and the wait for the output are not rendering work.
        let finished = std::time::Instant::now();
        let render_work = finished.saturating_duration_since(frame_start);
        let input_latency = self.pointer_latency.complete(finished);
        if self.benchmark.is_running() {
            let frame_us = render_work.as_micros().min(u128::from(u64::MAX)) as u64;
            self.benchmark.finish_frame(frame_us, |benchmark| {
                if let Some(latency) = input_latency {
                    benchmark.record_input_latency(latency);
                }
                benchmark.record_window_count(self.windows.len());
                benchmark.record_boundary(
                    crate::backend::compositor_common::benchmark::FrameBoundary::WaylandRenderStart,
                    frame_start,
                );
                // Benchmark fresh frame totals, not the HUD's rolling averages.
                for (zone, duration_ms) in self.frame_profiler.frame_zone_times() {
                    benchmark.record_zone(zone, duration_ms);
                }
            });
        }
        self.perf_metrics.record_compositor(render_work);
        self.adaptive_scheduler.on_frame_completed(render_work);
        // Sampling is internally throttled and makes the IPC metric useful
        // even when the debug HUD is off.
        self.sys_stats.maybe_sample();
        self.perf_metrics
            .set_cpu_load(self.sys_stats.cpu_pct().clamp(0.0, 100.0) as u32);

        self.dirty_region_tracker.clear();
        self.content_dirty_ids.clear();
        self.prev_focused = focused;
        self.workspace_swipe_source_valid = !self.transition_active;
        // Publish what this frame actually drew into the persistent FBO chain:
        // the KMS assembly skips re-drawing exactly these classes, and direct
        // scanout stays blocked while the output texture carries them. A frame
        // that rendered without drawing the staged set leaves no element
        // pixels behind: with full damage the output FBO was rebuilt from the
        // clear, and with partial repair section 1c put every previous rect
        // whose slot is now empty or different inside the damage box, so they
        // were cleared. (A frame that stops drawing a still-staged set changes
        // route or target, and both force full damage.) The previous-rect and
        // key sets therefore always mirror what is actually present in the
        // retained targets — never stale, never perpetually dirty.
        self.external_elements_drawn = drew_external_elements;
        self.external_elements_prev_rects.clear();
        self.external_elements_prev_keys.clear();
        if drew_external_elements {
            self.external_elements_prev_rects
                .extend(self.external_elements.iter().map(|element| element.rect));
            self.external_elements_prev_keys.extend(
                self.external_elements
                    .iter()
                    .map(|element| element.content_key),
            );
        }
        unsafe {
            self.reset_external_gl_state(gl);
        }

        // Predictive render: update scene activity periodically
        self.predictive_render_mgr.update_scene_activity();

        // Schedule the next render for genuinely time-varying work. This is
        // repeated at frame end because screenshot readback may update the
        // needs_render flag while draining its queue.
        if any_animating || postprocess_continuous || edge_glow_continuous {
            self.needs_render = true;
        }

        self.waterlily.presented();
        self.last_draw_calls = self.frame_draw_calls.get();
        self.last_gl_state_changes_avoided = self
            .gl_state_tracker
            .redundant_changes_avoided()
            .min(u32::MAX as u64) as u32;

        companion_frame_evidence.body_drawn = self.companion_drawn_this_frame;
        self.companion_frame_evidence = Some(companion_frame_evidence);
        // Seal only after the entire FBO pass, including its tail, completed.
        // Every successful output redraw advances the independent content serial.
        let proven = if presentation_drawn.is_some()
            && !local_only_cues
            && !other_tail_visible(self)
            && unsafe { gl.GetError() == ffi::NO_ERROR }
        {
            presentation_drawn
        } else {
            None
        };
        self.fbo_provenance
            .finish(proven, self.output_texture, self.output_texture_generation);
        self.stable_client_draw = stable_client_draw && !reflow_animating;
        true
    }

    fn render_genie_animations(&self, gl: &ffi::Gles2, projection: &[f32; 16]) {
        let _ = (gl, projection);
    }

    /// Derive the explicitly encoded sRGB capture view from the common
    /// linear-sRGB target: one fullscreen identity-matrix sRGB OETF pass into
    /// the dedicated RGBA8 capture target. Runs at section 18c, after the
    /// delivery point, so the linear target holds the complete frame
    /// (internalized external elements included). KMS still applies its own
    /// CTM/LUT or per-output region encode to the scanout texture
    /// independently — the capture view never constrains the physical route.
    fn encode_capture_view(&mut self, gl: &ffi::Gles2, projection: &[f32; 16]) {
        if !self.ensure_capture_view_target(gl) {
            return;
        }
        use crate::backend::wayland_udev::color_pipeline::{IDENTITY_CTM, TransferKind};
        let capture_tf = TransferKind::Srgb;
        // The capture view is canonical encoded sRGB: no tone-map, unit
        // rescale. Values above reference white (HDR content) land in the
        // OETF's own clamp, which coincides with the Clip policy.
        self.dispatch_scene_linear_encode_pass(
            gl,
            projection,
            self.capture_view_fbo,
            capture_tf.shader_id(),
            capture_tf.gamma_for_shader(),
            IDENTITY_CTM,
            crate::backend::wayland_udev::color_pipeline::OutputToneMapPlan::IDENTITY,
            None,
        );
        // No brightness pass here: this view exists only on the deferred
        // routes, and they dim the linear target at 18b, before both
        // delivery and this derivation. Screenshots and recordings therefore
        // show the same dim as the screen, applied once.
        self.capture_view_fresh = true;
    }

    /// Lazily (re)allocate the RGBA8 capture target at the current screen
    /// size. Returns false — leaving the capture view unavailable for this
    /// frame — when the driver rejects the allocation; capture consumers then
    /// skip this frame instead of reading pixels in the wrong color domain.
    fn ensure_capture_view_target(&mut self, gl: &ffi::Gles2) -> bool {
        if self.capture_view_fbo != 0 && self.capture_view_size == (self.screen_w, self.screen_h) {
            return true;
        }
        unsafe {
            delete_framebuffer_name(gl, &mut self.capture_view_fbo);
            delete_texture_name(gl, &mut self.capture_view_texture);
        }
        self.capture_view_size = (0, 0);
        match unsafe {
            create_fbo_texture_fmt(gl, self.screen_w.max(1), self.screen_h.max(1), ffi::RGBA8)
        } {
            Ok((fbo, texture)) => {
                self.capture_view_fbo = fbo;
                self.capture_view_texture = texture;
                self.capture_view_texture_generation = next_output_texture_generation();
                self.capture_view_size = (self.screen_w, self.screen_h);
                true
            }
            Err(status) => {
                log::warn!(
                    "[udev/compositor] capture view allocation failed (RGBA8 FBO status=0x{status:x}); capture consumers skip this frame"
                );
                false
            }
        }
    }

    /// The framebuffer capture readbacks sample this frame. Mirrors
    /// `self.capture_view` as recomputed at section 18c: legacy/fallback
    /// frames read output_fbo (already canonical encoded sRGB), deferred
    /// frames read the dedicated encoded view.
    pub(super) fn capture_readback_fbo(&self) -> Option<u32> {
        match self.capture_view {
            CompositorCaptureView::EncodedOutput => Some(self.output_fbo),
            CompositorCaptureView::Dedicated { .. } => Some(self.capture_view_fbo),
            CompositorCaptureView::Unavailable => None,
        }
    }

    unsafe fn capture_pending_screenshots(&mut self, gl: &ffi::Gles2) {
        unsafe {
            for request in self.screenshot_requests.take_all() {
                match request {
                    crate::backend::compositor_common::screenshot::ScreenshotRequest::Full {
                        path,
                        permit,
                    } => {
                        let w = self.screen_w;
                        let h = self.screen_h;
                        self.screenshot_readback
                            .enqueue(gl, path, 0, 0, w, h, permit);
                    }
                    crate::backend::compositor_common::screenshot::ScreenshotRequest::Region {
                        path,
                        x,
                        y,
                        width,
                        height,
                        permit,
                    } => {
                        let Some(region) =
                            clip_region(self.screen_w, self.screen_h, x, y, width, height)
                        else {
                            log::warn!("[compositor] screenshot region is empty");
                            continue;
                        };
                        let (x, y, w, h) = (region.x, region.y, region.width, region.height);
                        self.screenshot_readback.enqueue(
                            gl,
                            path,
                            x as i32,
                            self.screen_h.saturating_sub(y + h) as i32,
                            w,
                            h,
                            permit,
                        );
                    }
                }
            }
            // The next compositor tick polls the fence with a zero timeout.
            // Keep it armed until every queued readback has been handed to
            // the PNG worker. `|=`: overlay springs and eases drawn earlier in
            // this frame asked for the next one too, and a capture that queued
            // nothing must not cancel that and freeze them mid-motion.
            self.needs_render |= self.screenshot_readback.has_pending();
        }
    }

    unsafe fn render_debug_hud(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear: bool,
    ) {
        self.sys_stats.maybe_sample();

        let uptime = self.compositor_start_time.elapsed().as_secs();
        let frame_ms = if self.fps > 0.0 {
            1000.0 / self.fps
        } else {
            0.0
        };
        let mut rows = hud::HudRows::default();
        rows.section("Frame");
        rows.stat("FPS", format!("{:.1}", self.fps));
        rows.stat("Frame time", format!("{frame_ms:.2} ms"));
        rows.stat("Frames", self.frame_count);
        // What the hardware is running, not what the focused window's class
        // suggested: the KMS presentation status feeds `output_vrr_active`.
        rows.stat("VRR", if self.output_vrr_active { "on" } else { "off" });
        rows.section("Scene");
        rows.stat("Windows", self.windows.len());
        rows.stat("Monitors", self.monitors.len());
        rows.stat(
            "Blur reuse",
            format!(
                "{} / {}",
                self.temporal_blur_reuse_count, self.temporal_blur_total_count
            ),
        );
        rows.section("System");
        rows.stat("Memory", format!("{:.1} MiB RSS", self.sys_stats.rss_mib()));
        rows.stat("CPU", format!("{:.1} %", self.sys_stats.cpu_pct()));
        rows.stat("Uptime", format!("{uptime} s"));

        if self.debug_hud_extended {
            let p95_ms = self.perf_metrics.frame_time_percentile(0.95).as_secs_f32() * 1000.0;
            let p99_ms = self.perf_metrics.frame_time_percentile(0.99).as_secs_f32() * 1000.0;
            rows.section("Frame tail");
            rows.stat("p95 / p99", format!("{p95_ms:.2} / {p99_ms:.2} ms"));
            let zones = self.frame_profiler.all_zone_stats();
            if !zones.is_empty() {
                rows.section("Profiler (avg / min / max ms, last 120 frames)");
                for (name, stats) in zones {
                    rows.stat(
                        name,
                        format!(
                            "{:.2} / {:.2} / {:.2}  (n={})",
                            stats.avg_ms, stats.min_ms, stats.max_ms, stats.sample_count
                        ),
                    );
                }
            }
        }

        let title = format!("{}  JWM Compositor", hud::TITLE_ICON);
        let chip = if self.debug_hud_extended {
            "wayland · extended"
        } else {
            "wayland"
        };
        unsafe { self.update_hud_textures(gl, &title, chip, &rows) };
        let target = self.frame_clock.hz as f32;
        let (meter, tone) = hud::fps_meter(self.fps, target);
        unsafe { self.render_debug_hud_card(gl, projection, meter, tone, scene_linear) };
    }

    /// Rasterize the four HUD text sections — title, state chip, stat labels,
    /// stat values — each in its own tone. Skips the upload entirely when
    /// nothing in the HUD changed since the previous frame.
    #[allow(unsafe_op_in_unsafe_fn)]
    unsafe fn update_hud_textures(
        &mut self,
        gl: &ffi::Gles2,
        title: &str,
        chip: &str,
        rows: &hud::HudRows,
    ) {
        let config = crate::config::CONFIG.load();
        let description = config.system_ui_font();
        let size = crate::backend::compositor_font::ui_font_pixel_size(description);
        let ui = ui_theme::palette();
        let (labels, values) = rows.columns();
        // The theme is part of the key: glass inks are brighter, so a live
        // theme switch has to re-rasterize even when the text is unchanged.
        let cache_key = format!(
            "{description}\0{size}\0{:?}\0{title}\0{chip}\0{labels}\0{values}",
            ui.title_ink
        );
        if cache_key == self.hud_text_cache && self.hud_textures.iter().any(Option::is_some) {
            return;
        }
        let colors: [[u8; 4]; 4] = [ui.title_ink, ui.chip_ink, ui.label_ink, ui.value_ink];
        let texts = [title, chip, labels.as_str(), values.as_str()];
        for (slot, text) in texts.into_iter().enumerate() {
            if let Some((old, _, _)) = self.hud_textures[slot].take() {
                gl.DeleteTextures(1, &old);
            }
            if text.is_empty() {
                continue;
            }
            let (pixels, w, h) = crate::backend::compositor_font::render_ui_text_to_rgba(
                text,
                description,
                size,
                colors[slot],
            );
            if w == 0 || h == 0 {
                continue;
            }
            let mut tex = 0u32;
            gl.GenTextures(1, &mut tex);
            gl.BindTexture(ffi::TEXTURE_2D, tex);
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
            gl.BindTexture(ffi::TEXTURE_2D, 0);
            self.hud_textures[slot] = Some((tex, w, h));
        }
        self.hud_text_cache = cache_key;
    }

    /// Draw the HUD card: shadow, surface, state chip, frame-rate meter, and
    /// the two-tone stat columns, in the active theme's tones.
    #[allow(unsafe_op_in_unsafe_fn)]
    unsafe fn render_debug_hud_card(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        meter: f32,
        tone: [f32; 4],
        scene_linear: bool,
    ) {
        let ui = ui_theme::palette();
        self.ensure_glass_backdrop(gl, ui, projection, scene_linear);
        let dims = |slot: usize| -> (f32, f32) {
            self.hud_textures[slot]
                .map(|(_, w, h)| (w as f32, h as f32))
                .unwrap_or((0.0, 0.0))
        };
        let dock = self.island_dock();
        let natural = hud::HudLayout::docked(ui, &dock, dims(0), dims(1), dims(2), dims(3), meter);
        let motion_enabled = crate::config::CONFIG.load().motion_enabled();
        let (cw, ch) = self.hud_island.advance_with_motion(
            std::time::Instant::now(),
            natural.card.2,
            natural.card.3,
            motion_enabled,
        );
        // A static desktop produces no damage and therefore no frames, so the
        // spring has to keep asking for them until it settles — the HUD does
        // not redraw on its own just because it is on screen.
        if self.hud_island.animating(natural.card.2, natural.card.3) {
            self.needs_render = true;
        }
        let [cx, cy, cw, ch] = dock.contained_rect(cw, ch, 0.0);
        let layout = hud::HudLayout::placed(
            ui,
            (cx, cy, cw, ch),
            dims(0),
            dims(1),
            dims(2),
            dims(3),
            meter,
        );
        let (radius_top, radius) = dock.radii(ch, ui.card_radius, 0.0);

        gl.BindVertexArray(self.quad_vao);

        // No ambient shadow: the card's top edge is flush with the bar, and a
        // shadow spreading up over it is the seam the dock removes.
        // Card surface, then chip and meter on the border program's
        // rounded-fill mode. The overlay draws onto the display-encoded
        // output, so scene-linear conversion stays off.
        self.ui_fill_island(
            gl,
            projection,
            ui,
            cx,
            cy,
            cw,
            ch,
            radius,
            radius_top,
            ui.card,
            1.0,
            scene_linear,
        );
        if layout.chip_pill.2 > 0.0 {
            let (px, py, pw, ph) = layout.chip_pill;
            self.sysui_fill_rounded(gl, px, py, pw, ph, ui.chip_radius_for(ph), ui.chip);
        }
        let (tx, ty, tw, th) = layout.meter_track;
        self.sysui_fill_rounded(gl, tx, ty, tw, th, th * 0.5, ui.track);
        let (fx, fy, fw, fh) = layout.meter_fill;
        self.sysui_fill_rounded(gl, fx, fy, fw, fh, fh * 0.5, tone);

        // The ring is a circular rounded rect, so a theme whose surfaces are
        // squircles asks for none of it and relies on the shader's own rim.
        if ui.ring_alpha > 0.0 {
            // Hairline accent ring, matching the focused window's gradient.
            gl.UseProgram(self.gradient_border_program);
            self.set_projection_uniform(gl, self.gradient_border_uniforms.projection, projection);
            gl.Uniform1i(
                self.gradient_border_uniforms.scene_linear,
                i32::from(scene_linear),
            );
            let ring = ui.ring_width;
            let [ar, ag, ab, aa] = self.border_gradient_color_a;
            let [br, bg, bb, ba] = self.border_gradient_color_b;
            gl.Uniform1f(self.gradient_border_uniforms.border_width, ring);
            gl.Uniform4f(
                self.gradient_border_uniforms.color_a,
                ar,
                ag,
                ab,
                aa * ui.ring_alpha,
            );
            gl.Uniform4f(
                self.gradient_border_uniforms.color_b,
                br,
                bg,
                bb,
                ba * ui.ring_alpha,
            );
            gl.Uniform1f(
                self.gradient_border_uniforms.gradient_angle,
                self.border_gradient_angle.to_radians(),
            );
            // The ring follows the card: square across the top where the card
            // meets the bar, curved everywhere the card curves.
            let ring_top = if radius_top > 0.0 {
                radius_top + ring
            } else {
                0.0
            };
            gl.Uniform1f(self.gradient_border_uniforms.radius, radius + ring);
            gl.Uniform1f(self.gradient_border_uniforms.radius_top, ring_top);
            gl.Uniform2f(
                self.gradient_border_uniforms.size,
                cw + 2.0 * ring,
                ch + 2.0 * ring,
            );
            self.set_rect_uniform(
                gl,
                self.gradient_border_uniforms.rect,
                cx - ring,
                cy - ring,
                cw + 2.0 * ring,
                ch + 2.0 * ring,
            );
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
        }

        // Text sections.
        let text_rect = super::get_uniform_loc(gl, self.sysui_text_program, "u_rect");
        let text_proj = super::get_uniform_loc(gl, self.sysui_text_program, "u_projection");
        let text_tex = super::get_uniform_loc(gl, self.sysui_text_program, "u_texture");
        let text_opacity = super::get_uniform_loc(gl, self.sysui_text_program, "u_opacity");
        self.use_sysui_text_program(gl, scene_linear);
        gl.UniformMatrix4fv(text_proj, 1, ffi::FALSE as u8, projection.as_ptr());
        gl.Uniform1i(text_tex, 0);
        gl.Uniform1f(text_opacity, 1.0);
        gl.ActiveTexture(ffi::TEXTURE0);
        let positions = [layout.title, layout.chip_text, layout.labels, layout.values];
        for (slot, (_px, _py)) in positions.into_iter().enumerate() {
            let Some((tex, w, h)) = self.hud_textures[slot] else {
                continue;
            };
            let Some([px, py, tw, th]) = layout.text_quad(slot, w as f32, h as f32) else {
                continue;
            };
            gl.Uniform4f(text_rect, px, py, tw, th);
            gl.BindTexture(ffi::TEXTURE_2D, tex);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
        }

        gl.BindVertexArray(0);
        gl.UseProgram(0);
    }

    #[allow(unsafe_op_in_unsafe_fn)]
    /// Upload the shared system-panel sections when their contents change.
    unsafe fn update_system_ui_textures(
        &mut self,
        gl: &ffi::Gles2,
        overlay: &crate::backend::api::SystemUiOverlay,
    ) {
        if !self.sysui_text_dirty
            && !self.sysui_detail_dirty
            && !self.sysui_query.needs_scroll(overlay)
        {
            return;
        }
        let viewport = overlay.effective_viewport(self.screen_w as i32, self.screen_h as i32);
        let space = Self::panel_content_space(overlay);
        let viewport = space.map_or(viewport, |space| space.local_rect());
        let output_scale = space.map_or(1.0, |space| space.scale());
        let sections = panel_text::updates(
            overlay,
            viewport,
            output_scale,
            self.system_ui_row_icons.as_deref(),
            |path| self.system_ui_row_icon_cache.get(path).is_some(),
            (self.sysui_text_dirty, self.sysui_detail_dirty),
            &mut self.sysui_query,
        );
        for (slot, (pixels, w, h)) in sections {
            if let Some((old, _, _)) = self.sysui_textures[slot].take() {
                unsafe { gl.DeleteTextures(1, &old) };
            }
            if w == 0 || h == 0 {
                continue;
            }
            unsafe {
                let mut tex = 0;
                gl.GenTextures(1, &mut tex);
                gl.BindTexture(ffi::TEXTURE_2D, tex);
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
                gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
                gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);
                self.sysui_textures[slot] = Some((tex, w, h));
            }
        }
        self.sysui_text_dirty = false;
        self.sysui_detail_dirty = false;
    }

    /// Filled rounded rectangle through the border program (a border wider
    /// than the rect fills it). The program and projection must be bound.
    /// Capture a blurred copy of the frame for the frosted-glass panels to
    /// sample.
    ///
    /// Reads the bound delivery target for this draw — the common-linear FBO
    /// when `scene_linear`, otherwise `output_fbo` — so the glass shows the
    /// desktop in the same domain the panel will write into. No blur chain (a
    /// driver that refused the FBOs) leaves the backdrop unset and the panels
    /// fall back to flat translucent fills.
    pub(super) fn capture_glass_backdrop(
        &mut self,
        gl: &ffi::Gles2,
        palette: &UiPalette,
        _proj: &[f32; 16],
        scene_linear: bool,
    ) {
        self.glass_backdrop = None;
        self.glass_backdrop_linear = scene_linear;
        if palette.glass.is_none() || self.blur_fbos.is_empty() || self.scene_fbo == 0 {
            return;
        }
        let source_fbo = if scene_linear && self.linear_fbo != 0 {
            self.linear_fbo
        } else {
            self.output_fbo
        };
        self.blit_fbo(gl, source_fbo, self.scene_fbo, self.screen_w, self.screen_h);
        // Depth comes from the theme, not from the client blur dials: the
        // panels are blurred far past legibility of what is behind them
        // because that is what the material is, and a user who turned
        // `blur_strength` down for cost never asked the chrome to go flat.
        // X11's `capture_glass_backdrop` has always read the same field.
        let levels = palette
            .glass
            .map_or(1, |glass| glass.blur_levels as usize)
            .clamp(1, self.blur_fbos.len());
        self.run_blur_passes_levels(gl, self.scene_texture, None, levels);
        self.glass_backdrop =
            self.store_glass_backdrop(gl, self.blur_fbos[0].texture, scene_linear);
        // run_blur_passes leaves its last level bound; overlays keep drawing
        // into the same target they sampled.
        unsafe {
            gl.BindFramebuffer(ffi::FRAMEBUFFER, source_fbo);
            gl.Viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
        }
    }

    /// Copy a blurred frame into this domain's owned backdrop cache and return
    /// the texture the panels should sample.
    ///
    /// The copy is what makes two domains possible at once: `blur_fbos[0]` is
    /// rewritten by the next capture and by the client blur pass, while these
    /// half-res mirrors keep describing the frame they were taken from.
    ///
    /// Falls back to the source texture when no cache could be allocated — an
    /// aliased backdrop for the rest of this frame still beats no glass.
    fn store_glass_backdrop(
        &mut self,
        gl: &ffi::Gles2,
        blurred: u32,
        scene_linear: bool,
    ) -> Option<u32> {
        let (bw, bh) = match self.blur_fbos.first() {
            Some(level) => (level.width, level.height),
            None => return Some(blurred),
        };
        let index = super::glass_domain_index(scene_linear);
        unsafe {
            let (fbo, texture) = match self.glass_backdrop_caches[index].target {
                Some(target) => target,
                None => {
                    let target = if scene_linear {
                        // Linear-domain glass must keep headroom above SDR white;
                        // fall back to the encoded formats only if FP16 fails.
                        match super::create_fbo_texture_fp16(gl, bw, bh) {
                            Ok(target) => target,
                            Err(status) => {
                                log::warn!(
                                    "[udev/compositor] FP16 glass backdrop unavailable \
                                     (status=0x{status:x}); using encoded-domain storage"
                                );
                                if self.hdr_enabled {
                                    super::create_fbo_texture_10bit(gl, bw, bh)
                                } else {
                                    super::create_fbo_texture(gl, bw, bh)
                                }
                            }
                        }
                    } else if self.hdr_enabled {
                        super::create_fbo_texture_10bit(gl, bw, bh)
                    } else {
                        super::create_fbo_texture(gl, bw, bh)
                    };
                    self.glass_backdrop_caches[index].target = Some(target);
                    target
                }
            };

            // Same reusable read-framebuffer the temporal-blur history blit
            // uses: re-attaching a texture is cheap, gen/deleting an FBO every
            // frame is not.
            if self.blur_blit_src_fbo == 0 {
                gl.GenFramebuffers(1, &mut self.blur_blit_src_fbo);
            }
            gl.BindFramebuffer(ffi::READ_FRAMEBUFFER, self.blur_blit_src_fbo);
            gl.FramebufferTexture2D(
                ffi::READ_FRAMEBUFFER,
                ffi::COLOR_ATTACHMENT0,
                ffi::TEXTURE_2D,
                blurred,
                0,
            );
            gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, fbo);
            gl.BlitFramebuffer(
                0,
                0,
                bw as i32,
                bh as i32,
                0,
                0,
                bw as i32,
                bh as i32,
                ffi::COLOR_BUFFER_BIT,
                ffi::NEAREST,
            );
            self.glass_backdrop_caches[index].valid = true;
            Some(texture)
        }
    }

    /// Drop every cached glass backdrop. The next panel that needs one
    /// recaptures in its own domain; the storage itself is kept for reuse.
    pub(super) fn invalidate_glass_backdrop(&mut self) {
        self.glass_backdrop = None;
        for cache in &mut self.glass_backdrop_caches {
            cache.valid = false;
        }
    }

    /// Capture the backdrop unless this frame already has one in the requested
    /// color domain. Panels drawn back to back in the same domain share a
    /// single capture: re-blurring the whole screen per card would cost more
    /// than the parallax it buys, and the only thing the later cards miss is
    /// the earlier cards themselves.
    /// Where the compositor's own panels dock: under the status bar.
    ///
    /// The bar's class is matched against the tracked windows and its rect read
    /// from the scene laid out this frame. A bar that is hidden or on another
    /// output leaves the panels hanging from the top of the screen instead.
    fn island_dock(&self) -> IslandDock {
        self.island_dock_in([0.0, 0.0, self.screen_w as f32, self.screen_h as f32])
    }

    fn island_dock_in(&self, viewport: [f32; 4]) -> IslandDock {
        self.island_dock_in_space(viewport, None)
    }

    fn island_dock_in_space(
        &self,
        viewport: [f32; 4],
        space: Option<crate::backend::compositor_common::panel_scale::PanelSpace>,
    ) -> IslandDock {
        let cfg = crate::config::CONFIG.load();
        let bar_name = cfg.status_bar_name();
        let bar = self
            .prev_scene
            .iter()
            .filter(|&&(id, _, _, w, h)| {
                w > 0
                    && h > 0
                    && !bar_name.is_empty()
                    && self.windows.get(&id).is_some_and(|win| {
                        win.class_name == bar_name || win.class_name.contains(bar_name)
                    })
            })
            .filter_map(|&(_, x, y, w, h)| {
                clip_bar_to_viewport([x as f32, y as f32, w as f32, h as f32], viewport)
            })
            // Only bars intersecting this output remain. Prefer its topmost
            // segment if a client exposed more than one dock-like surface.
            .min_by(|left, right| left[1].total_cmp(&right[1]));
        match space {
            Some(space) => IslandDock::for_bar(
                bar.map(|rect| space.rect_to_local(rect)),
                space.local_rect(),
            ),
            None => IslandDock::for_bar(bar, viewport),
        }
    }

    pub(super) fn ensure_glass_backdrop(
        &mut self,
        gl: &ffi::Gles2,
        palette: &UiPalette,
        proj: &[f32; 16],
        scene_linear: bool,
    ) {
        if self.glass_backdrop.is_some() && self.glass_backdrop_linear == scene_linear {
            return;
        }
        // The other domain's capture may have run since this one was taken,
        // but each domain owns its copy: re-select a still-valid one instead
        // of blurring the whole screen again on every domain flip.
        let cache = &self.glass_backdrop_caches[super::glass_domain_index(scene_linear)];
        if cache.valid
            && let Some((_, texture)) = cache.target
        {
            self.glass_backdrop = Some(texture);
            self.glass_backdrop_linear = scene_linear;
            return;
        }
        self.capture_glass_backdrop(gl, palette, proj, scene_linear);
    }

    /// Draw one frosted-glass surface. Binds its own program, so callers that
    /// follow up with flat fills must re-bind the border program afterwards.
    #[allow(clippy::too_many_arguments)]
    unsafe fn glass_fill_rounded(
        &self,
        gl: &ffi::Gles2,
        proj: &[f32; 16],
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        r: f32,
        r_top: f32,
        tint: [f32; 4],
        alpha: f32,
        params: &crate::backend::compositor_common::ui_theme::GlassParams,
        scene_linear: bool,
        source: ChromeBackdrop,
        bar_frost: bool,
    ) {
        let (backdrop, upright, encoded) = match source {
            ChromeBackdrop::CachedGlass => {
                let Some(texture) = self.glass_backdrop else {
                    return;
                };
                (texture, false, !self.glass_backdrop_linear)
            }
            ChromeBackdrop::WindowStack(texture) => (texture, false, !scene_linear),
            ChromeBackdrop::FreshEncodedScene(texture) if !scene_linear => {
                (texture.get(), true, true)
            }
            ChromeBackdrop::FreshEncodedScene(_) => return,
        };
        unsafe {
            let u = &self.glass_uniforms;
            gl.UseProgram(self.glass_program);
            self.set_projection_uniform(gl, u.projection, proj);
            gl.ActiveTexture(ffi::TEXTURE0);
            gl.BindTexture(ffi::TEXTURE_2D, backdrop);
            gl.Uniform1i(u.backdrop, 0);
            gl.Uniform2f(u.screen_size, self.screen_w as f32, self.screen_h as f32);
            gl.Uniform4f(u.tint, tint[0], tint[1], tint[2], tint[3]);
            gl.Uniform2f(u.size, w, h);
            gl.Uniform1f(u.radius, r);
            gl.Uniform1f(u.radius_top, r_top);
            gl.Uniform1f(u.corner_exp, params.corner_exponent);
            gl.Uniform1f(u.saturation, params.saturation);
            gl.Uniform1f(u.luminance, params.luminance);
            gl.Uniform1f(u.bevel_width, params.bevel_width);
            gl.Uniform1f(u.refraction, params.refraction);
            gl.Uniform1f(u.rim_width, params.rim_width);
            gl.Uniform1f(u.rim_intensity, params.rim_intensity);
            gl.Uniform3f(
                u.rim_tint,
                params.rim_tint[0],
                params.rim_tint[1],
                params.rim_tint[2],
            );
            gl.Uniform1f(u.sheen, params.sheen);
            gl.Uniform1f(u.edge_shade, params.edge_shade);
            gl.Uniform1f(u.grain, params.grain);
            gl.Uniform1f(u.alpha, alpha.clamp(0.0, 1.0));
            gl.Uniform1i(u.scene_linear, i32::from(scene_linear));
            // The client-blur seed stays encoded whatever the frame's route;
            // the program decodes it itself when it lands in a linear target.
            gl.Uniform1i(u.backdrop_encoded, i32::from(encoded));
            gl.Uniform1f(u.bar_frost, if bar_frost { 1.0 } else { 0.0 });
            gl.Uniform1i(u.backdrop_upright, i32::from(upright));
            self.set_rect_uniform(gl, u.rect, x, y, w, h);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
        }
    }

    /// Card base fill for a self-drawn panel: frosted glass when the theme asks
    /// for it and a backdrop exists, otherwise the flat rounded fill.
    ///
    /// Leaves the border program bound with `proj` set, so the caller can keep
    /// filling chips, tracks and pills without re-binding.
    #[allow(clippy::too_many_arguments)]
    unsafe fn ui_fill_surface(
        &self,
        gl: &ffi::Gles2,
        proj: &[f32; 16],
        palette: &UiPalette,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        r: f32,
        surface: [f32; 4],
        alpha: f32,
        scene_linear: bool,
    ) {
        unsafe {
            self.ui_fill_island(
                gl,
                proj,
                palette,
                x,
                y,
                w,
                h,
                r,
                r,
                surface,
                alpha,
                scene_linear,
            )
        }
    }

    /// As [`Self::ui_fill_surface`], but the top two corners take their own
    /// radius. A docked panel passes zero so it merges with the bar above it.
    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn ui_fill_island(
        &self,
        gl: &ffi::Gles2,
        proj: &[f32; 16],
        palette: &UiPalette,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        r: f32,
        r_top: f32,
        surface: [f32; 4],
        alpha: f32,
        scene_linear: bool,
    ) {
        let surface =
            palette.readable_surface_fill(surface, scene_linear, self.glass_backdrop.is_some());
        unsafe {
            let drew_glass = match palette.glass {
                Some(params) if self.glass_backdrop.is_some() => {
                    self.glass_fill_rounded(
                        gl,
                        proj,
                        x,
                        y,
                        w,
                        h,
                        r,
                        r_top,
                        surface,
                        alpha,
                        &params,
                        scene_linear,
                        ChromeBackdrop::CachedGlass,
                        false,
                    );
                    true
                }
                _ => false,
            };
            gl.UseProgram(self.border_program);
            self.set_projection_uniform(gl, self.border_uniforms.projection, proj);
            gl.Uniform1i(self.border_uniforms.scene_linear, i32::from(scene_linear));
            if !drew_glass {
                self.sysui_fill_island(gl, x, y, w, h, r, r_top, UiPalette::faded(surface, alpha));
            }
        }
    }

    /// One window's border ring, drawn right after the window itself in the
    /// back-to-front scene pass so a window stacked above covers it (X11's
    /// order). Leaves the window program bound for the next window.
    /// Returns the extent needed to bound the ring away from a sampled interior.
    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_window_ring(
        &self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        (win_id, x, y, w, h): (u64, i32, i32, u32, u32),
        focused: Option<u64>,
        ordinary_borders: bool,
        focus_highlight_active: bool,
        scene_linear: bool,
        status_bar_name: &str,
    ) -> Option<f32> {
        let wt = self.windows.get(&win_id)?;
        unsafe {
            gl.UseProgram(self.border_program);
            self.set_projection_uniform(gl, self.border_uniforms.projection, projection);
            gl.Uniform1i(self.border_uniforms.scene_linear, i32::from(scene_linear));
            gl.BindVertexArray(self.quad_vao);
            let extent = self.draw_window_ring_inner(
                gl,
                projection,
                wt,
                (win_id, x, y, w, h),
                focused,
                ordinary_borders,
                focus_highlight_active,
                scene_linear,
                status_bar_name,
            );
            gl.UseProgram(self.program);
            extent
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_window_ring_inner(
        &self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        wt: &WindowState,
        (win_id, x, y, w, h): (u64, i32, i32, u32, u32),
        focused: Option<u64>,
        ordinary_borders: bool,
        focus_highlight_active: bool,
        scene_linear: bool,
        status_bar_name: &str,
    ) -> Option<f32> {
        unsafe {
            let is_focused = focused == Some(win_id);
            let attention_active_for_win =
                attention_signal_active(self.attention_animation_enabled, wt.is_urgent);
            // The bar is chrome and popups are unmanaged overlays: no ring.
            if !counts_for_smart_borders(
                &wt.class_name,
                status_bar_name,
                self.is_unmanaged_overlay(win_id),
            ) {
                return None;
            }

            let fade = wt.fade_opacity;
            if fade <= 0.0 {
                return None;
            }

            let radius = self.window_draw_radius(wt);

            let anim = self.window_animation_frame_for(wt);
            let (draw_x, draw_y, draw_w, draw_h) =
                anim.draw_rect(x as f32, y as f32, w as f32, h as f32);

            // Focus pulse, attention pulse, PiP frame, focused and
            // unfocused ring: the shared table both backends draw from.
            let focus_highlight_progress = focus_highlight_active
                .then_some(self.focus_highlight_start)
                .flatten()
                .filter(|&(hw, _)| hw == win_id)
                .map(|(_, start)| {
                    start.elapsed().as_millis() as f32
                        / self.focus_highlight_duration_ms.max(1) as f32
                });
            // An attention border is an accessibility/status signal,
            // not ordinary decoration: it survives ordinary borders
            // being off, without enabling them for unrelated windows.
            let attention = attention_active_for_win.then(|| {
                attention_border_style(
                    self.attention_color,
                    self.compositor_start_time.elapsed().as_secs_f32(),
                    1.0,
                    self.border_enabled,
                    self.border_width,
                )
            });
            let style = window_border_style(&WindowBorderInputs {
                is_focused,
                is_pip: wt.is_pip,
                focus_highlight_progress,
                attention,
                // Ordinary fullscreen borders lie outside the client. On
                // adjacent outputs that would paint a strip on another head.
                // PiP and attention remain independent signal paths.
                ordinary_enabled: ordinary_borders && !wt.is_fullscreen,
                ordinary_width: self.border_width,
                focused_color: self.border_color_focused,
                unfocused_color: self.border_color_unfocused,
                highlight_color: self.focus_highlight_color,
                pip_color: self.pip_border_color,
                pip_width: self.pip_border_width,
            })?;
            let border_color = [
                style.color[0],
                style.color[1],
                style.color[2],
                style.color[3] * fade,
            ];
            let border_width = style.width;

            let bdr_x = draw_x - border_width;
            let bdr_y = draw_y - border_width;
            let bdr_w = draw_w + 2.0 * border_width;
            let bdr_h = draw_h + 2.0 * border_width;

            // Concentric corners: the ring's inner edge sits border_width
            // inside the outer rect, so the outer radius must be
            // radius + border_width for the inner curve to match the
            // window's radius (no wedge gap at corners).
            let outer_radius = if radius > 0.0 {
                radius + border_width
            } else {
                0.0
            };

            if let Some([[ar, ag, ab, aa], [br, bg, bb, ba]]) = style.gradient_colors(
                self.border_gradient_enabled,
                self.border_gradient_color_a,
                self.border_gradient_color_b,
                self.focus_highlight_color,
            ) {
                let angle = (self.border_gradient_angle
                    + self.border_gradient_speed
                        * self.compositor_start_time.elapsed().as_secs_f32())
                .to_radians();
                gl.UseProgram(self.gradient_border_program);
                self.set_projection_uniform(
                    gl,
                    self.gradient_border_uniforms.projection,
                    projection,
                );
                gl.Uniform1i(
                    self.gradient_border_uniforms.scene_linear,
                    i32::from(scene_linear),
                );
                gl.Uniform4f(self.gradient_border_uniforms.color_a, ar, ag, ab, aa * fade);
                gl.Uniform4f(self.gradient_border_uniforms.color_b, br, bg, bb, ba * fade);
                gl.Uniform1f(self.gradient_border_uniforms.gradient_angle, angle);
                gl.Uniform1f(self.gradient_border_uniforms.border_width, border_width);
                gl.Uniform1f(self.gradient_border_uniforms.radius, outer_radius);
                gl.Uniform1f(self.gradient_border_uniforms.radius_top, outer_radius);
                gl.Uniform2f(self.gradient_border_uniforms.size, bdr_w, bdr_h);
                self.set_rect_uniform(
                    gl,
                    self.gradient_border_uniforms.rect,
                    bdr_x,
                    bdr_y,
                    bdr_w,
                    bdr_h,
                );
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, CLIENT_RING.0, CLIENT_RING.1);
                // Restore the flat border program; its projection and
                // scene_linear uniforms are per-program state and stay
                // valid from the pre-loop setup.
                gl.UseProgram(self.border_program);
            } else {
                gl.Uniform4f(
                    self.border_uniforms.border_color,
                    border_color[0],
                    border_color[1],
                    border_color[2],
                    border_color[3],
                );
                gl.Uniform1f(self.border_uniforms.border_width, border_width);
                gl.Uniform1f(self.border_uniforms.radius, outer_radius);
                gl.Uniform1f(self.border_uniforms.radius_top, outer_radius);
                gl.Uniform2f(self.border_uniforms.size, bdr_w, bdr_h);
                self.set_rect_uniform(gl, self.border_uniforms.rect, bdr_x, bdr_y, bdr_w, bdr_h);

                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, CLIENT_RING.0, CLIENT_RING.1);
            }
            Some(outer_radius.max(border_width))
        }
    }

    /// Bind the system-UI scrim program for a draw into a target of the given
    /// domain (program state, so every bind sets it).
    unsafe fn use_hud_program(&self, gl: &ffi::Gles2, scene_linear: bool) {
        unsafe {
            gl.UseProgram(self.hud_program);
            gl.Uniform1i(self.hud_scene_linear, i32::from(scene_linear));
        }
    }

    /// Bind the shared UI text program for a draw into a target of the given
    /// domain. Every bind goes through here: the domain uniform is program
    /// state, so a draw that skipped it would inherit the previous caller's.
    pub(super) unsafe fn use_sysui_text_program(&self, gl: &ffi::Gles2, scene_linear: bool) {
        unsafe {
            gl.UseProgram(self.sysui_text_program);
            gl.Uniform1i(self.sysui_text_scene_linear, i32::from(scene_linear));
        }
    }

    unsafe fn sysui_apply_list_clip(
        &self,
        gl: &ffi::Gles2,
        clip: Option<[f32; 4]>,
        previous: [i32; 4],
        previous_enabled: bool,
    ) {
        unsafe {
            if let Some(clip) = clip {
                let [x, y, w, h] = panel::list_scissor(
                    clip,
                    self.screen_w,
                    self.screen_h,
                    previous_enabled.then_some(previous),
                );
                gl.Enable(ffi::SCISSOR_TEST);
                gl.Scissor(x, y, w, h);
            } else {
                gl.Scissor(previous[0], previous[1], previous[2], previous[3]);
                if previous_enabled {
                    gl.Enable(ffi::SCISSOR_TEST);
                } else {
                    gl.Disable(ffi::SCISSOR_TEST);
                }
            }
        }
    }

    /// The border program and panel projection must already be bound.
    pub(super) unsafe fn paint_panel_control(&self, gl: &ffi::Gles2, control: panel::Control) {
        unsafe {
            let [x, y, w, h] = control.rect;
            self.sysui_fill_rounded(gl, x, y, w, h, control.radius, control.fill);
            if let Some(stroke) = control.stroke {
                self.sysui_stroke_rounded(gl, x, y, w, h, control.radius, 1.0, stroke);
            }
        }
    }

    pub(super) unsafe fn sysui_fill_rounded(
        &self,
        gl: &ffi::Gles2,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        r: f32,
        color: [f32; 4],
    ) {
        unsafe { self.sysui_fill_island(gl, x, y, w, h, r, r, color) }
    }

    /// As [`Self::sysui_fill_rounded`], but the top two corners take their own
    /// radius so a docked panel meets the bar with a straight edge.
    #[allow(clippy::too_many_arguments)]
    unsafe fn sysui_fill_island(
        &self,
        gl: &ffi::Gles2,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        r_bottom: f32,
        r_top: f32,
        color: [f32; 4],
    ) {
        unsafe {
            gl.Uniform1f(self.border_uniforms.border_width, w.max(h));
            gl.Uniform4f(
                self.border_uniforms.border_color,
                color[0],
                color[1],
                color[2],
                color[3],
            );
            gl.Uniform1f(self.border_uniforms.radius, r_bottom);
            gl.Uniform1f(self.border_uniforms.radius_top, r_top);
            gl.Uniform2f(self.border_uniforms.size, w, h);
            self.set_rect_uniform(gl, self.border_uniforms.rect, x, y, w, h);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
        }
    }

    /// Rounded outline through the border program: the line-drawn boxes the
    /// layout thumbnails are made of. The program and projection must be
    /// bound.
    #[allow(clippy::too_many_arguments)]
    unsafe fn sysui_stroke_rounded(
        &self,
        gl: &ffi::Gles2,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        r: f32,
        width: f32,
        color: [f32; 4],
    ) {
        unsafe {
            gl.Uniform1f(self.border_uniforms.border_width, width);
            gl.Uniform4f(
                self.border_uniforms.border_color,
                color[0],
                color[1],
                color[2],
                color[3],
            );
            gl.Uniform1f(self.border_uniforms.radius, r);
            gl.Uniform1f(self.border_uniforms.radius_top, r);
            gl.Uniform2f(self.border_uniforms.size, w, h);
            self.set_rect_uniform(gl, self.border_uniforms.rect, x, y, w, h);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
        }
    }

    /// The scrim fade-in envelope for the system-UI panels that draw their
    /// own card — the layout filmstrip and the tags grid. They never run the
    /// docked card's geometry spring, so this advances the system-UI island
    /// toward the panel's own size purely as a timer and dims the scrim with
    /// the card's [`open_envelope`] curve: opened² of the spring's travel.
    ///
    /// Every appearance fades in from the seed, including a direct swap from
    /// the other panel: `set_system_ui` closes the island as an overlay
    /// appears or vanishes, and zeroes `system_ui_width_floor` whenever the
    /// overlay's identity or viewport changes. Only the docked list card
    /// otherwise writes that floor, so a zero on this path means the panel
    /// was just swapped in and the spring is closed to restart the fade;
    /// the panel's own width then stands in the floor as the
    /// not-the-first-frame marker until the next identity change clears it.
    /// Closing stays instant — there is no fade-out anywhere by design. As
    /// with the card, the spring has to keep asking for frames until it
    /// settles; with motion off it snaps to target and the envelope is
    /// exactly 1.0 — the old instant scrim.
    fn overlay_scrim_envelope(&mut self, panel_w: f32, panel_h: f32) -> f32 {
        if self.system_ui_width_floor == 0.0 {
            self.system_ui_island.close();
        }
        self.system_ui_width_floor = panel_w;
        let motion_enabled = crate::config::CONFIG.load().motion_enabled();
        let (w, _) = self.system_ui_island.advance_with_motion(
            std::time::Instant::now(),
            panel_w,
            panel_h,
            motion_enabled,
        );
        // Unlike the OSD, a modal panel only redraws when something asks it
        // to, so the spring has to keep asking until it settles.
        if self.system_ui_island.animating(panel_w, panel_h) {
            self.needs_render = true;
        }
        open_envelope(w, panel_w)
    }

    /// The layout picker: a strip of 35mm film across the panel, one cell per
    /// layout, each holding a line-drawn thumbnail of what that layout does
    /// with a screenful of windows. The selected cell lifts out of the strip
    /// and the countdown under it shows how long until it commits itself.
    unsafe fn render_layout_filmstrip(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        strip: &crate::backend::api::LayoutFilmstrip,
        viewport: [f32; 4],
        scene_linear: bool,
    ) {
        use crate::backend::compositor_common::layout_strip as film;

        let ui = ui_theme::palette();
        let [viewport_x, viewport_y, viewport_w, viewport_h] = viewport;
        let geometry = film::picker_geometry(viewport, strip.cells.len(), strip.selected);
        let [panel_x, panel_y, panel_w, panel_h] = geometry.panel;
        let accent = self.border_gradient_color_a;
        let scrim_a = self.overlay_scrim_envelope(panel_w, panel_h);

        unsafe {
            gl.BindVertexArray(self.quad_vao);

            // Scrim: dim the desktop the strip is describing, fading in with
            // the open envelope rather than snapping to full alpha.
            let rect = super::get_uniform_loc(gl, self.hud_program, "u_rect");
            let proj = super::get_uniform_loc(gl, self.hud_program, "u_projection");
            let bg = super::get_uniform_loc(gl, self.hud_program, "u_bg_color");
            let size = super::get_uniform_loc(gl, self.hud_program, "u_size");
            let scrim = UiPalette::faded(ui.scrim, scrim_a);
            self.use_hud_program(gl, scene_linear);
            gl.UniformMatrix4fv(proj, 1, ffi::FALSE as u8, projection.as_ptr());
            gl.Uniform4f(bg, scrim[0], scrim[1], scrim[2], scrim[3]);
            gl.Uniform2f(size, viewport_w, viewport_h);
            gl.Uniform4f(rect, viewport_x, viewport_y, viewport_w, viewport_h);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
        }

        self.capture_glass_backdrop(gl, ui, projection, scene_linear);

        unsafe {
            // Drop shadow, then the card.
            gl.BindVertexArray(self.quad_vao);
            gl.UseProgram(self.shadow_program);
            self.set_projection_uniform(gl, self.shadow_uniforms.projection, projection);
            let spread = ui.spread(48.0);
            gl.Uniform1f(self.shadow_uniforms.spread, spread);
            gl.Uniform4f(
                self.shadow_uniforms.shadow_color,
                ui.shadow[0],
                ui.shadow[1],
                ui.shadow[2],
                ui.shadow[3],
            );
            gl.Uniform1f(
                self.shadow_uniforms.radius,
                film::panel_radius(panel_w, panel_h),
            );
            gl.Uniform2f(self.shadow_uniforms.size, panel_w, panel_h);
            self.set_rect_uniform(
                gl,
                self.shadow_uniforms.rect,
                panel_x - spread,
                panel_y - spread + 14.0,
                panel_w + 2.0 * spread,
                panel_h + 2.0 * spread,
            );
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);

            self.ui_fill_surface(
                gl,
                projection,
                ui,
                panel_x,
                panel_y,
                panel_w,
                panel_h,
                film::panel_radius(panel_w, panel_h),
                ui.panel,
                1.0,
                scene_linear,
            );

            // The film base: the palette's recessed tone, which reads darker
            // than the card under a light theme and lighter under a dark one —
            // either way as a band lying in the panel rather than on it.
            let [sx, sy, sw, sh] = geometry.strip;
            let base = ui.track;
            self.sysui_fill_rounded(gl, sx - 4.0, sy, sw + 8.0, sh, 4.0, base);

            let line = UiPalette::ink(ui.item_ink, 0.72);
            let dim_line = UiPalette::ink(ui.hint_ink, 0.55);
            let bar_line = UiPalette::ink(ui.hint_ink, 0.4);
            // The perforation is punched back to the card's own tone, so the
            // holes read as gaps in the film rather than marks on it.
            let hole = UiPalette::faded(ui.panel, 1.0);

            for (index, cell) in geometry.visible_cells() {
                let selected = index == strip.selected;
                let scale = if selected {
                    film::selected_scale(cell.cell)
                } else {
                    1.0
                };
                let pivot = film::center(cell.cell);
                let cell_rect = film::scaled_about(cell.cell, pivot, scale);
                let frame = film::scaled_about(cell.frame, pivot, scale);
                let cr = film::cell_radius(cell_rect[2], cell_rect[3]);
                let wr = film::window_radius(frame[2], frame[3]);
                let lw = film::line_width(frame[2], frame[3]);

                self.sysui_fill_rounded(
                    gl,
                    cell_rect[0],
                    cell_rect[1],
                    cell_rect[2],
                    cell_rect[3],
                    cr,
                    if selected {
                        UiPalette::faded(ui.chip, 1.0)
                    } else {
                        UiPalette::faded(ui.chip, 0.7)
                    },
                );
                let ink = if selected { line } else { dim_line };
                self.sysui_stroke_rounded(
                    gl,
                    frame[0],
                    frame[1],
                    frame[2],
                    frame[3],
                    wr,
                    lw * scale,
                    UiPalette::faded(ink, 0.6),
                );

                let Some(content) = strip.cells.get(index) else {
                    continue;
                };
                // A rule across the top stands in for the status bar, which is
                // what tells Monocle and Fullscreen apart.
                if content.shows_bar {
                    let bar_h = (frame[3] * 0.08).max(1.0);
                    self.sysui_fill_rounded(
                        gl,
                        frame[0],
                        frame[1] + bar_h,
                        frame[2],
                        lw,
                        0.0,
                        if selected { ink } else { bar_line },
                    );
                }
                for window in &content.windows {
                    let rect = film::window_rect(frame, *window);
                    self.sysui_stroke_rounded(
                        gl,
                        rect[0],
                        rect[1],
                        rect[2],
                        rect[3],
                        film::window_radius(rect[2], rect[3]),
                        film::line_width(rect[2], rect[3]) * scale,
                        ink,
                    );
                }

                if selected {
                    // The gate: an accent ring around the frame being shown.
                    self.sysui_stroke_rounded(
                        gl,
                        cell_rect[0] - 2.0,
                        cell_rect[1] - 2.0,
                        cell_rect[2] + 4.0,
                        cell_rect[3] + 4.0,
                        cr + lw.min(2.0),
                        1.8,
                        [accent[0], accent[1], accent[2], 0.95],
                    );
                }
            }

            // Perforation last, so it punches through the cells it crosses.
            for [hx, hy, hw, hh] in &geometry.sprockets {
                self.sysui_fill_rounded(gl, *hx, *hy, *hw, *hh, hh * 0.4, hole);
            }

            // Countdown to the automatic commit.
            let [cx, cy, cw, ch] = geometry.countdown;
            self.sysui_fill_rounded(
                gl,
                cx,
                cy,
                cw,
                ch,
                ch * 0.5,
                UiPalette::faded(ui.track, 0.8),
            );
            let [fx, fy, fw, fh] = crate::backend::compositor_common::layout_strip::countdown_fill(
                geometry.countdown,
                strip.countdown,
            );
            if fw > 1.0 {
                self.sysui_fill_rounded(
                    gl,
                    fx,
                    fy,
                    fw,
                    fh,
                    ch * 0.5,
                    [accent[0], accent[1], accent[2], 0.9],
                );
            }

            // Title, the selected layout's name centred under the strip, and
            // the footer hint.
            let text_rect = super::get_uniform_loc(gl, self.sysui_text_program, "u_rect");
            let text_proj = super::get_uniform_loc(gl, self.sysui_text_program, "u_projection");
            let text_tex = super::get_uniform_loc(gl, self.sysui_text_program, "u_texture");
            let text_opacity = super::get_uniform_loc(gl, self.sysui_text_program, "u_opacity");
            self.use_sysui_text_program(gl, scene_linear);
            gl.UniformMatrix4fv(text_proj, 1, ffi::FALSE as u8, projection.as_ptr());
            gl.Uniform1i(text_tex, 0);
            gl.Uniform1f(text_opacity, 1.0);
            gl.ActiveTexture(ffi::TEXTURE0);
            let caption = geometry.caption_center;
            for (slot, pos) in [
                (0usize, Some(geometry.title)),
                (2, None),
                (3, Some(geometry.hint)),
            ] {
                let Some((tex, w, h)) = self.sysui_textures[slot] else {
                    continue;
                };
                let (tx, ty) = match pos {
                    Some([x, y]) => (x, y),
                    // The caption is centred on the strip rather than aligned
                    // to the panel's text column.
                    None => (caption[0] - w as f32 * 0.5, caption[1] - h as f32 * 0.5),
                };
                gl.Uniform4f(text_rect, tx, ty, w as f32, h as f32);
                gl.BindTexture(ffi::TEXTURE_2D, tex);
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            }
            gl.BindVertexArray(0);
            gl.UseProgram(0);
        }
    }

    /// The tags overview: one cell per tag of the selected monitor, each with
    /// the tag's number and a line-drawn wireframe of its windows, back to
    /// front. The selected cell lifts out of the grid; tags currently on
    /// screen carry a persistent accent frame inside the cell, kept distinct
    /// from the selection gate around it.
    unsafe fn render_tags_grid(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        grid: &crate::backend::api::TagsGrid,
        viewport: [f32; 4],
        scene_linear: bool,
    ) {
        use crate::backend::compositor_common::layout_strip as film;
        use crate::backend::compositor_common::tags_grid as grid_layout;

        let ui = ui_theme::palette();
        let [viewport_x, viewport_y, viewport_w, viewport_h] = viewport;
        let geometry = grid_layout::grid_geometry(viewport, grid.cells.len(), grid.cols);
        let [panel_x, panel_y, panel_w, panel_h] = geometry.panel;
        let accent = self.border_gradient_color_a;
        let drag_target = grid.drag.as_ref().and_then(|drag| drag.target);
        let scrim_a = self.overlay_scrim_envelope(panel_w, panel_h);

        // The panel repaints on every rendered frame while it is up — the
        // backend forces a redraw on every pointer motion, and dragging is
        // this overlay's primary interaction — so the cell labels are baked
        // per key, not per frame. The key carries every input their pixels
        // depend on: `sysui_text_dirty` cannot be the trigger here because
        // `update_system_ui_textures` consumes it before the grid draws.
        let config = crate::config::CONFIG.load();
        let description = config.system_ui_font();
        let text_size = crate::backend::compositor_font::ui_font_pixel_size(description);
        let style = geometry.label_style(description, text_size, ui);
        let drawn = grid.cells.len().min(geometry.cells.len());
        let cells = &grid.cells[..drawn];
        if !self.tags_grid_labels_key.matches(style, cells) {
            unsafe { self.clear_tags_grid_labels(gl) };
            let mut baked = 0usize;
            for (index, content) in cells.iter().enumerate() {
                let text = style.text(content);
                if let Some((tex, w, h)) = unsafe {
                    rasterize_toast_text(gl, &text, description, style.size, style.ink(content))
                } {
                    self.tags_grid_labels.push((index, tex, w, h));
                    baked += 1;
                }
            }
            // Only a complete set is worth remembering. A cell whose raster
            // came back empty is retried next frame — the cleared key already
            // matches nothing — rather than cached as permanently unlabeled.
            if baked == drawn {
                self.tags_grid_labels_key.refresh(style, cells);
            }
        }

        unsafe {
            gl.BindVertexArray(self.quad_vao);

            // Scrim: dim the desktop the grid is describing, fading in with
            // the open envelope rather than snapping to full alpha.
            let rect = super::get_uniform_loc(gl, self.hud_program, "u_rect");
            let proj = super::get_uniform_loc(gl, self.hud_program, "u_projection");
            let bg = super::get_uniform_loc(gl, self.hud_program, "u_bg_color");
            let size = super::get_uniform_loc(gl, self.hud_program, "u_size");
            let scrim = UiPalette::faded(ui.scrim, scrim_a);
            self.use_hud_program(gl, scene_linear);
            gl.UniformMatrix4fv(proj, 1, ffi::FALSE as u8, projection.as_ptr());
            gl.Uniform4f(bg, scrim[0], scrim[1], scrim[2], scrim[3]);
            gl.Uniform2f(size, viewport_w, viewport_h);
            gl.Uniform4f(rect, viewport_x, viewport_y, viewport_w, viewport_h);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
        }

        self.capture_glass_backdrop(gl, ui, projection, scene_linear);

        unsafe {
            // Drop shadow, then the card.
            gl.BindVertexArray(self.quad_vao);
            gl.UseProgram(self.shadow_program);
            self.set_projection_uniform(gl, self.shadow_uniforms.projection, projection);
            let spread = ui.spread(48.0);
            gl.Uniform1f(self.shadow_uniforms.spread, spread);
            gl.Uniform4f(
                self.shadow_uniforms.shadow_color,
                ui.shadow[0],
                ui.shadow[1],
                ui.shadow[2],
                ui.shadow[3],
            );
            gl.Uniform1f(
                self.shadow_uniforms.radius,
                film::panel_radius(panel_w, panel_h),
            );
            gl.Uniform2f(self.shadow_uniforms.size, panel_w, panel_h);
            self.set_rect_uniform(
                gl,
                self.shadow_uniforms.rect,
                panel_x - spread,
                panel_y - spread + 14.0,
                panel_w + 2.0 * spread,
                panel_h + 2.0 * spread,
            );
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);

            self.ui_fill_surface(
                gl,
                projection,
                ui,
                panel_x,
                panel_y,
                panel_w,
                panel_h,
                film::panel_radius(panel_w, panel_h),
                ui.panel,
                1.0,
                scene_linear,
            );

            let line = UiPalette::ink(ui.item_ink, 0.72);
            let dim_line = UiPalette::ink(ui.hint_ink, 0.55);

            for (index, cell) in geometry.cells.iter().enumerate() {
                let selected = grid.highlights(index);
                let scale = if selected {
                    grid_layout::selected_scale(cell.cell)
                } else {
                    1.0
                };
                let (cell_rect, frame) = grid_layout::presented_cell(cell, selected);
                let cr = film::cell_radius(cell_rect[2], cell_rect[3]);
                let lw = film::line_width(frame[2], frame[3]);

                let Some(content) = grid.cells.get(index) else {
                    continue;
                };
                self.sysui_fill_rounded(
                    gl,
                    cell_rect[0],
                    cell_rect[1],
                    cell_rect[2],
                    cell_rect[3],
                    cr,
                    grid_layout::cell_fill(content, ui, accent, selected),
                );
                // Occupied tags (minimized windows included) draw in the
                // bright ink; empty ones sit back in the dim tone.
                let ink = if content.occupied && content.summary.matches != Some(0) {
                    line
                } else {
                    dim_line
                };
                let live = grid.live_for_cell(index);
                if let Some(live) = live {
                    // The on-screen tag's cell swaps its wireframes for the
                    // windows' own textures, scaled into the same rectangles.
                    self.render_tags_grid_live_cell(
                        gl,
                        projection,
                        frame,
                        live,
                        ink,
                        scale,
                        scene_linear,
                    );
                }
                if live.is_none() {
                    for window in &content.windows {
                        let rect = film::window_rect(frame, *window);
                        self.paint_panel_control(
                            gl,
                            grid_layout::silhouette(rect, ink, accent, selected),
                        );
                    }
                }

                if content.urgent {
                    // The attention dot at the label band's right end, in the
                    // same `attention_color` the urgent window's own border
                    // breathes in, so grid and frame agree about the signal.
                    let badge = grid_layout::urgent_badge_rect(cell_rect, scale);
                    self.sysui_fill_rounded(
                        gl,
                        badge[0],
                        badge[1],
                        badge[2],
                        badge[3],
                        badge[2] * 0.5,
                        self.attention_color,
                    );
                }
                if content.active {
                    // The persistent "on screen now" marker, inside the cell
                    // so the selection gate outside it stays readable when a
                    // tag is both current and highlighted.
                    self.sysui_stroke_rounded(
                        gl,
                        cell_rect[0] + 2.0,
                        cell_rect[1] + 2.0,
                        cell_rect[2] - 4.0,
                        cell_rect[3] - 4.0,
                        cr,
                        1.6,
                        [accent[0], accent[1], accent[2], 0.75],
                    );
                    let width = (cell_rect[2] * 0.22)
                        .clamp(8., 38.)
                        .min(cell_rect[2] - 4.)
                        .max(0.);
                    self.sysui_fill_rounded(
                        gl,
                        cell_rect[0] + (cell_rect[2] - width) * 0.5,
                        cell_rect[1] + cell_rect[3] - 5.,
                        width,
                        2.,
                        1.,
                        accent,
                    );
                }
                if selected || drag_target == Some(index) {
                    // The destination keeps a stronger ring while a window is held.
                    self.sysui_stroke_rounded(
                        gl,
                        cell_rect[0] - 2.0,
                        cell_rect[1] - 2.0,
                        cell_rect[2] + 4.0,
                        cell_rect[3] + 4.0,
                        cr + lw.min(2.0),
                        if drag_target == Some(index) { 2.6 } else { 1.8 },
                        [accent[0], accent[1], accent[2], 0.95],
                    );
                }
            }

            if let Some((source, destination)) = grid_layout::drag_frames(grid, &geometry) {
                if let Some(rect) = destination {
                    if let Some(window) = grid_layout::drag_preview(grid)
                        && self.windows.get(&window.raw()).is_some_and(|window| {
                            !window.fading_out
                                && !window.is_genie_minimizing
                                && !window.is_genie_restoring
                                && window.gl_texture.is_some()
                        })
                    {
                        let live = crate::backend::api::LiveTagsCell {
                            cell: 0,
                            windows: vec![(window, [0., 0., 1., 1.])],
                        };
                        self.render_tags_grid_live_cell(
                            gl,
                            projection,
                            rect,
                            &live,
                            line,
                            1.,
                            scene_linear,
                        );
                    }
                }
                self.sysui_stroke_rounded(
                    gl,
                    source[0],
                    source[1],
                    source[2],
                    source[3],
                    film::window_radius(source[2], source[3]),
                    1.8,
                    UiPalette::faded(accent, 0.85),
                );
                if let Some(rect) = destination {
                    self.sysui_stroke_rounded(
                        gl,
                        rect[0],
                        rect[1],
                        rect[2],
                        rect[3],
                        film::window_radius(rect[2], rect[3]),
                        2.2,
                        accent,
                    );
                }
            }

            // Tag numbers ride their cell's presentation scale, so the
            // selected cell's lift does not leave its label behind.
            let text_rect = super::get_uniform_loc(gl, self.sysui_text_program, "u_rect");
            let text_proj = super::get_uniform_loc(gl, self.sysui_text_program, "u_projection");
            let text_tex = super::get_uniform_loc(gl, self.sysui_text_program, "u_texture");
            let text_opacity = super::get_uniform_loc(gl, self.sysui_text_program, "u_opacity");
            self.use_sysui_text_program(gl, scene_linear);
            gl.UniformMatrix4fv(text_proj, 1, ffi::FALSE as u8, projection.as_ptr());
            gl.Uniform1i(text_tex, 0);
            gl.Uniform1f(text_opacity, 1.0);
            gl.ActiveTexture(ffi::TEXTURE0);
            for (index, tex, w, h) in &self.tags_grid_labels {
                let Some(cell) = geometry.cells.get(*index) else {
                    continue;
                };
                let scale = if grid.highlights(*index) {
                    grid_layout::selected_scale(cell.cell)
                } else {
                    1.0
                };
                let (cell_rect, _) = grid_layout::presented_cell(cell, scale > 1.);
                let [tx, ty] = grid_layout::label_origin(cell, cell_rect, scale).map(f32::round);
                let max_w = grid_layout::label_max_width(cell_rect, scale);
                gl.Uniform4f(text_rect, tx, ty, (*w as f32).min(max_w), *h as f32);
                gl.BindTexture(ffi::TEXTURE_2D, *tex);
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            }

            // Title, the highlighted tag's name centred under the grid, and
            // the footer hint.
            let caption = geometry.caption_center;
            for (slot, pos) in [
                (0usize, Some(geometry.title)),
                (2, None),
                (3, Some(geometry.hint)),
            ] {
                let Some((tex, w, h)) = self.sysui_textures[slot] else {
                    continue;
                };
                let (tx, ty) = match pos {
                    Some([x, y]) => (x, y),
                    // The caption is centred on the grid rather than aligned
                    // to the panel's text column.
                    None => (
                        (caption[0] - w as f32 * 0.5).round(),
                        (caption[1] - h as f32 * 0.5).round(),
                    ),
                };
                gl.Uniform4f(text_rect, tx, ty, w as f32, h as f32);
                gl.BindTexture(ffi::TEXTURE_2D, tex);
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            }
            gl.BindVertexArray(0);
            gl.UseProgram(0);
        }
    }

    /// Delete the cached tag-number labels and forget the key they were baked
    /// for. Requires a current GL context; every caller runs inside the render
    /// pass. The key is cleared with the textures so the pair can never
    /// disagree about what is on the GPU.
    pub(crate) unsafe fn clear_tags_grid_labels(&mut self, gl: &ffi::Gles2) {
        for (_, texture, _, _) in self.tags_grid_labels.drain(..) {
            if texture != 0 {
                unsafe { gl.DeleteTextures(1, &texture) };
            }
        }
        self.tags_grid_labels_key.forget();
    }

    /// Delete the wallpaper picker's side-preview texture, if one is
    /// uploaded. Requires a current GL context; every caller runs inside the
    /// render pass, which is where the texture's lifetime is tied to the
    /// payload that requested it.
    pub(crate) unsafe fn clear_system_ui_preview(&mut self, gl: &ffi::Gles2) {
        if let Some((_, texture, _, _)) = self.system_ui_preview.take()
            && texture != 0
        {
            unsafe { gl.DeleteTextures(1, &texture) };
        }
    }

    /// Poll the row-icon pipeline: delete the textures a GL-less path retired,
    /// then upload whatever the decode workers delivered. The workers send
    /// over a channel, so nothing here ever blocks the frame; an upload the GL
    /// side refuses joins the remembered misses rather than retrying forever.
    pub(crate) unsafe fn poll_system_ui_row_icons(&mut self, gl: &ffi::Gles2) {
        for texture in self.retired_system_ui_row_icons.drain(..) {
            if texture != 0 {
                unsafe { gl.DeleteTextures(1, &texture) };
            }
        }
        let mut landed = false;
        for (path, data) in self.system_ui_row_icon_cache.drain_completed() {
            let uploaded = if data.rgba.is_empty() || data.width == 0 || data.height == 0 {
                None
            } else {
                unsafe {
                    let mut tex: u32 = 0;
                    gl.GenTextures(1, &mut tex);
                    if tex != 0 {
                        gl.BindTexture(ffi::TEXTURE_2D, tex);
                        gl.TexImage2D(
                            ffi::TEXTURE_2D,
                            0,
                            ffi::RGBA8 as i32,
                            data.width as i32,
                            data.height as i32,
                            0,
                            ffi::RGBA,
                            ffi::UNSIGNED_BYTE,
                            data.rgba.as_ptr() as *const _,
                        );
                        for filter in [ffi::TEXTURE_MIN_FILTER, ffi::TEXTURE_MAG_FILTER] {
                            gl.TexParameteri(ffi::TEXTURE_2D, filter, ffi::LINEAR as i32);
                        }
                        for wrap in [ffi::TEXTURE_WRAP_S, ffi::TEXTURE_WRAP_T] {
                            gl.TexParameteri(ffi::TEXTURE_2D, wrap, ffi::CLAMP_TO_EDGE as i32);
                        }
                        gl.BindTexture(ffi::TEXTURE_2D, 0);
                        Some(tex)
                    } else {
                        None
                    }
                }
            };
            match uploaded {
                Some(texture) => {
                    // An insert past the cache cap evicts the coldest
                    // texture. When that was a visible row's icon, the row's
                    // generic glyph belongs in its text again — re-rasterize.
                    if let Some(evicted) = self.system_ui_row_icon_cache.eviction_candidate(&path)
                        && let Some(icons) = self.system_ui_row_icons.as_deref()
                        && icons.iter().flatten().any(|band| band.as_str() == evicted)
                    {
                        self.sysui_text_dirty = true;
                    }
                    if let Some((evicted, _, _)) = self
                        .system_ui_row_icon_cache
                        .insert_texture(path, (texture, data.width, data.height))
                        && evicted != 0
                    {
                        unsafe { gl.DeleteTextures(1, &evicted) };
                    }
                    landed = true;
                }
                None => self.system_ui_row_icon_cache.mark_missed(&path),
            }
        }
        // A landed icon changes the frame twice over: the icon itself, and
        // its row's text, which now drops the generic glyph the slot no
        // longer needs — hence the re-rasterization alongside the redraw.
        if landed {
            self.needs_render = true;
            self.sysui_text_dirty = true;
        }
    }

    /// The on-screen tag's live cell content: every window's texture scaled
    /// into the rectangle its wireframe would occupy — the identical
    /// [`crate::backend::compositor_common::layout_strip::window_rect`]
    /// mapping, so live and line-drawn cells never disagree about placement.
    /// Drawn through the ordinary window program, the expose thumbnails'
    /// shader path — content UV, ripple-off and color transform included;
    /// a window without a ready texture keeps its outline as a fail-safe.
    unsafe fn render_tags_grid_live_cell(
        &self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        frame: [f32; 4],
        live: &crate::backend::api::LiveTagsCell,
        ink: [f32; 4],
        scale: f32,
        scene_linear: bool,
    ) {
        use crate::backend::compositor_common::layout_strip as film;

        unsafe {
            gl.UseProgram(self.program);
            gl.UniformMatrix4fv(
                self.win_uniforms.projection,
                1,
                ffi::FALSE as u8,
                projection.as_ptr(),
            );

            let mut outlines = Vec::new();
            for (window, norm) in &live.windows {
                let rect = film::window_rect(frame, *norm);
                let Some(win) = self.windows.get(&window.raw()) else {
                    outlines.push(rect);
                    continue;
                };
                let Some(tex) = win.gl_texture else {
                    outlines.push(rect);
                    continue;
                };

                gl.Uniform4f(self.win_uniforms.rect, rect[0], rect[1], rect[2], rect[3]);
                // Signed by the client's alpha exactly as the expose and peek
                // thumbnails sign it: a positive opacity forces the texture
                // opaque, so a translucent terminal or a CSD client's rounded
                // transparent corners would come out black in its cell.
                gl.Uniform1f(
                    self.win_uniforms.opacity,
                    window_shader_opacity(win.has_alpha, 1.0),
                );
                gl.Uniform1f(self.win_uniforms.radius, 6.0);
                gl.Uniform2f(self.win_uniforms.size, rect[2], rect[3]);
                gl.Uniform1f(self.win_uniforms.dim, 1.0);
                gl.Uniform1f(self.win_uniforms.desat, 0.0);

                // Use content_uv to crop out CSD shadows/decorations.
                let [cu, cv, cw, ch] = win.content_uv;
                let (uv_x, uv_y, uv_w, uv_h) = if win.y_inverted {
                    (cu, cv + ch, cw, -ch)
                } else {
                    (cu, cv, cw, ch)
                };
                gl.Uniform4f(self.win_uniforms.uv_rect, uv_x, uv_y, uv_w, uv_h);
                gl.Uniform1f(self.win_uniforms.ripple_progress, -1.0);
                gl.Uniform1f(self.win_uniforms.ripple_amplitude, 0.0);

                // Same rule as Expose: a linear target takes the transform
                // as is; an encoded one on an active scene-linear pipeline
                // needs the sRGB re-encode override.
                let color_transform = win.color_transform.map(|transform| {
                    if scene_linear || !self.scene_linear_color_path_active() {
                        transform
                    } else {
                        transform_for_encoded_srgb(transform)
                    }
                });
                self.upload_window_color_transform(gl, color_transform, scene_linear);

                gl.ActiveTexture(ffi::TEXTURE0);
                self.bind_window_texture(gl, tex);
                gl.Uniform1i(self.win_uniforms.texture, 0);

                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                self.reset_window_color_transform(gl);
            }

            // Back to the border program the cell loop's strokes draw with,
            // then the fail-safe outlines.
            gl.UseProgram(self.border_program);
            self.set_projection_uniform(gl, self.border_uniforms.projection, projection);
            gl.Uniform1i(self.border_uniforms.scene_linear, i32::from(scene_linear));
            for rect in outlines {
                self.sysui_stroke_rounded(
                    gl,
                    rect[0],
                    rect[1],
                    rect[2],
                    rect[3],
                    film::window_radius(rect[2], rect[3]),
                    film::line_width(rect[2], rect[3]) * scale,
                    ink,
                );
            }
        }
    }

    /// The wallpaper picker's side preview: the highlighted candidate's
    /// thumbnail on a panel-tinted card to the right of the list, vertically
    /// centered on it. Purely additive — the list card's geometry and hit
    /// regions are computed before and independent of this — so the picker
    /// looks and clicks exactly as without it until a texture lands (and
    /// forever, for a candidate that does not decode). Returns the painted
    /// frame so the caller can register it as a hit-test dead zone; `None`
    /// means nothing was drawn and nothing is protected.
    #[allow(clippy::too_many_arguments)]
    unsafe fn render_system_ui_side_preview(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        overlay: &crate::backend::api::SystemUiOverlay,
        viewport: [f32; 4],
        card: [f32; 4],
        content_a: f32,
        ui: &UiPalette,
        scene_linear: bool,
    ) -> Option<panel::Rect> {
        if overlay.locked || overlay.picker == Some(crate::backend::api::SystemUiPicker::Launcher) {
            return None;
        }
        let source = if let Some(window) = overlay.window_preview {
            self.minimized_render_source(gl, window.raw(), ThumbnailPurpose::HoverPreview)?
        } else {
            let (path, tex, w, h) = self.system_ui_preview.as_ref()?;
            if Some(path) != overlay.side_preview.as_ref() {
                return None;
            }
            MinimizedRenderSource {
                texture: *tex,
                width: *w as f32,
                height: *h as f32,
                uv_rect: [0., 0., 1., 1.],
                has_alpha: false,
                color_transform: None,
            }
        };
        let frame = panel::side_preview_frame(card, viewport)?;
        let rect = panel::letterbox(frame, source.width, source.height)?;
        unsafe {
            // The backing is a small panel-surface card; under a glass theme
            // it frosts from the same backdrop the list card samples.
            self.ui_fill_island(
                gl,
                projection,
                ui,
                frame[0],
                frame[1],
                frame[2],
                frame[3],
                panel::preview_radius(frame[2], frame[3]),
                panel::preview_radius(frame[2], frame[3]),
                ui.panel,
                content_a,
                scene_linear,
            );
            self.paint_system_ui_preview(gl, projection, source, rect, content_a, scene_linear);
        }
        Some(frame)
    }

    /// Use the same crop, alpha and shader reset for inline and floating previews.
    unsafe fn paint_system_ui_preview(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        source: MinimizedRenderSource,
        [ix, iy, iw, ih]: panel::Rect,
        content_a: f32,
        scene_linear: bool,
    ) {
        let MinimizedRenderSource {
            texture: tex,
            uv_rect,
            has_alpha,
            color_transform,
            ..
        } = source;
        let opacity = if has_alpha { -content_a } else { content_a };
        unsafe {
            // The image through the ordinary window program, whose radius
            // uniform rounds it like any other drawn texture. Its uniforms
            // are sticky, so every one the pass cares about is written here.
            gl.UseProgram(self.program);
            self.set_projection_uniform(gl, self.win_uniforms.projection, projection);
            gl.Uniform1i(self.win_uniforms.texture, 0);
            gl.Uniform4f(
                self.win_uniforms.uv_rect,
                uv_rect[0],
                uv_rect[1],
                uv_rect[2],
                uv_rect[3],
            );
            gl.Uniform1f(self.win_uniforms.desat, 0.0);
            gl.Uniform1f(self.win_uniforms.ripple_progress, -1.0);
            gl.Uniform1f(self.win_uniforms.ripple_amplitude, 0.0);
            gl.Uniform1f(self.win_uniforms.dim, 1.0);
            gl.Uniform1f(self.win_uniforms.opacity, opacity);
            gl.Uniform1f(self.win_uniforms.radius, panel::preview_radius(iw, ih));
            gl.Uniform2f(self.win_uniforms.size, iw, ih);
            self.set_rect_uniform(gl, self.win_uniforms.rect, ix, iy, iw, ih);
            // Wallpaper has no client transform. Window sources retain
            // their color transform even when sampled in the reading pane.
            let color_plan = retained_color_plan(
                RetainedTexturePass::DockPreview,
                color_transform,
                scene_linear,
            );
            self.upload_retained_color_plan(gl, color_plan);
            gl.ActiveTexture(ffi::TEXTURE0);
            self.bind_window_texture(gl, tex);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            self.reset_retained_color_plan(gl, color_plan);
            // Back to the border program the card's fills draw with.
            gl.UseProgram(self.border_program);
            self.set_projection_uniform(gl, self.border_uniforms.projection, projection);
        }
    }

    /// Modal system UI drawn as a material-style card: dimmed scrim, drop
    /// shadow, rounded panel with a gradient accent ring, a search-field bar,
    /// and a selection pill under the highlighted list row.
    /// The opaque shades over locked monitors.
    ///
    /// One flat rectangle per output in the lock theme's backdrop colour —
    /// the same colour the lock card sits on, so a monitor's unlock prompt
    /// appears to be drawn on its own shade. Deliberately featureless: a
    /// locked monitor shows the room nothing, not even which windows are
    /// behind it.
    unsafe fn render_monitor_shades(
        &self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear: bool,
    ) {
        // Square corners, through the border program's fill mode rather than
        // the HUD panel's: the HUD shader rounds every quad it draws by 4px,
        // which on a card is the point and on an output's shade would leave
        // four transparent notches in the corners of a locked screen. Both
        // programs decode the encoded-sRGB colour themselves on a linear
        // target.
        let mut backdrop = ui_theme::palette().lock_backdrop;
        // Opaque whatever the theme says: a shade that let anything through
        // would not be a lock.
        backdrop[3] = 1.0;
        // Deliberately no backdrop invalidation. A glass card samples the
        // capture under its own rectangle, and a card is only ever drawn on
        // the selected monitor — which is never a locked one — so no cached
        // backdrop can contain a shaded pixel. Dropping the capture here
        // would charge a full-screen blur to every frame a panel is open
        // beside a locked monitor, for a sample nothing takes.
        unsafe {
            gl.BindVertexArray(self.quad_vao);
            gl.UseProgram(self.border_program);
            self.set_projection_uniform(gl, self.border_uniforms.projection, projection);
            gl.Uniform1i(self.border_uniforms.scene_linear, i32::from(scene_linear));
            for shade in &self.monitor_shades {
                let [x, y, w, h] = shade.rect();
                self.sysui_fill_rounded(gl, x, y, w, h, 0.0, backdrop);
            }
            gl.BindVertexArray(0);
            gl.UseProgram(0);
        }
    }

    unsafe fn render_system_ui(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear: bool,
    ) {
        // The frame below mutates renderer state all over, so the overlay
        // cannot be borrowed out of `self` — and deep-cloning its strings on
        // every rendered frame is the one cost worth avoiding. Take it out,
        // and put it back on the way out, every path.
        let Some(overlay) = self.system_ui.take() else {
            return;
        };
        self.system_ui_hit_geometry = None;
        // The preview texture outlives its request by at most a frame:
        // `set_system_ui` tracks the payload's path without a GL context, so
        // the first frame that has one deletes whatever no longer matches —
        // a moved highlight, a panel without the field, any of them.
        if self
            .system_ui_preview
            .as_ref()
            .is_some_and(|(path, ..)| Some(path.as_str()) != overlay.side_preview.as_deref())
        {
            unsafe { self.clear_system_ui_preview(gl) };
        }
        unsafe { self.update_system_ui_textures(gl, &overlay) };
        let viewport = overlay.effective_viewport(self.screen_w as i32, self.screen_h as i32);
        if let Some(strip) = &overlay.filmstrip {
            // Any other panel means the baked tag-number labels have no next
            // frame to be reused by: free them while a context is current.
            unsafe { self.clear_tags_grid_labels(gl) };
            unsafe { self.render_layout_filmstrip(gl, projection, strip, viewport, scene_linear) };
        } else if let Some(grid) = &overlay.tags_grid {
            unsafe { self.render_tags_grid(gl, projection, grid, viewport, scene_linear) };
        } else {
            unsafe { self.clear_tags_grid_labels(gl) };
            unsafe {
                self.render_system_ui_panel(gl, projection, &overlay, viewport, scene_linear)
            };
        }
        self.system_ui = Some(overlay);
    }

    /// Symmetric retract ghost for a recently dismissed non-lock system-UI
    /// card. Draws only the shrinking card shell and fading scrim in the same
    /// content space as the open panel and clears itself when finished.
    unsafe fn render_system_ui_dismiss(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear: bool,
    ) {
        let Some(dismiss) = self.system_ui_dismiss else {
            return;
        };
        let motion_enabled = crate::config::CONFIG.load().motion_enabled();
        let Some(frame) = dismiss.sample(std::time::Instant::now(), motion_enabled) else {
            self.system_ui_dismiss = None;
            return;
        };
        let physical_viewport = dismiss.viewport;
        let physical_projection = projection;
        let space = crate::backend::compositor_common::panel_scale::PanelSpace::for_viewport(
            physical_viewport,
            dismiss.content_scale,
        );
        let local_projection = space.map(|space| space.projection(physical_projection));
        let projection = local_projection.as_ref().unwrap_or(physical_projection);
        let [viewport_x, viewport_y, viewport_w, viewport_h] =
            space.map_or(physical_viewport, |space| space.local_rect());
        let ui = ui_theme::palette();
        let dock = self.island_dock_in_space(physical_viewport, space);
        let [x, y, ..] = dock.contained_rect(frame.width, frame.height, 0.0);
        let (radius_top, radius) = dock.radii(frame.height, ui.panel_radius, 0.0);

        unsafe {
            gl.BindVertexArray(self.quad_vao);
            let rect = super::get_uniform_loc(gl, self.hud_program, "u_rect");
            let proj = super::get_uniform_loc(gl, self.hud_program, "u_projection");
            let bg = super::get_uniform_loc(gl, self.hud_program, "u_bg_color");
            let size = super::get_uniform_loc(gl, self.hud_program, "u_size");
            let scrim = UiPalette::faded(ui.scrim, frame.scrim_alpha);
            self.use_hud_program(gl, scene_linear);
            gl.UniformMatrix4fv(proj, 1, ffi::FALSE as u8, projection.as_ptr());
            gl.Uniform4f(bg, scrim[0], scrim[1], scrim[2], scrim[3]);
            gl.Uniform2f(size, viewport_w, viewport_h);
            gl.Uniform4f(rect, viewport_x, viewport_y, viewport_w, viewport_h);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
        }

        if !dismiss.solid {
            self.capture_glass_backdrop(gl, ui, physical_projection, scene_linear);
        }

        unsafe {
            gl.BindVertexArray(self.quad_vao);
            if dismiss.solid {
                let mut fill = ui.panel;
                fill[3] = frame.alpha;
                gl.UseProgram(self.border_program);
                self.set_projection_uniform(gl, self.border_uniforms.projection, projection);
                gl.Uniform1i(self.border_uniforms.scene_linear, i32::from(scene_linear));
                self.sysui_fill_island(
                    gl,
                    x,
                    y,
                    frame.width,
                    frame.height,
                    radius,
                    radius_top,
                    fill,
                );
            } else {
                self.ui_fill_island(
                    gl,
                    projection,
                    ui,
                    x,
                    y,
                    frame.width,
                    frame.height,
                    radius,
                    radius_top,
                    ui.panel,
                    frame.alpha,
                    scene_linear,
                );
            }
        }
        self.needs_render = true;
    }

    unsafe fn paint_switcher_cards(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear: bool,
        overlay: &crate::backend::api::SystemUiOverlay,
        strip: &crate::backend::api::SwitcherCards,
        geometry: &crate::backend::compositor_common::switcher_cards::Geometry,
        style: &panel::ControlStyle<'_>,
    ) {
        unsafe {
            let Some((labels, _, _)) = self.sysui_textures[2] else {
                gl.BindVertexArray(0);
                gl.UseProgram(0);
                return;
            };
            self.system_ui_hit_geometry = Some(panel::HitGeometry::for_switcher(geometry));
            for control in geometry.controls(
                overlay,
                style,
                self.system_ui_hovered,
                self.system_ui_buttons,
            ) {
                self.paint_panel_control(gl, control);
            }
            for (card, entry) in geometry.cards.iter().zip(&strip.cards) {
                let Some(window) = entry.window else { continue };
                let source =
                    self.minimized_render_source(gl, window.raw(), ThumbnailPurpose::HoverPreview);
                if let Some(source) = source
                    && let Some(image) = panel::letterbox(card.preview, source.width, source.height)
                {
                    self.paint_system_ui_preview(gl, projection, source, image, 1., scene_linear);
                }
            }
            for control in geometry.foreground(overlay, style) {
                self.paint_panel_control(gl, control);
            }
            if let Some(target) = overlay.selected.and_then(|index| geometry.indicator(index)) {
                let indicator = self.system_ui_highlight.advance_panel(
                    std::time::Instant::now(),
                    target,
                    crate::config::CONFIG.load().motion_enabled(),
                    true,
                );
                self.needs_render |= self.system_ui_highlight.animating(target);
                self.paint_panel_control(
                    gl,
                    panel::Control {
                        rect: indicator,
                        radius: indicator[3] * 0.5,
                        fill: style.accent,
                        stroke: None,
                    },
                );
            }
            let text_rect = super::get_uniform_loc(gl, self.sysui_text_program, "u_rect");
            let text_proj = super::get_uniform_loc(gl, self.sysui_text_program, "u_projection");
            let text_tex = super::get_uniform_loc(gl, self.sysui_text_program, "u_texture");
            let text_opacity = super::get_uniform_loc(gl, self.sysui_text_program, "u_opacity");
            self.use_sysui_text_program(gl, scene_linear);
            gl.UniformMatrix4fv(text_proj, 1, ffi::FALSE as u8, projection.as_ptr());
            gl.Uniform1i(text_tex, 0);
            gl.Uniform1f(text_opacity, 1.);
            gl.ActiveTexture(ffi::TEXTURE0);
            let draw = |texture, [x, y, w, h]: panel::Rect| {
                gl.Uniform4f(text_rect, x, y, w, h);
                gl.BindTexture(ffi::TEXTURE_2D, texture);
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            };
            draw(labels, geometry.panel);
            if let Some(icons) = self.system_ui_row_icons.as_deref() {
                for (card, entry) in geometry.cards.iter().zip(&strip.cards) {
                    if entry.window.is_some()
                        && let Some(path) = icons.get(card.index).and_then(|p| p.as_deref())
                        && let Some(&(tex, w, h)) = self.system_ui_row_icon_cache.get(path)
                        && let Some(rect) = panel::letterbox(card.icon, w as f32, h as f32)
                    {
                        draw(tex, rect);
                    }
                }
            }
            gl.BindVertexArray(0);
            gl.UseProgram(0);
        }
    }

    /// The list-card panel of the system UI: sections, the selection pill and
    /// hover cue, the scrollbar, and the launcher/switcher row icons. The
    /// filmstrip and the tags grid branch off in
    /// [`render_system_ui`](Self::render_system_ui) before this runs.
    unsafe fn render_system_ui_panel(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        overlay: &crate::backend::api::SystemUiOverlay,
        viewport: [f32; 4],
        scene_linear: bool,
    ) {
        let physical_viewport = viewport;
        let physical_projection = projection;
        let space = Self::panel_content_space(overlay);
        let local_projection = space.map(|space| space.projection(physical_projection));
        let projection = local_projection.as_ref().unwrap_or(physical_projection);
        let viewport = space.map_or(physical_viewport, |space| space.local_rect());
        let map_clip = |rect: Option<[f32; 4]>| match (space, rect) {
            (Some(space), Some(clip)) => Some(
                space
                    .clip_to_framebuffer(clip.map(f64::from))
                    .map_or([0.0; 4], |rect| rect.map(|v| v as f32)),
            ),
            (_, rect) => rect,
        };
        let texture_scale = space.map_or(1.0, |space| space.scale());
        let dims = |slot: usize| -> (f32, f32) {
            self.sysui_textures[slot]
                .map(|(_, w, h)| (w as f32 / texture_scale, h as f32 / texture_scale))
                .unwrap_or((0.0, 0.0))
        };
        let (title_w, title_h) = dims(0);
        let query = dims(1);
        let trailing = dims(panel_text::TRAILING);
        let query_w = panel_text::field_width(overlay, query.0, trailing.0);
        let (items_w, items_h) = dims(2);
        let picker = panel_text::PickerLabels::new(&dims);
        let detail_sizes = panel_text::Detail::sizes(&dims);
        let button_sizes = std::array::from_fn(|i| dims(panel_text::BUTTON_START + i));
        let footer_kind = panel::FooterKind::for_overlay(overlay);
        let footer = footer_kind.size(button_sizes).unwrap_or_else(|| dims(3));

        let ui = ui_theme::palette();
        let solid =
            overlay.solid_control_center(crate::config::CONFIG.load().control_center_solid());
        let radius = ui.panel_radius;
        let [viewport_x, viewport_y, viewport_w, viewport_h] = viewport;

        let raw_sizes = panel::SectionSizes {
            title: (title_w, title_h),
            query: (query_w, query.1),
            items: (items_w + picker.reserved_width(), items_h),
            hint: footer,
            // The column is reserved from the payload's first frame, so an
            // icon arriving later never moves the text.
            row_icons: if self.system_ui_row_icons.is_some() && overlay.hub().is_none() {
                panel::row_icon_slot(viewport_w)
            } else {
                0.0
            },
        };
        let sizes =
            panel::visible_section_sizes(raw_sizes, overlay.items.len(), overlay.list_viewport);
        // The lock card centres on its own backdrop and has nothing to jitter
        // against, so it hugs its content instead of carrying a floor.
        let width_floor = if overlay.locked {
            0.0
        } else {
            self.system_ui_width_floor
        };
        let panes = panel::PickerPanes::new(overlay, viewport);
        let (panel_w, panel_h) = panes.target_size(&sizes, viewport_w, width_floor);
        if !overlay.locked {
            self.system_ui_width_floor = panel_w;
        }

        // The lock card owns the whole screen and centres on its own opaque
        // backdrop; every other panel drops out of the bar like the OSD.
        let dock = self.island_dock_in_space(physical_viewport, space);
        let motion_enabled = crate::config::CONFIG.load().motion_enabled();
        let switcher = overlay.switcher_geometry(viewport);
        let (panel_w, panel_h, radius_top, radius, content_a) = if let Some(geo) = &switcher {
            // A held chord can finish on its first frame. Open at the
            // final hit geometry and animate only the selection marker.
            (geo.panel[2], geo.panel[3], radius, radius, 1.)
        } else if overlay.locked {
            (panel_w, panel_h, radius, radius, 1.0)
        } else {
            let (w, h) = self.system_ui_island.advance_with_motion(
                std::time::Instant::now(),
                panel_w,
                panel_h,
                motion_enabled,
            );
            // Unlike the OSD, a modal panel only redraws when something asks
            // it to, so the spring has to keep asking until it settles.
            if self.system_ui_island.animating(panel_w, panel_h) {
                self.needs_render = true;
            }
            let (r_top, r) = dock.radii(h, radius, 0.0);
            // Contents appear as the card makes room for them rather than
            // overflowing one that is still only a seed wide.
            let opened = (w / panel_w.max(1.0)).clamp(0.0, 1.0);
            (w, h, r_top, r, opened * opened)
        };
        let (x, y) = if let Some(geo) = &switcher {
            (geo.panel[0], geo.panel[1])
        } else if overlay.locked {
            let [ox, oy] = panel::lock_card_origin(viewport, panel_w, panel_h);
            (ox, oy)
        } else {
            let [x, y, ..] = dock.contained_rect(panel_w, panel_h, 0.0);
            (x, y)
        };

        let accent = ui.panel_accent(self.border_gradient_color_a);
        // The lock card hides the desktop by design, and the clear below makes
        // the captured backdrop describe nothing that is still on screen — so
        // it draws solid even under the glass theme.
        let mut panel_fill = ui.panel;
        if overlay.locked {
            self.invalidate_glass_backdrop();
            panel_fill[3] = 1.0;
        }
        unsafe {
            gl.BindVertexArray(self.quad_vao);

            if overlay.locked && overlay.monitor_lock {
                // One monitor's unlock prompt: the shade under it already
                // covers this output, and clearing here would take the rest
                // of the desktop — which is still in use — with it. The same
                // colour over the same rectangle, square-cornered like the
                // shade it is drawn on.
                let mut backdrop = ui.lock_backdrop;
                backdrop[3] = 1.0;
                gl.UseProgram(self.border_program);
                self.set_projection_uniform(gl, self.border_uniforms.projection, projection);
                gl.Uniform1i(self.border_uniforms.scene_linear, i32::from(scene_linear));
                self.sysui_fill_rounded(
                    gl, viewport_x, viewport_y, viewport_w, viewport_h, 0.0, backdrop,
                );
            } else if overlay.locked {
                // The theme colour is encoded sRGB; a linear target stores it
                // decoded, or the shield would come out darker than themed.
                let [r, g, b, a] = ui.lock_backdrop;
                let [r, g, b] = if scene_linear {
                    use crate::backend::wayland_udev::color_pipeline::srgb_inverse;
                    [srgb_inverse(r), srgb_inverse(g), srgb_inverse(b)]
                } else {
                    [r, g, b]
                };
                gl.ClearColor(r, g, b, a);
                gl.Clear(ffi::COLOR_BUFFER_BIT);
            } else {
                // Scrim: dim the desktop behind the panel. The dim rides the
                // card's own open envelope — `content_a` is the eased opened²
                // the contents fade in with — so the room darkens as the card
                // springs open instead of popping to full dim while the card
                // is still a seed. The lock card never reaches this branch:
                // its backdrop is the opaque clear above, which must hide the
                // desktop immediately. With motion off the spring snaps to
                // target, the envelope is exactly 1.0, and the alpha is the
                // old instant value.
                let rect = super::get_uniform_loc(gl, self.hud_program, "u_rect");
                let proj = super::get_uniform_loc(gl, self.hud_program, "u_projection");
                let bg = super::get_uniform_loc(gl, self.hud_program, "u_bg_color");
                let size = super::get_uniform_loc(gl, self.hud_program, "u_size");
                let scrim = UiPalette::faded(ui.scrim, content_a);
                self.use_hud_program(gl, scene_linear);
                gl.UniformMatrix4fv(proj, 1, ffi::FALSE as u8, projection.as_ptr());
                gl.Uniform4f(bg, scrim[0], scrim[1], scrim[2], scrim[3]);
                gl.Uniform2f(size, viewport_w, viewport_h);
                gl.Uniform4f(rect, viewport_x, viewport_y, viewport_w, viewport_h);
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            }
        }

        // The scrim is part of what the panel covers, so the backdrop is taken
        // after it — otherwise the glass would show an undimmed desktop inside
        // a dimmed one. Forced rather than lazy for the same reason.
        if !overlay.locked && !solid {
            self.capture_glass_backdrop(gl, ui, physical_projection, scene_linear);
        }

        unsafe {
            gl.BindVertexArray(self.quad_vao);
            // Drop shadow behind the card — the lock card only. A docked
            // panel's top edge is flush with the bar, and a shadow spreading up
            // over it is exactly the seam the dock removes.
            if overlay.locked {
                gl.UseProgram(self.shadow_program);
                self.set_projection_uniform(gl, self.shadow_uniforms.projection, projection);
                let spread = ui.spread(48.0);
                gl.Uniform1f(self.shadow_uniforms.spread, spread);
                gl.Uniform4f(
                    self.shadow_uniforms.shadow_color,
                    ui.shadow[0],
                    ui.shadow[1],
                    ui.shadow[2],
                    ui.shadow[3],
                );
                gl.Uniform1f(self.shadow_uniforms.radius, radius);
                gl.Uniform2f(self.shadow_uniforms.size, panel_w, panel_h);
                self.set_rect_uniform(
                    gl,
                    self.shadow_uniforms.rect,
                    x - spread,
                    y - spread + 14.0,
                    panel_w + 2.0 * spread,
                    panel_h + 2.0 * spread,
                );
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            }

            // Card surface, then the query-field bar and selection pill on the
            // border program's rounded-fill mode. The overlay draws onto the
            // display-encoded output, so scene-linear conversion stays off.
            if solid {
                panel_fill[3] = 1.0;
                gl.UseProgram(self.border_program);
                self.set_projection_uniform(gl, self.border_uniforms.projection, projection);
                gl.Uniform1i(self.border_uniforms.scene_linear, i32::from(scene_linear));
                self.sysui_fill_island(gl, x, y, panel_w, panel_h, radius, radius_top, panel_fill);
            } else {
                self.ui_fill_island(
                    gl,
                    projection,
                    ui,
                    x,
                    y,
                    panel_w,
                    panel_h,
                    radius,
                    radius_top,
                    panel_fill,
                    1.0,
                    scene_linear,
                );
            }

            if let (Some(geometry), Some(strip)) = (&switcher, overlay.switcher.as_ref()) {
                let style = panel::ControlStyle {
                    ui,
                    accent,
                    opacity: 1.,
                };
                self.paint_switcher_cards(
                    gl,
                    projection,
                    scene_linear,
                    overlay,
                    strip,
                    geometry,
                    &style,
                );
                return;
            }

            let card = [x, y, panel_w, panel_h];
            let layout = panes.layout(card, &raw_sizes, overlay, overlay.selected);
            let hover_row = self
                .system_ui_hovered
                .filter(|row| overlay.selected != Some(*row));
            let hover_selection = hover_row
                .and_then(|row| panes.layout(card, &raw_sizes, overlay, Some(row)).selection);
            // The wallpaper picker's side preview: purely additive, off the
            // card's right edge. Its painted frame registers as a dead zone
            // so a press there is swallowed like one on the card's body
            // rather than dismissing the panel like a scrim click.
            let preview_frame = self.render_system_ui_side_preview(
                gl,
                projection,
                overlay,
                viewport,
                [x, y, panel_w, panel_h],
                content_a,
                ui,
                scene_linear,
            );
            let style = panel::ControlStyle {
                ui,
                accent,
                opacity: content_a,
            };
            let field = panel_text::SearchField::new(
                &layout,
                overlay,
                &style,
                query,
                trailing,
                &self.sysui_query,
                &mut self.sysui_caret,
            );
            let buttons = footer_kind.layout([x, y, panel_w, panel_h], &layout, button_sizes);
            if let Some((month, origin)) = overlay.calendar.zip(layout.items) {
                for control in month.controls(origin, &style, self.system_ui_buttons) {
                    self.paint_panel_control(gl, control);
                }
            }
            let quiet_bar = overlay
                .quiet_bar
                .as_ref()
                .and_then(|header| header.bar.place(card, &layout, raw_sizes.title));
            if let Some(bar) = quiet_bar {
                for control in bar.controls(&style, self.system_ui_buttons) {
                    self.paint_panel_control(gl, control);
                }
            }
            let timeline = overlay
                .wallpaper_timeline
                .and_then(|strip| strip.place(card, &layout, raw_sizes.hint));
            if let Some(strip) = timeline {
                for control in strip.controls(&style, self.system_ui_buttons) {
                    self.paint_panel_control(gl, control);
                }
            }
            let tabs = overlay
                .search_tabs
                .and_then(|tabs| tabs.place(card, &layout, raw_sizes.title));
            if let Some(tabs) = tabs {
                for control in tabs.controls(&style, self.system_ui_buttons) {
                    self.paint_panel_control(gl, control);
                }
            }
            // Paint the caret before switching from the border to the text program.
            let clear_control = field.clear_control(
                &layout,
                &style,
                self.system_ui_buttons
                    .interaction(crate::backend::api::SystemUiButton::QueryClear),
            );
            if let Some(background) = field.background {
                self.paint_panel_control(gl, background);
            }
            if let Some(clear) = clear_control {
                self.paint_panel_control(gl, clear);
            }
            if let Some(selection) = field.selection {
                self.paint_panel_control(gl, selection);
            }
            if let Some(caret) = field.caret {
                self.paint_panel_control(gl, caret);
            }
            if let (Some(board), Some(frame)) = (overlay.notices(), layout.detail_frame) {
                for control in board.controls(card, frame, &style, self.system_ui_buttons) {
                    self.paint_panel_control(gl, control);
                }
            }
            // A spring may cross the viewport edge between two clipped row
            // targets. Clip the actual highlight draw as well as its target.
            let highlight_scissor_enabled = gl.IsEnabled(ffi::SCISSOR_TEST) != ffi::FALSE as u8;
            let mut highlight_scissor = [0; 4];
            gl.GetIntegerv(ffi::SCISSOR_BOX, highlight_scissor.as_mut_ptr());
            self.sysui_apply_list_clip(
                gl,
                map_clip(layout.list_clip),
                highlight_scissor,
                highlight_scissor_enabled,
            );
            if let Some(board) = overlay.notices() {
                for control in board.row_controls(&layout, &style, self.system_ui_buttons) {
                    self.paint_panel_control(gl, control);
                }
            }
            if let (Some(grid), Some(origin)) = (overlay.hub(), layout.items) {
                for tile in &grid.tiles {
                    for control in tile.controls(origin, &style).into_iter().flatten() {
                        self.paint_panel_control(gl, control);
                    }
                }
            }
            if overlay.control_center && !overlay.locked && !overlay.section_rules.is_empty() {
                let card_radius = panel::selection_radius(layout.row_height) + 2.0;
                let group_fill = UiPalette::faded(ui.field, 0.34 * content_a);
                let group_rim = UiPalette::ink(ui.hint_ink, 0.16 * content_a);
                for [gx, gy, gw, gh] in layout.section_card_rects(
                    [x, y, panel_w, panel_h],
                    &overlay.section_rules,
                    overlay.items.len(),
                ) {
                    self.sysui_fill_rounded(gl, gx, gy, gw, gh, card_radius, group_fill);
                    self.sysui_stroke_rounded(gl, gx, gy, gw, gh, card_radius, 1.0, group_rim);
                }
            }
            // The quiet cue eases in where the pointer lands instead of
            // popping on beside the springing keyboard pill; the hover
            // leaving clears it the same frame (JWM draws no fade-outs).
            let hover_p = self.system_ui_hover_ease.advance_with_motion(
                std::time::Instant::now(),
                hover_row.filter(|_| hover_selection.is_some()),
                motion_enabled,
            );
            if self.system_ui_hover_ease.animating() {
                self.needs_render = true;
            }
            if let Some(hover) = hover_selection.filter(|_| hover_p > 0.0) {
                self.paint_panel_control(gl, style.row(hover, Some(hover_p)));
            }
            if let Some(target) = layout.selection {
                // The pill slides between rows rather than teleporting, so the
                // list reads as one object being moved through. It only asks
                // for another frame while it is actually travelling.
                let pill = self.system_ui_highlight.advance_panel(
                    std::time::Instant::now(),
                    target,
                    motion_enabled
                        && overlay
                            .list_viewport
                            .is_none_or(|view| view.fraction == 0.0),
                    overlay.hub().is_some(),
                );
                if self.system_ui_highlight.animating(target) {
                    self.needs_render = true;
                }
                self.paint_panel_control(
                    gl,
                    style.list_selection(
                        pill,
                        !(buttons.is_some() && overlay.preview_focus.is_some()),
                    ),
                );
            }
            self.sysui_apply_list_clip(gl, None, highlight_scissor, highlight_scissor_enabled);
            if let Some(buttons) = buttons {
                for control in buttons.controls(&style, self.system_ui_buttons) {
                    self.paint_panel_control(gl, control);
                }
                if let Some(action) = overlay.preview_focus {
                    let ring = style.preview_focus(buttons.rects[action.index()]);
                    let [rx, ry, rw, rh] = ring.rect;
                    self.sysui_stroke_rounded(
                        gl,
                        rx,
                        ry,
                        rw,
                        rh,
                        ring.radius,
                        ring.width,
                        ring.color,
                    );
                }
            }
            if let Some([dx, dy, dw, dh]) = layout.divider {
                // A hairline is all the footer needs to stop reading as one
                // more row of the list.
                self.sysui_fill_rounded(
                    gl,
                    dx,
                    dy,
                    dw,
                    dh,
                    0.0,
                    UiPalette::ink(ui.hint_ink, 0.35 * content_a),
                );
            }
            if let (Some([tx, ty, tw, th]), Some([hx, hy, hw, hh])) =
                (layout.scroll_track, layout.scroll_thumb)
            {
                // Without this a windowed list looks exactly like a complete
                // one: the window manager sends a slice, and nothing else on
                // the card says so.
                self.sysui_fill_rounded(
                    gl,
                    tx,
                    ty,
                    tw,
                    th,
                    panel::SCROLLBAR_RADIUS,
                    UiPalette::faded(ui.track, content_a),
                );
                self.sysui_fill_rounded(
                    gl,
                    hx,
                    hy,
                    hw,
                    hh,
                    panel::SCROLLBAR_RADIUS,
                    UiPalette::ink(ui.item_ink, 0.55 * content_a),
                );
            }
            // Subtle horizontal hairlines beside Shell Hub section headings.
            if !overlay.locked {
                for rule in &overlay.section_rules {
                    if let Some([rx, ry, rw, rh]) = layout.section_rule_rect(
                        [x, y, panel_w, panel_h],
                        rule.row,
                        rule.label_width,
                    ) {
                        self.sysui_fill_rounded(
                            gl,
                            rx,
                            ry,
                            rw,
                            rh,
                            0.0,
                            UiPalette::ink(ui.hint_ink, 0.26 * content_a),
                        );
                    }
                }
                // Mini live palette swatches on Theme picker rows.
                for swatch in &overlay.theme_swatches {
                    if let Some([sx, sy, sw, sh]) = layout.theme_swatch_rect(
                        [x, y, panel_w, panel_h],
                        swatch.row,
                        swatch.label_width,
                        picker.reserved_width(),
                    ) {
                        self.sysui_fill_rounded(
                            gl,
                            sx,
                            sy,
                            sw,
                            sh,
                            sh * 0.5,
                            UiPalette::faded(swatch.surface, content_a),
                        );
                        if swatch.is_glass {
                            self.sysui_fill_rounded(
                                gl,
                                sx + 5.0,
                                sy + 2.0,
                                (sw - 10.0).max(0.0),
                                1.5,
                                0.75,
                                [1.0, 1.0, 1.0, 0.30 * content_a],
                            );
                        }
                        self.sysui_fill_rounded(
                            gl,
                            sx + 4.5,
                            sy + (sh - 6.0) * 0.5,
                            6.0,
                            6.0,
                            3.0,
                            UiPalette::faded(swatch.accent, content_a),
                        );
                        self.sysui_fill_rounded(
                            gl,
                            sx + 14.0,
                            sy + (sh - 2.5) * 0.5,
                            (sw - 19.5).max(0.0),
                            2.5,
                            1.25,
                            UiPalette::faded(swatch.ink, content_a),
                        );
                        let (ring_w, ring_color) = if swatch.is_current {
                            (1.5, UiPalette::faded(swatch.accent, content_a))
                        } else {
                            (1.0, UiPalette::ink(ui.hint_ink, 0.42 * content_a))
                        };
                        self.sysui_stroke_rounded(gl, sx, sy, sw, sh, sh * 0.5, ring_w, ring_color);
                    }
                }
            }
            // Unified native toggle switches for Night Light, Do Not Disturb,
            // and Caffeine across all themes (glass lens on Glass themes, crisp
            // elevated pill thumb on flat themes and solid mode).
            let mut switch_cutouts = [None; 3];
            let mut switch_seen = [false; 3];
            if !overlay.locked {
                let now = std::time::Instant::now();
                let use_glass_thumb = !solid && ui.glass.is_some() && self.glass_backdrop.is_some();
                for switch in &overlay.switches {
                    let slot = usize::from(switch.slot);
                    if slot >= self.system_ui_switches.len() {
                        continue;
                    }
                    switch_seen[slot] = true;
                    let (progress, moving) =
                        self.system_ui_switches[slot].sample(now, switch.on, motion_enabled);
                    let geometry = match overlay.hub() {
                        Some(grid) => layout
                            .items
                            .and_then(|origin| grid.switch(origin, switch.row)),
                        None => layout.toggle_switch_glass(card, *switch),
                    };
                    let Some(geom) = geometry else {
                        continue;
                    };
                    self.needs_render |= moving;
                    switch_cutouts[slot] = Some(geom.ink_cutout);
                    let [sx, sy, sw, sh] = geom.track;
                    gl.UseProgram(self.border_program);
                    self.set_projection_uniform(gl, self.border_uniforms.projection, projection);
                    gl.Uniform1i(self.border_uniforms.scene_linear, i32::from(scene_linear));
                    self.sysui_fill_rounded(
                        gl,
                        sx,
                        sy,
                        sw,
                        sh,
                        sh * 0.5,
                        UiPalette::faded(ui.switch_track_fill(accent, progress), content_a),
                    );
                    let size = sh - 4.0;
                    let knob_x = sx + 2.0 + progress * (sw - size - 4.0);
                    let (edge_x, edge_y) = if moving {
                        (knob_x, sy + 2.0)
                    } else {
                        (knob_x.round(), (sy + 2.0).round())
                    };
                    if use_glass_thumb
                        && let Some(lens) = ui.control_lens(size, if moving { 1.0 } else { 0.0 })
                    {
                        self.ui_fill_surface(
                            gl,
                            projection,
                            &lens,
                            knob_x,
                            sy + 2.0,
                            size,
                            size,
                            size * 0.5,
                            ui.panel,
                            content_a * 0.58,
                            scene_linear,
                        );
                        gl.UseProgram(self.border_program);
                        self.set_projection_uniform(
                            gl,
                            self.border_uniforms.projection,
                            projection,
                        );
                        gl.Uniform1i(self.border_uniforms.scene_linear, i32::from(scene_linear));
                    } else {
                        self.sysui_fill_rounded(
                            gl,
                            edge_x,
                            edge_y,
                            size,
                            size,
                            size * 0.5,
                            UiPalette::faded(ui.control_thumb_fill(), content_a),
                        );
                    }
                    self.sysui_stroke_rounded(
                        gl,
                        edge_x,
                        edge_y,
                        size,
                        size,
                        size * 0.5,
                        if use_glass_thumb { 1.6 } else { 1.1 },
                        UiPalette::faded(ui.dnd_thumb_edge(switch.on), content_a),
                    );
                    if switch.slot == 1 {
                        log::debug!(
                            target: "ui_frame_trace",
                            "dnd_switch on={} x={} y={} w={} h={} progress={progress}",
                            switch.on,
                            space.map_or(sx, |map| {
                                map.to_framebuffer([sx.into(), sy.into()])[0] as f32
                            }),
                            space.map_or(sy, |map| {
                                map.to_framebuffer([sx.into(), sy.into()])[1] as f32
                            }),
                            sw * space.map_or(1.0, |map| map.scale()),
                            sh * space.map_or(1.0, |map| map.scale()),
                        );
                    }
                }
            }
            for (slot, seen) in switch_seen.into_iter().enumerate() {
                if !seen {
                    self.system_ui_switches[slot].reset();
                }
            }
            let query_text_pos = layout.query_text.map(|[qx, qy]| (qx, qy));
            let items_pos = layout.items.map(|[ix, iy]| (ix, iy));
            let hint_pos = layout
                .hint
                .filter(|_| buttons.is_none())
                .map(|[hx, hy]| (hx, hy));
            let button_positions = buttons.map_or([None; 3], |b| b.positions(button_sizes));
            // Resolve per frame: only the window identity crosses the WM
            // boundary. Never keep a borrowed texture past this paint.
            let preview = layout
                .detail_frame
                .and_then(|_| overlay.launcher_preview())
                .and_then(|window| {
                    self.minimized_render_source(gl, window.raw(), ThumbnailPurpose::HoverPreview)
                });
            let image = panel_text::selected_image(
                overlay,
                &layout,
                self.system_ui_row_icons.as_deref(),
                &self.system_ui_row_icon_cache,
            );
            let detail = panel_text::Detail::layout(
                &layout,
                overlay,
                &style,
                detail_sizes,
                image.is_some(),
                preview.is_some(),
                self.system_ui_buttons,
            );
            self.system_ui_hit_geometry = Some(
                panel::HitGeometry::new([x, y, panel_w, panel_h], &layout, overlay.items.len())
                    .with_timeline(timeline)
                    .with_search_tabs(tabs)
                    .with_clipboard_buttons(detail.clipboard_buttons)
                    .with_quiet_bar(quiet_bar)
                    .with_calendar(overlay.calendar, &layout)
                    .with_query_clear(field.clear)
                    .with_footer_buttons(buttons)
                    .with_side_preview(preview_frame),
            );

            for control in detail.controls.into_iter().flatten() {
                self.paint_panel_control(gl, control);
            }
            if let (Some(frame), Some(source)) = (detail.window, preview)
                && let Some(rect) = panel::letterbox(frame, source.width, source.height)
            {
                self.paint_system_ui_preview(gl, projection, source, rect, content_a, scene_linear);
            }
            let labels = picker.layout(&layout, card, &raw_sizes, overlay);
            for keycap in labels.keycaps(&style) {
                self.paint_panel_control(gl, keycap);
            }

            // The ring is a circular rounded rect, so a theme whose surfaces are
            // squircles asks for none of it and relies on the shader's own rim.
            if ui.panel_ring_alpha > 0.0 {
                // Gradient accent ring around the card, matching the focused
                // window's border gradient.
                gl.UseProgram(self.gradient_border_program);
                self.set_projection_uniform(
                    gl,
                    self.gradient_border_uniforms.projection,
                    projection,
                );
                gl.Uniform1i(
                    self.gradient_border_uniforms.scene_linear,
                    i32::from(scene_linear),
                );
                let ring = 1.5 * ui.ring_width;
                let [ar, ag, ab, aa] = self.border_gradient_color_a;
                let [br, bg, bb, ba] = self.border_gradient_color_b;
                gl.Uniform1f(self.gradient_border_uniforms.border_width, ring);
                gl.Uniform4f(
                    self.gradient_border_uniforms.color_a,
                    ar,
                    ag,
                    ab,
                    aa * ui.panel_ring_alpha,
                );
                gl.Uniform4f(
                    self.gradient_border_uniforms.color_b,
                    br,
                    bg,
                    bb,
                    ba * ui.panel_ring_alpha,
                );
                gl.Uniform1f(
                    self.gradient_border_uniforms.gradient_angle,
                    self.border_gradient_angle.to_radians(),
                );
                let ring_top = if radius_top > 0.0 {
                    radius_top + ring
                } else {
                    0.0
                };
                gl.Uniform1f(self.gradient_border_uniforms.radius, radius + ring);
                gl.Uniform1f(self.gradient_border_uniforms.radius_top, ring_top);
                gl.Uniform2f(
                    self.gradient_border_uniforms.size,
                    panel_w + 2.0 * ring,
                    panel_h + 2.0 * ring,
                );
                self.set_rect_uniform(
                    gl,
                    self.gradient_border_uniforms.rect,
                    x - ring,
                    y - ring,
                    panel_w + 2.0 * ring,
                    panel_h + 2.0 * ring,
                );
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            }

            // Native slider rails across all themes. Glass themes use the
            // captured scene lens; flat themes and solid mode use a crisp
            // elevated circular thumb. Keyboard/wheel steps spring smoothly,
            // while pointer dragging tracks without lag.
            let now = std::time::Instant::now();
            let use_glass_controls = !solid && ui.glass.is_some() && self.glass_backdrop.is_some();
            let mut controls = [None, None];
            for (index, rail) in [overlay.brightness_rail, overlay.volume_rail]
                .into_iter()
                .enumerate()
            {
                if overlay.locked {
                    self.system_ui_rail_springs[index].reset();
                    continue;
                }
                let Some(rail) = rail else {
                    self.system_ui_rail_springs[index].reset();
                    continue;
                };
                let target_level = f32::from(rail.percent.min(100)) / 100.0;
                let (level, moving) = self.system_ui_rail_springs[index].sample(
                    now,
                    target_level,
                    motion_enabled && !rail.pressed,
                );
                let geometry = match overlay.hub() {
                    Some(grid) => layout
                        .items
                        .and_then(|origin| grid.slider(origin, rail.row, level, rail.pressed)),
                    None => layout.control_glass_at_level(card, rail, level, motion_enabled),
                };
                let Some(geom) = geometry else {
                    continue;
                };
                self.needs_render |= moving;
                let pressure = f32::from(u8::from(rail.pressed && motion_enabled));
                let lens = use_glass_controls
                    .then(|| ui.control_lens(geom.thumb[2], pressure))
                    .flatten();
                controls[index] = Some((geom, lens));
            }
            for (index, control) in controls.iter().enumerate() {
                let Some((geom, lens)) = control else {
                    continue;
                };
                gl.UseProgram(self.border_program);
                self.set_projection_uniform(gl, self.border_uniforms.projection, projection);
                gl.Uniform1i(self.border_uniforms.scene_linear, i32::from(scene_linear));
                let [tx, ty, tw, th] = geom.track;
                self.sysui_fill_rounded(
                    gl,
                    tx,
                    ty,
                    tw,
                    th,
                    th * 0.5,
                    UiPalette::faded(ui.track, content_a),
                );
                if let Some([fx, fy, fw, fh]) = geom.fill {
                    self.sysui_fill_rounded(
                        gl,
                        fx,
                        fy,
                        fw,
                        fh,
                        (fw * 0.5).min(fh * 0.5),
                        UiPalette::faded([accent[0], accent[1], accent[2], 0.80], content_a),
                    );
                }
                let [gx, gy, gw, gh] = geom.thumb;
                if let Some(lens) = lens {
                    // Keep the raw background confined to the text-free Glass
                    // volume grip. This panel already captured it after the scrim;
                    // other controls, locked UI, linear/HDR and reduced motion
                    // continue to use their existing materials.
                    let theme = ui_theme::theme();
                    let wants_sharp = matches!(
                        theme,
                        ui_theme::UiTheme::Glass | ui_theme::UiTheme::GlassDark
                    );
                    let sharp =
                        (!solid && index == 1 && motion_enabled && !scene_linear && wants_sharp)
                            .then_some(self.scene_texture)
                            .and_then(std::num::NonZeroU32::new);
                    if let (Some(texture), Some(mut params)) = (sharp, lens.glass) {
                        params.refraction = (params.refraction * 3.0).min(gw * 0.5)
                            * space.map_or(1.0, |space| space.scale());
                        let mut tint = ui.chip;
                        if theme == ui_theme::UiTheme::GlassDark {
                            // The dark grip has no text in it. Let more scene colour
                            // through its face, then keep its perimeter distinct.
                            tint[3] = tint[3].min(0.80);
                            params.rim_intensity = 0.72;
                        }
                        let tint = lens.readable_surface_fill(tint, false, true);
                        self.glass_fill_rounded(
                            gl,
                            projection,
                            gx,
                            gy,
                            gw,
                            gh,
                            gh * 0.5,
                            gh * 0.5,
                            tint,
                            content_a,
                            &params,
                            false,
                            ChromeBackdrop::FreshEncodedScene(texture),
                            false,
                        );
                    } else {
                        self.ui_fill_surface(
                            gl,
                            projection,
                            lens,
                            gx,
                            gy,
                            gw,
                            gh,
                            gh * 0.5,
                            ui.chip,
                            content_a,
                            scene_linear,
                        );
                    }
                } else {
                    self.sysui_fill_rounded(
                        gl,
                        gx,
                        gy,
                        gw,
                        gh,
                        gh * 0.5,
                        UiPalette::faded(ui.control_thumb_fill(), content_a),
                    );
                    self.sysui_stroke_rounded(
                        gl,
                        gx,
                        gy,
                        gw,
                        gh,
                        gh * 0.5,
                        1.2,
                        UiPalette::faded(ui.dnd_thumb_edge(false), content_a),
                    );
                }
            }

            // Text sections.
            let text_rect = super::get_uniform_loc(gl, self.sysui_text_program, "u_rect");
            let text_proj = super::get_uniform_loc(gl, self.sysui_text_program, "u_projection");
            let text_tex = super::get_uniform_loc(gl, self.sysui_text_program, "u_texture");
            let text_opacity = super::get_uniform_loc(gl, self.sysui_text_program, "u_opacity");
            self.use_sysui_text_program(gl, scene_linear);
            gl.UniformMatrix4fv(text_proj, 1, ffi::FALSE as u8, projection.as_ptr());
            gl.Uniform1i(text_tex, 0);
            gl.Uniform1f(text_opacity, content_a);
            gl.ActiveTexture(ffi::TEXTURE0);
            let previous_scissor_enabled = gl.IsEnabled(ffi::SCISSOR_TEST) != ffi::FALSE as u8;
            let mut previous_scissor = [0; 4];
            gl.GetIntegerv(ffi::SCISSOR_BOX, previous_scissor.as_mut_ptr());
            let positions = [
                Some((layout.title[0], layout.title[1])),
                query_text_pos,
                items_pos,
                hint_pos,
                field.trailing_pos,
            ];
            for (slot, pos) in positions
                .into_iter()
                .chain(button_positions)
                .chain(labels.positions)
                .chain(detail.positions)
                .enumerate()
            {
                let (Some((tex, w, h)), Some((tx, ty))) = (self.sysui_textures[slot], pos) else {
                    continue;
                };
                let passes = if slot == 2 {
                    layout.texture_passes()
                } else if slot == panel_text::ROW_LABELS {
                    vec![([tx, ty], labels.clip)]
                } else {
                    vec![([tx, ty], None)]
                };
                let (w, h) = (w as f32 / texture_scale, h as f32 / texture_scale);
                for ([px, py], clip) in passes {
                    gl.Uniform4f(text_rect, px, py, w, h);
                    gl.BindTexture(ffi::TEXTURE_2D, tex);
                    let draw = |region| {
                        self.sysui_apply_list_clip(
                            gl,
                            map_clip(region),
                            previous_scissor,
                            previous_scissor_enabled,
                        );
                        self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                    };
                    if slot == 2 && overlay.hub().is_none() {
                        let cutouts = [
                            controls[0].as_ref().map(|(geom, _)| geom.ink_cutout),
                            controls[1].as_ref().map(|(geom, _)| geom.ink_cutout),
                            switch_cutouts[0],
                            switch_cutouts[1],
                            switch_cutouts[2],
                        ];
                        for region in panel::control_text_clips([px, py, w, h], clip, cutouts) {
                            draw(region);
                        }
                    } else {
                        draw(clip);
                    }
                }
            }
            self.sysui_apply_list_clip(gl, None, previous_scissor, previous_scissor_enabled);
            if let (Some(frame), Some((tex, w, h))) = (detail.image, image)
                && let Some([ix, iy, iw, ih]) = panel::letterbox(frame, w as f32, h as f32)
            {
                gl.Uniform4f(text_rect, ix, iy, iw, ih);
                gl.BindTexture(ffi::TEXTURE_2D, tex);
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            }
            // Row icons of the launcher and the switcher, in the same pass:
            // same program, same content alpha as the text. A row drawn here
            // has already lost its generic glyph from the rasterized text
            // (the poll re-rasterized it when the texture landed), so glyph
            // and icon never show side by side; a row still decoding — or
            // one that will never resolve — keeps the glyph placeholder.
            if let (Some(icons), Some(_items_pos)) =
                (self.system_ui_row_icons.as_deref(), layout.items)
                && layout.row_height > 0.0
            {
                for (row, icon) in icons.iter().enumerate() {
                    let Some(path) = icon.as_deref() else {
                        continue;
                    };
                    let Some(&(tex, img_w, img_h)) = self.system_ui_row_icon_cache.get(path) else {
                        continue;
                    };
                    let Some((origin, clip)) = layout.row_origin(row) else {
                        continue;
                    };
                    self.sysui_apply_list_clip(
                        gl,
                        map_clip(clip),
                        previous_scissor,
                        previous_scissor_enabled,
                    );
                    let frame = if let Some(grid) = overlay.hub() {
                        let Some((media_row, tile)) = grid.media() else {
                            continue;
                        };
                        if media_row != row {
                            continue;
                        }
                        tile.art_frame(origin)
                    } else {
                        panel::row_icon_frame(origin, layout.row_height, row, layout.row_icons)
                    };
                    let Some([ix, iy, iw, ih]) =
                        panel::letterbox(frame, img_w as f32, img_h as f32)
                    else {
                        continue;
                    };
                    gl.Uniform4f(text_rect, ix, iy, iw, ih);
                    gl.BindTexture(ffi::TEXTURE_2D, tex);
                    self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                }
            }
            self.sysui_apply_list_clip(gl, None, previous_scissor, previous_scissor_enabled);

            gl.BindVertexArray(0);
            gl.UseProgram(0);
        }
    }

    fn toast_viewport(&self, id: u64) -> ToastViewport {
        self.status_toast
            .filter(|&(slot, _)| slot == id)
            .map(|(_, viewport)| viewport)
            .unwrap_or(ToastViewport {
                rect: [0.0, 0.0, self.screen_w as f32, self.screen_h as f32],
                scale: 1.0,
            })
    }

    /// Rasterize (and cache) one toast's title/body and action-label textures.
    unsafe fn update_toast_textures(
        &mut self,
        gl: &ffi::Gles2,
        id: u64,
        toast: &crate::backend::api::ToastNotification,
    ) {
        if self.toast_textures.contains_key(&id) {
            return;
        }
        let config = crate::config::CONFIG.load();
        let description = config.system_ui_font();
        let viewport = self.toast_viewport(id);
        let size =
            crate::backend::compositor_font::ui_font_pixel_size(description) * viewport.scale;
        let ui = ui_theme::palette();
        use crate::backend::compositor_common::toast as toast_layout;
        let fit = |text: &str, max_width: u32| {
            crate::backend::compositor_font::fit_ui_text_lines(text, description, size, max_width)
        };
        let mut set = ToastTextureSet {
            text: [None, None],
            buttons: Vec::with_capacity(toast.actions.len()),
        };
        // Title in the brightest ink, body one step down. A known sender is
        // baked into the title texture as a dimmer line above it, so the draw
        // pass — and every card without a sender — needs no sender case.
        let title = fit(&toast.title, viewport.text_limit());
        set.text[0] = if toast.app.is_empty() {
            unsafe { rasterize_toast_text(gl, &title, description, size, ui.value_ink) }
        } else {
            let sender = fit(&toast.app, viewport.text_limit());
            unsafe { rasterize_toast_title_with_sender(gl, &sender, &title, description, size, ui) }
        };
        let body = fit(&toast.body, viewport.text_limit());
        set.text[1] = unsafe { rasterize_toast_text(gl, &body, description, size, ui.label_ink) };
        for action in &toast.actions {
            let text = fit(
                &action.label,
                toast_layout::max_action_label_width(self.screen_w as f32),
            );
            set.buttons
                .push(unsafe { rasterize_toast_text(gl, &text, description, size, ui.chip_ink) });
        }
        self.toast_textures.insert(id, set);
    }

    /// Delete cached textures for the given retired toast ids.
    unsafe fn free_toast_textures(&mut self, gl: &ffi::Gles2, ids: &[u64]) {
        for id in ids {
            if let Some(set) = self.toast_textures.remove(id) {
                for slot in set.text.into_iter().chain(set.buttons).flatten() {
                    unsafe { gl.DeleteTextures(1, &slot.0) };
                }
            }
        }
    }

    /// Transient notification cards stacked in the top-right corner: rounded
    /// card, drop shadow, urgency accent stripe, title over dimmer body, an
    /// optional row of action chips, and a fade in/out envelope shared with
    /// the X11 backend.
    unsafe fn render_toasts(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear: bool,
    ) -> super::fbo_provenance::OccludedRows {
        let mut covered = super::fbo_provenance::OccludedRows::default();
        let now = std::time::Instant::now();
        let mut removed = std::mem::take(&mut self.toast_retired);
        removed.extend(self.toast_stack.prune(now));
        unsafe { self.free_toast_textures(gl, &removed) };
        if self.toast_stack.is_empty() {
            self.toast_rects.clear();
            self.refresh_toast_hover(now);
            return covered;
        }
        // Rebuilt below from the cards actually drawn this frame, so
        // hover/click hit-testing never sees stale geometry.
        self.toast_rects.clear();

        use crate::backend::compositor_common::toast;

        // The pump runs at display rate only while a card's envelope or open
        // spring moves, so the per-frame working set is the Copy triple
        // only. A notification's strings are cloned once, on the frame that
        // rasterizes its textures, never per frame.
        let mut toasts: Vec<(u64, u8, f32)> = self
            .toast_stack
            .iter()
            .map(|toast| (toast.id, toast.notification.urgency, toast.alpha(now)))
            .collect();
        // A local approval must not get pushed below the visible stack
        // by an unrelated notification. Only compositor-owned IDs qualify.
        if let Some((slot, _)) = self.status_toast
            && let Some(index) = toasts.iter().position(|&(id, _, _)| id == slot)
        {
            toasts[..=index].rotate_right(1);
        }
        for &(id, _, _) in &toasts {
            if self.toast_textures.contains_key(&id) {
                continue;
            }
            let Some(notification) = self
                .toast_stack
                .get(id)
                .map(|toast| toast.notification.clone())
            else {
                continue;
            };
            unsafe { self.update_toast_textures(gl, id, &notification) };
        }

        let ui = ui_theme::palette();
        self.ensure_glass_backdrop(gl, ui, projection, scene_linear);
        let motion_enabled = crate::config::CONFIG.load().motion_enabled();
        let button_hover = self.toast_button_hover;
        // The stack hangs off the bar; the shared geometry owns the OSD slot
        // reservation and the per-card offsets so both backends place the
        // stack identically.
        let desktop_dock = self.island_dock();
        let hud_h = if self.debug_hud_enabled {
            self.hud_island.size().1
        } else {
            0.0
        };
        let mut top = toast::stack_start_in(
            self.osd_slot.get().is_some(),
            hud_h,
            desktop_dock.stack_limit(),
        );

        unsafe {
            gl.BindVertexArray(self.quad_vao);
            let text_rect = super::get_uniform_loc(gl, self.sysui_text_program, "u_rect");
            let text_proj = super::get_uniform_loc(gl, self.sysui_text_program, "u_projection");
            let text_tex = super::get_uniform_loc(gl, self.sysui_text_program, "u_texture");
            let text_opacity = super::get_uniform_loc(gl, self.sysui_text_program, "u_opacity");

            for &(id, urgency, alpha) in &toasts {
                let viewport = self.toast_viewport(id);
                let scale = viewport.scale;
                let (pad, pad_left) = toast::card_pad(viewport.logical_width());
                let body_gap = toast::body_gap(viewport.rect[3] / scale);
                let status = self.status_toast.is_some_and(|(slot, _)| slot == id);
                let (dock, pad, pad_left, body_gap) = if status {
                    (
                        self.island_dock_in(viewport.rect),
                        (pad * scale).round(),
                        (pad_left * scale).round(),
                        (body_gap * scale).round(),
                    )
                } else {
                    (desktop_dock, pad, pad_left, body_gap)
                };
                let stack_limit = dock.stack_limit();
                let slots = self
                    .toast_textures
                    .get(&id)
                    .map(|set| set.text)
                    .unwrap_or([None, None]);
                // The chip row is a fixed array: the stack caps actions at
                // `MAX_TOAST_ACTIONS` before anyone sees them.
                let mut button_slots = [None; toast::MAX_TOAST_ACTIONS];
                let mut button_count = 0;
                if let Some(set) = self.toast_textures.get(&id) {
                    for (slot, texture) in button_slots.iter_mut().zip(&set.buttons) {
                        *slot = *texture;
                        button_count += 1;
                    }
                }
                let button_slots = &button_slots[..button_count];
                let (title_w, title_h) = slots[0]
                    .map(|(_, w, h)| (w as f32, h as f32))
                    .unwrap_or((0.0, 0.0));
                let (body_w, body_h) = slots[1]
                    .map(|(_, w, h)| (w as f32, h as f32))
                    .unwrap_or((0.0, 0.0));
                let mut button_widths = [0.0f32; toast::MAX_TOAST_ACTIONS];
                for (width, slot) in button_widths.iter_mut().zip(button_slots) {
                    *width = slot.map(|(_, w, _)| w as f32).unwrap_or(0.0);
                }
                let button_widths = &button_widths[..button_count];
                let content_w = title_w
                    .max(body_w)
                    .max(toast::action_row_width(button_widths))
                    .clamp(
                        (toast::min_text_width(viewport.logical_width()) * scale).floor(),
                        viewport.text_limit() as f32,
                    );
                let target_w = content_w + pad_left + pad;
                let mut target_h = 2.0 * pad + title_h;
                if body_h > 0.0 {
                    target_h += body_gap + body_h;
                }
                if button_count > 0 {
                    target_h += toast::action_row_extra_h(button_widths, content_w);
                }
                if status && !toast::stack_room(top, target_h, stack_limit) {
                    top = 0.0;
                }
                if !toast::stack_room(top, target_h, stack_limit) {
                    break;
                }

                let (card_w, card_h) =
                    self.toast_stack
                        .advance_motion(id, now, target_w, target_h, motion_enabled);
                let [x, y, card_w, card_h] = dock.contained_rect(card_w, card_h, top);
                // The labels are already full-size while the background
                // springs open. Keep even those frames on the local head.
                let (text_x, text_y) = if status {
                    let [left, top, ..] = dock.contained_rect(target_w, target_h, top);
                    (left.round(), top.round())
                } else {
                    (x, y)
                };
                // The chip row hangs under the text block, aligned with it,
                // wrapping to the placed card's inner width.
                let text_bottom =
                    pad + title_h + if body_h > 0.0 { body_gap + body_h } else { 0.0 };
                let inner_w = (card_w - pad_left - pad).max(0.0);
                let button_rects = toast::action_row_layout(
                    button_widths,
                    x + pad_left,
                    y + text_bottom + toast::action_row_top_gap(content_w),
                    inner_w,
                );
                // Only the card actually touching the bar squares off; the
                // dock also refuses to square anything when there is no bar.
                let (radius_top, radius) = dock.radii(card_h, ui.toast_radius * scale, top);
                let a = alpha;
                let opened = (card_w / target_w.max(1.0)).clamp(0.0, 1.0);
                let content_a = a * opened * opened;
                let accent = match urgency {
                    2 => toast::urgency_accent(2),
                    0 => toast::urgency_accent(0),
                    _ => self.border_gradient_color_a,
                };

                // Record the actual quads, including labels which can
                // extend beyond the card while its opening spring runs.
                covered.include(y, card_h);
                // No drop shadow: the top edge is flush with the bar, and a
                // shadow spreading up over it is the seam this removes.
                self.ui_fill_island(
                    gl,
                    projection,
                    ui,
                    x,
                    y,
                    card_w,
                    card_h,
                    radius,
                    radius_top,
                    ui.toast,
                    a,
                    scene_linear,
                );
                if let Some([sx, sy, sw, sh]) = toast::stripe_rect([x, y, card_w, card_h]) {
                    self.sysui_fill_rounded(
                        gl,
                        sx,
                        sy,
                        sw,
                        sh,
                        1.5,
                        [accent[0], accent[1], accent[2], 0.9 * content_a],
                    );
                }
                // Action chips: raised chip fill with an accent hairline; the
                // hovered chip trades its fill for an accent wash.
                for (index, rect) in button_rects.iter().enumerate() {
                    covered.include(rect[1], rect[3]);
                    let hovered = button_hover == Some((id, index));
                    let fill = if hovered {
                        [accent[0], accent[1], accent[2], 0.45 * content_a]
                    } else {
                        UiPalette::faded(ui.chip, content_a)
                    };
                    self.sysui_fill_rounded(
                        gl,
                        rect[0],
                        rect[1],
                        rect[2],
                        rect[3],
                        ui.chip_radius_for(rect[3]),
                        fill,
                    );
                    self.sysui_stroke_rounded(
                        gl,
                        rect[0],
                        rect[1],
                        rect[2],
                        rect[3],
                        ui.chip_radius_for(rect[3]),
                        1.0,
                        [accent[0], accent[1], accent[2], 0.8 * content_a],
                    );
                }

                self.use_sysui_text_program(gl, scene_linear);
                gl.UniformMatrix4fv(text_proj, 1, ffi::FALSE as u8, projection.as_ptr());
                gl.Uniform1i(text_tex, 0);
                gl.Uniform1f(text_opacity, content_a);
                gl.ActiveTexture(ffi::TEXTURE0);
                if let Some((tex, w, h)) = slots[0] {
                    covered.include(text_y + pad, h as f32);
                    gl.Uniform4f(
                        text_rect,
                        text_x + pad_left,
                        text_y + pad,
                        w as f32,
                        h as f32,
                    );
                    gl.BindTexture(ffi::TEXTURE_2D, tex);
                    self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                }
                if let Some((tex, w, h)) = slots[1] {
                    let label_y = text_y + pad + title_h + body_gap;
                    covered.include(label_y, h as f32);
                    gl.Uniform4f(text_rect, text_x + pad_left, label_y, w as f32, h as f32);
                    gl.BindTexture(ffi::TEXTURE_2D, tex);
                    self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                }
                for (index, rect) in button_rects.iter().enumerate() {
                    if let Some((tex, w, h)) = button_slots.get(index).copied().flatten() {
                        // Centered in the chip.
                        let label_y = rect[1] + (rect[3] - h as f32) / 2.0;
                        covered.include(label_y, h as f32);
                        gl.Uniform4f(
                            text_rect,
                            rect[0] + (rect[2] - w as f32) / 2.0,
                            label_y,
                            w as f32,
                            h as f32,
                        );
                        gl.BindTexture(ffi::TEXTURE_2D, tex);
                        self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
                    }
                }

                // Recorded after the chip labels drew from it, so the layout
                // moves into the hit-test geometry instead of being cloned.
                self.toast_rects.push(toast::ToastRects {
                    id,
                    card: [x, y, card_w, card_h],
                    buttons: button_rects,
                });

                top = toast::stack_next_in(top, target_h, stack_limit);
            }
            gl.BindVertexArray(0);
            gl.UseProgram(0);
        }
        // Cards re-flow when a neighbour expires, so one can slide under — or
        // out from under — a motionless pointer. The pause follows the
        // geometry just recorded, not the last motion event.
        self.refresh_toast_hover(now);
        covered
    }

    /// Upload the shared Eva typography only when content, font or theme changes.
    unsafe fn update_eva_texture(
        &mut self,
        gl: &ffi::Gles2,
        text: &str,
        width: u32,
        now: std::time::Instant,
    ) {
        let config = crate::config::CONFIG.load();
        let font = config.system_ui_font();
        let ink = ui_theme::palette().osd_ink;
        let raster = self.eva_overlay.text_raster(now, width);
        let cache_key = format!(
            "{width}|{text}|{font}|{ink:?}|{}|{}|{}",
            raster.width, raster.height, raster.layout_key
        );
        if self
            .eva_texture
            .as_ref()
            .is_some_and(|(cached, _, _, _)| cached == &cache_key)
        {
            return;
        }
        if let Some((_, tex, _, _)) = self.eva_texture.take() {
            unsafe { gl.DeleteTextures(1, &tex) };
        }
        let (pixels, w, h) = (&raster.pixels, raster.width, raster.height);
        if w == 0 || h == 0 {
            return;
        }
        unsafe {
            let mut tex = 0;
            gl.GenTextures(1, &mut tex);
            gl.BindTexture(ffi::TEXTURE_2D, tex);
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
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);
            self.eva_texture = Some((cache_key, tex, w, h));
        }
    }

    unsafe fn update_osd_texture(&mut self, gl: &ffi::Gles2, text: &str) {
        if self
            .osd_texture
            .as_ref()
            .is_some_and(|(cached, _, _, _)| cached == text)
        {
            return;
        }
        if let Some((_, tex, _, _)) = self.osd_texture.take() {
            unsafe { gl.DeleteTextures(1, &tex) };
        }
        let config = crate::config::CONFIG.load();
        let description = config.system_ui_font();
        let size = crate::backend::compositor_font::ui_font_pixel_size(description);
        let (pixels, w, h) = crate::backend::compositor_font::render_ui_text_to_rgba(
            text,
            description,
            size,
            ui_theme::palette().osd_ink,
        );
        if w == 0 || h == 0 {
            return;
        }
        unsafe {
            let mut tex = 0;
            gl.GenTextures(1, &mut tex);
            gl.BindTexture(ffi::TEXTURE_2D, tex);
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
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);
            self.osd_texture = Some((text.to_string(), tex, w, h));
        }
    }

    /// Draw the single immutable atlas node; this is not retirement evidence.
    unsafe fn render_companion_node(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear: bool,
    ) {
        let Some(node) = self.companion_node.clone() else {
            if let Some((_, tex)) = self.companion_texture.take() {
                unsafe {
                    gl.DeleteTextures(1, &tex);
                }
            }
            return;
        };
        unsafe {
            if self
                .companion_texture
                .as_ref()
                .is_none_or(|(revision, _)| *revision != node.revision)
            {
                if let Some((_, tex)) = self.companion_texture.take() {
                    gl.DeleteTextures(1, &tex);
                }
                let mut tex = 0;
                gl.GenTextures(1, &mut tex);
                gl.BindTexture(ffi::TEXTURE_2D, tex);
                gl.TexImage2D(
                    ffi::TEXTURE_2D,
                    0,
                    ffi::RGBA as i32,
                    node.width as i32,
                    node.height as i32,
                    0,
                    ffi::RGBA,
                    ffi::UNSIGNED_BYTE,
                    node.pixels.as_ptr().cast(),
                );
                gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
                gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);
                self.companion_texture = Some((node.revision, tex));
            }
            let Some((_, tex)) = self.companion_texture else {
                return;
            };
            gl.BindVertexArray(self.quad_vao);
            self.use_sysui_text_program(gl, scene_linear);
            let rp = super::get_uniform_loc(gl, self.sysui_text_program, "u_rect");
            let pp = super::get_uniform_loc(gl, self.sysui_text_program, "u_projection");
            let tp = super::get_uniform_loc(gl, self.sysui_text_program, "u_texture");
            let op = super::get_uniform_loc(gl, self.sysui_text_program, "u_opacity");
            gl.UniformMatrix4fv(pp, 1, ffi::FALSE as u8, projection.as_ptr());
            gl.Uniform1i(tp, 0);
            gl.Uniform1f(op, 1.);
            gl.ActiveTexture(ffi::TEXTURE0);
            let [x, y, w, h] = node.rect;
            gl.Uniform4f(rp, x, y, w, h);
            gl.BindTexture(ffi::TEXTURE_2D, tex);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            self.companion_drawn_this_frame = gl.GetError() == ffi::NO_ERROR;
            gl.BindVertexArray(0);
            gl.UseProgram(0);
        }
    }

    unsafe fn render_eva_overlay(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear: bool,
    ) {
        if !self.eva_overlay.visible() {
            return;
        }
        let now = std::time::Instant::now();
        let alpha = self.eva_overlay.alpha(now);
        let text = self.eva_overlay.label(now);
        let accent = self.eva_overlay.accent(now);
        let rect = self
            .eva_overlay
            .rect([self.screen_w as f32, self.screen_h as f32]);
        let mic_bars = self.eva_overlay.mic_bars(rect, now);
        let progress = self
            .eva_overlay
            .progress_fill(now)
            .zip(self.eva_overlay.progress_rect(rect));
        self.eva_overlay.mark_drawn(now);
        unsafe { self.update_eva_texture(gl, &text, self.eva_overlay.text_width(rect[2]), now) };
        let Some((tex, tw, th)) = self.eva_texture.as_ref().map(|(_, t, w, h)| (*t, *w, *h)) else {
            return;
        };
        let [x, y, w, h] = rect;
        let ui = ui_theme::palette();
        let mic_color = if ui.osd_ink[..3]
            .iter()
            .map(|value| *value as u32)
            .sum::<u32>()
            < 384
        {
            [0.05, 0.50, 0.36, 1.0]
        } else {
            [0.16, 0.72, 0.56, 1.0]
        };
        self.ensure_glass_backdrop(gl, ui, projection, scene_linear);
        unsafe {
            gl.BindVertexArray(self.quad_vao);
            self.ui_fill_island(
                gl,
                projection,
                ui,
                x,
                y,
                w,
                h,
                ui.osd_radius,
                ui.osd_radius,
                ui.osd,
                alpha,
                scene_linear,
            );
            let rail_width = (w - 48.0).clamp(1.0, 32.0);
            let rail_height = 2.0_f32.min(h * 0.2);
            self.sysui_fill_rounded(
                gl,
                x + (w - rail_width) * 0.5,
                y + 10.0_f32.min(h * 0.15),
                rail_width,
                rail_height,
                rail_height * 0.5,
                [accent[0], accent[1], accent[2], alpha],
            );
            // Match the X11 meter geometry: green sampled microphone bars
            // and a separate blue rail containing only verified completion.
            for ([bx, by, bw, bh], active) in mic_bars {
                let color = if active { mic_color } else { ui.slider_track };
                self.sysui_fill_rounded(
                    gl,
                    bx,
                    by,
                    bw,
                    bh,
                    bw.min(bh) * 0.5,
                    [color[0], color[1], color[2], color[3] * alpha],
                );
            }
            if let Some((fill, [px, py, pw, ph])) = progress {
                self.sysui_fill_rounded(
                    gl,
                    px,
                    py,
                    pw,
                    ph,
                    ph * 0.5,
                    [
                        ui.slider_track[0],
                        ui.slider_track[1],
                        ui.slider_track[2],
                        ui.slider_track[3] * alpha,
                    ],
                );
                if fill > 0.0 {
                    let width = pw * fill;
                    self.sysui_fill_rounded(
                        gl,
                        px,
                        py,
                        width,
                        ph,
                        (ph * 0.5).min(width * 0.5),
                        [0.30, 0.49, 0.90, alpha],
                    );
                }
            }
            self.use_sysui_text_program(gl, scene_linear);
            let rp = super::get_uniform_loc(gl, self.sysui_text_program, "u_rect");
            let pp = super::get_uniform_loc(gl, self.sysui_text_program, "u_projection");
            let tp = super::get_uniform_loc(gl, self.sysui_text_program, "u_texture");
            let op = super::get_uniform_loc(gl, self.sysui_text_program, "u_opacity");
            gl.UniformMatrix4fv(pp, 1, ffi::FALSE as u8, projection.as_ptr());
            gl.Uniform1i(tp, 0);
            gl.Uniform1f(op, alpha);
            gl.ActiveTexture(ffi::TEXTURE0);
            let [tx, ty, lw, lh] = self.eva_overlay.text_rect(rect, [tw, th]);
            gl.Uniform4f(rp, tx, ty, lw, lh);
            gl.BindTexture(ffi::TEXTURE_2D, tex);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);
            gl.BindVertexArray(0);
            gl.UseProgram(0);
        }
    }

    unsafe fn render_osd(&mut self, gl: &ffi::Gles2, projection: &[f32; 16], scene_linear: bool) {
        let now = std::time::Instant::now();
        if self.osd_slot.prune(now) {
            if let Some((_, tex, _, _)) = self.osd_texture.take() {
                unsafe { gl.DeleteTextures(1, &tex) };
            }
        }
        let Some(osd) = self.osd_slot.get() else {
            return;
        };
        let a = osd.alpha(now);
        let (icon, label) = osd.icon_and_label();
        let fill_over = osd.fill_over_limit();
        let target_w = osd.card_width();
        let text = format!("{icon}  {label}");
        unsafe { self.update_osd_texture(gl, &text) };
        let Some((tex, text_w, text_h)) =
            self.osd_texture.as_ref().map(|&(_, tex, w, h)| (tex, w, h))
        else {
            return;
        };

        let ui = ui_theme::palette();
        self.ensure_glass_backdrop(gl, ui, projection, scene_linear);
        let target_h = crate::backend::compositor_common::osd::OSD_CARD_HEIGHT;
        let accent = self.border_gradient_color_a;

        let dock = self.island_dock();
        let motion_enabled = crate::config::CONFIG.load().motion_enabled();
        let fill = self
            .osd_slot
            .advance_fill(now, motion_enabled)
            .map(|(level, moving)| {
                self.needs_render |= moving;
                level
            });
        let (card_w, card_h) =
            self.osd_slot
                .motion_mut()
                .advance_with_motion(now, target_w, target_h, motion_enabled);
        let hud_h = if self.debug_hud_enabled {
            self.hud_island.size().1
        } else {
            0.0
        };
        let y_off =
            crate::backend::compositor_common::toast::osd_offset_in(hud_h, dock.stack_limit());
        let [x, y, cw, ch] = dock.contained_rect(card_w, card_h, y_off);
        let (radius_top, radius) = dock.radii(ch, ui.osd_radius, y_off);
        // Contents appear as the card makes room for them, rather than
        // overflowing a card that is still only a seed wide.
        let opened = (card_w / target_w.max(1.0)).clamp(0.0, 1.0);
        let content_a = a * opened * opened;

        unsafe {
            gl.BindVertexArray(self.quad_vao);

            // No drop shadow: the top edge is flush with the bar, and a shadow
            // spreading up over it is exactly the seam the effect removes.
            self.ui_fill_island(
                gl,
                projection,
                ui,
                x,
                y,
                cw,
                ch,
                radius,
                radius_top,
                ui.osd,
                a,
                scene_linear,
            );

            // Progress bar: dim track + accent fill. Label-only kinds (media)
            // report no fill and give the whole card to the text.
            if let Some(fill) = fill
                && let Some((track, fill_r)) =
                    crate::backend::compositor_common::osd::slider_bar([x, y, cw, ch], fill)
            {
                self.sysui_fill_rounded(
                    gl,
                    track[0],
                    track[1],
                    track[2],
                    track[3],
                    track[3] / 2.0,
                    UiPalette::faded(ui.slider_track, content_a),
                );
                if fill_r[2] > 0.0 {
                    let fill_rgb = if fill_over {
                        ui_theme::palette().meter_over()
                    } else {
                        accent
                    };
                    self.sysui_fill_rounded(
                        gl,
                        fill_r[0],
                        fill_r[1],
                        fill_r[2],
                        fill_r[3],
                        fill_r[3] / 2.0,
                        [fill_rgb[0], fill_rgb[1], fill_rgb[2], 0.95 * content_a],
                    );
                }
            }

            self.use_sysui_text_program(gl, scene_linear);
            let text_rect = super::get_uniform_loc(gl, self.sysui_text_program, "u_rect");
            let text_proj = super::get_uniform_loc(gl, self.sysui_text_program, "u_projection");
            let text_tex = super::get_uniform_loc(gl, self.sysui_text_program, "u_texture");
            let text_opacity = super::get_uniform_loc(gl, self.sysui_text_program, "u_opacity");
            gl.UniformMatrix4fv(text_proj, 1, ffi::FALSE as u8, projection.as_ptr());
            gl.Uniform1i(text_tex, 0);
            gl.Uniform1f(text_opacity, content_a);
            gl.ActiveTexture(ffi::TEXTURE0);
            let [lx, ly, lw, lh] = crate::backend::compositor_common::osd::label_rect(
                [x, y, cw, ch],
                text_w as f32,
                text_h as f32,
                fill.is_some(),
            );
            gl.Uniform4f(text_rect, lx, ly, lw, lh);
            gl.BindTexture(ffi::TEXTURE_2D, tex);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);

            gl.BindVertexArray(0);
            gl.UseProgram(0);
        }
    }

    /// Rasterize (and cache) the REC-chip label texture; re-render only when
    /// the shown second flips. Same text-keyed caching rule as the OSD label.
    unsafe fn update_recording_indicator_texture(&mut self, gl: &ffi::Gles2, text: &str) {
        if self
            .recording_indicator_texture
            .as_ref()
            .is_some_and(|(cached, _, _, _)| cached == text)
        {
            return;
        }
        if let Some((_, tex, _, _)) = self.recording_indicator_texture.take() {
            unsafe { gl.DeleteTextures(1, &tex) };
        }
        let config = crate::config::CONFIG.load();
        let description = config.system_ui_font();
        let size = crate::backend::compositor_font::ui_font_pixel_size(description);
        let (pixels, w, h) = crate::backend::compositor_font::render_ui_text_to_rgba(
            text,
            description,
            size,
            ui_theme::palette().osd_ink,
        );
        if w == 0 || h == 0 {
            return;
        }
        unsafe {
            let mut tex = 0;
            gl.GenTextures(1, &mut tex);
            gl.BindTexture(ffi::TEXTURE_2D, tex);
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
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);
            self.recording_indicator_texture = Some((text.to_string(), tex, w, h));
        }
    }

    /// The persistent "recording in progress" chip: a red dot and a running
    /// clock in each visible output's bottom-right corner. Ordinary frame
    /// readbacks precede this post-delivery draw. Returns the largest drawn
    /// chip height for MIC stacking.
    unsafe fn render_recording_indicator(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear: bool,
    ) -> Option<f32> {
        use crate::backend::compositor_common::recording_indicator as indicator;

        let Some(label) = indicator::recording_indicator_label(
            self.recording.is_active(),
            self.recording.elapsed(),
            self.recording.microphone_omitted(),
        ) else {
            return None;
        };
        unsafe { self.update_recording_indicator_texture(gl, &label) };
        let Some((tex, text_w, text_h)) = self
            .recording_indicator_texture
            .as_ref()
            .map(|&(_, tex, w, h)| (tex, w, h))
        else {
            return None;
        };

        let ui = ui_theme::palette();
        let viewports = indicator::recording_indicator_viewports(
            (self.screen_w, self.screen_h),
            self.monitors.iter().map(|&(_, x, y, w, h, _)| (x, y, w, h)),
        );
        let placements = indicator::recording_indicator_placements(
            &viewports,
            Some((text_w as f32, text_h as f32)),
            None,
        );
        let mut drawn_height = None;
        for layout in placements.recording {
            let [chip_x, chip_y, chip_w, chip_h] = layout.chip;

            unsafe {
                // The recording capture above restores the frame's blend state as
                // *disabled*; the pill and the glyph coverage both need the
                // compositor's canonical premultiplied state back.
                self.enable_premultiplied_blend(gl);
                self.bind_quad_vao(gl);
                gl.UseProgram(self.border_program);
                self.set_projection_uniform(gl, self.border_uniforms.projection, projection);
                gl.Uniform1i(self.border_uniforms.scene_linear, i32::from(scene_linear));
                // Flat pill rather than frosted glass: the chip is up for the
                // whole recording, and a glass backdrop re-blurs the screen on
                // every one of those frames.
                self.sysui_fill_rounded(gl, chip_x, chip_y, chip_w, chip_h, chip_h / 2.0, ui.osd);
                let mut rec_dot = indicator::dot_color();
                rec_dot[3] = indicator::dot_alpha(self.recording.elapsed().unwrap_or_default());
                self.sysui_fill_rounded(
                    gl,
                    layout.dot[0],
                    layout.dot[1],
                    layout.dot[2],
                    layout.dot[3],
                    layout.dot[2].min(layout.dot[3]) * 0.5,
                    rec_dot,
                );

                self.use_sysui_text_program(gl, scene_linear);
                let text_rect = super::get_uniform_loc(gl, self.sysui_text_program, "u_rect");
                let text_proj = super::get_uniform_loc(gl, self.sysui_text_program, "u_projection");
                let text_tex = super::get_uniform_loc(gl, self.sysui_text_program, "u_texture");
                let text_opacity = super::get_uniform_loc(gl, self.sysui_text_program, "u_opacity");
                gl.UniformMatrix4fv(text_proj, 1, ffi::FALSE as u8, projection.as_ptr());
                gl.Uniform1i(text_tex, 0);
                gl.Uniform1f(text_opacity, 1.0);
                gl.ActiveTexture(ffi::TEXTURE0);
                gl.Uniform4f(
                    text_rect,
                    layout.text[0],
                    layout.text[1],
                    layout.text[2],
                    layout.text[3],
                );
                gl.BindTexture(ffi::TEXTURE_2D, tex);
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);

                gl.BindVertexArray(0);
                gl.UseProgram(0);
            }
            drawn_height = Some(drawn_height.map_or(chip_h, |height: f32| height.max(chip_h)));
        }
        drawn_height
    }

    /// Cache the MIC label texture; redraw only when elapsed seconds or phase change.
    unsafe fn update_mic_indicator_texture(&mut self, gl: &ffi::Gles2, text: &str) {
        if self
            .mic_indicator_texture
            .as_ref()
            .is_some_and(|(cached, _, _, _)| cached == text)
        {
            return;
        }
        if let Some((_, tex, _, _)) = self.mic_indicator_texture.take() {
            unsafe { gl.DeleteTextures(1, &tex) };
        }
        let config = crate::config::CONFIG.load();
        let description = config.system_ui_font();
        let size = crate::backend::compositor_font::ui_font_pixel_size(description);
        let (pixels, w, h) = crate::backend::compositor_font::render_ui_text_to_rgba(
            text,
            description,
            size,
            ui_theme::palette().osd_ink,
        );
        if w == 0 || h == 0 {
            return;
        }
        unsafe {
            let mut tex = 0;
            gl.GenTextures(1, &mut tex);
            gl.BindTexture(ffi::TEXTURE_2D, tex);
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
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);
            self.mic_indicator_texture = Some((text.to_string(), tex, w, h));
        }
    }

    /// The persistent capture/finalization status chip for standalone audio
    /// recording: elapsed time with a live dot, or neutral saving status,
    /// parked in the REC
    /// chip's bottom-right slot — directly above the REC chip (`rec_chip_h`
    /// is the height it drew this frame) when both recordings run together.
    /// Shares the REC chip's ordinary post-delivery draw stage.
    unsafe fn render_mic_indicator(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear: bool,
        rec_chip_h: Option<f32>,
    ) -> Option<f32> {
        use crate::backend::compositor_common::recording_indicator as indicator;

        let Some(label) = indicator::mic_indicator_label(self.mic_indicator_status) else {
            // Standalone audio stopped: the label texture goes with the chip.
            // The merged post-delivery block keeps running for one more frame
            // (its condition holds while the texture is still cached) so this
            // free lands while a GL context is current.
            if let Some((_, texture, _, _)) = self.mic_indicator_texture.take()
                && texture != 0
            {
                unsafe { gl.DeleteTextures(1, &texture) };
            }
            return None;
        };
        unsafe { self.update_mic_indicator_texture(gl, &label) };
        let Some((tex, text_w, text_h)) = self
            .mic_indicator_texture
            .as_ref()
            .map(|&(_, tex, w, h)| (tex, w, h))
        else {
            return None;
        };

        let ui = ui_theme::palette();
        let viewports = indicator::recording_indicator_viewports(
            (self.screen_w, self.screen_h),
            self.monitors.iter().map(|&(_, x, y, w, h, _)| (x, y, w, h)),
        );
        let placements = indicator::recording_indicator_placements(
            &viewports,
            rec_chip_h.and_then(|_| {
                self.recording_indicator_texture
                    .as_ref()
                    .map(|(_, _, w, h)| (*w as f32, *h as f32))
            }),
            Some((text_w as f32, text_h as f32)),
        );
        let mut drawn_height = None;
        for layout in placements.microphone {
            let [chip_x, chip_y, chip_w, chip_h] = layout.chip;

            unsafe {
                // The recording capture above restores the frame's blend state as
                // *disabled*; the pill and the glyph coverage both need the
                // compositor's canonical premultiplied state back.
                self.enable_premultiplied_blend(gl);
                self.bind_quad_vao(gl);
                gl.UseProgram(self.border_program);
                self.set_projection_uniform(gl, self.border_uniforms.projection, projection);
                gl.Uniform1i(self.border_uniforms.scene_linear, i32::from(scene_linear));
                // Flat pill rather than frosted glass, same as the REC chip: the
                // chip is up for the whole recording, and a glass backdrop
                // re-blurs the screen on every one of those frames.
                self.sysui_fill_rounded(gl, chip_x, chip_y, chip_w, chip_h, chip_h / 2.0, ui.osd);
                self.sysui_fill_rounded(
                    gl,
                    layout.dot[0],
                    layout.dot[1],
                    layout.dot[2],
                    layout.dot[3],
                    layout.dot[2].min(layout.dot[3]) * 0.5,
                    if self.mic_indicator_status.is_recording() {
                        indicator::dot_color()
                    } else {
                        ui_theme::UiPalette::ink(ui.osd_ink, 1.0)
                    },
                );

                self.use_sysui_text_program(gl, scene_linear);
                let text_rect = super::get_uniform_loc(gl, self.sysui_text_program, "u_rect");
                let text_proj = super::get_uniform_loc(gl, self.sysui_text_program, "u_projection");
                let text_tex = super::get_uniform_loc(gl, self.sysui_text_program, "u_texture");
                let text_opacity = super::get_uniform_loc(gl, self.sysui_text_program, "u_opacity");
                gl.UniformMatrix4fv(text_proj, 1, ffi::FALSE as u8, projection.as_ptr());
                gl.Uniform1i(text_tex, 0);
                gl.Uniform1f(text_opacity, 1.0);
                gl.ActiveTexture(ffi::TEXTURE0);
                gl.Uniform4f(
                    text_rect,
                    layout.text[0],
                    layout.text[1],
                    layout.text[2],
                    layout.text[3],
                );
                gl.BindTexture(ffi::TEXTURE_2D, tex);
                self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);

                gl.BindVertexArray(0);
                gl.UseProgram(0);
            }
            drawn_height = Some(drawn_height.map_or(chip_h, |height: f32| height.max(chip_h)));
        }
        drawn_height
    }

    unsafe fn update_capture_hint_texture(&mut self, gl: &ffi::Gles2, text: &str) {
        if self
            .capture_hint_texture
            .as_ref()
            .is_some_and(|(cached, _, _, _)| cached == text)
        {
            return;
        }
        if let Some((_, tex, _, _)) = self.capture_hint_texture.take() {
            unsafe { gl.DeleteTextures(1, &tex) };
        }
        let config = crate::config::CONFIG.load();
        let description = config.system_ui_font();
        let size = crate::backend::compositor_font::ui_font_pixel_size(description);
        let (pixels, w, h) = crate::backend::compositor_font::render_ui_text_to_rgba(
            text,
            description,
            size,
            ui_theme::palette().osd_ink,
        );
        if w == 0 || h == 0 {
            return;
        }
        let mut tex = 0;
        unsafe {
            gl.GenTextures(1, &mut tex);
            gl.BindTexture(ffi::TEXTURE_2D, tex);
            gl.TexImage2D(
                ffi::TEXTURE_2D,
                0,
                ffi::RGBA8 as i32,
                w as i32,
                h as i32,
                0,
                ffi::RGBA,
                ffi::UNSIGNED_BYTE,
                pixels.as_ptr() as *const _,
            );
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MIN_FILTER, ffi::LINEAR as i32);
            gl.TexParameteri(ffi::TEXTURE_2D, ffi::TEXTURE_MAG_FILTER, ffi::LINEAR as i32);
            gl.BindTexture(ffi::TEXTURE_2D, 0);
        }
        self.capture_hint_texture = Some((text.to_string(), tex, w, h));
    }

    unsafe fn render_capture_hint(
        &mut self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear: bool,
        bottom_lift: f32,
    ) {
        use crate::backend::compositor_common::capture_hint as hint;

        let Some(label) = self.capture_hint.clone() else {
            if let Some((_, texture, _, _)) = self.capture_hint_texture.take()
                && texture != 0
            {
                unsafe { gl.DeleteTextures(1, &texture) };
            }
            return;
        };
        unsafe { self.update_capture_hint_texture(gl, &label) };
        let Some((tex, text_w, text_h)) = self
            .capture_hint_texture
            .as_ref()
            .map(|&(_, tex, w, h)| (tex, w, h))
        else {
            return;
        };

        let ui = ui_theme::palette();
        let layout = hint::capture_hint_layout(
            self.screen_w as f32,
            self.screen_h as f32,
            text_w as f32,
            text_h as f32,
            bottom_lift,
        );
        let [chip_x, chip_y, chip_w, chip_h] = layout.chip;

        unsafe {
            self.enable_premultiplied_blend(gl);
            self.bind_quad_vao(gl);
            gl.UseProgram(self.border_program);
            self.set_projection_uniform(gl, self.border_uniforms.projection, projection);
            gl.Uniform1i(self.border_uniforms.scene_linear, i32::from(scene_linear));
            self.sysui_fill_rounded(gl, chip_x, chip_y, chip_w, chip_h, chip_h / 2.0, ui.osd);

            self.use_sysui_text_program(gl, scene_linear);
            let text_rect = super::get_uniform_loc(gl, self.sysui_text_program, "u_rect");
            let text_proj = super::get_uniform_loc(gl, self.sysui_text_program, "u_projection");
            let text_tex = super::get_uniform_loc(gl, self.sysui_text_program, "u_texture");
            let text_opacity = super::get_uniform_loc(gl, self.sysui_text_program, "u_opacity");
            gl.UniformMatrix4fv(text_proj, 1, ffi::FALSE as u8, projection.as_ptr());
            gl.Uniform1i(text_tex, 0);
            gl.Uniform1f(text_opacity, 1.0);
            gl.ActiveTexture(ffi::TEXTURE0);
            gl.Uniform4f(
                text_rect,
                layout.text[0],
                layout.text[1],
                layout.text[2],
                layout.text[3],
            );
            gl.BindTexture(ffi::TEXTURE_2D, tex);
            self.draw_arrays(gl, ffi::TRIANGLE_STRIP, 0, 4);

            gl.BindVertexArray(0);
            gl.UseProgram(0);
        }
    }

    #[allow(dead_code)]
    pub(crate) fn request_screenshot(
        &mut self,
        path: crate::backend::compositor_common::screenshot::ScreenshotDestination,
    ) -> Result<(), crate::backend::compositor_common::screenshot::ScreenshotBusy> {
        self.screenshot_requests.request_full(path)?;
        self.needs_render = true;
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) fn request_screenshot_region(
        &mut self,
        path: crate::backend::compositor_common::screenshot::ScreenshotDestination,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
    ) -> Result<(), crate::backend::compositor_common::screenshot::ScreenshotBusy> {
        self.screenshot_requests.request_region(path, x, y, w, h)?;
        self.needs_render = true;
        Ok(())
    }

    /// Render annotation strokes as GL_LINES using the line shader.
    unsafe fn render_annotations(
        &self,
        gl: &ffi::Gles2,
        projection: &[f32; 16],
        scene_linear: bool,
    ) {
        unsafe {
            gl.UseProgram(self.line_program);
            gl.UniformMatrix4fv(
                self.line_uniform_projection,
                1,
                ffi::FALSE as u8,
                projection.as_ptr(),
            );
            self.enable_premultiplied_blend(gl);

            for stroke in &self.annotation_strokes {
                if stroke.points.len() < 2 {
                    continue;
                }

                gl.LineWidth(stroke.width);
                let rgb = if scene_linear {
                    [stroke.color[0], stroke.color[1], stroke.color[2]].map(|c| {
                        if c <= 0.04045 {
                            c / 12.92
                        } else {
                            ((c + 0.055) / 1.055).powf(2.4)
                        }
                    })
                } else {
                    [stroke.color[0], stroke.color[1], stroke.color[2]]
                };
                gl.Uniform4f(
                    self.line_uniform_color,
                    rgb[0],
                    rgb[1],
                    rgb[2],
                    stroke.color[3],
                );

                // Build vertex data for GL_LINES (pairs of adjacent points)
                let mut vertices: Vec<f32> = Vec::with_capacity((stroke.points.len() - 1) * 4);
                for i in 0..stroke.points.len() - 1 {
                    let (x0, y0) = stroke.points[i];
                    let (x1, y1) = stroke.points[i + 1];
                    vertices.extend_from_slice(&[x0, y0, x1, y1]);
                }

                let mut vbo = 0u32;
                let mut vao = 0u32;
                gl.GenVertexArrays(1, &mut vao);
                gl.BindVertexArray(vao);
                gl.GenBuffers(1, &mut vbo);
                gl.BindBuffer(ffi::ARRAY_BUFFER, vbo);
                gl.BufferData(
                    ffi::ARRAY_BUFFER,
                    (vertices.len() * std::mem::size_of::<f32>()) as isize,
                    vertices.as_ptr() as *const _,
                    ffi::STREAM_DRAW,
                );

                gl.EnableVertexAttribArray(0);
                gl.VertexAttribPointer(0, 2, ffi::FLOAT, ffi::FALSE as u8, 8, std::ptr::null());

                let num_verts = ((stroke.points.len() - 1) * 2) as i32;
                self.draw_arrays(gl, ffi::LINES, 0, num_verts);

                gl.DisableVertexAttribArray(0);
                gl.BindBuffer(ffi::ARRAY_BUFFER, 0);
                gl.BindVertexArray(0);
                gl.DeleteBuffers(1, &vbo);
                gl.DeleteVertexArrays(1, &vao);
            }

            gl.LineWidth(1.0);
            gl.UseProgram(0);
        }
    }
}

#[cfg(test)]
mod glass_backdrop_contract_tests {
    /// The compact source of one `fn` item, without whitespace — the same
    /// narrowing the contract tests in `mod.rs` use, so a needle cannot match
    /// a mention in another function.
    fn compact_item(source: &str, needle: &str) -> String {
        let start = source.find(needle).expect("source item missing");
        let open = start
            + source[start..]
                .find('{')
                .expect("source item has no opening brace");
        let mut depth = 0usize;
        for (offset, byte) in source[open..].bytes().enumerate() {
            match byte {
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return source[start..open + offset + 1]
                            .chars()
                            .filter(|character| !character.is_whitespace())
                            .collect();
                    }
                }
                _ => {}
            }
        }
        panic!("source item has no closing brace");
    }

    /// Every pass that draws one of JWM's own cards has to ask for a backdrop
    /// before it fills.
    ///
    /// The fill itself is safe by construction: `ui_fill_island` is the one
    /// door, it tries the glass sheet first, and the flat fill behind it is
    /// module-private so no other file can reach past it. What is *not* safe is
    /// the first line. A pass that never asks for a capture silently takes that
    /// flat fallback and its card lands opaque under a glass theme — a bug that
    /// looks like a theme that did not apply. So the passes are listed here
    /// rather than trusted, and a new one has to join the list.
    #[test]
    fn every_chrome_card_pass_takes_a_backdrop_before_it_fills() {
        const RENDER: &str = include_str!("render.rs");
        const EXPOSE: &str = include_str!("expose.rs");
        const OVERVIEW: &str = include_str!("overview.rs");
        const TOOLBAR: &str = include_str!("screenshot_toolbar.rs");
        for (source, pass) in [
            (RENDER, "fn render_debug_hud_card("),
            (RENDER, "fn render_layout_filmstrip("),
            (RENDER, "fn render_tags_grid("),
            (RENDER, "fn render_system_ui_panel("),
            (RENDER, "fn render_toasts("),
            (RENDER, "fn render_osd("),
            // The tab strip's pass covers the dwell tooltip's chip too: the
            // chip is drawn from inside it, on the capture it took.
            (EXPOSE, "fn render_tab_bar("),
            (OVERVIEW, "fn render_overview("),
            (TOOLBAR, "fn render_screenshot_toolbar("),
        ] {
            let body = compact_item(source, pass);
            assert!(
                body.contains("self.ui_fill_island(") || body.contains("self.ui_fill_surface("),
                "{pass} stopped filling its card through the glass door"
            );
            assert!(
                body.contains("self.ensure_glass_backdrop(")
                    || body.contains("self.capture_glass_backdrop("),
                "{pass} fills a card without asking for a backdrop, so it draws flat"
            );
        }
    }

    /// A locked monitor is sensitive content, so its shade has to be on the
    /// frame before the capture view is derived — a screenshot, a recording
    /// or the remote viewer must show the shade, never what it covers. The
    /// lock shield follows the same rule from the same section.
    #[test]
    fn the_lock_shades_are_drawn_before_the_capture_view_is_derived() {
        let body = compact_item(include_str!("render.rs"), "pub(crate) fn render_frame(");
        let shades = body
            .find("self.render_monitor_shades(gl,&projection,tail_draws_linear);")
            .expect("the shade pass");
        let capture = body
            .find("self.encode_capture_view(gl,&projection);")
            .expect("the capture view");
        assert!(
            shades < capture,
            "a capture derived before the shades would show what they cover"
        );
    }

    /// The exposé grid is a scrim, live window thumbnails, a hover ring and
    /// labels — no card anywhere. It must stay out of the glass path entirely:
    /// frosting a thumbnail would blur the one thing the user opened the grid
    /// to pick out.
    #[test]
    fn the_expose_grid_frosts_nothing() {
        let body = compact_item(include_str!("expose.rs"), "fn render_expose(");
        assert!(!body.contains("self.ui_fill_island("));
        assert!(!body.contains("self.ui_fill_surface("));
        assert!(!body.contains("glass_backdrop"));
    }

    /// The frame start must ask whether the desktop changed instead of
    /// dropping the backdrop outright: an unconditional clear charges a
    /// full-screen Kawase to every frame that repaints an identical desktop.
    #[test]
    fn the_frame_start_invalidates_the_backdrop_conditionally() {
        let source = include_str!("render.rs");
        let body = compact_item(source, "pub(crate) fn render_frame(");
        assert!(body.contains("glass_backdrop_needs_invalidate("));
        assert!(
            !body.contains("self.glass_backdrop=None"),
            "the frame start must go through invalidate_glass_backdrop"
        );
    }

    /// Both captures own their copy. Pointing `glass_backdrop` straight at the
    /// blur chain would let the next capture — or the client blur pass —
    /// overwrite a backdrop the panels are still sampling.
    #[test]
    fn every_capture_stores_an_owned_copy() {
        let source = include_str!("render.rs");
        let capture = compact_item(source, "fn capture_glass_backdrop(");
        assert!(capture.contains("self.store_glass_backdrop(gl,self.blur_fbos[0].texture,"));
        assert!(!capture.contains("self.glass_backdrop=Some(self.blur_fbos[0].texture)"));

        let frame = compact_item(source, "pub(crate) fn render_frame(");
        assert!(frame.contains("self.store_glass_backdrop(gl,tex,false)"));
    }

    /// The bar takes the bar tuning, not the panels': it is ~30px tall and
    /// always on screen, and the panel bevel would turn the whole strip into
    /// edge. Its tint stays the shared constant, so the two backends' bars
    /// cannot drift apart.
    #[test]
    fn the_status_bar_draws_through_the_bar_optics() {
        let source = include_str!("render.rs");
        let body = compact_item(source, "pub(crate) fn render_frame(");
        assert!(body.contains(
            "ui_palette.window_glass(&wt.class_name,wt.has_alpha,is_status_bar,radius,(bw,bh)"
        ));
        assert!(body.contains("sheet.radius,sheet.radius,sheet.tint,fade,&sheet.params,scene_linear_active,glass,sheet.bar_frost,"));
        let fill = compact_item(source, "unsafe fn glass_fill_rounded(");
        assert!(fill.contains("gl.Uniform1f(u.bar_frost,ifbar_frost{1.0}else{0.0})"));
    }

    /// Window displacement cannot see a backdrop that repainted where it stood,
    /// which is the case a frosted bar ghosts on, so the frame has to report it
    /// to the ratio policy separately.
    #[test]
    fn the_frame_reports_in_place_damage_to_the_mix_ratio() {
        let source = include_str!("render.rs");
        let body = compact_item(source, "pub(crate) fn render_frame(");
        assert!(
            body.contains(
                "letcontent_dirty=celestial_changed||!self.content_dirty_ids.is_empty();"
            ),
            "both live wallpaper frames and surface commits can change the glass backdrop"
        );
        assert!(
            body.contains("temporal_mix_ratio_for_motion(visible_scene,content_dirty)"),
            "the mix ratio must be told the backdrop repainted"
        );
    }
}
