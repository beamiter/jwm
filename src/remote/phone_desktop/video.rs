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
use std::os::raw::c_int;
use std::time::Instant;

// OpenH264 C API option IDs and SBitrateInfo layout (from codec_app_def.h).
const ENCODER_OPTION_FRAME_RATE: c_int = 4;
const ENCODER_OPTION_BITRATE: c_int = 5;
const ENCODER_OPTION_MAX_BITRATE: c_int = 6;
const SPATIAL_LAYER_0: c_int = 0;
const SPATIAL_LAYER_ALL: c_int = 4;

#[repr(C)]
struct BitrateInfo {
    layer: c_int,
    bitrate: c_int,
}

/// Output-only monitor crop in `PhoneLayout` coordinates. Strictly resolved
/// inside the already-authorized `CapturedFrame` without changing capture scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoCrop {
    pub layout_width: u16,
    pub layout_height: u16,
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl VideoCrop {
    /// Map layout coordinates strictly inside `source_width × source_height`.
    pub fn resolve(
        self,
        source_width: u32,
        source_height: u32,
    ) -> RemoteResult<(u32, u32, u32, u32)> {
        if source_width < 2
            || source_height < 2
            || self.layout_width < 2
            || self.layout_height < 2
            || self.width < 2
            || self.height < 2
            || u32::from(self.x) + u32::from(self.width) > u32::from(self.layout_width)
            || u32::from(self.y) + u32::from(self.height) > u32::from(self.layout_height)
        {
            return Err("invalid video crop rectangle".into());
        }
        let lw = u64::from(self.layout_width);
        let lh = u64::from(self.layout_height);
        let sw = u64::from(source_width);
        let sh = u64::from(source_height);
        let x0 = ((u64::from(self.x) * sw) / lw).min(sw) as u32;
        let y0 = ((u64::from(self.y) * sh) / lh).min(sh) as u32;
        let x1 = (((u64::from(self.x) + u64::from(self.width)) * sw + lw / 2) / lw).min(sw) as u32;
        let y1 = (((u64::from(self.y) + u64::from(self.height)) * sh + lh / 2) / lh).min(sh) as u32;
        let w = x1.saturating_sub(x0);
        let h = y1.saturating_sub(y0);
        if w < 16 || h < 16 || x0 + w > source_width || y0 + h > source_height {
            return Err("monitor crop too narrow for video".into());
        }
        Ok((x0, y0, w, h))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VideoPreset {
    Constrained,
    Reduced,
    Normal,
    Smooth,
}

impl VideoPreset {
    /// Seed initial bitrate tier from known link conditions instead of blindly
    /// starting at 3.8 Mbps on weak cellular or data-saver sessions.
    pub fn initial(save_data: bool, rtt_ms: Option<u32>) -> Self {
        if save_data {
            return Self::Constrained;
        }
        match rtt_ms {
            Some(ms) if ms >= 350 => Self::Constrained,
            Some(ms) if ms >= 150 => Self::Reduced,
            _ => Self::Normal,
        }
    }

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

    pub fn max_dimensions(self) -> (u16, u16) {
        match self {
            Self::Constrained => (640, 480),
            Self::Reduced => (960, 720),
            Self::Normal | Self::Smooth => (MAX_WIDTH, MAX_HEIGHT),
        }
    }

    pub fn same_dimensions(self, other: Self) -> bool {
        self.max_dimensions() == other.max_dimensions()
    }

    fn dimensions_for(self, src_width: u32, src_height: u32) -> RemoteResult<(u32, u32)> {
        let (width, height) = self.max_dimensions();
        let (w, h) =
            scaled_dimensions(src_width.try_into()?, src_height.try_into()?, width, height);
        // I420 requires even dimensions. Resample all pixels, including
        // the far edge. The browser continues to send normalized points.
        if w < 16 || h < 16 {
            return Err("display too narrow for video".into());
        }
        Ok((u32::from(w & !1), u32::from(h & !1)))
    }

    fn dimensions(self, source: &RgbImage) -> RemoteResult<(u32, u32)> {
        self.dimensions_for(source.width(), source.height())
    }
}

pub struct PhoneVideo {
    preset: VideoPreset,
    encoder: Encoder,
    started: Instant,
    scaler: CpuScaler,
    scratch: Vec<u8>,
    crop_scratch: Vec<u8>,
    yuv: Option<YUVBuffer>,
    size: (u32, u32),
    last_crop: Option<VideoCrop>,
}

fn build_encoder(preset: VideoPreset) -> RemoteResult<Encoder> {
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
    Ok(Encoder::with_api_config(
        OpenH264API::from_source(),
        config,
    )?)
}

fn extract_crop(source: &RgbImage, rect: (u32, u32, u32, u32), buf: &mut Vec<u8>) {
    let (x0, y0, cw, ch) = rect;
    let src_stride = source.width() as usize * 3;
    let dst_stride = cw as usize * 3;
    let x_offset = x0 as usize * 3;
    buf.resize(dst_stride * ch as usize, 0);
    let src = source.as_raw();
    for row in 0..ch as usize {
        let src_start = (y0 as usize + row) * src_stride + x_offset;
        let dst_start = row * dst_stride;
        buf[dst_start..dst_start + dst_stride]
            .copy_from_slice(&src[src_start..src_start + dst_stride]);
    }
}

impl PhoneVideo {
    pub fn new(preset: VideoPreset) -> RemoteResult<Self> {
        let encoder = build_encoder(preset)?;
        Ok(Self {
            preset,
            encoder,
            started: Instant::now(),
            scaler: CpuScaler::default(),
            scratch: Vec::new(),
            crop_scratch: Vec::new(),
            yuv: None,
            size: (0, 0),
            last_crop: None,
        })
    }

    /// Update target bitrate and frame rate in-place when dimensions are
    /// unchanged (e.g., Normal <-> Smooth), avoiding an encoder rebuild and
    /// unnecessary IDR keyframe burst. Returns `false` when the caller must
    /// recreate the encoder (different resolution or not yet initialized).
    pub fn set_preset(&mut self, preset: VideoPreset) -> bool {
        if self.preset == preset {
            return true;
        }
        if !self.preset.same_dimensions(preset) || self.size == (0, 0) {
            return false;
        }
        let Ok(bps) = c_int::try_from(preset.kbps().saturating_mul(1000)) else {
            return false;
        };
        let mut fps = preset.fps() as f32;
        let increasing = preset.kbps() >= self.preset.kbps();
        let set_bitrate = |raw: &openh264::encoder::EncoderRawAPI, option: c_int| -> bool {
            for layer in [SPATIAL_LAYER_0, SPATIAL_LAYER_ALL] {
                let mut info = BitrateInfo {
                    layer,
                    bitrate: bps,
                };
                // SAFETY: `self.size != (0, 0)` guarantees the OpenH264 encoder
                // has been initialized by `encode_at`, and `BitrateInfo` matches
                // OpenH264's `SBitrateInfo` C layout for BITRATE / MAX_BITRATE.
                let rc = unsafe { raw.set_option(option, std::ptr::addr_of_mut!(info).cast()) };
                if rc != 0 {
                    return false;
                }
            }
            true
        };
        // SAFETY: `raw_api()` is only used for runtime rate/fps SetOption calls
        // on an initialized encoder, leaving resolution/profile invariants intact.
        let raw = unsafe { self.encoder.raw_api() };
        let ok = if increasing {
            set_bitrate(raw, ENCODER_OPTION_MAX_BITRATE) && set_bitrate(raw, ENCODER_OPTION_BITRATE)
        } else {
            set_bitrate(raw, ENCODER_OPTION_BITRATE) && set_bitrate(raw, ENCODER_OPTION_MAX_BITRATE)
        } && unsafe {
            raw.set_option(
                ENCODER_OPTION_FRAME_RATE,
                std::ptr::addr_of_mut!(fps).cast(),
            ) == 0
        };
        if ok {
            self.preset = preset;
        }
        ok
    }

    pub fn encode(&mut self, source: &RgbImage) -> RemoteResult<Option<(bool, Vec<u8>)>> {
        self.encode_cropped(source, None)
    }

    pub fn encode_cropped(
        &mut self,
        source: &RgbImage,
        crop: Option<VideoCrop>,
    ) -> RemoteResult<Option<(bool, Vec<u8>)>> {
        if let Some(crop_rect) = crop {
            let rect = crop_rect.resolve(source.width(), source.height())?;
            let (_, _, cw, ch) = rect;
            let mut buf = std::mem::take(&mut self.crop_scratch);
            extract_crop(source, rect, &mut buf);
            let cropped = RgbImage::from_raw(cw, ch, buf).ok_or("invalid crop buffer")?;
            let result = self.encode_surface(&cropped, crop);
            self.crop_scratch = cropped.into_raw();
            result
        } else {
            self.encode_surface(source, None)
        }
    }

    fn encode_surface(
        &mut self,
        source: &RgbImage,
        crop: Option<VideoCrop>,
    ) -> RemoteResult<Option<(bool, Vec<u8>)>> {
        let (w, h) = self.preset.dimensions(source)?;
        let dims = (w as usize, h as usize);
        let crop_changed = self.size != (0, 0) && self.last_crop != crop;
        if self.size != (w, h) || crop_changed {
            if self.size != (0, 0) {
                // Rebuild from `self.preset` rather than letting openh264's
                // internal `reinit` revert to the initial preset's config.
                self.encoder = build_encoder(self.preset)?;
                self.size = (0, 0);
            }
            if self.yuv.as_ref().is_none_or(|y| {
                use openh264::formats::YUVSource;
                y.dimensions() != dims
            }) {
                self.yuv = Some(YUVBuffer::new(dims.0, dims.1));
            }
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
        // Commit `self.size` only after `encode_at` succeeds so `self.size != (0, 0)`
        // strictly implies an initialized OpenH264 encoder context.
        self.size = (w, h);
        self.last_crop = crop;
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
    fn same_dimension_preset_switch_updates_in_place_without_forcing_idr() {
        let mut frame = RgbImage::from_pixel(640, 360, image::Rgb([24, 36, 48]));
        let mut encoder = PhoneVideo::new(VideoPreset::Normal).unwrap();
        let mut decoder = Decoder::new().unwrap();
        // Before first encode, encoder is not initialized yet so caller recreates.
        assert!(!encoder.set_preset(VideoPreset::Smooth));
        let (first_idr, first_bytes) = encoder.encode(&frame).unwrap().unwrap();
        assert!(first_idr);
        assert_eq!(
            decoder.decode(&first_bytes).unwrap().unwrap().dimensions(),
            (640, 360)
        );
        // Resolution-changing presets require a fresh encoder.
        assert!(!encoder.set_preset(VideoPreset::Reduced));
        assert!(!encoder.set_preset(VideoPreset::Constrained));
        // Normal -> Smooth -> Normal keeps the prediction chain continuous.
        let mut elapsed_ms = 0u64;
        for (step, target) in [
            (1u32, VideoPreset::Smooth),
            (2, VideoPreset::Smooth),
            (3, VideoPreset::Normal),
            (4, VideoPreset::Normal),
        ] {
            assert!(encoder.set_preset(target));
            elapsed_ms += 40;
            encoder.started = Instant::now() - std::time::Duration::from_millis(elapsed_ms);
            for x in (step * 16)..(step * 16 + 12) {
                for y in 40..52 {
                    frame.put_pixel(x, y, image::Rgb([220, 180, 40]));
                }
            }
            let (idr, bytes) = encoder.encode(&frame).unwrap().unwrap();
            assert!(!idr, "unexpected IDR on same-dimension preset switch");
            assert_eq!(
                decoder.decode(&bytes).unwrap().unwrap().dimensions(),
                (640, 360)
            );
        }
    }

    #[test]
    fn resize_after_in_place_preset_switch_preserves_updated_bitrate_and_fps() {
        let first = RgbImage::from_pixel(640, 360, image::Rgb([20, 30, 40]));
        let mut encoder = PhoneVideo::new(VideoPreset::Normal).unwrap();
        assert!(encoder.encode(&first).unwrap().unwrap().0);
        assert!(encoder.set_preset(VideoPreset::Smooth));

        let resized = RgbImage::from_pixel(480, 270, image::Rgb([60, 80, 100]));
        let (idr, bytes) = encoder.encode(&resized).unwrap().unwrap();
        assert!(idr, "resize must start a fresh IDR");
        let mut decoder = Decoder::new().unwrap();
        assert_eq!(
            decoder.decode(&bytes).unwrap().unwrap().dimensions(),
            (480, 270)
        );
        assert_eq!(encoder.size, (480, 270));

        // Query OpenH264's live context to confirm Smooth's bitrate and fps survived resize.
        let mut bitrate = BitrateInfo {
            layer: SPATIAL_LAYER_ALL,
            bitrate: 0,
        };
        let mut fps = 0.0f32;
        unsafe {
            let raw = encoder.encoder.raw_api();
            assert_eq!(
                raw.get_option(
                    ENCODER_OPTION_BITRATE,
                    std::ptr::addr_of_mut!(bitrate).cast()
                ),
                0
            );
            assert_eq!(
                raw.get_option(
                    ENCODER_OPTION_FRAME_RATE,
                    std::ptr::addr_of_mut!(fps).cast()
                ),
                0
            );
        }
        assert_eq!(bitrate.bitrate as u32, VideoPreset::Smooth.kbps() * 1000);
        assert_eq!(fps as u32, VideoPreset::Smooth.fps());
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

    #[test]
    fn initial_preset_seeds_from_save_data_and_rtt() {
        assert_eq!(VideoPreset::initial(true, None), VideoPreset::Constrained);
        assert_eq!(
            VideoPreset::initial(true, Some(10)),
            VideoPreset::Constrained
        );
        assert_eq!(VideoPreset::initial(false, None), VideoPreset::Normal);
        assert_eq!(VideoPreset::initial(false, Some(40)), VideoPreset::Normal);
        assert_eq!(VideoPreset::initial(false, Some(149)), VideoPreset::Normal);
        assert_eq!(VideoPreset::initial(false, Some(150)), VideoPreset::Reduced);
        assert_eq!(VideoPreset::initial(false, Some(349)), VideoPreset::Reduced);
        assert_eq!(
            VideoPreset::initial(false, Some(350)),
            VideoPreset::Constrained
        );
    }

    #[test]
    fn video_crop_resolves_strictly_inside_source_and_rejects_invalid_bounds() {
        let left = VideoCrop {
            layout_width: 3840,
            layout_height: 1080,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let right = VideoCrop {
            layout_width: 3840,
            layout_height: 1080,
            x: 1920,
            y: 0,
            width: 1920,
            height: 1080,
        };
        assert_eq!(left.resolve(2560, 720).unwrap(), (0, 0, 1280, 720));
        assert_eq!(right.resolve(2560, 720).unwrap(), (1280, 0, 1280, 720));

        // Out-of-bounds crop must fail closed.
        let oob = VideoCrop {
            layout_width: 1920,
            layout_height: 1080,
            x: 1000,
            y: 0,
            width: 1000,
            height: 1080,
        };
        assert!(oob.resolve(1920, 1080).is_err());

        // Narrow crop below H.264 16px floor must fail closed.
        let tiny = VideoCrop {
            layout_width: 1920,
            layout_height: 1080,
            x: 0,
            y: 0,
            width: 10,
            height: 1080,
        };
        assert!(tiny.resolve(1920, 1080).is_err());
    }

    #[test]
    fn monitor_crop_encodes_only_selected_subrectangle_and_rebuilds_on_switch() {
        // Dual-monitor composite frame: left half red, right half blue.
        let frame = RgbImage::from_fn(640, 180, |x, _| {
            if x < 320 {
                image::Rgb([220, 20, 20])
            } else {
                image::Rgb([20, 20, 220])
            }
        });
        let left = VideoCrop {
            layout_width: 3840,
            layout_height: 1080,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let right = VideoCrop {
            layout_width: 3840,
            layout_height: 1080,
            x: 1920,
            y: 0,
            width: 1920,
            height: 1080,
        };

        let mut encoder = PhoneVideo::new(VideoPreset::Normal).unwrap();
        let (idr, bytes) = encoder.encode_cropped(&frame, Some(left)).unwrap().unwrap();
        assert!(idr);
        let mut decoder = Decoder::new().unwrap();
        let picture = decoder.decode(&bytes).unwrap().unwrap();
        assert_eq!(picture.dimensions(), (320, 180));
        let mut rgb = vec![0u8; 320 * 180 * 3];
        picture.write_rgb8(&mut rgb);
        // Center pixel must be red (left monitor), not blue.
        let center = (90 * 320 + 160) * 3;
        assert!(rgb[center] > 180 && rgb[center + 2] < 60);

        // In-place switch to Smooth on same crop stays delta.
        assert!(encoder.set_preset(VideoPreset::Smooth));
        encoder.started = Instant::now() - std::time::Duration::from_millis(40);
        let mut frame2 = frame.clone();
        for x in 10..40 {
            for y in 10..40 {
                frame2.put_pixel(x, y, image::Rgb([240, 220, 40]));
            }
        }
        let (idr_delta, _) = encoder
            .encode_cropped(&frame2, Some(left))
            .unwrap()
            .unwrap();
        assert!(!idr_delta);

        // Switching to the right monitor (same 320x180 size, different crop!)
        // must rebuild cleanly with IDR while preserving Smooth bitrate/fps.
        encoder.started = Instant::now() - std::time::Duration::from_millis(80);
        let (idr_right, right_bytes) = encoder
            .encode_cropped(&frame2, Some(right))
            .unwrap()
            .unwrap();
        assert!(idr_right, "monitor switch must emit a fresh IDR");
        let mut decoder2 = Decoder::new().unwrap();
        let picture2 = decoder2.decode(&right_bytes).unwrap().unwrap();
        assert_eq!(picture2.dimensions(), (320, 180));
        picture2.write_rgb8(&mut rgb);
        assert!(rgb[center + 2] > 180 && rgb[center] < 60);

        // Verify OpenH264 kept Smooth's exact bitrate and fps after rebuild.
        let mut bitrate = BitrateInfo {
            layer: SPATIAL_LAYER_ALL,
            bitrate: 0,
        };
        let mut fps = 0.0f32;
        unsafe {
            let raw = encoder.encoder.raw_api();
            assert_eq!(
                raw.get_option(
                    ENCODER_OPTION_BITRATE,
                    std::ptr::addr_of_mut!(bitrate).cast()
                ),
                0
            );
            assert_eq!(
                raw.get_option(
                    ENCODER_OPTION_FRAME_RATE,
                    std::ptr::addr_of_mut!(fps).cast()
                ),
                0
            );
        }
        assert_eq!(bitrate.bitrate as u32, VideoPreset::Smooth.kbps() * 1000);
        assert_eq!(fps as u32, VideoPreset::Smooth.fps());

        // Switching back to full desktop (None) rebuilds with full dimensions.
        encoder.started = Instant::now() - std::time::Duration::from_millis(120);
        let (idr_full, full_bytes) = encoder.encode_cropped(&frame2, None).unwrap().unwrap();
        assert!(idr_full);
        let mut decoder3 = Decoder::new().unwrap();
        assert_eq!(
            decoder3.decode(&full_bytes).unwrap().unwrap().dimensions(),
            (640, 180)
        );
    }
}
