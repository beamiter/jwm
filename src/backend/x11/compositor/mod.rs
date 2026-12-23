mod annotations;
mod astronomy_wallpaper;
mod effects;
mod expose;
mod frame_sync;
mod jelly_renderer;
mod solar_system_wallpaper;
#[cfg(all(test, feature = "wayland-backends"))]
pub(crate) use jelly_renderer::check_pipeline_for_test as check_jelly_pipeline_for_test;
mod desktop_visual;
mod overview;
mod pipeline;
#[cfg(all(test, feature = "wayland-backends"))]
pub(crate) use pipeline::check_presented_scene_for_test;
mod platform;
mod postprocess;
mod prism;
mod screenshot_toolbar;
mod tfp;
mod transitions;
mod types;
mod waterlily;

// Optimization modules

// Sync control modules
pub mod oml_sync_control;
pub mod present;

// Backend-independent modules shared by X11 compositors.
pub mod benchmark {
    pub use crate::backend::x11::compositor_common::benchmark::*;
}
pub mod blur_optimize {
    pub use crate::backend::x11::compositor_common::blur_optimize::*;
}
pub(crate) mod buffer_age {
    pub(crate) use crate::backend::x11::compositor_common::buffer_age::*;
}
pub mod cache_warmup {
    pub use crate::backend::x11::compositor_common::cache_warmup::*;
}
pub mod direct_scanout {
    pub use crate::backend::x11::compositor_common::direct_scanout::*;
}
pub mod dirty_region {
    pub use crate::backend::x11::compositor_common::dirty_region::*;
}
pub(crate) mod damage_tracker {
    pub(crate) use crate::backend::x11::compositor_common::damage_tracker::*;
}
pub mod frame_rate {
    pub use crate::backend::x11::compositor_common::frame_rate::*;
}
pub(crate) mod frame_stats {
    pub(crate) use crate::backend::x11::compositor_common::frame_stats::*;
}
pub mod gpu_fence_sync {
    pub use crate::backend::x11::compositor_common::gpu_fence_sync::*;
}
pub mod math {
    pub use crate::backend::x11::compositor_common::math::*;
}
pub mod pbo_uploader {
    pub use crate::backend::x11::compositor_common::pbo_uploader::*;
}
pub mod per_monitor {
    pub use crate::backend::x11::compositor_common::per_monitor::*;
}
pub mod perf_metrics {
    pub use crate::backend::x11::compositor_common::perf_metrics::*;
}
pub mod pixel_buffer_pool {
    pub use crate::backend::x11::compositor_common::pixel_buffer_pool::*;
}
pub mod power_saving {
    pub use crate::backend::x11::compositor_common::power_saving::*;
}
pub mod predictive_render {
    pub use crate::backend::x11::compositor_common::predictive_render::*;
}
pub mod profiler {
    pub use crate::backend::x11::compositor_common::profiler::*;
}
pub mod render_batcher {
    pub use crate::backend::x11::compositor_common::render_batcher::*;
}
pub(crate) mod rules_common {
    pub(crate) use crate::backend::x11::compositor_common::rules::*;
}
pub mod shader_cache {
    pub use crate::backend::x11::compositor_common::shader_cache::*;
}
pub mod subpixel_integration {
    pub use crate::backend::x11::compositor_common::subpixel_integration::*;
}
pub mod subpixel_render {
    pub use crate::backend::x11::compositor_common::subpixel_render::*;
}
pub mod texture_pool {
    pub use crate::backend::x11::compositor_common::texture_pool::*;
}
pub mod async_x11 {
    pub use crate::backend::x11::compositor_common::async_x11::*;
}
pub mod annotations_common {
    pub use crate::backend::x11::compositor_common::annotations::*;
}
pub mod audio_sync {
    pub use crate::backend::x11::compositor_common::audio_sync::*;
}
pub mod effects_common {
    pub use crate::backend::x11::compositor_common::effects::*;
}
pub mod expose_common {
    pub use crate::backend::x11::compositor_common::expose::*;
}
pub mod integration_helpers {
    pub use crate::backend::x11::compositor_common::integration_helpers::*;
}
pub(crate) mod latency {
    pub(crate) use crate::backend::x11::compositor_common::latency::*;
}
pub mod oml_sync_common {
    pub use crate::backend::x11::compositor_common::oml_sync::*;
}
pub mod shaders {
    pub use crate::backend::x11::compositor_common::shaders::*;
}
pub mod transitions_common {
    pub use crate::backend::x11::compositor_common::transitions::*;
}
pub(crate) mod wallpaper_common {
    pub(crate) use crate::backend::x11::compositor_common::wallpaper::*;
}
pub(crate) mod vsync {
    pub(crate) use crate::backend::x11::compositor_common::vsync::*;
}
pub(crate) mod wobbly {
    pub(crate) use crate::backend::x11::compositor_common::wobbly::*;
}

mod config;
mod event_apply;
mod features;
pub(crate) mod init;
mod procedural_wallpaper_cache;
mod recording_gpu;
mod render;
mod rules;
mod wallpaper;

pub use crate::backend::x11::compositor_common::present::PresentController;
pub use async_x11::{DeferredOpQueue, EventQueue, InputPriority, PriorityEventQueue};
pub use blur_optimize::{BlurCache, BlurCacheStats, GaussianBlurParams};
pub(crate) use buffer_age::BufferAgeDamageHistory;
pub use cache_warmup::{BlurSizeStats, CacheWarmupManager};
pub(crate) use damage_tracker::DamageTracker;
pub use direct_scanout::{DirectScanoutManager, DirectScanoutStats, WindowScanoutInfo};
pub use dirty_region::{DirtyRect, DirtyRegionTracker};
pub use frame_rate::{AdaptiveFrameRate, FrameRateLimiter};
pub(crate) use frame_stats::FrameStats;
pub use gpu_fence_sync::GPUFenceSyncManager;
pub(crate) use latency::latency_stats;
pub use oml_sync_control::OmlSyncControl;
pub use pbo_uploader::PBOUploader;
pub use per_monitor::{MonitorRenderRegion, PerMonitorRenderer};
pub use perf_metrics::PerfMetrics;
pub use pixel_buffer_pool::PixelBufferPool;
use platform::*;
pub use power_saving::{BatteryStatus, PowerProfile, PowerSavingConfig, PowerSavingManager};
pub use predictive_render::{PredictiveRenderManager, SceneActivity};
pub use profiler::{FrameProfiler, ProfileZone, ZoneStats};
pub use render_batcher::{BatchKey, GLStateTracker, QuadInstance, RenderBatcher};
pub(crate) use rules_common::{
    CornerRadiusRule, OpacityRule, ScaleRule, corner_radius_rule_for_class, opacity_rule_for_class,
    parse_corner_radius_rules, parse_opacity_rules, parse_scale_rules, scale_rule_for_class,
};
pub(crate) use rules_common::{
    blur_strength_for_hz, class_matches_exclude, contains_ignore_case, monitor_id_by_overlap,
    parse_blur_quality_by_monitor, parse_blur_strength_by_hz,
};
pub use shader_cache::ShaderCache;
pub use subpixel_integration::{SubpixelCompositorIntegration, SubpixelRenderParams};
pub use subpixel_render::{SubpixelMetrics, SubpixelMode, SubpixelRenderManager, WindowType};
pub use texture_pool::TexturePool;
use types::*;
pub(crate) use vsync::VsyncMethod;
pub(crate) use wallpaper_common::{
    WallpaperImageData, WallpaperMode, compute_wallpaper_rect, parse_wallpaper_mode,
    resolve_wallpaper_selection_for_tag_at,
};
use waterlily::{WaterlilyIpc, WaterlilyTexture};
pub(crate) use wobbly::WobblyState;

use crate::backend::x11::compositor_common::{
    X11BootstrapOps, X11CompositeRedirectOps, X11ConnectionOps, X11PresentOps, X11RandrOps,
    X11TextureSourceOps, X11WindowResourceOps,
};
use glow::HasContext;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use math::ortho;
use transitions_common::TransitionMode;

use crate::backend::compositor_common::window_animation::{
    RectSpring, WindowAnimationFrame, WindowAnimationStyle, WindowReflowTracker,
    scale_carrier_progress, window_animation_frame,
};

// ---------------------------------------------------------------------------
// Blur quality auto-downgrade (Phase 2.2)
// ---------------------------------------------------------------------------

