use super::{
    ImageDecodeError, ImagePreview, ImageSamples, PreviewSize, SampleLayout, ensure_active,
    into_rgba,
};

impl PreviewSize {
    /// Compute the pixel raster for an already oriented source, preserving
    /// aspect ratio and never enlarging small images.
    pub fn dimensions(self, width: u32, height: u32) -> Result<(u32, u32), ImageDecodeError> {
        if width == 0 || height == 0 {
            return Err(ImageDecodeError::ImageLimit);
        }
        let Self::Fit {
            width: max_w,
            height: max_h,
        } = self
        else {
            return Ok((width, height));
        };
        if max_w == 0 || max_h == 0 {
            return Err(ImageDecodeError::ImageLimit);
        }
        if width <= max_w && height <= max_h {
            return Ok((width, height));
        }
        // Input pixels are bounded, but callers can supply an arbitrary viewport.
        if u64::from(max_w) * u64::from(height) <= u64::from(max_h) * u64::from(width) {
            Ok((
                max_w,
                (u64::from(height) * u64::from(max_w) / u64::from(width)).max(1) as u32,
            ))
        } else {
            Ok((
                (u64::from(width) * u64::from(max_h) / u64::from(height)).max(1) as u32,
                max_h,
            ))
        }
    }
}

/// Area-average in premultiplied alpha so transparent PNG edges do not bleed
/// their hidden RGB into visible pixels. Each destination interval uses
/// integer coordinates scaled by the destination length.
pub(super) fn fit_image(
    image: ImagePreview,
    width: u32,
    height: u32,
    cancel: &dyn Fn() -> bool,
) -> Result<ImagePreview, ImageDecodeError> {
    resample::<false>(image, width, height, cancel)
}

/// Call only for decoder output known to be opaque RGBA. Avoid accumulating
/// per-pixel alpha there; PNG and unusual JPEG fallback mappings retain the
/// general premultiplied-alpha filter.
pub(super) fn fit_opaque_image(
    image: ImagePreview,
    width: u32,
    height: u32,
    cancel: &dyn Fn() -> bool,
) -> Result<ImagePreview, ImageDecodeError> {
    resample::<true>(image, width, height, cancel)
}

fn resample<const OPAQUE: bool>(
    image: ImagePreview,
    width: u32,
    height: u32,
    cancel: &dyn Fn() -> bool,
) -> Result<ImagePreview, ImageDecodeError> {
    if (width, height) == (image.width, image.height) {
        return Ok(image);
    }
    // Exact integer reductions have no fractional edge weights. Accumulate
    // one equal-weight source rectangle per output pixel instead of computing
    // the same horizontal and vertical weights for every sample.
    if image.width.is_multiple_of(width) && image.height.is_multiple_of(height) {
        if !OPAQUE && image.width / width == image.height / height {
            match image.width / width {
                2 => return resample_square_rgba::<2>(image, width, height, cancel),
                3 => return resample_square_rgba::<3>(image, width, height, cancel),
                4 => return resample_square_rgba::<4>(image, width, height, cancel),
                5 => return resample_square_rgba::<5>(image, width, height, cancel),
                6 => return resample_square_rgba::<6>(image, width, height, cancel),
                _ => {}
            }
        }
        return resample_integral::<OPAQUE>(image, width, height, cancel);
    }
    // Smaller reductions showed mixed or worse tail latency in paired tests.
    if !OPAQUE && image.width / width >= 8 {
        return resample_weighted_rgba(image, width, height, cancel);
    }
    resample_weighted::<OPAQUE>(image, width, height, cancel)
}

fn resample_weighted<const OPAQUE: bool>(
    image: ImagePreview,
    width: u32,
    height: u32,
    cancel: &dyn Fn() -> bool,
) -> Result<ImagePreview, ImageDecodeError> {
    // Every row uses the same source intervals. Keep this scratch bounded to
    // four u32s per destination column, not one table per destination pixel.
    let columns: Vec<_> = (0..width)
        .map(|x| {
            let left = x * image.width;
            let right = left + image.width;
            (left, right, left / width, right.div_ceil(width))
        })
        .collect();
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    let area = u64::from(image.width) * u64::from(image.height);
    let tall_footprint = image.height / height >= 32;
    for y in 0..height {
        ensure_active(cancel)?;
        let top = y * image.height;
        let bottom = top + image.height;
        for &(left, right, first, end) in &columns {
            let mut alpha = 0_u64;
            let mut rgb = [0_u64; 3];
            for sy in top / height..bottom.div_ceil(height) {
                // A very small viewport may reduce thousands of source rows
                // into one output row. Keep cancellation responsive there too.
                if tall_footprint && sy % 32 == 0 {
                    ensure_active(cancel)?;
                }
                let wy = bottom.min((sy + 1) * height) - top.max(sy * height);
                for sx in first..end {
                    let wx = right.min((sx + 1) * width) - left.max(sx * width);
                    let offset = ((sy * image.width + sx) * 4) as usize;
                    let pixel = &image.rgba[offset..offset + 4];
                    let weight = u64::from(wx) * u64::from(wy);
                    let a = if OPAQUE {
                        weight
                    } else {
                        weight * u64::from(pixel[3])
                    };
                    if !OPAQUE {
                        alpha += a;
                    }
                    for (sum, sample) in rgb.iter_mut().zip(pixel) {
                        *sum += a * u64::from(*sample);
                    }
                }
            }
            if OPAQUE {
                alpha = area;
            }
            for sum in rgb {
                rgba.push((sum + alpha / 2).checked_div(alpha).unwrap_or(0) as u8);
            }
            rgba.push(if OPAQUE {
                255
            } else {
                ((alpha + area / 2) / area) as u8
            });
        }
    }
    Ok(ImagePreview {
        width,
        height,
        rgba,
    })
}

// The horizontal footprint consists of two edges and equally weighted
// interior samples. Accumulate premultiplied RGB and alpha before applying
// vertical weights. Horizontal weighted sums are <= 8192 * 255 * 255;
// only the final area-weighted sums need u64. No intermediate rounding.
fn resample_weighted_rgba(
    image: ImagePreview,
    width: u32,
    height: u32,
    cancel: &dyn Fn() -> bool,
) -> Result<ImagePreview, ImageDecodeError> {
    let columns: Vec<_> = (0..width)
        .map(|x| {
            let left = x * image.width;
            let right = left + image.width;
            let first = left / width;
            let last = (right - 1) / width;
            debug_assert!(first < last);
            (
                first as usize * 4,
                last as usize * 4,
                (first + 1) * width - left,
                right - last * width,
            )
        })
        .collect();
    let stride = image.width as usize * 4;
    let area = u64::from(image.width) * u64::from(image.height);
    let tall_footprint = image.height / height >= 32;
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        ensure_active(cancel)?;
        let top = y * image.height;
        let bottom = top + image.height;
        for &(first, last, left_weight, right_weight) in &columns {
            let mut sums = [0_u64; 4];
            for sy in top / height..bottom.div_ceil(height) {
                if tall_footprint && sy % 32 == 0 {
                    ensure_active(cancel)?;
                }
                let wy = u64::from(bottom.min((sy + 1) * height) - top.max(sy * height));
                let row = &image.rgba[sy as usize * stride..(sy as usize + 1) * stride];
                let mut inner = [0_u32; 4];
                for pixel in row[first + 4..last].as_chunks::<4>().0 {
                    let a = u32::from(pixel[3]);
                    inner[0] += a * u32::from(pixel[0]);
                    inner[1] += a * u32::from(pixel[1]);
                    inner[2] += a * u32::from(pixel[2]);
                    inner[3] += a;
                }
                let left_alpha = u32::from(row[first + 3]) * left_weight;
                let right_alpha = u32::from(row[last + 3]) * right_weight;
                for channel in 0..3 {
                    let horizontal = inner[channel] * width
                        + left_alpha * u32::from(row[first + channel])
                        + right_alpha * u32::from(row[last + channel]);
                    sums[channel] += u64::from(horizontal) * wy;
                }
                sums[3] += u64::from(inner[3] * width + left_alpha + right_alpha) * wy;
            }
            let alpha = sums[3];
            for sum in &sums[..3] {
                rgba.push(((sum + alpha / 2).checked_div(alpha).unwrap_or(0)) as u8);
            }
            rgba.push(((alpha + area / 2) / area) as u8);
        }
    }
    Ok(ImagePreview {
        width,
        height,
        rgba,
    })
}

// Common small square reductions bound each premultiplied 8-bit sum
// by 36 * 255 * 255, allowing exact u32 accumulation and constant
// loop bounds. The large-footprint and fractional paths are unchanged.
fn resample_square_rgba<const SCALE: usize>(
    image: ImagePreview,
    width: u32,
    height: u32,
    cancel: &dyn Fn() -> bool,
) -> Result<ImagePreview, ImageDecodeError> {
    let stride = image.width as usize * 4;
    let span = SCALE * 4;
    let area = (SCALE * SCALE) as u32;
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for rows in image.rgba.chunks_exact(stride * SCALE) {
        ensure_active(cancel)?;
        for x in 0..width as usize {
            let mut rgb = [0_u32; 3];
            let mut alpha = 0_u32;
            let start = x * span;
            for row in rows.chunks_exact(stride) {
                for pixel in row[start..start + span].as_chunks::<4>().0 {
                    let a = u32::from(pixel[3]);
                    alpha += a;
                    rgb[0] += a * u32::from(pixel[0]);
                    rgb[1] += a * u32::from(pixel[1]);
                    rgb[2] += a * u32::from(pixel[2]);
                }
            }
            rgba.extend_from_slice(&[
                ((rgb[0] + alpha / 2).checked_div(alpha).unwrap_or(0)) as u8,
                ((rgb[1] + alpha / 2).checked_div(alpha).unwrap_or(0)) as u8,
                ((rgb[2] + alpha / 2).checked_div(alpha).unwrap_or(0)) as u8,
                ((alpha + area / 2) / area) as u8,
            ]);
        }
    }
    Ok(ImagePreview {
        width,
        height,
        rgba,
    })
}

