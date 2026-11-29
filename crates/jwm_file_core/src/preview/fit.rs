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
    if (width, height) == (image.width, image.height) {
        return Ok(image);
    }
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    let area = u64::from(image.width) * u64::from(image.height);
    let tall_footprint = image.height / height >= 32;
    for y in 0..height {
        ensure_active(cancel)?;
        let top = y * image.height;
        let bottom = top + image.height;
        for x in 0..width {
            let left = x * image.width;
            let right = left + image.width;
            let mut alpha = 0_u64;
            let mut rgb = [0_u64; 3];
            for sy in top / height..bottom.div_ceil(height) {
                // A very small viewport may reduce thousands of source rows
                // into one output row. Keep cancellation responsive there too.
                if tall_footprint && sy % 32 == 0 {
                    ensure_active(cancel)?;
                }
                let wy = bottom.min((sy + 1) * height) - top.max(sy * height);
                for sx in left / width..right.div_ceil(width) {
                    let wx = right.min((sx + 1) * width) - left.max(sx * width);
                    let offset = ((sy * image.width + sx) * 4) as usize;
                    let pixel = &image.rgba[offset..offset + 4];
                    let a = u64::from(wx) * u64::from(wy) * u64::from(pixel[3]);
                    alpha += a;
                    for (sum, sample) in rgb.iter_mut().zip(pixel) {
                        *sum += a * u64::from(*sample);
                    }
                }
            }
            for sum in rgb {
                rgba.push((sum + alpha / 2).checked_div(alpha).unwrap_or(0) as u8);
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
