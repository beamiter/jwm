//! Some fonts cover a glyph with an embedded PNG instead of an outline.
//! Keep the font's advance and baseline. Only the ink comes from the strike.

use ab_glyph::{Font, FontArc, Glyph, GlyphImageFormat, ScaleFont};
use image::{RgbaImage, imageops};
use std::collections::VecDeque;
use std::io::Cursor;
use std::sync::{Arc, LazyLock, Mutex};

const MAX_SOURCE_SIDE: u32 = 512;
const MAX_OUTPUT_SIDE: u32 = 256;
const MAX_PNG_BYTES: usize = 256 * 1024;
const MAX_CACHE_BYTES: usize = 2 * 1024 * 1024;
const MAX_ENTRIES: usize = 128;

struct Entry {
    encoded: Box<[u8]>,
    size: (u32, u32),
    pixels: Arc<[u8]>,
}

impl Entry {
    fn bytes(&self) -> usize {
        self.encoded.len() + self.pixels.len()
    }
}

/// Key by the strike bytes and target size. A font address or file path can
/// be reused after a font change. Never keep a whole font or the input text.
#[derive(Default)]
struct Cache {
    entries: VecDeque<Entry>,
    bytes: usize,
}

impl Cache {
    fn get(&mut self, data: &[u8], size: (u32, u32)) -> Option<Arc<[u8]>> {
        let index = self
            .entries
            .iter()
            .position(|entry| entry.size == size && entry.encoded.as_ref() == data)?;
        let entry = self.entries.remove(index)?;
        let pixels = Arc::clone(&entry.pixels);
        self.entries.push_front(entry);
        Some(pixels)
    }

    fn insert(&mut self, entry: Entry) {
        self.bytes += entry.bytes();
        self.entries.push_front(entry);
        while self.entries.len() > MAX_ENTRIES || self.bytes > MAX_CACHE_BYTES {
            let Some(evicted) = self.entries.pop_back() else {
                break;
            };
            self.bytes -= evicted.bytes();
        }
    }
}

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);

fn decode(data: &[u8], size: (u32, u32)) -> Option<Arc<[u8]>> {
    // The PNG header can disagree with the font's glyph metrics. Bound the
    // decoder and the actual frame before allocating either pixel buffer.
    if data.len() > MAX_PNG_BYTES
        || !(1..=MAX_OUTPUT_SIDE).contains(&size.0)
        || !(1..=MAX_OUTPUT_SIDE).contains(&size.1)
    {
        return None;
    }
    let mut decoder = png::Decoder::new_with_limits(
        Cursor::new(data),
        png::Limits {
            bytes: 2 * 1024 * 1024,
        },
    );
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    if !(1..=MAX_SOURCE_SIDE).contains(&info.width)
        || !(1..=MAX_SOURCE_SIDE).contains(&info.height)
        || info.animation_control.is_some()
    {
        return None;
    }
    let mut bytes = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut bytes).ok()?;
    bytes.truncate(frame.buffer_size());
    let (w, h) = (frame.width, frame.height);
    let mut image = match frame.color_type {
        png::ColorType::Rgba => RgbaImage::from_raw(w, h, bytes)?,
        png::ColorType::Rgb => {
            image::DynamicImage::ImageRgb8(image::RgbImage::from_raw(w, h, bytes)?).into_rgba8()
        }
        _ => return None,
    };
    if image.dimensions() != size {
        // The panel uses straight alpha, but transparent texels must not
        // tint the edges when shrinking a large color strike.
        for pixel in image.pixels_mut() {
            let alpha = pixel[3] as u16;
            for value in &mut pixel.0[..3] {
                *value = ((*value as u16 * alpha + 127) / 255) as u8;
            }
        }
        image = imageops::resize(&image, size.0, size.1, imageops::FilterType::Triangle);
        for pixel in image.pixels_mut() {
            let alpha = pixel[3] as u16;
            for value in &mut pixel.0[..3] {
                *value = (*value as u16 * 255 + alpha / 2)
                    .checked_div(alpha)
                    .unwrap_or(0)
                    .min(255) as u8;
            }
        }
    }
    Some(image.into_raw().into())
}

fn scaled(data: &[u8], size: (u32, u32)) -> Option<Arc<[u8]>> {
    if let Ok(mut cache) = CACHE.lock()
        && let Some(pixels) = cache.get(data, size)
    {
        return Some(pixels);
    }
    // Decode and resample outside the shared lock.
    let pixels = decode(data, size)?;
    if let Ok(mut cache) = CACHE.lock()
        && cache.get(data, size).is_none()
    {
        cache.insert(Entry {
            encoded: data.into(),
            size,
            pixels: Arc::clone(&pixels),
        });
    }
    Some(pixels)
}