fn resample_integral<const OPAQUE: bool>(
    image: ImagePreview,
    width: u32,
    height: u32,
    cancel: &dyn Fn() -> bool,
) -> Result<ImagePreview, ImageDecodeError> {
    let x_scale = image.width / width;
    let y_scale = image.height / height;
    let area = u64::from(x_scale) * u64::from(y_scale);
    let stride = image.width as usize * 4;
    let span = x_scale as usize * 4;
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        ensure_active(cancel)?;
        for x in 0..width {
            let mut alpha = 0_u64;
            let mut rgb = [0_u64; 3];
            for sy in y * y_scale..(y + 1) * y_scale {
                if y_scale >= 32 && sy % 32 == 0 {
                    ensure_active(cancel)?;
                }
                let start = sy as usize * stride + x as usize * span;
                for pixel in image.rgba[start..start + span].as_chunks::<4>().0 {
                    let a = if OPAQUE { 1 } else { u64::from(pixel[3]) };
                    if !OPAQUE {
                        alpha += a;
                    }
                    rgb[0] += a * u64::from(pixel[0]);
                    rgb[1] += a * u64::from(pixel[1]);
                    rgb[2] += a * u64::from(pixel[2]);
                }
            }
            if OPAQUE {
                alpha = area;
            }
            for sum in rgb {
                rgba.push((sum + alpha / 2).checked_div(alpha).unwrap_or(0) as u8);
            }
            rgba.push(if OPAQUE {
                255
            } else {
                ((alpha + area / 2) / area) as u8
            });
        }
    }
    Ok(ImagePreview {
        width,
        height,
        rgba,
    })
}

/// Preserve the normalized sample layout through downsampling. A full-sized
/// gray/RGB/gray-alpha-to-RGBA expansion is unnecessary for a smaller raster.
pub(super) fn fit_samples(
    samples: ImageSamples,
    width: u32,
    height: u32,
    cancel: &dyn Fn() -> bool,
) -> Result<ImagePreview, ImageDecodeError> {
    if (width, height) == (samples.width, samples.height) {
        return into_rgba(samples, cancel);
    }
    let raster = Raster {
        width: samples.width,
        height: samples.height,
        bytes: &samples.bytes,
    };
    match samples.layout {
        SampleLayout::Gray => resample_packed::<1>(raster, width, height, cancel),
        SampleLayout::Rgb => resample_packed::<3>(raster, width, height, cancel),
        SampleLayout::GrayAlpha => resample_packed::<2>(raster, width, height, cancel),
        SampleLayout::Rgba => fit_image(into_rgba(samples, cancel)?, width, height, cancel),
    }
}

#[derive(Clone, Copy)]
struct Raster<'a> {
    width: u32,
    height: u32,
    bytes: &'a [u8],
}

fn resample_packed<const CHANNELS: usize>(
    image: Raster<'_>,
    width: u32,
    height: u32,
    cancel: &dyn Fn() -> bool,
) -> Result<ImagePreview, ImageDecodeError> {
    // Exact packed-channel length is assured by the decoder and disk-cache
    // validation. Guard here as well before indexing a channel raster.
    if image.bytes.len() != image.width as usize * image.height as usize * CHANNELS {
        return Err(ImageDecodeError::ImageLimit);
    }
    // Exact integer reductions have no fractional edge weights. Accumulate
    // one equal-weight source rectangle per output pixel instead of computing
    // the same horizontal and vertical weights for every sample.
    if image.width.is_multiple_of(width) && image.height.is_multiple_of(height) {
        if (CHANNELS == 1 || CHANNELS == 2) && image.width / width == image.height / height {
            match image.width / width {
                2 => return resample_square_gray::<CHANNELS, 2>(image, width, height, cancel),
                3 => return resample_square_gray::<CHANNELS, 3>(image, width, height, cancel),
                4 => return resample_square_gray::<CHANNELS, 4>(image, width, height, cancel),
                5 => return resample_square_gray::<CHANNELS, 5>(image, width, height, cancel),
                6 => return resample_square_gray::<CHANNELS, 6>(image, width, height, cancel),
                _ => {}
            }
        }
        if CHANNELS == 3 && image.width / width == image.height / height {
            match image.width / width {
                2 => return resample_square_rgb::<2>(image, width, height, cancel),
                3 => return resample_square_rgb::<3>(image, width, height, cancel),
                4 => return resample_square_rgb::<4>(image, width, height, cancel),
                5 => return resample_square_rgb::<5>(image, width, height, cancel),
                6 => return resample_square_rgb::<6>(image, width, height, cancel),
                _ => {}
            }
        }
        return resample_integral_packed::<CHANNELS>(image, width, height, cancel);
    }
    // Smaller horizontal reductions do not consistently benefit from
    // the edge/interior split; retain the original weighted filter.
    if CHANNELS == 3 && image.width / width >= 3 {
        return resample_weighted_rgb(image, width, height, cancel);
    }
    if (CHANNELS == 1 || CHANNELS == 2) && image.width / width >= 3 {
        return resample_weighted_gray::<CHANNELS>(image, width, height, cancel);
    }
    resample_weighted_packed::<CHANNELS>(image, width, height, cancel)
}

// For packed RGB, horizontal overlap has at most two partial edge
// samples; all interior pixels have the same full weight. Sum the
// interior before multiplying and apply the vertical weight once per
// source row. This is integer distributivity, not another rounding pass.
// At the source axis limit (8192), each horizontal sum is <= 8192*255.
// The final u64 sum remains bounded by source area * 255.
fn resample_weighted_rgb(
    image: Raster<'_>,
    width: u32,
    height: u32,
    cancel: &dyn Fn() -> bool,
) -> Result<ImagePreview, ImageDecodeError> {
    let columns: Vec<_> = (0..width)
        .map(|x| {
            let left = x * image.width;
            let right = left + image.width;
            let first = left / width;
            let last = (right - 1) / width;
            // Dispatch requires strictly smaller width: at least two
            // source pixels contribute to every destination interval.
            debug_assert!(first < last);
            (
                first as usize * 3,
                last as usize * 3,
                (first + 1) * width - left,
                right - last * width,
            )
        })
        .collect();
    let stride = image.width as usize * 3;
    let area = u64::from(image.width) * u64::from(image.height);
    let tall_footprint = image.height / height >= 32;
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        ensure_active(cancel)?;
        let top = y * image.height;
        let bottom = top + image.height;
        for &(first, last, left_weight, right_weight) in &columns {
            let mut rgb = [0_u64; 3];
            for sy in top / height..bottom.div_ceil(height) {
                if tall_footprint && sy % 32 == 0 {
                    ensure_active(cancel)?;
                }
                let wy = u64::from(bottom.min((sy + 1) * height) - top.max(sy * height));
                let row = &image.bytes[sy as usize * stride..(sy as usize + 1) * stride];
                let mut inner = [0_u32; 3];
                for pixel in row[first + 3..last].as_chunks::<3>().0 {
                    inner[0] += u32::from(pixel[0]);
                    inner[1] += u32::from(pixel[1]);
                    inner[2] += u32::from(pixel[2]);
                }
                for channel in 0..3 {
                    let horizontal = inner[channel] * width
                        + u32::from(row[first + channel]) * left_weight
                        + u32::from(row[last + channel]) * right_weight;
                    rgb[channel] += u64::from(horizontal) * wy;
                }
            }
            rgba.extend_from_slice(&[
                ((rgb[0] + area / 2) / area) as u8,
                ((rgb[1] + area / 2) / area) as u8,
                ((rgb[2] + area / 2) / area) as u8,
                255,
            ]);
        }
    }
    Ok(ImagePreview {
        width,
        height,
        rgba,
    })
}

// Exact horizontal edge/interior split for gray and gray-alpha.
// Luma (or premultiplied luma) and alpha have the same integer weights
// as the generic path; apply vertical weights only after each row sum.
// At the 8192-pixel axis limit, the largest horizontal premultiplied
// sum is 8192 * 255 * 255, well within u32; only the final sum needs u64.
fn resample_weighted_gray<const CHANNELS: usize>(
    image: Raster<'_>,
    width: u32,
    height: u32,
    cancel: &dyn Fn() -> bool,
) -> Result<ImagePreview, ImageDecodeError> {
    let columns: Vec<_> = (0..width)
        .map(|x| {
            let left = x * image.width;
            let right = left + image.width;
            let first = left / width;
            let last = (right - 1) / width;
            debug_assert!(first < last);
            (
                first as usize * CHANNELS,
                last as usize * CHANNELS,
                (first + 1) * width - left,
                right - last * width,
            )
        })
        .collect();
    let stride = image.width as usize * CHANNELS;
    let area = u64::from(image.width) * u64::from(image.height);
    let tall_footprint = image.height / height >= 32;
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        ensure_active(cancel)?;
        let top = y * image.height;
        let bottom = top + image.height;
        for &(first, last, left_weight, right_weight) in &columns {
            let mut luma = 0_u64;
            let mut alpha = 0_u64;
            for sy in top / height..bottom.div_ceil(height) {
                if tall_footprint && sy % 32 == 0 {
                    ensure_active(cancel)?;
                }
                let wy = u64::from(bottom.min((sy + 1) * height) - top.max(sy * height));
                let row = &image.bytes[sy as usize * stride..(sy as usize + 1) * stride];
                let mut inner = 0_u32;
                let mut inner_alpha = 0_u32;
                for pixel in row[first + CHANNELS..last].as_chunks::<CHANNELS>().0 {
                    let a = if CHANNELS == 2 {
                        u32::from(pixel[1])
                    } else {
                        1
                    };
                    inner += a * u32::from(pixel[0]);
                    inner_alpha += a;
                }
                let left_alpha = left_weight
                    * if CHANNELS == 2 {
                        u32::from(row[first + 1])
                    } else {
                        1
                    };
                let right_alpha = right_weight
                    * if CHANNELS == 2 {
                        u32::from(row[last + 1])
                    } else {
                        1
                    };
                let horizontal = inner * width
                    + left_alpha * u32::from(row[first])
                    + right_alpha * u32::from(row[last]);
                luma += u64::from(horizontal) * wy;
                if CHANNELS == 2 {
                    alpha += u64::from(inner_alpha * width + left_alpha + right_alpha) * wy;
                }
            }
            if CHANNELS == 2 {
                push_gray_alpha(&mut rgba, luma, alpha, area);
            } else {
                let value = ((luma + area / 2) / area) as u8;
                rgba.extend_from_slice(&[value, value, value, 255]);
            }
        }
    }
    Ok(ImagePreview {
        width,
        height,
        rgba,
    })
}

