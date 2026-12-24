//! Backend-independent wallpaper layout helpers.

use crate::config::{BehaviorConfig, WallpaperTagConfig};

/// Picker-only identity. Never pass it to an image decoder or store it as a path.
pub(crate) const ASTRONOMY_CHOICE: &str = "jwm-effect:astronomy";
pub(crate) const SOLAR_SYSTEM_CHOICE: &str = "jwm-effect:solar-system";
pub(crate) const SCENE_CHOICES: [(&str, &str, &str); 12] = [
    (ASTRONOMY_CHOICE, "earth", "Astronomy Earth"),
    (SOLAR_SYSTEM_CHOICE, "solar-system", "Solar System 3D"),
    ("jwm-effect:moon", "moon", "Moon"),
    ("jwm-effect:sun", "sun", "Sun"),
    ("jwm-effect:mercury", "mercury", "Mercury"),
    ("jwm-effect:venus", "venus", "Venus"),
    ("jwm-effect:mars", "mars", "Mars"),
    ("jwm-effect:jupiter", "jupiter", "Jupiter"),
    ("jwm-effect:saturn", "saturn", "Saturn"),
    ("jwm-effect:uranus", "uranus", "Uranus"),
    ("jwm-effect:neptune", "neptune", "Neptune"),
    ("jwm-effect:galaxy", "galaxy", "Milky Way panorama"),
];

/// Expand a leading `~` against `home`; other paths are taken as given.
#[must_use]
pub fn expand_home(path: &str, home: &std::path::Path) -> std::path::PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if path == "~" => home.to_path_buf(),
        None => std::path::PathBuf::from(path),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum WallpaperMode {
    Fill,
    Fit,
    Stretch,
    Center,
}

/// Called only when configuration/output state is refreshed, never while
/// polling a decode. A failed request keeps its identity and visible texture,
/// but may be retried on the next refresh even when its path is unchanged.
pub(crate) fn wallpaper_request_needs_reload(
    current_path: &str,
    current_mode: WallpaperMode,
    new_path: &str,
    new_mode: WallpaperMode,
    load_failed: bool,
) -> bool {
    load_failed || current_path != new_path || current_mode != new_mode
}

/// A moved/reordered/resized output may keep an existing decode/texture when
/// its content is unchanged and its sampled pixels still meet the new target.
/// Center retains native pixels at every output size. Failed loads retry.
pub(crate) fn wallpaper_texture_reusable(
    previous: (&str, WallpaperMode, u32, u32),
    requested: (&str, WallpaperMode, u32, u32),
    load_failed: bool,
) -> bool {
    !load_failed
        && previous.0 == requested.0
        && previous.1 == requested.1
        && (requested.1 == WallpaperMode::Center
            || (requested.2 <= previous.2 && requested.3 <= previous.3))
}

/// Stable identity is independent of the dense slot used for user configuration.
/// Before the policy publishes keys (startup only), geometry is the fallback.
#[derive(Clone, Copy)]
pub(crate) struct WallpaperOutputKey<'a> {
    pub identity: Option<u64>,
    pub position: (i32, i32),
    pub image: (&'a str, WallpaperMode, u32, u32),
    pub failed: bool,
}

/// Each old owner is consumed at most once. A changed request still keeps its
/// own visible texture; only a sampling-compatible request carries its pending job along.
pub(crate) fn wallpaper_output_plan(
    previous: &[WallpaperOutputKey<'_>],
    requested: &[WallpaperOutputKey<'_>],
) -> Vec<(Option<usize>, bool)> {
    let mut used = vec![false; previous.len()];
    requested
        .iter()
        .map(|new| {
            let index = previous.iter().enumerate().position(|(i, old)| {
                !used[i]
                    && match (old.identity, new.identity) {
                        (Some(a), Some(b)) => a == b,
                        (None, None) => old.position == new.position,
                        _ => false,
                    }
            });
            let reuse = index.is_some_and(|i| {
                wallpaper_texture_reusable(previous[i].image, new.image, previous[i].failed)
            });
            if let Some(i) = index {
                used[i] = true;
            }
            (index, reuse)
        })
        .collect()
}

pub(crate) fn wallpaper_resize_needs_reload(
    path: &str,
    mode: WallpaperMode,
    old: (u32, u32),
    new: (u32, u32),
) -> bool {
    !path.is_empty() && mode != WallpaperMode::Center && (new.0 > old.0 || new.1 > old.1)
}

#[derive(Clone)]
pub(crate) struct WallpaperImageData {
    /// Shared by the bounded CPU cache and completed loads. Reusing a decoded
    /// image must not copy a full-resolution pixel buffer for every output.
    pub(crate) rgba: std::sync::Arc<[u8]>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) mode: WallpaperMode,
}

/// An output owns its previous texture until its replacement fade completes.
/// Keeping layout with the texture avoids stretching the old image when a tag
/// switch also changes Fill/Fit/Center mode.
#[derive(Clone, Copy)]
pub(crate) struct WallpaperTransition<T> {
    pub(crate) texture: T,
    pub(crate) mode: WallpaperMode,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) started: std::time::Instant,
}

impl<T> WallpaperTransition<T> {
    pub(crate) fn progress(&self, now: std::time::Instant, duration_ms: u64) -> f32 {
        wallpaper_fade(
            now.saturating_duration_since(self.started).as_secs_f32()
                / (duration_ms.max(1) as f32 / 1000.0),
        )
    }
}

/// Long-edge bound of the wallpaper picker's side-preview thumbnail, matched
/// to [`super::system_ui_panel::PREVIEW_MAX_W`] so the decode lands at very
/// nearly its drawn size. Both compositors decode through this one bound.
pub(crate) const PREVIEW_THUMB_EDGE: u32 = 480;

