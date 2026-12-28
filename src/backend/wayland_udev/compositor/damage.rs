use super::*;
use crate::backend::compositor_common::attention::attention_signal_active;
use crate::backend::wayland_udev::color_pipeline::ColorTransform;

fn inactive_window_styling_requires_composition(opacity: f32, dim: f32) -> bool {
    const EPSILON: f32 = 0.0001;
    (opacity - 1.0).abs() > EPSILON || (dim - 1.0).abs() > EPSILON
}

// Interactive previews need composition even while stationary. Frame scheduling
// may sleep while fingers pause, but KMS must never bypass the retained preview.
fn workspace_transition_requires_composition(transition_active: bool, swipe_present: bool) -> bool {
    transition_active || swipe_present
}

fn border_requires_composition(enabled: bool, width: f32) -> bool {
    enabled && width > 0.0001
}

fn attention_requires_composition(enabled: bool, has_urgent_window: bool) -> bool {
    attention_signal_active(enabled, has_urgent_window)
}

/// The compositor-drawn privacy and consent cues that exist only in the
/// composed frame: a per-monitor lock shade, the standalone MIC chip and the
/// capture hint chip.
///
/// None of them is a KMS element and none of them is covered by
/// `has_system_ui()` or `recording_requires_composition()`, so without this
/// arm a lone fullscreen client would be scanned out directly and the cue
/// would never reach the screen — a locked monitor would keep showing the
/// very window its shade exists to hide.
///
/// The shade is deliberately not scoped to the output being decided: shades
/// carry logical monitor geometry while the gate's output rect is physical,
/// and a scaling mismatch in a privacy guard is not worth the scanout it
/// would win back on the unlocked outputs.
fn privacy_cue_block_reason(
    monitor_shaded: bool,
    mic_indicator_active: bool,
    capture_hint_visible: bool,
) -> Option<&'static str> {
    if monitor_shaded {
        return Some("monitor lock shade requires composition");
    }
    if mic_indicator_active {
        return Some("mic indicator requires composition");
    }
    if capture_hint_visible {
        return Some("capture hint requires composition");
    }
    None
}

/// Whether this frame must throw away the cached frosted-glass backdrops.
///
/// The backdrop is a blurred picture of the desktop the chrome panels sit on.
/// Recapturing it costs a full-screen Kawase, and a frame that redraws the
/// same desktop produces the same blur — so a calm desktop being repainted
/// for an unrelated reason (a cursor move, a toast envelope tick) keeps last
/// frame's copy instead of paying for an identical one.
///
/// It must be dropped whenever the pixels underneath actually change: client
/// content damage, a window that moved or resized, the overview, a wallpaper
/// crossfade, or any running window animation.
///
/// `scene_changed` is not redundant with `content_dirty`: a tiling move
/// rearranges the desktop without the client committing a new buffer.
pub(crate) fn glass_backdrop_needs_invalidate(
    content_dirty: bool,
    scene_changed: bool,
    transition_active: bool,
    overview_active: bool,
    wallpaper_crossfading: bool,
    animations_active: bool,
) -> bool {
    let desktop_repainted = content_dirty
        || scene_changed
        || overview_active
        || wallpaper_crossfading
        || animations_active;
    if transition_active && !desktop_repainted {
        // A frame whose only motion is the workspace wipe redraws the area
        // below the excluded top strip. The chrome docked in that strip still
        // sits over the desktop its backdrop was captured from, so recapturing
        // per wipe frame buys nothing and strobes the panels for the length of
        // the tag switch. X11 preserves its status-bar blur caches on the same
        // transition-only frames for the same reason.
        return false;
    }
    desktop_repainted
}

fn rect_animation_pending(current: [f32; 4], target: [f32; 4]) -> bool {
    current.into_iter().zip(target).any(|(current, target)| {
        !current.is_finite() || !target.is_finite() || (target - current).abs() > f32::EPSILON
    })
}

fn expose_animation_pending(active: bool, opacity: f32, entry_geometry_pending: bool) -> bool {
    let target_opacity = if active { 1.0 } else { 0.0 };
    !opacity.is_finite() || (target_opacity - opacity).abs() > 0.0001 || entry_geometry_pending
}

fn angular_distance(current: f32, target: f32) -> f32 {
    let mut difference = target - current;
    while difference > std::f32::consts::PI {
        difference -= std::f32::consts::TAU;
    }
    while difference < -std::f32::consts::PI {
        difference += std::f32::consts::TAU;
    }
    difference.abs()
}

fn overview_animation_pending(active: bool, opacity: f32, rotation: f32, target: f32) -> bool {
    let target_opacity = if active { 1.0 } else { 0.0 };
    !opacity.is_finite()
        || (target_opacity - opacity).abs() > 0.0001
        || (active
            && (!rotation.is_finite()
                || !target.is_finite()
                || angular_distance(rotation, target) > 0.001))
}

fn peek_animation_pending(active: bool, opacity: f32) -> bool {
    let target_opacity = if active { 1.0 } else { 0.0 };
    !opacity.is_finite() || (target_opacity - opacity).abs() > 0.0001
}

