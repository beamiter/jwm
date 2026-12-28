//! Backend-independent compositor rule helpers.

use std::collections::HashMap;

use crate::renderer::types::BlurQuality;

/// Client opacity detection is optional. Popups and other surfaces whose
/// alpha defines their shape still need all transparent pixels preserved.
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev", test))]
pub(crate) fn use_client_alpha(has_alpha: bool, detect: bool, preserve_mask: bool) -> bool {
    has_alpha && (detect || preserve_mask)
}

/// Display modes, per-window rules and the glass theme can all ask for
/// a deeper filter than the startup setting. Allocate the whole chain once.
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) const BLUR_CHAIN_LEVELS: usize = 6;

/// Keep the persistent bar legible over detailed wallpaper at full
/// quality, even when ordinary client glass uses a shallower filter.
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) fn frosted_blur_strength(
    blur_strength: u32,
    frosted_glass_strength: u32,
    status_bar_frosted: bool,
    quality: BlurQuality,
) -> u32 {
    if status_bar_frosted && matches!(quality, BlurQuality::Full) {
        return blur_strength.max(frosted_glass_strength).max(4);
    }
    blur_strength
}

/// Reduce the depth *after* limiting it to the available chain, so an
/// oversized user value cannot defeat the reduced-quality frame budget.
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev", test))]
pub(crate) fn blur_levels_for_quality(depth: u32, quality: BlurQuality, capacity: usize) -> usize {
    if capacity == 0 {
        return 0;
    }
    let depth = (depth as usize).clamp(1, capacity);
    match quality {
        BlurQuality::Full => depth,
        BlurQuality::Reduced => (depth / 2).max(1),
        BlurQuality::Minimal => 1,
    }
}

/// Conservative screen-space reach of the dual-Kawase filter.
///
/// Every extra level doubles the source-pixel footprint.  Keeping a slightly
/// wider margin than the exact kernel avoids stale blur along adjoining window
/// edges without coupling distant tiled clients.
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev"))]
pub(crate) fn blur_sampling_margin(blur_levels: usize) -> i32 {
    1i32 << (blur_levels.min(BLUR_CHAIN_LEVELS) as u32 + 2)
}

/// Keep the full backdrop under an ARGB client. For opaque buffers with
/// client-side decorations, optionally inset by the toolkit's frame hints.
/// A stale or malformed hint must never place blur outside the window.
#[cfg(any(feature = "x11-backends", feature = "backend-wayland-udev", test))]
pub(crate) fn blur_draw_rect(
    (x, y, w, h): (f32, f32, f32, f32),
    use_frame_extents: bool,
    has_alpha: bool,
    frame_extents: [u32; 4],
) -> Option<(f32, f32, f32, f32)> {
    let [left, right, top, bottom] = if use_frame_extents && !has_alpha {
        frame_extents.map(|px| px as f32)
    } else {
        [0.; 4]
    };
    let width = w - left - right;
    let height = h - top - bottom;
    (width > 0. && height > 0.).then_some((x + left, y + top, width, height))
}

/// One decision per desktop frame. Leave headroom for scheduling and
/// presentation, and recover at a lower threshold to avoid alternating the
/// blur depth every time the cheaper pass brings us just under budget.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BlurBudget(BlurQuality);

impl Default for BlurBudget {
    fn default() -> Self {
        Self(BlurQuality::Full)
    }
}

impl BlurBudget {
    pub(crate) fn update(&mut self, work_percent: u32) {
        use BlurQuality::*;
        self.0 = match (self.0, work_percent) {
            (_, 80..) | (Minimal, 70..) => Minimal,
            (_, 70..) | (Reduced | Minimal, 60..) => Reduced,
            _ => Full,
        };
    }

    pub(crate) fn global(self) -> BlurQuality {
        self.0
    }

    pub(crate) fn window(self, focused: bool, visible: bool, cap: BlurQuality) -> BlurQuality {
        if focused {
            cap
        } else if visible {
            self.global().min(BlurQuality::Reduced).min(cap)
        } else {
            BlurQuality::Minimal
        }
    }
}

#[cfg(test)]
mod blur_budget_tests {
    use super::{BlurBudget, BlurQuality::*};