pub(crate) use crate::renderer::types::BlurQuality;

// ---------------------------------------------------------------------------
// Phase 3.3: Window open ripple
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Compositor
// ---------------------------------------------------------------------------

/// Bookkeeping for the compositor-owned copy of the last successfully
/// presented scene.  The GL handles live on `Compositor`; keeping validity
/// separate makes it impossible to treat a newly allocated (but not yet
/// presented) texture as transition input.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PresentedSceneStatus {
    width: u32,
    height: u32,
    valid: bool,
    allocation_failed: bool,
}

impl PresentedSceneStatus {
    fn record_allocation(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;
        self.valid = false;
        self.allocation_failed = false;
    }

    fn record_capture(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;
        self.valid = width > 0 && height > 0;
        self.allocation_failed = false;
    }

    fn record_allocation_failure(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;
        self.valid = false;
        self.allocation_failed = true;
    }

    fn invalidate(&mut self) {
        self.valid = false;
    }

    fn reset(&mut self) {
        *self = Self::default();
    }

    fn is_usable(&self, width: u32, height: u32) -> bool {
        self.valid && self.width == width && self.height == height
    }

    fn has_dimensions(&self, width: u32, height: u32) -> bool {
        self.width == width && self.height == height
    }

    fn allocation_failed_for(&self, width: u32, height: u32) -> bool {
        self.allocation_failed && self.has_dimensions(width, height)
    }
}

pub(crate) trait CompositorConnection:
    X11BootstrapOps
    + X11ConnectionOps
    + X11CompositeRedirectOps
    + X11PresentOps
    + X11RandrOps
    + X11TextureSourceOps
    + X11WindowResourceOps
    + Send
    + Sync
    + 'static
{
}

impl<T> CompositorConnection for T where
    T: X11BootstrapOps
        + X11ConnectionOps
        + X11CompositeRedirectOps
        + X11PresentOps
        + X11RandrOps
        + X11TextureSourceOps
        + X11WindowResourceOps
        + Send
        + Sync
        + 'static
{
}

/// Everything the tags-grid cell labels' pixels are made of. The digit comes
/// from the tag index and the ink from `occupied`, so the cell sequence
/// covers the content; the font description and its pixel size cover a font
/// change; the two inks cover a theme change under a grid that is still open
/// (the palette is read at raster time, and `apply_config` cannot reach a
/// cache it does not know about). Nothing else scales the labels: they are
/// drawn at their raster size, and only their origin follows the selected
/// cell's lift.
#[derive(PartialEq)]
pub(crate) struct TagsGridLabelKey {
    /// `(tag_index, occupied)` for every cell, in grid order.
    cells: Vec<(usize, Option<i32>, bool)>,
    font: String,
    /// Pixel size as bits, so a degenerate (NaN) size still compares equal to
    /// itself instead of missing the cache on every single frame.
    size_bits: u32,
    item_ink: [u8; 4],
    hint_ink: [u8; 4],
}

/// Cached textures for one toast card: title/body in fixed slots, plus one
/// label texture per action button.
pub(crate) struct ToastTextureSet {
    /// Title and body, in that order.
    pub(crate) text: [Option<(glow::Texture, u32, u32)>; 2],
    /// Button labels in action order.
    pub(crate) buttons: Vec<Option<(glow::Texture, u32, u32)>>,
}