/// Simple damage tracking for the Wayland compositor.
/// Tracks whether a redraw is needed based on scene changes.
impl WaylandCompositor {
    /// Texture imports run for every visible client, including clients
    /// that haven't committed. During a content-only draw use each
    /// surface tree's commit generation instead of the global FBO ID.
    /// Unknown or changing effects always fall back to a fresh copy.
    pub(crate) fn remote_slice_key(
        &self,
        output: CompositorRect,
        mut commit: impl FnMut(u64) -> Option<u64>,
    ) -> Option<u64> {
        use dirty_region::DirtyRect;
        use std::hash::{Hash, Hasher};

        if !self.stable_client_draw || self.scene_linear_color_path_active() {
            return None;
        }
        let region = DirtyRect::new(output.x, output.y, output.width, output.height);
        let margin = self.window_decoration_margin();
        let mut key = std::collections::hash_map::DefaultHasher::new();
        for &(id, x, y, w, h) in &self.prev_scene {
            let win = self.windows.get(&id)?;
            // Fullscreen windows have no shadows, glow or rings. Ordinary
            // clients can extend into a neighboring output at a seam.
            let bounds = DirtyRect::new(x as f32, y as f32, w as f32, h as f32);
            if !bounds
                .expand(if win.is_fullscreen { 0.0 } else { margin })
                .intersects(&region)
                && !self.composited_window_overlaps_output(id, output)
            {
                continue;
            }
            if win.is_moving
                || win.is_pip
                || win.bounding_shape.is_some()
                || win.color_transform.is_some()
                || win.wobbly.is_some()
                || win.fade_opacity != 1.0
                || win.anim_scale != 1.0
                || win.fading_out
                || win.is_genie_minimizing
                || win.is_genie_restoring
            {
                return None;
            }
            let focused = self.prev_focused == Some(id);
            (id, x, y, w, h, commit(id)?, win.gl_texture?).hash(&mut key);
            (
                win.width,
                win.height,
                win.has_alpha,
                win.y_inverted,
                win.content_uv.map(f32::to_bits),
            )
                .hash(&mut key);
            (
                focused,
                win.is_fullscreen,
                win.is_shell_layer,
                win.is_urgent,
                win.frame_extents,
                self.window_rule_opacity(win, focused).to_bits(),
            )
                .hash(&mut key);
        }
        Some(key.finish())
    }