    #[test]
    fn overload_and_recovery_have_separate_thresholds() {
        let mut budget = BlurBudget::default();
        for (work, quality) in [
            (69, Full),
            (70, Reduced),
            (68, Reduced),
            (80, Minimal),
            (79, Minimal),
            (70, Minimal),
            (69, Reduced),
            (60, Reduced),
            (59, Full),
        ] {
            budget.update(work);
            assert_eq!(budget.global(), quality);
            assert_eq!(budget.window(true, true, Full), Full);
            assert_eq!(budget.window(true, true, Reduced), Reduced);
            assert_eq!(budget.window(false, false, Full), Minimal);
            assert_eq!(budget.window(false, true, Full), quality.min(Reduced));
            assert_eq!(budget.window(false, true, Minimal), Minimal);
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OpacityRule {
    pub(crate) opacity: f32,
    pub(crate) class_name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CornerRadiusRule {
    pub(crate) radius: f32,
    pub(crate) class_name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ScaleRule {
    pub(crate) scale: f32,
    pub(crate) class_name: String,
}

pub(crate) fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    let n = needle.len();
    if n == 0 {
        return true;
    }
    let h = haystack.as_bytes();
    let ne = needle.as_bytes();
    if h.len() < n {
        return false;
    }
    let first = ne[0].to_ascii_lowercase();
    for start in 0..=h.len() - n {
        if h[start].to_ascii_lowercase() != first {
            continue;
        }
        if h[start..start + n]
            .iter()
            .zip(ne)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            return true;
        }
    }
    false
}

pub(crate) fn class_matches_exclude(class_name: &str, exclude_list: &[String]) -> bool {
    if class_name.is_empty() {
        return false;
    }
    if class_name.eq_ignore_ascii_case("flameshot") {
        return true;
    }
    exclude_list
        .iter()
        .any(|ex| ex.eq_ignore_ascii_case(class_name))
}

/// Whether windows of `class_name` skip every open/close effect: fade,
/// scale animation, open ripple, close particles. `behavior.fade_exclude`
/// holds the classes; the default is the input-method popups, which fcitx
/// and ibus unmap and remap on every keystroke.
pub(crate) fn skips_open_close_effects(class_name: &str, fade_exclude: &[String]) -> bool {
    // The shell animates its own content inside a fixed surface. An outer
    // scale would move targets away from the pointer and retain a ghost on
    // hide, even when the shell has been asked to disappear immediately.
    class_name.eq_ignore_ascii_case("JwmEdgeShell")
        // A dismissed local invitation must never survive as a fade or
        // particle texture when the next desktop frame is shared.
        || class_name.eq_ignore_ascii_case("jwm-remote-hub")
        || class_name.eq_ignore_ascii_case("JwmRemoteHub")
        || class_name.eq_ignore_ascii_case("jwm-remote-display-menu")
        || super::border_style::is_desktop_clock(class_name)
        || class_matches_exclude(class_name, fade_exclude)
}

pub(crate) fn class_matches_pattern_exclude(class_name: &str, exclude_list: &[String]) -> bool {
    if class_name.is_empty() {
        return false;
    }
    if contains_ignore_case(class_name, "flameshot") {
        return true;
    }
    exclude_list
        .iter()
        .any(|pattern| contains_ignore_case(class_name, pattern))
}

pub(crate) fn parse_opacity_rules(rules: &[String]) -> Vec<OpacityRule> {
    rules
        .iter()
        .filter_map(|rule| {
            let (pct_str, class_name) = rule.split_once(':')?;
            let pct = pct_str
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|n| n.is_finite())?;
            Some(OpacityRule {
                opacity: (pct / 100.0).clamp(0.0, 1.0),
                class_name: class_name.trim().to_string(),
            })
        })
        .collect()
}

pub(crate) fn parse_corner_radius_rules(rules: &[String]) -> Vec<CornerRadiusRule> {
    rules
        .iter()
        .filter_map(|rule| {
            let (radius_str, class_name) = rule.split_once(':')?;
            let radius = radius_str
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|n| n.is_finite())?;
            Some(CornerRadiusRule {
                radius: radius.max(0.0),
                class_name: class_name.trim().to_string(),
            })
        })
        .collect()
}

pub(crate) fn parse_scale_rules(rules: &[String]) -> Vec<ScaleRule> {
    parse_scale_rules_with_bounds(rules, 0.1, 2.0)
}

pub(crate) fn parse_scale_rules_with_bounds(
    rules: &[String],
    min_scale: f32,
    max_scale: f32,
) -> Vec<ScaleRule> {
    rules
        .iter()
        .filter_map(|rule| {
            let (pct_str, class_name) = rule.split_once(':')?;
            let pct = pct_str
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|n| n.is_finite())?;
            Some(ScaleRule {
                scale: (pct / 100.0).clamp(min_scale, max_scale),
                class_name: class_name.trim().to_string(),
            })
        })
        .collect()
}

