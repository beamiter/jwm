//! Asynchronous material decoders and elevation packers for Astronomy globes
//! and sky panoramas. Runs exclusively on bounded background decode workers.
use super::striped_upload::StagedTextureUpload;
use super::wallpaper;
use crate::backend::compositor_common::animated_wallpaper::CelestialView;
use crate::backend::compositor_common::wallpaper::{WallpaperImageData, WallpaperMode};

/// Close-up surfaces are optional and independent from the required startup
/// textures. A missing, oversized or failed detail image never hides a globe.
#[derive(Default)]
pub(super) struct AstronomyDetail {
    pub(super) pending: Option<wallpaper::DeferredWallpaperLoad>,
    pub(super) staged: Option<StagedTextureUpload>,
    pub(super) texture: Option<glow::Texture>,
    pub(super) attempted: bool,
}

#[derive(Default)]
pub(super) struct AtlasMap {
    pub(super) pending: Option<wallpaper::DeferredWallpaperLoad>,
    pub(super) texture: Option<glow::Texture>,
}

pub(super) fn decode_astronomy_sky(
    path: &str,
    max_edge: u32,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<WallpaperImageData> {
    decode_celestial_map(path, max_edge, 4096, cancelled)
}

fn open_celestial_map(
    path: &str,
    source_edge: u32,
    max_bytes: u64,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<image::DynamicImage> {
    use std::sync::atomic::Ordering;
    if cancelled.load(Ordering::Acquire) {
        return None;
    }
    let img = match crate::backend::compositor_common::image_source::open_regular_image_bounded(
        path,
        source_edge,
        source_edge / 2,
        max_bytes,
    ) {
        Ok(img) => img,
        Err(error) => {
            log::warn!("astronomy wallpaper: optional catalogue/surface unavailable: {error}");
            return None;
        }
    };
    // A few NASA cylindrical maps retain the duplicated endpoint column/row
    // (Cassini PIA07782 is 3601×1801). Normalize that one-pixel boundary without
    // admitting arbitrary non-equirectangular photographs as planetary maps.
    let exact = img.width() == img.height().saturating_mul(2);
    let boundary_sample =
        img.width() >= 1024 && img.width().abs_diff(img.height().saturating_mul(2)) == 1;
    if cancelled.load(Ordering::Acquire) || (!exact && !boundary_sample) {
        return None;
    }
    Some(img)
}

/// One worker owns both the colour map and the optional topography. This
/// preserves the existing atomic swap of base/detail textures on full frames.
pub(super) fn load_moon_map(
    path: String,
    edge: u32,
    configured: &str,
) -> wallpaper::DeferredWallpaperLoad {
    let catalogue = configured.is_empty();
    wallpaper::DeferredWallpaperLoad::new(move |cancelled| {
        decode_moon_map(&path, edge, catalogue, cancelled)
    })
}

pub(super) fn terrain_grid(
    surface: &std::path::Path,
    name: &str,
    size: (u32, u32),
) -> Option<image::GrayImage> {
    use crate::backend::compositor_common::image_source;
    // An XDG user map may override just the colour image. Only accept its
    // sibling, never a different installation's topography.
    let path = surface.with_file_name(name);
    let image::DynamicImage::ImageLuma8(grid) =
        image_source::open_regular_image_bounded(path, size.0, size.1, 8 * 1024 * 1024).ok()?
    else {
        return None;
    };
    (grid.dimensions() == size && !grid.as_raw().contains(&255)).then_some(grid)
}

pub(super) fn decode_moon_map(
    path: &str,
    edge: u32,
    catalogue: bool,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<WallpaperImageData> {
    use crate::backend::compositor_common::image_source;
    use std::sync::atomic::Ordering;
    if cancelled.load(Ordering::Acquire) || edge < 2 {
        return None;
    }
    // A user-owned base image can also win the detail lookup. Give only
    // the named 8K catalogue JPEG the larger decode budget.
    let surface = std::path::Path::new(path);
    let mut map = if catalogue && surface.ends_with("moon-nasa-lroc-8k.jpg") {
        let img = image_source::open_lroc_detail(surface).ok()?;
        if cancelled.load(Ordering::Acquire) {
            return None;
        }
        // Downsample to the GPU limit without creating an 8K float work buffer.
        let width = img.width().min(edge) & !1;
        let img = if width < img.width() {
            img.thumbnail_exact(width, width / 2)
        } else {
            img
        };
        if cancelled.load(Ordering::Acquire) {
            return None;
        }
        WallpaperImageData {
            width,
            height: width / 2,
            rgba: img.into_rgba8().into_raw().into(),
            mode: WallpaperMode::Stretch,
        }
    } else {
        decode_celestial_map(path, edge, 8192, cancelled)?
    };
    if cancelled.load(Ordering::Acquire) {
        return None;
    }
    let elevation = if catalogue {
        terrain_grid(surface, "moon-nasa-lola.png", (4096, 2048))
    } else {
        None
    };
    // Alpha is height data, never transparency. Custom images can have
    // arbitrary alpha, so explicitly mark every unsupported sample flat.
    let pixels = std::sync::Arc::get_mut(&mut map.rgba)?;
    if let Some(grid) = elevation {
        pack_moon_relief(pixels, map.width, &grid, cancelled)?;
    } else {
        for a in pixels.iter_mut().skip(3).step_by(4) {
            *a = 255;
        }
    }
    (!cancelled.load(Ordering::Acquire)).then_some(map)
}

/// Bilinear sampling at texel centres is an exact 2 × 2 box for the 2K base.
/// Wrap longitude and clamp latitude. Filter directly into the colour texture,
/// with no 4K/8K staging texture or RGBA32F resampling buffer.
pub(super) fn pack_moon_relief(
    rgba: &mut [u8],
    width: u32,
    grid: &image::GrayImage,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<()> {
    let stride = grid.width() as usize;
    let scale = grid.width() as f64 / f64::from(width);
    let sample = |index: usize| (index as f64 + 0.5) * scale - 0.5;
    let columns: Vec<_> = (0..width as usize)
        .map(|x| {
            let u = sample(x);
            let left = (u.floor() as isize).rem_euclid(stride as isize) as usize;
            (left, (left + 1) % stride, (u - u.floor()) as f32)
        })
        .collect();
    let last = grid.height() as usize - 1;
    for (y, row) in rgba.chunks_exact_mut(width as usize * 4).enumerate() {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        let v = sample(y).clamp(0., last as f64);
        let top = v as usize;
        let bottom = (top + 1).min(last);
        let fy = (v - top as f64) as f32;
        let rows = |i| &grid.as_raw()[i * stride..(i + 1) * stride];
        let (a, b) = (rows(top), rows(bottom));
        for (pixel, &(left, right, fx)) in row.chunks_exact_mut(4).zip(&columns) {
            let lerp = |row: &[u8]| f32::from(row[left]) * (1. - fx) + f32::from(row[right]) * fx;
            pixel[3] = (lerp(a) * (1. - fy) + lerp(b) * fy).round() as u8;
        }
    }
    Some(())
}

pub(super) fn decode_celestial_map(
    path: &str,
    max_edge: u32,
    source_edge: u32,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<WallpaperImageData> {
    decode_map_with_source_size(path, max_edge, source_edge, cancelled).map(|(map, _)| map)
}

/// Keep the source dimensions for matching terrain before resizing maps
/// with a duplicated endpoint or reducing them to the driver's texture limit.
pub(super) fn decode_map_with_source_size(
    path: &str,
    max_edge: u32,
    source_edge: u32,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<(WallpaperImageData, (u32, u32))> {
    use std::sync::atomic::Ordering;
    let img = open_celestial_map(path, source_edge, 128 * 1024 * 1024, cancelled)?;
    let source_size = (img.width(), img.height());
    let edge = if max_edge == 0 {
        4096
    } else {
        max_edge.min(source_edge) & !1
    };
    if edge == 0 {
        return None;
    }
    let width = img.width().min(edge) & !1;
    if width == 0 {
        return None;
    }
    let img = if img.width() != width || img.height() != width / 2 {
        // These are independent data channels. Inverse constellation intensity
        // is not opacity: preserve its RGB even where alpha is zero. image's
        // resampler filters channels independently and does not premultiply.
        img.resize_exact(width, width / 2, image::imageops::FilterType::Lanczos3)
    } else {
        img
    };
    if cancelled.load(Ordering::Acquire) {
        return None;
    }
    let rgba = img.into_rgba8();
    Some((
        WallpaperImageData {
            width: rgba.width(),
            height: rgba.height(),
            rgba: rgba.into_raw().into(),
            mode: WallpaperMode::Stretch,
        },
        source_size,
    ))
}

/// Pack independent Earth masks into the existing cloud sampler. Red is cloud
/// density, alpha is inverse night radiance so opaque legacy clouds add no light.
/// Resize the two maps separately: this alpha is data, never opacity.
pub(super) fn decode_earth_layers(
    cloud: Option<&str>,
    night: Option<&str>,
    width: u32,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<WallpaperImageData> {
    use std::sync::atomic::Ordering;
    let width = width.clamp(2, 2048) & !1;
    let height = width / 2;
    let load = |path: Option<&str>| {
        let img = open_celestial_map(path?, 4096, 64 * 1024 * 1024, cancelled)?;
        let img = if img.width() == width && img.height() == height {
            img
        } else {
            img.resize_exact(width, height, image::imageops::FilterType::Lanczos3)
        };
        (!cancelled.load(Ordering::Acquire)).then_some(img)
    };
    let clouds = load(cloud);
    let lights = load(night);
    if cancelled.load(Ordering::Acquire) || (clouds.is_none() && lights.is_none()) {
        return None;
    }
    let have_clouds = clouds.is_some();
    let mut rgba = clouds.map_or_else(
        || image::RgbaImage::new(width, height),
        image::DynamicImage::into_rgba8,
    );
    let lights = lights.map(image::DynamicImage::into_luma8);
    // Reuse the cloud sampler's G/B channels for east/south differences
    // in coverage. Read only R while writing the other channels in place.
    // Truncation towards zero keeps opposite slopes symmetric, with 128
    // for flat and G=0 reserved for the night-only fallback.
    let slope = |a: u8, b: u8| (128 + (i16::from(a) - i16::from(b)) / 2) as u8;
    let pixels: &mut [u8] = rgba.as_mut();
    let stride = width as usize * 4;
    for y in 0..height as usize {
        if cancelled.load(Ordering::Acquire) {
            return None;
        }
        let start = y * stride;
        let north = start.saturating_sub(stride);
        let south = (start + stride).min(pixels.len() - stride);
        for x in (0..stride).step_by(4) {
            let i = start + x;
            if have_clouds {
                let west = if x == 0 { i + stride - 4 } else { i - 4 };
                let east = if x + 4 == stride { start } else { i + 4 };
                pixels[i + 1] = slope(pixels[east], pixels[west]);
                pixels[i + 2] = slope(pixels[south + x], pixels[north + x]);
            }
            pixels[i + 3] = 255 - lights.as_ref().map_or(0, |map| map.as_raw()[i / 4]);
        }
    }
    Some(WallpaperImageData {
        width,
        height,
        rgba: rgba.into_raw().into(),
        mode: WallpaperMode::Stretch,
    })
}

pub(super) fn configured_views(
    behavior: &crate::config::BehaviorConfig,
) -> (CelestialView, CelestialView) {
    (
        CelestialView {
            rotating: behavior.wallpaper_earth_view == "rotating",
            latitude: behavior.wallpaper_earth_latitude,
            longitude: behavior.wallpaper_earth_longitude,
            roll: behavior.wallpaper_earth_roll,
            axis: behavior.wallpaper_earth_rotation_axis,
        },
        CelestialView {
            rotating: behavior.wallpaper_moon_view == "rotating",
            latitude: behavior.wallpaper_moon_latitude,
            longitude: behavior.wallpaper_moon_longitude,
            roll: behavior.wallpaper_moon_roll,
            axis: behavior.wallpaper_moon_rotation_axis,
        },
    )
}