    /// Reconcile the KMS candidate with the desktop frame actually drawn.
    /// Geometry in the WM may already be ahead of an animation or a resize.
    pub(crate) fn output_scanout_block_reason(
        &self,
        output: CompositorRect,
        candidate: Option<u64>,
    ) -> Option<&'static str> {
        self.output_scanout_with_profile(output, candidate, None)
    }

    /// KMS can supply the exact inverse of an already output-encoded PQ
    /// surface. All other draw, visibility and style checks still apply.
    pub(crate) fn output_scanout_with_profile(
        &self,
        output: CompositorRect,
        candidate: Option<u64>,
        passthrough: Option<ColorTransform>,
    ) -> Option<&'static str> {
        if let Some(reason) =
            self.scanout_effect_block_reason(output, candidate, self.prev_focused, passthrough)
        {
            return Some(reason);
        }
        let id = candidate?;
        if self.composited_window_bounds.get(&id) != Some(&output) {
            return Some("fullscreen draw does not cover output");
        }
        // The standard window pass paints in scene order. The verified
        // opaque quad hides all earlier draws, including their decorations.
        // Check the remaining draws independently of WM geometry so that
        // animation, compositor-only windows and adjacent borders still count.
        let Some(index) = self.prev_scene.iter().position(|&(win, ..)| win == id) else {
            return Some("fullscreen draw order is unknown");
        };
        let mut margin = None;
        for &(other, ..) in &self.prev_scene[index + 1..] {
            if other == id {
                return Some("fullscreen draw order is ambiguous");
            }
            let Some(rect) = self.composited_window_bounds.get(&other) else {
                return Some("another window has unknown draw bounds");
            };
            let pad = if self
                .windows
                .get(&other)
                .is_some_and(|w| w.is_fullscreen && !w.is_pip)
            {
                0.0
            } else {
                *margin.get_or_insert_with(|| self.window_decoration_margin())
            };
            let footprint = CompositorRect::new(
                rect.x - pad,
                rect.y - pad,
                rect.width + pad * 2.0,
                rect.height + pad * 2.0,
            );
            if compositor_rects_overlap(output, footprint) {
                return Some("another window or decoration intersects output");
            }
        }
        None
    }

    /// Check the style actually used for the fullscreen window. Unassigned
    /// animations, privacy indicators and overlays stay global until they
    /// drain. Both the KMS gate and compositor diagnostics use this predicate.
    pub(crate) fn direct_scanout_block_reason(
        &self,
        output_rect_global_physical: CompositorRect,
        candidate: Option<u64>,
        focused: Option<u64>,
    ) -> Option<&'static str> {
        self.scanout_effect_block_reason(output_rect_global_physical, candidate, focused, None)
    }

    fn scanout_effect_block_reason(
        &self,
        output_rect_global_physical: CompositorRect,
        candidate: Option<u64>,
        focused: Option<u64>,
        passthrough: Option<ColorTransform>,
    ) -> Option<&'static str> {
        const EPSILON: f32 = 0.0001;

        // Privacy and consent cues come first: this is the one predicate the
        // KMS zero-copy gate and the diagnostics share, and a cue that is
        // missing here is silently buried under a scanned-out client. The
        // capture hint's texture arm mirrors the post-delivery draw gate so
        // the frame that frees it is composed as well.
        if let Some(reason) = privacy_cue_block_reason(
            !self.monitor_shades.is_empty(),
            self.mic_indicator_active,
            self.capture_hint.is_some() || self.capture_hint_texture.is_some(),
        ) {
            return Some(reason);
        }

        // A fullscreen buffer bypasses the retained selector image and the
        // terminal's per-output scissor, even when the quad covers the CRTC.
        if self.screenshot_freeze.active() {
            return Some("screenshot selection freeze requires composition");
        }
        if self
            .terminal_slide_clip
            .is_some_and(|(win, _)| Some(win) == candidate)
        {
            return Some("terminal slide clipping requires composition");
        }
        if self.waterlily.visible() || self.waterlily.pending() {
            return Some("WaterLily layer requires composition");
        }
        if self
            .desktop_visual
            .as_ref()
            .is_some_and(|layer| layer.visible() || layer.pending())
        {
            return Some("desktop visual layer requires composition");
        }
        // Only an output-matched client can replace both the input
        // transform and software output pass. A stale or absent transform
        // means this desktop did not draw the proven surface profile.
        if let Some(expected) = passthrough {
            if !self.scene_linear_color_path_active()
                || candidate
                    .and_then(|id| self.windows.get(&id))
                    .and_then(|window| window.color_transform)
                    != Some(expected)
            {
                return Some("fullscreen color plan does not match output");
            }
        } else if self.scene_linear_color_path_active() {
            return Some("scene-linear output conversion requires composition");
        }
        // Internalized elements are already in the retained FBO. A cursor
        // on a different head must not obscure a matching PQ primary, but
        // even one overlapping pixel (including a cursor edge) must block.
        if self.external_elements_drawn
            && (passthrough.is_none()
                || self.external_elements_prev_rects.is_empty()
                || self
                    .external_elements_prev_rects
                    .iter()
                    .any(|&[x, y, w, h]| {
                        w <= 0
                            || h <= 0
                            || compositor_rects_overlap(
                                CompositorRect::new(x as f32, y as f32, w as f32, h as f32),
                                output_rect_global_physical,
                            )
                    }))
        {
            return Some("internalized KMS external elements require composition");
        }
        if self.postprocess_active {
            return Some("post-processing requires composition");
        }
        if super::config::final_brightness_is_active(self.brightness) {
            return Some("final brightness multiply requires composition");
        }
        if self.any_color_transform_active && passthrough.is_none() {
            return Some("surface color transform requires composition");
        }
        let fullscreen = if let Some(id) = candidate {
            let Some(win) = self.windows.get(&id) else {
                return Some("missing fullscreen compositor state");
            };
            if !win.is_fullscreen
                || win.gl_texture.is_none()
                || win.has_alpha
                || win.bounding_shape.is_some()
                || win.is_moving
                || win.is_pip
                || win.scale != 1.0
                || win.content_uv != [0.0, 0.0, 1.0, 1.0]
            {
                return Some("fullscreen surface requires composition");
            }
            let active = Some(id) == focused;
            let opacity = self.window_rule_opacity(win, active);
            if opacity != 1.0 || win.fade_opacity != 1.0 {
                return Some("window opacity requires composition");
            }
            if !active && (self.inactive_dim != 1.0 || self.inactive_desaturate != 0.0) {
                return Some("inactive window styling requires composition");
            }
            if self.blur_enabled && win.is_frosted {
                return Some("window blur requires composition");
            }
            true
        } else {
            // Diagnostics may run before a single candidate is known.
            if self.active_opacity != 1.0
                || inactive_window_styling_requires_composition(
                    self.inactive_opacity,
                    self.inactive_dim,
                )
                || self.windows.values().any(|win| {
                    win.opacity_override
                        .or_else(|| self.lookup_opacity_rule(&win.class_name))
                        .is_some_and(|opacity| opacity != 1.0)
                })
            {
                return Some("window opacity or dimming requires composition");
            }
            if self.blur_enabled && self.windows.values().any(|win| win.is_frosted) {
                return Some("window blur requires composition");
            }
            false
        };
        if workspace_transition_requires_composition(
            self.transition_active,
            self.workspace_swipe.is_some(),
        ) {
            return Some("workspace transition requires composition");
        }

        if self
            .windows
            .values()
            .any(|win| win.fading_out || (win.fade_opacity - 1.0).abs() > EPSILON)
        {
            return Some("window fade requires composition");
        }
        if self.windows.values().any(|win| {
            (win.anim_scale - 1.0).abs() > EPSILON || (win.anim_scale_target - 1.0).abs() > EPSILON
        }) {
            return Some("window scale animation requires composition");
        }
        if self.windows.values().any(|win| win.wobbly.is_some()) {
            return Some("wobbly window deformation requires composition");
        }
        if self.windows.values().any(|win| win.ripple_active) {
            return Some("window ripple requires composition");
        }
        if self
            .windows
            .values()
            .any(|win| !win.motion_trail.is_empty())
        {
            return Some("window motion trail requires composition");
        }
        if !self.genie_active.is_empty() {
            return Some("genie minimize requires composition");
        }
        // Retained Dock targets and preview anchors already carry global
        // physical geometry, so unlike the active Genie animation they can be
        // scoped safely to the output that actually contains their pixels.
        if self.dock_group.as_ref().is_some_and(|group| {
            compositor_rects_overlap(group.output, output_rect_global_physical)
        }) {
            return Some("Dock window group requires composition");
        }
        if minimized_dock_requires_composition(
            self.genie_targets
                .iter()
                .filter_map(|(&window_id, &target)| {
                    (self.minimized_windows.contains(&window_id)
                        && self.minimized_static_drawable_source_available(window_id))
                    .then_some(target)
                }),
            self.dock_preview
                .as_ref()
                .filter(|preview| {
                    !preview.awaiting_source
                        && self.minimized_preview_drawable_source_available(preview.window_id)
                })
                .map(|preview| preview.anchor),
            output_rect_global_physical,
        ) {
            return Some("minimized Dock visual requires composition");
        }
        if !self.particle_systems.is_empty() {
            return Some("particle effects require composition");
        }
        if self.tilt_x.abs() > EPSILON
            || self.tilt_y.abs() > EPSILON
            || self.tilt_target_x.abs() > EPSILON
            || self.tilt_target_y.abs() > EPSILON
        {
            return Some("window tilt requires composition");
        }
        if self.window_tabs_enabled && !self.window_groups.is_empty() {
            return Some("window tabs require composition");
        }

        // Other compositor-owned overlays must follow the same rule.  Some of
        // these retain their draw state briefly after being deactivated while
        // their closing animation drains.
        if self.overview_active || self.overview_opacity > EPSILON {
            return Some("overview requires composition");
        }
        if self.expose_active || self.expose_opacity > EPSILON || !self.expose_entries.is_empty() {
            return Some("expose view requires composition");
        }
        if self.snap_preview.is_some() || self.snap_preview_opacity > EPSILON {
            return Some("snap preview requires composition");
        }
        if self.peek_active || self.peek_opacity > EPSILON {
            return Some("peek mode requires composition");
        }
        if !self.toast_stack.is_empty() {
            return Some("toast notifications require composition");
        }
        if self.companion_node.is_some() {
            return Some("Companion node requires composition");
        }
        if self.eva_overlay.visible() {
            return Some("Eva status requires composition");
        }
        if !self.osd_slot.is_empty() {
            return Some("volume/brightness OSD requires composition");
        }
        if self.edge_glow_enabled && self.edge_glow_active && !self.edge_glow_suppressed {
            return Some("edge glow requires composition");
        }
        if attention_requires_composition(
            self.attention_animation_enabled,
            self.windows.iter().any(|(id, window)| {
                window.is_urgent
                    && window.width > 0
                    && window.height > 0
                    && !self.minimized_windows.contains(id)
            }),
        ) {
            return Some("urgent-window attention requires composition");
        }
        if !fullscreen && border_requires_composition(self.border_enabled, self.border_width) {
            return Some("window borders require composition");
        }
        if self.border_enabled
            && self.focus_highlight_enabled
            && self.focus_highlight_start.is_some_and(|(_, start)| {
                start.elapsed().as_millis() < self.focus_highlight_duration_ms as u128
            })
        {
            return Some("focus highlight requires composition");
        }
        if self.annotation_active && !self.annotation_strokes.is_empty() {
            return Some("annotations require composition");
        }
        if self.screenshot_toolbar.is_some() {
            return Some("the screenshot toolbar requires composition");
        }
        if self.debug_hud_enabled || self.debug_hud_extended {
            return Some("debug HUD requires composition");
        }
        if self.wallpaper_transition_start.is_some()
            || self
                .monitor_wallpapers
                .iter()
                .any(|wallpaper| wallpaper.previous.is_some())
        {
            return Some("wallpaper transition requires composition");
        }
        if self.zoom_to_fit_window.is_some() {
            return Some("zoom-to-fit requires composition");
        }
        None
    }

    pub(crate) fn drew_xwayland_texture(&self, id: u64, texture: u32) -> bool {
        !self.screenshot_freeze.active()
            && self.composited_window_bounds.contains_key(&id)
            && !self.minimized_windows.contains(&id)
            && self.windows.get(&id).is_some_and(|win| {
                win.gl_texture == Some(texture)
                    && !win.fading_out
                    && !win.is_genie_minimizing
                    && !win.is_genie_restoring
            })
    }

    pub(crate) fn composited_window_overlaps_output(
        &self,
        window_id: u64,
        output: CompositorRect,
    ) -> bool {
        let Some(output) = output.normalized() else {
            return false;
        };
        let x = output.x.max(0.0);
        let y = output.y.max(0.0);
        let framebuffer_slice = CompositorRect::new(
            x,
            y,
            (output.x + output.width).min(self.screen_w as f32) - x,
            (output.y + output.height).min(self.screen_h as f32) - y,
        );
        self.composited_window_bounds
            .get(&window_id)
            .is_some_and(|&bounds| compositor_rects_overlap(bounds, framebuffer_slice))
    }

    /// Check if any animations are still running (requiring continuous redraws)
    pub(crate) fn has_active_animations(&self) -> bool {
        // Check fade animations
        for win in self.windows.values() {
            if win.fading_out && win.fade_opacity > 0.0 {
                return true;
            }
            if !win.fading_out && win.fade_opacity < 1.0 {
                return true;
            }
            if win.anim_scale != win.anim_scale_target {
                return true;
            }
            if win.wobbly.is_some() {
                return true;
            }
            if win.ripple_active {
                return true;
            }
            if !win.motion_trail.is_empty() {
                return true;
            }
        }
        if self.window_tilt_enabled
            && ((self.tilt_x - self.tilt_target_x).abs() > 0.0001
                || (self.tilt_y - self.tilt_target_y).abs() > 0.0001)
        {
            return true;
        }
        if !self.genie_active.is_empty() {
            return true;
        }
        if self.dock_preview.as_ref().is_some_and(|preview| {
            !preview.awaiting_source
                && (preview.direction
                    == crate::backend::compositor_common::genie::PreviewDirection::Hide
                    || preview.started.elapsed().as_secs_f32() < 0.22
                    || crate::backend::compositor_common::genie::preview_lease_timeout(
                        preview.direction,
                        std::time::Instant::now(),
                        preview.lease_deadline,
                    ) == Some(std::time::Duration::ZERO))
        }) {
            return true;
        }
        // Check transition
        if self.transition_active {
            return true;
        }
        // Toast cards fade on a wall-clock envelope. Only the envelope's
        // moving parts — the fade-in, the fade-out, a dismiss, the open
        // spring — and a card owed its pruning frame ask for frames here; a
        // settled hold is silent and gets its fade-out's first frame from
        // `next_wakeup`, which carries the envelope boundary to the loop.
        if self.toast_stack.needs_frames(std::time::Instant::now()) {
            return true;
        }
        // Same for the volume/brightness OSD card: the fade-in, the
        // fade-out, the open/morph spring, and a card owed its pruning
        // frame ask for frames here; a settled hold is silent and gets its
        // fade-out's first frame from `next_wakeup`, which carries the
        // envelope boundary to the loop.
        if self.osd_slot.needs_frames(std::time::Instant::now()) {
            return true;
        }
        if self.system_ui_dismiss.is_some() || self.window_reflow.is_animating() {
            return true;
        }
        // A rotating gradient border needs continuous frames while a border
        // can actually be drawn (a lone counted client still has a ring),
        // matching the X11 compositor's needs_render gate.
        if self.border_gradient_enabled
            && self.border_gradient_speed != 0.0
            && self.border_enabled
            && self.border_width > 0.0
            && !self.windows.is_empty()
        {
            return true;
        }
        // Check particles
        if !self.particle_systems.is_empty() {
            return true;
        }
        // A visible overview/expose overlay is not inherently an animation.
        // Once opacity, rotation and layout converge, content damage is enough
        // to request another frame.
        if overview_animation_pending(
            self.overview_active,
            self.overview_opacity,
            self.overview_rotation,
            self.overview_target_rotation,
        ) {
            return true;
        }
        let expose_geometry_pending = self.expose_entries.iter().any(|entry| {
            let target = if self.expose_active {
                [
                    entry.target_x,
                    entry.target_y,
                    entry.target_w,
                    entry.target_h,
                ]
            } else {
                [entry.orig_x, entry.orig_y, entry.orig_w, entry.orig_h]
            };
            rect_animation_pending(
                [
                    entry.current_x,
                    entry.current_y,
                    entry.current_w,
                    entry.current_h,
                ],
                target,
            )
        });
        if expose_animation_pending(
            self.expose_active,
            self.expose_opacity,
            expose_geometry_pending,
        ) {
            return true;
        }
        if peek_animation_pending(self.peek_active, self.peek_opacity) {
            return true;
        }
        // Short layout feedback owns a deadline even at peak opacity.
        if self.layout_preview.flashing() {
            return true;
        }
        // Snap preview animation
        if self.snap_preview_target_visible && self.snap_preview_opacity < 1.0 {
            return true;
        }
        if !self.snap_preview_target_visible && self.snap_preview_opacity > 0.0 {
            return true;
        }
        if let (Some((tx, ty, tw, th)), Some(spring)) =
            (self.snap_preview, self.snap_preview_spring)
            && !self.capture_selection_active
            && spring.is_animating([tx, ty, tw, th])
        {
            return true;
        }
        // Wallpaper crossfade in progress
        if self.wallpaper_transition_start.is_some()
            || self
                .monitor_wallpapers
                .iter()
                .any(|wallpaper| wallpaper.previous.is_some())
        {
            return true;
        }
        // Pending wallpaper loads need polling
        if self.pending_wallpaper.is_some() {
            return true;
        }
        if !self.pending_monitor_wallpapers.is_empty() {
            return true;
        }
        // A pending side-preview decode (wallpaper picker) polls the same way.
        if self.pending_system_ui_preview.is_some() {
            return true;
        }
        // So do the row-icon decodes of the launcher and the switcher.
        if self.system_ui_row_icon_cache.has_pending() {
            return true;
        }
        false
    }

    /// Mark as needing render if there are active animations
    #[allow(dead_code)]
    pub(crate) fn schedule_animation_frame(&mut self) {
        if self.has_active_animations() {
            self.needs_render = true;
        }
    }
}

