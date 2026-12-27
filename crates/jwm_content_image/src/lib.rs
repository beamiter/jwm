//! Bounded PNG and JPEG decode, EXIF orientation and aspect-preserving resampling.
#[cfg(all(feature = "disk-cache", target_os = "linux"))]
pub mod disk_cache;
mod fit;
mod icc;
#[cfg(jwm_scaled_jpeg)]
mod native_jpeg;
pub mod region_credit;

use fit::{fit_image, fit_opaque_image, fit_samples};
pub use icc::{normalize_srgb, srgb_icc_profile};
#[cfg(jwm_scaled_jpeg)]
use native_jpeg::reduced_jpeg;
use std::{
    fmt,
    io::Cursor,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageDecodeError {
    NotStaticPng,
    NotJpeg,
    ImageLimit,
    ColorProfile,
    Cancelled,
}

impl fmt::Display for ImageDecodeError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(match self {
            Self::NotStaticPng => "not a supported static PNG",
            Self::NotJpeg => "not a supported JPEG",
            Self::ImageLimit => "image exceeds quick preview size limits",
            Self::ColorProfile => "could not convert embedded image colors",
            Self::Cancelled => "preview cancelled",
        })
    }
}

impl std::error::Error for ImageDecodeError {}

fn ensure_active(cancel: &dyn Fn() -> bool) -> Result<(), ImageDecodeError> {
    if cancel() {
        Err(ImageDecodeError::Cancelled)
    } else {
        Ok(())
    }
}

pub const IMAGE_PREVIEW_BYTE_LIMIT: usize = 8 * 1024 * 1024;
const IMAGE_PREVIEW_PIXEL_LIMIT: u32 = 8_388_608;
const IMAGE_PREVIEW_AXIS_LIMIT: u32 = 8192;

#[derive(Debug, Eq, PartialEq)]
pub struct ImagePreview {
    pub width: u32,
    pub height: u32,
    /// Packed straight-alpha RGBA, eight bits per component.
    pub rgba: Vec<u8>,
}

