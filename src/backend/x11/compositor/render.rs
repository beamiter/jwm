// render_frame and rendering helpers
use super::features::recording_capture_warranted;
use super::math::ortho;
use super::*;
use crate::backend::compositor_common::attention::{
    attention_border_style, attention_signal_active,
};
use crate::backend::compositor_common::border_style::{
    WindowBorderInputs, counts_for_smart_borders, is_desktop_clock, is_status_bar_class,
    window_border_style,
};
use crate::backend::compositor_common::client_edges::{CLIENT_RING, QUAD, ShadowCaster};
use crate::backend::compositor_common::debug_hud as hud;
use crate::backend::compositor_common::dynamic_island::{
    IslandDock, clip_bar_to_viewport, open_envelope,
};
use crate::backend::compositor_common::genie::{
    GenieDirection, dock_item_preview_target, output_bounds_for_anchor, preview_rect_at_edge,
};
use crate::backend::compositor_common::minimized_thumbnail::{ThumbnailPurpose, ThumbnailSource};
use crate::backend::compositor_common::panel_text;
use crate::backend::compositor_common::prism::overview_monitor_scissor;
use crate::backend::compositor_common::rules::{
    blur_draw_rect, blur_levels_for_quality, blur_sampling_margin, frosted_blur_strength,
    use_client_alpha,
};
use crate::backend::compositor_common::system_ui_panel as panel;
use crate::backend::compositor_common::ui_theme::{self, UiPalette};
use crate::backend::compositor_common::window_glow::{
    WindowGlowSettings, WindowGlowStyle, WindowGlowTarget,
};
use glow::HasContext;

// A window can belong to this output while still contributing pixels on a
// neighbour. Compare visible extents in framebuffer space, never the centre.
fn overview_covers(area: [i32; 4], rect: [i32; 4]) -> bool {
    rect[0] >= area[0]
        && rect[1] >= area[1]
        && rect[0] + rect[2] <= area[0] + area[2]
        && rect[1] + rect[3] <= area[1] + area[3]
}

pub(super) type GlScissor = (i32, i32, i32, i32);

#[derive(Clone, Copy)]
struct ClientClip<'a> {
    slide: Option<GlScissor>,
    repair: Option<GlScissor>,
    shape: Option<&'a [crate::core::types::Rect]>,
    size: (u32, u32),
}

#[derive(Clone, Copy)]
struct MinimizedRenderSource {
    texture: glow::Texture,
    has_alpha: bool,
    width: f32,
    height: f32,
    uv_rect: [f32; 4],
}

fn transformed_overlays_require_full_redraw(
    overview_active: bool,
    overview_closing: bool,
    expose_active: bool,
    has_expose_entries: bool,
) -> bool {
    overview_active || overview_closing || expose_active || has_expose_entries
}

/// Whether damage on a tracked window outside the scene can change the frame.
///
/// Damage on a scene window has already marked the frame dirty and recorded
/// that window's rect for the incremental repair, so an XDamage wakeup only
/// adds something for a window the scene does not draw — most often a
/// hidden-tag client that jwm parks offscreen but keeps mapped. It has no
/// dirty rect, so letting its wakeup through would repaint and swap the whole
/// output for pixels nobody can see, at the client's damage rate. Only passes
/// that sample window textures from outside the scene can show that damage:
/// the overview and exposé, the Dock's live preview, and the system UI (the
/// tags grid draws live cells).
fn off_scene_damage_is_visible(
    transformed_overlay_active: bool,
    dock_preview_active: bool,
    system_ui_active: bool,
) -> bool {
    transformed_overlay_active || dock_preview_active || system_ui_active
}

/// Whether a dirty window that the TFP budget skipped needs its own frame.
///
/// The skipped window's rect is repainted from its old texture this frame and
/// its damage was already subtracted, so a client that goes idle sends nothing
/// that would ever refresh it. Audio-synced windows are exempt: their skips
/// are the pacing the audio clock asks for, and re-arming for them would
/// spin the loop between their presentation times.
fn tfp_budget_skip_needs_followup_frame(dirty: bool, bound: bool, audio_synced: bool) -> bool {
    dirty && bound && !audio_synced
}

/// Keep focused/bar priority separate, while ordinary clients take turns even
/// when a large update consumes the entire per-frame import budget.
fn rotate_ordinary_tfp_order(order: &mut [u32], last_served: Option<u32>) {
    if let Some(index) = last_served.and_then(|last| order.iter().position(|win| *win == last)) {
        let next = (index + 1) % order.len();
        order.rotate_left(next);
    }
}

fn minimized_dock_requires_composition(
    has_targeted_cached_visual: bool,
    has_preview: bool,
    iconic_recapture_pending: bool,
) -> bool {
    has_targeted_cached_visual || has_preview || iconic_recapture_pending
}

// Projecting one LMS channel is a rank-one update. White and the
// second fixed primary span the projection plane, so the error is
// proportional to R-G (blue fixed) or G-B (red fixed). These are the
// green/blue shifts of the desktop shader for one unit of that error.
fn panel_color_shifts(mode: i32) -> [f32; 2] {
    match mode {
        1 => [0.13787788, 0.49639332],
        2 => [0.4100531, 0.58512723],
        3 => [0.036911495, -0.9630885],
        _ => [0.; 2],
    }
}

fn correct_panel_rgb([r, g, b]: [f32; 3], mode: i32) -> [f32; 3] {
    let [green, blue] = panel_color_shifts(mode);
    let d = if mode == 3 { g - b } else { r - g };
    [
        r,
        (g + d * green).clamp(0., 1.),
        (b + d * blue).clamp(0., 1.),
    ]
}

fn filter_panel_color(
    [r, g, b, a]: [f32; 4],
    invert: bool,
    grayscale: bool,
    mode: i32,
) -> [f32; 4] {
    let [r, g, b] = if mode != 0 {
        correct_panel_rgb([r, g, b], mode)
    } else {
        [r, g, b]
    };
    let [r, g, b] = if invert {
        [1.0 - r, 1.0 - g, 1.0 - b]
    } else {
        [r, g, b]
    };
    if grayscale {
        let gray = r * 0.2126 + g * 0.7152 + b * 0.0722;
        [gray, gray, gray, a]
    } else {
        [r, g, b, a]
    }
}

fn screenshot_freeze_requires_composition(capture_pending: bool, scene_captured: bool) -> bool {
    capture_pending || scene_captured
}

fn screenshot_freeze_change_needed(
    requested: bool,
    capture_pending: bool,
    scene_captured: bool,
) -> bool {
    requested != (capture_pending || scene_captured)
}

/// Resolve and consume each transient render source before resolving the next
/// one. Minimized thumbnail sources contain bare GL object names: resolving a
/// later CPU-only item may upload it and evict an older GPU-LRU entry, so a
/// batch of resolved sources cannot safely outlive another resolution step.
fn resolve_and_draw_each<State, Item, Source>(
    state: &mut State,
    items: impl IntoIterator<Item = Item>,
    mut resolve: impl FnMut(&mut State, Item) -> Option<Source>,
    mut draw: impl FnMut(&mut State, Source),
) {
    for item in items {
        let Some(source) = resolve(state, item) else {
            continue;
        };
        draw(state, source);
    }
}

fn tfp_refresh_is_latency_critical(
    window: u32,
    focused: Option<u32>,
    class_name: &str,
    status_bar_name: &str,
) -> bool {
    Some(window) == focused || is_status_bar_class(class_name, status_bar_name)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TransitionCapturePlan {
    src: (i32, i32, i32, i32),
    dst: (i32, i32, i32, i32),
}

/// Plan an unscaled GL blit from a full-output snapshot into a monitor-sized
/// transition target. Coordinates outside the root output are clipped without
/// stretching the visible portion.
fn transition_capture_plan(
    screen_w: u32,
    screen_h: u32,
    mon_x: i32,
    mon_y: i32,
    mon_w: u32,
    mon_h: u32,
    exclude_top: u32,
) -> Option<TransitionCapturePlan> {
    let screen_w = i32::try_from(screen_w).ok()?;
    let screen_h = i32::try_from(screen_h).ok()?;
    let mon_w = i32::try_from(mon_w).ok()?;
    let mon_h = i32::try_from(mon_h).ok()?;
    let exclude_top = i32::try_from(exclude_top.min(mon_h as u32)).ok()?;
    let workspace_h = mon_h.checked_sub(exclude_top)?;
    if screen_w <= 0 || screen_h <= 0 || mon_w <= 0 || workspace_h <= 0 {
        return None;
    }

    // GL's origin is at the bottom-left. Excluding a top bar therefore keeps
    // the lower `workspace_h` rows starting at the monitor's GL-space bottom.
    let source_x0 = mon_x;
    let source_y0 =
        i64::from(screen_h).checked_sub(i64::from(mon_y).checked_add(i64::from(mon_h))?)?;
    let source_x1 = i64::from(mon_x).checked_add(i64::from(mon_w))?;
    let source_y1 = source_y0.checked_add(i64::from(workspace_h))?;

    let clipped_x0 = i64::from(source_x0).clamp(0, i64::from(screen_w));
    let clipped_y0 = source_y0.clamp(0, i64::from(screen_h));
    let clipped_x1 = source_x1.clamp(0, i64::from(screen_w));
    let clipped_y1 = source_y1.clamp(0, i64::from(screen_h));
    if clipped_x1 <= clipped_x0 || clipped_y1 <= clipped_y0 {
        return None;
    }

    let dst_x0 = clipped_x0.checked_sub(i64::from(source_x0))?;
    let dst_y0 = clipped_y0.checked_sub(source_y0)?;
    let width = clipped_x1.checked_sub(clipped_x0)?;
    let height = clipped_y1.checked_sub(clipped_y0)?;

    Some(TransitionCapturePlan {
        src: (
            i32::try_from(clipped_x0).ok()?,
            i32::try_from(clipped_y0).ok()?,
            i32::try_from(clipped_x1).ok()?,
            i32::try_from(clipped_y1).ok()?,
        ),
        dst: (
            i32::try_from(dst_x0).ok()?,
            i32::try_from(dst_y0).ok()?,
            i32::try_from(dst_x0.checked_add(width)?).ok()?,
            i32::try_from(dst_y0.checked_add(height)?).ok()?,
        ),
    })
}

fn full_output_copy_extent(width: u32, height: u32) -> Option<(i32, i32)> {
    let width = i32::try_from(width).ok()?;
    let height = i32::try_from(height).ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PresentedSceneCopyPlan {
    Disabled,
    Full,
    Region(GlScissor),
}

/// Choose how much of the persistent scene texture must be synchronized.
///
/// An absent/invalid snapshot needs one full copy. Once valid, a repaired
/// partial-damage frame only changes pixels inside the GL-space repair box, so
/// updating that same rectangle keeps a complete snapshot without a full 4K
/// blit on every frame.
fn presented_scene_copy_plan(
    transitions_enabled: bool,
    snapshot_usable: bool,
    repair_scissor: Option<GlScissor>,
    width: u32,
    height: u32,
) -> PresentedSceneCopyPlan {
    if !transitions_enabled {
        return PresentedSceneCopyPlan::Disabled;
    }
    let Some((width, height)) = full_output_copy_extent(width, height) else {
        return PresentedSceneCopyPlan::Disabled;
    };
    if !snapshot_usable {
        return PresentedSceneCopyPlan::Full;
    }
    let Some(repair) = repair_scissor else {
        return PresentedSceneCopyPlan::Full;
    };
    let output = (0, 0, width, height);
    match intersect_gl_scissors(output, repair) {
        Some(region) if region != output => PresentedSceneCopyPlan::Region(region),
        _ => PresentedSceneCopyPlan::Full,
    }
}

/// A reused buffer already contains the brightness-adjusted desktop outside
/// the repair box. An empty repair must never turn into a full second pass.
fn final_brightness_region(
    width: u32,
    height: u32,
    repair: Option<GlScissor>,
) -> Option<GlScissor> {
    let (width, height) = full_output_copy_extent(width, height)?;
    let output = (0, 0, width, height);
    intersect_gl_scissors(output, repair.unwrap_or(output))
}

fn intersect_gl_scissors(a: GlScissor, b: GlScissor) -> Option<GlScissor> {
    let x0 = a.0.max(b.0);
    let y0 = a.1.max(b.1);
    let x1 = a.0.saturating_add(a.2).min(b.0.saturating_add(b.2));
    let y1 = a.1.saturating_add(a.3).min(b.1.saturating_add(b.3));
    (x1 > x0 && y1 > y0).then_some((x0, y0, x1 - x0, y1 - y0))
}

use crate::backend::compositor_common::math::gl_scissor;

#[derive(Clone, Copy, Debug, PartialEq)]
struct WallpaperBlendPlan {
    old_global_opacity: Option<f32>,
    current_opacity: Option<f32>,
}

/// Select the layers for one output.
///
/// An output with a monitor override never participates in the global
/// transition. Fades add the weighted old and new images over black. Drawing
/// the old image fully opaque would leave it visible outside a Fit/Center
/// replacement until the final frame, followed by a visible jump.
fn wallpaper_blend_plan(
    has_monitor_override: bool,
    has_current_global: bool,
    has_old_global: bool,
    transition_progress: Option<f32>,
) -> WallpaperBlendPlan {
    if has_monitor_override {
        return WallpaperBlendPlan {
            old_global_opacity: None,
            current_opacity: Some(1.0),
        };
    }

    if has_old_global && transition_progress.is_some() {
        let progress = transition_progress
            .filter(|progress| progress.is_finite())
            .unwrap_or(1.0)
            .clamp(0.0, 1.0);
        WallpaperBlendPlan {
            old_global_opacity: Some(1.0 - progress),
            current_opacity: has_current_global.then_some(progress),
        }
    } else {
        WallpaperBlendPlan {
            old_global_opacity: None,
            current_opacity: has_current_global.then_some(1.0),
        }
    }
}

fn enclosing_dirty_rect(x: f32, y: f32, w: f32, h: f32) -> DirtyRect {
    let left = x.floor() as i32;
    let top = y.floor() as i32;
    let right = (x + w.max(0.0)).ceil() as i32;
    let bottom = (y + h.max(0.0)).ceil() as i32;
    DirtyRect::new(
        left,
        top,
        right.saturating_sub(left) as u32,
        bottom.saturating_sub(top) as u32,
    )
}

fn rect_covers_output(x: i32, y: i32, width: u32, height: u32, sw: u32, sh: u32) -> bool {
    x <= 0
        && y <= 0
        && i64::from(x) + i64::from(width) >= i64::from(sw)
        && i64::from(y) + i64::from(height) >= i64::from(sh)
}

/// Whether a window's role permits direct X presentation.
///
/// Fullscreen windows retain the existing automatic optimization. EWMH value
/// `1` additionally permits a non-fullscreen window that covers the output;
/// value `2` explicitly inhibits bypass, including for fullscreen windows.
fn window_prefers_direct_presentation(is_fullscreen: bool, bypass_compositor: u8) -> bool {
    match bypass_compositor {
        1 => true,
        2 => false,
        _ => is_fullscreen,
    }
}

/// A single XComposite redirect owner cannot be replaced by assigning a new
/// marker. Restore the previous client before considering direct presentation
/// for a different focused window; otherwise the old window remains physically
/// unredirected with no state left from which to recover it.
fn direct_presentation_owner_changed(previous: u32, focused: Option<u32>) -> bool {
    Some(previous) != focused
}

fn edge_effects_require_composition(
    direct_candidate: bool,
    is_fullscreen: bool,
    shadow_enabled: bool,
    border_enabled: bool,
    border_width: f32,
    corner_radius: f32,
) -> bool {
    !direct_candidate
        && ((shadow_enabled && !is_fullscreen)
            || (border_enabled && border_width > 0.0)
            || corner_radius > 0.0)
}

/// Whether a window can safely hide every lower layer.
///
/// This is intentionally conservative. A fullscreen source rectangle is not
/// an occluder when its final draw can expose even one destination pixel via
/// alpha, rounded/shaped edges, scaling, or a deformation shader.
fn is_opaque_occluder(
    has_rgba: bool,
    layer_opacity: f32,
    corner_radius: f32,
    is_shaped: bool,
    window_scale: f32,
    animation_scale: f32,
    geometry_deformation_active: bool,
) -> bool {
    let identity_scale = |scale: f32| scale.is_finite() && (scale - 1.0).abs() <= f32::EPSILON;

    !has_rgba
        && layer_opacity.is_finite()
        && layer_opacity >= 1.0
        && corner_radius.is_finite()
        && corner_radius <= 0.0
        && !is_shaped
        && identity_scale(window_scale)
        && identity_scale(animation_scale)
        && !geometry_deformation_active
}

fn blur_sampling_rect(backdrop: DirtyRect, blur_levels: usize) -> DirtyRect {
    let margin = blur_sampling_margin(blur_levels);
    DirtyRect::new(
        backdrop.x.saturating_sub(margin),
        backdrop.y.saturating_sub(margin),
        backdrop
            .width
            .saturating_add((margin as u32).saturating_mul(2)),
        backdrop
            .height
            .saturating_add((margin as u32).saturating_mul(2)),
    )
}

fn dirty_below_affects_backdrop(
    dirty_below: &[DirtyRect],
    backdrop: DirtyRect,
    blur_levels: usize,
) -> bool {
    let sampling_rect = blur_sampling_rect(backdrop, blur_levels);
    dirty_below
        .iter()
        .any(|dirty| sampling_rect.intersects(dirty))
}

/// Return whether a damaged lower window can affect a later blur consumer.
///
/// `scene` is ordered bottom-to-top and `dirty_windows` must be sorted. Damage
/// above a consumer is deliberately ignored because it is not part of that
/// consumer's backdrop.
fn dirty_below_requires_full_blur_redraw(
    scene: &[(u32, i32, i32, u32, u32)],
    dirty_windows: &[u32],
    blur_levels: usize,
    mut is_blur_consumer: impl FnMut(u32) -> bool,
) -> bool {
    scene
        .iter()
        .enumerate()
        .any(|(consumer_index, &(win, x, y, w, h))| {
            if !is_blur_consumer(win) {
                return false;
            }
            let sampling_rect = blur_sampling_rect(DirtyRect::new(x, y, w, h), blur_levels);
            scene[..consumer_index].iter().any(
                |&(below_win, below_x, below_y, below_w, below_h)| {
                    dirty_windows.binary_search(&below_win).is_ok()
                        && sampling_rect
                            .intersects(&DirtyRect::new(below_x, below_y, below_w, below_h))
                },
            )
        })
}

/// The composite overlay's INPUT shape for the toast cards drawn last frame:
/// one server rectangle per card, in root coordinates.
///
/// The overlay is bootstrapped fully click-through (an empty INPUT region),
/// which is right for a compositing surface and wrong for the one thing the
/// compositor draws that a click means something to. JWM selects no button
/// events on client windows and grabs only the configured modifier
/// combinations on the *focused* one, so today a plain Button1 on a card that
/// overlaps the focused client goes to the app and the WM's toast intercept
/// never runs — whether a card is clickable depends on which window happens
/// to be beneath it. Shaping the overlay to the cards puts the press on the
/// overlay, which selects nothing and so propagates it to the root window the
/// WM does select `ButtonPress` on, where the intercept already lives.
///
/// Only [`crate::backend::compositor_common::toast::ToastRects::card`] is
/// shaped in — the same rectangle `hit_test` matches, chips included because
/// they sit inside it. A card's drop shadow is drawn outside that rectangle
/// and stays click-through, as does every other pixel of the screen.
///
/// Each rectangle is rounded *inwards* (`ceil` the origin, `floor` the far
/// edge) so the shaped region is a subset of what the hit-test claims: every
/// press the overlay takes is one `compositor_click_toast` will answer, and a
/// half-pixel card edge is left to the client rather than swallowed and
/// reported as a miss. Non-finite and degenerate rectangles contribute
/// nothing, and the band is INT16/CARD16 because that is what an XFixes
/// rectangle carries.
fn toast_input_shape(
    rects: &[crate::backend::compositor_common::toast::ToastRects],
) -> Vec<(i16, i16, u16, u16)> {
    const MIN: f32 = i16::MIN as f32;
    const MAX: f32 = i16::MAX as f32;
    let mut shape = Vec::with_capacity(rects.len());
    for entry in rects {
        let [x, y, w, h] = entry.card;
        let (left, top, right, bottom) = (x.ceil(), y.ceil(), (x + w).floor(), (y + h).floor());
        if !(left.is_finite() && top.is_finite() && right.is_finite() && bottom.is_finite()) {
            continue;
        }
        let left = left.clamp(MIN, MAX) as i32;
        let top = top.clamp(MIN, MAX) as i32;
        let right = right.clamp(MIN, MAX) as i32;
        let bottom = bottom.clamp(MIN, MAX) as i32;
        let (width, height) = (right - left, bottom - top);
        if width <= 0 || height <= 0 {
            continue;
        }
        shape.push((left as i16, top as i16, width as u16, height as u16));
    }
    shape
}

impl<C: CompositorConnection> Compositor<C> {
    /// Issue one GLES draw and count it for the last-frame `draw_calls` metric.
    pub(crate) fn draw_arrays(&self, mode: u32, first: i32, count: i32) {
        unsafe {
            self.gl.draw_arrays(mode, first, count);
        }
        self.frame_draw_calls
            .set(self.frame_draw_calls.get().saturating_add(1));
    }

    pub(crate) fn set_terminal_slide_clip(
        &mut self,
        clip: Option<(u32, crate::core::types::Rect)>,
    ) {
        if self.terminal_slide_clip != clip {
            self.terminal_slide_clip = clip;
            self.needs_render = true;
        }
    }

    fn window_layer_opacity(&self, wt: &WindowTexture, focused: bool, is_bar: bool) -> f32 {
        let base = if is_bar || is_desktop_clock(&wt.class_name) {
            1.0
        } else if focused {
            self.active_opacity
        } else {
            self.inactive_opacity
        };
        wt.opacity_override.unwrap_or(base)
            * wt.fade_opacity
            * self.peek_opacity_for(&wt.class_name)
    }

    /// Scope only draws into the scene, not temporary backdrop blur FBO work.
    fn draw_window_arrays(
        &self,
        window_clip: Option<GlScissor>,
        repair: Option<GlScissor>,
        mode: u32,
        (first, count): (i32, i32),
    ) {
        let Some(clip) = window_clip else {
            self.draw_arrays(mode, first, count);
            return;
        };
        let Some((x, y, w, h)) = intersect_gl_scissors(clip, repair.unwrap_or(clip)) else {
            return;
        };
        unsafe {
            self.gl.enable(glow::SCISSOR_TEST);
            self.gl.scissor(x, y, w, h);
        }
        self.draw_arrays(mode, first, count);
        unsafe {
            if let Some((x, y, w, h)) = repair {
                self.gl.scissor(x, y, w, h);
            } else {
                self.gl.disable(glow::SCISSOR_TEST);
            }
        }
    }

    // Composite pixmaps can retain old pixels outside the X bounding
    // shape. Clip the actual scene draw, including a partial repair or an
    // animated slide. The server supplies disjoint rectangles, so no pixel
    // is blended twice. An empty shape draws nothing.
    fn draw_client_arrays(
        &self,
        clip: ClientClip<'_>,
        (x, y, w, h): (f32, f32, f32, f32),
        mode: u32,
        (first, count): (i32, i32),
    ) {
        let Some(shape) = clip.shape else {
            self.draw_window_arrays(clip.slide, clip.repair, mode, (first, count));
            return;
        };
        let bounds = match (clip.slide, clip.repair) {
            (Some(a), Some(b)) => {
                let Some(overlap) = intersect_gl_scissors(a, b) else {
                    return;
                };
                Some(overlap)
            }
            (a, b) => a.or(b),
        };
        let scale = [
            f64::from(w) / f64::from(clip.size.0.max(1)),
            f64::from(h) / f64::from(clip.size.1.max(1)),
        ];
        unsafe {
            self.gl.enable(glow::SCISSOR_TEST);
            for &rect in shape {
                let projected = crate::backend::compositor_common::math::project_shape_rect(
                    rect,
                    [x.into(), y.into()],
                    scale,
                );
                let region = gl_scissor(projected, self.screen_w, self.screen_h);
                if let Some((x, y, w, h)) = intersect_gl_scissors(region, bounds.unwrap_or(region))
                {
                    self.gl.scissor(x, y, w, h);
                    self.draw_arrays(mode, first, count);
                }
            }
            if let Some((x, y, w, h)) = clip.repair {
                self.gl.scissor(x, y, w, h);
            } else {
                self.gl.disable(glow::SCISSOR_TEST);
            }
        }
    }

    /// Arm or disarm the interactive screenshot scene freeze. The actual copy
    /// is deferred until the next completed scene, so the selection overlay
    /// can never become part of the frozen image.
    pub(crate) fn set_screenshot_freeze(&mut self, active: bool) {
        if !screenshot_freeze_change_needed(
            active,
            self.screenshot_freeze_pending,
            self.screenshot_freeze_fbo.is_some(),
        ) {
            return;
        }
        self.screenshot_freeze_pending = active;
        if active {
            // The freeze target is a complete full-output image. Do not let
            // its source depend on the contents retained by an EGL/GLX
            // partial-damage back buffer: the next frame must rebuild every
            // pixel before capture.
            self.damage_tracker.mark_all_dirty();
            self.dirty_region_tracker.mark_all_dirty();
            self.buffer_age_damage_history.clear();
        } else {
            if let Some((fbo, texture)) = self.screenshot_freeze_fbo.take() {
                unsafe {
                    self.gl.delete_framebuffer(fbo);
                    self.gl.delete_texture(texture);
                }
            }
            self.screenshot_freeze_size = None;
        }
        self.needs_render = true;
    }

    fn capture_screenshot_freeze(&mut self) {
        if !self.screenshot_freeze_pending {
            return;
        }
        let size_changed = self.screenshot_freeze_size != Some((self.screen_w, self.screen_h));
        if size_changed {
            if let Some((fbo, texture)) = self.screenshot_freeze_fbo.take() {
                unsafe {
                    self.gl.delete_framebuffer(fbo);
                    self.gl.delete_texture(texture);
                }
            }
            self.screenshot_freeze_size = None;
        }
        if self.screenshot_freeze_fbo.is_none() {
            match unsafe { Self::create_scene_fbo(&self.gl, self.screen_w, self.screen_h) } {
                Ok(target) => {
                    self.screenshot_freeze_fbo = Some(target);
                    self.screenshot_freeze_size = Some((self.screen_w, self.screen_h));
                }
                Err(error) => {
                    log::warn!(
                        "{}: {error}",
                        self.renderer_ctx("screenshot-freeze: allocate scene FBO")
                    );
                    // Freezing is a visual convenience, not a prerequisite
                    // for the editor. Fail open to the live scene instead of
                    // retaining a request that blocks fullscreen bypass and
                    // retries the same allocation on every later damage frame.
                    self.screenshot_freeze_pending = false;
                    self.screenshot_freeze_size = None;
                    return;
                }
            }
        }
        let Some((freeze_fbo, _)) = self.screenshot_freeze_fbo else {
            return;
        };
        unsafe {
            // set_screenshot_freeze forced this frame to redraw the complete
            // output. Capture that freshly rendered scene, not the persistent
            // transition snapshot: the latter is maintained incrementally and
            // may still contain undefined pixels from an older partial-damage
            // back buffer. A stale GL scissor must not clip this full copy.
            let scissor_enabled = self.gl.is_enabled(glow::SCISSOR_TEST);
            if scissor_enabled {
                self.gl.disable(glow::SCISSOR_TEST);
            }
            self.gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
            self.gl
                .bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(freeze_fbo));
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
                glow::NEAREST,
            );
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            self.gl
                .viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
            if scissor_enabled {
                self.gl.enable(glow::SCISSOR_TEST);
            }
        }
        self.screenshot_freeze_pending = false;
    }

    fn render_screenshot_freeze(&self, projection: &[f32; 16]) {
        let Some((_, texture)) = self.screenshot_freeze_fbo else {
            return;
        };
        unsafe {
            let scissor_enabled = self.gl.is_enabled(glow::SCISSOR_TEST);
            let blend_enabled = self.gl.is_enabled(glow::BLEND);
            if scissor_enabled {
                self.gl.disable(glow::SCISSOR_TEST);
            }
            // This texture is the already-composited final scene. Replace the
            // live scene exactly instead of interpreting its stored alpha as
            // another translucent layer.
            if blend_enabled {
                self.gl.disable(glow::BLEND);
            }
            self.gl.use_program(Some(self.transition_program));
            self.gl.uniform_matrix_4_f32_slice(
                self.transition_uniforms.projection.as_ref(),
                false,
                projection,
            );
            self.gl
                .uniform_1_i32(self.transition_uniforms.texture.as_ref(), 0);
            self.gl.uniform_4_f32(
                self.transition_uniforms.rect.as_ref(),
                0.0,
                0.0,
                self.screen_w as f32,
                self.screen_h as f32,
            );
            self.gl
                .uniform_1_f32(self.transition_uniforms.opacity.as_ref(), 1.0);
            self.gl.uniform_4_f32(
                self.transition_uniforms.uv_rect.as_ref(),
                0.0,
                0.0,
                1.0,
                1.0,
            );
            self.gl.active_texture(glow::TEXTURE0);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            self.gl.bind_vertex_array(Some(self.quad_vao));
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            self.gl.bind_vertex_array(None);
            self.gl.bind_texture(glow::TEXTURE_2D, None);
            self.gl.use_program(None);
            if blend_enabled {
                self.gl.enable(glow::BLEND);
            }
            if scissor_enabled {
                self.gl.enable(glow::SCISSOR_TEST);
            }
        }
    }

    // =====================================================================
    // Tag-switch slide transition
    // =====================================================================

    /// Called just before a tag switch. Crops the compositor-owned copy of the
    /// last successfully presented scene into a monitor-sized transition
    /// texture so `render_frame` can animate the old scene out.
    ///
    /// A platform back buffer is deliberately never read here: after
    /// SwapBuffers its contents are undefined, while waiting for the next
    /// render would capture the already-switched tag.
    /// `mon_rect` is (x, y, w, h) of the monitor where the switch happens.
    pub(crate) fn notify_tag_switch(
        &mut self,
        duration: std::time::Duration,
        direction: i32,
        exclude_top: u32,
        mon_rect: (i32, i32, u32, u32),
    ) {
        self.workspace_swipe = None;
        // Ensure the selected graphics context is current.
        if !self.context_current {
            if let Err(error) = self.graphics.make_current() {
                log::error!(
                    "{}: {error}",
                    self.renderer_ctx("transition: make context current")
                );
                return;
            }
            self.context_current = true;
        }

        let (mon_x, mon_y, mon_w, mon_h) = mon_rect;
        let mon_w = mon_w.max(1);
        let mon_h = mon_h.max(1);
        if full_output_copy_extent(mon_w, mon_h).is_none() {
            self.transition_start = None;
            self.retire_transition_targets();
            self.force_full_redraw();
            log::warn!(
                "compositor: tag-switch transition skipped (monitor dimensions overflow GL)"
            );
            return;
        }

        let Some(source_fbo) = self.presented_scene_fbo.as_ref().and_then(|(fbo, _)| {
            self.presented_scene_status
                .is_usable(self.screen_w, self.screen_h)
                .then_some(*fbo)
        }) else {
            // This is expected before the compositor's first successful
            // frame, after a resize, or after a failed swap. Switch tags
            // immediately instead of animating undefined/stale pixels.
            self.transition_start = None;
            self.retire_transition_targets();
            self.force_full_redraw();
            log::debug!(
                "compositor: tag-switch transition skipped (no stable presented-scene snapshot)"
            );
            return;
        };

        // Recreate FBOs if monitor size changed
        let size_changed = self.transition_fbo.as_ref().map_or(true, |_| {
            self.transition_mon_w != mon_w || self.transition_mon_h != mon_h
        });
        if size_changed {
            if let Some((fbo, tex)) = self.transition_fbo.take() {
                unsafe {
                    self.gl.delete_framebuffer(fbo);
                    self.gl.delete_texture(tex);
                }
            }
            if let Some((fbo, tex)) = self.transition_new_fbo.take() {
                unsafe {
                    self.gl.delete_framebuffer(fbo);
                    self.gl.delete_texture(tex);
                }
            }
        }

        // Create snapshot FBO at monitor size
        if self.transition_fbo.is_none() {
            match unsafe { Self::create_scene_fbo(&self.gl, mon_w, mon_h) } {
                Ok(target) => self.transition_fbo = Some(target),
                Err(error) => {
                    self.transition_start = None;
                    self.retire_transition_targets();
                    self.force_full_redraw();
                    log::warn!(
                        "{}: {error}",
                        self.renderer_ctx("transition: allocate target FBO")
                    );
                    return;
                }
            }
        }

        // Create new-scene FBO for modes that need both old and new textures
        let needs_new_fbo = self.transition_mode.needs_new_scene_fbo();
        if needs_new_fbo && self.transition_new_fbo.is_none() {
            match unsafe { Self::create_scene_fbo(&self.gl, mon_w, mon_h) } {
                Ok(target) => self.transition_new_fbo = Some(target),
                Err(error) => {
                    self.transition_start = None;
                    self.retire_transition_targets();
                    self.force_full_redraw();
                    log::warn!(
                        "{}: {error}",
                        self.renderer_ctx("transition: allocate secondary target FBO")
                    );
                    return;
                }
            }
        }

        // Store monitor rect for rendering
        self.transition_mon_x = mon_x;
        self.transition_mon_y = mon_y;
        self.transition_mon_w = mon_w;
        self.transition_mon_h = mon_h;

        if let Some((snap_fbo, snap_tex)) = &self.transition_fbo {
            let snap_fbo = *snap_fbo;
            let snap_tex = *snap_tex;
            self.transition_exclude_top = exclude_top.min(mon_h.saturating_sub(1));
            if !self.capture_transition_scene_from(
                Some(source_fbo),
                snap_fbo,
                mon_x,
                mon_y,
                mon_w,
                mon_h,
            ) {
                self.transition_start = None;
                self.retire_transition_targets();
                self.force_full_redraw();
                log::warn!(
                    "compositor: tag-switch transition skipped (monitor outside stable snapshot)"
                );
                return;
            }
            self.build_transition_mipmaps(snap_tex);
            self.transition_start = Some(std::time::Instant::now());
            // Solid-object modes need more time than a flat wipe to read.
            self.transition_duration = self.transition_mode.stretch_duration(duration);
            self.transition_new_ready = false;
            self.transition_direction = if direction >= 0 { 1.0 } else { -1.0 };
            // Tag switch can radically change visible scene; force a full redraw
            // to avoid stale pixels from partial-damage scissor regions.
            self.damage_tracker.mark_all_dirty();
            self.dirty_region_tracker.mark_all_dirty(); // P5C: Sync rect tracker
            self.needs_render = true;
            log::debug!(
                "compositor: tag-switch slide transition started ({:?}, dir={}, mon={}x{}+{}+{})",
                duration,
                direction,
                mon_w,
                mon_h,
                mon_x,
                mon_y,
            );
        }
    }

    pub(super) fn capture_transition_scene(
        &self,
        dst_fbo: glow::Framebuffer,
        mon_x: i32,
        mon_y: i32,
        mon_w: u32,
        mon_h: u32,
    ) -> bool {
        self.capture_transition_scene_from(None, dst_fbo, mon_x, mon_y, mon_w, mon_h)
    }

    pub(super) fn capture_transition_scene_from(
        &self,
        source_fbo: Option<glow::Framebuffer>,
        dst_fbo: glow::Framebuffer,
        mon_x: i32,
        mon_y: i32,
        mon_w: u32,
        mon_h: u32,
    ) -> bool {
        let exclude_top = self.transition_exclude_top.min(mon_h);
        let Some(plan) = transition_capture_plan(
            self.screen_w,
            self.screen_h,
            mon_x,
            mon_y,
            mon_w,
            mon_h,
            exclude_top,
        ) else {
            return false;
        };

        unsafe {
            let scissor_enabled = self.gl.is_enabled(glow::SCISSOR_TEST);
            if scissor_enabled {
                self.gl.disable(glow::SCISSOR_TEST);
            }
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(dst_fbo));
            self.gl.viewport(0, 0, mon_w as i32, mon_h as i32);
            self.gl.clear_color(0.0, 0.0, 0.0, 0.0);
            self.gl.clear(glow::COLOR_BUFFER_BIT);
            self.gl.clear_color(0.0, 0.0, 0.0, 1.0);

            self.gl.bind_framebuffer(glow::READ_FRAMEBUFFER, source_fbo);
            self.gl
                .bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(dst_fbo));
            self.gl.blit_framebuffer(
                plan.src.0,
                plan.src.1,
                plan.src.2,
                plan.src.3,
                plan.dst.0,
                plan.dst.1,
                plan.dst.2,
                plan.dst.3,
                glow::COLOR_BUFFER_BIT,
                glow::NEAREST,
            );

            self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            self.gl
                .viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
            if scissor_enabled {
                self.gl.enable(glow::SCISSOR_TEST);
            }
        }
        true
    }

    pub(super) fn retire_transition_targets(&mut self) {
        if let Some((fbo, texture)) = self.transition_fbo.take() {
            unsafe {
                self.gl.delete_framebuffer(fbo);
                self.gl.delete_texture(texture);
            }
        }
        if let Some((fbo, texture)) = self.transition_new_fbo.take() {
            unsafe {
                self.gl.delete_framebuffer(fbo);
                self.gl.delete_texture(texture);
            }
        }
    }

    /// Delete the persistent last-presented target and invalidate its metadata.
    /// Used on output resize and compositor teardown.
    pub(super) fn retire_presented_scene_snapshot(&mut self) {
        if let Some((fbo, texture)) = self.presented_scene_fbo.take() {
            unsafe {
                self.gl.delete_framebuffer(fbo);
                self.gl.delete_texture(texture);
            }
        }
        self.presented_scene_status.reset();
    }

    /// Synchronize the final default framebuffer into a stable compositor
    /// texture. The first/invalid frame copies the complete repaired output;
    /// subsequent partial-damage frames only copy their repair rectangle.
    ///
    /// The caller only commits validity after the following buffer swap
    /// succeeds. A failed swap must invalidate the overwritten candidate.
    fn capture_presented_scene_candidate(&mut self, repair_scissor: Option<GlScissor>) -> bool {
        if self.transition_mode == TransitionMode::None {
            self.retire_presented_scene_snapshot();
            return false;
        }
        let Some((width, height)) = full_output_copy_extent(self.screen_w, self.screen_h) else {
            self.presented_scene_status.invalidate();
            return false;
        };

        let snapshot_usable = self.presented_scene_fbo.is_some()
            && self
                .presented_scene_status
                .is_usable(self.screen_w, self.screen_h);
        let copy_plan = presented_scene_copy_plan(
            true,
            snapshot_usable,
            repair_scissor,
            self.screen_w,
            self.screen_h,
        );
        if copy_plan == PresentedSceneCopyPlan::Disabled {
            self.retire_presented_scene_snapshot();
            return false;
        }

        if self.presented_scene_fbo.is_some()
            && !self
                .presented_scene_status
                .has_dimensions(self.screen_w, self.screen_h)
        {
            self.retire_presented_scene_snapshot();
        }

        if self.presented_scene_fbo.is_none() {
            // The drawable precision does not change between frames. After one
            // allocation failure, use the no-transition fallback until the
            // effect is disabled or the output is resized instead of
            // allocating and logging at refresh rate.
            if self
                .presented_scene_status
                .allocation_failed_for(self.screen_w, self.screen_h)
            {
                return false;
            }
            match unsafe {
                super::pipeline::create_presented_scene_target(
                    &self.gl,
                    self.screen_w,
                    self.screen_h,
                )
            } {
                Ok(target) => {
                    self.presented_scene_fbo = Some(target);
                    self.presented_scene_status
                        .record_allocation(self.screen_w, self.screen_h);
                }
                Err(error) => {
                    self.presented_scene_status
                        .record_allocation_failure(self.screen_w, self.screen_h);
                    log::warn!(
                        "{}: {error}",
                        self.renderer_ctx("presented-scene: allocate snapshot FBO")
                    );
                    return false;
                }
            }
        }

        let Some((dst_fbo, _)) = self.presented_scene_fbo else {
            self.presented_scene_status.invalidate();
            return false;
        };
        let copy_rect = match copy_plan {
            PresentedSceneCopyPlan::Disabled => unreachable!(),
            PresentedSceneCopyPlan::Full => (0, 0, width, height),
            PresentedSceneCopyPlan::Region(region) => region,
        };

        unsafe {
            super::pipeline::copy_presented_scene(&self.gl, dst_fbo, copy_rect);
        }
        true
    }

    pub(crate) fn force_full_redraw(&mut self) {
        self.damage_tracker.mark_all_dirty();
        self.dirty_region_tracker.mark_all_dirty();
        self.needs_render = true;
    }

    /// The X server may need focus reasserted after a grab even when the
    /// compositor already shows the right active client. Leave unrelated
    /// damage and animation deadlines intact in that case.
    pub(crate) fn redraw_for_focus(&mut self, focused: Option<u32>) {
        if focused.is_none()
            || focused != self.last_swapped_focus
            || self.unredirected_window.is_some()
        {
            self.force_full_redraw();
        }
    }

    pub(crate) fn ensure_scene_windows_tracked(
        &mut self,
        scene: &[(u32, i32, i32, u32, u32)],
        root: u32,
        original_scene_len: usize,
    ) {
        let backend_label = self.conn.backend_name();
        if original_scene_len != 0 && scene.is_empty() {
            log::warn!(
                "[{backend_label} compositor] scene has {original_scene_len} entries but x11_scene is empty (ID lookup failed)"
            );
        }

        for &(x11w, x, y, w, h) in scene {
            if !self.has_window(x11w) && x11w != root {
                log::info!(
                    "[{backend_label} compositor] lazily adding untracked window 0x{:x} {}x{} at ({},{})",
                    x11w,
                    w,
                    h,
                    x,
                    y
                );
                self.add_window(x11w, x, y, w, h);
            }
        }
    }

    // =====================================================================
    // Feature 11: Debug HUD toggle
    // =====================================================================
    pub(crate) fn set_transition_mode(&mut self, mode: &str) {
        let mode = TransitionMode::from_name_or_none(mode);
        if self.transition_mode != mode {
            self.transition_mode = mode;
            if mode == TransitionMode::None {
                self.transition_start = None;
            }
            if mode == TransitionMode::None
                && (self.presented_scene_fbo.is_some()
                    || self.transition_fbo.is_some()
                    || self.transition_new_fbo.is_some())
            {
                if !self.context_current {
                    match self.graphics.make_current() {
                        Ok(()) => self.context_current = true,
                        Err(error) => log::warn!(
                            "{}: deferring snapshot cleanup: {error}",
                            self.renderer_ctx("transition cleanup: make context current")
                        ),
                    }
                }
                if self.context_current {
                    self.retire_presented_scene_snapshot();
                    self.retire_transition_targets();
                } else {
                    self.presented_scene_status.invalidate();
                }
            }
            self.needs_render = true;
        }
    }

    pub(crate) fn set_debug_hud(&mut self, enabled: bool) {
        if self.debug_hud != enabled {
            // Toggling forgets the card's geometry, so showing it again
            // springs it out of the bar rather than resuming mid-open.
            self.hud_island.close();
        }
        self.debug_hud = enabled;
        self.needs_render = true;
    }

    pub(crate) fn set_debug_hud_extended(&mut self, enabled: bool) {
        self.debug_hud_extended = enabled;
        self.frame_profiler.set_enabled(enabled);
        self.needs_render = true;
    }

    #[allow(dead_code)]
    pub(crate) fn debug_hud_enabled(&self) -> bool {
        self.debug_hud
    }

    pub(crate) fn frame_stats_fps(&self) -> f32 {
        self.frame_stats.fps(std::time::Instant::now())
    }

    pub(crate) fn get_metrics(&self) -> crate::backend::api::CompositorMetrics {
        let (avg_frame_time, min_frame_time, max_frame_time) =
            self.frame_stats.interval_summary_ms();

        let blur_hit_rate =
            if self.frame_stats.blur_cache_hits + self.frame_stats.blur_cache_misses > 0 {
                100.0 * self.frame_stats.blur_cache_hits as f32
                    / (self.frame_stats.blur_cache_hits + self.frame_stats.blur_cache_misses) as f32
            } else {
                0.0
            };

        let temporal_blur_reuse_rate = if self.temporal_blur_total_count > 0 {
            100.0 * self.temporal_blur_reuse_count as f32 / self.temporal_blur_total_count as f32
        } else {
            0.0
        };

        let dirty_tiles_count = self.damage_tracker.dirty_tile_count();
        let dirty_fraction = self.damage_tracker.dirty_fraction();

        let latency_stats = self.compute_latency_stats();
        let (_, _, frame_time_p95_ms, frame_time_p99_ms) =
            super::latency::latency_stats(self.frame_stats.frame_times_ms.iter().copied());

        let texture_memory_bytes = self.windows.values().fold(0u64, |acc, window| {
            let (w, h) = (window.w as u64, window.h as u64);
            // RGBA8 estimate for live client textures; matches the Wayland metric.
            acc.saturating_add(w.saturating_mul(h).saturating_mul(4))
        });

        crate::backend::api::CompositorMetrics {
            renderer_api: self.graphics.api_name().to_string(),
            fps: self.frame_stats_fps(),
            frame_count: self.frame_stats.frame_count,
            avg_frame_time_ms: avg_frame_time,
            max_frame_time_ms: max_frame_time,
            min_frame_time_ms: min_frame_time,
            frame_time_p95_ms,
            frame_time_p99_ms,
            gpu_load_percent: self.frame_stats.work_percent(),
            cpu_load_percent: self.sys_stats.cpu_pct().clamp(0.0, 100.0) as u32,
            draw_calls: self.last_draw_calls,
            texture_memory_bytes,
            blur_cache_hits: self.frame_stats.blur_cache_hits,
            blur_cache_misses: self.frame_stats.blur_cache_misses,
            blur_cache_hit_rate: blur_hit_rate,
            temporal_blur_reuse_count: self.temporal_blur_reuse_count,
            temporal_blur_total_count: self.temporal_blur_total_count,
            temporal_blur_reuse_rate,
            dirty_regions_count: dirty_tiles_count,
            dirty_fraction_percent: dirty_fraction * 100.0,
            window_count: self.windows.len(),
            blur_quality: format!("{:?}", self.blur_quality),
            // `vrr_enabled` is the configured intent and `vrr_active` is what
            // the hardware ran, and one IPC payload cannot mean two different
            // things depending on which backend answered it. `self.vrr_active`
            // is neither: it is "the focused window's class looks like a game",
            // a hint X11 has no way to check against the display. Reporting it as the
            // hardware state is what made the two backends disagree.
            vrr_enabled: crate::config::CONFIG.load().behavior().vrr_enabled,
            // X11 has no equivalent of the KMS `VRR_ENABLED` the wayland-udev
            // backend reads back per presented frame, so there is nothing
            // honest to report but "not observed".
            vrr_active: false,
            current_refresh_rate: self.frame_clock.hz,
            input_latency_measurement: Some(super::benchmark::X11_POINTER_TO_SWAP_RETURN.into()),
            input_latency_samples: self.frame_stats.pointer_latency.len() as u32,
            input_latency_avg_ms: latency_stats.0,
            input_latency_p50_ms: latency_stats.1,
            input_latency_p95_ms: latency_stats.2,
            input_latency_p99_ms: latency_stats.3,
            // Phase 2-3: Optimization statistics
            direct_scanout_active: self.direct_scanout_mgr.is_active(),
            direct_scanout_count: self.direct_scanout_mgr.stats().scanout_count,
            direct_scanout_bypass_time_ms: self.direct_scanout_mgr.stats().total_bypass_time_ms,
            gl_state_changes_avoided: self.last_gl_state_changes_avoided,
            profiling_enabled: self.frame_profiler.is_enabled(),
            dirty_region_merge_count: self.dirty_region_tracker.merge_count() as usize,
        }
    }

    /// Rasterize the four HUD text sections — title, state chip, stat labels,
    /// stat values — each in its own tone. Skips the upload entirely when
    /// nothing in the HUD changed since the previous frame.
    pub(super) fn update_hud_textures(&mut self, title: &str, chip: &str, rows: &hud::HudRows) {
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
            unsafe {
                if let Some((old, _, _)) = self.hud_textures[slot].take() {
                    self.gl.delete_texture(old);
                }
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
            unsafe {
                if let Ok(tex) = self.gl.create_texture() {
                    self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                    self.gl.tex_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        glow::RGBA8 as i32,
                        w as i32,
                        h as i32,
                        0,
                        glow::RGBA,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(&pixels)),
                    );
                    for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                        self.gl
                            .tex_parameter_i32(glow::TEXTURE_2D, filter, glow::LINEAR as i32);
                    }
                    for wrap in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                        self.gl.tex_parameter_i32(
                            glow::TEXTURE_2D,
                            wrap,
                            glow::CLAMP_TO_EDGE as i32,
                        );
                    }
                    self.gl.bind_texture(glow::TEXTURE_2D, None);
                    self.hud_textures[slot] = Some((tex, w, h));
                }
            }
        }
        self.hud_text_cache = cache_key;
    }

    /// Draw the HUD card: shadow, surface, state chip, frame-rate meter, and
    /// the two-tone stat columns, in the active theme's tones.
    fn render_debug_hud_card(&mut self, proj: &[f32; 16], meter: f32, tone: [f32; 4]) {
        let ui = ui_theme::palette();
        self.ensure_glass_backdrop(ui);
        let dims = |slot: usize| -> (f32, f32) {
            self.hud_textures[slot]
                .map(|(_, w, h)| (w as f32, h as f32))
                .unwrap_or((0.0, 0.0))
        };
        let dock = self.island_dock();
        let natural = hud::HudLayout::docked(ui, &dock, dims(0), dims(1), dims(2), dims(3), meter);
        let motion_enabled = crate::config::CONFIG.load().motion_enabled();
        let (card_w, card_h) = self.hud_island.advance_with_motion(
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
        let [cx, cy, cw, ch] = dock.contained_rect(card_w, card_h, 0.0);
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
        let opened = (card_w / natural.card.2.max(1.0)).clamp(0.0, 1.0);
        let content_a = opened * opened;

        unsafe {
            self.gl.bind_vertex_array(Some(self.quad_vao));

            // No ambient shadow: the card's top edge is flush with the bar, and
            // a shadow spreading up over it is the seam the dock removes.
            // Card surface, then chip and meter on the rounded-fill path.
            self.ui_fill_island(proj, ui, cx, cy, cw, ch, radius, radius_top, ui.card, 1.0);
            if layout.chip_pill.2 > 0.0 {
                let (px, py, pw, ph) = layout.chip_pill;
                self.sysui_fill_rounded(
                    px,
                    py,
                    pw,
                    ph,
                    ui.chip_radius_for(ph),
                    UiPalette::faded(ui.chip, content_a),
                );
            }
            let (tx, ty, tw, th) = layout.meter_track;
            self.sysui_fill_rounded(
                tx,
                ty,
                tw,
                th,
                th * 0.5,
                UiPalette::faded(ui.track, content_a),
            );
            let (fx, fy, fw, fh) = layout.meter_fill;
            self.sysui_fill_rounded(fx, fy, fw, fh, fh * 0.5, UiPalette::faded(tone, content_a));

            // The ring is a circular rounded rect, so a theme whose surfaces are
            // squircles asks for none of it and relies on the shader's own rim.
            if ui.ring_alpha > 0.0 {
                // Hairline accent ring, matching the focused window's gradient.
                self.gl.use_program(Some(self.gradient_border_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.gradient_border_uniforms.projection.as_ref(),
                    false,
                    proj,
                );
                let ring = ui.ring_width;
                let [ar, ag, ab, aa] = self.border_gradient_color_a;
                let [br, bg, bb, ba] = self.border_gradient_color_b;
                self.gl
                    .uniform_1_f32(self.gradient_border_uniforms.border_width.as_ref(), ring);
                self.gl.uniform_4_f32(
                    self.gradient_border_uniforms.color_a.as_ref(),
                    ar,
                    ag,
                    ab,
                    aa * ui.ring_alpha,
                );
                self.gl.uniform_4_f32(
                    self.gradient_border_uniforms.color_b.as_ref(),
                    br,
                    bg,
                    bb,
                    ba * ui.ring_alpha,
                );
                self.gl.uniform_1_f32(
                    self.gradient_border_uniforms.gradient_angle.as_ref(),
                    self.border_gradient_angle.to_radians(),
                );
                let ring_top = if radius_top > 0.0 {
                    radius_top + ring
                } else {
                    0.0
                };
                self.set_gradient_border_radii(radius + ring, ring_top);
                self.gl.uniform_2_f32(
                    self.gradient_border_uniforms.size.as_ref(),
                    cw + 2.0 * ring,
                    ch + 2.0 * ring,
                );
                self.gl.uniform_4_f32(
                    self.gradient_border_uniforms.rect.as_ref(),
                    cx - ring,
                    cy - ring,
                    cw + 2.0 * ring,
                    ch + 2.0 * ring,
                );
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }

            // Text sections.
            self.gl.use_program(Some(self.hud_text_program));
            self.gl.uniform_matrix_4_f32_slice(
                self.hud_text_uniforms.projection.as_ref(),
                false,
                proj,
            );
            self.gl
                .uniform_1_i32(self.hud_text_uniforms.texture.as_ref(), 0);
            self.gl
                .uniform_1_f32(self.hud_text_uniforms.opacity.as_ref(), content_a);
            self.gl.active_texture(glow::TEXTURE0);
            let positions = [layout.title, layout.chip_text, layout.labels, layout.values];
            for (slot, (_px, _py)) in positions.into_iter().enumerate() {
                let Some((tex, w, h)) = self.hud_textures[slot] else {
                    continue;
                };
                let Some([px, py, tw, th]) = layout.text_quad(slot, w as f32, h as f32) else {
                    continue;
                };
                self.gl
                    .uniform_4_f32(self.hud_text_uniforms.rect.as_ref(), px, py, tw, th);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }

            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
    }

    /// Upload the shared system-panel sections when their contents change.
    fn update_system_ui_textures(&mut self, overlay: &crate::backend::api::SystemUiOverlay) {
        if !self.sysui_text_dirty
            && !self.sysui_detail_dirty
            && !self.sysui_query.needs_scroll(overlay)
        {
            return;
        }
        let viewport = overlay.effective_viewport(self.screen_w as i32, self.screen_h as i32);
        let sections = panel_text::updates(
            overlay,
            viewport,
            1.0,
            self.system_ui_row_icons.as_deref(),
            |path| self.system_ui_row_icon_cache.get(path).is_some(),
            (self.sysui_text_dirty, self.sysui_detail_dirty),
            &mut self.sysui_query,
        );
        for (slot, (pixels, w, h)) in sections {
            unsafe {
                if let Some((old, _, _)) = self.sysui_textures[slot].take() {
                    self.gl.delete_texture(old);
                }
            }
            if w == 0 || h == 0 {
                continue;
            }
            unsafe {
                if let Ok(tex) = self.gl.create_texture() {
                    self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                    self.gl.tex_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        glow::RGBA8 as i32,
                        w as i32,
                        h as i32,
                        0,
                        glow::RGBA,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(&pixels)),
                    );
                    for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                        self.gl
                            .tex_parameter_i32(glow::TEXTURE_2D, filter, glow::LINEAR as i32);
                    }
                    self.gl.bind_texture(glow::TEXTURE_2D, None);
                    self.sysui_textures[slot] = Some((tex, w, h));
                }
            }
        }
        self.sysui_text_dirty = false;
        self.sysui_detail_dirty = false;
    }

    /// Capture a blurred copy of the frame for the frosted-glass panels to
    /// sample.
    ///
    /// Runs against the default framebuffer, i.e. the fully composited scene
    /// including post-processing, so the glass shows the desktop as the user
    /// sees it. A missing blur chain (no GL memory, or a driver that refused
    /// the FBOs) leaves the backdrop unset and the panels fall back to flat
    /// translucent fills.
    pub(super) fn capture_glass_backdrop(&mut self, palette: &UiPalette) {
        let Some(glass) = palette.glass else {
            self.glass_backdrop = None;
            return;
        };
        if self.blur_fbos.is_empty() || self.scene_fbo.is_none() {
            self.glass_backdrop = None;
            return;
        }
        let levels = (glass.blur_levels as usize).clamp(1, self.blur_fbos.len());
        // A partial-redraw frame leaves the repair scissor armed, and both the
        // capture blit and the filter passes obey it. Clipping them would feed
        // the card stale texels wherever its blur kernel reaches outside the
        // repair region, so the whole screen is captured either way.
        let scissor = unsafe { self.gl.is_enabled(glow::SCISSOR_TEST) };
        if scissor {
            unsafe { self.gl.disable(glow::SCISSOR_TEST) };
        }
        let blurred = self.run_blur_passes_from_fbo(None, levels);
        self.glass_backdrop = blurred.map(|texture| self.store_glass_backdrop(texture));
        if scissor {
            unsafe { self.gl.enable(glow::SCISSOR_TEST) };
        }
    }

    /// Copy a blurred frame into the owned backdrop cache and return the
    /// texture the panels should sample.
    ///
    /// `blur_fbos[0]` is shared with the per-window backdrop blur, which
    /// rewrites it on the next frame. The copy is what lets a capture outlive
    /// the frame it was taken in. Falls back to the source texture when the
    /// cache could not be allocated — an aliased backdrop for this frame still
    /// beats no glass.
    fn store_glass_backdrop(&mut self, blurred: glow::Texture) -> glow::Texture {
        let Some(level) = self.blur_fbos.first() else {
            return blurred;
        };
        let (source_fbo, width, height) = (level.fbo, level.w, level.h);
        let cache = match self.glass_backdrop_cache {
            Some(cache) => cache,
            None => match unsafe { Self::create_scene_fbo(&self.gl, width, height) } {
                Ok(cache) => {
                    self.glass_backdrop_cache = Some(cache);
                    cache
                }
                Err(_) => return blurred,
            },
        };
        unsafe {
            self.gl
                .bind_framebuffer(glow::READ_FRAMEBUFFER, Some(source_fbo));
            self.gl
                .bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(cache.0));
            self.gl.blit_framebuffer(
                0,
                0,
                width as i32,
                height as i32,
                0,
                0,
                width as i32,
                height as i32,
                glow::COLOR_BUFFER_BIT,
                glow::NEAREST,
            );
            self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        }
        cache.1
    }

    /// Drop the captured backdrop. The next panel that needs one recaptures;
    /// the storage itself is kept for reuse.
    pub(super) fn invalidate_glass_backdrop(&mut self) {
        self.glass_backdrop = None;
    }

    /// Capture the backdrop unless this frame already has one. Panels drawn
    /// back to back share a single capture: re-blurring the whole screen per
    /// card would cost more than the parallax it buys, and the only thing the
    /// later cards miss is the earlier cards themselves.
    pub(super) fn ensure_glass_backdrop(&mut self, palette: &UiPalette) {
        if self.glass_backdrop.is_none() {
            self.capture_glass_backdrop(palette);
        }
    }

    /// Draw one frosted-glass surface. Binds its own program, so callers that
    /// follow up with flat fills must re-bind the border program afterwards.
    ///
    /// `tint` is the palette's surface entry (RGB veil + coverage) and `alpha`
    /// the caller's fade envelope.
    #[allow(clippy::too_many_arguments)]
    unsafe fn glass_fill_rounded(
        &self,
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
        bar_frost: bool,
    ) {
        let Some(backdrop) = self.glass_backdrop else {
            return;
        };
        // The backdrop was corrected with the desktop. Only the new
        // tint and rim need that projection. Applying it to the finished
        // surface would shift the blurred client colours a second time.
        let mut tint = tint;
        let mut rim = params.rim_tint;
        if self.panel_colors_active && self.colorblind_mode != 0 {
            let [r, g, b, a] = tint;
            let [r, g, b] = correct_panel_rgb([r, g, b], self.colorblind_mode);
            tint = [r, g, b, a];
            rim = correct_panel_rgb(rim, self.colorblind_mode);
        }
        unsafe {
            let u = &self.glass_uniforms;
            self.gl.use_program(Some(self.glass_program));
            self.gl
                .uniform_matrix_4_f32_slice(u.projection.as_ref(), false, proj);
            self.gl.active_texture(glow::TEXTURE0);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(backdrop));
            self.gl.uniform_1_i32(u.backdrop.as_ref(), 0);
            self.gl.uniform_2_f32(
                u.screen_size.as_ref(),
                self.screen_w as f32,
                self.screen_h as f32,
            );
            self.gl
                .uniform_4_f32(u.tint.as_ref(), tint[0], tint[1], tint[2], tint[3]);
            self.gl.uniform_2_f32(u.size.as_ref(), w, h);
            self.gl.uniform_1_f32(u.radius.as_ref(), r);
            self.gl.uniform_1_f32(u.radius_top.as_ref(), r_top);
            self.gl
                .uniform_1_f32(u.corner_exp.as_ref(), params.corner_exponent);
            self.gl
                .uniform_1_f32(u.saturation.as_ref(), params.saturation);
            self.gl
                .uniform_1_f32(u.luminance.as_ref(), params.luminance);
            self.gl
                .uniform_1_f32(u.bevel_width.as_ref(), params.bevel_width);
            self.gl
                .uniform_1_f32(u.refraction.as_ref(), params.refraction);
            self.gl
                .uniform_1_f32(u.rim_width.as_ref(), params.rim_width);
            self.gl
                .uniform_1_f32(u.rim_intensity.as_ref(), params.rim_intensity);
            self.gl
                .uniform_3_f32(u.rim_tint.as_ref(), rim[0], rim[1], rim[2]);
            self.gl.uniform_1_f32(u.sheen.as_ref(), params.sheen);
            self.gl
                .uniform_1_f32(u.edge_shade.as_ref(), params.edge_shade);
            self.gl
                .uniform_1_f32(u.bar_frost.as_ref(), if bar_frost { 1.0 } else { 0.0 });
            self.gl.uniform_1_f32(u.grain.as_ref(), params.grain);
            self.gl
                .uniform_1_f32(u.alpha.as_ref(), alpha.clamp(0.0, 1.0));
            self.gl.uniform_4_f32(u.rect.as_ref(), x, y, w, h);
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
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
        proj: &[f32; 16],
        palette: &UiPalette,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        r: f32,
        surface: [f32; 4],
        alpha: f32,
    ) {
        unsafe { self.ui_fill_island(proj, palette, x, y, w, h, r, r, surface, alpha) }
    }

    /// As [`Self::ui_fill_surface`], but the top two corners take their own
    /// radius. A docked panel passes zero so it merges with the bar above it.
    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn ui_fill_island(
        &self,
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
    ) {
        let surface = palette.readable_surface_fill(surface, false, self.glass_backdrop.is_some());
        unsafe {
            let drew_glass = match palette.glass {
                Some(params) if self.glass_backdrop.is_some() => {
                    self.glass_fill_rounded(
                        proj, x, y, w, h, r, r_top, surface, alpha, &params, false,
                    );
                    true
                }
                _ => false,
            };
            self.gl.use_program(Some(self.border_program));
            self.gl.uniform_matrix_4_f32_slice(
                self.border_uniforms.projection.as_ref(),
                false,
                proj,
            );
            if !drew_glass {
                self.sysui_fill_island(x, y, w, h, r, r_top, UiPalette::faded(surface, alpha));
            }
        }
    }

    /// Where the compositor's own panels dock: under the status bar.
    ///
    /// The bar is found by class among the tracked windows rather than tracked
    /// separately, because that is already how every other feature identifies
    /// it. A bar that is hidden, unmapped, or on another output leaves the
    /// panels hanging from the top of the screen instead.
    fn island_dock(&self) -> IslandDock {
        self.island_dock_in([0.0, 0.0, self.screen_w as f32, self.screen_h as f32])
    }

    fn island_dock_in(&self, viewport: [f32; 4]) -> IslandDock {
        let cfg = crate::config::CONFIG.load();
        let bar_name = cfg.status_bar_name();
        let bar = self
            .windows
            .values()
            .filter(|wt| {
                !bar_name.is_empty()
                    && (wt.class_name == bar_name || wt.class_name.contains(bar_name))
                    && wt.w > 0
                    && wt.h > 0
            })
            .filter_map(|wt| {
                clip_bar_to_viewport(
                    [wt.x as f32, wt.y as f32, wt.w as f32, wt.h as f32],
                    viewport,
                )
            })
            // Only bars intersecting this output remain. Prefer its topmost
            // segment if a client exposed more than one dock-like surface.
            .min_by(|left, right| left[1].total_cmp(&right[1]));
        IslandDock::for_bar(bar, viewport)
    }

    /// Set the gradient-ring program's corner radii, the top two separately,
    /// so a ring around a docked panel follows its squared top corners.
    pub(super) fn set_gradient_border_radii(&self, bottom: f32, top: f32) {
        unsafe {
            self.gl
                .uniform_1_f32(self.gradient_border_uniforms.radius.as_ref(), bottom);
            self.gl
                .uniform_1_f32(self.gradient_border_uniforms.radius_top.as_ref(), top);
        }
    }

    /// Set the border program's corner radii, the top two separately.
    ///
    /// Every write goes through here. An unwritten uniform location reads back
    /// as zero, so a call site that set only `u_radius` would silently square
    /// the top corners of whatever it drew — window borders included.
    pub(super) fn set_border_radii(&self, bottom: f32, top: f32) {
        unsafe {
            self.gl
                .uniform_1_f32(self.border_uniforms.radius.as_ref(), bottom);
            self.gl
                .uniform_1_f32(self.border_uniforms.radius_top.as_ref(), top);
        }
    }

    /// Filled rounded rectangle through the border program (a border wider
    /// than the rect fills it). The program and projection must be bound.
    unsafe fn sysui_apply_list_clip(
        &self,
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
                self.gl.enable(glow::SCISSOR_TEST);
                self.gl.scissor(x, y, w, h);
            } else {
                self.gl
                    .scissor(previous[0], previous[1], previous[2], previous[3]);
                if previous_enabled {
                    self.gl.enable(glow::SCISSOR_TEST);
                } else {
                    self.gl.disable(glow::SCISSOR_TEST);
                }
            }
        }
    }

    /// The border program and panel projection must already be bound.
    pub(super) unsafe fn paint_panel_control(&self, control: panel::Control) {
        unsafe {
            let [x, y, w, h] = control.rect;
            self.sysui_fill_rounded(x, y, w, h, control.radius, control.fill);
            if let Some(stroke) = control.stroke {
                self.sysui_stroke_rounded(x, y, w, h, control.radius, 1.0, stroke);
            }
        }
    }

    pub(super) unsafe fn sysui_fill_rounded(
        &self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        r: f32,
        color: [f32; 4],
    ) {
        unsafe { self.sysui_fill_island(x, y, w, h, r, r, color) }
    }

    /// As [`Self::sysui_fill_rounded`], but the top two corners take their own
    /// radius so a docked panel meets the bar with a straight edge.
    #[allow(clippy::too_many_arguments)]
    unsafe fn sysui_fill_island(
        &self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        r_bottom: f32,
        r_top: f32,
        color: [f32; 4],
    ) {
        let color = self.panel_color(color);
        unsafe {
            self.gl
                .uniform_1_f32(self.border_uniforms.border_width.as_ref(), w.max(h));
            self.gl.uniform_4_f32(
                self.border_uniforms.border_color.as_ref(),
                color[0],
                color[1],
                color[2],
                color[3],
            );
            self.set_border_radii(r_bottom, r_top);
            self.gl
                .uniform_2_f32(self.border_uniforms.size.as_ref(), w, h);
            self.gl
                .uniform_4_f32(self.border_uniforms.rect.as_ref(), x, y, w, h);
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        }
    }

    /// Rounded outline through the border program: the line-drawn boxes the
    /// layout thumbnails are made of. The program and projection must be
    /// bound.
    #[allow(clippy::too_many_arguments)]
    unsafe fn sysui_stroke_rounded(
        &self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        r: f32,
        width: f32,
        color: [f32; 4],
    ) {
        let color = self.panel_color(color);
        unsafe {
            self.gl
                .uniform_1_f32(self.border_uniforms.border_width.as_ref(), width);
            self.gl.uniform_4_f32(
                self.border_uniforms.border_color.as_ref(),
                color[0],
                color[1],
                color[2],
                color[3],
            );
            self.set_border_radii(r, r);
            self.gl
                .uniform_2_f32(self.border_uniforms.size.as_ref(), w, h);
            self.gl
                .uniform_4_f32(self.border_uniforms.rect.as_ref(), x, y, w, h);
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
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
    fn render_layout_filmstrip(
        &mut self,
        proj: &[f32; 16],
        strip: &crate::backend::api::LayoutFilmstrip,
        viewport: [f32; 4],
    ) {
        use crate::backend::compositor_common::layout_strip as film;

        let ui = ui_theme::palette();
        let [viewport_x, viewport_y, viewport_w, viewport_h] = viewport;
        let geometry = film::picker_geometry(viewport, strip.cells.len(), strip.selected);
        let [panel_x, panel_y, panel_w, panel_h] = geometry.panel;
        let accent = self.border_gradient_color_a;
        let scrim_a = self.overlay_scrim_envelope(panel_w, panel_h);

        unsafe {
            self.gl.bind_vertex_array(Some(self.quad_vao));

            // Scrim: dim the desktop the strip is describing, fading in with
            // the open envelope rather than snapping to full alpha.
            let scrim = self.panel_color(UiPalette::faded(ui.scrim, scrim_a));
            self.gl.use_program(Some(self.hud_program));
            self.gl
                .uniform_matrix_4_f32_slice(self.hud_uniforms.projection.as_ref(), false, proj);
            self.gl.uniform_4_f32(
                self.hud_uniforms.bg_color.as_ref(),
                scrim[0],
                scrim[1],
                scrim[2],
                scrim[3],
            );
            self.gl
                .uniform_2_f32(self.hud_uniforms.size.as_ref(), viewport_w, viewport_h);
            self.gl.uniform_4_f32(
                self.hud_uniforms.rect.as_ref(),
                viewport_x,
                viewport_y,
                viewport_w,
                viewport_h,
            );
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        }

        self.capture_glass_backdrop(ui);

        unsafe {
            // Drop shadow, then the card.
            self.gl.use_program(Some(self.shadow_program));
            self.gl.uniform_matrix_4_f32_slice(
                self.shadow_uniforms.projection.as_ref(),
                false,
                proj,
            );
            let spread = ui.spread(48.0);
            self.gl
                .uniform_1_f32(self.shadow_uniforms.spread.as_ref(), spread);
            let [r, g, b, a] = self.panel_color(ui.shadow);
            self.gl
                .uniform_4_f32(self.shadow_uniforms.shadow_color.as_ref(), r, g, b, a);
            self.gl.uniform_1_f32(
                self.shadow_uniforms.radius.as_ref(),
                film::panel_radius(panel_w, panel_h),
            );
            self.gl
                .uniform_2_f32(self.shadow_uniforms.size.as_ref(), panel_w, panel_h);
            self.gl.uniform_4_f32(
                self.shadow_uniforms.rect.as_ref(),
                panel_x - spread,
                panel_y - spread + 14.0,
                panel_w + 2.0 * spread,
                panel_h + 2.0 * spread,
            );
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

            self.ui_fill_surface(
                proj,
                ui,
                panel_x,
                panel_y,
                panel_w,
                panel_h,
                film::panel_radius(panel_w, panel_h),
                ui.panel,
                1.0,
            );

            // The film base: the palette's recessed tone, which reads darker
            // than the card under a light theme and lighter under a dark one —
            // either way as a band lying in the panel rather than on it.
            let [sx, sy, sw, sh] = geometry.strip;
            let base = ui.track;
            self.sysui_fill_rounded(sx - 4.0, sy, sw + 8.0, sh, 4.0, base);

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

                // The exposed frame: the selected one is lit, the rest sit
                // back in the emulsion.
                self.sysui_fill_rounded(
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
                self.sysui_fill_rounded(*hx, *hy, *hw, *hh, hh * 0.4, hole);
            }

            // Countdown to the automatic commit.
            let [cx, cy, cw, ch] = geometry.countdown;
            self.sysui_fill_rounded(cx, cy, cw, ch, ch * 0.5, UiPalette::faded(ui.track, 0.8));
            let [fx, fy, fw, fh] = crate::backend::compositor_common::layout_strip::countdown_fill(
                geometry.countdown,
                strip.countdown,
            );
            if fw > 1.0 {
                self.sysui_fill_rounded(
                    fx,
                    fy,
                    fw,
                    fh,
                    ch * 0.5,
                    [accent[0], accent[1], accent[2], 0.9],
                );
            }
        }

        // Title, the selected layout's name centred under the strip, and the
        // footer hint.
        let title = geometry.title;
        let caption = geometry.caption_center;
        let hint = geometry.hint;
        unsafe {
            let text_rect = self.bind_panel_text(proj, 1.0);
            for (slot, pos) in [(0usize, Some(title)), (2, None), (3, Some(hint))] {
                let Some((tex, w, h)) = self.sysui_textures[slot] else {
                    continue;
                };
                let (tx, ty) = match pos {
                    Some([x, y]) => (x.round(), y.round()),
                    // The caption is centred on the strip rather than aligned
                    // to the panel's text column.
                    None => (
                        (caption[0] - w as f32 * 0.5).round(),
                        (caption[1] - h as f32 * 0.5).round(),
                    ),
                };
                self.gl
                    .uniform_4_f32(text_rect.as_ref(), tx, ty, w as f32, h as f32);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }
            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
    }

    /// The tags overview: one cell per tag of the selected monitor, each with
    /// the tag's number and a line-drawn wireframe of its windows, back to
    /// front. The selected cell lifts out of the grid; tags currently on
    /// screen carry a persistent accent frame inside the cell, kept distinct
    /// from the selection gate around it.
    fn render_tags_grid(
        &mut self,
        proj: &[f32; 16],
        grid: &crate::backend::api::TagsGrid,
        viewport: [f32; 4],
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

        // The grid repaints on every client damage and every pointer motion
        // while it is open — its live cell shows real window textures — so the
        // labels are cached and only re-rasterised when what they are made of
        // changes.
        self.refresh_tags_grid_labels(&grid.cells, &geometry);

        unsafe {
            self.gl.bind_vertex_array(Some(self.quad_vao));

            // Scrim: dim the desktop the grid is describing, fading in with
            // the open envelope rather than snapping to full alpha.
            let scrim = self.panel_color(UiPalette::faded(ui.scrim, scrim_a));
            self.gl.use_program(Some(self.hud_program));
            self.gl
                .uniform_matrix_4_f32_slice(self.hud_uniforms.projection.as_ref(), false, proj);
            self.gl.uniform_4_f32(
                self.hud_uniforms.bg_color.as_ref(),
                scrim[0],
                scrim[1],
                scrim[2],
                scrim[3],
            );
            self.gl
                .uniform_2_f32(self.hud_uniforms.size.as_ref(), viewport_w, viewport_h);
            self.gl.uniform_4_f32(
                self.hud_uniforms.rect.as_ref(),
                viewport_x,
                viewport_y,
                viewport_w,
                viewport_h,
            );
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        }

        self.capture_glass_backdrop(ui);

        unsafe {
            // Drop shadow, then the card.
            self.gl.use_program(Some(self.shadow_program));
            self.gl.uniform_matrix_4_f32_slice(
                self.shadow_uniforms.projection.as_ref(),
                false,
                proj,
            );
            let spread = ui.spread(48.0);
            self.gl
                .uniform_1_f32(self.shadow_uniforms.spread.as_ref(), spread);
            let [r, g, b, a] = self.panel_color(ui.shadow);
            self.gl
                .uniform_4_f32(self.shadow_uniforms.shadow_color.as_ref(), r, g, b, a);
            self.gl.uniform_1_f32(
                self.shadow_uniforms.radius.as_ref(),
                film::panel_radius(panel_w, panel_h),
            );
            self.gl
                .uniform_2_f32(self.shadow_uniforms.size.as_ref(), panel_w, panel_h);
            self.gl.uniform_4_f32(
                self.shadow_uniforms.rect.as_ref(),
                panel_x - spread,
                panel_y - spread + 14.0,
                panel_w + 2.0 * spread,
                panel_h + 2.0 * spread,
            );
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

            self.ui_fill_surface(
                proj,
                ui,
                panel_x,
                panel_y,
                panel_w,
                panel_h,
                film::panel_radius(panel_w, panel_h),
                ui.panel,
                1.0,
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
                    self.render_tags_grid_live_cell(proj, frame, live, ink, scale);
                }
                if live.is_none() {
                    for window in &content.windows {
                        let rect = film::window_rect(frame, *window);
                        self.paint_panel_control(grid_layout::silhouette(
                            rect, ink, accent, selected,
                        ));
                    }
                }

                if content.urgent {
                    // The attention dot at the label band's right end, in the
                    // same `attention_color` the urgent window's own border
                    // breathes in, so grid and frame agree about the signal.
                    let badge = grid_layout::urgent_badge_rect(cell_rect, scale);
                    self.sysui_fill_rounded(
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
                        cell_rect[0] - 2.0,
                        cell_rect[1] - 2.0,
                        cell_rect[2] + 4.0,
                        cell_rect[3] + 4.0,
                        film::cell_radius(cell_rect[2], cell_rect[3]) + lw.min(2.0),
                        if drag_target == Some(index) { 2.6 } else { 1.8 },
                        [accent[0], accent[1], accent[2], 0.95],
                    );
                }
            }

            if let Some((source, destination)) = grid_layout::drag_frames(grid, &geometry) {
                if let Some(rect) = destination {
                    if let Some(window) = grid_layout::drag_preview(grid)
                        && u32::try_from(window.raw())
                            .ok()
                            .and_then(|raw| self.windows.get(&raw))
                            .is_some_and(|texture| {
                                !texture.fading_out && !texture.native_lifetime_ended
                            })
                    {
                        // Preview uses the same live-only identity and shared
                        // destination rectangle as the other compositors.
                        let live = crate::backend::api::LiveTagsCell {
                            cell: 0,
                            windows: vec![(window, [0., 0., 1., 1.])],
                        };
                        self.render_tags_grid_live_cell(proj, rect, &live, line, 1.);
                    }
                }
                self.sysui_stroke_rounded(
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
            let text_rect = self.bind_panel_text(proj, 1.0);
            for &(index, tex, w, h) in &self.tags_grid_label_textures {
                // The cache is keyed on the cell sequence, not on the panel
                // geometry, so a label is drawn only where this frame's layout
                // still has a cell for it.
                let Some(cell) = geometry.cells.get(index) else {
                    continue;
                };
                let scale = if grid.highlights(index) {
                    grid_layout::selected_scale(cell.cell)
                } else {
                    1.0
                };
                let (cell_rect, _) = grid_layout::presented_cell(cell, scale > 1.);
                let [tx, ty] = grid_layout::label_origin(cell, cell_rect, scale).map(f32::round);
                let max_w = grid_layout::label_max_width(cell_rect, scale);
                self.gl
                    .uniform_4_f32(text_rect.as_ref(), tx, ty, (w as f32).min(max_w), h as f32);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }

            // Title, the highlighted tag's name centred under the grid, and
            // the footer hint.
            let title = geometry.title;
            let caption = geometry.caption_center;
            let hint = geometry.hint;
            for (slot, pos) in [(0usize, Some(title)), (2, None), (3, Some(hint))] {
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
                self.gl
                    .uniform_4_f32(text_rect.as_ref(), tx, ty, w as f32, h as f32);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }
            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
    }

    /// Rasterise and upload the tags-grid cell labels, once per change, the
    /// same bargain `refresh_tab_titles` strikes for the tab strip. The
    /// overview is not a still picture: its live cell draws the on-screen
    /// tag's real windows, so the panel repaints on client damage, and the
    /// backend forces a repaint on pointer motion — a rasterise + upload +
    /// delete per cell per frame is pure waste.
    ///
    /// The key also covers width, theme and font changes under an open grid.
    fn refresh_tags_grid_labels(
        &mut self,
        cells: &[crate::backend::api::TagsGridCell],
        geometry: &crate::backend::compositor_common::tags_grid::TagsGridGeometry,
    ) {
        let config = crate::config::CONFIG.load();
        let description = config.system_ui_font();
        let size = crate::backend::compositor_font::ui_font_pixel_size(description);
        let style = geometry.label_style(description, size, ui_theme::palette());
        if self
            .tags_grid_labels_key
            .as_ref()
            .is_some_and(|key| key.matches(style, cells))
        {
            return;
        }
        self.free_tags_grid_labels();
        let mut labels = Vec::with_capacity(cells.len());
        for (index, content) in cells.iter().enumerate() {
            let text = style.text(content);
            if let Some((tex, w, h)) =
                self.rasterize_toast_text(&text, description, style.size, style.ink(content))
            {
                labels.push((index, tex, w, h));
            }
        }
        if labels.len() == cells.len() {
            self.tags_grid_labels_key
                .get_or_insert_default()
                .refresh(style, cells);
        }
        self.tags_grid_label_textures = labels;
    }

    /// Drop the cached tags-grid labels and forget their key. Every path that
    /// retires the overview calls this, so a texture can never outlive the
    /// grid it belongs to and the next open rasterises fresh.
    pub(super) fn free_tags_grid_labels(&mut self) {
        if self.tags_grid_label_textures.is_empty() && self.tags_grid_labels_key.is_none() {
            return;
        }
        unsafe {
            for (_, tex, _, _) in self.tags_grid_label_textures.drain(..) {
                self.gl.delete_texture(tex);
            }
        }
        self.tags_grid_labels_key = None;
    }

    /// Drop the wallpaper picker's side-preview texture, if one is uploaded.
    pub(super) fn free_system_ui_preview(&mut self) {
        if let Some((_, tex, _, _)) = self.system_ui_preview.take() {
            unsafe {
                self.gl.delete_texture(tex);
            }
        }
    }

    /// Poll the row-icon pipeline: upload whatever the decode workers
    /// delivered over their channels — nothing here blocks the frame. An
    /// upload the GL side refuses joins the remembered misses rather than
    /// retrying forever.
    fn poll_system_ui_row_icons(&mut self) {
        for (path, data) in self.system_ui_row_icon_cache.drain_completed() {
            let uploaded =
                unsafe {
                    if data.rgba.is_empty() || data.width == 0 || data.height == 0 {
                        None
                    } else {
                        self.gl.create_texture().ok().and_then(|tex| {
                        self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                        self.gl.tex_image_2d(
                            glow::TEXTURE_2D,
                            0,
                            glow::RGBA8 as i32,
                            data.width as i32,
                            data.height as i32,
                            0,
                            glow::RGBA,
                            glow::UNSIGNED_BYTE,
                            glow::PixelUnpackData::Slice(Some(&data.rgba)),
                        );
                        for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                            self.gl
                                .tex_parameter_i32(glow::TEXTURE_2D, filter, glow::LINEAR as i32);
                        }
                        for wrap in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                            self.gl.tex_parameter_i32(
                                glow::TEXTURE_2D,
                                wrap,
                                glow::CLAMP_TO_EDGE as i32,
                            );
                        }
                        self.gl.bind_texture(glow::TEXTURE_2D, None);
                        let upload_error = self.gl.get_error();
                        if upload_error != glow::NO_ERROR {
                            self.gl.delete_texture(tex);
                            log::warn!(
                                "compositor: row icon upload failed: GL error 0x{upload_error:x}"
                            );
                            None
                        } else {
                            Some(tex)
                        }
                    })
                    }
                };
            match uploaded {
                Some(texture) => {
                    let change = panel_text::icon_change(
                        self.system_ui.as_deref(),
                        self.system_ui_row_icons.as_deref(),
                        &path,
                        self.system_ui_row_icon_cache.eviction_candidate(&path),
                    );
                    self.needs_render |= change.redraw;
                    self.sysui_text_dirty |= change.text;
                    if let Some((evicted, _, _)) = self
                        .system_ui_row_icon_cache
                        .insert_texture(path, (texture, data.width, data.height))
                    {
                        unsafe { self.gl.delete_texture(evicted) };
                    }
                }
                None => self.system_ui_row_icon_cache.mark_missed(&path),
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
    fn render_system_ui_side_preview(
        &mut self,
        proj: &[f32; 16],
        overlay: &crate::backend::api::SystemUiOverlay,
        viewport: [f32; 4],
        card: [f32; 4],
        content_a: f32,
        ui: &UiPalette,
    ) -> Option<panel::Rect> {
        if overlay.locked || overlay.picker == Some(crate::backend::api::SystemUiPicker::Launcher) {
            return None;
        }
        let source = if let Some(window) = overlay.window_preview {
            self.minimized_render_source(window.raw() as u32, ThumbnailPurpose::HoverPreview)?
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
            }
        };
        let frame = panel::side_preview_frame(card, viewport)?;
        let rect = panel::letterbox(frame, source.width, source.height)?;
        unsafe {
            // The backing is a small panel-surface card; under a glass theme
            // it frosts from the same backdrop the list card samples.
            self.ui_fill_island(
                proj,
                ui,
                frame[0],
                frame[1],
                frame[2],
                frame[3],
                panel::preview_radius(frame[2], frame[3]),
                panel::preview_radius(frame[2], frame[3]),
                ui.panel,
                content_a,
            );
            self.paint_system_ui_preview(proj, source, rect, content_a);
        }
        Some(frame)
    }

    fn bind_filtered_panel<U>(&self, program: &FilteredPanelProgram<U>) {
        let [green, blue] = panel_color_shifts(self.colorblind_mode);
        unsafe {
            self.gl.use_program(Some(program.program));
            self.gl.uniform_2_i32(
                program.filters.as_ref(),
                self.invert_colors.into(),
                self.grayscale.into(),
            );
            self.gl.uniform_3_f32(
                program.correction.as_ref(),
                self.colorblind_mode as f32,
                green,
                blue,
            );
        }
    }

    // Compile the projected variants only for a panel that needs them.
    // A failed compilation leaves the regular text or window program usable.
    fn bind_panel_preview(&self) -> &WindowUniforms {
        if self.panel_colors_active
            && let Some(preview) = self.filtered_preview.get_or_init(|| {
                self.filtered_panel_program(
                    "filtered-preview",
                    shaders::FILTERED_PREVIEW_FRAGMENT_SHADER,
                    Self::window_uniforms,
                )
            })
        {
            self.bind_filtered_panel(preview);
            return &preview.uniforms;
        }
        unsafe { self.gl.use_program(Some(self.program)) };
        &self.win_uniforms
    }

    fn bind_panel_text(&self, proj: &[f32; 16], opacity: f32) -> Option<glow::UniformLocation> {
        let u = if self.panel_colors_active
            && self.colorblind_mode != 0
            && let Some(text) = self.filtered_text.get_or_init(|| {
                self.filtered_panel_program(
                    "filtered-text",
                    shaders::FILTERED_HUD_TEXT_FRAGMENT_SHADER,
                    Self::hud_text_uniforms,
                )
            }) {
            self.bind_filtered_panel(text);
            &text.uniforms
        } else {
            unsafe { self.gl.use_program(Some(self.hud_text_program)) };
            &self.hud_text_uniforms
        };
        unsafe {
            self.gl
                .uniform_matrix_4_f32_slice(u.projection.as_ref(), false, proj);
            self.gl.uniform_1_i32(u.texture.as_ref(), 0);
            self.gl.uniform_1_f32(u.opacity.as_ref(), opacity);
            self.gl.active_texture(glow::TEXTURE0);
        }
        u.rect
    }

    /// Use the same crop, alpha and shader reset for inline and floating previews.
    fn paint_system_ui_preview(
        &mut self,
        proj: &[f32; 16],
        source: MinimizedRenderSource,
        [ix, iy, iw, ih]: panel::Rect,
        content_a: f32,
    ) {
        let MinimizedRenderSource {
            texture: tex,
            uv_rect,
            has_alpha,
            ..
        } = source;
        let opacity = if has_alpha { -content_a } else { content_a };
        unsafe {
            // The image through the ordinary window program, whose radius
            // uniform rounds it like any other drawn texture. Its uniforms
            // are sticky, so every one the pass cares about is written here.
            let uniforms = self.bind_panel_preview();
            self.gl
                .uniform_matrix_4_f32_slice(uniforms.projection.as_ref(), false, proj);
            self.gl.uniform_1_i32(uniforms.texture.as_ref(), 0);
            self.gl.uniform_4_f32(
                uniforms.uv_rect.as_ref(),
                uv_rect[0],
                uv_rect[1],
                uv_rect[2],
                uv_rect[3],
            );
            self.gl.uniform_1_f32(uniforms.desat.as_ref(), 0.0);
            self.gl
                .uniform_1_f32(uniforms.ripple_progress.as_ref(), -1.0);
            self.gl
                .uniform_1_f32(uniforms.ripple_amplitude.as_ref(), 0.0);
            self.gl.uniform_1_f32(uniforms.dim.as_ref(), 1.0);
            self.gl.uniform_1_f32(uniforms.opacity.as_ref(), opacity);
            self.gl
                .uniform_1_f32(uniforms.radius.as_ref(), panel::preview_radius(iw, ih));
            self.gl.uniform_2_f32(uniforms.size.as_ref(), iw, ih);
            self.gl
                .uniform_4_f32(uniforms.rect.as_ref(), ix, iy, iw, ih);
            self.gl.active_texture(glow::TEXTURE0);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            // A 1:1 X11 pixmap uses nearest sampling. Reduce aliasing
            // on the thumbnail without changing the client's own draw.
            let filter = self
                .gl
                .get_tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER);
            if filter == glow::NEAREST as i32 {
                self.gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_MIN_FILTER,
                    glow::LINEAR as i32,
                );
            }
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            if filter == glow::NEAREST as i32 {
                self.gl
                    .tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, filter);
            }
            // Back to the border program the card's fills draw with.
            self.gl.use_program(Some(self.border_program));
            self.gl.uniform_matrix_4_f32_slice(
                self.border_uniforms.projection.as_ref(),
                false,
                proj,
            );
        }
    }

    /// The on-screen tag's live cell content: every window's texture scaled
    /// into the rectangle its wireframe would occupy — the identical
    /// [`crate::backend::compositor_common::layout_strip::window_rect`]
    /// mapping, so live and line-drawn cells never disagree about placement.
    /// Drawn through the ordinary window program, the expose thumbnails'
    /// shader path; a window whose texture is not in the table keeps its
    /// outline as a fail-safe.
    unsafe fn render_tags_grid_live_cell(
        &self,
        proj: &[f32; 16],
        frame: [f32; 4],
        live: &crate::backend::api::LiveTagsCell,
        ink: [f32; 4],
        scale: f32,
    ) {
        use crate::backend::compositor_common::layout_strip as film;

        unsafe {
            let uniforms = self.bind_panel_preview();
            self.gl
                .uniform_matrix_4_f32_slice(uniforms.projection.as_ref(), false, proj);
            self.gl.uniform_1_i32(uniforms.texture.as_ref(), 0);
            self.gl
                .uniform_4_f32(uniforms.uv_rect.as_ref(), 0.0, 0.0, 1.0, 1.0);
            self.gl.active_texture(glow::TEXTURE0);
            // The window program's uniforms are sticky: the main pass leaves
            // the last window's `desat` (and any ripple) behind, so a
            // thumbnail drawn without resetting them inherits whatever was
            // on top — the reset `capture_window_thumbnail` also performs.
            self.gl.uniform_1_f32(uniforms.desat.as_ref(), 0.0);
            self.gl
                .uniform_1_f32(uniforms.ripple_progress.as_ref(), -1.0);
            self.gl
                .uniform_1_f32(uniforms.ripple_amplitude.as_ref(), 0.0);

            let mut outlines = Vec::new();
            for (window, norm) in &live.windows {
                let rect = film::window_rect(frame, *norm);
                // The delegation layer resolved these ids to XID-backed raws;
                // a window whose texture never arrived (or is already gone)
                // keeps its wireframe.
                let Some(texture) = self
                    .windows
                    .get(&(window.raw() as u32))
                    .map(|wt| wt.gl_texture)
                else {
                    outlines.push(rect);
                    continue;
                };
                self.gl.uniform_1_f32(uniforms.opacity.as_ref(), 1.0);
                self.gl
                    .uniform_1_f32(uniforms.radius.as_ref(), self.corner_radius);
                self.gl.uniform_1_f32(uniforms.dim.as_ref(), 1.0);
                self.gl
                    .uniform_2_f32(uniforms.size.as_ref(), rect[2], rect[3]);
                self.gl
                    .uniform_4_f32(uniforms.rect.as_ref(), rect[0], rect[1], rect[2], rect[3]);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }

            // Back to the border program the cell loop's strokes draw with,
            // then the fail-safe outlines.
            self.gl.use_program(Some(self.border_program));
            self.gl.uniform_matrix_4_f32_slice(
                self.border_uniforms.projection.as_ref(),
                false,
                proj,
            );
            for rect in outlines {
                self.sysui_stroke_rounded(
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

    /// The opaque shades over locked monitors.
    ///
    /// One flat rectangle per output in the lock theme's backdrop colour —
    /// the same colour the lock card sits on, so a monitor's unlock prompt
    /// appears to be drawn on its own shade. Deliberately featureless: a
    /// locked monitor shows the room nothing, not even which windows are
    /// behind it.
    fn render_monitor_shades(&self, proj: &[f32; 16]) {
        // Square corners, through the border program's fill mode rather than
        // the HUD panel's: the HUD shader rounds every quad it draws by 4px,
        // which on a card is the point and on an output's shade would leave
        // four transparent notches in the corners of a locked screen.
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
            self.gl.bind_vertex_array(Some(self.quad_vao));
            self.gl.use_program(Some(self.border_program));
            self.gl.uniform_matrix_4_f32_slice(
                self.border_uniforms.projection.as_ref(),
                false,
                proj,
            );
            for shade in &self.monitor_shades {
                let [x, y, w, h] = shade.rect();
                self.sysui_fill_rounded(x, y, w, h, 0.0, backdrop);
            }
            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
    }

    /// All exits from the panel and dismiss renderers return through here.
    /// Their GL programs are also used before the desktop color pass and must
    /// start the next draw with neutral foreground colors.
    fn render_system_ui(&mut self, proj: &[f32; 16]) {
        self.set_panel_filters(true);
        if self.system_ui.is_some() {
            self.render_active_system_ui(proj);
        } else {
            self.render_system_ui_dismiss(proj);
        }
        self.set_panel_filters(false);
    }

    /// Convert solid color uniforms before the shader multiplies by alpha.
    /// Window shadows and borders still use their ordinary shaders.
    fn panel_color(&self, color: [f32; 4]) -> [f32; 4] {
        if self.panel_colors_active {
            filter_panel_color(
                color,
                self.invert_colors,
                self.grayscale,
                self.colorblind_mode,
            )
        } else {
            color
        }
    }

    fn set_panel_filters(&mut self, enabled: bool) {
        let active = enabled && (self.invert_colors || self.grayscale || self.colorblind_mode != 0);
        if self.panel_colors_active == active {
            return;
        }
        self.panel_colors_active = active;
        if !self.invert_colors && !self.grayscale {
            return;
        }
        let invert = i32::from(active && self.invert_colors);
        let grayscale = i32::from(active && self.grayscale);
        unsafe {
            for (program, location) in [
                (
                    self.glass_program,
                    self.glass_uniforms.panel_filters.as_ref(),
                ),
                (
                    self.hud_text_program,
                    self.hud_text_uniforms.panel_filters.as_ref(),
                ),
            ] {
                if let Some(location) = location {
                    self.gl.use_program(Some(program));
                    self.gl.uniform_2_i32(Some(location), invert, grayscale);
                }
            }
            self.gl.use_program(None);
        }
    }

    /// Modal system UI drawn as a material-style card: dimmed scrim, drop
    /// shadow, rounded panel with a gradient accent ring, a search-field bar,
    /// and a selection pill under the highlighted list row.
    fn render_active_system_ui(&mut self, proj: &[f32; 16]) {
        // The frame below mutates renderer state all over, so the overlay
        // cannot be borrowed out of `self` — and deep-cloning its strings on
        // every rendered frame is the one cost worth avoiding. Take it out,
        // and put it back on the way out, every path.
        let Some(overlay) = self.system_ui.take() else {
            return;
        };
        let trace_start = log::log_enabled!(target:"ui_frame_trace",log::Level::Debug)
            .then(std::time::Instant::now);
        log::debug!(target:"ui_frame_trace","draw_begin frame={} theme={} dirty={} pending={} size={:?}",self.frame_stats.frame_count,matches!(overlay.title.as_str(), "THEME" | "APPEARANCE"),self.sysui_text_dirty,self.needs_render,self.system_ui_island.size());
        self.system_ui_hit_geometry = None;
        self.update_system_ui_textures(&overlay);
        let viewport = overlay.effective_viewport(self.screen_w as i32, self.screen_h as i32);
        if let Some(strip) = &overlay.filmstrip {
            self.render_layout_filmstrip(proj, strip, viewport);
        } else if let Some(grid) = &overlay.tags_grid {
            self.render_tags_grid(proj, grid, viewport);
        } else {
            self.render_system_ui_panel(proj, &overlay, viewport);
        }
        log::debug!(target:"ui_frame_trace","draw_end frame={} theme={} dirty={} pending={} size={:?} cpu_ms={}",self.frame_stats.frame_count,matches!(overlay.title.as_str(), "THEME" | "APPEARANCE"),self.sysui_text_dirty,self.needs_render,self.system_ui_island.size(),trace_start.map_or(0,|start|start.elapsed().as_millis()));
        self.system_ui = Some(overlay);
    }

    /// Symmetric retract ghost for a recently dismissed non-lock system-UI
    /// card. Draws only the shrinking card shell and fading scrim — never
    /// text or sensitive content — and drops itself as soon as the 140 ms
    /// envelope finishes or motion is turned off.
    fn render_system_ui_dismiss(&mut self, proj: &[f32; 16]) {
        let Some(dismiss) = self.system_ui_dismiss else {
            return;
        };
        let motion_enabled = crate::config::CONFIG.load().motion_enabled();
        let Some(frame) = dismiss.sample(std::time::Instant::now(), motion_enabled) else {
            self.system_ui_dismiss = None;
            return;
        };
        let ui = ui_theme::palette();
        let [viewport_x, viewport_y, viewport_w, viewport_h] = dismiss.viewport;
        let dock = self.island_dock_in(dismiss.viewport);
        let [x, y, ..] = dock.contained_rect(frame.width, frame.height, 0.0);
        let (radius_top, radius) = dock.radii(frame.height, ui.panel_radius, 0.0);

        unsafe {
            self.gl.bind_vertex_array(Some(self.quad_vao));
            let scrim = self.panel_color(UiPalette::faded(ui.scrim, frame.scrim_alpha));
            self.gl.use_program(Some(self.hud_program));
            self.gl
                .uniform_matrix_4_f32_slice(self.hud_uniforms.projection.as_ref(), false, proj);
            self.gl.uniform_4_f32(
                self.hud_uniforms.bg_color.as_ref(),
                scrim[0],
                scrim[1],
                scrim[2],
                scrim[3],
            );
            self.gl
                .uniform_2_f32(self.hud_uniforms.size.as_ref(), viewport_w, viewport_h);
            self.gl.uniform_4_f32(
                self.hud_uniforms.rect.as_ref(),
                viewport_x,
                viewport_y,
                viewport_w,
                viewport_h,
            );
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        }

        if !dismiss.solid {
            self.capture_glass_backdrop(ui);
        }

        unsafe {
            self.gl.bind_vertex_array(Some(self.quad_vao));
            if dismiss.solid {
                let mut fill = ui.panel;
                fill[3] = frame.alpha;
                self.gl.use_program(Some(self.border_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.border_uniforms.projection.as_ref(),
                    false,
                    proj,
                );
                self.sysui_fill_island(x, y, frame.width, frame.height, radius, radius_top, fill);
            } else {
                self.ui_fill_island(
                    proj,
                    ui,
                    x,
                    y,
                    frame.width,
                    frame.height,
                    radius,
                    radius_top,
                    ui.panel,
                    frame.alpha,
                );
            }
        }
        self.needs_render = true;
    }

    unsafe fn paint_switcher_cards(
        &mut self,
        proj: &[f32; 16],
        overlay: &crate::backend::api::SystemUiOverlay,
        strip: &crate::backend::api::SwitcherCards,
        geometry: &crate::backend::compositor_common::switcher_cards::Geometry,
        style: &panel::ControlStyle<'_>,
    ) {
        unsafe {
            let Some((labels, _, _)) = self.sysui_textures[2] else {
                self.gl.bind_vertex_array(None);
                self.gl.use_program(None);
                return;
            };
            self.system_ui_hit_geometry = Some(panel::HitGeometry::for_switcher(geometry));
            for control in geometry.controls(
                overlay,
                style,
                self.system_ui_hovered,
                self.system_ui_buttons,
            ) {
                self.paint_panel_control(control);
            }
            for (card, entry) in geometry.cards.iter().zip(&strip.cards) {
                let Some(window) = entry.window else { continue };
                let source = u32::try_from(window.raw()).ok().and_then(|id| {
                    self.minimized_render_source(id, ThumbnailPurpose::HoverPreview)
                });
                if let Some(source) = source
                    && let Some(image) = panel::letterbox(card.preview, source.width, source.height)
                {
                    self.paint_system_ui_preview(proj, source, image, 1.);
                }
            }
            for control in geometry.foreground(overlay, style) {
                self.paint_panel_control(control);
            }
            if let Some(target) = overlay.selected.and_then(|index| geometry.indicator(index)) {
                let indicator = self.system_ui_highlight.advance_panel(
                    std::time::Instant::now(),
                    target,
                    crate::config::CONFIG.load().motion_enabled(),
                    true,
                );
                self.needs_render |= self.system_ui_highlight.animating(target);
                self.paint_panel_control(panel::Control {
                    rect: indicator,
                    radius: indicator[3] * 0.5,
                    fill: style.accent,
                    stroke: None,
                });
            }
            let text_rect = self.bind_panel_text(proj, 1.0);
            let draw = |texture, [x, y, w, h]: panel::Rect| {
                self.gl.uniform_4_f32(text_rect.as_ref(), x, y, w, h);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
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
            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
    }

    /// The list-card panel of the system UI: sections, the selection pill and
    /// hover cue, the scrollbar, and the launcher/switcher row icons. The
    /// filmstrip and the tags grid branch off in
    /// [`render_system_ui`](Self::render_system_ui) before this runs.
    fn render_system_ui_panel(
        &mut self,
        proj: &[f32; 16],
        overlay: &crate::backend::api::SystemUiOverlay,
        viewport: [f32; 4],
    ) {
        let dims = |slot: usize| -> (f32, f32) {
            self.sysui_textures[slot]
                .map(|(_, w, h)| (w as f32, h as f32))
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
        let dock = self.island_dock_in(viewport);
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
            // Through the invalidation entry point, not the field: the unlock
            // path (`set_system_ui`) and the frame's stale-scene check both go
            // through it, and a lock card that dropped only the field would be
            // the one place the ownership contract is written twice. Wayland's
            // lock card has always called it.
            self.invalidate_glass_backdrop();
            panel_fill[3] = 1.0;
        }
        unsafe {
            self.gl.bind_vertex_array(Some(self.quad_vao));

            if overlay.locked && overlay.monitor_lock {
                // One monitor's unlock prompt: the shade under it already
                // covers this output, and clearing here would take the rest
                // of the desktop — which is still in use — with it. The same
                // colour over the same rectangle, square-cornered like the
                // shade it is drawn on.
                let mut backdrop = ui.lock_backdrop;
                backdrop[3] = 1.0;
                self.gl.use_program(Some(self.border_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.border_uniforms.projection.as_ref(),
                    false,
                    proj,
                );
                self.sysui_fill_rounded(
                    viewport_x, viewport_y, viewport_w, viewport_h, 0.0, backdrop,
                );
            } else if overlay.locked {
                // The opaque lock clear bypasses the fragment programs.
                let [r, g, b, a] = self.panel_color(ui.lock_backdrop);
                self.gl.clear_color(r, g, b, a);
                self.gl.clear(glow::COLOR_BUFFER_BIT);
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
                let scrim = self.panel_color(UiPalette::faded(ui.scrim, content_a));
                self.gl.use_program(Some(self.hud_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.hud_uniforms.projection.as_ref(),
                    false,
                    proj,
                );
                self.gl.uniform_4_f32(
                    self.hud_uniforms.bg_color.as_ref(),
                    scrim[0],
                    scrim[1],
                    scrim[2],
                    scrim[3],
                );
                self.gl
                    .uniform_2_f32(self.hud_uniforms.size.as_ref(), viewport_w, viewport_h);
                self.gl.uniform_4_f32(
                    self.hud_uniforms.rect.as_ref(),
                    viewport_x,
                    viewport_y,
                    viewport_w,
                    viewport_h,
                );
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }
        }

        // The scrim is part of what the panel covers, so the backdrop is taken
        // after it — otherwise the glass would show an undimmed desktop inside
        // a dimmed one. Forced rather than lazy for the same reason.
        if !overlay.locked && !solid {
            self.capture_glass_backdrop(ui);
        }

        unsafe {
            self.gl.bind_vertex_array(Some(self.quad_vao));
            // Drop shadow behind the card — the lock card only. A docked
            // panel's top edge is flush with the bar, and a shadow spreading up
            // over it is exactly the seam the dock removes.
            if overlay.locked {
                self.gl.use_program(Some(self.shadow_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.shadow_uniforms.projection.as_ref(),
                    false,
                    proj,
                );
                let spread = ui.spread(48.0);
                self.gl
                    .uniform_1_f32(self.shadow_uniforms.spread.as_ref(), spread);
                let [r, g, b, a] = self.panel_color(ui.shadow);
                self.gl
                    .uniform_4_f32(self.shadow_uniforms.shadow_color.as_ref(), r, g, b, a);
                self.gl
                    .uniform_1_f32(self.shadow_uniforms.radius.as_ref(), radius);
                self.gl
                    .uniform_2_f32(self.shadow_uniforms.size.as_ref(), panel_w, panel_h);
                self.gl.uniform_4_f32(
                    self.shadow_uniforms.rect.as_ref(),
                    x - spread,
                    y - spread + 14.0,
                    panel_w + 2.0 * spread,
                    panel_h + 2.0 * spread,
                );
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }

            // Card surface, then the query-field bar and selection pill on the
            // border program's rounded-fill mode.
            if solid {
                panel_fill[3] = 1.0;
                self.gl.use_program(Some(self.border_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.border_uniforms.projection.as_ref(),
                    false,
                    proj,
                );
                self.sysui_fill_island(x, y, panel_w, panel_h, radius, radius_top, panel_fill);
            } else {
                self.ui_fill_island(
                    proj, ui, x, y, panel_w, panel_h, radius, radius_top, panel_fill, 1.0,
                );
            }

            if let (Some(geometry), Some(strip)) = (&switcher, overlay.switcher.as_ref()) {
                let style = panel::ControlStyle {
                    ui,
                    accent,
                    opacity: 1.,
                };
                self.paint_switcher_cards(proj, overlay, strip, geometry, &style);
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
                proj,
                overlay,
                viewport,
                [x, y, panel_w, panel_h],
                content_a,
                ui,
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
                    self.paint_panel_control(control);
                }
            }
            let quiet_bar = overlay
                .quiet_bar
                .as_ref()
                .and_then(|header| header.bar.place(card, &layout, raw_sizes.title));
            if let Some(bar) = quiet_bar {
                for control in bar.controls(&style, self.system_ui_buttons) {
                    self.paint_panel_control(control);
                }
            }
            let timeline = overlay
                .wallpaper_timeline
                .and_then(|strip| strip.place(card, &layout, raw_sizes.hint));
            if let Some(strip) = timeline {
                for control in strip.controls(&style, self.system_ui_buttons) {
                    self.paint_panel_control(control);
                }
            }
            let tabs = overlay
                .search_tabs
                .and_then(|tabs| tabs.place(card, &layout, raw_sizes.title));
            if let Some(tabs) = tabs {
                for control in tabs.controls(&style, self.system_ui_buttons) {
                    self.paint_panel_control(control);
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
                self.paint_panel_control(background);
            }
            if let Some(clear) = clear_control {
                self.paint_panel_control(clear);
            }
            if let Some(selection) = field.selection {
                self.paint_panel_control(selection);
            }
            if let Some(caret) = field.caret {
                self.paint_panel_control(caret);
            }
            if let (Some(board), Some(frame)) = (overlay.notices(), layout.detail_frame) {
                for control in board.controls(card, frame, &style, self.system_ui_buttons) {
                    self.paint_panel_control(control);
                }
            }
            // A spring may cross the viewport edge between two clipped row
            // targets. Clip the actual highlight draw as well as its target.
            let highlight_scissor_enabled = self.gl.is_enabled(glow::SCISSOR_TEST);
            let mut highlight_scissor = [0; 4];
            self.gl
                .get_parameter_i32_slice(glow::SCISSOR_BOX, &mut highlight_scissor);
            self.sysui_apply_list_clip(
                layout.list_clip,
                highlight_scissor,
                highlight_scissor_enabled,
            );
            if let Some(board) = overlay.notices() {
                for control in board.row_controls(&layout, &style, self.system_ui_buttons) {
                    self.paint_panel_control(control);
                }
            }
            if let (Some(grid), Some(origin)) = (overlay.hub(), layout.items) {
                for tile in &grid.tiles {
                    for control in tile.controls(origin, &style).into_iter().flatten() {
                        self.paint_panel_control(control);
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
                    self.sysui_fill_rounded(gx, gy, gw, gh, card_radius, group_fill);
                    self.sysui_stroke_rounded(gx, gy, gw, gh, card_radius, 1.0, group_rim);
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
                self.paint_panel_control(style.row(hover, Some(hover_p)));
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
                self.paint_panel_control(style.list_selection(
                    pill,
                    !(buttons.is_some() && overlay.preview_focus.is_some()),
                ));
            }
            self.sysui_apply_list_clip(None, highlight_scissor, highlight_scissor_enabled);
            if let Some(buttons) = buttons {
                for control in buttons.controls(&style, self.system_ui_buttons) {
                    self.paint_panel_control(control);
                }
                if let Some(action) = overlay.preview_focus {
                    let ring = style.preview_focus(buttons.rects[action.index()]);
                    let [rx, ry, rw, rh] = ring.rect;
                    self.sysui_stroke_rounded(rx, ry, rw, rh, ring.radius, ring.width, ring.color);
                }
            }
            if let Some([dx, dy, dw, dh]) = layout.divider {
                // A hairline is all the footer needs to stop reading as one
                // more row of the list.
                self.sysui_fill_rounded(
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
                    tx,
                    ty,
                    tw,
                    th,
                    panel::SCROLLBAR_RADIUS,
                    UiPalette::faded(ui.track, content_a),
                );
                self.sysui_fill_rounded(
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
                            sx,
                            sy,
                            sw,
                            sh,
                            sh * 0.5,
                            UiPalette::faded(swatch.surface, content_a),
                        );
                        if swatch.is_glass {
                            self.sysui_fill_rounded(
                                sx + 5.0,
                                sy + 2.0,
                                (sw - 10.0).max(0.0),
                                1.5,
                                0.75,
                                [1.0, 1.0, 1.0, 0.30 * content_a],
                            );
                        }
                        self.sysui_fill_rounded(
                            sx + 4.5,
                            sy + (sh - 6.0) * 0.5,
                            6.0,
                            6.0,
                            3.0,
                            UiPalette::faded(swatch.accent, content_a),
                        );
                        self.sysui_fill_rounded(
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
                        self.sysui_stroke_rounded(sx, sy, sw, sh, sh * 0.5, ring_w, ring_color);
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
                    self.gl.use_program(Some(self.border_program));
                    self.gl.uniform_matrix_4_f32_slice(
                        self.border_uniforms.projection.as_ref(),
                        false,
                        proj,
                    );
                    self.sysui_fill_rounded(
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
                            proj,
                            &lens,
                            knob_x,
                            sy + 2.0,
                            size,
                            size,
                            size * 0.5,
                            ui.panel,
                            content_a * 0.58,
                        );
                        self.gl.use_program(Some(self.border_program));
                        self.gl.uniform_matrix_4_f32_slice(
                            self.border_uniforms.projection.as_ref(),
                            false,
                            proj,
                        );
                    } else {
                        self.sysui_fill_rounded(
                            edge_x,
                            edge_y,
                            size,
                            size,
                            size * 0.5,
                            UiPalette::faded(ui.control_thumb_fill(), content_a),
                        );
                    }
                    self.sysui_stroke_rounded(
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
                            "dnd_switch on={} x={sx} y={sy} w={sw} h={sh} progress={progress}",
                            switch.on,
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
                    self.minimized_render_source(
                        window.raw() as u32,
                        ThumbnailPurpose::HoverPreview,
                    )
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
                self.paint_panel_control(control);
            }
            if let (Some(frame), Some(source)) = (detail.window, preview)
                && let Some(rect) = panel::letterbox(frame, source.width, source.height)
            {
                self.paint_system_ui_preview(proj, source, rect, content_a);
            }
            let labels = picker.layout(&layout, card, &raw_sizes, overlay);
            for keycap in labels.keycaps(&style) {
                self.paint_panel_control(keycap);
            }

            // The ring is a circular rounded rect, so a theme whose surfaces are
            // squircles asks for none of it and relies on the shader's own rim.
            if ui.panel_ring_alpha > 0.0 {
                // Gradient accent ring around the card, matching the focused
                // window's border gradient.
                self.gl.use_program(Some(self.gradient_border_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.gradient_border_uniforms.projection.as_ref(),
                    false,
                    proj,
                );
                let ring = 1.5 * ui.ring_width;
                let [ar, ag, ab, aa] = self.panel_color(self.border_gradient_color_a);
                let [br, bg, bb, ba] = self.panel_color(self.border_gradient_color_b);
                self.gl
                    .uniform_1_f32(self.gradient_border_uniforms.border_width.as_ref(), ring);
                self.gl.uniform_4_f32(
                    self.gradient_border_uniforms.color_a.as_ref(),
                    ar,
                    ag,
                    ab,
                    aa * ui.panel_ring_alpha,
                );
                self.gl.uniform_4_f32(
                    self.gradient_border_uniforms.color_b.as_ref(),
                    br,
                    bg,
                    bb,
                    ba * ui.panel_ring_alpha,
                );
                self.gl.uniform_1_f32(
                    self.gradient_border_uniforms.gradient_angle.as_ref(),
                    self.border_gradient_angle.to_radians(),
                );
                // The ring follows the card: square across the top where the
                // card meets the bar, curved everywhere the card curves.
                let ring_top = if radius_top > 0.0 {
                    radius_top + ring
                } else {
                    0.0
                };
                self.set_gradient_border_radii(radius + ring, ring_top);
                self.gl.uniform_2_f32(
                    self.gradient_border_uniforms.size.as_ref(),
                    panel_w + 2.0 * ring,
                    panel_h + 2.0 * ring,
                );
                self.gl.uniform_4_f32(
                    self.gradient_border_uniforms.rect.as_ref(),
                    x - ring,
                    y - ring,
                    panel_w + 2.0 * ring,
                    panel_h + 2.0 * ring,
                );
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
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
            for (geom, lens) in controls.iter().flatten() {
                self.gl.use_program(Some(self.border_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.border_uniforms.projection.as_ref(),
                    false,
                    proj,
                );
                let [tx, ty, tw, th] = geom.track;
                self.sysui_fill_rounded(
                    tx,
                    ty,
                    tw,
                    th,
                    th * 0.5,
                    UiPalette::faded(ui.track, content_a),
                );
                if let Some([fx, fy, fw, fh]) = geom.fill {
                    self.sysui_fill_rounded(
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
                    self.ui_fill_surface(proj, lens, gx, gy, gw, gh, gh * 0.5, ui.chip, content_a);
                } else {
                    self.sysui_fill_rounded(
                        gx,
                        gy,
                        gw,
                        gh,
                        gh * 0.5,
                        UiPalette::faded(ui.control_thumb_fill(), content_a),
                    );
                    self.sysui_stroke_rounded(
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
            let text_rect = self.bind_panel_text(proj, content_a);
            let previous_scissor_enabled = self.gl.is_enabled(glow::SCISSOR_TEST);
            let mut previous_scissor = [0; 4];
            self.gl
                .get_parameter_i32_slice(glow::SCISSOR_BOX, &mut previous_scissor);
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
                for ([px, py], clip) in passes {
                    self.gl
                        .uniform_4_f32(text_rect.as_ref(), px, py, w as f32, h as f32);
                    self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                    let draw = |region| {
                        self.sysui_apply_list_clip(
                            region,
                            previous_scissor,
                            previous_scissor_enabled,
                        );
                        self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                    };
                    if slot == 2 && overlay.hub().is_none() {
                        let cutouts = [
                            controls[0].as_ref().map(|(geom, _)| geom.ink_cutout),
                            controls[1].as_ref().map(|(geom, _)| geom.ink_cutout),
                            switch_cutouts[0],
                            switch_cutouts[1],
                            switch_cutouts[2],
                        ];
                        for region in
                            panel::control_text_clips([px, py, w as f32, h as f32], clip, cutouts)
                        {
                            draw(region);
                        }
                    } else {
                        draw(clip);
                    }
                }
            }
            self.sysui_apply_list_clip(None, previous_scissor, previous_scissor_enabled);
            if let (Some(frame), Some((tex, w, h))) = (detail.image, image)
                && let Some([ix, iy, iw, ih]) = panel::letterbox(frame, w as f32, h as f32)
            {
                self.gl.uniform_4_f32(text_rect.as_ref(), ix, iy, iw, ih);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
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
                    self.sysui_apply_list_clip(clip, previous_scissor, previous_scissor_enabled);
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
                    self.gl.uniform_4_f32(text_rect.as_ref(), ix, iy, iw, ih);
                    self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                    self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                }
            }
            self.sysui_apply_list_clip(None, previous_scissor, previous_scissor_enabled);

            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
    }

    /// Rasterize (and cache) one toast's title/body and action-label textures.
    fn update_toast_textures(&mut self, id: u64, toast: &crate::backend::api::ToastNotification) {
        if self.toast_textures.contains_key(&id) {
            return;
        }
        let config = crate::config::CONFIG.load();
        let description = config.system_ui_font();
        let size = crate::backend::compositor_font::ui_font_pixel_size(description);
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
        let title = fit(
            &toast.title,
            toast_layout::max_text_width(self.screen_w as f32),
        );
        set.text[0] = if toast.app.is_empty() {
            self.rasterize_toast_text(&title, description, size, ui.value_ink)
        } else {
            let sender = fit(
                &toast.app,
                toast_layout::max_text_width(self.screen_w as f32),
            );
            self.rasterize_toast_title_with_sender(&sender, &title, description, size, ui)
        };
        let body = fit(
            &toast.body,
            toast_layout::max_text_width(self.screen_w as f32),
        );
        set.text[1] = self.rasterize_toast_text(&body, description, size, ui.label_ink);
        for action in &toast.actions {
            let text = fit(
                &action.label,
                toast_layout::max_action_label_width(self.screen_w as f32),
            );
            set.buttons
                .push(self.rasterize_toast_text(&text, description, size, ui.chip_ink));
        }
        self.toast_textures.insert(id, set);
    }

    /// The title texture of a card with a known sender: the dim attribution
    /// line baked directly above the bright title, so both lines share one
    /// upload and the card layout reads their combined height from it.
    fn rasterize_toast_title_with_sender(
        &self,
        sender: &str,
        title: &str,
        description: &str,
        size: f32,
        ui: &UiPalette,
    ) -> Option<(glow::Texture, u32, u32)> {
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
        self.upload_toast_texture(&pixels, w, h)
    }

    /// Upload one line of toast text as a texture; `None` for empty text.
    fn rasterize_toast_text(
        &self,
        text: &str,
        description: &str,
        size: f32,
        color: [u8; 4],
    ) -> Option<(glow::Texture, u32, u32)> {
        if text.is_empty() {
            return None;
        }
        let (pixels, w, h) =
            crate::backend::compositor_font::render_ui_text_to_rgba(text, description, size, color);
        self.upload_toast_texture(&pixels, w, h)
    }

    /// Upload an already-rasterized toast text buffer; `None` for a
    /// degenerate one.
    fn upload_toast_texture(
        &self,
        pixels: &[u8],
        w: u32,
        h: u32,
    ) -> Option<(glow::Texture, u32, u32)> {
        if w == 0 || h == 0 {
            return None;
        }
        unsafe {
            let tex = self.gl.create_texture().ok()?;
            self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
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
            for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                self.gl
                    .tex_parameter_i32(glow::TEXTURE_2D, filter, glow::LINEAR as i32);
            }
            self.gl.bind_texture(glow::TEXTURE_2D, None);
            Some((tex, w, h))
        }
    }

    /// Transient notification cards stacked in the top-right corner: rounded
    /// card, drop shadow, urgency accent stripe, title over dimmer body, an
    /// optional row of action chips, and a fade in/out envelope shared with
    /// the Wayland backend.
    fn render_toasts(&mut self, proj: &[f32; 16]) {
        let now = std::time::Instant::now();
        let removed = self.toast_stack.prune(now);
        self.free_toast_textures(&removed);
        if self.toast_stack.is_empty() {
            self.toast_rects.clear();
            self.refresh_toast_hover(now);
            self.sync_toast_input_shape();
            return;
        }
        // Rebuilt below from the cards actually drawn this frame, so
        // hover/click hit-testing never sees stale geometry.
        self.toast_rects.clear();

        // A card's textures are rasterized once, so only a card without a
        // set yet needs its strings; in the steady state nothing is cloned.
        let missing: Vec<(u64, crate::backend::api::ToastNotification)> = self
            .toast_stack
            .iter()
            .filter(|toast| !self.toast_textures.contains_key(&toast.id))
            .map(|toast| (toast.id, toast.notification.clone()))
            .collect();
        for (id, notification) in &missing {
            self.update_toast_textures(*id, notification);
        }
        // The draw loop reads plain data off each card: id, urgency, alpha.
        let toasts: Vec<(u64, u8, f32)> = self
            .toast_stack
            .iter()
            .map(|toast| (toast.id, toast.notification.urgency, toast.alpha(now)))
            .collect();

        let ui = ui_theme::palette();
        self.ensure_glass_backdrop(ui);
        let motion_enabled = crate::config::CONFIG.load().motion_enabled();
        let button_hover = self.toast_button_hover;
        use crate::backend::compositor_common::toast;
        let (pad, pad_left) = toast::card_pad(self.screen_w as f32);

        // The stack hangs off the bar; the shared geometry owns the OSD slot
        // reservation and the per-card offsets so both backends place the
        // stack identically.
        let dock = self.island_dock();
        let hud_h = if self.debug_hud {
            self.hud_island.size().1
        } else {
            0.0
        };
        let stack_limit = dock.stack_limit();
        let mut top = toast::stack_start_in(self.osd_slot.get().is_some(), hud_h, stack_limit);

        unsafe {
            self.gl.bind_vertex_array(Some(self.quad_vao));
            for &(id, urgency, alpha) in &toasts {
                // Borrowed for the whole card: the texture set is keyed by id
                // and read in place, so no per-frame copy of the button Vec.
                let set = self.toast_textures.get(&id);
                let slots = set.map(|set| set.text).unwrap_or([None, None]);
                let (title_w, title_h) = slots[0]
                    .map(|(_, w, h)| (w as f32, h as f32))
                    .unwrap_or((0.0, 0.0));
                let (body_w, body_h) = slots[1]
                    .map(|(_, w, h)| (w as f32, h as f32))
                    .unwrap_or((0.0, 0.0));
                let button_widths: Vec<f32> = set
                    .map(|set| {
                        set.buttons
                            .iter()
                            .map(|slot| slot.map(|(_, w, _)| w as f32).unwrap_or(0.0))
                            .collect()
                    })
                    .unwrap_or_default();
                let content_w = title_w
                    .max(body_w)
                    .max(toast::action_row_width(&button_widths))
                    .clamp(
                        toast::min_text_width(self.screen_w as f32),
                        toast::max_text_width(self.screen_w as f32) as f32,
                    );
                let target_w = content_w + pad_left + pad;
                let mut target_h = 2.0 * pad + title_h;
                if body_h > 0.0 {
                    target_h += toast::body_gap(self.screen_h as f32) + body_h;
                }
                if !button_widths.is_empty() {
                    target_h += toast::action_row_extra_h(&button_widths, content_w);
                }
                if !toast::stack_room(top, target_h, stack_limit) {
                    break;
                }

                let (card_w, card_h) =
                    self.toast_stack
                        .advance_motion(id, now, target_w, target_h, motion_enabled);
                let [x, y, ..] = dock.contained_rect(card_w, card_h, top);
                // The chip row hangs under the text block, aligned with it,
                // wrapping to the placed card's inner width.
                let text_bottom = pad
                    + title_h
                    + if body_h > 0.0 {
                        toast::body_gap(self.screen_h as f32) + body_h
                    } else {
                        0.0
                    };
                let inner_w = (card_w - pad_left - pad).max(0.0);
                let button_rects = toast::action_row_layout(
                    &button_widths,
                    x + pad_left,
                    y + text_bottom + toast::action_row_top_gap(content_w),
                    inner_w,
                );
                // Only the card actually touching the bar squares off; the
                // dock also refuses to square anything when there is no bar.
                let (radius_top, radius) = dock.radii(card_h, ui.toast_radius, top);
                let a = alpha;
                let opened = (card_w / target_w.max(1.0)).clamp(0.0, 1.0);
                let content_a = a * opened * opened;
                let accent = match urgency {
                    2 => toast::urgency_accent(2),
                    0 => toast::urgency_accent(0),
                    _ => self.border_gradient_color_a,
                };

                self.ui_fill_island(
                    proj, ui, x, y, card_w, card_h, radius, radius_top, ui.toast, a,
                );
                if let Some([sx, sy, sw, sh]) = toast::stripe_rect([x, y, card_w, card_h]) {
                    self.sysui_fill_rounded(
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
                    let hovered = button_hover == Some((id, index));
                    let fill = if hovered {
                        [accent[0], accent[1], accent[2], 0.45 * content_a]
                    } else {
                        UiPalette::faded(ui.chip, content_a)
                    };
                    self.sysui_fill_rounded(
                        rect[0],
                        rect[1],
                        rect[2],
                        rect[3],
                        ui.chip_radius_for(rect[3]),
                        fill,
                    );
                    self.sysui_stroke_rounded(
                        rect[0],
                        rect[1],
                        rect[2],
                        rect[3],
                        ui.chip_radius_for(rect[3]),
                        1.0,
                        [accent[0], accent[1], accent[2], 0.8 * content_a],
                    );
                }

                self.gl.use_program(Some(self.hud_text_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.hud_text_uniforms.projection.as_ref(),
                    false,
                    proj,
                );
                self.gl
                    .uniform_1_i32(self.hud_text_uniforms.texture.as_ref(), 0);
                self.gl
                    .uniform_1_f32(self.hud_text_uniforms.opacity.as_ref(), content_a);
                self.gl.active_texture(glow::TEXTURE0);
                if let Some((tex, w, h)) = slots[0] {
                    self.gl.uniform_4_f32(
                        self.hud_text_uniforms.rect.as_ref(),
                        x + pad_left,
                        y + pad,
                        w as f32,
                        h as f32,
                    );
                    self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                    self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                }
                if let Some((tex, w, h)) = slots[1] {
                    self.gl.uniform_4_f32(
                        self.hud_text_uniforms.rect.as_ref(),
                        x + pad_left,
                        y + pad + title_h + 6.0,
                        w as f32,
                        h as f32,
                    );
                    self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                    self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                }
                for (index, rect) in button_rects.iter().enumerate() {
                    if let Some((tex, w, h)) =
                        set.and_then(|set| set.buttons.get(index).copied().flatten())
                    {
                        // Centered in the chip.
                        self.gl.uniform_4_f32(
                            self.hud_text_uniforms.rect.as_ref(),
                            rect[0] + (rect[2] - w as f32) / 2.0,
                            rect[1] + (rect[3] - h as f32) / 2.0,
                            w as f32,
                            h as f32,
                        );
                        self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                        self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                    }
                }

                // Recorded after the last draw that reads them, so the rects
                // move into the hit-test table instead of being cloned.
                self.toast_rects.push(toast::ToastRects {
                    id,
                    card: [x, y, card_w, card_h],
                    buttons: button_rects,
                });

                top = toast::stack_next_in(top, target_h, stack_limit);
            }
            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
        // Cards re-flow when a neighbour expires, so one can slide under — or
        // out from under — a motionless pointer. The pause follows the
        // geometry just recorded, not the last motion event.
        self.refresh_toast_hover(now);
        self.sync_toast_input_shape();
    }

    /// Give the overlay the INPUT shape [`toast_input_shape`] derives from the
    /// cards just recorded, when that set changed.
    ///
    /// Called from both exits of the toast pass, so the shaped region is
    /// always exactly the geometry `compositor_click_toast` hit-tests
    /// against: the overlay never takes a press the hit-test would call a
    /// miss, and an emptied stack hands every pixel back to the clients on
    /// the same frame that stops drawing the last card.
    ///
    /// A refused request leaves the recorded shape alone, so the next toast
    /// frame retries rather than believing a shape the server never applied.
    fn sync_toast_input_shape(&mut self) {
        let shape = toast_input_shape(&self.toast_rects);
        if shape == self.overlay_input_shape {
            return;
        }
        let applied = self
            .conn
            .set_overlay_input_shape(self.overlay_window, &shape);
        match applied {
            Ok(()) => self.overlay_input_shape = shape,
            Err(error) => {
                log::warn!("compositor: could not shape the overlay to the toast cards: {error}");
            }
        }
    }

    /// Upload the shared Eva typography only when content, font or theme changes.
    fn update_eva_texture(&mut self, text: &str, width: u32, now: std::time::Instant) {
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
            unsafe { self.gl.delete_texture(tex) };
        }
        let (pixels, w, h) = (&raster.pixels, raster.width, raster.height);
        if w == 0 || h == 0 {
            return;
        }
        unsafe {
            if let Ok(tex) = self.gl.create_texture() {
                self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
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
                for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                    self.gl
                        .tex_parameter_i32(glow::TEXTURE_2D, filter, glow::LINEAR as i32);
                }
                self.gl.bind_texture(glow::TEXTURE_2D, None);
                self.eva_texture = Some((cache_key, tex, w, h));
            }
        }
    }

    fn update_osd_texture(&mut self, text: &str) {
        if self
            .osd_texture
            .as_ref()
            .is_some_and(|(cached, _, _, _)| cached == text)
        {
            return;
        }
        if let Some((_, tex, _, _)) = self.osd_texture.take() {
            unsafe { self.gl.delete_texture(tex) };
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
            if let Ok(tex) = self.gl.create_texture() {
                self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                self.gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    w as i32,
                    h as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(&pixels)),
                );
                for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                    self.gl
                        .tex_parameter_i32(glow::TEXTURE_2D, filter, glow::LINEAR as i32);
                }
                self.gl.bind_texture(glow::TEXTURE_2D, None);
                self.osd_texture = Some((text.to_string(), tex, w, h));
            }
        }
    }

    /// Draw the single immutable atlas node; this is not retirement evidence.
    fn render_companion_node(&mut self, proj: &[f32; 16]) {
        let Some(node) = self.companion_node.clone() else {
            if let Some((_, tex)) = self.companion_texture.take() {
                unsafe {
                    self.gl.delete_texture(tex);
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
                    self.gl.delete_texture(tex);
                }
                let Ok(tex) = self.gl.create_texture() else {
                    return;
                };
                self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                self.gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    node.width as i32,
                    node.height as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(&node.pixels)),
                );
                for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                    self.gl
                        .tex_parameter_i32(glow::TEXTURE_2D, filter, glow::LINEAR as i32);
                }
                self.companion_texture = Some((node.revision, tex));
            }
            let Some((_, tex)) = self.companion_texture else {
                return;
            };
            self.gl.bind_vertex_array(Some(self.quad_vao));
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
            self.gl.active_texture(glow::TEXTURE0);
            let [x, y, w, h] = node.rect;
            self.gl
                .uniform_4_f32(self.hud_text_uniforms.rect.as_ref(), x, y, w, h);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            self.companion_drawn_this_frame = self.gl.get_error() == glow::NO_ERROR;
            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
    }

    fn render_eva_overlay(&mut self, proj: &[f32; 16]) {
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
        self.update_eva_texture(&text, self.eva_overlay.text_width(rect[2]), now);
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
        self.ensure_glass_backdrop(ui);
        unsafe {
            self.gl.bind_vertex_array(Some(self.quad_vao));
            self.ui_fill_island(
                proj,
                ui,
                x,
                y,
                w,
                h,
                ui.osd_radius,
                ui.osd_radius,
                ui.osd,
                alpha,
            );
            let rail_width = (w - 48.0).clamp(1.0, 32.0);
            let rail_height = 2.0_f32.min(h * 0.2);
            self.sysui_fill_rounded(
                x + (w - rail_width) * 0.5,
                y + 10.0_f32.min(h * 0.15),
                rail_width,
                rail_height,
                rail_height * 0.5,
                [accent[0], accent[1], accent[2], alpha],
            );
            // Microphone input and verified task completion are separate
            // measurements. Neither acquires time-driven/fake activity.
            for ([bx, by, bw, bh], active) in mic_bars {
                let color = if active { mic_color } else { ui.slider_track };
                self.sysui_fill_rounded(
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
                        px,
                        py,
                        width,
                        ph,
                        (ph * 0.5).min(width * 0.5),
                        [0.30, 0.49, 0.90, alpha],
                    );
                }
            }
            self.gl.use_program(Some(self.hud_text_program));
            self.gl.uniform_matrix_4_f32_slice(
                self.hud_text_uniforms.projection.as_ref(),
                false,
                proj,
            );
            self.gl
                .uniform_1_i32(self.hud_text_uniforms.texture.as_ref(), 0);
            self.gl
                .uniform_1_f32(self.hud_text_uniforms.opacity.as_ref(), alpha);
            self.gl.active_texture(glow::TEXTURE0);
            let [tx, ty, lw, lh] = self.eva_overlay.text_rect(rect, [tw, th]);
            self.gl
                .uniform_4_f32(self.hud_text_uniforms.rect.as_ref(), tx, ty, lw, lh);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
    }

    fn render_osd(&mut self, proj: &[f32; 16]) {
        let now = std::time::Instant::now();
        if self.osd_slot.prune(now) {
            if let Some((_, tex, _, _)) = self.osd_texture.take() {
                unsafe { self.gl.delete_texture(tex) };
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
        self.update_osd_texture(&text);
        let Some((tex, text_w, text_h)) =
            self.osd_texture.as_ref().map(|&(_, tex, w, h)| (tex, w, h))
        else {
            return;
        };

        let ui = ui_theme::palette();
        self.ensure_glass_backdrop(ui);
        // The very target `OsdSlot::spring_animating` derives, so the pump
        // query and this advance can never drift apart.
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
        let hud_h = if self.debug_hud {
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
            self.gl.bind_vertex_array(Some(self.quad_vao));

            // No drop shadow: the top edge is flush with the bar, and a shadow
            // spreading up over it is exactly the seam the effect removes.
            self.ui_fill_island(proj, ui, x, y, cw, ch, radius, radius_top, ui.osd, a);

            // Progress bar: dim track + accent fill. Label-only kinds (media)
            // report no fill and give the whole card to the text.
            if let Some(fill) = fill
                && let Some((track, fill_r)) =
                    crate::backend::compositor_common::osd::slider_bar([x, y, cw, ch], fill)
            {
                self.sysui_fill_rounded(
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
                        fill_r[0],
                        fill_r[1],
                        fill_r[2],
                        fill_r[3],
                        fill_r[3] / 2.0,
                        [fill_rgb[0], fill_rgb[1], fill_rgb[2], 0.95 * content_a],
                    );
                }
            }

            self.gl.use_program(Some(self.hud_text_program));
            self.gl.uniform_matrix_4_f32_slice(
                self.hud_text_uniforms.projection.as_ref(),
                false,
                proj,
            );
            self.gl
                .uniform_1_i32(self.hud_text_uniforms.texture.as_ref(), 0);
            self.gl
                .uniform_1_f32(self.hud_text_uniforms.opacity.as_ref(), content_a);
            self.gl.active_texture(glow::TEXTURE0);
            let [lx, ly, lw, lh] = crate::backend::compositor_common::osd::label_rect(
                [x, y, cw, ch],
                text_w as f32,
                text_h as f32,
                fill.is_some(),
            );
            self.gl
                .uniform_4_f32(self.hud_text_uniforms.rect.as_ref(), lx, ly, lw, lh);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
    }

    /// Rasterize (and cache) the REC-chip label texture; re-render only when
    /// the shown second flips. Same text-keyed caching rule as the OSD label.
    fn update_recording_indicator_texture(&mut self, text: &str) {
        if self
            .recording_indicator_texture
            .as_ref()
            .is_some_and(|(cached, _, _, _)| cached == text)
        {
            return;
        }
        if let Some((_, tex, _, _)) = self.recording_indicator_texture.take() {
            unsafe { self.gl.delete_texture(tex) };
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
            if let Ok(tex) = self.gl.create_texture() {
                self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                self.gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    w as i32,
                    h as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(&pixels)),
                );
                for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                    self.gl
                        .tex_parameter_i32(glow::TEXTURE_2D, filter, glow::LINEAR as i32);
                }
                self.gl.bind_texture(glow::TEXTURE_2D, None);
                self.recording_indicator_texture = Some((text.to_string(), tex, w, h));
            }
        }
    }

    /// The persistent "recording in progress" chip: a red dot and a running
    /// clock in each visible output's bottom-right corner. Ordinary frame
    /// readbacks precede this draw; cached transitions have separate capture
    /// semantics. Returns the largest drawn chip height for MIC stacking.
    fn render_recording_indicator(&mut self, proj: &[f32; 16]) -> Option<f32> {
        use crate::backend::compositor_common::recording_indicator as indicator;

        let Some(label) = indicator::recording_indicator_label(
            self.recording_active,
            self.recording_started_at.map(|started| started.elapsed()),
            self.recording_microphone_omitted,
        ) else {
            // Recording stopped (or a broken encoder pipe cleared the flag
            // mid-recording): the label texture goes with the chip.
            if let Some((_, tex, _, _)) = self.recording_indicator_texture.take() {
                unsafe { self.gl.delete_texture(tex) };
            }
            return None;
        };
        self.update_recording_indicator_texture(&label);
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
            self.monitor_rects
                .iter()
                .map(|&(_, x, y, w, h)| (x, y, w, h)),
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
                self.gl.use_program(Some(self.border_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.border_uniforms.projection.as_ref(),
                    false,
                    proj,
                );
                self.gl.bind_vertex_array(Some(self.quad_vao));
                // Flat pill rather than frosted glass: the chip is up for the
                // whole recording, and a glass backdrop re-blurs the screen on
                // every one of those frames.
                self.sysui_fill_rounded(chip_x, chip_y, chip_w, chip_h, chip_h / 2.0, ui.osd);
                let mut rec_dot = indicator::dot_color();
                rec_dot[3] = indicator::dot_alpha(
                    self.recording_started_at
                        .map(|started| started.elapsed())
                        .unwrap_or_default(),
                );
                self.sysui_fill_rounded(
                    layout.dot[0],
                    layout.dot[1],
                    layout.dot[2],
                    layout.dot[3],
                    layout.dot[2].min(layout.dot[3]) * 0.5,
                    rec_dot,
                );

                self.gl.use_program(Some(self.hud_text_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.hud_text_uniforms.projection.as_ref(),
                    false,
                    proj,
                );
                self.gl
                    .uniform_1_i32(self.hud_text_uniforms.texture.as_ref(), 0);
                self.gl
                    .uniform_1_f32(self.hud_text_uniforms.opacity.as_ref(), 1.0);
                self.gl.active_texture(glow::TEXTURE0);
                self.gl.uniform_4_f32(
                    self.hud_text_uniforms.rect.as_ref(),
                    layout.text[0],
                    layout.text[1],
                    layout.text[2],
                    layout.text[3],
                );
                self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

                self.gl.bind_vertex_array(None);
                self.gl.use_program(None);
            }
            drawn_height = Some(drawn_height.map_or(chip_h, |height: f32| height.max(chip_h)));
        }
        drawn_height
    }

    /// Cache the MIC label texture; redraw only when elapsed seconds or phase change.
    fn update_mic_indicator_texture(&mut self, text: &str) {
        if self
            .mic_indicator_texture
            .as_ref()
            .is_some_and(|(cached, _, _, _)| cached == text)
        {
            return;
        }
        if let Some((_, tex, _, _)) = self.mic_indicator_texture.take() {
            unsafe { self.gl.delete_texture(tex) };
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
            if let Ok(tex) = self.gl.create_texture() {
                self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                self.gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    w as i32,
                    h as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(&pixels)),
                );
                for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                    self.gl
                        .tex_parameter_i32(glow::TEXTURE_2D, filter, glow::LINEAR as i32);
                }
                self.gl.bind_texture(glow::TEXTURE_2D, None);
                self.mic_indicator_texture = Some((text.to_string(), tex, w, h));
            }
        }
    }

    /// The persistent capture/finalization status chip for standalone audio
    /// recording: elapsed time with a live dot, or neutral saving status,
    /// parked in the REC
    /// chip's bottom-right slot — directly above the REC chip (`rec_chip_h`
    /// is the height it drew this frame) when both recordings run together.
    /// Shares the REC chip's ordinary post-capture draw stage. Cached
    /// transitions have separate capture semantics.
    fn render_mic_indicator(&mut self, proj: &[f32; 16], rec_chip_h: Option<f32>) -> Option<f32> {
        use crate::backend::compositor_common::recording_indicator as indicator;

        let Some(label) = indicator::mic_indicator_label(self.mic_indicator_status) else {
            // Standalone audio stopped: the label texture goes with the chip.
            if let Some((_, tex, _, _)) = self.mic_indicator_texture.take() {
                unsafe { self.gl.delete_texture(tex) };
            }
            return None;
        };
        self.update_mic_indicator_texture(&label);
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
            self.monitor_rects
                .iter()
                .map(|&(_, x, y, w, h)| (x, y, w, h)),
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
                self.gl.use_program(Some(self.border_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.border_uniforms.projection.as_ref(),
                    false,
                    proj,
                );
                self.gl.bind_vertex_array(Some(self.quad_vao));
                // Flat pill rather than frosted glass, same as the REC chip: the
                // chip is up for the whole recording, and a glass backdrop
                // re-blurs the screen on every one of those frames.
                self.sysui_fill_rounded(chip_x, chip_y, chip_w, chip_h, chip_h / 2.0, ui.osd);
                self.sysui_fill_rounded(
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

                self.gl.use_program(Some(self.hud_text_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.hud_text_uniforms.projection.as_ref(),
                    false,
                    proj,
                );
                self.gl
                    .uniform_1_i32(self.hud_text_uniforms.texture.as_ref(), 0);
                self.gl
                    .uniform_1_f32(self.hud_text_uniforms.opacity.as_ref(), 1.0);
                self.gl.active_texture(glow::TEXTURE0);
                self.gl.uniform_4_f32(
                    self.hud_text_uniforms.rect.as_ref(),
                    layout.text[0],
                    layout.text[1],
                    layout.text[2],
                    layout.text[3],
                );
                self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

                self.gl.bind_vertex_array(None);
                self.gl.use_program(None);
            }
            drawn_height = Some(drawn_height.map_or(chip_h, |height: f32| height.max(chip_h)));
        }
        drawn_height
    }

    fn update_capture_hint_texture(&mut self, text: &str) {
        if self
            .capture_hint_texture
            .as_ref()
            .is_some_and(|(cached, _, _, _)| cached == text)
        {
            return;
        }
        if let Some((_, tex, _, _)) = self.capture_hint_texture.take() {
            unsafe { self.gl.delete_texture(tex) };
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
            if let Ok(tex) = self.gl.create_texture() {
                self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                self.gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    w as i32,
                    h as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(&pixels)),
                );
                for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                    self.gl
                        .tex_parameter_i32(glow::TEXTURE_2D, filter, glow::LINEAR as i32);
                }
                self.gl.bind_texture(glow::TEXTURE_2D, None);
                self.capture_hint_texture = Some((text.to_string(), tex, w, h));
            }
        }
    }

    fn render_capture_hint(&mut self, proj: &[f32; 16], bottom_lift: f32) {
        use crate::backend::compositor_common::capture_hint as hint;

        let Some(label) = self.capture_hint.clone() else {
            if let Some((_, tex, _, _)) = self.capture_hint_texture.take() {
                unsafe { self.gl.delete_texture(tex) };
            }
            return;
        };
        self.update_capture_hint_texture(&label);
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
            self.gl.use_program(Some(self.border_program));
            self.gl.uniform_matrix_4_f32_slice(
                self.border_uniforms.projection.as_ref(),
                false,
                proj,
            );
            self.gl.bind_vertex_array(Some(self.quad_vao));
            self.sysui_fill_rounded(chip_x, chip_y, chip_w, chip_h, chip_h / 2.0, ui.osd);

            self.gl.use_program(Some(self.hud_text_program));
            self.gl.uniform_matrix_4_f32_slice(
                self.hud_text_uniforms.projection.as_ref(),
                false,
                proj,
            );
            self.gl
                .uniform_1_i32(self.hud_text_uniforms.texture.as_ref(), 0);
            self.gl
                .uniform_1_f32(self.hud_text_uniforms.opacity.as_ref(), 1.0);
            self.gl.active_texture(glow::TEXTURE0);
            self.gl.uniform_4_f32(
                self.hud_text_uniforms.rect.as_ref(),
                layout.text[0],
                layout.text[1],
                layout.text[2],
                layout.text[3],
            );
            self.gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
    }

    // =====================================================================
    // Feature 12: Screenshot
    // =====================================================================
    pub(crate) fn request_screenshot(
        &mut self,
        path: crate::backend::compositor_common::screenshot::ScreenshotDestination,
    ) -> Result<(), crate::backend::compositor_common::screenshot::ScreenshotBusy> {
        self.screenshot_requests.request_full(path)?;
        self.needs_render = true;
        Ok(())
    }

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

    /// Check if there's a single fullscreen opaque window covering the screen.
    /// If so, and fullscreen_unredirect is enabled, we can skip compositing.
    fn scene_requires_composition(
        &self,
        scene: &[(u32, i32, i32, u32, u32)],
        focused: Option<u32>,
    ) -> bool {
        if self.needs_postprocess()
            || self.frame_sync.as_ref().is_some_and(|sync| sync.needs_composition(scene))
            || self.needs_final_brightness()
            || self.screenshot_requests.has_pending()
            || screenshot_freeze_requires_composition(
                self.screenshot_freeze_pending,
                self.screenshot_freeze_fbo.is_some(),
            )
            || self.system_ui.is_some() || self.dock_group.is_some()
            || self.system_ui_dismiss.is_some()
            || self.window_reflow.is_animating()
            || self.eva_overlay.visible() || self.companion_node.is_some()
            || self.debug_hud
            || self.recording_active
            || self.remote_capture_active
            || self.recording_region_overlay.is_some()
            || self.desktop_visual_visible()
            || self.desktop_visual_pending()
            || self.waterlily.visible()
            || self.waterlily.dirty()
            || self.transition_start.is_some()
            || self.overview_active
            || self.overview_closing
            || self.expose_active
            || !self.expose_entries.is_empty()
            || self.snap_target.is_some()
            || self.peek_active
            || self.annotation_active
            || !self.annotation_strokes.is_empty()
            || self.screenshot_toolbar.is_some()
            || self.edge_glow_active
            || self.zoom_to_fit_window.is_some()
            || !self.particle_systems.is_empty()
            || !self.genie_active.is_empty()
            // An explicit Dock request may promote a durable CPU thumbnail
            // once.  This is a one-frame render demand, not a persistent
            // drawable-source claim: the marker is consumed even on failure.
            || self.genie_targets.keys().any(|x11_win| {
                self.minimized_windows.contains(x11_win)
                    && self.minimized_gpu_upload_pending(*x11_win)
            })
            || self.dock_preview.is_some_and(|preview| {
                self.minimized_gpu_upload_pending(preview.x11_win)
            })
            || minimized_dock_requires_composition(
                self.genie_targets.keys().any(|x11_win| {
                    self.minimized_windows.contains(x11_win)
                        && self.minimized_preview_drawable_source_available(*x11_win)
                }),
                self.dock_preview.is_some_and(|preview| {
                    !preview.awaiting_source
                        && self.minimized_preview_drawable_source_available(preview.x11_win)
                }),
                // A due retained-source CPU recapture needs exactly one frame
                // past fullscreen-unredirect and the make-current barrier.
                self.iconic_snapshot_recapture_pending(),
            )
            || !self.ripple_active.is_empty()
            || self.tickless_focus_or_wallpaper_animation_active()
            || self.pending_wallpaper.is_some()
            || !self.pending_monitor_wallpapers.is_empty()
            || (self.window_tabs_enabled
                && self.window_groups.iter().any(|group| {
                    crate::backend::compositor_common::window_tabs::wants_bar(group.tabs.len())
                }))
        {
            return true;
        }

        // Tilt can react to the next pointer event even while its current
        // target is neutral. Keeping composition enabled avoids a one-frame
        // hole where a fullscreen client remains unredirected as tilt starts.
        if self.window_tilt {
            return true;
        }

        // A fullscreen top-level window completely occludes the clients below
        // it, so only the candidate at the top of the stack can require
        // per-window composition here.  Looking at every scene entry made an
        // unrelated translucent window underneath a game permanently disable
        // fullscreen unredirect.
        scene.last().is_some_and(|&(win, _, _, _, _)| {
            self.windows.get(&win).is_some_and(|wt| {
                let direct_candidate =
                    window_prefers_direct_presentation(wt.is_fullscreen, wt.bypass_compositor);
                let radius = if direct_candidate {
                    0.0
                } else {
                    wt.corner_radius_override.unwrap_or(self.corner_radius)
                };
                let base_opacity = if focused == Some(win) {
                    self.active_opacity
                } else {
                    self.inactive_opacity
                };
                let opacity = wt.opacity_override.unwrap_or(base_opacity)
                    * wt.fade_opacity
                    * self.peek_opacity_for(&wt.class_name);
                wt.has_rgba
                    || wt.is_frosted
                    || wt.bounding_shape.is_some()
                    // Shadows, borders, and rounded corners live outside or
                    // clip the edge of an output-covering performance window.
                    // Suppress them for direct candidates so the composited
                    // fallback (while an overlay is visible) matches bypass.
                    || edge_effects_require_composition(
                        direct_candidate,
                        wt.is_fullscreen,
                        self.shadow_enabled,
                        self.border_enabled,
                        self.border_width,
                        radius,
                    )
                    || opacity < 1.0
                    || (wt.scale - 1.0).abs() > 0.001
                    || (wt.anim_scale - 1.0).abs() > 0.001
                    || wt.wobbly.is_some()
                    || !wt.motion_trail.is_empty()
                    || (self.attention_animation && wt.is_urgent)
            })
        })
    }

    /// Restore compositor ownership of a manually-unredirected window.
    ///
    /// On failure the window is still being presented by X directly, so keep
    /// the state and tell the caller to continue bypassing this frame. Drawing
    /// into the overlay while the server still owns the client would otherwise
    /// produce a blank/frozen frame and lose the only handle needed to retry.
    pub(super) fn restore_unredirected_window(&mut self, window: u32, reason: &str) -> bool {
        let confirm_pixmap_on_damage = self.graphics.is_gles();
        let result = self
            .conn
            .redirect_window_manual(window)
            .and_then(|_| self.conn.flush_x11());
        match result {
            Ok(()) => {
                if let Some(wt) = self.windows.get_mut(&window) {
                    // The server allocated a new backing pixmap while the
                    // window was unredirected; the old TFP binding is stale.
                    wt.pixmap_refresh.backing_changed(confirm_pixmap_on_damage);
                }
                self.needs_render = true;
                log::info!(
                    "compositor: re-redirected window 0x{:x} ({})",
                    window,
                    reason
                );
                true
            }
            Err(error) => {
                self.unredirected_window = Some(window);
                self.needs_render = true;
                log::warn!(
                    "{}: window 0x{:x} ({}): {}",
                    self.display_ctx("fullscreen: re-redirect window"),
                    window,
                    reason,
                    error
                );
                false
            }
        }
    }

    pub(super) fn check_fullscreen_unredirect(
        &mut self,
        scene: &[(u32, i32, i32, u32, u32)],
        focused: Option<u32>,
    ) -> bool {
        // The simulation layer cannot run while the X server presents a
        // fullscreen client directly. Restore redirection on its first frame.
        if self.scene_requires_composition(scene, focused) {
            if let Some(previous) = self.unredirected_window.take() {
                if !self.restore_unredirected_window(previous, "compositor effect became active") {
                    return true;
                }
            }
            return false;
        }
        if !self.fullscreen_unredirect {
            if let Some(previous) = self.unredirected_window.take() {
                if !self.restore_unredirected_window(previous, "feature disabled") {
                    return true;
                }
            }
            return false;
        }
        // Focus can move directly from one output-covering client to another,
        // and minimizing a directly-presented fullscreen client removes it
        // from the drawable scene before its replacement capture is ready.
        // In both cases restore the old owner first. The prior implementation
        // could overwrite `unredirected_window` with the new candidate and
        // permanently lose the only retry handle for the old client.
        if let Some(previous) = self.unredirected_window
            && direct_presentation_owner_changed(previous, focused)
        {
            self.unredirected_window = None;
            if !self.restore_unredirected_window(previous, "direct-presentation owner changed") {
                return true;
            }
        }
        // Only unredirect if the top, focused window is an opaque fullscreen
        // client or explicitly carries `_NET_WM_BYPASS_COMPOSITOR = 1`.
        if let Some(focused_win) = focused {
            if let Some((is_fullscreen, bypass_compositor, has_rgba, is_shaped)) =
                self.windows.get(&focused_win).map(|wt| {
                    (
                        wt.is_fullscreen,
                        wt.bypass_compositor,
                        wt.has_rgba,
                        wt.bounding_shape.is_some(),
                    )
                })
            {
                if window_prefers_direct_presentation(is_fullscreen, bypass_compositor)
                    && !has_rgba
                    && !is_shaped
                    && scene.last().is_some_and(|entry| entry.0 == focused_win)
                {
                    // Check if it covers the full screen
                    if let Some(&(_, x, y, w, h)) =
                        scene.iter().rfind(|&&(win, _, _, _, _)| win == focused_win)
                    {
                        if i64::from(x) <= 0
                            && i64::from(y) <= 0
                            && i64::from(x) + i64::from(w) >= i64::from(self.screen_w)
                            && i64::from(y) + i64::from(h) >= i64::from(self.screen_h)
                        {
                            // Unredirect: the X server draws directly
                            if self.unredirected_window == Some(focused_win) {
                                if let Err(error) = self.conn.flush_x11() {
                                    self.needs_render = true;
                                    log::warn!(
                                        "{}: retrying for 0x{:x}: {}",
                                        self.display_ctx("fullscreen unredirect: flush"),
                                        focused_win,
                                        error
                                    );
                                }
                                return true;
                            }
                            match self.conn.unredirect_window_manual(focused_win) {
                                Ok(()) => {
                                    // Once accepted by the connection, treat
                                    // the request as authoritative even if the
                                    // flush reports a transient error. Drawing
                                    // concurrently would be unsafe; the next
                                    // frame retries the flush above.
                                    self.unredirected_window = Some(focused_win);
                                    // Frames presented directly by X bypass the
                                    // compositor-owned snapshot. Retaining the
                                    // previous composited frame here would
                                    // mislabel stale pixels as the last scene.
                                    self.presented_scene_status.invalidate();
                                    if let Err(error) = self.conn.flush_x11() {
                                        self.needs_render = true;
                                        log::warn!(
                                            "{}: window 0x{:x}: {}",
                                            self.display_ctx("fullscreen unredirect: flush"),
                                            focused_win,
                                            error
                                        );
                                    } else {
                                        log::info!(
                                            "compositor: directly presenting window 0x{:x} (fullscreen={}, bypass_hint={})",
                                            focused_win,
                                            is_fullscreen,
                                            bypass_compositor,
                                        );
                                    }
                                    return true;
                                }
                                Err(error) => {
                                    self.needs_render = true;
                                    log::warn!(
                                        "{}: window 0x{:x}: {}",
                                        self.display_ctx("fullscreen: unredirect window"),
                                        focused_win,
                                        error
                                    );
                                    return false;
                                }
                            }
                        }
                    }
                }
            }
        }
        // Re-redirect if the window no longer covers the output, loses focus,
        // withdraws its bypass request, or explicitly inhibits bypass.
        if let Some(prev) = self.unredirected_window.take() {
            if !self.restore_unredirected_window(prev, "window no longer eligible") {
                return true;
            }
        }
        false
    }

    // ----- Rendering -----

    /// Compute a simple hash of the scene + focused window for skip-unchanged detection.
    pub(super) fn scene_hash(scene: &[(u32, i32, i32, u32, u32)], focused: Option<u32>) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        scene.hash(&mut hasher);
        focused.hash(&mut hasher);
        hasher.finish()
    }

    fn minimized_render_source(
        &mut self,
        x11_win: u32,
        purpose: ThumbnailPurpose,
    ) -> Option<MinimizedRenderSource> {
        // A CPU hit is promoted lazily after an independent GPU LRU eviction.
        // Restore never enters this helper, and its policy rejects both tiers
        // even if a future call site accidentally tries to use it.
        if purpose != ThumbnailPurpose::RestoreAnimation
            && self.consume_minimized_gpu_upload(x11_win)
            && self.ensure_minimized_gpu_snapshot(x11_win)
        {
            self.resume_minimized_preview_after_capture(x11_win);
        }
        let retained_visual = self.minimized_visuals.get(&x11_win);
        let retained_animation = self
            .genie_active
            .iter()
            .find(|animation| animation.x11_win == x11_win);
        let source = select_minimized_thumbnail_source(
            purpose,
            MinimizedThumbnailAvailability {
                live: self.windows.contains_key(&x11_win),
                retained: retained_visual.is_some() || retained_animation.is_some(),
                gpu: self.current_minimized_gpu_snapshot_available(x11_win),
                cpu: self.current_minimized_cpu_snapshot_available(x11_win),
            },
        )?;
        match source {
            ThumbnailSource::GpuSnapshot => {
                let snapshot = self.minimized_gpu_snapshots.get(&x11_win)?;
                Some(MinimizedRenderSource {
                    texture: snapshot.texture,
                    has_alpha: snapshot.has_alpha,
                    width: snapshot.width as f32,
                    height: snapshot.height as f32,
                    uv_rect: snapshot.uv_rect(),
                })
            }
            ThumbnailSource::RetainedVisual => retained_visual
                .map(|visual| MinimizedRenderSource {
                    texture: visual.gl_texture,
                    has_alpha: visual.has_rgba,
                    width: visual.w,
                    height: visual.h,
                    uv_rect: [0.0, 0.0, 1.0, 1.0],
                })
                .or_else(|| {
                    retained_animation.map(|animation| MinimizedRenderSource {
                        texture: animation.gl_texture,
                        has_alpha: animation.has_rgba,
                        width: animation.w,
                        height: animation.h,
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                    })
                }),
            ThumbnailSource::LiveMappedTexture => {
                self.windows
                    .get(&x11_win)
                    .map(|window| MinimizedRenderSource {
                        texture: window.gl_texture,
                        has_alpha: window.has_rgba,
                        width: window.w as f32,
                        height: window.h as f32,
                        uv_rect: [0.0, 0.0, 1.0, 1.0],
                    })
            }
            // A failed upload cannot be drawn directly by OpenGL. Keep the CPU
            // entry for a later retry and let the bar's icon remain visible.
            ThumbnailSource::CpuSnapshot | ThumbnailSource::Placeholder => None,
        }
    }

    fn render_dock_group(&mut self, projection: &[f32; 16]) {
        if self.dock_group.is_none() {
            for (_, texture, _, _) in self.dock_group_labels.drain(..) {
                unsafe {
                    self.gl.delete_texture(texture);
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
                    self.gl.delete_texture(texture);
                }
            }
            for item in &group.windows {
                let (pixels, w, h) = dock_group::raster_label(&item.title, font, width, &ui);
                unsafe {
                    let Ok(texture) = self.gl.create_texture() else {
                        // Keep a missing slot so the next title cannot shift.
                        self.dock_group_label_style = None;
                        break;
                    };
                    self.gl.active_texture(glow::TEXTURE0);
                    self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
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
                    self.gl.tex_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        glow::RGBA as i32,
                        w as i32,
                        h as i32,
                        0,
                        glow::RGBA,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(&pixels)),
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
            self.gl.bind_vertex_array(Some(self.quad_vao));
            self.ui_fill_island(
                projection, &ui, frame[0], frame[1], frame[2], frame[3], 16., 16., backing, 1.,
            );
            for (i, (item, rect)) in group.windows.iter().zip(cards).enumerate() {
                if i == group.selected {
                    self.ui_fill_island(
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
                    );
                }
                self.ui_fill_island(
                    projection, &ui, rect[0], rect[1], rect[2], rect[3], 8., 8., inner, 1.,
                );
                let source = self.minimized_render_source(
                    item.window.raw() as u32,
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
                    self.paint_system_ui_preview(projection, source, image, 1.);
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
                    };
                    let Some(label_rect) = dock_group::label_frame(rect, w, h) else {
                        continue;
                    };
                    self.paint_system_ui_preview(projection, label, label_rect, 1.);
                }
            }
            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
        self.dock_group = Some(group);
    }

    fn render_dock_preview(&mut self, projection: &[f32; 16]) {
        let Some(preview) = self.dock_preview else {
            return;
        };
        if preview.opacity <= 0.001 {
            return;
        }
        let Some(source) =
            self.minimized_render_source(preview.x11_win, ThumbnailPurpose::HoverPreview)
        else {
            return;
        };
        let output_bounds = output_bounds_for_anchor(
            preview.anchor,
            self.monitor_rects.iter().map(|&(_, x, y, w, h)| {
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
        let (x, y, w, h) = (
            rect.x as f32,
            rect.y as f32,
            rect.width as f32,
            rect.height as f32,
        );

        unsafe {
            // A compact shadow separates the preview from both light and dark
            // wallpapers while retaining the rounded macOS floating-card
            // silhouette.
            self.gl.use_program(Some(self.shadow_program));
            self.gl.uniform_matrix_4_f32_slice(
                self.shadow_uniforms.projection.as_ref(),
                false,
                projection,
            );
            self.gl.uniform_4_f32(
                self.shadow_uniforms.shadow_color.as_ref(),
                0.0,
                0.0,
                0.0,
                0.32 * preview.opacity,
            );
            self.gl
                .uniform_1_f32(self.shadow_uniforms.spread.as_ref(), 16.0);
            self.gl
                .uniform_1_f32(self.shadow_uniforms.radius.as_ref(), 14.0);
            self.gl.uniform_4_f32(
                self.shadow_uniforms.rect.as_ref(),
                x - 16.0,
                y - 12.0,
                w + 32.0,
                h + 32.0,
            );
            self.gl
                .uniform_2_f32(self.shadow_uniforms.size.as_ref(), w, h);
            self.gl.bind_vertex_array(Some(self.quad_vao));
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

            self.gl.use_program(Some(self.program));
            self.gl.uniform_matrix_4_f32_slice(
                self.win_uniforms.projection.as_ref(),
                false,
                projection,
            );
            self.gl
                .uniform_4_f32(self.win_uniforms.rect.as_ref(), x, y, w, h);
            self.gl.uniform_2_f32(self.win_uniforms.size.as_ref(), w, h);
            self.gl.uniform_1_i32(self.win_uniforms.texture.as_ref(), 0);
            self.gl.uniform_1_f32(
                self.win_uniforms.opacity.as_ref(),
                if source.has_alpha {
                    -preview.opacity
                } else {
                    preview.opacity
                },
            );
            self.gl
                .uniform_1_f32(self.win_uniforms.radius.as_ref(), 14.0);
            self.gl.uniform_1_f32(self.win_uniforms.dim.as_ref(), 1.0);
            self.gl.uniform_1_f32(self.win_uniforms.desat.as_ref(), 0.0);
            self.gl.uniform_4_f32(
                self.win_uniforms.uv_rect.as_ref(),
                source.uv_rect[0],
                source.uv_rect[1],
                source.uv_rect[2],
                source.uv_rect[3],
            );
            self.gl
                .uniform_1_f32(self.win_uniforms.ripple_progress.as_ref(), 0.0);
            self.gl
                .uniform_1_f32(self.win_uniforms.ripple_amplitude.as_ref(), 0.0);
            self.gl.active_texture(glow::TEXTURE0);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(source.texture));
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            self.gl.bind_texture(glow::TEXTURE_2D, None);
            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
    }

    fn render_minimized_dock_items(&mut self, projection: &[f32; 16]) {
        // The four-panel Dock paints title buttons rather than thumbnail
        // slots. Keep these targets for Genie/restore and hover previews,
        // without drawing a second window image over the native button text.
        if crate::config::CONFIG.load().desktop_shell_enabled() {
            return;
        }
        let preview = self
            .dock_preview
            .map(|preview| (u64::from(preview.x11_win), preview.anchor, preview.opacity));
        let targets: Vec<_> = self
            .genie_targets
            .iter()
            .filter(|(x11_win, _)| {
                self.minimized_windows.contains(x11_win)
                    && !self
                        .genie_active
                        .iter()
                        .any(|animation| animation.x11_win == **x11_win)
            })
            .map(|(&x11_win, &target)| (x11_win, target))
            .collect();
        if targets.is_empty() {
            return;
        }
        unsafe {
            self.gl.use_program(Some(self.program));
            self.gl.uniform_matrix_4_f32_slice(
                self.win_uniforms.projection.as_ref(),
                false,
                projection,
            );
            self.gl.uniform_1_i32(self.win_uniforms.texture.as_ref(), 0);
            self.gl.uniform_1_f32(self.win_uniforms.dim.as_ref(), 1.0);
            self.gl.uniform_1_f32(self.win_uniforms.desat.as_ref(), 0.0);
            self.gl
                .uniform_1_f32(self.win_uniforms.ripple_progress.as_ref(), 0.0);
            self.gl
                .uniform_1_f32(self.win_uniforms.ripple_amplitude.as_ref(), 0.0);
            self.gl.bind_vertex_array(Some(self.quad_vao));
            self.gl.active_texture(glow::TEXTURE0);

            resolve_and_draw_each(
                self,
                targets,
                |compositor, (x11_win, stable_target)| {
                    let target =
                        dock_item_preview_target(u64::from(x11_win), stable_target, preview)?;
                    let source = compositor
                        .minimized_render_source(x11_win, ThumbnailPurpose::StaticDockCard)?;
                    (source.width > 0.0 && source.height > 0.0).then_some((source, target))
                },
                |compositor, (source, target)| {
                    // Draw before resolving the next item. That next resolve
                    // may perform a lazy CPU upload and delete this texture as
                    // the independent minimized-GPU cache's LRU victim.
                    let fit = (target.width / source.width).min(target.height / source.height);
                    let width = (source.width * fit).max(1.0);
                    let height = (source.height * fit).max(1.0);
                    let x = target.x + (target.width - width) * 0.5;
                    let y = target.y + (target.height - height) * 0.5;
                    compositor.gl.uniform_4_f32(
                        compositor.win_uniforms.rect.as_ref(),
                        x,
                        y,
                        width,
                        height,
                    );
                    compositor.gl.uniform_2_f32(
                        compositor.win_uniforms.size.as_ref(),
                        width,
                        height,
                    );
                    compositor.gl.uniform_1_f32(
                        compositor.win_uniforms.opacity.as_ref(),
                        if source.has_alpha { -1.0 } else { 1.0 },
                    );
                    compositor.gl.uniform_1_f32(
                        compositor.win_uniforms.radius.as_ref(),
                        5.0_f32.min(height * 0.5),
                    );
                    compositor.gl.uniform_4_f32(
                        compositor.win_uniforms.uv_rect.as_ref(),
                        source.uv_rect[0],
                        source.uv_rect[1],
                        source.uv_rect[2],
                        source.uv_rect[3],
                    );
                    compositor
                        .gl
                        .bind_texture(glow::TEXTURE_2D, Some(source.texture));
                    compositor.gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                },
            );
            self.gl.bind_texture(glow::TEXTURE_2D, None);
            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
    }

    fn draw_wallpaper_layer(
        &self,
        texture: glow::Texture,
        mode: WallpaperMode,
        img_w: u32,
        img_h: u32,
        area: (f32, f32, f32, f32),
        opacity: f32,
    ) {
        if opacity <= 0.0 {
            return;
        }
        let (rx, ry, rw, rh) = compute_wallpaper_rect(mode, area, img_w, img_h);
        unsafe {
            self.gl
                .uniform_1_f32(self.win_uniforms.opacity.as_ref(), opacity);
            self.gl
                .uniform_4_f32(self.win_uniforms.rect.as_ref(), rx, ry, rw, rh);
            self.gl
                .uniform_2_f32(self.win_uniforms.size.as_ref(), rw, rh);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
        }
    }

    /// Render a composited frame.
    ///
    /// `scene` is an ordered list of (x11_win, x, y, w, h) from bottom to top.
    /// `focused` is the X11 window ID of the focused window (if any).
    /// Returns true if a frame was rendered.
    pub(crate) fn render_frame(
        &mut self,
        scene: &[(u32, i32, i32, u32, u32)],
        focused: Option<u32>,
    ) -> bool {
        if let Some(guard) = &mut self.native_loss_guard {
            guard.expire(std::time::Instant::now());
            if guard.needs_frame() && self.windows.contains_key(&guard.binding().claim.window_xid) {
                guard.invalidate();
            }
            if guard.waiting_for_sbc() {
                let completed = self
                    .oml
                    .as_ref()
                    .and_then(|oml| oml.get_sync_values())
                    .map(|(_, _, sbc)| sbc);
                guard.observe_sbc(completed);
            }
        }
        let terminal_slide_clip = self
            .terminal_slide_clip
            .map(|(id, rect)| (id, gl_scissor(rect, self.screen_w, self.screen_h)));
        let clip_for = |window| {
            terminal_slide_clip
                .filter(|(id, _)| *id == window)
                .map(|(_, clip)| clip)
        };
        let completed = self
            .companion_pending_presentation
            .as_ref()
            .is_some_and(|(target, _)| {
                self.oml
                    .as_ref()
                    .is_some_and(|oml| oml.swap_completed(*target))
            });
        if completed {
            if let Some((serial, ticket)) = self.companion_pending_presentation.take() {
                crate::backend::compositor_common::companion_scene::confirm_frame_evidence(
                    "x11-root",
                    ticket,
                    serial as u64,
                );
            }
        }
        self.companion_drawn_this_frame = false;
        let mut companion_frame_evidence =
            crate::backend::compositor_common::companion_scene::FrameEvidence::capture(
                self.companion_node.as_ref(),
            );
        let bar_wallpaper_probe = crate::backend::compositor_common::bar_wallpaper::begin_frame();
        let bench_frame_start = std::time::Instant::now();

        // The WM removes an unmapped client from its live stacking list before
        // the compositor's fade-out finishes. Keep such compositor-owned
        // textures in a small closing layer so the fade is actually visible
        // instead of ticking an off-screen state until it is freed.
        // Alpha-driven close animations (`fade`, `slide`) ride the same
        // `fading_out` carrier whether standalone fading is on or not — the
        // gate `retire_window` marks the texture with — so the layer must
        // accept both, or the close is ticked down invisibly.
        let mut closing_scene = Vec::new();
        let has_detached_fade = self.close_fade_driven()
            && self.windows.iter().any(|(&id, wt)| {
                wt.fading_out && !scene.iter().any(|&(scene_id, ..)| scene_id == id)
            });
        let scene = if has_detached_fade {
            closing_scene.extend_from_slice(scene);
            closing_scene.extend(self.windows.iter().filter_map(|(&id, wt)| {
                (wt.fading_out
                    && wt.w > 0
                    && wt.h > 0
                    && !scene.iter().any(|&(scene_id, ..)| scene_id == id))
                .then_some((id, wt.x, wt.y, wt.w, wt.h))
            }));
            closing_scene.as_slice()
        } else {
            scene
        };

        // Consume the wakeup that brought us here before any fullscreen bypass
        // can return early. Otherwise a direct-scanout/unredirected client
        // leaves this flag permanently armed and both X11 loops poll at 1 ms.
        // Requests generated while preparing this frame are folded in again at
        // the unchanged-frame gate below.
        let mut explicit_render = std::mem::take(&mut self.needs_render) || bar_wallpaper_probe;
        let mut damage_wakeup = std::mem::take(&mut self.damage_render_pending);
        let astronomy_cfg = crate::config::CONFIG.load();
        use crate::backend::compositor_common::celestial::CelestialWallpapers;
        let celestial_occluders = if CelestialWallpapers::enabled(astronomy_cfg.behavior())
            && !self.overview_active
            && !self.overview_closing
            && !self.expose_active
            && self.expose_entries.is_empty()
            && self.genie_active.is_empty()
            && !self.transition_active()
        {
            scene
                .iter()
                .filter_map(|&(win, x, y, w, h)| {
                    if clip_for(win).is_some() {
                        return None;
                    }
                    let wt = self.windows.get(&win)?;
                    // tick_fades/tick_peek run later in this frame. Their
                    // first step may expose wallpaper despite opacity 1 now.
                    if !crate::backend::compositor_common::animated_wallpaper::occluder_stable_before_effects(
                        wt.fading_out,
                        wt.anim_scale,
                        wt.anim_scale_target,
                        self.peek_start.is_some(),
                    ) {
                        return None;
                    }
                    let opacity = wt.opacity_override.unwrap_or(if focused == Some(win) {
                        self.active_opacity
                    } else {
                        self.inactive_opacity
                    }) * wt.fade_opacity
                        * self.peek_opacity_for(&wt.class_name);
                    let radius = if wt.is_fullscreen {
                        0.0
                    } else {
                        wt.corner_radius_override.unwrap_or(self.corner_radius)
                    };
                    is_opaque_occluder(
                        wt.has_rgba,
                        opacity,
                        radius,
                        wt.bounding_shape.is_some(),
                        wt.scale,
                        wt.anim_scale,
                        (self.wobbly_windows && wt.wobbly.is_some()) || self.window_tilt,
                    )
                    .then_some((x, y, w, h))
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
        // Keep independently covered outputs asleep, even in mixed scenes.
        let astronomy_changed = self.celestial.prepare(
            astronomy_cfg.behavior(),
            (self.screen_w, self.screen_h),
            outputs,
            &celestial_occluders,
            || self.graphics.wallpaper_power_allows_animation(),
        );
        drop(astronomy_cfg);
        explicit_render |= astronomy_changed;

        // Auto-enable profiler when benchmark is running
        if self.benchmark.is_running() && !self.frame_profiler.is_enabled() {
            self.frame_profiler.set_enabled(true);
            self.benchmark_enabled_profiler = true;
        } else if self.benchmark_enabled_profiler && !self.benchmark.is_running() {
            // Finished or stopped: profiling overhead goes with the run.
            self.frame_profiler.set_enabled(false);
            self.benchmark_enabled_profiler = false;
        }

        // Phase 2: Begin frame profiling
        self.frame_profiler.begin_frame_at(bench_frame_start);
        self.frame_draw_calls.set(0);
        self.gl_state_tracker.reset_stats();

        // Consume the newest completed simulation frame before deciding whether
        // fullscreen may bypass the compositor.
        // A producer can publish between the pending observation and poll.
        // When the generic endpoint exists, establish the context before any
        // possible frame upload/retirement rather than relying on a racy hint.
        if (self.desktop_visual.is_some() || self.waterlily.pending()) && !self.context_current {
            if let Err(error) = self.graphics.make_current() {
                self.invalidate_native_loss_route();
                log::error!(
                    "{}: {error}",
                    self.renderer_ctx("external visual: make context current")
                );
                self.needs_render = true;
                return false;
            }
            self.context_current = true;
        }
        self.poll_desktop_visual();
        if self.waterlily.pending() {
            self.waterlily.poll(&self.gl, || {
                self.conn
                    .query_pointer_root(self.root)
                    .map(|(x, y)| (f32::from(x), f32::from(y)))
            });
            if self.waterlily.dirty() {
                self.damage_tracker.mark_all_dirty();
                self.dirty_region_tracker.mark_all_dirty();
                self.needs_render = true;
            }
        }
        let external_layer_dirty = self.waterlily.dirty()
            || self
                .desktop_visual
                .as_ref()
                .is_some_and(|layer| layer.dirty);

        // P6A: Process deferred X11 operations at start of render frame
        self.process_deferred_x11_ops();

        // A completed native client frame needs a scene update even without
        // XDamage. Capture its counter BEFORE importing/sampling its pixmap;
        // a later counter must never label an earlier texture as presented.
        let sync_snapshot = self.frame_sync.as_mut().map(|sync| sync.take_snapshot());
        if let Some(snapshot) = &sync_snapshot {
            for window in snapshot.frames.keys() {
                if let Some(wt) = self.windows.get_mut(window) {
                    wt.dirty = true;
                }
            }
            explicit_render |= !snapshot.frames.is_empty();
        }

        self.blur_budget.update(self.frame_stats.work_percent());

        let periodic_60_frame = self.frame_stats.frame_count % 60 == 0;

        // Shader hot-reload: poll every 60 frames (~1s at 60fps)
        if self.shader_hot_reload_enabled && periodic_60_frame {
            self.poll_shader_hot_reload();
        }

        // VRR state update: check every 60 frames (~1s at 60fps)
        if periodic_60_frame {
            self.update_vrr_state(focused);
        }

        // Track render diagnostics only when debug logging is enabled.
        // Reuse the same monotonic timestamp as the frame profiler.
        if log::log_enabled!(log::Level::Debug) {
            let (count, rate) = self.frame_stats.observe_render_attempt(bench_frame_start);
            if count < 5 || count % 500 == 0 {
                log::debug!(
                    "[compositor::render_frame] frame={} scene={} tracked={}",
                    count,
                    scene.len(),
                    self.windows.len()
                );
            }

            if let Some(rate) = rate {
                log::debug!(
                    "[compositor::render_freq] {:.1} renders/sec (needs_render={}, focused={:?}, dmg raw={} marked={} unresolved={} untracked={})",
                    rate,
                    self.needs_render,
                    focused,
                    crate::backend::damage_diag::RAW.load(std::sync::atomic::Ordering::Relaxed),
                    crate::backend::damage_diag::MARKED.load(std::sync::atomic::Ordering::Relaxed),
                    crate::backend::damage_diag::UNRESOLVED
                        .load(std::sync::atomic::Ordering::Relaxed),
                    crate::backend::damage_diag::UNTRACKED
                        .load(std::sync::atomic::Ordering::Relaxed),
                );
            }
        }

        // Arm focus highlighting before either fullscreen bypass decision.
        // Otherwise the first focus change can enter unredirect before the
        // highlight exists, so no later frame ever starts the animation.
        if self.focus_highlight {
            if let Some(fw) = focused
                && self.last_focused_window != Some(fw)
            {
                self.focus_highlight_start = Some((fw, std::time::Instant::now()));
            }
            self.last_focused_window = focused;
        }

        // Phase 2.3: Direct scanout check - bypass compositor for eligible fullscreen windows
        // This provides -8-12ms latency reduction for fullscreen games/video
        if self.scene_requires_composition(scene, focused) {
            // Recording and compositor-owned visual layers need frames produced
            // by the compositor. End a previously active bypass immediately so
            // a fullscreen client cannot hide them. WaterLily is not window
            // blur, so keep this overlay constraint separate from client flags.
            let _ = self.direct_scanout_mgr.check_scene(&[], None);
        } else {
            let mut scene_info = std::mem::take(&mut self.scratch_scene_info);
            scene_info.clear();
            scene_info.reserve(scene.len());
            scene_info.extend(scene.iter().filter_map(|&(win, x, y, w, h)| {
                self.windows.get(&win).map(|wt| {
                    let direct_candidate =
                        window_prefers_direct_presentation(wt.is_fullscreen, wt.bypass_compositor);
                    let corner_radius = if direct_candidate {
                        0.0
                    } else {
                        wt.corner_radius_override.unwrap_or(self.corner_radius)
                    };
                    (
                        win,
                        WindowScanoutInfo {
                            x,
                            y,
                            width: w,
                            height: h,
                            is_fullscreen: direct_candidate,
                            has_alpha: wt.has_rgba,
                            has_blur: wt.is_frosted,
                            has_shadow: self.shadow_enabled && !direct_candidate,
                            has_corner_radius: corner_radius > 0.0,
                            opacity: wt.fade_opacity,
                        },
                    )
                })
            }));

            // X11 has no KMS plane commit here; this manager is eligibility
            // telemetry only. The real bypass below is Composite unredirect.
            // Returning on this in-memory result would freeze the last frame.
            let _ = self.direct_scanout_mgr.check_scene(&scene_info, focused);
            self.scratch_scene_info = scene_info;
        }

        // Fullscreen unredirect check
        if self.check_fullscreen_unredirect(scene, focused) {
            return false;
        }

        // Delta-driven effects use a clock that only runs across consecutive
        // active frames. The last successful swap can predate a newly
        // spawned effect by minutes after compositor idle, which would make a
        // fresh fade or particle burst finish before its first draw.
        let overview_animating = self.overview_animation_pending();
        let incremental_effects_active = self.incremental_effects_active() || overview_animating;
        let effect_dt = self
            .effect_tick_clock
            .delta(std::time::Instant::now(), incremental_effects_active);

        // Tick fade animations
        let fade_tick = self.tick_fades(effect_dt);
        let fades_active = fade_tick.any;

        // Tick wobbly spring physics
        let wobbly_active = self.tick_wobbly();

        // Tick particle and motion-trail lifetimes before the unchanged-frame
        // gate so their state cannot get stuck behind that optimization.
        let particles_active = self.tick_particles(effect_dt);
        let motion_trails_active = self.tick_motion_trails();
        let tilt_pending = super::effects::tilt_animation_pending(
            self.window_tilt,
            self.tilt_current_x,
            self.tilt_current_y,
            self.tilt_target_x,
            self.tilt_target_y,
        );
        let attention_active = self.attention_animation
            && self
                .windows
                .values()
                .any(|wt| wt.is_urgent && wt.w > 0 && wt.h > 0);
        // A rotating gradient border needs continuous frames while a border
        // can actually be drawn (a lone counted client still has a ring).
        let gradient_border_animating = self.border_gradient_enabled
            && self.border_gradient_speed != 0.0
            && self.border_enabled
            && self.border_width > 0.0
            && !self.windows.is_empty();
        // Toasts and the OSD still count as animation for the damage
        // tracker's thresholds while any card is visible. The frame pump
        // itself is narrower: `force_render` below arms only while a toast's
        // or the OSD's envelope or spring actually moves.
        let toasts_active = !self.toast_stack.is_empty()
            || !self.osd_slot.is_empty()
            || self.eva_overlay.visible()
            || self.companion_node.is_some();

        // Tick Phase 5 animations
        let expose_animating = self.tick_expose();
        let snap_animating = self.tick_snap_preview();
        let peek_animating = self.tick_peek();

        // Tick Phase 3 animations
        let genie_active = self.tick_genie();
        let ripples_active = self.tick_ripples();
        let focus_highlight_active = self.tick_focus_highlight();
        let wallpaper_crossfade_active = self.tick_wallpaper_crossfade();

        // Update damage tracker scene state for dynamic thresholds
        let any_animating = fades_active
            || wobbly_active
            || particles_active
            || motion_trails_active
            || tilt_pending
            || overview_animating
            || expose_animating
            || snap_animating
            || peek_animating
            || genie_active
            || ripples_active
            || focus_highlight_active
            || wallpaper_crossfade_active
            || attention_active
            || gradient_border_animating
            || toasts_active;
        self.damage_tracker
            .update_state(self.windows.len(), any_animating);

        // Poll for async wallpaper decode results and upload to GPU if ready.
        let mut wallpaper_just_loaded = false;
        let wallpaper_result = self.pending_wallpaper.as_ref().map(|rx| rx.try_recv());
        match wallpaper_result {
            Some(Ok(data)) => {
                let uploaded = Self::upload_wallpaper_texture(&self.gl, &data);
                self.wallpaper_load_failed = uploaded.is_none();
                if let Some((tex, w, h)) = uploaded {
                    unsafe {
                        if self.wallpaper_crossfade {
                            if let Some(stale) = self.old_wallpaper_texture.take() {
                                self.gl.delete_texture(stale);
                            }
                            if self.wallpaper_texture.is_some() {
                                self.old_wallpaper_mode = self.wallpaper_mode;
                                self.old_wallpaper_img_w = self.wallpaper_img_w;
                                self.old_wallpaper_img_h = self.wallpaper_img_h;
                            } else {
                                self.old_wallpaper_img_w = 0;
                                self.old_wallpaper_img_h = 0;
                            }
                            self.old_wallpaper_texture = self.wallpaper_texture.take();
                            self.wallpaper_transition_start = self
                                .old_wallpaper_texture
                                .map(|_| std::time::Instant::now());
                        } else {
                            if let Some(previous) = self.wallpaper_texture.take() {
                                self.gl.delete_texture(previous);
                            }
                            if let Some(stale) = self.old_wallpaper_texture.take() {
                                self.gl.delete_texture(stale);
                            }
                            self.old_wallpaper_img_w = 0;
                            self.old_wallpaper_img_h = 0;
                            self.wallpaper_transition_start = None;
                        }
                    }
                    self.wallpaper_texture = Some(tex);
                    self.wallpaper_img_w = w;
                    self.wallpaper_img_h = h;
                    self.wallpaper_mode = data.mode;
                    wallpaper_just_loaded = true;
                    log::info!("compositor: async wallpaper ready ({}x{})", w, h);
                }
                self.pending_wallpaper = None;
            }
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                // The shared decoder reports the actual cause. This also
                // covers an ordinary missing or unreadable image.
                self.wallpaper_load_failed = true;
                self.pending_wallpaper = None;
            }
            Some(Err(std::sync::mpsc::TryRecvError::Empty)) | None => {}
        }
        // Poll per-monitor wallpaper results
        self.pending_monitor_wallpapers.retain_mut(|(idx, rx)| {
            match rx.try_recv() {
                Ok(data) => {
                    if let Some(mw) = self.monitor_wallpapers.get_mut(*idx) {
                        let uploaded = Self::upload_wallpaper_texture(&self.gl, &data);
                        mw.load_failed = uploaded.is_none();
                        if let Some((tex, w, h)) = uploaded {
                            if let Some(stale) = mw.previous.take() {
                                unsafe { self.gl.delete_texture(stale.texture); }
                            }
                            if let Some(previous) = mw.texture.replace(tex) {
                                if self.wallpaper_crossfade {
                                    mw.previous = Some(crate::backend::compositor_common::wallpaper::WallpaperTransition {
                                        texture: previous, mode: mw.mode, width: mw.img_w, height: mw.img_h,
                                        started: std::time::Instant::now(),
                                    });
                                } else {
                                unsafe {
                                    self.gl.delete_texture(previous);
                                }
                                }
                            }
                            mw.img_w = w;
                            mw.img_h = h;
                            mw.mode = data.mode;
                            wallpaper_just_loaded = true;
                            log::info!(
                                "compositor: async monitor wallpaper [{}] ready ({}x{})",
                                idx,
                                w,
                                h
                            );
                        }
                    }
                    false // remove from pending list
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    if let Some(mw) = self.monitor_wallpapers.get_mut(*idx) {
                        mw.load_failed = true;
                    }
                    log::debug!(
                        "compositor: monitor wallpaper [{}] finished without an image",
                        idx
                    );
                    false
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => true,
            }
        });
        if wallpaper_just_loaded {
            self.needs_render = true;
        }

        // Poll the wallpaper picker's side-preview decode alongside; the
        // superseded requests' receivers are gone, so only the latest
        // highlight's decode can land.
        self.poll_system_ui_preview();
        // The launcher/switcher row icons ride the same channel pattern.
        self.poll_system_ui_row_icons();

        // Skip-unchanged-frame: if scene hasn't changed and no textures are
        // dirty, we can skip the entire GL render (unless screenshot pending or HUD active).
        // While scanning, also feed the precise dirty-rect tracker so we do not
        // walk the scene a second time later in the frame.
        let pixmap_refresh_now = std::time::Instant::now();
        let pixmap_refresh_ready = self.windows.values().any(|wt| {
            wt.pixmap_refresh
                .needs_refresh_at(pixmap_refresh_now, wt.fading_out)
        });
        // Refreshes are global rather than scene-local: an off-scene window
        // with an expired retry deadline must still get one attempt, otherwise
        // needs_render() would remain armed and spin without reaching
        // refresh_pixmaps().
        let mut has_dirty = pixmap_refresh_ready;
        let mut needs_native_texture_sync = pixmap_refresh_ready;
        for &(win, _, _, _, _) in scene {
            let Some(wt) = self.windows.get(&win) else {
                continue;
            };
            // Both EGLImage and GLX texture-from-pixmap imports need native X
            // rendering to complete before sampling. The GLX extension has no
            // implicit X/GL synchronization; omitting this on NVIDIA can show
            // an older client frame (most visibly terminal cursor/text damage).
            if (wt.dirty
                && wt.binding.is_some()
                && !wt.fading_out
                && wt
                    .pixmap_refresh
                    .next_refresh_in(pixmap_refresh_now, false)
                    .is_none_or(|delay| delay.is_zero()))
                || wt
                    .pixmap_refresh
                    .needs_refresh_at(pixmap_refresh_now, wt.fading_out)
            {
                needs_native_texture_sync = true;
            }
            if wt.dirty
                || wt
                    .pixmap_refresh
                    .needs_refresh_at(pixmap_refresh_now, wt.fading_out)
            {
                has_dirty = true;
                let dirty_rect = DirtyRect::new(wt.x, wt.y, wt.w, wt.h);
                self.dirty_region_tracker.mark_dirty(dirty_rect);
            }
        }
        // A WaterLily publication changes only its native-size overlay region,
        // but it is still sufficient reason to render when no client texture
        // changed.
        has_dirty |= external_layer_dirty;
        explicit_render |= std::mem::take(&mut self.needs_render);
        damage_wakeup |= std::mem::take(&mut self.damage_render_pending);
        // XDamage is a reason to enter the frame, but not a request to redraw
        // every pixel. Visible dirty windows populated the precise region
        // above; keeping the wakeup separate from `explicit_render` lets the
        // buffer-age repair path remain incremental. Damage from a window
        // outside the scene leaves no region, so it may only wake a frame
        // whose passes can show it; the window keeps `dirty` and is refreshed
        // when it re-enters the scene.
        has_dirty |= damage_wakeup
            && off_scene_damage_is_visible(
                transformed_overlays_require_full_redraw(
                    self.overview_active,
                    self.overview_closing,
                    self.expose_active,
                    !self.expose_entries.is_empty(),
                ),
                self.dock_preview.is_some() || self.dock_group.is_some(),
                self.system_ui.is_some(),
            );
        let native_loss_purge = self.unredirected_window.is_none()
            && self.native_loss_guard.as_ref().is_some_and(|guard| {
                guard.needs_purge_frame()
                    && !scene
                        .iter()
                        .any(|entry| entry.0 == guard.binding().claim.window_xid)
            });
        let force_render = native_loss_purge
            || self.screenshot_requests.has_pending()
            || self.screenshot_freeze_pending
            || self.debug_hud
            || self.transition_animating()
            || overview_animating
            || expose_animating
            || snap_animating
            || peek_animating
            || genie_active
            || ripples_active
            || focus_highlight_active
            || wallpaper_crossfade_active
            // Recording forces a composite only when it will capture something
            // that is not already on tape. Client damage and animations reach
            // the gate through `has_dirty`/`scene_changed` below and capture at
            // the recording rate on their own; this term covers the two things
            // that produce a new frame without producing damage — the cursor
            // sprite moving, and the idle heartbeat that keeps the encoded
            // timeline from ending early on a motionless screen.
            || recording_capture_warranted(
                self.recording_frame_due(),
                self.recording_heartbeat_due(),
                self.recording_cursor_moved(),
            )
            || self.annotation_active
            || wallpaper_just_loaded
            || wobbly_active
            || particles_active
            || motion_trails_active
            || tilt_pending
            || attention_active
            // Toast cards, the OSD, and the modal system UI animate on their
            // own timeline and own no window, so no client damage marks them
            // dirty. Without them here the push frame draws the card at the
            // very start of its fade and the gate below throws every later
            // frame away, leaving it frozen at ~0 alpha and invisible.
            // A toast or the OSD claims this only while its envelope or open
            // spring is actually moving — or it is owed the frame that prunes
            // it: a settled hold composites nothing. The fade-out's first
            // frame is scheduled through `frame_deadline` (toast / OSD
            // envelope boundaries and pixmap-refresh retries, joined with
            // recording). Toast hover, unhover and dismiss are pointer events
            // that set `needs_render` themselves, and every OSD show/refresh —
            // a held volume key's repeats included — is an input event that
            // arms its own frame. The OSD has no pointer interaction to pause
            // on.
            || self.toast_stack.needs_frames(std::time::Instant::now())
            || self.osd_slot.needs_frames(std::time::Instant::now())
            || self.eva_overlay.needs_frame(std::time::Instant::now())
            || self.system_ui.is_some() || self.dock_group.is_some()
            || self.system_ui_dismiss.is_some()
            || self.window_reflow.is_animating()
            || explicit_render;
        let hash = Self::scene_hash(scene, focused);
        let scene_changed = hash != self.last_scene_hash;
        if !has_dirty && !fades_active && !force_render && !scene_changed {
            return false;
        }
        self.last_scene_hash = hash;

        // Snapshot config once for the whole frame. status_bar_name / border_px
        // were previously loaded 4× per frame from separate ArcSwap guards.
        let frame_cfg = crate::config::CONFIG.load();
        let frame_status_bar_name = frame_cfg.status_bar_name();

        // Reset tilt targets — the render loop will set them if a focused window
        // uses tilt; otherwise they stay at 0 so the tilt smoothly returns to rest.
        if self.window_tilt {
            self.tilt_target_x = 0.0;
            self.tilt_target_y = 0.0;
        }

        // Invalidate backdrop results only for changes that can alter pixels
        // without producing client damage. Ordinary XDamage wakeups are kept
        // out of `explicit_render`, so continuously-rendering clients can use
        // both the blur cache and partial framebuffer repair.
        let transition_only = self.transition_active()
            && !astronomy_changed
            && !external_layer_dirty
            && !self.overview_active
            && !self.expose_active
            && !expose_animating
            && !snap_animating
            && !peek_animating
            && !genie_active
            && !ripples_active
            && !focus_highlight_active
            && !wallpaper_crossfade_active
            && !wallpaper_just_loaded
            && !wobbly_active
            && !motion_trails_active
            && !tilt_pending
            && !attention_active;
        let uncached_blur_source_changed = astronomy_changed
            || external_layer_dirty
            || self.transition_active()
            || self.overview_active
            || self.expose_active
            || expose_animating
            || snap_animating
            || peek_animating
            || genie_active
            || ripples_active
            || focus_highlight_active
            || wallpaper_crossfade_active
            || wallpaper_just_loaded
            || wobbly_active
            || motion_trails_active
            || tilt_pending
            || attention_active;
        // Scene structure, focus, and per-window animation state are encoded
        // into each consumer's running below-scene hash. A topmost input-method
        // popup therefore cannot invalidate unrelated clients underneath it.
        //
        // Tag wipes keep the status-bar strip (`exclude_top`) intact, so chrome
        // frost under the bar can reuse its cache across the animation. Other
        // consumers still see the workspace change via below-hash / damage.
        if uncached_blur_source_changed {
            if transition_only {
                self.invalidate_window_blur_caches_except_status_bar(frame_status_bar_name);
            } else {
                self.invalidate_window_blur_caches();
            }
        }
        // The frosted-glass backdrop is a full-screen blur of the composited
        // desktop, and a frame that repaints the same desktop produces the
        // same blur. Dropping it unconditionally at the top of every frame
        // charged the first panel a fresh capture for an identical picture;
        // the frames that keep it now are the ones driven purely by a chrome
        // timer — a toast envelope, an OSD hold — over a still desktop.
        //
        // A transition-only frame keeps it for the reason the status-bar
        // caches above do: the wipe runs below the excluded top strip the
        // panels dock into.
        let glass_backdrop_stale = has_dirty
            || scene_changed
            || fades_active
            || explicit_render
            || (uncached_blur_source_changed && !transition_only);
        if glass_backdrop_stale {
            self.invalidate_glass_backdrop();
        }

        // Ensure the selected graphics context is current.
        if !self.context_current {
            if let Err(error) = self.graphics.make_current() {
                self.invalidate_native_loss_route();
                log::error!(
                    "{}: {error}",
                    self.renderer_ctx("frame: make context current")
                );
                self.needs_render = true;
                return false;
            }
            self.context_current = true;
        }

        // True-Iconic admission is serviced by the backend after render_frame
        // returns. Rebuild any missing CPU owner only here, after a successful
        // make-current; WM-facing ensure/admission paths merely arm the gate.
        self.service_iconic_snapshot_recaptures_current_context();

        // Explicit Dock demand gets one CPU-to-GPU promotion attempt per arm.
        // Service it before preview/card early returns so failure always
        // consumes the gate and subsequent unrelated frames may unredirect.
        self.service_minimized_gpu_uploads();

        self.frame_profiler.checkpoint("prepare");
        // Recreate pixmaps for windows that were resized (batched, single XSync)
        let pixmaps_native_synced = self.refresh_pixmaps();

        // Collect which windows are dirty this frame (before TFP refresh clears
        // the flags).  Used by the blur cache to skip expensive blur passes when
        // only the frosted window itself updated (e.g. fcitx candidate list).
        let mut blur_dirty_wins = std::mem::take(&mut self.scratch_blur_dirty);
        blur_dirty_wins.clear();
        blur_dirty_wins.reserve(scene.len());
        blur_dirty_wins.extend(scene.iter().filter_map(|&(win, _, _, _, _)| {
            self.windows
                .get(&win)
                .and_then(|wt| if wt.dirty { Some(win) } else { None })
        }));
        blur_dirty_wins.sort_unstable();

        // Refresh TFP textures for dirty windows with per-frame time budget.
        // Focused window always updates; others update within 3ms budget.
        // NOTE: We intentionally do NOT call glGetError() here.
        // Genuine pixmap invalidation is handled by update_geometry → pixmap_refresh.
        let tfp_budget = std::time::Duration::from_micros(3000); // 3ms
        let tfp_start = std::time::Instant::now();

        // Build priority-ordered window list: focused first, then status bars,
        // then the rest of the scene. A bar update is direct feedback for the
        // focus action and must not sit behind the ordinary 3 ms TFP budget.
        let mut tfp_order = std::mem::take(&mut self.scratch_tfp_order);
        tfp_order.clear();
        tfp_order.reserve(scene.len());
        if let Some(fw) = focused {
            tfp_order.push(fw);
        }
        let mut focused_in_scene = false;
        for &(win, _, _, _, _) in scene {
            if Some(win) == focused {
                focused_in_scene = true;
                continue;
            }
            if self
                .windows
                .get(&win)
                .is_some_and(|wt| is_status_bar_class(&wt.class_name, frame_status_bar_name))
            {
                tfp_order.push(win);
            }
        }
        // Validate the speculative first slot during the existing bar scan,
        // not with an extra full-scene search. An off-scene focus must never
        // receive a texture refresh or disturb the ordinary-client cursor.
        if focused.is_some() && !focused_in_scene {
            tfp_order.remove(0);
        }
        let ordinary_start = tfp_order.len();
        for &(win, _, _, _, _) in scene {
            if Some(win) != focused
                && !self
                    .windows
                    .get(&win)
                    .is_some_and(|wt| is_status_bar_class(&wt.class_name, frame_status_bar_name))
            {
                tfp_order.push(win);
            }
        }
        rotate_ordinary_tfp_order(&mut tfp_order[ordinary_start..], self.tfp_last_served);

        let mut tfp_budget_exhausted = false;
        let mut tfp_budget_deferred = false;
        let mut native_textures_ready = true;
        if needs_native_texture_sync && !pixmaps_native_synced {
            // DamageSubtract lives on the protocol connection, while the
            // graphics native fence uses another Xlib connection. Flush the
            // former before fencing/sampling so NonEmpty damage is rearmed
            // even when the WM goes idle immediately after this frame.
            if let Err(error) = self.conn.flush_x11().and_then(|_| self.graphics.sync_x11()) {
                log::warn!(
                    "{}: {error}",
                    self.renderer_ctx("frame: synchronize native textures")
                );
                native_textures_ready = false;
            }
        }
        for win in &tfp_order {
            let win = *win;
            let latency_critical = self.windows.get(&win).is_some_and(|wt| {
                tfp_refresh_is_latency_critical(win, focused, &wt.class_name, frame_status_bar_name)
            });
            // Focused windows and status bars always update. Otherwise a busy
            // focused client can exhaust the budget every frame and starve the
            // bar indefinitely, leaving its previous title on screen.
            if tfp_budget_exhausted && !latency_critical {
                tfp_budget_deferred |= self.windows.get(&win).is_some_and(|wt| {
                    !wt.fading_out
                        && wt
                            .pixmap_refresh
                            .next_refresh_in(pixmap_refresh_now, false)
                            .is_none_or(|delay| delay.is_zero())
                        && tfp_budget_skip_needs_followup_frame(
                            wt.dirty,
                            wt.binding.is_some(),
                            wt.audio_sync_target.is_some(),
                        )
                });
                continue;
            }
            if let Some(wt) = self.windows.get_mut(&win) {
                if wt.dirty && wt.binding.is_some() && !wt.fading_out {
                    // Keep the previous picture through a transient import or
                    // synchronization failure, then retry on the existing
                    // deadline. Unrelated animation frames must not bypass
                    // that backoff and hammer the native driver.
                    if wt
                        .pixmap_refresh
                        .next_refresh_in(pixmap_refresh_now, false)
                        .is_some_and(|delay| !delay.is_zero())
                    {
                        continue;
                    }
                    if !native_textures_ready {
                        wt.pixmap_refresh.refresh_failed();
                        continue;
                    }
                    // Audio sync: skip texture update if this window's audio timing
                    // says it's not yet time to present the next frame.
                    // This prevents forcing all video windows into the compositor's
                    // frame rate, which was the root cause of audio-video desync.
                    if wt.audio_sync_target.is_some() {
                        if !self.audio_sync.should_render(win) {
                            continue;
                        }
                        // Check for stale audio streams — fall back to normal rendering
                        if self.audio_sync.should_fallback(win) {
                            self.audio_sync.unregister_stream(win);
                            wt.audio_sync_target = None;
                            log::debug!("compositor: audio sync fallback for 0x{:x} (stale)", win);
                        }
                    }

                    if let Some(binding) = wt.binding.as_mut() {
                        if let Err(error) = self.graphics.refresh_pixmap_binding(
                            &self.gl,
                            wt.gl_texture,
                            wt.pixmap,
                            binding,
                        ) {
                            wt.pixmap_refresh.refresh_failed();
                            log::warn!(
                                "{}: {} binding for 0x{win:x}: {error}",
                                self.renderer_ctx("frame: refresh pixmap binding"),
                                self.graphics.api_name()
                            );
                            continue;
                        }
                    }
                    wt.dirty = false;
                    if !latency_critical {
                        self.tfp_last_served = Some(win);
                    }

                    // Mark frame rendered in audio sync manager
                    if wt.audio_sync_target.is_some() {
                        self.audio_sync.mark_frame_rendered(win);
                    }

                    // Check budget only for ordinary windows. Latency-critical
                    // entries remain outside the starvation-prone budget.
                    if !latency_critical && tfp_start.elapsed() > tfp_budget {
                        tfp_budget_exhausted = true;
                    }
                }
            }
        }
        // A window the budget skipped keeps `dirty` but is drawn from its old
        // texture, and nothing else is going to ask for the frame that
        // refreshes it once its client goes idle. A damage wakeup rather than
        // `needs_render` keeps that frame incremental: the scan at the top of
        // the next frame finds the window still dirty and repairs only it.
        if tfp_budget_deferred {
            self.damage_render_pending = true;
        }

        // --- Occlusion culling ---
        let mut first_visible = 0usize;
        {
            for i in (0..scene.len()).rev() {
                let (win, x, y, w, h) = scene[i];
                let Some(wt) = self.windows.get(&win) else {
                    continue;
                };
                let is_focused = focused == Some(win);
                let is_statusbar = is_status_bar_class(&wt.class_name, frame_status_bar_name);
                let layer_opacity = self.window_layer_opacity(wt, is_focused, is_statusbar);
                let direct_candidate =
                    window_prefers_direct_presentation(wt.is_fullscreen, wt.bypass_compositor);
                let corner_radius = if direct_candidate {
                    0.0
                } else {
                    wt.corner_radius_override.unwrap_or_else(|| {
                        if class_matches_exclude(&wt.class_name, &self.rounded_corners_exclude) {
                            0.0
                        } else {
                            self.corner_radius
                        }
                    })
                };
                let geometry_deformation_active = (self.wobbly_windows && wt.wobbly.is_some())
                    || (self.window_tilt && is_focused && !is_statusbar);

                if clip_for(win).is_none()
                    && rect_covers_output(x, y, w, h, self.screen_w, self.screen_h)
                    && is_opaque_occluder(
                        wt.has_rgba,
                        layer_opacity,
                        corner_radius,
                        wt.bounding_shape.is_some(),
                        wt.scale,
                        wt.anim_scale,
                        geometry_deformation_active,
                    )
                {
                    first_visible = i;
                    break;
                }
            }
        }

        // Feature 8/9/10: If postprocessing is active, render into postprocess FBO
        let postprocess_active = self.needs_postprocess() && self.postprocess_fbo.is_some();
        if postprocess_active {
            let (pp_fbo, _) = self.postprocess_fbo.as_ref().unwrap();
            unsafe {
                self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(*pp_fbo));
            }
        }

        // A blur cache miss captures the complete framebuffer midway through
        // the bottom-to-top window pass. On a scissored repair frame, pixels
        // outside the repair region still contain the previous *final* scene,
        // including consumers that have not been reached yet. Never promote
        // that self-contaminated snapshot into a backdrop cache: reconstruct
        // the full scene whenever dirty lower content can affect a blur window.
        let blur_damage_requires_full_redraw = self.blur_enabled
            && !self.blur_fbos.is_empty()
            && dirty_below_requires_full_blur_redraw(
                &scene[first_visible..],
                &blur_dirty_wins,
                self.blur_fbos.len(),
                |win| {
                    let Some(wt) = self.windows.get(&win) else {
                        return false;
                    };
                    wt.fade_opacity > 0.0 && self.needs_backdrop_blur(wt, frame_status_bar_name)
                },
            );

        self.frame_profiler.checkpoint("textures");
        // Apply a scissor using the current scene changes plus any intervening
        // damage missing from a recycled GLX/EGL back buffer. Unknown/undefined
        // buffers safely fall back to a full redraw while still building useful
        // history for subsequent frames.
        let current_damage = self.dirty_region_tracker.merged();
        let transformed_overlay_active = transformed_overlays_require_full_redraw(
            self.overview_active,
            self.overview_closing,
            self.expose_active,
            !self.expose_entries.is_empty(),
        );
        let incremental_frame = !force_render
            && !scene_changed
            && !fades_active
            && !blur_damage_requires_full_redraw
            && !transformed_overlay_active;
        let buffer_age =
            if self.partial_damage_enabled && incremental_frame && current_damage.is_some() {
                self.graphics.partial_redraw_buffer_age()
            } else {
                0
            };
        let repair_damage = current_damage.and_then(|damage| {
            self.buffer_age_damage_history
                .repair_region(damage, buffer_age)
        });
        let mut use_scissor = repair_damage.is_some();
        let full_frame_damage = DirtyRect::new(0, 0, self.screen_w, self.screen_h);
        let frame_damage = if incremental_frame {
            current_damage.unwrap_or(full_frame_damage)
        } else {
            full_frame_damage
        };
        let mut damage_scissor = (0i32, 0i32, self.screen_w as i32, self.screen_h as i32);
        let mut swap_damage_rects = std::mem::take(&mut self.scratch_swap_damage);
        swap_damage_rects.clear();
        if let Some(rect) = repair_damage {
            unsafe {
                self.gl.enable(glow::SCISSOR_TEST);
                // GL scissor uses bottom-left origin
                let gl_y = self.screen_h as i32 - rect.y - rect.height as i32;
                damage_scissor = (rect.x, gl_y, rect.width as i32, rect.height as i32);
                self.gl.scissor(
                    damage_scissor.0,
                    damage_scissor.1,
                    damage_scissor.2,
                    damage_scissor.3,
                );
            }

            // Keep GL repair to one scissor bounding box, but submit only the
            // current frame's disjoint scene changes to EGL. Damage from older
            // frames is needed to repair this back buffer, but already matches
            // the current front buffer and does not need to be presented again.
            // The Vec is compositor scratch storage and normally allocates no
            // memory here.
            if self.graphics.supports_swap_with_damage() {
                swap_damage_rects.reserve(self.dirty_region_tracker.region_count() * 4);
                for dirty in self.dirty_region_tracker.iter() {
                    append_egl_damage_rect(&mut swap_damage_rects, self.screen_h, dirty);
                }
                if swap_damage_rects.is_empty() {
                    swap_damage_rects.extend_from_slice(&[
                        damage_scissor.0,
                        damage_scissor.1,
                        damage_scissor.2,
                        damage_scissor.3,
                    ]);
                }
            }
        }
        if use_scissor
            && !self.graphics.set_damage_region(&[
                damage_scissor.0,
                damage_scissor.1,
                damage_scissor.2,
                damage_scissor.3,
            ])
        {
            // KHR_partial_update consumes buffer damage (the full repair area),
            // unlike swap-with-damage which consumes only this frame's surface
            // changes. A KHR-only implementation must confirm this before any
            // drawing; otherwise the contents inside its default full damage
            // region are undefined and this frame must be redrawn completely.
            unsafe {
                self.gl.disable(glow::SCISSOR_TEST);
            }
            use_scissor = false;
        }
        self.damage_tracker.clear();
        self.dirty_region_tracker.clear(); // P5C: Clear rect tracker

        // Clear
        unsafe {
            self.gl
                .viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
            // Wallpaper pixels and their Fit/Center margins form an opaque
            // desktop, including during additive crossfades.
            self.gl.clear_color(0.0, 0.0, 0.0, 1.0);
            self.gl.clear(glow::COLOR_BUFFER_BIT);
        }

        // Build orthographic projection matrix (column-major)
        let proj = ortho(
            0.0,
            self.screen_w as f32,
            self.screen_h as f32,
            0.0,
            -1.0,
            1.0,
        );

        // Draw wallpaper background (per-monitor or global fallback)
        // Skip if a fully-opaque window already covers the entire screen (occluded).
        {
            let wallpaper_occluded = first_visible > 0;
            let global_transition_progress = self.wallpaper_transition_start.map(|start| {
                let elapsed = start.elapsed().as_millis() as f32;
                let duration = self.wallpaper_crossfade_duration_ms.max(1) as f32;
                crate::backend::compositor_common::wallpaper::wallpaper_fade(elapsed / duration)
            });
            let has_wallpaper = !wallpaper_occluded
                && (!self.monitor_wallpapers.is_empty()
                    || self.wallpaper_texture.is_some()
                    || (self.old_wallpaper_texture.is_some()
                        && global_transition_progress.is_some()));
            if has_wallpaper {
                unsafe {
                    self.gl.use_program(Some(self.program));
                    self.gl.uniform_matrix_4_f32_slice(
                        self.win_uniforms.projection.as_ref(),
                        false,
                        &proj,
                    );
                    self.gl.uniform_1_i32(self.win_uniforms.texture.as_ref(), 0);
                    self.gl.bind_vertex_array(Some(self.quad_vao));
                    self.gl
                        .uniform_1_f32(self.win_uniforms.opacity.as_ref(), 1.0);
                    self.gl
                        .uniform_1_f32(self.win_uniforms.radius.as_ref(), 0.0);
                    self.gl.uniform_1_f32(self.win_uniforms.dim.as_ref(), 1.0);
                    self.gl.uniform_1_f32(self.win_uniforms.desat.as_ref(), 0.0);
                    self.gl
                        .uniform_4_f32(self.win_uniforms.uv_rect.as_ref(), 0.0, 0.0, 1.0, 1.0);
                    self.gl.active_texture(glow::TEXTURE0);
                    // The framebuffer was cleared to black. Add the weighted
                    // layers so differing aspect ratios fade their margins too.
                    // Keep the backdrop's opaque alpha even on floating-point
                    // targets, where an additive alpha sum would not clamp.
                    self.gl
                        .blend_func_separate(glow::ONE, glow::ONE, glow::ZERO, glow::ONE);

                    if !self.monitor_wallpapers.is_empty() {
                        // Per-monitor wallpaper rendering uses the intersection
                        // of its monitor and the frame repair region. Previously
                        // this disabled damage scissoring and redrew every monitor
                        // for even a tiny window update.
                        for mw in &self.monitor_wallpapers {
                            let has_monitor_override = mw.texture.is_some();
                            let output_progress = mw.previous.as_ref().map(|previous| {
                                previous.progress(
                                    std::time::Instant::now(),
                                    self.wallpaper_crossfade_duration_ms,
                                )
                            });
                            let blend = if let Some(progress) = output_progress {
                                let target = wallpaper_blend_plan(
                                    has_monitor_override,
                                    self.wallpaper_texture.is_some(),
                                    self.old_wallpaper_texture.is_some(),
                                    global_transition_progress,
                                );
                                // A global fallback can itself be mid-fade.
                                // Fade toward that complete canvas, not only
                                // its newest texture (which would jump when
                                // the output's earlier fade finishes).
                                WallpaperBlendPlan {
                                    old_global_opacity: target
                                        .old_global_opacity
                                        .map(|weight| weight * progress),
                                    current_opacity: target
                                        .current_opacity
                                        .map(|weight| weight * progress),
                                }
                            } else {
                                wallpaper_blend_plan(
                                    has_monitor_override,
                                    self.wallpaper_texture.is_some(),
                                    self.old_wallpaper_texture.is_some(),
                                    global_transition_progress,
                                )
                            };
                            if blend.old_global_opacity.is_none()
                                && blend.current_opacity.is_none()
                                && mw.previous.is_none()
                            {
                                continue;
                            }

                            // Scissor to this monitor's portion of the repair area.
                            let gl_y = self.screen_h as i32 - (mw.mon_y + mw.mon_h as i32);
                            let monitor_scissor =
                                (mw.mon_x, gl_y, mw.mon_w as i32, mw.mon_h as i32);
                            let Some(scissor) = (if use_scissor {
                                intersect_gl_scissors(monitor_scissor, damage_scissor)
                            } else {
                                Some(monitor_scissor)
                            }) else {
                                continue;
                            };
                            self.gl.enable(glow::SCISSOR_TEST);
                            self.gl.scissor(scissor.0, scissor.1, scissor.2, scissor.3);
                            // Mirrored/overlapping outputs keep last-writer
                            // semantics rather than add their colors together.
                            self.gl.clear(glow::COLOR_BUFFER_BIT);

                            let area = (
                                mw.mon_x as f32,
                                mw.mon_y as f32,
                                mw.mon_w as f32,
                                mw.mon_h as f32,
                            );

                            if let Some(previous) = &mw.previous {
                                self.draw_wallpaper_layer(
                                    previous.texture,
                                    previous.mode,
                                    previous.width,
                                    previous.height,
                                    area,
                                    1.0 - output_progress.unwrap_or(1.0),
                                );
                            }

                            // A monitor override is independent of the global
                            // transition. Fallback outputs draw the old global
                            // image first, clipped to this monitor, then blend
                            // the new image over it.
                            if let Some(opacity) = blend.old_global_opacity
                                && let Some(texture) = self.old_wallpaper_texture
                            {
                                self.draw_wallpaper_layer(
                                    texture,
                                    self.old_wallpaper_mode,
                                    self.old_wallpaper_img_w,
                                    self.old_wallpaper_img_h,
                                    area,
                                    opacity,
                                );
                            }
                            if let Some(opacity) = blend.current_opacity {
                                if let Some(texture) = mw.texture {
                                    self.draw_wallpaper_layer(
                                        texture, mw.mode, mw.img_w, mw.img_h, area, opacity,
                                    );
                                } else if let Some(texture) = self.wallpaper_texture {
                                    self.draw_wallpaper_layer(
                                        texture,
                                        self.wallpaper_mode,
                                        self.wallpaper_img_w,
                                        self.wallpaper_img_h,
                                        area,
                                        opacity,
                                    );
                                }
                            }
                        }
                        if use_scissor {
                            self.gl.scissor(
                                damage_scissor.0,
                                damage_scissor.1,
                                damage_scissor.2,
                                damage_scissor.3,
                            );
                        } else {
                            self.gl.disable(glow::SCISSOR_TEST);
                        }
                    } else {
                        // Single global wallpaper (no monitors set yet)
                        let area = (0.0, 0.0, self.screen_w as f32, self.screen_h as f32);
                        let blend = wallpaper_blend_plan(
                            false,
                            self.wallpaper_texture.is_some(),
                            self.old_wallpaper_texture.is_some(),
                            global_transition_progress,
                        );
                        if let Some(opacity) = blend.old_global_opacity
                            && let Some(texture) = self.old_wallpaper_texture
                        {
                            self.draw_wallpaper_layer(
                                texture,
                                self.old_wallpaper_mode,
                                self.old_wallpaper_img_w,
                                self.old_wallpaper_img_h,
                                area,
                                opacity,
                            );
                        }
                        if let Some(opacity) = blend.current_opacity
                            && let Some(texture) = self.wallpaper_texture
                        {
                            self.draw_wallpaper_layer(
                                texture,
                                self.wallpaper_mode,
                                self.wallpaper_img_w,
                                self.wallpaper_img_h,
                                area,
                                opacity,
                            );
                        }
                    }

                    // Restore the shared window program state for subsequent
                    // scene draws.
                    self.gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
                    self.gl
                        .uniform_1_f32(self.win_uniforms.opacity.as_ref(), 1.0);
                    self.gl.bind_texture(glow::TEXTURE_2D, None);
                    self.gl.bind_vertex_array(None);
                    self.gl.use_program(None);
                }
            }
        }

        let cache_ten_bit = crate::backend::compositor_common::celestial::uses_ten_bit(
            self.hdr_enabled,
            self.hdr_output_10bit,
            self.needs_postprocess() && self.postprocess_fbo.is_some(),
        );
        self.celestial.draw(
            &self.gl,
            self.quad_vao,
            cache_ten_bit,
            use_scissor.then_some(damage_scissor),
        );

        // Wallpaper-only readback MUST precede the first client/overlay draw.
        // Failed/partial probes queue a single full repair; static success is cached.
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
            let dynamic = live
                || self.wallpaper_transition_start.is_some()
                || self
                    .monitor_wallpapers
                    .iter()
                    .any(|wallpaper| wallpaper.previous.is_some());
            // Omitted celestial clips contain the static fallback, not a valid
            // wallpaper-only sample. Defer all bar readback conservatively
            // until every celestial clip is drawn again. This does not resume
            // hidden animation, and ineligible probes do not request repairs.
            // Never let a PBO or pack offset make a driver write unbounded.
            let readback_ready = first_visible == 0
                && self.celestial.can_sample_wallpaper()
                && crate::backend::compositor_common::bar_wallpaper::sample_due(
                    key.finish(),
                    dynamic,
                )
                && !self.celestial.outputs_fully_occluded(&celestial_occluders)
                && unsafe {
                    [
                        glow::PIXEL_PACK_BUFFER_BINDING,
                        glow::PACK_ROW_LENGTH,
                        glow::PACK_SKIP_PIXELS,
                        glow::PACK_SKIP_ROWS,
                    ]
                    .iter()
                    .all(|&p| self.gl.get_parameter_i32(p) == 0)
                };
            crate::backend::compositor_common::bar_wallpaper::sample_frame(
                key.finish(),
                dynamic,
                (self.screen_w, self.screen_h),
                use_scissor.then_some(damage_scissor),
                readback_ready,
                |x, y, width| unsafe {
                    let mut pixel = vec![0u8; width as usize * 4];
                    self.gl.read_pixels(
                        x,
                        y,
                        width,
                        1,
                        glow::RGBA,
                        glow::UNSIGNED_BYTE,
                        glow::PixelPackData::Slice(Some(&mut pixel)),
                    );
                    (self.gl.get_error() == glow::NO_ERROR).then_some(pixel)
                },
            );
        }

        // A restored X window is already at its final server-side geometry so
        // input works, but its live texture must not be drawn underneath the
        // reverse Genie mesh. Filtering once here covers shadows, blur,
        // borders and the main pass without sprinkling state checks through
        // every renderer stage.
        let reflow_enabled = self.window_animation
            && frame_cfg.motion_enabled()
            && !self.transition_active()
            && !self.overview_active
            && !self.expose_active;
        let (scene_for_draw, reflow_animating) = if reflow_enabled {
            let windows = &self.windows;
            let genie_active = &self.genie_active;
            self.window_reflow
                .scene_for_draw(scene, std::time::Instant::now(), true, |win| {
                    genie_active.iter().any(|g| g.x11_win == win)
                        || windows.get(&win).is_none_or(|wt| {
                            wt.is_fullscreen
                                || wt.wobbly.is_some()
                                || wt.bounding_shape.is_some()
                                || wt.scale != 1.0
                                || wt.class_name == frame_status_bar_name
                                || wt.class_name.contains(frame_status_bar_name)
                        })
                })
        } else {
            self.window_reflow.clear();
            (std::borrow::Cow::Borrowed(scene), false)
        };
        if reflow_animating {
            self.needs_render = true;
        }
        let restoring_scene;
        let has_restoring = self
            .genie_active
            .iter()
            .any(|animation| animation.direction == GenieDirection::Restore);
        let visible_scene = if has_restoring {
            restoring_scene = scene_for_draw[first_visible..]
                .iter()
                .copied()
                .filter(|(window, ..)| {
                    !self.genie_active.iter().any(|animation| {
                        animation.x11_win == *window
                            && animation.direction == GenieDirection::Restore
                    })
                })
                .collect::<Vec<_>>();
            restoring_scene.as_slice()
        } else {
            &scene_for_draw[first_visible..]
        };

        // When overview is active, skip rendering windows that belong to the
        // overview monitor — they would be hidden behind the opaque overview
        // background anyway and their presence can visually compete with the
        // 3D prism thumbnails.
        // Copy fields out so the closure does not borrow `self` across cache
        // allocation and the later render passes.
        if self.overview_active {
            self.tick_overview_prism(effect_dt);
        }
        let (sw, sh) = (self.screen_w, self.screen_h);
        let area = if self.overview_active && !self.overview_closing && self.overview_opacity >= 1.0
        {
            overview_monitor_scissor(
                (
                    self.overview_mon_x,
                    self.overview_mon_y,
                    self.overview_mon_w,
                    self.overview_mon_h,
                ),
                sw,
                sh,
            )
        } else {
            None
        };
        let overview_skip = move |x, y, w, h| {
            area.is_some_and(|area| {
                overview_monitor_scissor((x, y, w, h), sw, sh)
                    .is_some_and(|rect| overview_covers(area, rect))
            })
        };

        // Wallpaper and later effect passes use raw GL bindings.  Normalize
        // the actual draw state before entering tracker-managed passes so a
        // stale cached VAO/program can never suppress a required bind.
        unsafe {
            self.gl.bind_vertex_array(None);
            self.gl.use_program(None);
        }
        self.gl_state_tracker.reset_draw_bindings();

        self.frame_profiler.checkpoint("background");
        // A blur may sample a shadow before a later client covers it.
        let blur_available =
            self.blur_enabled && !self.blur_fbos.is_empty() && self.scene_fbo.is_some();
        let mut blur_windows = Vec::new();
        if blur_available {
            blur_windows.extend(visible_scene.iter().filter_map(|&(win, x, y, w, h)| {
                if overview_skip(x, y, w, h) {
                    return None;
                }
                self.windows.get(&win).and_then(|wt| {
                    (wt.fade_opacity > 0.0 && self.needs_backdrop_blur(wt, frame_status_bar_name))
                        .then_some(win)
                })
            }));
            blur_windows.sort_unstable();
            blur_windows.dedup();
        }

        // === Pass 1: Draw shadows (feature 14: improved shape) ===
        if self.shadow_enabled && self.shadow_radius > 0.0 {
            unsafe {
                // Phase 2: Use state tracker for shadow pass
                self.gl_state_tracker
                    .use_program(&self.gl, Some(self.shadow_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.shadow_uniforms.projection.as_ref(),
                    false,
                    &proj,
                );
                self.gl_state_tracker
                    .bind_vertex_array(&self.gl, Some(self.quad_vao));

                let spread = self.shadow_radius;
                let [ox, oy] = self.shadow_offset;
                let [sr, sg, sb, sa] = self.shadow_color;
                let bottom_extra = self.shadow_bottom_extra;

                self.gl
                    .uniform_1_f32(self.shadow_uniforms.spread.as_ref(), spread);

                let status_bar_name = frame_status_bar_name;

                for &(win, x, y, w, h) in visible_scene {
                    if overview_skip(x, y, w, h) {
                        continue;
                    }
                    let wt = match self.windows.get(&win) {
                        Some(wt) => wt,
                        None => continue,
                    };
                    // Fullscreen and explicitly bypassed clients must look
                    // identical when an overlay temporarily re-enables
                    // composition. Their shadow would also be entirely
                    // outside an output-covering rectangle.
                    if window_prefers_direct_presentation(wt.is_fullscreen, wt.bypass_compositor) {
                        continue;
                    }
                    // Skip shadow for statusbar
                    if wt.class_name == status_bar_name || wt.class_name.contains(status_bar_name) {
                        continue;
                    }
                    // Per-window shadow exclude
                    if class_matches_exclude(&wt.class_name, &self.shadow_exclude) {
                        continue;
                    }
                    // Feature 14: Skip shadow for shaped windows (non-rectangular)
                    if wt.bounding_shape.is_some() {
                        continue;
                    }
                    // Skip compositor shadow for RGBA windows — they manage their own shadow
                    if wt.has_rgba {
                        continue;
                    }
                    // Fade: modulate shadow alpha; unfocused windows can
                    // cast a weaker shadow so the focused one reads deeper.
                    let fade = wt.fade_opacity;
                    let focus_scale = if focused == Some(win) {
                        1.0
                    } else {
                        self.shadow_inactive_opacity
                    };
                    let sa_faded = sa * fade * focus_scale;
                    if sa_faded <= 0.0 {
                        continue;
                    }

                    self.gl.uniform_4_f32(
                        self.shadow_uniforms.shadow_color.as_ref(),
                        sr,
                        sg,
                        sb,
                        sa_faded,
                    );

                    // Feature 3: Per-window corner radius for shadow
                    let win_radius = wt.corner_radius_override.unwrap_or(
                        if class_matches_exclude(&wt.class_name, &self.rounded_corners_exclude) {
                            0.0
                        } else {
                            self.corner_radius
                        },
                    );
                    self.gl
                        .uniform_1_f32(self.shadow_uniforms.radius.as_ref(), win_radius);

                    // Feature 14: Non-uniform shadow offset (heavier bottom)
                    let sy_offset = oy + bottom_extra;
                    let anim = self.window_animation_frame_for(wt);
                    let (cx, cy, win_w, win_h) =
                        anim.draw_rect(x as f32, y as f32, w as f32, h as f32);
                    let mut sx = cx + ox - spread;
                    let mut sy = cy + sy_offset - spread;
                    let mut sw = win_w + 2.0 * spread;
                    let mut sh = win_h + 2.0 * spread + bottom_extra;

                    // Dynamic shadow offset for tilted focused window
                    if self.window_tilt && focused == Some(win) {
                        let tilt_mag =
                            (self.tilt_current_x.powi(2) + self.tilt_current_y.powi(2)).sqrt();
                        let extra = tilt_mag * 15.0;
                        sx += self.tilt_current_y * 30.0 - extra;
                        sy += self.tilt_current_x * 30.0 - extra;
                        sw += extra * 2.0;
                        sh += extra * 2.0;
                    }
                    self.gl
                        .uniform_4_f32(self.shadow_uniforms.rect.as_ref(), sx, sy, sw, sh);
                    self.gl
                        .uniform_2_f32(self.shadow_uniforms.size.as_ref(), win_w, win_h);
                    let caster = ShadowCaster {
                        // Shaped and RGBA windows were excluded above.
                        opaque_buffer: wt.binding.is_some(),
                        opacity: self.window_layer_opacity(wt, focused == Some(win), false),
                        animation: anim,
                        transformed: wt.scale != 1.0
                            || wt.wobbly.is_some()
                            || (self.window_tilt && focused == Some(win))
                            || clip_for(win).is_some(),
                        backdrop_sampled: !blur_windows.is_empty(),
                        corner_radius: win_radius,
                        shadow_radius: win_radius,
                        spread,
                        offset: [ox, oy],
                        bottom_extra,
                    };
                    self.draw_window_arrays(
                        clip_for(win),
                        use_scissor.then_some(damage_scissor),
                        glow::TRIANGLE_STRIP,
                        caster.vertices(),
                    );
                }

                self.gl_state_tracker.bind_vertex_array(&self.gl, None);
                self.gl_state_tracker.use_program(&self.gl, None);
            }
        }

        // === Pass 1.25: Directional client-window glow underlay ===
        let glow_settings = WindowGlowSettings::from_behavior(frame_cfg.behavior());
        if glow_settings.damage_margin() > 0 {
            unsafe {
                self.gl_state_tracker
                    .use_program(&self.gl, Some(self.border_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.border_uniforms.projection.as_ref(),
                    false,
                    &proj,
                );
                self.gl_state_tracker
                    .bind_vertex_array(&self.gl, Some(self.quad_vao));

                for &(win, x, y, w, h) in visible_scene {
                    if overview_skip(x, y, w, h) {
                        continue;
                    }
                    let Some(wt) = self.windows.get(&win) else {
                        continue;
                    };
                    let fade = wt.fade_opacity * self.peek_opacity_for(&wt.class_name);
                    let Some(style) = glow_settings.style_for_client(
                        WindowGlowTarget {
                            focused: focused == Some(win),
                            fullscreen: window_prefers_direct_presentation(
                                wt.is_fullscreen,
                                wt.bypass_compositor,
                            ),
                            override_redirect: wt.is_override_redirect,
                            shaped: wt.bounding_shape.is_some(),
                            class_name: &wt.class_name,
                            fade,
                        },
                        frame_status_bar_name,
                    ) else {
                        continue;
                    };

                    let radius = wt.corner_radius_override.unwrap_or_else(|| {
                        if class_matches_exclude(&wt.class_name, &self.rounded_corners_exclude) {
                            0.0
                        } else {
                            self.corner_radius
                        }
                    });
                    let anim = self.window_animation_frame_for(wt);
                    let (draw_x, draw_y, draw_w, draw_h) =
                        anim.draw_rect(x as f32, y as f32, w as f32, h as f32);
                    if draw_w <= 0.0 || draw_h <= 0.0 {
                        continue;
                    }

                    self.gl
                        .uniform_1_f32(self.border_uniforms.border_width.as_ref(), -style.radius);
                    self.gl.uniform_4_f32(
                        self.border_uniforms.border_color.as_ref(),
                        style.color[0],
                        style.color[1],
                        style.color[2],
                        style.color[3],
                    );
                    self.set_border_radii(radius.max(0.0), radius.max(0.0));
                    // Negative border width switches the shared shader to glow
                    // mode, where u_size is the unexpanded client rectangle.
                    self.gl
                        .uniform_2_f32(self.border_uniforms.size.as_ref(), draw_w, draw_h);
                    self.gl.uniform_4_f32(
                        self.border_uniforms.rect.as_ref(),
                        draw_x - style.radius,
                        draw_y - style.radius,
                        draw_w + 2.0 * style.radius,
                        draw_h + 2.0 * style.radius,
                    );
                    self.draw_window_arrays(
                        clip_for(win),
                        use_scissor.then_some(damage_scissor),
                        glow::TRIANGLE_STRIP,
                        CLIENT_RING,
                    );
                }

                // Avoid leaking the negative glow-mode sentinel into later
                // border-program users that do not otherwise need an outline.
                self.gl
                    .uniform_1_f32(self.border_uniforms.border_width.as_ref(), 0.0);
                self.gl_state_tracker.bind_vertex_array(&self.gl, None);
                self.gl_state_tracker.use_program(&self.gl, None);
            }
        }

        // Phase 2.2: Auto blur quality downgrade during animations/transitions.
        // Only fades on managed clients count: an override-redirect overlay
        // (fcitx5's candidate list, menus, tooltips) fading on every keystroke
        // must not pump every frosted client between Full and Reduced blur —
        // the same rule that keeps IME popups out of the smart-border count.
        // Status-bar chrome ignores this rewrite in `compute_window_blur_quality`
        // so tag-switch Minimal never flashes the bar as plain translucent alpha.
        if self.blur_quality_auto {
            self.blur_quality = if self.transition_active() || self.overview_active {
                BlurQuality::Minimal
            } else if fade_tick.on_clients || wobbly_active {
                BlurQuality::Reduced
            } else {
                BlurQuality::Full
            };
        }

        // === Pass 1.5: Background blur (now computed per-window in Pass 2) ===
        self.ensure_window_blur_caches(&blur_windows);

        self.frame_profiler.checkpoint("shadows");
        // === Pass 2: Draw window textures ===
        let wm_border_px = frame_cfg.border_px() as f32;

        // Count actual client windows. Only windows that can carry a border
        // themselves count, so transient overlays (IME candidate lists, menus,
        // tooltips) never receive a ring of their own.
        let status_bar_name = frame_status_bar_name;
        let client_window_count = visible_scene
            .iter()
            .filter(|&&(win, _, _, _, _)| {
                self.windows
                    .get(&win)
                    .map(|wt| {
                        counts_for_smart_borders(
                            &wt.class_name,
                            status_bar_name,
                            wt.is_override_redirect,
                        )
                    })
                    .unwrap_or(false)
            })
            .count();

        let effective_border_enabled =
            (self.border_enabled || wm_border_px > 0.0) && client_window_count > 0;
        let base_border_width = if self.border_enabled {
            self.border_width
        } else {
            wm_border_px
        };

        // Track the below-scene for blur caching. Geometry/visual state uses a
        // running hash; client texture damage stays as screen-space rectangles
        // so activity in one tiled client cannot invalidate distant clients.
        let mut blur_below_hash: u64 = 0u64;
        let mut blur_damage_below = std::mem::take(&mut self.scratch_blur_damage);
        blur_damage_below.clear();
        blur_damage_below.reserve(blur_dirty_wins.len());

        unsafe {
            // Phase 2: Use state tracker for main window rendering pass
            self.gl_state_tracker
                .use_program(&self.gl, Some(self.program));
            self.gl
                .uniform_matrix_4_f32_slice(self.win_uniforms.projection.as_ref(), false, &proj);
            self.gl.uniform_1_i32(self.win_uniforms.texture.as_ref(), 0);
            self.gl
                .uniform_4_f32(self.win_uniforms.uv_rect.as_ref(), 0.0, 0.0, 1.0, 1.0);
            self.gl
                .uniform_1_f32(self.win_uniforms.ripple_amplitude.as_ref(), 0.0);
            self.gl_state_tracker
                .bind_vertex_array(&self.gl, Some(self.quad_vao));

            let status_bar_name_main = frame_status_bar_name;

            for &(win, x, y, w, h) in visible_scene {
                if overview_skip(x, y, w, h) {
                    continue;
                }
                if let Some(wt) = self.windows.get(&win) {
                    let is_focused = focused == Some(win);
                    let fade = wt.fade_opacity;
                    if fade <= 0.0 {
                        continue;
                    }
                    let direct_candidate =
                        window_prefers_direct_presentation(wt.is_fullscreen, wt.bypass_compositor);
                    let focus_highlight_active_for_win =
                        if let Some((hw, start)) = self.focus_highlight_start {
                            hw == win
                                && start.elapsed().as_millis()
                                    < self.focus_highlight_duration_ms as u128
                        } else {
                            false
                        };
                    let attention_active_for_win =
                        attention_signal_active(self.attention_animation, wt.is_urgent);
                    let has_special_border = attention_active_for_win || wt.is_pip;

                    // Phase 5.3: Peek opacity multiplier
                    let peek_mul = self.peek_opacity_for(&wt.class_name);

                    // Feature 3: Per-window corner radius
                    // Skip compositor rounding for override-redirect RGBA windows
                    // (popups, menus, tooltips) — they manage their own shape.
                    let radius = if direct_candidate
                        || wt.bounding_shape.is_some()
                        || (wt.is_override_redirect && wt.has_rgba)
                    {
                        0.0
                    } else {
                        wt.corner_radius_override.unwrap_or(
                            if class_matches_exclude(&wt.class_name, &self.rounded_corners_exclude)
                            {
                                0.0
                            } else {
                                self.corner_radius
                            },
                        )
                    };
                    self.gl
                        .uniform_1_f32(self.win_uniforms.radius.as_ref(), radius);

                    // Compute effective opacity
                    let is_statusbar = is_status_bar_class(&wt.class_name, status_bar_name_main);
                    let overlay =
                        is_statusbar || is_desktop_clock(&wt.class_name) || wt.is_override_redirect;
                    let dim = if overlay || is_focused {
                        1.0
                    } else {
                        self.inactive_dim
                    };
                    let desat = if overlay || is_focused {
                        0.0
                    } else {
                        self.inactive_desaturate
                    };
                    let layer_opacity = self
                        .window_layer_opacity(wt, is_focused, is_statusbar)
                        .clamp(0.0, 1.0);

                    // detect_client_opacity: if window manages its own alpha, don't force opacity.
                    // The sign selects texture-alpha vs forced-opaque sampling;
                    // the magnitude always carries the complete layer opacity.
                    // This keeps premultiplied RGB and alpha on the same fade.
                    // Override-redirect RGBA windows (popups, menus, tooltips) always
                    // use their own alpha — they render their own shadows/borders.
                    let use_texture_alpha = use_client_alpha(
                        wt.has_rgba,
                        self.detect_client_opacity,
                        overlay || wt.bounding_shape.is_some(),
                    );
                    let opacity = if use_texture_alpha {
                        -layer_opacity
                    } else {
                        layer_opacity
                    };
                    // Feature 4: Apply configured/per-animation scale only.
                    // Focus highlighting must not resample client content:
                    // terminal text and its insertion cursor otherwise appear
                    // to flicker on every focus transition.
                    let anim = self.window_animation_frame_for(wt);
                    let (draw_x, draw_y, draw_w, draw_h) =
                        anim.draw_rect(x as f32, y as f32, w as f32, h as f32);

                    let client_clip = ClientClip {
                        slide: clip_for(win),
                        repair: use_scissor.then_some(damage_scissor),
                        shape: wt.bounding_shape.as_deref(),
                        size: (wt.w, wt.h),
                    };
                    // Feature 13: Draw blurred background behind translucent windows (with frame extents mask)
                    // Blur is captured per-window so it includes all windows drawn below.
                    if blur_available {
                        if self.needs_backdrop_blur(wt, status_bar_name_main)
                            && let Some((bx, by, bw, bh)) = blur_draw_rect(
                                (draw_x, draw_y, draw_w, draw_h),
                                self.blur_use_frame_extents,
                                wt.has_rgba,
                                wt.frame_extents,
                            )
                        {
                            // Compute the effective filter depth before looking
                            // up the cache: an automatic quality change must
                            // not reuse a result produced at a different level.
                            let quality = self.compute_window_blur_quality(wt, focused);
                            let depth = if wt.is_frosted && !is_statusbar {
                                self.frosted_glass_strength
                            } else {
                                let monitor_id = self.get_window_monitor_id(wt.x, wt.y, wt.w, wt.h);
                                let monitor_hz = self.get_monitor_refresh_hz(monitor_id);
                                let depth = self
                                    .get_blur_strength_for_hz(monitor_hz)
                                    .unwrap_or(self.blur_strength);
                                frosted_blur_strength(
                                    depth,
                                    self.frosted_glass_strength,
                                    is_statusbar,
                                    quality,
                                )
                            };
                            let blur_levels =
                                blur_levels_for_quality(depth, quality, self.blur_fbos.len());

                            let backdrop_dirty = dirty_below_affects_backdrop(
                                &blur_damage_below,
                                enclosing_dirty_rect(bx, by, bw, bh),
                                blur_levels,
                            );

                            // Reuse this consumer's private result when its
                            // actual backdrop sampling area is unchanged.
                            let cache_hit = self.window_blur_cache_hit(
                                win,
                                blur_below_hash,
                                blur_levels,
                                backdrop_dirty,
                            );

                            // Track blur cache statistics for diagnostics
                            if cache_hit {
                                self.frame_stats.blur_cache_hits += 1;
                            } else {
                                self.frame_stats.blur_cache_misses += 1;
                            }

                            let mut blur_tex = if cache_hit {
                                self.window_blur_cache_texture(win)
                            } else {
                                let blur_bench_start = if self.benchmark.is_running() {
                                    Some(std::time::Instant::now())
                                } else {
                                    None
                                };

                                // Temporarily break out of the window shader to run blur passes.
                                // Capture the current framebuffer (which includes all windows
                                // drawn so far) and produce a blurred texture from it.
                                self.gl_state_tracker.bind_vertex_array(&self.gl, None);
                                self.gl_state_tracker.use_program(&self.gl, None);
                                if use_scissor {
                                    self.gl.disable(glow::SCISSOR_TEST);
                                }

                                let tex = self.run_blur_passes_from_fbo(
                                    if postprocess_active {
                                        self.postprocess_fbo.as_ref().map(|(fbo, _)| *fbo)
                                    } else {
                                        None
                                    },
                                    blur_levels,
                                );

                                if let Some(start) = blur_bench_start {
                                    let pixel_count: u64 = self
                                        .blur_fbos
                                        .iter()
                                        .take(blur_levels)
                                        .map(|l| l.w as u64 * l.h as u64)
                                        .sum();
                                    self.benchmark.record_blur_cost(
                                        pixel_count,
                                        start.elapsed().as_secs_f32() * 1000.0,
                                    );
                                }

                                // Restore state for window drawing
                                if use_scissor {
                                    self.gl.enable(glow::SCISSOR_TEST);
                                }
                                if postprocess_active {
                                    let (pp_fbo, _) = self.postprocess_fbo.as_ref().unwrap();
                                    self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(*pp_fbo));
                                } else {
                                    self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                                }
                                self.gl
                                    .viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
                                // Phase 2: Restore state via tracker after blur
                                self.gl_state_tracker
                                    .use_program(&self.gl, Some(self.program));
                                self.gl.uniform_matrix_4_f32_slice(
                                    self.win_uniforms.projection.as_ref(),
                                    false,
                                    &proj,
                                );
                                self.gl.uniform_1_i32(self.win_uniforms.texture.as_ref(), 0);
                                self.gl.uniform_4_f32(
                                    self.win_uniforms.uv_rect.as_ref(),
                                    0.0,
                                    0.0,
                                    1.0,
                                    1.0,
                                );
                                self.gl_state_tracker
                                    .bind_vertex_array(&self.gl, Some(self.quad_vao));
                                self.gl
                                    .uniform_1_f32(self.win_uniforms.radius.as_ref(), radius);

                                tex
                            };

                            // Copy the result into this window's private cache.
                            // Temporal mixing, when enabled, only reads that
                            // same window's previous result.
                            if let Some(blurred) = blur_tex {
                                let final_blur = if !cache_hit {
                                    // Reaching here at all means this consumer
                                    // takes the backdrop-blur path, so a bar is
                                    // a frosted bar: the one frost up all the
                                    // time, and where a history held across a
                                    // repainting backdrop shows first.
                                    let bar_frost = is_statusbar;
                                    let (cached, temporal_reused) = self.update_window_blur_cache(
                                        win,
                                        blurred,
                                        blur_below_hash,
                                        blur_levels,
                                        bar_frost,
                                        backdrop_dirty,
                                    );
                                    if self.temporal_blur_enabled {
                                        self.temporal_blur_total_count += 1;
                                        if temporal_reused {
                                            self.temporal_blur_reuse_count += 1;
                                        }
                                    }
                                    // update_window_blur_cache deliberately
                                    // leaves the raw program/VAO unbound.
                                    self.gl_state_tracker.reset_draw_bindings();
                                    // Restore framebuffer + window-shader state for the
                                    // backdrop-quad draw that follows: the mix function
                                    // changes program/VAO/active framebuffer.
                                    if postprocess_active {
                                        let (pp_fbo, _) = self.postprocess_fbo.as_ref().unwrap();
                                        self.gl.bind_framebuffer(glow::FRAMEBUFFER, Some(*pp_fbo));
                                    } else {
                                        self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                                    }
                                    self.gl.viewport(
                                        0,
                                        0,
                                        self.screen_w as i32,
                                        self.screen_h as i32,
                                    );
                                    self.gl_state_tracker
                                        .use_program(&self.gl, Some(self.program));
                                    self.gl.uniform_matrix_4_f32_slice(
                                        self.win_uniforms.projection.as_ref(),
                                        false,
                                        &proj,
                                    );
                                    self.gl.uniform_1_i32(self.win_uniforms.texture.as_ref(), 0);
                                    self.gl.uniform_4_f32(
                                        self.win_uniforms.uv_rect.as_ref(),
                                        0.0,
                                        0.0,
                                        1.0,
                                        1.0,
                                    );
                                    self.gl_state_tracker
                                        .bind_vertex_array(&self.gl, Some(self.quad_vao));
                                    self.gl
                                        .uniform_1_f32(self.win_uniforms.radius.as_ref(), radius);
                                    cached
                                } else {
                                    blurred
                                };
                                blur_tex = Some(final_blur);
                            }

                            if let Some(blur_tex) = blur_tex {
                                let ui_palette =
                                    crate::backend::compositor_common::ui_theme::palette();
                                if wt.bounding_shape.is_none()
                                    && let Some(sheet) = ui_palette.window_glass(
                                        &wt.class_name,
                                        wt.has_rgba,
                                        is_statusbar,
                                        radius,
                                        (bw, bh),
                                    )
                                {
                                    let previous_backdrop = self.glass_backdrop;
                                    self.glass_backdrop = Some(blur_tex);
                                    self.glass_fill_rounded(
                                        &proj,
                                        bx,
                                        by,
                                        bw,
                                        bh,
                                        sheet.radius,
                                        sheet.radius,
                                        sheet.tint,
                                        fade,
                                        &sheet.params,
                                        sheet.bar_frost,
                                    );
                                    self.glass_backdrop = previous_backdrop;
                                    // `glass_fill_rounded` binds the glass program
                                    // behind the tracker's back. Forget what the
                                    // tracker believes is bound, or its dedupe
                                    // skips the restore and the bar pixmap below
                                    // is drawn through the glass shader: a sheet
                                    // with no bar on it.
                                    self.gl_state_tracker.reset_draw_bindings();
                                    self.gl_state_tracker
                                        .use_program(&self.gl, Some(self.program));
                                    self.gl.uniform_matrix_4_f32_slice(
                                        self.win_uniforms.projection.as_ref(),
                                        false,
                                        &proj,
                                    );
                                    self.gl.uniform_1_i32(self.win_uniforms.texture.as_ref(), 0);
                                    self.gl_state_tracker
                                        .bind_vertex_array(&self.gl, Some(self.quad_vao));
                                    self.gl
                                        .uniform_1_f32(self.win_uniforms.radius.as_ref(), radius);
                                    self.gl.uniform_4_f32(
                                        self.win_uniforms.uv_rect.as_ref(),
                                        0.0,
                                        0.0,
                                        1.0,
                                        1.0,
                                    );
                                } else {
                                    self.gl.active_texture(glow::TEXTURE0);
                                    self.gl.bind_texture(glow::TEXTURE_2D, Some(blur_tex));
                                    let uv_x = (bx / self.screen_w as f32).clamp(0.0, 1.0);
                                    let uv_w = (bw / self.screen_w as f32).clamp(0.0, 1.0);
                                    let uv_y_top = (by / self.screen_h as f32).clamp(0.0, 1.0);
                                    let uv_h = (bh / self.screen_h as f32).clamp(0.0, 1.0);
                                    self.gl.uniform_4_f32(
                                        self.win_uniforms.uv_rect.as_ref(),
                                        uv_x,
                                        uv_y_top,
                                        uv_w,
                                        uv_h,
                                    );
                                    self.gl
                                        .uniform_1_f32(self.win_uniforms.opacity.as_ref(), fade);
                                    self.gl.uniform_1_f32(self.win_uniforms.dim.as_ref(), 1.0);
                                    self.gl.uniform_1_f32(self.win_uniforms.desat.as_ref(), 0.0);
                                    self.gl
                                        .uniform_2_f32(self.win_uniforms.size.as_ref(), bw, bh);
                                    self.gl.uniform_4_f32(
                                        self.win_uniforms.rect.as_ref(),
                                        bx,
                                        by,
                                        bw,
                                        bh,
                                    );
                                    self.draw_client_arrays(
                                        client_clip,
                                        (draw_x, draw_y, draw_w, draw_h),
                                        glow::TRIANGLE_STRIP,
                                        QUAD,
                                    );
                                    self.gl.uniform_4_f32(
                                        self.win_uniforms.uv_rect.as_ref(),
                                        0.0,
                                        0.0,
                                        1.0,
                                        1.0,
                                    );
                                }
                            }
                        }
                    }

                    // Phase 3.1: Motion trail ghost copies at historical positions
                    if self.motion_trail_enabled && !wt.motion_trail.is_empty() {
                        let trail_params = self.motion_trail_params(wt);
                        self.gl.uniform_1_f32(self.win_uniforms.dim.as_ref(), 0.7);
                        self.gl.uniform_1_f32(self.win_uniforms.desat.as_ref(), 0.0);
                        self.gl.active_texture(glow::TEXTURE0);
                        self.gl.bind_texture(glow::TEXTURE_2D, Some(wt.gl_texture));
                        for ghost in wt.motion_trail.ghosts(
                            std::time::Instant::now(),
                            &trail_params,
                            draw_w,
                            draw_h,
                        ) {
                            let trail_layer = (ghost.opacity * layer_opacity).clamp(0.0, 1.0);
                            self.gl.uniform_1_f32(
                                self.win_uniforms.opacity.as_ref(),
                                if use_texture_alpha {
                                    -trail_layer
                                } else {
                                    trail_layer
                                },
                            );
                            self.gl.uniform_4_f32(
                                self.win_uniforms.rect.as_ref(),
                                ghost.x,
                                ghost.y,
                                ghost.width,
                                ghost.height,
                            );
                            self.gl.uniform_2_f32(
                                self.win_uniforms.size.as_ref(),
                                ghost.width,
                                ghost.height,
                            );
                            self.draw_client_arrays(
                                client_clip,
                                (ghost.x, ghost.y, ghost.width, ghost.height),
                                glow::TRIANGLE_STRIP,
                                QUAD,
                            );
                        }
                    }

                    self.gl.active_texture(glow::TEXTURE0);
                    self.gl.bind_texture(glow::TEXTURE_2D, Some(wt.gl_texture));

                    // The regular window shader owns the ripple distortion.
                    // Prefer it for the short open animation rather than
                    // silently advancing an invisible ripple behind the
                    // mutually-exclusive wobbly/tilt geometry passes.
                    let ripple_prog =
                        self.ripple_active
                            .iter()
                            .find(|r| r.x11_win == win)
                            .map(|r| {
                                let elapsed = r.start.elapsed().as_secs_f32();
                                (elapsed / self.ripple_duration.max(f32::EPSILON)).min(1.0)
                            });

                    // Wobbly windows: use grid spring-mass deformation shader
                    if self.wobbly_windows && wt.wobbly.is_some() && ripple_prog.is_none() {
                        let wobbly = wt.wobbly.as_ref().unwrap();
                        self.gl.use_program(Some(self.wobbly_program));
                        self.gl.uniform_matrix_4_f32_slice(
                            self.wobbly_uniforms.projection.as_ref(),
                            false,
                            &proj,
                        );
                        self.gl.uniform_4_f32(
                            self.wobbly_uniforms.rect.as_ref(),
                            draw_x,
                            draw_y,
                            draw_w,
                            draw_h,
                        );
                        self.gl
                            .uniform_1_i32(self.wobbly_uniforms.texture.as_ref(), 0);
                        self.gl
                            .uniform_1_f32(self.wobbly_uniforms.opacity.as_ref(), opacity);
                        self.gl
                            .uniform_1_f32(self.wobbly_uniforms.radius.as_ref(), radius);
                        self.gl
                            .uniform_2_f32(self.wobbly_uniforms.size.as_ref(), draw_w, draw_h);
                        self.gl
                            .uniform_1_f32(self.wobbly_uniforms.dim.as_ref(), dim);
                        self.gl.uniform_4_f32(
                            self.wobbly_uniforms.uv_rect.as_ref(),
                            0.0,
                            0.0,
                            1.0,
                            1.0,
                        );
                        // Upload grid offsets as flat vec2 array
                        self.scratch_wobbly_flat.clear();
                        self.scratch_wobbly_flat.reserve(wobbly.offsets.len() * 2);
                        for offset in &wobbly.offsets {
                            self.scratch_wobbly_flat.push(offset[0]);
                            self.scratch_wobbly_flat.push(offset[1]);
                        }
                        self.gl.uniform_2_f32_slice(
                            self.wobbly_uniforms.grid_offsets.as_ref(),
                            &self.scratch_wobbly_flat,
                        );
                        let grid_n = wobbly.grid_n as i32;
                        self.gl
                            .uniform_1_i32(self.wobbly_uniforms.grid_n.as_ref(), grid_n);
                        // Grid: (grid_n-1)^2 quads, 6 verts each
                        let quads = grid_n - 1;
                        self.draw_client_arrays(
                            client_clip,
                            (draw_x, draw_y, draw_w, draw_h),
                            glow::TRIANGLES,
                            (0, quads * quads * 6),
                        );

                        // Restore standard window program
                        self.gl.use_program(Some(self.program));
                        self.gl.uniform_matrix_4_f32_slice(
                            self.win_uniforms.projection.as_ref(),
                            false,
                            &proj,
                        );
                        self.gl.uniform_1_i32(self.win_uniforms.texture.as_ref(), 0);
                        self.gl.uniform_4_f32(
                            self.win_uniforms.uv_rect.as_ref(),
                            0.0,
                            0.0,
                            1.0,
                            1.0,
                        );
                        self.gl
                            .uniform_1_f32(self.win_uniforms.radius.as_ref(), radius);
                    } else if self.window_tilt
                        && is_focused
                        && !is_statusbar
                        && ripple_prog.is_none()
                    {
                        // Update tilt target from mouse position (clamped)
                        let cx = draw_x + draw_w * 0.5;
                        let cy = draw_y + draw_h * 0.5;
                        let rel_x = ((self.mouse_x - cx) / (draw_w * 0.5)).clamp(-1.0, 1.0);
                        let rel_y = ((self.mouse_y - cy) / (draw_h * 0.5)).clamp(-1.0, 1.0);
                        self.tilt_target_x = (-rel_y * self.tilt_amount).clamp(-0.35, 0.35);
                        self.tilt_target_y = (rel_x * self.tilt_amount).clamp(-0.35, 0.35);

                        self.gl.use_program(Some(self.tilt_program));
                        self.gl.uniform_matrix_4_f32_slice(
                            self.tilt_uniforms.projection.as_ref(),
                            false,
                            &proj,
                        );
                        self.gl.uniform_4_f32(
                            self.tilt_uniforms.rect.as_ref(),
                            draw_x,
                            draw_y,
                            draw_w,
                            draw_h,
                        );
                        self.gl
                            .uniform_1_i32(self.tilt_uniforms.texture.as_ref(), 0);
                        self.gl
                            .uniform_1_f32(self.tilt_uniforms.opacity.as_ref(), opacity);
                        self.gl
                            .uniform_1_f32(self.tilt_uniforms.radius.as_ref(), radius);
                        self.gl
                            .uniform_2_f32(self.tilt_uniforms.size.as_ref(), draw_w, draw_h);
                        self.gl.uniform_1_f32(self.tilt_uniforms.dim.as_ref(), dim);
                        self.gl.uniform_4_f32(
                            self.tilt_uniforms.uv_rect.as_ref(),
                            0.0,
                            0.0,
                            1.0,
                            1.0,
                        );
                        self.gl.uniform_2_f32(
                            self.tilt_uniforms.tilt.as_ref(),
                            self.tilt_current_x,
                            self.tilt_current_y,
                        );
                        self.gl.uniform_1_f32(
                            self.tilt_uniforms.perspective.as_ref(),
                            self.tilt_perspective,
                        );
                        let grid = self.tilt_grid as i32;
                        self.gl
                            .uniform_1_i32(self.tilt_uniforms.grid_size.as_ref(), grid);
                        self.gl
                            .uniform_2_f32(self.tilt_uniforms.light_dir.as_ref(), 0.0, -1.0);
                        // Grid: grid^2 quads, 6 verts each
                        self.draw_client_arrays(
                            client_clip,
                            (draw_x, draw_y, draw_w, draw_h),
                            glow::TRIANGLES,
                            (0, grid * grid * 6),
                        );

                        // Restore standard window program
                        self.gl.use_program(Some(self.program));
                        self.gl.uniform_matrix_4_f32_slice(
                            self.win_uniforms.projection.as_ref(),
                            false,
                            &proj,
                        );
                        self.gl.uniform_1_i32(self.win_uniforms.texture.as_ref(), 0);
                        self.gl.uniform_4_f32(
                            self.win_uniforms.uv_rect.as_ref(),
                            0.0,
                            0.0,
                            1.0,
                            1.0,
                        );
                        self.gl
                            .uniform_1_f32(self.win_uniforms.radius.as_ref(), radius);
                    } else {
                        self.gl
                            .uniform_1_f32(self.win_uniforms.opacity.as_ref(), opacity);
                        self.gl.uniform_1_f32(self.win_uniforms.dim.as_ref(), dim);
                        self.gl
                            .uniform_1_f32(self.win_uniforms.desat.as_ref(), desat);
                        self.gl
                            .uniform_2_f32(self.win_uniforms.size.as_ref(), draw_w, draw_h);
                        self.gl.uniform_4_f32(
                            self.win_uniforms.rect.as_ref(),
                            draw_x,
                            draw_y,
                            draw_w,
                            draw_h,
                        );

                        // Window-open ripple: set per-window distortion uniforms
                        if let Some(progress) = ripple_prog {
                            self.gl.uniform_1_f32(
                                self.win_uniforms.ripple_progress.as_ref(),
                                progress,
                            );
                            self.gl.uniform_1_f32(
                                self.win_uniforms.ripple_amplitude.as_ref(),
                                self.ripple_amplitude,
                            );
                        } else {
                            self.gl
                                .uniform_1_f32(self.win_uniforms.ripple_amplitude.as_ref(), 0.0);
                        }

                        self.draw_client_arrays(
                            client_clip,
                            (draw_x, draw_y, draw_w, draw_h),
                            glow::TRIANGLE_STRIP,
                            QUAD,
                        );

                        // Reset ripple for next window
                        if ripple_prog.is_some() {
                            self.gl
                                .uniform_1_f32(self.win_uniforms.ripple_amplitude.as_ref(), 0.0);
                        }
                    }

                    // Same predicate that fed `client_window_count`: only
                    // counted clients receive a ring, including a lone one.
                    if counts_for_smart_borders(
                        &wt.class_name,
                        status_bar_name_main,
                        wt.is_override_redirect,
                    ) && !direct_candidate
                        && ((effective_border_enabled && base_border_width > 0.0)
                            || has_special_border)
                    {
                        let focus_highlight_progress = focus_highlight_active_for_win.then(|| {
                            let elapsed_ms =
                                self.focus_highlight_start.unwrap().1.elapsed().as_millis() as f32;
                            elapsed_ms / self.focus_highlight_duration_ms as f32
                        });
                        let attention = attention_active_for_win.then(|| {
                            attention_border_style(
                                self.attention_color,
                                self.compositor_start_time.elapsed().as_secs_f32(),
                                1.0,
                                effective_border_enabled,
                                base_border_width,
                            )
                        });
                        let style = window_border_style(&WindowBorderInputs {
                            is_focused,
                            is_pip: wt.is_pip,
                            focus_highlight_progress,
                            attention,
                            ordinary_enabled: effective_border_enabled,
                            ordinary_width: base_border_width,
                            focused_color: self.border_color_focused,
                            unfocused_color: self.border_color_unfocused,
                            highlight_color: self.focus_highlight_color,
                            pip_color: self.pip_border_color,
                            pip_width: self.pip_border_width,
                        });
                        let color = style.map_or([0.0; 4], |style| style.color);
                        let bw = style.map_or(0.0, |style| style.width);

                        if bw > 0.0 {
                            let bdr_x = draw_x - bw;
                            let bdr_y = draw_y - bw;
                            let bdr_w = draw_w + 2.0 * bw;
                            let bdr_h = draw_h + 2.0 * bw;
                            // Concentric corners: the ring's inner edge sits bw
                            // inside the outer rect, so the outer radius must be
                            // radius + bw for the inner curve to match the
                            // window's radius (no wedge gap at corners).
                            let outer_radius = if radius > 0.0 { radius + bw } else { 0.0 };

                            let gradient = style.and_then(|style| {
                                style.gradient_colors(
                                    self.border_gradient_enabled,
                                    self.border_gradient_color_a,
                                    self.border_gradient_color_b,
                                    self.focus_highlight_color,
                                )
                            });

                            if let Some([[ar, ag, ab, aa], [br, bg, bb, ba]]) = gradient {
                                let angle = (self.border_gradient_angle
                                    + self.border_gradient_speed
                                        * self.compositor_start_time.elapsed().as_secs_f32())
                                .to_radians();
                                self.gl.use_program(Some(self.gradient_border_program));
                                self.gl.uniform_matrix_4_f32_slice(
                                    self.gradient_border_uniforms.projection.as_ref(),
                                    false,
                                    &proj,
                                );
                                self.gl.uniform_1_f32(
                                    self.gradient_border_uniforms.border_width.as_ref(),
                                    bw,
                                );
                                self.gl.uniform_4_f32(
                                    self.gradient_border_uniforms.color_a.as_ref(),
                                    ar,
                                    ag,
                                    ab,
                                    aa * fade,
                                );
                                self.gl.uniform_4_f32(
                                    self.gradient_border_uniforms.color_b.as_ref(),
                                    br,
                                    bg,
                                    bb,
                                    ba * fade,
                                );
                                self.gl.uniform_1_f32(
                                    self.gradient_border_uniforms.gradient_angle.as_ref(),
                                    angle,
                                );
                                self.set_gradient_border_radii(outer_radius, outer_radius);
                                self.gl.uniform_2_f32(
                                    self.gradient_border_uniforms.size.as_ref(),
                                    bdr_w,
                                    bdr_h,
                                );
                                self.gl.uniform_4_f32(
                                    self.gradient_border_uniforms.rect.as_ref(),
                                    bdr_x,
                                    bdr_y,
                                    bdr_w,
                                    bdr_h,
                                );
                            } else {
                                self.gl.use_program(Some(self.border_program));
                                self.gl.uniform_matrix_4_f32_slice(
                                    self.border_uniforms.projection.as_ref(),
                                    false,
                                    &proj,
                                );
                                self.gl
                                    .uniform_1_f32(self.border_uniforms.border_width.as_ref(), bw);
                                self.gl.uniform_4_f32(
                                    self.border_uniforms.border_color.as_ref(),
                                    color[0],
                                    color[1],
                                    color[2],
                                    color[3] * fade,
                                );
                                self.set_border_radii(outer_radius, outer_radius);
                                self.gl.uniform_2_f32(
                                    self.border_uniforms.size.as_ref(),
                                    bdr_w,
                                    bdr_h,
                                );
                                self.gl.uniform_4_f32(
                                    self.border_uniforms.rect.as_ref(),
                                    bdr_x,
                                    bdr_y,
                                    bdr_w,
                                    bdr_h,
                                );
                            }
                            self.draw_window_arrays(
                                clip_for(win),
                                use_scissor.then_some(damage_scissor),
                                glow::TRIANGLE_STRIP,
                                CLIENT_RING,
                            );

                            self.gl.use_program(Some(self.program));
                            self.gl.uniform_matrix_4_f32_slice(
                                self.win_uniforms.projection.as_ref(),
                                false,
                                &proj,
                            );
                            self.gl.uniform_1_i32(self.win_uniforms.texture.as_ref(), 0);
                            self.gl.uniform_4_f32(
                                self.win_uniforms.uv_rect.as_ref(),
                                0.0,
                                0.0,
                                1.0,
                                1.0,
                            );
                            self.gl
                                .uniform_1_f32(self.win_uniforms.radius.as_ref(), radius);
                        }
                    }

                    // Update the dependency key seen by blur consumers above
                    // this window. Besides stacking/geometry, include visual
                    // state that can change without texture damage (focus,
                    // opacity, dimming, fades, scale, rounded clipping and glow).
                    let glow_style = glow_settings.style_for_client(
                        WindowGlowTarget {
                            focused: is_focused,
                            fullscreen: window_prefers_direct_presentation(
                                wt.is_fullscreen,
                                wt.bypass_compositor,
                            ),
                            override_redirect: wt.is_override_redirect,
                            shaped: wt.bounding_shape.is_some(),
                            class_name: &wt.class_name,
                            fade: fade * peek_mul,
                        },
                        frame_status_bar_name,
                    );
                    let glow_hash = glow_style
                        .map(WindowGlowStyle::hash_words)
                        .unwrap_or([0; 3]);
                    if let Some((x, y, w, h)) = clip_for(win) {
                        for edge in [x, y, w, h] {
                            blur_below_hash = blur_below_hash
                                .wrapping_mul(6364136223846793005)
                                .wrapping_add(u64::from(edge as u32));
                        }
                    }
                    for value in [
                        win as u64,
                        ((x as u64) << 32) | y as u32 as u64,
                        ((w as u64) << 32) | h as u64,
                        ((draw_x.to_bits() as u64) << 32) | draw_y.to_bits() as u64,
                        ((draw_w.to_bits() as u64) << 32) | draw_h.to_bits() as u64,
                        ((opacity.to_bits() as u64) << 32) | dim.to_bits() as u64,
                        ((fade.to_bits() as u64) << 32) | radius.to_bits() as u64,
                        u64::from(is_focused) | (u64::from(has_special_border) << 1),
                        glow_hash[0],
                        glow_hash[1],
                        glow_hash[2],
                    ] {
                        blur_below_hash = blur_below_hash
                            .wrapping_mul(6364136223846793005)
                            .wrapping_add(value);
                    }
                    if blur_dirty_wins.binary_search(&win).is_ok() {
                        blur_damage_below
                            .push(enclosing_dirty_rect(draw_x, draw_y, draw_w, draw_h));
                    }
                }
            }

            self.gl_state_tracker.bind_vertex_array(&self.gl, None);
            self.gl_state_tracker.use_program(&self.gl, None);
        }

        self.frame_profiler.checkpoint("windows");
        // === Pass 2b: Genie minimize animations ===
        let genie_frame_sample_time = (!self.genie_active.is_empty()).then(std::time::Instant::now);
        if let Some(now) = genie_frame_sample_time {
            let duration_secs = self.genie_duration_ms.max(1) as f32 / 1000.0;
            unsafe {
                self.gl.use_program(Some(self.genie_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.genie_uniforms.projection.as_ref(),
                    false,
                    &proj,
                );
                self.gl
                    .uniform_1_i32(self.genie_uniforms.texture.as_ref(), 0);
                self.gl
                    .uniform_4_f32(self.genie_uniforms.uv_rect.as_ref(), 0.0, 0.0, 1.0, 1.0);
                self.gl
                    .uniform_1_f32(self.genie_uniforms.radius.as_ref(), 0.0);
                let grid = 12i32;
                self.gl
                    .uniform_1_i32(self.genie_uniforms.grid_size.as_ref(), grid);
                self.gl.bind_vertex_array(Some(self.quad_vao));

                for ga in &self.genie_active {
                    let (progress, _) =
                        super::effects::genie_animation_progress(ga, now, duration_secs);
                    let opacity = 1.0 - progress;
                    let dock = ga.target.center();
                    self.gl.uniform_4_f32(
                        self.genie_uniforms.rect.as_ref(),
                        ga.x,
                        ga.y,
                        ga.w,
                        ga.h,
                    );
                    self.gl
                        .uniform_2_f32(self.genie_uniforms.size.as_ref(), ga.w, ga.h);
                    self.gl
                        .uniform_1_f32(self.genie_uniforms.progress.as_ref(), progress);
                    self.gl
                        .uniform_2_f32(self.genie_uniforms.dock_pos.as_ref(), dock.0, dock.1);
                    self.gl.uniform_2_f32(
                        self.genie_uniforms.dock_size.as_ref(),
                        ga.target.width as f32,
                        ga.target.height as f32,
                    );
                    self.gl.uniform_1_f32(
                        self.genie_uniforms.opacity.as_ref(),
                        if ga.has_rgba { -opacity } else { opacity },
                    );
                    self.gl.uniform_1_f32(self.genie_uniforms.dim.as_ref(), 1.0);
                    self.gl.active_texture(glow::TEXTURE0);
                    self.gl.bind_texture(glow::TEXTURE_2D, Some(ga.gl_texture));
                    self.draw_arrays(glow::TRIANGLES, 0, grid * grid * 6);
                }

                self.gl.bind_vertex_array(None);
                self.gl.use_program(None);
            }
        }

        self.render_minimized_dock_items(&proj);
        self.render_dock_preview(&proj);
        self.render_dock_group(&proj);

        // === Pass 3c: Window tab bars ===
        if self.window_tabs_enabled && !self.window_groups.is_empty() {
            self.refresh_tab_titles();
            self.render_tab_bar(&proj);
        }

        // === Pass 4: Post-processing (features 8/9/10) ===
        if postprocess_active {
            let (_, pp_tex) = self.postprocess_fbo.as_ref().unwrap();
            let pp_tex = *pp_tex;
            unsafe {
                // Switch back to default framebuffer
                self.gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                self.gl
                    .viewport(0, 0, self.screen_w as i32, self.screen_h as i32);
                self.gl.clear(glow::COLOR_BUFFER_BIT);

                self.gl.use_program(Some(self.postprocess_program));
                // Set up fullscreen quad
                let pp_proj = ortho(
                    0.0,
                    self.screen_w as f32,
                    self.screen_h as f32,
                    0.0,
                    -1.0,
                    1.0,
                );
                // P5F.1: Use cached uniform locations (no per-frame driver call)
                self.gl.uniform_matrix_4_f32_slice(
                    self.postprocess_uniforms.projection.as_ref(),
                    false,
                    &pp_proj,
                );
                self.gl.uniform_4_f32(
                    self.postprocess_uniforms.rect.as_ref(),
                    0.0,
                    0.0,
                    self.screen_w as f32,
                    self.screen_h as f32,
                );

                self.gl
                    .uniform_1_i32(self.postprocess_uniforms.texture.as_ref(), 0);
                self.gl.uniform_1_f32(
                    self.postprocess_uniforms.color_temp.as_ref(),
                    self.color_temperature,
                );
                self.gl.uniform_1_f32(
                    self.postprocess_uniforms.saturation.as_ref(),
                    self.saturation,
                );
                // Idle dim / user brightness is applied after toast/OSD/system UI.
                self.gl
                    .uniform_1_f32(self.postprocess_uniforms.brightness.as_ref(), 1.0);
                self.gl
                    .uniform_1_f32(self.postprocess_uniforms.contrast.as_ref(), self.contrast);
                self.gl.uniform_1_i32(
                    self.postprocess_uniforms.invert.as_ref(),
                    if self.invert_colors { 1 } else { 0 },
                );
                self.gl.uniform_1_i32(
                    self.postprocess_uniforms.grayscale.as_ref(),
                    if self.grayscale { 1 } else { 0 },
                );

                // HDR tone mapping uniforms
                self.gl.uniform_1_i32(
                    self.postprocess_uniforms.hdr_enabled.as_ref(),
                    if self.hdr_enabled { 1 } else { 0 },
                );
                self.gl.uniform_1_f32(
                    self.postprocess_uniforms.hdr_peak_nits.as_ref(),
                    self.hdr_peak_nits,
                );
                self.gl.uniform_1_i32(
                    self.postprocess_uniforms.tone_mapping_method.as_ref(),
                    self.tone_mapping_method,
                );
                self.gl
                    .uniform_1_i32(self.postprocess_uniforms.eotf_mode.as_ref(), self.eotf_mode);
                self.gl.uniform_1_i32(
                    self.postprocess_uniforms.output_colorspace.as_ref(),
                    self.output_colorspace,
                );

                // Magnifier uniforms
                self.gl.uniform_1_i32(
                    self.magnifier_uniforms.magnifier_enabled.as_ref(),
                    if self.magnifier_enabled { 1 } else { 0 },
                );
                if self.magnifier_enabled {
                    let cx = self.mouse_x / self.screen_w as f32;
                    let cy = self.mouse_y / self.screen_h as f32;
                    // The fragment shader flips Y (uv.y = 1.0 - v_uv.y) so that
                    // uv.y=1 corresponds to the top of the screen.  Flip cy to match.
                    self.gl.uniform_2_f32(
                        self.magnifier_uniforms.magnifier_center.as_ref(),
                        cx,
                        1.0 - cy,
                    );
                    self.gl.uniform_1_f32(
                        self.magnifier_uniforms.magnifier_radius.as_ref(),
                        self.magnifier_radius,
                    );
                    self.gl.uniform_1_f32(
                        self.magnifier_uniforms.magnifier_zoom.as_ref(),
                        self.magnifier_zoom,
                    );
                }

                // Colorblind correction uniform
                self.gl.uniform_1_i32(
                    self.magnifier_uniforms.colorblind_mode.as_ref(),
                    self.colorblind_mode,
                );

                self.gl.active_texture(glow::TEXTURE0);
                self.gl.bind_texture(glow::TEXTURE_2D, Some(pp_tex));
                self.gl.bind_vertex_array(Some(self.quad_vao));
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

                self.gl.bind_vertex_array(None);
                self.gl.use_program(None);
            }
        }

        // === Pass 4b: WaterLily native-size compositor layer ===
        // Draw after client post-processing so the simulation never changes
        // client sampling, magnification, accessibility filters, or HDR state.
        // The Composite Overlay Window has an empty input shape, so the quad
        // remains click-through and cannot take keyboard focus.
        if self
            .waterlily
            .draw(&self.gl, self.quad_vao, &proj, None, false)
        {
            self.gl_state_tracker.reset_draw_bindings();
            self.frame_draw_calls
                .set(self.frame_draw_calls.get().saturating_add(1));
        }
        self.render_desktop_visual(&proj);

        // Tick tilt after the render loop has set tilt_target from the focused window.
        // If no focused window set tilt_target this frame, it keeps 0 from the reset
        // at the start of the loop (see the tilt branch which sets tilt_target_x/y).
        let tilt_animating = self.tick_tilt(effect_dt);
        self.effect_tick_clock.finish_frame(
            std::time::Instant::now(),
            fades_active || particles_active || tilt_animating || self.overview_animation_pending(),
        );
        if tilt_animating {
            self.needs_render = true;
        }

        self.frame_profiler.checkpoint("effects");
        // === Pass 5: Debug HUD (feature 11) ===
        if self.debug_hud {
            // Show only completed swaps. This frame can still fail.
            let (avg_dt, min_dt, max_dt) = self.frame_stats.interval_summary_ms();
            let fps = self.frame_stats_fps();

            let mut rows = hud::HudRows::default();
            rows.section("Frame");
            rows.stat("FPS", format!("{fps:.1}"));
            rows.stat(
                "Frame time",
                format!("{:.1} ms  ({:.1} / {:.1} min-max)", avg_dt, min_dt, max_dt),
            );
            rows.section("Scene");
            rows.stat("Windows", self.windows.len());
            rows.stat("Damage tiles", self.damage_tracker.tile_count());
            rows.stat(
                "Dirty area",
                format!("{:.0} %", self.damage_tracker.dirty_fraction() * 100.0),
            );
            rows.section("System");
            rows.stat("Memory", format!("{:.1} MiB RSS", self.sys_stats.rss_mib()));
            rows.stat("CPU", format!("{:.1} %", self.sys_stats.cpu_pct()));
            if self.debug_hud_extended {
                let tex_mem_kb = self.windows.values().fold(0u64, |acc, window| {
                    let (w, h) = (window.w as u64, window.h as u64);
                    acc.saturating_add(w.saturating_mul(h).saturating_mul(4))
                }) / 1024;
                let blur_hit_rate =
                    if self.frame_stats.blur_cache_hits + self.frame_stats.blur_cache_misses > 0 {
                        100.0 * self.frame_stats.blur_cache_hits as f32
                            / (self.frame_stats.blur_cache_hits
                                + self.frame_stats.blur_cache_misses)
                                as f32
                    } else {
                        0.0
                    };
                rows.section("Render");
                rows.stat("Draw calls", self.frame_stats.draw_calls);
                rows.stat("Texture memory", format!("{tex_mem_kb} KB"));
                rows.stat(
                    "Blur cache",
                    format!(
                        "{:.0} % hit ({}/{})",
                        blur_hit_rate,
                        self.frame_stats.blur_cache_hits,
                        self.frame_stats.blur_cache_misses
                    ),
                );
                rows.stat("Blur quality", format!("{:?}", self.blur_quality));

                // Add input latency stats if available
                let (avg, p50, p95, p99) = self.compute_latency_stats();
                if avg > 0.0 {
                    rows.section("Pointer to swap return");
                    rows.stat("Average", format!("{avg:.1} ms"));
                    rows.stat(
                        "p50 / p95 / p99",
                        format!("{p50:.1} / {p95:.1} / {p99:.1} ms"),
                    );
                }

                // Per-zone profiler breakdown
                let zones_map = self.frame_profiler.all_zone_stats();
                if !zones_map.is_empty() {
                    rows.section("Profiler (avg / min / max ms)");
                    let mut zones: Vec<_> = zones_map.into_iter().collect();
                    zones.sort_by(|a, b| a.0.cmp(b.0));
                    for (name, zs) in zones {
                        rows.stat(
                            name,
                            format!("{:.2} / {:.2} / {:.2}", zs.avg_ms, zs.min_ms, zs.max_ms),
                        );
                    }
                }
            }

            // Rasterize the sections (skips upload if nothing changed), then
            // draw the Material card around them.
            let title = format!("{}  JWM Compositor", hud::TITLE_ICON);
            let chip = if self.debug_hud_extended {
                "x11 · extended"
            } else {
                "x11"
            };
            self.update_hud_textures(&title, chip, &rows);
            let (meter, tone) = hud::fps_meter(fps, self.frame_clock.hz as f32);
            self.render_debug_hud_card(&proj, meter, tone);

            // Log stats periodically
            if self.frame_stats.frame_count % 60 == 0 {
                if self.debug_hud_extended {
                    let tex_mem_kb = self.windows.values().fold(0u64, |acc, window| {
                        let (w, h) = (window.w as u64, window.h as u64);
                        acc.saturating_add(w.saturating_mul(h).saturating_mul(4))
                    }) / 1024;
                    log::info!(
                        "[HUD] FPS: {:.1}, frame_time: {:.2}ms, windows: {}, draw_calls: {}, tex_mem: {}KB, blur_hits: {}, blur_misses: {}",
                        fps,
                        avg_dt,
                        self.windows.len(),
                        self.frame_stats.draw_calls,
                        tex_mem_kb,
                        self.frame_stats.blur_cache_hits,
                        self.frame_stats.blur_cache_misses,
                    );
                    self.frame_stats.draw_calls = 0;
                } else {
                    log::info!(
                        "[HUD] FPS: {:.1}, frame_time: {:.2}ms, windows: {}",
                        fps,
                        avg_dt,
                        self.windows.len()
                    );
                }
            }
        }

        // === Pass 5b: Screen edge glow ===
        // Tick the countdown so the glow expires even without new mouse events.
        if self.edge_glow {
            self.edge_glow_tick(self.mouse_x, self.mouse_y);
        }
        if self.edge_glow_active && self.edge_glow_width > 0.0 {
            unsafe {
                self.gl.use_program(Some(self.edge_glow_program));
                self.gl.uniform_matrix_4_f32_slice(
                    self.edge_glow_uniforms.projection.as_ref(),
                    false,
                    &proj,
                );
                self.gl.uniform_4_f32(
                    self.edge_glow_uniforms.rect.as_ref(),
                    0.0,
                    0.0,
                    self.screen_w as f32,
                    self.screen_h as f32,
                );
                self.gl.uniform_4_f32(
                    self.edge_glow_uniforms.glow_color.as_ref(),
                    self.edge_glow_color[0],
                    self.edge_glow_color[1],
                    self.edge_glow_color[2],
                    self.edge_glow_color[3],
                );
                self.gl.uniform_1_f32(
                    self.edge_glow_uniforms.glow_width.as_ref(),
                    self.edge_glow_width,
                );
                self.gl.uniform_2_f32(
                    self.edge_glow_uniforms.mouse.as_ref(),
                    self.mouse_x,
                    self.mouse_y,
                );
                self.gl.uniform_2_f32(
                    self.edge_glow_uniforms.screen_size.as_ref(),
                    self.screen_w as f32,
                    self.screen_h as f32,
                );
                self.gl.uniform_1_f32(
                    self.edge_glow_uniforms.time.as_ref(),
                    self.compositor_start_time.elapsed().as_secs_f32(),
                );
                self.gl.bind_vertex_array(Some(self.quad_vao));
                self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                self.gl.bind_vertex_array(None);
                self.gl.use_program(None);
            }
        }

        // === Pass 5c: Particle effects ===
        if !self.particle_systems.is_empty() {
            self.render_particles(&proj);
        }

        // === Pass 5d: Overview overlay ===
        if self.overview_active {
            self.render_overview(&proj, focused);
        }

        // === Pass 5f: Expose/Mission Control overlay ===
        if self.expose_active || !self.expose_entries.is_empty() {
            self.render_expose(&proj);
        }

        // === Pass 5h: Per-monitor lock shades ===
        // Above every client, the status bar and the overlays above them, and
        // ahead of the capture below: a locked monitor is sensitive content,
        // so a screenshot, a recording or the remote viewer must see the
        // shade rather than what it covers. The chrome drawn after the
        // capture — toasts, the OSD — is covered by the second pass at the
        // end of the frame.
        if !self.monitor_shades.is_empty() {
            self.render_monitor_shades(&proj);
        }

        // A lock screen is sensitive content: remote/IPC captures must see the
        // opaque lock UI, never the client scene underneath it.
        if self
            .system_ui
            .as_ref()
            .is_some_and(|overlay| overlay.locked)
        {
            self.render_system_ui(&proj);
        }

        // === Feature 12: Screenshot capture (after all rendering, before overlays) ===
        // Capture BEFORE rendering snap preview / annotations so the screenshot
        // doesn't include the selection overlay or annotation strokes.
        self.capture_screenshot_freeze();
        let has_pending_screenshot = self.screenshot_requests.has_pending();
        for request in self.screenshot_requests.take_all() {
            match request {
                crate::backend::compositor_common::screenshot::ScreenshotRequest::Full {
                    path,
                    permit,
                } => {
                    self.capture_screenshot(path, permit);
                }
                crate::backend::compositor_common::screenshot::ScreenshotRequest::Region {
                    path,
                    x,
                    y,
                    width,
                    height,
                    permit,
                } => {
                    self.capture_screenshot_region(path, x, y, width, height, permit);
                }
            }
        }

        // === Pass 5g: Snap preview ===
        // Skip on the frame that captured a screenshot (overlay was already cleared
        // logically; rendering it would leave a ghost on the next visible frame).
        // The frozen scene is deliberately below screenshot annotations and
        // the toolbar, but above the live window scene.
        self.render_screenshot_freeze(&proj);

        if !has_pending_screenshot {
            self.render_snap_preview(&proj);
            if !self.pair_divider.palette_open() {
                self.render_pair_divider(&proj);
            }
        }

        // === Pass 5e: Annotations overlay ===
        // Shapes first, then strokes over them: a redaction bar must not land
        // on top of the arrow that points at it. The toolbar comes last of
        // all, since it floats above everything it edits.
        if self.annotation_active {
            self.refresh_annotation_labels();
            let crop = self.screenshot_toolbar.as_ref().and_then(|bar| bar.crop);
            if let Some(crop) = crop {
                let clip = gl_scissor(crop.rect, self.screen_w, self.screen_h);
                let (x, y, w, h) = if use_scissor {
                    intersect_gl_scissors(clip, damage_scissor).unwrap_or_default()
                } else {
                    clip
                };
                unsafe {
                    self.gl.enable(glow::SCISSOR_TEST);
                    self.gl.scissor(x, y, w, h);
                }
            }
            self.render_annotation_shapes(&proj);
            if !self.annotation_strokes.is_empty() {
                self.render_annotations(&proj);
            }
            if crop.is_some() {
                unsafe {
                    if use_scissor {
                        let (x, y, w, h) = damage_scissor;
                        self.gl.scissor(x, y, w, h);
                    } else {
                        self.gl.disable(glow::SCISSOR_TEST);
                    }
                }
            }
        }
        if !has_pending_screenshot && self.screenshot_toolbar.is_some() {
            self.refresh_screenshot_toolbar();
            self.render_screenshot_toolbar(&proj);
        }

        // === Tag-switch transition overlay ===
        let transition_still_active = if let Some(progress) =
            self.transition_progress(std::time::Instant::now())
        {
            // Monitor-local geometry for the transition
            let mon_x = self.transition_mon_x;
            let mon_y = self.transition_mon_y;
            let mon_w = self.transition_mon_w;
            let mon_h = self.transition_mon_h;
            let exclude_top = self.transition_exclude_top.min(mon_h);
            let draw_y = (mon_y as u32 + exclude_top) as f32; // Y in screen coords
            let draw_h = (mon_h - exclude_top) as f32;
            let draw_x = mon_x as f32;
            let top_frac = if mon_h == 0 {
                0.0
            } else {
                exclude_top as f32 / mon_h as f32
            };
            // OpenGL scissor Y is flipped
            let scissor_gl_y = self.screen_h as i32 - (mon_y + mon_h as i32);

            if self.workspace_swipe.is_some() {
                self.render_workspace_swipe(progress, &proj);
            } else {
                match self.transition_mode {
                    TransitionMode::None => {}
                    TransitionMode::Slide => {
                        // --- Slide mode: old scene slides out + fades ---
                        // New scene is already in the back-buffer at final position.
                        // Old snapshot slides in transition_direction while fading out,
                        // giving the effect of current windows sliding away to reveal
                        // the target windows underneath.
                        if let Some((_, snap_tex)) = &self.transition_fbo {
                            let snap_tex = *snap_tex;

                            // Slide offset: old scene moves in the transition direction
                            let slide_offset = progress * self.transition_direction * mon_w as f32;

                            // Fade out smoothly over the full duration
                            let fade_opacity = (1.0 - progress).max(0.0);

                            unsafe {
                                if draw_h > 0.0 && fade_opacity > 0.0 {
                                    self.gl.enable(glow::SCISSOR_TEST);
                                    self.gl.scissor(
                                        mon_x,
                                        scissor_gl_y,
                                        mon_w as i32,
                                        (mon_h - exclude_top) as i32,
                                    );

                                    self.gl
                                        .blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);

                                    self.gl.use_program(Some(self.transition_program));
                                    self.gl.uniform_matrix_4_f32_slice(
                                        self.transition_uniforms.projection.as_ref(),
                                        false,
                                        &proj,
                                    );
                                    self.gl.uniform_1_i32(
                                        self.transition_uniforms.texture.as_ref(),
                                        0,
                                    );
                                    self.gl.active_texture(glow::TEXTURE0);

                                    let uv = [0.0f32, 0.0, 1.0, 1.0 - top_frac];

                                    self.gl.uniform_4_f32(
                                        self.transition_uniforms.rect.as_ref(),
                                        draw_x + slide_offset,
                                        draw_y,
                                        mon_w as f32,
                                        draw_h,
                                    );
                                    self.gl.uniform_1_f32(
                                        self.transition_uniforms.opacity.as_ref(),
                                        fade_opacity,
                                    );
                                    self.gl.uniform_4_f32(
                                        self.transition_uniforms.uv_rect.as_ref(),
                                        uv[0],
                                        uv[1],
                                        uv[2],
                                        uv[3],
                                    );
                                    self.gl.bind_texture(glow::TEXTURE_2D, Some(snap_tex));
                                    self.gl.bind_vertex_array(Some(self.quad_vao));
                                    self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

                                    self.gl.bind_vertex_array(None);
                                    self.gl.use_program(None);

                                    self.gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
                                    self.gl.disable(glow::SCISSOR_TEST);
                                }
                            }
                        }
                    }
                    TransitionMode::Cube => {
                        // --- Cube mode: 3D rotating cube transition ---
                        self.render_cube_transition(progress, &proj);
                    }
                    TransitionMode::Fade => {
                        // --- Fade mode: old scene fades out, new scene fades in ---
                        if let Some((_, snap_tex)) = &self.transition_fbo {
                            let snap_tex = *snap_tex;
                            let fade_opacity = (1.0 - progress).max(0.0);
                            unsafe {
                                if draw_h > 0.0 && fade_opacity > 0.0 {
                                    self.gl.enable(glow::SCISSOR_TEST);
                                    self.gl.scissor(
                                        mon_x,
                                        scissor_gl_y,
                                        mon_w as i32,
                                        (mon_h - exclude_top) as i32,
                                    );
                                    self.gl
                                        .blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
                                    self.gl.use_program(Some(self.transition_program));
                                    self.gl.uniform_matrix_4_f32_slice(
                                        self.transition_uniforms.projection.as_ref(),
                                        false,
                                        &proj,
                                    );
                                    self.gl.uniform_1_i32(
                                        self.transition_uniforms.texture.as_ref(),
                                        0,
                                    );
                                    self.gl.active_texture(glow::TEXTURE0);
                                    let uv = [0.0f32, 0.0, 1.0, 1.0 - top_frac];
                                    self.gl.uniform_4_f32(
                                        self.transition_uniforms.rect.as_ref(),
                                        draw_x,
                                        draw_y,
                                        mon_w as f32,
                                        draw_h,
                                    );
                                    self.gl.uniform_1_f32(
                                        self.transition_uniforms.opacity.as_ref(),
                                        fade_opacity,
                                    );
                                    self.gl.uniform_4_f32(
                                        self.transition_uniforms.uv_rect.as_ref(),
                                        uv[0],
                                        uv[1],
                                        uv[2],
                                        uv[3],
                                    );
                                    self.gl.bind_texture(glow::TEXTURE_2D, Some(snap_tex));
                                    self.gl.bind_vertex_array(Some(self.quad_vao));
                                    self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                                    self.gl.bind_vertex_array(None);
                                    self.gl.use_program(None);
                                    self.gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
                                    self.gl.disable(glow::SCISSOR_TEST);
                                }
                            }
                        }
                    }
                    TransitionMode::Flip => {
                        // --- Flip mode: card-flip around Y axis ---
                        self.render_flip_transition(progress, &proj);
                    }
                    TransitionMode::Zoom => {
                        // --- Zoom mode: old scene shrinks + fades, new scene grows in ---
                        if let Some((_, snap_tex)) = &self.transition_fbo {
                            let snap_tex = *snap_tex;
                            let fade_opacity = (1.0 - progress).max(0.0);
                            // Old scene shrinks toward center
                            let scale = 1.0 - progress * 0.5; // 1.0 → 0.5
                            let scaled_w = mon_w as f32 * scale;
                            let scaled_h = draw_h * scale;
                            let offset_x = draw_x + (mon_w as f32 - scaled_w) * 0.5;
                            let offset_y = draw_y + (draw_h - scaled_h) * 0.5;
                            unsafe {
                                if draw_h > 0.0 && fade_opacity > 0.0 {
                                    self.gl.enable(glow::SCISSOR_TEST);
                                    self.gl.scissor(
                                        mon_x,
                                        scissor_gl_y,
                                        mon_w as i32,
                                        (mon_h - exclude_top) as i32,
                                    );
                                    self.gl
                                        .blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
                                    self.gl.use_program(Some(self.transition_program));
                                    self.gl.uniform_matrix_4_f32_slice(
                                        self.transition_uniforms.projection.as_ref(),
                                        false,
                                        &proj,
                                    );
                                    self.gl.uniform_1_i32(
                                        self.transition_uniforms.texture.as_ref(),
                                        0,
                                    );
                                    self.gl.active_texture(glow::TEXTURE0);
                                    let uv = [0.0f32, 0.0, 1.0, 1.0 - top_frac];
                                    self.gl.uniform_4_f32(
                                        self.transition_uniforms.rect.as_ref(),
                                        offset_x,
                                        offset_y,
                                        scaled_w,
                                        scaled_h,
                                    );
                                    self.gl.uniform_1_f32(
                                        self.transition_uniforms.opacity.as_ref(),
                                        fade_opacity,
                                    );
                                    self.gl.uniform_4_f32(
                                        self.transition_uniforms.uv_rect.as_ref(),
                                        uv[0],
                                        uv[1],
                                        uv[2],
                                        uv[3],
                                    );
                                    self.gl.bind_texture(glow::TEXTURE_2D, Some(snap_tex));
                                    self.gl.bind_vertex_array(Some(self.quad_vao));
                                    self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                                    self.gl.bind_vertex_array(None);
                                    self.gl.use_program(None);
                                    self.gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
                                    self.gl.disable(glow::SCISSOR_TEST);
                                }
                            }
                        }
                    }
                    TransitionMode::Stack => {
                        // --- Stack mode: new scene slides over old with depth effect ---
                        if let Some((_, snap_tex)) = &self.transition_fbo {
                            let snap_tex = *snap_tex;
                            // Old scene stays in place but darkens and scales down slightly
                            let dim = 1.0 - progress * 0.3; // 1.0 → 0.7
                            let old_scale = 1.0 - progress * 0.05; // 1.0 → 0.95
                            let old_w = mon_w as f32 * old_scale;
                            let old_h = draw_h * old_scale;
                            let old_x = draw_x + (mon_w as f32 - old_w) * 0.5;
                            let old_y = draw_y + (draw_h - old_h) * 0.5;
                            unsafe {
                                if draw_h > 0.0 {
                                    self.gl.enable(glow::SCISSOR_TEST);
                                    self.gl.scissor(
                                        mon_x,
                                        scissor_gl_y,
                                        mon_w as i32,
                                        (mon_h - exclude_top) as i32,
                                    );

                                    // First: clear workspace area and redraw wallpaper behind
                                    self.gl.clear_color(0.0, 0.0, 0.0, 1.0);
                                    self.gl.clear(glow::COLOR_BUFFER_BIT);
                                    self.gl.viewport(
                                        0,
                                        0,
                                        self.screen_w as i32,
                                        self.screen_h as i32,
                                    );
                                    self.draw_wallpaper_in_region(
                                        &proj, mon_x, mon_y, mon_w, mon_h,
                                    );

                                    // Draw dimmed/scaled old scene
                                    self.gl
                                        .blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
                                    self.gl.use_program(Some(self.transition_program));
                                    self.gl.uniform_matrix_4_f32_slice(
                                        self.transition_uniforms.projection.as_ref(),
                                        false,
                                        &proj,
                                    );
                                    self.gl.uniform_1_i32(
                                        self.transition_uniforms.texture.as_ref(),
                                        0,
                                    );
                                    self.gl.active_texture(glow::TEXTURE0);
                                    let uv = [0.0f32, 0.0, 1.0, 1.0 - top_frac];
                                    self.gl.uniform_4_f32(
                                        self.transition_uniforms.rect.as_ref(),
                                        old_x,
                                        old_y,
                                        old_w,
                                        old_h,
                                    );
                                    self.gl.uniform_1_f32(
                                        self.transition_uniforms.opacity.as_ref(),
                                        dim,
                                    );
                                    self.gl.uniform_4_f32(
                                        self.transition_uniforms.uv_rect.as_ref(),
                                        uv[0],
                                        uv[1],
                                        uv[2],
                                        uv[3],
                                    );
                                    self.gl.bind_texture(glow::TEXTURE_2D, Some(snap_tex));
                                    self.gl.bind_vertex_array(Some(self.quad_vao));
                                    self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);

                                    // Draw new scene sliding in from the transition direction
                                    // New scene is already rendered in the back-buffer; we blit
                                    // from transition_new_fbo if available, otherwise approximate
                                    // by drawing the back-buffer content as a sliding overlay.
                                    // For Stack, capture new scene like cube does.
                                    if self.transition_new_fbo.is_none() {
                                        self.transition_new_fbo =
                                            Self::create_scene_fbo(&self.gl, mon_w, mon_h).ok();
                                    }
                                    if let Some((new_fbo, new_tex)) = &self.transition_new_fbo {
                                        let new_fbo = *new_fbo;
                                        let new_tex = *new_tex;
                                        self.capture_transition_scene(
                                            new_fbo, mon_x, mon_y, mon_w, mon_h,
                                        );

                                        // New scene slides in from the side
                                        let new_slide = (1.0 - progress)
                                            * self.transition_direction
                                            * mon_w as f32;
                                        self.gl.uniform_4_f32(
                                            self.transition_uniforms.rect.as_ref(),
                                            draw_x + new_slide,
                                            draw_y,
                                            mon_w as f32,
                                            draw_h,
                                        );
                                        self.gl.uniform_1_f32(
                                            self.transition_uniforms.opacity.as_ref(),
                                            1.0,
                                        );
                                        self.gl.uniform_4_f32(
                                            self.transition_uniforms.uv_rect.as_ref(),
                                            uv[0],
                                            uv[1],
                                            uv[2],
                                            uv[3],
                                        );
                                        self.gl.bind_texture(glow::TEXTURE_2D, Some(new_tex));
                                        self.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                                    }

                                    self.gl.bind_vertex_array(None);
                                    self.gl.use_program(None);
                                    self.gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
                                    self.gl.disable(glow::SCISSOR_TEST);
                                }
                            }
                        }
                    }
                    TransitionMode::Blinds => {
                        // --- Blinds mode: vertical strips flip to reveal new scene ---
                        self.render_blinds_transition(progress, &proj);
                    }
                    TransitionMode::CoverFlow => {
                        self.render_coverflow_transition(progress, &proj);
                    }
                    TransitionMode::Helix => {
                        self.render_helix_transition(progress, &proj);
                    }
                    TransitionMode::Portal => {
                        self.render_portal_transition(progress, &proj);
                    }
                    TransitionMode::Book => {
                        self.render_book_transition(progress, &proj);
                    }
                }
            }
            self.transition_animating()
        } else {
            // Transition finished — clean up
            if self.transition_start.is_some() {
                self.transition_start = None;
                self.workspace_swipe = None;
                // Release the monitor-sized snapshot FBOs/textures instead of
                // letting them sit idle in VRAM until the next transition (or
                // Drop) reclaims them.
                if let Some((fbo, tex)) = self.transition_fbo.take() {
                    unsafe {
                        self.gl.delete_framebuffer(fbo);
                        self.gl.delete_texture(tex);
                    }
                }
                if let Some((fbo, tex)) = self.transition_new_fbo.take() {
                    unsafe {
                        self.gl.delete_framebuffer(fbo);
                        self.gl.delete_texture(tex);
                    }
                }
                log::debug!("compositor: tag-switch transition completed");
                self.force_full_redraw();
            }
            false
        };

        // Toast cards sit above clients but under the modal system UI (its
        // scrim dims them; the lock screen hides them).
        self.render_toasts(&proj);
        self.render_osd(&proj);
        self.render_companion_node(&proj);
        self.render_eva_overlay(&proj);
        if !has_pending_screenshot && self.pair_divider.palette_open() {
            self.render_pair_divider(&proj);
        }

        // The shades again, this time over the late chrome. The toast stack
        // and the OSD hang off the *virtual* screen's bar, so on a
        // side-by-side desk they land on whichever output owns that corner —
        // and a notification card is exactly what the shade is there to keep
        // off a locked screen. The pass before the capture is the one a
        // screenshot reads; this one is what the user sees.
        if !self.monitor_shades.is_empty() {
            self.render_monitor_shades(&proj);
        }

        // System UI is always the final visual layer, above transitions and
        // clients — and above the shade: a monitor's unlock prompt belongs on
        // top of the shade it is asking to lift, and every other panel is
        // drawn on an output that is not locked.
        if self.system_ui.is_some() || self.system_ui_dismiss.is_some() {
            self.render_system_ui(&proj);
        }

        // Dim the late chrome too. Keep the repair in GL coordinates for both
        // brightness and the presented snapshot, then unclip local captures.
        let repair_scissor = use_scissor.then_some(damage_scissor);
        if self.needs_final_brightness()
            && let Some(region) =
                final_brightness_region(self.screen_w, self.screen_h, repair_scissor)
        {
            self.apply_final_brightness(&proj, region);
        }
        if use_scissor {
            unsafe {
                self.gl.disable(glow::SCISSOR_TEST);
            }
        }

        // Capture before swapping: the graphics back buffer's contents are no
        // longer defined after SwapBuffers, which caused intermittent black or
        // corrupted frames in both X11RB and XCB backends.
        if self.recording_active {
            self.capture_recording_frame();
        }

        // Recording crop controls are a local-only overlay. Rendering them
        // after the PBO capture keeps the handles out of the encoded video.
        if self.recording_region_overlay.is_some() {
            self.render_recording_region_overlay(&proj);
        }
        // The REC chip follows the same rule: on screen now, never in the
        // video or a screenshot (both read the frame before this point).
        // The MIC chip shares the slot: standalone audio recording owns no
        // capture pipeline, but its cue must not leak into a screen
        // recording's frames either.
        let rec_chip_h = self.render_recording_indicator(&proj);
        let mic_chip_h = self.render_mic_indicator(&proj, rec_chip_h);
        let hint_lift = crate::backend::compositor_common::capture_hint::capture_hint_bottom_lift(
            rec_chip_h, mic_chip_h,
        );
        self.render_capture_hint(&proj, hint_lift);

        self.frame_profiler.checkpoint("overlays");

        // Preserve the exact final composited image while the default back
        // buffer is still defined. A valid persistent texture follows partial
        // repair damage incrementally; first/invalid snapshots copy the full
        // output so they never depend on EGL/GLX buffer-age history.
        let presented_scene_copied = self.capture_presented_scene_candidate(repair_scissor);

        let sync_frames: Vec<_> = sync_snapshot
            .as_ref()
            .into_iter()
            .flat_map(|snapshot| {
                scene.iter().filter_map(|&(window, _, _, _, _)| {
                    let frame = snapshot.frames.get(&window)?;
                    let wt = self.windows.get(&window)?;
                    // Deferred/budget-skipped/failed imports retain dirty. Their
                    // old image is not evidence for the new client's frame.
                    (!wt.dirty
                        && wt
                            .bounding_shape
                            .as_ref()
                            .is_none_or(|region| !region.is_empty())
                        && !wt.fading_out
                        && wt.binding.is_some()
                        && !self
                            .genie_active
                            .iter()
                            .any(|animation| animation.x11_win == window))
                    .then_some(*frame)
                })
            })
            .collect();
        let sync_drawn = if sync_frames.is_empty() {
            0
        } else {
            frame_sync::monotonic_micros()
        };

        let swap_start = std::time::Instant::now();
        let render_work = swap_start.duration_since(bench_frame_start);
        // Swap the selected platform surface. EGL receives the original damage
        // rectangles converted to its bottom-left coordinate convention.
        let swap_damage = (!swap_damage_rects.is_empty()).then_some(swap_damage_rects.as_slice());
        // GLX OML also supplies exact swap identities for the companion
        // scene when Present/global pacing was selected. EGL and a failed
        // OML call retain the ordinary swap, which provides no native ticket.
        let oml_submission = if native_loss_purge
            || matches!(self.vsync_method, VsyncMethod::OmlSyncControl)
            || crate::backend::compositor_common::companion_scene::enabled()
        {
            self.oml.as_ref().and_then(|oml| oml.swap_buffers_msc(0))
        } else {
            None
        };
        let mut companion_swap_serial = None;
        let swap_result = if let Some(serial) = oml_submission {
            companion_swap_serial = Some(serial);
            Ok(())
        } else {
            self.graphics.swap_buffers(swap_damage)
        };
        let swap_returned = std::time::Instant::now();
        self.scratch_swap_damage = swap_damage_rects;
        if let Err(error) = swap_result {
            // The candidate overwrote the previous stable texture, but this
            // frame was not presented. Never expose it as an "old scene".
            self.presented_scene_status.invalidate();
            self.invalidate_native_loss_route();
            log::error!(
                "{}: {} swap failed: {error}",
                self.renderer_ctx("frame: swap buffers"),
                self.graphics.api_name()
            );
            self.buffer_age_damage_history.clear();
            self.context_current = false;
            self.needs_render = true;
            return false;
        }
        self.last_swapped_focus = focused;
        // Reuse the exact swap boundary. Zone bookkeeping must not inflate
        // the time reported inside GLX/EGL or enter a failed swap's history.
        self.frame_profiler.checkpoint_at("snapshot", swap_start);
        self.frame_profiler.checkpoint_at("swap", swap_returned);
        let frame_input_latency =
            self.frame_stats
                .swapped(swap_returned, render_work, self.frame_clock.period);
        if native_loss_purge {
            if let Some(guard) = &mut self.native_loss_guard {
                guard.submitted(oml_submission);
            }
        }
        if let Some(serial) = companion_swap_serial.filter(|serial| *serial > 0) {
            companion_frame_evidence.body_drawn = self.companion_drawn_this_frame;
            if self.companion_pending_presentation.is_none() {
                self.companion_pending_presentation = Some((serial, companion_frame_evidence));
            }
        }
        let sync_swapped = if sync_drawn == 0 {
            0
        } else {
            frame_sync::monotonic_micros()
        };
        if let Some(sync) = self.frame_sync.as_mut() {
            sync.swapped(sync_frames, sync_drawn, sync_swapped);
        }
        if presented_scene_copied {
            self.presented_scene_status
                .record_capture(self.screen_w, self.screen_h);
        } else {
            self.presented_scene_status.invalidate();
        }
        self.buffer_age_damage_history.record(frame_damage);
        self.waterlily.presented();
        if let Some(layer) = self.desktop_visual.as_mut() {
            layer.dirty = false;
        }

        // Genie completion owns native texture teardown/cache transfer. Do it
        // only after the exact terminal mesh sampled above has reached the
        // front buffer; an early return or failed swap keeps the owner intact
        // for a retry instead of deleting an animation before it is visible.
        if let Some(frame_sample_time) = genie_frame_sample_time {
            self.finish_genie_frame(frame_sample_time);
        }

        // Schedule re-render if fades or transition are still in progress
        if fades_active
            || transition_still_active
            || wobbly_active
            || particles_active
            || motion_trails_active
            || self.overview_animation_pending()
            || genie_active
            || ripples_active
            || focus_highlight_active
            || wallpaper_crossfade_active
            || expose_animating
            || snap_animating
            || peek_animating
        {
            self.needs_render = true;
        }

        // Recording deliberately does not re-arm the flag here. It paces itself:
        // `needs_render()` reports true when the next capture is due and
        // `compositor_frame_deadline()` tells the event loop how long to sleep
        // until then. Re-arming instead forced the frame gate above to draw on
        // every loop iteration, whether or not a capture would follow.

        // Animate zoom-to-fit scale
        if (self.zoom_to_fit_scale - self.zoom_to_fit_target).abs() > 0.001 {
            self.zoom_to_fit_scale += (self.zoom_to_fit_target - self.zoom_to_fit_scale) * 0.15;
            if (self.zoom_to_fit_scale - self.zoom_to_fit_target).abs() < 0.001 {
                self.zoom_to_fit_scale = self.zoom_to_fit_target;
            }
            self.needs_render = true;
        }

        // Phase 2: End frame profiling
        let frame_time_ms = self.frame_profiler.end_frame();
        self.last_draw_calls = self.frame_draw_calls.get();
        self.frame_stats.draw_calls = self.last_draw_calls;
        self.last_gl_state_changes_avoided = self.gl_state_tracker.redundant_changes_avoided();
        // Sampling is throttled internally and keeps IPC cpu_load useful with
        // the debug HUD off (same contract as wayland-udev).
        self.sys_stats.maybe_sample();

        // Benchmark: record frame data
        if self.benchmark.is_running() {
            let frame_us = bench_frame_start.elapsed().as_micros() as u64;
            self.benchmark.finish_frame(frame_us, |benchmark| {
                benchmark.record_window_count(self.windows.len());
                benchmark.record_boundary(
                    super::benchmark::FrameBoundary::X11SwapReturn,
                    swap_returned,
                );
                benchmark.record_swap_duration(swap_returned.duration_since(swap_start));
                // Feed only a new input sample from this frame, never HUD history.
                if let Some(latency) = frame_input_latency {
                    benchmark.record_input_latency(latency);
                }

                // Benchmark fresh frame totals, not the HUD's rolling averages.
                for (zone, duration_ms) in self.frame_profiler.frame_zone_times() {
                    benchmark.record_zone(zone, duration_ms);
                }

                // Feed GL stats.
                benchmark.record_gl_stats(
                    self.frame_stats.draw_calls,
                    0, // state changes tracked elsewhere
                    0, // texture binds tracked elsewhere
                );
            });

            // Feed blur cache stats
            self.benchmark.blur_cache_hits = self.frame_stats.blur_cache_hits;
            self.benchmark.blur_cache_misses = self.frame_stats.blur_cache_misses;
        }

        // Log profiler stats every 300 frames (~5s at 60fps)
        if self.frame_stats.frame_count % 300 == 0 && self.frame_profiler.is_enabled() {
            let stats = self.frame_profiler.all_zone_stats();
            if !stats.is_empty() {
                log::info!("[profiler] Frame time: {:.2}ms", frame_time_ms);
                for (zone, zs) in stats {
                    log::info!(
                        "[profiler]   {}: avg={:.2}ms min={:.2}ms max={:.2}ms",
                        zone,
                        zs.avg_ms,
                        zs.min_ms,
                        zs.max_ms
                    );
                }
            }
        }

        // Return the per-frame scratch buffers to their fields for reuse.
        self.scratch_blur_dirty = blur_dirty_wins;
        self.scratch_blur_damage = blur_damage_below;
        self.scratch_tfp_order = tfp_order;

        true
    }

    // =====================================================================
    // New feature methods
    // =====================================================================
}

#[cfg(test)]
mod tests {
    use super::{
        DirtyRect, PresentedSceneCopyPlan, PresentedSceneStatus, TransitionCapturePlan,
        blur_sampling_margin, direct_presentation_owner_changed, dirty_below_affects_backdrop,
        dirty_below_requires_full_blur_redraw, edge_effects_require_composition,
        intersect_gl_scissors, is_opaque_occluder, minimized_dock_requires_composition,
        off_scene_damage_is_visible, presented_scene_copy_plan, rect_covers_output,
        resolve_and_draw_each, rotate_ordinary_tfp_order, screenshot_freeze_change_needed,
        screenshot_freeze_requires_composition, tfp_budget_skip_needs_followup_frame,
        tfp_refresh_is_latency_critical, toast_input_shape,
        transformed_overlays_require_full_redraw, transition_capture_plan, wallpaper_blend_plan,
        window_prefers_direct_presentation,
    };

    fn toast_card(id: u64, card: [f32; 4]) -> crate::backend::compositor_common::toast::ToastRects {
        crate::backend::compositor_common::toast::ToastRects {
            id,
            card,
            buttons: Vec::new(),
        }
    }

    /// Every point the shaped region hands to the overlay must be a point the
    /// click hit-test claims, or the WM swallows a press and reports a miss.
    fn shape_is_claimed_by_the_hit_test(card: [f32; 4], shaped: (i16, i16, u16, u16)) -> bool {
        use crate::backend::compositor_common::toast::hit_test;
        let rects = toast_card(1, card);
        let (x, y, w, h) = shaped;
        [
            (f32::from(x), f32::from(y)),
            (f32::from(x) + f32::from(w), f32::from(y)),
            (f32::from(x), f32::from(y) + f32::from(h)),
            (f32::from(x) + f32::from(w), f32::from(y) + f32::from(h)),
        ]
        .into_iter()
        .all(|(px, py)| hit_test(&rects, px, py).is_some())
    }

    #[test]
    fn the_overlay_input_shape_is_the_cards_and_only_the_cards() {
        // Nothing on screen: the overlay is handed back whole, which is what
        // keeps every other pixel click-through.
        assert!(toast_input_shape(&[]).is_empty());

        // A whole-pixel card is shaped in exactly.
        let card = [100.0, 20.0, 300.0, 120.0];
        let shape = toast_input_shape(&[toast_card(1, card)]);
        assert_eq!(shape, vec![(100, 20, 300, 120)]);
        assert!(shape_is_claimed_by_the_hit_test(card, shape[0]));

        // One rectangle per card, in the drawn order, and the chips inside a
        // card add none of their own: they already sit in the card body.
        let two = toast_input_shape(&[
            toast_card(1, card),
            crate::backend::compositor_common::toast::ToastRects {
                id: 2,
                card: [100.0, 160.0, 300.0, 120.0],
                buttons: vec![[130.0, 240.0, 80.0, 24.0]],
            },
        ]);
        assert_eq!(two, vec![(100, 20, 300, 120), (100, 160, 300, 120)]);
    }

    #[test]
    fn a_half_pixel_card_is_shaped_inwards_so_the_overlay_never_steals_a_miss() {
        // An odd-width output centres the dock on a half pixel. Rounding
        // outwards would put a sliver of the shape outside the rectangle
        // `hit_test` matches: the overlay would take that press and the WM
        // would answer `Miss`, dropping the click into background handling.
        let card = [492.5, 30.5, 380.0, 96.0];
        let shape = toast_input_shape(&[toast_card(1, card)]);
        assert_eq!(shape, vec![(493, 31, 379, 95)]);
        assert!(shape_is_claimed_by_the_hit_test(card, shape[0]));
    }

    #[test]
    fn shapeless_cards_contribute_no_rectangle() {
        // A card mid-open animation is a zero-width rectangle, and the
        // envelope's `f32` arithmetic can hand over a non-finite one; neither
        // is a region the server can be asked for.
        for degenerate in [
            [100.0, 20.0, 0.0, 120.0],
            [100.0, 20.0, 300.0, 0.0],
            [100.0, 20.0, -300.0, 120.0],
            [f32::NAN, 20.0, 300.0, 120.0],
            [100.0, f32::INFINITY, 300.0, 120.0],
            [100.0, 20.0, f32::NAN, 120.0],
            // Sub-pixel: `ceil` and `floor` meet, so there is no interior.
            [100.25, 20.0, 0.5, 120.0],
        ] {
            assert!(
                toast_input_shape(&[toast_card(1, degenerate)]).is_empty(),
                "{degenerate:?} must not become a region"
            );
        }

        // Off the left of an INT16 coordinate space: the visible remainder is
        // still shaped in, and its origin stays inside the band a server
        // rectangle can carry.
        let clamped = toast_input_shape(&[toast_card(1, [-1.0e9, 20.0, 2.0e9, 120.0])]);
        assert_eq!(clamped, vec![(i16::MIN, 20, u16::MAX, 120)]);
    }

    #[test]
    fn status_bar_texture_refresh_is_latency_critical() {
        assert!(tfp_refresh_is_latency_critical(
            7,
            Some(3),
            "tao_softbuffer_bar",
            "tao_softbuffer_bar",
        ));
        assert!(tfp_refresh_is_latency_critical(
            7,
            Some(3),
            "prefix-tao_softbuffer_bar",
            "tao_softbuffer_bar",
        ));
        assert!(tfp_refresh_is_latency_critical(
            3,
            Some(3),
            "terminal",
            "tao_softbuffer_bar",
        ));
        assert!(!tfp_refresh_is_latency_critical(
            7,
            Some(3),
            "terminal",
            "tao_softbuffer_bar",
        ));
        assert!(!tfp_refresh_is_latency_critical(7, Some(3), "terminal", "",));
    }

    #[test]
    fn dock_sources_are_drawn_before_a_later_resolution_can_evict_them() {
        #[derive(Default)]
        struct GpuLruModel {
            resident: std::collections::HashSet<u8>,
            trace: Vec<(&'static str, u8)>,
        }

        let mut model = GpuLruModel::default();
        resolve_and_draw_each(
            &mut model,
            [1_u8, 2],
            |model, item| {
                model.trace.push(("resolve", item));
                let texture = item * 10;
                if item == 2 {
                    // The second lazy upload needs room and evicts the first
                    // item's raw texture. Interleaving must already have drawn
                    // the first handle before this mutation can occur.
                    model.resident.remove(&10);
                }
                model.resident.insert(texture);
                Some(texture)
            },
            |model, texture| {
                assert!(
                    model.resident.contains(&texture),
                    "a later resolve evicted a bare texture before its draw"
                );
                model.trace.push(("draw", texture / 10));
            },
        );

        assert_eq!(
            model.trace,
            [("resolve", 1), ("draw", 1), ("resolve", 2), ("draw", 2),]
        );
    }

    #[test]
    fn hidden_bar_geometry_does_not_keep_x11_cache_composited() {
        assert!(minimized_dock_requires_composition(true, false, false));
        assert!(minimized_dock_requires_composition(false, true, false));
        assert!(!minimized_dock_requires_composition(false, false, false));
    }

    #[test]
    fn pending_iconic_recapture_blocks_fullscreen_early_return() {
        assert!(
            minimized_dock_requires_composition(false, false, true),
            "a due retained recapture must reach the make-current barrier even without Dock drawing"
        );
    }

    #[test]
    fn screenshot_freeze_blocks_fullscreen_bypass_before_and_after_capture() {
        assert!(screenshot_freeze_requires_composition(true, false));
        assert!(screenshot_freeze_requires_composition(false, true));
        assert!(!screenshot_freeze_requires_composition(false, false));
    }

    #[test]
    fn repeated_screenshot_freeze_requests_do_not_recapture_the_scene() {
        assert!(screenshot_freeze_change_needed(true, false, false));
        assert!(!screenshot_freeze_change_needed(true, true, false));
        assert!(!screenshot_freeze_change_needed(true, false, true));
        assert!(screenshot_freeze_change_needed(false, true, false));
        assert!(screenshot_freeze_change_needed(false, false, true));
        assert!(!screenshot_freeze_change_needed(false, false, false));
    }

    #[test]
    fn presented_scene_only_becomes_usable_after_a_successful_capture() {
        let mut status = PresentedSceneStatus::default();
        assert!(!status.is_usable(3840, 2160));

        status.record_allocation(3840, 2160);
        assert!(!status.is_usable(3840, 2160));

        status.record_capture(3840, 2160);
        assert!(status.is_usable(3840, 2160));
        assert!(!status.is_usable(1920, 1080));

        // A failed swap invalidates the overwritten candidate without losing
        // its allocation dimensions, so the next frame can reuse the FBO.
        status.invalidate();
        assert!(!status.is_usable(3840, 2160));
        assert!(status.has_dimensions(3840, 2160));

        status.record_allocation_failure(3840, 2160);
        assert!(status.allocation_failed_for(3840, 2160));
        assert!(!status.allocation_failed_for(1920, 1080));

        status.reset();
        assert_eq!(status, PresentedSceneStatus::default());
    }

    #[test]
    fn presented_scene_copy_is_disabled_with_no_transition_effect() {
        assert_eq!(
            presented_scene_copy_plan(false, true, Some((10, 20, 30, 40)), 3840, 2160),
            PresentedSceneCopyPlan::Disabled
        );
    }

    #[test]
    fn final_brightness_uses_only_the_repaired_gl_pixels() {
        use super::final_brightness_region;
        let region = |repair| final_brightness_region(1280, 800, repair);
        assert_eq!(region(None), Some((0, 0, 1280, 800)));
        // The bottom-left origin was applied when the repair scissor was built.
        let partial = Some((240, 37, 800, 560));
        assert_eq!(region(partial), partial);
        assert_eq!(region(Some((-3, 780, 10, 90))), Some((0, 780, 7, 20)));
        assert_eq!(region(Some((1280, 0, 10, 20))), None);
        assert_eq!(region(Some((7, 9, 0, 20))), None);
        assert_eq!(final_brightness_region(0, 800, None), None);
    }

    #[test]
    fn presented_scene_copy_is_full_first_then_incremental() {
        assert_eq!(
            presented_scene_copy_plan(true, false, Some((10, 20, 30, 40)), 3840, 2160),
            PresentedSceneCopyPlan::Full
        );
        assert_eq!(
            presented_scene_copy_plan(true, true, Some((10, 20, 30, 40)), 3840, 2160),
            PresentedSceneCopyPlan::Region((10, 20, 30, 40))
        );
        assert_eq!(
            presented_scene_copy_plan(true, true, None, 3840, 2160),
            PresentedSceneCopyPlan::Full
        );
    }

    #[test]
    fn transition_capture_crops_workspace_from_stable_full_output() {
        assert_eq!(
            transition_capture_plan(3840, 1080, 1920, 0, 1920, 1080, 30),
            Some(TransitionCapturePlan {
                src: (1920, 0, 3840, 1050),
                dst: (0, 0, 1920, 1050),
            })
        );

        // A monitor rectangle partly outside the root is clipped, preserving
        // its offset in the monitor-sized destination instead of stretching.
        assert_eq!(
            transition_capture_plan(1920, 1080, -100, 0, 1920, 1080, 0),
            Some(TransitionCapturePlan {
                src: (0, 0, 1820, 1080),
                dst: (100, 0, 1920, 1080),
            })
        );
    }

    #[test]
    fn fullscreen_occlusion_requires_an_opaque_untransformed_draw() {
        assert!(is_opaque_occluder(false, 1.0, 0.0, false, 1.0, 1.0, false,));

        assert!(!is_opaque_occluder(true, 1.0, 0.0, false, 1.0, 1.0, false,));
        assert!(!is_opaque_occluder(
            false, 0.99, 0.0, false, 1.0, 1.0, false,
        ));
        assert!(!is_opaque_occluder(
            false,
            f32::NAN,
            0.0,
            false,
            1.0,
            1.0,
            false,
        ));
        assert!(!is_opaque_occluder(false, 1.0, 8.0, false, 1.0, 1.0, false,));
        assert!(!is_opaque_occluder(false, 1.0, 0.0, true, 1.0, 1.0, false,));
        assert!(!is_opaque_occluder(
            false, 1.0, 0.0, false, 0.98, 1.0, false,
        ));
        assert!(!is_opaque_occluder(
            false, 1.0, 0.0, false, 1.0, 0.98, false,
        ));
        assert!(!is_opaque_occluder(false, 1.0, 0.0, false, 1.0, 1.0, true,));
    }

    #[test]
    fn fullscreen_coverage_uses_wide_coordinate_arithmetic() {
        assert!(rect_covers_output(0, 0, 1920, 1080, 1920, 1080));
        assert!(!rect_covers_output(0, 0, 1919, 1080, 1920, 1080));
        assert!(rect_covers_output(
            -1,
            -1,
            u32::MAX,
            u32::MAX,
            u32::MAX - 1,
            u32::MAX - 1,
        ));
    }

    #[test]
    fn ewmh_bypass_policy_extends_and_can_inhibit_fullscreen_unredirect() {
        assert!(window_prefers_direct_presentation(true, 0));
        assert!(!window_prefers_direct_presentation(false, 0));
        assert!(window_prefers_direct_presentation(false, 1));
        assert!(!window_prefers_direct_presentation(true, 2));
        // Reserved values are neutral.
        assert!(window_prefers_direct_presentation(true, 9));
        assert!(!window_prefers_direct_presentation(false, 9));
    }

    #[test]
    fn focus_change_restores_the_previous_direct_presentation_owner_first() {
        assert!(!direct_presentation_owner_changed(7, Some(7)));
        assert!(direct_presentation_owner_changed(7, Some(8)));
        assert!(direct_presentation_owner_changed(7, None));
    }

    #[test]
    fn default_edge_effects_do_not_make_fullscreen_unredirect_unreachable() {
        assert!(edge_effects_require_composition(
            false, false, true, true, 2.0, 12.0,
        ));
        assert!(!edge_effects_require_composition(
            true, true, true, true, 2.0, 12.0,
        ));
        assert!(!edge_effects_require_composition(
            true, false, true, true, 2.0, 12.0,
        ));
    }

    #[test]
    fn transformed_overlays_turn_damage_frames_into_full_redraws() {
        assert!(!transformed_overlays_require_full_redraw(
            false, false, false, false,
        ));
        assert!(transformed_overlays_require_full_redraw(
            true, false, false, false,
        ));
        assert!(transformed_overlays_require_full_redraw(
            false, true, false, false,
        ));
        assert!(transformed_overlays_require_full_redraw(
            false, false, true, true,
        ));
        assert!(transformed_overlays_require_full_redraw(
            false, false, false, true,
        ));
    }

    /// The whitespace-free body of `render_frame`, so a needle cannot match a
    /// mention elsewhere in the file (these tests included).
    fn compact_render_frame() -> String {
        let source = include_str!("render.rs");
        let start = source
            .find("pub(crate) fn render_frame(")
            .expect("render_frame");
        let len = source[start..]
            .find("\n    }\n")
            .expect("render_frame closes");
        source[start..start + len]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect()
    }

    #[test]
    fn damage_outside_the_scene_wakes_only_frames_that_can_show_it() {
        // A hidden-tag client parked offscreen with nothing sampling it: its
        // damage has no dirty rect, so letting it through would repaint and
        // swap the whole output for pixels nobody sees.
        assert!(!off_scene_damage_is_visible(false, false, false));
        // The passes that draw windows from outside the scene still see it.
        assert!(off_scene_damage_is_visible(true, false, false));
        assert!(off_scene_damage_is_visible(false, true, false));
        assert!(off_scene_damage_is_visible(false, false, true));

        let frame = compact_render_frame();
        assert!(
            frame.contains("has_dirty|=damage_wakeup&&off_scene_damage_is_visible("),
            "the unchanged-frame gate must ask whether off-scene damage is visible"
        );
        assert!(
            !frame.contains(&format!("has_dirty|={};", "damage_wakeup")),
            "an unconditional damage wakeup turns hidden-tag damage into full redraws"
        );
    }

    #[test]
    fn ordinary_tfp_clients_receive_service_under_a_one_client_frame_budget() {
        let mut last_served = None;
        let mut served = std::collections::HashSet::new();
        for _ in 0..3 {
            let mut order = [10, 11, 20, 21, 22];
            rotate_ordinary_tfp_order(&mut order[2..], last_served);
            assert_eq!(&order[..2], &[10, 11], "focused/bar priority is unchanged");
            // Even if the first ordinary import exhausts every frame's budget,
            // all ordinary clients must still receive actual refresh service.
            served.insert(order[2]);
            last_served = Some(order[2]);
        }
        assert_eq!(served, [20, 21, 22].into_iter().collect());
        let mut remaining = [20, 22];
        rotate_ordinary_tfp_order(&mut remaining, Some(21));
        assert_eq!(
            remaining,
            [20, 22],
            "a removed last client cannot block service"
        );
        rotate_ordinary_tfp_order(&mut [], last_served);
    }

    #[test]
    fn a_dirty_window_skipped_by_the_tfp_budget_rearms_a_frame() {
        assert!(tfp_budget_skip_needs_followup_frame(true, true, false));
        // Clean, or nothing to refresh: skipping it loses nothing.
        assert!(!tfp_budget_skip_needs_followup_frame(false, true, false));
        assert!(!tfp_budget_skip_needs_followup_frame(true, false, false));
        // Audio-synced windows skip on purpose; re-arming would spin.
        assert!(!tfp_budget_skip_needs_followup_frame(true, true, true));

        let frame = compact_render_frame();
        let skip = frame
            .find("iftfp_budget_exhausted&&!latency_critical{")
            .expect("the budget skip");
        let skip_end = skip
            + frame[skip..]
                .find("continue;")
                .expect("the budget skip continues");
        let skip_body = &frame[skip..skip_end];
        assert!(
            skip_body.contains("tfp_budget_deferred|=")
                && skip_body.contains("tfp_budget_skip_needs_followup_frame("),
            "a skipped window must record whether it was left stale"
        );
        let rearm = frame
            .find("iftfp_budget_deferred{self.damage_render_pending=true;}")
            .expect("a stale skipped window must re-arm the next frame");
        assert!(rearm > skip_end, "re-arm after the refresh loop");
    }

    #[test]
    fn failed_native_refresh_preserves_dirty_content_and_uses_a_retry_deadline() {
        let frame = compact_render_frame();
        let flush = frame
            .find("self.conn.flush_x11().and_then(|_|self.graphics.sync_x11())")
            .expect("flush protocol damage subtraction before the native graphics fence");
        let refresh = frame
            .find("ifletErr(error)=self.graphics.refresh_pixmap_binding(")
            .expect("refresh the selected native image");
        assert!(flush < refresh);
        let failure = &frame[refresh..frame[refresh..].find("wt.dirty=false;").unwrap() + refresh];
        assert!(failure.contains("wt.pixmap_refresh.refresh_failed();"));
        assert!(
            failure.contains("continue;"),
            "an unsuccessful import must never clear dirty"
        );
        assert!(
            frame
                .contains("if!native_textures_ready{wt.pixmap_refresh.refresh_failed();continue;}")
        );
        let backoff = frame.find("ifwt.pixmap_refresh.next_refresh_in(pixmap_refresh_now,false).is_some_and(|delay|!delay.is_zero())")
            .expect("intervening scene frames must respect the native import backoff");
        assert!(backoff < refresh);
    }

    #[test]
    fn terminal_slide_scissor_clips_output_in_gl_coordinates() {
        use crate::core::types::Rect;
        assert_eq!(
            super::gl_scissor(Rect::new(0, 400, 1280, 400), 1280, 800),
            (0, 0, 1280, 400)
        );
        assert_eq!(
            super::gl_scissor(Rect::new(-40, -20, 100, 200), 1280, 800),
            (0, 620, 60, 180)
        );
        assert_eq!(
            super::gl_scissor(Rect::new(0, 900, 1280, 400), 1280, 800),
            (0, 0, 1280, 0)
        );
    }

    #[test]
    fn intersects_monitor_and_damage_scissors() {
        assert_eq!(
            intersect_gl_scissors((0, 0, 1920, 1080), (1800, 900, 300, 300)),
            Some((1800, 900, 120, 180))
        );
        assert_eq!(
            intersect_gl_scissors((1920, 0, 1920, 1080), (100, 100, 50, 50)),
            None
        );
        assert_eq!(
            intersect_gl_scissors((0, 0, 1920, 1080), (100, 100, 50, 50)),
            Some((100, 100, 50, 50))
        );
    }

    #[test]
    fn monitor_override_is_not_covered_by_global_crossfade() {
        let plan = wallpaper_blend_plan(true, true, true, Some(0.4));
        assert_eq!(plan.old_global_opacity, None);
        assert_eq!(plan.current_opacity, Some(1.0));
    }

    #[test]
    fn global_fallback_adds_weighted_old_and_new_including_fit_margins() {
        let plan = wallpaper_blend_plan(false, true, true, Some(0.4));
        assert_eq!(plan.old_global_opacity, Some(0.6));
        assert_eq!(plan.current_opacity, Some(0.4));

        // This is also the plan for the global-only path when no monitor
        // wallpaper entries have been installed yet.
        let global_only = wallpaper_blend_plan(false, true, true, Some(0.0));
        assert_eq!(global_only.old_global_opacity, Some(1.0));
        assert_eq!(global_only.current_opacity, Some(0.0));
    }

    #[test]
    fn stable_global_wallpaper_is_drawn_once_at_full_opacity() {
        let plan = wallpaper_blend_plan(false, true, false, None);
        assert_eq!(plan.old_global_opacity, None);
        assert_eq!(plan.current_opacity, Some(1.0));
    }

    #[test]
    fn distant_client_damage_does_not_invalidate_backdrop() {
        let backdrop = DirtyRect::new(1400, 100, 900, 600);
        let dirty_below = [DirtyRect::new(100, 100, 900, 600)];
        assert!(!dirty_below_affects_backdrop(&dirty_below, backdrop, 3));
    }

    #[test]
    fn damage_inside_blur_sampling_margin_invalidates_backdrop() {
        let margin = blur_sampling_margin(3);
        let backdrop = DirtyRect::new(1000, 100, 500, 500);
        let dirty_below = [DirtyRect::new(1000 - margin, 200, margin as u32, 100)];
        assert!(dirty_below_affects_backdrop(&dirty_below, backdrop, 3));

        let outside = [DirtyRect::new(900 - margin, 200, 100, 100)];
        assert!(!dirty_below_affects_backdrop(&outside, backdrop, 3));
    }

    #[test]
    fn current_client_damage_does_not_redraw_distant_blur_client() {
        let scene = [(10, 100, 100, 900, 600), (20, 1400, 100, 900, 600)];
        assert!(!dirty_below_requires_full_blur_redraw(
            &scene,
            &[10],
            3,
            |win| win == 20,
        ));
    }

    #[test]
    fn intersecting_lower_client_damage_forces_full_blur_redraw() {
        let scene = [(10, 100, 100, 900, 600), (20, 1000, 100, 900, 600)];
        assert!(dirty_below_requires_full_blur_redraw(
            &scene,
            &[10],
            3,
            |win| win == 20,
        ));
    }

    #[test]
    fn damage_above_blur_client_does_not_change_its_backdrop() {
        let scene = [(20, 1000, 100, 900, 600), (10, 100, 100, 900, 600)];
        assert!(!dirty_below_requires_full_blur_redraw(
            &scene,
            &[10],
            3,
            |win| win == 20,
        ));
    }

    /// The body of the first item whose header matches `needle`, by brace
    /// walk, so a needle can never match a mention in another function.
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

    #[test]
    fn the_sender_line_is_baked_into_the_title_texture() {
        // The attribution rides the title texture: one upload holds the dim
        // sender band over the bright title band, so the draw pass and the
        // card layout read everything from the texture's dimensions and need
        // no sender case — and a card without a sender keeps the exact
        // pixels, and geometry, it has always had.
        const RENDER_SRC: &str = include_str!("render.rs");
        let raster = body_of(RENDER_SRC, &format!("fn update_toast_{}(", "textures"));
        assert!(
            raster.contains(&format!("toast.{}", "app")),
            "the raster pass must read the sender"
        );
        assert!(
            raster.contains(&format!("{}(", "rasterize_toast_title_with_sender")),
            "a known sender takes the merged-texture path"
        );
        let draw = body_of(RENDER_SRC, &format!("fn render_{}(", "toasts"));
        assert!(
            !draw.contains(&format!("notification.{}", "app")),
            "the draw pass must not grow a sender case: it reads the merged texture"
        );
    }

    /// The MIC chip mirrors the REC chip's discipline: it draws in the same
    /// ordinary post-capture slot, reads its geometry and label from the shared
    /// `recording_indicator` module, and frees the label texture the frame
    /// the state clears. Needles are assembled at runtime so this cannot
    /// match its own source.
    #[test]
    fn the_mic_chip_shares_the_rec_chips_post_capture_slot() {
        const RENDER_SRC: &str = include_str!("render.rs");
        let at = |needle: &str| {
            RENDER_SRC
                .find(needle)
                .unwrap_or_else(|| panic!("render.rs must contain `{needle}`"))
        };
        let capture = at(&format!("self.{}();", "capture_recording_frame"));
        let rec = at(&format!(
            "let rec_chip_h = self.{}(&proj);",
            "render_recording_indicator"
        ));
        let mic = at(&format!(
            "let mic_chip_h = self.{}(&proj, rec_chip_h);",
            "render_mic_indicator"
        ));
        assert!(
            capture < rec && rec < mic,
            "the MIC chip must draw after the frame capture, in the REC chip's slot"
        );

        let draw = body_of(RENDER_SRC, &format!("fn render_{}(", "mic_indicator"));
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

    /// The compositor-side setter exists for the trait forwarder to call,
    /// stores the pushed state, and requests exactly one frame per flip —
    /// the static label needs no pump.
    #[test]
    fn the_mic_indicator_setter_forces_one_repaint_per_flip() {
        const FEATURES_SRC: &str = include_str!("features.rs");
        let setter = body_of(
            FEATURES_SRC,
            &format!(
                "pub(crate) fn {}(&mut self, active: bool)",
                "set_mic_indicator"
            ),
        );
        assert!(
            setter.contains(&format!("self.{} = active;", "mic_indicator_active")),
            "the setter must store the pushed state"
        );
        assert!(
            setter.contains(&format!("self.{}();", "force_full_redraw")),
            "the flag flip must request the frame that shows or clears the chip"
        );
        assert!(
            setter.contains("== active"),
            "a redundant push must not cost a full repaint"
        );
    }

    /// The MIC chip's GPU state is declared next to the REC chip's, starts
    /// empty, and is drained where the REC chip's is.
    #[test]
    fn the_mic_indicator_texture_follows_the_rec_texture_lifecycle() {
        const MOD_SRC: &str = include_str!("mod.rs");
        let field = format!(
            "{}: Option<(String, glow::Texture, u32, u32)>",
            "mic_indicator_texture"
        );
        assert!(
            MOD_SRC.contains(&field),
            "the MIC label texture must be declared with the REC chip's shape"
        );
        assert!(
            MOD_SRC.contains(&format!("{}: bool,", "mic_indicator_active")),
            "the pushed mic state must be a compositor field"
        );
        let drop = body_of(MOD_SRC, &format!("fn {}(&mut self)", "drop"));
        assert!(
            drop.contains(&format!("self.{}.take()", "mic_indicator_texture")),
            "drop must free the MIC label texture with the REC chip's"
        );

        const INIT_SRC: &str = include_str!("init.rs");
        assert!(
            INIT_SRC.contains(&format!("{}: false,", "mic_indicator_active")),
            "the mic indicator starts inactive"
        );
        assert!(
            INIT_SRC.contains(&format!("{}: None,", "mic_indicator_texture")),
            "the mic label texture starts empty"
        );
    }
}

#[cfg(test)]
mod glass_backdrop_contract_tests {
    #[test]
    fn panel_uniforms_follow_the_desktop_color_order() {
        use super::filter_panel_color;

        let rgba = [1.0, 0.0, 0.0, 0.75];
        assert_eq!(filter_panel_color(rgba, false, false, 0), rgba);
        assert_eq!(
            filter_panel_color(rgba, true, false, 0),
            [0.0, 1.0, 1.0, 0.75]
        );
        for (invert, expected) in [(false, 0.2126), (true, 0.7874)] {
            let [r, g, b, a] = filter_panel_color(rgba, invert, true, 0);
            assert!((r - expected).abs() < 1e-6);
            assert_eq!([g, b, a], [r, r, 0.75]);
        }
    }

    #[test]
    fn panel_colorblind_projection_preserves_neutrals_and_alpha() {
        use super::filter_panel_color;

        let c = [212. / 255., 42. / 255., 18. / 255., 0.75];
        for (mode, expected) in [(1, [212, 65, 102]), (2, [212, 112, 117]), (3, [212, 43, 0])] {
            for gray in 0..=255 {
                let value = gray as f32 / 255.;
                let rgba = [value, value, value, 0.25];
                assert_eq!(filter_panel_color(rgba, false, false, mode), rgba);
            }
            let [r, g, b, a] = filter_panel_color(c, false, false, mode);
            assert_eq!(a, c[3]);
            assert_eq!([r, g, b].map(|v| (255. * v).round() as u8), expected);
            let gray = 1.0 - (r * 0.2126 + g * 0.7152 + b * 0.0722);
            let [r, g, b, a] = filter_panel_color(c, true, true, mode);
            assert!((r - gray).abs() < 1e-6);
            assert_eq!([g, b, a], [r, r, c[3]]);
        }
    }

    #[test]
    fn late_panel_filters_match_premultiplied_blending_and_reset_for_clients() {
        use super::super::shaders::*;

        for shader in [
            FRAGMENT_SHADER,
            SHADOW_FRAGMENT_SHADER,
            BORDER_FRAGMENT_SHADER,
            GRADIENT_BORDER_FRAGMENT_SHADER,
            HUD_FRAGMENT_SHADER,
        ] {
            assert!(!shader.contains("u_panel_filters"));
        }
        for shader in [
            FILTERED_PREVIEW_FRAGMENT_SHADER,
            FILTERED_HUD_TEXT_FRAGMENT_SHADER,
            GLASS_FRAGMENT_SHADER,
            HUD_TEXT_FRAGMENT_SHADER,
        ] {
            assert!(shader.contains("frag_color = panel_color("));
            assert!(shader.contains("vec3(c.a) - c.rgb"));
            assert!(shader.contains("dot(c.rgb, vec3(0.2126, 0.7152, 0.0722))"));
        }
        for shader in [HUD_TEXT_FRAGMENT_SHADER, GLASS_FRAGMENT_SHADER] {
            assert!(!shader.contains("u_panel_projection"));
        }
        for shader in [
            FILTERED_PREVIEW_FRAGMENT_SHADER,
            FILTERED_HUD_TEXT_FRAGMENT_SHADER,
        ] {
            assert!(shader.contains("c.gb = clamp(c.gb + d * u_panel_projection.yz"));
        }
        // Invert the sampled background back to its original space before
        // tinting the glass. The fragment applies the output filter once.
        let glass = GLASS_FRAGMENT_SHADER;
        assert!(
            glass.find("backdrop = vec3(1.0) - backdrop;").unwrap()
                < glass.find("mix(backdrop, u_tint.rgb").unwrap()
        );
        let body = compact_item(include_str!("render.rs"), "fn render_system_ui(");
        for draw in ["render_active_system_ui(", "render_system_ui_dismiss("] {
            let draw = body.find(draw).unwrap();
            assert!(body.find("set_panel_filters(true)").unwrap() < draw);
            assert!(draw < body.find("set_panel_filters(false)").unwrap());
        }
    }

    /// The compact source of one `fn` item, without whitespace, so a needle
    /// cannot match a mention in another function.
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

    /// The backdrop is dropped from the same signals the per-window blur
    /// caches use, transition carve-out included — never unconditionally at
    /// the top of the frame.
    #[test]
    fn the_frame_invalidates_the_backdrop_conditionally() {
        let source = include_str!("render.rs");
        let body = compact_item(source, "pub(crate) fn render_frame(");
        assert!(body.contains("ifglass_backdrop_stale{self.invalidate_glass_backdrop();}"));
        assert!(body.contains("uncached_blur_source_changed&&!transition_only"));
        assert!(
            !body.contains("self.glass_backdrop=None"),
            "the frame must go through invalidate_glass_backdrop"
        );
    }

    /// A retained capture must be a copy: `blur_fbos[0]` is shared with the
    /// per-window backdrop blur, which rewrites it on the next frame.
    #[test]
    fn the_capture_stores_an_owned_copy() {
        let source = include_str!("render.rs");
        let capture = compact_item(source, "fn capture_glass_backdrop(");
        assert!(capture.contains("self.store_glass_backdrop(texture)"));
    }

    /// The lock card is the one draw that drops a backdrop mid-frame, and it
    /// drops it through the same entry point as the unlock path and the frame's
    /// stale-scene check. Writing the field directly here would put the
    /// ownership contract in two places, and the second one is the one that
    /// gets forgotten.
    #[test]
    fn the_lock_card_drops_the_backdrop_through_the_entry_point() {
        let source = include_str!("render.rs");
        let body = compact_item(source, "fn render_system_ui_panel(");
        assert!(body.contains("self.invalidate_glass_backdrop();"));
        assert!(
            !body.contains("self.glass_backdrop=None"),
            "the lock card must go through invalidate_glass_backdrop"
        );
    }

    /// A locked monitor is sensitive content, so its shade has to be on the
    /// frame before the frame is captured — the screenshot path, the
    /// recorder and the remote viewer all read what the passes above them
    /// have drawn. This is the same rule the lock card follows two lines
    /// higher, and the reason both of them sit where they do.
    #[test]
    fn the_lock_shades_are_drawn_before_the_frame_is_captured() {
        let source = include_str!("render.rs");
        let body = compact_item(source, "pub(crate) fn render_frame(");
        let shades = body
            .find("self.render_monitor_shades(&proj);")
            .expect("the shade pass");
        let capture = body
            .find("self.capture_screenshot_freeze();")
            .expect("the screenshot capture");
        assert!(
            shades < capture,
            "a capture taken before the shades would show what they cover"
        );

        // And again over the late chrome: the toast stack and the OSD hang
        // off the virtual screen's bar, so they can land on a locked output.
        let osd = body.find("self.render_osd(&proj);").expect("the OSD pass");
        let late = body[osd..]
            .find("self.render_monitor_shades(&proj);")
            .map(|at| osd + at)
            .expect("a shade pass after the OSD");
        let panel = body[osd..]
            .find("self.render_system_ui(&proj);")
            .map(|at| osd + at)
            .expect("the final system UI pass");
        assert!(
            late < panel,
            "the unlock prompt must draw on top of its own shade"
        );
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
            "ui_palette.window_glass(&wt.class_name,wt.has_rgba,is_statusbar,radius,(bw,bh)"
        ));
        assert!(
            body.contains(
                "sheet.radius,sheet.radius,sheet.tint,fade,&sheet.params,sheet.bar_frost,"
            )
        );
        let fill = compact_item(source, "unsafe fn glass_fill_rounded(");
        assert!(
            fill.contains("u.bar_frost.as_ref(),ifbar_frost{1.0}else{0.0}"),
            "every glass draw must set or clear the bar coverage uniform"
        );
        // The sheet is drawn behind the state tracker's back; the restore
        // of the window program must go through a reset first, or the
        // tracker's dedupe leaves the glass program bound for the bar pixmap.
        let sheet_at = body.find("ui_palette.window_glass(").expect("sheet");
        let pixmap_at = body[sheet_at..]
            .find("bind_texture(glow::TEXTURE_2D,Some(wt.gl_texture))")
            .map(|at| sheet_at + at)
            .expect("bar pixmap draw after the sheet");
        let between = &body[sheet_at..pixmap_at];
        let reset_at = between.find("gl_state_tracker.reset_draw_bindings();").expect(
            "the bar sheet must be followed by a tracker reset before the window program is restored",
        );
        let restore_at = between
            .find("gl_state_tracker.use_program(&self.gl,Some(self.program));")
            .expect("window program restored after the sheet");
        assert!(
            reset_at < restore_at,
            "reset the tracker before restoring the window program"
        );
    }

    /// The temporal blur has to know which consumer is the frosted bar and
    /// whether its backdrop repainted in place, or the shared ratio policy
    /// cannot tell a video wallpaper from a still one.
    #[test]
    fn the_frame_tells_the_blur_cache_when_the_bar_is_the_consumer() {
        let source = include_str!("render.rs");
        let body = compact_item(source, "pub(crate) fn render_frame(");
        assert!(body.contains("letbar_frost=is_statusbar;"));
        assert!(
            body.contains("blur_levels,bar_frost,backdrop_dirty,"),
            "the cache update must carry the bar flag and the in-place damage"
        );
    }
}

#[test]
fn overview_occludes_only_the_visible_part_fully_inside_the_output() {
    let clipped = |rect| overview_monitor_scissor(rect, 3200, 1440).unwrap();
    let right = clipped((1280, 0, 1920, 1440));
    // Centre on the right, one column still visible on the left.
    assert!(!overview_covers(right, clipped((1279, 0, 1000, 900))));
    assert!(!overview_covers(right, clipped((-30, 0, 1400, 900))));
    assert!(overview_covers(right, clipped((1280, 0, u32::MAX, 1500))));
    let bottom = clipped((0, 720, 3200, 720));
    assert!(!overview_covers(bottom, clipped((20, 719, 300, 240))));
    assert!(overview_covers(bottom, clipped((20, 720, 300, 240))));
}