pub(super) fn draw(
    font: &FontArc,
    glyph: &Glyph,
    target: &mut [u8],
    width: u32,
    height: u32,
    opacity: u8,
) {
    let Some(strike) = font.glyph_raster_image2(glyph.id, glyph.scale.y.ceil() as u16) else {
        return;
    };
    if !matches!(strike.format, GlyphImageFormat::Png) || strike.pixels_per_em == 0 || opacity == 0
    {
        return;
    }
    let Some(em) = font.units_per_em() else {
        return;
    };
    let factor = font.as_scaled(glyph.scale).v_scale_factor() * em / strike.pixels_per_em as f32;
    let w = (strike.width as f32 * factor).round() as u32;
    let h = (strike.height as f32 * factor).round() as u32;
    let Some(src) = scaled(strike.data, (w, h)) else {
        return;
    };
    // ttf-parser reports the lower left of the strike relative to the
    // baseline in an upward-positive coordinate system.
    let left = (glyph.position.x + strike.origin.x * factor).round() as i64;
    let top = (glyph.position.y - (strike.origin.y + strike.height as f32) * factor).round() as i64;
    for y in 0..h {
        let py = top.saturating_add(i64::from(y));
        if !(0..i64::from(height)).contains(&py) {
            continue;
        }
        for x in 0..w {
            let px = left.saturating_add(i64::from(x));
            if !(0..i64::from(width)).contains(&px) {
                continue;
            }
            let from = (y * w + x) as usize * 4;
            let to = (py as usize * width as usize + px as usize) * 4;
            let alpha = (src[from + 3] as u16 * opacity as u16 + 127) / 255;
            if alpha > target[to + 3] as u16 {
                target[to..to + 3].copy_from_slice(&src[from..from + 3]);
                target[to + 3] = alpha as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn palette_png(width: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, width, 1);
            encoder.set_color(png::ColorType::Indexed);
            encoder.set_palette(vec![255, 40, 0, 0, 0, 255]);
            encoder.set_trns(vec![255, 0]);
            let mut writer = encoder.write_header().unwrap();
            let mut row = vec![1; width as usize];
            row[0] = 0;
            writer.write_image_data(&row).unwrap();
        }
        bytes
    }

    #[test]
    fn palette_transparency_does_not_bleed_into_the_downsampled_ink() {
        let data = palette_png(2);
        let pixels = decode(&data, (1, 1)).unwrap();
        assert_eq!(pixels.len(), 4);
        assert!(pixels[0] >= 250 && pixels[1].abs_diff(40) <= 2 && pixels[2] == 0);
        assert!(pixels[3].abs_diff(128) <= 1);
    }

    #[test]
    fn invalid_or_oversized_strikes_cannot_allocate_a_texture() {
        let data = palette_png(2);
        for size in [(0, 1), (1, 0), (MAX_OUTPUT_SIDE + 1, 1), (1, u32::MAX)] {
            assert!(decode(&data, size).is_none());
        }
        assert!(decode(&data[..12], (1, 1)).is_none());
        assert!(decode(&vec![0; MAX_PNG_BYTES + 1], (1, 1)).is_none());
        assert!(decode(&palette_png(MAX_SOURCE_SIDE + 1), (1, 1)).is_none());
    }

    #[test]
    fn cache_bounds_both_small_icons_and_large_color_strikes() {
        let mut cache = Cache::default();
        for i in 0..=MAX_ENTRIES {
            cache.insert(Entry {
                encoded: vec![i as u8].into(),
                size: (1, 1),
                pixels: vec![1; 4].into(),
            });
        }
        assert_eq!(cache.entries.len(), MAX_ENTRIES);
        assert!(cache.get(&[0], (1, 1)).is_none());
        assert!(cache.get(&[1], (1, 1)).is_some());
        assert!(cache.get(&[1], (2, 1)).is_none());
        let pixels: Arc<[u8]> = vec![0; (MAX_OUTPUT_SIDE * MAX_OUTPUT_SIDE * 4) as usize].into();
        for i in 0..12 {
            cache.insert(Entry {
                encoded: vec![i].into(),
                size: (MAX_OUTPUT_SIDE, MAX_OUTPUT_SIDE),
                pixels: Arc::clone(&pixels),
            });
            assert!(cache.bytes <= MAX_CACHE_BYTES);
        }
        assert_eq!(cache.entries.len(), MAX_CACHE_BYTES / (pixels.len() + 1));
    }
}