fn compositor_rects_overlap(a: CompositorRect, b: CompositorRect) -> bool {
    let (Some(a), Some(b)) = (a.normalized(), b.normalized()) else {
        return false;
    };

    a.x < b.x + b.width && a.x + a.width > b.x && a.y < b.y + b.height && a.y + a.height > b.y
}

fn minimized_dock_requires_composition(
    targeted_cached_visuals: impl Iterator<Item = CompositorRect>,
    preview_anchor: Option<CompositorRect>,
    output_rect_global_physical: CompositorRect,
) -> bool {
    targeted_cached_visuals
        .chain(preview_anchor)
        .any(|rect| compositor_rects_overlap(rect, output_rect_global_physical))
}

#[cfg(test)]
mod tests {
    use super::{
        CompositorRect, attention_requires_composition, border_requires_composition,
        expose_animation_pending, glass_backdrop_needs_invalidate,
        inactive_window_styling_requires_composition, minimized_dock_requires_composition,
        overview_animation_pending, peek_animation_pending, privacy_cue_block_reason,
        rect_animation_pending, workspace_transition_requires_composition,
    };

    #[test]
    fn a_calm_desktop_keeps_its_captured_glass_backdrop() {
        assert!(!glass_backdrop_needs_invalidate(
            false, false, false, false, false, false
        ));
    }