fn resample_weighted_packed<const CHANNELS: usize>(
    image: Raster<'_>,
    width: u32,
    height: u32,
    cancel: &dyn Fn() -> bool,
) -> Result<ImagePreview, ImageDecodeError> {
    // Every row uses the same source intervals. Keep this scratch bounded to
    // four u32s per destination column, not one table per destination pixel.
    let columns: Vec<_> = (0..width)
        .map(|x| {
            let left = x * image.width;
            let right = left + image.width;
            (left, right, left / width, right.div_ceil(width))
        })
        .collect();
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    let area = u64::from(image.width) * u64::from(image.height);
    let tall_footprint = image.height / height >= 32;
    for y in 0..height {
        ensure_active(cancel)?;
        let top = y * image.height;
        let bottom = top + image.height;
        for &(left, right, first, end) in &columns {
            let mut rgb = [0_u64; 3];
            let mut alpha = 0_u64;
            for sy in top / height..bottom.div_ceil(height) {
                // A very small viewport may reduce thousands of source rows
                // into one output row. Keep cancellation responsive there too.
                if tall_footprint && sy % 32 == 0 {
                    ensure_active(cancel)?;
                }
                let wy = bottom.min((sy + 1) * height) - top.max(sy * height);
                for sx in first..end {
                    let wx = right.min((sx + 1) * width) - left.max(sx * width);
                    let offset = (sy * image.width + sx) as usize * CHANNELS;
                    let pixel = &image.bytes[offset..offset + CHANNELS];
                    let weight = u64::from(wx) * u64::from(wy);
                    if CHANNELS == 1 {
                        rgb[0] += weight * u64::from(pixel[0]);
                    } else if CHANNELS == 2 {
                        let a = weight * u64::from(pixel[1]);
                        alpha += a;
                        rgb[0] += a * u64::from(pixel[0]);
                    } else {
                        for (sum, sample) in rgb.iter_mut().zip(pixel) {
                            *sum += weight * u64::from(*sample);
                        }
                    }
                }
            }
            if CHANNELS == 2 {
                push_gray_alpha(&mut rgba, rgb[0], alpha, area);
            } else {
                if CHANNELS == 1 {
                    rgb = [rgb[0]; 3];
                }
                for sum in rgb {
                    rgba.push(((sum + area / 2) / area) as u8);
                }
                rgba.push(255);
            }
        }
    }
    Ok(ImagePreview {
        width,
        height,
        rgba,
    })
}

// Fixed square reductions common to Fit previews make the loop bounds and
// rounding divisor constant, while preserving the exact packed RGB filter.
// At most 6*6*255 fits comfortably in each u32 sum. These small footprints
// have the same per-output-row cancellation boundary as the generic path.
fn resample_square_rgb<const SCALE: usize>(
    image: Raster<'_>,
    width: u32,
    height: u32,
    cancel: &dyn Fn() -> bool,
) -> Result<ImagePreview, ImageDecodeError> {
    let stride = image.width as usize * 3;
    let span = SCALE * 3;
    let area = (SCALE * SCALE) as u32;
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for rows in image.bytes.chunks_exact(stride * SCALE) {
        ensure_active(cancel)?;
        for x in 0..width as usize {
            let mut rgb = [0_u32; 3];
            let start = x * span;
            for row in rows.chunks_exact(stride) {
                for pixel in row[start..start + span].as_chunks::<3>().0 {
                    rgb[0] += u32::from(pixel[0]);
                    rgb[1] += u32::from(pixel[1]);
                    rgb[2] += u32::from(pixel[2]);
                }
            }
            rgba.extend_from_slice(&[
                ((rgb[0] + area / 2) / area) as u8,
                ((rgb[1] + area / 2) / area) as u8,
                ((rgb[2] + area / 2) / area) as u8,
                255,
            ]);
        }
    }
    Ok(ImagePreview {
        width,
        height,
        rgba,
    })
}

// Equal-weight packed gray footprints have at most 36 pixels here.
// Both premultiplied luma and alpha fit in u32. Preserve the historical
// per-output-row cancellation boundary and final integer rounding.
fn resample_square_gray<const CHANNELS: usize, const SCALE: usize>(
    image: Raster<'_>,
    width: u32,
    height: u32,
    cancel: &dyn Fn() -> bool,
) -> Result<ImagePreview, ImageDecodeError> {
    let stride = image.width as usize * CHANNELS;
    let span = SCALE * CHANNELS;
    let area = (SCALE * SCALE) as u32;
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for rows in image.bytes.chunks_exact(stride * SCALE) {
        ensure_active(cancel)?;
        for x in 0..width as usize {
            let start = x * span;
            let mut luma = 0_u32;
            let mut alpha = 0_u32;
            for row in rows.chunks_exact(stride) {
                for pixel in row[start..start + span].as_chunks::<CHANNELS>().0 {
                    if CHANNELS == 2 {
                        let a = u32::from(pixel[1]);
                        alpha += a;
                        luma += a * u32::from(pixel[0]);
                    } else {
                        luma += u32::from(pixel[0]);
                    }
                }
            }
            let (gray, opacity) = if CHANNELS == 2 {
                (
                    (luma + alpha / 2).checked_div(alpha).unwrap_or(0) as u8,
                    ((alpha + area / 2) / area) as u8,
                )
            } else {
                (((luma + area / 2) / area) as u8, 255)
            };
            rgba.extend_from_slice(&[gray, gray, gray, opacity]);
        }
    }
    Ok(ImagePreview {
        width,
        height,
        rgba,
    })
}

fn resample_integral_packed<const CHANNELS: usize>(
    image: Raster<'_>,
    width: u32,
    height: u32,
    cancel: &dyn Fn() -> bool,
) -> Result<ImagePreview, ImageDecodeError> {
    let x_scale = image.width / width;
    let y_scale = image.height / height;
    let area = u64::from(x_scale) * u64::from(y_scale);
    let stride = image.width as usize * CHANNELS;
    let span = x_scale as usize * CHANNELS;
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        ensure_active(cancel)?;
        for x in 0..width {
            let mut rgb = [0_u64; 3];
            let mut alpha = 0_u64;
            for sy in y * y_scale..(y + 1) * y_scale {
                if y_scale >= 32 && sy % 32 == 0 {
                    ensure_active(cancel)?;
                }
                let start = sy as usize * stride + x as usize * span;
                for pixel in image.bytes[start..start + span].as_chunks::<CHANNELS>().0 {
                    if CHANNELS == 2 {
                        let a = u64::from(pixel[1]);
                        alpha += a;
                        rgb[0] += a * u64::from(pixel[0]);
                    } else {
                        rgb[0] += u64::from(pixel[0]);
                        if CHANNELS != 1 {
                            rgb[1] += u64::from(pixel[1]);
                            rgb[2] += u64::from(pixel[2]);
                        }
                    }
                }
            }
            if CHANNELS == 2 {
                push_gray_alpha(&mut rgba, rgb[0], alpha, area);
            } else {
                if CHANNELS == 1 {
                    rgb = [rgb[0]; 3];
                }
                for sum in rgb {
                    rgba.push(((sum + area / 2) / area) as u8);
                }
                rgba.push(255);
            }
        }
    }
    Ok(ImagePreview {
        width,
        height,
        rgba,
    })
}

