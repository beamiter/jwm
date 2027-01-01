//! Bounded PNG and JPEG decode, EXIF orientation and aspect-preserving resampling.
#[cfg(all(feature = "disk-cache", target_os = "linux"))]
pub mod disk_cache;
mod fit;
mod icc;
#[cfg(target_os = "linux")]
pub mod jpeg_batch_wire;
#[cfg(target_os = "linux")]
pub mod jpeg_fd;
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
    pub streamed: bool,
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
    let (reader, expected, pixels) = open_png(bytes, consumer, cancel)?;
    decode_png_reader(reader, expected, pixels, cancel)
}

type PngReader<'a> = png::Reader<Cursor<&'a [u8]>>;

fn open_png<'a>(
    bytes: &'a [u8],
    consumer: Consumer,
    cancel: &dyn Fn() -> bool,
) -> Result<(PngReader<'a>, (u32, u32), usize), ImageDecodeError> {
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
    let reader = decoder.read_info().map_err(png_error)?;
    let info = reader.info();
    if info.is_animated()
        || (matches!(consumer, Consumer::Viewer)
            && (info.bit_depth == png::BitDepth::Sixteen || info.exif_metadata.is_some()))
    {
        return Err(ImageDecodeError::NotStaticPng);
    }
    Ok((reader, expected, pixels))
}

