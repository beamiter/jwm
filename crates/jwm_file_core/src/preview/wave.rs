//! Bounded, read-only metadata and peak bins for ordinary PCM WAVE files.
use super::{Cancellation, PreviewError, ensure_active};

pub const WAVE_PREVIEW_BYTE_LIMIT: usize = 8 * 1024 * 1024;
const MAX_CHUNKS: usize = 1024;
const PEAK_BINS: usize = 64;

#[derive(Debug, Eq, PartialEq)]
pub struct WavePreview {
    pub channels: u16,
    pub sample_rate: u32,
    pub bits_per_sample: u16,
    pub frames: u64,
    /// Maximum absolute sample in each consecutive frame bin, across channels.
    /// The full-scale magnitude is 32768.
    pub peaks: Vec<u16>,
}

struct Format {
    channels: u16,
    sample_rate: u32,
    bits_per_sample: u16,
    stride: usize,
}

fn le16(bytes: &[u8], start: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(start..start + 2)?.try_into().ok()?,
    ))
}

fn le32(bytes: &[u8], start: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(start..start + 4)?.try_into().ok()?,
    ))
}

fn format(bytes: &[u8]) -> Option<Format> {
    const PCM_GUID: &[u8; 16] = b"\x01\0\0\0\0\0\x10\0\x80\0\0\xaa\0\x38\x9b\x71";
    let channels = le16(bytes, 2)?;
    let bits_per_sample = le16(bytes, 14)?;
    if !matches!(bits_per_sample, 16 | 24) {
        return None;
    }
    match (le16(bytes, 0)?, bytes.len()) {
        (1, 16) => {}
        (1, 18) if le16(bytes, 16)? == 0 => {}
        (0xfffe, 40)
            if le16(bytes, 16)? == 22
                && le16(bytes, 18)? == bits_per_sample
                && bytes.get(24..40)? == PCM_GUID =>
        {
            let mask = le32(bytes, 20)?;
            if mask != 0 && (mask & !0x0003_ffff != 0 || mask.count_ones() != u32::from(channels)) {
                return None;
            }
        }
        _ => return None,
    }
    let sample_rate = le32(bytes, 4)?;
    let stride = u32::from(channels) * u32::from(bits_per_sample / 8);
    if !(1..=2).contains(&channels)
        || !(8_000..=192_000).contains(&sample_rate)
        || u32::from(le16(bytes, 12)?) != stride
        || le32(bytes, 8)? != sample_rate * stride
    {
        return None;
    }
    Some(Format {
        channels,
        sample_rate,
        bits_per_sample,
        stride: stride as usize,
    })
}

