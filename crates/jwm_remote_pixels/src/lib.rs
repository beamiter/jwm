//! Shared, bounded CPU image operations for remote hosts and viewers.
//! The JPEG encoder is generic over its output writer. Keeping the concrete
//! instantiation here lets debug builds optimize it independently of the
//! session state machines and their timing assertions.
#![forbid(unsafe_code)]

use std::io::{self, Write};

/// Appends encoded bytes without allowing the entire record (including any
/// existing header and bitmap) to exceed its negotiated payload budget.
pub struct BoundedPayloadWriter<'a> {
    payload: &'a mut Vec<u8>,
    max_len: usize,
}

impl<'a> BoundedPayloadWriter<'a> {
    pub fn new(payload: &'a mut Vec<u8>, max_len: usize) -> Self {
        Self { payload, max_len }
    }

    /// Encode a tightly packed RGB image with the standard image JPEG codec.
    pub fn encode_rgb8(
        self,
        rgb: &[u8],
        width: u32,
        height: u32,
        quality: u8,
    ) -> image::ImageResult<()> {
        image::codecs::jpeg::JpegEncoder::new_with_quality(self, quality).encode(
            rgb,
            width,
            height,
            image::ExtendedColorType::Rgb8,
        )
    }
}

impl Write for BoundedPayloadWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let remaining = self.max_len.saturating_sub(self.payload.len());
        if bytes.len() > remaining {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "encoded JPEG frame exceeds protocol limit of {} bytes",
                    self.max_len
                ),
            ));
        }
        self.payload.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Convert packed RGB to bytes in the X11 BGRX layout.
pub fn rgb_to_bgrx(src: &[u8], dst: &mut [u8]) {
    let (pixels, tail) = src.as_chunks::<3>();
    assert!(tail.is_empty());
    assert_eq!(dst.len(), pixels.len() * 4);
    for (&[r, g, b], out) in pixels.iter().zip(dst.as_chunks_mut::<4>().0) {
        *out = [b, g, r, 0];
    }
}

/// Convert packed RGB to a native-endian XRGB8888 Wayland buffer.
pub fn rgb_to_xrgb(src: &[u8], dst: &mut [u8]) {
    #[cfg(target_endian = "little")]
    rgb_to_bgrx(src, dst);
    #[cfg(target_endian = "big")]
    {
        let (pixels, tail) = src.as_chunks::<3>();
        assert!(tail.is_empty());
        assert_eq!(dst.len(), pixels.len() * 4);
        for (&[r, g, b], out) in pixels.iter().zip(dst.as_chunks_mut::<4>().0) {
            *out = [0, r, g, b];
        }
    }
}

/// Full sum of squared byte differences for lossless repair measurements.
/// Keep the comparison off the hot path of the test compositor's dispatch
/// loop when thousands of scanlines need to be checked before its next tick.
pub fn squared_error(actual: &[u8], expected: &[u8]) -> u64 {
    assert_eq!(actual.len(), expected.len());
    actual
        .iter()
        .zip(expected)
        .map(|(&a, &b)| {
            let delta = i32::from(a) - i32::from(b);
            (delta * delta) as u64
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_channel_error_includes_alpha_and_exceeds_u32_without_wrapping() {
        let mut input = vec![255; 100_003];
        let reference = vec![0; input.len()];
        let max = 255_u64 * 255;
        assert_eq!(squared_error(&input, &reference), max * 100_003);
        input[3] = 1;
        assert_eq!(squared_error(&input, &reference), max * 100_002 + 1);
        assert_eq!(squared_error(&input, &input), 0);
    }

    #[test]
    fn odd_unaligned_rows_preserve_neighbors_and_clear_padding() {
        for count in 0..=127 {
            let input = (0..count * 3)
                .map(|n| (n * 59 + 7) as u8)
                .collect::<Vec<_>>();
            let mut output = vec![0xa5; count * 4 + 2];
            for native in [false, true] {
                let row = &mut output[1..=count * 4];
                if native {
                    rgb_to_xrgb(&input, row);
                } else {
                    rgb_to_bgrx(&input, row);
                }
                for (rgb, &got) in input.as_chunks::<3>().0.iter().zip(row.as_chunks::<4>().0) {
                    let word = u32::from_be_bytes([0, rgb[0], rgb[1], rgb[2]]);
                    assert_eq!(
                        got,
                        if native {
                            word.to_ne_bytes()
                        } else {
                            word.to_le_bytes()
                        }
                    );
                }
                assert_eq!((output[0], output[count * 4 + 1]), (0xa5, 0xa5));
            }
        }
    }

    #[test]
    fn default_encoder_preserves_exact_bitstream_and_total_record_limit() {
        let rgb = (0..17 * 13 * 3)
            .map(|n| (n * 73 + 3) as u8)
            .collect::<Vec<_>>();
        for quality in [1, 48, 75, 90, 100] {
            let mut original = b"header".to_vec();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut original, quality)
                .encode(&rgb, 17, 13, image::ExtendedColorType::Rgb8)
                .unwrap();
            let mut output = b"header".to_vec();
            BoundedPayloadWriter::new(&mut output, original.len())
                .encode_rgb8(&rgb, 17, 13, quality)
                .unwrap();
            assert_eq!(output, original);
            output.truncate(6);
            assert!(
                BoundedPayloadWriter::new(&mut output, original.len() - 1)
                    .encode_rgb8(&rgb, 17, 13, quality)
                    .is_err()
            );
            assert!(output.len() < original.len());
            assert!(original.starts_with(&output));
        }
    }
}