/// Original normalized channels before the consumer's final pixel conversion.
pub struct ImageSamples {
    pub width: u32,
    pub height: u32,
    pub layout: SampleLayout,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SampleLayout {
    Gray,
    GrayAlpha,
    Rgb,
    Rgba,
}

impl SampleLayout {
    pub fn channels(self) -> usize {
        match self {
            Self::Gray => 1,
            Self::GrayAlpha => 2,
            Self::Rgb => 3,
            Self::Rgba => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PreviewSize {
    Fit { width: u32, height: u32 },
    Original,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum PreviewFormat {
    Jpeg,
    Png,
}

#[derive(Debug)]
pub struct SizedImagePreview {
    /// Original dimensions after applying EXIF orientation.
    pub source_width: u32,
    pub source_height: u32,
    pub image: ImagePreview,
    pub timings: PreviewDecodeTimings,
}

/// For JPEG, header includes strict header and source-bound checks. Decode
/// includes codec-internal allocations (and any optional native attempt).
/// PNG currently reports the entire codec stage in decode.
#[derive(Debug, Default)]
pub struct PreviewDecodeTimings {
    pub backend: &'static str,
    pub header: Duration,
    pub allocate: Duration,
    pub decode: Duration,
    pub orient: Duration,
    pub resize: Duration,
}

fn check_image_size(width: u32, height: u32) -> Result<usize, ImageDecodeError> {
    match width.checked_mul(height) {
        Some(pixels)
            if pixels > 0
                && pixels <= IMAGE_PREVIEW_PIXEL_LIMIT
                && width <= IMAGE_PREVIEW_AXIS_LIMIT
                && height <= IMAGE_PREVIEW_AXIS_LIMIT =>
        {
            Ok(pixels as usize)
        }
        _ => Err(ImageDecodeError::ImageLimit),
    }
}

fn png_error(error: png::DecodingError) -> ImageDecodeError {
    if matches!(error, png::DecodingError::LimitsExceeded) {
        ImageDecodeError::ImageLimit
    } else {
        ImageDecodeError::NotStaticPng
    }
}

#[derive(Clone, Copy)]
enum Consumer {
    Preview,
    Viewer,
}

#[cfg(test)]
fn decode_png(
    bytes: &[u8],
    consumer: Consumer,
    cancel: &dyn Fn() -> bool,
) -> Result<ImagePreview, ImageDecodeError> {
    into_rgba(decode_png_samples(bytes, consumer, cancel)?, cancel)
}

fn decode_png_samples(
    bytes: &[u8],
    consumer: Consumer,
    cancel: &dyn Fn() -> bool,
) -> Result<ImageSamples, ImageDecodeError> {
    ensure_active(cancel)?;
    if bytes.len() > IMAGE_PREVIEW_BYTE_LIMIT {
        return Err(ImageDecodeError::ImageLimit);
    }
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_limits(png::Limits {
        bytes: 16 * 1024 * 1024,
    });
    decoder.set_ignore_text_chunk(true);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let header = decoder.read_header_info().map_err(png_error)?;
    let expected = (header.width, header.height);
    let pixels = check_image_size(expected.0, expected.1)?;
    let mut reader = decoder.read_info().map_err(png_error)?;
    let info = reader.info();
    if info.is_animated()
        || (matches!(consumer, Consumer::Viewer)
            && (info.bit_depth == png::BitDepth::Sixteen || info.exif_metadata.is_some()))
    {
        return Err(ImageDecodeError::NotStaticPng);
    }
    let size = reader
        .output_buffer_size()
        .filter(|size| *size <= pixels * 4)
        .ok_or(ImageDecodeError::ImageLimit)?;
    let mut samples = vec![0; size];
    let frame = reader.next_frame(&mut samples).map_err(png_error)?;
    reader.finish().map_err(png_error)?;
    ensure_active(cancel)?;
    let (width, height) = (frame.width, frame.height);
    if (width, height) != expected || frame.bit_depth != png::BitDepth::Eight {
        return Err(ImageDecodeError::NotStaticPng);
    }
    let channels = frame.color_type.samples();
    if frame.buffer_size() != pixels * channels || frame.buffer_size() > samples.len() {
        return Err(ImageDecodeError::NotStaticPng);
    }
    samples.truncate(frame.buffer_size());
    let layout = match frame.color_type {
        png::ColorType::Grayscale => SampleLayout::Gray,
        png::ColorType::GrayscaleAlpha => SampleLayout::GrayAlpha,
        png::ColorType::Rgb => SampleLayout::Rgb,
        png::ColorType::Rgba => SampleLayout::Rgba,
        png::ColorType::Indexed => return Err(ImageDecodeError::NotStaticPng),
    };
    normalize_srgb(
        ImageSamples {
            width,
            height,
            layout,
            bytes: samples,
        },
        reader.info().icc_profile.as_deref(),
        cancel,
    )
}

fn into_rgba(
    samples: ImageSamples,
    cancel: &dyn Fn() -> bool,
) -> Result<ImagePreview, ImageDecodeError> {
    let ImageSamples {
        width,
        height,
        layout,
        bytes,
    } = samples;
    let rgba = if layout == SampleLayout::Rgba {
        bytes
    } else {
        let channels = match layout {
            SampleLayout::Gray => 1,
            SampleLayout::GrayAlpha => 2,
            SampleLayout::Rgb => 3,
            SampleLayout::Rgba => unreachable!(),
        };
        // The decoder has already normalized and bounded the complete
        // packed samples. Fill the allocated destination by exact row
        // slices, keeping the same per-row cancellation checks.
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        let row_bytes = width as usize * channels;
        for row in bytes.chunks_exact(row_bytes) {
            ensure_active(cancel)?;
            let start = rgba.len();
            rgba.resize(start + width as usize * 4, 0);
            let out = rgba[start..].as_chunks_mut::<4>().0;
            match layout {
                SampleLayout::Gray => {
                    for (&l, pixel) in row.iter().zip(out) {
                        *pixel = [l, l, l, 255];
                    }
                }
                SampleLayout::GrayAlpha => {
                    for (&[l, a], pixel) in row.as_chunks::<2>().0.iter().zip(out) {
                        *pixel = [l, l, l, a];
                    }
                }
                SampleLayout::Rgb => {
                    for (&[r, g, b], pixel) in row.as_chunks::<3>().0.iter().zip(out) {
                        *pixel = [r, g, b, 255];
                    }
                }
                SampleLayout::Rgba => unreachable!(),
            }
        }
        rgba
    };
    Ok(ImagePreview {
        width,
        height,
        rgba,
    })
}

pub fn decode_preview_image(
    bytes: &[u8],
    format: PreviewFormat,
    size: PreviewSize,
    cancel: &dyn Fn() -> bool,
) -> Result<SizedImagePreview, ImageDecodeError> {
    ensure_active(cancel)?;
    match format {
        PreviewFormat::Jpeg => decode_sized_jpeg(bytes, size, Consumer::Preview, cancel),
        PreviewFormat::Png => {
            let start = Instant::now();
            let samples = decode_png_samples(bytes, Consumer::Preview, cancel)?;
            let (source_width, source_height) = (samples.width, samples.height);
            let mut timings = PreviewDecodeTimings {
                backend: "png",
                ..Default::default()
            };
            let packed_fit = matches!(samples.layout, SampleLayout::Gray | SampleLayout::Rgb)
                || (samples.layout == SampleLayout::GrayAlpha
                    && size.dimensions(source_width, source_height)?
                        != (source_width, source_height));
            let image = if packed_fit {
                timings.decode = start.elapsed();
                let (width, height) = size.dimensions(source_width, source_height)?;
                let resize = Instant::now();
                let image = fit_samples(samples, width, height, cancel)?;
                timings.resize = resize.elapsed();
                image
            } else {
                // Preserve the original conversion, cancellation and timing
                // boundary when no gray-alpha reduction is needed, or for
                // RGBA PNG (including RGB tRNS).
                let image = into_rgba(samples, cancel)?;
                timings.decode = start.elapsed();
                let (width, height) = size.dimensions(source_width, source_height)?;
                let resize = Instant::now();
                let image = fit_image(image, width, height, cancel)?;
                timings.resize = resize.elapsed();
                image
            };
            Ok(SizedImagePreview {
                source_width,
                source_height,
                image,
                timings,
            })
        }
    }
}

/// Decode the original pixels for conventional static PNG and baseline or
/// progressive JPEG. A caller with broader format support can fall back for
/// animated PNG, higher bit depth, PNG orientation, unusual JPEG color spaces
/// or inputs beyond the bounded preview decoder's size limit.
pub fn decode_viewer_samples(
    bytes: &[u8],
    format: PreviewFormat,
    cancel: &dyn Fn() -> bool,
) -> Result<ImageSamples, ImageDecodeError> {
    match format {
        PreviewFormat::Png => decode_png_samples(bytes, Consumer::Viewer, cancel),
        PreviewFormat::Jpeg => {
            let image =
                decode_sized_jpeg(bytes, PreviewSize::Original, Consumer::Viewer, cancel)?.image;
            Ok(ImageSamples {
                width: image.width,
                height: image.height,
                layout: SampleLayout::Rgba,
                bytes: image.rgba,
            })
        }
    }
}

fn fit_viewer_samples(
    samples: ImageSamples,
    size: PreviewSize,
    cancel: &dyn Fn() -> bool,
) -> Result<SizedImagePreview, ImageDecodeError> {
    ensure_active(cancel)?;
    let (source_width, source_height) = (samples.width, samples.height);
    let (width, height) = size.dimensions(source_width, source_height)?;
    let image = fit_samples(samples, width, height, cancel)?;
    Ok(SizedImagePreview {
        source_width,
        source_height,
        image,
        timings: PreviewDecodeTimings {
            backend: "disk-original",
            ..Default::default()
        },
    })
}

pub fn decode_viewer_thumbnail(
    bytes: &[u8],
    format: PreviewFormat,
    edge: u32,
    cancel: &dyn Fn() -> bool,
) -> Result<ImagePreview, ImageDecodeError> {
    let size = PreviewSize::Fit {
        width: edge,
        height: edge,
    };
    match format {
        PreviewFormat::Png => {
            Ok(
                fit_viewer_samples(decode_viewer_samples(bytes, format, cancel)?, size, cancel)?
                    .image,
            )
        }
        PreviewFormat::Jpeg => Ok(decode_sized_jpeg(bytes, size, Consumer::Viewer, cancel)?.image),
    }
}

#[cfg(test)]
fn decode_jpeg(bytes: &[u8], cancel: &dyn Fn() -> bool) -> Result<ImagePreview, ImageDecodeError> {
    Ok(decode_sized_jpeg(bytes, PreviewSize::Original, Consumer::Preview, cancel)?.image)
}

fn decode_sized_jpeg(
    bytes: &[u8],
    size: PreviewSize,
    consumer: Consumer,
    cancel: &dyn Fn() -> bool,
) -> Result<SizedImagePreview, ImageDecodeError> {
    use zune_jpeg::{
        JpegDecoder,
        errors::DecodeErrors,
        zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions},
    };
    ensure_active(cancel)?;
    if bytes.len() > IMAGE_PREVIEW_BYTE_LIMIT {
        return Err(ImageDecodeError::ImageLimit);
    }
    if !bytes.ends_with(&[0xff, 0xd9]) {
        return Err(ImageDecodeError::NotJpeg);
    }
    let options = DecoderOptions::default()
        .set_strict_mode(true)
        .set_max_width(IMAGE_PREVIEW_AXIS_LIMIT as usize)
        .set_max_height(IMAGE_PREVIEW_AXIS_LIMIT as usize)
        .jpeg_set_max_scans(36)
        .jpeg_set_out_colorspace(ColorSpace::RGBA);
    let error = |error| match error {
        DecodeErrors::LargeDimensions(_) => ImageDecodeError::ImageLimit,
        _ => ImageDecodeError::NotJpeg,
    };
    let start = Instant::now();
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder.decode_headers().map_err(error)?;
    let header = decoder.info().ok_or(ImageDecodeError::NotJpeg)?;
    let parsed_orientation = header.exif_data.as_deref().and_then(exif_orientation);
    if matches!(consumer, Consumer::Viewer)
        && (!matches!(
            decoder.input_colorspace(),
            Some(ColorSpace::YCbCr | ColorSpace::Luma)
        ) || (header.exif_data.is_some() && parsed_orientation.is_none()))
    {
        return Err(ImageDecodeError::NotJpeg);
    }
    let (width, height) = (u32::from(header.width), u32::from(header.height));
    let length = check_image_size(width, height)? * 4;
    if decoder.output_buffer_size() != Some(length) {
        return Err(ImageDecodeError::NotJpeg);
    }
    let orientation = parsed_orientation.unwrap_or(1);
    let (source_width, source_height) = if orientation >= 5 {
        (height, width)
    } else {
        (width, height)
    };
    let (fit_w, fit_h) = size.dimensions(source_width, source_height)?;
    let mut timings = PreviewDecodeTimings {
        header: start.elapsed(),
        backend: "zune-jpeg",
        ..Default::default()
    };
    ensure_active(cancel)?;
    #[cfg(jwm_scaled_jpeg)]
    let reduced = if size != PreviewSize::Original && header.sof.is_sequential_dct() {
        let requested = if orientation >= 5 {
            (fit_h, fit_w)
        } else {
            (fit_w, fit_h)
        };
        reduced_jpeg(bytes, (width, height), requested, cancel, &mut timings)?
    } else {
        None
    };
    #[cfg(not(jwm_scaled_jpeg))]
    let reduced: Option<ImagePreview> = None;
    // The native bridge writes opaque RGBA. The locked Rust decoder also
    // guarantees alpha for YCbCr/Luma, but not every unusual colour mapping
    // (notably CMYK/YCCK). Preserve those fallback pixels and alpha semantics.
    let native_opaque = reduced.is_some();
    let image = match reduced {
        Some(image) => {
            timings.backend = "libjpeg-reduced-idct";
            image
        }
        None => {
            let start = Instant::now();
            let mut rgba = vec![0; length];
            timings.allocate += start.elapsed();
            let start = Instant::now();
            decoder.decode_into(&mut rgba).map_err(error)?;
            timings.decode += start.elapsed();
            ImagePreview {
                width,
                height,
                rgba,
            }
        }
    };
    // A multi-scan fallback may update its colour metadata during decoding.
    // Decide from the completed decoder, not only the initial header.
    let opaque = native_opaque
        || matches!(
            decoder.input_colorspace(),
            Some(ColorSpace::YCbCr | ColorSpace::Luma)
        );
    ensure_active(cancel)?;
    let image = if let Some(icc) = decoder.icc_profile() {
        let ImagePreview {
            width,
            height,
            rgba,
        } = image;
        let (layout, bytes) = if decoder.input_colorspace() == Some(ColorSpace::Luma) {
            (
                SampleLayout::Gray,
                rgba.as_chunks::<4>()
                    .0
                    .iter()
                    .map(|pixel| pixel[0])
                    .collect(),
            )
        } else {
            (SampleLayout::Rgba, rgba)
        };
        into_rgba(
            normalize_srgb(
                ImageSamples {
                    width,
                    height,
                    layout,
                    bytes,
                },
                Some(&icc),
                cancel,
            )?,
            cancel,
        )?
    } else {
        image
    };
    let start = Instant::now();
    let image = orient_image(image, orientation, cancel)?;
    timings.orient = start.elapsed();
    let start = Instant::now();
    let image = if opaque {
        fit_opaque_image(image, fit_w, fit_h, cancel)?
    } else {
        fit_image(image, fit_w, fit_h, cancel)?
    };
    timings.resize = start.elapsed();
    Ok(SizedImagePreview {
        source_width,
        source_height,
        image,
        timings,
    })
}

/// Read only the inline Orientation SHORT in the primary TIFF directory.
/// Do not follow offsets to thumbnails, nested directories or other tags.
fn exif_orientation(tiff: &[u8]) -> Option<u16> {
    let little = match tiff.get(..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let short = |bytes: &[u8]| {
        let word: [u8; 2] = bytes.try_into().ok()?;
        Some(if little {
            u16::from_le_bytes(word)
        } else {
            u16::from_be_bytes(word)
        })
    };
    if short(tiff.get(2..4)?)? != 42 {
        return None;
    }
    let offset: [u8; 4] = tiff.get(4..8)?.try_into().ok()?;
    let offset = if little {
        u32::from_le_bytes(offset)
    } else {
        u32::from_be_bytes(offset)
    } as usize;
    if offset < 8 {
        return None;
    }
    let directory = tiff.get(offset..)?;
    let count = usize::from(short(directory.get(..2)?)?);
    for field in directory.get(2..)?.as_chunks::<12>().0.iter().take(count) {
        if short(&field[..2])? != 0x0112 {
            continue;
        }
        let one = if little { [1, 0, 0, 0] } else { [0, 0, 0, 1] };
        if short(&field[2..4])? != 3 || field[4..8] != one {
            return None;
        }
        return short(&field[8..10]).filter(|value| (1..=8).contains(value));
    }
    None
}

fn orient_image(
    image: ImagePreview,
    orientation: u16,
    cancel: &dyn Fn() -> bool,
) -> Result<ImagePreview, ImageDecodeError> {
    if orientation == 1 || !(2..=8).contains(&orientation) {
        return Ok(image);
    }
    let (source_w, source_h) = (image.width, image.height);
    let (width, height) = if orientation >= 5 {
        (source_h, source_w)
    } else {
        (source_w, source_h)
    };
    let rgba = if orientation < 5 {
        let mut rgba = Vec::with_capacity(image.rgba.len());
        for y in 0..height {
            ensure_active(cancel)?;
            for x in 0..width {
                let (sx, sy) = match orientation {
                    2 => (source_w - 1 - x, y),
                    3 => (source_w - 1 - x, source_h - 1 - y),
                    4 => (x, source_h - 1 - y),
                    _ => unreachable!(),
                };
                let offset = ((sy * source_w + sx) * 4) as usize;
                rgba.extend_from_slice(&image.rgba[offset..offset + 4]);
            }
        }
        rgba
    } else {
        // A destination row traverses source columns with a full-row stride.
        // A small tile keeps neighboring source rows/columns hot without
        // changing the orientation mapping or allocating image-sized scratch.
        const TILE: usize = 32;
        let source = image.rgba.as_chunks::<4>().0;
        let sw = source_w as usize;
        let sh = source_h as usize;
        let w = width as usize;
        let h = height as usize;
        ensure_active(cancel)?;
        let mut rgba = vec![0; image.rgba.len()];
        let dest = rgba.as_chunks_mut::<4>().0;
        let reverse_x = matches!(orientation, 7 | 8);
        let reverse_y = matches!(orientation, 6 | 7);
        for y0 in (0..h).step_by(TILE) {
            for x0 in (0..w).step_by(TILE) {
                let x1 = (x0 + TILE).min(w);
                for y in y0..(y0 + TILE).min(h) {
                    ensure_active(cancel)?;
                    let sx = if reverse_x { sw - 1 - y } else { y };
                    let row = &mut dest[y * w + x0..y * w + x1];
                    for (x, pixel) in (x0..x1).zip(row) {
                        let sy = if reverse_y { sh - 1 - x } else { x };
                        *pixel = source[sy * sw + sx];
                    }
                }
            }
        }
        rgba
    };
    Ok(ImagePreview {
        width,
        height,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jpeg_fit_preserves_oriented_quadrants_and_original_dimensions() {
        let bytes = include_bytes!("../tests/fixtures/preview-oriented-quadrants.jpg");
        let cancelled = std::cell::Cell::new(false);
        let cancel = || cancelled.get();
        let fit = PreviewSize::Fit {
            width: 8,
            height: 13,
        };
        let out = decode_preview_image(bytes, PreviewFormat::Jpeg, fit, &cancel).unwrap();
        assert_eq!((out.source_width, out.source_height), (32, 64));
        assert_eq!((out.image.width, out.image.height), (6, 13));
        // Source orientation 6 rotates clockwise. Verify away from JPEG edges.
        for (x, y, color) in [
            (1, 2, [0, 0, 255]),
            (4, 2, [255, 0, 0]),
            (1, 10, [255, 255, 0]),
            (4, 10, [0, 255, 0]),
        ] {
            let offset = (y * 6 + x) * 4;
            assert!(
                out.image.rgba[offset..offset + 3]
                    .iter()
                    .zip(color)
                    .all(|(a, b)| a.abs_diff(b) <= 12)
            );
            assert_eq!(out.image.rgba[offset + 3], 255);
        }
        let full = decode_preview_image(bytes, PreviewFormat::Jpeg, PreviewSize::Original, &cancel)
            .unwrap();
        assert_eq!((full.image.width, full.image.height), (32, 64));
        assert_eq!(full.timings.backend, "zune-jpeg");
        let mut truncated = bytes[..bytes.len() / 2].to_vec();
        truncated.extend_from_slice(&[0xff, 0xd9]);
        assert!(decode_preview_image(&truncated, PreviewFormat::Jpeg, fit, &cancel).is_err());
    }

    #[test]
    fn fit_handles_transparency_no_upscale_and_zero_viewports() {
        let bytes = fixture_png(
            2,
            1,
            png::ColorType::Rgba,
            &[255, 0, 0, 0, 0, 0, 255, 255],
            false,
        );
        let cancelled = std::cell::Cell::new(false);
        let cancel = || cancelled.get();
        let run = |w, h| {
            decode_preview_image(
                &bytes,
                PreviewFormat::Png,
                PreviewSize::Fit {
                    width: w,
                    height: h,
                },
                &cancel,
            )
        };
        assert_eq!(run(1, 1).unwrap().image.rgba, [0, 0, 255, 128]);
        assert_eq!(run(u32::MAX, u32::MAX).unwrap().image.width, 2);
        assert!(matches!(run(0, 100), Err(ImageDecodeError::ImageLimit)));
        cancelled.set(true);
        assert!(matches!(run(1, 1), Err(ImageDecodeError::Cancelled)));
    }

    #[test]
    fn jpeg_quick_preview_decodes_progressive_gray_and_honors_orientation() {
        let source = b"\xFF\xD8\xFF\xE0\x00\x10\x4A\x46\x49\x46\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xFF\xE1\x00\x22\x45\x78\x69\x66\x00\x00\x4D\x4D\x00\x2A\x00\x00\x00\x08\x00\x01\x01\x12\x00\x03\x00\x00\x00\x01\x00\x06\x00\x00\x00\x00\x00\x00\xFF\xDB\x00\x43\x00\x03\x02\x02\x03\x02\x02\x03\x03\x02\x03\x03\x03\x03\x03\x04\x07\x05\x04\x04\x04\x04\x09\x06\x07\x05\x07\x0A\x09\x0B\x0B\x0A\x09\x0A\x0A\x0C\x0D\x11\x0E\x0C\x0C\x10\x0C\x0A\x0A\x0E\x14\x0F\x10\x11\x12\x13\x13\x13\x0B\x0E\x14\x16\x14\x12\x16\x11\x12\x13\x12\xFF\xC2\x00\x0B\x08\x00\x02\x00\x03\x01\x01\x11\x00\xFF\xC4\x00\x14\x00\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x07\xFF\xDA\x00\x08\x01\x01\x00\x00\x00\x01\x14\xFF\xC4\x00\x14\x10\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\xFF\xDA\x00\x08\x01\x01\x00\x01\x05\x02\x7F\xFF\xC4\x00\x14\x10\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\xFF\xDA\x00\x08\x01\x01\x00\x06\x3F\x02\x7F\xFF\xC4\x00\x14\x10\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\xFF\xDA\x00\x08\x01\x01\x00\x01\x3F\x21\x7F\xFF\xDA\x00\x08\x01\x01\x00\x00\x00\x10\xFF\x00\xFF\xC4\x00\x14\x10\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\xFF\xDA\x00\x08\x01\x01\x00\x01\x3F\x10\x7F\xFF\xD9";
        let cancelled = std::cell::Cell::new(false);
        let cancel = || cancelled.get();
        let image = decode_jpeg(source, &cancel).unwrap();
        assert_eq!((image.width, image.height), (2, 3));
        assert_eq!(image.rgba, [48, 48, 48, 255].repeat(6));
        assert!(matches!(
            decode_jpeg(&source[..source.len() - 2], &cancel),
            Err(ImageDecodeError::NotJpeg)
        ));
        assert!(matches!(
            decode_jpeg(&vec![0; IMAGE_PREVIEW_BYTE_LIMIT + 1], &cancel),
            Err(ImageDecodeError::ImageLimit)
        ));
        cancelled.set(true);
        assert!(matches!(
            decode_jpeg(source, &cancel),
            Err(ImageDecodeError::Cancelled)
        ));
    }

    #[test]
    fn jpeg_exif_orientation_transforms_each_non_square_axis_and_mirror() {
        let cancelled = std::cell::Cell::new(false);
        let cancel = || cancelled.get();
        for (orientation, order) in [
            (1, [1, 2, 3, 4, 5, 6]),
            (2, [3, 2, 1, 6, 5, 4]),
            (3, [6, 5, 4, 3, 2, 1]),
            (4, [4, 5, 6, 1, 2, 3]),
            (5, [1, 4, 2, 5, 3, 6]),
            (6, [4, 1, 5, 2, 6, 3]),
            (7, [6, 3, 5, 2, 4, 1]),
            (8, [3, 6, 2, 5, 1, 4]),
        ] {
            let image = ImagePreview {
                width: 3,
                height: 2,
                rgba: (1..=6).flat_map(|i| [i, i, i, 255]).collect(),
            };
            let result = orient_image(image, orientation, &cancel).unwrap();
            assert_eq!(
                (result.width, result.height),
                if orientation >= 5 { (2, 3) } else { (3, 2) }
            );
            assert_eq!(
                result
                    .rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|rgba| rgba[0])
                    .collect::<Vec<_>>(),
                order
            );
        }
        assert_eq!(exif_orientation(b"II\x2A\x00\xFF\xFF\xFF\xFF"), None);
        assert_eq!(exif_orientation(b"MM\x00\x2A\x00\x00\x00\x08\x00\x01\x01\x12\x00\x03\x00\x00\x00\x01\x00\x08\x00\x00"), Some(8));
    }

    fn reference_into_rgba(
        samples: ImageSamples,
        cancel: &dyn Fn() -> bool,
    ) -> Result<ImagePreview, ImageDecodeError> {
        let ImageSamples {
            width,
            height,
            layout,
            bytes,
        } = samples;
        let rgba = if layout == SampleLayout::Rgba {
            bytes
        } else {
            let pixels = width as usize * height as usize;
            let channels = match layout {
                SampleLayout::Gray => 1,
                SampleLayout::GrayAlpha => 2,
                SampleLayout::Rgb => 3,
                SampleLayout::Rgba => unreachable!(),
            };
            let mut rgba = Vec::with_capacity(pixels * 4);
            for row in bytes.chunks_exact(width as usize * channels) {
                ensure_active(cancel)?;
                for pixel in row.chunks_exact(channels) {
                    let color = match *pixel {
                        [l] => [l, l, l, 255],
                        [l, a] => [l, l, l, a],
                        [r, g, b] => [r, g, b, 255],
                        _ => return Err(ImageDecodeError::NotStaticPng),
                    };
                    rgba.extend_from_slice(&color);
                }
            }
            rgba
        };
        Ok(ImagePreview {
            width,
            height,
            rgba,
        })
    }

    #[test]
    fn packed_rgba_expansion_preserves_bytes_and_row_cancellation() {
        for layout in [
            SampleLayout::Gray,
            SampleLayout::GrayAlpha,
            SampleLayout::Rgb,
            SampleLayout::Rgba,
        ] {
            for width in [1, 3, 17, 127] {
                for height in [1, 2, 9] {
                    let samples = || ImageSamples {
                        width,
                        height,
                        layout,
                        bytes: (0..width as usize * height as usize * layout.channels())
                            .map(|i| (i.wrapping_mul(119) ^ (i >> 3)) as u8)
                            .collect(),
                    };
                    for stop in 0..=height as usize + 1 {
                        let count = std::cell::Cell::new(0);
                        let cancel = || {
                            let n = count.get();
                            count.set(n + 1);
                            n == stop
                        };
                        let before = reference_into_rgba(samples(), &cancel);
                        let calls = count.replace(0);
                        let after = into_rgba(samples(), &cancel);
                        assert_eq!(count.get(), calls);
                        assert_eq!(before, after);
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "release-only paired timing"]
    fn compare_packed_rgba_expansion() {
        use std::{hint::black_box, time::Instant};
        for (name, color, layout) in [
            ("Gray", png::ColorType::Grayscale, SampleLayout::Gray),
            (
                "GrayAlpha",
                png::ColorType::GrayscaleAlpha,
                SampleLayout::GrayAlpha,
            ),
            ("Rgb", png::ColorType::Rgb, SampleLayout::Rgb),
        ] {
            let (width, height) = (3840, 2160);
            for texture in [false, true] {
                let channels = layout.channels();
                let bytes: Vec<u8> = (0..width as usize * height as usize * channels)
                    .map(|i| {
                        if texture {
                            ((i % 257).wrapping_mul(7) ^ ((i / 4096) % 251)) as u8
                        } else {
                            (((i / channels % width as usize) / 320) * 17
                                + ((i / (width as usize * channels)) / 360) * 29
                                + (i % channels) * 47) as u8
                        }
                    })
                    .collect();
                let png = fixture_png(width, height, color, &bytes, false);
                assert!(png.len() <= IMAGE_PREVIEW_BYTE_LIMIT);
                let samples = || ImageSamples {
                    width,
                    height,
                    layout,
                    bytes: bytes.clone(),
                };
                let expected = reference_into_rgba(samples(), &|| false).unwrap();
                for full in [false, true] {
                    for control in [false, true] {
                        for pair in 0..if control { 10 } else { 26 } {
                            for second in if pair % 2 == 0 {
                                [false, true]
                            } else {
                                [true, false]
                            } {
                                let prepared = (!full).then(samples);
                                let start = Instant::now();
                                let input = prepared.unwrap_or_else(|| {
                                    decode_png_samples(&png, Consumer::Preview, &|| false).unwrap()
                                });
                                let image = if second && !control {
                                    into_rgba(black_box(input), &|| false).unwrap()
                                } else {
                                    reference_into_rgba(black_box(input), &|| false).unwrap()
                                };
                                let ns = start.elapsed().as_nanos();
                                assert_eq!(image, expected);
                                println!(
                                    "RGBA,{name},{texture},{full},{control},{pair},{second},{ns}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    fn fixture_png(
        width: u32,
        height: u32,
        color: png::ColorType,
        samples: &[u8],
        animated: bool,
    ) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, width, height);
            encoder.set_color(color);
            if animated {
                encoder.set_animated(1, 0).unwrap();
            }
            let mut writer = encoder.write_header().unwrap();
            if !samples.is_empty() {
                writer.write_image_data(samples).unwrap();
            }
        }
        bytes
    }

    #[test]
    fn static_png_returns_exact_straight_alpha_pixels() {
        let cancelled = std::cell::Cell::new(false);
        let cancel = || cancelled.get();
        let bytes = fixture_png(2, 1, png::ColorType::Rgb, &[255, 0, 0, 0, 0, 255], false);
        let image = decode_png(&bytes, Consumer::Preview, &cancel).unwrap();
        assert_eq!((image.width, image.height), (2, 1));
        assert_eq!(image.rgba, [255, 0, 0, 255, 0, 0, 255, 255]);
        let gray = fixture_png(1, 1, png::ColorType::GrayscaleAlpha, &[20, 90], false);
        assert_eq!(
            decode_png(&gray, Consumer::Preview, &cancel).unwrap().rgba,
            [20, 20, 20, 90]
        );
        let rgba = fixture_png(1, 1, png::ColorType::Rgba, &[2, 4, 6, 8], false);
        assert_eq!(
            decode_png(&rgba, Consumer::Preview, &cancel).unwrap().rgba,
            [2, 4, 6, 8]
        );
    }

    #[test]
    fn packed_png_fit_preserves_palette_and_transparency_expansion() {
        use png::ColorType::*;
        type PngFixture = (png::ColorType, &'static [u8], &'static [u8], &'static [u8]);
        let cases: &[PngFixture] = &[
            (Grayscale, &[10, 20, 50, 255], &[], &[]),
            (Grayscale, &[10, 20, 50, 255], &[], &[0, 10]),
            (GrayscaleAlpha, &[255, 0, 0, 0, 20, 128, 80, 255], &[], &[]),
            (
                Rgb,
                &[1, 2, 3, 40, 50, 60, 80, 90, 100, 200, 201, 202],
                &[],
                &[],
            ),
            (
                Rgb,
                &[1, 2, 3, 40, 50, 60, 80, 90, 100, 200, 201, 202],
                &[],
                &[0, 1, 0, 2, 0, 3],
            ),
            (
                Indexed,
                &[0, 1, 2, 1],
                &[255, 0, 0, 0, 255, 0, 0, 0, 255],
                &[],
            ),
            (
                Indexed,
                &[0, 1, 2, 1],
                &[255, 0, 0, 0, 255, 0, 0, 0, 255],
                &[0, 127, 255],
            ),
        ];
        for &(color, pixels, palette, trns) in cases {
            let mut bytes = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut bytes, 2, 2);
                encoder.set_color(color);
                if !palette.is_empty() {
                    encoder.set_palette(palette);
                }
                if !trns.is_empty() {
                    encoder.set_trns(trns);
                }
                encoder
                    .write_header()
                    .unwrap()
                    .write_image_data(pixels)
                    .unwrap();
            }
            let cancel = || false;
            let expected = fit_image(
                decode_png(&bytes, Consumer::Preview, &cancel).unwrap(),
                1,
                1,
                &cancel,
            )
            .unwrap();
            let preview = decode_preview_image(
                &bytes,
                PreviewFormat::Png,
                PreviewSize::Fit {
                    width: 1,
                    height: 1,
                },
                &cancel,
            )
            .unwrap();
            assert_eq!(preview.image, expected, "{color:?}, tRNS={trns:?}");
            assert_eq!(
                decode_viewer_thumbnail(&bytes, PreviewFormat::Png, 1, &cancel).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn viewer_original_matches_shared_preview_and_leaves_extended_formats_to_its_fallback() {
        let cancel = || false;
        let jpeg = include_bytes!("../tests/fixtures/preview-oriented-quadrants.jpg");
        let png = fixture_png(
            2,
            1,
            png::ColorType::Rgba,
            &[2, 4, 6, 8, 1, 3, 5, 255],
            false,
        );
        for (source, format) in [(&jpeg[..], PreviewFormat::Jpeg), (&png, PreviewFormat::Png)] {
            let preview =
                decode_preview_image(source, format, PreviewSize::Original, &cancel).unwrap();
            assert_eq!(
                into_rgba(
                    decode_viewer_samples(source, format, &cancel).unwrap(),
                    &cancel
                )
                .unwrap(),
                preview.image
            );
        }

        let mut sixteen_bit = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut sixteen_bit, 1, 1);
            encoder.set_depth(png::BitDepth::Sixteen);
            encoder.set_color(png::ColorType::Grayscale);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&[0x77, 0xff])
                .unwrap();
        }
        assert!(
            decode_preview_image(
                &sixteen_bit,
                PreviewFormat::Png,
                PreviewSize::Original,
                &cancel
            )
            .is_ok()
        );
        assert_eq!(
            decode_viewer_samples(&sixteen_bit, PreviewFormat::Png, &cancel).err(),
            Some(ImageDecodeError::NotStaticPng)
        );
    }

    #[test]
    fn png_preview_rejects_bad_animation_oversize_and_cancelled_input() {
        let cancelled = std::cell::Cell::new(false);
        let cancel = || cancelled.get();
        let animated = fixture_png(1, 1, png::ColorType::Rgb, &[255, 0, 0], true);
        assert!(matches!(
            decode_png(&animated, Consumer::Preview, &cancel),
            Err(ImageDecodeError::NotStaticPng)
        ));
        let huge = fixture_png(3200, 3200, png::ColorType::Rgba, &[], false);
        assert!(matches!(
            decode_png(&huge, Consumer::Preview, &cancel),
            Err(ImageDecodeError::ImageLimit)
        ));
        assert!(matches!(
            decode_png(
                &vec![0; IMAGE_PREVIEW_BYTE_LIMIT + 1],
                Consumer::Preview,
                &cancel
            ),
            Err(ImageDecodeError::ImageLimit)
        ));
        assert!(matches!(
            decode_png(b"not a PNG", Consumer::Preview, &cancel),
            Err(ImageDecodeError::NotStaticPng)
        ));
        let good = fixture_png(1, 1, png::ColorType::Rgb, &[255, 0, 0], false);
        assert!(matches!(
            decode_png(&good[..good.len() - 13], Consumer::Preview, &cancel),
            Err(ImageDecodeError::NotStaticPng)
        ));
        cancelled.set(true);
        assert!(matches!(
            decode_png(&good, Consumer::Preview, &cancel),
            Err(ImageDecodeError::Cancelled)
        ));
    }

    #[test]
    fn unusual_jpeg_colour_fallback_keeps_reference_alpha_filtering() {
        // Synthetic 16x8 CMYK gradient, Pillow 13.0.0, quality=85, baseline.
        // The locked zune decoder does not fill every alpha in this mapping;
        // optimization must not silently turn those pixels opaque.
        let bytes = include_bytes!("../tests/fixtures/preview-cmyk.jpg");
        let cancelled = std::cell::Cell::new(false);
        let cancel = || cancelled.get();
        let original = decode_jpeg(bytes, &cancel).unwrap();
        let expected = fit_image(original, 6, 3, &cancel).unwrap();
        let fitted = decode_preview_image(
            bytes,
            PreviewFormat::Jpeg,
            PreviewSize::Fit {
                width: 6,
                height: 3,
            },
            &cancel,
        )
        .unwrap();
        assert_eq!(fitted.timings.backend, "zune-jpeg");
        assert_eq!(fitted.image, expected);
    }
}

#[cfg(test)]
mod orientation_performance {
    use super::*;
    use std::cell::Cell;

    fn reference(image: ImagePreview, orientation: u16) -> ImagePreview {
        let (source_w, source_h) = (image.width, image.height);
        let (width, height) = if orientation >= 5 {
            (source_h, source_w)
        } else {
            (source_w, source_h)
        };
        let mut rgba = Vec::with_capacity(image.rgba.len());
        for y in 0..height {
            for x in 0..width {
                let (sx, sy) = match orientation {
                    2 => (source_w - 1 - x, y),
                    3 => (source_w - 1 - x, source_h - 1 - y),
                    4 => (x, source_h - 1 - y),
                    5 => (y, x),
                    6 => (y, source_h - 1 - x),
                    7 => (source_w - 1 - y, source_h - 1 - x),
                    8 => (source_w - 1 - y, x),
                    _ => unreachable!(),
                };
                let offset = ((sy * source_w + sx) * 4) as usize;
                rgba.extend_from_slice(&image.rgba[offset..offset + 4]);
            }
        }
        ImagePreview {
            width,
            height,
            rgba,
        }
    }

    fn fixture(width: u32, height: u32) -> ImagePreview {
        ImagePreview {
            width,
            height,
            rgba: (0..width * height)
                .flat_map(|i| {
                    [
                        (i * 31 + i / 13) as u8,
                        (i * 17 + i / 19) as u8,
                        (i * 3 + i / 7) as u8,
                        (i * 11 + i / 5) as u8,
                    ]
                })
                .collect(),
        }
    }

    #[test]
    fn orientation_tiles_match_reference_and_cancel_without_publication() {
        for (w, h) in [
            (1, 1),
            (1, 67),
            (68, 1),
            (31, 33),
            (32, 64),
            (33, 65),
            (97, 71),
        ] {
            for orientation in 2..=8 {
                let expected = reference(fixture(w, h), orientation);
                assert_eq!(
                    orient_image(fixture(w, h), orientation, &|| false).unwrap(),
                    expected
                );
                let polls = Cell::new(0);
                assert!(matches!(
                    orient_image(fixture(w, h), orientation, &|| {
                        polls.set(polls.get() + 1);
                        true
                    }),
                    Err(ImageDecodeError::Cancelled)
                ));
                assert_eq!(polls.get(), 1);
                if expected.height >= 2 {
                    let polls = Cell::new(0);
                    assert!(matches!(
                        orient_image(fixture(w, h), orientation, &|| {
                            polls.set(polls.get() + 1);
                            polls.get() >= 2
                        }),
                        Err(ImageDecodeError::Cancelled)
                    ));
                }
            }
        }
    }

    #[test]
    #[ignore = "paired large-raster orientation benchmark"]
    fn compare_orientation_performance() {
        for orientation in 5..=8 {
            let input = fixture(3071, 2699);
            let copy = || ImagePreview {
                width: input.width,
                height: input.height,
                rgba: input.rgba.clone(),
            };
            let expected = reference(copy(), orientation);
            let mut baseline = Vec::new();
            let mut candidate = Vec::new();
            for trial in 0..10 {
                // Cloning is outside the timed transformation.
                let mut run = |new: bool| {
                    let image = copy();
                    let start = Instant::now();
                    let result = if new {
                        orient_image(image, orientation, &|| false).unwrap()
                    } else {
                        reference(image, orientation)
                    };
                    let elapsed = start.elapsed().as_secs_f64() * 1000.;
                    assert_eq!(result, expected);
                    if new {
                        candidate.push(elapsed);
                    } else {
                        baseline.push(elapsed);
                    }
                };
                if trial % 2 == 0 {
                    run(false);
                    run(true);
                } else {
                    run(true);
                    run(false);
                }
            }
            baseline.sort_by(f64::total_cmp);
            candidate.sort_by(f64::total_cmp);
            eprintln!("orientation {orientation}: baseline {baseline:?}, candidate {candidate:?}");
        }
    }
}