pub(crate) struct Compositor<C>
where
    C: CompositorConnection,
{
    conn: Arc<C>,
    graphics: GraphicsPlatform,
    overlay_window: u32,
    /// The overlay's INPUT shape as last accepted by the server: one
    /// rectangle per toast card the click hit-test can claim, and empty
    /// while the overlay is fully click-through.
    ///
    /// Kept here so the shape is pushed only when the card set actually
    /// changes — a toast frame runs at the client's damage rate — and so a
    /// request the server refused is retried on the next frame instead of
    /// being believed.
    overlay_input_shape: Vec<(i16, i16, u16, u16)>,
    /// Window that owns the _NET_WM_CM_Sn selection, advertising this
    /// compositor to other clients (screenshot tools, etc.).
    cm_selection_owner: u32,
    gl: glow::Context,
    /// GL_RENDERER / GL_VERSION captured at context creation, for benchmark
    /// and metrics labeling without re-entering the GL context.
    gl_renderer: String,
    gl_version: String,
    #[allow(dead_code)]
    shader_cache: ShaderCache,
    program: glow::Program,
    thumbnail_downsample_program: glow::Program,
    thumbnail_downsample_uniforms: ThumbnailDownsampleUniforms,
    shadow_program: glow::Program,
    blur_down_program: glow::Program,
    blur_up_program: glow::Program,
    // P4: Temporal blur mix program
    #[allow(dead_code)]
    temporal_blur_mix_program: glow::Program,
    #[allow(dead_code)]
    temporal_blur_mix_uniforms: BlurUniforms,
    win_uniforms: WindowUniforms,
    shadow_uniforms: ShadowUniforms,
    blur_down_uniforms: BlurUniforms,
    blur_up_uniforms: BlurUniforms,
    quad_vao: glow::VertexArray,
    windows: HashMap<u32, WindowTexture>,
    screen_w: u32,
    screen_h: u32,
    #[allow(dead_code)]
    root: u32,
    needs_render: bool,
    /// Wakeup requested by X Damage alone; unlike `needs_render`, this does not
    /// imply that compositor state outside the tracked dirty windows changed.
    damage_render_pending: bool,
    context_current: bool,
    /// Hash of the last rendered scene for skip-unchanged-frame optimization.
    last_scene_hash: u64,
    // Compositor visual settings (read from config once at init)
    corner_radius: f32,
    shadow_enabled: bool,
    shadow_radius: f32,
    shadow_offset: [f32; 2],
    shadow_color: [f32; 4],
    shadow_inactive_opacity: f32,
    inactive_opacity: f32,
    active_opacity: f32,
    // Blur settings
    blur_enabled: bool,
    blur_strength: u32,
    blur_fbos: Vec<BlurFboLevel>,
    /// FBO to capture the scene (for blur source)
    scene_fbo: Option<(glow::Framebuffer, glow::Texture)>,
    // Fade settings
    fading: bool,
    fade_in_step: f32,
    fade_out_step: f32,
    /// Timeline for delta-driven fades, scale animation, and particles.
    /// It is deliberately independent from frame statistics so compositor
    /// idle time cannot age an effect that was only just created.
    effect_tick_clock: effects::EffectTickClock,
    // Per-window rule settings
    shadow_exclude: Vec<String>,
    opacity_rules: Vec<OpacityRule>,
    blur_exclude: Vec<String>,
    /// Classes that never play open/close effects (`behavior.fade_exclude`).
    fade_exclude: Vec<String>,
    /// Whether the status bar takes part in backdrop blur like any other
    /// translucent window.
    blur_status_bar: bool,
    rounded_corners_exclude: Vec<String>,
    detect_client_opacity: bool,
    // Fullscreen optimization
    fullscreen_unredirect: bool,
    /// Currently unredirected fullscreen window (if any)
    unredirected_window: Option<u32>,
    /// An external `jwm-remote` capture client needs the overlay kept current.
    remote_capture_active: bool,

    // --- VSync method ---
    vsync_method: VsyncMethod,
    /// GLX_OML_sync_control for per-window MSC-based vblank timing
    oml: Option<oml_sync_control::OmlSyncControl>,
    frame_sync: Option<frame_sync::FrameSync>,
    /// Audio sync manager for per-window audio-video synchronization
    audio_sync: audio_sync::AudioSyncManager,
    /// Present extension for per-window independent presentation
    present_mgr: Option<Box<dyn PresentController>>,

    // --- Feature 1: Window borders ---
    border_program: glow::Program,
    border_uniforms: BorderUniforms,
    border_enabled: bool,
    border_width: f32,
    border_color_focused: [f32; 4],
    border_color_unfocused: [f32; 4],

    // --- Gradient border for the focused window ---
    gradient_border_program: glow::Program,
    gradient_border_uniforms: GradientBorderUniforms,
    border_gradient_enabled: bool,
    border_gradient_color_a: [f32; 4],
    border_gradient_color_b: [f32; 4],
    border_gradient_angle: f32,
    border_gradient_speed: f32,

    // --- Feature 3: Per-window corner radius rules ---
    corner_radius_rules: Vec<CornerRadiusRule>,

    // --- Feature 4: Window scale ---
    scale_rules: Vec<ScaleRule>,

    // --- Feature 6: Damage region tracking for partial redraw ---
    partial_damage_enabled: bool,
    damage_tracker: DamageTracker,
    // P5C: Rectangle-level precise dirty tracking
    dirty_region_tracker: DirtyRegionTracker,
    /// Scene changes from recent swaps, used to repair recycled EGL buffers.
    buffer_age_damage_history: BufferAgeDamageHistory,

    // --- Phase 2.2: Blur quality auto-downgrade ---
    blur_quality: BlurQuality,
    blur_quality_auto: bool,

    // --- Feature 8: Color temperature / color management ---
    postprocess_program: glow::Program,
    postprocess_uniforms: PostprocessUniforms,
    /// FBO for post-process pass (captures the composited scene)
    postprocess_fbo: Option<(glow::Framebuffer, glow::Texture)>,
    color_temperature: f32,
    saturation: f32,
    brightness: f32,
    contrast: f32,

    // --- Feature 10: Invert / accessibility ---
    invert_colors: bool,
    grayscale: bool,

    // --- P3: HDR / 10-bit output ---
    hdr_enabled: bool,
    hdr_peak_nits: f32,
    tone_mapping_method: i32, // 0=none, 1=Reinhard, 2=ACES

    // --- Frosted-glass surfaces (appearance.ui_theme = "glass") ---
    glass_program: glow::Program,
    glass_uniforms: GlassUniforms,
    /// Blurred copy of the frame the self-drawn panels sample, so each of them
    /// shows what it covers. Points into [`Self::glass_backdrop_cache`], and
    /// `None` means "recapture": under the Material theme, with no blur chain,
    /// or after the desktop underneath changed.
    glass_backdrop: Option<glow::Texture>,
    /// Owned half-resolution storage behind [`Self::glass_backdrop`].
    ///
    /// The backdrop used to alias `blur_fbos[0]`, which the per-window blur
    /// passes rewrite on the next frame — so a retained capture would have
    /// shown whichever client was blurred last. The copy is what makes keeping
    /// a backdrop across frames possible at all.
    glass_backdrop_cache: Option<(glow::Framebuffer, glow::Texture)>,

    // --- Feature 11: Debug HUD ---
    hud_program: glow::Program,
    hud_uniforms: HudUniforms,
    hud_text_program: glow::Program,
    hud_text_uniforms: HudTextUniforms,
    annotation_line_program: glow::Program,
    annotation_line_uniforms: LineUniforms,
    /// Material HUD text sections: title, state chip, stat labels, stat values.
    hud_textures: [Option<(glow::Texture, u32, u32)>; 4],
    /// Styled system-UI panel sections: title, query, items, hint, field accessory.
    sysui_textures:
        [Option<(glow::Texture, u32, u32)>; crate::backend::compositor_common::panel_text::SLOTS],
    /// Text/font/theme or screen-width changes require a new raster. Geometry
    /// changes such as selection motion deliberately do not.
    sysui_text_dirty: bool,
    sysui_detail_dirty: bool,

    // --- Toast notifications (cards stacked below the bar dock) ---
    toast_stack: crate::backend::compositor_common::toast::ToastStack,
    toast_textures: HashMap<u64, ToastTextureSet>,
    /// Last frame's drawn card geometry (body + action buttons), for
    /// hover-pause, click-to-dismiss, and action-button hit-testing.
    toast_rects: Vec<crate::backend::compositor_common::toast::ToastRects>,
    /// The hovered card (its timeout is paused); compared before repainting.
    toast_hover: Option<u64>,
    /// The hovered action button `(toast id, button index)`, drawn brighter.
    toast_button_hover: Option<(u64, usize)>,
    osd_slot: crate::backend::compositor_common::osd::OsdSlot,
    eva_overlay: crate::backend::compositor_common::eva_overlay::EvaOverlayState,
    companion_pending_presentation: Option<(
        i64,
        crate::backend::compositor_common::companion_scene::FrameEvidence,
    )>,
    native_loss_guard: Option<super::native_loss::Guard>,
    companion_drawn_this_frame: bool,
    companion_node:
        Option<std::sync::Arc<crate::backend::compositor_common::companion_scene::RasterNode>>,
    companion_texture: Option<(u64, glow::Texture)>,
    eva_texture: Option<(String, glow::Texture, u32, u32)>,
    eva_output_probe: crate::backend::eva_x11_output::EvaX11OutputProbe,
    /// Cached OSD label texture keyed by its text ("icon  label").
    osd_texture: Option<(String, glow::Texture, u32, u32)>,
    /// Cached REC-chip label texture keyed by its text ("REC m:ss"); redrawn
    /// only when the shown second flips. Drawn after the recording readback so
    /// it never lands in the encoded video.
    recording_indicator_texture: Option<(String, glow::Texture, u32, u32)>,
    /// Standalone audio recording in progress, pushed by the WM (the recorder
    /// lives there, so unlike the REC chip this cannot be derived from the
    /// compositor's own pipeline). Drawn in the same post-capture slot.
    // Visibility includes finalization; this is not microphone ownership.
    mic_indicator_active: bool,
    mic_indicator_status: crate::backend::api::AudioRecordingIndicator,
    /// Cached MIC label keyed by elapsed second or finalization text.
    /// Unchanged state never rasterizes again.
    mic_indicator_texture: Option<(String, glow::Texture, u32, u32)>,
    hud_text_cache: String,
    /// Outputs covered by a per-monitor lock shade, in global coordinates.
    /// Drawn above every client and before the frame is captured, so a
    /// screenshot or a recording shows the shade rather than what it covers.
    monitor_shades: Vec<crate::backend::api::MonitorShade>,
    /// An Arc makes the render snapshot cheap while input may replace the
    /// owned overlay between frames; cloning the old value copied every row.
    system_ui: Option<Arc<crate::backend::api::SystemUiOverlay>>,
    /// Open/morph spring for the docked system-UI card.
    system_ui_island: crate::backend::compositor_common::dynamic_island::IslandMotion,
    /// Symmetric retract ghost for a dismissed non-lock system-UI card.
    system_ui_dismiss: Option<crate::backend::compositor_common::dynamic_island::IslandDismiss>,
    /// Slide of the selection pill between rows of the open list.
    system_ui_highlight: crate::backend::compositor_common::dynamic_island::RowHighlight,
    system_ui_switches: [crate::backend::compositor_common::dynamic_island::SwitchSlide; 3],
    system_ui_rail_springs: [crate::backend::compositor_common::dynamic_island::LevelSpring; 2],
    /// Fade-in of the quiet pointer-hover cue, keyed by the hovered row. It
    /// previews under the pointer; the pill above owns the real selection.
    system_ui_hover_ease: crate::backend::compositor_common::dynamic_island::HoverEase<usize>,
    /// Widest the open panel has been. The card never narrows while it is up,
    /// so a launcher list re-measured on every keystroke cannot resize it.
    /// Zero also doubles as the filmstrip's and tags grid's first-frame
    /// marker: `set_system_ui` zeroes the field when the overlay's identity
    /// changes, and their scrim envelope restarts the island spring from the
    /// seed on a zero before stamping the panel's own width here.
    system_ui_width_floor: f32,
    /// The open panel's title, which is what "a different panel" means to the
    /// two pieces of state above: both have to forget what they knew when the
    /// surface underneath them is replaced.
    system_ui_identity: String,
    /// Hit regions from the last painted system-UI frame.
    system_ui_hit_geometry: Option<crate::backend::compositor_common::system_ui_panel::HitGeometry>,
    /// Visible row under the pointer; it only affects the quiet hover cue.
    system_ui_hovered: Option<usize>,
    system_ui_buttons: crate::backend::api::SystemUiButtonState,
    /// The wallpaper picker's side preview: `(path, texture, w, h)`. The path
    /// is the payload's, so a texture never draws for a highlight it was not
    /// decoded from.
    system_ui_preview: Option<(String, glow::Texture, u32, u32)>,
    /// The path last requested through the overlay payload. `set_system_ui`
    /// compares on every sync: a new highlight kicks a new decode, a payload
    /// without the field retires the texture.
    system_ui_preview_path: String,
    /// In-flight decode for the side preview. Replaced on every new request;
    /// the dropped receiver makes the superseded worker's send a no-op, so
    /// held-down arrow keys never queue a backlog.
    pending_system_ui_preview: Option<wallpaper::DeferredWallpaperLoad>,
    /// The open panel's row-icon band: resolved raster paths aligned with the
    /// overlay's items, picked up from `compositor_common::row_icons` on every
    /// sync. `Some` reserves the list's icon column; `None` (any other panel,
    /// or a synthesized row set that no longer matches) keeps the text-only
    /// layout pixel-identical.
    system_ui_row_icons: Option<Arc<[Option<String>]>>,
    /// Row-icon textures keyed by resolved path, plus in-flight decodes and
    /// remembered misses. The GL context outlives every caller here, so
    /// cleared or evicted textures are deleted immediately.
    system_ui_row_icon_cache:
        crate::backend::compositor_common::row_icons::RowIconCache<(glow::Texture, u32, u32)>,
    /// Open/morph spring for the docked debug HUD card.
    hud_island: crate::backend::compositor_common::dynamic_island::IslandMotion,
    debug_hud: bool,
    sys_stats: crate::backend::sys_stats::SysStatsSampler,
    frame_stats: FrameStats,

    // --- Feature 12: Screenshot ---
    screenshot_requests: crate::backend::compositor_common::screenshot::ScreenshotQueue,

    // --- Feature 13: Blur mask / frame extents ---
    blur_use_frame_extents: bool,

    // --- Feature 14: Shadow shape ---
    shadow_bottom_extra: f32,

    // --- Tag-switch slide transition ---
    transition_program: glow::Program,
    transition_uniforms: TransitionUniforms,
    /// FBO + texture holding a snapshot of the old scene before tag switch.
    transition_fbo: Option<(glow::Framebuffer, glow::Texture)>,
    /// Full-output copy at drawable precision of the last frame whose buffer swap
    /// succeeded.  Unlike a platform back buffer, this remains defined after
    /// SwapBuffers and is therefore safe to use from `notify_tag_switch`.
    presented_scene_fbo: Option<(glow::Framebuffer, glow::Texture)>,
    presented_scene_status: PresentedSceneStatus,
    /// When Some, a slide transition is in progress.
    transition_start: Option<std::time::Instant>,
    workspace_swipe:
        Option<crate::backend::compositor_common::transitions::WorkspaceSwipeAnimation>,
    /// Duration of the slide transition.
    transition_duration: std::time::Duration,
    /// +1 = forward (old scene slides left), -1 = backward (old scene slides right).
    transition_direction: f32,
    /// Pixels at the top of the screen to exclude from the transition overlay.
    transition_exclude_top: u32,
    /// Monitor rect (x, y, w, h) for the transition — clips animation to one monitor.
    transition_mon_x: i32,
    transition_mon_y: i32,
    transition_mon_w: u32,
    transition_mon_h: u32,
    /// Transition animation mode (slide or cube).
    transition_mode: TransitionMode,

    /// Whether `transition_new_fbo` already holds this transition's
    /// destination workspace. The capture happens on the first animated frame,
    /// once, not every frame.
    transition_new_ready: bool,
    /// FBO + texture holding a snapshot of the new scene (for cube mode).
    transition_new_fbo: Option<(glow::Framebuffer, glow::Texture)>,

    // --- Portal transition ---
    portal_program: glow::Program,
    portal_uniforms: PortalUniforms,

    // --- Window scale animation ---
    window_animation: bool,
    window_animation_scale: f32,
    window_animation_style: WindowAnimationStyle,
    window_reflow: WindowReflowTracker<u32>,

    // --- Dim inactive ---
    inactive_dim: f32,
    inactive_desaturate: f32,

    // --- Mouse position (shared by magnifier, tilt, edge glow) ---
    mouse_x: f32,
    mouse_y: f32,
    /// Whether a pointer position was ever pushed in. `(0.0, 0.0)` is a legal
    /// place for the pointer to be, so the coordinates alone cannot say
    /// whether they describe the pointer or the initial value; anything that
    /// would paint a pointer-driven highlight (the tab strip's hover chip)
    /// must ask this first, or a strip that happens to contain the origin
    /// lights a cell nobody is pointing at.
    pointer_seen: bool,

    // --- Screen edge glow ---
    edge_glow_program: glow::Program,
    edge_glow_uniforms: EdgeGlowUniforms,
    edge_glow: bool,
    edge_glow_active: bool,
    /// Suppressed while pointer is over a client window (prevents re-activation).
    edge_glow_suppressed: bool,
    edge_glow_color: [f32; 4],
    edge_glow_width: f32,

    // --- Attention animation ---
    attention_animation: bool,
    attention_color: [f32; 4],
    compositor_start_time: std::time::Instant,

    // --- PiP visual treatment ---
    pip_border_color: [f32; 4],
    pip_border_width: f32,

    // --- Magnifier ---
    magnifier_enabled: bool,
    magnifier_radius: f32,
    magnifier_zoom: f32,
    magnifier_uniforms: MagnifierUniforms,

    // --- Generic, data-only desktop visual extension ---
    desktop_visual: Option<desktop_visual::DesktopVisualLayer>,

    // --- Legacy WaterLily consumer compatibility ---
    waterlily_program: glow::Program,
    waterlily_uniforms: WaterlilyUniforms,
    /// Ray-marching program for volumetric (version-2) frames.
    waterlily_volume_program: glow::Program,
    waterlily_volume_uniforms: WaterlilyVolumeUniforms,
    /// Negotiated independent fine anatomy, with isolated MSAA and bloom.
    jelly_renderer: Option<jelly_renderer::JellyRenderer>,
    /// Private scene snapshot used only by the WaterLily frosted backdrop.
    waterlily_scene_fbo: Option<(glow::Framebuffer, glow::Texture)>,
    waterlily_ipc: Option<WaterlilyIpc>,
    /// Kept for wake-socket rebinds after a failed startup bind (for example
    /// when a restart overlapped the previous instance's listener).
    waterlily_loop_signal: Option<calloop::LoopSignal>,
    waterlily_frame_reader: crate::backend::compositor_common::waterlily::WaterlilyFrameReader,
    waterlily_texture: Option<WaterlilyTexture>,
    waterlily_effect_enabled: bool,
    waterlily_active: bool,
    /// Last delivered `case …` / `palette …` worker requests (verbatim,
    /// including `next` / `auto`). Reported by `get_waterlily_status`.
    waterlily_requested_case: Option<String>,
    waterlily_requested_palette: Option<String>,
    /// A WaterLily publication/visibility change that must reach the front
    /// buffer before fullscreen bypass paths may resume.
    waterlily_layer_dirty: bool,
    waterlily_opacity: f32,
    /// Last pointer sample forwarded to the worker and when, for throttling
    /// the `pointer X Y` stream to roughly the worker's frame rate.
    waterlily_pointer_sent: Option<(std::time::Instant, f32, f32)>,

    // --- Window 3D tilt ---
    tilt_program: glow::Program,
    tilt_uniforms: TiltUniforms,
    window_tilt: bool,
    tilt_amount: f32,
    tilt_perspective: f32,
    tilt_speed: f32,
    tilt_grid: u32,
    tilt_current_x: f32,
    tilt_current_y: f32,
    tilt_target_x: f32,
    tilt_target_y: f32,

    // --- Frosted glass ---
    frosted_glass_rules: Vec<String>,
    frosted_glass_strength: u32,
    /// Per-consumer backdrop cache. A single texture cannot represent the
    /// different below-scenes seen by multiple translucent windows.
    window_blur_caches: HashMap<u32, WindowBlurCache>,

    // --- Alt-Tab overview ---
    overview_enabled: bool,
    overview_active: bool,
    overview_windows: Vec<OverviewEntry>,
    overview_opacity: f32,
    overview_bg_program: glow::Program,
    overview_bg_uniforms: OverviewBgUniforms,
    overview_face_program: glow::Program,
    overview_face_uniforms: OverviewFaceUniforms,
    overview_cap_program: glow::Program,
    overview_cap_uniforms: OverviewCapUniforms,
    // --- Overview prism state ---
    overview_prism_target_angle: f32,
    overview_prism_current_angle: f32,
    overview_prism_last_tick: Option<std::time::Instant>,
    /// Number of prism sides, derived from the window count (3..=6).
    overview_prism_sides: usize,
    /// Smoothed 0..1 spin energy: drives the see-through cube, the zoom-out
    /// and the extra tilt while the prism is turning.
    overview_prism_spin: f32,
    overview_slide_offset: usize,
    overview_total_clients: usize,
    // Monitor bounds for overview (multi-monitor)
    overview_mon_x: i32,
    overview_mon_y: i32,
    overview_mon_w: u32,
    overview_mon_h: u32,
    overview_entry_progress: f32,
    overview_closing: bool,
    overview_exit_progress: f32,

    // --- Wobbly windows ---
    wobbly_program: glow::Program,
    wobbly_uniforms: WobblyUniforms,
    wobbly_windows: bool,
    wobbly_stiffness: f32,
    wobbly_damping: f32,
    wobbly_restore_stiffness: f32,
    wobbly_grid_size: u32,

    // --- Phase 5: Expose/Mission Control ---
    expose_active: bool,
    expose_search: Option<crate::backend::api::ExposeSearch>,
    expose_shelf: Option<std::sync::Arc<crate::backend::compositor_common::expose::shelf::Shelf>>,
    expose_transfer: Option<crate::backend::compositor_common::expose::TransferCue>,
    expose_enabled: bool,
    expose_gap: f32,
    expose_entries: Vec<ExposeEntry>,
    expose_opacity: f32,
    expose_start: Option<std::time::Instant>,
    /// One title texture per expose entry, in entry order; `None` is the
    /// "no label" slot. Rebuilt with the entry set in
    /// `Compositor::refresh_expose_title_textures`, the same bargain
    /// `tab_title_textures` strikes.
    expose_title_textures: Vec<Option<(glow::Texture, u32, u32)>>,
    /// Brighter title copies for the hovered expose cell, lazily rasterised.
    expose_title_bright_textures: Vec<Option<(glow::Texture, u32, u32)>>,
    /// Fade-in of the hovered cell's ring, keyed by the hovered window id.
    /// Hit-testing never sees it: only the drawn overlay eases.
    expose_hover_ease: crate::backend::compositor_common::dynamic_island::HoverEase<u32>,

    // --- Phase 5: Smart Snap Preview ---
    snap_preview_enabled: bool,
    snap_preview_color: [f32; 4],
    snap_animation_duration_ms: u64,
    snap_target: Option<SnapPreview>,
    layout_preview: crate::backend::compositor_common::layout_preview::Overlay<glow::Texture>,
    pair_divider: crate::backend::compositor_common::pair_divider::Overlay<glow::Texture>,
    snap_hint: crate::backend::compositor_common::snap_preview::Overlay<glow::Texture>,
    snap_preview_spring: Option<RectSpring>,
    snap_preview_spring_tick: Option<std::time::Instant>,

    // Interactive screenshot mode keeps this GPU scene copy above live
    // windows, so the desktop appears frozen while the user annotates it.
    screenshot_freeze_pending: bool,
    screenshot_freeze_fbo: Option<(glow::Framebuffer, glow::Texture)>,
    screenshot_freeze_size: Option<(u32, u32)>,

    // --- Phase 5: Window Peek (Boss Key) ---
    peek_active: bool,
    peek_enabled: bool,
    peek_exclude: Vec<String>,
    peek_opacity: f32,
    peek_start: Option<std::time::Instant>,

    // --- Phase 5: Window Tabs ---
    window_tabs_enabled: bool,
    /// The bars the window manager reserved, strip geometry included.
    window_groups: Vec<crate::backend::compositor_common::window_tabs::TabGroup>,
    /// One (texture, w, h) per cell, in `window_groups` order. Rebuilt only
    /// when the groups change; see `Compositor::refresh_tab_titles`.
    tab_title_textures: Vec<Vec<Option<(glow::Texture, u32, u32)>>>,
    tab_titles_dirty: bool,
    /// The tags overview's cell labels, one `(cell index, texture, w, h)` per
    /// rasterised digit, and the key they were rasterised from. Same bargain
    /// `tab_title_textures` strikes: the grid repaints on every client damage
    /// and every pointer motion while it is open, so rasterising, uploading
    /// and deleting one texture per cell per frame is pure waste.
    tags_grid_label_textures: Vec<(usize, glow::Texture, u32, u32)>,
    tags_grid_labels_key: Option<TagsGridLabelKey>,
    /// The (group, tab) cell under the pointer, if any. Kept out of
    /// `window_groups` on purpose: a motion event must never force the title
    /// textures to rebuild, so hover lives here and only costs a repaint.
    tab_hover: Option<(usize, usize)>,
    /// Fade-in of the hovered cell's chip, keyed by the same (group, tab).
    tab_hover_ease: crate::backend::compositor_common::dynamic_island::HoverEase<(usize, usize)>,
    /// Which cells the last title refresh ellipsized, in `window_groups`
    /// order: only those earn a dwell tooltip, so a cell whose title fits
    /// whole never floats one. Rebuilt with the textures.
    tab_titles_truncated: Vec<Vec<bool>>,
    /// Rest-then-show state for the tooltip chip, keyed by the window under
    /// the pointer so a relayout that slides its cell keeps the rest. The
    /// dwell is information policy, not animation, so it is tracked apart
    /// from the fade.
    tab_tooltip_dwell: crate::backend::compositor_common::window_tabs::TooltipDwell,
    /// Fade-in of the tooltip chip, keyed by the same window id as the
    /// dwell, so the fade survives the relayout with it.
    tab_tooltip_ease: crate::backend::compositor_common::dynamic_island::HoverEase<u64>,
    /// The chip's rasterised line, keyed by its text; freed on every title
    /// refresh and in `Drop`, the same bargain `tab_title_textures` strikes.
    tab_tooltip_texture: Option<(String, glow::Texture, u32, u32)>,
    /// Appear envelopes for the strips and their cells, keyed per strip by
    /// its reserved rectangle and per cell by window id: a bar that gains
    /// its second window eases in instead of popping at full alpha, and a
    /// cell joining an already-shown bar does the same. Plain animation
    /// state — nothing here touches the GPU.
    tab_appears: crate::backend::compositor_common::window_tabs::TabAppears,

    // --- Particle effects ---
    particle_program: glow::Program,
    particle_uniforms: ParticleUniforms,
    particle_effects: bool,
    particle_count: u32,
    particle_lifetime: f32,
    particle_gravity: f32,
    particle_systems: Vec<ParticleSystem>,
    particle_vao: glow::VertexArray,
    particle_vbo: glow::Buffer,
    scratch_particle_data: Vec<f32>,
    scratch_wobbly_flat: Vec<f32>,

    // --- Wallpaper ---
    /// Default wallpaper texture (used for monitors without a per-monitor override).
    astronomy_wallpaper: astronomy_wallpaper::AstronomyWallpaper,
    solar_system_wallpaper: solar_system_wallpaper::SolarSystemWallpaper,
    wallpaper_texture: Option<glow::Texture>,
    /// Layout mode of the texture currently stored in `wallpaper_texture`.
    wallpaper_mode: WallpaperMode,
    /// Layout mode of the newest requested wallpaper. Kept separate from the
    /// current texture so a mode-only reload cannot publish duplicate decodes
    /// or relayout the old image before its replacement is ready.
    wallpaper_requested_mode: WallpaperMode,
    /// Stored wallpaper path for change detection during hot-reload.
    wallpaper_path: String,
    /// Retry a failed request only on a later configuration refresh.
    wallpaper_load_failed: bool,
    wallpaper_img_w: u32,
    wallpaper_img_h: u32,
    /// Per-monitor wallpaper overrides. Populated by set_monitors().
    monitor_wallpapers: Vec<MonitorWallpaper>,
    monitor_identities: Vec<u64>,

    // --- Phase 6.1: Colorblind correction ---
    colorblind_mode: i32, // 0=none, 1=deuteranopia, 2=protanopia, 3=tritanopia

    // --- Phase 6.2: Screen annotations ---
    annotation_active: bool,
    annotation_strokes: Vec<annotations_common::AnnotationStroke>,
    /// Filled shapes the strokes cannot express — redaction bars, counter
    /// bubbles. Cleared with the strokes.
    annotation_quads: Vec<crate::backend::compositor_common::annotation_overlay::AnnotationQuad>,
    /// Text runs, plus their rasterised textures. The textures are rebuilt
    /// only when the list changes, the same bargain `tab_title_textures`
    /// strikes: a CPU raster per frame for text that is not moving is pure
    /// waste.
    annotation_labels: Vec<crate::backend::compositor_common::annotation_overlay::AnnotationLabel>,
    annotation_label_textures: Vec<Option<(glow::Texture, u32, u32)>>,
    annotation_labels_dirty: bool,
    annotation_color: [f32; 4],
    annotation_line_width: f32,

    // --- Screenshot editor toolbar ---
    /// The strip the window manager published, or `None` when no capture is
    /// being edited. Its icons are rasterised once per change into
    /// `screenshot_toolbar_icons`, one slot per button.
    screenshot_toolbar:
        Option<crate::backend::compositor_common::screenshot_toolbar::ScreenshotToolbar>,
    screenshot_toolbar_icons: Vec<Option<(glow::Texture, u32, u32)>>,
    screenshot_toolbar_dirty: bool,
    /// The strip's appear envelope, keyed on its presence: publishing the
    /// toolbar eases it in over the tab strips' 120 ms instead of popping
    /// at full alpha, withdrawing clears it, and a republished strip —
    /// every hover move is one — keeps the ease it has, which is exactly
    /// why it lives here and not on the model. Plain animation state,
    /// consumed as alpha only: geometry and hit-testing never see it.
    screenshot_toolbar_appear: crate::backend::compositor_common::screenshot_toolbar::AppearEase,

    // --- Phase 6.3: Zoom to fit ---
    zoom_to_fit_window: Option<u32>,
    zoom_to_fit_scale: f32,
    zoom_to_fit_target: f32,

    // --- Phase 7.1: Shader hot reload ---
    // --- Phase 7.2: Extended debug HUD ---
    debug_hud_extended: bool,

    // --- Phase 7.3: Screen recording ---
    recording_active: bool,
    recording_microphone_omitted: bool,
    recording_fps: u32,
    recording_bitrate: String,
    recording_quality: u32,
    recording_encoder: String,
    recording_output_dir: String,
    recording_max_height: u32,
    recording_sink: Option<crate::backend::compositor_common::recording_sink::RecordingSink>,
    recording_last_frame: Option<std::time::Instant>,
    recording_pbo: [Option<glow::Buffer>; 2],
    /// Live only while recording: keeps the XFixes cursor round-trip off this
    /// thread. See `RecordingCursorSampler`.
    recording_cursor_sampler: Option<RecordingCursorSampler>,
    /// Pointer position at the last capture, so cursor motion over an otherwise
    /// still screen still counts as a reason to capture.
    recording_last_cursor: Option<(i32, i32)>,
    // --- GPU recording pass: cursor overlay and NV12 packing ---
    recording_cursor_program: Option<glow::Program>,
    recording_cursor_rect: Option<glow::UniformLocation>,
    recording_cursor_target: Option<glow::UniformLocation>,
    recording_cursor_sampler_loc: Option<glow::UniformLocation>,
    recording_cursor_texture: Option<glow::Texture>,
    recording_cursor_texture_serial: Option<u64>,
    recording_pack_program: Option<glow::Program>,
    recording_pack_source: Option<glow::UniformLocation>,
    recording_pack_video_size: Option<glow::UniformLocation>,
    recording_pack_luma_rows: Option<glow::UniformLocation>,
    recording_nv12_fbo: Option<(glow::Framebuffer, glow::Texture)>,
    /// Whether this recording converts to NV12 on the GPU. False only when the
    /// driver cannot hold the packed target, where the plain RGBA readback and
    /// ffmpeg's own conversion stand in.
    recording_nv12: bool,
    /// When the recording started, for reporting the rate it is really running
    /// at rather than the rate it was asked for.
    recording_started_at: Option<std::time::Instant>,
    recording_region: (i32, i32, u32, u32),
    recording_output_size: (u32, u32),
    recording_fbo: Option<(glow::Framebuffer, glow::Texture)>,
    recording_region_overlay: Option<(i32, i32, u32, u32)>,
    /// Resize handles for an armed / adjustable recording crop. Soft
    /// hover-probe keeps this false so the pick does not look editable.
    recording_region_interactive: bool,
    /// Interactive screenshot / recording selection: snap preview uses the
    /// outside-dim veil instead of the tiling-snap fill style.
    capture_selection_active: bool,
    /// Bottom-center selection hint text while capture is armed.
    capture_hint: Option<String>,
    capture_hint_texture: Option<(String, glow::Texture, u32, u32)>,
    recording_current_pbo: usize,
    recording_captured_frames: u64,

    // --- Phase 3.1: Motion trail (drag ghosting) ---
    motion_trail_enabled: bool,
    motion_trail_frames: u32,
    motion_trail_opacity: f32,

    // --- Phase 3.2: Genie minimize animation ---
    genie_program: glow::Program,
    genie_uniforms: GenieUniforms,
    genie_minimize: bool,
    genie_duration_ms: u64,
    genie_active: Vec<GenieAnimation>,
    genie_targets: HashMap<u32, crate::backend::api::CompositorRect>,
    minimized_windows: HashSet<u32>,
    minimized_window_intents: HashMap<u32, MinimizedWindowIntent>,
    /// Hidden-pixmap imports armed by adoption/geometry/preview.  This is
    /// separate from `minimized_window_intents`: the latter describes how a
    /// future AddWindow is consumed, while this set distinguishes the first
    /// import from a bounded retry after a synchronous geometry/pixmap failure.
    /// Successful static settlement removes the marker.
    pending_static_minimized_captures: HashSet<u32>,
    /// One-shot CPU-to-GPU thumbnail promotions armed only by an explicit
    /// Dock demand (geometry, hover, or a newly captured snapshot).  A failed
    /// upload consumes the marker so unrelated compositor frames cannot turn
    /// a driver/allocation failure into a permanent retry loop.
    pending_minimized_gpu_uploads: HashSet<u32>,
    minimized_visuals: HashMap<u32, MinimizedVisual>,
    minimized_snapshots:
        crate::backend::compositor_common::minimized_thumbnail::MinimizedSnapshotCache<u32>,
    minimized_gpu_snapshots: HashMap<u32, MinimizedGpuSnapshot>,
    minimized_snapshot_generation_clock: u64,
    minimized_snapshot_generations:
        HashMap<u32, crate::backend::compositor_common::minimized_thumbnail::SnapshotGeneration>,
    /// Per-window true-Iconic CPU recapture demand. A retained full-size
    /// texture is sampled only when this gate observes a new explicit request
    /// or newly released CPU-cache capacity.
    iconic_snapshot_recapture_gates:
        HashMap<u32, crate::backend::compositor_common::minimized_thumbnail::SnapshotRecaptureGate>,
    minimized_gpu_use_clock: u64,
    /// Resource-free semantic state detached from minimized WindowTexture
    /// owners. This survives Dock eligibility withdrawal and is cleared only
    /// when the client is restored or actually retired.
    minimized_window_metadata: HashMap<u32, WindowVisualMetadata>,
    dock_preview: Option<DockPreview>,
    dock_group: Option<crate::backend::api::DockGroupPreview>,
    dock_group_labels: Vec<(String, glow::Texture, u32, u32)>,
    dock_group_label_style: Option<crate::backend::compositor_common::dock_group::LabelStyle>,
    dock_preview_edge: xbar_core::placement::BarEdge,
    dock_position: (f32, f32),

    // --- Phase 3.3: Window open ripple ---
    ripple_on_open: bool,
    ripple_duration: f32,
    ripple_amplitude: f32,
    ripple_active: Vec<RippleState>,

    // --- Phase 3.4: Focus switch highlight ---
    focus_highlight: bool,
    focus_highlight_color: [f32; 4],
    focus_highlight_duration_ms: u64,
    focus_highlight_start: Option<(u32, std::time::Instant)>,
    last_focused_window: Option<u32>,

    // --- Phase 3.5: Wallpaper crossfade ---
    wallpaper_crossfade: bool,
    wallpaper_crossfade_duration_ms: u64,
    old_wallpaper_texture: Option<glow::Texture>,
    old_wallpaper_mode: WallpaperMode,
    old_wallpaper_img_w: u32,
    old_wallpaper_img_h: u32,
    wallpaper_transition_start: Option<std::time::Instant>,

    // --- Async wallpaper loading ---
    /// Pending default wallpaper decode; starts when a CPU permit is available.
    pending_wallpaper: Option<wallpaper::DeferredWallpaperLoad>,
    /// Independent pending CPU decode slots for per-monitor wallpapers.
    /// Each entry: (mon_index_in_vec, receiver).
    pending_monitor_wallpapers: Vec<(usize, wallpaper::DeferredWallpaperLoad)>,

    // --- Shader hot-reload ---
    shader_hot_reload_enabled: bool,
    shader_dir: String,
    shader_file_mtimes: std::collections::HashMap<String, std::time::SystemTime>,

    // --- VRR (Variable Refresh Rate) ---
    is_game_window: HashMap<u32, bool>,
    /// Focused-game hint for diagnostics only. Neither swap timing nor
    /// benchmark reports may treat the window class as a hardware reading.
    vrr_active: bool,
    vrr_last_check: std::time::Instant,

    // --- Adaptive Blur: Hysteresis to prevent flicker ---
    blur_budget: crate::backend::compositor_common::rules::BlurBudget,
    /// GLES draws issued during the in-progress frame (`&self` helpers count here).
    frame_draw_calls: Cell<u32>,
    terminal_slide_clip: Option<(u32, crate::core::types::Rect)>,
    /// GLES draws from the last completed `render_frame` (what `get_metrics` reports).
    last_draw_calls: u32,
    /// Redundant GL state changes skipped on the last completed frame.
    last_gl_state_changes_avoided: u32,

    // --- P4: Per-monitor and temporal blur optimization ---
    /// Parsed blur strength mapping: Hz -> strength (e.g., 60->2, 144->4)
    blur_strength_by_hz: Vec<(u32, u32)>, // [(hz, strength), ...]
    /// Per-monitor blur quality: monitor_index -> BlurQuality
    blur_quality_by_monitor: HashMap<u32, BlurQuality>,
    /// Monitor rectangles: monitor_index -> (x, y, width, height) from RandR
    monitor_rects: Vec<(u32, i32, i32, u32, u32)>, // P5B: Real geometry for window->monitor mapping
    /// Monitor refresh rates: monitor_index -> Hz
    monitor_refresh_rates: HashMap<u32, u32>,
    frame_clock: crate::backend::compositor_common::frame_clock::FrameClock,
    /// Temporal blur: shared render target used to avoid sampling from the
    /// per-window history texture currently being updated.
    temporal_blur_fbo: Option<(glow::Framebuffer, glow::Texture)>,
    /// Temporal blur: mix ratio (0.0 = all new, 1.0 = all previous)
    #[allow(dead_code)]
    temporal_blur_mix_ratio: f32,
    /// Temporal blur: is enabled
    temporal_blur_enabled: bool,
    /// Temporal blur: count of reuse frames
    temporal_blur_reuse_count: u64,
    /// Temporal blur: total blur frames (for hit rate calculation)
    temporal_blur_total_count: u64,

    // --- P6C: Zero-copy texture upload optimization ---
    /// PBO uploader for async texture uploads (overview/font rendering)
    pbo_uploader: PBOUploader,

    // --- P6A: Async X11 communication ---
    /// Deferred X11 operations (NameWindowPixmap, etc.)
    deferred_ops_queue: DeferredOpQueue,

    // --- Phase 2 Optimizations ---
    /// Direct scanout manager for fullscreen bypass
    direct_scanout_mgr: DirectScanoutManager,
    /// Frame profiler for render pipeline timing
    frame_profiler: FrameProfiler,
    /// GL state tracker to avoid redundant state changes
    gl_state_tracker:
        GLStateTracker<glow::Program, glow::Texture, glow::VertexArray, glow::Framebuffer>,

    // --- Benchmark harness ---
    benchmark: benchmark::BenchmarkHarness,
    /// The benchmark switched the frame profiler on; switch it back off
    /// once the run is over.
    benchmark_enabled_profiler: bool,

    // --- HDR output control ---
    eotf_mode: i32,         // 0=sRGB gamma, 1=PQ (ST2084), 2=HLG
    output_colorspace: i32, // 0=BT.709, 1=BT.2020
    hdr_output_10bit: bool, // true if GLX context is actually 10-bit

    // --- Reusable per-frame scratch buffers (render_frame) ---
    // Detached via mem::take during the frame, refilled, then restored, so the
    // hot render path runs without per-frame heap allocation.
    scratch_scene_info: Vec<(u32, WindowScanoutInfo)>,
    scratch_blur_dirty: Vec<u32>,
    scratch_blur_damage: Vec<DirtyRect>,
    scratch_tfp_order: Vec<u32>,
    /// Last ordinary client actually refreshed, for budgeted round-robin service.
    tfp_last_served: Option<u32>,
    scratch_refresh_wins: Vec<u32>,
    scratch_new_pixmaps: Vec<(u32, u32)>,
    /// Flattened EGL damage rectangles: x, bottom-left y, width, height.
    scratch_swap_damage: Vec<i32>,
}