fn decode_png_reader(
    mut reader: PngReader<'_>,
    expected: (u32, u32),
    pixels: usize,
    cancel: &dyn Fn() -> bool,
) -> Result<ImageSamples, ImageDecodeError> {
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
    let channels = samples.layout.channels();
    // Large packed originals otherwise keep the complete input and
    // RGBA output simultaneously. Leave small and noncanonical rasters
    // on the established forward conversion path.
    if samples.layout != SampleLayout::Rgba
        && check_image_size(samples.width, samples.height)
            .is_ok_and(|pixels| pixels >= 2_000_000 && pixels * channels == samples.bytes.len())
    {
        return expand_large_packed_rgba(samples, cancel);
    }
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

fn expand_large_packed_rgba(
    samples: ImageSamples,
    cancel: &dyn Fn() -> bool,
) -> Result<ImagePreview, ImageDecodeError> {
    let ImageSamples {
        width,
        height,
        layout,
        mut bytes,
    } = samples;
    if layout == SampleLayout::Rgba {
        return Ok(ImagePreview {
            width,
            height,
            rgba: bytes,
        });
    }
    let channels = layout.channels();
    let row = width as usize * channels;
    let out_row = width as usize * 4;
    let rows = height as usize;
    let out_len = rows * out_row;
    if row == 0 || rows == 0 || row * rows != bytes.len() {
        return Err(ImageDecodeError::ImageLimit);
    }
    ensure_active(cancel)?;
    bytes
        .try_reserve_exact(out_len - bytes.len())
        .map_err(|_| ImageDecodeError::ImageLimit)?;
    // The existing allocation may move during growth. Initialize the
    // expanded tail in cancellable chunks before walking rows backwards.
    while bytes.len() < out_len {
        ensure_active(cancel)?;
        let next = out_len.min(bytes.len() + 256 * 1024);
        bytes.resize(next, 0);
    }
    // Only the first few rows overlap their expanded destination;
    // a single row scratch keeps these writes disjoint.
    let mut scratch = vec![0; out_row];
    for y in (0..rows).rev() {
        ensure_active(cancel)?;
        let end = (y + 1) * row;
        let start = y * out_row;
        let (source, dest) = if end <= start {
            let (before, after) = bytes.split_at_mut(start);
            (&before[y * row..end], &mut after[..out_row])
        } else {
            (&bytes[y * row..end], scratch.as_mut_slice())
        };
        let out = dest.as_chunks_mut::<4>().0;
        match layout {
            SampleLayout::Gray => {
                for (&l, p) in source.iter().zip(out) {
                    *p = [l, l, l, 255];
                }
            }
            SampleLayout::GrayAlpha => {
                for (&[l, a], p) in source.as_chunks::<2>().0.iter().zip(out) {
                    *p = [l, l, l, a];
                }
            }
            SampleLayout::Rgb => {
                for (&[r, g, b], p) in source.as_chunks::<3>().0.iter().zip(out) {
                    *p = [r, g, b, 255];
                }
            }
            SampleLayout::Rgba => unreachable!(),
        }
        if end > start {
            bytes[start..start + out_row].copy_from_slice(&scratch);
        }
    }
    Ok(ImagePreview {
        width,
        height,
        rgba: bytes,
    })
}
enum StreamFit {
    Ineligible,
    Restart,
    Image(SizedImagePreview),
}

fn streaming_square_factor(
    source: (u32, u32),
    width: u32,
    height: u32,
    channels: usize,
) -> Option<u32> {
    let scale = source.0 / width;
    // 4K (3840×2160) to the 192px gallery edge is exactly 20:1.
    // Keep the previous worst-case band allocation (8192 × 16 × RGBA)
    // and do not admit other previously unmeasured large factors.
    let eligible = matches!(scale, 2..=16)
        || (scale == 20 && u64::from(source.0) * 20 * channels as u64 <= 8192 * 16 * 4);
    (source.0.is_multiple_of(width)
        && source.1.is_multiple_of(height)
        && scale == source.1 / height
        && eligible)
        .then_some(scale)
}

/// Fit eligible noninterlaced PNGs one output row at a time. No full
/// source-size raster is needed; the complete CRC/trailer validation
/// still completes before any result is returned.
fn try_stream_png_fit(
    reader: &mut PngReader<'_>,
    source: (u32, u32),
    pixels: usize,
    size: PreviewSize,
    start: Instant,
    cancel: &dyn Fn() -> bool,
) -> Result<StreamFit, ImageDecodeError> {
    if !matches!(size, PreviewSize::Fit { .. }) {
        return Ok(StreamFit::Ineligible);
    }
    let info = reader.info();
    if info.interlaced
        || info.icc_profile.is_some()
        || info.frame_control.is_some()
        || (info.width, info.height) != source
    {
        return Ok(StreamFit::Ineligible);
    }
    let Ok((width, height)) = size.dimensions(source.0, source.1) else {
        return Ok(StreamFit::Ineligible);
    };
    let (color, depth) = reader.output_color_type();
    if depth != png::BitDepth::Eight || color == png::ColorType::Indexed {
        return Ok(StreamFit::Ineligible);
    }
    let channels = color.samples();
    let square = streaming_square_factor(source, width, height, channels).is_some();
    let fractional = !source.0.is_multiple_of(width) || !source.1.is_multiple_of(height);
    if !square && !fractional {
        return Ok(StreamFit::Ineligible);
    }
    // The packed grayscale filter was already fast; streamed weighted
    // grayscale did not improve the paired 5x latency. Small footprints
    // are outside this measured optimization.
    if !square && (channels == 1 || source.0 / width < 3 || source.1 / height < 3) {
        return Ok(StreamFit::Ineligible);
    }
    let output_bytes = reader
        .output_buffer_size()
        .filter(|n| *n <= pixels * 4)
        .ok_or(ImageDecodeError::ImageLimit)?;
    if output_bytes != pixels * channels {
        return Err(ImageDecodeError::NotStaticPng);
    }
    let mut timings = PreviewDecodeTimings {
        backend: "png",
        streamed: true,
        decode: start.elapsed(),
        ..Default::default()
    };
    macro_rules! choose_scale {
        ($channels:literal) => {
            if !square {
                stream_fractional::<$channels>(reader, source, width, height, cancel, &mut timings)
            } else {
                match source.0 / width {
                    2 => stream_bands::<$channels, 2>(reader, width, height, cancel, &mut timings),
                    3 => stream_bands::<$channels, 3>(reader, width, height, cancel, &mut timings),
                    4 => stream_bands::<$channels, 4>(reader, width, height, cancel, &mut timings),
                    5 => stream_bands::<$channels, 5>(reader, width, height, cancel, &mut timings),
                    6 => stream_bands::<$channels, 6>(reader, width, height, cancel, &mut timings),
                    8 => stream_bands::<$channels, 8>(reader, width, height, cancel, &mut timings),
                    12 => {
                        stream_bands::<$channels, 12>(reader, width, height, cancel, &mut timings)
                    }
                    16 => {
                        stream_bands::<$channels, 16>(reader, width, height, cancel, &mut timings)
                    }
                    _ => stream_bands::<$channels, 0>(reader, width, height, cancel, &mut timings),
                }
            }
        };
    }
    let image = match channels {
        1 => choose_scale!(1),
        2 => choose_scale!(2),
        3 => choose_scale!(3),
        4 => choose_scale!(4),
        _ => return Err(ImageDecodeError::NotStaticPng),
    }?;
    // Metadata that only becomes visible after finishing must still receive
    // the same full-sample normalization as the original path.
    if reader.info().icc_profile.is_some()
        || reader.info().is_animated()
        || reader.info().frame_control.is_some()
    {
        return Ok(StreamFit::Restart);
    }
    Ok(StreamFit::Image(SizedImagePreview {
        source_width: source.0,
        source_height: source.1,
        image,
        timings,
    }))
}

// Accumulate four straight RGBA pixels at a time without intermediate
// rounding. Each product is at most 65025 and the 12×12 output footprint
// fits in u32; widening is unsigned. The alpha lane multiplies by one.
#[cfg(target_arch = "x86_64")]
fn stream_rgba_band<const S: usize>(band: &[u8], width: usize, rgba: &mut Vec<u8>) {
    use std::arch::x86_64::*;
    let stride = width * S * 4;
    let span = S * 4;
    let area = (S * S) as u32;
    // SAFETY: SSE2 is baseline on x86_64. Each unaligned load is from a
    // complete 16-byte chunk of a bounded, complete pixel span.
    unsafe {
        let zero = _mm_setzero_si128();
        let mask = _mm_set_epi16(0, -1, -1, -1, 0, -1, -1, -1);
        let ones = _mm_set_epi16(1, 0, 0, 0, 1, 0, 0, 0);
        for x in 0..width {
            let offset = x * span;
            let mut sums = zero;
            for row in band.chunks_exact(stride) {
                for pixels in row[offset..offset + span].as_chunks::<16>().0 {
                    let input = _mm_loadu_si128(pixels.as_ptr().cast());
                    for pair in [
                        _mm_unpacklo_epi8(input, zero),
                        _mm_unpackhi_epi8(input, zero),
                    ] {
                        let alpha = _mm_shufflehi_epi16::<255>(_mm_shufflelo_epi16::<255>(pair));
                        let factor = _mm_or_si128(_mm_and_si128(alpha, mask), ones);
                        let product = _mm_mullo_epi16(pair, factor);
                        sums = _mm_add_epi32(sums, _mm_unpacklo_epi16(product, zero));
                        sums = _mm_add_epi32(sums, _mm_unpackhi_epi16(product, zero));
                    }
                }
            }
            let mut values = [0_u32; 4];
            _mm_storeu_si128(values.as_mut_ptr().cast(), sums);
            let a = values[3];
            rgba.extend_from_slice(&[
                (values[0] + a / 2).checked_div(a).unwrap_or(0) as u8,
                (values[1] + a / 2).checked_div(a).unwrap_or(0) as u8,
                (values[2] + a / 2).checked_div(a).unwrap_or(0) as u8,
                ((a + area / 2) / area) as u8,
            ]);
        }
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
thread_local! {
    static STREAM_RGBA_SCALAR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn stream_bands<const C: usize, const S: usize>(
    reader: &mut png::Reader<Cursor<&[u8]>>,
    width: u32,
    height: u32,
    cancel: &dyn Fn() -> bool,
    timings: &mut PreviewDecodeTimings,
) -> Result<ImagePreview, ImageDecodeError> {
    // Other admitted exact factors share one runtime specialization per
    // layout. Previously measured constant factors retain their specialization.
    // Admission requires equal, integral axes and a bounded band.
    let scale = if S == 0 {
        reader.info().width as usize / width as usize
    } else {
        S
    };
    let stride = width as usize * scale * C;
    let span = scale * C;
    let area = (scale * scale) as u32;
    let mut band = vec![0; stride * scale];
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for _ in 0..height {
        let start = Instant::now();
        for row in band.chunks_exact_mut(stride) {
            ensure_active(cancel)?;
            if reader.read_row(row).map_err(png_error)?.is_none() {
                return Err(ImageDecodeError::NotStaticPng);
            }
        }
        timings.decode += start.elapsed();
        let start = Instant::now();
        #[cfg(target_arch = "x86_64")]
        {
            let use_simd = C == 4 && matches!(S, 8 | 12);
            #[cfg(test)]
            let use_simd = use_simd && !STREAM_RGBA_SCALAR.get();
            if use_simd {
                stream_rgba_band::<S>(&band, width as usize, &mut rgba);
                timings.resize += start.elapsed();
                continue;
            }
        }
        for x in 0..width as usize {
            let mut rgb = [0_u32; 3];
            let mut alpha = 0_u32;
            let offset = x * span;
            for row in band.chunks_exact(stride) {
                for pixel in row[offset..offset + span].as_chunks::<C>().0 {
                    let a = if C == 2 || C == 4 {
                        u32::from(pixel[C - 1])
                    } else {
                        1
                    };
                    alpha += a;
                    rgb[0] += a * u32::from(pixel[0]);
                    if C >= 3 {
                        rgb[1] += a * u32::from(pixel[1]);
                        rgb[2] += a * u32::from(pixel[2]);
                    }
                }
            }
            if C <= 2 {
                rgb = [rgb[0]; 3];
            }
            let divisor = if C == 2 || C == 4 { alpha } else { area };
            for v in rgb {
                rgba.push((v + divisor / 2).checked_div(divisor).unwrap_or(0) as u8);
            }
            rgba.push(if C == 2 || C == 4 {
                ((alpha + area / 2) / area) as u8
            } else {
                255
            });
        }
        timings.resize += start.elapsed();
    }
    let start = Instant::now();
    if reader
        .read_row(&mut band[..stride])
        .map_err(png_error)?
        .is_some()
    {
        return Err(ImageDecodeError::NotStaticPng);
    }
    reader.finish().map_err(png_error)?;
    ensure_active(cancel)?;
    timings.decode += start.elapsed();
    Ok(ImagePreview {
        width,
        height,
        rgba,
    })
}

// One normalized source row and one horizontal sum per destination
// column. A source row shared by adjacent output rows is read and
// horizontally reduced only once. The same integer area weights as
// the full-raster path are used, without any intermediate rounding.
fn stream_fractional<const C: usize>(
    reader: &mut PngReader<'_>,
    source: (u32, u32),
    width: u32,
    height: u32,
    cancel: &dyn Fn() -> bool,
    timings: &mut PreviewDecodeTimings,
) -> Result<ImagePreview, ImageDecodeError> {
    let (sw, sh) = source;
    let columns: Vec<_> = (0..width)
        .map(|x| {
            let left = x * sw;
            let right = left + sw;
            let first = left / width;
            let last = (right - 1) / width;
            (
                first as usize * C,
                last as usize * C,
                ((first + 1) * width).min(right) - left,
                right - last * width,
            )
        })
        .collect();
    let mut row = vec![0; sw as usize * C];
    let mut horizontal = vec![[0_u32; 4]; width as usize];
    let mut sums = vec![[0_u64; 4]; width as usize];
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    let area = u64::from(sw) * u64::from(sh);
    let mut next = 0;
    for y in 0..height {
        let top = y * sh;
        let bottom = top + sh;
        sums.fill([0; 4]);
        for sy in top / height..bottom.div_ceil(height) {
            ensure_active(cancel)?;
            if sy == next {
                let t = Instant::now();
                if reader.read_row(&mut row).map_err(png_error)?.is_none() {
                    return Err(ImageDecodeError::NotStaticPng);
                }
                next += 1;
                timings.decode += t.elapsed();
                let t = Instant::now();
                for (out, &(first, last, lw, rw)) in horizontal.iter_mut().zip(&columns) {
                    let mut inner = [0_u32; 4];
                    let alpha = |p: &[u8]| {
                        if C == 2 || C == 4 {
                            u32::from(p[C - 1])
                        } else {
                            1
                        }
                    };
                    let add = |acc: &mut [u32; 4], p: &[u8], w: u32| {
                        let a = alpha(p) * w;
                        acc[0] += a * u32::from(p[0]);
                        if C >= 3 {
                            acc[1] += a * u32::from(p[1]);
                            acc[2] += a * u32::from(p[2]);
                        }
                        acc[3] += a;
                    };
                    if first != last {
                        for pixel in row[first + C..last].as_chunks::<C>().0 {
                            add(&mut inner, pixel, 1);
                        }
                        for v in &mut inner {
                            *v *= width;
                        }
                        add(&mut inner, &row[last..last + C], rw);
                    }
                    add(&mut inner, &row[first..first + C], lw);
                    *out = inner;
                }
                timings.resize += t.elapsed();
            }
            debug_assert_eq!(sy + 1, next);
            let t = Instant::now();
            let wy = u64::from(bottom.min((sy + 1) * height) - top.max(sy * height));
            for (acc, h) in sums.iter_mut().zip(&horizontal) {
                for (v, w) in acc.iter_mut().zip(h) {
                    *v += u64::from(*w) * wy;
                }
            }
            timings.resize += t.elapsed();
        }
        let t = Instant::now();
        for mut values in sums.iter().copied() {
            let a = values[3];
            if C <= 2 {
                values[1] = values[0];
                values[2] = values[0];
            }
            for v in &values[..3] {
                rgba.push(((v + a / 2).checked_div(a).unwrap_or(0)) as u8);
            }
            rgba.push(if C == 2 || C == 4 {
                ((a + area / 2) / area) as u8
            } else {
                255
            });
        }
        timings.resize += t.elapsed();
    }
    let start = Instant::now();
    if next != sh {
        return Err(ImageDecodeError::NotStaticPng);
    }
    if reader.read_row(&mut row).map_err(png_error)?.is_some() {
        return Err(ImageDecodeError::NotStaticPng);
    }
    reader.finish().map_err(png_error)?;
    ensure_active(cancel)?;
    timings.decode += start.elapsed();
    Ok(ImagePreview {
        width,
        height,
        rgba,
    })
}

fn finish_png_preview(
    samples: ImageSamples,
    size: PreviewSize,
    start: Instant,
    cancel: &dyn Fn() -> bool,
) -> Result<SizedImagePreview, ImageDecodeError> {
    let (source_width, source_height) = (samples.width, samples.height);
    let mut timings = PreviewDecodeTimings {
        backend: "png",
        ..Default::default()
    };
    let packed_fit = matches!(samples.layout, SampleLayout::Gray | SampleLayout::Rgb)
        || (samples.layout == SampleLayout::GrayAlpha
            && size.dimensions(source_width, source_height)? != (source_width, source_height));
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
            let (mut reader, expected, pixels) = open_png(bytes, Consumer::Preview, cancel)?;
            let samples =
                match try_stream_png_fit(&mut reader, expected, pixels, size, start, cancel)? {
                    StreamFit::Image(image) => return Ok(image),
                    StreamFit::Ineligible => decode_png_reader(reader, expected, pixels, cancel)?,
                    StreamFit::Restart => {
                        drop(reader);
                        decode_png_samples(bytes, Consumer::Preview, cancel)?
                    }
                };
            finish_png_preview(samples, size, start, cancel)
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
            if edge == 0 {
                // Preserve original error precedence for invalid dimensions.
                return Ok(fit_viewer_samples(
                    decode_viewer_samples(bytes, format, cancel)?,
                    size,
                    cancel,
                )?
                .image);
            }
            let start = Instant::now();
            // Preserve the Viewer decoder's stricter original admission
            // (for example 16-bit and EXIF PNGs) before attempting a fit.
            let (mut reader, source, pixels) = open_png(bytes, Consumer::Viewer, cancel)?;
            let dimensions = size.dimensions(source.0, source.1)?;
            // Only the proven exact-square filter is shared with gallery
            // thumbnails. Keep the original fractional/profiled fallback.
            // Smaller thumbnails and packed opaque grayscale do not
            // consistently benefit at the gallery's measured 192px edge.
            // Keep those original paths; expanded gray-alpha is eligible.
            let samples = if pixels >= 2_000_000
                && reader.output_color_type().0 != png::ColorType::Grayscale
                && streaming_square_factor(
                    source,
                    dimensions.0,
                    dimensions.1,
                    reader.output_color_type().0.samples(),
                )
                .is_some()
            {
                match try_stream_png_fit(&mut reader, source, pixels, size, start, cancel)? {
                    StreamFit::Image(image) if reader.info().exif_metadata.is_none() => {
                        return Ok(image.image);
                    }
                    StreamFit::Image(_) | StreamFit::Restart => {
                        drop(reader);
                        decode_png_samples(bytes, Consumer::Viewer, cancel)?
                    }
                    StreamFit::Ineligible => decode_png_reader(reader, source, pixels, cancel)?,
                }
            } else {
                decode_png_reader(reader, source, pixels, cancel)?
            };
            Ok(fit_viewer_samples(samples, size, cancel)?.image)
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
        // These orientations retain the dimensions. Reorder the owned RGBA
        // allocation instead of constructing a second image-sized buffer.
        // Poll once per logical row (including a one-row vertical flip);
        // cancelled, partially transformed pixels are never returned.
        let mut rgba = image.rgba;
        let pixels = rgba.as_chunks_mut::<4>().0;
        let w = source_w as usize;
        let h = source_h as usize;
        if orientation == 2 {
            for row in pixels.chunks_exact_mut(w) {
                ensure_active(cancel)?;
                row.reverse();
            }
        } else {
            for y in 0..h / 2 {
                ensure_active(cancel)?;
                let (before, after) = pixels.split_at_mut((h - 1 - y) * w);
                let top = &mut before[y * w..(y + 1) * w];
                let bottom = &mut after[..w];
                if orientation == 3 {
                    for (first, last) in top.iter_mut().zip(bottom.iter_mut().rev()) {
                        std::mem::swap(first, last);
                    }
                } else {
                    top.swap_with_slice(bottom);
                }
                ensure_active(cancel)?;
            }
            if !h.is_multiple_of(2) {
                ensure_active(cancel)?;
                if orientation == 3 {
                    pixels[h / 2 * w..(h / 2 + 1) * w].reverse();
                }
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
    fn large_packed_rgba_expansion_matches_forward_and_cancels() {
        for layout in [
            SampleLayout::Gray,
            SampleLayout::GrayAlpha,
            SampleLayout::Rgb,
        ] {
            for (width, height) in [(2049, 979), (819, 2443)] {
                let samples = || ImageSamples {
                    width,
                    height,
                    layout,
                    bytes: (0..width as usize * height as usize * layout.channels())
                        .map(|i| (i.wrapping_mul(119) ^ (i >> 3)) as u8)
                        .collect(),
                };
                let expected = reference_into_rgba(samples(), &|| false).unwrap();
                let count = std::cell::Cell::new(0);
                let result = into_rgba(samples(), &|| {
                    count.set(count.get() + 1);
                    false
                })
                .unwrap();
                assert_eq!(result, expected);
                let calls = count.get();
                assert!(calls > height as usize);
                for stop in [0, 1, calls - height as usize, calls - 1] {
                    count.set(0);
                    assert_eq!(
                        into_rgba(samples(), &|| {
                            let n = count.get();
                            count.set(n + 1);
                            n == stop
                        }),
                        Err(ImageDecodeError::Cancelled)
                    );
                    assert_eq!(count.get(), stop + 1);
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
    fn dimension_preserving_orientation_reuses_pixels_and_polls_every_row() {
        for (width, height) in [
            (1, 1),
            (17, 1),
            (1, 17),
            (19, 18),
            (19, 21),
            (32, 64),
            (257, 129),
        ] {
            for orientation in 2..=4 {
                let input = fixture(width, height);
                let allocation = input.rgba.as_ptr();
                let polls = Cell::new(0);
                let actual = orient_image(input, orientation, &|| {
                    polls.set(polls.get() + 1);
                    false
                })
                .unwrap();
                assert_eq!(actual.rgba.as_ptr(), allocation);
                assert_eq!(actual, reference(fixture(width, height), orientation));
                assert_eq!(polls.get(), height);
                for stop in 1..=height {
                    let polls = Cell::new(0);
                    assert!(matches!(
                        orient_image(fixture(width, height), orientation, &|| {
                            polls.set(polls.get() + 1);
                            polls.get() >= stop
                        }),
                        Err(ImageDecodeError::Cancelled)
                    ));
                    assert_eq!(polls.get(), stop);
                }
            }
        }
    }

    #[test]
    fn jpeg_exif_same_size_originals_match_both_consumers() {
        let original = include_bytes!("../tests/fixtures/preview-oriented-quadrants.jpg");
        let pattern = b"\x01\x12\x00\x03\x00\x00\x00\x01\x00\x06\x00\x00";
        let matches: Vec<_> = original
            .windows(pattern.len())
            .enumerate()
            .filter_map(|(i, field)| (field == pattern).then_some(i))
            .collect();
        assert_eq!(matches.len(), 1);
        let mut bytes = original.to_vec();
        let index = matches[0] + 9;
        bytes[index] = 1;
        let input =
            decode_preview_image(&bytes, PreviewFormat::Jpeg, PreviewSize::Original, &|| {
                false
            })
            .unwrap()
            .image;
        for orientation in 2..=4u16 {
            bytes[index] = orientation as u8;
            let expected = reference(
                ImagePreview {
                    width: input.width,
                    height: input.height,
                    rgba: input.rgba.clone(),
                },
                orientation,
            );
            let preview =
                decode_preview_image(&bytes, PreviewFormat::Jpeg, PreviewSize::Original, &|| {
                    false
                })
                .unwrap();
            assert_eq!(
                (preview.source_width, preview.source_height),
                (input.width, input.height)
            );
            assert_eq!(preview.image, expected);
            let viewer = decode_viewer_samples(&bytes, PreviewFormat::Jpeg, &|| false).unwrap();
            assert_eq!(
                (viewer.width, viewer.height, viewer.layout),
                (input.width, input.height, SampleLayout::Rgba)
            );
            assert_eq!(viewer.bytes, expected.rgba);
        }
    }

    fn previous_same_size_orientation(
        image: ImagePreview,
        orientation: u16,
        cancel: &dyn Fn() -> bool,
    ) -> Result<ImagePreview, ImageDecodeError> {
        let (source_w, source_h) = (image.width, image.height);
        let (width, height) = (source_w, source_h);
        let rgba = {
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
        };
        Ok(ImagePreview {
            width,
            height,
            rgba,
        })
    }

    #[test]
    #[ignore = "matched full raster dimension-preserving orientation benchmark"]
    fn compare_dimension_preserving_orientation() {
        for orientation in 2..=4 {
            for (width, height) in [(1920, 1080), (3840, 2160)] {
                let input = fixture(width, height);
                let expected = reference(fixture(width, height), orientation);
                for pair in 0..24 {
                    let aa = pair % 4 >= 2;
                    let mut elapsed = [0; 2];
                    for slot in [pair % 2, 1 - pair % 2] {
                        let image = ImagePreview {
                            width,
                            height,
                            rgba: input.rgba.clone(),
                        };
                        let start = Instant::now();
                        let actual = if slot == 0 || aa {
                            previous_same_size_orientation(image, orientation, &|| false).unwrap()
                        } else {
                            orient_image(image, orientation, &|| false).unwrap()
                        };
                        elapsed[slot] = start.elapsed().as_nanos();
                        assert_eq!(actual, expected);
                        std::hint::black_box(actual);
                    }
                    println!(
                        "flip_pair,{orientation},{width},{height},{pair},{},{},{}",
                        if aa { "AA" } else { "AB" },
                        elapsed[0],
                        elapsed[1]
                    );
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

#[cfg(test)]
mod streaming_png_probe {
    use super::*;
    fn full(
        bytes: &[u8],
        size: PreviewSize,
        cancel: &dyn Fn() -> bool,
    ) -> Result<SizedImagePreview, ImageDecodeError> {
        ensure_active(cancel)?;
        let start = Instant::now();
        let samples = decode_png_samples(bytes, Consumer::Preview, cancel)?;
        finish_png_preview(samples, size, start, cancel)
    }
    fn fixture(w: u32, h: u32, color: png::ColorType) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut data = Vec::with_capacity((w * h) as usize * color.samples());
        for y in 0..h {
            for x in 0..w {
                for c in 0..color.samples() as u32 {
                    data.push(((x / 7) * 13 + (y / 11) * 27 + c * 71 + (x % 5) * 3) as u8);
                }
            }
        }
        let mut enc = png::Encoder::new(&mut bytes, w, h);
        enc.set_color(color);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        enc.write_header().unwrap().write_image_data(&data).unwrap();
        bytes
    }
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn simd_rgba_band_matches_integer_oracle() {
        fn check<const S: usize>() {
            let mut state = 0x12345678_u32;
            for width in [1, 3, 31, 480] {
                for offset in 0..16 {
                    for mode in 0..4 {
                        let len = width * S * S * 4;
                        let mut data = vec![0; offset + len];
                        let band = &mut data[offset..];
                        for pixel in band.as_chunks_mut::<4>().0 {
                            for channel in pixel.iter_mut() {
                                state ^= state << 13;
                                state ^= state >> 17;
                                state ^= state << 5;
                                *channel = state as u8;
                            }
                            match mode {
                                0 => pixel[3] = 0,
                                1 => pixel[3] = 255,
                                2 => *pixel = [255; 4],
                                _ => {}
                            }
                        }
                        let mut expected = Vec::new();
                        for x in 0..width {
                            let mut sums = [0_u64; 4];
                            for row in band.chunks_exact(width * S * 4) {
                                for p in row[x * S * 4..(x + 1) * S * 4].as_chunks::<4>().0 {
                                    let a = u64::from(p[3]);
                                    for c in 0..3 {
                                        sums[c] += u64::from(p[c]) * a;
                                    }
                                    sums[3] += a;
                                }
                            }
                            let a = sums[3];
                            for v in &sums[..3] {
                                expected.push((v + a / 2).checked_div(a).unwrap_or(0) as u8);
                            }
                            let area = (S * S) as u64;
                            expected.push(((a + area / 2) / area) as u8);
                        }
                        let mut actual = Vec::new();
                        stream_rgba_band::<S>(band, width, &mut actual);
                        assert_eq!(expected, actual);
                    }
                }
            }
        }
        check::<8>();
        check::<12>();
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn simd_stream_rgba_matches_scalar_and_cancellation() {
        for scale in [8, 12] {
            let bytes = fixture(scale * 31, scale * 17, png::ColorType::Rgba);
            let size = PreviewSize::Fit {
                width: 31,
                height: 17,
            };
            for stop in [0, 1, 9, scale * 17, u32::MAX] {
                let run = |scalar| {
                    STREAM_RGBA_SCALAR.set(scalar);
                    let calls = std::cell::Cell::new(0_u32);
                    let result = decode_preview_image(&bytes, PreviewFormat::Png, size, &|| {
                        let n = calls.get();
                        calls.set(n + 1);
                        n >= stop
                    });
                    (result.map(|v| v.image), calls.get())
                };
                let a = run(true);
                let b = run(false);
                assert_eq!(a.0.as_ref().ok(), b.0.as_ref().ok());
                assert_eq!(
                    a.0.as_ref().err().map(ToString::to_string),
                    b.0.as_ref().err().map(ToString::to_string)
                );
                assert_eq!(a.1, b.1);
            }
        }
        STREAM_RGBA_SCALAR.set(false);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn simd_stream_rgba_preserves_viewer_thumbnail_pixels() {
        for (scale, edge) in [(8, 480), (12, 192)] {
            let bytes = fixture(edge * scale, edge * scale / 16 * 9, png::ColorType::Rgba);
            let run = |scalar| {
                STREAM_RGBA_SCALAR.set(scalar);
                decode_viewer_thumbnail(&bytes, PreviewFormat::Png, edge, &|| false).unwrap()
            };
            let a = run(true);
            let b = run(false);
            assert_eq!(a, b);
            let reference = fit_viewer_samples(
                decode_viewer_samples(&bytes, PreviewFormat::Png, &|| false).unwrap(),
                PreviewSize::Fit {
                    width: edge,
                    height: edge,
                },
                &|| false,
            )
            .unwrap()
            .image;
            assert_eq!(b, reference);
        }
        STREAM_RGBA_SCALAR.set(false);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    #[ignore = "matched scalar/SSE2 streamed PNG benchmark"]
    fn compare_simd_stream_rgba() {
        for scale in [8, 12] {
            let bytes = fixture(3840, 2160, png::ColorType::Rgba);
            let size = PreviewSize::Fit {
                width: 3840 / scale,
                height: 2160 / scale,
            };
            for control in [true, false] {
                for trial in 0..12 {
                    let run = |scalar| {
                        STREAM_RGBA_SCALAR.set(scalar || control);
                        let t = Instant::now();
                        let v = decode_preview_image(&bytes, PreviewFormat::Png, size, &|| false)
                            .unwrap();
                        assert!(v.timings.streamed);
                        (
                            v.image,
                            t.elapsed().as_secs_f64() * 1000.,
                            v.timings.resize.as_secs_f64() * 1000.,
                        )
                    };
                    let (a, b) = if trial % 2 == 0 {
                        (run(true), run(false))
                    } else {
                        let b = run(false);
                        (run(true), b)
                    };
                    assert_eq!(a.0, b.0);
                    println!(
                        "SIMD_STREAM,{scale},{control},{trial},{:.6},{:.6},{:.6},{:.6}",
                        a.1, b.1, a.2, b.2
                    );
                }
            }
        }
        STREAM_RGBA_SCALAR.set(false);
    }

    #[test]
    fn exact_stream_square_all_channels() {
        for color in [
            png::ColorType::Grayscale,
            png::ColorType::GrayscaleAlpha,
            png::ColorType::Rgb,
            png::ColorType::Rgba,
        ] {
            for s in (2..=16).chain([20]) {
                for (w, h) in [(1, 1), (7, 5), (13, 9), (97, 53)] {
                    let bytes = fixture(w * s, h * s, color);
                    let size = PreviewSize::Fit {
                        width: w,
                        height: h,
                    };
                    let old = full(&bytes, size, &|| false).unwrap();
                    let new =
                        decode_preview_image(&bytes, PreviewFormat::Png, size, &|| false).unwrap();
                    assert!(new.timings.streamed);
                    assert!(!old.timings.streamed);
                    assert_eq!(new.image, old.image);
                    let edge = w.max(h);
                    let gallery =
                        decode_viewer_thumbnail(&bytes, PreviewFormat::Png, edge, &|| false)
                            .unwrap();
                    let gallery_old = fit_viewer_samples(
                        decode_viewer_samples(&bytes, PreviewFormat::Png, &|| false).unwrap(),
                        PreviewSize::Fit {
                            width: edge,
                            height: edge,
                        },
                        &|| false,
                    )
                    .unwrap()
                    .image;
                    assert_eq!(gallery, gallery_old);
                    assert_eq!(gallery, old.image);
                    assert_eq!(
                        (new.source_width, new.source_height),
                        (old.source_width, old.source_height)
                    );
                    assert!(matches!(
                        decode_preview_image(&bytes, PreviewFormat::Png, size, &|| true),
                        Err(ImageDecodeError::Cancelled)
                    ));
                    // The last byte is a trailer checksum witness. Full reader finish cannot skip it.
                    let mut corrupt = bytes.clone();
                    *corrupt.last_mut().unwrap() ^= 1;
                    assert!(full(&corrupt, size, &|| false).is_err());
                    assert!(
                        decode_preview_image(&corrupt, PreviewFormat::Png, size, &|| false)
                            .is_err()
                    );
                }
            }
        }
    }

    #[test]
    fn additional_square_stream_keeps_cancellation_and_fallback_bounds() {
        let bytes = fixture(170, 110, png::ColorType::Rgba);
        let size = PreviewSize::Fit {
            width: 17,
            height: 11,
        };
        let checks = std::cell::Cell::new(0);
        assert!(matches!(
            decode_preview_image(&bytes, PreviewFormat::Png, size, &|| {
                checks.set(checks.get() + 1);
                checks.get() >= 10
            }),
            Err(ImageDecodeError::Cancelled)
        ));
        assert_eq!(checks.get(), 10);
        for cut in [8, 32, bytes.len() / 2, bytes.len() - 1] {
            assert!(full(&bytes[..cut], size, &|| false).is_err());
            assert!(
                decode_preview_image(&bytes[..cut], PreviewFormat::Png, size, &|| false).is_err()
            );
        }
        let bytes = fixture(17 * 7, 17 * 5, png::ColorType::Rgba);
        let size = PreviewSize::Fit {
            width: 7,
            height: 5,
        };
        let after = decode_preview_image(&bytes, PreviewFormat::Png, size, &|| false).unwrap();
        assert!(!after.timings.streamed);
        assert_eq!(after.image, full(&bytes, size, &|| false).unwrap().image);
    }

    #[test]
    fn square_twenty_admission_keeps_the_previous_band_budget() {
        for (source_width, color, streamed) in [
            (6540, png::ColorType::Rgba, true),
            (6560, png::ColorType::Rgba, false),
            (8180, png::ColorType::Rgb, true),
        ] {
            let bytes = fixture(source_width, 20, color);
            let size = PreviewSize::Fit {
                width: source_width / 20,
                height: 1,
            };
            let out = decode_preview_image(&bytes, PreviewFormat::Png, size, &|| false).unwrap();
            assert_eq!(out.timings.streamed, streamed);
            assert_eq!(out.image, full(&bytes, size, &|| false).unwrap().image);
        }
        for factor in [17, 19, 21, 32] {
            assert_eq!(streaming_square_factor((factor * 2, factor), 2, 1, 4), None);
        }
    }

    #[test]
    fn viewer_square_thumbnail_preserves_viewer_admission_and_fallbacks() {
        let (w, h) = (1920, 1080);
        let edge = 192;
        let size = PreviewSize::Fit {
            width: edge,
            height: edge,
        };
        let bytes = fixture(w, h, png::ColorType::Rgba);
        let old = |bytes: &[u8]| {
            fit_viewer_samples(
                decode_viewer_samples(bytes, PreviewFormat::Png, &|| false)?,
                size,
                &|| false,
            )
            .map(|out| out.image)
        };
        assert_eq!(
            decode_viewer_thumbnail(&bytes, PreviewFormat::Png, edge, &|| false).unwrap(),
            old(&bytes).unwrap()
        );
        let mut corrupt = bytes.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        for input in [&bytes[..], &corrupt[..]] {
            let before = decode_viewer_samples(input, PreviewFormat::Png, &|| false)
                .and_then(|samples| {
                    fit_viewer_samples(
                        samples,
                        PreviewSize::Fit {
                            width: 0,
                            height: 0,
                        },
                        &|| false,
                    )
                })
                .map(|out| out.image);
            let after = decode_viewer_thumbnail(input, PreviewFormat::Png, 0, &|| false);
            assert_eq!(before, after);
        }
        for bad in [&corrupt[..], &bytes[..bytes.len() - 1]] {
            assert!(old(bad).is_err());
            assert!(decode_viewer_thumbnail(bad, PreviewFormat::Png, edge, &|| false).is_err());
        }
        // The full Viewer path rejects these inputs, even though Preview
        // may normalize sixteen-bit samples or disregard orientation.
        for depth in [png::BitDepth::Eight, png::BitDepth::Sixteen] {
            let mut info = png::Info::with_size(w, h);
            info.color_type = png::ColorType::Grayscale;
            info.bit_depth = depth;
            if depth == png::BitDepth::Eight {
                info.exif_metadata =
                    Some(vec![b'I', b'I', 42, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0].into());
            }
            let mut encoded = Vec::new();
            png::Encoder::with_info(&mut encoded, info)
                .unwrap()
                .write_header()
                .unwrap()
                .write_image_data(&vec![
                    42;
                    (w * h) as usize
                        * if depth == png::BitDepth::Sixteen {
                            2
                        } else {
                            1
                        }
                ])
                .unwrap();
            assert!(old(&encoded).is_err());
            assert!(
                decode_viewer_thumbnail(&encoded, PreviewFormat::Png, edge, &|| false).is_err()
            );
        }
        let mut info = png::Info::with_size(w, h);
        info.color_type = png::ColorType::Rgba;
        info.icc_profile = Some(srgb_icc_profile().unwrap().into());
        let mut profiled = Vec::new();
        png::Encoder::with_info(&mut profiled, info)
            .unwrap()
            .write_header()
            .unwrap()
            .write_image_data(&vec![123; (w * h * 4) as usize])
            .unwrap();
        assert_eq!(
            decode_viewer_thumbnail(&profiled, PreviewFormat::Png, edge, &|| false).unwrap(),
            old(&profiled).unwrap()
        );
        let checks = std::cell::Cell::new(0);
        assert!(matches!(
            decode_viewer_thumbnail(&bytes, PreviewFormat::Png, edge, &|| {
                checks.set(checks.get() + 1);
                checks.get() >= 10
            }),
            Err(ImageDecodeError::Cancelled)
        ));
        assert_eq!(checks.get(), 10);
        // A fractional size and a square factor above the admitted envelope
        // still use the original consumer with identical result.
        for (sw, sh) in [(171, 111), (17 * 192, 17 * 108)] {
            let bytes = fixture(sw, sh, png::ColorType::Rgb);
            assert_eq!(
                decode_viewer_thumbnail(&bytes, PreviewFormat::Png, edge, &|| false).unwrap(),
                old(&bytes).unwrap()
            );
        }
    }

    #[test]
    fn large_exact_viewer_gallery_matches_original_all_channels() {
        for color in [
            png::ColorType::Grayscale,
            png::ColorType::GrayscaleAlpha,
            png::ColorType::Rgb,
            png::ColorType::Rgba,
        ] {
            for factor in [10, 15, 20] {
                let bytes = fixture(192 * factor, 108 * factor, color);
                let size = PreviewSize::Fit {
                    width: 192,
                    height: 192,
                };
                let original = fit_viewer_samples(
                    decode_viewer_samples(&bytes, PreviewFormat::Png, &|| false).unwrap(),
                    size,
                    &|| false,
                )
                .unwrap()
                .image;
                let actual =
                    decode_viewer_thumbnail(&bytes, PreviewFormat::Png, 192, &|| false).unwrap();
                assert_eq!((actual.width, actual.height), (192, 108));
                assert_eq!(actual, original);
            }
        }
    }

    #[test]
    fn fractional_stream_matches_full_all_channels() {
        for color in [
            png::ColorType::Grayscale,
            png::ColorType::GrayscaleAlpha,
            png::ColorType::Rgb,
            png::ColorType::Rgba,
        ] {
            for (sw, sh) in [
                (1, 173),
                (173, 1),
                (71, 53),
                (53, 71),
                (97, 51),
                (17, 19),
                (2, 3),
            ] {
                let bytes = fixture(sw, sh, color);
                for (w, h) in [(1, 2), (2, 1), (3, 4), (7, 9), (13, 11), (67, 49)] {
                    let size = PreviewSize::Fit {
                        width: w,
                        height: h,
                    };
                    let (dw, dh) = size.dimensions(sw, sh).unwrap();
                    let actual =
                        decode_preview_image(&bytes, PreviewFormat::Png, size, &|| false).unwrap();
                    if !sw.is_multiple_of(dw) || !sh.is_multiple_of(dh) {
                        assert_eq!(
                            actual.timings.streamed,
                            color != png::ColorType::Grayscale && sw / dw >= 3 && sh / dh >= 3
                        );
                    }
                    assert_eq!(actual.image, full(&bytes, size, &|| false).unwrap().image);
                }
            }
        }
    }

    #[test]
    #[ignore = "paired fractional large fixture benchmark"]
    fn compare_fractional_streaming() {
        for color in [
            png::ColorType::GrayscaleAlpha,
            png::ColorType::Rgb,
            png::ColorType::Rgba,
        ] {
            for (sw, sh, w, h) in [
                (3839, 2159, 768, 432),
                (3839, 2159, 223, 448),
                (2047, 4095, 223, 448),
            ] {
                let bytes = fixture(sw, sh, color);
                let size = PreviewSize::Fit {
                    width: w,
                    height: h,
                };
                for control in [false, true] {
                    for trial in 0..14 {
                        let measure = |old: bool| {
                            let t = Instant::now();
                            let image = if old || control {
                                full(&bytes, size, &|| false).unwrap().image
                            } else {
                                let out =
                                    decode_preview_image(&bytes, PreviewFormat::Png, size, &|| {
                                        false
                                    })
                                    .unwrap();
                                assert!(out.timings.streamed);
                                out.image
                            };
                            (image, t.elapsed().as_secs_f64() * 1000.)
                        };
                        let (a, b) = if trial % 2 == 0 {
                            (measure(true), measure(false))
                        } else {
                            let b = measure(false);
                            (measure(true), b)
                        };
                        assert_eq!(a.0, b.0);
                        println!(
                            "FRACTIONAL,{color:?},{sw},{sh},{w},{h},{control},{trial},{:.6},{:.6}",
                            a.1, b.1
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn fractional_stream_validates_trailer_and_cancellation() {
        let bytes = fixture(71, 53, png::ColorType::Rgba);
        let size = PreviewSize::Fit {
            width: 14,
            height: 11,
        };
        let result = decode_preview_image(&bytes, PreviewFormat::Png, size, &|| false).unwrap();
        assert!(result.timings.streamed);
        assert_eq!(result.image, full(&bytes, size, &|| false).unwrap().image);
        for cut in [8, 32, bytes.len() / 2, bytes.len() - 1] {
            assert!(
                decode_preview_image(&bytes[..cut], PreviewFormat::Png, size, &|| false).is_err()
            );
        }
        let mut damaged = bytes.clone();
        *damaged.last_mut().unwrap() ^= 1;
        assert!(decode_preview_image(&damaged, PreviewFormat::Png, size, &|| false).is_err());
        let checks = std::cell::Cell::new(0);
        assert!(matches!(
            decode_preview_image(&bytes, PreviewFormat::Png, size, &|| {
                checks.set(checks.get() + 1);
                checks.get() >= 10
            }),
            Err(ImageDecodeError::Cancelled)
        ));
        assert_eq!(checks.get(), 10);
    }

    #[test]
    fn streaming_fallbacks_and_cancel_do_not_change_results() {
        let bytes = fixture(70, 50, png::ColorType::Rgba);
        let reduce = PreviewSize::Fit {
            width: 14,
            height: 10,
        };
        let cancel = || false;
        for size in [
            PreviewSize::Original,
            PreviewSize::Fit {
                width: 1,
                height: 1,
            },
            PreviewSize::Fit {
                width: 0,
                height: 10,
            },
        ] {
            let before = full(&bytes, size, &cancel);
            let after = decode_preview_image(&bytes, PreviewFormat::Png, size, &cancel);
            match (before, after) {
                (Ok(before), Ok(after)) => {
                    assert!(!after.timings.streamed);
                    assert_eq!(before.image, after.image);
                }
                (Err(before), Err(after)) => assert_eq!(before, after),
                _ => panic!("fallback changed outcome"),
            }
        }
        let mut profiled = Vec::new();
        let mut info = png::Info::with_size(70, 50);
        info.color_type = png::ColorType::Rgba;
        info.icc_profile = Some(srgb_icc_profile().unwrap().into());
        let original = decode_png_samples(&bytes, Consumer::Preview, &cancel).unwrap();
        png::Encoder::with_info(&mut profiled, info)
            .unwrap()
            .write_header()
            .unwrap()
            .write_image_data(&original.bytes)
            .unwrap();
        let result = decode_preview_image(&profiled, PreviewFormat::Png, reduce, &cancel).unwrap();
        assert!(!result.timings.streamed);
        assert_eq!(
            result.image,
            full(&profiled, reduce, &cancel).unwrap().image
        );
        let fractional = PreviewSize::Fit {
            width: 13,
            height: 9,
        };
        let result =
            decode_preview_image(&profiled, PreviewFormat::Png, fractional, &cancel).unwrap();
        assert!(!result.timings.streamed);
        assert_eq!(
            result.image,
            full(&profiled, fractional, &cancel).unwrap().image
        );
        let checks = std::cell::Cell::new(0);
        assert!(matches!(
            decode_preview_image(&bytes, PreviewFormat::Png, reduce, &|| {
                checks.set(checks.get() + 1);
                checks.get() >= 10
            }),
            Err(ImageDecodeError::Cancelled)
        ));
        assert_eq!(checks.get(), 10);
        for cut in [8, 32, bytes.len() / 2, bytes.len() - 1] {
            assert!(full(&bytes[..cut], reduce, &cancel).is_err());
            assert!(
                decode_preview_image(&bytes[..cut], PreviewFormat::Png, reduce, &cancel).is_err()
            );
        }
        // Corrupt first IDAT CRC while retaining full PNG and IEND.
        let mut damaged = bytes.clone();
        let mut pos = 8;
        loop {
            let len = u32::from_be_bytes(damaged[pos..pos + 4].try_into().unwrap()) as usize;
            if &damaged[pos + 4..pos + 8] == b"IDAT" {
                damaged[pos + 8 + len] ^= 1;
                break;
            }
            pos += 12 + len;
        }
        assert!(full(&damaged, reduce, &cancel).is_err());
        assert!(decode_preview_image(&damaged, PreviewFormat::Png, reduce, &cancel).is_err());
    }

    #[test]
    fn adam7_keeps_full_path_and_sixteen_bit_normalization_is_exact() {
        // 4x4 RGB, seven Adam7 passes with genuine interlaced rows.
        const ADAM7: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 4, 0, 0, 0, 4,
            8, 2, 0, 0, 1, 81, 148, 57, 191, 0, 0, 0, 52, 73, 68, 65, 84, 120, 156, 21, 198, 49, 1,
            0, 48, 8, 3, 193, 87, 82, 17, 204, 81, 194, 140, 136, 40, 137, 18, 4, 182, 189, 233,
            224, 49, 130, 145, 231, 231, 44, 141, 166, 119, 2, 117, 84, 114, 245, 150, 33, 173,
            216, 201, 102, 47, 83, 66, 15, 241, 45, 147, 188, 91, 0, 0, 0, 0, 73, 69, 78, 68, 174,
            66, 96, 130,
        ];
        let size = PreviewSize::Fit {
            width: 2,
            height: 2,
        };
        let image = decode_preview_image(ADAM7, PreviewFormat::Png, size, &|| false).unwrap();
        assert!(!image.timings.streamed);
        assert_eq!(image.image, full(ADAM7, size, &|| false).unwrap().image);
        let mut bytes = Vec::new();
        let mut enc = png::Encoder::new(&mut bytes, 4, 4);
        enc.set_color(png::ColorType::Grayscale);
        enc.set_depth(png::BitDepth::Sixteen);
        let samples: Vec<u8> = (0..16u16).flat_map(|x| (x * 4097).to_be_bytes()).collect();
        enc.write_header()
            .unwrap()
            .write_image_data(&samples)
            .unwrap();
        let image = decode_preview_image(&bytes, PreviewFormat::Png, size, &|| false).unwrap();
        assert!(image.timings.streamed);
        assert_eq!(image.image, full(&bytes, size, &|| false).unwrap().image);
        // Viewer still rejects 16-bit input for its broader fallback.
        assert!(decode_viewer_samples(&bytes, PreviewFormat::Png, &|| false).is_err());
    }

    #[test]
    #[ignore = "paired large fixture benchmark"]
    fn compare_streaming() {
        for color in [
            png::ColorType::Grayscale,
            png::ColorType::GrayscaleAlpha,
            png::ColorType::Rgb,
            png::ColorType::Rgba,
        ] {
            let bytes = fixture(3840, 2160, color);
            assert!(bytes.len() <= IMAGE_PREVIEW_BYTE_LIMIT);
            for scale in [2, 3, 4, 5, 6] {
                let size = PreviewSize::Fit {
                    width: 3840 / scale,
                    height: 2160 / scale,
                };
                for control in [false, true] {
                    for trial in 0..14 {
                        let measure = |old: bool| {
                            let t = Instant::now();
                            let image = if old || control {
                                full(&bytes, size, &|| false).unwrap().image
                            } else {
                                decode_preview_image(&bytes, PreviewFormat::Png, size, &|| false)
                                    .unwrap()
                                    .image
                            };
                            (image, t.elapsed().as_secs_f64() * 1000.)
                        };
                        let (a, b) = if trial % 2 == 0 {
                            (measure(true), measure(false))
                        } else {
                            let b = measure(false);
                            (measure(true), b)
                        };
                        assert_eq!(a.0, b.0);
                        println!(
                            "STREAM,{:?},{scale},{control},{trial},{:.6},{:.6}",
                            color, a.1, b.1
                        );
                    }
                }
            }
        }
    }
    #[test]
    #[ignore = "paired additional exact-square PNG reductions"]
    fn compare_additional_square_streaming() {
        for color in [
            png::ColorType::Grayscale,
            png::ColorType::GrayscaleAlpha,
            png::ColorType::Rgb,
            png::ColorType::Rgba,
        ] {
            for scale in [7, 9, 10, 11, 13, 14, 15] {
                let (width, height) = (3840 / scale, 2160 / scale);
                let bytes = fixture(width * scale, height * scale, color);
                assert!(bytes.len() <= IMAGE_PREVIEW_BYTE_LIMIT);
                let size = PreviewSize::Fit { width, height };
                for trial in 0..12 {
                    for control in [trial % 2 != 0, trial % 2 == 0] {
                        let measure = |old: bool| {
                            let start = Instant::now();
                            let out = if old || control {
                                full(&bytes, size, &|| false).unwrap()
                            } else {
                                let decoded =
                                    decode_preview_image(&bytes, PreviewFormat::Png, size, &|| {
                                        false
                                    })
                                    .unwrap();
                                assert!(decoded.timings.streamed);
                                decoded
                            };
                            (out.image, start.elapsed().as_secs_f64() * 1000.)
                        };
                        let (a, b) = if trial % 2 == 0 {
                            (measure(true), measure(false))
                        } else {
                            let b = measure(false);
                            (measure(true), b)
                        };
                        assert_eq!(a.0, b.0);
                        println!(
                            "ADDITIONAL_SQUARE,{color:?},{scale},{control},{trial},{:.6},{:.6}",
                            a.1, b.1
                        );
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "paired 4K exact 20x gallery and preview decodes"]
    fn compare_square_twenty() {
        let size = PreviewSize::Fit {
            width: 192,
            height: 108,
        };
        for color in [
            png::ColorType::Grayscale,
            png::ColorType::GrayscaleAlpha,
            png::ColorType::Rgb,
            png::ColorType::Rgba,
        ] {
            let bytes = fixture(3840, 2160, color);
            assert!(bytes.len() <= IMAGE_PREVIEW_BYTE_LIMIT);
            for viewer in [false, true] {
                for trial in 0..12 {
                    for control in [trial % 2 != 0, trial % 2 == 0] {
                        let measure = |old: bool| {
                            let start = Instant::now();
                            let image = if viewer {
                                if old || control {
                                    fit_viewer_samples(
                                        decode_viewer_samples(&bytes, PreviewFormat::Png, &|| {
                                            false
                                        })
                                        .unwrap(),
                                        size,
                                        &|| false,
                                    )
                                    .unwrap()
                                    .image
                                } else {
                                    decode_viewer_thumbnail(
                                        &bytes,
                                        PreviewFormat::Png,
                                        192,
                                        &|| false,
                                    )
                                    .unwrap()
                                }
                            } else if old || control {
                                full(&bytes, size, &|| false).unwrap().image
                            } else {
                                let out =
                                    decode_preview_image(&bytes, PreviewFormat::Png, size, &|| {
                                        false
                                    })
                                    .unwrap();
                                assert!(out.timings.streamed);
                                out.image
                            };
                            (image, start.elapsed().as_secs_f64() * 1000.)
                        };
                        let (a, b) = if trial % 2 == 0 {
                            (measure(true), measure(false))
                        } else {
                            let b = measure(false);
                            (measure(true), b)
                        };
                        assert_eq!(a.0, b.0);
                        println!(
                            "SQUARE20,{color:?},{viewer},{control},{trial},{:.6},{:.6}",
                            a.1, b.1
                        );
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "paired actual Picture gallery thumbnail decoding"]
    fn compare_viewer_square_thumbnail() {
        for color in [
            png::ColorType::Grayscale,
            png::ColorType::GrayscaleAlpha,
            png::ColorType::Rgb,
            png::ColorType::Rgba,
        ] {
            for factor in [5, 8, 10, 15, 20] {
                let production_edge = std::env::var_os("JWM_GALLERY_EDGE_192").is_some();
                let (sw, sh, edge) = if production_edge {
                    (192 * factor, 108 * factor, 192)
                } else {
                    (3840, 2160, 3840 / factor)
                };
                let bytes = fixture(sw, sh, color);
                let size = PreviewSize::Fit {
                    width: edge,
                    height: edge,
                };
                for trial in 0..10 {
                    for control in [trial % 2 != 0, trial % 2 == 0] {
                        let measure = |old: bool| {
                            let start = Instant::now();
                            let image = if old || control {
                                fit_viewer_samples(
                                    decode_viewer_samples(&bytes, PreviewFormat::Png, &|| false)
                                        .unwrap(),
                                    size,
                                    &|| false,
                                )
                                .unwrap()
                                .image
                            } else {
                                decode_viewer_thumbnail(&bytes, PreviewFormat::Png, edge, &|| false)
                                    .unwrap()
                            };
                            (image, start.elapsed().as_secs_f64() * 1000.)
                        };
                        let (a, b) = if trial % 2 == 0 {
                            (measure(true), measure(false))
                        } else {
                            let b = measure(false);
                            (measure(true), b)
                        };
                        assert_eq!(a.0, b.0);
                        println!(
                            "{},{color:?},{factor},{control},{trial},{:.6},{:.6}",
                            if production_edge {
                                "VIEWER_EDGE192"
                            } else {
                                "VIEWER_SQUARE"
                            },
                            a.1,
                            b.1
                        );
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "paired large exact-square PNG reductions"]
    fn compare_large_square_streaming() {
        for color in [
            png::ColorType::Grayscale,
            png::ColorType::GrayscaleAlpha,
            png::ColorType::Rgb,
            png::ColorType::Rgba,
        ] {
            let bytes = fixture(3840, 2160, color);
            for scale in [8, 12, 16] {
                let size = PreviewSize::Fit {
                    width: 3840 / scale,
                    height: 2160 / scale,
                };
                for control in [false, true] {
                    for trial in 0..10 {
                        let measure = |old: bool| {
                            let start = Instant::now();
                            let out = if old || control {
                                full(&bytes, size, &|| false).unwrap()
                            } else {
                                let decoded =
                                    decode_preview_image(&bytes, PreviewFormat::Png, size, &|| {
                                        false
                                    })
                                    .unwrap();
                                assert!(decoded.timings.streamed);
                                decoded
                            };
                            (out.image, start.elapsed().as_secs_f64() * 1000.)
                        };
                        let (a, b) = if trial % 2 == 0 {
                            (measure(true), measure(false))
                        } else {
                            let b = measure(false);
                            (measure(true), b)
                        };
                        assert_eq!(a.0, b.0);
                        println!(
                            "LARGE_SQUARE,{color:?},{scale},{control},{trial},{:.6},{:.6}",
                            a.1, b.1
                        );
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "isolated large-square peak RSS probe"]
    fn isolated_large_square_memory() {
        let bytes = std::fs::read(std::env::var_os("PNG_FIXTURE").unwrap()).unwrap();
        let scale: u32 = std::env::var("PNG_SCALE").unwrap().parse().unwrap();
        assert!([8, 10, 12, 15, 16, 20].contains(&scale));
        let (sw, sh) = if std::env::var_os("PNG_VIEWER_EDGE_192").is_some() {
            (192 * scale, 108 * scale)
        } else {
            (3840, 2160)
        };
        let size = PreviewSize::Fit {
            width: sw / scale,
            height: sh / scale,
        };
        let full_arm = std::env::var("PNG_ARM").unwrap() == "full";
        let image = if std::env::var("PNG_CONSUMER").as_deref() == Ok("viewer") {
            if full_arm {
                fit_viewer_samples(
                    decode_viewer_samples(&bytes, PreviewFormat::Png, &|| false).unwrap(),
                    size,
                    &|| false,
                )
                .unwrap()
                .image
            } else {
                decode_viewer_thumbnail(&bytes, PreviewFormat::Png, sw / scale, &|| false).unwrap()
            }
        } else if full_arm {
            full(&bytes, size, &|| false).unwrap().image
        } else {
            let decoded =
                decode_preview_image(&bytes, PreviewFormat::Png, size, &|| false).unwrap();
            assert!(decoded.timings.streamed);
            decoded.image
        };
        assert_eq!(
            (image.width, image.height, image.rgba.len()),
            (
                sw / scale,
                sh / scale,
                (sw / scale * sh / scale * 4) as usize
            )
        );
        let digest = std::hint::black_box(
            image
                .rgba
                .iter()
                .fold(0u64, |h, b| h.wrapping_mul(1099511628211) ^ u64::from(*b)),
        );
        println!("MEMORY,{digest:016x}");
    }

    #[test]
    #[ignore = "isolated peak RSS probe"]
    fn isolated_memory() {
        let bytes = std::fs::read(std::env::var_os("PNG_FIXTURE").unwrap()).unwrap();
        let size = PreviewSize::Fit {
            width: 768,
            height: 432,
        };
        let image = if std::env::var("PNG_ARM").unwrap() == "full" {
            full(&bytes, size, &|| false).unwrap().image
        } else {
            decode_preview_image(&bytes, PreviewFormat::Png, size, &|| false)
                .unwrap()
                .image
        };
        let expected_height = if std::env::var_os("PNG_FRACTIONAL").is_some() {
            431
        } else {
            432
        };
        assert_eq!(
            (image.width, image.height, image.rgba.len()),
            (768, expected_height, 768 * expected_height as usize * 4)
        );
        let digest = std::hint::black_box(
            image
                .rgba
                .iter()
                .fold(0u64, |h, b| h.wrapping_mul(1099511628211) ^ u64::from(*b)),
        );
        println!("MEMORY,{digest:016x}");
    }
}