/// What a fresh overlay payload asks of the side preview, given the path that
/// is currently requested or decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PreviewRequest {
    /// The payload repeats the current path: keep any in-flight decode and
    /// any uploaded texture. This is what makes a re-sync cheap.
    Keep,
    /// No path in the payload (another panel, or none): drop the in-flight
    /// decode and retire the texture.
    Clear,
    /// A different path: drop the in-flight decode and texture, start over.
    Reload,
}

/// Latest-wins bookkeeping for the side preview, shared so the two
/// compositors cannot drift: a new path supersedes whatever is in flight
/// (the dropped receiver turns the superseded worker's send into a no-op),
/// and only a repeated path leaves the pipeline alone — so re-syncs of the
/// same highlight never restart a decode, and a path whose decode failed is
/// not retried until the highlight leaves and returns to it.
#[must_use]
pub(crate) fn preview_request(current_path: &str, payload: Option<&str>) -> PreviewRequest {
    let wanted = payload.unwrap_or("");
    if wanted == current_path {
        PreviewRequest::Keep
    } else if wanted.is_empty() {
        PreviewRequest::Clear
    } else {
        PreviewRequest::Reload
    }
}

/// A change of preview time supersedes a pending decode even for the same file.
pub(crate) fn timed_preview_request(
    current_path: &str,
    previous: Option<&crate::backend::api::SystemUiOverlay>,
    next: Option<&crate::backend::api::SystemUiOverlay>,
) -> PreviewRequest {
    let path = next.and_then(|ui| ui.side_preview.as_deref());
    if path.is_some()
        && previous.and_then(|ui| ui.side_preview_second)
            != next.and_then(|ui| ui.side_preview_second)
    {
        PreviewRequest::Reload
    } else {
        preview_request(current_path, path)
    }
}

pub(crate) fn parse_wallpaper_mode(s: &str) -> WallpaperMode {
    match s.to_ascii_lowercase().as_str() {
        "fit" => WallpaperMode::Fit,
        "stretch" => WallpaperMode::Stretch,
        "center" => WallpaperMode::Center,
        _ => WallpaperMode::Fill,
    }
}

pub(crate) fn compute_wallpaper_rect(
    mode: WallpaperMode,
    area: (f32, f32, f32, f32),
    img_w: u32,
    img_h: u32,
) -> (f32, f32, f32, f32) {
    let (ax, ay, aw, ah) = area;
    let iw = img_w as f32;
    let ih = img_h as f32;
    if iw <= 0.0 || ih <= 0.0 {
        return (ax, ay, aw, ah);
    }
    match mode {
        WallpaperMode::Stretch => (ax, ay, aw, ah),
        WallpaperMode::Fill => {
            let scale = (aw / iw).max(ah / ih);
            let dw = iw * scale;
            let dh = ih * scale;
            (ax + (aw - dw) * 0.5, ay + (ah - dh) * 0.5, dw, dh)
        }
        WallpaperMode::Fit => {
            let scale = (aw / iw).min(ah / ih);
            let dw = iw * scale;
            let dh = ih * scale;
            (ax + (aw - dw) * 0.5, ay + (ah - dh) * 0.5, dw, dh)
        }
        WallpaperMode::Center => (ax + (aw - iw) * 0.5, ay + (ah - ih) * 0.5, iw, ih),
    }
}

/// Resize only when it removes source pixels that cannot improve the displayed image.
/// Fill must preserve enough detail on *both* axes, whereas Fit uses the smaller
/// ratio. Center is deliberately never rescaled: it is a native-pixel crop.
pub(crate) fn prepare_wallpaper_image(
    image: image::DynamicImage,
    target_w: u32,
    target_h: u32,
    mode: WallpaperMode,
) -> image::DynamicImage {
    use image::imageops::FilterType;
    let (w, h) = (image.width(), image.height());
    if target_w == 0 || target_h == 0 || w == 0 || h == 0 {
        return image;
    }
    match mode {
        WallpaperMode::Center => image,
        WallpaperMode::Stretch => {
            let (dw, dh) = (w.min(target_w), h.min(target_h));
            if (dw, dh) == (w, h) {
                image
            } else {
                image.resize_exact(dw, dh, FilterType::Lanczos3)
            }
        }
        WallpaperMode::Fill | WallpaperMode::Fit => {
            let sx = target_w as f64 / w as f64;
            let sy = target_h as f64 / h as f64;
            let scale = if mode == WallpaperMode::Fill {
                sx.max(sy)
            } else {
                sx.min(sy)
            }
            .min(1.0);
            if scale >= 1.0 {
                return image;
            }
            // Ceil prevents Fill losing its last covering pixel through rounding.
            let dw = (w as f64 * scale).ceil().max(1.0) as u32;
            let dh = (h as f64 * scale).ceil().max(1.0) as u32;
            image.resize_exact(dw, dh, FilterType::Lanczos3)
        }
    }
}