// Grayscale is also the premultiplied RGB value in all three channels.
// Keep the general filter's integer rounding and zero-alpha RGB exactly.
fn push_gray_alpha(rgba: &mut Vec<u8>, luma_alpha: u64, alpha: u64, area: u64) {
    let luma = (luma_alpha + alpha / 2).checked_div(alpha).unwrap_or(0) as u8;
    rgba.extend_from_slice(&[luma, luma, luma, ((alpha + area / 2) / area) as u8]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_gray_alpha_matches_rounding_hidden_luma_and_tall_cancellation() {
        use std::cell::Cell;
        for (w, h, width, height) in [(8, 128, 2, 2), (9, 129, 2, 2), (7, 5, 3, 2)] {
            for opacity in [0, 1, 128, 255] {
                let make = || ImageSamples {
                    width: w,
                    height: h,
                    layout: SampleLayout::GrayAlpha,
                    bytes: (0..w * h).flat_map(|p| [(p * 31) as u8, opacity]).collect(),
                };
                let expected = fit_image(
                    into_rgba(make(), &|| false).unwrap(),
                    width,
                    height,
                    &|| false,
                )
                .unwrap();
                assert_eq!(
                    fit_samples(make(), width, height, &|| false).unwrap(),
                    expected
                );
                if opacity == 0 {
                    assert!(expected.rgba.iter().all(|&v| v == 0));
                }
                for stop in 1..=12 {
                    let reference_calls = Cell::new(0);
                    let packed_calls = Cell::new(0);
                    let check = |calls: &Cell<u32>| {
                        calls.set(calls.get() + 1);
                        calls.get() >= stop
                    };
                    let expanded = into_rgba(make(), &|| false).unwrap();
                    assert_eq!(
                        fit_image(expanded, width, height, &|| check(&reference_calls)),
                        fit_samples(make(), width, height, &|| check(&packed_calls)),
                    );
                    assert_eq!(reference_calls.get(), packed_calls.get());
                }
            }
        }
    }

    #[test]
    fn square_gray_preserves_integral_rounding_and_cancel() {
        use std::cell::Cell;
        fn check<const C: usize>() {
            for scale in [2, 3, 4, 5, 6, 7, 8] {
                for (dw, dh) in [(1, 1), (7, 5), (13, 9)] {
                    let (w, h) = (dw * scale, dh * scale);
                    for opacity in [0, 1, 128, 255] {
                        let bytes: Vec<_> = (0..w * h)
                            .flat_map(|p| {
                                [
                                    (p * 97 + p / 3) as u8,
                                    if opacity == 1 {
                                        (p * 31) as u8
                                    } else {
                                        opacity
                                    },
                                ]
                                .into_iter()
                                .take(C)
                            })
                            .collect();
                        let raster = Raster {
                            width: w,
                            height: h,
                            bytes: &bytes,
                        };
                        let expected =
                            resample_integral_packed::<C>(raster, dw, dh, &|| false).unwrap();
                        assert_eq!(
                            resample_packed::<C>(raster, dw, dh, &|| false).unwrap(),
                            expected
                        );
                        for stop in 1..=dh + 1 {
                            let before = Cell::new(0);
                            let after = Cell::new(0);
                            let cancel = |n: &Cell<u32>| {
                                n.set(n.get() + 1);
                                n.get() >= stop
                            };
                            assert_eq!(
                                resample_integral_packed::<C>(raster, dw, dh, &|| cancel(&before)),
                                resample_packed::<C>(raster, dw, dh, &|| cancel(&after))
                            );
                            assert_eq!(before.get(), after.get());
                        }
                    }
                }
            }
        }
        check::<1>();
        check::<2>();
    }

    #[test]
    fn square_gray_png_matches_both_consumers_with_trns_and_icc() {
        use crate::{
            Consumer, PreviewFormat, decode_png_samples, decode_preview_image,
            decode_viewer_thumbnail,
        };
        use moxcms::ColorProfile;
        let profile = ColorProfile::new_gray_with_gamma(1.0).encode().unwrap();
        for scale in [2, 3, 4, 5, 6] {
            let (w, h) = (7 * scale, 5 * scale);
            for (color, trns) in [
                (png::ColorType::Grayscale, false),
                (png::ColorType::Grayscale, true),
                (png::ColorType::GrayscaleAlpha, false),
            ] {
                for embedded in [false, true] {
                    let mut info = png::Info::with_size(w, h);
                    info.color_type = color;
                    if trns {
                        info.trns = Some(vec![0, 17].into());
                    }
                    if embedded {
                        info.icc_profile = Some(profile.clone().into());
                    }
                    let input: Vec<_> = (0..w * h)
                        .flat_map(|p| {
                            [(p * 17) as u8, (p * 31) as u8]
                                .into_iter()
                                .take(color.samples())
                        })
                        .collect();
                    let mut bytes = Vec::new();
                    png::Encoder::with_info(&mut bytes, info)
                        .unwrap()
                        .write_header()
                        .unwrap()
                        .write_image_data(&input)
                        .unwrap();
                    let normalized =
                        decode_png_samples(&bytes, Consumer::Preview, &|| false).unwrap();
                    let raster = Raster {
                        width: w,
                        height: h,
                        bytes: &normalized.bytes,
                    };
                    let expected = match normalized.layout {
                        SampleLayout::Gray => {
                            resample_integral_packed::<1>(raster, 7, 5, &|| false)
                        }
                        SampleLayout::GrayAlpha => {
                            resample_integral_packed::<2>(raster, 7, 5, &|| false)
                        }
                        SampleLayout::Rgb => resample_integral_packed::<3>(raster, 7, 5, &|| false),
                        SampleLayout::Rgba => resample_integral::<false>(
                            into_rgba(normalized, &|| false).unwrap(),
                            7,
                            5,
                            &|| false,
                        ),
                    }
                    .unwrap();
                    assert_eq!(
                        decode_preview_image(
                            &bytes,
                            PreviewFormat::Png,
                            PreviewSize::Fit {
                                width: 7,
                                height: 5
                            },
                            &|| false
                        )
                        .unwrap()
                        .image,
                        expected
                    );
                    assert_eq!(
                        decode_viewer_thumbnail(&bytes, PreviewFormat::Png, 7, &|| false).unwrap(),
                        expected
                    );
                }
            }
        }
    }

    #[test]
    fn fractional_gray_edge_split_matches_generic_pixels_and_cancellation() {
        use std::cell::Cell;
        fn check<const C: usize>() {
            for (w, h, dw, dh) in [
                (7, 5, 2, 2),
                (39, 29, 12, 9),
                (67, 55, 8, 7),
                (8192, 3, 257, 2),
                (17, 8192, 2, 1),
            ] {
                for opacity in [0, 1, 128, 255] {
                    let bytes: Vec<u8> = (0..w * h)
                        .flat_map(|p| {
                            [
                                ((p * 31 + p / 7) % 256) as u8,
                                if opacity == 1 {
                                    (p * 97) as u8
                                } else {
                                    opacity
                                },
                            ]
                            .into_iter()
                            .take(C)
                        })
                        .collect();
                    let raster = Raster {
                        width: w,
                        height: h,
                        bytes: &bytes,
                    };
                    let expected =
                        resample_weighted_packed::<C>(raster, dw, dh, &|| false).unwrap();
                    assert_eq!(
                        resample_weighted_gray::<C>(raster, dw, dh, &|| false).unwrap(),
                        expected
                    );
                    for stop in [1, 2, 3, 7, 33] {
                        let before = Cell::new(0);
                        let after = Cell::new(0);
                        let cancel = |count: &Cell<u32>| {
                            count.set(count.get() + 1);
                            count.get() >= stop
                        };
                        assert_eq!(
                            resample_weighted_packed::<C>(raster, dw, dh, &|| cancel(&before)),
                            resample_weighted_gray::<C>(raster, dw, dh, &|| cancel(&after)),
                        );
                        assert_eq!(before.get(), after.get());
                    }
                }
            }
        }
        check::<1>();
        check::<2>();
    }

    #[test]
    fn fractional_gray_png_matches_both_consumers_with_trns_and_icc() {
        use crate::{
            Consumer, PreviewFormat, decode_png_samples, decode_preview_image,
            decode_viewer_thumbnail,
        };
        use moxcms::ColorProfile;
        let (w, h) = (67_u32, 53_u32);
        let profile = ColorProfile::new_gray_with_gamma(1.0).encode().unwrap();
        for (color, trns) in [
            (png::ColorType::Grayscale, false),
            (png::ColorType::Grayscale, true),
            (png::ColorType::GrayscaleAlpha, false),
        ] {
            for embedded in [false, true] {
                let mut info = png::Info::with_size(w, h);
                info.color_type = color;
                if trns {
                    info.trns = Some(vec![0, 17].into());
                }
                if embedded {
                    info.icc_profile = Some(profile.clone().into());
                }
                let input: Vec<_> = (0..w * h)
                    .flat_map(|p| {
                        [(p * 17) as u8, (p * 31) as u8]
                            .into_iter()
                            .take(color.samples())
                    })
                    .collect();
                let mut bytes = Vec::new();
                png::Encoder::with_info(&mut bytes, info)
                    .unwrap()
                    .write_header()
                    .unwrap()
                    .write_image_data(&input)
                    .unwrap();
                let size = PreviewSize::Fit {
                    width: 7,
                    height: 7,
                };
                let (dw, dh) = size.dimensions(w, h).unwrap();
                let normalized = decode_png_samples(&bytes, Consumer::Preview, &|| false).unwrap();
                let raster = Raster {
                    width: w,
                    height: h,
                    bytes: &normalized.bytes,
                };
                let expected = match normalized.layout {
                    SampleLayout::Gray => resample_weighted_packed::<1>(raster, dw, dh, &|| false),
                    SampleLayout::GrayAlpha => {
                        resample_weighted_packed::<2>(raster, dw, dh, &|| false)
                    }
                    SampleLayout::Rgb => resample_weighted_packed::<3>(raster, dw, dh, &|| false),
                    SampleLayout::Rgba => resample_weighted::<false>(
                        into_rgba(normalized, &|| false).unwrap(),
                        dw,
                        dh,
                        &|| false,
                    ),
                }
                .unwrap();
                assert_eq!(
                    decode_preview_image(&bytes, PreviewFormat::Png, size, &|| false)
                        .unwrap()
                        .image,
                    expected
                );
                assert_eq!(
                    decode_viewer_thumbnail(&bytes, PreviewFormat::Png, 7, &|| false).unwrap(),
                    expected
                );
                assert_eq!(
                    decode_preview_image(&bytes, PreviewFormat::Png, size, &|| true).err(),
                    Some(ImageDecodeError::Cancelled)
                );
            }
        }
    }

    #[test]
    #[ignore = "paired real PNG fixed square gray/gray-alpha Fit, not display latency"]
    fn compare_square_gray_fit_paths() {
        use crate::{Consumer, PreviewFormat, decode_png_samples, decode_preview_image};
        use std::time::Instant;
        fn run<const C: usize>(bytes: &[u8], label: &str) {
            let samples = decode_png_samples(bytes, Consumer::Preview, &|| false).unwrap();
            assert_eq!(samples.layout.channels(), C);
            let raster = Raster {
                width: samples.width,
                height: samples.height,
                bytes: &samples.bytes,
            };
            for (w, h) in [
                (1920, 1080),
                (1280, 720),
                (960, 540),
                (768, 432),
                (640, 360),
                (480, 270),
            ] {
                let size = PreviewSize::Fit {
                    width: w,
                    height: h,
                };
                let (w, h) = size.dimensions(raster.width, raster.height).unwrap();
                let baseline = resample_integral_packed::<C>(raster, w, h, &|| false).unwrap();
                for aa in [false, true] {
                    for trial in 0..if aa { 6 } else { 14 } {
                        let mut fit = [0.; 2];
                        let mut total = [0.; 2];
                        for arm in if trial % 2 == 0 { [0, 1] } else { [1, 0] } {
                            let old = arm == 0 || aa;
                            let start = Instant::now();
                            let result = if old {
                                resample_integral_packed::<C>(raster, w, h, &|| false)
                            } else {
                                resample_packed::<C>(raster, w, h, &|| false)
                            }
                            .unwrap();
                            fit[arm] = start.elapsed().as_secs_f64() * 1000.;
                            assert_eq!(result, baseline);
                            drop(result);
                            let start = Instant::now();
                            let result = if old {
                                let input = decode_png_samples(bytes, Consumer::Preview, &|| false)
                                    .unwrap();
                                resample_integral_packed::<C>(
                                    Raster {
                                        width: input.width,
                                        height: input.height,
                                        bytes: &input.bytes,
                                    },
                                    w,
                                    h,
                                    &|| false,
                                )
                                .unwrap()
                            } else {
                                decode_preview_image(bytes, PreviewFormat::Png, size, &|| false)
                                    .unwrap()
                                    .image
                            };
                            total[arm] = start.elapsed().as_secs_f64() * 1000.;
                            assert_eq!(result, baseline);
                        }
                        println!(
                            "SQUARE_GRAY_PAIR {label},{C},{w},{h},{aa},{trial},{:.6},{:.6},{:.6},{:.6}",
                            fit[0], fit[1], total[0], total[1]
                        );
                    }
                }
            }
        }
        for label in ["bars", "texture"] {
            for (layout, c) in [("gray", 1), ("la", 2)] {
                let bytes = std::fs::read(format!(
                    "{}/{}-{}.png",
                    std::env::var("JWM_GRAY_BENCH_DIR").unwrap(),
                    layout,
                    label
                ))
                .unwrap();
                if c == 1 {
                    run::<1>(&bytes, label)
                } else {
                    run::<2>(&bytes, label)
                }
            }
        }
    }

    #[test]
    #[ignore = "paired real PNG weighted gray/gray-alpha Fit, not display latency"]
    fn compare_fractional_gray_fit_paths() {
        use crate::{Consumer, PreviewFormat, decode_png_samples, decode_preview_image};
        use std::time::Instant;
        fn run<const C: usize>(bytes: &[u8], label: &str) {
            let samples = decode_png_samples(bytes, Consumer::Preview, &|| false).unwrap();
            assert_eq!(samples.layout.channels(), C);
            let raster = Raster {
                width: samples.width,
                height: samples.height,
                bytes: &samples.bytes,
            };
            for (w, h) in [(1365, 768), (1000, 562), (777, 437), (478, 269), (301, 169)] {
                let size = PreviewSize::Fit {
                    width: w,
                    height: h,
                };
                let (w, h) = size.dimensions(raster.width, raster.height).unwrap();
                let baseline = resample_weighted_packed::<C>(raster, w, h, &|| false).unwrap();
                for aa in [false, true] {
                    for trial in 0..if aa { 6 } else { 14 } {
                        let mut fit = [0.; 2];
                        let mut total = [0.; 2];
                        for arm in if trial % 2 == 0 { [0, 1] } else { [1, 0] } {
                            let old = arm == 0 || aa;
                            let start = Instant::now();
                            let result = if old {
                                resample_weighted_packed::<C>(raster, w, h, &|| false)
                            } else {
                                resample_packed::<C>(raster, w, h, &|| false)
                            }
                            .unwrap();
                            fit[arm] = start.elapsed().as_secs_f64() * 1000.;
                            assert_eq!(result, baseline);
                            drop(result);
                            let start = Instant::now();
                            let result = if old {
                                let input = decode_png_samples(bytes, Consumer::Preview, &|| false)
                                    .unwrap();
                                resample_weighted_packed::<C>(
                                    Raster {
                                        width: input.width,
                                        height: input.height,
                                        bytes: &input.bytes,
                                    },
                                    w,
                                    h,
                                    &|| false,
                                )
                                .unwrap()
                            } else {
                                decode_preview_image(bytes, PreviewFormat::Png, size, &|| false)
                                    .unwrap()
                                    .image
                            };
                            total[arm] = start.elapsed().as_secs_f64() * 1000.;
                            assert_eq!(result, baseline);
                        }
                        println!(
                            "GRAY_PAIR {label},{C},{w},{h},{aa},{trial},{:.6},{:.6},{:.6},{:.6}",
                            fit[0], fit[1], total[0], total[1]
                        );
                    }
                }
            }
        }
        for label in ["bars", "texture"] {
            for (layout, c) in [("gray", 1), ("la", 2)] {
                let bytes = std::fs::read(format!(
                    "{}/{}-{}.png",
                    std::env::var("JWM_GRAY_BENCH_DIR").unwrap(),
                    layout,
                    label
                ))
                .unwrap();
                if c == 1 {
                    run::<1>(&bytes, label)
                } else {
                    run::<2>(&bytes, label)
                }
            }
        }
    }

    #[test]
    #[ignore = "paired normalized gray-alpha expansion and Fit; not GUI latency"]
    fn compare_packed_gray_alpha_fit_paths() {
        use crate::{Consumer, PreviewFormat, decode_png_samples, decode_preview_image};
        use std::time::Instant;
        let path = std::env::var("JWM_PNG_ALPHA_BENCH").unwrap();
        let bytes = std::fs::read(path).unwrap();
        let samples = decode_png_samples(&bytes, Consumer::Preview, &|| false).unwrap();
        assert_eq!(samples.layout, SampleLayout::GrayAlpha);
        assert_eq!((samples.width, samples.height), (3840, 2160));
        let cancel = || false;
        let copy = || ImageSamples {
            width: samples.width,
            height: samples.height,
            layout: samples.layout,
            bytes: samples.bytes.clone(),
        };
        for (w, h) in [(768, 432), (640, 360), (1001, 563)] {
            let size = PreviewSize::Fit {
                width: w,
                height: h,
            };
            let (width, height) = size.dimensions(samples.width, samples.height).unwrap();
            let expected =
                fit_image(into_rgba(copy(), &cancel).unwrap(), width, height, &cancel).unwrap();
            for aa in [false, true] {
                let trials = if aa { 10 } else { 26 };
                for i in 0..trials {
                    let mut stages = [[0.0; 2]; 2];
                    for arm in if i % 2 == 0 { [0, 1] } else { [1, 0] } {
                        let input = copy();
                        let old = arm == 0 || aa;
                        let start = Instant::now();
                        let result = if old {
                            fit_image(into_rgba(input, &cancel).unwrap(), width, height, &cancel)
                        } else {
                            fit_samples(input, width, height, &cancel)
                        }
                        .unwrap();
                        stages[arm][0] = start.elapsed().as_secs_f64() * 1000.;
                        assert_eq!(result, expected);
                        drop(result);
                        let start = Instant::now();
                        let result = if old {
                            let input =
                                decode_png_samples(&bytes, Consumer::Preview, &cancel).unwrap();
                            fit_image(into_rgba(input, &cancel).unwrap(), width, height, &cancel)
                                .unwrap()
                        } else {
                            decode_preview_image(&bytes, PreviewFormat::Png, size, &cancel)
                                .unwrap()
                                .image
                        };
                        stages[arm][1] = start.elapsed().as_secs_f64() * 1000.;
                        assert_eq!(result, expected);
                    }
                    eprintln!(
                        "gray_alpha,{w},{h},{width},{height},{aa},{i},{:.6},{:.6},{:.6},{:.6}",
                        stages[0][0], stages[1][0], stages[0][1], stages[1][1]
                    );
                }
            }
        }
    }

    #[test]
    #[ignore = "paired packed RGB decode and Fit; not display latency"]
    fn compare_square_rgb_fit_paths() {
        use crate::{Consumer, PreviewFormat, decode_png_samples, decode_preview_image};
        use std::time::Instant;
        let path = std::env::var("JWM_PNG_RGB_BENCH").unwrap();
        let bytes = std::fs::read(path).unwrap();
        let samples = decode_png_samples(&bytes, Consumer::Preview, &|| false).unwrap();
        assert_eq!(samples.layout, SampleLayout::Rgb);
        assert_eq!((samples.width, samples.height), (3840, 2160));
        let raster = Raster {
            width: samples.width,
            height: samples.height,
            bytes: &samples.bytes,
        };
        for (scale, w, h) in [
            (2, 1920, 1080),
            (3, 1280, 720),
            (4, 960, 540),
            (5, 768, 432),
            (6, 640, 360),
            (8, 480, 270),
        ] {
            let old = resample_integral_packed::<3>(raster, w, h, &|| false).unwrap();
            let mut fit = [Vec::new(), Vec::new()];
            let mut total = [Vec::new(), Vec::new()];
            let mut decode = [Vec::new(), Vec::new()];
            for i in 0..26 {
                for a in if i % 2 == 0 { [0, 1] } else { [1, 0] } {
                    let start = Instant::now();
                    let result = if a == 0 {
                        resample_integral_packed::<3>(raster, w, h, &|| false)
                    } else {
                        resample_packed::<3>(raster, w, h, &|| false)
                    }
                    .unwrap();
                    let elapsed = start.elapsed().as_secs_f64() * 1000.;
                    assert_eq!(result, old);
                    if i >= 2 {
                        fit[a].push(elapsed);
                    }
                    let start = Instant::now();
                    let (got, dec) = if a == 0 {
                        let input =
                            decode_png_samples(&bytes, Consumer::Preview, &|| false).unwrap();
                        let dec = start.elapsed().as_secs_f64() * 1000.;
                        let input = Raster {
                            width: input.width,
                            height: input.height,
                            bytes: &input.bytes,
                        };
                        (
                            resample_integral_packed::<3>(input, w, h, &|| false).unwrap(),
                            dec,
                        )
                    } else {
                        let x = decode_preview_image(
                            &bytes,
                            PreviewFormat::Png,
                            PreviewSize::Fit {
                                width: w,
                                height: h,
                            },
                            &|| false,
                        )
                        .unwrap();
                        (x.image, x.timings.decode.as_secs_f64() * 1000.)
                    };
                    let ms = start.elapsed().as_secs_f64() * 1000.;
                    assert_eq!(got, old);
                    if i >= 2 {
                        total[a].push(ms);
                        decode[a].push(dec);
                    }
                }
            }
            eprintln!("scale={scale} fit={fit:?} total={total:?} decode={decode:?}");
        }
    }

    #[test]
    fn fractional_rgba_preserves_premultiplied_edges_and_cancel_counts() {
        use std::cell::Cell;
        for (w, h, width, height) in [
            (8192, 1, 1, 1),
            (8191, 1, 1023, 1),
            (127, 91, 13, 9),
            (127, 8192, 23, 3),
            (257, 127, 61, 30),
            (13, 9, 4, 2),
            (7, 3, 2, 1),
        ] {
            for opacity in [0, 1, 128, 255, 256] {
                let make = || ImagePreview {
                    width: w,
                    height: h,
                    rgba: (0..w * h)
                        .flat_map(|p| {
                            [
                                (p * 31) as u8,
                                (p * 97) as u8,
                                (p * 17) as u8,
                                if opacity == 256 {
                                    (p * 13) as u8
                                } else {
                                    opacity as u8
                                },
                            ]
                        })
                        .collect(),
                };
                for stop in [1, 2, 3, 5, 10, usize::MAX] {
                    let a = Cell::new(0);
                    let b = Cell::new(0);
                    let check = |c: &Cell<usize>| {
                        c.set(c.get() + 1);
                        c.get() >= stop
                    };
                    assert_eq!(
                        resample_weighted::<false>(make(), width, height, &|| check(&a)),
                        resample_weighted_rgba(make(), width, height, &|| check(&b))
                    );
                    assert_eq!(a.get(), b.get());
                }
            }
        }
    }

    #[test]
    fn fractional_rgb_preserves_weighted_edges_and_cancel_counts() {
        use std::cell::Cell;
        for (w, h, width, height) in [
            (8192, 1, 8191, 1),
            (8192, 1, 1, 1),
            (127, 257, 7, 3),
            (129, 8192, 128, 1),
            (257, 127, 128, 126),
            (13, 9, 12, 8),
            (7, 3, 4, 2),
        ] {
            let bytes: Vec<_> = (0..w as usize * h as usize * 3)
                .map(|i| (i.wrapping_mul(97) ^ (i >> 3)) as u8)
                .collect();
            let raster = Raster {
                width: w,
                height: h,
                bytes: &bytes,
            };
            assert_eq!(
                resample_weighted_packed::<3>(raster, width, height, &|| false),
                resample_weighted_rgb(raster, width, height, &|| false)
            );
            for stop in [1, 2, 3, 5, 10] {
                let a = Cell::new(0);
                let b = Cell::new(0);
                let check = |c: &Cell<usize>| {
                    c.set(c.get() + 1);
                    c.get() >= stop
                };
                assert_eq!(
                    resample_weighted_packed::<3>(raster, width, height, &|| check(&a)),
                    resample_weighted_rgb(raster, width, height, &|| check(&b))
                );
                assert_eq!(a.get(), b.get());
            }
        }
    }

    #[test]
    fn fractional_rgb_preview_and_viewer_preserve_profile_and_transparency() {
        use crate::{
            Consumer, PreviewFormat, decode_png_samples, decode_preview_image,
            decode_viewer_thumbnail, srgb_icc_profile,
        };
        let (w, h, edge) = (127, 91, 23);
        let pixels: Vec<_> = (0..w * h * 3).map(|i| (i * 97 % 251) as u8).collect();
        let size = PreviewSize::Fit {
            width: edge,
            height: edge,
        };
        let (width, height) = size.dimensions(w, h).unwrap();
        for (profile, transparent) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut bytes = Vec::new();
            let mut info = png::Info::with_size(w, h);
            info.color_type = png::ColorType::Rgb;
            if profile {
                info.icc_profile = Some(srgb_icc_profile().unwrap().into());
            }
            if transparent {
                info.trns = Some(vec![0, pixels[0], 0, pixels[1], 0, pixels[2]].into());
            }
            png::Encoder::with_info(&mut bytes, info)
                .unwrap()
                .write_header()
                .unwrap()
                .write_image_data(&pixels)
                .unwrap();
            let samples = decode_png_samples(&bytes, Consumer::Preview, &|| false).unwrap();
            let expected = match samples.layout {
                SampleLayout::Rgb => resample_weighted_packed::<3>(
                    Raster {
                        width: w,
                        height: h,
                        bytes: &samples.bytes,
                    },
                    width,
                    height,
                    &|| false,
                ),
                SampleLayout::Rgba => resample_weighted::<false>(
                    into_rgba(samples, &|| false).unwrap(),
                    width,
                    height,
                    &|| false,
                ),
                _ => panic!("unexpected normalized layout"),
            }
            .unwrap();
            assert_eq!(
                decode_preview_image(&bytes, PreviewFormat::Png, size, &|| false)
                    .unwrap()
                    .image,
                expected
            );
            assert_eq!(
                decode_viewer_thumbnail(&bytes, PreviewFormat::Png, edge, &|| false).unwrap(),
                expected
            );
        }
    }

    #[test]
    #[ignore = "paired normalized RGB fractional Fit and actual PNG decode; not GUI latency"]
    fn compare_fractional_rgb_fit_paths() {
        use crate::{Consumer, PreviewFormat, decode_png_samples, decode_preview_image};
        use std::time::Instant;
        let bytes = std::fs::read(std::env::var("JWM_PNG_RGB_BENCH").unwrap()).unwrap();
        let samples = decode_png_samples(&bytes, Consumer::Preview, &|| false).unwrap();
        assert_eq!(samples.layout, SampleLayout::Rgb);
        assert_eq!((samples.width, samples.height), (3840, 2160));
        let raster = Raster {
            width: samples.width,
            height: samples.height,
            bytes: &samples.bytes,
        };
        for (w, h) in [
            (3839, 2159),
            (1919, 1079),
            (1365, 768),
            (1280, 719),
            (1000, 562),
            (777, 437),
            (301, 169),
        ] {
            let size = PreviewSize::Fit {
                width: w,
                height: h,
            };
            let (w, h) = size.dimensions(raster.width, raster.height).unwrap();
            let old = resample_weighted_packed::<3>(raster, w, h, &|| false).unwrap();
            for trial in 0..14 {
                let mut fit = [0.; 2];
                let mut total = [0.; 2];
                for variant in if trial % 2 == 0 { [0, 1] } else { [1, 0] } {
                    let start = Instant::now();
                    let result = if variant == 0 {
                        resample_weighted_packed::<3>(raster, w, h, &|| false)
                    } else {
                        resample_packed::<3>(raster, w, h, &|| false)
                    }
                    .unwrap();
                    fit[variant] = start.elapsed().as_secs_f64() * 1000.;
                    assert_eq!(result, old);
                    let start = Instant::now();
                    let result = if variant == 0 {
                        let sample =
                            decode_png_samples(&bytes, Consumer::Preview, &|| false).unwrap();
                        resample_weighted_packed::<3>(
                            Raster {
                                width: sample.width,
                                height: sample.height,
                                bytes: &sample.bytes,
                            },
                            w,
                            h,
                            &|| false,
                        )
                        .unwrap()
                    } else {
                        decode_preview_image(&bytes, PreviewFormat::Png, size, &|| false)
                            .unwrap()
                            .image
                    };
                    total[variant] = start.elapsed().as_secs_f64() * 1000.;
                    assert_eq!(result, old);
                }
                println!(
                    "FRACTIONAL_RGB_PAIR {w},{h},{trial},{:.6},{:.6},{:.6},{:.6}",
                    fit[0], fit[1], total[0], total[1]
                );
            }
        }
    }

    #[test]
    #[ignore = "paired fractional RGBA real PNG decode and Fit; not display latency"]
    fn compare_fractional_rgba_fit_paths() {
        use crate::{Consumer, PreviewFormat, decode_png_samples, decode_preview_image};
        use std::time::Instant;
        let bytes = std::fs::read(std::env::var("JWM_PNG_RGBA_BENCH").unwrap()).unwrap();
        let load = || {
            into_rgba(
                decode_png_samples(&bytes, Consumer::Preview, &|| false).unwrap(),
                &|| false,
            )
            .unwrap()
        };
        let image = load();
        assert_eq!((image.width, image.height), (3840, 2160));
        for (w, h) in [(777, 437), (550, 309), (479, 269), (383, 215), (301, 169)] {
            let size = PreviewSize::Fit {
                width: w,
                height: h,
            };
            let (w, h) = size.dimensions(image.width, image.height).unwrap();
            let expected = resample_weighted::<false>(
                ImagePreview {
                    width: image.width,
                    height: image.height,
                    rgba: image.rgba.clone(),
                },
                w,
                h,
                &|| false,
            )
            .unwrap();
            for aa in [false, true] {
                for trial in 0..if aa { 6 } else { 14 } {
                    let mut fit = [0.; 2];
                    let mut total = [0.; 2];
                    for arm in if trial % 2 == 0 { [0, 1] } else { [1, 0] } {
                        let input = ImagePreview {
                            width: image.width,
                            height: image.height,
                            rgba: image.rgba.clone(),
                        };
                        let old = arm == 0 || aa;
                        let start = Instant::now();
                        let result = if old {
                            resample_weighted::<false>(input, w, h, &|| false)
                        } else {
                            fit_image(input, w, h, &|| false)
                        }
                        .unwrap();
                        fit[arm] = start.elapsed().as_secs_f64() * 1000.;
                        assert_eq!(result, expected);
                        drop(result);
                        let start = Instant::now();
                        let result = if old {
                            resample_weighted::<false>(load(), w, h, &|| false).unwrap()
                        } else {
                            decode_preview_image(&bytes, PreviewFormat::Png, size, &|| false)
                                .unwrap()
                                .image
                        };
                        total[arm] = start.elapsed().as_secs_f64() * 1000.;
                        assert_eq!(result, expected);
                    }
                    println!(
                        "FRACTIONAL_RGBA_PAIR {w},{h},{aa},{trial},{:.6},{:.6},{:.6},{:.6}",
                        fit[0], fit[1], total[0], total[1]
                    );
                }
            }
        }
    }

    #[test]
    fn square_rgba_preserves_exact_premultiplication_and_cancel() {
        use std::cell::Cell;
        for scale in [2, 3, 4, 5, 6, 7, 8] {
            for (width, height) in [(1, 1), (7, 5), (13, 9)] {
                let (w, h) = (width * scale, height * scale);
                for opaque in [false, true] {
                    for alpha in [0, 1, 128, 255, 256] {
                        let make = || ImagePreview {
                            width: w,
                            height: h,
                            rgba: (0..w * h)
                                .flat_map(|p| {
                                    [
                                        (p * 31) as u8,
                                        (p * 97 + 71) as u8,
                                        (p * 17 + 11) as u8,
                                        if opaque {
                                            255
                                        } else if alpha == 256 {
                                            (p * 13) as u8
                                        } else {
                                            alpha as u8
                                        },
                                    ]
                                })
                                .collect(),
                        };
                        let expected = if opaque {
                            resample_integral::<true>(make(), width, height, &|| false)
                        } else {
                            resample_integral::<false>(make(), width, height, &|| false)
                        };
                        let actual = if opaque {
                            fit_opaque_image(make(), width, height, &|| false)
                        } else {
                            fit_image(make(), width, height, &|| false)
                        };
                        assert_eq!(expected, actual);
                        for stop in 1..=height + 1 {
                            let a = Cell::new(0);
                            let b = Cell::new(0);
                            let check = |calls: &Cell<u32>| {
                                calls.set(calls.get() + 1);
                                calls.get() >= stop
                            };
                            let old = if opaque {
                                resample_integral::<true>(make(), width, height, &|| check(&a))
                            } else {
                                resample_integral::<false>(make(), width, height, &|| check(&a))
                            };
                            let new = if opaque {
                                fit_opaque_image(make(), width, height, &|| check(&b))
                            } else {
                                fit_image(make(), width, height, &|| check(&b))
                            };
                            assert_eq!(old, new);
                            assert_eq!(a.get(), b.get());
                        }
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "paired real RGBA PNG Fit timing, not display latency"]
    fn compare_square_rgba_fit_paths() {
        use crate::{Consumer, PreviewFormat, decode_png_samples, decode_preview_image};
        use std::time::Instant;
        let bytes = std::fs::read(std::env::var("JWM_PNG_RGBA_BENCH").unwrap()).unwrap();
        let samples = decode_png_samples(&bytes, Consumer::Preview, &|| false).unwrap();
        assert_eq!(samples.layout, SampleLayout::Rgba);
        assert_eq!((samples.width, samples.height), (3840, 2160));
        let make = || ImageSamples {
            width: samples.width,
            height: samples.height,
            layout: samples.layout,
            bytes: samples.bytes.clone(),
        };
        for (w, h) in [
            (1920, 1080),
            (1280, 720),
            (960, 540),
            (768, 432),
            (640, 360),
            (480, 270),
            (1000, 562),
        ] {
            let size = PreviewSize::Fit {
                width: w,
                height: h,
            };
            let (width, height) = size.dimensions(samples.width, samples.height).unwrap();
            let old = |source| {
                let image = into_rgba(source, &|| false).unwrap();
                if image.width.is_multiple_of(width) && image.height.is_multiple_of(height) {
                    resample_integral::<false>(image, width, height, &|| false).unwrap()
                } else {
                    resample_weighted::<false>(image, width, height, &|| false).unwrap()
                }
            };
            let expected = old(make());
            for aa in [false, true] {
                let trials = if aa { 10 } else { 26 };
                for i in 0..trials {
                    let mut times = [[0.; 2]; 2];
                    for arm in if i % 2 == 0 { [0, 1] } else { [1, 0] } {
                        let input = make();
                        let before = arm == 0 || aa;
                        let start = Instant::now();
                        let result = if before {
                            old(input)
                        } else {
                            fit_samples(input, width, height, &|| false).unwrap()
                        };
                        times[arm][0] = start.elapsed().as_secs_f64() * 1000.;
                        assert_eq!(result, expected);
                        drop(result);
                        let start = Instant::now();
                        let result = if before {
                            old(decode_png_samples(&bytes, Consumer::Preview, &|| false).unwrap())
                        } else {
                            decode_preview_image(&bytes, PreviewFormat::Png, size, &|| false)
                                .unwrap()
                                .image
                        };
                        times[arm][1] = start.elapsed().as_secs_f64() * 1000.;
                        assert_eq!(result, expected);
                    }
                    eprintln!(
                        "rgba,{width},{height},{aa},{i},{:.6},{:.6},{:.6},{:.6}",
                        times[0][0], times[1][0], times[0][1], times[1][1]
                    );
                }
            }
        }
    }

    #[test]
    fn square_rgb_preserves_reference_pixels_and_cancellation() {
        use std::cell::Cell;
        for scale in [2, 3, 4, 5, 6, 7, 8] {
            for (width, height) in [(1, 1), (7, 5), (13, 9)] {
                let (w, h) = (width * scale, height * scale);
                let bytes: Vec<u8> = (0..w as usize * h as usize * 3)
                    .map(|p| (p.wrapping_mul(97) ^ (p >> 3)) as u8)
                    .collect();
                let raster = Raster {
                    width: w,
                    height: h,
                    bytes: &bytes,
                };
                let expected =
                    resample_integral_packed::<3>(raster, width, height, &|| false).unwrap();
                assert_eq!(
                    resample_packed::<3>(raster, width, height, &|| false).unwrap(),
                    expected
                );
                for stop in 1..=height + 1 {
                    let old_calls = Cell::new(0);
                    let new_calls = Cell::new(0);
                    let check = |calls: &Cell<u32>| {
                        calls.set(calls.get() + 1);
                        calls.get() >= stop
                    };
                    assert_eq!(
                        resample_packed::<3>(raster, width, height, &|| check(&new_calls)),
                        resample_integral_packed::<3>(raster, width, height, &|| check(&old_calls))
                    );
                    assert_eq!(new_calls.get(), old_calls.get());
                }
            }
        }
    }

    #[test]
    fn rgba_png_icc_and_alpha_remain_exact_through_both_consumers() {
        use crate::{
            Consumer, PreviewFormat, decode_png_samples, decode_preview_image,
            decode_viewer_thumbnail,
        };
        use moxcms::{ColorProfile, ToneReprCurve};
        let mut profile = ColorProfile::new_srgb();
        profile.cicp = None;
        profile.red_trc = Some(ToneReprCurve::Parametric(vec![1.0]));
        profile.green_trc = profile.red_trc.clone();
        profile.blue_trc = profile.red_trc.clone();
        let profile = profile.encode().unwrap();
        for (w, h) in [(14, 10), (21, 15), (28, 20), (35, 25), (42, 30), (127, 90)] {
            let pixels: Vec<u8> = (0..w * h)
                .flat_map(|p| {
                    [
                        (p * 31) as u8,
                        (p * 97 + 71) as u8,
                        (p * 17 + 11) as u8,
                        [0, 1, 128, 255][p as usize % 4],
                    ]
                })
                .collect();
            for icc in [false, true] {
                let mut info = png::Info::with_size(w, h);
                info.color_type = png::ColorType::Rgba;
                if icc {
                    info.icc_profile = Some(profile.clone().into());
                }
                let mut bytes = Vec::new();
                png::Encoder::with_info(&mut bytes, info)
                    .unwrap()
                    .write_header()
                    .unwrap()
                    .write_image_data(&pixels)
                    .unwrap();
                let normalized = decode_png_samples(&bytes, Consumer::Preview, &|| false).unwrap();
                assert_eq!(normalized.layout, SampleLayout::Rgba);
                assert!(
                    normalized
                        .bytes
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .zip(pixels.as_chunks::<4>().0)
                        .all(|(a, b)| a[3] == b[3])
                );
                if icc {
                    assert_ne!(normalized.bytes, pixels);
                }
                let image = into_rgba(normalized, &|| false).unwrap();
                let (width, height) = (PreviewSize::Fit {
                    width: 7,
                    height: 5,
                })
                .dimensions(w, h)
                .unwrap();
                let expected = if w % width == 0 && h % height == 0 {
                    resample_integral::<false>(image, width, height, &|| false)
                } else {
                    resample_weighted::<false>(image, width, height, &|| false)
                }
                .unwrap();
                assert_eq!(
                    decode_preview_image(
                        &bytes,
                        PreviewFormat::Png,
                        PreviewSize::Fit {
                            width: 7,
                            height: 5
                        },
                        &|| false
                    )
                    .unwrap()
                    .image,
                    expected
                );
                assert_eq!(
                    decode_viewer_thumbnail(&bytes, PreviewFormat::Png, 7, &|| false).unwrap(),
                    expected
                );
            }
        }
    }

    #[test]
    fn square_fit_matches_expanded_reference_after_png_color_and_alpha_normalization() {
        use crate::{
            Consumer, PreviewFormat, decode_png, decode_png_samples, decode_preview_image,
            decode_viewer_thumbnail,
        };
        use moxcms::{ColorProfile, ToneReprCurve};
        let mut profile = ColorProfile::new_srgb();
        profile.cicp = None;
        profile.red_trc = Some(ToneReprCurve::Parametric(vec![1.0]));
        profile.green_trc = profile.red_trc.clone();
        profile.blue_trc = profile.red_trc.clone();
        let profile = profile.encode().unwrap();
        for scale in [2, 3, 4, 5, 6] {
            let (w, h) = (7 * scale, 5 * scale);
            let pixel: Vec<u8> = (0..w * h * 3).map(|p| (p * 43 + 17) as u8).collect();
            for (icc, transparent) in [(false, false), (true, false), (false, true), (true, true)] {
                let mut info = png::Info::with_size(w, h);
                info.color_type = png::ColorType::Rgb;
                if icc {
                    info.icc_profile = Some(profile.clone().into());
                }
                if transparent {
                    info.trns = Some(vec![0, pixel[0], 0, pixel[1], 0, pixel[2]].into());
                }
                let mut bytes = Vec::new();
                png::Encoder::with_info(&mut bytes, info)
                    .unwrap()
                    .write_header()
                    .unwrap()
                    .write_image_data(&pixel)
                    .unwrap();
                let normalized = decode_png_samples(&bytes, Consumer::Preview, &|| false).unwrap();
                assert_eq!(
                    normalized.layout,
                    if transparent {
                        SampleLayout::Rgba
                    } else {
                        SampleLayout::Rgb
                    }
                );
                if icc && !transparent {
                    assert_ne!(normalized.bytes, pixel);
                }
                let expected = resample_integral::<false>(
                    decode_png(&bytes, Consumer::Preview, &|| false).unwrap(),
                    7,
                    5,
                    &|| false,
                )
                .unwrap();
                let preview = decode_preview_image(
                    &bytes,
                    PreviewFormat::Png,
                    PreviewSize::Fit {
                        width: 7,
                        height: 5,
                    },
                    &|| false,
                )
                .unwrap();
                assert_eq!(preview.image, expected);
                assert_eq!(
                    decode_viewer_thumbnail(&bytes, PreviewFormat::Png, 7, &|| false).unwrap(),
                    expected
                );
            }
        }
    }

    #[test]
    fn packed_samples_match_expanded_rgba_for_integer_and_fractional_sizes() {
        let cancel = || false;
        for layout in [
            SampleLayout::Gray,
            SampleLayout::Rgb,
            SampleLayout::GrayAlpha,
            SampleLayout::Rgba,
        ] {
            for w in 1..=13 {
                for h in 1..=11 {
                    let make = || ImageSamples {
                        width: w,
                        height: h,
                        layout,
                        bytes: (0..w as usize * h as usize * layout.channels())
                            .map(|p| (p.wrapping_mul(97) ^ (p >> 3)) as u8)
                            .collect(),
                    };
                    for width in 1..=w {
                        for height in 1..=h {
                            let expected = fit_image(
                                into_rgba(make(), &cancel).unwrap(),
                                width,
                                height,
                                &cancel,
                            )
                            .unwrap();
                            assert_eq!(
                                fit_samples(make(), width, height, &cancel).unwrap(),
                                expected,
                                "{layout:?} {w}x{h} -> {width}x{height}"
                            );
                        }
                    }
                }
            }
        }
        for layout in [
            SampleLayout::Gray,
            SampleLayout::Rgb,
            SampleLayout::GrayAlpha,
        ] {
            let make = || ImageSamples {
                width: 127,
                height: 257,
                layout,
                bytes: vec![17; 127 * 257 * layout.channels()],
            };
            for (width, height) in [(1, 1), (7, 3), (127, 257)] {
                let calls = std::cell::Cell::new(0);
                let cancel = || {
                    let n = calls.get() + 1;
                    calls.set(n);
                    n >= 3
                };
                assert_eq!(
                    fit_samples(make(), width, height, &cancel),
                    Err(ImageDecodeError::Cancelled)
                );
            }
        }
    }

    #[test]
    fn opaque_filter_matches_alpha_reference_for_odd_edges_and_thin_images() {
        let cancel = || false;
        // Nonuniform pixels expose rounding, edge weights and transposition.
        for source_w in 1..=13 {
            for source_h in 1..=11 {
                let make = || ImagePreview {
                    width: source_w,
                    height: source_h,
                    rgba: (0..source_w * source_h)
                        .flat_map(|p| {
                            [
                                (p * 31) as u8,
                                (p * 97 + 71) as u8,
                                (p * 17 + 11) as u8,
                                255,
                            ]
                        })
                        .collect(),
                };
                for width in 1..=source_w {
                    for height in 1..=source_h {
                        assert_eq!(
                            fit_opaque_image(make(), width, height, &cancel).unwrap(),
                            fit_image(make(), width, height, &cancel).unwrap(),
                            "{source_w}x{source_h} -> {width}x{height}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn integer_reduction_preserves_weighted_pixels_and_cancellation() {
        use std::cell::Cell;
        let cancel = || false;
        for width in 1..=7 {
            for height in 1..=5 {
                for sx in [1, 2, 3, 4, 8] {
                    for sy in [1, 2, 3, 4, 8, 33] {
                        let (w, h) = (width * sx, height * sy);
                        for opaque in [false, true] {
                            let make = || ImagePreview {
                                width: w,
                                height: h,
                                rgba: (0..w * h)
                                    .flat_map(|p| {
                                        [
                                            (p * 31) as u8,
                                            (p * 97 + 71) as u8,
                                            (p * 17 + 11) as u8,
                                            if opaque { 255 } else { (p * 13) as u8 },
                                        ]
                                    })
                                    .collect(),
                            };
                            let (actual, expected) = if opaque {
                                (
                                    resample_integral::<true>(make(), width, height, &cancel),
                                    resample_weighted::<true>(make(), width, height, &cancel),
                                )
                            } else {
                                (
                                    resample_integral::<false>(make(), width, height, &cancel),
                                    resample_weighted::<false>(make(), width, height, &cancel),
                                )
                            };
                            assert_eq!(actual, expected, "{w}x{h} -> {width}x{height}");
                        }
                    }
                }
            }
        }
        let make = || ImagePreview {
            width: 8,
            height: 128,
            rgba: vec![255; 8 * 128 * 4],
        };
        for stop_at in 1..=12 {
            let candidate_calls = Cell::new(0);
            let reference_calls = Cell::new(0);
            let stop = |calls: &Cell<usize>| {
                calls.set(calls.get() + 1);
                calls.get() >= stop_at
            };
            assert_eq!(
                resample_integral::<false>(make(), 2, 2, &|| stop(&candidate_calls)),
                resample_weighted::<false>(make(), 2, 2, &|| stop(&reference_calls))
            );
            assert_eq!(candidate_calls.get(), reference_calls.get());
        }
    }

    #[test]
    #[ignore = "paired CPU resampling measurement; not display latency"]
    fn compare_integer_fit_paths() {
        use std::time::Instant;
        for (width, height) in [(800, 600), (400, 300), (800, 599)] {
            for opaque in [true, false] {
                let source = ImagePreview {
                    width: 3200,
                    height: 2400,
                    rgba: (0..3200_u32 * 2400)
                        .flat_map(|p| {
                            [
                                (p * 31) as u8,
                                (p * 97 + 71) as u8,
                                (p * 17 + 11) as u8,
                                if opaque { 255 } else { (p * 13) as u8 },
                            ]
                        })
                        .collect(),
                };
                let make = || ImagePreview {
                    width: source.width,
                    height: source.height,
                    rgba: source.rgba.clone(),
                };
                let reference = if opaque {
                    resample_weighted::<true>(make(), width, height, &|| false)
                } else {
                    resample_weighted::<false>(make(), width, height, &|| false)
                }
                .unwrap();
                let mut samples = [Vec::new(), Vec::new()];
                for trial in 0..24 {
                    for variant in if trial % 2 == 0 { [0, 1] } else { [1, 0] } {
                        let image = make();
                        let start = Instant::now();
                        let result = match (variant, opaque) {
                            (0, true) => resample_weighted::<true>(image, width, height, &|| false),
                            (0, false) => {
                                resample_weighted::<false>(image, width, height, &|| false)
                            }
                            (1, true) => fit_opaque_image(image, width, height, &|| false),
                            (1, false) => fit_image(image, width, height, &|| false),
                            _ => unreachable!(),
                        }
                        .unwrap();
                        let elapsed = start.elapsed().as_secs_f64() * 1000.;
                        assert_eq!(result, reference);
                        if trial >= 4 {
                            samples[variant].push(elapsed);
                        }
                    }
                }
                for values in &mut samples {
                    values.sort_by(f64::total_cmp);
                }
                eprintln!(
                    "3200x2400 to {width}x{height}, opaque={opaque}: P50 {:.3} -> {:.3}ms, P95 {:.3} -> {:.3}ms",
                    samples[0][9], samples[1][9], samples[0][18], samples[1][18]
                );
            }
        }
    }

    #[test]
    #[ignore = "paired real PNG decode and fit, not display latency"]
    fn compare_png_preview_entry_point() {
        use crate::{Consumer, PreviewFormat, decode_png, decode_preview_image};
        use std::time::Instant;
        let (w, h) = (3200_u32, 2400_u32);
        let samples: Vec<u8> = (0..w * h)
            .flat_map(|p| {
                [
                    (p * 31) as u8,
                    (p * 97 + 71) as u8,
                    (p * 17 + 11) as u8,
                    (p * 13) as u8,
                ]
            })
            .collect();
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, w, h);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&samples)
                .unwrap();
        }
        drop(samples);
        let width = 800;
        let height = 600;
        let size = PreviewSize::Fit { width, height };
        let baseline = || {
            let original = decode_png(&bytes, Consumer::Preview, &|| false).unwrap();
            resample_weighted::<false>(original, width, height, &|| false).unwrap()
        };
        let reference = baseline();
        let mut times = [Vec::new(), Vec::new()];
        for trial in 0..24 {
            for variant in if trial % 2 == 0 { [0, 1] } else { [1, 0] } {
                let start = Instant::now();
                let result = if variant == 0 {
                    baseline()
                } else {
                    let preview =
                        decode_preview_image(&bytes, PreviewFormat::Png, size, &|| false).unwrap();
                    assert_eq!((preview.source_width, preview.source_height), (w, h));
                    preview.image
                };
                let elapsed = start.elapsed().as_secs_f64() * 1000.;
                assert_eq!(result, reference);
                if trial >= 4 {
                    times[variant].push(elapsed);
                }
            }
        }
        for values in &mut times {
            values.sort_by(f64::total_cmp);
        }
        eprintln!(
            "real PNG decode + fit 3200x2400 -> 800x600: P50 {:.3} -> {:.3}ms, P95 {:.3} -> {:.3}ms",
            times[0][9], times[1][9], times[0][18], times[1][18]
        );
    }

    #[test]
    fn area_filter_keeps_hidden_color_out_of_transparent_edges() {
        let out = fit_image(
            ImagePreview {
                width: 3,
                height: 1,
                rgba: vec![255, 0, 0, 0, 0, 0, 255, 128, 0, 255, 0, 255],
            },
            2,
            1,
            &|| false,
        )
        .unwrap();
        assert_eq!(out.rgba, [0, 0, 255, 43, 0, 204, 51, 213]);
    }
}
