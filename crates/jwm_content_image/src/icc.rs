//! Bounded embedded RGB/gray ICC conversion for display and shared rasters.
use crate::{ImageDecodeError, ImageSamples, SampleLayout, ensure_active};
use moxcms::{
    ColorProfile, DataColorSpace, Layout, ParsingOptions, RenderingIntent, TransformOptions,
};
use std::sync::OnceLock;

const MAX_ICC_BYTES: usize = 1024 * 1024;
static SRGB: OnceLock<ColorProfile> = OnceLock::new();

fn srgb() -> &'static ColorProfile {
    SRGB.get_or_init(ColorProfile::new_srgb)
}

/// The output profile for a separate PNG produced from normalized pixels.
pub fn srgb_icc_profile() -> Result<Vec<u8>, ImageDecodeError> {
    srgb().encode().map_err(|_| ImageDecodeError::ColorProfile)
}

/// Convert a supported embedded profile before painting or caching. Invalid
/// metadata, an unsupported device space or a mismatched layout leave the
/// decoded samples available as ordinary display values.
pub fn normalize_srgb(
    mut samples: ImageSamples,
    profile: Option<&[u8]>,
    cancel: &dyn Fn() -> bool,
) -> Result<ImageSamples, ImageDecodeError> {
    let Some(profile) = profile.filter(|data| (132..=MAX_ICC_BYTES).contains(&data.len())) else {
        return Ok(samples);
    };
    ensure_active(cancel)?;
    let Ok(profile) = ColorProfile::new_from_slice_with_options(
        profile,
        ParsingOptions {
            max_profile_size: MAX_ICC_BYTES,
            max_allowed_clut_size: MAX_ICC_BYTES,
            max_allowed_trc_size: 32_768,
        },
    ) else {
        return Ok(samples);
    };
    let (input, output, out_layout) = match (profile.color_space, samples.layout) {
        (DataColorSpace::Gray, SampleLayout::Gray) => {
            (Layout::Gray, Layout::Rgb, SampleLayout::Rgb)
        }
        (DataColorSpace::Gray, SampleLayout::GrayAlpha) => {
            (Layout::GrayAlpha, Layout::Rgba, SampleLayout::Rgba)
        }
        (DataColorSpace::Rgb, SampleLayout::Rgb) => (Layout::Rgb, Layout::Rgb, SampleLayout::Rgb),
        (DataColorSpace::Rgb, SampleLayout::Rgba) => {
            (Layout::Rgba, Layout::Rgba, SampleLayout::Rgba)
        }
        _ => return Ok(samples),
    };
    let options = TransformOptions {
        rendering_intent: RenderingIntent::RelativeColorimetric,
        allow_use_cicp_transfer: false,
        ..TransformOptions::default()
    };
    let Ok(transform) = profile.create_transform_8bit(input, srgb(), output, options) else {
        return Ok(samples);
    };
    let cols = samples.width as usize;
    let rows = samples.height as usize;
    let input_channels = samples.layout.channels();
    let output_channels = out_layout.channels();
    let row_bytes = |channels| {
        cols.checked_mul(channels)
            .ok_or(ImageDecodeError::ImageLimit)
    };
    let source_row = row_bytes(input_channels)?;
    let result_row = row_bytes(output_channels)?;
    if source_row == 0 || rows == 0 || source_row.checked_mul(rows) != Some(samples.bytes.len()) {
        return Err(ImageDecodeError::ImageLimit);
    }
    let mut row = vec![0; result_row];
    let mut expanded = Vec::new();
    if input_channels != output_channels {
        expanded
            .try_reserve_exact(
                result_row
                    .checked_mul(rows)
                    .ok_or(ImageDecodeError::ImageLimit)?,
            )
            .map_err(|_| ImageDecodeError::ImageLimit)?;
    }
    for source in samples.bytes.chunks_exact_mut(source_row) {
        ensure_active(cancel)?;
        transform
            .transform(source, &mut row)
            .map_err(|_| ImageDecodeError::ColorProfile)?;
        if out_layout == SampleLayout::Rgba {
            for (before, after) in source
                .chunks_exact(input_channels)
                .zip(row.as_chunks_mut::<4>().0)
            {
                after[3] = before[input_channels - 1];
            }
        }
        if input_channels == output_channels {
            source.copy_from_slice(&row);
        } else {
            expanded.extend_from_slice(&row);
        }
    }
    if input_channels != output_channels {
        samples.bytes = expanded;
        samples.layout = out_layout;
    }
    Ok(samples)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        PreviewFormat, PreviewSize, decode_preview_image, decode_viewer_samples,
        decode_viewer_thumbnail,
    };
    use moxcms::ToneReprCurve;

    fn linear_rgb_profile() -> Vec<u8> {
        let mut profile = ColorProfile::new_srgb();
        profile.cicp = None;
        profile.red_trc = Some(ToneReprCurve::Parametric(vec![1.0]));
        profile.green_trc = profile.red_trc.clone();
        profile.blue_trc = profile.red_trc.clone();
        profile.encode().unwrap()
    }

    fn srgb_component(value: u8) -> u8 {
        let linear = f64::from(value) / 255.;
        let encoded = if linear <= 0.003_130_8 {
            linear * 12.92
        } else {
            linear.powf(1. / 2.4) * 1.055 - 0.055
        };
        (encoded * 255.).round() as u8
    }

    #[test]
    fn profiled_png_matches_srgb_curve_and_preserves_straight_alpha_in_both_paths() {
        let mut bytes = Vec::new();
        let mut info = png::Info::with_size(2, 2);
        info.color_type = png::ColorType::Rgba;
        info.icc_profile = Some(linear_rgb_profile().into());
        let original = [
            64, 16, 129, 137, 0, 255, 31, 4, 20, 80, 127, 0, 11, 3, 204, 255,
        ];
        png::Encoder::with_info(&mut bytes, info)
            .unwrap()
            .write_header()
            .unwrap()
            .write_image_data(&original)
            .unwrap();
        let full = decode_viewer_samples(&bytes, PreviewFormat::Png, &|| false).unwrap();
        let preview =
            decode_preview_image(&bytes, PreviewFormat::Png, PreviewSize::Original, &|| false)
                .unwrap();
        assert_eq!(
            (full.width, full.height, full.layout),
            (2, 2, SampleLayout::Rgba)
        );
        assert_eq!(preview.image.rgba, full.bytes);
        for (before, after) in original
            .as_chunks::<4>()
            .0
            .iter()
            .zip(full.bytes.as_chunks::<4>().0)
        {
            for channel in 0..3 {
                assert!(
                    after[channel].abs_diff(srgb_component(before[channel])) <= 1,
                    "{before:?} -> {after:?}"
                );
            }
            assert_eq!(after[3], before[3]);
        }
    }

    #[test]
    fn gray_profile_expands_without_altering_opacity_and_invalid_metadata_keeps_samples() {
        let samples = || ImageSamples {
            width: 2,
            height: 1,
            layout: SampleLayout::GrayAlpha,
            bytes: vec![64, 25, 127, 216],
        };
        let invalid = normalize_srgb(samples(), Some(&[0; 132]), &|| false).unwrap();
        assert_eq!(
            (invalid.layout, invalid.bytes),
            (SampleLayout::GrayAlpha, vec![64, 25, 127, 216])
        );
        let profile = ColorProfile::new_gray_with_gamma(1.).encode().unwrap();
        let converted = normalize_srgb(samples(), Some(&profile), &|| false).unwrap();
        assert_eq!(converted.layout, SampleLayout::Rgba);
        for (pixel, (before, alpha)) in converted
            .bytes
            .as_chunks::<4>()
            .0
            .iter()
            .zip([(64, 25), (127, 216)])
        {
            assert!(
                pixel[..3]
                    .iter()
                    .all(|value| value.abs_diff(srgb_component(before)) <= 1),
                "{pixel:?}"
            );
            assert_eq!(pixel[3], alpha);
        }
        assert_eq!(
            normalize_srgb(samples(), Some(&profile), &|| true).err(),
            Some(ImageDecodeError::Cancelled)
        );
    }

    #[test]
    fn jpeg_embedded_split_profile_affects_original_and_low_resolution_thumbnail() {
        let input = include_bytes!("../tests/fixtures/preview-oriented-quadrants.jpg");
        let profile = linear_rgb_profile();
        let split = profile.len() / 2;
        let mut tagged = input[..2].to_vec();
        for (number, chunk) in [(2, &profile[split..]), (1, &profile[..split])] {
            tagged.extend([0xff, 0xe2]);
            tagged.extend(((chunk.len() + 16) as u16).to_be_bytes());
            tagged.extend(b"ICC_PROFILE\0");
            tagged.extend([number, 2]);
            tagged.extend(chunk);
        }
        tagged.extend(&input[2..]);
        let before = decode_viewer_samples(input, PreviewFormat::Jpeg, &|| false).unwrap();
        let managed = decode_viewer_samples(&tagged, PreviewFormat::Jpeg, &|| false).unwrap();
        assert_eq!(
            (before.width, before.height),
            (managed.width, managed.height)
        );
        let expected = before.bytes.as_chunks::<4>().0.iter().flat_map(|s| {
            [
                srgb_component(s[0]),
                srgb_component(s[1]),
                srgb_component(s[2]),
                255,
            ]
        });
        assert!(
            managed
                .bytes
                .iter()
                .zip(expected)
                .all(|(after, wanted)| after.abs_diff(wanted) <= 1)
        );
        let smaller =
            decode_viewer_thumbnail(&tagged, PreviewFormat::Jpeg, 160, &|| false).unwrap();
        let untagged = decode_viewer_thumbnail(input, PreviewFormat::Jpeg, 160, &|| false).unwrap();
        assert_eq!(
            (smaller.width, smaller.height),
            (untagged.width, untagged.height)
        );
        assert_ne!(smaller.rgba, untagged.rgba);
    }
}
