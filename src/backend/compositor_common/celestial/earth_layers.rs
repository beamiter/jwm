//! Optional, body-fixed Earth observations. Both renderers use the same
//! 2048 × 1024 texture slot and mip chain previously occupied by clouds.
use super::{WallpaperImageData, WallpaperMode, wallpaper::DeferredWallpaperLoad};
use crate::backend::compositor_common::{
    animated_wallpaper::{resolve_cloud_texture, resolve_night_texture},
    image_source::open_regular_image_bounded,
};
use image::{GrayImage, imageops::FilterType};
use std::sync::atomic::{AtomicBool, Ordering};

const WIDTH: u32 = 2048;
const HEIGHT: u32 = WIDTH / 2;

pub(super) fn load() -> Option<DeferredWallpaperLoad> {
    let clouds = resolve_cloud_texture();
    let lights = resolve_night_texture();
    if clouds.is_none() && lights.is_none() {
        return None;
    }
    Some(DeferredWallpaperLoad::new(move |cancel| {
        let clouds = layer(clouds.as_deref(), WIDTH, cancel);
        let lights = layer(lights.as_deref(), 3600, cancel);
        pack(clouds, lights, cancel)
    }))
}

fn layer(path: Option<&str>, limit: u32, cancel: &AtomicBool) -> Option<GrayImage> {
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    let img = open_regular_image_bounded(path?, limit, limit / 2, 32 * 1024 * 1024).ok()?;
    if img.width() != 2 * img.height() || cancel.load(Ordering::Acquire) {
        return None;
    }
    let luma = img.into_luma8();
    Some(if luma.width() == WIDTH {
        luma
    } else {
        image::imageops::resize(&luma, WIDTH, HEIGHT, FilterType::Triangle)
    })
}

fn pack(
    clouds: Option<GrayImage>,
    lights: Option<GrayImage>,
    cancel: &AtomicBool,
) -> Option<WallpaperImageData> {
    if cancel.load(Ordering::Acquire) || (clouds.is_none() && lights.is_none()) {
        return None;
    }
    // R is cloud density, G is the night observation. Alpha denotes a
    // supplied cloud layer so the solar scene can retain its missing-map
    // policy. These channels are data, never premultiplied display colors.
    let cloud_flag = if clouds.is_some() { 255 } else { 0 };
    let mut pixels = vec![0; (WIDTH * HEIGHT * 4) as usize];
    for (y, row) in pixels.chunks_exact_mut(WIDTH as usize * 4).enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
            let i = y * WIDTH as usize + x;
            pixel[0] = clouds.as_ref().map_or(0, |map| map.as_raw()[i]);
            pixel[1] = lights.as_ref().map_or(0, |map| map.as_raw()[i]);
            pixel[3] = cloud_flag;
        }
    }
    Some(WallpaperImageData {
        width: WIDTH,
        height: HEIGHT,
        rgba: pixels.into(),
        mode: WallpaperMode::Stretch,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observed_layers_are_independent_and_cancel_together() {
        let cancel = AtomicBool::new(false);
        let layer = |v| Some(GrayImage::from_pixel(WIDTH, HEIGHT, image::Luma([v])));
        assert!(pack(None, None, &cancel).is_none());
        for (clouds, lights, expected) in [
            (layer(91), None, [91, 0, 0, 255]),
            (None, layer(178), [0, 178, 0, 0]),
            (layer(91), layer(178), [91, 178, 0, 255]),
        ] {
            let atlas = pack(clouds, lights, &cancel).unwrap();
            assert_eq!(atlas.rgba.len(), 8 * 1024 * 1024);
            assert_eq!(&atlas.rgba[..4], expected);
            assert_eq!(&atlas.rgba[atlas.rgba.len() - 4..], expected);
        }
        cancel.store(true, Ordering::Release);
        assert!(pack(None, layer(200), &cancel).is_none());
    }

    #[test]
    fn actual_atlas_keeps_city_registration_and_dark_ocean() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/astronomy/");
        let cancel = AtomicBool::new(false);
        let read = |file: &str, limit| layer(Some(&format!("{dir}{file}")), limit, &cancel);
        let night = read("earth-nasa-night-2016.jpg", 3600).expect("Black Marble");
        let cloud = read("earth-nasa-clouds.jpg", WIDTH).expect("Blue Marble");
        let atlas = pack(Some(cloud), Some(night), &cancel).unwrap();
        let light = |lat: f64, lon: f64| {
            let x = ((lon + 180.) * f64::from(WIDTH) / 360.) as usize;
            let y = ((90. - lat) * f64::from(HEIGHT) / 180.) as usize;
            atlas.rgba[4 * (y * WIDTH as usize + x) + 1]
        };
        assert!(light(23.13, 113.28) > 80);
        assert!(light(0., -160.) < 5);
        assert!(read("earth-nasa-night-2016.jpg", WIDTH).is_none());
    }
}