pub(crate) fn opacity_rule_for_class(rules: &[OpacityRule], class_name: &str) -> Option<f32> {
    if class_name.is_empty() {
        return None;
    }
    rules
        .iter()
        .find(|rule| rule.class_name.eq_ignore_ascii_case(class_name))
        .map(|rule| rule.opacity)
}

pub(crate) fn opacity_rule_for_pattern(rules: &[OpacityRule], class_name: &str) -> Option<f32> {
    rules
        .iter()
        .find(|rule| contains_ignore_case(class_name, &rule.class_name))
        .map(|rule| rule.opacity)
}

pub(crate) fn corner_radius_rule_for_class(
    rules: &[CornerRadiusRule],
    class_name: &str,
) -> Option<f32> {
    if class_name.is_empty() {
        return None;
    }
    rules
        .iter()
        .find(|rule| rule.class_name.eq_ignore_ascii_case(class_name))
        .map(|rule| rule.radius)
}

pub(crate) fn corner_radius_rule_for_pattern(
    rules: &[CornerRadiusRule],
    class_name: &str,
) -> Option<f32> {
    rules
        .iter()
        .find(|rule| contains_ignore_case(class_name, &rule.class_name))
        .map(|rule| rule.radius)
}

pub(crate) fn scale_rule_for_class(rules: &[ScaleRule], class_name: &str) -> Option<f32> {
    if class_name.is_empty() {
        return None;
    }
    rules
        .iter()
        .find(|rule| rule.class_name.eq_ignore_ascii_case(class_name))
        .map(|rule| rule.scale)
}

pub(crate) fn scale_rule_for_pattern(rules: &[ScaleRule], class_name: &str) -> Option<f32> {
    rules
        .iter()
        .find(|rule| contains_ignore_case(class_name, &rule.class_name))
        .map(|rule| rule.scale)
}

pub(crate) fn parse_blur_strength_by_hz(config_str: &str) -> Vec<(u32, u32)> {
    // Shipped configurations include fractional strengths. The GL chain
    // uses whole levels, so truncate toward zero as on native X11.
    let mut result: Vec<_> = config_str
        .split(',')
        .filter_map(|pair| {
            let (hz, strength) = pair.split_once(':')?;
            let hz = hz.trim().parse::<u32>().ok()?;
            let strength = strength.trim().parse::<f32>().ok()?;
            (hz > 0 && strength.is_finite() && strength >= 0.).then_some((hz, strength as u32))
        })
        .collect();
    result.sort_by_key(|p| p.0);
    result
}

pub(crate) fn blur_strength_for_hz(blur_strength_by_hz: &[(u32, u32)], hz: u32) -> Option<u32> {
    if blur_strength_by_hz.is_empty() {
        return None;
    }
    for (i, &(config_hz, strength)) in blur_strength_by_hz.iter().enumerate() {
        if config_hz == hz {
            return Some(strength);
        }
        if config_hz > hz {
            return Some(if i > 0 {
                blur_strength_by_hz[i - 1].1
            } else {
                strength
            });
        }
    }
    blur_strength_by_hz.last().map(|p| p.1)
}