pub(crate) fn wallpaper_fade(progress: f32) -> f32 {
    let t = progress.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[cfg(test)]
mod quality_tests {
    use super::*;
    #[test]
    fn reordered_changed_output_retains_its_owner_and_drops_only_its_pending_job() {
        let key = |id, path| WallpaperOutputKey {
            identity: Some(id),
            position: (0, 0),
            image: (path, WallpaperMode::Fill, 100, 100),
            failed: false,
        };
        let old = [key(11, "a"), key(22, "b")];
        assert_eq!(
            wallpaper_output_plan(&old, &[key(22, "b2"), key(11, "a")]),
            vec![(Some(1), false), (Some(0), true)]
        );
        assert_eq!(
            wallpaper_output_plan(&old, &[key(22, "b2")]),
            vec![(Some(1), false)]
        );
        let mut changed = key(22, "b");
        changed.image.1 = WallpaperMode::Center;
        changed.image.2 = 200;
        assert_eq!(
            wallpaper_output_plan(&old, &[changed]),
            vec![(Some(1), false)]
        );
        let mut failed = key(22, "b");
        failed.failed = true;
        assert_eq!(
            wallpaper_output_plan(&[key(11, "a"), failed], &[key(22, "b")]),
            vec![(Some(1), false)]
        );
        assert_eq!(
            wallpaper_output_plan(&old, &[key(33, "b")]),
            vec![(None, false)]
        );
        assert_eq!(
            wallpaper_output_plan(&old, &[key(11, "a"), key(11, "a")]),
            vec![(Some(0), true), (None, false)]
        );
    }
    #[test]
    fn global_resampling_only_requires_growth_and_never_changes_center_pixels() {
        assert!(wallpaper_resize_needs_reload(
            "a",
            WallpaperMode::Fit,
            (100, 100),
            (200, 100)
        ));
        assert!(!wallpaper_resize_needs_reload(
            "a",
            WallpaperMode::Center,
            (100, 100),
            (200, 200)
        ));
        assert!(!wallpaper_resize_needs_reload(
            "a",
            WallpaperMode::Fill,
            (200, 200),
            (100, 100)
        ));
        assert!(!wallpaper_resize_needs_reload(
            "",
            WallpaperMode::Fit,
            (100, 100),
            (200, 100)
        ));
    }
    #[test]
    fn texture_reuse_ignores_position_but_checks_content_size_and_failure() {
        let old = ("a.png", WallpaperMode::Fill, 1920, 1080);
        assert!(wallpaper_texture_reusable(old, old, false));
        assert!(!wallpaper_texture_reusable(old, old, true));
        for new in [
            ("b.png", WallpaperMode::Fill, 1920, 1080),
            ("a.png", WallpaperMode::Fit, 1920, 1080),
            ("a.png", WallpaperMode::Fill, 2560, 1440),
        ] {
            assert!(!wallpaper_texture_reusable(old, new, false));
        }
    }
    #[test]
    fn compatible_output_resizes_reuse_loaded_pixels_and_pending_decodes() {
        for mode in [
            WallpaperMode::Fill,
            WallpaperMode::Fit,
            WallpaperMode::Stretch,
        ] {
            let old = ("a.png", mode, 1920, 1080);
            for size in [(1920, 1080), (1280, 720), (1280, 1080), (1920, 720)] {
                let requested = ("a.png", mode, size.0, size.1);
                assert!(wallpaper_texture_reusable(old, requested, false));
                assert!(!wallpaper_texture_reusable(old, requested, true));
            }
            for size in [(1921, 1080), (1920, 1081), (1921, 720), (1280, 1081)] {
                assert!(!wallpaper_texture_reusable(
                    old,
                    ("a.png", mode, size.0, size.1),
                    false,
                ));
            }
        }
        let old = ("a.png", WallpaperMode::Center, 1920, 1080);
        for size in [(3840, 2160), (1280, 720), (3840, 720), (1280, 2160)] {
            let requested = ("a.png", WallpaperMode::Center, size.0, size.1);
            assert!(wallpaper_texture_reusable(old, requested, false));
            assert!(!wallpaper_texture_reusable(old, requested, true));
        }
        let key = |size: (u32, u32)| WallpaperOutputKey {
            identity: Some(11),
            position: (0, 0),
            image: ("a.png", WallpaperMode::Fit, size.0, size.1),
            failed: false,
        };
        assert_eq!(
            wallpaper_output_plan(&[key((1920, 1080))], &[key((1280, 720))]),
            vec![(Some(0), true)]
        );
    }

    #[test]
    fn modes_preserve_native_center_and_fill_detail() {
        for (mode, size) in [
            (WallpaperMode::Fill, (400, 100)),
            (WallpaperMode::Fit, (100, 25)),
            (WallpaperMode::Stretch, (100, 100)),
            (WallpaperMode::Center, (800, 200)),
        ] {
            let image =
                prepare_wallpaper_image(image::DynamicImage::new_rgba8(800, 200), 100, 100, mode);
            assert_eq!((image.width(), image.height()), size);
        }
    }
    #[test]
    fn smoothstep_has_exact_endpoints_and_symmetric_midpoint() {
        assert_eq!(wallpaper_fade(-1.0), 0.0);
        assert_eq!(wallpaper_fade(2.0), 1.0);
        assert_eq!(wallpaper_fade(0.5), 0.5);
        assert!(wallpaper_fade(0.1) < 0.1);
        assert!((wallpaper_fade(0.25) + wallpaper_fade(0.75) - 1.0).abs() < 1e-6);
    }
}

/// Today's manual daily choice. Date gating also protects callers that run
/// before the maintenance tick has observed midnight.
pub(crate) fn daily_picker_wallpaper_at(behavior: &BehaviorConfig, day: i32) -> Option<&str> {
    if behavior.wallpaper_rotation != "daily" || behavior.wallpaper_rotation_paths.is_empty() {
        return None;
    }
    behavior
        .wallpaper_daily_pick
        .as_ref()
        .filter(|(picked_day, _)| *picked_day == day)
        .map(|(_, path)| path.as_str())
}

/// Selection provenance determines texture ownership. Explicit image or mode
/// rules retain an independent output slot even while they equal the global
/// setting: a later global change must not discard an already loaded override
/// and replace it with a fallback while an unnecessary decode is pending or fails.
/// Before an output's first successful load, the global fallback still applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WallpaperSelection<'a> {
    pub(crate) path: &'a str,
    pub(crate) mode: &'a str,
    pub(crate) inherits_global: bool,
}

pub(crate) fn resolve_wallpaper_for_tag_at(
    behavior: &BehaviorConfig,
    monitor_idx: u32,
    active_tags: u32,
    day: i32,
) -> (&str, &str) {
    let selected = resolve_wallpaper_selection_for_tag_at(behavior, monitor_idx, active_tags, day);
    (selected.path, selected.mode)
}

