//! Browser video uses a software baseline encoder and Annex B access units.
//! Each subscriber has its own prediction chain. Dropping a subscription or
//! changing the budget starts a new chain with in-band SPS/PPS and an IDR.
use super::{CpuScaler, MAX_HEIGHT, MAX_WIDTH, RemoteResult, scaled_dimensions};
use image::RgbImage;
use openh264::{
    OpenH264API, Timestamp,
    encoder::{
        BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, Level,
        Profile, RateControlMode, UsageType, VuiConfig,
    },
    formats::{RgbSliceU8, YUVBuffer},
};
use std::time::Instant;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VideoPreset {
    Constrained,
    Reduced,
    Normal,
    Smooth,
}

impl VideoPreset {
    pub fn fps(self) -> u32 {
        match self {
            Self::Constrained => 12,
            Self::Reduced => 24,
            Self::Normal => 30,
            Self::Smooth => 60,
        }
    }

    pub fn kbps(self) -> u32 {
        match self {
            Self::Constrained => 480,
            Self::Reduced => 1_400,
            Self::Normal => 3_800,
            Self::Smooth => 6_000,
        }
    }

    fn dimensions(self, source: &RgbImage) -> RemoteResult<(u32, u32)> {
        let (width, height) = match self {
            Self::Constrained => (640, 480),
            Self::Reduced => (960, 720),
            Self::Normal | Self::Smooth => (MAX_WIDTH, MAX_HEIGHT),
        };
        let (w, h) = scaled_dimensions(
            source.width().try_into()?,
            source.height().try_into()?,
            width,
            height,
        );
        // I420 requires even dimensions. Resample all pixels, including
        // the far edge. The browser continues to send normalized points.
        if w < 16 || h < 16 {
            return Err("display too narrow for video".into());
        }
        Ok((u32::from(w & !1), u32::from(h & !1)))
    }
}

pub struct PhoneVideo {
    preset: VideoPreset,
    encoder: Encoder,
    started: Instant,
    scaler: CpuScaler,
    scratch: Vec<u8>,
    yuv: Option<YUVBuffer>,
    size: (u32, u32),
}

impl PhoneVideo {
    pub fn new(preset: VideoPreset) -> RemoteResult<Self> {
        let config = EncoderConfig::new()
            .profile(Profile::Baseline)
            .level(Level::Level_4_2)
            .usage_type(UsageType::ScreenContentRealTime)
            .adaptive_quantization(false)
            .background_detection(false)
            .complexity(Complexity::Low)
            .num_threads(2)
            // Both transports deliver ordered, reliable records. Every new
            // subscriber, restart or size change gets an IDR. A fixed GOP
            // adds a recurring full-screen burst on a healthy slow link.
            .intra_frame_period(IntraFramePeriod::auto())
            .bitrate(BitRate::from_bps(preset.kbps() * 1000))
            .rate_control_mode(RateControlMode::Bitrate)
            .max_frame_rate(FrameRate::from_hz(preset.fps() as f32))
            .skip_frames(true)
            .vui(VuiConfig::bt601());
        let encoder = Encoder::with_api_config(OpenH264API::from_source(), config)?;
        Ok(Self {
            preset,
            encoder,
            started: Instant::now(),
            scaler: CpuScaler::default(),
            scratch: Vec::new(),
            yuv: None,
            size: (0, 0),
        })
    }

    pub fn encode(&mut self, source: &RgbImage) -> RemoteResult<Option<(bool, Vec<u8>)>> {
        let (w, h) = self.preset.dimensions(source)?;
        let dims = (w as usize, h as usize);
        if self.size != (w, h) {
            self.size = (w, h);
            self.yuv = Some(YUVBuffer::new(dims.0, dims.1));
        }
        let yuv = self.yuv.as_mut().unwrap();
        if source.dimensions() == (w, h) {
            yuv.read_rgb8(RgbSliceU8::new(source.as_raw(), dims));
        } else {
            self.scratch.resize((w * h * 3) as usize, 0);
            let scaled = self
                .scaler
                .scale_into(source, w, h, std::mem::take(&mut self.scratch));
            yuv.read_rgb8(RgbSliceU8::new(scaled.as_raw(), dims));
            self.scratch = scaled.into_raw();
        }
        let time = Timestamp::from_millis(self.started.elapsed().as_millis() as u64);
        let unit = self.encoder.encode_at(yuv, time)?;
        if unit.frame_type() == FrameType::Skip {
            return Ok(None);
        }
        Ok(Some((unit.frame_type() == FrameType::IDR, unit.to_vec())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openh264::{decoder::Decoder, formats::YUVSource};

    #[test]
    fn each_preset_starts_with_an_independently_decodable_picture() {
        let frame = RgbImage::from_fn(1281, 801, |x, y| image::Rgb([x as u8, y as u8, 21]));
        for (preset, expected) in [
            (VideoPreset::Constrained, (640, 400)),
            (VideoPreset::Reduced, (960, 600)),
            (VideoPreset::Normal, (1280, 800)),
            (VideoPreset::Smooth, (1280, 800)),
        ] {
            let mut encoder = PhoneVideo::new(preset).unwrap();
            let (idr, bytes) = encoder.encode(&frame).unwrap().unwrap();
            assert!(idr && bytes.starts_with(&[0, 0, 0, 1]));
            let mut decoder = Decoder::new().unwrap();
            let picture = decoder.decode(&bytes).unwrap().unwrap();
            assert_eq!(picture.dimensions(), expected);
        }
    }

    #[test]
    fn slow_links_can_follow_a_cursor_without_periodic_full_refreshes() {
        let mut frame = RgbImage::from_pixel(320, 180, image::Rgb([18, 30, 40]));
        let mut encoder = PhoneVideo::new(VideoPreset::Constrained).unwrap();
        let mut decoder = Decoder::new().unwrap();
        let mut shown = 0;
        // More than four seconds on the 12 fps tier. Drive the codec
        // clock explicitly so no wall-time waits are needed.
        for i in 0..72_u32 {
            encoder.started = Instant::now() - std::time::Duration::from_millis(u64::from(i) * 84);
            for x in 0..320 {
                let color = if (i * 4..i * 4 + 8).contains(&x) {
                    240
                } else {
                    18
                };
                for y in 80..88 {
                    frame.put_pixel(x, y, image::Rgb([color, 30, 40]));
                }
            }
            if let Some((key, bytes)) = encoder.encode(&frame).unwrap() {
                assert_eq!(key, shown == 0);
                assert!(decoder.decode(&bytes).unwrap().is_some());
                shown += 1;
            }
        }
        assert!(shown > 48);
    }

    #[test]
    fn small_displays_are_never_upscaled() {
        let image = RgbImage::new(327, 151);
        assert_eq!(VideoPreset::Smooth.dimensions(&image).unwrap(), (326, 150));
        assert!(
            VideoPreset::Normal
                .dimensions(&RgbImage::new(8, 128))
                .is_err()
        );
    }
}