pub(crate) fn parse_blur_quality_by_monitor(config_str: &str) -> HashMap<u32, BlurQuality> {
    const NAMES: [&str; 5] = ["primary", "secondary", "tertiary", "quaternary", "quinary"];
    config_str
        .split(',')
        .filter_map(|pair| {
            let (name, quality) = pair.split_once(':')?;
            let name = name.trim();
            let idx = NAMES
                .iter()
                .position(|n| n.eq_ignore_ascii_case(name))
                .map(|slot| slot as u32)
                .or_else(|| name.parse().ok())?;
            let quality = match quality.trim().to_ascii_lowercase().as_str() {
                "full" => BlurQuality::Full,
                "reduced" => BlurQuality::Reduced,
                "minimal" => BlurQuality::Minimal,
                _ => return None,
            };
            Some((idx, quality))
        })
        .collect()
}

/// Aggregate per-window displacement, in pixels since the previous frame, at
/// which the temporal blur drops its history entirely.
pub(crate) const TEMPORAL_MIX_MOTION_SPAN_PX: f32 = 12.0;

/// The same span while a frosted status bar is on screen. The bar's frost runs
/// the chrome's deep Kawase chain, whose smear lasts visibly longer than a
/// window frost's, so its history has to go sooner.
pub(crate) const TEMPORAL_MIX_MOTION_SPAN_PX_FROSTED_BAR: f32 = 8.0;

/// Ceiling on the mix while a frosted status bar's backdrop changed *in place*.
///
/// In-place change is the case window displacement cannot see: a video or
/// animated wallpaper, or a media client repainting under the bar, moves every
/// pixel of the backdrop while every window stays exactly where it was. The
/// frame is a cache miss either way, so the blur is refiltered — but mixing
/// four fifths of the previous blur back into it turns the bar into a smear of
/// the last dozen video frames. A ceiling low enough that history decays within
/// a couple of frames keeps the shimmer suppression without the ghost.
pub(crate) const TEMPORAL_MIX_CONTENT_CEILING_FROSTED_BAR: f32 = 0.3;