pub(super) fn decode(bytes: &[u8], cancel: &Cancellation) -> Result<WavePreview, PreviewError> {
    ensure_active(cancel)?;
    if bytes.len() > WAVE_PREVIEW_BYTE_LIMIT {
        return Err(PreviewError::WaveLimit);
    }
    if bytes.get(..4) != Some(b"RIFF")
        || bytes.get(8..12) != Some(b"WAVE")
        || le32(bytes, 4).and_then(|n| (n as usize).checked_add(8)) != Some(bytes.len())
    {
        return Err(PreviewError::NotPcmWave);
    }
    let mut cursor = 12_usize;
    let (mut audio_format, mut data) = (None, None);
    for _ in 0..MAX_CHUNKS {
        if cursor == bytes.len() {
            break;
        }
        ensure_active(cancel)?;
        let header = bytes
            .get(cursor..cursor + 8)
            .ok_or(PreviewError::NotPcmWave)?;
        let size = le32(header, 4).ok_or(PreviewError::NotPcmWave)? as usize;
        let end = (cursor + 8)
            .checked_add(size)
            .ok_or(PreviewError::NotPcmWave)?;
        let chunk = bytes.get(cursor + 8..end).ok_or(PreviewError::NotPcmWave)?;
        cursor = end.checked_add(size % 2).ok_or(PreviewError::NotPcmWave)?;
        if cursor > bytes.len() {
            return Err(PreviewError::NotPcmWave);
        }
        match &header[..4] {
            b"fmt " if audio_format.is_none() && data.is_none() => {
                audio_format = Some(format(chunk).ok_or(PreviewError::NotPcmWave)?);
            }
            b"data" if audio_format.is_some() && data.is_none() => data = Some(chunk),
            b"fmt " | b"data" => return Err(PreviewError::NotPcmWave),
            _ => {}
        }
    }
    let format = audio_format.ok_or(PreviewError::NotPcmWave)?;
    let data = data.ok_or(PreviewError::NotPcmWave)?;
    if cursor != bytes.len() || data.is_empty() || !data.len().is_multiple_of(format.stride) {
        return Err(PreviewError::NotPcmWave);
    }
    let frames = data.len() / format.stride;
    let bins = frames.min(PEAK_BINS);
    let mut peaks = vec![0; bins];
    for (n, frame) in data.chunks_exact(format.stride).enumerate() {
        if n % 4096 == 0 {
            ensure_active(cancel)?;
        }
        let bin = ((n as u64 * bins as u64) / frames as u64) as usize;
        let peak = &mut peaks[bin];
        if format.bits_per_sample == 16 {
            for &sample in frame.as_chunks::<2>().0 {
                *peak = (*peak).max(i16::from_le_bytes(sample).unsigned_abs());
            }
        } else {
            for &[low, mid, high] in frame.as_chunks::<3>().0 {
                let sample = i32::from_le_bytes([0, low, mid, high]) >> 8;
                // Keep the same normalized full scale as the 16-bit path.
                let magnitude = ((sample.unsigned_abs() + 128) >> 8) as u16;
                *peak = (*peak).max(magnitude);
            }
        }
    }
    ensure_active(cancel)?;
    Ok(WavePreview {
        channels: format.channels,
        sample_rate: format.sample_rate,
        bits_per_sample: format.bits_per_sample,
        frames: frames as u64,
        peaks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Vec<u8> {
        let mut bytes = b"RIFF\x36\0\0\0WAVEfmt \x10\0\0\0".to_vec();
        // PCM, two channels, 8000 frames/s, 32000 bytes/s, 4 bytes/frame, 16 bits.
        bytes.extend_from_slice(b"\x01\0\x02\0\x40\x1f\0\0\0\x7d\0\0\x04\0\x10\0");
        bytes.extend_from_slice(b"JUNK\x01\0\0\0x\0data\x08\0\0\0");
        bytes.extend_from_slice(b"\0\x80\xff\x7f\xff\xff\0\x01");
        bytes
    }

    #[test]
    fn wave_reads_little_endian_peaks_across_channels_and_skips_padded_chunks() {
        let bytes = fixture();
        let preview = decode(&bytes, &Cancellation::default()).unwrap();
        assert_eq!(preview.channels, 2);
        assert_eq!(preview.sample_rate, 8000);
        assert_eq!(preview.frames, 2);
        assert_eq!(preview.peaks, [32768, 256]);
    }

    #[test]
    fn wave_refuses_invalid_lengths_formats_and_cancelled_reads() {
        let cancel = Cancellation::default();
        let bytes = fixture();
        for end in 0..bytes.len() {
            assert!(matches!(
                decode(&bytes[..end], &cancel),
                Err(PreviewError::NotPcmWave)
            ));
        }
        for position in [12, 20, 22, 28, 32, 34, 40, 50] {
            let mut broken = bytes.clone();
            broken[position] = 0xff;
            assert!(matches!(
                decode(&broken, &cancel),
                Err(PreviewError::NotPcmWave)
            ));
        }
        cancel.cancel();
        assert!(matches!(
            decode(&bytes, &cancel),
            Err(PreviewError::Cancelled)
        ));
    }

    // FFmpeg 7.1.5, anullsrc stereo, atrim=end_sample=16, pcm_s16le.
    const FFMPEG_48000: &[u8] =
        include_bytes!("../../tests/fixtures/wav-ffmpeg-48000-16frames.wav");

    const FFMPEG_96000: &[u8] =
        include_bytes!("../../tests/fixtures/wav-ffmpeg-96000-16frames.wav");

    #[test]
    fn wave_accepts_ffmpeg_classic_and_extensible_pcm() {
        for (file, rate) in [(FFMPEG_48000, 48_000), (FFMPEG_96000, 96_000)] {
            let preview = decode(file, &Cancellation::default()).unwrap();
            assert_eq!(
                (preview.channels, preview.sample_rate, preview.frames),
                (2, rate, 16)
            );
            assert_eq!(preview.peaks, [0; 16]);
        }
    }

    #[test]
    fn wave_maps_packed_24_bit_pcm_to_the_existing_peak_scale() {
        // Real FFmpeg 7.1.5 pcm_s24le output, containing signed extremes,
        // values around the rounding threshold and distinct stereo peaks.
        let packed = include_bytes!("../../tests/fixtures/wav-ffmpeg-48000-s24-16frames.wav");
        let cancel = Cancellation::default();
        let preview = decode(packed, &cancel).unwrap();
        assert_eq!(
            (
                preview.channels,
                preview.sample_rate,
                preview.bits_per_sample,
                preview.frames,
            ),
            (2, 48_000, 24, 16)
        );
        assert_eq!(
            preview.peaks,
            [
                32768, 32768, 128, 128, 1, 0, 0, 0, 16384, 1, 1, 1, 32767, 256, 2734, 3906
            ]
        );

        // Classic mono, one odd-length packed sample plus the RIFF pad byte.
        let mut mono = b"RIFF\x28\0\0\0WAVEfmt \x10\0\0\0".to_vec();
        mono.extend_from_slice(b"\x01\0\x01\0\x40\x1f\0\0\xc0\x5d\0\0\x03\0\x18\0");
        mono.extend_from_slice(b"data\x03\0\0\0\xff\xff\x7f\0");
        let classic = decode(&mono, &cancel).unwrap();
        assert_eq!(
            (classic.channels, classic.bits_per_sample, classic.frames),
            (1, 24, 1)
        );
        assert_eq!(classic.peaks, [32768]);

        // Reject a different valid-bits count and a wrong block alignment.
        for (field, bad) in [(38, 16), (32, 4)] {
            let mut inconsistent = packed.to_vec();
            inconsistent[field] = bad;
            assert!(matches!(
                decode(&inconsistent, &cancel),
                Err(PreviewError::NotPcmWave)
            ));
        }
    }

    #[test]
    fn wave_refuses_non_pcm_or_inconsistent_extensible_metadata() {
        let cancel = Cancellation::default();
        for (pos, byte) in [(36, 21), (38, 15), (40, 1), (43, 8), (44, 3), (59, 0)] {
            let mut bytes = FFMPEG_96000.to_vec();
            bytes[pos] = byte;
            assert!(matches!(
                decode(&bytes, &cancel),
                Err(PreviewError::NotPcmWave)
            ));
        }
    }
}