/// Resolve one dense monitor slot against one sampled local civil day.
/// Daily rotation temporarily takes priority over static overrides without
/// mutating them, so turning it off restores the original selection.
pub(crate) fn resolve_wallpaper_selection_for_tag_at(
    behavior: &BehaviorConfig,
    monitor_idx: u32,
    active_tags: u32,
    day: i32,
) -> WallpaperSelection<'_> {
    let manual = daily_picker_wallpaper_at(behavior, day);
    let daily_active =
        behavior.wallpaper_rotation == "daily" && !behavior.wallpaper_rotation_paths.is_empty();
    if daily_active && manual.is_none() {
        let count = behavior.wallpaper_rotation_paths.len() as i64;
        let slot = (i64::from(day) + i64::from(monitor_idx)).rem_euclid(count) as usize;
        return WallpaperSelection {
            path: &behavior.wallpaper_rotation_paths[slot],
            mode: &behavior.wallpaper_mode,
            inherits_global: false,
        };
    }
    // A manual daily pick replaces the global fallback, preserving explicit
    // monitor/tag choices. Without a manual pick the automatic daily branch
    // above retains its existing priority over those static rules.
    let fallback = manual.unwrap_or(&behavior.wallpaper);
    let mut best: Option<&WallpaperTagConfig> = None;
    let mut best_specific = false;
    for wt in &behavior.wallpaper_tags {
        // `tag` comes straight from the config file; an index past the mask
        // width (only warned about at load) must match no tag rather than
        // overflow the shift, which panics with overflow checks and otherwise
        // wraps onto tag `tag % 32`.
        let bit = 1u32.checked_shl(wt.tag).unwrap_or(0);
        if wt.path.is_empty() || active_tags & bit == 0 {
            continue;
        }
        let specific = wt.monitor == monitor_idx as i32;
        let any = wt.monitor < 0;
        if !specific && !any {
            continue;
        }
        if best.is_none() || (specific && !best_specific) {
            best = Some(wt);
            best_specific = specific;
            if specific {
                break;
            }
        }
    }
    if let Some(wt) = best {
        let mode = if wt.mode.is_empty() {
            &behavior.wallpaper_mode
        } else {
            &wt.mode
        };
        return WallpaperSelection {
            path: &wt.path,
            mode,
            inherits_global: false,
        };
    }

    if let Some(pm) = behavior
        .wallpaper_monitors
        .iter()
        .find(|wm| wm.monitor == monitor_idx)
    {
        let path = if pm.path.is_empty() {
            fallback
        } else {
            &pm.path
        };
        let mode = if pm.mode.is_empty() {
            &behavior.wallpaper_mode
        } else {
            &pm.mode
        };
        return WallpaperSelection {
            path,
            mode,
            inherits_global: !daily_active && pm.path.is_empty() && pm.mode.is_empty(),
        };
    }
    WallpaperSelection {
        path: fallback,
        mode: &behavior.wallpaper_mode,
        inherits_global: !daily_active,
    }
}

/// Cap on a native X11 root pixmap so a bogus screen size cannot allocate
/// gigabytes on the worker that paints compositor-off wallpaper.
pub(crate) const MAX_NATIVE_ROOT_BYTES: u64 = 512 * 1024 * 1024;

/// One decoded wallpaper image, RGBA8, used as a blit source.
pub(crate) struct NativeWallpaperImage {
    pub(crate) rgba: Vec<u8>,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

/// One output's share of a native root wallpaper.
pub(crate) struct NativeMonitorBlit {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) w: u32,
    pub(crate) h: u32,
    pub(crate) image: usize,
    pub(crate) mode: WallpaperMode,
}

/// Compose a root-sized RGBA8 wallpaper the same way both compositors place
/// an image on each output: per-monitor `Fill`/`Fit`/`Stretch`/`Center` over
/// a solid letterbox.
#[must_use]
pub(crate) fn compose_native_root(
    root_w: u32,
    root_h: u32,
    fill: [u8; 3],
    images: &[NativeWallpaperImage],
    monitors: &[NativeMonitorBlit],
) -> Option<Vec<u8>> {
    let pixels = u64::from(root_w).checked_mul(u64::from(root_h))?;
    let bytes = pixels.checked_mul(4)?;
    if bytes == 0 || bytes > MAX_NATIVE_ROOT_BYTES {
        return None;
    }
    let stride = root_w as usize * 4;
    let mut canvas = vec![0u8; bytes as usize];
    for pixel in canvas.chunks_exact_mut(4) {
        pixel[0] = fill[0];
        pixel[1] = fill[1];
        pixel[2] = fill[2];
        pixel[3] = 255;
    }
    for monitor in monitors {
        let Some(image) = images.get(monitor.image) else {
            continue;
        };
        if image.width == 0
            || image.height == 0
            || image.rgba.len() < image.width as usize * image.height as usize * 4
        {
            continue;
        }
        let dest = compute_wallpaper_rect(
            monitor.mode,
            (
                monitor.x as f32,
                monitor.y as f32,
                monitor.w as f32,
                monitor.h as f32,
            ),
            image.width,
            image.height,
        );
        blit_nearest(&mut canvas, stride, root_w, root_h, image, dest, monitor);
    }
    Some(canvas)
}