impl<C: CompositorConnection> Compositor<C> {
    /// Per-operation renderer-boundary error context tagged with the active
    /// X11 transport (`x11rb` / `xcb`). Used on GL/GLX/EGL failures in the
    /// frame-production and capture paths.
    pub(crate) fn renderer_ctx(
        &self,
        operation: &'static str,
    ) -> crate::backend::error::BackendErrorContext {
        crate::backend::error::BackendErrorContext::new(
            self.conn.backend_name(),
            crate::backend::error::ErrorBoundary::Renderer,
            operation,
        )
    }

    /// Per-operation display-boundary error context for X11 protocol
    /// failures (redirect, flush, Present) in the frame-production path.
    pub(crate) fn display_ctx(
        &self,
        operation: &'static str,
    ) -> crate::backend::error::BackendErrorContext {
        crate::backend::error::BackendErrorContext::new(
            self.conn.backend_name(),
            crate::backend::error::ErrorBoundary::Display,
            operation,
        )
    }
}

// Safety: The compositor is only accessed from the single-threaded X11 event loop.
// All raw graphics-platform handles are only used from that thread.
unsafe impl<C: CompositorConnection> Send for Compositor<C> {}

impl<C: CompositorConnection> Drop for Compositor<C> {
    fn drop(&mut self) {
        crate::backend::compositor_common::companion_scene::presentation_route(Vec::new(), false);
        self.frame_sync.take();
        if let Some(layer) = self.desktop_visual.take() {
            layer.destroy(&self.gl);
        }
        self.clear_overview_snapshots();
        if let Some(renderer) = self.jelly_renderer.take() {
            renderer.destroy(&self.gl);
        }
        unsafe {
            self.gl.delete_program(self.program);
            self.gl.delete_program(self.thumbnail_downsample_program);
            self.gl.delete_program(self.shadow_program);
            self.gl.delete_program(self.blur_down_program);
            self.gl.delete_program(self.blur_up_program);
            self.gl.delete_program(self.temporal_blur_mix_program);
            self.gl.delete_program(self.border_program);
            self.gl.delete_program(self.gradient_border_program);
            self.gl.delete_program(self.postprocess_program);
            self.gl.delete_program(self.waterlily_program);
            self.gl.delete_program(self.waterlily_volume_program);
            self.gl.delete_program(self.hud_program);
            self.gl.delete_program(self.hud_text_program);
            self.gl.delete_program(self.annotation_line_program);
            for slot in &mut self.sysui_textures {
                if let Some((tex, _, _)) = slot.take() {
                    self.gl.delete_texture(tex);
                }
            }
            if let Some((_, tex, _, _)) = self.system_ui_preview.take() {
                self.gl.delete_texture(tex);
            }
            for (tex, _, _) in self.system_ui_row_icon_cache.clear() {
                self.gl.delete_texture(tex);
            }
            for (_, set) in self.toast_textures.drain() {
                for slot in set.text.into_iter().chain(set.buttons).flatten() {
                    self.gl.delete_texture(slot.0);
                }
            }
            if let Some((_, tex)) = self.companion_texture.take() {
                self.gl.delete_texture(tex);
            }
            if let Some((_, tex, _, _)) = self.eva_texture.take() {
                self.gl.delete_texture(tex);
            }
            if let Some((_, tex, _, _)) = self.osd_texture.take() {
                self.gl.delete_texture(tex);
            }
            if let Some((_, tex, _, _)) = self.recording_indicator_texture.take() {
                self.gl.delete_texture(tex);
            }
            if let Some((_, tex, _, _)) = self.mic_indicator_texture.take() {
                self.gl.delete_texture(tex);
            }
            if let Some((_, tex, _, _)) = self.capture_hint_texture.take() {
                self.gl.delete_texture(tex);
            }
            for slot in &mut self.hud_textures {
                if let Some((tex, _, _)) = slot.take() {
                    self.gl.delete_texture(tex);
                }
            }
            for (tex, _, _) in self.tab_title_textures.drain(..).flatten().flatten() {
                self.gl.delete_texture(tex);
            }
            if let Some((_, tex, _, _)) = self.tab_tooltip_texture.take() {
                self.gl.delete_texture(tex);
            }
            self.layout_preview
                .release_badge(|texture| self.gl.delete_texture(texture));
            self.pair_divider
                .release(|texture| self.gl.delete_texture(texture));
            self.snap_hint
                .release_badge(|texture| self.gl.delete_texture(texture));
            for (_, tex, _, _) in self.dock_group_labels.drain(..) {
                self.gl.delete_texture(tex);
            }
            for (tex, _, _) in self.expose_title_textures.drain(..).flatten() {
                self.gl.delete_texture(tex);
            }
            for (tex, _, _) in self.expose_title_bright_textures.drain(..).flatten() {
                self.gl.delete_texture(tex);
            }
            for (_, tex, _, _) in self.tags_grid_label_textures.drain(..) {
                self.gl.delete_texture(tex);
            }
            self.tags_grid_labels_key = None;
            self.gl.delete_program(self.transition_program);
            self.gl.delete_program(self.portal_program);
            self.gl.delete_program(self.edge_glow_program);
            self.gl.delete_program(self.tilt_program);
            self.gl.delete_program(self.wobbly_program);
            self.gl.delete_program(self.overview_bg_program);
            self.gl.delete_program(self.overview_face_program);
            self.gl.delete_program(self.overview_cap_program);
            self.gl.delete_program(self.particle_program);
            self.gl.delete_program(self.genie_program);
            for (_, snapshot) in self.minimized_gpu_snapshots.drain() {
                self.gl.delete_texture(snapshot.texture);
            }
            self.gl.delete_buffer(self.particle_vbo);
            self.gl.delete_vertex_array(self.particle_vao);
            self.gl.delete_vertex_array(self.quad_vao);
            // Clean up blur FBOs
            for level in self.blur_fbos.drain(..) {
                self.gl.delete_framebuffer(level.fbo);
                self.gl.delete_texture(level.texture);
            }
            if let Some((fbo, tex)) = self.glass_backdrop_cache.take() {
                self.glass_backdrop = None;
                self.gl.delete_framebuffer(fbo);
                self.gl.delete_texture(tex);
            }
            if let Some((fbo, tex)) = self.scene_fbo.take() {
                self.gl.delete_framebuffer(fbo);
                self.gl.delete_texture(tex);
            }
            for (_, cache) in self.window_blur_caches.drain() {
                self.gl.delete_framebuffer(cache.fbo);
                self.gl.delete_texture(cache.texture);
            }
            if let Some((fbo, tex)) = self.temporal_blur_fbo.take() {
                self.gl.delete_framebuffer(fbo);
                self.gl.delete_texture(tex);
            }
            if let Some((fbo, tex)) = self.postprocess_fbo.take() {
                self.gl.delete_framebuffer(fbo);
                self.gl.delete_texture(tex);
            }
            if let Some((fbo, tex)) = self.waterlily_scene_fbo.take() {
                self.gl.delete_framebuffer(fbo);
                self.gl.delete_texture(tex);
            }
            if let Some((fbo, tex)) = self.presented_scene_fbo.take() {
                self.gl.delete_framebuffer(fbo);
                self.gl.delete_texture(tex);
            }
            if let Some((fbo, tex)) = self.screenshot_freeze_fbo.take() {
                self.gl.delete_framebuffer(fbo);
                self.gl.delete_texture(tex);
            }
            self.screenshot_freeze_size = None;
            if let Some(frame) = self.waterlily_texture.take() {
                self.gl.delete_texture(frame.texture);
                if let Some(texture) = frame.occupancy_texture {
                    self.gl.delete_texture(texture);
                }
                if let Some(texture) = frame.material_texture {
                    self.gl.delete_texture(texture);
                }
            }
            if let Some((fbo, tex)) = self.transition_fbo.take() {
                self.gl.delete_framebuffer(fbo);
                self.gl.delete_texture(tex);
            }
            if let Some((fbo, tex)) = self.transition_new_fbo.take() {
                self.gl.delete_framebuffer(fbo);
                self.gl.delete_texture(tex);
            }
            self.astronomy_wallpaper.cleanup(&self.gl);
            self.solar_system_wallpaper.cleanup(&self.gl);
            if let Some(tex) = self.wallpaper_texture.take() {
                self.gl.delete_texture(tex);
            }
            for mw in self.monitor_wallpapers.drain(..) {
                if let Some(tex) = mw.texture {
                    self.gl.delete_texture(tex);
                }
                if let Some(previous) = mw.previous {
                    self.gl.delete_texture(previous.texture);
                }
            }
            // Phase 3.5: Clean up old wallpaper crossfade texture
            if let Some(tex) = self.old_wallpaper_texture.take() {
                self.gl.delete_texture(tex);
            }
            // Clean up recording PBOs
            for pbo in &mut self.recording_pbo {
                if let Some(buf) = pbo.take() {
                    self.gl.delete_buffer(buf);
                }
            }
            if let Some((fbo, texture)) = self.recording_fbo.take() {
                self.gl.delete_framebuffer(fbo);
                self.gl.delete_texture(texture);
            }
        }
        // Stop recording if active. Deliberately not a join: this Drop also runs
        // when compositing is switched off at runtime, on the live WM thread, so
        // waiting for ffmpeg's `+faststart` rewrite here would reintroduce
        // exactly the freeze the writer thread exists to prevent. Detaching is
        // safe in both cases — the thread drains and finalizes on its own, and
        // if the process exits first the kernel closes ffmpeg's stdin for us.
        if self.recording_active {
            self.recording_active = false;
        }
        self.recording_cursor_sampler = None;
        if let Some(sink) = self.recording_sink.take() {
            log::info!("compositor: recording torn down ({})", sink.finish());
        }
        // Tear down synchronously: remove_window() could start a fade-out
        // animation that never ticks again during Drop. Free imported pixmaps,
        // textures, X pixmaps, and Damage objects immediately instead.
        let animations = std::mem::take(&mut self.genie_active);
        for animation in animations {
            if animation.owns_resources {
                self.free_texture_resources(
                    animation.gl_texture,
                    animation.binding,
                    animation.pixmap,
                    animation.damage,
                );
            }
        }
        let minimized = std::mem::take(&mut self.minimized_visuals);
        for (_, visual) in minimized {
            self.free_texture_resources(
                visual.gl_texture,
                visual.binding,
                visual.pixmap,
                visual.damage,
            );
        }
        let wins: Vec<u32> = self.windows.keys().copied().collect();
        for w in wins {
            self.remove_window_immediate(w);
        }
        // Destroy the _NET_WM_CM_Sn selection owner window (releases ownership)
        let _ = self.conn.destroy_window_resource(self.cm_selection_owner);
        // The compositor owns wallpaper rendering while it is alive. After
        // teardown the window manager restores the native root pixmap. Do
        // not paint the root black here: that flashed a blank desktop
        // between unredirect and the pixmap restore.
        // Undo the MANUAL redirect so the X server renders windows normally again
        let _ = self.conn.unredirect_subwindows_manual(self.root);
        // Hand the shaped-in card regions back before letting go of the
        // overlay: the composite overlay window is reference-counted per
        // client, so a release is not guaranteed to destroy it, and an
        // overlay that outlived this compositor must not keep swallowing
        // presses for cards nothing draws any more.
        if !self.overlay_input_shape.is_empty() {
            let _ = self.conn.set_overlay_input_shape(self.overlay_window, &[]);
        }
        let _ = self.conn.release_overlay_window(self.root);
        let _ = self.conn.flush_x11();
        self.graphics.shutdown();
    }
}

/// X error handler that logs errors instead of calling exit().
unsafe extern "C" fn ignore_x_error(
    _display: *mut x11::xlib::Display,
    event: *mut x11::xlib::XErrorEvent,
) -> i32 {
    let e = unsafe { &*event };
    log::debug!(
        "compositor: X error: type={}, error_code={}, request_code={}, minor_code={}, resourceid=0x{:x}",
        e.type_,
        e.error_code,
        e.request_code,
        e.minor_code,
        e.resourceid
    );
    0
}