    #[test]
    fn anything_that_repaints_the_desktop_drops_the_glass_backdrop() {
        // Every input except `transition_active` (index 2), which a
        // transition-only frame deliberately rides out.
        for moving in [0, 1, 3, 4, 5] {
            let mut inputs = [false; 6];
            inputs[moving] = true;
            assert!(
                glass_backdrop_needs_invalidate(
                    inputs[0], inputs[1], inputs[2], inputs[3], inputs[4], inputs[5]
                ),
                "input {moving} must invalidate the glass backdrop"
            );
        }
    }

    #[test]
    fn a_transition_only_frame_keeps_the_docked_chrome_backdrop() {
        assert!(!glass_backdrop_needs_invalidate(
            false, false, true, false, false, false
        ));
        // The wipe is not a licence to keep a stale backdrop once the desktop
        // under the panels is genuinely being repainted.
        assert!(glass_backdrop_needs_invalidate(
            true, false, true, false, false, false
        ));
        assert!(glass_backdrop_needs_invalidate(
            false, true, true, false, false, false
        ));
        assert!(glass_backdrop_needs_invalidate(
            false, false, true, false, false, true
        ));
    }

    #[test]
    fn inactive_window_styling_blocks_composition_bypass() {
        assert!(!inactive_window_styling_requires_composition(1.0, 1.0));
        assert!(inactive_window_styling_requires_composition(0.9, 1.0));
        assert!(inactive_window_styling_requires_composition(1.0, 0.8));
    }

