use super::{ImagePreview, PreviewError, PreviewSize, ensure_active};
use crate::Cancellation;

impl PreviewSize {
    /// Compute the pixel raster for an already oriented source, preserving
    /// aspect ratio and never enlarging small images.
    pub fn dimensions(self, width: u32, height: u32) -> Result<(u32, u32), PreviewError> {
        if width == 0 || height == 0 {
            return Err(PreviewError::ImageLimit);
        }
        let Self::Fit {
            width: max_w,
            height: max_h,
        } = self
        else {
            return Ok((width, height));
        };
        if max_w == 0 || max_h == 0 {
            return Err(PreviewError::ImageLimit);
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
    cancel: &Cancellation,
) -> Result<ImagePreview, PreviewError> {
    resample::<false>(image, width, height, cancel)
}

/// Call only for decoder output known to be opaque RGBA. Avoid accumulating
/// per-pixel alpha there; PNG and unusual JPEG fallback mappings retain the
/// general premultiplied-alpha filter.
pub(super) fn fit_opaque_image(
    image: ImagePreview,
    width: u32,
    height: u32,
    cancel: &Cancellation,
) -> Result<ImagePreview, PreviewError> {
    resample::<true>(image, width, height, cancel)
}

fn resample<const OPAQUE: bool>(
    image: ImagePreview,
    width: u32,
    height: u32,
    cancel: &Cancellation,
) -> Result<ImagePreview, PreviewError> {
    if (width, height) == (image.width, image.height) {
        return Ok(image);
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opaque_filter_matches_alpha_reference_for_odd_edges_and_thin_images() {
        let cancel = Cancellation::default();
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
    fn area_filter_keeps_hidden_color_out_of_transparent_edges() {
        let out = fit_image(
            ImagePreview {
                width: 3,
                height: 1,
                rgba: vec![255, 0, 0, 0, 0, 0, 255, 128, 0, 255, 0, 255],
            },
            2,
            1,
            &Cancellation::default(),
        )
        .unwrap();
        assert_eq!(out.rgba, [0, 0, 255, 43, 0, 204, 51, 213]);
    }
}