/// Copy tightly packed RGBA8 onto a root-sized canvas at `(dx, dy)`, clipping
/// to the canvas and the assigned output rectangle. Used after a high-quality resize so compositor-off wallpaper
/// is not nearest-neighbour sampled from the original photo.
pub(crate) fn blit_rgba_clipped(
    canvas: &mut [u8],
    root_w: u32,
    root_h: u32,
    rgba: &[u8],
    src_w: u32,
    src_h: u32,
    dx: i32,
    dy: i32,
    clip: (i32, i32, u32, u32),
) {
    if src_w == 0 || src_h == 0 {
        return;
    }
    let dst_stride = root_w as usize * 4;
    let src_stride = src_w as usize * 4;
    if canvas.len() < dst_stride.saturating_mul(root_h as usize)
        || rgba.len() < src_stride.saturating_mul(src_h as usize)
    {
        return;
    }
    // Crop before iterating, including monitors partly outside the root.
    // Wide intermediates prevent signed/unsigned edge arithmetic wrapping.
    let (cx, cy, cw, ch) = clip;
    let left = i64::from(dx).max(i64::from(cx)).max(0);
    let top = i64::from(dy).max(i64::from(cy)).max(0);
    let right = (i64::from(dx) + i64::from(src_w))
        .min(i64::from(cx) + i64::from(cw))
        .min(i64::from(root_w));
    let bottom = (i64::from(dy) + i64::from(src_h))
        .min(i64::from(cy) + i64::from(ch))
        .min(i64::from(root_h));
    for dest_y in top..bottom {
        for dest_x in left..right {
            let src = (dest_y - i64::from(dy)) as usize * src_stride
                + (dest_x - i64::from(dx)) as usize * 4;
            let dst = dest_y as usize * dst_stride + dest_x as usize * 4;
            let alpha = rgba[src + 3];
            if alpha == 0 {
                continue;
            }
            if alpha == 255 {
                canvas[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
                continue;
            }
            let inv = 255 - alpha as u16;
            for channel in 0..3 {
                let over = rgba[src + channel] as u16 * alpha as u16;
                let under = canvas[dst + channel] as u16 * inv;
                canvas[dst + channel] = ((over + under + 127) / 255) as u8;
            }
            canvas[dst + 3] = 255;
        }
    }
}

fn blit_nearest(
    canvas: &mut [u8],
    stride: usize,
    root_w: u32,
    root_h: u32,
    image: &NativeWallpaperImage,
    dest: (f32, f32, f32, f32),
    monitor: &NativeMonitorBlit,
) {
    let (dx, dy, dw, dh) = dest;
    if !dx.is_finite() || !dy.is_finite() || !dw.is_finite() || !dh.is_finite() {
        return;
    }
    if dw <= 0.0 || dh <= 0.0 {
        return;
    }
    let left = dx.floor() as i32;
    let top = dy.floor() as i32;
    let right = (dx + dw).ceil() as i32;
    let bottom = (dy + dh).ceil() as i32;
    let clip_left = i64::from(left).max(i64::from(monitor.x)).max(0);
    let clip_top = i64::from(top).max(i64::from(monitor.y)).max(0);
    let clip_right = i64::from(right)
        .min(i64::from(monitor.x) + i64::from(monitor.w))
        .min(i64::from(root_w));
    let clip_bottom = i64::from(bottom)
        .min(i64::from(monitor.y) + i64::from(monitor.h))
        .min(i64::from(root_h));
    if clip_left >= clip_right || clip_top >= clip_bottom {
        return;
    }
    let src_w = image.width as f32;
    let src_h = image.height as f32;
    for y in clip_top..clip_bottom {
        let v = ((y as f32 + 0.5 - dy) / dh).clamp(0.0, 1.0 - f32::EPSILON);
        let src_y = (v * src_h).floor() as u32;
        let src_y = src_y.min(image.height - 1) as usize;
        for x in clip_left..clip_right {
            let u = ((x as f32 + 0.5 - dx) / dw).clamp(0.0, 1.0 - f32::EPSILON);
            let src_x = (u * src_w).floor() as u32;
            let src_x = src_x.min(image.width - 1) as usize;
            let src = (src_y * image.width as usize + src_x) * 4;
            let dst = y as usize * stride + x as usize * 4;
            canvas[dst..dst + 4].copy_from_slice(&image.rgba[src..src + 4]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        NativeMonitorBlit, NativeWallpaperImage, PreviewRequest, WallpaperMode, blit_rgba_clipped,
        compose_native_root, preview_request, resolve_wallpaper_for_tag_at,
    };
    use crate::config::{BehaviorConfig, Config, WallpaperMonitorConfig, WallpaperTagConfig};

    fn behavior_with_tags(tags: &[(u32, &str)]) -> BehaviorConfig {
        let mut behavior = Config::default().behavior().clone();
        behavior.wallpaper = "/walls/global.png".to_string();
        behavior.wallpaper_mode = "fill".to_string();
        behavior.wallpaper_monitors.clear();
        behavior.wallpaper_tags = tags
            .iter()
            .map(|&(tag, path)| WallpaperTagConfig {
                tag,
                monitor: -1,
                path: path.to_string(),
                mode: String::new(),
            })
            .collect();
        behavior
    }

    #[test]
    fn an_explicit_equal_global_image_keeps_its_independent_owner() {
        use super::{
            WallpaperOutputKey, resolve_wallpaper_selection_for_tag_at, wallpaper_output_plan,
        };
        let mut behavior = behavior_with_tags(&[]);
        behavior.wallpaper_monitors = vec![WallpaperMonitorConfig {
            monitor: 0,
            path: behavior.wallpaper.clone(),
            mode: String::new(),
        }];
        let before = resolve_wallpaper_selection_for_tag_at(&behavior, 0, 1, 0);
        assert!(!before.inherits_global);
        let retained_path = before.path.to_owned();
        let retained_mode = super::parse_wallpaper_mode(before.mode);
        behavior.wallpaper = "/walls/new-global.png".into();
        let after = resolve_wallpaper_selection_for_tag_at(&behavior, 0, 1, 0);
        assert!(!after.inherits_global);
        assert_eq!(after.path, retained_path);
        let key = |path, mode| WallpaperOutputKey {
            identity: Some(11),
            position: (0, 0),
            image: (path, mode, 1920, 1080),
            failed: false,
        };
        // The real set_monitors methods preserve an already loaded texture
        // and any pending job on this plan. Global B cannot replace a working
        // independent A through an unnecessary decode or a failed retry.
        assert_eq!(
            wallpaper_output_plan(
                &[key(&retained_path, retained_mode)],
                &[key(after.path, super::parse_wallpaper_mode(after.mode))],
            ),
            vec![(Some(0), true)]
        );
    }

    #[test]
    fn an_explicit_equal_global_mode_keeps_its_independent_owner() {
        use super::resolve_wallpaper_selection_for_tag_at as resolve;
        let mut behavior = behavior_with_tags(&[]);
        behavior.wallpaper_monitors = vec![WallpaperMonitorConfig {
            monitor: 0,
            path: String::new(),
            mode: "fill".into(),
        }];
        assert!(!resolve(&behavior, 0, 1, 0).inherits_global);
        behavior.wallpaper_mode = "center".into();
        let selected = resolve(&behavior, 0, 1, 0);
        assert_eq!(selected.mode, "fill");
        assert!(!selected.inherits_global);
    }

    #[test]
    fn only_truly_inherited_monitor_fields_share_the_global_texture() {
        use super::resolve_wallpaper_selection_for_tag_at as resolve;
        let mut behavior = behavior_with_tags(&[]);
        assert!(resolve(&behavior, 0, 1, 0).inherits_global);
        behavior.wallpaper_monitors = vec![WallpaperMonitorConfig {
            monitor: 0,
            path: String::new(),
            mode: String::new(),
        }];
        assert!(resolve(&behavior, 0, 1, 0).inherits_global);
        behavior.wallpaper = "/walls/changed.png".into();
        behavior.wallpaper_mode = "fit".into();
        let selected = resolve(&behavior, 0, 1, 0);
        assert_eq!(
            (selected.path, selected.mode),
            ("/walls/changed.png", "fit")
        );
        assert!(selected.inherits_global);
    }

    #[test]
    fn explicit_tag_selection_preserves_precedence_and_texture_ownership() {
        use super::resolve_wallpaper_selection_for_tag_at as resolve;
        let mut behavior = behavior_with_tags(&[(0, "/walls/any.png")]);
        behavior.wallpaper_tags.push(WallpaperTagConfig {
            tag: 0,
            monitor: 1,
            path: behavior.wallpaper.clone(),
            mode: String::new(),
        });
        behavior.wallpaper_monitors = vec![WallpaperMonitorConfig {
            monitor: 1,
            path: "/walls/monitor.png".into(),
            mode: "fit".into(),
        }];
        let selected = resolve(&behavior, 1, 1, 0);
        assert_eq!(selected.path, behavior.wallpaper);
        assert!(!selected.inherits_global);
        assert_eq!(resolve(&behavior, 0, 1, 0).path, "/walls/any.png");
        assert_eq!(resolve(&behavior, 1, 2, 0).path, "/walls/monitor.png");
        assert!(resolve(&behavior, 0, 2, 0).inherits_global);
        behavior.wallpaper_tags[0].path.clear();
        assert!(resolve(&behavior, 0, 1, 0).inherits_global);
    }

    #[test]
    fn daily_and_manual_selections_never_alias_the_static_global_texture() {
        use super::resolve_wallpaper_selection_for_tag_at as resolve;
        let mut behavior = behavior_with_tags(&[(0, "/walls/tag.png")]);
        behavior.wallpaper_rotation = "daily".into();
        behavior.wallpaper_rotation_paths = vec![behavior.wallpaper.clone()];
        let automatic = resolve(&behavior, 0, 1, 100);
        assert_eq!(automatic.path, behavior.wallpaper);
        assert!(!automatic.inherits_global);
        behavior.wallpaper_daily_pick = Some((100, "/walls/picked.png".into()));
        assert_eq!(resolve(&behavior, 0, 1, 100).path, "/walls/tag.png");
        let manual = resolve(&behavior, 0, 2, 100);
        assert_eq!(manual.path, "/walls/picked.png");
        assert!(!manual.inherits_global);
        assert_eq!(resolve(&behavior, 0, 1, 101).path, behavior.wallpaper);
        behavior.wallpaper_rotation = "off".into();
        assert!(resolve(&behavior, 0, 2, 101).inherits_global);
        assert_eq!(resolve(&behavior, 0, 1, 101).path, "/walls/tag.png");
        behavior.wallpaper_rotation = "daily".into();
        behavior.wallpaper_rotation_paths.clear();
        let inactive = resolve(&behavior, 0, 2, 100);
        assert!(inactive.inherits_global);
        assert_eq!(inactive.path, behavior.wallpaper);
    }

    #[test]
    fn wallpaper_failed_refresh_gate_preserves_identity_and_normal_deduplication() {
        use super::{WallpaperMode::Fill, wallpaper_request_needs_reload as reload};
        // The same gate drives global and monitor slots on both backends.
        for path in ["daily.png", "monitor.png", "tag.png"] {
            assert!(reload(path, Fill, path, Fill, true));
            assert!(!reload(path, Fill, path, Fill, false));
            assert!(reload(path, Fill, "", Fill, true));
            assert!(reload(path, Fill, "next.png", Fill, true));
        }
    }

    #[test]
    fn daily_wallpapers_are_distinct_and_repeat_after_the_catalog_cycle() {
        let mut behavior = behavior_with_tags(&[]);
        behavior.wallpaper_rotation = "daily".into();
        behavior.wallpaper_rotation_paths =
            (0..14).map(|i| format!("/walls/day-{i}.png")).collect();
        for day in [i32::MIN, -15, -1, 0, 1, i32::MAX] {
            let paths: std::collections::HashSet<_> = (0..14)
                .map(|slot| resolve_wallpaper_for_tag_at(&behavior, slot, 1, day).0)
                .collect();
            assert_eq!(paths.len(), 14);
            if day <= i32::MAX - 14 {
                for slot in 0..14 {
                    assert_eq!(
                        resolve_wallpaper_for_tag_at(&behavior, slot, 1, day),
                        resolve_wallpaper_for_tag_at(&behavior, slot, 1, day + 14)
                    );
                    assert_eq!(
                        resolve_wallpaper_for_tag_at(&behavior, slot, 1, day + 1),
                        resolve_wallpaper_for_tag_at(&behavior, (slot + 1) % 14, 1, day)
                    );
                }
            }
        }
    }

    #[test]
    fn daily_calendar_boundaries_advance_one_image() {
        use chrono::{Datelike, NaiveDate};
        let mut behavior = behavior_with_tags(&[]);
        behavior.wallpaper_rotation = "daily".into();
        behavior.wallpaper_rotation_paths =
            (0..14).map(|i| format!("/walls/day-{i}.png")).collect();
        for (before, after) in [
            ((2026, 12, 31), (2027, 1, 1)),
            ((2028, 2, 28), (2028, 2, 29)),
            ((2028, 2, 29), (2028, 3, 1)),
        ] {
            let day = |(y, m, d)| NaiveDate::from_ymd_opt(y, m, d).unwrap().num_days_from_ce();
            assert_eq!(day(after), day(before) + 1);
            assert_eq!(
                resolve_wallpaper_for_tag_at(&behavior, 0, 1, day(after)),
                resolve_wallpaper_for_tag_at(&behavior, 1, 1, day(before))
            );
        }
    }

    #[test]
    fn turning_daily_off_restores_static_tag_and_monitor_overrides() {
        let mut behavior = behavior_with_tags(&[(0, "/walls/tag.png")]);
        behavior.wallpaper_monitors = vec![WallpaperMonitorConfig {
            monitor: 1,
            path: "/walls/monitor.png".into(),
            mode: "fit".into(),
        }];
        behavior.wallpaper_rotation_paths =
            vec!["/walls/daily-a.png".into(), "/walls/daily-b.png".into()];
        behavior.wallpaper_rotation = "daily".into();
        assert_eq!(
            resolve_wallpaper_for_tag_at(&behavior, 0, 1, 0),
            ("/walls/daily-a.png", "fill")
        );
        assert_eq!(
            resolve_wallpaper_for_tag_at(&behavior, 1, 1, 0),
            ("/walls/daily-b.png", "fill")
        );
        behavior.wallpaper_rotation = "off".into();
        assert_eq!(
            resolve_wallpaper_for_tag_at(&behavior, 0, 1, 0),
            ("/walls/tag.png", "fill")
        );
        assert_eq!(
            resolve_wallpaper_for_tag_at(&behavior, 1, 2, 0),
            ("/walls/monitor.png", "fit")
        );
        assert_eq!(
            resolve_wallpaper_for_tag_at(&behavior, 0, 2, 0),
            ("/walls/global.png", "fill")
        );
    }

    #[test]
    fn a_tag_wallpaper_applies_while_its_tag_is_active() {
        let behavior = behavior_with_tags(&[(1, "/walls/two.png")]);
        assert_eq!(
            resolve_wallpaper_for_tag_at(&behavior, 0, 0b10, 0),
            ("/walls/two.png", "fill")
        );
        assert_eq!(
            resolve_wallpaper_for_tag_at(&behavior, 0, 0b01, 0),
            ("/walls/global.png", "fill")
        );
    }

    #[test]
    fn an_out_of_range_tag_index_matches_no_tag() {
        // Tag 32 would alias tag 0 and tag 33 tag 1 under a wrapping shift
        // (and panic with overflow checks on); neither may win over the
        // global wallpaper, whatever tags are active.
        let behavior = behavior_with_tags(&[
            (32, "/walls/bogus-32.png"),
            (33, "/walls/bogus-33.png"),
            (u32::MAX, "/walls/bogus-max.png"),
        ]);
        for active_tags in [0b01, 0b10, u32::MAX] {
            assert_eq!(
                resolve_wallpaper_for_tag_at(&behavior, 0, active_tags, 0),
                ("/walls/global.png", "fill"),
                "{active_tags:#b}"
            );
        }
        // The highest valid bit still resolves.
        let behavior = behavior_with_tags(&[(31, "/walls/last.png")]);
        assert_eq!(
            resolve_wallpaper_for_tag_at(&behavior, 0, 1 << 31, 0).0,
            "/walls/last.png"
        );
    }

    #[test]
    fn a_repeated_path_keeps_the_in_flight_preview_decode() {
        assert_eq!(
            preview_request("/walls/a.png", Some("/walls/a.png")),
            PreviewRequest::Keep
        );
        // An empty request and an absent payload are the same nothing.
        assert_eq!(preview_request("", None), PreviewRequest::Keep);
        assert_eq!(preview_request("", Some("")), PreviewRequest::Keep);
    }

    #[test]
    fn a_payload_without_a_path_retires_the_preview() {
        assert_eq!(preview_request("/walls/a.png", None), PreviewRequest::Clear);
        assert_eq!(
            preview_request("/walls/a.png", Some("")),
            PreviewRequest::Clear
        );
    }

    #[test]
    fn a_new_path_supersedes_the_in_flight_preview_decode() {
        assert_eq!(
            preview_request("/walls/a.png", Some("/walls/b.png")),
            PreviewRequest::Reload
        );
        assert_eq!(
            preview_request("", Some("/walls/b.png")),
            PreviewRequest::Reload
        );
    }

    #[test]
    fn native_root_stretch_covers_the_output_and_leaves_the_letterbox() {
        let image = NativeWallpaperImage {
            rgba: vec![255, 0, 0, 255, 0, 255, 0, 255],
            width: 2,
            height: 1,
        };
        let canvas = compose_native_root(
            4,
            2,
            [0, 0, 255],
            &[image],
            &[NativeMonitorBlit {
                x: 0,
                y: 0,
                w: 2,
                h: 2,
                image: 0,
                mode: WallpaperMode::Stretch,
            }],
        )
        .expect("tiny canvas");
        // Left output is the stretched image; the unused right half keeps the fill.
        assert_eq!(&canvas[0..4], &[255, 0, 0, 255]);
        assert_eq!(&canvas[8..12], &[0, 0, 255, 255]);
        assert_eq!(&canvas[16..20], &[255, 0, 0, 255]);
    }

    #[test]
    fn native_root_refuses_an_empty_or_oversized_canvas() {
        let image = NativeWallpaperImage {
            rgba: vec![255, 255, 255, 255],
            width: 1,
            height: 1,
        };
        let slot = NativeMonitorBlit {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
            image: 0,
            mode: WallpaperMode::Fill,
        };
        assert!(compose_native_root(0, 1, [0, 0, 0], &[image], &[slot]).is_none());
    }

    #[test]
    fn blit_rgba_clipped_copies_inside_the_canvas_and_ignores_overflow() {
        let mut canvas = vec![0u8; 2 * 2 * 4];
        blit_rgba_clipped(&mut canvas, 2, 2, &[9, 8, 7, 255], 1, 1, 1, 1, (0, 0, 2, 2));
        assert_eq!(&canvas[12..16], &[9, 8, 7, 255]);
        blit_rgba_clipped(
            &mut canvas,
            2,
            2,
            &[1, 2, 3, 255],
            1,
            1,
            -1,
            0,
            (0, 0, 2, 2),
        );
        assert_eq!(&canvas[0..4], &[0, 0, 0, 0]);
    }

    #[test]
    fn blit_rgba_clipped_blends_translucent_pixels_over_the_letterbox() {
        let mut canvas = vec![0, 0, 0, 255];
        blit_rgba_clipped(
            &mut canvas,
            1,
            1,
            &[255, 0, 0, 128],
            1,
            1,
            0,
            0,
            (0, 0, 1, 1),
        );
        assert_eq!(canvas[0], 128);
        assert_eq!(canvas[3], 255);
    }
    #[test]
    fn fill_and_center_never_overpaint_the_adjacent_monitor() {
        for mode in [WallpaperMode::Fill, WallpaperMode::Center] {
            let images = [
                NativeWallpaperImage {
                    rgba: [255, 0, 0, 255].repeat(4),
                    width: 2,
                    height: 2,
                },
                NativeWallpaperImage {
                    rgba: [0, 0, 255, 255].repeat(8),
                    width: 4,
                    height: 2,
                },
            ];
            let monitors = [
                NativeMonitorBlit {
                    x: 0,
                    y: 0,
                    w: 2,
                    h: 2,
                    image: 0,
                    mode,
                },
                NativeMonitorBlit {
                    x: 2,
                    y: 0,
                    w: 2,
                    h: 2,
                    image: 1,
                    mode,
                },
            ];
            let canvas = compose_native_root(4, 2, [0, 0, 0], &images, &monitors).unwrap();
            for y in 0..2 {
                for x in 0..4 {
                    let at = (y * 4 + x) * 4;
                    assert_eq!(
                        &canvas[at..at + 4],
                        if x < 2 {
                            &[255, 0, 0, 255]
                        } else {
                            &[0, 0, 255, 255]
                        },
                        "mode={mode:?},x={x},y={y}"
                    );
                }
            }
        }
    }

    #[test]
    fn resized_blit_intersects_monitor_source_and_root_rectangles() {
        let source = [7, 8, 9, 255].repeat(8);
        for (dx, dy, clip) in [
            (1, 0, (2, 0, 2, 2)),
            (-1, -1, (-1, -1, 2, 3)),
            (2, 0, (3, 0, 9, 9)),
            (0, 0, (0, 0, 0, 2)),
            (0, 0, (1, 0, 2, 2)),
            (0, 0, (i32::MAX, i32::MAX, u32::MAX, u32::MAX)),
        ] {
            let mut canvas = [255, 0, 0, 255].repeat(8);
            blit_rgba_clipped(&mut canvas, 4, 2, &source, 4, 2, dx, dy, clip);
            for y in 0..2i64 {
                for x in 0..4i64 {
                    let in_source = x >= i64::from(dx)
                        && x < i64::from(dx) + 4
                        && y >= i64::from(dy)
                        && y < i64::from(dy) + 2;
                    let in_monitor = x >= i64::from(clip.0)
                        && x < i64::from(clip.0) + i64::from(clip.2)
                        && y >= i64::from(clip.1)
                        && y < i64::from(clip.1) + i64::from(clip.3);
                    let offset = ((y * 4 + x) * 4) as usize;
                    let expected = if in_source && in_monitor {
                        [7, 8, 9, 255]
                    } else {
                        [255, 0, 0, 255]
                    };
                    assert_eq!(
                        &canvas[offset..offset + 4],
                        &expected,
                        "{dx},{dy},{clip:?}: {x},{y}"
                    );
                }
            }
        }
    }

    #[test]
    fn overlapping_monitors_keep_the_existing_last_writer_order() {
        let images = [
            NativeWallpaperImage {
                rgba: [255, 0, 0, 255].repeat(4),
                width: 2,
                height: 2,
            },
            NativeWallpaperImage {
                rgba: [0, 0, 255, 255].repeat(4),
                width: 2,
                height: 2,
            },
        ];
        let canvas = compose_native_root(
            3,
            2,
            [0, 0, 0],
            &images,
            &[
                NativeMonitorBlit {
                    x: 0,
                    y: 0,
                    w: 2,
                    h: 2,
                    image: 0,
                    mode: WallpaperMode::Stretch,
                },
                NativeMonitorBlit {
                    x: 1,
                    y: 0,
                    w: 2,
                    h: 2,
                    image: 1,
                    mode: WallpaperMode::Stretch,
                },
            ],
        )
        .unwrap();
        assert_eq!(&canvas[0..4], &[255, 0, 0, 255]);
        assert_eq!(&canvas[4..8], &[0, 0, 255, 255]);
        assert_eq!(&canvas[8..12], &[0, 0, 255, 255]);
    }
}