    #[test]
    fn fullscreen_swipe_blocks_scanout_from_begin_through_release_and_cancel() {
        use crate::backend::compositor_common::transitions::{
            WORKSPACE_SWIPE_SETTLE, WorkspaceSwipeAnimation,
        };
        let now = std::time::Instant::now();
        assert!(!workspace_transition_requires_composition(false, false));
        assert!(workspace_transition_requires_composition(true, false));
        for commit in [true, false] {
            let mut swipe = WorkspaceSwipeAnimation::default();
            assert!(!swipe.is_settling());
            assert!(workspace_transition_requires_composition(true, true));
            // Defensive: a retained preview must not depend on the timer flag.
            assert!(workspace_transition_requires_composition(false, true));
            swipe.update(0.45);
            assert_eq!(
                swipe.sample(now + std::time::Duration::from_secs(2)),
                Some(0.45)
            );
            assert!(workspace_transition_requires_composition(true, true));
            swipe.release(commit, now);
            assert!(swipe.is_settling());
            assert!(workspace_transition_requires_composition(true, true));
            assert!(swipe.sample(now + WORKSPACE_SWIPE_SETTLE).is_none());
            // finish_transition clears both fields, including immediate cancel.
            assert!(!workspace_transition_requires_composition(false, false));
        }
    }

    #[test]
    fn ordinary_visible_border_blocks_direct_scanout() {
        assert!(border_requires_composition(true, 1.0));
        assert!(!border_requires_composition(false, 1.0));
        assert!(!border_requires_composition(true, 0.0));
        assert!(border_requires_composition(true, f32::INFINITY));
    }

    #[test]
    fn minimized_dock_target_only_blocks_the_output_it_overlaps() {
        let left = CompositorRect::new(0.0, 0.0, 1920.0, 1080.0);
        let right = CompositorRect::new(1920.0, 0.0, 2560.0, 1440.0);
        let target = CompositorRect::new(1810.0, 1010.0, 80.0, 50.0);

        assert!(minimized_dock_requires_composition(
            [target].into_iter(),
            None,
            left,
        ));
        assert!(!minimized_dock_requires_composition(
            [target].into_iter(),
            None,
            right,
        ));
        assert!(!minimized_dock_requires_composition(
            std::iter::empty(),
            None,
            left,
        ));
    }

    #[test]
    fn dock_preview_anchor_only_blocks_the_output_it_overlaps() {
        let left = CompositorRect::new(0.0, 0.0, 1920.0, 1080.0);
        let right = CompositorRect::new(1920.0, 0.0, 2560.0, 1440.0);
        let anchor = CompositorRect::new(120.0, 1020.0, 48.0, 40.0);

        assert!(minimized_dock_requires_composition(
            std::iter::empty(),
            Some(anchor),
            left,
        ));
        assert!(!minimized_dock_requires_composition(
            std::iter::empty(),
            Some(anchor),
            right,
        ));
    }