/// How much of the previous frame's blur to mix into this frame's.
///
/// `base` is the configured `behavior.blur_temporal_mix_ratio`, which is what a
/// still desktop gets: with nothing moving and nothing repainting, history and
/// present are the same picture, and mixing them is pure shimmer suppression at
/// no cost in fidelity. Everything below only ever takes ratio *away*, so a
/// static desktop is never charged for the motion cases.
///
/// `total_displacement_px` is the aggregate distance every window in the scene
/// moved since the previous frame; it attenuates the mix linearly to zero over
/// one of the spans above. X11 passes zero: its per-consumer below-scene hash
/// already refuses the mix outright on any geometry change, so displacement
/// never reaches this decision there.
///
/// `backdrop_content_dirty` is the in-place case
/// ([`TEMPORAL_MIX_CONTENT_CEILING_FROSTED_BAR`]).
pub(crate) fn temporal_mix_ratio(
    base: f32,
    total_displacement_px: u64,
    status_bar_frosted: bool,
    backdrop_content_dirty: bool,
) -> f32 {
    let base = if base.is_finite() {
        base.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let span = if status_bar_frosted {
        TEMPORAL_MIX_MOTION_SPAN_PX_FROSTED_BAR
    } else {
        TEMPORAL_MIX_MOTION_SPAN_PX
    };
    let attenuation = (total_displacement_px as f32 / span).min(1.0);
    let mut ratio = base * (1.0 - attenuation);
    if status_bar_frosted && backdrop_content_dirty {
        ratio = ratio.min(TEMPORAL_MIX_CONTENT_CEILING_FROSTED_BAR);
    }
    ratio.clamp(0.0, 1.0)
}

pub(crate) fn monitor_id_by_overlap(
    monitors: &[(u32, i32, i32, u32, u32)],
    x: i32,
    y: i32,
    w: u32,
    h: u32,
) -> Option<u32> {
    monitor_for_rectangles(monitors.iter().copied(), x, y, w, h)
}

/// Accept either backend's output metadata without allocating a second list.
/// The first maximal area wins a tie. Zero-area windows use their center.
pub(crate) fn monitor_for_rectangles(
    monitors: impl Iterator<Item = (u32, i32, i32, u32, u32)>,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
) -> Option<u32> {
    let (x, y) = (i64::from(x), i64::from(y));
    let wx2 = x + i64::from(w);
    let wy2 = y + i64::from(h);
    let mut best: Option<(u32, u128)> = None;
    let mut center = None;
    let cx = x + i64::from(w) / 2;
    let cy = y + i64::from(h) / 2;
    for (id, mx, my, mw, mh) in monitors {
        let (mx, my) = (i64::from(mx), i64::from(my));
        let mx2 = mx + i64::from(mw);
        let my2 = my + i64::from(mh);
        if center.is_none() && cx >= mx && cx < mx2 && cy >= my && cy < my2 {
            center = Some(id);
        }
        let ix = (wx2.min(mx2) - x.max(mx)).max(0) as u128;
        let iy = (wy2.min(my2) - y.max(my)).max(0) as u128;
        let area = ix * iy;
        if area > 0 && best.map_or(true, |(_, ba)| area > ba) {
            best = Some((id, area));
        }
    }
    best.map(|(id, _)| id).or(center)
}

#[cfg(test)]
mod tests {
    use super::{
        TEMPORAL_MIX_CONTENT_CEILING_FROSTED_BAR, TEMPORAL_MIX_MOTION_SPAN_PX,
        TEMPORAL_MIX_MOTION_SPAN_PX_FROSTED_BAR, blur_draw_rect, monitor_id_by_overlap,
        temporal_mix_ratio, use_client_alpha,
    };

    #[test]
    fn remote_dialogs_and_menus_retire_immediately_without_affecting_viewers() {
        for name in ["jwm-remote-hub", "JwmRemoteHub", "jwm-remote-display-menu"] {
            assert!(super::skips_open_close_effects(name, &[]));
        }
        for name in ["jwm-remote-desktop", "JwmRemote", "other-jwm-remote-hub"] {
            assert!(!super::skips_open_close_effects(name, &[]));
        }
    }

    #[test]
    fn blur_tables_resolve_fractional_strengths_and_reject_bad_overrides() {
        use super::{
            BlurQuality::*, blur_levels_for_quality, blur_strength_for_hz,
            parse_blur_quality_by_monitor, parse_blur_strength_by_hz,
        };
        let table =
            parse_blur_strength_by_hz("120:3.5,60:2,75:2.5,144:4,0:1,222:NaN,123:bad,169:-2");
        assert_eq!(table, [(60, 2), (75, 2), (120, 3), (144, 4)]);
        assert_eq!(blur_strength_for_hz(&table, 123), Some(3));
        let map = parse_blur_quality_by_monitor(
            "primary:Reduced,1:minimal,quinary:Full,typo:Full,primary:typo",
        );
        assert_eq!(map.len(), 3);
        assert_eq!(map[&0], Reduced);
        assert_eq!(map[&1], Minimal);
        assert_eq!(map[&4], Full);
        assert_eq!(blur_levels_for_quality(0, Full, 6), 1);
        assert_eq!(blur_levels_for_quality(8, Reduced, 6), 3);
        assert_eq!(blur_levels_for_quality(4, Minimal, 6), 1);
        assert_eq!(blur_levels_for_quality(4, Full, 0), 0);
    }

    #[test]
    fn alpha_detection_respects_masks_and_buffer_format() {
        assert!(use_client_alpha(true, true, false));
        assert!(!use_client_alpha(true, false, false));
        assert!(use_client_alpha(true, false, true));
        assert!(!use_client_alpha(false, true, true));
    }

    #[test]
    fn blur_draw_rect_crops_only_opaque_frames_and_rejects_empty_bounds() {
        let draw = (-5.5, 7., 100., 64.);
        let frame = [3, 5, 8, 1];
        assert_eq!(
            blur_draw_rect(draw, true, false, frame),
            Some((-2.5, 15., 92., 55.))
        );
        assert_eq!(blur_draw_rect(draw, false, false, frame), Some(draw));
        assert_eq!(blur_draw_rect(draw, true, true, frame), Some(draw));
        assert_eq!(blur_draw_rect(draw, true, false, [0, 0, 32, 32]), None);
        assert_eq!(blur_draw_rect(draw, true, false, [u32::MAX, 1, 1, 1]), None);
    }

    /// The whole point of the temporal mix is a motionless desktop, so nothing
    /// the frosted-bar tightening adds may cost that case any stabilization.
    #[test]
    fn a_still_desktop_keeps_the_configured_mix_whatever_is_frosted() {
        for &frosted in &[false, true] {
            assert!((temporal_mix_ratio(0.8, 0, frosted, false) - 0.8).abs() < 1e-6);
        }
    }

    /// A frosted bar's frost runs the deep chrome chain, so its history has to
    /// be dropped over a shorter run of motion than a window frost's.
    #[test]
    fn a_frosted_bar_drops_its_history_sooner_than_a_window_frost() {
        assert!(TEMPORAL_MIX_MOTION_SPAN_PX_FROSTED_BAR < TEMPORAL_MIX_MOTION_SPAN_PX);
        let bar = temporal_mix_ratio(0.8, 6, true, false);
        let window = temporal_mix_ratio(0.8, 6, false, false);
        assert!(
            bar < window,
            "6px of motion left the bar at {bar} and a window at {window}"
        );
        // Both still reach zero, and neither goes negative past its span.
        assert_eq!(
            temporal_mix_ratio(
                0.8,
                TEMPORAL_MIX_MOTION_SPAN_PX_FROSTED_BAR as u64,
                true,
                false
            ),
            0.0
        );
        assert_eq!(temporal_mix_ratio(0.8, 4_000, true, false), 0.0);
        assert_eq!(temporal_mix_ratio(0.8, 4_000, false, false), 0.0);
    }

    /// A video wallpaper moves every pixel of the backdrop with every window
    /// standing still, so displacement sees nothing. The bar's frost has to
    /// stop holding a dozen frames of it anyway.
    #[test]
    fn in_place_backdrop_change_caps_a_frosted_bars_history() {
        let ghosting = temporal_mix_ratio(0.8, 0, true, true);
        assert!(
            ghosting <= TEMPORAL_MIX_CONTENT_CEILING_FROSTED_BAR,
            "a repainting backdrop left the bar mixing {ghosting} of its history"
        );
        assert!(TEMPORAL_MIX_CONTENT_CEILING_FROSTED_BAR < 0.8);
        // Only the bar's frost is tightened: a client's own backdrop blur keeps
        // the configured ratio, which is what it was tuned against.
        assert!((temporal_mix_ratio(0.8, 0, false, true) - 0.8).abs() < 1e-6);
        // The ceiling is a ceiling, not a floor: motion still wins.
        assert_eq!(temporal_mix_ratio(0.8, 100, true, true), 0.0);
        // And a configured ratio already under it passes through.
        assert!((temporal_mix_ratio(0.1, 0, true, true) - 0.1).abs() < 1e-6);
    }

    /// The ratio is a shader uniform, so a nonsense config must not reach it.
    #[test]
    fn the_mix_ratio_stays_a_ratio() {
        assert_eq!(temporal_mix_ratio(4.0, 0, false, false), 1.0);
        assert_eq!(temporal_mix_ratio(-1.0, 0, false, false), 0.0);
        assert_eq!(temporal_mix_ratio(f32::NAN, 0, true, true), 0.0);
    }

    #[test]
    fn monitor_overlap_prefers_the_largest_area_and_keeps_ties_stable() {
        let monitors = [(1, 0, 0, 100, 100), (2, 100, 0, 200, 100)];
        assert_eq!(monitor_id_by_overlap(&monitors, 80, 0, 100, 100), Some(2));
        assert_eq!(monitor_id_by_overlap(&monitors, 50, 0, 100, 100), Some(1));
    }

    #[test]
    fn monitor_overlap_handles_full_width_geometry_without_overflow() {
        let monitors = [
            (7, i32::MIN, i32::MIN, u32::MAX, u32::MAX),
            (8, 0, 0, 10, 10),
        ];
        assert_eq!(
            monitor_id_by_overlap(&monitors, i32::MIN, i32::MIN, u32::MAX, u32::MAX),
            Some(7)
        );
    }

    #[test]
    fn zero_area_window_uses_an_extreme_width_center_safely() {
        let monitors = [(9, -10, -10, 20, 20)];
        assert_eq!(
            monitor_id_by_overlap(&monitors, i32::MIN, 0, u32::MAX, 0),
            Some(9)
        );
    }
}