    #[test]
    fn dock_rect_crossing_an_output_edge_blocks_both_outputs() {
        let left = CompositorRect::new(0.0, 0.0, 1920.0, 1080.0);
        let right = CompositorRect::new(1920.0, 0.0, 2560.0, 1440.0);
        let crossing_target = CompositorRect::new(1900.0, 1000.0, 40.0, 60.0);

        assert!(minimized_dock_requires_composition(
            [crossing_target].into_iter(),
            None,
            left,
        ));
        assert!(minimized_dock_requires_composition(
            [crossing_target].into_iter(),
            None,
            right,
        ));
    }

    #[test]
    fn dock_rect_touching_an_output_edge_does_not_overlap_it() {
        let left = CompositorRect::new(0.0, 0.0, 1920.0, 1080.0);
        let right = CompositorRect::new(1920.0, 0.0, 2560.0, 1440.0);
        let left_only = CompositorRect::new(1880.0, 1000.0, 40.0, 60.0);

        assert!(minimized_dock_requires_composition(
            [left_only].into_iter(),
            None,
            left,
        ));
        assert!(!minimized_dock_requires_composition(
            [left_only].into_iter(),
            None,
            right,
        ));
    }

    #[test]
    fn urgent_attention_blocks_direct_scanout_even_without_ordinary_borders() {
        assert!(attention_requires_composition(true, true));
        assert!(!attention_requires_composition(false, true));
        assert!(!attention_requires_composition(true, false));
    }

    #[test]
    fn each_privacy_cue_blocks_direct_scanout_on_its_own() {
        assert_eq!(privacy_cue_block_reason(false, false, false), None);
        assert_eq!(
            privacy_cue_block_reason(true, false, false),
            Some("monitor lock shade requires composition")
        );
        assert_eq!(
            privacy_cue_block_reason(false, true, false),
            Some("mic indicator requires composition")
        );
        assert_eq!(
            privacy_cue_block_reason(false, false, true),
            Some("capture hint requires composition")
        );
        // The shade outranks the chips: it is the cue whose absence leaks
        // what the user asked to hide.
        assert_eq!(
            privacy_cue_block_reason(true, true, true),
            Some("monitor lock shade requires composition")
        );
    }

    #[test]
    fn the_scanout_gate_feeds_every_privacy_cue_from_live_state() {
        // `scanout_effect_block_reason` is the shared compositor predicate the
        // KMS zero-copy gate consults besides system UI and recording, so the
        // shade, the MIC chip and the capture hint must reach it here or a
        // lone fullscreen client is scanned out straight over them.
        let compact: String = body_of(
            include_str!("damage.rs"),
            &format!("fn {}(", "scanout_effect_block_reason"),
        )
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
        let call = format!("{}(", "privacy_cue_block_reason");
        let at = compact
            .find(&call)
            .expect("the scanout gate must consult the privacy cues");
        let end = compact[at..]
            .find("{returnSome(reason);}")
            .map(|offset| at + offset)
            .expect("the privacy cue arm returns the cue's own reason");
        let args = &compact[at..end];
        for live in [
            format!("!self.{}.is_empty()", "monitor_shades"),
            format!("self.{}", "mic_indicator_active"),
            format!(
                "self.{}.is_some()||self.{}.is_some()",
                "capture_hint", "capture_hint_texture"
            ),
        ] {
            assert!(
                args.contains(&live),
                "the privacy cue arm must read `{live}`"
            );
        }
    }

    #[test]
    fn settled_overview_does_not_request_continuous_frames() {
        assert!(!overview_animation_pending(true, 1.0, 0.0, 0.0));
        assert!(!overview_animation_pending(
            true,
            1.0,
            0.0,
            std::f32::consts::TAU,
        ));
        assert!(overview_animation_pending(true, 0.9, 0.0, 0.0));
        assert!(overview_animation_pending(true, 1.0, 0.0, 0.2));
        assert!(overview_animation_pending(false, 0.2, 0.0, 0.0));
    }

    #[test]
    fn settled_expose_does_not_request_continuous_frames() {
        assert!(!expose_animation_pending(true, 1.0, false));
        assert!(expose_animation_pending(true, 0.9, false));
        assert!(expose_animation_pending(true, 1.0, true));
        assert!(expose_animation_pending(false, 0.2, false));
        assert!(!expose_animation_pending(false, 0.0, false));

        assert!(!rect_animation_pending(
            [10.0, 20.0, 300.0, 200.0],
            [10.0, 20.0, 300.0, 200.0],
        ));
        assert!(rect_animation_pending(
            [10.0, 20.0, 300.0, 200.0],
            [11.0, 20.0, 300.0, 200.0],
        ));
        assert!(rect_animation_pending(
            [10.0, 20.0, 300.0, 200.0],
            [10.25, 20.0, 300.0, 200.0],
        ));
    }

    #[test]
    fn peek_animation_liveness_covers_activation_and_release() {
        assert!(!peek_animation_pending(false, 0.0));
        assert!(!peek_animation_pending(true, 1.0));
        assert!(peek_animation_pending(true, 0.0));
        assert!(peek_animation_pending(false, 1.0));
        assert!(peek_animation_pending(false, f32::NAN));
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
    fn a_settled_toast_hold_does_not_arm_the_animation_pump() {
        // The envelope only moves during the fades, a dismiss and the open
        // spring, so `has_active_animations` must ask the stack whether
        // frames are owed rather than whether any card exists: a visible but
        // settled hold used to composite full frames at display cadence for
        // the whole timeout. The fade-out's first frame is scheduled through
        // `next_wakeup`, not through this pump.
        let source = include_str!("damage.rs");
        let body = body_of(
            source,
            &format!("pub(crate) fn {}(", "has_active_animations"),
        );
        let frames = format!("self.{}.needs_frames(", "toast_stack");
        let any_card = format!("!self.{}.is_empty()", "toast_stack");
        assert!(
            body.contains(&frames),
            "the toast term must ask the stack whether frames are owed"
        );
        assert!(
            !body.contains(&any_card),
            "a visible-but-settled hold must not arm the pump"
        );
    }

    #[test]
    fn a_settled_toast_still_blocks_direct_scanout() {
        // Narrowing the pump must not narrow the scanout exclusion: a
        // settled card is not animating, but its pixels still live only in
        // the composited overlay, so a fullscreen client below it can never
        // take over the CRTC while it shows.
        let source = include_str!("damage.rs");
        let body = body_of(source, &format!("fn {}(", "scanout_effect_block_reason"));
        let any_card = format!("!self.{}.is_empty()", "toast_stack");
        assert!(
            body.contains(&any_card),
            "any visible card — settled or not — must keep blocking scanout"
        );
    }

    #[test]
    fn toast_pointer_transitions_make_their_own_frames() {
        // This is why the pump needs no hover/dismiss term: pushing a card,
        // clicking one, and a hover change each arm a frame from the event
        // itself, so the envelope boundaries are the only clock-driven
        // transitions the loop has to schedule.
        let source = include_str!("config.rs");
        for (needle, what) in [
            (format!("pub(crate) fn {}(", "push_toast"), "a pushed card"),
            (
                format!("pub(crate) fn {}(", "click_toast"),
                "a clicked card",
            ),
        ] {
            let body = body_of(source, &needle);
            assert!(
                body.contains(&format!("self.{} = true", "needs_render")),
                "{what} must arm its own frame"
            );
        }
        let hover = body_of(source, &format!("pub(crate) fn {}(", "refresh_toast_hover"));
        let pause = format!("self.{}.set_hovered(toast_hover, now)", "toast_stack");
        let paused_at = hover.find(&pause).expect("the hover pause is applied");
        assert!(
            hover[paused_at..].contains(&format!("self.{} = true", "needs_render")),
            "a hover change must arm a frame for the paused card"
        );
    }

    #[test]
    fn a_settled_osd_hold_does_not_arm_the_animation_pump() {
        // The OSD rides the toast's mechanism: the envelope moves for
        // 120 ms into and 250 ms out of a 1400 ms hold, and the open/morph
        // spring settles inside that, so `has_active_animations` must ask
        // the slot whether frames are owed rather than whether a card
        // exists — a visible but settled hold used to composite full frames
        // at display cadence for its whole hold. The fade-out's first frame
        // is scheduled through `next_wakeup`, not through this pump.
        let source = include_str!("damage.rs");
        let body = body_of(
            source,
            &format!("pub(crate) fn {}(", "has_active_animations"),
        );
        let frames = format!("self.{}.needs_frames(", "osd_slot");
        let any_card = format!("!self.{}.is_empty()", "osd_slot");
        assert!(
            body.contains(&frames),
            "the OSD term must ask the slot whether frames are owed"
        );
        assert!(
            !body.contains(&any_card),
            "a visible-but-settled hold must not arm the pump"
        );
    }

    #[test]
    fn a_settled_osd_still_blocks_direct_scanout() {
        // Narrowing the pump must not narrow the scanout exclusion: a
        // settled card is not animating, but its pixels still live only in
        // the composited overlay, so a fullscreen client below it can never
        // take over the CRTC while it shows.
        let source = include_str!("damage.rs");
        let body = body_of(source, &format!("fn {}(", "scanout_effect_block_reason"));
        let any_card = format!("!self.{}.is_empty()", "osd_slot");
        assert!(
            body.contains(&any_card),
            "any visible card — settled or not — must keep blocking scanout"
        );
    }

    #[test]
    fn osd_show_events_make_their_own_frames() {
        // This is why the pump needs no show/refresh term: every OSD
        // change — a volume key repeat held down, a brightness step, a
        // media track change — arrives through one of these setters, and
        // each arms a frame from the event itself, so the envelope
        // boundaries are the only clock-driven transitions the loop has to
        // schedule. The card has no pointer interaction to pause on.
        let source = include_str!("config.rs");
        for (needle, what) in [
            (format!("pub(crate) fn {}(", "show_osd"), "a value card"),
            (
                format!("pub(crate) fn {}(", "show_media_osd"),
                "a media card",
            ),
        ] {
            let body = body_of(source, &needle);
            assert!(
                body.contains(&format!("self.{} = true", "needs_render")),
                "{what} must arm its own frame"
            );
        }
    }
}
